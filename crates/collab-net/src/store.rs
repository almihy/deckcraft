//! Media stores: where pictures and other media live by content hash while a deck is shared.
//! A client uploads a new picture's bytes before the change that uses it goes out, and fetches
//! the bytes of hashes it lacks; the session server puts a loaded deck's media in on load and
//! takes them back to save a version.
//!
//! In memory and in a local directory (tests, a single server), and over HTTP: `GET` and `PUT`
//! `{base}/media/{sha256}` with a bearer token (the session server answers those for its own
//! store; Arqiflow's API will answer them over its file storage).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use deckcraft_collab::media::{hash, is_hash};

/// Largest media item a store takes or hands out (the core's largest message).
pub const MAX_MEDIA: usize = 64 << 20;

/// Bytes by content hash. Implementations check what they are given: bytes put under a hash
/// they aren't are refused, and a hash that isn't one names nothing.
pub trait MediaStore: Send + Sync {
    /// The bytes with content hash `h` (`None`: not here).
    fn get(&self, h: &str) -> Result<Option<Vec<u8>>, String>;
    /// Keep `bytes` under their hash `h`.
    fn put(&self, h: &str, bytes: &[u8]) -> Result<(), String>;
    /// Whether `h` is here.
    fn has(&self, h: &str) -> Result<bool, String> {
        Ok(self.get(h)?.is_some())
    }
}

/// Refuse a hash that isn't one, or bytes that aren't what it names.
pub fn check(h: &str, bytes: Option<&[u8]>) -> Result<(), String> {
    if !is_hash(h) {
        return Err(format!("{h:?} isn't a content hash"));
    }
    if let Some(b) = bytes {
        if b.len() > MAX_MEDIA {
            return Err(format!("{} bytes is over the {} MiB a media item may have", b.len(), MAX_MEDIA >> 20));
        }
        if hash(b) != h {
            return Err(format!("the bytes aren't what {h} names"));
        }
    }
    Ok(())
}

/// A store in memory.
#[derive(Clone, Default)]
pub struct MemoryStore(Arc<Mutex<HashMap<String, Arc<Vec<u8>>>>>);

impl MemoryStore {
    pub fn new() -> MemoryStore {
        MemoryStore::default()
    }

