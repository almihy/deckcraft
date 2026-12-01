//! The hub: one thread that owns a session ([`deckcraft_collab::Server`]) per open deck and
//! routes messages between it and the connections. A deck is loaded when its first person joins
//! (from its session files after a restart, else from storage); every change to a session's
//! lasting state is in its journal before anyone hears of it; a version is saved on the last
//! leave, every few minutes while the deck is edited, and on stopping; a deck nobody is in stays
//! loaded a while (people resume into it), then closes.
//!
//! After FigCraft's `crates/collab-net/src/hub.rs` (MIT OR Apache-2.0), cut to document sync.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, SyncSender, TrySendError};
use std::time::{Duration, Instant};

use deckcraft_collab::media::EMPTY_HASH;
use deckcraft_collab::message::{self, ClientMsg, Hello, ServerMsg};
use deckcraft_collab::{Journal, Outgoing, Presentation, Server};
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
}

/// What the health endpoint says.
#[derive(Clone, Debug, Serialize)]
pub struct Health {
    pub ok: bool,
    pub decks: usize,
    pub people: usize,
}

struct Conn {
    deck: String,
    client: u32,
    out: SyncSender<Out>,
}

struct Deck {
    server: Server,
    persist: Persist,
    who: BTreeMap<u32, Editor>,
    editors: BTreeSet<Editor>,
    dirty: bool,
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
}

fn core_limits() -> deckcraft_collab::Limits {
    deckcraft_collab::Limits::default()
}

