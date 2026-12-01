//! Live editing in the browser: the active presentation joined to a session server
//! (`apps/deckcraft-server`) through `deckcraft_collab_net`'s web link, the engine's live session
//! adapted as its peer. Each frame [`Collab::pump`] hands the link what arrived and sends what the
//! engine has; the socket and finished media requests wake egui, and the link's deadline wakes it
//! for pings and reconnects.
//!
//! The embedding page (a same-origin parent, `?host=parent`) drives it with messages:
//!
//! - `deckcraft:join` `{ url, token, media? }`: join the session at `url` (a `ws://` or `wss://`
//!   URL) signed in with `token` (the session server's token); pictures go to and come from
//!   `{media}/media/{sha256}` (default: the session server's own address). Joining again with the
//!   same `url` only gives a fresh token (they are short-lived): the session goes on.
//! - `deckcraft:leave`: leave the session (the presentation stays as it is).
//! - `deckcraft:offline` `{ offline }`: work offline (`true`) or connect again (`false`); edits
//!   made meanwhile go out when it is back.
//! - To the page, `deckcraft:session` `{ state, reason?, people }` whenever it changes: `state` is
//!   `connecting`, `live`, `offline` or `refused`; `people` `[{ id, name, role }]` while live.
//!
//! Without a host page, `?collab=ws://…&token=…` joins directly. `&undo=snapshot` keeps the
//! engine's own snapshot undo (to show what it does to others' edits).

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use deckcraft_collab_net::{Config, Peer, Status, WebLink};
use deckcraft_engine::Session;
use deckcraft_engine::collab::{ClientMsg, Hello, ServerMsg};
use wasm_bindgen::closure::Closure;
use wasm_bindgen::{JsCast as _, JsValue};
use web_time::Instant;

/// The engine's live session as the link's peer.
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
}

/// What the page asked for.
enum Request {
    Join { url: String, token: String, media: Option<String> },
    Leave,
    Offline(bool),
}

/// The page's messages and the session's link.
pub struct Collab {
    link: Option<(String, WebLink)>,
    requests: Rc<RefCell<Vec<Request>>>,
    /// The parent page and its origin (`None`: not hosted).
    parent: Option<(web_sys::Window, String)>,
    snapshot_undo: bool,
    ctx: egui::Context,
    _listener: Option<Closure<dyn Fn(web_sys::MessageEvent)>>,
}

fn get(v: &JsValue, key: &str) -> JsValue {
    js_sys::Reflect::get(v, &JsValue::from_str(key)).unwrap_or(JsValue::UNDEFINED)
}

/// The HTTP origin of a WebSocket URL (where the session server answers media requests).
fn http_of(url: &str) -> String {
    let (scheme, rest) =
        if let Some(r) = url.strip_prefix("wss://") { ("https://", r) } else { ("http://", url.strip_prefix("ws://").unwrap_or(url)) };
    format!("{scheme}{}", rest.split('/').next().unwrap_or(rest))
}

impl Collab {
    /// Listen to the same-origin parent page (`hosted`), and join at once when the address has
    /// `?collab=`.
    pub fn new(ctx: egui::Context, hosted: bool, snapshot_undo: bool, direct: Option<(String, String)>) -> Collab {
        let requests: Rc<RefCell<Vec<Request>>> = Rc::default();
        let mut parent = None;
        let mut listener = None;
        if hosted
            && let Some(window) = web_sys::window()
            && let Ok(Some(p)) = window.parent()
            && let Ok(origin) = window.location().origin()
        {
            let (reqs, wake, from, at) = (requests.clone(), ctx.clone(), p.clone(), origin.clone());
            let on_message = Closure::<dyn Fn(web_sys::MessageEvent)>::new(move |e: web_sys::MessageEvent| {
                if e.origin() != at || !e.source().is_some_and(|s| js_sys::Object::is(&s, &from)) {
                    return;
                }
                let data = e.data();
                let kind = get(&data, "type").as_string().unwrap_or_default();
                let req = match kind.as_str() {
                    "deckcraft:join" => {
                        let (Some(url), Some(token)) = (get(&data, "url").as_string(), get(&data, "token").as_string()) else {
                            log::warn!("deckcraft:join needs url and token");
                            return;
                        };
                        Request::Join { url, token, media: get(&data, "media").as_string() }
                    }
                    "deckcraft:leave" => Request::Leave,
                    "deckcraft:offline" => Request::Offline(get(&data, "offline").as_bool().unwrap_or(true)),
                    _ => return,
                };
                reqs.borrow_mut().push(req);
                wake.request_repaint();
            });
            if window.add_event_listener_with_callback("message", on_message.as_ref().unchecked_ref()).is_ok() {
                listener = Some(on_message);
                parent = Some((p, origin));
            }
        }
        if let Some((url, token)) = direct {
            requests.borrow_mut().push(Request::Join { url, token, media: None });
        }
        Collab { link: None, requests, parent, snapshot_undo, ctx, _listener: listener }
    }

    fn post(&self, status: &Status) {
        let Some((parent, origin)) = &self.parent else { return };
        let Ok(v) = serde_wasm_value(status) else { return };
        let _ = js_sys::Reflect::set(&v, &JsValue::from_str("type"), &JsValue::from_str("deckcraft:session"));
        let _ = parent.post_message(&v, origin);
    }

    /// Do what the page asked, hand the link what arrived and send what the engine has.
    pub fn pump(&mut self, session: &mut Session) {
        let requests = std::mem::take(&mut *self.requests.borrow_mut());
        for r in requests {
            match r {
                Request::Join { url, token, media } => {
                    if let Some((at, link)) = &mut self.link
                        && *at == url
                    {
                        session.collab_set_token(&token);
                        link.set_token(&token);
                        // Refused (an expired token, a server asking to come back later): try
                        // again with the fresh one.
                        if link.status().state == deckcraft_collab_net::State::Refused {
                            link.retry();
                        }
                        continue;
                    }
                    self.leave(session);
                    if let Err(e) = session.collab_begin(Hello::new(&token, ""), self.snapshot_undo) {
                        log::error!("collab: {e}");
                        continue;
                    }
                    let wake = self.ctx.clone();
                    let media = media.unwrap_or_else(|| http_of(&url));
                    log::info!("collab: joining {url}");
                    let link = WebLink::connect(&url, &media, &token, Rc::new(move || wake.request_repaint()), Config::default());
                    self.link = Some((url, link));
                }
                Request::Leave => self.leave(session),
                Request::Offline(off) => {
                    if let Some((_, link)) = &mut self.link {
                        link.hold(&mut SessionPeer(session), off);
                    }
                }
            }
        }
        let Some((_, link)) = &mut self.link else { return };
        link.pump(&mut SessionPeer(session));
        if let Some(s) = link.status_change() {
            log::info!("collab: {:?} {}", s.state, session.collab_status());
            self.post(&s);
        }
        if let Some(due) = self.link.as_ref().and_then(|(_, l)| l.deadline()) {
            self.ctx.request_repaint_after(due.saturating_duration_since(Instant::now()));
        }
    }

    fn leave(&mut self, session: &mut Session) {
        if let Some((_, mut link)) = self.link.take() {
            link.close();
            session.collab_end();
            let status = Status { state: deckcraft_collab_net::State::Offline, reason: Some("left".into()), people: vec![] };
            self.post(&status);
        }
    }
}

/// `v` as a plain JavaScript object (through JSON).
fn serde_wasm_value<T: serde::Serialize>(v: &T) -> Result<JsValue, ()> {
    let text = serde_json::to_string(v).map_err(|_| ())?;
    js_sys::JSON::parse(&text).map_err(|_| ())
}
