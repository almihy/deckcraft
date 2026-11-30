//! One person's side of a live session: the state the server confirmed, their own batches it
//! hasn't confirmed yet, and their own undo history.

use std::collections::VecDeque;
use std::sync::Arc;

use deckcraft_model::Presentation;

use crate::{Accepted, Change, ClientMsg, apply, diff};

/// One undoable action of this client's: the changes that put back what it replaced, for the
/// targets nobody else has written since.
#[derive(Clone, Debug)]
pub struct Step {
    /// The batch that made it (an edit, or the undo or redo it came from).
    pub batch: u64,
    pub label: String,
    pub inverse: Vec<Change>,
}

/// A client of a live session.
///
/// - [`Client::local`] turns the user's edit (the document after it) into a batch to send.
/// - [`Client::receive`] takes a batch in server order: someone else's is applied to the
///   confirmed state, and the user's pending batches are replayed on top of it (so their own
///   edit never flickers away and everyone ends in server order); their own moves from pending
///   to confirmed.
/// - [`Client::undo`] / [`Client::redo`] write back what the user's last step replaced, except
///   where someone else wrote since; remote edits never enter the history.
#[derive(Clone, Debug)]
pub struct Client {
    id: u32,
    confirmed: Arc<Presentation>,
    /// The document as this client last saw or made it (what the next local edit is diffed from).
    synced: Arc<Presentation>,
    pending: VecDeque<(u64, Vec<Change>)>,
    next_batch: u64,
    undo: Vec<Step>,
    redo: Vec<Step>,
    /// Changes skipped because they no longer applied (for diagnostics).
    pub skipped: usize,
}

impl Client {
    pub fn new(id: u32, doc: Arc<Presentation>) -> Client {
        Client { id, confirmed: doc.clone(), synced: doc, pending: VecDeque::new(), next_batch: 0, undo: vec![], redo: vec![], skipped: 0 }
    }
    pub fn id(&self) -> u32 {
        self.id
    }
    pub fn synced(&self) -> &Arc<Presentation> {
        &self.synced
    }
    pub fn confirmed(&self) -> &Arc<Presentation> {
        &self.confirmed
    }
    /// Batches sent and not confirmed yet.
    pub fn pending(&self) -> usize {
        self.pending.len()
    }
    pub fn undo_steps(&self) -> &[Step] {
        &self.undo
    }
    pub fn redo_steps(&self) -> &[Step] {
        &self.redo
    }

    fn send(&mut self, changes: Vec<Change>) -> (u64, ClientMsg) {
        self.next_batch += 1;
        let id = self.next_batch;
        self.pending.push_back((id, changes.clone()));
        (id, ClientMsg::Batch { id, changes })
    }

    /// The user's edit: `doc` is the document after it. `None` when nothing synced changed.
    pub fn local(&mut self, doc: &Arc<Presentation>, label: &str) -> Option<ClientMsg> {
        if Arc::ptr_eq(&self.synced, doc) {
            return None;
        }
        let forward = diff(&self.synced, doc);
        if forward.is_empty() {
            self.synced = doc.clone();
            return None;
        }
        let inverse = diff(doc, &self.synced);
        let (batch, msg) = self.send(forward);
        self.undo.push(Step { batch, label: label.to_string(), inverse });
        self.redo.clear();
        self.synced = doc.clone();
        Some(msg)
    }

    /// A batch in server order. Returns the new document when the user's view changed (someone
    /// else's batch), `None` for the confirmation of their own.
    pub fn receive(&mut self, a: Accepted) -> Option<Arc<Presentation>> {
        if a.client == self.id {
            if let Some(i) = self.pending.iter().position(|(id, _)| *id == a.id) {
                self.pending.drain(..=i);
            }
            self.skipped += apply(Arc::make_mut(&mut self.confirmed), &a.changes);
            return None;
        }
        for step in self.undo.iter_mut().chain(self.redo.iter_mut()) {
            if self.pending.iter().any(|(id, _)| *id == step.batch) {
                // Ordered before the step's own batch: it is what the step replaced.
                for c in &mut step.inverse {
                    let t = c.target();
                    if let (Some(v), Some(rv)) = (c.value_mut(), a.changes.iter().rev().find(|r| r.target() == t).and_then(Change::value)) {
                        *v = rv.clone();
                    }
                }
            } else {
                // Ordered after: what it wrote is no longer the step's to put back.
                step.inverse.retain(|c| !a.changes.iter().any(|r| r.overrides(c)));
            }
        }
        self.skipped += apply(Arc::make_mut(&mut self.confirmed), &a.changes);
        let mut view = (*self.confirmed).clone();
        for (_, changes) in &self.pending {
            apply(&mut view, changes);
        }
        self.synced = Arc::new(view);
        Some(self.synced.clone())
    }

    /// Undo the user's last step that still changes something, on `doc` (the current document,
    /// already passed to [`Client::local`]). Returns the new document and the batch to send.
    pub fn undo(&mut self, doc: &Arc<Presentation>) -> Option<(Arc<Presentation>, ClientMsg)> {
        self.step(doc, false)
    }

    pub fn redo(&mut self, doc: &Arc<Presentation>) -> Option<(Arc<Presentation>, ClientMsg)> {
        self.step(doc, true)
    }

    fn step(&mut self, doc: &Arc<Presentation>, redo: bool) -> Option<(Arc<Presentation>, ClientMsg)> {
        loop {
            let step = if redo { self.redo.pop()? } else { self.undo.pop()? };
            let mut next = (**doc).clone();
            apply(&mut next, &step.inverse);
            let forward = diff(doc, &next);
            if forward.is_empty() {
                continue;
            }
            let inverse = diff(&next, doc);
            let (batch, msg) = self.send(forward);
            let back = Step { batch, label: step.label, inverse };
            if redo {
                self.undo.push(back)
            } else {
                self.redo.push(back)
            }
            let next = Arc::new(next);
            self.synced = next.clone();
            return Some((next, msg));
        }
    }
}
