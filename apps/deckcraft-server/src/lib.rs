//! DeckCraft's live session server: many decks at once, one session each (the collaboration
//! core's [`deckcraft_collab::Server`]), people signed in with a short-lived token the app that
//! knows them signs, versions saved to storage, and a journal so a restart loses nothing. One port
//! carries the sessions (WebSocket), `GET /health` and, when it keeps the media itself,
//! `GET`/`PUT /media/{sha256}`. See the README's "Session server" for its settings.
//!
//! The design is FigCraft's `figcraft-server` and `collab-net` hub (storytold/figcraft, MIT OR
//! Apache-2.0), cut to document sync; files say what they were adapted from.
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]
#![forbid(unsafe_code)]

pub mod config;
pub mod conn;
pub mod hub;
pub mod persist;
pub mod storage;
pub mod token;

use std::net::{SocketAddr, TcpListener};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::thread::JoinHandle;
use std::time::Duration;

pub use config::Config;

/// A running server.
pub struct Running {
    pub addr: SocketAddr,
    hub: Sender<hub::HubIn>,
    thread: Option<JoinHandle<()>>,
}

impl Running {
    /// Save every deck, close every connection and stop the hub (the listener stops with the
    /// process).
    pub fn stop(mut self) {
        let (tx, rx) = channel();
        if self.hub.send(hub::HubIn::Stop(tx)).is_ok() {
            let _ = rx.recv_timeout(Duration::from_secs(600));
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }

    /// A sender to the hub (for a stop signal handler).
    pub fn hub(&self) -> Sender<hub::HubIn> {
        self.hub.clone()
    }
}

/// Start serving on `cfg.listen` (the sessions on disk restored first).
pub fn serve(cfg: Config) -> Result<Running, String> {
    let listener = TcpListener::bind(&cfg.listen).map_err(|e| format!("can't listen on {}: {e}", cfg.listen))?;
    let addr = listener.local_addr().map_err(|e| e.to_string())?;
    let (tx, rx) = channel();
    let h = hub::Hub::new(cfg.clone()).with_loader(tx.clone());
    let thread = std::thread::Builder::new().name("hub".into()).spawn(move || h.run(&rx)).map_err(|e| e.to_string())?;
    let (hub_tx, cfg) = (tx.clone(), Arc::new(cfg));
    let next = Arc::new(AtomicU64::new(1));
    let open = Arc::new(AtomicUsize::new(0));
    std::thread::Builder::new()
        .name("accept".into())
        .spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let (cfg, hub, open) = (cfg.clone(), hub_tx.clone(), open.clone());
                let conn = next.fetch_add(1, Ordering::Relaxed);
                open.fetch_add(1, Ordering::Relaxed);
                let spawned = std::thread::Builder::new().name("conn".into()).spawn(move || {
                    conn::serve(stream, conn, &cfg, &hub, &open);
                    open.fetch_sub(1, Ordering::Relaxed);
                });
                if spawned.is_err() {
                    log::error!("event=spawn_failed");
                }
            }
        })
        .map_err(|e| e.to_string())?;
    log::info!("event=listening addr={addr}");
    Ok(Running { addr, hub: tx, thread: Some(thread) })
}

/// Log lines to stderr at `level` and above.
pub fn init_log(level: log::LevelFilter) {
    struct Stderr;
    impl log::Log for Stderr {
        fn enabled(&self, m: &log::Metadata) -> bool {
            m.level() <= log::max_level() && (m.target().starts_with("deckcraft") || m.level() <= log::Level::Warn)
        }
        fn log(&self, r: &log::Record) {
            if self.enabled(r.metadata()) {
                eprintln!("{} {}", r.level(), r.args());
            }
        }
        fn flush(&self) {}
    }
    static LOGGER: Stderr = Stderr;
    if log::set_logger(&LOGGER).is_ok() {
        log::set_max_level(level);
    }
}

#[cfg(test)]
mod server_tests;
