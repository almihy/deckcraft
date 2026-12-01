//! The server end to end in one process: people signed in by token over real sockets (the
//! native client), a picture travelling by hash through the server's media endpoint, roles,
//! versions saved on the last leave with who edited, a crash (the hub dropped without stopping)
//! losing nothing: the journal brings the session back and people resume into it; someone away
//! after the deck unloaded comes back into the same session, unless the file changed outside;
//! media only for the deck that has them; decks read off the hub thread; presence passed on.

use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel, sync_channel};
use std::time::{Duration, Instant};

use deckcraft_collab::message::{self, ClientMsg, Hello, Presence, ServerMsg};
use deckcraft_collab::{Client, MediaBytes, NoRecompute, Presentation};
use deckcraft_collab_net::{Config as NetConfig, DirStore, HttpStore, MediaStore, NativeLink, Peer, State};
use deckcraft_model::{Shape, ShapeId, Xfrm};

use crate::config::{Config, Limits};
use crate::hub::{Hub, HubIn, Out};
use crate::storage::{DirStorage, Storage};
use crate::token::{self, Claims};

const SECRET: &[u8] = b"a test secret of some length";

fn dir(name: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("deckcraft-server-test-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

fn config(data: &std::path::Path) -> Config {
    Config {
        listen: "127.0.0.1:0".into(),
        secret: SECRET.to_vec(),
        data: data.to_path_buf(),
        storage: Arc::new(DirStorage::new(data.join("decks")).unwrap()),
        media: Arc::new(DirStore::new(data.join("media")).unwrap()),
        media_http: None,
        serve_media: true,
        save_every: Duration::from_secs(300),
        linger: Duration::from_secs(120),
        keep: Duration::from_secs(30 * 86_400),
        allow_origin: "*".into(),
        limits: Limits::default(),
    }
}

fn token(deck: &str, sub: &str, name: &str, role: &str) -> String {
    token::sign(
        &Claims { deck: deck.into(), sub: sub.into(), name: name.into(), role: role.into(), exp: token::now_secs() + 600, agent: false },
        SECRET,
    )
    .unwrap()
}

/// A participant as the engine holds one: the core client, its queue and its pictures.
struct Person {
    token: String,
    client: Option<Client>,
    media: MediaBytes,
    out: Vec<ClientMsg>,
    refused: Option<String>,
}

impl Person {
    fn new(token: String) -> Person {
        Person { token, client: None, media: MediaBytes::new(), out: vec![], refused: None }
    }

    fn edit(&mut self, f: impl FnOnce(&mut Presentation)) {
        let c = self.client.as_mut().unwrap();
        let mut d = (**c.document()).clone();
        f(&mut d);
        self.out.extend(c.edit(&Arc::new(d)).unwrap());
    }

    fn doc(&self) -> &Presentation {
        self.client.as_ref().unwrap().document()
    }
}

impl Peer for Person {
    fn connected(&mut self) {
        let hello = Hello::new(&self.token, "");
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
        match (self.client.as_mut(), msg) {
            (_, ServerMsg::Refused { reason }) => self.refused = Some(reason),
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
}

/// Pump `links` until `done` or a timeout.
fn until(links: &mut [(&mut NativeLink, &mut Person)], what: &str, mut done: impl FnMut(&[(&mut NativeLink, &mut Person)]) -> bool) {
    let end = Instant::now() + Duration::from_secs(20);
    while !done(links) {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        for (l, p) in links.iter_mut() {
            l.wait(*p, Duration::from_millis(5));
        }
    }
}

fn rect(d: &mut Presentation, x: f64) -> ShapeId {
    let id = ShapeId(d.alloc_id().unwrap());
    Arc::make_mut(&mut d.slides[0]).shapes.push(Shape { id, xfrm: Some(Xfrm::new(x, 0.0, 10.0, 10.0)), ..Default::default() });
    id
}

#[test]
fn two_people_edit_one_deck_over_sockets_a_picture_travels_by_hash_and_the_last_leave_saves_a_version() {
    let data = dir("e2e");
    let running = crate::serve(config(&data)).unwrap();
    let url = format!("ws://{}/live", running.addr);
    let media_base = format!("http://{}", running.addr);
    let (ta, tb) = (token("deck-1", "p-a", "Ada", "edit"), token("deck-1", "p-b", "Bo", "edit"));
    let store_a: Arc<dyn MediaStore> = Arc::new(HttpStore::new(&media_base, &ta));
    let store_b: Arc<dyn MediaStore> = Arc::new(HttpStore::new(&media_base, &tb));
    let (mut a, mut b) = (Person::new(ta), Person::new(tb));
    let mut la = NativeLink::connect(&url, store_a, NetConfig::default());
    let mut lb = NativeLink::connect(&url, store_b, NetConfig::default());
    until(&mut [(&mut la, &mut a), (&mut lb, &mut b)], "both welcomed", |l| {
        l.iter().all(|(x, p)| x.status().state == State::Live && p.client.is_some())
    });
    until(&mut [(&mut la, &mut a), (&mut lb, &mut b)], "both listed", |l| l.iter().all(|(x, _)| x.status().people.len() == 2));
    let names: Vec<String> = la.status().people.iter().map(|p| p.name.clone()).collect();
    assert!(names.contains(&"Ada".to_string()) && names.contains(&"Bo".to_string()), "names from the tokens: {names:?}");

    // A adds a shape and a picture; B sees both, the picture once fetched.
    let png: Vec<u8> = (0..20_000u32).map(|i| (i * 31 % 253) as u8).collect();
    let h = deckcraft_collab::media::hash(&png);
    let id = {
        let mut id = ShapeId(0);
        a.edit(|d| {
            id = rect(d, 10.0);
            d.add_media("p.png", "image/png", png.clone());
        });
        id
    };
    until(&mut [(&mut la, &mut a), (&mut lb, &mut b)], "the picture at B", |l| {
        let b = &l[1].1;
        b.doc().slides[0].shape(id).is_some() && b.doc().media.iter().any(|m| *m.data == png)
    });
    assert!(DirStore::new(data.join("media")).unwrap().has(&h).unwrap(), "uploaded to the server's store");

    // B moves it; A sees the move.
    b.edit(|d| {
        let s = Arc::make_mut(&mut d.slides[0]);
        if let Some(x) = s.shapes.iter_mut().find(|x| x.id == id) {
            x.xfrm = Some(Xfrm::new(200.0, 50.0, 10.0, 10.0));
        }
    });
    until(&mut [(&mut la, &mut a), (&mut lb, &mut b)], "the move at A", |l| {
        l[0].1.doc().slides[0].shape(id).and_then(|s| s.xfrm).is_some_and(|x| x.x == 200.0)
    });

    // A viewer is let in but can't change anything; a bad token isn't let in.
    let mut v = Person::new(token("deck-1", "p-v", "Vi", "view"));
    let mut lv = NativeLink::connect(&url, Arc::new(HttpStore::new(&media_base, &v.token.clone())), NetConfig::default());
    until(&mut [(&mut lv, &mut v)], "the viewer in", |l| l[0].1.client.is_some());
    let mut x = Person::new("not.a.token".into());
    let mut lx = NativeLink::connect(&url, Arc::new(HttpStore::new(&media_base, "")), NetConfig::default());
    until(&mut [(&mut lx, &mut x)], "the refusal", |l| l[0].0.status().state == State::Refused);
    assert!(x.refused.is_some());

    // Everyone leaves: a version with the picture and who edited it.
    for l in [&mut la, &mut lb, &mut lv] {
        l.close();
    }
    let storage = DirStorage::new(data.join("decks")).unwrap();
    let end = Instant::now() + Duration::from_secs(20);
    while storage.versions("deck-1").is_empty() {
        assert!(Instant::now() < end, "no version saved");
        std::thread::sleep(Duration::from_millis(20));
    }
    let (file, who) = storage.versions("deck-1").remove(0);
    let saved = deckcraft_format::load(&std::fs::read(file).unwrap()).unwrap();
    assert!(saved.media.iter().any(|m| *m.data == png), "the version has the picture's bytes");
    assert!(saved.slides[0].shape(id).is_some());
    let ids: Vec<&str> = who.iter().map(|e| e.id.as_str()).collect();
    assert!(ids.contains(&"p-a") && ids.contains(&"p-b") && !ids.contains(&"p-v"), "editors: {ids:?}");
    assert!(storage.load("deck-1").unwrap().is_some());
    running.stop();
}

/// A connection straight into the hub.
struct Line {
    conn: u64,
    rx: Receiver<Out>,
}

impl Line {
    fn join(hub: &mut Hub, conn: u64, hello: Hello, claims: Claims) -> Line {
        let (tx, rx) = sync_channel(1024);
        hub.handle(HubIn::Join { conn, hello, claims, out: tx });
        Line { conn, rx }
    }

    fn messages(&self) -> Vec<ServerMsg> {
        self.rx.try_iter().filter_map(|o| if let Out::Msg(b) = o { message::decode(&b, usize::MAX).ok() } else { None }).collect()
    }
}

fn claims(sub: &str) -> Claims {
    Claims { deck: "deck-2".into(), sub: sub.into(), name: sub.into(), role: "edit".into(), exp: token::now_secs() + 600, agent: false }
}

#[test]
fn a_crash_loses_nothing_the_journal_brings_the_session_back_and_people_resume() {
    let data = dir("crash");
    let mut hub = Hub::new(config(&data));
    let line = Line::join(&mut hub, 1, Hello::new("", ""), claims("p-a"));
    let welcome = line.messages().into_iter().find(|m| matches!(m, ServerMsg::Welcome { .. })).unwrap();
    let mut a = Client::join(welcome).unwrap();
    let mut ids = vec![];
    for i in 0..5 {
        let mut d = (**a.document()).clone();
        ids.push(rect(&mut d, f64::from(i) * 20.0));
        let msg = a.edit(&Arc::new(d)).unwrap().unwrap();
        hub.handle(HubIn::Msg { conn: line.conn, msg });
        for m in line.messages() {
            a.receive(m, &NoRecompute).unwrap();
        }
    }
    assert_eq!(a.pending(), 0);
    let seq = a.seq();
    // The process dies: no stop, no version.
    drop(hub);
    assert!(DirStorage::new(data.join("decks")).unwrap().versions("deck-2").is_empty());
    // Even with sessions kept no time at all, one holding unsaved edits isn't removed.
    let mut keep_none = config(&data);
    keep_none.keep = Duration::ZERO;
    let mut hub = Hub::new(keep_none);
    assert_eq!(hub.open_decks(), vec![("deck-2".to_string(), 0)], "restored from its journal");
    // A comes back on a new connection and resumes: only what it missed (nothing) is sent.
    a.disconnect();
    let ClientMsg::Hello(hello) = a.reconnect(Hello::new("", "")) else { panic!("not a hello") };
    let line = Line::join(&mut hub, 2, hello, claims("p-a"));
    let msgs = line.messages();
    let Some(ServerMsg::Welcome { seq: s, catch_up, client_id, .. }) = msgs.iter().find(|m| matches!(m, ServerMsg::Welcome { .. })).cloned() else {
        panic!("no welcome")
    };
    assert_eq!(s, seq);
    assert_eq!(client_id, a.id(), "the same client");
    assert!(matches!(catch_up, deckcraft_collab::CatchUp::Delta(ref d) if d.is_empty()));
    for m in msgs {
        a.receive(m, &NoRecompute).unwrap();
    }
    for id in &ids {
        assert!(a.document().slides[0].shape(*id).is_some());
    }
    // Nobody comes back after another crash: the version is saved when the session closes.
    drop(hub);
    let mut cfg = config(&data);
    cfg.linger = Duration::ZERO;
    let mut hub = Hub::new(cfg);
    hub.housekeeping(Instant::now() + Duration::from_secs(1));
    assert!(hub.open_decks().is_empty());
    let storage = DirStorage::new(data.join("decks")).unwrap();
    let v = storage.versions("deck-2");
    assert_eq!(v.len(), 1);
    let saved = deckcraft_format::load(&std::fs::read(&v[0].0).unwrap()).unwrap();
    assert_eq!(saved.slides[0].shapes.len(), Presentation::default().slides[0].shapes.len() + 5);
    assert_eq!(v[0].1.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(), vec!["p-a"]);
}

#[test]
fn stopping_saves_a_version_with_people_still_in_and_they_resume_into_the_next_server() {
    let data = dir("stop");
    let mut hub = Hub::new(config(&data));
    let line = Line::join(&mut hub, 1, Hello::new("", ""), claims("p-a"));
    let welcome = line.messages().into_iter().find(|m| matches!(m, ServerMsg::Welcome { .. })).unwrap();
    let mut a = Client::join(welcome).unwrap();
    let mut d = (**a.document()).clone();
    let id = rect(&mut d, 40.0);
    hub.handle(HubIn::Msg { conn: line.conn, msg: a.edit(&Arc::new(d)).unwrap().unwrap() });
    for m in line.messages() {
        a.receive(m, &NoRecompute).unwrap();
    }
    hub.stop();
    assert!(line.rx.try_iter().any(|o| matches!(o, Out::Close(_))), "connections are closed");
    let storage = DirStorage::new(data.join("decks")).unwrap();
    let v = storage.versions("deck-2");
    assert_eq!(v.len(), 1, "a version on stopping");
    assert_eq!(v[0].1.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(), vec!["p-a"]);
    assert!(deckcraft_format::load(&std::fs::read(&v[0].0).unwrap()).unwrap().slides[0].shape(id).is_some());
    // The next server: the same session, resumed by delta.
    let mut hub = Hub::new(config(&data));
    a.disconnect();
    let ClientMsg::Hello(hello) = a.reconnect(Hello::new("", "")) else { panic!("not a hello") };
    let line = Line::join(&mut hub, 2, hello, claims("p-a"));
    let Some(ServerMsg::Welcome { client_id, catch_up, .. }) = line.messages().into_iter().find(|m| matches!(m, ServerMsg::Welcome { .. })) else {
        panic!("no welcome")
    };
    assert_eq!(client_id, a.id());
    assert!(matches!(catch_up, deckcraft_collab::CatchUp::Delta(_)));
}

#[test]
fn http_storage_loads_and_posts_versions_as_multipart() {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        let mut seen = vec![];
        for (i, s) in listener.incoming().take(3).enumerate() {
            let mut s = s.unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut req = vec![];
            let mut buf = [0u8; 65536];
            loop {
                let n = s.read(&mut buf).unwrap_or(0);
                req.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&req).to_string();
                let Some(end) = text.find("\r\n\r\n") else { if n == 0 { break } else { continue } };
                let len = text[..end]
                    .lines()
                    .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap()))
                    .unwrap_or(0);
                if req.len() >= end + 4 + len || n == 0 {
                    break;
                }
            }
            seen.push(String::from_utf8_lossy(&req).to_string());
            let reply: &[u8] = match i {
                0 => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                1 => b"HTTP/1.1 201 Created\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                _ => b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nDECK",
            };
            s.write_all(reply).unwrap();
        }
        seen
    });
    let st = crate::storage::HttpStorage::new(&base, "service-token");
    assert_eq!(st.load("d1").unwrap(), None);
    let editors = vec![crate::storage::Editor { id: "u1".into(), name: "Ada".into() }];
    st.save_version("d1", b"deck bytes", &editors).unwrap();
    assert_eq!(st.load("d1").unwrap(), Some(b"DECK".to_vec()));
    let seen = server.join().unwrap();
    assert!(seen[0].starts_with("GET /decks/d1/current "));
    assert!(seen[0].to_ascii_lowercase().contains("authorization: bearer service-token"));
    let post = &seen[1];
    assert!(post.starts_with("POST /decks/d1/versions "));
    assert!(post.contains("multipart/form-data; boundary="));
    assert!(post.contains("name=\"editors\"") && post.contains(r#"[{"id":"u1","name":"Ada"}]"#));
    assert!(post.contains("name=\"file\"; filename=\"d1.deckcraft\"") && post.contains("deck bytes"));
}

fn claims_for(deck: &str, sub: &str) -> Claims {
    Claims { deck: deck.into(), sub: sub.into(), name: sub.into(), role: "edit".into(), exp: token::now_secs() + 600, agent: false }
}

/// Join `deck` as `sub` on connection `conn`, with the client the welcome makes.
fn joined(hub: &mut Hub, conn: u64, deck: &str, sub: &str) -> (Line, Client) {
    let line = Line::join(hub, conn, Hello::new("", ""), claims_for(deck, sub));
    let welcome = line.messages().into_iter().find(|m| matches!(m, ServerMsg::Welcome { .. })).unwrap();
    (line, Client::join(welcome).unwrap())
}

/// Send `msgs` from `client` on `line` and hand it what comes back, until quiet.
fn exchange(hub: &mut Hub, line: &Line, client: &mut Client, msgs: Vec<ClientMsg>) {
    let mut msgs = msgs;
    loop {
        for m in line.messages() {
            msgs.extend(client.receive(m, &NoRecompute).unwrap());
        }
        if msgs.is_empty() {
            return;
        }
        for msg in std::mem::take(&mut msgs) {
            hub.handle(HubIn::Msg { conn: line.conn, msg });
        }
    }
}

fn add_rect(client: &mut Client, x: f64) -> (ShapeId, Option<ClientMsg>) {
    let mut d = (**client.document()).clone();
    let id = rect(&mut d, x);
    (id, client.edit(&Arc::new(d)).unwrap())
}

#[test]
fn someone_offline_after_the_deck_unloaded_comes_back_into_the_same_session_and_their_edits_go_in() {
    let data = dir("away");
    let mut cfg = config(&data);
    cfg.linger = Duration::ZERO;
    let mut hub = Hub::new(cfg.clone());
    let (_la, mut a) = joined(&mut hub, 1, "deck-3", "p-a");
    let (lb, mut b) = joined(&mut hub, 2, "deck-3", "p-b");
    // A loses its connection and edits on.
    hub.handle(HubIn::Left { conn: 1 });
    a.disconnect();
    let (mine, msg) = add_rect(&mut a, 5.0);
    assert!(msg.is_none(), "queued while offline");
    // B edits and leaves: nobody is in, the deck is saved and unloaded; even the server restarts.
    let (theirs, msg) = add_rect(&mut b, 60.0);
    exchange(&mut hub, &lb, &mut b, msg.into_iter().collect());
    hub.handle(HubIn::Left { conn: 2 });
    hub.housekeeping(Instant::now() + Duration::from_secs(1));
    assert!(hub.open_decks().is_empty(), "unloaded");
    drop(hub);
    let mut hub = Hub::new(cfg);
    assert!(hub.open_decks().is_empty(), "nothing unsaved to restore at start");
    // A comes back: the same session; its edit goes in after B's.
    let ClientMsg::Hello(hello) = a.reconnect(Hello::new("", "")) else { panic!("not a hello") };
    let la = Line::join(&mut hub, 3, hello, claims_for("deck-3", "p-a"));
    exchange(&mut hub, &la, &mut a, vec![]);
    assert!(a.take_notices().is_empty(), "nothing lost");
    assert_eq!(a.pending(), 0);
    let shapes = &a.document().slides[0];
    assert!(shapes.shape(mine).is_some() && shapes.shape(theirs).is_some());
}

#[test]
fn a_file_changed_outside_while_the_deck_was_unloaded_starts_a_new_session() {
    let data = dir("outside");
    let mut cfg = config(&data);
    cfg.linger = Duration::ZERO;
    let mut hub = Hub::new(cfg.clone());
    let (la, mut a) = joined(&mut hub, 1, "deck-4", "p-a");
    let (_, msg) = add_rect(&mut a, 5.0);
    exchange(&mut hub, &la, &mut a, msg.into_iter().collect());
    hub.handle(HubIn::Left { conn: 1 });
    hub.housekeeping(Instant::now() + Duration::from_secs(1));
    a.disconnect();
    // Someone else writes the deck in storage: three shapes, none of A's.
    let mut other = Presentation::default();
    for x in [0.0, 30.0, 60.0] {
        rect(&mut other, x);
    }
    cfg.storage.save_version("deck-4", &deckcraft_format::save(&other).unwrap(), &[]).unwrap();
    let ClientMsg::Hello(hello) = a.reconnect(Hello::new("", "")) else { panic!("not a hello") };
    let line = Line::join(&mut hub, 2, hello, claims_for("deck-4", "p-a"));
    exchange(&mut hub, &line, &mut a, vec![]);
    assert_eq!(a.document().slides[0].shapes.len(), other.slides[0].shapes.len(), "the file as it is now");
}

#[test]
fn media_go_only_to_the_deck_that_has_them_and_a_batch_needs_its_pictures_uploaded_for_its_deck() {
    let data = dir("media");
    let cfg = config(&data);
    let mut hub = Hub::new(cfg.clone());
    let png: Vec<u8> = (0..5000u32).map(|i| (i * 7 % 251) as u8).collect();
    let h = deckcraft_collab::media::hash(&png);
    let ask = |hub: &mut Hub, deck: &str, put: bool| {
        let (tx, rx) = channel();
        hub.handle(HubIn::Media { deck: deck.into(), hash: h.clone(), put, reply: tx });
        rx.recv().unwrap()
    };
    // X's person uploads the picture for X.
    let (_lx, _x) = joined(&mut hub, 1, "deck-x", "p-x");
    cfg.media.put(&h, &png).unwrap();
    ask(&mut hub, "deck-x", true).unwrap();
    assert!(ask(&mut hub, "deck-x", false).is_ok());
    // Y's person knows the hash: they may not fetch it, nor use it in Y without uploading it.
    let (ly, mut y) = joined(&mut hub, 2, "deck-y", "p-y");
    assert!(ask(&mut hub, "deck-y", false).is_err());
    let picture = |c: &mut Client| {
        let mut d = (**c.document()).clone();
        d.add_media("p.png", "image/png", png.clone());
        c.edit(&Arc::new(d)).unwrap().unwrap()
    };
    let seq = y.seq();
    let msg = picture(&mut y);
    exchange(&mut hub, &ly, &mut y, vec![msg]);
    assert!(y.take_notices().iter().any(|n| n.message().contains("media store")), "refused");
    assert_eq!((y.seq(), y.document().media.len()), (seq, 0));
    // Uploaded for Y: it goes in, and Y's people may fetch it.
    ask(&mut hub, "deck-y", true).unwrap();
    let msg = picture(&mut y);
    exchange(&mut hub, &ly, &mut y, vec![msg]);
    assert_eq!(y.document().media.len(), 1);
    assert!(ask(&mut hub, "deck-y", false).is_ok());
    // An unloaded deck answers nothing.
    assert!(ask(&mut hub, "deck-z", false).is_err());
}

#[test]
fn a_deck_is_read_off_the_hub_thread_and_people_join_once_it_is_in() {
    let data = dir("loader");
    let (tx, rx) = channel();
    let mut hub = Hub::new(config(&data)).with_loader(tx);
    let a = Line::join(&mut hub, 1, Hello::new("", ""), claims_for("deck-5", "p-a"));
    let b = Line::join(&mut hub, 2, Hello::new("", ""), claims_for("deck-5", "p-b"));
    assert!(a.messages().is_empty() && b.messages().is_empty(), "nobody is welcomed before the deck is read");
    assert!(hub.open_decks().is_empty());
    let loaded = rx.recv_timeout(Duration::from_secs(20)).unwrap();
    assert!(matches!(loaded, HubIn::Loaded(_)));
    hub.handle(loaded);
    for l in [&a, &b] {
        assert!(l.messages().iter().any(|m| matches!(m, ServerMsg::Welcome { .. })));
    }
    assert_eq!(hub.open_decks(), vec![("deck-5".to_string(), 2)]);
}

#[test]
fn presence_is_passed_on_never_journaled_and_a_full_line_just_misses_it() {
    let data = dir("presence");
    let mut hub = Hub::new(config(&data));
    let (la, _a) = joined(&mut hub, 1, "deck-6", "p-a");
    let (lb, _b) = joined(&mut hub, 2, "deck-6", "p-b");
    let _ = la.messages();
    let here = Presence { slide: Some(1), pointer: Some((10.0, 20.0)), selection: vec![3], ..Default::default() };
    hub.handle(HubIn::Msg { conn: 1, msg: ClientMsg::Presence(here.clone()) });
    assert!(lb.messages().iter().any(|m| matches!(m, ServerMsg::Presence { presence, .. } if *presence == here)));
    assert!(!la.messages().iter().any(|m| matches!(m, ServerMsg::Presence { .. })), "not back to its sender");
    let journal = std::fs::read_to_string(data.join("sessions").join("deck-6").join("journal.jsonl")).unwrap_or_default();
    assert!(!journal.contains("presence") && !journal.contains("pointer"));
    // A line with no room left after its welcome, A's presence and who is in: presence isn't a
    // reason to drop it.
    let (tx, rx) = sync_channel(3);
    hub.handle(HubIn::Join { conn: 3, hello: Hello::new("", ""), claims: claims_for("deck-6", "p-c"), out: tx });
    for x in 0..5 {
        hub.handle(HubIn::Msg { conn: 1, msg: ClientMsg::Presence(Presence { pointer: Some((f64::from(x), 0.0)), ..here.clone() }) });
    }
    assert_eq!(hub.open_decks(), vec![("deck-6".to_string(), 3)], "still in");
    drop(rx);
}

#[test]
fn people_carry_who_signed_them_in_and_two_tabs_of_one_person_share_it() {
    let data = dir("subs");
    let mut hub = Hub::new(config(&data));
    let (l1, _) = joined(&mut hub, 1, "deck-7", "u-ada");
    let (_l2, _) = joined(&mut hub, 2, "deck-7", "u-ada");
    let (_l3, _) = joined(&mut hub, 3, "deck-7", "u-bo");
    let people = l1.messages().into_iter().rev().find_map(|m| if let ServerMsg::People { people } = m { Some(people) } else { None }).unwrap();
    let subs: Vec<&str> = people.iter().map(|p| p.sub.as_str()).collect();
    assert_eq!(subs, vec!["u-ada", "u-ada", "u-bo"], "two tabs, one person: two ids, one sub");
    assert_ne!(people[0].id, people[1].id);
}

#[test]
fn the_servers_requests_to_an_outside_media_store_name_the_deck() {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        let mut seen = vec![];
        for _ in 0..2 {
            let (mut s, _) = listener.accept().unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut buf = [0u8; 4096];
            let n = s.read(&mut buf).unwrap_or(0);
            s.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
            seen.push(String::from_utf8_lossy(&buf[..n]).to_string());
        }
        seen
    });
    let mut cfg = config(&dir("outside-media"));
    cfg.media_http = Some(Arc::new(HttpStore::new(&base, "service-token")));
    let h = deckcraft_collab::media::hash(b"a picture");
    assert_eq!(cfg.media_for("deck-m").get(&h).unwrap(), None);
    assert!(!cfg.media_for("deck-m").has(&h).unwrap());
    let seen = server.join().unwrap();
    assert!(seen[0].starts_with(&format!("GET /media/{h}?deck=deck-m ")), "{}", seen[0]);
    assert!(seen[1].starts_with(&format!("HEAD /media/{h}?deck=deck-m ")), "asked without fetching: {}", seen[1]);
}

