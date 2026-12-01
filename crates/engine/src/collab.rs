//! Live editing: the active presentation joined to a session server that orders everyone's
//! batches (`deckcraft_collab`). The host moves the messages, over whatever transport: it hands
//! what arrives to [`Session::collab_receive_msg`] (or the binary or JSON forms) and sends what
//! [`Session::collab_sync_msgs`] returns.
//!
//! - Local edits, however they happen (commands, pointer gestures, typing), are found by
//!   comparing the document with the session's view once they are finished
//!   ([`Session::collab_sync_msgs`]); nothing in the command path changes.
//! - The first welcome replaces the document with the session's; someone else's batch replaces
//!   it without an undo step of the user's. Both wait while a pointer gesture or an input method
//!   composition is under way.
//! - In a session, `edit.undo` / `edit.redo` undo the user's own steps
//!   ([`deckcraft_collab::Client::undo`]), unless the host asked for the engine's own snapshot
//!   undo (to show what that does to others' edits).
//! - Derived data (group boxes, connector ends) is recomputed by the author only
//!   ([`EngineRecompute`]), when the server ordered someone else's batch before theirs.
//! - A dropped connection keeps the user editing: [`Session::collab_disconnect`], then
//!   [`Session::collab_reconnect`] queues the hello that resumes, and the edits made meanwhile go
//!   out after the welcome.
//! - Presence ([`Session::collab_presence`]): the slide shown, the selected shapes and the text
//!   caret, with the pointer and the part of the slide in view the host reports
//!   ([`Session::collab_set_pointer`], [`Session::collab_set_view`]); others' arrive beside the
//!   batches ([`Live::presence`], applied at once, even mid-gesture). `collab.follow` goes to
//!   someone's slide as they move ([`Session::collab_follow_view`] is the view a host shows); going
//!   to another slide yourself stops it. After FigCraft's `engine::live` presence (MIT OR
//!   Apache-2.0).

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;

pub use deckcraft_collab::{ClientMsg, EditingText, Hello, Person, Presence, ServerMsg};

use deckcraft_collab::{Client, MediaBytes, Notice, Obj, Owner, Recompute, media, message};
use deckcraft_model::{Presentation, Shape, ShapeKind, SlideId, Xfrm};
use serde_json::{Value, json};

use crate::{DocState, Result, Selection, Session, clamp_selection};

/// The most bytes a message from the server may have.
const MAX_MESSAGE: usize = 64 << 20;

/// The live session of the active document.
#[derive(Debug)]
pub struct Live {
    /// `None` until the server's welcome.
    pub client: Option<Client>,
    /// The document's uid in the session.
    uid: u64,
    /// What the connection says first (and again, with a resume, on reconnecting).
    hello: Hello,
    inbox: VecDeque<ServerMsg>,
    outbox: Vec<ClientMsg>,
    /// Keep the engine's snapshot undo in the session (to show what it does to others' edits).
    pub snapshot_undo: bool,
    /// Remote batches applied, and messages that couldn't be read.
    pub applied: u64,
    pub unreadable: u64,
    /// Why the connection can't go on (a protocol error): the host should join again.
    pub broken: Option<String>,
    /// Things to tell the user (refused edits…), until the host takes them.
    pub notices: Vec<String>,
    /// The pictures' (and other media's) bytes at hand, by content hash: what the host uploads
    /// before sending a batch that uses them, and where what it fetches goes.
    pub media: MediaBytes,
    /// Who is in the session (the server's last word on it).
    pub people: Vec<Person>,
    /// Where the others are (their latest presence), by client id: people in the session only.
    pub presence: BTreeMap<u32, Presence>,
    /// The pointer over the slide shown, in slide coordinates (the host reports it).
    pointer: Option<(f64, f64)>,
    /// The part of the slide in view, `(x, y, width, height)` (the host reports it).
    view: Option<(f64, f64, f64, f64)>,
    /// Following someone: their client id, and the slide this session last went to for them.
    follow: Option<(u32, Option<SlideId>)>,
    /// Media whose bytes arrived during a gesture: the slides showing them are drawn again once
    /// it ends.
    redraw: Vec<u32>,
}

