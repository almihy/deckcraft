//! Sessions: several clients editing at once over links with random delays and dropped
//! connections end up with exactly the server's state; undo reverts only the user's own writes;
//! the server refuses what isn't valid; a restarted server carries on. Synthetic edits here (the
//! engine's tests drive real commands).

use std::collections::BTreeSet;
use std::sync::Arc;

use deckcraft_model::{ColorRef, Fill, ID_SPACE_SHIFT, Presentation, Rgba, ShapeId, ShapeKind};

use crate::change::{Change, Json, Obj, Owner};
use crate::message::{self, Access, ClientMsg, Hello, ServerMsg};
use crate::replica_tests::{base, random_edit, rect};
use crate::sim::{Rng, Sim};
use crate::{BatchKind, CatchUp, Client, Limits, NoRecompute, Notice, Outgoing, Recompute, Replica, Server};

/// A toy derived value: a slide's name is how many shapes it has at the top.
pub(crate) struct Count;

impl Recompute for Count {
    fn recompute(&self, doc: &mut Presentation, _: &Presentation, touched: &BTreeSet<Obj>) {
        for s in doc.slides.iter_mut() {
            let mine = touched.iter().any(|o| match o {
                Obj::Slide(id) => *id == s.id.0,
                Obj::Shape(Owner::Slide(id), _) => *id == s.id.0,
                _ => false,
            });
            let want = s.shapes.len().to_string();
            if mine && s.name != want {
                Arc::make_mut(s).name = want;
            }
        }
    }
}

/// `random_edit`, then the derived data a command would recompute.
fn edit_derived(doc: &mut Presentation, rng: &mut Rng, derive: &dyn Recompute) {
    let before = doc.clone();
    random_edit(doc, rng);
    let all: BTreeSet<Obj> = doc.slides.iter().map(|s| Obj::Slide(s.id.0)).collect();
    derive.recompute(doc, &before, &all);
}

/// A session of `clients` making `rounds` random edits; with `undo`, also undoing and redoing,
/// and with `drops`, dropping connections and coming back.
fn run(seed: u64, clients: usize, rounds: usize, derive: &dyn Recompute, undo: bool, drops: bool, limits: Limits) -> Sim {
    let mut sim = Sim::with_limits(base(), clients, seed, 12, limits).unwrap();
    for _ in 0..rounds {
        let i = sim.rng().below(clients);
        let roll = sim.rng().below(10);
        if drops && roll == 0 {
            if sim.is_online(i) {
                sim.disconnect(i).unwrap();
            } else {
                sim.reconnect(i).unwrap();
            }
        } else if undo && roll == 1 {
            sim.undo(i, derive).unwrap();
        } else if undo && roll == 2 {
            sim.redo(i, derive).unwrap();
        } else {
            let mut doc = (**sim.document(i).unwrap()).clone();
            let mut rng = Rng::new(sim.rng().next_u64());
            edit_derived(&mut doc, &mut rng, derive);
            sim.edit(i, &Arc::new(doc)).unwrap();
        }
        for _ in 0..sim.rng().below(4) {
            sim.step(derive).unwrap();
        }
    }
    for i in 0..clients {
        sim.reconnect(i).unwrap();
    }
    sim.settle(derive, 1_000_000).unwrap();
    if let Err(e) = sim.converged() {
        panic!("seed {seed}: {e}");
    }
    assert!(sim.violations.is_empty(), "seed {seed}: {:?}", sim.violations);
    sim
}

#[test]
fn clients_converge_on_the_server_state() {
    for seed in 0..16 {
        let sim = run(seed, 4, 60, &NoRecompute, false, false, Limits::default());
        assert!(sim.delivered > 60);
    }
}

#[test]
fn with_undo_redo_and_dropped_connections_they_converge_and_undo_never_reverts_others() {
    let mut undos = 0;
    for seed in 100..124 {
        let sim = run(seed, 3, 80, &NoRecompute, true, true, Limits::default());
        undos += sim.undos;
    }
    assert!(undos > 50, "undo was exercised: {undos}");
}

