//! Live editing between sessions in one process, through the session server of
//! `deckcraft_collab` and the binary messages: both adding at once, a move arriving, undo after
//! someone else's edit, an edit landing in a box being typed in, a late joiner, a dropped
//! connection, a refused edit; and random real commands from several people converging.

use std::collections::VecDeque;
use std::sync::Arc;

use deckcraft_collab::sim::Rng;
use deckcraft_collab::{ClientMsg, Hello, Limits, Outgoing, Server, message};
use deckcraft_model::{Presentation, ShapeId, ShapeKind};
use serde_json::{Value, json};

use crate::{Session, Target};

fn sample() -> Presentation {
    let mut s = Session::new();
    crate::sample::open_sample(&mut s).unwrap();
    (*s.doc().unwrap().doc).clone()
}

/// A session server and the people in it. Messages travel in the binary form, one link each way
/// per person, in order, each after a random delay (`max_delay` 0: at once, in the order sent).
struct Net {
    server: Server,
    peers: Vec<Session>,
    /// Each person's client id at the server (after their hello).
    ids: Vec<Option<u32>>,
    online: Vec<bool>,
    /// The current connection has been welcomed.
    joined: Vec<bool>,
    up: Vec<VecDeque<(u64, Vec<u8>)>>,
    down: Vec<VecDeque<(u64, Vec<u8>)>>,
    rng: Rng,
    now: u64,
    max_delay: u64,
    refused: usize,
    /// Follow-up batches (derived data repaired) sent.
    followups: usize,
    /// The presence each person last sent (a host's link sends it when it changes).
    presence: Vec<Option<deckcraft_collab::Presence>>,
}

impl Net {
    fn new(people: usize, snapshot_undo: bool) -> Net {
        Net::with(people, snapshot_undo, 0, 0)
    }

    fn with(people: usize, snapshot_undo: bool, seed: u64, max_delay: u64) -> Net {
        let mut n = Net {
            server: Server::new(sample(), "", Limits::default()).unwrap(),
            peers: vec![],
            ids: vec![],
            online: vec![],
            joined: vec![],
            up: vec![],
            down: vec![],
            rng: Rng::new(seed),
            now: 0,
            max_delay,
            refused: 0,
            followups: 0,
            presence: vec![],
        };
        for _ in 0..people {
            n.join(snapshot_undo);
        }
        n.settle();
        n
    }

    /// Someone opens the deck (theirs is the sample as it was; the server's welcome replaces it).
    fn join(&mut self, snapshot_undo: bool) -> usize {
        let mut s = Session::new();
        crate::sample::open_sample(&mut s).unwrap();
        s.collab_begin(Hello::new("", &format!("Person {}", self.peers.len() + 1)), snapshot_undo).unwrap();
        self.peers.push(s);
        self.ids.push(None);
        self.online.push(true);
        self.joined.push(false);
        self.up.push(VecDeque::new());
        self.down.push(VecDeque::new());
        self.presence.push(None);
        let i = self.peers.len() - 1;
        self.pump(i);
        i
    }

    fn due(&mut self, last: Option<u64>) -> u64 {
        let d = if self.max_delay == 0 { 0 } else { 1 + self.rng.next_u64() % self.max_delay };
        (self.now + d).max(last.unwrap_or(0))
    }

    /// Person `i`'s session sends what it has.
    fn pump(&mut self, i: usize) {
        // A host syncs every frame, connected or not (offline, edits queue in the client).
        let mut out = self.peers[i].collab_sync_bytes();
        if !self.online[i] {
            return;
        }
        let here = self.peers[i].collab_presence();
        if self.joined[i] && here.is_some() && here != self.presence[i] {
            self.presence[i] = here.clone();
            out.extend(here.and_then(|p| message::encode(&ClientMsg::Presence(p)).ok()));
        }
        for m in out {
            let t = self.due(self.up[i].back().map(|x| x.0));
            self.up[i].push_back((t, m));
        }
    }

    fn route(&mut self, out: Vec<Outgoing>) {
        for o in out {
            let (msg, to): (_, Vec<usize>) = match o {
                Outgoing::To(id, m) => (m, (0..self.peers.len()).filter(|i| self.ids[*i] == Some(id)).collect()),
                Outgoing::All(m) => (m, (0..self.peers.len()).collect()),
                Outgoing::Others(id, m) => (m, (0..self.peers.len()).filter(|i| self.ids[*i] != Some(id)).collect()),
            };
            self.refused += usize::from(matches!(msg, deckcraft_collab::ServerMsg::Reject { .. }));
            let bytes = message::encode(&msg).unwrap();
            // Only to connections that have said hello (a reconnecting one hears nothing before its
            // welcome).
            let to: Vec<usize> = to.into_iter().filter(|i| self.online[*i] && self.joined[*i]).collect();
            for i in to {
                let t = self.due(self.down[i].back().map(|x| x.0));
                self.down[i].push_back((t, bytes.clone()));
            }
        }
    }

