//! The hub: one thread that owns a session ([`deckcraft_collab::Server`]) per open deck and
//! routes messages between it and the connections. A deck is loaded on a thread of its own when
//! its first person joins (from its session files, else from storage), and they join once it is
//! in; every change to a session's lasting state is in its journal before anyone hears of it (a
//! batch that can't be written is refused); a version is saved on the last leave, every few
//! minutes while the deck is edited, and on stopping. A deck nobody is in stays loaded a while,
//! then unloads; its session files stay (for [`Config::keep`]), so someone who was away comes back
//! into the same session and their queued edits go in on top of everyone else's. Presence is
//! passed on and never stored; a connection too far behind for it just misses it.
//!
//! After FigCraft's `crates/collab-net/src/hub.rs` (MIT OR Apache-2.0), cut to document sync.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, SyncSender, TrySendError};
use std::time::{Duration, Instant, SystemTime};

use deckcraft_collab::media::{EMPTY_HASH, hashes_in};
use deckcraft_collab::message::{self, ClientMsg, Hello, ServerMsg};
use deckcraft_collab::{Change, Gate, Journal, Outgoing, Presentation, Server};
use deckcraft_collab_net::MediaStore;
use serde::Serialize;

use crate::config::Config;
use crate::persist::{Line, Persist, Saved};
use crate::storage::Editor;
use crate::token::Claims;

/// To a connection's writer.
#[derive(Debug)]
pub enum Out {
    Msg(Vec<u8>),
    /// Close with a reason.
    Close(String),
}

/// To the hub.
pub enum HubIn {
    /// A connection said hello with a valid token.
    Join {
        conn: u64,
        hello: Hello,
        claims: Claims,
        out: SyncSender<Out>,
    },
    Msg {
        conn: u64,
        msg: ClientMsg,
    },
    Left {
        conn: u64,
    },
    /// Save everything and stop; the answer says it is done.
    Stop(Sender<()>),
    Health(Sender<Health>),
    /// Whether `deck` is held (loaded, or being loaded) and how many are in it.
    Deck(String, Sender<DeckState>),
    /// A deck the loader thread read.
    Loaded(Loaded),
    /// A media request signed in for `deck`: may it get `hash` (`put` false), or did it just keep
    /// it (`put` true: the deck may use it from now on)?
    Media {
        deck: String,
        hash: String,
        put: bool,
        reply: Sender<Result<(), String>>,
    },
}

/// A deck read on the loader thread, or why it couldn't be.
pub struct Loaded {
    deck: String,
    result: Result<Box<Deck>, String>,
}

/// What the health endpoint says.
#[derive(Clone, Debug, Serialize)]
pub struct Health {
    pub ok: bool,
    pub decks: usize,
    pub people: usize,
}

/// What the deck endpoint says of one deck: whether this server holds it (an edit to its file
/// elsewhere would be overwritten by the session's next version) and how many are in it.
#[derive(Clone, Debug, Serialize)]
pub struct DeckState {
    pub deck: String,
    pub held: bool,
    pub people: usize,
}

struct Conn {
    deck: String,
    client: u32,
    out: SyncSender<Out>,
    /// A person's agent (its token says so): its leaving saves a version.
    agent: bool,
}

/// Someone waiting for their deck to load.
struct Waiting {
    conn: u64,
    hello: Hello,
    claims: Claims,
    out: SyncSender<Out>,
}

struct Deck {
    server: Server,
    persist: Persist,
    who: BTreeMap<u32, Editor>,
    editors: BTreeSet<Editor>,
    dirty: bool,
    /// The content hashes this deck may use and its people may fetch: its pictures when it was
    /// opened, everything uploaded for it, everything its batches brought in (deleted pictures
    /// stay, as undo brings them back).
    media: BTreeSet<String>,
    /// The SHA-256 of the file in storage as this session last read or wrote it.
    stored: Option<String>,
    last_version: Instant,
    empty_since: Option<Instant>,
    /// A failed save is tried again from then.
    retry_at: Option<Instant>,
    conns: BTreeMap<u32, u64>,
}

pub struct Hub {
    cfg: Config,
    decks: BTreeMap<String, Deck>,
    conns: HashMap<u64, Conn>,
    /// Decks being read, and who waits to join them.
    loading: BTreeMap<String, Vec<Waiting>>,
    /// Where the loader thread reports (`None`: decks load on the hub thread).
    loader: Option<Sender<HubIn>>,
    last_expiry: Instant,
}