#[test]
fn a_short_log_makes_long_absences_catch_up_with_a_snapshot_and_they_converge() {
    let limits = Limits { max_log_batches: 3, ..Limits::default() };
    let mut snapshots = 0;
    for seed in 200..216 {
        snapshots += run(seed, 3, 80, &NoRecompute, true, true, limits).snapshots;
    }
    assert!(snapshots > 0);
}

#[test]
fn derived_data_is_repaired_by_the_author_after_concurrent_edits() {
    for seed in 300..312 {
        let sim = run(seed, 3, 60, &Count, false, false, Limits::default());
        for s in &sim.server.document().slides {
            assert_eq!(s.name, s.shapes.len().to_string(), "seed {seed}: slide {}", s.id.0);
        }
    }
}

#[test]
#[ignore = "longer run for development: cargo test -p deckcraft-collab -- --ignored"]
fn many_seeds_converge() {
    for seed in 1000..1400 {
        run(seed, 4, 150, &Count, true, true, Limits { max_log_batches: 20, ..Limits::default() });
    }
}

// Server and client, message by message.

fn join_as(s: &mut Server, access: Access) -> Client {
    let (_, out) = s.join_as(Hello::new("tok", "Ada"), access).unwrap();
    let Some(Outgoing::To(_, welcome)) = out.into_iter().next() else { panic!("no welcome") };
    Client::join(welcome).unwrap()
}

fn join(s: &mut Server) -> Client {
    join_as(s, Access::Edit)
}

/// Deliver everything in `out` meant for `c`; returns what it sends back.
fn deliver(c: &mut Client, out: &[Outgoing]) -> Vec<ClientMsg> {
    let id = c.id();
    let mut replies = Vec::new();
    for o in out {
        let m = match o {
            Outgoing::To(t, m) if *t == id => m,
            Outgoing::All(m) => m,
            Outgoing::Others(not, m) if *not != id => m,
            _ => continue,
        };
        replies.extend(c.receive(m.clone(), &NoRecompute).unwrap());
    }
    replies
}

fn edit(c: &mut Client, f: impl FnOnce(&mut Presentation)) -> Option<ClientMsg> {
    let mut d = (**c.document()).clone();
    f(&mut d);
    c.edit(&Arc::new(d)).unwrap()
}

/// Send `msgs` from `c` and deliver the answers to everyone in `all`.
fn send(s: &mut Server, from: u32, msgs: Vec<ClientMsg>, all: &mut [&mut Client]) {
    for m in msgs {
        let out = s.receive(from, m);
        let mut more = vec![];
        for c in all.iter_mut() {
            for r in deliver(c, &out) {
                more.push((c.id(), r));
            }
        }
        for (id, r) in more {
            send(s, id, vec![r], all);
        }
    }
}

fn fill(doc: &Presentation, slide: usize, shape: usize) -> Option<Fill> {
    doc.slides[slide].shapes[shape].fill.clone()
}

fn red() -> Fill {
    Fill::Solid { color: ColorRef::rgb(Rgba::rgb(255, 0, 0)) }
}

#[test]
fn joining_checks_protocol_and_token_and_editors_get_free_id_spaces() {
    let mut doc = base();
    // A deck that already holds ids of space 1 (an earlier session's).
    let id = 1 << ID_SPACE_SHIFT | 5;
    Arc::make_mut(&mut doc.slides[0]).shapes.push(rect(ShapeId(id), 0.0, 0.0));
    let mut s = Server::new(doc, "tok", Limits::default()).unwrap();
    assert!(matches!(s.join(Hello::new("wrong", "x")), Err(ServerMsg::Refused { .. })));
    assert!(matches!(s.join(Hello { protocol: 99, ..Hello::new("tok", "x") }), Err(ServerMsg::Refused { .. })));
    let a = join(&mut s);
    let b = join(&mut s);
    let v = join_as(&mut s, Access::View);
    assert_eq!((a.id(), b.id()), (2, 3), "space 1 is in use in the deck");
    assert!(v.id() > deckcraft_model::MAX_ID_SPACE, "a viewer takes no id space");
}

