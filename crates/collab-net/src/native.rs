//! The native client: a [`Driver`] over a tungstenite WebSocket on a thread of its own, media jobs
//! run on threads against a [`MediaStore`]. The caller owns the session and pumps the link
//! ([`NativeLink::pump`]); [`NativeLink::wait`] blocks until something arrives or the driver has
//! something to do. `ws://` and `wss://` (TLS through rustls, checked against the webpki roots).

use std::io::ErrorKind;
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError, channel};
use std::time::Duration;

use tungstenite::protocol::WebSocketConfig;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};
use web_time::Instant;

use crate::driver::{Config, Driver, Job, Peer, Socket, Status};
use crate::store::MediaStore;

/// What the threads report, tagged with the connection they belong to.
enum Event {
    Open(u64),
    Message(u64, Vec<u8>),
    Closed(u64, String),
    Uploaded(String, Result<(), String>),
    Fetched(String, Result<Option<Vec<u8>>, String>),
}

/// A WebSocket on a thread: messages to send go in over a channel, what happens comes out on the
/// link's event channel.
pub struct NativeSocket {
    events: Sender<Event>,
    out: Option<Sender<Vec<u8>>>,
    conn: u64,
    max_message: usize,
}

/// `host:port` and the request path of a `ws://` or `wss://` URL.
fn parse(url: &str) -> Result<(String, String), String> {
    let (rest, port) = match url.strip_prefix("wss://") {
        Some(r) => (r, 443),
        None => (url.strip_prefix("ws://").ok_or_else(|| format!("{url}: only ws:// and wss:// URLs are supported"))?, 80),
    };
    let (host, path) = match rest.find('/') {
        Some(i) => (rest.get(..i).unwrap_or(""), rest.get(i..).unwrap_or("/")),
        None => (rest, "/"),
    };
    if host.is_empty() {
        return Err(format!("{url}: no host"));
    }
    let host = if host.contains(':') && !host.ends_with(']') { host.to_string() } else { format!("{host}:{port}") };
    Ok((host, path.to_string()))
}

impl Socket for NativeSocket {
    fn open(&mut self, url: &str) -> Result<(), String> {
        self.close();
        let (host, _) = parse(url)?;
        self.conn += 1;
        let (tx, rx) = channel::<Vec<u8>>();
        self.out = Some(tx);
        let (events, conn, url, max) = (self.events.clone(), self.conn, url.to_string(), self.max_message);
        std::thread::Builder::new()
            .name("live-socket".into())
            .spawn(move || {
                let why = run(&host, &url, conn, max, &rx, &events);
                let _ = events.send(Event::Closed(conn, why));
            })
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    fn send(&mut self, bytes: &[u8]) -> bool {
        self.out.as_ref().is_some_and(|o| o.send(bytes.to_vec()).is_ok())
    }

    fn close(&mut self) {
        // The thread sees its channel close and ends the connection; its events are stale now.
        self.out = None;
        self.conn += 1;
    }
}

/// One connection, until it ends: why.
fn run(host: &str, url: &str, conn: u64, max: usize, out: &Receiver<Vec<u8>>, events: &Sender<Event>) -> String {
    let stream = match TcpStream::connect(host) {
        Ok(s) => s,
        Err(e) => return format!("can't reach {host}: {e}"),
    };
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let cfg = WebSocketConfig::default().max_message_size(Some(max)).max_frame_size(Some(max));
    // TLS first for a `wss://` URL.
    let mut ws: WebSocket<MaybeTlsStream<TcpStream>> = match tungstenite::client_tls_with_config(url, stream, Some(cfg), None) {
        Ok((ws, _)) => ws,
        Err(e) => return format!("handshake failed: {e}"),
    };
    // Short reads, so what there is to send goes out promptly (TLS keeps a record read in part).
    // On the socket the connection reads from: a copy's timeout isn't the original's on Windows.
    let tcp = match ws.get_mut() {
        MaybeTlsStream::Plain(s) => Some(&*s),
        MaybeTlsStream::Rustls(s) => Some(&s.sock),
        _ => None,
    };
    if let Some(tcp) = tcp {
        let _ = tcp.set_read_timeout(Some(Duration::from_millis(20)));
    }
    if events.send(Event::Open(conn)).is_err() {
        return String::new();
    }
    loop {
        loop {
            match out.try_recv() {
                Ok(b) => {
                    if let Err(e) = ws.write(Message::Binary(b.into())) {
                        return format!("can't send: {e}");
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    let _ = ws.close(None);
                    let _ = ws.flush();
                    return String::new();
                }
            }
        }
        match ws.flush() {
            Ok(()) => {}
            Err(tungstenite::Error::Io(e)) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(e) => return format!("can't send: {e}"),
        }
        match ws.read() {
            Ok(Message::Binary(b)) => {
                if events.send(Event::Message(conn, b.to_vec())).is_err() {
                    return String::new();
                }
            }
            Ok(Message::Close(_)) => return "the server closed the connection".into(),
            Ok(_) => {}
            Err(tungstenite::Error::Io(e)) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed) => return "the connection closed".into(),
            Err(e) => return e.to_string(),
        }
    }
}

/// A live session's connection from a native program.
pub struct NativeLink {
    driver: Driver<NativeSocket>,
    events: Receiver<Event>,
    tx: Sender<Event>,
    store: Arc<dyn MediaStore>,
}

impl NativeLink {
    /// Connect to the session at `url`, with pictures going through `store`.
    pub fn connect(url: &str, store: Arc<dyn MediaStore>, cfg: Config) -> NativeLink {
        let (tx, events) = channel();
        let sock = NativeSocket { events: tx.clone(), out: None, conn: 0, max_message: cfg.max_message };
        let now = Instant::now();
        let mut driver = Driver::new(sock, url, cfg, now);
        driver.start(now);
        NativeLink { driver, events, tx, store }
    }

