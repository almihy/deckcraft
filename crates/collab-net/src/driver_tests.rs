//! The driver against a real session server in the same process, over a fake socket: reconnects
//! with growing pauses, a refusal ends it, a batch with a new picture waits for its upload (and
//! the batches after it wait behind it), a missing picture is fetched (and fetched again after a
//! failure), held offline it edits on and catches up, a long queue leaves at the pace, and
//! presence goes out throttled, latest wins, beside a queue that waits.

use std::sync::Arc;
use std::time::Duration;

use deckcraft_collab::message::{self, Access, ClientMsg, Hello, Presence, ServerMsg};
use deckcraft_collab::{Client, Limits, NoRecompute, Outgoing, Presentation, Server};
use deckcraft_model::{Shape, ShapeId, Slide, SlideId, Xfrm};
use web_time::Instant;

use crate::driver::{Config, Driver, Job, Peer, Socket, State};

#[derive(Default)]
struct FakeSocket {
    opened: Vec<String>,
    is_open: bool,
    sent: Vec<Vec<u8>>,
    fail_open: bool,
}

impl Socket for FakeSocket {
    fn open(&mut self, url: &str) -> Result<(), String> {
        self.opened.push(url.into());
        if self.fail_open {
            return Err("no route".into());
        }
        self.is_open = true;
        Ok(())
    }
    fn send(&mut self, bytes: &[u8]) -> bool {
        self.sent.push(bytes.to_vec());
        self.is_open
    }
    fn close(&mut self) {
        self.is_open = false;
    }
}

/// A participant: the core client (as the engine holds it), its queue and its pictures.
struct TestPeer {
    client: Option<Client>,
    media: deckcraft_collab::MediaBytes,
    out: Vec<ClientMsg>,
    received: usize,
    here: Option<Presence>,
}

impl TestPeer {
    fn new() -> TestPeer {
        TestPeer { client: None, media: Default::default(), out: vec![], received: 0, here: None }
    }

    fn edit(&mut self, f: impl FnOnce(&mut Presentation)) {
        let c = self.client.as_mut().unwrap();
        let mut d = (**c.document()).clone();
        f(&mut d);
        self.out.extend(c.edit(&Arc::new(d)).unwrap());
    }
}

impl Peer for TestPeer {
    fn connected(&mut self) {
        let hello = Hello::new("tok", "Ada");
        self.out = vec![match self.client.as_mut() {
            Some(c) => c.reconnect(hello),
            None => ClientMsg::Hello(hello),
        }];
    }
    fn dropped(&mut self) {
        self.out.clear();
        if let Some(c) = self.client.as_mut() {
            c.disconnect();
        }
    }
    fn receive(&mut self, msg: ServerMsg) {
        self.received += 1;
        match (self.client.as_mut(), msg) {
            (None, w @ ServerMsg::Welcome { .. }) => self.client = Some(Client::join_with(w, self.media.clone()).unwrap()),
            (Some(c), m) => self.out.extend(c.receive(m, &NoRecompute).unwrap_or_default()),
            _ => {}
        }
    }
    fn outgoing(&mut self) -> Vec<ClientMsg> {
        std::mem::take(&mut self.out)
    }
    fn media(&self, hash: &str) -> Option<Arc<Vec<u8>>> {
        self.media.get(hash)
    }
    fn missing_media(&self) -> Vec<String> {
        self.client.as_ref().map(Client::missing_media).unwrap_or_default()
    }
    fn media_arrived(&mut self, hash: &str, bytes: Arc<Vec<u8>>) -> bool {
        self.client.as_mut().is_some_and(|c| c.media_arrived(hash, bytes).unwrap_or(false))
    }
    fn presence(&mut self) -> Option<Presence> {
        self.here.clone()
    }
}

fn deck() -> Presentation {
    let mut p = Presentation::default();
    let id = SlideId(p.alloc_id().unwrap());
    p.slides.insert(0, Arc::new(Slide { id, ..Default::default() }));
    p
}