#[test]
fn a_deck_with_every_id_space_taken_refuses_another_editor_cleanly() {
    let mut s = Server::new(base(), "", Limits { max_peers: usize::MAX, ..Limits::default() }).unwrap();
    for _ in 0..deckcraft_model::MAX_ID_SPACE {
        s.join(Hello::new("", "x")).unwrap();
    }
    assert!(matches!(s.join(Hello::new("", "x")), Err(ServerMsg::Refused { .. })));
    assert!(s.join_as(Hello::new("", "x"), Access::View).is_ok(), "viewers still join");
}

#[test]
fn both_add_a_shape_at_once_and_both_survive_in_one_order() {
    let mut s = Server::new(base(), "tok", Limits::default()).unwrap();
    let (mut a, mut b) = (join(&mut s), join(&mut s));
    let add = |c: &mut Client| {
        let id = ShapeId(c.document().id_space.alloc().unwrap());
        edit(c, |d| Arc::make_mut(&mut d.slides[0]).shapes.push(rect(id, 1.0, 1.0))).unwrap()
    };
    let (ma, mb) = (add(&mut a), add(&mut b));
    let (aid, bid) = (a.id(), b.id());
    send(&mut s, aid, vec![ma], &mut [&mut a, &mut b]);
    send(&mut s, bid, vec![mb], &mut [&mut a, &mut b]);
    assert_eq!(a.view(), s.replica());
    assert_eq!(b.view(), s.replica());
    let n = base().slides[0].shapes.len();
    assert_eq!(s.document().slides[0].shapes.len(), n + 2);
}

#[test]
fn the_server_refuses_ids_outside_the_senders_space_edits_to_deleted_objects_and_viewers() {
    let mut s = Server::new(base(), "tok", Limits::default()).unwrap();
    let mut a = join(&mut s);
    let mut v = join_as(&mut s, Access::View);
    let slide = s.document().slides[0].id.0;
    let shape = s.document().slides[0].shapes[0].id.0;
    let reject = |s: &mut Server, from: u32, changes: Vec<Change>| match s
        .receive(from, ClientMsg::Changes { base_seq: s.seq(), batch_id: 1 << 40, changes })
        .as_slice()
    {
        [Outgoing::To(_, ServerMsg::Reject { reason, .. })] => reason.clone(),
        other => panic!("not refused: {other:?}"),
    };
    // A new shape with an id of someone else's space.
    let foreign = 7 << ID_SPACE_SHIFT | 1;
    let value = Json(serde_json::to_value(crate::replica::shape_fields(&rect(ShapeId(foreign), 0.0, 0.0))).unwrap());
    let create = Change::Create { obj: Obj::Shape(Owner::Slide(slide), foreign), parent: None, pos: "a0".into(), value };
    let c = join(&mut s);
    assert!(reject(&mut s, c.id(), vec![create]).contains("id space"));
    // A viewer's edit.
    let set = Change::Set { obj: Obj::Shape(Owner::Slide(slide), shape), prop: "name".into(), value: Json(serde_json::json!("x")) };
    assert!(reject(&mut s, v.id(), vec![set.clone()]).contains("view"));
    // Someone deletes the shape; a write to it after that is refused, and the writer rolls back.
    let del = edit(&mut a, |d| {
        Arc::make_mut(&mut d.slides[0]).shapes.remove(0);
    })
    .unwrap();
    let b = join(&mut s);
    let (aid, bid) = (a.id(), b.id());
    send(&mut s, aid, vec![del], &mut [&mut a, &mut v]);
    let stale = ClientMsg::Changes { base_seq: 0, batch_id: 1 << 41, changes: vec![set] };
    let out = s.receive(bid, stale);
    assert!(matches!(out.as_slice(), [Outgoing::To(_, ServerMsg::Reject { .. })]));
}

#[test]
fn a_refused_batch_rolls_back_and_leaves_the_undo_history_with_a_notice() {
    let mut s = Server::new(base(), "tok", Limits::default()).unwrap();
    let (mut a, mut b) = (join(&mut s), join(&mut s));
    // b fills shape 0 while a deletes it; a's deletion is ordered first.
    let fb = edit(&mut b, |d| Arc::make_mut(&mut d.slides[0]).shapes[0].fill = Some(red())).unwrap();
    let da = edit(&mut a, |d| {
        Arc::make_mut(&mut d.slides[0]).shapes.remove(0);
    })
    .unwrap();
    let (aid, bid) = (a.id(), b.id());
    send(&mut s, aid, vec![da], &mut [&mut a, &mut b]);
    send(&mut s, bid, vec![fb], &mut [&mut a, &mut b]);
    assert_eq!(b.view(), s.replica(), "b's refused fill is rolled back");
    assert_eq!(b.history_len(), (0, 0), "and is no longer an undo step");
    let notices = b.take_notices();
    assert!(matches!(notices.as_slice(), [Notice::Rejected { kind: BatchKind::Edit, .. }]), "{notices:?}");
}