/// The engine's derived data, recomputed over what a batch touched: the box of every group
/// whose children changed (it follows its children, as `refit_groups` keeps it in single-user
/// editing) and the ends of connectors on the slides touched.
pub struct EngineRecompute;

impl Recompute for EngineRecompute {
    fn recompute(&self, doc: &mut Presentation, _before: &Presentation, touched: &BTreeSet<Obj>) {
        let mut slides: BTreeSet<u32> = BTreeSet::new();
        let mut owners: BTreeSet<Owner> = BTreeSet::new();
        for o in touched {
            match o {
                Obj::Slide(s) => {
                    slides.insert(*s);
                }
                Obj::Shape(owner, _) => {
                    owners.insert(*owner);
                    if let Owner::Slide(s) = owner {
                        slides.insert(*s);
                    }
                }
                _ => {}
            }
        }
        for owner in owners {
            let ids: BTreeSet<u32> =
                touched.iter().filter_map(|o| matches!(o, Obj::Shape(w, _) if *w == owner).then(|| o.own_id()).flatten()).collect();
            // Worked on a copy, written back only when something changed: an unchanged slide
            // stays shared, so the follow-up's diff doesn't look inside it.
            let Some(mut list) = owner_shapes(doc, owner).cloned() else { continue };
            if has_empty_group(&list, 0) {
                drop_empty_groups(&mut list, 0);
            }
            refit_touched(&mut list, &ids, 0);
            if owner_shapes(doc, owner).is_some_and(|l| *l != list)
                && let Some(l) = owner_shapes_mut(doc, owner)
            {
                *l = list;
            }
        }
        for s in slides {
            let Some(i) = doc.slide_index(deckcraft_model::SlideId(s)) else { continue };
            crate::connect::reroute(doc, &Selection { slide: i, ..Default::default() });
            drop_orphan_animations(doc, i);
        }
        if touched.iter().any(|o| matches!(o, Obj::Slide(_) | Obj::Section(_))) {
            fix_sections(doc);
        }
    }
}

/// Whether a group in `list` was left with nothing inside (two people deleting its last shapes
/// at once).
fn has_empty_group(list: &[Shape], depth: usize) -> bool {
    depth <= crate::cmd::arrange::MAX_GROUP_DEPTH * 2
        && list.iter().any(|s| match &s.kind {
            ShapeKind::Group { children, .. } => (children.is_empty() && s.diagram.is_none()) || has_empty_group(children, depth + 1),
            _ => false,
        })
}

/// Remove groups left empty, as deleting a group's last shapes does.
fn drop_empty_groups(list: &mut Vec<Shape>, depth: usize) {
    if depth > crate::cmd::arrange::MAX_GROUP_DEPTH * 2 {
        return;
    }
    for s in list.iter_mut() {
        if let ShapeKind::Group { children, .. } = &mut s.kind {
            drop_empty_groups(children, depth + 1);
        }
    }
    list.retain(|s| !matches!(&s.kind, ShapeKind::Group { children, .. } if children.is_empty() && s.diagram.is_none()));
}

/// Animations of shapes no longer on slide `i` go, and effects triggered by one fall back to the
/// main sequence (as deleting the shape does).
fn drop_orphan_animations(doc: &mut Presentation, i: usize) {
    let Some(sl) = doc.slides.get(i) else { return };
    let here = |id: deckcraft_model::ShapeId| sl.shape(id).is_some();
    if sl.animations.iter().all(|a| here(a.shape) && a.trigger.is_none_or(here)) {
        return;
    }
    let Some(sl) = doc.slides.get_mut(i) else { return };
    let sl = Arc::make_mut(sl);
    let mut ids = BTreeSet::new();
    deckcraft_model::walk(&sl.shapes, &mut |s, _| {
        ids.insert(s.id.0);
    });
    sl.animations.retain(|a| ids.contains(&a.shape.0));
    for a in sl.animations.iter_mut().filter(|a| a.trigger.is_some_and(|t| !ids.contains(&t.0))) {
        a.trigger = None;
    }
}

