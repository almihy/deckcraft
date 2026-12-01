//! Per-user undo and redo in a live session. Every undoable batch of this client becomes a
//! [`Step`]: the values it wrote and the values they replaced, by [`Target`], plus the objects it
//! created or deleted. Undoing a step writes the replaced values back, but only where nobody else
//! wrote after the step (the server ordered someone else's batch after it); redo goes the other
//! way. Batches from others never become steps.
//!
//! Ported from FigCraft's `crates/collab/src/history.rs` (MIT OR Apache-2.0) onto DeckCraft's
//! objects: a node's parent and position are one target here (an object's place).

use std::collections::{BTreeMap, BTreeSet};

use crate::change::{Change, Json, Obj, Target};
use crate::replica::{Mode, Replica};

/// Index of the state before a step in its two-sided records.
pub(crate) const BACK: usize = 0;
/// Index of the state after a step.
pub(crate) const FWD: usize = 1;

/// What a batch of this client is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BatchKind {
    /// An edit (one command or gesture).
    Edit,
    /// Undoing an edit.
    Undo,
    /// Redoing an undone edit.
    Redo,
    /// Derived data brought up to date after other batches (never in the undo history).
    FollowUp,
}

/// Something to tell the user (a short message).
#[derive(Clone, Debug, PartialEq)]
pub enum Notice {
    /// The server refused one of this client's batches: what it changed is rolled back and it
    /// leaves the undo history.
    Rejected { batch_id: u64, kind: BatchKind, reason: String },
    /// The session restarted while this client was away: its unconfirmed batches are gone.
    Lost { batches: usize },
}

impl Notice {
    /// The text to show.
    pub fn message(&self) -> String {
        match self {
            Notice::Rejected { kind: BatchKind::Undo, reason, .. } => format!("Couldn't undo: {reason}"),
            Notice::Rejected { kind: BatchKind::Redo, reason, .. } => format!("Couldn't redo: {reason}"),
            Notice::Rejected { reason, .. } => format!("Your change couldn't be applied: {reason}"),
            Notice::Lost { batches } => {
                format!("The live session restarted: {batches} unsent change{} couldn't be kept", if *batches == 1 { "" } else { "s" })
            }
        }
    }
}

/// The two sides of a value: before and after the step.
type Sides<T> = [T; 2];
/// What a batch wrote, by target.
type Writes = BTreeMap<Target, Sides<Option<Json>>>;
/// Objects that exist on one side only: the change creating them as they are there.
type Objs = BTreeMap<Obj, Sides<Option<Change>>>;

/// One entry of the undo history.
#[derive(Clone, Debug)]
pub(crate) struct Step {
    /// Unique within the client (batches name their step by it).
    pub id: u64,
    pub label: String,
    /// The batch that last applied this step: the edit, or its latest undo or redo (which may
    /// still wait to be sent).
    pub batch: u64,
    /// The server confirmed the step's last batch that was sent, and nothing of it is in flight:
    /// batches from others ordered after it conflict with it.
    pub confirmed: bool,
    /// That confirmed batch went towards the after side (the edit or a redo; false: an undo).
    pub settled_forward: bool,
    /// While an undo or redo of the step is in flight: what it writes, and what others wrote
    /// meanwhile (ordered before it, unless the connection drops and it is made again).
    in_flight: Option<(BTreeSet<Target>, Touches)>,
    writes: Writes,
    objs: Objs,
    /// Targets others wrote after this step: it never writes them again.
    taken: BTreeSet<Target>,
    /// Objects others created again after this step (by their undo): it never deletes them.
    taken_objs: BTreeSet<Obj>,
}

/// Whether `t`'s object exists in `r` (the deck always does).
fn has(r: &Replica, t: &Target) -> bool {
    t.obj() == Obj::Deck || r.exists(t.obj())
}

/// What `changes` (a batch that turned `pre` into `post`) wrote, oriented `[pre, post]`; with
/// `same`, also the targets it wrote that kept their value.
fn capture(pre: &Replica, post: &Replica, changes: &[Change], same: bool) -> (Writes, Objs) {
    let mut writes = Writes::new();
    let mut objs = Objs::new();
    for c in changes {
        match c {
            Change::Create { obj, .. } => {
                if post.exists(*obj) && !pre.exists(*obj) {
                    objs.insert(*obj, [None, post.create_change(*obj)]);
                }
            }
            Change::Delete { obj } => {
                for d in pre.subtree(*obj) {
                    if !post.exists(d) {
                        objs.insert(d, [pre.create_change(d), None]);
                    }
                }
            }
            other => {
                let Some(t) = Target::of(other) else { continue };
                // An object created or deleted by the batch is recorded whole above.
                if writes.contains_key(&t) || !has(pre, &t) || !has(post, &t) {
                    continue;
                }
                let (x, y) = (pre.value(&t), post.value(&t));
                if same || x != y {
                    writes.insert(t, [x, y]);
                }
            }
        }
    }
    (writes, objs)
}

