//! The server's settings, from the environment (see the README's "Session server").

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use deckcraft_collab_net::{DirStore, HttpStore, MediaStore};

use crate::storage::{DirStorage, HttpStorage, Storage};

/// Limits, after FigCraft's (`NetLimits`, `figcraft_collab::Limits`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Limits {
    /// Largest message a client may send (a batch can be large; pictures travel apart).
    pub max_message: usize,
    /// The hello must be in this long after connecting.
    pub hello_timeout: Duration,
    /// A connection silent this long is dropped (clients ping every 15 s).
    pub idle_timeout: Duration,
    /// Messages a client may send per second on average, and in a burst; past that it is
    /// disconnected.
    pub rate: f64,
    pub burst: f64,
    /// Presence a client may send per second on average, and in a burst (apart from the above);
    /// past that it is dropped.
    pub presence_rate: f64,
    pub presence_burst: f64,
    /// Messages queued for one client before it counts as stuck and is disconnected.
    pub queue: usize,
    /// Connections at once.
    pub max_connections: usize,
    /// People in one deck.
    pub max_people: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_message: deckcraft_collab::Limits::default().max_message_bytes,
            hello_timeout: Duration::from_secs(10),
            idle_timeout: Duration::from_secs(45),
            rate: 100.0,
            burst: 400.0,
            presence_rate: 40.0,
            presence_burst: 80.0,
            queue: 1024,
            max_connections: 1024,
            max_people: 256,
        }
    }
}

/// Everything the server runs with.
#[derive(Clone)]
pub struct Config {
    pub listen: String,
    /// Signs session tokens (shared with the app that signs people in).
    pub secret: Vec<u8>,
    /// Session files (journals) live here.
    pub data: PathBuf,
    pub storage: Arc<dyn Storage>,
    pub media: Arc<dyn MediaStore>,
    /// The media store over HTTP (`DECKCRAFT_MEDIA_URL`): its requests name the deck.
    pub media_http: Option<Arc<HttpStore>>,
    /// Whether this server answers `GET`/`PUT /media/{sha256}` itself (its media store is local).
    pub serve_media: bool,
    /// A version is saved this often while a deck is edited.
    pub save_every: Duration,
    /// A deck nobody is in stays loaded this long, then it is saved and unloaded.
    pub linger: Duration,
    /// An unloaded deck's session files stay this long: someone away that long (offline with
    /// edits queued) still comes back into the same session; after it, into a new one.
    pub keep: Duration,
    /// `Access-Control-Allow-Origin` for media requests.
    pub allow_origin: String,
    pub limits: Limits,
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

fn secs(name: &str, default: u64) -> Result<Duration, String> {
    match env(name) {
        Some(v) => v.trim().parse::<f64>().map(Duration::from_secs_f64).map_err(|_| format!("{name}={v} isn't a number")),
        None => Ok(Duration::from_secs(default)),
    }
}

impl Config {
    /// The media store for `deck`'s pictures (over HTTP, its requests name the deck).
    pub fn media_for(&self, deck: &str) -> Arc<dyn MediaStore> {
        match &self.media_http {
            Some(h) => Arc::new(h.for_deck(deck)),
            None => self.media.clone(),
        }
    }

    /// From the environment.
    pub fn from_env() -> Result<Config, String> {
        let secret = env("DECKCRAFT_SESSION_SECRET").ok_or("DECKCRAFT_SESSION_SECRET isn't set: it signs session tokens")?;
        if secret.len() < 16 {
            return Err("DECKCRAFT_SESSION_SECRET is too short (at least 16 characters)".into());
        }
        let data = PathBuf::from(env("DECKCRAFT_DATA_DIR").unwrap_or_else(|| "data".into()));
        let storage: Arc<dyn Storage> = match env("DECKCRAFT_STORAGE_URL") {
            Some(url) => {
                Arc::new(HttpStorage::new(&url, &env("DECKCRAFT_STORAGE_TOKEN").ok_or("DECKCRAFT_STORAGE_URL needs DECKCRAFT_STORAGE_TOKEN")?))
            }
            None => Arc::new(DirStorage::new(data.join("decks"))?),
        };
        let (media, media_http, serve_media): (Arc<dyn MediaStore>, _, bool) = match env("DECKCRAFT_MEDIA_URL") {
            Some(url) => {
                let token = env("DECKCRAFT_MEDIA_TOKEN")
                    .or_else(|| env("DECKCRAFT_STORAGE_TOKEN"))
                    .ok_or("DECKCRAFT_MEDIA_URL needs DECKCRAFT_MEDIA_TOKEN")?;
                let store = Arc::new(HttpStore::new(&url, &token));
                (store.clone(), Some(store), false)
            }
            None => (Arc::new(DirStore::new(data.join("media"))?), None, true),
        };
        let save_every = match env("DECKCRAFT_SAVE_MINUTES") {
            Some(v) => Duration::from_secs_f64(v.trim().parse::<f64>().map_err(|_| format!("DECKCRAFT_SAVE_MINUTES={v} isn't a number"))? * 60.0),
            None => Duration::from_secs(300),
        };
        let mut limits = Limits::default();
        if let Some(v) = env("DECKCRAFT_MAX_MESSAGE_MB") {
            limits.max_message = v.trim().parse::<usize>().map_err(|_| format!("DECKCRAFT_MAX_MESSAGE_MB={v} isn't a number"))? << 20;
        }
        Ok(Config {
            listen: env("DECKCRAFT_LISTEN").unwrap_or_else(|| "0.0.0.0:8792".into()),
            secret: secret.into_bytes(),
            data,
            storage,
            media,
            media_http,
            serve_media,
            save_every,
            linger: secs("DECKCRAFT_LINGER_SECONDS", 600)?,
            keep: Duration::from_secs_f64(
                env("DECKCRAFT_KEEP_SESSION_DAYS")
                    .map_or(Ok(30.0), |v| v.trim().parse::<f64>().map_err(|_| format!("DECKCRAFT_KEEP_SESSION_DAYS={v} isn't a number")))?
                    .max(0.0)
                    * 86_400.0,
            ),
            allow_origin: env("DECKCRAFT_ALLOW_ORIGIN").unwrap_or_else(|| "*".into()),
            limits,
        })
    }
}