/// Sections stay in step with the slides (as the editor keeps them): every slide in one section,
/// in deck order, a slide no section holds joining the section of the slide before it.
fn fix_sections(doc: &mut Presentation) {
    if doc.sections.is_empty() {
        return;
    }
    let order: std::collections::HashMap<deckcraft_model::SlideId, usize> = doc.slides.iter().enumerate().map(|(i, s)| (s.id, i)).collect();
    let mut sections = doc.sections.clone();
    let mut seen = std::collections::HashSet::new();
    for sec in &mut sections {
        sec.slides.retain(|id| order.contains_key(id) && seen.insert(*id));
    }
    for (i, s) in doc.slides.iter().enumerate() {
        if seen.contains(&s.id) {
            continue;
        }
        let before = i.checked_sub(1).and_then(|j| doc.slides.get(j)).map(|x| x.id);
        let at = before.and_then(|b| sections.iter().position(|x| x.slides.contains(&b))).unwrap_or(0);
        if let Some(sec) = sections.get_mut(at) {
            sec.slides.push(s.id);
        }
    }
    for sec in &mut sections {
        sec.slides.sort_by_key(|id| order.get(id).copied().unwrap_or(usize::MAX));
    }
    if sections != doc.sections {
        doc.sections = sections;
    }
}

fn owner_shapes(doc: &Presentation, o: Owner) -> Option<&Vec<Shape>> {
    match o {
        Owner::Slide(s) => doc.slides.iter().find(|x| x.id.0 == s).map(|x| &x.shapes),
        Owner::Master(m) => doc.masters.iter().find(|x| x.id.0 == m).map(|x| &x.shapes),
        Owner::Layout(l) => doc.masters.iter().find_map(|m| m.layouts.iter().find(|y| y.id.0 == l)).map(|y| &y.shapes),
    }
}

fn owner_shapes_mut(doc: &mut Presentation, o: Owner) -> Option<&mut Vec<Shape>> {
    match o {
        Owner::Slide(s) => doc.slides.iter_mut().find(|x| x.id.0 == s).map(|x| &mut Arc::make_mut(x).shapes),
        Owner::Master(m) => doc.masters.iter_mut().find(|x| x.id.0 == m).map(|x| &mut Arc::make_mut(x).shapes),
        Owner::Layout(l) => {
            let m = doc.masters.iter().position(|x| x.layouts.iter().any(|y| y.id.0 == l))?;
            Arc::make_mut(doc.masters.get_mut(m)?).layouts.iter_mut().find(|y| y.id.0 == l).map(|y| &mut y.shapes)
        }
    }
}

/// Refit, innermost first, the groups in `list` that were touched or hold something touched.
/// Returns whether anything in `list` was touched.
fn refit_touched(list: &mut [Shape], touched: &BTreeSet<u32>, depth: usize) -> bool {
    if depth > crate::cmd::arrange::MAX_GROUP_DEPTH * 2 {
        return false;
    }
    let mut any = false;
    for sh in list.iter_mut() {
        let mut hit = touched.contains(&sh.id.0);
        if let ShapeKind::Group { children, .. } = &mut sh.kind {
            let inside = refit_touched(children, touched, depth + 1);
            if (inside || hit) && sh.diagram.is_none() {
                refit_group(sh);
            }
            hit |= inside;
        }
        any |= hit;
    }
    any
}

/// A group's box and child space around its children, keeping them where they are on the slide.
fn refit_group(sh: &mut Shape) {
    let Some(group) = sh.xfrm else { return };
    let ShapeKind::Group { children, child } = &mut sh.kind else { return };
    let xs: Vec<Xfrm> = children.iter().filter_map(|c| c.xfrm).collect();
    let Some(u) = crate::cmd::arrange::union_bounds(&xs) else { return };
    if ![u.x0, u.y0, u.x1, u.y1].iter().all(|v| v.is_finite()) {
        return;
    }
    let union = Xfrm::new(u.x0, u.y0, u.width(), u.height());
    let same = [(union.x, child.x), (union.y, child.y), (union.w, child.w), (union.h, child.h)].iter().all(|(a, b)| (a - b).abs() < 1e-6);
    if same {
        return;
    }
    let placed = crate::cmd::arrange::child_to_parent(&group, child, &union);
    *child = union;
    sh.xfrm = Some(Xfrm { x: placed.x, y: placed.y, w: placed.w, h: placed.h, rot: group.rot, flip_h: group.flip_h, flip_v: group.flip_v });
}