    /// Deliver the next message due. False when none is.
    fn step(&mut self) -> bool {
        let next = (0..self.peers.len())
            .flat_map(|i| [(self.up[i].front().map(|x| x.0), 0u8, i), (self.down[i].front().map(|x| x.0), 1u8, i)])
            .filter_map(|(t, d, i)| t.map(|t| (t, d, i)))
            .min();
        let Some((t, dir, i)) = next else { return false };
        self.now = self.now.max(t);
        if dir == 0 {
            let (_, bytes) = self.up[i].pop_front().unwrap();
            let msg: ClientMsg = message::decode(&bytes, usize::MAX).unwrap();
            if let ClientMsg::Changes { batch_id, .. } = &msg {
                let kind = self.peers[i].collab().and_then(|l| l.client.as_ref()).and_then(|c| c.batch_kind(*batch_id));
                self.followups += usize::from(kind == Some(deckcraft_collab::BatchKind::FollowUp));
            }
            let out = match msg {
                ClientMsg::Hello(h) => {
                    let (id, mut out) = self.server.join(h).unwrap();
                    self.ids[i] = Some(id);
                    self.joined[i] = true;
                    // Who is in, as the session server's host says after a join.
                    out.push(Outgoing::All(deckcraft_collab::ServerMsg::People { people: self.server.people() }));
                    out
                }
                m => self.server.receive(self.ids[i].unwrap(), m),
            };
            self.route(out);
        } else {
            let (_, bytes) = self.down[i].pop_front().unwrap();
            self.peers[i].collab_receive_bytes(&bytes);
            self.pump(i);
        }
        true
    }

    /// Everyone sends what they have and everything is delivered.
    fn settle(&mut self) {
        loop {
            for i in 0..self.peers.len() {
                self.pump(i);
            }
            if !self.step() {
                return;
            }
            while self.step() {}
        }
    }

    fn disconnect(&mut self, i: usize) {
        if !self.online[i] {
            return;
        }
        self.online[i] = false;
        self.joined[i] = false;
        self.up[i].clear();
        self.down[i].clear();
        self.peers[i].collab_disconnect();
        if let Some(id) = self.ids[i] {
            self.server.leave(id);
            let people = self.server.people();
            self.route(vec![Outgoing::All(deckcraft_collab::ServerMsg::People { people })]);
        }
    }

    fn reconnect(&mut self, i: usize) {
        if self.online[i] {
            return;
        }
        self.online[i] = true;
        self.peers[i].collab_reconnect();
        self.pump(i);
    }

    fn run(&mut self, who: usize, id: &str, p: Value) -> Value {
        let r = self.peers[who].execute(id, &p).unwrap();
        self.pump(who);
        r
    }

    fn doc(&self, who: usize) -> &Presentation {
        &self.peers[who].doc().unwrap().doc
    }

    fn shape(&self, who: usize, id: u32) -> Option<deckcraft_model::Shape> {
        self.doc(who).slides[0].shapes.iter().find(|s| s.id == ShapeId(id)).cloned()
    }

    /// Everyone shows exactly the server's presentation, and is caught up.
    fn agree(&self) {
        for (i, p) in self.peers.iter().enumerate() {
            let live = p.collab().unwrap();
            let c = live.client.as_ref().unwrap_or_else(|| panic!("peer {i} never joined: {:?}", live.broken));
            assert!(live.broken.is_none(), "peer {i}: {:?}", live.broken);
            assert_eq!((c.seq(), c.pending()), (self.server.seq(), 0), "peer {i} is behind");
            assert!(c.view() == self.server.replica(), "peer {i}: {}", deckcraft_collab::sim::describe(self.server.replica(), c.view()));
            assert!(Arc::ptr_eq(&p.doc().unwrap().doc, c.document()), "peer {i} shows the session's view");
        }
    }
}

fn id_of(v: &Value) -> u32 {
    v.get("id").and_then(Value::as_u64).unwrap() as u32
}

fn fill_of(n: &Net, who: usize, id: u32) -> Value {
    serde_json::to_value(n.shape(who, id).unwrap().fill).unwrap()
}

fn text_of(n: &Net, who: usize, id: u32) -> String {
    n.shape(who, id)
        .and_then(|s| s.text)
        .map(|t| t.paragraphs.iter().flat_map(|p| p.runs.iter().map(|r| r.text.clone())).collect())
        .unwrap_or_default()
}

#[test]
fn both_add_a_shape_at_the_same_moment_and_both_survive() {
    let mut n = Net::new(2, false);
    n.agree();
    let a = id_of(&n.run(0, "shape.insert", json!({"preset": "rect", "rect": [100, 100, 200, 100]})));
    let b = id_of(&n.run(1, "shape.insert", json!({"preset": "ellipse", "rect": [400, 100, 200, 100]})));
    assert_ne!(a, b, "ids come from each person's own space");
    assert_eq!(a >> deckcraft_model::ID_SPACE_SHIFT, 1);
    assert_eq!(b >> deckcraft_model::ID_SPACE_SHIFT, 2);
    n.settle();
    n.agree();
    for who in 0..2 {
        assert!(n.shape(who, a).is_some() && n.shape(who, b).is_some());
    }
}

#[test]
fn a_move_arrives_and_leaves_other_slides_shared() {
    let mut n = Net::new(2, false);
    let a = id_of(&n.run(0, "shape.insert", json!({"preset": "rect", "rect": [100, 100, 200, 100]})));
    n.settle();
    let before = n.peers[1].doc().unwrap().doc.clone();
    n.run(0, "shape.setBounds", json!({"x": 300, "y": 250, "w": 200, "h": 100, "ids": [a]}));
    n.settle();
    n.agree();
    let x = n.shape(1, a).unwrap().xfrm.unwrap();
    assert!((x.x - 300.0).abs() < 1e-6 && (x.y - 250.0).abs() < 1e-6, "{x:?}");
    let after = &n.peers[1].doc().unwrap().doc;
    assert!(!Arc::ptr_eq(&before.slides[0], &after.slides[0]));
    for i in 1..after.slides.len() {
        assert!(Arc::ptr_eq(&before.slides[i], &after.slides[i]), "slide {i} was copied");
    }
    // Not an undo step of the receiver's.
    assert_eq!(n.peers[1].collab_status()["undo"], 0);
}

