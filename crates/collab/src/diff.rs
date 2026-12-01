//! Diffing: the changes between a replica's presentation and an edited version of it.
//!
//! After FigCraft's `crates/collab/src/diff.rs` (MIT OR Apache-2.0); `keys_for`, `respace` and
//! `increasing_run` are its own. Slides and masters an edit didn't touch are the same `Arc`
//! before and after, so they are skipped without looking inside; the position table and the ids
//! in use are still copied whole (about 2 ms for one fill on a deck of 8,700 objects, measured by
//! `diff_cost_on_a_large_deck`).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use deckcraft_model::{Presentation, Shape};
use serde_json::{Map, Value};

use crate::Error;
use crate::change::{Change, Json, Obj, Owner};
use crate::frac::{self, KEY_RESPACE_LEN};
use crate::replica::{List, Replica, owner_shapes, same_deck, walk_shapes};

/// The result of [`diff`]: the changes, and the replica of the edited presentation (with the
/// position keys and entry ids the changes give it).
#[derive(Clone, Debug)]
pub struct Diff {
    /// One batch: field writes, creations (outermost first), moves, deletions. Empty when nothing
    /// synced changed.
    pub changes: Vec<Change>,
    /// The edited presentation as a replica: what applying `changes` to the original gives.
    pub replica: Replica,
}

/// The changes that turn `from`'s presentation into `to` (an edited version of it, e.g. after a
/// command), at property granularity. Objects that were added, moved or reordered get new
/// position keys; their siblings keep theirs. New comments, animations and sections get ids from
/// `to`'s id space (`Presentation::id_space`); an entry keeps its id when the same value is still
/// there (so a reorder is a move), and otherwise entries left over on both sides are paired in
/// order (an edited comment stays itself).
pub fn diff(from: &Replica, to: &Arc<Presentation>) -> Result<Diff, Error> {
    let (a, b) = (from.document(), &**to);
    let (holders, old_holders) = holders(from, a, b);
    let top = top_lists(a, b);
    let top_media = top.contains(&List::Media);
    // Entry ids first: the edited presentation's lists of objects follow from them.
    let ids = entry_ids(from, b, &holders, top.contains(&List::Sections));
    let out = Replica::from_parts(to.clone(), from.positions().clone(), ids, from);
    // The lists to look at, in the edited presentation and in `from`.
    let mut lists = top.clone();
    let mut old_lists = top;
    for h in &holders {
        lists.extend(holder_lists(&out, *h));
    }
    for h in &old_holders {
        old_lists.extend(holder_lists(from, *h));
    }
    let (remade, forced) = remade(from, &out, &lists);
    let mut placed = place(from, &out, &lists, &forced)?;
    let removed = removed(from, &out, &old_lists, &mut placed.pos);
    let mut out = Replica::from_parts(to.clone(), std::mem::take(&mut placed.pos), out.entry_ids().clone(), from);
    if top_media {
        // New pictures: their hashes noted and their bytes kept (to upload before the batch goes).
        out.adopt_media();
    }
    let changes = emit(from, &out, &holders, placed, &remade, &removed)?;
    Ok(Diff { changes, replica: out })
}

/// What to look inside: masters (with their layouts) and slides that aren't shared with `from`
/// (new or edited); and their counterparts in `from`, with the layouts of those masters there.
fn holders(from: &Replica, a: &Presentation, b: &Presentation) -> (Vec<Obj>, Vec<Obj>) {
    let mut holders: Vec<Obj> = Vec::new();
    for m in &b.masters {
        if !a.masters.iter().any(|x| Arc::ptr_eq(x, m)) {
            holders.push(Obj::Master(m.id.0));
            holders.extend(m.layouts.iter().map(|l| Obj::Layout(l.id.0)));
        }
    }
    for s in &b.slides {
        if !a.slides.iter().any(|x| Arc::ptr_eq(x, s)) {
            holders.push(Obj::Slide(s.id.0));
        }
    }
    let mut old: Vec<Obj> = holders.iter().copied().filter(|h| from.exists(*h)).collect();
    for m in a.masters.iter().filter(|m| holders.contains(&Obj::Master(m.id.0))) {
        for l in m.layouts.iter().map(|l| Obj::Layout(l.id.0)) {
            if !old.contains(&l) {
                old.push(l);
            }
        }
    }
    (holders, old)
}

