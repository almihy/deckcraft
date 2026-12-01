//! The messages between clients and a session server, and their two encodings: binary (a wire
//! version byte, then postcard) and JSON (the same types through `serde_json`, for debugging and
//! agents). Property values inside are JSON in both ([`crate::Json`]).
//!
//! After FigCraft's `crates/collab/src/message.rs` (MIT OR Apache-2.0), cut to what document sync
//! needs: no managing, libraries, branches or signals. Presence comes later as new variants at the
//! end of the enums (postcard numbers variants by position, so existing ones never move).

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::Error;
use crate::change::Change;

/// The protocol a [`Hello`] speaks.
pub const PROTOCOL: u32 = 1;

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
}

/// Someone in a session: their client id, the name others see and what they may do.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Person {
    pub id: u32,
    pub name: String,
    pub role: Access,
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
