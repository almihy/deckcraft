//! `run --join URL`: the commands run in a live session (`apps/deckcraft-server`) as one of its
//! participants, so everyone in it sees the change at once, instead of on a file. The
//! presentation is the session's: the CLI joins, waits for the welcome (the deck as everyone has
//! it), runs the commands, sends what they changed as one batch (one step of this participant's
//! undo), waits until the server has taken it, and leaves. A token whose claims say `agent` makes
//! the server save a version as it leaves. `--save` writes the session's deck as it is then, with
//! its pictures fetched first.
//!
//! The token and the media store's address come from the environment (`DECKCRAFT_JOIN_TOKEN`,
//! `DECKCRAFT_JOIN_MEDIA`, else the session server's own address), not the command line, which
//! other users of the computer can read.

use std::sync::Arc;
use std::time::{Duration, Instant};

use deckcraft_collab_net::{Config, HttpStore, NativeLink, Peer};
use deckcraft_engine::Session;
use deckcraft_engine::collab::{ClientMsg, Hello, Presence, ServerMsg};
use serde_json::Value;

/// The engine's live session as the link's peer (as the web app's `SessionPeer`).
struct SessionPeer<'a>(&'a mut Session);

impl Peer for SessionPeer<'_> {
    fn connected(&mut self) {
        self.0.collab_reconnect();
    }
    fn dropped(&mut self) {
        self.0.collab_disconnect();
    }
    fn receive(&mut self, msg: ServerMsg) {
        self.0.collab_receive_msg(msg);
    }
    fn outgoing(&mut self) -> Vec<ClientMsg> {
        self.0.collab_sync_msgs()
    }
    fn media(&self, hash: &str) -> Option<Arc<Vec<u8>>> {
        self.0.collab_media(hash)
    }
    fn missing_media(&self) -> Vec<String> {
        self.0.collab_missing_media()
    }
    fn media_arrived(&mut self, hash: &str, bytes: Arc<Vec<u8>>) -> bool {
        self.0.collab_media_arrived(hash, bytes)
    }
    fn presence(&mut self) -> Option<Presence> {
        None
    }
}

/// The HTTP origin of a WebSocket URL (where a session server answers media requests).
pub fn http_of(url: &str) -> String {
    let (scheme, rest) =
        if let Some(r) = url.strip_prefix("wss://") { ("https://", r) } else { ("http://", url.strip_prefix("ws://").unwrap_or(url)) };
    format!("{scheme}{}", rest.split('/').next().unwrap_or(rest))
}

/// A joined session.
pub struct Joined {
    link: NativeLink,
    until: Instant,
}

fn status(s: &Session) -> Value {
    s.collab_status()
}

fn broken(s: &Session) -> Option<String> {
    status(s).get("broken").and_then(Value::as_str).map(str::to_string)
}

impl Joined {
    /// Join the session at `url` with `token` (the presentation open in `s` is replaced by the
    /// session's), waiting at most `wait` for this and for each step after it.
    pub fn join(s: &mut Session, url: &str, token: &str, media: Option<&str>, wait: Duration) -> Result<Joined, String> {
        s.collab_begin(Hello::new(token, ""), false).map_err(|e| e.to_string())?;
        let base = media.map_or_else(|| http_of(url), str::to_string);
        let store = Arc::new(HttpStore::new(&base, token));
        let link = NativeLink::connect(url, store, Config::default());
        let mut j = Joined { link, until: Instant::now() + wait };
        j.until_true(s, "joining the session", |s| !status(s).get("client").is_none_or(Value::is_null))?;
        Ok(j)
    }

    fn until_true(&mut self, s: &mut Session, what: &str, mut done: impl FnMut(&Session) -> bool) -> Result<(), String> {
        loop {
            self.link.pump(&mut SessionPeer(s));
            if let Some(why) = broken(s) {
                return Err(format!("{what}: {why}"));
            }
            if let Some(why) = self.link.status().reason.filter(|_| status(s).get("client").is_none_or(Value::is_null)) {
                return Err(format!("{what}: {why}"));
            }
            if done(s) {
                return Ok(());
            }
            if Instant::now() >= self.until {
                return Err(format!("{what}: the session server didn't answer in time"));
            }
            self.link.wait(&mut SessionPeer(s), Duration::from_millis(50));
        }
    }

    /// Send what the commands changed (one batch) and wait until the server took it; an error
    /// says why it was refused. With `media`, also wait for the deck's pictures (to save it).
    pub fn finish(&mut self, s: &mut Session, media: bool, wait: Duration) -> Result<(), String> {
        self.until = Instant::now() + wait;
        // The batch is made by the next pump (the link asks the session what to send).
        self.link.pump(&mut SessionPeer(s));
        let idle = |s: &Session| {
            let st = status(s);
            st.get("pending").and_then(Value::as_u64) == Some(0) && (!media || st.get("missingMedia").and_then(Value::as_u64).unwrap_or(0) == 0)
        };
        self.until_true(s, "sending the change", idle)?;
        let refused: Vec<String> = s.collab_take_notices();
        if !refused.is_empty() {
            return Err(refused.join("; "));
        }
        Ok(())
    }

