//! The session server for one deck: the single authority that orders, validates and rebroadcasts
//! batches. A pure state machine: the transport feeds it messages and delivers what it returns.
//!
//! After FigCraft's `crates/collab/src/server.rs` (MIT OR Apache-2.0), cut to document sync, with
//! DeckCraft's id spaces: a participant's client id is also the id space it allocates from
//! (`space << ID_SPACE_SHIFT | n`), and there are only [`MAX_ID_SPACE`] of them, so each new
//! editor gets the lowest space that no id in the deck uses and this session hasn't handed out.
//! Viewers create nothing and get ids above every space.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use deckcraft_model::{ID_SPACE_SHIFT, MAX_ID_SPACE, Presentation};
use serde::{Deserialize, Serialize};

use crate::change::{Change, Obj, Target};
use crate::message::{Accepted, Access, CatchUp, ClientMsg, Hello, PEOPLE, PROTOCOL, Presence, Processed, Resume, ServerMsg};
use crate::replica::{Mode, Replica};
use crate::{Error, Limits, same_secret};

/// A message for the transport to deliver.
#[derive(Clone, Debug, PartialEq)]
pub enum Outgoing {
    /// To one client.
    To(u32, ServerMsg),
    /// To every client.
    All(ServerMsg),
    /// To every client but one.
    Others(u32, ServerMsg),
}

/// Why a viewer's batch is refused.
pub const VIEW_ONLY: &str = "you can only view this presentation";

/// Why a commenter's batch that changes more than comments is refused.
pub const COMMENT_ONLY: &str = "you can only view and comment on this presentation";

/// Viewers' client ids start here, above every id space.
pub const VIEWER_BASE: u32 = 1 << 16;

/// The most deleted object ids remembered (they may be created again by undo); the lowest are
/// forgotten first.
pub(crate) const MAX_DELETED: usize = 1 << 18;

/// What changed a server's lasting state, in order: what a store appends to its log between
/// snapshots ([`Server::journaling`]) and replays over the last snapshot after a restart
/// ([`Server::replay`]). Who is connected isn't in it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Journal {
    /// A client id was handed out.
    Issued { client: u32 },
    /// A batch was accepted.
    Accepted(Accepted),
    /// A client's batch was refused.
    Refused { client: u32, batch_id: u64 },
}

/// What a session server needs to carry on after a restart: the deck, the sequence number, the
/// client ids handed out (so an id space is never handed out twice) and what was done with their
/// batches, the next viewer id, the deleted objects that may be created again and the log of
/// recent batches.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionState {
    pub session: u64,
    pub snapshot: Vec<Change>,
    pub seq: u64,
    pub issued: BTreeMap<u32, Processed>,
    pub next_viewer: u32,
    pub deleted: BTreeSet<Obj>,
    pub log: Vec<Accepted>,
}

/// What a session server's host checks and records before a batch is accepted
/// ([`Server::receive_with`]): a refusal from either leaves the session as it was and the author
/// gets a [`ServerMsg::Reject`] with the reason.
pub trait Gate {
    /// Whether the batch may go in (its pictures are in the media store, say).
    fn check(&mut self, _from: u32, _changes: &[Change]) -> Result<(), String> {
        Ok(())
    }
    /// Keep `entry` (the batch, accepted) where a restart finds it, before anyone hears of it.
    /// What a gate records is not also kept for [`Server::take_journal`].
    fn record(&mut self, _entry: &Journal) -> Result<(), String> {
        Ok(())
    }
    /// Whether [`record`](Self::record) keeps entries (else they go to the server's journal).
    fn records(&self) -> bool {
        false
    }
}

/// Checks nothing and records nothing: [`Server::receive`].
struct Open;

impl Gate for Open {}

