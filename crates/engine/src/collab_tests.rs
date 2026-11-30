//! Live editing between sessions in one process: an ordering relay, two people, the four cases
//! the proof answers (both adding at once, a move arriving, undo after someone else's edit, an
//! edit landing in a box being typed in).

use deckcraft_collab::{Accepted, ClientMsg, ServerMsg};
use deckcraft_model::{Presentation, ShapeId};
use serde_json::{Value, json};

use crate::Session;

/// A relay: numbers each batch in arrival order and sends it to everyone, the sender included.
struct Net {
    log: Vec<Accepted>,
    peers: Vec<Session>,
}

impl Net {
    fn new(people: usize, snapshot_undo: bool) -> Net {
        let mut net = Net { log: vec![], peers: vec![] };
        for i in 0..people {
            let mut s = Session::new();
            crate::sample::open_sample(&mut s).unwrap();
            s.collab_begin(snapshot_undo).unwrap();
            let welcome = ServerMsg::Welcome { client: i as u32 + 1, log: net.log.clone() };
            s.collab_receive(&serde_json::to_string(&welcome).unwrap());
            assert!(s.collab_sync().is_empty());
            net.peers.push(s);
        }
        net
    }

    /// Everyone sends what they have; the relay orders it peer by peer (as if they all sent at the
    /// same moment and peer 0's arrived first) and delivers until nothing is left to send.
    fn settle(&mut self) {
        loop {
            let mut sent = vec![];
            for (i, p) in self.peers.iter_mut().enumerate() {
                for text in p.collab_sync() {
                    sent.push((i as u32 + 1, text));
                }
            }
            if sent.is_empty() {
                return;
            }
            for (client, text) in sent {
                let ClientMsg::Batch { id, changes } = serde_json::from_str(&text).unwrap();
                let a = Accepted { seq: self.log.len() as u64 + 1, client, id, changes };
                self.log.push(a.clone());
                let msg = serde_json::to_string(&ServerMsg::Accepted(a)).unwrap();
                for p in &mut self.peers {
                    p.collab_receive(&msg);
                }
            }
        }
    }

    fn run(&mut self, who: usize, id: &str, p: Value) -> Value {
        self.peers[who].execute(id, &p).unwrap()
    }

    fn doc(&self, who: usize) -> &Presentation {
        &self.peers[who].doc().unwrap().doc
    }

    fn shape(&self, who: usize, id: u32) -> Option<deckcraft_model::Shape> {
        self.doc(who).slides[0].shapes.iter().find(|s| s.id == ShapeId(id)).cloned()
    }

    /// Everyone has the same slides (compared as saved; the document properties hold each
    /// one's own creation time).
    fn agree(&self) {
        let first = serde_json::to_value(&self.doc(0).slides).unwrap();
        for i in 1..self.peers.len() {
            assert_eq!(first, serde_json::to_value(&self.doc(i).slides).unwrap(), "peer {i} differs");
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
    assert!(!std::sync::Arc::ptr_eq(&before.slides[0], &after.slides[0]));
    for i in 1..after.slides.len() {
        assert!(std::sync::Arc::ptr_eq(&before.slides[i], &after.slides[i]), "slide {i} was copied");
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
    // Both type at the same moment; the relay orders A's first.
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
fn a_late_joiner_catches_up_from_the_log() {
    let mut n = Net::new(2, false);
    let x = id_of(&n.run(0, "shape.insert", json!({"preset": "rect", "rect": [100, 100, 200, 100]})));
    n.run(1, "slide.new", json!({"layout": "titleAndContent", "title": "From B"}));
    n.settle();
    n.run(0, "shape.fill", json!({"id": x, "color": "#ff0000"}));
    n.settle();
    let mut c = Session::new();
    crate::sample::open_sample(&mut c).unwrap();
    c.collab_begin(false).unwrap();
    c.collab_receive(&serde_json::to_string(&ServerMsg::Welcome { client: 3, log: n.log.clone() }).unwrap());
    assert!(c.collab_sync().is_empty());
    n.peers.push(c);
    n.agree();
    let y = id_of(&n.run(2, "shape.insert", json!({"preset": "rect", "rect": [300, 300, 100, 100]})));
    assert_eq!(y >> deckcraft_model::ID_SPACE_SHIFT, 3);
    n.settle();
    n.agree();
}

/// Ids in a real file: how high they go (client spaces start at 1 << 20).
#[test]
#[ignore = "reads a file outside the repository"]
fn ids_in_a_real_pptx() {
    let bytes = std::fs::read("G:/Software Development/deckcraft/trial-web/01_standard_business.pptx").unwrap();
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
}