#[test]
fn undo_after_someone_elses_edit_undoes_only_your_own() {
    let mut n = Net::new(2, false);
    let x = id_of(&n.run(0, "shape.insert", json!({"preset": "rect", "rect": [100, 100, 200, 100]})));
    let y = id_of(&n.run(0, "shape.insert", json!({"preset": "rect", "rect": [500, 100, 200, 100]})));
    n.settle();
    // B moves Y, then A fills X; B undoes.
    n.run(1, "shape.setBounds", json!({"x": 520, "y": 300, "w": 200, "h": 100, "ids": [y]}));
    n.settle();
    n.run(0, "shape.fill", json!({"id": x, "color": "#ff0000"}));
    n.settle();
    let red = fill_of(&n, 1, x);
    n.run(1, "edit.undo", json!({}));
    n.settle();
    n.agree();
    assert_eq!(fill_of(&n, 0, x), red, "A's fill stays");
    let back = n.shape(0, y).unwrap().xfrm.unwrap();
    assert!((back.x - 500.0).abs() < 1e-6, "B's move is undone: {back:?}");
    // Redo puts B's move back.
    n.run(1, "edit.redo", json!({}));
    n.settle();
    n.agree();
    assert!((n.shape(0, y).unwrap().xfrm.unwrap().x - 520.0).abs() < 1e-6);
}

#[test]
fn undo_leaves_a_property_someone_else_wrote_since() {
    let mut n = Net::new(2, false);
    let x = id_of(&n.run(0, "shape.insert", json!({"preset": "rect", "rect": [100, 100, 200, 100]})));
    n.settle();
    n.run(1, "shape.fill", json!({"id": x, "color": "#ff0000"}));
    n.settle();
    n.run(0, "shape.fill", json!({"id": x, "color": "#0000ff"}));
    n.settle();
    let blue = fill_of(&n, 0, x);
    n.run(1, "edit.undo", json!({}));
    n.settle();
    n.agree();
    assert_eq!(fill_of(&n, 1, x), blue, "B's undo doesn't take A's later fill away");
}

#[test]
fn snapshot_undo_erases_someone_elses_edit_for_everyone() {
    // What the engine's own undo does in a session: it puts back the whole document from before
    // the user's step, A's later edit with it, and that goes out to everyone.
    let mut n = Net::new(2, true);
    let x = id_of(&n.run(0, "shape.insert", json!({"preset": "rect", "rect": [100, 100, 200, 100]})));
    let y = id_of(&n.run(0, "shape.insert", json!({"preset": "rect", "rect": [500, 100, 200, 100]})));
    n.settle();
    let plain = fill_of(&n, 0, x);
    n.run(1, "shape.setBounds", json!({"x": 520, "y": 300, "w": 200, "h": 100, "ids": [y]}));
    n.settle();
    n.run(0, "shape.fill", json!({"id": x, "color": "#ff0000"}));
    n.settle();
    n.run(1, "edit.undo", json!({}));
    n.settle();
    n.agree();
    assert_eq!(fill_of(&n, 0, x), plain, "A's fill is gone, on A's screen too");
}

#[test]
fn a_fill_lands_in_a_box_being_typed_in_and_both_stay() {
    let mut n = Net::new(2, false);
    let t = id_of(&n.run(0, "shape.insert", json!({"preset": "rect", "rect": [100, 100, 300, 100]})));
    n.settle();
    n.run(0, "text.edit", json!({"id": t}));
    n.run(0, "text.insert", json!({"text": "Hello"}));
    n.settle();
    let plain = fill_of(&n, 0, t);
    n.run(1, "shape.fill", json!({"id": t, "color": "#00ff00"}));
    n.run(0, "text.insert", json!({"text": " world"}));
    n.settle();
    n.agree();
    assert_eq!(text_of(&n, 1, t), "Hello world");
    assert_eq!(n.shape(0, t).unwrap().fill, n.shape(1, t).unwrap().fill);
    assert_ne!(fill_of(&n, 0, t), plain, "B's fill reached A: {}", fill_of(&n, 0, t));
    // A is still typing in the box.
    let sel = &n.peers[0].doc().unwrap().selection;
    assert_eq!(sel.text.as_ref().map(|x| x.shape), Some(ShapeId(t)));
    n.run(0, "text.insert", json!({"text": "!"}));
    n.settle();
    assert_eq!(text_of(&n, 1, t), "Hello world!");
}

#[test]
fn typing_in_the_same_box_last_writer_wins_on_the_text() {
    let mut n = Net::new(2, false);
    let t = id_of(&n.run(0, "shape.insert", json!({"preset": "rect", "rect": [100, 100, 300, 100]})));
    n.settle();
    n.run(0, "text.edit", json!({"id": t}));
    n.run(0, "text.insert", json!({"text": "Alpha"}));
    n.settle();
    n.run(1, "text.edit", json!({"id": t, "end": true}));
    // Both type at the same moment; the server orders A's first.
    n.run(0, "text.insert", json!({"text": " one"}));
    n.run(1, "text.insert", json!({"text": " two"}));
    n.settle();
    n.agree();
    assert_eq!(text_of(&n, 0, t), "Alpha two", "B's body, ordered last, replaces A's");
    // A's caret stays inside the text and A can go on typing.
    let caret = n.peers[0].doc().unwrap().selection.text.as_ref().map(|x| x.caret);
    assert!(caret.is_some_and(|(p, c)| p == 0 && c <= "Alpha two".len()), "{caret:?}");
    n.run(0, "text.insert", json!({"text": "!"}));
    n.settle();
    n.agree();
}