fn core_limits() -> deckcraft_collab::Limits {
    deckcraft_collab::Limits::default()
}

/// Whether a journal holds something no version has (accepted batches since the last one).
fn unsaved(saved: &Saved, lines: &[Line]) -> bool {
    saved.dirty || lines.iter().any(|l| matches!(l, Line::J(Journal::Accepted(_))))
}

/// Read `deck`: its session files (the session it had, its journal replayed), or a new session
/// from storage (also when the file in storage was changed by something else since the session
/// last saw it and the session has nothing unsaved).
fn load(cfg: &Config, deck: &str) -> Result<Deck, String> {
    let mut persist = Persist::new(&cfg.data.join("sessions"), deck);
    let now = Instant::now();
    if let Some((saved, lines)) = persist.load()? {
        let changed = match (&saved.stored, unsaved(&saved, &lines)) {
            (Some(stored), false) => cfg.storage.load(deck)?.is_some_and(|b| deckcraft_collab::media::hash(&b) != *stored),
            _ => false,
        };
        if !changed {
            return restore(saved, lines, persist, now);
        }
        log::info!("event=changed_outside deck={deck}");
        persist.remove();
    }
    let bytes = cfg.storage.load(deck)?;
    let doc = match &bytes {
        Some(b) => deckcraft_format::load(b).map_err(|e| format!("deck {deck} doesn't read: {e}"))?,
        None => Presentation::default(),
    };
    let server = Server::new(doc, "", core_limits()).map_err(|e| format!("deck {deck} can't be shared: {e}"))?;
    // Its pictures go in the media store: people joining get only their hashes.
    let mut media = BTreeSet::new();
    let store = cfg.media_for(deck);
    for m in &server.document().media {
        let h = server.replica().media_hash(m.id.0).unwrap_or_default();
        if !m.data.is_empty() && !store.has(&h).unwrap_or(false) {
            store.put(&h, &m.data)?;
        }
        media.insert(h);
    }
    let mut d = Deck {
        server,
        persist,
        who: BTreeMap::new(),
        editors: BTreeSet::new(),
        dirty: false,
        media,
        stored: bytes.as_deref().map(deckcraft_collab::media::hash),
        last_version: now,
        empty_since: Some(now),
        retry_at: None,
        conns: BTreeMap::new(),
    };
    let saved = d.saved()?;
    d.persist.write_state(&saved)?;
    d.server.journaling(true);
    Ok(d)
}

/// A session carried on from its files.
fn restore(saved: Saved, lines: Vec<Line>, persist: Persist, now: Instant) -> Result<Deck, String> {
    let mut server = Server::restore(saved.state, "", core_limits()).map_err(|e| e.to_string())?;
    let (mut who, mut editors, mut dirty, mut media) = (saved.who, saved.editors, saved.dirty, saved.media);
    for l in lines {
        match l {
            Line::J(j) => {
                if let Journal::Accepted(a) = &j {
                    editors.extend(who.get(&a.author).cloned());
                    media.extend(hashes_in(&a.changes));
                    dirty = true;
                }
                server.replay(j).map_err(|e| e.to_string())?;
            }
            Line::Who { client, editor } => {
                who.insert(client, editor);
            }
            Line::Versioned => {
                editors.clear();
                dirty = false;
            }
            Line::Media { hash } => {
                media.insert(hash);
            }
        }
    }
    // Session files from before media were listed: the deck's own.
    for m in &server.document().media {
        media.extend(server.replica().media_hash(m.id.0));
    }
    server.journaling(true);
    Ok(Deck {
        server,
        persist,
        who,
        editors,
        dirty,
        media,
        stored: saved.stored,
        last_version: now,
        empty_since: Some(now),
        retry_at: None,
        conns: BTreeMap::new(),
    })
}

/// What the hub checks and records for a deck before a batch goes in: its pictures are this
/// deck's (or, with a media store elsewhere, in that store), and it is in the journal.
struct DeckGate<'a> {
    persist: &'a mut Persist,
    media: &'a mut BTreeSet<String>,
    store: &'a dyn MediaStore,
    /// The media store is this server's: only what was uploaded for this deck counts.
    local: bool,
}