/// A session server for one deck.
#[derive(Clone, Debug)]
pub struct Server {
    /// This session's identity (random): clients resume only into the session they were in.
    session: u64,
    state: Replica,
    seq: u64,
    token: String,
    limits: Limits,
    /// Connected clients and their names.
    peers: BTreeMap<u32, String>,
    acked: BTreeMap<u32, u64>,
    /// Deleted objects: only these may be created again (by undo) with an id outside the
    /// creator's space.
    deleted: BTreeSet<Obj>,
    /// Every client id handed out and what was done with its batches.
    issued: BTreeMap<u32, Processed>,
    /// The secret each client id resumes with. Not saved: after a restart, the first to come back
    /// for an id that isn't connected sets it.
    secrets: BTreeMap<u32, u64>,
    next_viewer: u32,
    log: VecDeque<Accepted>,
    log_changes: usize,
    log_bytes: usize,
    /// Connected clients that may not edit everything.
    limited: BTreeMap<u32, Access>,
    journal: Option<Vec<Journal>>,
    /// Each client id's colour (kept when they leave, so they get it back when they return and
    /// nobody took it meanwhile).
    colors: BTreeMap<u32, String>,
    /// Connected clients' latest presence (for newcomers).
    presence: BTreeMap<u32, Presence>,
}

/// Slides keep a layout that exists: a slide made or given a layout that isn't there (someone
/// deleted it meanwhile) is refused, and so is deleting a layout slides still use (as the editor
/// refuses it). Slides whose layout was already missing before the batch are left as they are.
fn check_layouts(before: &Replica, after: &Replica, applied: &crate::Applied) -> Result<(), Error> {
    let layouts: BTreeSet<u32> = after.document().masters.iter().flat_map(|m| m.layouts.iter().map(|l| l.id.0)).collect();
    let layout_of = |r: &Replica, s: u32| r.document().slides.iter().find(|x| x.id.0 == s).map(|x| x.layout.0);
    for o in &applied.touched {
        let Obj::Slide(s) = o else { continue };
        if let Some(l) = layout_of(after, *s)
            && !layouts.contains(&l)
            && layout_of(before, *s) != Some(l)
        {
            return Err(Error::Invalid("the slide's layout was deleted by someone else".into()));
        }
    }
    for o in &applied.deleted {
        if let Obj::Layout(l) = o
            && after.document().slides.iter().any(|x| x.layout.0 == *l)
        {
            return Err(Error::Invalid("slides use this layout".into()));
        }
    }
    Ok(())
}

/// A random 64-bit number (session ids and resume secrets) from the standard library's hasher
/// keys and the clock.
fn random_u64() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos()));
    h.finish()
}

/// About how many bytes a batch holds (for the log's limit).
pub fn weight(changes: &[Change]) -> usize {
    changes
        .iter()
        .map(|c| {
            64 + match c {
                Change::Create { value, .. } | Change::Set { value, .. } => value.0.to_string().len(),
                _ => 0,
            }
        })
        .sum()
}

fn reason(e: &Error) -> String {
    match e {
        Error::Unknown(_) => "something it changes was deleted by someone else".into(),
        other => other.to_string(),
    }
}

impl Server {
    /// A session for `doc`. [`join`](Self::join) requires `token` (empty: no token); a session
    /// server that signs people in itself calls [`join_as`](Self::join_as). Fails for a deck that
    /// can't be shared (see [`Replica::new`]).
    pub fn new(doc: Presentation, token: impl Into<String>, limits: Limits) -> Result<Server, Error> {
        Ok(Server::with_replica(Replica::new(doc)?, token, limits))
    }

    fn with_replica(state: Replica, token: impl Into<String>, limits: Limits) -> Server {
        Server {
            session: random_u64(),
            state,
            seq: 0,
            token: token.into(),
            limits,
            peers: BTreeMap::new(),
            acked: BTreeMap::new(),
            deleted: BTreeSet::new(),
            issued: BTreeMap::new(),
            secrets: BTreeMap::new(),
            next_viewer: VIEWER_BASE,
            log: VecDeque::new(),
            log_changes: 0,
            log_bytes: 0,
            limited: BTreeMap::new(),
            journal: None,
            colors: BTreeMap::new(),
            presence: BTreeMap::new(),
        }
    }

    /// The session's state, to save (see [`restore`](Self::restore)).
    pub fn state(&self) -> Result<SessionState, Error> {
        Ok(SessionState {
            session: self.session,
            snapshot: self.state.snapshot()?,
            seq: self.seq,
            issued: self.issued.clone(),
            next_viewer: self.next_viewer,
            deleted: self.deleted.clone(),
            log: self.log.iter().cloned().collect(),
        })
    }

