//! What the host page hears without asking: the selection, the slides and deck parts that changed, and the editor's
//! state (undo and redo, the tool, the zoom, unsaved changes). [`Watch::poll`] runs once after each frame and returns
//! only what differs from what it last returned, so a frame sends each kind at most once and a frame that changed
//! nothing sends nothing. `host.rs` posts them; the shapes are documented there.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use deckcraft_engine::Session;
use deckcraft_engine::model::{Presentation, Slide, SlideId};
use serde_json::{Value, json};

/// The message kinds, the part of the `type` after `deckcraft:`.
pub const SELECTION: &str = "selection";
pub const CHANGED: &str = "changed";
pub const STATE: &str = "state";

/// What the canvas shows, which the session does not know.
pub struct View {
    /// Screen points per slide point.
    pub zoom: f32,
    /// Whether the zoom follows the canvas (fit) rather than a chosen percentage.
    pub fit: bool,
    /// The task pane the program shows or was asked for (`format`, `animation`, `background`, …), and the Format
    /// pane's tab.
    pub pane: Option<String>,
    pub format_tab: String,
    /// The slide on the canvas, [x, y, width, height] in the page's CSS pixels from the canvas's top left, for a host that
    /// draws over it (its comments' pins); absent before the canvas is laid out.
    pub slide: Option<[f64; 4]>,
}

/// The last reported selection, document and state.
#[derive(Default)]
pub struct Watch {
    selection: Option<Value>,
    state: Option<Value>,
    /// The active document's id and the presentation last reported for it.
    doc: Option<(u64, Arc<Presentation>)>,
}

impl Watch {
    /// The messages this frame owes the host, each `(kind, fields)`.
    pub fn poll(&mut self, session: &Session, view: &View) -> Vec<(&'static str, Value)> {
        let mut out = Vec::new();
        let active = session.active();
        let doc = active.map(|d| (d.uid, d.doc.clone()));
        match (&self.doc, &doc) {
            (Some((was, before)), Some((uid, after))) if was == uid => {
                if !Arc::ptr_eq(before, after)
                    && let Some(changes) = changes(before, after)
                {
                    out.push((CHANGED, changes));
                }
            }
            (_, Some((_, after))) => out.push((CHANGED, opened(after))),
            (Some(_), None) => out.push((CHANGED, json!({"opened": false, "closed": true, "order": []}))),
            (None, None) => {}
        }
        self.doc = doc;
        let selection = json!({
            "selection": active.map(|d| serde_json::to_value(&d.selection).unwrap_or_default()),
            "slideId": active.and_then(|d| d.current_slide().map(|s| s.id)),
        });
        if self.selection.as_ref() != Some(&selection) {
            self.selection = Some(selection.clone());
            out.push((SELECTION, selection));
        }
        let state = state(session, view);
        if self.state.as_ref() != Some(&state) {
            self.state = Some(state.clone());
            out.push((STATE, state));
        }
        out
    }
}

/// A document the host has not heard of: everything in it is new.
fn opened(doc: &Presentation) -> Value {
    let order = order(doc);
    json!({"opened": true, "order": order, "slides": {"changed": [], "added": order, "removed": []}, "reordered": false, "deck": []})
}

fn order(doc: &Presentation) -> Vec<SlideId> {
    doc.slides.iter().map(|s| s.id).collect()
}

/// The slides and deck parts that differ between two versions of one document, or `None` when nothing the host shows
/// did (an edit that came back to the same content). Unchanged slides and masters share their snapshot, so a slide
/// is changed exactly when its pointer differs.
pub fn changes(before: &Presentation, after: &Presentation) -> Option<Value> {
    let old: HashMap<SlideId, &Arc<Slide>> = before.slides.iter().map(|s| (s.id, s)).collect();
    let new: HashSet<SlideId> = after.slides.iter().map(|s| s.id).collect();
    let mut changed = Vec::new();
    let mut added = Vec::new();
    for slide in &after.slides {
        match old.get(&slide.id) {
            Some(was) if Arc::ptr_eq(was, slide) || ***was == **slide => {}
            Some(_) => changed.push(slide.id),
            None => added.push(slide.id),
        }
    }
    let removed: Vec<SlideId> = before.slides.iter().map(|s| s.id).filter(|id| !new.contains(id)).collect();
    let kept_before: Vec<SlideId> = before.slides.iter().map(|s| s.id).filter(|id| new.contains(id)).collect();
    let kept_after: Vec<SlideId> = after.slides.iter().map(|s| s.id).filter(|id| old.contains_key(id)).collect();
    let reordered = kept_before != kept_after;
    let deck = deck_changes(before, after);
    if changed.is_empty() && added.is_empty() && removed.is_empty() && !reordered && deck.is_empty() {
        return None;
    }
    Some(json!({
        "opened": false,
        "order": order(after),
        "slides": {"changed": changed, "added": added, "removed": removed},
        "reordered": reordered,
        "deck": deck,
    }))
}