/// The deck's own lists that changed.
fn top_lists(a: &Presentation, b: &Presentation) -> Vec<List> {
    fn shared<T>(x: &[Arc<T>], y: &[Arc<T>]) -> bool {
        x.len() == y.len() && x.iter().zip(y).all(|(p, q)| Arc::ptr_eq(p, q))
    }
    let media_same =
        a.media.len() == b.media.len() && a.media.iter().zip(&b.media).all(|(x, y)| x.id == y.id && Arc::ptr_eq(&x.data, &y.data) && x == y);
    let mut out = Vec::new();
    if !shared(&a.masters, &b.masters) {
        out.push(List::Masters);
    }
    if !shared(&a.slides, &b.slides) {
        out.push(List::Slides);
    }
    if a.sections != b.sections {
        out.push(List::Sections);
    }
    if !media_same {
        out.push(List::Media);
    }
    out
}

/// The entry ids of the edited presentation.
fn entry_ids(from: &Replica, b: &Presentation, holders: &[Obj], sections: bool) -> BTreeMap<List, Vec<u32>> {
    let a = from.document();
    let mut ids = from.entry_ids().clone();
    let mut alloc = Alloc { space: &b.id_space, taken: BTreeSet::new() };
    from.each_id(&mut |i| {
        alloc.taken.insert(i);
    });
    for s in a.slides.iter().filter(|s| !b.slides.iter().any(|x| x.id == s.id)) {
        ids.remove(&List::Comments(s.id.0));
        ids.remove(&List::Anims(s.id.0));
    }
    let olds = |l: List| from.entry_ids().get(&l).cloned().unwrap_or_default();
    for h in holders {
        let Obj::Slide(s) = *h else { continue };
        let Some(new) = b.slides.iter().find(|x| x.id.0 == s) else { continue };
        let old = a.slides.iter().find(|x| x.id.0 == s);
        let c = align(&olds(List::Comments(s)), old.map_or(&[][..], |x| &x.comments), &new.comments, &mut alloc);
        let n = align(&olds(List::Anims(s)), old.map_or(&[][..], |x| &x.animations), &new.animations, &mut alloc);
        set_ids(&mut ids, List::Comments(s), c);
        set_ids(&mut ids, List::Anims(s), n);
    }
    if sections {
        set_ids(&mut ids, List::Sections, align(&olds(List::Sections), &a.sections, &b.sections, &mut alloc));
    }
    ids
}

/// Shapes that became a group or stopped being one are made again, with what was inside them
/// (the second set: what is made again).
fn remade(from: &Replica, out: &Replica, lists: &[List]) -> (BTreeSet<Obj>, BTreeSet<Obj>) {
    let mut remade: BTreeSet<Obj> = BTreeSet::new();
    for l in lists.iter().filter(|l| matches!(l, List::Shapes(..))) {
        for o in out.list_objs(*l).unwrap_or_default() {
            if from.exists(o) && is_group(out, o) != is_group(from, o) {
                remade.insert(o);
            }
        }
    }
    let mut forced: BTreeSet<Obj> = BTreeSet::new();
    for r in &remade {
        forced.extend(from.subtree(*r).into_iter().filter(|d| out.exists(*d)));
    }
    (remade, forced)
}

/// The edited presentation's keys, and what was added, moved and kept.
struct Placed {
    added: Vec<Obj>,
    moved: Vec<Obj>,
    kept: Vec<Obj>,
    pos: crate::replica::Positions,
}