    /// A session carrying on from a saved [`state`](Self::state) (nobody is connected yet; clients
    /// reconnect with their ids). A log that doesn't lead up to the sequence number is dropped
    /// (clients then catch up with a snapshot).
    pub fn restore(state: SessionState, token: impl Into<String>, limits: Limits) -> Result<Server, Error> {
        let mut server = Server::with_replica(Replica::from_snapshot(state.snapshot)?, token, limits);
        server.session = state.session;
        server.seq = state.seq;
        server.issued = state.issued;
        server.next_viewer = state.next_viewer.max(VIEWER_BASE);
        server.deleted = state.deleted;
        server.forget_deleted();
        let contiguous = state.log.windows(2).all(|w| matches!(w, [a, b] if a.seq + 1 == b.seq));
        if contiguous && state.log.last().is_none_or(|a| a.seq == state.seq) {
            for a in state.log {
                server.remember(a);
            }
        }
        Ok(server)
    }

    /// Keep a [`Journal`] of what changes the lasting state (`on`), or stop (dropping what wasn't
    /// taken).
    pub fn journaling(&mut self, on: bool) {
        self.journal = on.then(Vec::new);
    }

    /// What changed the lasting state since the last call.
    pub fn take_journal(&mut self) -> Vec<Journal> {
        self.journal.as_mut().map(std::mem::take).unwrap_or_default()
    }

    fn note(&mut self, j: Journal) {
        if let Some(journal) = &mut self.journal {
            journal.push(j);
        }
    }

    /// Carry a journal entry over a restored state (after [`restore`](Self::restore)).
    pub fn replay(&mut self, j: Journal) -> Result<(), Error> {
        match j {
            Journal::Issued { client } => {
                self.issued.entry(client).or_default();
                if client >= VIEWER_BASE {
                    self.next_viewer = self.next_viewer.max(client.saturating_add(1));
                }
            }
            Journal::Accepted(acc) => {
                if acc.seq != self.seq + 1 {
                    return Err(Error::Protocol(format!("journal sequence {} after {}", acc.seq, self.seq)));
                }
                // Accepted once already: applied as it was, whoever's space its ids are in.
                let mut next = self.state.clone();
                let applied = next.apply(&acc.changes, Mode::Strict)?;
                self.install((next, applied.deleted), &acc.changes);
                if let Some(p) = self.issued.get_mut(&acc.author) {
                    p.note(acc.batch_id, false);
                }
                self.remember(acc);
            }
            Journal::Refused { client, batch_id } => {
                if let Some(p) = self.issued.get_mut(&client) {
                    p.note(batch_id, true);
                }
            }
        }
        Ok(())
    }

    fn forget_deleted(&mut self) {
        while self.deleted.len() > MAX_DELETED {
            self.deleted.pop_first();
        }
    }

    pub fn document(&self) -> &Presentation {
        self.state.document()
    }

    pub fn replica(&self) -> &Replica {
        &self.state
    }

    pub fn seq(&self) -> u64 {
        self.seq
    }

    pub fn session(&self) -> u64 {
        self.session
    }

    /// The connected clients and their names.
    pub fn peers(&self) -> impl Iterator<Item = (u32, &str)> {
        self.peers.iter().map(|(id, n)| (*id, n.as_str()))
    }

    /// Who is connected, with what they may do and their colour (what [`ServerMsg::People`] says).
    pub fn people(&self) -> Vec<crate::Person> {
        self.peers
            .iter()
            .map(|(id, n)| crate::Person {
                id: *id,
                name: n.clone(),
                role: self.limited.get(id).copied().unwrap_or_default(),
                color: self.colors.get(id).cloned().unwrap_or_default(),
                sub: String::new(),
            })
            .collect()
    }

    /// Client `id`'s latest presence, if it is connected and sent one.
    pub fn presence(&self, id: u32) -> Option<&Presence> {
        self.presence.get(&id)
    }