    pub fn len(&self) -> usize {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl MediaStore for MemoryStore {
    fn get(&self, h: &str) -> Result<Option<Vec<u8>>, String> {
        check(h, None)?;
        Ok(self.0.lock().unwrap_or_else(PoisonError::into_inner).get(h).map(|b| b.to_vec()))
    }

    fn put(&self, h: &str, bytes: &[u8]) -> Result<(), String> {
        check(h, Some(bytes))?;
        self.0.lock().unwrap_or_else(PoisonError::into_inner).entry(h.to_string()).or_insert_with(|| Arc::new(bytes.to_vec()));
        Ok(())
    }

    fn has(&self, h: &str) -> Result<bool, String> {
        check(h, None)?;
        Ok(self.0.lock().unwrap_or_else(PoisonError::into_inner).contains_key(h))
    }
}

/// A store in a directory: one file per hash, under a two-letter folder (`ab/abcdef…`). Written
/// to a temporary name and renamed, so a crash never leaves a partial file under a hash.
#[derive(Clone, Debug)]
pub struct DirStore {
    dir: PathBuf,
}

impl DirStore {
    /// A store in `dir` (made when missing).
    pub fn new(dir: impl Into<PathBuf>) -> Result<DirStore, String> {
        let dir = dir.into();
        std::fs::create_dir_all(&dir).map_err(|e| format!("can't make {}: {e}", dir.display()))?;
        Ok(DirStore { dir })
    }

    fn path(&self, h: &str) -> PathBuf {
        self.dir.join(h.get(..2).unwrap_or("00")).join(h)
    }
}

impl MediaStore for DirStore {
    fn get(&self, h: &str) -> Result<Option<Vec<u8>>, String> {
        check(h, None)?;
        match std::fs::read(self.path(h)) {
            Ok(b) => Ok(Some(b)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("can't read media {h}: {e}")),
        }
    }

    fn put(&self, h: &str, bytes: &[u8]) -> Result<(), String> {
        check(h, Some(bytes))?;
        let path = self.path(h);
        if path.exists() {
            return Ok(());
        }
        let parent = path.parent().ok_or("no folder")?;
        std::fs::create_dir_all(parent).map_err(|e| format!("can't make {}: {e}", parent.display()))?;
        let tmp = parent.join(format!("{h}.{}.part", std::process::id()));
        std::fs::write(&tmp, bytes).map_err(|e| format!("can't write media {h}: {e}"))?;
        std::fs::rename(&tmp, &path).map_err(|e| format!("can't keep media {h}: {e}"))
    }

    fn has(&self, h: &str) -> Result<bool, String> {
        check(h, None)?;
        Ok(self.path(h).exists())
    }
}

/// A store over HTTP: `GET` / `PUT` `{base}/media/{sha256}` with `Authorization: Bearer {token}`
/// (`404`: not there).
#[cfg(not(target_arch = "wasm32"))]
pub struct HttpStore {
    base: String,
    token: Mutex<String>,
    agent: ureq::Agent,
    /// The deck the media belong to, named in every request (`?deck=`), for a store that keeps
    /// them per owner.
    deck: Option<String>,
}

#[cfg(not(target_arch = "wasm32"))]
impl HttpStore {
    pub fn new(base: &str, token: &str) -> HttpStore {
        let config = ureq::Agent::config_builder().timeout_global(Some(std::time::Duration::from_secs(300))).http_status_as_error(false).build();
        HttpStore { base: base.trim_end_matches('/').to_string(), token: Mutex::new(token.to_string()), agent: config.into(), deck: None }
    }

    /// The same store, its requests naming `deck` (`{base}/media/{sha256}?deck={deck}`).
    pub fn for_deck(&self, deck: &str) -> HttpStore {
        let token = self.token.lock().unwrap_or_else(PoisonError::into_inner).clone();
        HttpStore { base: self.base.clone(), token: Mutex::new(token), agent: self.agent.clone(), deck: Some(deck.to_string()) }
    }

    /// Use `token` from now on (tokens are short-lived).
    pub fn set_token(&self, token: &str) {
        *self.token.lock().unwrap_or_else(PoisonError::into_inner) = token.to_string();
    }

    fn url(&self, h: &str) -> String {
        // Deck ids are letters, digits, `-` and `_`: nothing to escape.
        match &self.deck {
            Some(d) => format!("{}/media/{h}?deck={d}", self.base),
            None => format!("{}/media/{h}", self.base),
        }
    }

    fn auth(&self) -> String {
        format!("Bearer {}", self.token.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl MediaStore for HttpStore {
    fn get(&self, h: &str) -> Result<Option<Vec<u8>>, String> {
        check(h, None)?;
        let mut r = self.agent.get(&self.url(h)).header("Authorization", &self.auth()).call().map_err(|e| format!("can't fetch media {h}: {e}"))?;
        match r.status().as_u16() {
            200 => {
                let b = r.body_mut().with_config().limit(MAX_MEDIA as u64).read_to_vec().map_err(|e| format!("can't fetch media {h}: {e}"))?;
                check(h, Some(&b))?;
                Ok(Some(b))
            }
            404 => Ok(None),
            s => Err(format!("fetching media {h}: the store answered {s}")),
        }
    }

    fn put(&self, h: &str, bytes: &[u8]) -> Result<(), String> {
        check(h, Some(bytes))?;
        let r = self
            .agent
            .put(&self.url(h))
            .header("Authorization", &self.auth())
            .header("Content-Type", "application/octet-stream")
            .send(bytes)
            .map_err(|e| format!("can't upload media {h}: {e}"))?;
        match r.status().as_u16() {
            200..=299 => Ok(()),
            s => Err(format!("uploading media {h}: the store answered {s}")),
        }
    }

    /// `HEAD {base}/media/{sha256}`: whether the store has it, without fetching the bytes.
    fn has(&self, h: &str) -> Result<bool, String> {
        check(h, None)?;
        let r = self.agent.head(&self.url(h)).header("Authorization", &self.auth()).call().map_err(|e| format!("can't ask for media {h}: {e}"))?;
        match r.status().as_u16() {
            200..=299 => Ok(true),
            404 => Ok(false),
            s => Err(format!("asking for media {h}: the store answered {s}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stores() -> Vec<Box<dyn MediaStore>> {
        let dir = std::env::temp_dir().join(format!("deckcraft-media-test-{}-{}", std::process::id(), hash(b"x").get(..6).unwrap_or("")));
        let _ = std::fs::remove_dir_all(&dir);
        vec![Box::new(MemoryStore::new()), Box::new(DirStore::new(&dir).unwrap())]
    }

    #[test]
    fn stores_keep_bytes_by_hash_and_refuse_what_isnt_it() {
        for s in stores() {
            let b = b"picture bytes".to_vec();
            let h = hash(&b);
            assert_eq!(s.get(&h).unwrap(), None);
            assert!(s.put(&h, b"other bytes").is_err(), "bytes that aren't the hash's");
            s.put(&h, &b).unwrap();
            s.put(&h, &b).unwrap();
            assert_eq!(s.get(&h).unwrap(), Some(b));
            assert!(s.has(&h).unwrap());
            // A name that isn't a hash never becomes a path.
            assert!(s.get("../../etc/passwd").is_err());
            assert!(s.get(&h.to_uppercase()).is_err());
        }
    }
}
