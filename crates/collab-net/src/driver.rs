//! The connection logic of a live session's client, free of any socket so it runs (and is tested)
//! on every target: a [`Driver`] reacts to socket events and to the clock. Hello on open (the
//! engine resumes as the same client after a drop), reconnects with growing pauses, a ping every
//! keep-alive interval, a connection that goes silent counted as dropped, messages paced under
//! the server's rate limit (everything queued offline leaves at once otherwise), a batch that
//! uses a new picture held (with every batch after it) until the picture's bytes are uploaded, and
//! pictures the deck shows without their bytes fetched, and the participant's presence sent when
//! it changes, at most [`PRESENCE_INTERVAL`] apart (latest wins), beside the paced queue so a
//! batch waiting for its pictures never holds it up. The native and browser layers feed it their
//! sockets' events and run the media jobs it hands out.
//!
//! After FigCraft's `crates/collab-net/src/driver.rs`, `join.rs` and `throttle.rs`
//! (storytold/figcraft, MIT OR Apache-2.0), cut to document sync, media and presence.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use deckcraft_collab::media::hashes_in;
use deckcraft_collab::message::{self, ClientMsg, Person, Presence, ServerMsg};
use serde::Serialize;
// `std::time::Instant` natively; the browser's clock in the web build.
use web_time::Instant;

/// A WebSocket the driver opens, writes and closes; what it receives comes back through the
/// driver's event methods.
pub trait Socket {
    /// Start connecting to `url` (the driver closes the last connection first).
    fn open(&mut self, url: &str) -> Result<(), String>;
    /// Send one binary message; false when the connection can't take it.
    fn send(&mut self, bytes: &[u8]) -> bool;
    /// Close the connection; it reports nothing more.
    fn close(&mut self);
}

/// The live session the driver connects: the engine's (the app adapts its `Session`).
pub trait Peer {
    /// A connection is up: the next [`outgoing`](Self::outgoing) says hello.
    fn connected(&mut self);
    /// The connection dropped: editing goes on, what is done waits for the next one.
    fn dropped(&mut self);
    /// A message from the server.
    fn receive(&mut self, msg: ServerMsg);
    /// What to send (the user's finished edits, answers).
    fn outgoing(&mut self) -> Vec<ClientMsg>;
    /// The bytes with content hash `hash`, to upload.
    fn media(&self, hash: &str) -> Option<Arc<Vec<u8>>>;
    /// The content hashes of media shown without their bytes.
    fn missing_media(&self) -> Vec<String>;
    /// Fetched bytes arrived; false when they weren't wanted or aren't what the hash names.
    fn media_arrived(&mut self, hash: &str, bytes: Arc<Vec<u8>>) -> bool;
    /// Where the participant is now (sent when it changes); `None`: nowhere to show.
    fn presence(&mut self) -> Option<Presence> {
        None
    }
}

/// Presence goes out at most this often (about 30 a second).
pub const PRESENCE_INTERVAL: Duration = Duration::from_millis(33);

/// Latest-wins throttling: at most one value per interval goes out; a value offered sooner waits
/// (replacing any older waiting value) until the interval has passed, so the last one is never
/// lost. FigCraft's `Throttle` (`crates/collab-net/src/throttle.rs`).
#[derive(Debug)]
pub struct Throttle<T> {
    interval: Duration,
    last: Option<Instant>,
    pending: Option<T>,
}

impl<T> Throttle<T> {
    pub fn new(interval: Duration) -> Self {
        Self { interval, last: None, pending: None }
    }

    /// Offer `v` at `now`: returns it when it may go out now, else keeps it for
    /// [`take_due`](Self::take_due).
    pub fn offer(&mut self, v: T, now: Instant) -> Option<T> {
        if self.last.is_some_and(|l| now.saturating_duration_since(l) < self.interval) {
            self.pending = Some(v);
            return None;
        }
        self.last = Some(now);
        self.pending = None;
        Some(v)
    }

    /// When the waiting value may go out (none waiting: `None`).
    pub fn due(&self) -> Option<Instant> {
        self.pending.as_ref()?;
        Some(self.last.map_or_else(Instant::now, |l| l + self.interval))
    }

    /// The waiting value, once its time has come.
    pub fn take_due(&mut self, now: Instant) -> Option<T> {
        if self.due().is_some_and(|d| d <= now) {
            self.last = Some(now);
            return self.pending.take();
        }
        None
    }

    /// Forget the waiting value.
    pub fn clear(&mut self) {
        self.pending = None;
    }
}

/// Work for the media store, which the platform layer runs and reports back
/// ([`Driver::uploaded`], [`Driver::fetched`]).
#[derive(Clone, Debug, PartialEq)]
pub enum Job {
    Put(String, Arc<Vec<u8>>),
    Get(String),
}