impl Session {
    /// Join the active document to a live session: the host connects and sends the hello that
    /// the next [`Session::collab_sync_msgs`] returns, then passes the server's messages in.
    pub fn collab_begin(&mut self, hello: Hello, snapshot_undo: bool) -> Result<()> {
        let st = self.doc()?;
        let uid = st.uid;
        // The pictures already here needn't be fetched again.
        let media = MediaBytes::new();
        for m in st.doc.media.iter().filter(|m| !m.data.is_empty()) {
            media.insert(&media::hash(&m.data), m.data.clone());
        }
        self.collab = Some(Box::new(Live {
            client: None,
            uid,
            outbox: vec![ClientMsg::Hello(hello.clone())],
            hello,
            inbox: VecDeque::new(),
            snapshot_undo,
            applied: 0,
            unreadable: 0,
            broken: None,
            notices: vec![],
            media,
            people: vec![],
            presence: BTreeMap::new(),
            pointer: None,
            view: None,
            follow: None,
            redraw: vec![],
        }));
        Ok(())
    }

    /// Leave the session: the document stays as it is and allocates ids from its own counter
    /// again; undo starts over with the engine's own history.
    pub fn collab_end(&mut self) {
        let Some(live) = self.collab.take() else { return };
        if let Some(st) = self.docs.iter_mut().find(|d| d.uid == live.uid) {
            Arc::make_mut(&mut st.doc).set_id_space(None);
            st.history = crate::History { limit: st.history.limit, byte_limit: st.history.byte_limit, ..Default::default() };
        }
    }

    pub fn collab(&self) -> Option<&Live> {
        self.collab.as_deref()
    }

    /// A message from the server. Applied by the next [`Session::collab_sync_msgs`].
    pub fn collab_receive_msg(&mut self, msg: ServerMsg) {
        if let Some(live) = self.collab.as_deref_mut() {
            match msg {
                ServerMsg::People { people } => {
                    live.presence.retain(|id, _| people.iter().any(|p| p.id == *id));
                    if live.follow.is_some_and(|(id, _)| !people.iter().any(|p| p.id == id)) {
                        live.follow = None;
                    }
                    live.people = people;
                }
                // Presence isn't the document's: it applies at once, gesture or not.
                ServerMsg::Presence { client_id, presence } => {
                    if live.client.as_ref().is_none_or(|c| c.id() != client_id) {
                        live.presence.insert(client_id, presence.clean());
                    }
                }
                msg => live.inbox.push_back(msg),
            }
        }
    }

    /// A message from the server in the binary form.
    pub fn collab_receive_bytes(&mut self, bytes: &[u8]) {
        match message::decode::<ServerMsg>(bytes, MAX_MESSAGE) {
            Ok(m) => self.collab_receive_msg(m),
            Err(e) => self.unreadable(&e.to_string()),
        }
    }

    /// A message from the server in the JSON form.
    pub fn collab_receive(&mut self, text: &str) {
        match message::decode_json::<ServerMsg>(text, MAX_MESSAGE) {
            Ok(m) => self.collab_receive_msg(m),
            Err(e) => self.unreadable(&e.to_string()),
        }
    }

    fn unreadable(&mut self, e: &str) {
        if let Some(live) = self.collab.as_deref_mut() {
            live.unreadable += 1;
            log::warn!("collab: unreadable message: {e}");
        }
    }

    fn live_doc(&mut self) -> Option<(&mut Live, &mut DocState)> {
        let live = self.collab.as_deref_mut()?;
        let st = self.docs.iter_mut().find(|d| d.uid == live.uid)?;
        Some((live, st))
    }

    /// Send the user's finished edits and apply what arrived. Returns the messages to send.
    pub fn collab_sync_msgs(&mut self) -> Vec<ClientMsg> {
        let busy = self.live_doc().is_none_or(|(_, st)| st.interaction.is_some() || st.composition.is_some());
        if !busy {
            self.collab_capture();
            while let Some(msg) = self.collab.as_deref_mut().and_then(|l| l.inbox.pop_front()) {
                self.collab_apply(msg);
            }
            self.collab_redraw();
            self.collab_capture();
            self.collab_follow_step();
        }
        self.collab.as_deref_mut().map(|l| std::mem::take(&mut l.outbox)).unwrap_or_default()
    }