fn rect(d: &mut Presentation, x: f64) -> ShapeId {
    let id = ShapeId(d.alloc_id().unwrap());
    Arc::make_mut(&mut d.slides[0]).shapes.push(Shape { id, xfrm: Some(Xfrm::new(x, 0.0, 10.0, 10.0)), ..Default::default() });
    id
}

/// A server and one driven participant; `t` is the clock.
struct Rig {
    server: Server,
    d: Driver<FakeSocket>,
    p: TestPeer,
    id: Option<u32>,
    t: Instant,
}

impl Rig {
    fn new() -> Rig {
        let t = Instant::now();
        let cfg = Config { rate: 50.0, burst: 20.0, ..Config::default() };
        let mut r = Rig {
            server: Server::new(deck(), "", Limits::default()).unwrap(),
            d: Driver::new(FakeSocket::default(), "ws://x/", cfg, t),
            p: TestPeer::new(),
            id: None,
            t,
        };
        r.d.start(t);
        r.d.on_open(&mut r.p, t);
        r.settle();
        r
    }

    /// Deliver what the participant sent to the server, and the server's answers back, until
    /// quiet.
    fn settle(&mut self) {
        for _ in 0..50 {
            self.d.tick(&mut self.p, self.t);
            let sent = std::mem::take(&mut self.d.sock.sent);
            if sent.is_empty() {
                return;
            }
            for b in sent {
                let msg: ClientMsg = message::decode(&b, usize::MAX).unwrap();
                let out = match msg {
                    ClientMsg::Hello(h) => match self.server.join_as(h, Access::Edit) {
                        Ok((id, out)) => {
                            self.id = Some(id);
                            out
                        }
                        Err(refused) => vec![Outgoing::To(u32::MAX, refused)],
                    },
                    m => self.server.receive(self.id.unwrap(), m),
                };
                for o in out {
                    let (Outgoing::To(_, m) | Outgoing::All(m) | Outgoing::Others(_, m)) = o;
                    self.d.on_message(&mut self.p, &message::encode(&m).unwrap(), self.t);
                }
            }
        }
    }

    fn later(&mut self, d: Duration) {
        self.t += d;
    }

    fn drop_connection(&mut self) {
        self.d.sock.close();
        self.d.on_close(&mut self.p, "gone", self.t);
        if let Some(id) = self.id {
            self.server.leave(id);
        }
    }
}

#[test]
fn a_dropped_connection_comes_back_with_growing_pauses_and_a_refusal_ends_it() {
    let mut r = Rig::new();
    assert_eq!(r.d.state(), State::Live);
    r.d.sock.fail_open = true;
    r.drop_connection();
    let mut pauses = vec![];
    for _ in 0..5 {
        let due = r.d.deadline().unwrap();
        pauses.push(due.saturating_duration_since(r.t));
        r.t = due;
        r.d.tick(&mut r.p, r.t);
        assert_eq!(r.d.state(), State::Offline);
    }
    assert!(pauses.windows(2).all(|w| w[1] >= w[0]), "pauses grow: {pauses:?}");
    assert!(pauses.last() > pauses.first());
    // Back: the same client resumes.
    r.d.sock.fail_open = false;
    r.t = r.d.deadline().unwrap();
    r.d.tick(&mut r.p, r.t);
    r.d.on_open(&mut r.p, r.t);
    let before = r.id;
    r.settle();
    assert_eq!(r.d.state(), State::Live);
    assert_eq!(r.id, before, "resumed as the same client");
    // Refused: no more tries.
    let opens = r.d.sock.opened.len();
    r.d.on_message(&mut r.p, &message::encode(&ServerMsg::Refused { reason: "signed out".into() }).unwrap(), r.t);
    assert_eq!(r.d.state(), State::Refused);
    r.later(Duration::from_secs(60));
    r.d.tick(&mut r.p, r.t);
    assert_eq!(r.d.sock.opened.len(), opens);
    assert_eq!(r.d.status().reason.as_deref(), Some("signed out"));
    // The host signs in again: it connects and resumes.
    r.d.retry(r.t);
    assert_eq!(r.d.sock.opened.len(), opens + 1);
    r.d.on_open(&mut r.p, r.t);
    r.settle();
    assert_eq!(r.d.state(), State::Live);
}