/// Timings and sizes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Config {
    /// The pause before the first reconnect; it doubles each time up to `max_backoff`.
    pub backoff: Duration,
    pub max_backoff: Duration,
    /// A ping goes out this often while connected.
    pub keepalive: Duration,
    /// A connection the server is silent on for this long is dropped.
    pub idle_timeout: Duration,
    /// Largest message taken from the server.
    pub max_message: usize,
    /// A failed upload or fetch is tried again after this.
    pub media_retry: Duration,
    /// Messages out per second on average, and at once.
    pub rate: f64,
    pub burst: f64,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            backoff: Duration::from_millis(500),
            max_backoff: Duration::from_secs(10),
            keepalive: Duration::from_secs(15),
            idle_timeout: Duration::from_secs(45),
            max_message: 1 << 30,
            media_retry: Duration::from_secs(3),
            rate: 60.0,
            burst: 200.0,
        }
    }
}

impl Config {
    /// The pause before reconnect `attempt` (from 1).
    pub fn pause(&self, attempt: u32) -> Duration {
        self.backoff.saturating_mul(1u32 << attempt.saturating_sub(1).min(16)).min(self.max_backoff)
    }
}

/// Where a session's connection is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum State {
    /// Connecting or saying hello (the first time, or again after a drop).
    Connecting,
    /// Welcomed: edits go out as they are made.
    Live,
    /// No connection: edits wait; it tries again by itself (unless held offline).
    Offline,
    /// The server refused this person (sign-in, the session full…): it doesn't try again.
    Refused,
}

/// What the host is told about the session.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Status {
    pub state: State,
    /// Why it is refused or offline.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub people: Vec<Person>,
}

/// A connection's client side.
pub struct Driver<S: Socket> {
    pub sock: S,
    url: String,
    cfg: Config,
    state: State,
    reason: Option<String>,
    people: Vec<Person>,
    /// The socket is open (the hello has gone or will go).
    open: bool,
    attempt: u32,
    reconnect_at: Option<Instant>,
    last_ping: Instant,
    last_heard: Instant,
    /// Messages waiting their turn on this connection.
    queue: VecDeque<ClientMsg>,
    tokens: f64,
    paced_at: Instant,
    uploaded: HashSet<String>,
    uploading: HashSet<String>,
    fetching: HashSet<String>,
    /// When a failed upload or fetch may be tried again.
    retry: HashMap<String, Instant>,
    jobs: Vec<Job>,
    /// Kept offline by the host (no reconnecting until released).
    held: bool,
    stopped: bool,
    reported: Option<Status>,
    /// The presence last sent on this connection (`None`: none yet: the next goes out).
    presence_sent: Option<Presence>,
    presence: Throttle<Presence>,
}

impl<S: Socket> Driver<S> {
    /// A driver for the session at `url` (nothing happens before [`start`](Self::start)).
    pub fn new(sock: S, url: &str, cfg: Config, now: Instant) -> Self {
        Driver {
            sock,
            url: url.to_string(),
            cfg,
            state: State::Connecting,
            reason: None,
            people: vec![],
            open: false,
            attempt: 0,
            reconnect_at: None,
            last_ping: now,
            last_heard: now,
            queue: VecDeque::new(),
            tokens: cfg.burst,
            paced_at: now,
            uploaded: HashSet::new(),
            uploading: HashSet::new(),
            fetching: HashSet::new(),
            retry: HashMap::new(),
            jobs: vec![],
            held: false,
            stopped: false,
            reported: None,
            presence_sent: None,
            presence: Throttle::new(PRESENCE_INTERVAL),
        }
    }

    /// Connect.
    pub fn start(&mut self, now: Instant) {
        self.connect(now);
    }

    fn connect(&mut self, now: Instant) {
        self.sock.close();
        self.open = false;
        self.reconnect_at = None;
        self.state = State::Connecting;
        self.last_heard = now;
        if let Err(e) = self.sock.open(&self.url) {
            log::info!("live session: can't connect to {}: {e}", self.url);
            self.reason = Some(e);
            self.lost(now);
        }
    }

    /// The socket opened.
    pub fn on_open(&mut self, peer: &mut dyn Peer, now: Instant) {
        self.open = true;
        self.last_heard = now;
        self.last_ping = now;
        self.queue.clear();
        peer.connected();
    }

