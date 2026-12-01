//! Others in the live session, on the canvas: their selections outlined in their colour with
//! their name, their pointers as coloured arrows with their names, and their text carets (and
//! selected text) in their colour where they type; a frame while following someone. This app's
//! own pointer and view go to the session for the others. Drawn only for people on the slide
//! shown of the session's presentation, as their shape ids are that slide's.
//!
//! After FigCraft's `crates/ui-egui/src/live.rs` (storytold/figcraft, MIT OR Apache-2.0): its
//! pointer dart, name tags and text colour on a fill.

use craft::behavior::canvas::zoom;
use craft::behavior::kurbo::Point;
use craft::ui::canvas::CanvasSpace;
use deckcraft_engine::TextSel;
use deckcraft_model::ShapeId;
use egui::{Align2, Color32, CornerRadius, FontId, Pos2, Rect, Shape, Stroke, vec2};

use crate::SlideApp;

/// Most outlines drawn for one person.
const MAX_OUTLINES: usize = 64;

/// The view last shown for someone followed, so it is applied once per change, and this
/// person's presence as last handed to the session.
#[derive(Default)]
pub(crate) struct Follow {
    applied: Option<(u32, (f64, f64, f64, f64))>,
    seen: Option<deckcraft_engine::collab::Presence>,
}

/// `#RRGGBB` as a colour (anything else: a neutral blue).
fn color(s: &str) -> Color32 {
    let hex = s.strip_prefix('#').filter(|h| h.len() == 6);
    let parse = |i: usize| hex.and_then(|h| h.get(i..i + 2)).and_then(|p| u8::from_str_radix(p, 16).ok());
    match (parse(0), parse(2), parse(4)) {
        (Some(r), Some(g), Some(b)) => Color32::from_rgb(r, g, b),
        _ => Color32::from_rgb(0x0D, 0x99, 0xFF),
    }
}

/// Text that reads on `fill`.
fn text_on(fill: Color32) -> Color32 {
    let l = 0.299 * f32::from(fill.r()) + 0.587 * f32::from(fill.g()) + 0.114 * f32::from(fill.b());
    if l > 170.0 { Color32::from_rgb(0x1E, 0x1E, 0x1E) } else { Color32::WHITE }
}

/// A remote pointer: a notched dart pointing up-left from `tip` in the person's colour, edged in
/// white so it shows on any slide.
fn pointer(painter: &egui::Painter, tip: Pos2, fill: Color32) {
    let at = |x: f32, y: f32| tip + vec2(x, y);
    let (left, notch, right) = (at(3.5, 15.5), at(7.5, 8.5), at(15.5, 4.0));
    painter.add(Shape::convex_polygon(vec![tip, left, notch], fill, Stroke::NONE));
    painter.add(Shape::convex_polygon(vec![tip, notch, right], fill, Stroke::NONE));
    painter.add(Shape::closed_line(vec![tip, left, notch, right], Stroke::new(1.5, Color32::WHITE)));
}

/// A name tag in the person's colour, placed by `align` at `anchor`.
fn name_tag(painter: &egui::Painter, anchor: Pos2, align: Align2, name: &str, fill: Color32) {
    let galley = painter.layout_no_wrap(name.to_string(), FontId::proportional(11.0), text_on(fill));
    let r = align.anchor_size(anchor, galley.size() + vec2(10.0, 4.0));
    painter.rect_filled(r, CornerRadius::same(3), fill);
    painter.galley(r.min + vec2(5.0, 2.0), galley, text_on(fill));
}

/// `(paragraph, character)` kept inside `body`.
fn clamp(body: &deckcraft_model::text::TextBody, (p, c): (u32, u32)) -> (usize, usize) {
    let last = body.paragraphs.len().saturating_sub(1);
    let p = (p as usize).min(last);
    let len = body.paragraphs.get(p).map_or(0, |para| para.runs.iter().map(|r| r.text.chars().count()).sum());
    (p, (c as usize).min(len))
}

/// Hand the session where this app's pointer is over the slide and what part of it is in view.
pub(crate) fn track(app: &mut SlideApp, ui: &egui::Ui, space: &CanvasSpace) {
    if app.session.collab().is_none() {
        return;
    }
    let view = space.view;
    let at = ui.input(|i| i.pointer.hover_pos()).filter(|p| view.rect.contains(*p)).map(|p| view.to_doc(p)).map(|p| (p.x, p.y));
    app.session.collab_set_pointer(at);
    let (a, b) = (view.to_doc(view.rect.min), view.to_doc(view.rect.max));
    let shown = (a.x.min(b.x), a.y.min(b.y), (b.x - a.x).abs(), (b.y - a.y).abs());
    app.session.collab_set_view((shown.2 > 0.0 && shown.3 > 0.0).then_some(shown));
    // The link sends presence before this pass: one more frame takes a change out now rather
    // than whenever something else wakes the app.
    let here = app.session.collab_presence();
    if here != app.follow.seen {
        app.follow.seen = here;
        ui.ctx().request_repaint();
    }
}

/// Show the followed person's view: their slide is the engine's to go to; this fits the part they
/// see in the canvas, once each time it changes.
pub(crate) fn follow_view(app: &mut SlideApp, ppp: f32, hundred: f64) {
    let following = app.session.collab_following();
    let (Some(who), Some(v)) = (following, app.session.collab_follow_view()) else {
        if following.is_none() {
            app.follow.applied = None;
        }
        return;
    };
    let rect = app.canvas_view.rect;
    if app.follow.applied == Some((who, v)) || !rect.is_positive() {
        return;
    }
    app.follow.applied = Some((who, v));
    let (x, y, w, h) = v;
    let fit = (f64::from(rect.width()) / w).min(f64::from(rect.height()) / h);
    if !fit.is_finite() || fit <= 0.0 {
        return;
    }
    app.canvas_view.center = Point::new(x + w / 2.0, y + h / 2.0);
    app.canvas_view.zoom = fit;
    app.ui.zoom = Some((zoom::device(&app.canvas_view, ppp) / hundred) as f32);
}

