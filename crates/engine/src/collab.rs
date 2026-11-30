//! Live editing (feasibility proof): the active presentation joined to a session server that
//! orders everyone's batches (`deckcraft_collab`). The host moves the messages: it hands what
//! arrives to [`Session::collab_receive`] and sends what [`Session::collab_sync`] returns.
//!
//! - Local edits, however they happen (commands, pointer gestures, typing), are found by
//!   comparing the document with the last synced state once they are finished
//!   ([`Session::collab_sync`]); nothing in the command path changes.
//! - Someone else's batch replaces the document without an undo step of the user's
//!   ([`Session::collab_receive`] then [`Session::collab_sync`]); it waits while a pointer
//!   gesture or an input method composition is under way.
//! - In a session, `edit.undo` / `edit.redo` undo the user's own steps
//!   ([`deckcraft_collab::Client::undo`]), unless the host asked for the engine's own snapshot
//!   undo (to show what that does to others' edits).

use std::collections::VecDeque;
use std::sync::Arc;

use deckcraft_collab::{Client, ServerMsg};
use deckcraft_model::Presentation;
use serde_json::{Value, json};

use crate::{DocState, Result, Session, clamp_selection};

/// The live session of the active document.
#[derive(Debug, Default)]
pub struct Live {
    /// `None` until the server's welcome.
    pub client: Option<Client>,
    /// The document's uid in the session.
    uid: u64,
    inbox: VecDeque<ServerMsg>,
    outbox: Vec<String>,
    /// Keep the engine's snapshot undo in the session (to show what it does to others' edits).
    pub snapshot_undo: bool,
    /// Remote batches applied, and messages that couldn't be read.
    pub applied: u64,
    pub unreadable: u64,
}

impl Session {
    /// Join the active document to a live session (the host then connects and passes the
    /// server's messages in).
    pub fn collab_begin(&mut self, snapshot_undo: bool) -> Result<()> {
        let uid = self.doc()?.uid;
        self.collab = Some(Box::new(Live { uid, snapshot_undo, ..Default::default() }));
        Ok(())
    }

    pub fn collab(&self) -> Option<&Live> {
        self.collab.as_deref()
    }

    /// A message from the server (JSON text). Applied by the next [`Session::collab_sync`].
    pub fn collab_receive(&mut self, text: &str) {
        let Some(live) = self.collab.as_deref_mut() else { return };
        match serde_json::from_str::<ServerMsg>(text) {
            Ok(m) => live.inbox.push_back(m),
            Err(e) => {
                live.unreadable += 1;
                log::warn!("collab: unreadable message: {e}");
            }
        }
    }

    fn live_doc(&mut self) -> Option<(&mut Live, &mut DocState)> {
        let live = self.collab.as_deref_mut()?;
        let st = self.docs.iter_mut().find(|d| d.uid == live.uid)?;
        Some((live, st))
    }

    /// Send the user's finished edits and apply what arrived. Returns the messages to send.
    pub fn collab_sync(&mut self) -> Vec<String> {
        let busy = self.live_doc().is_none_or(|(_, st)| st.interaction.is_some() || st.composition.is_some());
        if !busy {
            self.collab_capture();
            loop {
                let Some(msg) = self.collab.as_deref_mut().and_then(|l| l.inbox.pop_front()) else { break };
                self.collab_apply(msg);
            }
            self.collab_capture();
        }
        self.collab.as_deref_mut().map(|l| std::mem::take(&mut l.outbox)).unwrap_or_default()
    }

    /// The user's edit since the last sync, as a batch.
    fn collab_capture(&mut self) {
        let label = self.journal.last().map(|(id, _)| id.clone()).unwrap_or_default();
        let Some((live, st)) = self.live_doc() else { return };
        let Some(client) = live.client.as_mut() else { return };
        // A document put back from before the session (snapshot undo) allocates from the
        // client's id space again.
        if st.doc.id_space.space() != Some(client.id()) {
            Arc::make_mut(&mut st.doc).set_id_space(Some(client.id()));
        }
        if let Some(msg) = client.local(&st.doc, &label)
            && let Ok(text) = serde_json::to_string(&msg)
        {
            live.outbox.push(text);
        }
    }