#[test]
fn an_undo_waits_for_its_edit_to_be_confirmed() {
    let mut s = Server::new(base(), "tok", Limits::default()).unwrap();
    let mut a = join(&mut s);
    let e = edit(&mut a, |d| Arc::make_mut(&mut d.slides[0]).shapes[0].fill = Some(red())).unwrap();
    // Undo at once: shown, but nothing goes out before the edit is confirmed.
    assert!(a.undo(&NoRecompute).unwrap().is_empty());
    assert_eq!(fill(a.document(), 0, 0), fill(&base(), 0, 0));
    let aid = a.id();
    send(&mut s, aid, vec![e], &mut [&mut a]);
    assert_eq!(a.pending(), 0, "the undo went out after the confirmation and came back");
    assert_eq!(fill(s.document(), 0, 0), fill(&base(), 0, 0));
}

#[test]
fn edits_made_offline_go_out_on_reconnect_in_order() {
    let mut s = Server::new(base(), "tok", Limits::default()).unwrap();
    let (mut a, mut b) = (join(&mut s), join(&mut s));
    a.disconnect();
    s.leave(a.id());
    assert!(edit(&mut a, |d| Arc::make_mut(&mut d.slides[0]).shapes[0].fill = Some(red())).is_none(), "queued while offline");
    assert!(edit(&mut a, |d| Arc::make_mut(&mut d.slides[0]).name = "Offline".into()).is_none());
    // Meanwhile b works.
    let mb = edit(&mut b, |d| Arc::make_mut(&mut d.slides[1]).name = "Online".into()).unwrap();
    let bid = b.id();
    send(&mut s, bid, vec![mb], &mut [&mut b]);
    let ClientMsg::Hello(h) = a.reconnect(Hello::new("tok", "Ada")) else { panic!() };
    let (id, out) = s.join(h).unwrap();
    assert_eq!(id, a.id(), "a reconnecting client keeps its id");
    assert!(matches!(&out[..], [Outgoing::To(_, ServerMsg::Welcome { catch_up: CatchUp::Delta(d), .. })] if d.len() == 1));
    let queued = deliver(&mut a, &out);
    assert_eq!(queued.len(), 2, "both offline edits go out");
    let aid = a.id();
    send(&mut s, aid, queued, &mut [&mut a, &mut b]);
    assert_eq!(a.view(), s.replica());
    assert_eq!(b.view(), s.replica());
    assert_eq!(s.document().slides[0].name, "Offline");
    assert_eq!(s.document().slides[1].name, "Online");
}

#[test]
fn a_late_joiner_gets_the_deck_as_it_is_and_its_ids_continue_in_its_space() {
    let mut sim = Sim::new(base(), 2, 9, 4).unwrap();
    for _ in 0..20 {
        let mut d = (**sim.document(0).unwrap()).clone();
        let mut rng = Rng::new(sim.rng().next_u64());
        random_edit(&mut d, &mut rng);
        sim.edit(0, &Arc::new(d)).unwrap();
    }
    sim.settle(&NoRecompute, 100_000).unwrap();
    let i = sim.add("Late").unwrap();
    sim.converged().unwrap();
    let mut d = (**sim.document(i).unwrap()).clone();
    let id = d.alloc_id().unwrap();
    assert_eq!(id >> ID_SPACE_SHIFT, sim.clients()[i].id());
    Arc::make_mut(&mut d.slides[0]).shapes.push(rect(ShapeId(id), 0.0, 0.0));
    sim.edit(i, &Arc::new(d)).unwrap();
    sim.settle(&NoRecompute, 100_000).unwrap();
    sim.converged().unwrap();
}