#[test]
fn client_space_ids_survive_pptx_export_with_connectors_and_animations() {
    let mut n = Net::new(2, false);
    let a = id_of(&n.run(1, "shape.insert", json!({"preset": "rect", "rect": [100, 100, 200, 100]})));
    let b = id_of(&n.run(1, "shape.insert", json!({"preset": "rect", "rect": [500, 300, 200, 100]})));
    let c = id_of(&n.run(1, "shape.connect", json!({"from": a, "to": b})));
    n.run(1, "edit.select", json!({"ids": [b]}));
    n.run(1, "animation.add", json!({"effect": "fade"}));
    n.settle();
    assert!(a >> deckcraft_model::ID_SPACE_SHIFT == 2 && a < i32::MAX as u32);
    let bytes = deckcraft_pptx::export(n.doc(0)).unwrap();
    let back = deckcraft_pptx::import(&bytes).unwrap();
    let s = &back.slides[0];
    let conn = s.shapes.iter().find(|x| x.id == ShapeId(c)).expect("connector keeps its id");
    let deckcraft_model::ShapeKind::Connector { start, end } = &conn.kind else { panic!("not a connector") };
    assert_eq!((start.map(|x| x.0), end.map(|x| x.0)), (Some(ShapeId(a)), Some(ShapeId(b))));
    assert!(s.animations.iter().any(|x| serde_json::to_string(x).unwrap().contains(&b.to_string())), "the animation still targets B's shape");
}

#[test]
fn slides_and_deck_settings_sync() {
    let mut n = Net::new(2, false);
    n.run(0, "slide.new", json!({"layout": "titleAndContent", "title": "From A"}));
    n.run(1, "section.rename", json!({"index": 0, "name": "Opening"}));
    n.settle();
    n.agree();
    assert_eq!(n.doc(0).sections, n.doc(1).sections);
    assert_eq!(n.doc(1).sections[0].name, "Opening");
    let count = n.doc(0).slides.len();
    n.run(1, "slide.move", json!({"from": 0, "to": 3}));
    n.run(0, "slide.delete", json!({"index": 5}));
    n.settle();
    n.agree();
    assert_eq!(n.doc(0).slides.len(), count - 1);
    assert_eq!(n.doc(0).sections, n.doc(1).sections);
}

#[test]
fn undo_of_an_insert_removes_it_for_everyone_and_redo_brings_back_the_others_fill() {
    let mut n = Net::new(2, false);
    let x = id_of(&n.run(0, "shape.insert", json!({"preset": "rect", "rect": [100, 100, 200, 100]})));
    n.settle();
    n.run(1, "shape.fill", json!({"id": x, "color": "#00ff00"}));
    n.settle();
    let green = fill_of(&n, 1, x);
    n.run(0, "edit.undo", json!({}));
    n.settle();
    n.agree();
    assert!(n.shape(1, x).is_none(), "A's undo deletes A's shape, B's fill notwithstanding");
    n.run(0, "edit.redo", json!({}));
    n.settle();
    n.agree();
    assert_eq!(fill_of(&n, 1, x), green, "redo brings it back as it was deleted, B's fill included");
}

#[test]
fn undo_of_a_delete_brings_the_shape_back() {
    let mut n = Net::new(2, false);
    let x = id_of(&n.run(0, "shape.insert", json!({"preset": "rect", "rect": [100, 100, 200, 100]})));
    n.settle();
    n.run(1, "edit.delete", json!({"ids": [x]}));
    n.settle();
    assert!(n.shape(0, x).is_none());
    n.run(1, "edit.undo", json!({}));
    n.settle();
    n.agree();
    assert!(n.shape(0, x).is_some());
}

#[test]
fn a_late_joiner_gets_the_deck_as_it_is_and_allocates_from_its_own_space() {
    let mut n = Net::new(2, false);
    let x = id_of(&n.run(0, "shape.insert", json!({"preset": "rect", "rect": [100, 100, 200, 100]})));
    n.run(1, "slide.new", json!({"layout": "titleAndContent", "title": "From B"}));
    n.settle();
    n.run(0, "shape.fill", json!({"id": x, "color": "#ff0000"}));
    n.settle();
    n.join(false);
    n.settle();
    n.agree();
    let y = id_of(&n.run(2, "shape.insert", json!({"preset": "rect", "rect": [300, 300, 100, 100]})));
    assert_eq!(y >> deckcraft_model::ID_SPACE_SHIFT, 3);
    n.settle();
    n.agree();
}

#[test]
fn two_people_comment_on_one_slide_at_once_and_both_comments_stay() {
    let mut n = Net::new(2, false);
    n.run(0, "comment.add", json!({"text": "From A", "x": 10, "y": 10}));
    n.run(1, "comment.add", json!({"text": "From B", "x": 20, "y": 20}));
    n.settle();
    n.agree();
    let texts: Vec<String> = n.doc(0).slides[0].comments.iter().map(|c| c.text.clone()).collect();
    assert!(texts.contains(&"From A".to_string()) && texts.contains(&"From B".to_string()), "{texts:?}");
    // Each one's undo takes away only their own comment.
    n.run(0, "edit.undo", json!({}));
    n.settle();
    n.agree();
    let texts: Vec<String> = n.doc(1).slides[0].comments.iter().map(|c| c.text.clone()).collect();
    assert!(!texts.contains(&"From A".to_string()) && texts.contains(&"From B".to_string()), "{texts:?}");
}