    /// Draw again the slides showing pictures whose bytes arrived during a gesture.
    fn collab_redraw(&mut self) {
        let Some((live, st)) = self.live_doc() else { return };
        if live.redraw.is_empty() {
            return;
        }
        let ids = std::mem::take(&mut live.redraw);
        let Some(c) = live.client.as_ref() else { return };
        let view = with_new_holders(c.document(), &ids);
        set_view(st, view);
    }

    /// The pointer is over the slide shown at `at` (slide coordinates), or not over it.
    pub fn collab_set_pointer(&mut self, at: Option<(f64, f64)>) {
        if let Some(live) = self.collab.as_deref_mut() {
            live.pointer = at;
        }
    }

    /// The part of the slide shown that is in view, `(x, y, width, height)` in slide coordinates.
    pub fn collab_set_view(&mut self, view: Option<(f64, f64, f64, f64)>) {
        if let Some(live) = self.collab.as_deref_mut() {
            live.view = view;
        }
    }

    /// Where this participant is, for the others: `None` before the welcome. With another
    /// document in front, or off the slides (a master, the sorter), only that it is in the session.
    pub fn collab_presence(&self) -> Option<Presence> {
        let live = self.collab.as_deref()?;
        live.client.as_ref()?;
        let st = self.active().filter(|d| d.uid == live.uid);
        let Some(st) = st.filter(|st| st.selection.target == crate::Target::Slides) else { return Some(Presence::default()) };
        let Some(slide) = st.doc.slides.get(st.selection.slide) else { return Some(Presence::default()) };
        let n = |v: usize| u32::try_from(v).unwrap_or(u32::MAX);
        let text = st.selection.text.as_ref().filter(|t| !t.notes).map(|t| EditingText {
            shape: t.shape.0,
            cell: t.cell.map(|(r, c)| (n(r), n(c))),
            anchor: (n(t.anchor.0), n(t.anchor.1)),
            caret: (n(t.caret.0), n(t.caret.1)),
        });
        Some(
            Presence {
                slide: Some(slide.id.0),
                pointer: live.pointer,
                selection: st.selection.shapes.iter().map(|s| s.0).collect(),
                view: live.view,
                text,
            }
            .clean(),
        )
    }

    /// Follow person `who` (their client id; `None`: stop): this session goes to their slide as
    /// they move, and [`collab_follow_view`](Self::collab_follow_view) gives their view.
    pub fn collab_follow(&mut self, who: Option<u32>) -> std::result::Result<(), String> {
        let live = self.collab.as_deref_mut().ok_or("not in a live session")?;
        match who {
            None => live.follow = None,
            Some(id) if live.client.as_ref().is_some_and(|c| c.id() == id) => return Err("that's you".into()),
            Some(id) if !live.people.iter().any(|p| p.id == id) => return Err(format!("nobody with id {id} is in the session")),
            Some(id) => live.follow = Some((id, None)),
        }
        self.collab_follow_step();
        Ok(())
    }

    /// Whether the session's presentation is in front, on its slides (others' presence lines up
    /// with the canvas: same slide ids, same shape ids).
    pub fn collab_in_front(&self) -> bool {
        let Some(live) = self.collab.as_deref() else { return false };
        live.client.is_some() && self.active().is_some_and(|d| d.uid == live.uid && d.selection.target == crate::Target::Slides)
    }

    /// Whom this session follows.
    pub fn collab_following(&self) -> Option<u32> {
        self.collab.as_deref()?.follow.map(|(id, _)| id)
    }

    /// The part of the slide shown that the person followed sees, when they are on it.
    pub fn collab_follow_view(&self) -> Option<(f64, f64, f64, f64)> {
        let live = self.collab.as_deref()?;
        let (id, _) = live.follow?;
        let p = live.presence.get(&id)?;
        let st = self.active().filter(|d| d.uid == live.uid)?;
        let shown = st.doc.slides.get(st.selection.slide)?.id.0;
        if p.slide != Some(shown) {
            return None;
        }
        p.view
    }

