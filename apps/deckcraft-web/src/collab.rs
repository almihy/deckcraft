//! Live editing in the browser (feasibility proof): `?collab=ws://host:port` joins the page's
//! presentation to a session server over the browser's WebSocket. Messages are the JSON form of
//! `deckcraft_collab`'s protocol (the binary form comes with the real transport); what arrives
//! wakes egui, and each frame [`Link::pump`] hands it to the engine and sends what the engine has
//! (`deckcraft_engine::collab`). `&undo=snapshot` keeps the engine's own snapshot undo, to show
//! what it does to others' edits. The proof's relay (`proof/relay.mjs`) speaks the proof's
//! earlier messages, not these: the two-tab demo waits for the session server.

use std::cell::RefCell;
use std::rc::Rc;

use deckcraft_engine::Session;
use wasm_bindgen::JsCast as _;
use wasm_bindgen::closure::Closure;
use web_sys::{MessageEvent, WebSocket};

/// The socket, what arrived on it, and its callbacks (alive with the link).
pub struct Link {
    ws: WebSocket,
    inbox: Rc<RefCell<Vec<String>>>,
    /// Messages the engine produced before the socket opened.
    waiting: Vec<String>,
    _message: Closure<dyn FnMut(MessageEvent)>,
    _open: Closure<dyn FnMut()>,
}

impl Link {
    /// Connect to `url` and join the active presentation to the session.
    pub fn connect(url: &str, session: &mut Session, snapshot_undo: bool, ctx: egui::Context) -> Option<Link> {
        let ws = match WebSocket::new(url) {
            Ok(ws) => ws,
            Err(e) => {
                log::error!("collab: can't open {url}: {e:?}");
                return None;
            }
        };
        if let Err(e) = session.collab_begin(deckcraft_engine::collab::Hello::new("", ""), snapshot_undo) {
            log::error!("collab: {e}");
            return None;
        }
        let inbox: Rc<RefCell<Vec<String>>> = Rc::default();
        let (sink, wake) = (inbox.clone(), ctx.clone());
        let message = Closure::<dyn FnMut(MessageEvent)>::new(move |e: MessageEvent| {
            if let Some(text) = e.data().as_string() {
                sink.borrow_mut().push(text);
                wake.request_repaint();
            }
        });
        let open = Closure::<dyn FnMut()>::new(move || {
            log::info!("collab: connected");
            ctx.request_repaint();
        });
        ws.set_onmessage(Some(message.as_ref().unchecked_ref()));
        ws.set_onopen(Some(open.as_ref().unchecked_ref()));
        log::info!("collab: joining {url} (undo: {})", if snapshot_undo { "snapshot" } else { "per user" });
        Some(Link { ws, inbox, waiting: vec![], _message: message, _open: open })
    }

    /// Hand what arrived to the engine and send what it has.
    pub fn pump(&mut self, session: &mut Session) {
        let arrived = std::mem::take(&mut *self.inbox.borrow_mut());
        for text in &arrived {
            session.collab_receive(text);
        }
        self.waiting.extend(session.collab_sync());
        if self.ws.ready_state() != WebSocket::OPEN {
            return;
        }
        for text in self.waiting.drain(..) {
            if let Err(e) = self.ws.send_with_str(&text) {
                log::error!("collab: send failed: {e:?}");
            }
        }
        if !arrived.is_empty() {
            log::info!("collab: {}", session.collab_status());
        }
    }
}