    /// A colour for client `id`, who is joining: the one it had, unless someone connected has it
    /// now, else the first of [`PEOPLE`] nobody connected has (all taken: by turns).
    fn color_for(&mut self, id: u32) -> String {
        let taken: BTreeSet<&str> = self.peers.keys().filter(|p| **p != id).filter_map(|p| self.colors.get(p)).map(String::as_str).collect();
        let color = match self.colors.get(&id) {
            Some(c) if !taken.contains(c.as_str()) => c.clone(),
            _ => PEOPLE.iter().find(|c| !taken.contains(*c)).copied().unwrap_or(PEOPLE[taken.len() % PEOPLE.len()]).to_string(),
        };
        self.colors.insert(id, color.clone());
        color
    }

    /// The highest sequence number client `id` said it applied.
    pub fn acked(&self, id: u32) -> Option<u64> {
        self.acked.get(&id).copied()
    }

    /// Whether nobody is connected (time to save a version).
    pub fn is_empty(&self) -> bool {
        self.peers.is_empty()
    }

    /// The id spaces in use by ids in the deck or remembered as deleted.
    fn spaces_in_use(&self) -> BTreeSet<u32> {
        let mut used = BTreeSet::new();
        self.state.each_id(&mut |i| {
            used.insert(i >> ID_SPACE_SHIFT);
        });
        for o in &self.deleted {
            used.extend(o.own_id().map(|i| i >> ID_SPACE_SHIFT));
        }
        used
    }

    /// A new editor's id: the lowest id space no id in the deck uses and this session hasn't
    /// handed out.
    fn free_space(&self) -> Option<u32> {
        let used = self.spaces_in_use();
        (1..=MAX_ID_SPACE).find(|s| !used.contains(s) && !self.issued.contains_key(s))
    }

    /// A client joins with `hello`, as an editor, if its token is the session's.
    pub fn join(&mut self, hello: Hello) -> Result<(u32, Vec<Outgoing>), ServerMsg> {
        if !same_secret(&hello.token, &self.token) {
            return Err(ServerMsg::Refused { reason: "wrong session token".into() });
        }
        self.join_as(hello, Access::Edit)
    }

    /// A client the caller has signed in joins with what it may do: every batch of a viewer is
    /// refused, and every batch of a commenter that changes more than comments. The hello's token
    /// is the caller's to check (a person's own sign-in, not the session's).
    pub fn join_as(&mut self, hello: Hello, access: Access) -> Result<(u32, Vec<Outgoing>), ServerMsg> {
        let refuse = |reason: &str| ServerMsg::Refused { reason: reason.to_string() };
        if hello.protocol != PROTOCOL {
            return Err(refuse(&format!("protocol {} isn't supported (this server speaks {PROTOCOL})", hello.protocol)));
        }
        let viewer = access == Access::View;
        let resume = hello.resume.filter(|r| {
            r.session == self.session && self.issued.contains_key(&r.client_id) && (r.client_id >= VIEWER_BASE) == viewer && self.may_resume(r)
        });
        if self.peers.len() >= self.limits.max_peers && resume.is_none_or(|r| !self.peers.contains_key(&r.client_id)) {
            return Err(refuse("the session is full"));
        }
        if hello.name.chars().count() > self.limits.max_name {
            return Err(refuse("name too long"));
        }
        // The log holds every batch after `floor`.
        let floor = self.log.front().map_or(self.seq, |a| a.seq.saturating_sub(1));
        let catch_up = match resume {
            Some(r) if r.seq <= self.seq && r.seq >= floor => CatchUp::Delta(self.log.iter().filter(|a| a.seq > r.seq).cloned().collect()),
            _ => CatchUp::Snapshot(self.state.snapshot().map_err(|e| refuse(&e.to_string()))?),
        };
        let (id, secret) = match resume {
            Some(r) => (r.client_id, *self.secrets.entry(r.client_id).or_insert(r.secret)),
            None => {
                let id = if viewer {
                    let id = self.next_viewer;
                    if id == u32::MAX {
                        return Err(refuse("no client ids left in this session"));
                    }
                    self.next_viewer += 1;
                    id
                } else {
                    self.free_space().ok_or_else(|| refuse("this presentation has no room for another editor's ids"))?
                };
                self.issued.insert(id, Processed::default());
                let secret = random_u64().max(1);
                self.secrets.insert(id, secret);
                self.note(Journal::Issued { client: id });
                (id, secret)
            }
        };
        let processed = self.issued.get(&id).cloned().unwrap_or_default();
        let welcome = ServerMsg::Welcome { session: self.session, client_id: id, seq: self.seq, catch_up, processed, access, secret };
        self.color_for(id);
        self.peers.insert(id, hello.name);
        // A new connection for the same id: what it showed before is stale.
        self.presence.remove(&id);
        if access == Access::Edit {
            self.limited.remove(&id);
        } else {
            self.limited.insert(id, access);
        }
        let mut out = vec![Outgoing::To(id, welcome)];
        out.extend(self.presence.iter().map(|(from, p)| Outgoing::To(id, ServerMsg::Presence { client_id: *from, presence: p.clone() })));
        Ok((id, out))
    }