/// The deck-level parts that changed, by name.
fn deck_changes(before: &Presentation, after: &Presentation) -> Vec<&'static str> {
    let mut parts = Vec::new();
    if before.slide_size != after.slide_size || before.notes_size != after.notes_size {
        parts.push("size");
    }
    let masters_moved =
        before.masters.len() != after.masters.len() || before.masters.iter().zip(&after.masters).any(|(a, b)| !Arc::ptr_eq(a, b) && a != b);
    if masters_moved {
        let pairs = || before.masters.iter().zip(&after.masters);
        if before.masters.len() != after.masters.len() || pairs().any(|(a, b)| a.theme != b.theme) {
            parts.push("theme");
        }
        if before.masters.len() != after.masters.len() || pairs().any(|(a, b)| a.layouts != b.layouts) {
            parts.push("layouts");
        }
        parts.push("masters");
    }
    let checks: [(&'static str, bool); 7] = [
        ("sections", before.sections != after.sections),
        ("notesMaster", before.notes_master != after.notes_master),
        ("handoutMaster", before.handout_master != after.handout_master),
        ("headerFooter", before.header_footer != after.header_footer),
        ("show", before.show != after.show || before.custom_shows != after.custom_shows),
        ("properties", before.props != after.props),
        ("tags", before.tags != after.tags),
    ];
    parts.extend(checks.into_iter().filter(|(_, differs)| *differs).map(|(name, _)| name));
    parts
}

