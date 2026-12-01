//! Connections: one port for the WebSocket sessions and a few plain HTTP requests (health, and
//! media when this server keeps them). Each connection has a reader thread (this one) and, for a
//! session, a writer thread with a bounded queue; writes go whole under one lock, so the two
//! never interleave frames.
//!
//! After FigCraft's `crates/collab-net/src/hub/conn.rs` and `net.rs` (MIT OR Apache-2.0).

use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Sender, sync_channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use deckcraft_collab::message::{self, ClientMsg};
use deckcraft_collab_net::store::MAX_MEDIA;
use tungstenite::protocol::frame::coding::CloseCode;
use tungstenite::protocol::{CloseFrame, Role, WebSocketConfig};
use tungstenite::{Message, WebSocket};

use crate::config::Config;
use crate::hub::{HubIn, Out};
use crate::token;

/// Longest request head read.
const MAX_HEAD: usize = 16 << 10;

/// One side of a connection: reads from its own handle, writes whole buffers under the shared
/// lock.
struct Duplex {
    read: TcpStream,
    write: Arc<Mutex<TcpStream>>,
}

impl Read for Duplex {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.read.read(buf)
    }
}

impl Write for Duplex {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.write.lock().unwrap_or_else(PoisonError::into_inner).write_all(buf)?;
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        self.write.lock().unwrap_or_else(PoisonError::into_inner).flush()
    }
}

/// A token bucket: `rate` a second, `burst` at once.
struct Bucket {
    rate: f64,
    burst: f64,
    tokens: f64,
    at: Instant,
}

impl Bucket {
    fn take(&mut self, now: Instant) -> bool {
        self.tokens = (self.tokens + now.saturating_duration_since(self.at).as_secs_f64() * self.rate).min(self.burst);
        self.at = now;
        if self.tokens < 1.0 {
            return false;
        }
        self.tokens -= 1.0;
        true
    }
}

/// A request's head.
struct Head {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    len: usize,
}

impl Head {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

/// Peek at the request head (nothing is consumed: a WebSocket handshake goes on untouched).
fn peek_head(stream: &TcpStream, until: Instant) -> Option<Head> {
    let mut buf = vec![0u8; MAX_HEAD];
    loop {
        let n = stream.peek(&mut buf).ok()?;
        if n == 0 {
            return None;
        }
        let mut hs = [httparse::EMPTY_HEADER; 64];
        let mut req = httparse::Request::new(&mut hs);
        match req.parse(buf.get(..n)?) {
            Ok(httparse::Status::Complete(len)) => {
                return Some(Head {
                    method: req.method?.to_string(),
                    path: req.path?.to_string(),
                    headers: req.headers.iter().map(|h| (h.name.to_string(), String::from_utf8_lossy(h.value).into_owned())).collect(),
                    len,
                });
            }
            Ok(httparse::Status::Partial) if n < buf.len() && Instant::now() < until => std::thread::sleep(Duration::from_millis(5)),
            _ => return None,
        }
    }
}

fn respond(stream: &mut TcpStream, cfg: &Config, status: &str, kind: &str, body: &[u8]) {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nAccess-Control-Allow-Origin: {}\r\nAccess-Control-Allow-Methods: GET, PUT, OPTIONS\r\nAccess-Control-Allow-Headers: Authorization, Content-Type\r\nAccess-Control-Max-Age: 600\r\nConnection: close\r\n\r\n",
        body.len(),
        cfg.allow_origin
    );
    let _ = stream.write_all(head.as_bytes()).and_then(|()| stream.write_all(body));
    let _ = stream.flush();
    let _ = stream.shutdown(Shutdown::Write);
}

fn text(stream: &mut TcpStream, cfg: &Config, status: &str, msg: &str) {
    respond(stream, cfg, status, "text/plain; charset=utf-8", format!("{msg}\n").as_bytes());
}

/// Serve one connection.
pub fn serve(mut stream: TcpStream, conn: u64, cfg: &Config, hub: &Sender<HubIn>, open: &Arc<AtomicUsize>) {
    let _ = stream.set_nodelay(true);
    let limits = cfg.limits;
    if stream.set_read_timeout(Some(limits.hello_timeout)).is_err() || stream.set_write_timeout(Some(Duration::from_secs(30))).is_err() {
        return;
    }
    if open.load(Ordering::Relaxed) > limits.max_connections {
        text(&mut stream, cfg, "503 Service Unavailable", "busy: try again in a moment");
        return;
    }
    let Some(head) = peek_head(&stream, Instant::now() + limits.hello_timeout) else { return };
    let upgrade = head.header("upgrade").is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
    if upgrade {
        session(stream, conn, cfg, hub);
        return;
    }
    // A plain request: its head is read now.
    let mut skip = vec![0u8; head.len];
    if stream.read_exact(&mut skip).is_err() {
        return;
    }
    let path = head.path.split('?').next().unwrap_or("").to_string();
    match (head.method.as_str(), path.as_str()) {
        ("OPTIONS", _) => respond(&mut stream, cfg, "204 No Content", "text/plain", b""),
        ("GET", "/health" | "/healthz") => {
            let (tx, rx) = std::sync::mpsc::channel();
            let health = hub.send(HubIn::Health(tx)).ok().and_then(|()| rx.recv_timeout(Duration::from_secs(5)).ok());
            match health.and_then(|h| serde_json::to_vec(&h).ok()) {
                Some(b) => respond(&mut stream, cfg, "200 OK", "application/json", &b),
                None => text(&mut stream, cfg, "503 Service Unavailable", "the hub isn't answering"),
            }
        }
        ("GET", p) if p.starts_with("/decks/") => deck_state(&mut stream, cfg, hub, &head, p.trim_start_matches("/decks/")),
        (m @ ("GET" | "PUT"), p) if p.starts_with("/media/") && cfg.serve_media => {
            media(&mut stream, cfg, hub, &head, m == "PUT", p.trim_start_matches("/media/"))
        }
        _ => text(&mut stream, cfg, "404 Not Found", "not here"),
    }
}