    /// Whether `r` may take its client id back: it carries the secret that id was given with, or
    /// (after a restart, which forgets secrets) a secret for an id nobody is connected as.
    fn may_resume(&self, r: &Resume) -> bool {
        r.secret != 0
            && match self.secrets.get(&r.client_id) {
                Some(s) => *s == r.secret,
                None => !self.peers.contains_key(&r.client_id),
            }
    }

    /// Client `id`'s connection closed.
    pub fn leave(&mut self, id: u32) -> Vec<Outgoing> {
        self.acked.remove(&id);
        self.limited.remove(&id);
        self.peers.remove(&id);
        self.presence.remove(&id);
        Vec::new()
    }

    /// A message from client `from` (which has joined).
    pub fn receive(&mut self, from: u32, msg: ClientMsg) -> Vec<Outgoing> {
        self.receive_with(from, msg, &mut Open)
    }

    /// [`receive`](Self::receive), with a batch checked by `gate` and recorded by it before it is
    /// accepted.
    pub fn receive_with(&mut self, from: u32, msg: ClientMsg, gate: &mut dyn Gate) -> Vec<Outgoing> {
        if !self.peers.contains_key(&from) {
            return vec![Outgoing::To(from, ServerMsg::Refused { reason: "say hello first".into() })];
        }
        match msg {
            ClientMsg::Hello(_) => vec![Outgoing::To(from, ServerMsg::Refused { reason: "already joined".into() })],
            // A batch already processed (a copy sent again around a reconnect) is ignored: the
            // client learned what happened to it from the catch-up.
            ClientMsg::Changes { batch_id, .. } if self.issued.get(&from).is_some_and(|p| batch_id <= p.last_batch) => Vec::new(),
            ClientMsg::Changes { base_seq, batch_id, changes } => {
                let mut denied = true;
                let result = match self.limited.get(&from) {
                    Some(Access::View) => Err(Error::Invalid(VIEW_ONLY.into())),
                    Some(Access::Comment) if !changes.iter().all(Change::is_comment) => Err(Error::Invalid(COMMENT_ONLY.into())),
                    _ => {
                        denied = false;
                        gate.check(from, &changes).map_err(Error::Invalid).and_then(|()| self.prepare(from, base_seq, &changes))
                    }
                };
                // The batch is valid: it goes in once the gate has recorded it.
                let result = result.and_then(|next| {
                    let acc = Accepted { seq: self.seq + 1, author: from, batch_id, changes: changes.clone() };
                    let entry = Journal::Accepted(acc);
                    gate.record(&entry).map_err(|e| Error::Invalid(format!("the server couldn't keep it ({e}): try again")))?;
                    Ok((next, entry))
                });
                if let Some(p) = self.issued.get_mut(&from) {
                    p.note(batch_id, result.is_err());
                }
                match result {
                    Ok((next, entry)) => {
                        self.install(next, &changes);
                        let Journal::Accepted(acc) = entry else { return Vec::new() };
                        self.remember(acc.clone());
                        if !gate.records() {
                            self.note(Journal::Accepted(acc.clone()));
                        }
                        vec![Outgoing::All(ServerMsg::Changes(acc))]
                    }
                    Err(e) => {
                        self.note(Journal::Refused { client: from, batch_id });
                        let fixes = if denied { Vec::new() } else { self.fixes(&changes) };
                        vec![Outgoing::To(from, ServerMsg::Reject { batch_id, reason: reason(&e), fixes })]
                    }
                }
            }
            ClientMsg::Ack { seq } => {
                self.acked.insert(from, seq.min(self.seq));
                Vec::new()
            }
            ClientMsg::Ping => vec![Outgoing::To(from, ServerMsg::Pong)],
            // Passed on to the others, never stored but the latest (for newcomers).
            ClientMsg::Presence(p) => {
                let p = p.clean();
                if self.presence.get(&from) == Some(&p) {
                    return Vec::new();
                }
                self.presence.insert(from, p.clone());
                vec![Outgoing::Others(from, ServerMsg::Presence { client_id: from, presence: p })]
            }
        }
    }