#[test]
fn the_session_state_survives_a_restart_with_its_id_spaces_and_resuming_clients() {
    let mut s = Server::new(base(), "tok", Limits::default()).unwrap();
    let mut a = join(&mut s);
    let m = edit(&mut a, |d| Arc::make_mut(&mut d.slides[0]).name = "Before".into()).unwrap();
    let aid = a.id();
    send(&mut s, aid, vec![m], &mut [&mut a]);
    // Saved through both encodings, as a store would.
    let state = s.state().unwrap();
    let state: crate::SessionState = message::decode(&message::encode(&state).unwrap(), usize::MAX).unwrap();
    let mut s2 = Server::restore(state, "tok", Limits::default()).unwrap();
    assert_eq!(s2.replica(), s.replica());
    a.disconnect();
    let ClientMsg::Hello(h) = a.reconnect(Hello::new("tok", "Ada")) else { panic!() };
    let (id, out) = s2.join(h).unwrap();
    assert_eq!(id, aid, "the client resumes its id after the restart");
    deliver(&mut a, &out);
    let b = join(&mut s2);
    assert_ne!(b.id(), aid, "an id space is never handed out twice");
    let m = edit(&mut a, |d| Arc::make_mut(&mut d.slides[0]).name = "After".into()).unwrap();
    assert!(matches!(s2.receive(aid, m).as_slice(), [Outgoing::All(ServerMsg::Changes(_))]));
}

#[test]
fn a_session_restarted_without_its_state_starts_the_client_over_and_says_what_was_lost() {
    let mut s = Server::new(base(), "tok", Limits::default()).unwrap();
    let mut a = join(&mut s);
    a.disconnect();
    edit(&mut a, |d| Arc::make_mut(&mut d.slides[0]).name = "Lost".into());
    let mut fresh = Server::new(base(), "tok", Limits::default()).unwrap();
    let ClientMsg::Hello(h) = a.reconnect(Hello::new("tok", "Ada")) else { panic!() };
    let (_, out) = fresh.join(h).unwrap();
    deliver(&mut a, &out);
    assert_eq!(a.view(), fresh.replica());
    assert!(matches!(a.take_notices().as_slice(), [Notice::Lost { batches: 1 }]));
}

#[test]
fn messages_read_back_in_both_forms_and_hostile_bytes_are_refused() {
    let mut s = Server::new(base(), "tok", Limits::default()).unwrap();
    let mut a = join(&mut s);
    let m = edit(&mut a, |d| Arc::make_mut(&mut d.slides[0]).shapes[0].fill = Some(red())).unwrap();
    let bin = message::encode(&m).unwrap();
    let json = message::encode_json(&m).unwrap();
    assert!(bin.len() < json.len(), "the binary form is the smaller");
    assert_eq!(message::decode::<ClientMsg>(&bin, 1 << 20).unwrap(), m);
    assert_eq!(message::decode_json::<ClientMsg>(&json, 1 << 20).unwrap(), m);
    let mut rng = Rng::new(5);
    for _ in 0..2000 {
        let mut b = bin.clone();
        for _ in 0..1 + rng.below(4) {
            let i = rng.below(b.len());
            b[i] = rng.below(256) as u8;
        }
        if rng.chance(0.3) {
            b.truncate(rng.below(b.len()));
        }
        let _ = message::decode::<ClientMsg>(&b, 1 << 20);
    }
    assert!(message::decode::<ClientMsg>(&[], 10).is_err());
    assert!(message::decode::<ClientMsg>(&bin, 3).is_err(), "over the size limit");
    let mut trailing = bin.clone();
    trailing.push(0);
    assert!(message::decode::<ClientMsg>(&trailing, 1 << 20).is_err());
}

