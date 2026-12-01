//! The host bridge, for pages that embed DeckCraft and keep its files (a Nextcloud app, a personal
//! file server). The messages and the two transports are `craft::web_host`'s
//! (storytold/craft-libs), the same contract as the other Craft apps' bridges, with the
//! `deckcraft:` prefix. This module is DeckCraft's part of it.
//!
//! - `?host=parent` (an `<iframe>`) talks to the same-origin parent over `postMessage`;
//!   `data-host="page"` on the canvas (the page's own document, no iframe) uses DOM
//!   `CustomEvent`s on the canvas instead. `?host=parent` wins when both are present. With no
//!   parent, or a parent on another origin, there is no bridge: the normal app with downloads.
//! - `deckcraft:ready` (to the host): sent once the app is running and listening; send a file now. DeckCraft
//!   reads bytes, so it says `file: false` and a host sends `bytes`.
//! - `deckcraft:open` (from the host): `{ name, bytes }`, bytes an `ArrayBuffer` or
//!   `Uint8Array`, name a bare file name. It opens like a file picked with File › Open on the
//!   desktop: a presentation sent with its name (.pptx, .potx, .ppsx, .deckcraft) has that name
//!   as its file, so Save goes back to it; an outline (.txt, .md, .rtf), a file without a name and
//!   a damaged file open untitled.
//! - `deckcraft:save` (to the host): `{ name, saveAs, bytes }` (with the bytes as a transferred `ArrayBuffer` over `postMessage`) for
//!   every file delivered through `Files::save` or `Files::write`. The host stores it and reports failures
//!   itself. `saveAs` says whether the file becomes the presentation's file:
//!   - Save: `false`. It writes the opened file under its own name and format (a .pptx stays a
//!     .pptx), as the desktop app does. A name the parent never sent (an untitled presentation, an
//!     outline, a file sent without a name, a repaired copy of a damaged file, a file the user
//!     picked or dropped) is a new file: `true`, as for Save As, named `<title>.deckcraft` as
//!     Save suggests on the desktop.
//!   - Save As (File › Save As as .pptx or .deckcraft, Ctrl+Shift+S): `true`. The presentation is
//!     now that file; the next Save sends its name with `false`.
//!   - Export (PDF, pictures, outline, GIF, handouts, a Save As type that isn't a presentation)
//!     and Print: `false`. They are copies; the presentation's file stays the same.
//! - `deckcraft:dirty` whenever unsaved changes appear or go away, `deckcraft:failed` when the
//!   app couldn't start or refused a file of 2 GiB or larger.
//!
//! - `deckcraft:selection`, `deckcraft:changed` and `deckcraft:state` (to the host) after a frame that changed them,
//!   each at most once a frame, so the host follows the editor without polling `window.deckcraft`:
//!   - `selection`: `{ selection, slideId }`, `selection` as `document.inspect` reports it (`slide` index, `slides`,
//!     `shapes` ids, `text`, `cells`, `target`) and `slideId` the current slide's id.
//!   - `changed`: `{ opened, order, slides: { changed, added, removed }, reordered, deck }`, slide ids. `order` is every
//!     slide id in order. `opened: true` is a document the host has not heard of (the first frame, a file it sent):
//!     everything in it is new. `deck` names the deck-level parts that changed: `size`, `theme`, `layouts`,
//!     `masters`, `sections`, `notesMaster`, `handoutMaster`, `headerFooter`, `show`, `properties`, `tags`.
//!   - `state`: `{ undo: { enabled, label }, redo: { enabled, label }, tool, zoom, fit, dirty, pane, formatTab, crop }`,
//!     `label` the step Undo or Redo would take, `zoom` screen points per slide point and `fit` whether it follows the
//!     canvas; `pane` the task pane shown or asked for (a context menu's Format Shape… too; a page drawing its own
//!     panel puts it back with `view.pane {pane: null}`), `formatTab` the Format pane's tab, `crop` the picture in crop
//!     mode.
//! - `deckcraft:focus` (from the host): the canvas takes the keyboard, so shortcuts work without a click on the slide.
//!   Framed, it also takes it when the page focuses the frame and nothing in it has focus.
//!
//!   With `data-host="page"` they are `CustomEvent`s on the canvas with these fields as `detail`, as the other messages.
//!   The bridge's own messages go through `craft::web_host`; these are posted here, the same way, until that crate
//!   takes app-defined kinds.
//!
//! In host mode the app starts with an empty presentation instead of the sample, which gives way to
//! the first file the host sends; the host guards leaving the page, and `?author=` names the user
//! for comments.

use std::cell::RefCell;
use std::rc::Rc;

use craft::web_host::Mode;
use craft::web_host::web::{FileData, Host, Message};
use deckcraft_ui_egui::SlideApp;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::{JsCast as _, JsValue};

use crate::events::{View, Watch};