fn place(from: &Replica, out: &Replica, lists: &[List], forced: &BTreeSet<Obj>) -> Result<Placed, Error> {
    let mut p = Placed { added: Vec::new(), moved: Vec::new(), kept: Vec::new(), pos: out.positions().clone() };
    for l in lists {
        let objs = out.list_objs(*l).unwrap_or_default();
        // An object keeps its key only if it was in the same list before.
        let old = |o: Obj| {
            let parent = from.parent(o).filter(|_| !forced.contains(&o))?;
            (List::of(o, parent) == Some(*l)).then(|| from.key(o)).flatten()
        };
        let olds: Vec<Option<&str>> = objs.iter().map(|o| old(*o)).collect();
        let rekeyed = keys_for(&objs, &olds)?;
        let changed: BTreeSet<Obj> = rekeyed.iter().map(|(o, _)| *o).collect();
        p.pos.extend(rekeyed);
        for o in objs {
            if !from.exists(o) || forced.contains(&o) {
                p.added.push(o);
            } else {
                p.kept.push(o);
                if changed.contains(&o) {
                    p.moved.push(o);
                }
            }
        }
    }
    Ok(p)
}

/// What is gone: objects of the lists looked at in `from` that no longer exist. Their keys (and
/// those of everything inside them that is gone too) leave `pos`.
fn removed(from: &Replica, out: &Replica, old_lists: &[List], pos: &mut crate::replica::Positions) -> BTreeSet<Obj> {
    let mut removed: BTreeSet<Obj> = BTreeSet::new();
    for l in old_lists {
        removed.extend(from.list_objs(*l).unwrap_or_default().into_iter().filter(|o| !out.exists(*o)));
    }
    for o in &removed {
        for d in from.subtree(*o) {
            if !out.exists(d) {
                pos.remove(&d);
            }
        }
    }
    removed
}

/// The batch: field writes, objects made again deleted, creations (outermost first), moves
/// (outermost first, so nothing moves inside what is still inside it), deletions (outermost
/// only).
fn emit(
    from: &Replica,
    out: &Replica,
    holders: &[Obj],
    mut p: Placed,
    remade: &BTreeSet<Obj>,
    removed: &BTreeSet<Obj>,
) -> Result<Vec<Change>, Error> {
    let mut changes = Vec::new();
    if !same_deck(from.document(), out.document()) {
        fields_diff(Obj::Deck, from.fields(Obj::Deck), out.fields(Obj::Deck), &mut changes);
    }
    for h in holders.iter().filter(|h| from.exists(**h) && !remade.contains(*h)) {
        fields_diff(*h, from.fields(*h), out.fields(*h), &mut changes);
    }
    // Slides, masters and layouts that changed are holders (above); the rest are shared.
    for o in p.kept.iter().filter(|o| !matches!(o, Obj::Slide(_) | Obj::Master(_) | Obj::Layout(_))) {
        if differs(from, out, *o) {
            fields_diff(*o, from.fields(*o), out.fields(*o), &mut changes);
        }
    }
    changes.extend(remade.iter().map(|r| Change::Delete { obj: *r }));
    let depth = |o: Obj| std::iter::successors(out.up(o), |x| out.up(*x)).take(4 * crate::replica::MAX_DEPTH).count();
    p.added.sort_by_cached_key(|o| depth(*o));
    for o in &p.added {
        changes.push(out.create_change(*o).ok_or_else(|| Error::Invalid(format!("{o:?} can't be created")))?);
    }
    p.moved.sort_by_cached_key(|o| depth(*o));
    for o in p.moved {
        if let (Some(parent), Some(k)) = (out.parent(o), out.key(o)) {
            changes.push(Change::Move { obj: o, parent, pos: k.to_string() });
        }
    }
    for o in removed {
        if from.up(*o).is_none_or(|x| !removed.contains(&x)) && !remade.contains(o) {
            changes.push(Change::Delete { obj: *o });
        }
    }
    Ok(changes)
}

/// Allocates entry ids: from the client's id space, or (outside one) above every id in use.
struct Alloc<'a> {
    space: &'a deckcraft_model::IdSpace,
    taken: BTreeSet<u32>,
}

impl Alloc<'_> {
    fn next(&mut self) -> u32 {
        let id = self.space.alloc().unwrap_or_else(|| self.taken.last().map_or(1, |m| m.saturating_add(1)));
        self.taken.insert(id);
        id
    }
}