#[test]
fn two_people_editing_different_shapes_of_one_group_both_stay_and_its_box_fits_both() {
    let mut n = Net::new(2, false);
    let a = id_of(&n.run(0, "shape.insert", json!({"preset": "rect", "rect": [100, 100, 100, 100]})));
    let b = id_of(&n.run(0, "shape.insert", json!({"preset": "rect", "rect": [300, 100, 100, 100]})));
    let g = id_of(&n.run(0, "arrange.group", json!({"ids": [a, b]})));
    n.settle();
    // At the same moment: A moves one child left, B moves the other right.
    n.run(0, "shape.setBounds", json!({"x": 20, "y": 100, "w": 100, "h": 100, "ids": [a]}));
    n.run(1, "shape.setBounds", json!({"x": 500, "y": 100, "w": 100, "h": 100, "ids": [b]}));
    n.settle();
    n.agree();
    let group = n.shape(0, g).unwrap();
    let deckcraft_model::ShapeKind::Group { children, .. } = &group.kind else { panic!("not a group") };
    let xs: Vec<f64> = children.iter().map(|c| c.xfrm.unwrap().x).collect();
    assert!(xs.contains(&20.0) || xs.iter().any(|x| (x - 20.0).abs() < 1e-6), "A's move stays: {xs:?}");
    let box_ = group.xfrm.unwrap();
    assert!(box_.x <= 20.0 + 1e-6 && box_.x + box_.w >= 600.0 - 1e-6, "the group's box fits both moves: {box_:?}");
}

#[test]
fn edits_made_while_disconnected_go_out_on_reconnect() {
    let mut n = Net::new(2, false);
    let x = id_of(&n.run(0, "shape.insert", json!({"preset": "rect", "rect": [100, 100, 200, 100]})));
    n.settle();
    n.disconnect(0);
    n.run(0, "shape.fill", json!({"id": x, "color": "#ff0000"}));
    n.run(1, "slide.new", json!({"layout": "titleAndContent", "title": "While A was away"}));
    n.settle();
    assert_eq!(n.peers[0].collab_status()["pending"], 1, "A's fill waits");
    n.reconnect(0);
    n.settle();
    n.agree();
    assert_ne!(fill_of(&n, 1, x), Value::Null, "A's offline fill reached B");
}

#[test]
fn a_refused_edit_rolls_back_with_a_notice() {
    let mut n = Net::new(2, false);
    let x = id_of(&n.run(0, "shape.insert", json!({"preset": "rect", "rect": [100, 100, 200, 100]})));
    n.settle();
    // B deletes it while A fills it; B's delete is ordered first.
    n.run(1, "edit.delete", json!({"ids": [x]}));
    n.run(0, "shape.fill", json!({"id": x, "color": "#ff0000"}));
    // Deliver B's first: hold A's back until B's is in.
    let a_up = std::mem::take(&mut n.up[0]);
    while n.step() {}
    n.up[0] = a_up;
    n.settle();
    n.agree();
    assert!(n.shape(0, x).is_none());
    let notices = n.peers[0].collab_take_notices();
    assert!(notices.iter().any(|m| m.contains("couldn't be applied")), "{notices:?}");
}

/// One random real command by person `i` (some fail: that is fine, they change nothing).
fn random_command(n: &mut Net, i: usize, rng: &mut Rng) {
    let doc = n.peers[i].doc().unwrap().doc.clone();
    let slides = doc.slides.len();
    // A slide to work on (the person moves to it, which is theirs alone).
    if rng.chance(0.3) && slides > 0 {
        let st = n.peers[i].doc_mut().unwrap();
        st.selection = crate::Selection { slide: rng.below(slides), ..Default::default() };
    }
    let st = n.peers[i].doc().unwrap();
    let si = st.selection.slide.min(slides.saturating_sub(1));
    let shapes: Vec<u32> = doc.slides.get(si).map(|s| s.shapes.iter().map(|x| x.id.0).collect()).unwrap_or_default();
    let pick = |rng: &mut Rng| rng.pick(&shapes).copied().unwrap_or(0);
    let coord = |rng: &mut Rng| rng.below(800) as f64;
    let comments = doc.slides.get(si).map_or(0, |s| s.comments.len());
    let anims = doc.slides.get(si).map_or(0, |s| s.animations.len());
    let (id, p): (&str, Value) = match rng.below(26) {
        0 | 1 => (
            "shape.insert",
            json!({"preset": if rng.chance(0.5) { "rect" } else { "ellipse" }, "rect": [coord(rng), coord(rng), 50 + rng.below(200), 50 + rng.below(100)]}),
        ),
        2 | 3 => ("shape.fill", json!({"id": pick(rng), "color": format!("#{:06x}", rng.below(0xFFFFFF))})),
        4 | 5 => ("shape.setBounds", json!({"x": coord(rng), "y": coord(rng), "w": 80, "h": 60, "ids": [pick(rng)]})),
        6 => ("edit.delete", json!({"ids": [pick(rng)]})),
        7 => ("arrange.group", json!({"ids": [pick(rng), pick(rng)]})),
        8 => ("arrange.ungroup", json!({"ids": [pick(rng)]})),
        9 => ("slide.new", json!({"layout": "titleAndContent", "title": format!("S{}", rng.below(99))})),
        10 => ("slide.duplicate", json!({"index": si})),
        11 if slides > 2 => ("slide.delete", json!({"index": si})),
        12 => ("slide.move", json!({"from": si, "to": rng.below(slides.max(1))})),
        13 => ("comment.add", json!({"text": format!("c{}", rng.below(99)), "x": coord(rng), "y": coord(rng)})),
        14 if comments > 0 => ("comment.reply", json!({"index": rng.below(comments), "text": "reply"})),
        15 if comments > 0 => ("comment.delete", json!({"index": rng.below(comments)})),
        16 => ("animation.add", json!({"effect": if rng.chance(0.5) { "fade" } else { "zoom" }, "ids": [pick(rng)]})),
        17 if anims > 1 => ("animation.move", json!({"index": rng.below(anims), "to": rng.below(anims)})),
        18 => ("section.add", json!({"name": format!("Part {}", rng.below(9)), "at": si})),
        19 => ("shape.connect", json!({"from": pick(rng), "to": pick(rng)})),
        20 => ("edit.duplicate", json!({"ids": [pick(rng)]})),
        21 => {
            // A shape on a layout (Slide Master view), then back to the slides.
            let k = rng.below(doc.masters.first().map_or(1, |m| m.layouts.len().max(1)));
            n.peers[i].doc_mut().unwrap().selection.target = Target::Layout { master: 0, layout: k };
            let _ = n.peers[i].execute("shape.insert", &json!({"preset": "rect", "rect": [coord(rng), coord(rng), 40, 40]}));
            n.peers[i].doc_mut().unwrap().selection = crate::Selection::default();
            n.pump(i);
            return;
        }
        22 => ("edit.undo", json!({})),
        23 => ("edit.redo", json!({})),
        24 => {
            // Slide Master view: a layout added, renamed or deleted, or a shape on the master.
            let layouts = doc.masters.first().map_or(1, |m| m.layouts.len().max(1));
            let k = rng.below(layouts);
            let (cmd, p) = match rng.below(4) {
                0 => ("master.insertLayout", json!({"name": format!("L{}", rng.below(99))})),
                1 => ("master.renameLayout", json!({"name": format!("R{}", rng.below(99)), "master": 0, "layout": k})),
                2 => ("master.deleteLayout", json!({"master": 0, "layout": k})),
                _ => {
                    n.peers[i].doc_mut().unwrap().selection.target = Target::Master { master: 0 };
                    ("shape.insert", json!({"preset": "ellipse", "rect": [coord(rng), coord(rng), 30, 30]}))
                }
            };
            let _ = n.peers[i].execute(cmd, &p);
            n.peers[i].doc_mut().unwrap().selection = crate::Selection::default();
            n.pump(i);
            return;
        }
        _ => ("text.edit", json!({"id": pick(rng)})),
    };
    let _ = n.peers[i].execute(id, &p);
    if id == "text.edit" {
        let _ = n.peers[i].execute("text.insert", &json!({"text": "typed"}));
        n.peers[i].doc_mut().unwrap().selection.text = None;
    }
    n.pump(i);
}

