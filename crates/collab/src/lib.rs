//! Live editing of one presentation by several people: the synced object/property model over
//! DeckCraft's [`Presentation`], change sets, the session server's ordering and validation, the
//! client's optimistic state with per-user undo and an offline queue, and the wire messages. Pure
//! library: no networking, no UI (a transport moves the messages; the engine's `collab` module
//! joins its active document to a session).
//!
//! The design is FigCraft's (`storytold/figcraft`, `docs/collab-protocol.md` and `crates/collab`,
//! MIT OR Apache-2.0 like DeckCraft): the presentation syncs as state, not commands. A command
//! runs once, on the client that issued it, and the difference it made ([`diff`]) is what is
//! sent: "property P of object O is now V", plus creating, moving and deleting objects. The
//! [`Server`] orders batches (one sequence number each), validates them and rebroadcasts them;
//! every [`Client`] applies them in that order, so conflicting writes to one property resolve
//! last-writer-wins in server order and everyone converges. Craft apps don't depend on each
//! other's crates, so the files are copied and adapted; each says where from.
//!
//! What differs from FigCraft, because DeckCraft's model differs:
//!
//! - **Objects** ([`Obj`]): the deck's own fields, masters, layouts, slides, shapes (by owner and
//!   id: shape ids are unique per slide, layout or master only, and a duplicated slide keeps its
//!   shapes' ids), group children (shapes whose parent is a group), comments, animations,
//!   sections and media. Notes and handout masters stay whole deck properties. Each object's
//!   properties are the JSON fields of its model type (by name, so a field upstream adds syncs
//!   without a change here); a group's box (`xfrm`) and its child space (inside `kind`) are always
//!   written together.
//! - **Entries**: comments, animations and sections have no id in the model, so their ids live
//!   beside it in the [`Replica`] (taken from the creator's id space when they are added, matched
//!   by value and then by order when an edit changes a list). A comment's replies are part of the
//!   comment (last writer wins on them).
//! - **Order**: every list (slides, masters, layouts, an owner's or group's shapes, comments,
//!   animations, sections, media) is ordered by fractional position keys ([`frac`], FigCraft's).
//!   An object's parent and key are one property (its place).
//! - **Absent is not null**: [`Change::Clear`] makes a field absent (its default); `Set` with
//!   `null` writes `null`.
//! - **Id spaces**: DeckCraft ids are 32 bits and stay below 2^31 for .pptx, so a client's space
//!   is `id >> 20` (at most 2,047 spaces over a deck's life, `deckcraft_model::MAX_ID_SPACE`); the
//!   server hands each editor the lowest space no id in the deck uses and the session hasn't
//!   handed out, and viewers none.
//! - **Derived data** ([`Recompute`]): group boxes and connector ends are recomputed only by the
//!   author of a batch that the server ordered after someone else's, and sent as a follow-up.
//! - Values are JSON in both encodings ([`message`]: postcard with a version byte, or JSON).
//! - **Media by hash** ([`media`]): a media object carries its bytes' SHA-256, not the bytes; they go
//!   through a media store beside the session, and an item shows without them until they arrive.
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]
#![forbid(unsafe_code)]

pub mod change;
pub mod client;
mod diff;
pub mod frac;
mod history;
pub mod media;
pub mod message;
pub mod replica;
pub mod server;
pub mod sim;

use std::collections::BTreeSet;

pub use change::{Change, Json, Obj, Owner, Target};
pub use client::{Client, HISTORY_LIMIT};
pub use deckcraft_model::Presentation;
pub use diff::{Diff, diff};
pub use history::{BatchKind, Notice};
pub use media::MediaBytes;
pub use message::{Accepted, Access, CatchUp, ClientMsg, EditingText, Hello, PEOPLE, Person, Presence, Processed, Resume, ServerMsg};
pub use replica::{Applied, Mode, Replica};
pub use server::{COMMENT_ONLY, Gate, Journal, Outgoing, Server, SessionState, VIEW_ONLY};

/// Compare secrets (tokens, keys) without stopping at the first difference.
pub fn same_secret(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// What can go wrong syncing.
#[derive(Clone, Debug, PartialEq, thiserror::Error)]
pub enum Error {
    /// A change names an object that doesn't exist (or no longer does).
    #[error("no such object {0}")]
    Unknown(String),
    /// A change or message is not valid.
    #[error("{0}")]
    Invalid(String),
    #[error("can't encode: {0}")]
    Encode(String),
    #[error("can't decode: {0}")]
    Decode(String),
    /// The other side broke the protocol (a message out of order or out of place).
    #[error("protocol error: {0}")]
    Protocol(String),
}

/// Size limits the server enforces (and decoders use).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Largest message, binary or JSON.
    pub max_message_bytes: usize,
    /// Most changes in one batch.
    pub max_changes: usize,
    /// Most objects in a presentation.
    pub max_objects: usize,
    /// Most people in a session.
    pub max_peers: usize,
    /// Longest display name (chars).
    pub max_name: usize,
    /// Most accepted batches the server keeps for clients that reconnect (older ones catch up
    /// with a snapshot).
    pub max_log_batches: usize,
    /// Most changes in those batches together.
    pub max_log_changes: usize,
    /// About how many bytes those batches may hold together ([`server::weight`]).
    pub max_log_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_message_bytes: 64 << 20,
            max_changes: 500_000,
            max_objects: 2_000_000,
            max_peers: 256,
            max_name: 64,
            max_log_batches: 10_000,
            max_log_changes: 1_000_000,
            max_log_bytes: 64 << 20,
        }
    }
}

/// Brings derived data up to date after changes (group boxes following their children, connector
/// ends following the shapes they are glued to). The engine implements it; a client runs it over
/// its own batch when the server ordered someone else's batch first, and after an undo or redo,
/// and sends what it changes as a follow-up batch (see [`Client::receive`]).
pub trait Recompute {
    /// `doc` is `before` with the objects in `touched` changed; update what depends on them.
    fn recompute(&self, doc: &mut Presentation, before: &Presentation, touched: &BTreeSet<Obj>);
}

/// Leaves derived data as the authors computed it.
pub struct NoRecompute;

impl Recompute for NoRecompute {
    fn recompute(&self, _: &mut Presentation, _: &Presentation, _: &BTreeSet<Obj>) {}
}

#[cfg(test)]
mod frac_tests;
#[cfg(test)]
mod presence_tests;
#[cfg(test)]
mod replica_tests;
#[cfg(test)]
mod sim_tests;