impl Hub {
    /// A hub with the sessions found on disk restored (people resume into them).
    pub fn new(cfg: Config) -> Hub {
        let mut hub = Hub { cfg, decks: BTreeMap::new(), conns: HashMap::new() };
        let root = hub.cfg.data.join("sessions");
        for deck in Persist::decks(&root) {
            match hub.open(&deck) {
                Ok(()) => log::info!("event=restored deck={deck}"),
                Err(e) => log::error!("event=restore_failed deck={deck} error={e}"),
            }
        }
        hub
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
            HubIn::Join { conn, hello, claims, out } => self.join(conn, hello, &claims, out),
            HubIn::Msg { conn, msg } => self.message(conn, msg),
            HubIn::Left { conn } => self.left(conn),
            HubIn::Stop(done) => {
                self.stop();
                let _ = done.send(());
            }
            HubIn::Health(tx) => {
                let _ = tx.send(Health { ok: true, decks: self.decks.len(), people: self.conns.len() });
            }
        }
    }

    /// Load `deck` if it isn't open.
    fn open(&mut self, deck: &str) -> Result<(), String> {
        if self.decks.contains_key(deck) {
            return Ok(());
        }
        let persist = Persist::new(&self.cfg.data.join("sessions"), deck);
        let now = Instant::now();
        let d = match persist.load()? {
            Some((saved, lines)) => {
                let mut server = Server::restore(saved.state, "", core_limits()).map_err(|e| e.to_string())?;
                let (mut who, mut editors, mut dirty) = (saved.who, saved.editors, saved.dirty);
                for l in lines {
                    match l {
                        Line::J(j) => {
                            if let Journal::Accepted(a) = &j {
                                editors.extend(who.get(&a.author).cloned());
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
                    }
                }
                Deck { server, persist, who, editors, dirty, last_version: now, empty_since: Some(now), retry_at: None, conns: BTreeMap::new() }
            }
            None => {
                let doc = match self.cfg.storage.load(deck)? {
                    Some(bytes) => deckcraft_format::load(&bytes).map_err(|e| format!("deck {deck} doesn't read: {e}"))?,
                    None => Presentation::default(),
                };
                let server = Server::new(doc, "", core_limits()).map_err(|e| format!("deck {deck} can't be shared: {e}"))?;
                // Its pictures go in the media store: people joining get only their hashes.
                for m in &server.document().media {
                    let h = server.replica().media_hash(m.id.0).unwrap_or_default();
                    if !m.data.is_empty() && !self.cfg.media.has(&h).unwrap_or(false) {
                        self.cfg.media.put(&h, &m.data)?;
                    }
                }
                let mut d = Deck {
                    server,
                    persist,
                    who: BTreeMap::new(),
                    editors: BTreeSet::new(),
                    dirty: false,
                    last_version: now,
                    empty_since: Some(now),
                    retry_at: None,
                    conns: BTreeMap::new(),
                };
                let saved = d.saved()?;
                d.persist.write_state(&saved)?;
                d
            }
        };
        let mut d = d;
        d.server.journaling(true);
        self.decks.insert(deck.to_string(), d);
        Ok(())
    }

    fn join(&mut self, conn: u64, mut hello: Hello, claims: &Claims, out: SyncSender<Out>) {
        let refuse = |out: &SyncSender<Out>, reason: &str| {
            if let Ok(b) = message::encode(&ServerMsg::Refused { reason: reason.to_string() }) {
                let _ = out.try_send(Out::Msg(b));
            }
            let _ = out.try_send(Out::Close(reason.to_string()));
        };
        if let Err(e) = self.open(&claims.deck) {
            log::error!("event=open_failed deck={} error={e}", claims.deck);
            refuse(&out, "this presentation can't be opened right now: try again in a moment");
            return;
        }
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
        if let Err(e) = d.persist.append(&lines) {
            log::error!("event=journal_failed deck={} error={e}", claims.deck);
        }
        // Someone resuming on a new connection before the old one closed: the old one goes.
        if let Some(old) = d.conns.insert(id, conn)
            && old != conn
            && let Some(c) = self.conns.remove(&old)
        {
            let _ = c.out.try_send(Out::Close("signed in elsewhere".into()));
        }
        d.empty_since = None;
        self.conns.insert(conn, Conn { deck: claims.deck.clone(), client: id, out });
        log::info!("event=join deck={} client={id} sub={} role={}", claims.deck, claims.sub, claims.role);
        let deck = claims.deck.clone();
        self.deliver(&deck, outs);
        self.people(&deck);
    }

    fn message(&mut self, conn: u64, msg: ClientMsg) {
        let Some(c) = self.conns.get(&conn) else { return };
        let (deck, client) = (c.deck.clone(), c.client);
        let Some(d) = self.decks.get_mut(&deck) else { return };
        let outs = d.server.receive(client, msg);
        let journal = d.server.take_journal();
        if !journal.is_empty() {
            for j in &journal {
                if let Journal::Accepted(a) = j {
                    d.editors.extend(d.who.get(&a.author).cloned());
                    d.dirty = true;
                }
            }
            let lines: Vec<Line> = journal.into_iter().map(Line::J).collect();
            if let Err(e) = d.persist.append(&lines) {
                log::error!("event=journal_failed deck={deck} error={e}");
            }
        }
        self.deliver(&deck, outs);
    }

    fn left(&mut self, conn: u64) {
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
            self.people(&c.deck);
        }
    }

    /// Tell everyone in `deck` who is there.
    fn people(&mut self, deck: &str) {
        let Some(d) = self.decks.get(deck) else { return };
        let people = d.server.people();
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
            let Ok(bytes) = message::encode(&msg) else { continue };
            for k in to {
                let Some(c) = self.conns.get(&k) else { continue };
                match c.out.try_send(Out::Msg(bytes.clone())) {
                    Ok(()) => {}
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
            if closing && let Some(mut d) = self.decks.remove(&deck) {
                d.persist.remove();
                log::info!("event=closed deck={deck}");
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
        self.conns.clear();
        log::info!("event=stopped decks={}", decks.len());
    }

    /// The open decks and how many people are in each.
    pub fn open_decks(&self) -> Vec<(String, usize)> {
        self.decks.iter().map(|(k, d)| (k.clone(), d.conns.len())).collect()
    }
}

impl Deck {
    fn saved(&self) -> Result<Saved, String> {
        Ok(Saved { state: self.server.state().map_err(|e| e.to_string())?, who: self.who.clone(), editors: self.editors.clone(), dirty: self.dirty })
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
            let b = cfg.media.get(&h)?.ok_or_else(|| format!("picture {h} ({}) isn't in the media store", m.name))?;
            m.data = std::sync::Arc::new(b);
        }
        doc.set_id_space(None);
        let bytes = deckcraft_format::save(&doc).map_err(|e| format!("can't write the deck: {e}"))?;
        let editors: Vec<Editor> = self.editors.iter().cloned().collect();
        cfg.storage.save_version(deck, &bytes, &editors)?;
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