/// The object a creation needs to exist first.
fn container(c: &Change) -> Option<Obj> {
    let Change::Create { obj, parent, .. } = c else { return None };
    match (obj, parent) {
        (Obj::Shape(o, _), Some(g)) => Some(Obj::Shape(*o, *g)),
        (Obj::Shape(o, _), None) => Some(o.obj()),
        (Obj::Layout(_), Some(m)) => Some(Obj::Master(*m)),
        (Obj::Comment(s, _) | Obj::Anim(s, _), _) => Some(Obj::Slide(*s)),
        _ => None,
    }
}

impl Step {
    /// The step for batch `batch` that turned `pre` into `post` with `changes`.
    pub fn new(id: u64, label: &str, batch: u64, pre: &Replica, post: &Replica, changes: &[Change]) -> Step {
        let (writes, objs) = capture(pre, post, changes, false);
        Step {
            id,
            label: label.to_string(),
            batch,
            confirmed: false,
            settled_forward: true,
            writes,
            objs,
            taken: BTreeSet::new(),
            taken_objs: BTreeSet::new(),
            in_flight: None,
        }
    }

    /// A batch of the step (its edit, an undo or a redo: `kind`) was applied again, now on top of
    /// `pre` (giving `post`): what it replaced is now taken from `pre` and what it wrote from
    /// `post`. The edit's objects become those it now creates and deletes; an undo or redo only
    /// updates the objects of the step.
    pub fn refresh(&mut self, pre: &Replica, post: &Replica, changes: &[Change], kind: BatchKind) {
        let (writes, objs) = capture(pre, post, changes, true);
        let (p, q) = if kind == BatchKind::Undo { (FWD, BACK) } else { (BACK, FWD) };
        for (t, [x, y]) in writes {
            if !self.taken.contains(&t)
                && let Some(s) = self.writes.get_mut(&t)
            {
                s[p] = x;
                s[q] = y;
            }
        }
        let oriented = objs.into_iter().map(|(id, [x, y])| {
            let mut s = [None, None];
            s[p] = x;
            s[q] = y;
            (id, s)
        });
        if kind == BatchKind::Edit {
            self.objs = oriented.collect();
        } else {
            for (id, s) in oriented {
                if let Some(e) = self.objs.get_mut(&id) {
                    *e = s;
                }
            }
        }
    }

    /// An undo or redo of the step (`changes`) goes out: until the server confirms it, others'
    /// batches are ordered before it.
    pub fn send(&mut self, changes: &[Change]) {
        self.confirmed = false;
        self.in_flight = Some((changes.iter().filter_map(Target::of).collect(), Touches::default()));
    }

    /// The server confirmed the step's batch of `kind`.
    pub fn settle(&mut self, kind: BatchKind) {
        self.confirmed = true;
        self.in_flight = None;
        self.settled_forward = kind != BatchKind::Undo;
    }

    /// Its undo or redo in flight was lost with the connection: it will be made again, so what
    /// others wrote meanwhile came after the step's last confirmed batch.
    pub fn lost(&mut self) {
        self.confirmed = true;
        if let Some((_, seen)) = self.in_flight.take() {
            self.taint(&seen, &BTreeSet::new());
        }
    }

    /// Someone else's batch (`touches`) was ordered after the step's last batch, or before its
    /// batch in flight: the targets it writes are theirs from now on, except those the batch in
    /// flight writes again after them.
    pub fn others_wrote(&mut self, touches: &Touches) {
        if self.confirmed {
            self.taint(touches, &BTreeSet::new());
        } else if let Some((mine, seen)) = self.in_flight.take() {
            self.taint(touches, &mine);
            let mut seen = seen;
            seen.absorb(touches);
            self.in_flight = Some((mine, seen));
        }
    }

    /// Leave the targets `touches` writes (but those in `except`) alone from now on.
    fn taint(&mut self, touches: &Touches, except: &BTreeSet<Target>) {
        for t in self.writes.keys() {
            if touches.hits(t) && !except.contains(t) {
                self.taken.insert(t.clone());
            }
        }
        for id in self.objs.keys() {
            if touches.objs.contains(id) {
                self.taken_objs.insert(*id);
            }
        }
    }

    /// The batches since this step are unknown (a reconnect brought a snapshot): every target
    /// whose value in `state` isn't the one the step's confirmed batch wrote was changed by others.
    pub fn verify(&mut self, state: &Replica) {
        let side = if self.settled_forward { FWD } else { BACK };
        for (t, v) in &self.writes {
            if !self.taken.contains(t) && (!has(state, t) || state.value(t) != v[side]) {
                self.taken.insert(t.clone());
            }
        }
    }