#[test]
fn a_batch_with_a_new_picture_waits_for_its_upload_and_the_batches_after_it_wait_behind_it() {
    let mut r = Rig::new();
    let png: Vec<u8> = (0..3000u32).map(|i| (i % 251) as u8).collect();
    let h = deckcraft_collab::media::hash(&png);
    r.p.edit(|d| {
        d.add_media("p.png", "image/png", png.clone());
    });
    r.p.edit(|d| {
        rect(d, 5.0);
    });
    let seq = r.server.seq();
    r.settle();
    assert_eq!(r.server.seq(), seq, "nothing goes before the picture is uploaded");
    let jobs = r.d.take_jobs();
    assert_eq!(jobs, vec![Job::Put(h.clone(), Arc::new(png.clone()))]);
    // A failed upload is tried again after a pause.
    r.d.uploaded(&h, Err("store down".into()), r.t);
    r.settle();
    assert!(r.d.take_jobs().is_empty());
    r.later(Duration::from_secs(5));
    r.settle();
    assert_eq!(r.d.take_jobs().len(), 1);
    r.d.uploaded(&h, Ok(()), r.t);
    r.settle();
    assert_eq!(r.server.seq(), seq + 2, "both batches, in order");
    assert_eq!(r.server.document().media.len(), 1);
    assert_eq!(r.server.document().slides[0].shapes.len(), 1);
}

#[test]
fn a_picture_shown_without_its_bytes_is_fetched_and_fetched_again_after_a_failure() {
    let mut r = Rig::new();
    let png = vec![7u8; 500];
    let h = deckcraft_collab::media::hash(&png);
    // Someone else's picture: in the server's deck, not in this client's bytes.
    let other = Hello::new("", "Bo");
    let (bo, out) = r.server.join_as(other, Access::Edit).unwrap();
    let Some(Outgoing::To(_, w)) = out.into_iter().next() else { panic!() };
    let mut b = Client::join(w).unwrap();
    let mut d = (**b.document()).clone();
    d.add_media("x.png", "image/png", png.clone());
    let msg = b.edit(&Arc::new(d)).unwrap().unwrap();
    for o in r.server.receive(bo, msg) {
        let (Outgoing::To(_, m) | Outgoing::All(m) | Outgoing::Others(_, m)) = o;
        r.d.on_message(&mut r.p, &message::encode(&m).unwrap(), r.t);
    }
    r.settle();
    assert_eq!(r.d.take_jobs(), vec![Job::Get(h.clone())]);
    r.d.fetched(&mut r.p, &h, Ok(None), r.t);
    r.settle();
    assert!(r.d.take_jobs().is_empty(), "not again at once");
    r.later(Duration::from_secs(5));
    r.settle();
    assert_eq!(r.d.take_jobs(), vec![Job::Get(h.clone())]);
    // Wrong bytes don't count.
    r.d.fetched(&mut r.p, &h, Ok(Some(vec![1, 2])), r.t);
    assert!(r.p.missing_media().contains(&h));
    r.later(Duration::from_secs(5));
    r.settle();
    r.take_and_answer(&png);
    assert!(r.p.missing_media().is_empty());
    assert!(r.p.client.as_ref().unwrap().document().media.iter().any(|m| *m.data == png));
}

impl Rig {
    fn take_and_answer(&mut self, png: &[u8]) {
        for j in self.d.take_jobs() {
            if let Job::Get(h) = j {
                self.d.fetched(&mut self.p, &h, Ok(Some(png.to_vec())), self.t);
            }
        }
    }
}