/// People making random real commands with random delivery and dropped connections end with
/// exactly the server's presentation. Returns how many batches the server refused.
fn random_session(seed: u64, people: usize, rounds: usize, drops: bool) -> usize {
    let mut n = Net::with(people, false, seed, 8);
    let mut rng = Rng::new(seed ^ 0x5eed);
    for _ in 0..rounds {
        let i = rng.below(people);
        if drops && rng.chance(0.08) {
            if n.online[i] {
                n.disconnect(i);
            } else {
                n.reconnect(i);
            }
        } else {
            random_command(&mut n, i, &mut rng);
        }
        for _ in 0..rng.below(5) {
            n.step();
        }
    }
    for i in 0..people {
        n.reconnect(i);
    }
    n.settle();
    n.agree();
    invariants(n.server.document(), seed);
    // Repairs settle: they don't answer each other.
    assert!(n.followups <= rounds, "seed {seed}: {} follow-ups for {rounds} rounds", n.followups);
    n.refused
}

/// What the editor keeps true of a deck, which concurrent edits must not break (the author of
/// the later batch repairs it): ids unique and layouts there, no empty groups, animations of
/// shapes that exist, every slide in one section.
fn invariants(doc: &Presentation, seed: u64) {
    assert!(doc.validate().is_empty(), "seed {seed}: {:?}", doc.validate());
    for s in &doc.slides {
        deckcraft_model::walk(&s.shapes, &mut |x, _| {
            let empty = matches!(&x.kind, deckcraft_model::ShapeKind::Group { children, .. } if children.is_empty());
            assert!(!empty || x.diagram.is_some(), "seed {seed}: an empty group on slide {}", s.id);
        });
        for a in &s.animations {
            assert!(s.shape(a.shape).is_some(), "seed {seed}: an animation of a missing shape on slide {}", s.id);
        }
    }
    if !doc.sections.is_empty() {
        for s in &doc.slides {
            let n = doc.sections.iter().filter(|x| x.slides.contains(&s.id)).count();
            assert_eq!(n, 1, "seed {seed}: slide {} is in {n} sections", s.id);
        }
        let all: usize = doc.sections.iter().map(|x| x.slides.len()).sum();
        assert_eq!(all, doc.slides.len(), "seed {seed}: sections name slides that are gone");
    }
}

#[test]
fn one_person_making_random_commands_is_never_refused() {
    for seed in 0..6 {
        assert_eq!(random_session(seed, 1, 80, false), 0, "seed {seed}: a command made something the server refused");
    }
}

#[test]
fn random_commands_from_several_people_converge() {
    for seed in 10..16 {
        random_session(seed, 3, 70, false);
    }
}

#[test]
fn random_commands_with_dropped_connections_converge() {
    for seed in 20..26 {
        random_session(seed, 3, 70, true);
    }
}

#[test]
#[ignore = "longer run for development: cargo test -p deckcraft-engine collab_tests -- --ignored"]
fn many_random_sessions_converge() {
    for seed in 100..160 {
        random_session(seed, 4, 150, true);
    }
}

