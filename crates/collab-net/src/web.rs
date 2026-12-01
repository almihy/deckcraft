//! The browser client: a [`Driver`] over the page's WebSocket, media fetched and uploaded with
//! `fetch` (`GET` / `PUT` `{media}/media/{sha256}`, bearer token). The app pumps the link every
//! frame ([`WebLink::pump`]); the socket's callbacks and finished fetches call the waker it was
//! given (the app repaints), and [`WebLink::deadline`] says when to look again.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::Arc;

use js_sys::{ArrayBuffer, Uint8Array};
use wasm_bindgen::closure::Closure;
use wasm_bindgen::{JsCast as _, JsValue};
use wasm_bindgen_futures::JsFuture;
use web_sys::{BinaryType, CloseEvent, Headers, MessageEvent, Request, RequestInit, Response, WebSocket};
use web_time::Instant;

use crate::driver::{Config, Driver, Job, Peer, Socket, Status};
use crate::store::MAX_MEDIA;

enum Event {
    Open(u64),
    Message(u64, Vec<u8>),
    Closed(u64, String),
    Uploaded(String, Result<(), String>),
    Fetched(String, Result<Option<Vec<u8>>, String>),
}

type Events = Rc<RefCell<VecDeque<Event>>>;
type Wake = Rc<dyn Fn()>;

/// The page's WebSocket and its callbacks (alive with the connection).
pub struct WebSocketSocket {
    ws: Option<WebSocket>,
    conn: u64,
    events: Events,
    wake: Wake,
    _callbacks: Vec<Closure<dyn FnMut(JsValue)>>,
}

impl Socket for WebSocketSocket {
    fn open(&mut self, url: &str) -> Result<(), String> {
        self.close();
        self.conn += 1;
        let ws = WebSocket::new(url).map_err(|e| format!("can't open {url}: {e:?}"))?;
        ws.set_binary_type(BinaryType::Arraybuffer);
        let conn = self.conn;
        let mk = |f: Box<dyn Fn(JsValue) -> Option<Event>>, events: Events, wake: Wake| {
            Closure::<dyn FnMut(JsValue)>::new(move |v: JsValue| {
                if let Some(e) = f(v) {
                    events.borrow_mut().push_back(e);
                    wake();
                }
            })
        };
        let open = mk(Box::new(move |_| Some(Event::Open(conn))), self.events.clone(), self.wake.clone());
        let message = mk(
            Box::new(move |v| {
                let data = v.dyn_into::<MessageEvent>().ok()?.data();
                let buf = data.dyn_into::<ArrayBuffer>().ok()?;
                Some(Event::Message(conn, Uint8Array::new(&buf).to_vec()))
            }),
            self.events.clone(),
            self.wake.clone(),
        );
        let close = mk(
            Box::new(move |v| {
                let why = v.dyn_into::<CloseEvent>().map(|c| c.reason()).unwrap_or_default();
                Some(Event::Closed(conn, if why.is_empty() { "the connection closed".into() } else { why }))
            }),
            self.events.clone(),
            self.wake.clone(),
        );
        ws.set_onopen(Some(open.as_ref().unchecked_ref()));
        ws.set_onmessage(Some(message.as_ref().unchecked_ref()));
        ws.set_onclose(Some(close.as_ref().unchecked_ref()));
        self._callbacks = vec![open, message, close];
        self.ws = Some(ws);
        Ok(())
    }

    fn send(&mut self, bytes: &[u8]) -> bool {
        self.ws.as_ref().is_some_and(|ws| ws.ready_state() == WebSocket::OPEN && ws.send_with_u8_array(bytes).is_ok())
    }

    fn close(&mut self) {
        if let Some(ws) = self.ws.take() {
            ws.set_onopen(None);
            ws.set_onmessage(None);
            ws.set_onclose(None);
            let _ = ws.close();
        }
        self.conn += 1;
        self._callbacks.clear();
    }
}

/// A live session's connection from the browser.
pub struct WebLink {
    driver: Driver<WebSocketSocket>,
    events: Events,
    wake: Wake,
    media: String,
    token: Rc<RefCell<String>>,
}

