//! Live editing of one presentation by several people: the change sets that travel between
//! them, how they are made and applied, and a client's state (feasibility proof, after FigCraft's
//! `figcraft-collab` and its `docs/collab-protocol.md`).
//!
//! The document syncs as state, not commands: a command runs once, on the client that issued
//! it, and the difference it made ([`diff`]) is what is sent: "property P of shape S on slide L
//! is now V", plus creating, deleting and moving slides and shapes. A server orders the batches;
//! every client applies them in that order ([`apply`]), so conflicting writes to one property
//! resolve last-writer-wins in server order and everyone converges.
//!
//! - Objects: the deck (one property per top-level field of `Presentation` other than its slides
//!   and media: masters and their layouts travel whole), slides (one property per field but
//!   their shapes), shapes (one property per field, keyed by slide and shape id: shape ids are
//!   unique per slide only) and media items (whole).
//! - Order: slides in the deck and shapes on a slide are placed at an index, applied in server
//!   order.
//! - A [`Client`] keeps the state the server confirmed and its own pending batches on top, and
//!   the user's own undo history: an undo writes back what the user's step replaced, except
//!   where someone else wrote since.
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]
#![forbid(unsafe_code)]

mod apply;
mod client;
mod diff;

pub use apply::apply;
pub use client::{Client, Step};
pub use diff::diff;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One change to a presentation. Values are the JSON of the model's own types.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "op")]
pub enum Change {
    /// A top-level field of the presentation (not its slides or media) is now `value` (`null`:
    /// its default).
    SetDeck {
        prop: String,
        value: Value,
    },
    /// A slide, whole (with its shapes), at `index` among the slides: new, or brought back.
    PutSlide {
        slide: u32,
        index: usize,
        value: Value,
    },
    DeleteSlide {
        slide: u32,
    },
    MoveSlide {
        slide: u32,
        index: usize,
    },
    /// A field of a slide other than its shapes.
    SetSlide {
        slide: u32,
        prop: String,
        value: Value,
    },
    /// A shape, whole, at `index` on its slide (top level; a group carries its children).
    PutShape {
        slide: u32,
        shape: u32,
        index: usize,
        value: Value,
    },
    DeleteShape {
        slide: u32,
        shape: u32,
    },
    MoveShape {
        slide: u32,
        shape: u32,
        index: usize,
    },
    /// A field of a shape (`fill`, `text`, `xfrm`…).
    SetShape {
        slide: u32,
        shape: u32,
        prop: String,
        value: Value,
    },
    /// A media item: `{"item": <MediaItem>, "hex": <bytes>}`.
    PutMedia {
        media: u32,
        value: Value,
    },
    RemoveMedia {
        media: u32,
    },
}

/// What a change writes: last writer wins per target.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Target {
    Deck(String),
    /// A slide's field, or (`None`) the slide itself: whether it exists and where.
    Slide(u32, Option<String>),
    /// A shape's field, or (`None`) the shape itself.
    Shape(u32, u32, Option<String>),
    Media(u32),
}

impl Change {
    pub fn target(&self) -> Target {
        match self {
            Change::SetDeck { prop, .. } => Target::Deck(prop.clone()),
            Change::PutSlide { slide, .. } | Change::DeleteSlide { slide } | Change::MoveSlide { slide, .. } => Target::Slide(*slide, None),
            Change::SetSlide { slide, prop, .. } => Target::Slide(*slide, Some(prop.clone())),
            Change::PutShape { slide, shape, .. } | Change::DeleteShape { slide, shape } | Change::MoveShape { slide, shape, .. } => {
                Target::Shape(*slide, *shape, None)
            }
            Change::SetShape { slide, shape, prop, .. } => Target::Shape(*slide, *shape, Some(prop.clone())),
            Change::PutMedia { media, .. } | Change::RemoveMedia { media } => Target::Media(*media),
        }
    }

    /// Whether this change (someone else's, ordered later) overrides `mine`, so an undo of mine
    /// must leave it alone: the same target, or the whole object `mine` is about (a slide put or
    /// deleted takes everything on it).
    pub fn overrides(&self, mine: &Change) -> bool {
        let (t, m) = (self.target(), mine.target());
        if t == m {
            return true;
        }
        let whole = matches!(self, Change::PutSlide { .. } | Change::DeleteSlide { .. } | Change::PutShape { .. } | Change::DeleteShape { .. });
        match (whole, t, m) {
            (true, Target::Slide(a, None), Target::Slide(b, _) | Target::Shape(b, _, _)) => a == b,
            (true, Target::Shape(a, x, None), Target::Shape(b, y, _)) => a == b && x == y,
            _ => false,
        }
    }

    /// The value a field write sets.
    pub fn value(&self) -> Option<&Value> {
        match self {
            Change::SetDeck { value, .. } | Change::SetSlide { value, .. } | Change::SetShape { value, .. } => Some(value),
            _ => None,
        }
    }

    pub fn value_mut(&mut self) -> Option<&mut Value> {
        match self {
            Change::SetDeck { value, .. } | Change::SetSlide { value, .. } | Change::SetShape { value, .. } => Some(value),
            _ => None,
        }
    }
}

/// A batch the server accepted, in its order.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Accepted {
    pub seq: u64,
    /// Who sent it.
    pub client: u32,
    /// The sender's batch id.
    pub id: u64,
    pub changes: Vec<Change>,
}

/// Client → server.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "t")]
pub enum ClientMsg {
    /// One user action's changes.
    Batch { id: u64, changes: Vec<Change> },
}

/// Server → client.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "t")]
pub enum ServerMsg {
    /// Joined as `client`; `log` is every batch accepted so far, from the shared starting deck.
    Welcome { client: u32, log: Vec<Accepted> },
    /// A batch accepted (the sender's own comes back as confirmation).
    Accepted(Accepted),
}