    /// A binary message arrived.
    pub fn on_message(&mut self, peer: &mut dyn Peer, bytes: &[u8], now: Instant) {
        self.last_heard = now;
        let msg = match message::decode::<ServerMsg>(bytes, self.cfg.max_message) {
            Ok(m) => m,
            Err(e) => {
                log::warn!("live session: unreadable message: {e}");
                return;
            }
        };
        match &msg {
            ServerMsg::Welcome { .. } => {
                self.state = State::Live;
                self.reason = None;
                self.attempt = 0;
                // Others hear where this participant is again, changed or not.
                self.presence_sent = None;
                self.presence.clear();
            }
            ServerMsg::Refused { reason } => {
                log::info!("live session: refused: {reason}");
                self.state = State::Refused;
                self.reason = Some(reason.clone());
                self.open = false;
                self.sock.close();
            }
            ServerMsg::People { people } => self.people = people.clone(),
            _ => {}
        }
        let refused = self.state == State::Refused;
        peer.receive(msg);
        if refused {
            peer.dropped();
        }
    }

    /// The connection closed (or failed to open).
    pub fn on_close(&mut self, peer: &mut dyn Peer, why: &str, now: Instant) {
        if self.state == State::Refused {
            return;
        }
        if self.open || self.state == State::Live {
            log::info!("live session: connection lost ({why})");
        }
        self.open = false;
        peer.dropped();
        if !why.is_empty() {
            self.reason = Some(why.to_string());
        }
        self.lost(now);
    }

    fn lost(&mut self, now: Instant) {
        self.open = false;
        self.queue.clear();
        self.presence_sent = None;
        self.presence.clear();
        self.state = State::Offline;
        if self.stopped || self.held {
            return;
        }
        self.attempt = self.attempt.saturating_add(1);
        self.reconnect_at = Some(now + self.cfg.pause(self.attempt));
    }

    /// Keep the session offline (`true`: the connection closes and isn't made again) or let it
    /// connect again. Edits made meanwhile go out when it is back.
    pub fn hold(&mut self, peer: &mut dyn Peer, offline: bool, now: Instant) {
        if offline == self.held {
            return;
        }
        self.held = offline;
        if offline {
            self.sock.close();
            if self.open {
                peer.dropped();
            }
            self.reason = Some("working offline".into());
            self.lost(now);
        } else {
            self.attempt = 0;
            self.connect(now);
        }
    }

    /// Try again now, whatever happened (a refusal included: the host has a fresh token, or the
    /// server asked to try again later).
    pub fn retry(&mut self, now: Instant) {
        if self.stopped || self.held || self.state == State::Live {
            return;
        }
        self.attempt = 0;
        self.connect(now);
    }

    /// Leave the session for good.
    pub fn stop(&mut self) {
        self.stopped = true;
        self.open = false;
        self.reconnect_at = None;
        self.sock.close();
    }

    /// Work for the media store.
    pub fn take_jobs(&mut self) -> Vec<Job> {
        std::mem::take(&mut self.jobs)
    }

    /// An upload finished.
    pub fn uploaded(&mut self, hash: &str, result: Result<(), String>, now: Instant) {
        self.uploading.remove(hash);
        match result {
            Ok(()) => {
                self.uploaded.insert(hash.to_string());
            }
            Err(e) => {
                log::warn!("live session: {e}");
                self.retry.insert(hash.to_string(), now + self.cfg.media_retry);
            }
        }
    }

    /// A fetch finished.
    pub fn fetched(&mut self, peer: &mut dyn Peer, hash: &str, result: Result<Option<Vec<u8>>, String>, now: Instant) {
        self.fetching.remove(hash);
        let ok = match result {
            Ok(Some(b)) => peer.media_arrived(hash, Arc::new(b)),
            Ok(None) => {
                log::info!("live session: media {hash} isn't in the store yet");
                false
            }
            Err(e) => {
                log::warn!("live session: {e}");
                false
            }
        };
        if ok {
            // Someone else's picture is in the store: no need to upload it again.
            self.uploaded.insert(hash.to_string());
        } else {
            self.retry.insert(hash.to_string(), now + self.cfg.media_retry);
        }
    }

    fn may_try(&self, hash: &str, now: Instant) -> bool {
        self.retry.get(hash).is_none_or(|t| *t <= now)
    }