#[test]
fn undo_reverts_only_your_own_write_and_redo_restores_it() {
    let mut sim = Sim::new(base(), 2, 1, 5).unwrap();
    let settle = |sim: &mut Sim| {
        sim.settle(&NoRecompute, 10_000).unwrap();
        sim.converged().unwrap();
    };
    let ed = |sim: &mut Sim, i: usize, f: &dyn Fn(&mut Presentation)| {
        let mut d = (**sim.document(i).unwrap()).clone();
        f(&mut d);
        sim.edit(i, &Arc::new(d)).unwrap();
    };
    let before = sim.server.document().slides[0].shapes[0].clone();
    ed(&mut sim, 0, &|d| {
        let s = &mut Arc::make_mut(&mut d.slides[0]).shapes[0];
        s.fill = Some(red());
        s.name = "Mine".into();
    });
    settle(&mut sim);
    ed(&mut sim, 1, &|d| Arc::make_mut(&mut d.slides[0]).shapes[0].name = "Theirs".into());
    settle(&mut sim);
    assert!(sim.undo(0, &NoRecompute).unwrap());
    settle(&mut sim);
    let s = &sim.server.document().slides[0].shapes[0];
    assert_eq!((&s.fill, s.name.as_str()), (&before.fill, "Theirs"), "my fill is undone, their later name stays");
    assert!(sim.redo(0, &NoRecompute).unwrap());
    settle(&mut sim);
    assert_eq!(sim.server.document().slides[0].shapes[0].fill, Some(red()));
    assert!(sim.violations.is_empty());
}

#[test]
fn undoing_a_group_puts_its_shapes_back_and_redo_groups_them_again() {
    let mut sim = Sim::new(base(), 2, 3, 5).unwrap();
    let start = sim.server.replica().clone();
    let mut d = (**sim.document(0).unwrap()).clone();
    let gid = d.alloc_id().unwrap();
    let s = Arc::make_mut(&mut d.slides[0]);
    let (x, y) = (s.shapes.remove(0), s.shapes.remove(0));
    s.shapes.insert(
        0,
        deckcraft_model::Shape {
            id: ShapeId(gid),
            xfrm: Some(deckcraft_model::Xfrm::new(0.0, 0.0, 9.0, 9.0)),
            kind: ShapeKind::Group { children: vec![x, y], child: deckcraft_model::Xfrm::new(0.0, 0.0, 9.0, 9.0) },
            ..Default::default()
        },
    );
    sim.edit(0, &Arc::new(d)).unwrap();
    sim.settle(&NoRecompute, 10_000).unwrap();
    let grouped = sim.server.replica().clone();
    sim.undo(0, &NoRecompute).unwrap();
    sim.settle(&NoRecompute, 10_000).unwrap();
    sim.converged().unwrap();
    assert_eq!(sim.server.document(), start.document());
    sim.redo(0, &NoRecompute).unwrap();
    sim.settle(&NoRecompute, 10_000).unwrap();
    sim.converged().unwrap();
    assert_eq!(sim.server.document(), grouped.document());
}

/// The same presentation with nothing shared (what a recompute that changed nothing may hand
/// back after copying slides and masters).
fn unshared(doc: &Presentation) -> Presentation {
    let mut d = doc.clone();
    d.slides = d.slides.iter().map(|s| Arc::new((**s).clone())).collect();
    d.masters = d.masters.iter().map(|m| Arc::new((**m).clone())).collect();
    d
}

#[test]
fn an_unchanged_deck_with_nothing_shared_is_no_change_even_after_concurrent_inserts() {
    // Concurrent inserts can leave equal position keys; an unchanged list must still be no
    // change (a no-op move here would make every repair send another).
    for seed in 400..410 {
        let sim = run(seed, 4, 60, &NoRecompute, true, false, Limits::default());
        let r = sim.server.replica();
        let d = crate::diff(r, &Arc::new(unshared(r.document()))).unwrap();
        let keys: Vec<(u32, Option<&str>)> = r.document().slides.iter().map(|x| (x.id.0, r.key(Obj::Slide(x.id.0)))).collect();
        assert!(d.changes.is_empty(), "seed {seed}: {:?} {keys:?}", d.changes);
    }
}

