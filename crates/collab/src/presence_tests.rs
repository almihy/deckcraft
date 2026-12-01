//! The session server's presence (passed on, never stored, the latest kept for newcomers and
//! dropped on leaving), people's colours, and batches its host's gate refuses.

use std::sync::Arc;

use deckcraft_model::{Presentation, Shape, ShapeId, Xfrm};

use crate::message::{EditingText, PEOPLE, Presence};
use crate::server::{Gate, Journal};
use crate::{Change, Client, ClientMsg, Hello, Limits, NoRecompute, Outgoing, Server, ServerMsg};

fn server() -> Server {
    let mut s = Server::new(Presentation::default(), "", Limits::default()).unwrap();
    s.journaling(true);
    s
}

fn join(s: &mut Server, hello: Hello) -> (u32, Vec<Outgoing>) {
    s.join(hello).unwrap()
}

fn welcome(outs: &[Outgoing]) -> ServerMsg {
    outs.iter().find_map(|o| matches!(o, Outgoing::To(_, ServerMsg::Welcome { .. })).then(|| o.clone())).map_or(ServerMsg::Pong, |o| match o {
        Outgoing::To(_, m) => m,
        _ => ServerMsg::Pong,
    })
}

fn at(slide: u32, x: f64) -> Presence {
    Presence { slide: Some(slide), pointer: Some((x, 20.0)), selection: vec![7], ..Default::default() }
}

#[test]
fn presence_goes_to_the_others_and_a_newcomer_gets_the_latest_but_not_once_someone_left() {
    let mut s = server();
    let (a, _) = join(&mut s, Hello::new("", "A"));
    let (b, _) = join(&mut s, Hello::new("", "B"));
    let out = s.receive(a, ClientMsg::Presence(at(1, 10.0)));
    assert!(matches!(out.as_slice(), [Outgoing::Others(from, ServerMsg::Presence { client_id, .. })] if *from == a && *client_id == a));
    // The same again changes nothing for anyone.
    assert!(s.receive(a, ClientMsg::Presence(at(1, 10.0))).is_empty());
    assert!(s.take_journal().iter().all(|j| matches!(j, Journal::Issued { .. })), "presence is never journaled");
    let (_, outs) = join(&mut s, Hello::new("", "C"));
    let got: Vec<u32> = outs
        .iter()
        .filter_map(|o| match o {
            Outgoing::To(_, ServerMsg::Presence { client_id, .. }) => Some(*client_id),
            _ => None,
        })
        .collect();
    assert_eq!(got, vec![a], "the newcomer hears where A is (B sent nothing)");
    s.leave(a);
    let (_, outs) = join(&mut s, Hello::new("", "D"));
    assert!(!outs.iter().any(|o| matches!(o, Outgoing::To(_, ServerMsg::Presence { .. }))), "A left: nothing of A's is kept");
    let _ = b;
}

#[test]
fn people_get_different_colours_and_one_back_on_resuming() {
    let mut s = server();
    let (a, outs) = join(&mut s, Hello::new("", "A"));
    let mut client = Client::join(welcome(&outs)).unwrap();
    let (b, _) = join(&mut s, Hello::new("", "B"));
    let colour = |s: &Server, id: u32| s.people().into_iter().find(|p| p.id == id).map(|p| p.color).unwrap_or_default();
    let (ca, cb) = (colour(&s, a), colour(&s, b));
    assert!(PEOPLE.contains(&ca.as_str()) && PEOPLE.contains(&cb.as_str()));
    assert_ne!(ca, cb);
    // A drops and comes back: the same id, the same colour (nobody took it meanwhile).
    s.leave(a);
    client.disconnect();
    let ClientMsg::Hello(hello) = client.reconnect(Hello::new("", "A")) else { return };
    let (again, _) = join(&mut s, hello);
    assert_eq!(again, a);
    assert_eq!(colour(&s, a), ca);
}

#[test]
fn presence_is_cleaned_before_it_is_passed_on() {
    let wild = Presence {
        slide: Some(3),
        pointer: Some((f64::NAN, 1.0)),
        selection: (0..2000).chain(0..10).collect(),
        view: Some((0.0, 0.0, -5.0, 10.0)),
        text: Some(EditingText { shape: 1, cell: None, anchor: (0, 0), caret: (0, 4) }),
    };
    let clean = wild.clean();
    assert!(clean.pointer.is_none() && clean.view.is_none());
    assert!(clean.selection.len() <= crate::message::MAX_PRESENCE_SELECTION);
    assert!(clean.text.is_some());
    // Off any slide, nothing but that.
    let off = Presence { slide: None, ..at(1, 1.0) }.clean();
    assert_eq!(off, Presence::default());
}

/// A host that refuses whatever it is told to.
struct Refuse {
    check: Option<String>,
    record: Option<String>,
    kept: Vec<Journal>,
}

impl Gate for Refuse {
    fn check(&mut self, _: u32, _: &[Change]) -> Result<(), String> {
        self.check.clone().map_or(Ok(()), Err)
    }
    fn record(&mut self, entry: &Journal) -> Result<(), String> {
        if let Some(e) = &self.record {
            return Err(e.clone());
        }
        self.kept.push(entry.clone());
        Ok(())
    }
    fn records(&self) -> bool {
        true
    }
}

#[test]
fn a_batch_the_gate_refuses_or_cant_record_leaves_the_session_as_it_was() {
    let mut s = server();
    let (a, outs) = join(&mut s, Hello::new("", "A"));
    let mut client = Client::join(welcome(&outs)).unwrap();
    let add = |c: &mut Client| {
        let mut d = (**c.document()).clone();
        let id = ShapeId(d.alloc_id().unwrap());
        Arc::make_mut(&mut d.slides[0]).shapes.push(Shape { id, xfrm: Some(Xfrm::new(0.0, 0.0, 10.0, 10.0)), ..Default::default() });
        c.edit(&Arc::new(d)).unwrap().unwrap()
    };
    let _ = s.take_journal();
    for gate in [
        Refuse { check: Some("a picture it uses isn't in the media store".into()), record: None, kept: vec![] },
        Refuse { check: None, record: Some("disk full".into()), kept: vec![] },
    ] {
        let mut gate = gate;
        let (seq, shapes) = (s.seq(), s.document().slides[0].shapes.len());
        let msg = add(&mut client);
        let out = s.receive_with(a, msg, &mut gate);
        let Some(Outgoing::To(to, ServerMsg::Reject { reason, .. })) = out.first() else { panic!("not refused: {out:?}") };
        assert_eq!(*to, a);
        assert!(reason.contains("media store") || reason.contains("disk full"), "{reason}");
        assert_eq!((s.seq(), s.document().slides[0].shapes.len()), (seq, shapes), "nothing went in");
        assert!(gate.kept.is_empty());
        for o in out {
            if let Outgoing::To(_, m) = o {
                client.receive(m, &NoRecompute).unwrap();
            }
        }
        assert!(client.take_notices().iter().any(|n| n.message().contains("couldn't be applied")));
        assert_eq!(client.pending(), 0);
        assert!(matches!(s.take_journal().as_slice(), [Journal::Refused { .. }]), "the refusal is journaled");
    }
    // A gate that records: the entry is its, not also the server's journal.
    let mut gate = Refuse { check: None, record: None, kept: vec![] };
    let out = s.receive_with(a, add(&mut client), &mut gate);
    assert!(matches!(out.as_slice(), [Outgoing::All(ServerMsg::Changes(_))]));
    assert!(matches!(gate.kept.as_slice(), [Journal::Accepted(acc)] if acc.seq == s.seq()));
    assert!(s.take_journal().is_empty());
}