/// `GET /decks/{deck}`, signed in with a session token for that deck: whether this server holds
/// it and how many are in it (`{deck, held, people}`). The app asks before it changes the deck's
/// file itself: a deck held here is changed through the session.
fn deck_state(stream: &mut TcpStream, cfg: &Config, hub: &Sender<HubIn>, head: &Head, deck: &str) {
    let bearer = head.header("authorization").and_then(|v| v.strip_prefix("Bearer ")).unwrap_or("");
    let claims = match token::verify(bearer, &cfg.secret, token::now_secs()) {
        Ok(c) => c,
        Err(e) => return text(stream, cfg, "401 Unauthorized", &e),
    };
    if claims.deck != deck {
        return text(stream, cfg, "403 Forbidden", "the token is for another presentation");
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let state = hub.send(HubIn::Deck(deck.to_string(), tx)).ok().and_then(|()| rx.recv_timeout(Duration::from_secs(5)).ok());
    match state.and_then(|s| serde_json::to_vec(&s).ok()) {
        Some(b) => respond(stream, cfg, "200 OK", "application/json", &b),
        None => text(stream, cfg, "503 Service Unavailable", "the hub isn't answering"),
    }
}

/// Ask the hub about media `h` for the token's deck (see [`HubIn::Media`]).
fn ask_hub(hub: &Sender<HubIn>, deck: &str, h: &str, put: bool) -> Result<(), String> {
    let (tx, rx) = std::sync::mpsc::channel();
    hub.send(HubIn::Media { deck: deck.to_string(), hash: h.to_string(), put, reply: tx }).map_err(|_| "the server is stopping".to_string())?;
    rx.recv_timeout(Duration::from_secs(10)).map_err(|_| "the hub isn't answering".to_string())?
}

/// `GET` / `PUT /media/{sha256}`, signed in with a session token for a deck: getting only what
/// that deck uses or was given, putting only with a token that may edit (the deck may use it
/// from then on).
fn media(stream: &mut TcpStream, cfg: &Config, hub: &Sender<HubIn>, head: &Head, put: bool, h: &str) {
    let bearer = head.header("authorization").and_then(|v| v.strip_prefix("Bearer ")).unwrap_or("");
    let claims = match token::verify(bearer, &cfg.secret, token::now_secs()) {
        Ok(c) => c,
        Err(e) => return text(stream, cfg, "401 Unauthorized", &e),
    };
    if let Err(e) = deckcraft_collab_net::store::check(h, None) {
        return text(stream, cfg, "404 Not Found", &e);
    }
    if !put {
        if let Err(e) = ask_hub(hub, &claims.deck, h, false) {
            return text(stream, cfg, "404 Not Found", &e);
        }
        return match cfg.media.get(h) {
            Ok(Some(b)) => respond(stream, cfg, "200 OK", "application/octet-stream", &b),
            Ok(None) => text(stream, cfg, "404 Not Found", "no such media"),
            Err(e) => text(stream, cfg, "500 Internal Server Error", &e),
        };
    }
    if claims.access() != Some(deckcraft_collab::Access::Edit) {
        return text(stream, cfg, "403 Forbidden", "you can't add pictures to this presentation");
    }
    let len: usize = head.header("content-length").and_then(|v| v.trim().parse().ok()).unwrap_or(usize::MAX);
    if len > MAX_MEDIA {
        return text(stream, cfg, "413 Payload Too Large", "too large");
    }
    let _ = stream.set_read_timeout(Some(Duration::from_secs(120)));
    let mut body = vec![0u8; len];
    if stream.read_exact(&mut body).is_err() {
        return;
    }
    if let Err(e) = cfg.media.put(h, &body) {
        return text(stream, cfg, "400 Bad Request", &e);
    }
    // The deck may use it before the uploader hears it is kept (its batch comes after).
    match ask_hub(hub, &claims.deck, h, true) {
        Ok(()) => text(stream, cfg, "200 OK", "kept"),
        Err(e) => text(stream, cfg, "503 Service Unavailable", &e),
    }
}

/// A WebSocket session: hello (with a token) first, then messages until it ends.
fn session(stream: TcpStream, conn: u64, cfg: &Config, hub: &Sender<HubIn>) {
    let limits = cfg.limits;
    let Ok(write) = stream.try_clone() else { return };
    let Ok(sock) = stream.try_clone() else { return };
    let write = Arc::new(Mutex::new(write));
    let wscfg = WebSocketConfig::default().max_message_size(Some(limits.max_message)).max_frame_size(Some(limits.max_message));
    let rd = Duplex { read: stream, write: write.clone() };
    let mut ws = match tungstenite::accept_with_config(rd, Some(wscfg)) {
        Ok(ws) => ws,
        Err(e) => {
            log::debug!("event=handshake_failed conn={conn} error={e}");
            return;
        }
    };
    let (tx, rx) = sync_channel::<Out>(limits.queue.max(4));
    let writer = {
        let w = Duplex {
            read: match sock.try_clone() {
                Ok(s) => s,
                Err(_) => return,
            },
            write,
        };
        let sock = match sock.try_clone() {
            Ok(s) => s,
            Err(_) => return,
        };
        std::thread::Builder::new().name("live-write".into()).spawn(move || {
            let mut ws = WebSocket::from_raw_socket(w, Role::Server, Some(wscfg));
            while let Ok(o) = rx.recv() {
                match o {
                    Out::Msg(b) => {
                        if ws.send(Message::Binary(b.into())).is_err() {
                            break;
                        }
                    }
                    Out::Close(reason) => {
                        let _ = ws.close(Some(CloseFrame { code: CloseCode::Normal, reason: reason.chars().take(100).collect::<String>().into() }));
                        let _ = ws.flush();
                        break;
                    }
                }
            }
            let _ = sock.shutdown(Shutdown::Both);
        })
    };
    if writer.is_err() {
        return;
    }
    let refuse = |reason: &str| {
        if let Ok(b) = message::encode(&deckcraft_collab::ServerMsg::Refused { reason: reason.to_string() }) {
            let _ = tx.try_send(Out::Msg(b));
        }
        let _ = tx.try_send(Out::Close(reason.to_string()));
    };
    // The hello, by the deadline.
    let _ = ws.get_mut().read.set_read_timeout(Some(limits.hello_timeout));
    let hello = match read_msg(&mut ws, limits.max_message) {
        Some(Ok(ClientMsg::Hello(h))) => h,
        Some(Ok(_)) => return refuse("say hello first"),
        Some(Err(e)) => return refuse(&e),
        None => return,
    };
    let claims = match token::verify(&hello.token, &cfg.secret, token::now_secs()) {
        Ok(c) => c,
        Err(e) => {
            log::info!("event=refused conn={conn} reason={e:?}");
            return refuse(&e);
        }
    };
    if hub.send(HubIn::Join { conn, hello, claims, out: tx.clone() }).is_err() {
        return;
    }
    let _ = ws.get_mut().read.set_read_timeout(Some(limits.idle_timeout));
    let mut bucket = Bucket { rate: limits.rate, burst: limits.burst, tokens: limits.burst, at: Instant::now() };
    let mut presence = Bucket { rate: limits.presence_rate, burst: limits.presence_burst, tokens: limits.presence_burst, at: Instant::now() };
    loop {
        match read_msg(&mut ws, limits.max_message) {
            // Presence over its own limit is dropped (the next one says where they are).
            Some(Ok(ClientMsg::Presence(_))) if !presence.take(Instant::now()) => {}
            Some(Ok(msg @ ClientMsg::Presence(_))) => {
                if hub.send(HubIn::Msg { conn, msg }).is_err() {
                    break;
                }
            }
            Some(Ok(msg)) => {
                if !bucket.take(Instant::now()) {
                    log::info!("event=dropped conn={conn} reason=rate");
                    refuse("too many messages too fast");
                    break;
                }
                if hub.send(HubIn::Msg { conn, msg }).is_err() {
                    break;
                }
            }
            Some(Err(e)) => {
                refuse(&e);
                break;
            }
            None => break,
        }
    }
    let _ = hub.send(HubIn::Left { conn });
}

/// The next client message (`None`: the connection ended; `Err`: what it sent can't be read).
fn read_msg(ws: &mut WebSocket<Duplex>, max: usize) -> Option<Result<ClientMsg, String>> {
    loop {
        match ws.read() {
            Ok(Message::Binary(b)) => return Some(message::decode::<ClientMsg>(&b, max).map_err(|e| e.to_string())),
            Ok(Message::Text(t)) => return Some(message::decode_json::<ClientMsg>(t.as_str(), max).map_err(|e| e.to_string())),
            Ok(Message::Close(_)) => return None,
            Ok(_) => {}
            Err(tungstenite::Error::Io(e)) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => return None,
            Err(_) => return None,
        }
    }
}