    /// Go to the followed person's slide; a slide this session left by itself stops following.
    fn collab_follow_step(&mut self) {
        let Some(live) = self.collab.as_deref() else { return };
        let Some((id, went)) = live.follow else { return };
        let uid = live.uid;
        let target = live.presence.get(&id).and_then(|p| p.slide).map(SlideId);
        let Some(st) = self.active().filter(|d| d.uid == uid) else { return };
        let shown = st.doc.slides.get(st.selection.slide).map(|s| s.id);
        if went.is_some() && shown != went && st.selection.target == crate::Target::Slides {
            if let Some(l) = self.collab.as_deref_mut() {
                l.follow = None;
            }
            return;
        }
        let Some(target) = target else { return };
        let Some(i) = st.doc.slide_index(target) else { return };
        if shown != Some(target) || st.selection.target != crate::Target::Slides {
            let _ = self.select(|doc, sel| {
                sel.slide = i;
                sel.slides = doc.slides.get(i).map(|x| vec![x.id]).unwrap_or_default();
                sel.shapes.clear();
                sel.text = None;
                sel.cells = None;
                sel.range_anchor = None;
                sel.target = crate::Target::Slides;
            });
        }
        if let Some(l) = self.collab.as_deref_mut() {
            l.follow = Some((id, Some(target)));
        }
    }

    /// [`Session::collab_sync_msgs`] in the JSON form.
    pub fn collab_sync(&mut self) -> Vec<String> {
        self.collab_sync_msgs().iter().filter_map(|m| message::encode_json(m).ok()).collect()
    }

    /// [`Session::collab_sync_msgs`] in the binary form.
    pub fn collab_sync_bytes(&mut self) -> Vec<Vec<u8>> {
        self.collab_sync_msgs().iter().filter_map(|m| message::encode(m).ok()).collect()
    }

    /// The connection dropped: the user goes on editing; what they do waits for
    /// [`Session::collab_reconnect`].
    pub fn collab_disconnect(&mut self) {
        let Some(live) = self.collab.as_deref_mut() else { return };
        // What was on its way out is gone with the connection; the client sends again what the
        // server didn't get.
        live.outbox.clear();
        live.inbox.clear();
        // Where the others were is stale until the server says again after the welcome.
        live.presence.clear();
        if let Some(c) = live.client.as_mut() {
            c.disconnect();
        }
    }

    /// Sign in with `token` from the next connection on (a session server's tokens are
    /// short-lived: the host passes a fresh one before they run out).
    pub fn collab_set_token(&mut self, token: &str) {
        if let Some(live) = self.collab.as_deref_mut() {
            live.hello.token = token.to_string();
        }
    }

    /// A new connection is up: the next [`Session::collab_sync_msgs`] says hello with this
    /// client's id and last sequence number (or as new, before the first welcome).
    pub fn collab_reconnect(&mut self) {
        let Some(live) = self.collab.as_deref_mut() else { return };
        let hello = live.hello.clone();
        live.outbox = vec![match live.client.as_mut() {
            Some(c) => c.reconnect(hello),
            None => ClientMsg::Hello(hello),
        }];
        live.broken = None;
    }

    /// The content hashes of pictures (and other media) the deck shows without their bytes: the
    /// host fetches them from the media store and hands them to
    /// [`Session::collab_media_arrived`].
    pub fn collab_missing_media(&self) -> Vec<String> {
        self.collab.as_deref().and_then(|l| l.client.as_ref()).map(Client::missing_media).unwrap_or_default()
    }

    /// The bytes with content hash `hash`, if this session has them (to upload before sending a
    /// batch that uses them: [`deckcraft_collab::media::hashes_in`]).
    pub fn collab_media(&self, hash: &str) -> Option<Arc<Vec<u8>>> {
        self.collab.as_deref()?.media.get(hash)
    }

