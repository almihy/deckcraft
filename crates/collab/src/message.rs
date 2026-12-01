//! The messages between clients and a session server, and their two encodings: binary (a wire
//! version byte, then postcard) and JSON (the same types through `serde_json`, for debugging and
//! agents). Property values inside are JSON in both ([`crate::Json`]).
//!
//! After FigCraft's `crates/collab/src/message.rs` (MIT OR Apache-2.0), cut to what document sync
//! needs: no managing, libraries, branches or signals. Presence (FigCraft's `Presence`, cut to a
//! slide) is the last variant of each enum (postcard numbers variants by position, so existing
//! ones never move).

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::Error;
use crate::change::Change;

/// The protocol a [`Hello`] speaks (2: people have colours, and presence).
pub const PROTOCOL: u32 = 2;

/// The first byte of every binary message.
pub const WIRE_VERSION: u8 = 1;

/// The most refused batch ids [`Processed`] remembers per client.
pub const MAX_REFUSED: usize = 1024;

/// What a participant may do in a session (from their sign-in).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Access {
    /// Edit anything.
    #[default]
    Edit,
    /// See the deck and add, answer and resolve comments.
    Comment,
    /// See the deck only.
    View,
}

/// Coming back after a dropped connection: the session, the id it had, the last sequence number
/// it applied and the secret its id was given with.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resume {
    pub session: u64,
    pub client_id: u32,
    pub seq: u64,
    pub secret: u64,
}

/// The first message of a connection.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    pub protocol: u32,
    /// What the session server checks the participant's sign-in with (the transport may also
    /// carry it).
    pub token: String,
    /// The name others see.
    pub name: String,
    pub resume: Option<Resume>,
}

impl Hello {
    pub fn new(token: &str, name: &str) -> Hello {
        Hello { protocol: PROTOCOL, token: token.to_string(), name: name.to_string(), resume: None }
    }
}

/// A batch the server accepted, in its order.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Accepted {
    pub seq: u64,
    /// Who sent it.
    pub author: u32,
    /// The sender's batch id.
    pub batch_id: u64,
    pub changes: Vec<Change>,
}

/// What the server did with a client's batches: the last batch id it processed and the latest
/// refused ones.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Processed {
    pub last_batch: u64,
    pub refused: Vec<u64>,
}

impl Processed {
    /// Note batch `batch_id` as processed (`refused`: not accepted).
    pub fn note(&mut self, batch_id: u64, refused: bool) {
        self.last_batch = self.last_batch.max(batch_id);
        if refused {
            self.refused.push(batch_id);
            let over = self.refused.len().saturating_sub(MAX_REFUSED);
            self.refused.drain(..over);
        }
    }
}

/// How a [`ServerMsg::Welcome`] brings a client up to date.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CatchUp {
    /// The whole presentation ([`Replica::snapshot`](crate::Replica::snapshot)): a new participant,
    /// or one whose missed batches are no longer in the server's log.
    Snapshot(Vec<Change>),
    /// The batches a reconnecting client missed, in order.
    Delta(Vec<Accepted>),
}

/// Client → server.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ClientMsg {
    Hello(Hello),
    /// One user action's changes (one undo step), made on top of sequence number `base_seq`.
    Changes {
        base_seq: u64,
        batch_id: u64,
        changes: Vec<Change>,
    },
    /// The highest sequence number applied.
    Ack {
        seq: u64,
    },
    Ping,
    /// Where this participant is now (latest wins; never stored).
    Presence(Presence),
}

/// Server → client.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ServerMsg {
    /// Joined as `client_id` (which is also the id space the client allocates from), at sequence
    /// number `seq`; what the server did with this id's batches before; what the client may do;
    /// the secret to resume the id with.
    Welcome {
        session: u64,
        client_id: u32,
        seq: u64,
        catch_up: CatchUp,
        processed: Processed,
        access: Access,
        secret: u64,
    },
    /// A batch accepted, to everyone (the author gets its own back as confirmation).
    Changes(Accepted),
    /// A batch was refused: why, and the current values of what it touched.
    Reject {
        batch_id: u64,
        reason: String,
        fixes: Vec<Change>,
    },
    /// The connection is refused (protocol version, sign-in, session full, a message out of place).
    Refused {
        reason: String,
    },
    Pong,
    /// Who is in the session now (to everyone, after someone joins or leaves).
    People {
        people: Vec<Person>,
    },
    /// Someone else's presence (theirs only, latest wins); a newcomer gets everyone's after its
    /// welcome.
    Presence {
        client_id: u32,
        presence: Presence,
    },
}

/// Someone in a session: their client id (one per connection: one person in two tabs is two),
/// the name others see, what they may do, their colour (`#RRGGBB`, from [`PEOPLE`]) and who they
/// are to the app that signed them in (its id for the person, the token's `sub`; empty when the
/// session server doesn't sign people in).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Person {
    pub id: u32,
    pub name: String,
    pub role: Access,
    pub color: String,
    pub sub: String,
}