fn set_ids(ids: &mut BTreeMap<List, Vec<u32>>, l: List, v: Vec<u32>) {
    if v.is_empty() {
        ids.remove(&l);
    } else {
        ids.insert(l, v);
    }
}

/// Ids for the entries `new`, given `old` with ids `old_ids`: an equal entry keeps its id (the
/// first one not taken yet, so a reorder is a move), then the rest are paired in order (an edited
/// entry keeps its id), then the new ones get new ids.
fn align<T: PartialEq>(old_ids: &[u32], old: &[T], new: &[T], alloc: &mut Alloc) -> Vec<u32> {
    let mut used = vec![false; old.len()];
    let mut out: Vec<Option<u32>> = vec![None; new.len()];
    // Quadratic in the list's length: comments, animations and sections are short lists, and
    // past this the pairing in order alone is used.
    if old.len().saturating_mul(new.len()) <= 1 << 20 {
        for (j, n) in new.iter().enumerate() {
            if let Some(i) = (0..old.len()).find(|i| !used[*i] && old.get(*i) == Some(n)) {
                used[i] = true;
                out[j] = old_ids.get(i).copied();
            }
        }
    }
    let mut rest = (0..old.len()).filter(|i| !used[*i]);
    for slot in out.iter_mut().filter(|s| s.is_none()) {
        match rest.next().and_then(|i| old_ids.get(i)) {
            Some(id) => *slot = Some(*id),
            None => break,
        }
    }
    out.into_iter().map(|s| s.unwrap_or_else(|| alloc.next())).collect()
}

/// The lists inside holder `h` (a master, layout or slide) in `r`, its groups' included.
fn holder_lists(r: &Replica, h: Obj) -> Vec<List> {
    let (owner, mut out) = match h {
        Obj::Master(m) => (Owner::Master(m), vec![List::Layouts(m)]),
        Obj::Layout(l) => (Owner::Layout(l), vec![]),
        Obj::Slide(s) => (Owner::Slide(s), vec![List::Comments(s), List::Anims(s)]),
        _ => return vec![],
    };
    if !r.exists(h) {
        return vec![];
    }
    out.push(List::Shapes(owner, None));
    if let Some(sh) = owner_shapes(r.document(), owner) {
        walk_shapes(sh, None, 0, &mut |s: &Shape, _| {
            if matches!(s.kind, deckcraft_model::ShapeKind::Group { .. }) {
                out.push(List::Shapes(owner, Some(s.id.0)));
            }
        });
    }
    out
}

fn is_group(r: &Replica, o: Obj) -> bool {
    shape(r, o).is_some_and(|s| matches!(s.kind, deckcraft_model::ShapeKind::Group { .. }))
}

fn shape(r: &Replica, o: Obj) -> Option<&Shape> {
    let Obj::Shape(owner, id) = o else { return None };
    crate::replica::locate(owner_shapes(r.document(), owner)?, id, None, 0).map(|(_, s)| s)
}

/// Whether `o`'s synced fields may differ (a cheap check first: shapes compare as values).
fn differs(a: &Replica, b: &Replica, o: Obj) -> bool {
    if let Obj::Media(id) = o {
        let find = |r: &Replica| r.document().media.iter().find(|m| m.id.0 == id).cloned();
        return match (find(a), find(b)) {
            (Some(x), Some(y)) => !Arc::ptr_eq(&x.data, &y.data) || x != y,
            _ => true,
        };
    }
    match (shape(a, o), shape(b, o)) {
        (Some(x), Some(y)) => x != y && crate::replica::shape_fields(x) != crate::replica::shape_fields(y),
        _ => a.fields(o) != b.fields(o),
    }
}