/// Ids in a real file: how high they go (client spaces start at 1 << 20).
#[test]
#[ignore = "reads a file outside the repository"]
fn ids_in_a_real_pptx() {
    let bytes = crate::io::read_file("G:/Software Development/deckcraft/trial-web/01_standard_business.pptx").unwrap();
    let p = deckcraft_pptx::import(&bytes).unwrap();
    let (mut max, mut high, mut all) = (0u32, 0, 0);
    p.each_id(&mut |id| {
        all += 1;
        max = max.max(id);
        if id >= 1 << deckcraft_model::ID_SPACE_SHIFT {
            high += 1;
        }
    });
    println!("ids: {all}, highest {max}, at or above 2^20: {high}, next_id {}", p.next_id);
    let s = Server::new(p, "", Limits::default()).unwrap();
    println!("objects {}", s.replica().object_count());
}

#[test]
fn a_connector_follows_both_ends_moved_at_once() {
    let mut n = Net::new(2, false);
    let a = id_of(&n.run(0, "shape.insert", json!({"preset": "rect", "rect": [100, 100, 100, 100]})));
    let b = id_of(&n.run(0, "shape.insert", json!({"preset": "rect", "rect": [500, 300, 100, 100]})));
    n.run(0, "shape.connect", json!({"from": a, "to": b}));
    n.settle();
    // At the same moment A moves one end's shape and B the other's.
    n.run(0, "shape.setBounds", json!({"x": 50, "y": 400, "w": 100, "h": 100, "ids": [a]}));
    n.run(1, "shape.setBounds", json!({"x": 700, "y": 50, "w": 100, "h": 100, "ids": [b]}));
    n.settle();
    n.agree();
    // The connector sits where rerouting it would put it.
    let doc = n.doc(0).clone();
    let mut again = doc.clone();
    crate::connect::reroute(&mut again, &crate::Selection::default());
    assert_eq!(again.slides[0].shapes, doc.slides[0].shapes, "the connector didn't follow both moves");
}

#[test]
fn leaving_the_session_goes_back_to_the_decks_own_ids_and_undo() {
    let mut n = Net::new(2, false);
    n.run(0, "shape.insert", json!({"preset": "rect", "rect": [100, 100, 100, 100]}));
    n.settle();
    n.peers[0].collab_end();
    assert!(n.peers[0].collab().is_none());
    assert_eq!(n.peers[0].doc().unwrap().doc.id_space.space(), None);
    let mut top = 0;
    n.peers[0].doc().unwrap().doc.each_id(&mut |i| top = top.max(i));
    let x = id_of(&n.peers[0].execute("shape.insert", &json!({"preset": "rect", "rect": [10, 10, 10, 10]})).unwrap());
    assert!(x > top, "the deck's own counter, above every id in use");
    n.peers[0].execute("edit.undo", &json!({})).unwrap();
    assert!(n.peers[0].doc().unwrap().doc.slides[0].shape(ShapeId(x)).is_none(), "the engine's own undo works again");
}

#[test]
fn undo_in_another_open_deck_leaves_the_live_one_alone() {
    let mut n = Net::new(2, false);
    let x = id_of(&n.run(0, "shape.insert", json!({"preset": "rect", "rect": [100, 100, 100, 100]})));
    n.settle();
    let live = n.peers[0].doc().unwrap().doc.clone();
    n.peers[0].execute("file.new", &json!({})).unwrap();
    n.peers[0].execute("shape.insert", &json!({"preset": "rect", "rect": [1, 1, 10, 10]})).unwrap();
    n.peers[0].execute("edit.undo", &json!({})).unwrap();
    n.settle();
    assert!(n.shape(1, x).is_some(), "the live deck's shape stays for the others");
    let st = n.peers[0].docs.iter().find(|d| Arc::ptr_eq(&d.doc, &live) || d.doc.slides.first().is_some_and(|s| s.shape(ShapeId(x)).is_some()));
    assert!(st.is_some(), "and in the live deck");
}

#[test]
fn a_picture_inserted_by_one_appears_for_the_other_once_its_bytes_arrive() {
    let mut n = Net::new(2, false);
    let mut png = vec![];
    let img = image::RgbaImage::from_fn(24, 16, |x, y| image::Rgba([x as u8 * 9, y as u8 * 13, 90, 255]));
    image::DynamicImage::ImageRgba8(img).write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png).unwrap();
    let id = id_of(&n.run(0, "insert.picture", json!({"data": crate::cmd::base64_encode(&png), "name": "p.png"})));
    let h = deckcraft_collab::media::hash(&png);
    // What A uploads before the batch goes: the bytes are at hand under their hash.
    assert_eq!(n.peers[0].collab_media(&h).as_deref(), Some(&png));
    n.settle();
    n.agree();
    let bytes_of = |n: &Net, who: usize| {
        let ShapeKind::Picture { fill } = &n.shape(who, id).unwrap().kind else { panic!("not a picture") };
        n.doc(who).media(fill.media).map(|m| m.data.len()).unwrap_or(0)
    };
    assert_eq!(bytes_of(&n, 0), png.len());
    assert_eq!(bytes_of(&n, 1), 0, "B shows a placeholder until the bytes arrive");
    assert!(n.peers[1].collab_missing_media().contains(&h));
    let slide = n.doc(1).slides[0].clone();
    assert!(n.peers[1].collab_media_arrived(&h, Arc::new(png.clone())));
    // What is drawn is cached by slide: the slide showing the picture is a new copy.
    assert!(!Arc::ptr_eq(&slide, &n.doc(1).slides[0]));
    assert_eq!(bytes_of(&n, 1), png.len());
    assert!(!n.peers[1].collab_missing_media().contains(&h));
    // Bytes arriving are no edit: nothing goes out, and both still agree.
    assert!(n.peers[1].collab_sync_bytes().is_empty());
    n.settle();
    n.agree();
}