    /// Bytes fetched for `hash` arrived: the pictures showing a placeholder show them (not an edit,
    /// nothing is sent). False when they aren't what the hash names, or nothing was waiting.
    pub fn collab_media_arrived(&mut self, hash: &str, bytes: Arc<Vec<u8>>) -> bool {
        let Some((live, st)) = self.live_doc() else { return false };
        let Some(client) = live.client.as_mut() else {
            return live.media.insert_checked(hash, bytes);
        };
        match client.media_arrived(hash, bytes) {
            Ok(true) => {
                let ids: Vec<u32> =
                    client.document().media.iter().filter(|m| client.view().media_hash(m.id.0).as_deref() == Some(hash)).map(|m| m.id.0).collect();
                // Edits under way keep their document; the slides are drawn again when they end.
                if st.interaction.is_none() && st.composition.is_none() {
                    let view = with_new_holders(client.document(), &ids);
                    set_view(st, view);
                } else {
                    live.redraw.extend(ids);
                }
                true
            }
            Ok(false) => false,
            Err(e) => {
                log::warn!("collab: {e}");
                false
            }
        }
    }

    /// What the user should hear about (refused edits, work lost to a restarted session).
    pub fn collab_take_notices(&mut self) -> Vec<String> {
        self.collab.as_deref_mut().map(|l| std::mem::take(&mut l.notices)).unwrap_or_default()
    }

    /// The user's edit since the last sync, as a batch.
    fn collab_capture(&mut self) {
        let label = self.journal.last().map(|(id, _)| id.clone()).unwrap_or_default();
        let Some((live, st)) = self.live_doc() else { return };
        let Some(client) = live.client.as_mut() else { return };
        if Arc::ptr_eq(&st.doc, client.document()) {
            return;
        }
        // A document put back from before the session (snapshot undo) allocates from the
        // client's id space again.
        if st.doc.id_space.space() != client.document().id_space.space() {
            Arc::make_mut(&mut st.doc).id_space = client.document().id_space.clone();
        }
        match client.edit_with(&st.doc, Some(&label)) {
            Ok(msg) => live.outbox.extend(msg),
            Err(e) => {
                // An edit that can't be described (it shouldn't happen): show the session's view.
                log::warn!("collab: an edit couldn't be sent: {e}");
                let view = client.document().clone();
                set_view(st, view);
            }
        }
        // The view is the document as edited (the same one, unless it took the client's id
        // space): share it, so the next sync sees no change.
        if let Some(c) = live.client.as_ref()
            && !Arc::ptr_eq(&st.doc, c.document())
        {
            st.doc = c.document().clone();
        }
    }

    fn collab_apply(&mut self, msg: ServerMsg) {
        let Some((live, st)) = self.live_doc() else { return };
        let before = live.client.as_ref().map(|c| c.document().clone());
        match (live.client.as_mut(), msg) {
            (None, w @ ServerMsg::Welcome { .. }) => match Client::join_with(w, live.media.clone()) {
                Ok(c) => {
                    live.client = Some(c);
                    // The history from before the session holds documents the others never had.
                    st.history = crate::History { limit: st.history.limit, byte_limit: st.history.byte_limit, ..Default::default() };
                }
                Err(e) => live.broken = Some(e.to_string()),
            },
            (None, ServerMsg::Refused { reason }) => live.broken = Some(reason),
            (None, _) => {}
            (Some(c), msg) => {
                let remote = matches!(&msg, ServerMsg::Changes(a) if a.author != c.id());
                match c.receive(msg, &EngineRecompute) {
                    Ok(out) => {
                        live.outbox.extend(out);
                        live.applied += u64::from(remote);
                    }
                    Err(e) => live.broken = Some(e.to_string()),
                }
            }
        }
        if let Some(c) = live.client.as_mut() {
            live.notices.extend(c.take_notices().iter().map(Notice::message));
            let view = c.document().clone();
            if before.is_none_or(|b| !Arc::ptr_eq(&b, &view)) && !Arc::ptr_eq(&st.doc, &view) {
                set_view(st, view);
                self.text_edit_session = None;
            }
        }
    }