/// The app id in the host messages (`deckcraft:ready`).
const APP: &str = "deckcraft";

/// The largest file a host may send. File › Open on the desktop refuses anything over 2 GiB.
/// On wasm32 a `Vec` cannot hold 2 GiB (`isize::MAX` is one byte less), so a file of exactly
/// 2 GiB is refused too, before its bytes are copied.
const MAX_OPEN_BYTES: f64 = 2_147_483_648.0;

/// The longest user name taken from `?author=` (the preferences' own limit).
const MAX_AUTHOR_CHARS: usize = 256;

/// The embedding page's connection and files waiting for the app to open them.
#[derive(Clone)]
pub struct Bridge {
    host: Rc<Host>,
    /// Files the host sent (the name, if it sent one), waiting for the next frame.
    opened: Rc<RefCell<Vec<(Option<String>, Vec<u8>)>>>,
    /// The canvas, where a page host hears this app's events.
    canvas: web_sys::HtmlCanvasElement,
    /// What the host was last told about the selection, the document and the editor's state.
    watch: Rc<RefCell<Watch>>,
}

impl Bridge {
    /// The bridge for this page, or `None` when DeckCraft isn't hosted: no `?host=parent` and no
    /// `data-host="page"` on the canvas, an unframed `?host=parent` page (it stays the normal app
    /// with downloads), or a parent on another origin.
    pub fn detect(canvas: &web_sys::HtmlCanvasElement) -> Option<Self> {
        Host::connect(APP, canvas).map(|host| Self { host: Rc::new(host), opened: Rc::default(), canvas: canvas.clone(), watch: Rc::default() })
    }

    /// `?author=`: the host's name for the user signs new comments.
    pub fn set_author(app: &mut SlideApp, author: &str) {
        let author: String = author.trim().chars().take(MAX_AUTHOR_CHARS).collect();
        if !author.is_empty() {
            app.session.prefs.author = author;
        }
    }

    /// Tell the embedding page it can send files after the runner has started.
    pub fn post_ready(&self) {
        let _ = self.host.post_ready(env!("CARGO_PKG_VERSION"), false);
    }

    /// The app couldn't start (no WebGPU or WebGL2, for example): let the host say so.
    pub fn post_failed(&self, error: &str) {
        let _ = self.host.post_failed(error, None);
    }

    /// Opens the files the page sent since the last call.
    pub fn open_files(&self, app: &mut SlideApp) {
        let opened = std::mem::take(&mut *self.opened.borrow_mut());
        for (name, bytes) in opened {
            app.open_from_host(name.as_deref(), &bytes);
        }
    }

    /// After each frame: tell the host when unsaved changes appear or go away (the crate does not
    /// repeat a state it already reported).
    pub fn report_dirty(&self, app: &SlideApp) {
        self.host.post_dirty(app.session.documents().iter().any(|d| d.is_dirty()));
    }

    /// After each frame: tell the host what changed in the selection, the document and the editor's state.
    /// `pixels_per_point`: the canvas's pixels per egui point (the screen's density and the interface size the person
    /// chose). The slide's place is said in the page's CSS pixels: points times the canvas's CSS pixels per point, read from
    /// the canvas itself (its CSS width over its pixel width), so it holds wherever the canvas's pixels and the screen's
    /// density part (a browser that emulates a density, a canvas not yet resized).
    pub fn report_events(&self, app: &SlideApp, pixels_per_point: f32) {
        let k = css_per_point(&self.canvas, pixels_per_point);
        let slide = app.slide_rect().map(|r| {
            [f64::from(r.min.x) * k, f64::from(r.min.y) * k, f64::from(r.width()) * k, f64::from(r.height()) * k]
        });
        let view = View {
            zoom: app.canvas_scale(),
            fit: app.ui.zoom.is_none(),
            pane: app.ui.pane.clone(),
            format_tab: app.ui.format_tab.clone(),
            slide,
        };
        let events = self.watch.borrow_mut().poll(&app.session, &view);
        for (kind, fields) in events {
            if let Err(error) = self.post_event(kind, &fields) {
                log::warn!("couldn't send deckcraft:{kind}: {error}");
            }
        }
    }

    /// Post `deckcraft:<kind>` with `fields` the way `craft::web_host` posts its messages: to the same-origin parent
    /// (which `Host::connect` checked), or as a `CustomEvent` on the canvas.
    fn post_event(&self, kind: &str, fields: &serde_json::Value) -> Result<(), String> {
        let error = |e: JsValue| e.as_string().unwrap_or_else(|| format!("{e:?}"));
        let message_type = format!("{APP}:{kind}");
        match self.host.mode() {
            Mode::Parent => {
                let window = web_sys::window().ok_or("no window")?;
                let parent = window.parent().map_err(error)?.ok_or("no parent")?;
                let origin = window.location().origin().map_err(error)?;
                let mut message = fields.clone();
                if let Some(object) = message.as_object_mut() {
                    object.insert("type".into(), serde_json::Value::String(message_type));
                }
                let message = js_sys::JSON::parse(&message.to_string()).map_err(error)?;
                parent.post_message(&message, &origin).map_err(error)
            }
            Mode::Page => {
                let init = web_sys::CustomEventInit::new();
                init.set_detail(&js_sys::JSON::parse(&fields.to_string()).map_err(error)?);
                let event = web_sys::CustomEvent::new_with_event_init_dict(&message_type, &init).map_err(error)?;
                self.canvas.dispatch_event(&event).map(|_| ()).map_err(error)
            }
        }
    }