impl Gate for DeckGate<'_> {
    fn check(&mut self, _from: u32, changes: &[Change]) -> Result<(), String> {
        let mut learned = vec![];
        for h in hashes_in(changes) {
            if h == EMPTY_HASH || self.media.contains(&h) {
                continue;
            }
            // Uploaded straight to a store elsewhere: it is there.
            if !self.local && self.store.has(&h).unwrap_or(false) {
                learned.push(Line::Media { hash: h.clone() });
                self.media.insert(h);
                continue;
            }
            return Err("a picture it uses isn't in the media store".into());
        }
        if let Err(e) = self.persist.append(&learned) {
            log::warn!("event=journal_failed what=media error={e}");
        }
        Ok(())
    }

    fn record(&mut self, entry: &Journal) -> Result<(), String> {
        self.persist.append(&[Line::J(entry.clone())])
    }

    fn records(&self) -> bool {
        true
    }
}

fn refuse(out: &SyncSender<Out>, reason: &str) {
    if let Ok(b) = message::encode(&ServerMsg::Refused { reason: reason.to_string() }) {
        let _ = out.try_send(Out::Msg(b));
    }
    let _ = out.try_send(Out::Close(reason.to_string()));
}

impl Hub {
    /// A hub with the sessions that hold unsaved edits restored (people resume into them; a
    /// version is saved once they leave or the session unloads), and session files older than
    /// [`Config::keep`] removed. Decks load on the hub thread until [`with_loader`](Self::with_loader).
    pub fn new(cfg: Config) -> Hub {
        let mut hub = Hub { cfg, decks: BTreeMap::new(), conns: HashMap::new(), loading: BTreeMap::new(), loader: None, last_expiry: Instant::now() };
        hub.expire();
        let root = hub.cfg.data.join("sessions");
        for deck in Persist::decks(&root) {
            match Persist::new(&root, &deck).load() {
                Ok(Some((saved, lines))) if unsaved(&saved, &lines) => {}
                Ok(_) => continue,
                Err(e) => {
                    log::error!("event=restore_failed deck={deck} error={e}");
                    continue;
                }
            }
            match load(&hub.cfg, &deck) {
                Ok(d) => {
                    log::info!("event=restored deck={deck}");
                    hub.decks.insert(deck, d);
                }
                Err(e) => log::error!("event=restore_failed deck={deck} error={e}"),
            }
        }
        hub
    }

    /// Load decks on a thread of their own, reporting to the hub through `tx`.
    pub fn with_loader(mut self, tx: Sender<HubIn>) -> Hub {
        self.loader = Some(tx);
        self
    }