#[test]
fn each_sees_where_the_other_is_slide_selection_pointer_and_text_caret() {
    let mut n = Net::new(2, false);
    let a_id = n.ids[0].unwrap();
    let id = id_of(&n.run(0, "shape.insert", json!({"preset": "rect", "rect": [40, 40, 200, 100]})));
    n.peers[0].collab_set_pointer(Some((120.0, 90.0)));
    n.peers[0].collab_set_view(Some((0.0, 0.0, 480.0, 270.0)));
    n.run(0, "text.edit", json!({"id": id}));
    n.run(0, "text.insert", json!({"text": "Hello"}));
    n.settle();
    let seen = |n: &Net| n.peers[1].collab().unwrap().presence.get(&a_id).cloned().unwrap();
    let p = seen(&n);
    assert_eq!(p.slide, Some(n.doc(0).slides[0].id.0));
    assert_eq!(p.selection, vec![id]);
    assert_eq!(p.pointer, Some((120.0, 90.0)));
    let t = p.text.expect("typing shows a caret");
    assert_eq!((t.shape, t.caret), (id, (0, 5)));
    // Colours come with the people; A leaving takes its presence away.
    let people = &n.peers[1].collab().unwrap().people;
    assert!(people.iter().all(|p| deckcraft_collab::PEOPLE.contains(&p.color.as_str())));
    assert!(people[0].color != people[1].color);
    assert!(!n.peers[0].collab().unwrap().presence.is_empty(), "A sees B");
    n.disconnect(0);
    n.settle();
    assert!(n.peers[1].collab().unwrap().presence.is_empty());
    assert!(n.peers[0].collab().unwrap().presence.is_empty(), "offline, A shows nobody where they were");
    // Back: everyone's presence again.
    n.reconnect(0);
    n.settle();
    assert!(!n.peers[0].collab().unwrap().presence.is_empty());
}

#[test]
fn following_goes_to_their_slide_and_view_until_you_move_yourself() {
    let mut n = Net::new(2, false);
    n.run(0, "slide.new", json!({}));
    n.run(0, "slide.new", json!({}));
    n.settle();
    let a_id = n.ids[0].unwrap();
    n.peers[0].collab_set_view(Some((100.0, 50.0, 200.0, 120.0)));
    n.run(0, "slide.go", json!({"index": 2}));
    n.settle();
    let r = n.run(1, "collab.follow", json!({"client": a_id}));
    assert_eq!(r["following"], json!(a_id));
    n.settle();
    let at = |n: &Net, who: usize| n.peers[who].doc().unwrap().selection.slide;
    assert_eq!(at(&n, 1), 2, "B went to A's slide");
    assert_eq!(n.peers[1].collab_follow_view(), Some((100.0, 50.0, 200.0, 120.0)));
    // A moves on: B goes along.
    n.run(0, "slide.go", json!({"index": 1}));
    n.settle();
    assert_eq!(at(&n, 1), 1);
    // B goes elsewhere itself: no longer following.
    n.run(1, "slide.go", json!({"index": 0}));
    n.settle();
    assert_eq!(n.peers[1].collab_following(), None);
    n.run(0, "slide.go", json!({"index": 2}));
    n.settle();
    assert_eq!(at(&n, 1), 0, "B stays where it went");
    assert!(n.peers[1].execute("collab.follow", &json!({"client": n.ids[1].unwrap()})).is_err(), "not yourself");
}

#[test]
fn a_picture_arriving_during_a_gesture_is_drawn_once_the_gesture_ends() {
    let mut n = Net::new(2, false);
    let mut png = vec![];
    let img = image::RgbaImage::from_fn(8, 8, |x, y| image::Rgba([x as u8 * 30, y as u8 * 30, 9, 255]));
    image::DynamicImage::ImageRgba8(img).write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png).unwrap();
    n.run(0, "insert.picture", json!({"data": crate::cmd::base64_encode(&png), "name": "p.png"}));
    let h = deckcraft_collab::media::hash(&png);
    n.settle();
    // B is in the middle of a gesture that changes nothing (a drag about to be let go where it
    // began), and the bytes arrive meanwhile.
    let begin = |s: &mut Session| {
        let st = s.active_mut().unwrap();
        st.interaction = Some(crate::Interaction { label: "Move".into(), doc: st.doc.clone(), selection: st.selection.clone(), vertex_kind: None });
    };
    begin(&mut n.peers[1]);
    let slide = n.doc(1).slides[0].clone();
    assert!(n.peers[1].collab_media_arrived(&h, Arc::new(png.clone())));
    n.settle();
    assert!(Arc::ptr_eq(&slide, &n.doc(1).slides[0]), "nothing changes under the gesture");
    n.peers[1].active_mut().unwrap().interaction = None;
    n.settle();
    assert!(!Arc::ptr_eq(&slide, &n.doc(1).slides[0]), "the slide showing it is drawn again");
    assert!(n.doc(1).media.iter().all(|m| !m.data.is_empty()));
    n.agree();
}

#[test]
fn a_batch_is_one_step_of_your_own_in_a_session() {
    let mut n = Net::new(2, false);
    let r = n.run(
        0,
        "edit.batch",
        json!({"label": "Add block", "commands": [
            {"cmd": "shape.insert", "params": {"preset": "rect", "rect": [100, 100, 200, 100]}},
            {"cmd": "shape.tags", "params": {"set": {"arqiflow:block": "map"}}},
        ]}),
    );
    let x = id_of(&r["results"][0]);
    n.settle();
    n.agree();
    assert!(n.shape(1, x).is_some_and(|sh| !sh.tags.is_empty()), "the other person has the shape and its tags");
    n.run(0, "edit.undo", json!({}));
    n.settle();
    n.agree();
    assert!(n.shape(1, x).is_none(), "one Undo takes the shape and its tags away together");
}
