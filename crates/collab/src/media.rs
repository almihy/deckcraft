//! Media by content hash. Pictures and other embedded files don't travel inside changes and
//! snapshots: a media object's `sha256` property names its bytes (lowercase hex SHA-256), and the
//! bytes go through a media store beside the session (the transport's business). A replica keeps
//! the hash of every media item beside the model, as it keeps entry ids, and a shared
//! [`MediaBytes`] of the bytes it has: an item whose bytes haven't arrived has empty `data` until
//! [`Replica::fill_media`](crate::Replica::fill_media) puts them in (not an edit: nothing is sent,
//! no undo step).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use sha2::{Digest, Sha256};

use crate::change::{Change, Obj};

/// The property a media object's content hash travels as.
pub const HASH: &str = "sha256";

/// The hash of no bytes (a linked file or an empty one has it).
pub const EMPTY_HASH: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

/// The lowercase hex SHA-256 of `bytes`.
pub fn hash(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut s = String::with_capacity(64);
    for b in digest {
        s.push(char::from(b"0123456789abcdef"[usize::from(b >> 4)]));
        s.push(char::from(b"0123456789abcdef"[usize::from(b & 15)]));
    }
    s
}

/// Whether `s` is a content hash as it travels: 64 lowercase hex digits (safe as a file or URL
/// name).
pub fn is_hash(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The bytes a client (or server) has, by content hash; shared by its replicas.
#[derive(Clone, Default)]
pub struct MediaBytes(Arc<Mutex<HashMap<String, Arc<Vec<u8>>>>>);

impl std::fmt::Debug for MediaBytes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "MediaBytes({} items)", self.len())
    }
}

impl MediaBytes {
    pub fn new() -> MediaBytes {
        MediaBytes::default()
    }

    fn with<R>(&self, f: impl FnOnce(&mut HashMap<String, Arc<Vec<u8>>>) -> R) -> R {
        f(&mut self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// The bytes with content hash `h`.
    pub fn get(&self, h: &str) -> Option<Arc<Vec<u8>>> {
        self.with(|m| m.get(h).cloned())
    }

    pub fn contains(&self, h: &str) -> bool {
        self.with(|m| m.contains_key(h))
    }

    /// Keep `bytes` under hash `h` (the caller computed or checked it); bytes already kept under
    /// `h` stay (so every item showing them shares one copy). Returns the copy kept.
    pub fn insert(&self, h: &str, bytes: Arc<Vec<u8>>) -> Arc<Vec<u8>> {
        self.with(|m| m.entry(h.to_string()).or_insert(bytes).clone())
    }

    /// Keep `bytes` if they are what hash `h` names; false (keeping nothing) when they aren't.
    pub fn insert_checked(&self, h: &str, bytes: Arc<Vec<u8>>) -> bool {
        if hash(&bytes) != h {
            return false;
        }
        self.insert(h, bytes);
        true
    }

    pub fn len(&self) -> usize {
        self.with(|m| m.len())
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Every hash kept.
    pub fn hashes(&self) -> Vec<String> {
        self.with(|m| m.keys().cloned().collect())
    }
}

/// The content hashes `changes` give media objects (what must be in the media store before they
/// are sent, and what a receiver may lack), in order, each once.
pub fn hashes_in(changes: &[Change]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for c in changes {
        let h = match c {
            Change::Create { obj: Obj::Media(_), value, .. } => value.0.get(HASH).and_then(|v| v.as_str()),
            Change::Set { obj: Obj::Media(_), prop, value } if prop == HASH => value.0.as_str(),
            _ => None,
        };
        if let Some(h) = h
            && h != EMPTY_HASH
            && !out.iter().any(|x| x == h)
        {
            out.push(h.to_string());
        }
    }
    out
}