    /// Handle what arrived and move things along.
    pub fn pump(&mut self, peer: &mut dyn Peer) {
        loop {
            let now = Instant::now();
            match self.events.try_recv() {
                Ok(e) => self.handle(peer, e, now),
                Err(_) => break,
            }
        }
        self.driver.tick(peer, Instant::now());
        for job in self.driver.take_jobs() {
            let (store, tx) = (self.store.clone(), self.tx.clone());
            let _ = std::thread::Builder::new().name("live-media".into()).spawn(move || {
                let _ = tx.send(match job {
                    Job::Put(h, b) => {
                        let r = store.put(&h, &b);
                        Event::Uploaded(h, r)
                    }
                    Job::Get(h) => {
                        let r = store.get(&h);
                        Event::Fetched(h, r)
                    }
                });
            });
        }
    }

    fn handle(&mut self, peer: &mut dyn Peer, e: Event, now: Instant) {
        let current = self.driver.sock.conn;
        match e {
            Event::Open(c) if c == current => self.driver.on_open(peer, now),
            Event::Message(c, b) if c == current => self.driver.on_message(peer, &b, now),
            Event::Closed(c, why) if c == current => self.driver.on_close(peer, &why, now),
            Event::Uploaded(h, r) => self.driver.uploaded(&h, r, now),
            Event::Fetched(h, r) => self.driver.fetched(peer, &h, r, now),
            _ => {}
        }
    }

    /// Block until something arrives, the driver has something to do, or `max` passes; then
    /// [`pump`](Self::pump).
    pub fn wait(&mut self, peer: &mut dyn Peer, max: Duration) {
        let now = Instant::now();
        let until = self.driver.deadline().map_or(max, |d| d.saturating_duration_since(now).min(max));
        match self.events.recv_timeout(until.max(Duration::from_millis(1))) {
            Ok(e) => self.handle(peer, e, Instant::now()),
            Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => {}
        }
        self.pump(peer);
    }

    pub fn status(&self) -> Status {
        self.driver.status()
    }

    /// See [`Driver::retry`].
    pub fn retry(&mut self) {
        self.driver.retry(Instant::now());
    }

    /// See [`Driver::hold`].
    pub fn hold(&mut self, peer: &mut dyn Peer, offline: bool) {
        self.driver.hold(peer, offline, Instant::now());
    }

    /// Leave the session.
    pub fn close(&mut self) {
        self.driver.stop();
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn urls_name_a_host_and_a_path() {
        assert_eq!(super::parse("ws://127.0.0.1:8792/live").unwrap(), ("127.0.0.1:8792".into(), "/live".into()));
        assert_eq!(super::parse("ws://example.org").unwrap(), ("example.org:80".into(), "/".into()));
        assert_eq!(super::parse("wss://example.org/live").unwrap(), ("example.org:443".into(), "/live".into()));
        assert!(super::parse("http://x").is_err());
    }
}