/// Stop following (Escape, or zooming yourself).
pub(crate) fn stop_following(app: &mut SlideApp) {
    if app.session.collab_following().is_some() {
        let _ = app.session.execute("collab.follow", &serde_json::json!({}));
        app.follow.applied = None;
    }
}

/// Draw the others on the slide shown.
pub(crate) fn show(app: &SlideApp, ui: &egui::Ui, space: &CanvasSpace) {
    let Some(live) = app.session.collab() else { return };
    if live.presence.is_empty() || !app.session.collab_in_front() {
        return;
    }
    let Some(st) = app.session.active() else { return };
    let Some(shown) = st.doc.slides.get(st.selection.slide).map(|s| s.id.0) else { return };
    let painter = ui.painter_at(space.view.rect);
    let view = space.view;
    let to_screen = |p: deckcraft_geom::Point| view.to_screen(Point::new(p.x, p.y));
    let mut pointers = vec![];
    for (id, p) in &live.presence {
        let Some(person) = live.people.iter().find(|x| x.id == *id) else { continue };
        if p.slide != Some(shown) {
            continue;
        }
        let fill = color(&person.color);
        let mut tagged = false;
        for sid in p.selection.iter().take(MAX_OUTLINES) {
            let Some(sh) = st.shape(ShapeId(*sid)) else { continue };
            let x = deckcraft_engine::cmd::xfrm_of(&st.doc, &st.selection, sh);
            let a = x.affine();
            let corners: Vec<Pos2> = [(0.0, 0.0), (x.w, 0.0), (x.w, x.h), (0.0, x.h)]
                .into_iter()
                .map(|(cx, cy)| to_screen(a * deckcraft_geom::Point::new(cx, cy)))
                .collect();
            painter.add(Shape::closed_line(corners.clone(), Stroke::new(2.0, fill)));
            if !tagged && let Some(top) = corners.iter().copied().min_by(|l, r| l.y.total_cmp(&r.y)) {
                name_tag(&painter, top - vec2(0.0, 2.0), Align2::LEFT_BOTTOM, &person.name, fill);
                tagged = true;
            }
        }
        if let Some(t) = &p.text {
            caret(&painter, st, t, fill, &person.name, &to_screen);
        }
        if let Some((x, y)) = p.pointer {
            pointers.push((view.to_screen(Point::new(x, y)), fill, person.name.clone()));
        }
    }
    // Pointers over everything else.
    for (tip, fill, name) in pointers {
        pointer(&painter, tip, fill);
        name_tag(&painter, tip + vec2(12.0, 16.0), Align2::LEFT_TOP, &name, fill);
    }
    if let Some(person) = app.session.collab_following().and_then(|id| live.people.iter().find(|p| p.id == id)) {
        let fill = color(&person.color);
        let r: Rect = space.view.rect.shrink(1.5);
        painter.rect_stroke(r, CornerRadius::ZERO, Stroke::new(3.0, fill), egui::StrokeKind::Inside);
        name_tag(&painter, r.center_top() + vec2(0.0, 6.0), Align2::CENTER_TOP, &format!("Following {}", person.name), fill);
    }
}

/// Someone's text caret (and the text they selected) in their colour, their name above it.
fn caret(
    painter: &egui::Painter,
    st: &deckcraft_engine::DocState,
    t: &deckcraft_engine::collab::EditingText,
    fill: Color32,
    name: &str,
    to_screen: &dyn Fn(deckcraft_geom::Point) -> Pos2,
) {
    let Some(sh) = st.shape(ShapeId(t.shape)) else { return };
    let cell = t.cell.map(|(r, c)| (r as usize, c as usize));
    // Their caret counts characters of their copy: kept inside this one's text.
    let body = match (cell, &sh.kind) {
        (Some((r, c)), deckcraft_model::ShapeKind::Table(table)) => table.cell(r, c).map(|x| x.text.clone()),
        (Some(_), _) => None,
        (None, _) => Some(sh.text.clone().unwrap_or_default()),
    };
    let Some(body) = body else { return };
    let sel = TextSel { shape: sh.id, anchor: clamp(&body, t.anchor), caret: clamp(&body, t.caret), cell, notes: false, line_end: None };
    if sel.is_range()
        && let Some((layout, transform)) = deckcraft_engine::cmd::text::text_frame(st, &sel)
    {
        let (a, b) = sel.ordered();
        let tint = fill.gamma_multiply(0.3);
        for r in layout.selection_rects(deckcraft_text::Pos { para: a.0, ch: a.1 }, deckcraft_text::Pos { para: b.0, ch: b.1 }) {
            let quad: Vec<Pos2> = [(r.x0, r.y0), (r.x1, r.y0), (r.x1, r.y1), (r.x0, r.y1)]
                .into_iter()
                .map(|(x, y)| to_screen(transform * deckcraft_geom::Point::new(x, y)))
                .collect();
            painter.add(Shape::convex_polygon(quad, tint, Stroke::NONE));
        }
    }
    let Some((top, bottom)) = deckcraft_engine::cmd::text::caret_line(st, &sel) else { return };
    let (top, bottom) = (to_screen(top), to_screen(bottom));
    painter.line_segment([top, bottom], Stroke::new(2.0, fill));
    name_tag(painter, top - vec2(0.0, 1.0), Align2::LEFT_BOTTOM, name, fill);
}