    /// `edit.undo` / `edit.redo` in a session: the user's own steps.
    pub(crate) fn collab_undo(&mut self, redo: bool) -> Option<Result<Value>> {
        if self.collab.as_ref().is_none_or(|l| l.client.is_none() || l.snapshot_undo) {
            return None;
        }
        // Another document open beside the live one undoes as ever.
        if self.active().map(|d| d.uid) != self.collab.as_ref().map(|l| l.uid) {
            return None;
        }
        self.settle_composition();
        self.collab_capture();
        let (live, st) = self.live_doc()?;
        let client = live.client.as_mut()?;
        let label = if redo { client.redo_labels().last() } else { client.undo_labels().last() }.map(str::to_string);
        let before = client.document().clone();
        let out = if redo { client.redo(&EngineRecompute) } else { client.undo(&EngineRecompute) };
        match out {
            Ok(msgs) => live.outbox.extend(msgs),
            Err(e) => return Some(Err(crate::EngineError::Other(format!("undo: {e}")))),
        }
        let view = client.document().clone();
        if Arc::ptr_eq(&before, &view) {
            return Some(Ok(json!({"label": Value::Null})));
        }
        set_view(st, view);
        self.text_edit_session = None;
        Some(Ok(json!({"label": label, "own": true})))
    }

    /// The session's state, for hosts and tests.
    pub fn collab_status(&self) -> Value {
        let Some(live) = self.collab.as_deref() else { return Value::Null };
        let c = live.client.as_ref();
        json!({
            "client": c.map(Client::id),
            "online": c.map(Client::is_online),
            "seq": c.map(Client::seq),
            "pending": c.map(Client::pending),
            "undo": c.map(|c| c.history_len().0),
            "redo": c.map(|c| c.history_len().1),
            "applied": live.applied,
            "unreadable": live.unreadable,
            "broken": live.broken,
            "snapshotUndo": live.snapshot_undo,
            "missingMedia": c.map(|c| c.missing_media().len()),
            "people": live.people,
            "presence": live.presence,
            "following": live.follow.map(|(id, _)| id),
        })
    }
}

/// `doc` with the slides and masters that show media `ids` as new copies: what is drawn is cached
/// by slide and master (an edit always makes a new one), and bytes arriving changes no slide. The
/// next diff finds nothing to send.
fn with_new_holders(doc: &Arc<Presentation>, ids: &[u32]) -> Arc<Presentation> {
    fn mentions(v: &Value, ids: &[u32], depth: usize) -> bool {
        match v {
            Value::Number(n) => n.as_u64().is_some_and(|n| ids.iter().any(|i| u64::from(*i) == n)),
            Value::Array(a) if depth < 256 => a.iter().any(|x| mentions(x, ids, depth + 1)),
            Value::Object(o) if depth < 256 => o.values().any(|x| mentions(x, ids, depth + 1)),
            _ => false,
        }
    }
    let shows = |v: std::result::Result<Value, serde_json::Error>| v.is_ok_and(|v| mentions(&v, ids, 0));
    let mut out = (**doc).clone();
    for s in &mut out.slides {
        if shows(serde_json::to_value(&**s)) {
            *s = Arc::new((**s).clone());
        }
    }
    for m in &mut out.masters {
        if shows(serde_json::to_value(&**m)) {
            *m = Arc::new((**m).clone());
        }
    }
    Arc::new(out)
}

/// Show `doc` in place of the document: the selection stays on the same slide (by id), keeps
/// what still exists, and a text caret stays inside its (possibly changed) text.
fn set_view(st: &mut DocState, doc: Arc<Presentation>) {
    let slide = st.doc.slides.get(st.selection.slide).map(|s| s.id);
    st.doc = doc;
    if let Some(i) = slide.and_then(|id| st.doc.slide_index(id)) {
        st.selection.slide = i;
    }
    clamp_selection(st);
    clamp_caret(st);
    st.revision += 1;
}

fn clamp_caret(st: &mut DocState) {
    let Some(t) = st.selection.text.as_ref() else { return };
    let body = if t.notes { st.current_slide().map(|s| s.notes.clone()) } else { st.shape(t.shape).and_then(|s| s.text.clone()) };
    let Some(body) = body else { return };
    let fit = |(p, c): (usize, usize)| {
        let last = body.paragraphs.len().saturating_sub(1);
        let p = p.min(last);
        let len = body.paragraphs.get(p).map_or(0, |para| para.runs.iter().map(|r| r.text.chars().count()).sum());
        (p, c.min(len))
    };
    if let Some(t) = st.selection.text.as_mut()
        && t.cell.is_none()
    {
        t.anchor = fit(t.anchor);
        t.caret = fit(t.caret);
    }
}