    /// Move things along: reconnect when it's time, ping, notice silence, send what the session
    /// has, ask for uploads and fetches.
    pub fn tick(&mut self, peer: &mut dyn Peer, now: Instant) {
        if self.reconnect_at.is_some_and(|t| t <= now) && !self.held && !self.stopped {
            self.connect(now);
        }
        if self.open && now.saturating_duration_since(self.last_heard) > self.cfg.idle_timeout {
            self.sock.close();
            self.on_close(peer, "the server stopped answering", now);
        }
        let out = peer.outgoing();
        if self.open {
            self.queue.extend(out);
            if now.saturating_duration_since(self.last_ping) >= self.cfg.keepalive && self.state == State::Live {
                self.last_ping = now;
                if let Ok(b) = message::encode(&ClientMsg::Ping)
                    && !self.sock.send(&b)
                {
                    self.sock.close();
                    self.on_close(peer, "can't send", now);
                }
            }
            self.send(peer, now);
            if self.open && self.state == State::Live {
                self.send_presence(peer, now);
            }
        }
        for h in peer.missing_media() {
            if !self.fetching.contains(&h) && self.may_try(&h, now) {
                self.fetching.insert(h.clone());
                self.retry.remove(&h);
                self.jobs.push(Job::Get(h));
            }
        }
    }

    /// Send the participant's presence when it changed, at most every [`PRESENCE_INTERVAL`] (a
    /// newer one replaces one waiting its turn).
    fn send_presence(&mut self, peer: &mut dyn Peer, now: Instant) {
        if let Some(p) = peer.presence()
            && self.presence_sent.as_ref() != Some(&p)
        {
            let go = self.presence.offer(p, now);
            self.emit_presence(peer, go, now);
        }
        let due = self.presence.take_due(now);
        self.emit_presence(peer, due, now);
    }

    fn emit_presence(&mut self, peer: &mut dyn Peer, p: Option<Presence>, now: Instant) {
        let Some(p) = p else { return };
        let Ok(bytes) = message::encode(&ClientMsg::Presence(p.clone())) else { return };
        self.presence_sent = Some(p);
        if !self.sock.send(&bytes) {
            self.sock.close();
            self.on_close(peer, "can't send", now);
        }
    }

    /// Send queued messages in order, at the pace, holding at a batch whose media aren't
    /// uploaded yet.
    fn send(&mut self, peer: &mut dyn Peer, now: Instant) {
        self.tokens = (self.tokens + now.saturating_duration_since(self.paced_at).as_secs_f64() * self.cfg.rate).min(self.cfg.burst);
        self.paced_at = now;
        while let Some(msg) = self.queue.front() {
            if let ClientMsg::Changes { changes, .. } = msg {
                let mut waiting = false;
                for h in hashes_in(changes) {
                    if self.uploaded.contains(&h) {
                        continue;
                    }
                    waiting = true;
                    if self.uploading.contains(&h) || !self.may_try(&h, now) {
                        continue;
                    }
                    match peer.media(&h) {
                        Some(b) => {
                            self.uploading.insert(h.clone());
                            self.retry.remove(&h);
                            self.jobs.push(Job::Put(h, b));
                        }
                        // Bytes this client never had (an undo bringing back someone's picture)
                        // are in the store already.
                        None => {
                            self.uploaded.insert(h);
                        }
                    }
                }
                if waiting && hashes_in(changes).iter().any(|h| !self.uploaded.contains(h)) {
                    return;
                }
            }
            if self.tokens < 1.0 {
                return;
            }
            let Some(msg) = self.queue.pop_front() else { return };
            let Ok(bytes) = message::encode(&msg) else { continue };
            self.tokens -= 1.0;
            if !self.sock.send(&bytes) {
                self.sock.close();
                self.on_close(peer, "can't send", now);
                return;
            }
        }
    }

    /// When [`tick`](Self::tick) has something to do next (`None`: only when something arrives).
    pub fn deadline(&self) -> Option<Instant> {
        let mut t: Vec<Instant> = vec![];
        t.extend(self.reconnect_at.filter(|_| !self.held && !self.stopped));
        if self.open {
            t.push(self.last_heard + self.cfg.idle_timeout);
            if self.state == State::Live {
                t.push(self.last_ping + self.cfg.keepalive);
            }
            if !self.queue.is_empty() {
                let wait = ((1.0 - self.tokens).max(0.0) / self.cfg.rate * 1e6).ceil() as u64;
                t.push(self.paced_at + Duration::from_micros(wait));
            }
            t.extend(self.presence.due());
        }
        t.extend(self.retry.values().copied());
        t.into_iter().min()
    }

    pub fn status(&self) -> Status {
        Status { state: self.state, reason: self.reason.clone(), people: if self.state == State::Live { self.people.clone() } else { vec![] } }
    }

    /// The status, when it changed since the last call.
    pub fn status_change(&mut self) -> Option<Status> {
        let now = self.status();
        if self.reported.as_ref() == Some(&now) {
            return None;
        }
        self.reported = Some(now.clone());
        Some(now)
    }

    pub fn state(&self) -> State {
        self.state
    }

    pub fn is_held(&self) -> bool {
        self.held
    }
}