    /// Leave the session (the server saves a version as an agent leaves).
    pub fn leave(mut self, s: &mut Session) {
        // Let what is queued go first (a pump), then close.
        self.link.pump(&mut SessionPeer(s));
        self.link.close();
        s.collab_end();
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use std::sync::Arc;
    use std::time::Duration;

    use deckcraft_collab_net::DirStore;
    use deckcraft_engine::Session;
    use deckcraft_server::storage::DirStorage;
    use deckcraft_server::token::{self, Claims};
    use deckcraft_server::{Config, config::Limits};
    use serde_json::json;

    use super::Joined;

    const SECRET: &[u8] = b"a secret for the live run tests";
    const WAIT: Duration = Duration::from_secs(20);

    fn token(deck: &str, sub: &str, name: &str, role: &str, agent: bool) -> String {
        token::sign(&Claims { deck: deck.into(), sub: sub.into(), name: name.into(), role: role.into(), exp: token::now_secs() + 600, agent }, SECRET)
            .unwrap()
    }

    fn server(name: &str, deck: &str) -> (deckcraft_server::Running, std::path::PathBuf) {
        let data = std::env::temp_dir().join(format!("deckcraft-cli-live-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&data);
        // The deck in storage: the sample presentation.
        let mut s = Session::new();
        deckcraft_engine::sample::open_sample(&mut s).unwrap();
        let dir = data.join("decks").join(deck);
        std::fs::create_dir_all(&dir).unwrap();
        s.execute("file.saveAs", &json!({"path": dir.join("current.deckcraft").to_string_lossy()})).unwrap();
        let cfg = Config {
            listen: "127.0.0.1:0".into(),
            secret: SECRET.to_vec(),
            data: data.clone(),
            storage: Arc::new(DirStorage::new(data.join("decks")).unwrap()),
            media: Arc::new(DirStore::new(data.join("media")).unwrap()),
            media_http: None,
            serve_media: true,
            save_every: Duration::from_secs(300),
            linger: Duration::from_secs(120),
            keep: Duration::from_secs(86_400),
            allow_origin: "*".into(),
            limits: Limits::default(),
        };
        (deckcraft_server::serve(cfg).unwrap(), data)
    }

    fn shapes(s: &mut Session, slide: usize) -> usize {
        s.execute("slide.inspect", &json!({"index": slide})).unwrap()["shapes"].as_array().unwrap().len()
    }

    #[test]
    fn an_agents_commands_reach_someone_in_the_session_as_one_change_and_its_leaving_saves_a_version() {
        let (srv, data) = server("agent", "deck-live");
        let url = format!("ws://{}/live", srv.addr);
        // Someone has the deck open.
        let mut ada = Session::new();
        ada.execute("file.new", &json!({})).unwrap();
        let mut ada_link = Joined::join(&mut ada, &url, &token("deck-live", "u-ada", "Ada", "edit", false), None, WAIT).unwrap();
        let before = shapes(&mut ada, 1);
        // Her agent joins, runs three commands and leaves.
        let mut agent = Session::new();
        agent.execute("file.new", &json!({})).unwrap();
        let mut j = Joined::join(&mut agent, &url, &token("deck-live", "agent:u-ada", "Ada's agent", "edit", true), None, WAIT).unwrap();
        assert_eq!(shapes(&mut agent, 1), before, "the agent works on the session's deck");
        agent.execute("slide.go", &json!({"index": 1})).unwrap();
        agent.execute("shape.insert", &json!({"preset": "rect", "rect": [100, 100, 80, 40]})).unwrap();
        agent.execute("shape.insert", &json!({"preset": "ellipse", "rect": [300, 100, 80, 40]})).unwrap();
        j.finish(&mut agent, false, WAIT).unwrap();
        j.leave(&mut agent);
        // Ada sees both shapes, arrived as one change.
        ada_link.until = std::time::Instant::now() + WAIT;
        ada_link.until_true(&mut ada, "seeing the agent's change", |s| s.collab_status()["applied"].as_u64() == Some(1)).unwrap();
        assert_eq!(shapes(&mut ada, 1), before + 2);
        // The agent's leaving saved a version, with Ada still in.
        let storage = DirStorage::new(data.join("decks")).unwrap();
        let mut versions = vec![];
        for _ in 0..100 {
            versions = storage.versions("deck-live");
            if !versions.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(versions.len(), 1, "a version as the agent left");
        assert_eq!(versions[0].1.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), vec!["Ada's agent"]);
        ada_link.leave(&mut ada);
        srv.stop();
    }

    #[test]
    fn a_change_the_session_refuses_is_an_error() {
        let (srv, _data) = server("refused", "deck-view");
        let url = format!("ws://{}/live", srv.addr);
        let mut s = Session::new();
        s.execute("file.new", &json!({})).unwrap();
        let mut j = Joined::join(&mut s, &url, &token("deck-view", "u-bo", "Bo", "view", false), None, WAIT).unwrap();
        s.execute("slide.go", &json!({"index": 0})).unwrap();
        s.execute("shape.insert", &json!({"preset": "rect", "rect": [10, 10, 50, 50]})).unwrap();
        let e = j.finish(&mut s, false, WAIT).unwrap_err();
        assert!(!e.is_empty());
        j.leave(&mut s);
        let mut t = Session::new();
        t.execute("file.new", &json!({})).unwrap();
        let wrong = Joined::join(&mut t, &url, "not a token", None, Duration::from_secs(5));
        assert!(wrong.is_err());
        srv.stop();
    }

    #[test]
    fn the_media_address_is_the_session_servers_own() {
        assert_eq!(super::http_of("wss://live.example.org/live"), "https://live.example.org");
        assert_eq!(super::http_of("ws://127.0.0.1:8792/live"), "http://127.0.0.1:8792");
    }
}
