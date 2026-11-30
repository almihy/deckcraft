//! The changes between two states of a presentation.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use deckcraft_model::{Presentation, Shape, Slide};
use serde::Serialize;
use serde_json::{Map, Value};

use crate::Change;

/// The changes that turn `a` into `b`, in the order to apply them: deck fields, new media, the
/// slides (deleted, then placed in order with their changed fields and shapes), removed media.
/// Slides `b` shares with `a` (the same `Arc`, as every edit leaves the slides it didn't touch)
/// are skipped without looking inside, so the cost follows the size of the edit.
pub fn diff(a: &Presentation, b: &Presentation) -> Vec<Change> {
    let mut out = vec![];
    deck(a, b, &mut out);
    let old_media: HashMap<u32, &deckcraft_model::MediaItem> = a.media.iter().map(|m| (m.id.0, m)).collect();
    for m in &b.media {
        let same = old_media.get(&m.id.0).is_some_and(|o| Arc::ptr_eq(&o.data, &m.data) && **o == *m);
        if !same {
            out.push(Change::PutMedia { media: m.id.0, value: crate::apply::media_value(m) });
        }
    }
    slides(a, b, &mut out);
    let new_media: HashSet<u32> = b.media.iter().map(|m| m.id.0).collect();
    for m in &a.media {
        if !new_media.contains(&m.id.0) {
            out.push(Change::RemoveMedia { media: m.id.0 });
        }
    }
    out
}

/// The JSON fields of `v` as an object (empty when it isn't one).
pub(crate) fn fields<T: Serialize>(v: &T) -> Map<String, Value> {
    match serde_json::to_value(v) {
        Ok(Value::Object(m)) => m,
        _ => Map::new(),
    }
}

/// The presentation without what syncs on its own (slides, media) or not at all (the id counter).
pub(crate) fn deck_only(p: &Presentation) -> Presentation {
    let mut q = p.clone();
    q.slides = vec![];
    q.media = vec![];
    q.next_id = 0;
    q
}

/// A field write per field that differs (`null`: absent, its default).
fn field_changes(
    a: &Map<String, Value>,
    b: &Map<String, Value>,
    skip: &[&str],
    mut make: impl FnMut(String, Value) -> Change,
    out: &mut Vec<Change>,
) {
    let mut keys: Vec<&String> = a.keys().chain(b.keys()).filter(|k| !skip.contains(&k.as_str())).collect();
    keys.sort();
    keys.dedup();
    for k in keys {
        if a.get(k) != b.get(k) {
            out.push(make(k.clone(), b.get(k).cloned().unwrap_or(Value::Null)));
        }
    }
}

fn deck(a: &Presentation, b: &Presentation, out: &mut Vec<Change>) {
    let (da, db) = (deck_only(a), deck_only(b));
    if da == db {
        return;
    }
    field_changes(&fields(&da), &fields(&db), &["slides", "media", "nextId"], |prop, value| Change::SetDeck { prop, value }, out);
}

/// Place `ids` in the order of `want` one index at a time; `emit(id, index, new)` for each id
/// that isn't already where it belongs (new: not in `ids` yet). Applying the same placements in
/// order to `ids` gives `want`.
fn place(mut ids: Vec<u32>, want: &[u32], mut emit: impl FnMut(u32, usize, bool)) {
    for (i, id) in want.iter().enumerate() {
        if ids.get(i) == Some(id) {
            continue;
        }
        let new = match ids.iter().position(|x| x == id) {
            Some(j) => {
                ids.remove(j);
                false
            }
            None => true,
        };
        ids.insert(i.min(ids.len()), *id);
        emit(*id, i, new);
    }
}

fn slides(a: &Presentation, b: &Presentation, out: &mut Vec<Change>) {
    if a.slides.len() == b.slides.len() && a.slides.iter().zip(&b.slides).all(|(x, y)| Arc::ptr_eq(x, y)) {
        return;
    }
    let old: HashMap<u32, &Arc<Slide>> = a.slides.iter().map(|s| (s.id.0, s)).collect();
    let new: HashMap<u32, &Arc<Slide>> = b.slides.iter().map(|s| (s.id.0, s)).collect();
    for s in &a.slides {
        if !new.contains_key(&s.id.0) {
            out.push(Change::DeleteSlide { slide: s.id.0 });
        }
    }
    let kept: Vec<u32> = a.slides.iter().map(|s| s.id.0).filter(|id| new.contains_key(id)).collect();
    let want: Vec<u32> = b.slides.iter().map(|s| s.id.0).collect();
    place(kept, &want, |id, index, is_new| {
        if is_new {
            let value = new.get(&id).and_then(|s| serde_json::to_value(&***s).ok()).unwrap_or(Value::Null);
            out.push(Change::PutSlide { slide: id, index, value });
        } else {
            out.push(Change::MoveSlide { slide: id, index });
        }
    });
    for s in &b.slides {
        if let Some(o) = old.get(&s.id.0)
            && !Arc::ptr_eq(o, s)
        {
            slide(o, s, out);
        }
    }
}

fn without_shapes(s: &Slide) -> Slide {
    Slide { shapes: vec![], ..s.clone() }
}

fn slide(a: &Slide, b: &Slide, out: &mut Vec<Change>) {
    let id = b.id.0;
    let (pa, pb) = (without_shapes(a), without_shapes(b));
    if pa != pb {
        field_changes(&fields(&pa), &fields(&pb), &["id", "shapes"], |prop, value| Change::SetSlide { slide: id, prop, value }, out);
    }
    if a.shapes == b.shapes {
        return;
    }
    let old: HashMap<u32, &Shape> = a.shapes.iter().map(|s| (s.id.0, s)).collect();
    let new: HashMap<u32, &Shape> = b.shapes.iter().map(|s| (s.id.0, s)).collect();
    for s in &a.shapes {
        if !new.contains_key(&s.id.0) {
            out.push(Change::DeleteShape { slide: id, shape: s.id.0 });
        }
    }
    let kept: Vec<u32> = a.shapes.iter().map(|s| s.id.0).filter(|x| new.contains_key(x)).collect();
    let want: Vec<u32> = b.shapes.iter().map(|s| s.id.0).collect();
    place(kept, &want, |shape, index, is_new| {
        if is_new {
            let value = new.get(&shape).and_then(|s| serde_json::to_value(*s).ok()).unwrap_or(Value::Null);
            out.push(Change::PutShape { slide: id, shape, index, value });
        } else {
            out.push(Change::MoveShape { slide: id, shape, index });
        }
    });
    for s in &b.shapes {
        if let Some(o) = old.get(&s.id.0)
            && *o != s
        {
            let shape = s.id.0;
            field_changes(&fields(*o), &fields(s), &["id"], |prop, value| Change::SetShape { slide: id, shape, prop, value }, out);
        }
    }
}