    /// The batch that takes `view` to this step's `side` (BACK: undo, FWD: redo): objects of that
    /// side created again (outermost first), the values of that side written back, then objects
    /// of the other side deleted. Leaves out targets others wrote since, objects that no longer
    /// fit (a parent gone) and created objects others have put objects into. Every change of the
    /// result applies (checked in order).
    pub fn toward(&self, side: usize, view: &Replica) -> Vec<Change> {
        let other = 1 - side;
        let mut work = view.clone();
        let mut out = Vec::new();
        // Objects to bring back, outermost first.
        let back: BTreeMap<Obj, &Change> = self
            .objs
            .iter()
            .filter(|(id, s)| s[other].is_none() && !self.taken_objs.contains(*id) && !view.exists(**id))
            .filter_map(|(id, s)| s[side].as_ref().map(|c| (*id, c)))
            .collect();
        let depth = |c: &Change| {
            let mut d = 0usize;
            let mut cur = container(c);
            while let Some(p) = cur {
                d += 1;
                if d > back.len() + 2 {
                    break;
                }
                cur = back.get(&p).and_then(|c| container(c));
            }
            d
        };
        let mut todo: Vec<(usize, Change)> = back.values().map(|c| (depth(c), (*c).clone())).collect();
        todo.sort_by_key(|(d, _)| *d);
        let mut todo: Vec<Change> = todo.into_iter().map(|(_, c)| c).collect();
        for (t, v) in &self.writes {
            if self.taken.contains(t) || !has(&work, t) {
                continue;
            }
            let want = v[side].as_ref();
            if work.value(t).as_ref() == want {
                continue;
            }
            todo.extend(t.write(want));
        }
        apply_all(&mut work, &mut out, todo);
        // Objects to remove: those that exist only on the other side, when nothing else is inside.
        let gone: BTreeSet<Obj> =
            self.objs.iter().filter(|(id, s)| s[side].is_none() && s[other].is_some() && !self.taken_objs.contains(*id)).map(|(id, _)| *id).collect();
        let mut stack: Vec<Obj> = gone.iter().copied().filter(|id| work.exists(*id) && work.up(*id).is_none_or(|p| !gone.contains(&p))).collect();
        let mut deletes = Vec::new();
        while let Some(id) = stack.pop() {
            if work.subtree(id).iter().all(|d| gone.contains(d)) {
                deletes.push(Change::Delete { obj: id });
            } else {
                stack.extend(work.children(id).into_iter().filter(|c| gone.contains(c)));
            }
        }
        apply_all(&mut work, &mut out, deletes);
        // Changes that apply one by one can still fail together (rare): keep only those that
        // apply in order.
        apply_kept(&mut view.clone(), &mut out);
        out
    }
}

/// Apply `changes` strictly; when they don't apply together, apply those that do, one by one in
/// order, and leave the rest out of `changes`. Returns how many were left out.
pub(crate) fn apply_kept(r: &mut Replica, changes: &mut Vec<Change>) -> usize {
    let mut all = r.clone();
    if all.apply(changes, Mode::Strict).is_ok() {
        *r = all;
        return 0;
    }
    let given = changes.len();
    let mut kept = Vec::with_capacity(given);
    for c in changes.drain(..) {
        let mut t = r.clone();
        if t.apply(std::slice::from_ref(&c), Mode::Strict).is_ok() {
            *r = t;
            kept.push(c);
        }
    }
    *changes = kept;
    given - changes.len()
}

/// Apply `todo` to `work` change by change, keeping in `out` those that apply; changes that don't
/// are retried while others still go in (a move back can depend on another move back).
fn apply_all(work: &mut Replica, out: &mut Vec<Change>, mut todo: Vec<Change>) {
    loop {
        let before = todo.len();
        let mut left = Vec::new();
        for c in todo {
            match work.apply(std::slice::from_ref(&c), Mode::Lenient) {
                Ok(a) if a.skipped == 0 => out.push(c),
                _ => left.push(c),
            }
        }
        if left.is_empty() || left.len() == before {
            return;
        }
        todo = left;
    }
}

/// What a batch from someone else wrote, for marking the steps it conflicts with.
#[derive(Clone, Debug, Default)]
pub(crate) struct Touches {
    fields: BTreeSet<(Obj, String)>,
    places: BTreeSet<Obj>,
    /// Objects created (or created again): all their properties are written.
    pub(crate) objs: BTreeSet<Obj>,
}

impl Touches {
    /// Add what `other` writes.
    pub fn absorb(&mut self, other: &Touches) {
        self.fields.extend(other.fields.iter().cloned());
        self.places.extend(other.places.iter().copied());
        self.objs.extend(other.objs.iter().copied());
    }

    pub fn of(changes: &[Change]) -> Touches {
        let mut t = Touches::default();
        for c in changes {
            match c {
                Change::Create { obj, .. } => {
                    t.objs.insert(*obj);
                }
                Change::Set { obj, prop, .. } | Change::Clear { obj, prop } => {
                    t.fields.insert((*obj, prop.clone()));
                }
                Change::Move { obj, .. } => {
                    t.places.insert(*obj);
                }
                Change::Delete { .. } => {}
            }
        }
        t
    }

    /// Whether these writes change `target`.
    pub fn hits(&self, target: &Target) -> bool {
        match target {
            Target::Field(o, p) => self.objs.contains(o) || self.fields.contains(&(*o, p.clone())),
            Target::Place(o) => self.objs.contains(o) || self.places.contains(o),
        }
    }

    /// Whether these writes create `obj`.
    pub fn creates(&self, obj: Obj) -> bool {
        self.objs.contains(&obj)
    }
}