#[test]
fn a_slide_given_a_deleted_layout_is_refused_and_so_is_deleting_a_used_layout() {
    let mut s = Server::new(base(), "tok", Limits::default()).unwrap();
    let (mut a, mut b) = (join(&mut s), join(&mut s));
    let used: BTreeSet<u32> = s.document().slides.iter().map(|x| x.layout.0).collect();
    let free = s.document().masters[0].layouts.iter().position(|l| !used.contains(&l.id.0)).unwrap();
    let free_id = s.document().masters[0].layouts[free].id;
    // A deletes an unused layout while B adds a slide on it; A's is ordered first.
    let da = edit(&mut a, |d| {
        Arc::make_mut(&mut d.masters[0]).layouts.remove(free);
    })
    .unwrap();
    let nb = edit(&mut b, |d| {
        let id = deckcraft_model::SlideId(d.alloc_id().unwrap());
        d.slides.push(Arc::new(deckcraft_model::Slide { id, layout: free_id, ..Default::default() }));
    })
    .unwrap();
    let (aid, bid) = (a.id(), b.id());
    send(&mut s, aid, vec![da], &mut [&mut a, &mut b]);
    send(&mut s, bid, vec![nb], &mut [&mut a, &mut b]);
    assert!(matches!(b.take_notices().as_slice(), [Notice::Rejected { reason, .. }] if reason.contains("layout")));
    assert!(s.document().validate().is_empty());
    // Deleting a layout slides use is refused.
    let used_at = s.document().masters[0].layouts.iter().position(|l| used.contains(&l.id.0)).unwrap();
    let du = edit(&mut a, |d| {
        Arc::make_mut(&mut d.masters[0]).layouts.remove(used_at);
    })
    .unwrap();
    send(&mut s, aid, vec![du], &mut [&mut a, &mut b]);
    assert!(matches!(a.take_notices().as_slice(), [Notice::Rejected { reason, .. }] if reason.contains("layout")));
    assert_eq!(a.view(), s.replica());
}

#[test]
fn a_commenter_may_comment_and_nothing_else() {
    let mut s = Server::new(base(), "tok", Limits::default()).unwrap();
    let mut c = join_as(&mut s, Access::Comment);
    let cid = c.id();
    let si = s.document().slides.iter().position(|x| !x.comments.is_empty()).unwrap();
    let add = edit(&mut c, |d| {
        Arc::make_mut(&mut d.slides[si]).comments.push(deckcraft_model::Comment { text: "Looks good".into(), ..Default::default() })
    })
    .unwrap();
    send(&mut s, cid, vec![add], &mut [&mut c]);
    assert!(s.document().slides[si].comments.iter().any(|x| x.text == "Looks good"));
    let fill = edit(&mut c, |d| Arc::make_mut(&mut d.slides[0]).shapes[0].fill = Some(red())).unwrap();
    send(&mut s, cid, vec![fill], &mut [&mut c]);
    assert!(matches!(c.take_notices().as_slice(), [Notice::Rejected { reason, .. }] if reason == crate::COMMENT_ONLY));
    assert_eq!(c.view(), s.replica());
}

#[test]
fn a_restored_state_with_its_journal_replayed_is_the_live_server() {
    let mut sim = Sim::new(base(), 3, 77, 6).unwrap();
    sim.server.journaling(true);
    let mut saved = None;
    for round in 0..40 {
        if round == 15 {
            saved = Some(sim.server.state().unwrap());
            sim.server.take_journal();
        }
        let i = sim.rng().below(3);
        let mut d = (**sim.document(i).unwrap()).clone();
        let mut rng = Rng::new(sim.rng().next_u64());
        random_edit(&mut d, &mut rng);
        sim.edit(i, &Arc::new(d)).unwrap();
        for _ in 0..sim.rng().below(3) {
            sim.step(&NoRecompute).unwrap();
        }
    }
    sim.settle(&NoRecompute, 100_000).unwrap();
    let mut r = Server::restore(saved.unwrap(), "secret", Limits::default()).unwrap();
    for j in sim.server.take_journal() {
        r.replay(j).unwrap();
    }
    assert_eq!((r.seq(), r.replica()), (sim.server.seq(), sim.server.replica()));
    assert_eq!(r.state().unwrap().issued, sim.server.state().unwrap().issued);
}

#[test]
fn a_file_with_a_shape_id_used_twice_on_a_slide_is_made_unique() {
    let mut doc = base();
    let s = Arc::make_mut(&mut doc.slides[0]);
    let dup = s.shapes[0].id;
    s.shapes.push(rect(dup, 9.0, 9.0));
    let r = Replica::new(doc).unwrap();
    let mut ids = BTreeSet::new();
    deckcraft_model::walk(&r.document().slides[0].shapes, &mut |x, _| assert!(ids.insert(x.id), "id {} twice", x.id));
    assert!(r.document().validate().is_empty());
    assert_eq!(Replica::from_snapshot(r.snapshot().unwrap()).unwrap(), r);
}

