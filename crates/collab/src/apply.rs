//! Applying changes to a presentation.

use std::sync::Arc;

use deckcraft_model::{MediaItem, Presentation, Shape, Slide};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};

use crate::Change;
use crate::diff::{deck_only, fields};

/// Apply `changes` in order. A change that no longer applies (its slide or shape is gone, its
/// value doesn't read) is skipped: every client skips the same ones in the same order, so they
/// still agree. Returns how many were skipped. Only the slides a change touches are copied.
pub fn apply(doc: &mut Presentation, changes: &[Change]) -> usize {
    let mut skipped = 0;
    for c in changes {
        if one(doc, c).is_none() {
            skipped += 1;
        }
    }
    skipped
}

/// `m` with field `k` set to `v` (`null`: removed, so the field takes its default).
fn with(mut m: Map<String, Value>, k: &str, v: &Value) -> Value {
    if v.is_null() {
        m.remove(k);
    } else {
        m.insert(k.to_string(), v.clone());
    }
    Value::Object(m)
}

fn read<T: DeserializeOwned>(v: Value) -> Option<T> {
    serde_json::from_value(v).ok()
}

fn slide_mut(doc: &mut Presentation, id: u32) -> Option<&mut Slide> {
    doc.slides.iter_mut().find(|s| s.id.0 == id).map(Arc::make_mut)
}

fn put_at<T>(list: &mut Vec<T>, at: Option<usize>, index: usize, item: T) {
    if let Some(i) = at {
        list.remove(i);
    }
    list.insert(index.min(list.len()), item);
}

pub(crate) fn media_value(m: &MediaItem) -> Value {
    let hex: String = m.data.iter().map(|b| format!("{b:02x}")).collect();
    json!({"item": m, "hex": hex})
}

fn media_from(v: &Value) -> Option<MediaItem> {
    let mut m: MediaItem = read(v.get("item")?.clone())?;
    let hex = v.get("hex")?.as_str()?.as_bytes();
    let bytes: Option<Vec<u8>> =
        hex.chunks(2).map(|p| std::str::from_utf8(p).ok().and_then(|p| u8::from_str_radix(p, 16).ok())).collect();
    m.data = Arc::new(bytes?);
    Some(m)
}

fn one(doc: &mut Presentation, c: &Change) -> Option<()> {
    match c {
        Change::SetDeck { prop, value } => {
            let mut q: Presentation = read(with(fields(&deck_only(doc)), prop, value))?;
            q.slides = std::mem::take(&mut doc.slides);
            q.media = std::mem::take(&mut doc.media);
            q.next_id = doc.next_id;
            q.id_space = doc.id_space.clone();
            *doc = q;
        }
        Change::PutSlide { slide, index, value } => {
            let s: Slide = read(value.clone())?;
            if s.id.0 != *slide {
                return None;
            }
            let at = doc.slides.iter().position(|x| x.id.0 == *slide);
            put_at(&mut doc.slides, at, *index, Arc::new(s));
        }
        Change::DeleteSlide { slide } => {
            let at = doc.slides.iter().position(|x| x.id.0 == *slide)?;
            doc.slides.remove(at);
        }
        Change::MoveSlide { slide, index } => {
            let at = doc.slides.iter().position(|x| x.id.0 == *slide)?;
            let s = doc.slides.remove(at);
            doc.slides.insert((*index).min(doc.slides.len()), s);
        }
        Change::SetSlide { slide, prop, value } => {
            let s = slide_mut(doc, *slide)?;
            let shapes = std::mem::take(&mut s.shapes);
            let mut n: Slide = match read(with(fields(&*s), prop, value)) {
                Some(n) => n,
                None => {
                    s.shapes = shapes;
                    return None;
                }
            };
            n.id = s.id;
            n.shapes = shapes;
            *s = n;
        }
        Change::PutShape { slide, shape, index, value } => {
            let sh: Shape = read(value.clone())?;
            if sh.id.0 != *shape {
                return None;
            }
            let s = slide_mut(doc, *slide)?;
            let at = s.shapes.iter().position(|x| x.id.0 == *shape);
            put_at(&mut s.shapes, at, *index, sh);
        }
        Change::DeleteShape { slide, shape } => {
            let s = slide_mut(doc, *slide)?;
            let at = s.shapes.iter().position(|x| x.id.0 == *shape)?;
            s.shapes.remove(at);
        }
        Change::MoveShape { slide, shape, index } => {
            let s = slide_mut(doc, *slide)?;
            let at = s.shapes.iter().position(|x| x.id.0 == *shape)?;
            let sh = s.shapes.remove(at);
            s.shapes.insert((*index).min(s.shapes.len()), sh);
        }
        Change::SetShape { slide, shape, prop, value } => {
            let s = slide_mut(doc, *slide)?;
            let sh = s.shapes.iter_mut().find(|x| x.id.0 == *shape)?;
            let mut n: Shape = read(with(fields(&*sh), prop, value))?;
            n.id = sh.id;
            *sh = n;
        }
        Change::PutMedia { media, value } => {
            let m = media_from(value).filter(|m| m.id.0 == *media)?;
            match doc.media.iter_mut().find(|x| x.id.0 == *media) {
                Some(x) => *x = m,
                None => doc.media.push(m),
            }
        }
        Change::RemoveMedia { media } => {
            let at = doc.media.iter().position(|x| x.id.0 == *media)?;
            doc.media.remove(at);
        }
    }
    Some(())
}