/// A write per field that differs (`Clear`: absent). A group's box and its child space are
/// written together: they mean something only as a pair.
fn fields_diff(obj: Obj, a: Option<Map<String, Value>>, b: Option<Map<String, Value>>, out: &mut Vec<Change>) {
    let (Some(a), Some(b)) = (a, b) else { return };
    let mut keys: Vec<&String> = a.keys().chain(b.keys()).collect();
    keys.sort();
    keys.dedup();
    let group = b.get("kind").and_then(|k| k.get("type")).and_then(Value::as_str) == Some("group");
    let paired = group && ["xfrm", "kind"].iter().any(|k| a.get(*k) != b.get(*k));
    for k in keys {
        if a.get(k) == b.get(k) && !(paired && (k == "xfrm" || k == "kind")) {
            continue;
        }
        out.push(match b.get(k) {
            Some(v) => Change::Set { obj, prop: k.clone(), value: Json(v.clone()) },
            None => Change::Clear { obj, prop: k.clone() },
        });
    }
}

/// New keys for the objects `objs` (in their new order) whose `old` key no longer fits: the
/// longest run of old places that is still increasing is kept, the rest get keys between their
/// kept neighbours. Falls back to re-spacing every object when keys would get long, or when a gap
/// lies between two equal keys (left by simultaneous inserts). (FigCraft's, but for the ties:
/// lists are ordered by key and then object, so equal keys in object order are in order.)
fn keys_for(objs: &[Obj], olds: &[Option<&str>]) -> Result<Vec<(Obj, String)>, Error> {
    let places: Vec<Option<(&str, Obj)>> = objs.iter().zip(olds).map(|(o, k)| k.map(|k| (k, *o))).collect();
    let kept = increasing_run(&places);
    let mut out = Vec::new();
    let mut i = 0;
    let mut prev: Option<&str> = None;
    while i < objs.len() {
        if kept.get(i).copied().unwrap_or(false) {
            prev = olds.get(i).copied().flatten();
            i += 1;
            continue;
        }
        let start = i;
        while i < objs.len() && !kept.get(i).copied().unwrap_or(false) {
            i += 1;
        }
        let next = if i < objs.len() { olds.get(i).copied().flatten() } else { None };
        if let (Some(p), Some(n)) = (prev, next)
            && p >= n
        {
            return respace(objs, olds);
        }
        let keys = frac::n_between(prev, next, i - start).map_err(|e| Error::Invalid(e.to_string()))?;
        if keys.iter().any(|k| k.len() > KEY_RESPACE_LEN) {
            return respace(objs, olds);
        }
        out.extend(objs.get(start..i).unwrap_or_default().iter().copied().zip(keys));
    }
    // An object whose new key is the one it had hasn't moved: no change for it.
    let old: BTreeMap<Obj, Option<&str>> = objs.iter().copied().zip(olds.iter().copied()).collect();
    out.retain(|(o, k)| old.get(o).copied().flatten() != Some(k.as_str()));
    Ok(out)
}

/// Fresh, short keys for every object (those whose key changes).
fn respace(objs: &[Obj], olds: &[Option<&str>]) -> Result<Vec<(Obj, String)>, Error> {
    let keys = frac::n_between(None, None, objs.len()).map_err(|e| Error::Invalid(e.to_string()))?;
    Ok(objs.iter().zip(olds).zip(keys).filter(|((_, o), k)| **o != Some(k.as_str())).map(|((c, _), k)| (*c, k)).collect())
}

/// Which entries form a longest strictly increasing subsequence of the present places.
fn increasing_run<T: PartialOrd + Copy>(keys: &[Option<T>]) -> Vec<bool> {
    // Patience sorting: `tails[l]` is the index ending the best run of length l + 1.
    let mut tails: Vec<usize> = Vec::new();
    let mut prev: Vec<Option<usize>> = vec![None; keys.len()];
    for (i, k) in keys.iter().enumerate() {
        let Some(k) = k else { continue };
        let at = tails.partition_point(|t| keys.get(*t).copied().flatten().is_some_and(|tk| tk < *k));
        if let Some(p) = prev.get_mut(i) {
            *p = at.checked_sub(1).and_then(|b| tails.get(b)).copied();
        }
        match tails.get_mut(at) {
            Some(t) => *t = i,
            None => tails.push(i),
        }
    }
    let mut kept = vec![false; keys.len()];
    let mut cur = tails.last().copied();
    while let Some(i) = cur {
        if let Some(k) = kept.get_mut(i) {
            *k = true;
        }
        cur = prev.get(i).copied().flatten();
    }
    kept
}
