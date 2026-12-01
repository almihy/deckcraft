//! What the server keeps on its own disk so a restart (or a crash) loses nothing: per deck being
//! edited, `{data}/sessions/{deck}/state.json` (the session's state as of the last version or
//! stop) and `journal.jsonl` (what happened since, one line each, written and synced before
//! anyone hears of it). A session holding edits no version has is restored on start; the others
//! are read when someone joins, and their files are removed once unused for a while.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::io::{BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};

use deckcraft_collab::{Journal, SessionState};
use serde::{Deserialize, Serialize};

use crate::storage::Editor;

/// A session's lasting state beside the core's: who each client id is, who edited since the last
/// version, whether something wasn't saved yet, the pictures the deck may use and what the file in
/// storage was when the session last read or wrote it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Saved {
    pub state: SessionState,
    pub who: BTreeMap<u32, Editor>,
    pub editors: BTreeSet<Editor>,
    pub dirty: bool,
    /// Content hashes the deck may use and its people fetch.
    #[serde(default)]
    pub media: BTreeSet<String>,
    /// The SHA-256 of the file in storage (`None`: unknown, from before it was kept).
    #[serde(default)]
    pub stored: Option<String>,
}

/// One journal line.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Line {
    /// What changed the core's state.
    J(Journal),
    /// Client id `client` is this person.
    Who { client: u32, editor: Editor },
    /// A version was saved (the editors start over).
    Versioned,
    /// The deck may use (and its people fetch) the media with this content hash.
    Media { hash: String },
}

/// A deck's folder of session files.
#[derive(Debug)]
pub struct Persist {
    dir: PathBuf,
    journal: Option<File>,
}

impl Persist {
    pub fn new(root: &Path, deck: &str) -> Persist {
        Persist { dir: root.join(deck), journal: None }
    }

    /// The decks with session files under `root`.
    pub fn decks(root: &Path) -> Vec<String> {
        let Ok(rd) = std::fs::read_dir(root) else { return vec![] };
        let mut out: Vec<String> = rd
            .filter_map(|e| e.ok())
            .filter(|e| e.path().join("state.json").exists())
            .filter_map(|e| e.file_name().to_str().map(String::from))
            .filter(|d| crate::token::is_deck_id(d))
            .collect();
        out.sort();
        out
    }

    /// The saved state and the journal after it (a line cut short by a crash ends it).
    pub fn load(&self) -> Result<Option<(Saved, Vec<Line>)>, String> {
        let state = match std::fs::read(self.dir.join("state.json")) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("can't read {}: {e}", self.dir.display())),
        };
        let saved: Saved = serde_json::from_slice(&state).map_err(|e| format!("{}: {e}", self.dir.display()))?;
        let mut lines = vec![];
        if let Ok(f) = File::open(self.dir.join("journal.jsonl")) {
            for l in BufReader::new(f).lines() {
                let Ok(l) = l else { break };
                match serde_json::from_str::<Line>(&l) {
                    Ok(x) => lines.push(x),
                    Err(_) => break,
                }
            }
        }
        Ok(Some((saved, lines)))
    }

    /// Keep `saved` as the state and start the journal over.
    pub fn write_state(&mut self, saved: &Saved) -> Result<(), String> {
        std::fs::create_dir_all(&self.dir).map_err(|e| format!("can't make {}: {e}", self.dir.display()))?;
        let tmp = self.dir.join("state.json.part");
        let bytes = serde_json::to_vec(saved).map_err(|e| e.to_string())?;
        let mut f = File::create(&tmp).map_err(|e| format!("can't write {}: {e}", tmp.display()))?;
        f.write_all(&bytes).and_then(|()| f.sync_all()).map_err(|e| format!("can't write {}: {e}", tmp.display()))?;
        drop(f);
        std::fs::rename(&tmp, self.dir.join("state.json")).map_err(|e| format!("can't keep {}: {e}", self.dir.display()))?;
        self.journal = None;
        let f = File::create(self.dir.join("journal.jsonl")).map_err(|e| format!("can't start the journal in {}: {e}", self.dir.display()))?;
        self.journal = Some(f);
        Ok(())
    }

    /// Add `lines` to the journal, on disk before this returns.
    pub fn append(&mut self, lines: &[Line]) -> Result<(), String> {
        if lines.is_empty() {
            return Ok(());
        }
        if self.journal.is_none() {
            std::fs::create_dir_all(&self.dir).map_err(|e| e.to_string())?;
            self.journal = Some(
                OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(self.dir.join("journal.jsonl"))
                    .map_err(|e| format!("can't open the journal: {e}"))?,
            );
        }
        let Some(f) = self.journal.as_mut() else { return Err("no journal".into()) };
        let mut buf = Vec::new();
        for l in lines {
            serde_json::to_writer(&mut buf, l).map_err(|e| e.to_string())?;
            buf.push(b'\n');
        }
        f.write_all(&buf).and_then(|()| f.sync_data()).map_err(|e| format!("can't write the journal: {e}"))
    }

    /// How long ago the session's state was last written (`None`: unknown).
    pub fn age(&self, now: std::time::SystemTime) -> Option<std::time::Duration> {
        let at = std::fs::metadata(self.dir.join("state.json")).and_then(|m| m.modified()).ok()?;
        now.duration_since(at).ok()
    }

    /// The session is over (saved): its files go.
    pub fn remove(&mut self) {
        self.journal = None;
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}