impl WebLink {
    /// Connect to the session at `url`, with media at `{media}/media/{sha256}` signed in with
    /// `token`; `wake` is called when something arrives.
    pub fn connect(url: &str, media: &str, token: &str, wake: Rc<dyn Fn()>, cfg: Config) -> WebLink {
        let events: Events = Rc::default();
        let sock = WebSocketSocket { ws: None, conn: 0, events: events.clone(), wake: wake.clone(), _callbacks: vec![] };
        let now = Instant::now();
        let mut driver = Driver::new(sock, url, cfg, now);
        driver.start(now);
        WebLink { driver, events, wake, media: media.trim_end_matches('/').to_string(), token: Rc::new(RefCell::new(token.to_string())) }
    }

    /// Sign media requests in with `token` from now on.
    pub fn set_token(&mut self, token: &str) {
        *self.token.borrow_mut() = token.to_string();
    }

    /// Handle what arrived and move things along.
    pub fn pump(&mut self, peer: &mut dyn Peer) {
        loop {
            let Some(e) = self.events.borrow_mut().pop_front() else { break };
            let now = Instant::now();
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
        self.driver.tick(peer, Instant::now());
        for job in self.driver.take_jobs() {
            let (events, wake, base, token) = (self.events.clone(), self.wake.clone(), self.media.clone(), self.token.borrow().clone());
            wasm_bindgen_futures::spawn_local(async move {
                let e = match job {
                    Job::Put(h, b) => {
                        let r = put(&base, &token, &h, &b).await;
                        Event::Uploaded(h, r)
                    }
                    Job::Get(h) => {
                        let r = get(&base, &token, &h).await;
                        Event::Fetched(h, r)
                    }
                };
                events.borrow_mut().push_back(e);
                wake();
            });
        }
    }

    /// When to pump again even if nothing arrives.
    pub fn deadline(&self) -> Option<Instant> {
        self.driver.deadline()
    }

    pub fn status_change(&mut self) -> Option<Status> {
        self.driver.status_change()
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

fn js(e: JsValue) -> String {
    e.as_string().unwrap_or_else(|| format!("{e:?}"))
}

async fn request(method: &str, url: &str, token: &str, body: Option<&[u8]>) -> Result<Response, String> {
    let init = RequestInit::new();
    init.set_method(method);
    let headers = Headers::new().map_err(js)?;
    headers.set("Authorization", &format!("Bearer {token}")).map_err(js)?;
    if let Some(b) = body {
        headers.set("Content-Type", "application/octet-stream").map_err(js)?;
        init.set_body(&Uint8Array::from(b).into());
    }
    init.set_headers(&headers.into());
    let req = Request::new_with_str_and_init(url, &init).map_err(js)?;
    let window = web_sys::window().ok_or("no window")?;
    let resp = JsFuture::from(window.fetch_with_request(&req)).await.map_err(js)?;
    resp.dyn_into::<Response>().map_err(js)
}

async fn put(base: &str, token: &str, h: &str, bytes: &Arc<Vec<u8>>) -> Result<(), String> {
    let r = request("PUT", &format!("{base}/media/{h}"), token, Some(bytes)).await.map_err(|e| format!("can't upload media {h}: {e}"))?;
    if r.ok() { Ok(()) } else { Err(format!("uploading media {h}: the store answered {}", r.status())) }
}

async fn get(base: &str, token: &str, h: &str) -> Result<Option<Vec<u8>>, String> {
    let r = request("GET", &format!("{base}/media/{h}"), token, None).await.map_err(|e| format!("can't fetch media {h}: {e}"))?;
    match r.status() {
        200 => {
            let buf = JsFuture::from(r.array_buffer().map_err(js)?).await.map_err(js)?;
            let b = Uint8Array::new(&buf).to_vec();
            if b.len() > MAX_MEDIA {
                return Err(format!("media {h} is too large"));
            }
            crate::store::check(h, Some(&b))?;
            Ok(Some(b))
        }
        404 => Ok(None),
        s => Err(format!("fetching media {h}: the store answered {s}")),
    }
}
