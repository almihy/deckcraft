//! Where decks are kept: the server loads a deck when its first person joins and saves a
//! `.deckcraft` version on the last leave, every few minutes while it is edited, and when it
//! stops. In a local directory (tests, a server on its own), or over HTTP: `GET
//! {base}/decks/{deck}/current` (the bytes; `404`: a new deck) and `POST
//! {base}/decks/{deck}/versions` (multipart: `editors`, JSON `[{id, name}]` of the people who
//! edited since the last version, and `file`, the `.deckcraft`), with the server's own bearer
//! token. Arqiflow's API answers those.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// Someone who edited a deck.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Editor {
    pub id: String,
    pub name: String,
}

/// Largest deck file taken from storage.
pub const MAX_DECK: u64 = 1 << 30;

pub trait Storage: Send + Sync {
    /// The deck's current file (`None`: no such deck yet, it starts empty).
    fn load(&self, deck: &str) -> Result<Option<Vec<u8>>, String>;
    /// Keep `bytes` as the deck's next version, made by `editors`.
    fn save_version(&self, deck: &str, bytes: &[u8], editors: &[Editor]) -> Result<(), String>;
}

/// Decks in a directory: `{dir}/{deck}/current.deckcraft`, and each version as
/// `{dir}/{deck}/versions/{n}.deckcraft` with `{n}.json` saying who edited it.
#[derive(Clone, Debug)]
pub struct DirStorage {
    dir: PathBuf,
}

impl DirStorage {
    pub fn new(dir: impl Into<PathBuf>) -> Result<DirStorage, String> {
        let dir = dir.into();
        std::fs::create_dir_all(&dir).map_err(|e| format!("can't make {}: {e}", dir.display()))?;
        Ok(DirStorage { dir })
    }

    /// The versions saved of `deck`, oldest first: (file, editors).
    pub fn versions(&self, deck: &str) -> Vec<(PathBuf, Vec<Editor>)> {
        let dir = self.dir.join(deck).join("versions");
        let mut out = vec![];
        for n in 1.. {
            let f = dir.join(format!("{n}.deckcraft"));
            if !f.exists() {
                break;
            }
            let who = std::fs::read(dir.join(format!("{n}.json"))).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
            out.push((f, who));
        }
        out
    }
}

fn write_atomic(path: &std::path::Path, bytes: &[u8]) -> Result<(), String> {
    let tmp = path.with_extension("part");
    std::fs::write(&tmp, bytes).map_err(|e| format!("can't write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("can't keep {}: {e}", path.display()))
}

impl Storage for DirStorage {
    fn load(&self, deck: &str) -> Result<Option<Vec<u8>>, String> {
        match std::fs::read(self.dir.join(deck).join("current.deckcraft")) {
            Ok(b) => Ok(Some(b)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("can't read deck {deck}: {e}")),
        }
    }

    fn save_version(&self, deck: &str, bytes: &[u8], editors: &[Editor]) -> Result<(), String> {
        let dir = self.dir.join(deck).join("versions");
        std::fs::create_dir_all(&dir).map_err(|e| format!("can't make {}: {e}", dir.display()))?;
        let n = self.versions(deck).len() + 1;
        write_atomic(&dir.join(format!("{n}.json")), &serde_json::to_vec(editors).map_err(|e| e.to_string())?)?;
        write_atomic(&dir.join(format!("{n}.deckcraft")), bytes)?;
        write_atomic(&self.dir.join(deck).join("current.deckcraft"), bytes)
    }
}

/// Decks over HTTP (see the module).
pub struct HttpStorage {
    base: String,
    token: String,
    agent: ureq::Agent,
}

impl HttpStorage {
    pub fn new(base: &str, token: &str) -> HttpStorage {
        let config = ureq::Agent::config_builder().timeout_global(Some(std::time::Duration::from_secs(300))).http_status_as_error(false).build();
        HttpStorage { base: base.trim_end_matches('/').to_string(), token: token.to_string(), agent: config.into() }
    }
}

impl Storage for HttpStorage {
    fn load(&self, deck: &str) -> Result<Option<Vec<u8>>, String> {
        let url = format!("{}/decks/{deck}/current", self.base);
        let mut r = self
            .agent
            .get(&url)
            .header("Authorization", &format!("Bearer {}", self.token))
            .call()
            .map_err(|e| format!("can't load deck {deck}: {e}"))?;
        match r.status().as_u16() {
            200 => r.body_mut().with_config().limit(MAX_DECK).read_to_vec().map(Some).map_err(|e| format!("can't load deck {deck}: {e}")),
            404 => Ok(None),
            s => Err(format!("loading deck {deck}: storage answered {s}")),
        }
    }

    fn save_version(&self, deck: &str, bytes: &[u8], editors: &[Editor]) -> Result<(), String> {
        let url = format!("{}/decks/{deck}/versions", self.base);
        let boundary = format!("deckcraft-{}", deckcraft_collab::media::hash(bytes).get(..24).unwrap_or("boundary"));
        let mut body = Vec::with_capacity(bytes.len() + 512);
        body.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"editors\"\r\nContent-Type: application/json\r\n\r\n").as_bytes(),
        );
        body.extend_from_slice(&serde_json::to_vec(editors).map_err(|e| e.to_string())?);
        body.extend_from_slice(
            format!("\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{deck}.deckcraft\"\r\nContent-Type: application/octet-stream\r\n\r\n")
                .as_bytes(),
        );
        body.extend_from_slice(bytes);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        let r = self
            .agent
            .post(&url)
            .header("Authorization", &format!("Bearer {}", self.token))
            .header("Content-Type", &format!("multipart/form-data; boundary={boundary}"))
            .send(&body[..])
            .map_err(|e| format!("can't save deck {deck}: {e}"))?;
        match r.status().as_u16() {
            200..=299 => Ok(()),
            s => Err(format!("saving deck {deck}: storage answered {s}")),
        }
    }
}