#[test]
fn an_agent_leaving_saves_a_version_with_people_still_in_and_the_deck_says_who_holds_it() {
    let data = dir("agent");
    let mut hub = Hub::new(config(&data));
    let ask = |hub: &mut Hub, deck: &str| {
        let (tx, rx) = channel();
        hub.handle(HubIn::Deck(deck.into(), tx));
        rx.recv().unwrap()
    };
    let s = ask(&mut hub, "deck-agent");
    assert!(!s.held && s.people == 0, "not held before anyone joins");
    let (_la, _a) = joined(&mut hub, 1, "deck-agent", "p-a");
    let mut agent_claims = claims_for("deck-agent", "agent:p-a");
    agent_claims.name = "Ada's agent".into();
    agent_claims.agent = true;
    let lg = Line::join(&mut hub, 2, Hello::new("", ""), agent_claims);
    let welcome = lg.messages().into_iter().find(|m| matches!(m, ServerMsg::Welcome { .. })).unwrap();
    let mut g = Client::join(welcome).unwrap();
    let s = ask(&mut hub, "deck-agent");
    assert!(s.held && s.people == 2);
    let (id, msg) = add_rect(&mut g, 30.0);
    exchange(&mut hub, &lg, &mut g, msg.into_iter().collect());
    let storage = DirStorage::new(data.join("decks")).unwrap();
    assert!(storage.versions("deck-agent").is_empty(), "no version while it is in");
    hub.handle(HubIn::Left { conn: 2 });
    let v = storage.versions("deck-agent");
    assert_eq!(v.len(), 1, "the agent's leaving saved a version, with the person still in");
    assert_eq!(v[0].1.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), vec!["Ada's agent"]);
    assert!(deckcraft_format::load(&std::fs::read(&v[0].0).unwrap()).unwrap().slides[0].shape(id).is_some());
    // A person leaving with others in saves nothing (nothing changed, and they are no agent).
    let s = ask(&mut hub, "deck-agent");
    assert!(s.held && s.people == 1);
    // Its claims say `agent` only when it is one.
    let t = token::sign(&claims_for("d", "p"), SECRET).unwrap();
    let body = t.split('.').nth(1).unwrap();
    use base64::Engine as _;
    let json = String::from_utf8(base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(body).unwrap()).unwrap();
    assert!(!json.contains("agent"), "{json}");
}