    fn collab_apply(&mut self, msg: ServerMsg) {
        let Some((live, st)) = self.live_doc() else { return };
        let view = match msg {
            ServerMsg::Welcome { client, log } => {
                let doc = Arc::make_mut(&mut st.doc);
                doc.set_id_space(Some(client));
                let mut c = Client::new(client, st.doc.clone());
                let mut view = None;
                for a in log {
                    view = c.receive(a).or(view);
                    live.applied += 1;
                }
                live.client = Some(c);
                // The history from before the session holds documents the others never had.
                st.history = crate::History { limit: st.history.limit, byte_limit: st.history.byte_limit, ..Default::default() };
                view
            }
            ServerMsg::Accepted(a) => {
                let Some(c) = live.client.as_mut() else { return };
                if a.client != c.id() {
                    live.applied += 1;
                }
                c.receive(a)
            }
        };
        if let Some(view) = view {
            set_view(st, view);
            self.text_edit_session = None;
        }
    }

    /// `edit.undo` / `edit.redo` in a session: the user's own steps.
    pub(crate) fn collab_undo(&mut self, redo: bool) -> Option<Result<Value>> {
        if self.collab.as_ref().is_none_or(|l| l.client.is_none() || l.snapshot_undo) {
            return None;
        }
        self.settle_composition();
        self.collab_capture();
        let (live, st) = self.live_doc()?;
        let client = live.client.as_mut()?;
        let label = if redo { client.redo_steps().last() } else { client.undo_steps().last() }.map(|s| s.label.clone()).unwrap_or_default();
        let Some((doc, msg)) = (if redo { client.redo(&st.doc) } else { client.undo(&st.doc) }) else {
            return Some(Ok(json!({"label": Value::Null})));
        };
        if let Ok(text) = serde_json::to_string(&msg) {
            live.outbox.push(text);
        }
        set_view(st, doc);
        self.text_edit_session = None;
        Some(Ok(json!({"label": label, "own": true})))
    }

    /// The session's state, for hosts and tests.
    pub fn collab_status(&self) -> Value {
        let Some(live) = self.collab.as_deref() else { return Value::Null };
        let c = live.client.as_ref();
        json!({
            "client": c.map(Client::id),
            "pending": c.map(Client::pending),
            "undo": c.map(|c| c.undo_steps().len()),
            "redo": c.map(|c| c.redo_steps().len()),
            "applied": live.applied,
            "skipped": c.map(|c| c.skipped),
            "snapshotUndo": live.snapshot_undo,
        })
    }
}

/// Show `doc` in place of the document: the selection stays on the same slide (by id), keeps
/// what still exists, and a text caret stays inside its (possibly changed) text.
fn set_view(st: &mut DocState, doc: Arc<Presentation>) {
    let slide = st.doc.slides.get(st.selection.slide).map(|s| s.id);
    st.doc = doc;
    if let Some(i) = slide.and_then(|id| st.doc.slide_index(id)) {
        st.selection.slide = i;
    }
    clamp_selection(st);
    clamp_caret(st);
    st.revision += 1;
}

fn clamp_caret(st: &mut DocState) {
    let Some(t) = st.selection.text.as_ref() else { return };
    let body = if t.notes { st.current_slide().map(|s| s.notes.clone()) } else { st.shape(t.shape).and_then(|s| s.text.clone()) };
    let Some(body) = body else { return };
    let fit = |(p, c): (usize, usize)| {
        let last = body.paragraphs.len().saturating_sub(1);
        let p = p.min(last);
        let len = body.paragraphs.get(p).map_or(0, |para| para.runs.iter().map(|r| r.text.chars().count()).sum());
        (p, c.min(len))
    };
    if let Some(t) = st.selection.text.as_mut()
        && t.cell.is_none()
    {
        t.anchor = fit(t.anchor);
        t.caret = fit(t.caret);
    }
}