/// Undo and redo, the tool, the zoom, unsaved changes, the task pane and crop mode.
fn state(session: &Session, view: &View) -> Value {
    let active = session.active();
    let step = |id: &str, label: Option<&str>| {
        let enabled = deckcraft_engine::find_command(id).is_some_and(|spec| (spec.enabled)(session).is_ok());
        json!({"enabled": enabled, "label": label})
    };
    let undo = active.and_then(|d| d.history.undo.last().map(|e| e.label.as_str()));
    let redo = active.and_then(|d| d.history.redo.last().map(|e| e.label.as_str()));
    json!({
        "undo": step("edit.undo", undo),
        "redo": step("edit.redo", redo),
        "tool": serde_json::to_value(&session.tool.kind).unwrap_or_default(),
        "zoom": (f64::from(view.zoom) * 1000.0).round() / 1000.0,
        "fit": view.fit,
        "dirty": session.documents().iter().any(|d| d.is_dirty()),
        "pane": view.pane,
        "formatTab": view.format_tab,
        "crop": active.and_then(|d| session.tool.cropping(d)),
        "slide": view.slide.map(|r| r.map(|v| (v * 10.0).round() / 10.0)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view() -> View {
        View { zoom: 0.5, fit: true, pane: None, format_tab: String::new(), slide: None }
    }

    fn kinds(events: &[(&'static str, Value)]) -> Vec<&'static str> {
        events.iter().map(|(kind, _)| *kind).collect()
    }

    fn changed(events: &[(&'static str, Value)]) -> Value {
        events.iter().find(|(kind, _)| *kind == CHANGED).map(|(_, v)| v.clone()).unwrap_or_default()
    }

    #[test]
    fn a_quiet_frame_sends_nothing_and_an_edit_names_only_its_slide() {
        let mut s = Session::with_new();
        s.execute("slide.new", &json!({"layout": "blank"})).expect("slide");
        let mut watch = Watch::default();
        let first = watch.poll(&s, &view());
        assert_eq!(kinds(&first), [CHANGED, SELECTION, STATE], "the first frame tells the host everything");
        assert_eq!(changed(&first)["opened"], true);
        assert!(watch.poll(&s, &view()).is_empty(), "nothing changed, nothing sent");

        let slides = order(&s.doc().expect("doc").doc);
        s.execute("shape.insert", &json!({"preset": "rect", "rect": [10, 10, 100, 50]})).expect("shape");
        let edit = watch.poll(&s, &view());
        assert!(kinds(&edit).contains(&CHANGED) && kinds(&edit).contains(&SELECTION) && kinds(&edit).contains(&STATE));
        let change = changed(&edit);
        assert_eq!(change["slides"]["changed"], json!([slides[1]]), "only the edited slide: {change}");
        assert_eq!(change["deck"], json!([]));
        let state = edit.iter().find(|(kind, _)| *kind == STATE).map(|(_, v)| v.clone()).unwrap_or_default();
        assert_eq!(state["undo"]["enabled"], true);
        assert_eq!(state["dirty"], true);

        s.execute("edit.undo", &json!({})).expect("undo");
        let undone = watch.poll(&s, &view());
        assert_eq!(changed(&undone)["slides"]["changed"], json!([slides[1]]), "undo changes the same slide back");
    }

    #[test]
    fn slides_added_removed_and_moved_and_deck_parts_are_named() {
        let mut s = Session::with_new();
        s.execute("slide.new", &json!({"layout": "blank"})).expect("slide");
        let mut watch = Watch::default();
        watch.poll(&s, &view());
        let before = order(&s.doc().expect("doc").doc);
        s.execute("slide.new", &json!({"layout": "blank"})).expect("slide");
        let added = changed(&watch.poll(&s, &view()));
        assert_eq!(added["slides"]["added"].as_array().map(Vec::len), Some(1), "{added}");
        s.execute("slide.move", &json!({"from": 0, "to": 2})).expect("move");
        let moved = changed(&watch.poll(&s, &view()));
        assert_eq!(moved["reordered"], true, "{moved}");
        s.execute("slide.delete", &json!({"index": 0})).expect("delete");
        let removed = changed(&watch.poll(&s, &view()));
        assert_eq!(removed["slides"]["removed"], json!([before[1]]), "{removed}");
        s.execute("design.slideSize", &json!({"preset": "standard"})).expect("size");
        let resized = changed(&watch.poll(&s, &view()));
        assert!(resized["deck"].as_array().is_some_and(|parts| parts.contains(&json!("size"))), "{resized}");
    }

    #[test]
    fn a_zoom_or_tool_change_sends_state_alone() {
        let s = Session::with_new();
        let mut watch = Watch::default();
        watch.poll(&s, &view());
        let zoomed = watch.poll(&s, &View { zoom: 0.75, fit: false, ..view() });
        assert_eq!(kinds(&zoomed), [STATE]);
        assert_eq!(zoomed[0].1["fit"], false);
    }

    #[test]
    fn where_the_slide_is_on_the_canvas_is_part_of_the_state() {
        let s = Session::with_new();
        let mut watch = Watch::default();
        assert_eq!(watch.poll(&s, &view()).iter().find(|(k, _)| *k == STATE).map(|(_, v)| v["slide"].clone()), Some(Value::Null));
        let scrolled = watch.poll(&s, &View { slide: Some([40.04, 12.0, 640.0, 360.0]), ..view() });
        assert_eq!(kinds(&scrolled), [STATE], "a scroll or zoom sends the state alone");
        assert_eq!(scrolled[0].1["slide"], json!([40.0, 12.0, 640.0, 360.0]));
        assert!(watch.poll(&s, &View { slide: Some([40.0, 12.0, 640.0, 360.0]), ..view() }).is_empty(), "the same place again: nothing");
    }

    #[test]
    fn a_pane_request_is_part_of_the_state_until_the_page_puts_it_back() {
        let mut s = Session::with_new();
        s.execute("slide.new", &json!({"layout": "blank"})).expect("slide");
        let mut watch = Watch::default();
        watch.poll(&s, &view());
        let asked = watch.poll(&s, &View { pane: Some("format".into()), format_tab: "shape".into(), ..view() });
        assert_eq!(kinds(&asked), [STATE]);
        assert_eq!((asked[0].1["pane"].clone(), asked[0].1["formatTab"].clone()), (json!("format"), json!("shape")));
        // The page puts the request back (`view.pane {pane: null}`), so asking again is heard again.
        assert_eq!(watch.poll(&s, &view())[0].1["pane"], Value::Null);
        assert_eq!(watch.poll(&s, &View { pane: Some("format".into()), ..view() })[0].1["pane"], "format");
    }
}