    /// Run until stopped.
    pub fn run(mut self, rx: &Receiver<HubIn>) {
        loop {
            match rx.recv_timeout(Duration::from_millis(500)) {
                Ok(HubIn::Stop(done)) => {
                    self.stop();
                    let _ = done.send(());
                    return;
                }
                Ok(m) => self.handle(m),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    self.stop();
                    return;
                }
            }
            self.housekeeping(Instant::now());
        }
    }

    pub fn handle(&mut self, m: HubIn) {
        match m {
            HubIn::Join { conn, hello, claims, out } => self.join(Waiting { conn, hello, claims, out }),
            HubIn::Msg { conn, msg } => self.message(conn, msg),
            HubIn::Left { conn } => self.left(conn),
            HubIn::Stop(done) => {
                self.stop();
                let _ = done.send(());
            }
            HubIn::Health(tx) => {
                let _ = tx.send(Health { ok: true, decks: self.decks.len(), people: self.conns.len() });
            }
            HubIn::Deck(deck, tx) => {
                let people = self.decks.get(&deck).map_or(0, |d| d.conns.len());
                let held = self.decks.contains_key(&deck) || self.loading.contains_key(&deck);
                let _ = tx.send(DeckState { deck, held, people });
            }
            HubIn::Loaded(Loaded { deck, result }) => self.loaded(&deck, result.map(|d| *d)),
            HubIn::Media { deck, hash, put, reply } => {
                let _ = reply.send(self.media(&deck, hash, put));
            }
        }
    }

    /// A media request for `deck`.
    fn media(&mut self, deck: &str, hash: String, put: bool) -> Result<(), String> {
        let Some(d) = self.decks.get_mut(deck) else {
            // Kept in the store all the same; nobody is in the session to use it.
            return if put { Ok(()) } else { Err("join the presentation's session first".into()) };
        };
        if put {
            if !d.media.contains(&hash) {
                if let Err(e) = d.persist.append(&[Line::Media { hash: hash.clone() }]) {
                    log::warn!("event=journal_failed deck={deck} what=media error={e}");
                }
                d.media.insert(hash);
            }
            return Ok(());
        }
        if d.media.contains(&hash) { Ok(()) } else { Err("no such media in this presentation".into()) }
    }

    /// Someone joins: at once when their deck is in, else once it is read.
    fn join(&mut self, w: Waiting) {
        if self.decks.contains_key(&w.claims.deck) {
            return self.join_loaded(w);
        }
        let deck = w.claims.deck.clone();
        let first = !self.loading.contains_key(&deck);
        self.loading.entry(deck.clone()).or_default().push(w);
        if !first {
            return;
        }
        match &self.loader {
            Some(tx) => {
                let (tx, cfg, name) = (tx.clone(), self.cfg.clone(), deck.clone());
                let spawned = std::thread::Builder::new().name("load".into()).spawn(move || {
                    let result = load(&cfg, &name).map(Box::new);
                    let _ = tx.send(HubIn::Loaded(Loaded { deck: name, result }));
                });
                if spawned.is_err() {
                    self.loaded(&deck, Err("can't start loading".into()));
                }
            }
            None => {
                let result = load(&self.cfg, &deck);
                self.loaded(&deck, result);
            }
        }
    }

    /// A deck was read: the people waiting for it join (or hear it can't be opened).
    fn loaded(&mut self, deck: &str, result: Result<Deck, String>) {
        let waiting = self.loading.remove(deck).unwrap_or_default();
        match result {
            Ok(d) => {
                // Loaded meanwhile another way (it can't be: only one load runs per deck).
                self.decks.entry(deck.to_string()).or_insert(d);
                for w in waiting {
                    self.join_loaded(w);
                }
            }
            Err(e) => {
                log::error!("event=open_failed deck={deck} error={e}");
                for w in waiting {
                    refuse(&w.out, "this presentation can't be opened right now: try again in a moment");
                }
            }
        }
    }

    fn join_loaded(&mut self, w: Waiting) {
        let Waiting { conn, mut hello, claims, out } = w;
        let Some(d) = self.decks.get_mut(&claims.deck) else { return };
        if d.conns.len() >= self.cfg.limits.max_people {
            refuse(&out, "the session is full");
            return;
        }
        hello.name = claims.name.chars().take(64).collect();
        let access = claims.access().unwrap_or(deckcraft_collab::Access::View);
        let (id, outs) = match d.server.join_as(hello, access) {
            Ok(x) => x,
            Err(ServerMsg::Refused { reason }) => {
                refuse(&out, &reason);
                return;
            }
            Err(_) => return,
        };
        let editor = Editor { id: claims.sub.clone(), name: claims.name.clone() };
        let mut lines: Vec<Line> = d.server.take_journal().into_iter().map(Line::J).collect();
        if d.who.get(&id) != Some(&editor) {
            d.who.insert(id, editor.clone());
            lines.push(Line::Who { client: id, editor });
        }
        // An id handed out that a restart wouldn't know could be handed out twice: no welcome
        // without it on disk.
        if let Err(e) = d.persist.append(&lines) {
            log::error!("event=journal_failed deck={} error={e}", claims.deck);
            d.server.leave(id);
            refuse(&out, "the session can't be recorded right now: try again in a moment");
            return;
        }
        // Someone resuming on a new connection before the old one closed: the old one goes.
        if let Some(old) = d.conns.insert(id, conn)
            && old != conn
            && let Some(c) = self.conns.remove(&old)
        {
            let _ = c.out.try_send(Out::Close("signed in elsewhere".into()));
        }
        d.empty_since = None;
        self.conns.insert(conn, Conn { deck: claims.deck.clone(), client: id, out, agent: claims.agent });
        log::info!("event=join deck={} client={id} sub={} role={}", claims.deck, claims.sub, claims.role);
        let deck = claims.deck.clone();
        self.deliver(&deck, outs);
        self.people(&deck);
    }

    fn message(&mut self, conn: u64, msg: ClientMsg) {
        let Some(c) = self.conns.get(&conn) else { return };
        let (deck, client) = (c.deck.clone(), c.client);
        let Some(d) = self.decks.get_mut(&deck) else { return };
        // Only a batch may ask the media store anything.
        let store = if matches!(msg, ClientMsg::Changes { .. }) { self.cfg.media_for(&deck) } else { self.cfg.media.clone() };
        let mut gate = DeckGate { persist: &mut d.persist, media: &mut d.media, store: &*store, local: self.cfg.serve_media };
        let outs = d.server.receive_with(client, msg, &mut gate);
        for o in &outs {
            if let Outgoing::All(ServerMsg::Changes(a)) = o {
                d.editors.extend(d.who.get(&a.author).cloned());
                d.dirty = true;
            }
        }
        // Refusals (what the gate didn't record itself).
        let lines: Vec<Line> = d.server.take_journal().into_iter().map(Line::J).collect();
        if let Err(e) = d.persist.append(&lines) {
            log::error!("event=journal_failed deck={deck} error={e}");
        }
        self.deliver(&deck, outs);
    }

    fn left(&mut self, conn: u64) {
        for waiting in self.loading.values_mut() {
            waiting.retain(|w| w.conn != conn);
        }
        let Some(c) = self.conns.remove(&conn) else { return };
        let Some(d) = self.decks.get_mut(&c.deck) else { return };
        if d.conns.get(&c.client) != Some(&conn) {
            return;
        }
        d.conns.remove(&c.client);
        d.server.leave(c.client);
        log::info!("event=leave deck={} client={}", c.deck, c.client);
        if d.conns.is_empty() {
            d.empty_since = Some(Instant::now());
            // The last one out: a version.
            let deck = c.deck.clone();
            self.save(&deck);
        } else {
            // A person's agent done with its work: what it did is a version of its own.
            if c.agent {
                self.save(&c.deck);
            }
            self.people(&c.deck);
        }
    }

    /// Tell everyone in `deck` who is there.
    fn people(&mut self, deck: &str) {
        let Some(d) = self.decks.get(deck) else { return };
        // Who each one is to the app that signed them in (two tabs of one person: one `sub`).
        let mut people = d.server.people();
        for p in &mut people {
            if let Some(e) = d.who.get(&p.id) {
                p.sub = e.id.clone();
            }
        }
        self.deliver(deck, vec![Outgoing::All(ServerMsg::People { people })]);
    }

    fn deliver(&mut self, deck: &str, outs: Vec<Outgoing>) {
        let Some(d) = self.decks.get(deck) else { return };
        let mut stuck = vec![];
        for o in outs {
            let (msg, to): (ServerMsg, Vec<u64>) = match o {
                Outgoing::To(id, m) => (m, d.conns.get(&id).copied().into_iter().collect()),
                Outgoing::All(m) => (m, d.conns.values().copied().collect()),
                Outgoing::Others(id, m) => (m, d.conns.iter().filter(|(c, _)| **c != id).map(|(_, k)| *k).collect()),
            };
            // Presence is only ever the latest: a connection too far behind misses it.
            let presence = matches!(msg, ServerMsg::Presence { .. });
            let Ok(bytes) = message::encode(&msg) else { continue };
            for k in to {
                let Some(c) = self.conns.get(&k) else { continue };
                match c.out.try_send(Out::Msg(bytes.clone())) {
                    Ok(()) => {}
                    Err(TrySendError::Full(_)) if presence => {}
                    Err(TrySendError::Full(_)) => stuck.push(k),
                    Err(TrySendError::Disconnected(_)) => {}
                }
            }
        }
        for k in stuck {
            log::info!("event=dropped conn={k} reason=stuck");
            // Its line goes (the writer ends once its queue is out) and it leaves the session.
            self.left(k);
        }
    }

    /// Save a version of `deck` if it changed since the last.
    fn save(&mut self, deck: &str) -> bool {
        let Some(d) = self.decks.get_mut(deck) else { return false };
        if !d.dirty {
            return true;
        }
        match d.version(&self.cfg, deck) {
            Ok(()) => {
                log::info!("event=saved deck={deck}");
                true
            }
            Err(e) => {
                log::error!("event=save_failed deck={deck} error={e}");
                d.retry_at = Some(Instant::now() + Duration::from_secs(30));
                false
            }
        }
    }

    pub fn housekeeping(&mut self, now: Instant) {
        let decks: Vec<String> = self.decks.keys().cloned().collect();
        for deck in decks {
            let Some(d) = self.decks.get(&deck) else { continue };
            if d.retry_at.is_some_and(|t| t > now) {
                continue;
            }
            let due = d.dirty && now.saturating_duration_since(d.last_version) >= self.cfg.save_every;
            let closing = d.empty_since.is_some_and(|t| now.saturating_duration_since(t) >= self.cfg.linger);
            if (due || closing) && !self.save(&deck) {
                continue;
            }
            // Unloaded; its session stays on disk for whoever comes back.
            if closing && let Some(mut d) = self.decks.remove(&deck) {
                if let Err(e) = d.saved().and_then(|s| d.persist.write_state(&s)) {
                    log::error!("event=state_failed deck={deck} error={e}");
                }
                log::info!("event=unloaded deck={deck}");
            }
        }
        if now.saturating_duration_since(self.last_expiry) >= Duration::from_secs(3600) {
            self.last_expiry = now;
            self.expire();
        }
    }

    /// Remove the session files of decks that aren't loaded and haven't been for [`Config::keep`].
    fn expire(&mut self) {
        let root = self.cfg.data.join("sessions");
        let now = SystemTime::now();
        for deck in Persist::decks(&root) {
            if self.decks.contains_key(&deck) || self.loading.contains_key(&deck) {
                continue;
            }
            let mut p = Persist::new(&root, &deck);
            // A session holding edits no version has (a crash, then a long stop) stays.
            let holds = |p: &Persist| p.load().map_or(true, |l| l.is_some_and(|(s, lines)| unsaved(&s, &lines)));
            if p.age(now).is_some_and(|age| age >= self.cfg.keep) && !holds(&p) {
                p.remove();
                log::info!("event=expired deck={deck}");
            }
        }
    }

    /// Save every deck and close every connection (people come back to the next server).
    pub fn stop(&mut self) {
        let decks: Vec<String> = self.decks.keys().cloned().collect();
        for deck in &decks {
            self.save(deck);
            if let Some(d) = self.decks.get_mut(deck)
                && let Err(e) = d.saved().and_then(|s| d.persist.write_state(&s))
            {
                log::error!("event=state_failed deck={deck} error={e}");
            }
        }
        for c in self.conns.values() {
            let _ = c.out.try_send(Out::Close("the server is restarting".into()));
        }
        for w in self.loading.values().flatten() {
            let _ = w.out.try_send(Out::Close("the server is restarting".into()));
        }
        self.conns.clear();
        self.loading.clear();
        log::info!("event=stopped decks={}", decks.len());
    }

    /// The open decks and how many people are in each.
    pub fn open_decks(&self) -> Vec<(String, usize)> {
        self.decks.iter().map(|(k, d)| (k.clone(), d.conns.len())).collect()
    }
}