    /// Keyboard shortcuts (Ctrl+S, Undo, Delete) reach the app only while its canvas, or the text field it types
    /// through, has the page's focus. So the page can hand it the keyboard without a click on the slide:
    /// - framed (`?host=parent`): when the page focuses the frame (`iframe.focus()`) and nothing in it holds focus,
    ///   the canvas takes it;
    /// - either host: `deckcraft:focus` (a `postMessage` from the parent, or a `CustomEvent` on the canvas) focuses
    ///   the canvas, unless the app is typing in its own text field.
    pub fn listen_focus(&self) {
        let Some(window) = web_sys::window() else { return };
        let canvas = self.canvas.clone();
        let focus = move |always: bool| {
            let active = web_sys::window().and_then(|w| w.document()).and_then(|d| d.active_element());
            let canvas_element: &web_sys::Element = canvas.as_ref();
            let free = active.as_ref().is_none_or(|el| el.tag_name().eq_ignore_ascii_case("body") || el == canvas_element);
            // The app's own text field (the text agent eframe types and composes through) keeps the keyboard.
            let typing = active.as_ref().is_some_and(|el| matches!(el.tag_name().to_ascii_lowercase().as_str(), "input" | "textarea"));
            if free || (always && !typing) {
                let _ = canvas.focus();
            }
        };
        let message_type = format!("{APP}:focus");
        match self.host.mode() {
            Mode::Parent => {
                let on_focus = focus.clone();
                let framed = Closure::<dyn Fn(web_sys::Event)>::new(move |_: web_sys::Event| on_focus(false));
                if window.add_event_listener_with_callback("focus", framed.as_ref().unchecked_ref()).is_ok() {
                    framed.forget();
                }
                let (origin, parent) = (window.location().origin().ok(), window.parent().ok().flatten());
                let asked = Closure::<dyn Fn(web_sys::MessageEvent)>::new(move |event: web_sys::MessageEvent| {
                    let from_parent = origin.as_deref() == Some(event.origin().as_str())
                        && event.source().zip(parent.as_ref()).is_some_and(|(sender, parent)| js_sys::Object::is(&sender, parent));
                    let kind = js_sys::Reflect::get(&event.data(), &JsValue::from_str("type")).ok().and_then(|t| t.as_string());
                    if from_parent && kind.as_deref() == Some(message_type.as_str()) {
                        focus(true);
                    }
                });
                if window.add_event_listener_with_callback("message", asked.as_ref().unchecked_ref()).is_ok() {
                    asked.forget();
                }
            }
            Mode::Page => {
                let asked = Closure::<dyn Fn(web_sys::Event)>::new(move |_: web_sys::Event| focus(true));
                if self.canvas.add_event_listener_with_callback(&message_type, asked.as_ref().unchecked_ref()).is_ok() {
                    asked.forget();
                }
            }
        }
    }

    /// Hear `deckcraft:open` and queue the file for the next frame.
    pub fn listen(&self, ctx: egui::Context) {
        let opened = self.opened.clone();
        let host = self.host.clone();
        self.host.listen(move |message| {
            let Message::Open { name, data } = message else { return };
            if data.size() >= MAX_OPEN_BYTES {
                let label = name.as_deref().unwrap_or("a file");
                log::warn!("host file {label} is 2 GiB or larger; not opened");
                let _ = host.post_failed(&format!("{label} is 2 GiB or larger, which DeckCraft's web build cannot open"), None);
                return;
            }
            let FileData::Bytes(array) = data else {
                log::warn!("host file {} came as a File; DeckCraft reads bytes only; not opened", name.as_deref().unwrap_or("a file"));
                return;
            };
            opened.borrow_mut().push((name, array.to_vec()));
            ctx.request_repaint();
        });
    }
}

/// CSS pixels per egui point on `canvas`: its pixels per point times its CSS pixels per canvas pixel.
fn css_per_point(canvas: &web_sys::HtmlCanvasElement, pixels_per_point: f32) -> f64 {
    let (css, px) = (f64::from(canvas.client_width()), f64::from(canvas.width()));
    let per_px = if css > 0.0 && px > 0.0 { css / px } else { 1.0 };
    f64::from(pixels_per_point) * per_px
}