#[test]
fn two_people_editing_different_shapes_of_one_layout_both_stay() {
    let mut doc = base();
    let m = Arc::make_mut(&mut doc.masters[0]);
    let l = &mut m.layouts[0];
    if l.shapes.len() < 2 {
        l.shapes.push(rect(ShapeId(9001), 0.0, 0.0));
        l.shapes.push(rect(ShapeId(9002), 9.0, 0.0));
    }
    let mut s = Server::new(doc, "tok", Limits::default()).unwrap();
    let (mut a, mut b) = (join(&mut s), join(&mut s));
    let ea = edit(&mut a, |d| Arc::make_mut(&mut d.masters[0]).layouts[0].shapes[0].fill = Some(red())).unwrap();
    let eb = edit(&mut b, |d| Arc::make_mut(&mut d.masters[0]).layouts[0].shapes[1].name = "Theirs".into()).unwrap();
    let (aid, bid) = (a.id(), b.id());
    send(&mut s, aid, vec![ea], &mut [&mut a, &mut b]);
    send(&mut s, bid, vec![eb], &mut [&mut a, &mut b]);
    let l = &s.document().masters[0].layouts[0];
    assert_eq!((l.shapes[0].fill.clone(), l.shapes[1].name.as_str()), (Some(red()), "Theirs"));
    assert_eq!(a.view(), s.replica());
    assert_eq!(b.view(), s.replica());
}

#[test]
fn a_deck_that_doesnt_read_back_cant_be_shared() {
    let mut doc = base();
    Arc::make_mut(&mut doc.slides[0]).shapes[0].xfrm = Some(deckcraft_model::Xfrm::new(f64::NAN, 0.0, 1.0, 1.0));
    assert!(Server::new(doc, "", Limits::default()).is_err());
}

#[test]
fn a_picture_travels_as_its_hash_and_its_bytes_arrive_without_an_edit() {
    let mut s = Server::new(base(), "tok", Limits::default()).unwrap();
    let (mut a, mut b) = (join(&mut s), join(&mut s));
    let png: Arc<Vec<u8>> = Arc::new((0..5000u32).map(|i| (i * 7) as u8).collect());
    let h = crate::media::hash(&png);
    let msg = edit(&mut a, |d| {
        d.add_media("p.png", "image/png", (*png).clone());
    })
    .unwrap();
    // Only the hash travels; the author keeps the bytes to upload.
    let ClientMsg::Changes { changes, .. } = &msg else { panic!("not changes") };
    assert_eq!(crate::media::hashes_in(changes), vec![h.clone()]);
    assert!(message::encode(&msg).unwrap().len() < png.len());
    assert!(a.media_bytes().contains(&h));
    let ida = a.id();
    send(&mut s, ida, vec![msg], &mut [&mut a, &mut b]);
    // The author's confirmed picture keeps its bytes; the other has it without them.
    let has = |c: &Client| c.document().media.iter().any(|m| *m.data == *png);
    assert!(has(&a) && !a.missing_media().contains(&h));
    assert!(!has(&b));
    assert!(b.missing_media().contains(&h));
    assert_eq!(a.view(), b.view(), "the same deck, bytes or not");
    // Bytes that aren't the picture are refused; the right ones go in and nothing is sent.
    assert!(b.media_arrived(&h, Arc::new(vec![1, 2, 3])).is_err());
    assert!(b.media_arrived(&h, png.clone()).unwrap());
    assert!(has(&b) && !b.missing_media().contains(&h));
    let same = b.document().clone();
    assert!(b.edit(&same).unwrap().is_none());
    // A newcomer's snapshot carries the hash, not the bytes.
    let c = join(&mut s);
    assert!(c.missing_media().contains(&h));
    // Renaming the picture keeps its bytes.
    let msg = edit(&mut b, |d| d.media[0].name = "q.png".into()).unwrap();
    let idb = b.id();
    send(&mut s, idb, vec![msg], &mut [&mut a, &mut b]);
    assert!(has(&a) && has(&b));
}