    /// Keep an accepted batch in the log (dropping the oldest beyond the limits).
    fn remember(&mut self, acc: Accepted) {
        self.log_changes += acc.changes.len();
        self.log_bytes = self.log_bytes.saturating_add(weight(&acc.changes));
        self.log.push_back(acc);
        while !self.log.is_empty()
            && (self.log.len() > self.limits.max_log_batches
                || self.log_changes > self.limits.max_log_changes
                || self.log_bytes > self.limits.max_log_bytes)
        {
            if let Some(old) = self.log.pop_front() {
                self.log_changes = self.log_changes.saturating_sub(old.changes.len());
                self.log_bytes = self.log_bytes.saturating_sub(weight(&old.changes));
            }
        }
    }

    /// Validate a batch: the state it makes, with what it deleted (nothing changes yet).
    fn prepare(&self, from: u32, base_seq: u64, changes: &[Change]) -> Result<(Replica, Vec<Obj>), Error> {
        if changes.len() > self.limits.max_changes {
            return Err(Error::Invalid(format!("{} changes in one batch (at most {})", changes.len(), self.limits.max_changes)));
        }
        if base_seq > self.seq {
            return Err(Error::Protocol(format!("based on sequence {base_seq}, but the server is at {}", self.seq)));
        }
        self.check_ids(from, changes)?;
        let mut next = self.state.clone();
        let applied = next.apply(changes, Mode::Strict)?;
        if next.object_count() > self.limits.max_objects {
            return Err(Error::Invalid(format!("more than {} objects", self.limits.max_objects)));
        }
        check_layouts(&self.state, &next, &applied)?;
        Ok((next, applied.deleted))
    }

    /// New objects take ids from their creator's space, unless they were deleted before (undo
    /// brings them back, whoever made them) or sit in an owner created in the same batch (a
    /// duplicated slide keeps its shapes' and comments' ids: shape ids are unique per owner).
    fn check_ids(&self, from: u32, changes: &[Change]) -> Result<(), Error> {
        let mut created: BTreeSet<Obj> = BTreeSet::new();
        for c in changes {
            let Change::Create { obj, .. } = c else { continue };
            let own = obj.own_id().is_some_and(|i| i >> ID_SPACE_SHIFT == from);
            let inside_new = obj.owner().is_some_and(|o| created.contains(&o));
            if !self.state.exists(*obj) && !self.deleted.contains(obj) && !own && !inside_new {
                return Err(Error::Invalid(format!("new {obj:?} isn't in client {from}'s id space")));
            }
            created.insert(*obj);
        }
        Ok(())
    }

    /// Take a prepared batch's state: the next sequence number.
    fn install(&mut self, (next, deleted): (Replica, Vec<Obj>), changes: &[Change]) {
        for c in changes {
            if let Change::Create { obj, .. } = c {
                self.deleted.remove(obj);
            }
        }
        self.deleted.extend(deleted);
        self.forget_deleted();
        self.state = next;
        self.seq += 1;
    }

    /// The current values of what `changes` touched (for clients that keep no confirmed copy).
    fn fixes(&self, changes: &[Change]) -> Vec<Change> {
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        for c in changes {
            let Some(t) = Target::of(c) else { continue };
            if !seen.insert(t.clone()) || (t.obj() != Obj::Deck && !self.state.exists(t.obj())) {
                continue;
            }
            out.extend(t.write(self.state.value(&t).as_ref()));
        }
        out
    }
}