/// The colours the server hands out, the first one nobody in the session has (FigCraft's
/// palette).
pub const PEOPLE: [&str; 8] = ["#0D99FF", "#9747FF", "#14AE5C", "#F24822", "#D9730D", "#E83E8C", "#00A3A3", "#665CE0"];

/// Most selected shapes a presence carries (others are left out).
pub const MAX_PRESENCE_SELECTION: usize = 512;

/// Coordinates in a presence are kept within this far from the slide's origin (points).
const MAX_COORD: f64 = 1.0e7;

/// Where someone is and what they look at: ephemeral (never stored, dropped when they leave),
/// latest wins. After FigCraft's `Presence` (MIT OR Apache-2.0), on DeckCraft's slides: shape ids
/// are unique per slide only, so the pointer, the selection, the view and the text all belong to
/// the slide named.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Presence {
    /// The slide shown in the normal view (its id); `None` elsewhere (a master, the sorter).
    pub slide: Option<u32>,
    /// The pointer over that slide, in slide coordinates (points).
    pub pointer: Option<(f64, f64)>,
    /// The selected shapes on that slide.
    pub selection: Vec<u32>,
    /// The part of the slide in view, `(x, y, width, height)` in slide coordinates (what someone
    /// following sees).
    pub view: Option<(f64, f64, f64, f64)>,
    /// The text being typed in, with the caret and the selection.
    pub text: Option<EditingText>,
}

/// Someone typing in a shape's text (or a table cell's): the selection's two ends as
/// `(paragraph, character)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EditingText {
    pub shape: u32,
    /// The table cell `(row, column)`, when typing in one.
    pub cell: Option<(u32, u32)>,
    pub anchor: (u32, u32),
    pub caret: (u32, u32),
}

impl Presence {
    /// Untrusted input made safe to pass on and show: numbers that aren't finite go (with what
    /// holds them), coordinates are kept near the slide, the selection loses repeats and is cut
    /// to [`MAX_PRESENCE_SELECTION`], and nothing but the slide stays without one.
    pub fn clean(mut self) -> Presence {
        let near = |v: f64| v.is_finite() && v.abs() <= MAX_COORD;
        self.pointer = self.pointer.filter(|(x, y)| near(*x) && near(*y));
        self.view = self.view.filter(|(x, y, w, h)| near(*x) && near(*y) && near(*w) && near(*h) && *w > 0.0 && *h > 0.0);
        let mut seen = std::collections::BTreeSet::new();
        self.selection.retain(|id| seen.insert(*id));
        self.selection.truncate(MAX_PRESENCE_SELECTION);
        if self.slide.is_none() {
            self.pointer = None;
            self.selection.clear();
            self.view = None;
            self.text = None;
        }
        self
    }
}

/// The binary form of `msg`: [`WIRE_VERSION`], then postcard.
pub fn encode<T: Serialize>(msg: &T) -> Result<Vec<u8>, Error> {
    postcard::to_extend(msg, vec![WIRE_VERSION]).map_err(|e| Error::Encode(e.to_string()))
}

/// Read a binary message of at most `max_bytes` (untrusted input: never panics, and refuses
/// trailing bytes).
pub fn decode<T: DeserializeOwned>(bytes: &[u8], max_bytes: usize) -> Result<T, Error> {
    if bytes.len() > max_bytes {
        return Err(Error::Decode(format!("message of {} bytes is over the {max_bytes}-byte limit", bytes.len())));
    }
    let Some((&version, body)) = bytes.split_first() else { return Err(Error::Decode("empty message".into())) };
    if version != WIRE_VERSION {
        return Err(Error::Decode(format!("wire version {version}, expected {WIRE_VERSION}")));
    }
    let (msg, rest) = postcard::take_from_bytes::<T>(body).map_err(|e| Error::Decode(e.to_string()))?;
    if !rest.is_empty() {
        return Err(Error::Decode(format!("{} bytes after the message", rest.len())));
    }
    Ok(msg)
}

/// The JSON form of `msg`.
pub fn encode_json<T: Serialize>(msg: &T) -> Result<String, Error> {
    serde_json::to_string(msg).map_err(|e| Error::Encode(e.to_string()))
}

/// Read the JSON form of a message of at most `max_bytes` (nesting is capped by the parser).
pub fn decode_json<T: DeserializeOwned>(text: &str, max_bytes: usize) -> Result<T, Error> {
    if text.len() > max_bytes {
        return Err(Error::Decode(format!("message of {} bytes is over the {max_bytes}-byte limit", text.len())));
    }
    serde_json::from_str(text).map_err(|e| Error::Decode(e.to_string()))
}