#[test]
fn held_offline_it_edits_on_and_catches_up_when_released() {
    let mut r = Rig::new();
    r.d.hold(&mut r.p, true, r.t);
    if let Some(id) = r.id {
        r.server.leave(id);
    }
    assert_eq!(r.d.state(), State::Offline);
    let opens = r.d.sock.opened.len();
    for i in 0..3 {
        r.p.edit(|d| {
            rect(d, f64::from(i) * 20.0);
        });
        r.later(Duration::from_secs(30));
        r.settle();
    }
    assert_eq!(r.d.sock.opened.len(), opens, "held: no reconnecting");
    assert_eq!(r.server.document().slides[0].shapes.len(), 0);
    r.d.hold(&mut r.p, false, r.t);
    r.d.on_open(&mut r.p, r.t);
    r.settle();
    assert_eq!(r.d.state(), State::Live);
    assert_eq!(r.server.document().slides[0].shapes.len(), 3);
    assert!(r.p.client.as_ref().unwrap().view() == r.server.replica());
}

#[test]
fn a_long_queue_leaves_at_the_pace() {
    let mut r = Rig::new();
    r.d.hold(&mut r.p, true, r.t);
    if let Some(id) = r.id {
        r.server.leave(id);
    }
    for i in 0..60 {
        r.p.edit(|d| {
            rect(d, f64::from(i));
        });
    }
    r.later(Duration::from_secs(60));
    r.d.hold(&mut r.p, false, r.t);
    r.d.on_open(&mut r.p, r.t);
    r.settle();
    let first = r.server.seq();
    assert!(first < 60, "not all at once ({first})");
    let mut rounds = 0;
    while r.server.seq() < 60 && rounds < 100 {
        r.t = r.d.deadline().unwrap().max(r.t + Duration::from_millis(1));
        r.settle();
        rounds += 1;
    }
    assert_eq!(r.server.document().slides[0].shapes.len(), 60);
}

/// The presences the driver sent since the last call.
fn presences(d: &mut Driver<FakeSocket>) -> Vec<Presence> {
    let sent = std::mem::take(&mut d.sock.sent);
    sent.iter()
        .filter_map(|b| match message::decode::<ClientMsg>(b, usize::MAX) {
            Ok(ClientMsg::Presence(p)) => Some(p),
            _ => None,
        })
        .collect()
}

fn at(x: f64) -> Presence {
    Presence { slide: Some(1), pointer: Some((x, 0.0)), ..Default::default() }
}

#[test]
fn presence_goes_out_when_it_changes_throttled_latest_wins_and_again_after_a_reconnect() {
    let mut r = Rig::new();
    r.p.here = Some(at(1.0));
    r.d.tick(&mut r.p, r.t);
    assert_eq!(presences(&mut r.d), vec![at(1.0)]);
    // Unchanged: nothing more.
    r.d.tick(&mut r.p, r.t);
    assert!(presences(&mut r.d).is_empty());
    // Three moves at once: none goes before the interval, then only the last.
    for x in [2.0, 3.0, 4.0] {
        r.p.here = Some(at(x));
        r.d.tick(&mut r.p, r.t);
    }
    assert!(presences(&mut r.d).is_empty());
    assert!(r.d.deadline().is_some_and(|d| d > r.t), "the driver asks to be woken for it");
    r.later(crate::PRESENCE_INTERVAL);
    r.d.tick(&mut r.p, r.t);
    assert_eq!(presences(&mut r.d), vec![at(4.0)]);
    // Back after a drop: the same presence goes out again for the others.
    r.drop_connection();
    r.t = r.d.deadline().unwrap();
    r.d.tick(&mut r.p, r.t);
    r.d.on_open(&mut r.p, r.t);
    r.later(Duration::from_secs(1));
    r.settle();
    assert_eq!(r.d.state(), State::Live);
    assert_eq!(r.server.presence(r.id.unwrap()), Some(&at(4.0)), "the server knows where it is again");
}

#[test]
fn presence_goes_out_while_a_batch_waits_for_its_picture() {
    let mut r = Rig::new();
    let png: Vec<u8> = (0..999u32).map(|i| (i % 13) as u8).collect();
    r.p.edit(|d| {
        d.add_media("p.png", "image/png", png.clone());
    });
    r.settle();
    assert_eq!(r.d.take_jobs().len(), 1, "the upload is under way");
    r.p.here = Some(at(9.0));
    r.d.tick(&mut r.p, r.t);
    assert_eq!(presences(&mut r.d), vec![at(9.0)]);
}