impl Deck {
    fn saved(&self) -> Result<Saved, String> {
        Ok(Saved {
            state: self.server.state().map_err(|e| e.to_string())?,
            who: self.who.clone(),
            editors: self.editors.clone(),
            dirty: self.dirty,
            media: self.media.clone(),
            stored: self.stored.clone(),
        })
    }

    /// Write the deck as a version (its pictures fetched back from the media store: a version
    /// missing one isn't saved).
    fn version(&mut self, cfg: &Config, deck: &str) -> Result<(), String> {
        let mut doc = self.server.document().clone();
        for m in &mut doc.media {
            if !m.data.is_empty() {
                continue;
            }
            let h = self.server.replica().media_hash(m.id.0).unwrap_or_default();
            if h == EMPTY_HASH {
                continue;
            }
            let b = cfg.media_for(deck).get(&h)?.ok_or_else(|| format!("picture {h} ({}) isn't in the media store", m.name))?;
            m.data = std::sync::Arc::new(b);
        }
        doc.set_id_space(None);
        let bytes = deckcraft_format::save(&doc).map_err(|e| format!("can't write the deck: {e}"))?;
        let editors: Vec<Editor> = self.editors.iter().cloned().collect();
        cfg.storage.save_version(deck, &bytes, &editors)?;
        self.stored = Some(deckcraft_collab::media::hash(&bytes));
        self.editors.clear();
        self.dirty = false;
        self.retry_at = None;
        self.last_version = Instant::now();
        let saved = self.saved()?;
        if let Err(e) = self.persist.write_state(&saved) {
            log::error!("event=state_failed deck={deck} error={e}");
            self.persist.append(&[Line::Versioned])?;
        }
        Ok(())
    }
}
