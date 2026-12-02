//! Inspection for agents: the deck, slides and shapes as JSON (verify work without screenshots).

use deckcraft_model::resolve::{self, Ctx};
use deckcraft_model::text::Hyperlink;
use deckcraft_model::{Shape, ShapeKind};
use serde_json::{Value, json};

use super::{CommandSpec, always, bad, cmd, has_doc, id_param, opt_usize_param, str_param, usize_param, xfrm_of};
use crate::{Result, Session};

pub fn specs() -> Vec<CommandSpec> {
    vec![
        cmd!(query "document.inspect", "Inspect Presentation", [], None, "{} → slides with titles, layouts, shape counts; selection; size; theme, its fonts and its colours (themeColors, in slot order)", has_doc, document),
        cmd!(query "slide.inspect", "Inspect Slide", [], None, "{index?} → the slide's shapes with ids, kinds, boxes, text (and `overflow`: points its words run past the box), fills, a picture's `crop` [left, top, right, bottom] when it has one, animations, transition, notes (text, and notesBody with its formatting), tags", has_doc, slide),
        cmd!(query "slide.actions", "Inspect Slide Actions", [], None, "{index?} → {index, slideId, actions: [{owner, event, type, target, hyperlink}]}; lists shape click/hover actions and text-run links/hover actions (including table cells) without executing them", has_doc, actions),
        cmd!(query "shape.inspect", "Inspect Shape", [], None, "{id} → full shape JSON plus its effective box, its tags as {name: value}, and for a picture `picture` {brightness, contrast, sharpness, saturation, grayscale, recolor, transparentColor, transparency, crop, artistic, style} or for a table `table` {style, headerRow, totalRow, bandedRows, firstColumn, lastColumn, bandedColumns}", has_doc, shape),
        cmd!(query "commands.list", "List Commands", [], None, "{filter?: substring} → [{id, label, params, enabled}]", always, commands),
    ]
}

fn document(s: &mut Session, _p: &Value) -> Result<Value> {
    let st = s.doc()?;
    let d = &st.doc;
    let slides: Vec<Value> = d
        .slides
        .iter()
        .enumerate()
        .map(|(i, sl)| {
            let layout = d.layout(sl.layout).map(|(_, l)| l.name.clone()).unwrap_or_default();
            json!({"index": i, "id": sl.id, "title": sl.title(), "layout": layout, "shapes": sl.shapes.len(), "hidden": sl.hidden, "transition": sl.transition.as_ref().map(|t| t.kind.clone()), "animations": sl.animations.len(), "notes": sl.notes_text()})
        })
        .collect();
    let m = d.masters.first();
    Ok(json!({
        "title": st.title(),
        "path": st.path,
        "dirty": st.is_dirty(),
        "slideSize": [d.slide_size.width, d.slide_size.height],
        "slides": slides,
        "sections": d.sections.iter().map(|x| json!({"name": x.name, "slides": x.slides.len()})).collect::<Vec<_>>(),
        "theme": m.map(|m| m.theme.name.clone()),
        "fonts": m.map(|m| json!({"major": m.theme.fonts.major.latin, "minor": m.theme.fonts.minor.latin})),
        // The theme's colours in their slots' order (dk1, lt1, dk2, lt2, accent1–6, hlink, folHlink), custom ones too.
        "themeColors": m.map(|m| m.theme.colors.colors.iter().map(|c| format!("#{}", c.hex())).collect::<Vec<_>>()),
        "layouts": m.map(|m| m.layouts.iter().map(|l| json!({"id": l.id, "name": l.name})).collect::<Vec<_>>()),
        "selection": serde_json::to_value(&st.selection).unwrap_or_default(),
        "media": d.media.iter().map(|x| json!({"id": x.id, "name": x.name, "type": x.content_type, "bytes": x.data.len()})).collect::<Vec<_>>(),
        "undo": st.history.undo.last().map(|e| e.label.clone()),
        "redo": st.history.redo.last().map(|e| e.label.clone()),
    }))
}

pub fn shape_summary(ctx: Option<&Ctx>, sh: &Shape, depth: usize) -> Value {
    let x = ctx.map(|c| resolve::xfrm(c, sh)).or(sh.xfrm).unwrap_or_default();
    let fill = ctx.map(|c| {
        let (f, ph) = resolve::fill(c, sh);
        match f {
            Some(deckcraft_model::Fill::Solid { color }) => json!(format!("#{}", c.color(&color, ph).hex())),
            Some(deckcraft_model::Fill::None) | None => json!("none"),
            Some(other) => json!(serde_json::to_value(&other).ok().and_then(|v| v.get("kind").cloned()).unwrap_or_default()),
        }
    });
    let mut v = json!({
        "id": sh.id,
        "name": sh.name,
        "kind": sh.kind_name(),
        "box": [round(x.x), round(x.y), round(x.w), round(x.h)],
        "rotation": x.rot,
    });
    if let Some(o) = v.as_object_mut() {
        if let Some(p) = &sh.ph {
            o.insert("placeholder".into(), json!(p.kind.xml()));
        }
        if let Some(n) = sh.geom.preset_name()
            && matches!(sh.kind, ShapeKind::Shape | ShapeKind::Connector { .. })
        {
            o.insert("preset".into(), json!(n));
        }
        if let Some(t) = &sh.text
            && !t.is_empty()
        {
            o.insert("text".into(), json!(t.text()));
            if let Some(over) = ctx.and_then(|c| overflow(c, sh, t, x.w, x.h)) {
                o.insert("overflow".into(), json!(round(over)));
            }
        }
        if let Some(f) = fill {
            o.insert("fill".into(), f);
        }
        if sh.hidden {
            o.insert("hidden".into(), json!(true));
        }
        if sh.locked {
            o.insert("locked".into(), json!(true));
        }
        if !sh.descr.is_empty() {
            o.insert("altText".into(), json!(sh.descr));
        }
        if !sh.tags.is_empty() {
            o.insert("tags".into(), super::tags::tags_value(&sh.tags));
        }
        match &sh.kind {
            ShapeKind::Table(t) => {
                o.insert("table".into(), json!({"rows": t.n_rows(), "cols": t.n_cols(), "style": t.style, "cells": t.rows.iter().map(|r| r.cells.iter().map(|c| c.text.text()).collect::<Vec<_>>()).collect::<Vec<_>>()}));
            }
            ShapeKind::Chart(c) => {
                o.insert("chart".into(), json!({"type": c.kind.label(), "title": c.title, "categories": c.categories, "series": c.series.iter().map(|s| json!({"name": s.name, "values": s.values})).collect::<Vec<_>>()}));
            }
            ShapeKind::Group { children, .. } if depth < 8 => {
                o.insert("children".into(), Value::Array(children.iter().map(|c| shape_summary(None, c, depth + 1)).collect()));
            }
            ShapeKind::Picture { fill } if fill.crop.iter().any(|v| *v != 0.0) => {
                // [left, top, right, bottom], fractions of the picture cut off each side (negative: space added).
                o.insert("crop".into(), json!(fill.crop));
            }
            ShapeKind::Media(m) => {
                o.insert("media".into(), json!({"id": m.media, "video": m.video, "autoplay": m.autoplay, "loop": m.loop_play}));
            }
            _ => {}
        }
    }
    v
}

/// How far a shape's words run past the bottom of its box as they are drawn (points), when they
/// do by more than a point: a box that grows to its words never does, one that shrinks them may
/// still run over at its smallest.
fn overflow(ctx: &Ctx, sh: &Shape, body: &deckcraft_model::text::TextBody, w: f64, h: f64) -> Option<f64> {
    let bp = resolve::body(ctx, sh);
    if bp.autofit == Some(deckcraft_model::text::AutoFit::Shape) || !(w > 0.0 && h > 0.0) {
        return None;
    }
    let rect = deckcraft_render::shape_geometry(sh, w, h).text_rect;
    let opts = deckcraft_text::Opts { rect, fields: &deckcraft_text::NoFields, prompt_color: None, no_shrink: false };
    let l = deckcraft_text::layout(ctx, sh, body, &opts);
    let need = l.content_height + bp.inset_t.unwrap_or(3.6) + bp.inset_b.unwrap_or(3.6);
    let over = need - rect.height();
    (over.is_finite() && over > 1.0).then_some(over)
}

fn round(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn slide(s: &mut Session, p: &Value) -> Result<Value> {
    let st = s.doc()?;
    let i = usize_param(p, "index").unwrap_or(st.selection.slide);
    let sl = st.doc.slides.get(i).ok_or_else(|| bad("slide.inspect", format!("no slide {i}")))?;
    let ctx = Ctx::for_slide(&st.doc, sl);
    let shapes: Vec<Value> = sl.shapes.iter().map(|sh| shape_summary(ctx.as_ref(), sh, 0)).collect();
    let bg = ctx.as_ref().map(|c| match resolve::background(c, Some(sl)) {
        (deckcraft_model::Fill::Solid { color }, ph) => json!(format!("#{}", c.color(&color, ph).hex())),
        (f, _) => serde_json::to_value(&f).ok().and_then(|v| v.get("kind").cloned()).unwrap_or_default(),
    });
    Ok(json!({
        "index": i,
        "id": sl.id,
        "layout": st.doc.layout(sl.layout).map(|(_, l)| l.name.clone()),
        "title": sl.title(),
        "background": bg,
        "shapes": shapes,
        "transition": serde_json::to_value(&sl.transition).unwrap_or_default(),
        "animations": serde_json::to_value(&sl.animations).unwrap_or_default(),
        "notes": sl.notes_text(),
        "notesBody": sl.notes,
        "comments": sl.comments.len(),
        "hidden": sl.hidden,
        "tags": super::tags::tags_value(&sl.tags),
    }))
}

fn actions(s: &mut Session, p: &Value) -> Result<Value> {
    let st = s.doc()?;
    let i = opt_usize_param(p, "index", "slide.actions")?.unwrap_or(st.selection.slide);
    let sl = st.doc.slides.get(i).ok_or_else(|| bad("slide.actions", format!("no slide {i}")))?;
    let mut found = Vec::new();
    for sh in &sl.shapes {
        collect_actions(sh, &mut Vec::new(), &mut found);
    }
    Ok(json!({"index": i, "slideId": sl.id, "actions": found}))
}

fn collect_actions(sh: &Shape, path: &mut Vec<Value>, found: &mut Vec<Value>) {
    path.push(json!({"id": sh.id, "name": sh.name}));
    let owner = json!({"shapeId": sh.id, "shapeName": sh.name, "path": path});
    if let Some(link) = &sh.click {
        found.push(action_entry(owner.clone(), "click", link));
    }
    if let Some(link) = &sh.hover {
        found.push(action_entry(owner.clone(), "hover", link));
    }
    if let Some(text) = &sh.text {
        collect_text_actions(text, &owner, found);
    }
    if let ShapeKind::Table(table) = &sh.kind {
        for (row_index, row) in table.rows.iter().enumerate() {
            for (cell_index, cell) in row.cells.iter().enumerate() {
                let mut cell_owner = owner.clone();
                cell_owner["tableRowIndex"] = json!(row_index);
                cell_owner["tableCellIndex"] = json!(cell_index);
                collect_text_actions(&cell.text, &cell_owner, found);
            }
        }
    }
    if let ShapeKind::Group { children, .. } = &sh.kind {
        for child in children {
            collect_actions(child, path, found);
        }
    }
    path.pop();
}

fn collect_text_actions(text: &deckcraft_model::text::TextBody, owner: &Value, found: &mut Vec<Value>) {
    for (paragraph_index, paragraph) in text.paragraphs.iter().enumerate() {
        for (run_index, run) in paragraph.runs.iter().enumerate() {
            for (event, link) in [("textLink", run.props.link.as_ref()), ("textHover", run.props.hover.as_ref())] {
                if let Some(link) = link {
                    let mut text_owner = owner.clone();
                    text_owner["paragraphIndex"] = json!(paragraph_index);
                    text_owner["runIndex"] = json!(run_index);
                    text_owner["text"] = json!(run.content());
                    found.push(action_entry(text_owner, event, link));
                }
            }
        }
    }
}

fn action_entry(owner: Value, event: &str, link: &Hyperlink) -> Value {
    let action = serde_json::to_value(&link.action).unwrap_or_default();
    let kind = action.get("kind").cloned().unwrap_or(Value::Null);
    let target = ["url", "slide", "name", "path"].iter().find_map(|key| action.get(key).cloned()).unwrap_or(Value::Null);
    json!({"owner": owner, "event": event, "type": kind, "target": target, "hyperlink": link})
}

fn shape(s: &mut Session, p: &Value) -> Result<Value> {
    let st = s.doc()?;
    let id =
        id_param(p, "id", "shape.inspect")?.or_else(|| st.selection.shapes.first().copied()).ok_or_else(|| bad("shape.inspect", "missing `id`"))?;
    let sh = st.shape(id).ok_or_else(|| bad("shape.inspect", format!("no shape {id}")))?;
    let x = xfrm_of(&st.doc, &st.selection, sh);
    let mut out = json!({"shape": serde_json::to_value(sh).unwrap_or_default(), "box": x, "tags": super::tags::tags_value(&sh.tags)});
    if let Some(o) = out.as_object_mut() {
        match &sh.kind {
            ShapeKind::Picture { fill } => {
                o.insert("picture".into(), picture_state(sh, fill));
            }
            ShapeKind::Table(t) => {
                o.insert("table".into(), table_state(t));
            }
            _ => {}
        }
    }
    Ok(out)
}

/// A picture's corrections, colour, transparency, crop and style as Picture Format shows them, unset values
/// filled in with what they mean (no change).
fn picture_state(sh: &Shape, fill: &deckcraft_model::style::PictureFill) -> Value {
    let a = &fill.adjust;
    let [left, top, right, bottom] = fill.crop;
    json!({
        "brightness": a.brightness,
        "contrast": a.contrast,
        "sharpness": a.sharpen,
        "saturation": a.saturation.unwrap_or(1.0),
        "grayscale": a.grayscale,
        "recolor": super::recolor::preset_of(a),
        "transparentColor": a.clear_color.map(|c| format!("#{}", c.hex())),
        "transparency": 1.0 - fill.alpha.unwrap_or(1.0).clamp(0.0, 1.0),
        "crop": {"left": left, "top": top, "right": right, "bottom": bottom},
        "artistic": fill.artistic.as_ref().map(|x| x.effect.clone()),
        "style": super::picture_style::style_of(sh),
    })
}

/// A table's style and Table Style Options, by the names `table.style` and `table.options` take.
fn table_state(t: &deckcraft_model::Table) -> Value {
    json!({
        "style": t.style,
        "headerRow": t.first_row,
        "totalRow": t.last_row,
        "bandedRows": t.band_row,
        "firstColumn": t.first_col,
        "lastColumn": t.last_col,
        "bandedColumns": t.band_col,
    })
}

fn commands(s: &mut Session, p: &Value) -> Result<Value> {
    let f = str_param(p, "filter").unwrap_or("").to_ascii_lowercase();
    Ok(Value::Array(
        s.commands()
            .into_iter()
            .filter(|c| f.is_empty() || c.id.to_ascii_lowercase().contains(&f) || c.label.to_ascii_lowercase().contains(&f))
            .map(|c| serde_json::to_value(c).unwrap_or_default())
            .collect(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use deckcraft_geom::Xfrm;
    use deckcraft_model::table::Row;
    use deckcraft_model::text::{Action, Paragraph, Run, RunProps, TextBody};
    use deckcraft_model::{Cell, Shape, ShapeId, ShapeKind, Table};

    fn link(action: Action) -> Hyperlink {
        Hyperlink { action, tooltip: String::new(), highlight_click: false, sound: None, stop_sound: false, zoom_return: None }
    }

    #[test]
    fn slide_actions_lists_group_shape_and_text_actions() {
        let mut s = Session::with_new();
        let mut child = Shape { id: ShapeId(12), name: "Child".into(), ..Default::default() };
        child.click = Some(link(Action::NextSlide));
        child.hover = Some(link(Action::Url { url: "https://example.com/hover".into() }));
        let run_props = RunProps { link: Some(link(Action::Slide { slide: deckcraft_model::SlideId(7) })), ..Default::default() };
        let mut paragraph = Paragraph::new("linked");
        paragraph.runs = vec![Run::with("linked", run_props)];
        child.text = Some(TextBody { paragraphs: vec![paragraph], ..Default::default() });
        let group = Shape {
            id: ShapeId(11),
            name: "Group".into(),
            kind: ShapeKind::Group { children: vec![child], child: Xfrm::default() },
            ..Default::default()
        };
        let st = s.doc_mut().unwrap();
        let slide_index = st.selection.slide;
        let presentation = std::sync::Arc::make_mut(&mut st.doc);
        std::sync::Arc::make_mut(&mut presentation.slides[slide_index]).shapes = vec![group];

        let v = s.execute("slide.actions", &json!({})).unwrap();
        let actions = v["actions"].as_array().unwrap();
        assert_eq!(actions.len(), 3, "{v}");
        assert_eq!(actions[0]["event"], "click");
        assert_eq!(actions[0]["type"], "nextSlide");
        assert_eq!(actions[0]["owner"]["path"][0]["name"], "Group");
        assert_eq!(actions[0]["owner"]["path"][1]["id"], 12);
        assert_eq!(actions[1]["event"], "hover");
        assert_eq!(actions[1]["target"], "https://example.com/hover");
        assert_eq!(actions[2]["event"], "textLink");
        assert_eq!(actions[2]["owner"]["runIndex"], 0);
        assert_eq!(actions[2]["target"], 7);

        let cell_props = RunProps { hover: Some(link(Action::Url { url: "https://example.com/cell".into() })), ..Default::default() };
        let mut cell_text = TextBody::from_text("cell link");
        cell_text.paragraphs[0].runs = vec![Run::with("cell link", cell_props)];
        let table =
            Table { rows: vec![Row { cells: vec![Cell { text: cell_text, ..Default::default() }], ..Default::default() }], ..Default::default() };
        let table_shape = Shape { id: ShapeId(13), name: "Table".into(), kind: ShapeKind::Table(table), ..Default::default() };
        let st = s.doc_mut().unwrap();
        let presentation = std::sync::Arc::make_mut(&mut st.doc);
        std::sync::Arc::make_mut(&mut presentation.slides[slide_index]).shapes.push(table_shape);
        let v = s.execute("slide.actions", &json!({})).unwrap();
        let table_action = v["actions"].as_array().unwrap().last().cloned().unwrap();
        assert_eq!(table_action["event"], "textHover");
        assert_eq!(table_action["owner"]["tableRowIndex"], 0);
        assert_eq!(table_action["owner"]["tableCellIndex"], 0);
        assert_eq!(table_action["target"], "https://example.com/cell");
    }

    #[test]
    fn slide_inspect_says_how_far_words_run_past_their_box() {
        let mut s = Session::with_new();
        let words = "A line of words that goes on. ".repeat(40);
        let id = s.execute("shape.insert", &json!({"preset": "rect", "rect": [100.0, 100.0, 200.0, 40.0], "text": words})).unwrap()["id"].clone();
        s.execute("format.autofit", &json!({"mode": "none"})).unwrap();
        let find = |s: &mut Session| {
            let v = s.execute("slide.inspect", &json!({})).unwrap();
            v["shapes"].as_array().unwrap().iter().find(|x| x["id"] == id).cloned().unwrap()
        };
        let over = find(&mut s)["overflow"].as_f64().unwrap_or(0.0);
        assert!(over > 100.0, "{over}");
        // A box that grows to its words never runs over; nor does one with few words.
        s.execute("format.autofit", &json!({"mode": "resize"})).unwrap();
        assert!(find(&mut s).get("overflow").is_none());
        let short =
            s.execute("shape.insert", &json!({"preset": "rect", "rect": [400.0, 100.0, 200.0, 80.0], "text": "Short"})).unwrap()["id"].clone();
        let v = s.execute("slide.inspect", &json!({})).unwrap();
        assert!(v["shapes"].as_array().unwrap().iter().find(|x| x["id"] == short).unwrap().get("overflow").is_none());
    }

    #[test]
    fn slide_actions_returns_empty_array_for_slide_without_actions() {
        let mut s = Session::with_new();
        let v = s.execute("slide.actions", &json!({})).unwrap();
        assert_eq!(v["actions"], json!([]));
    }

    #[test]
    fn slide_actions_refuses_a_bad_index_instead_of_using_the_selection() {
        let mut s = Session::with_new();
        for index in [json!(-1), json!("0"), json!(1.5)] {
            assert!(s.execute("slide.actions", &json!({"index": index})).is_err(), "{index}");
        }
    }

    /// 1×1 PNG.
    const PNG: &[u8] = &[
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00,
        0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0xf8, 0xcf,
        0xc0, 0xf0, 0x1f, 0x00, 0x05, 0x00, 0x01, 0xff, 0x89, 0x99, 0x3d, 0x1d, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60,
        0x82,
    ];

    #[test]
    fn shape_inspect_names_each_recolor_preset_and_picture_style_it_applied() {
        let mut s = Session::with_new();
        let data = super::super::base64_encode(PNG);
        let id = s.execute("insert.picture", &json!({"data": data, "name": "a.png", "rect": [100.0, 100.0, 200.0, 150.0]})).unwrap()["id"].clone();
        let picture = |s: &mut Session| s.execute("shape.inspect", &json!({"id": id})).unwrap()["picture"].clone();
        let plain = picture(&mut s);
        assert_eq!((plain["recolor"].clone(), plain["style"].clone(), plain["saturation"].clone()), (json!("none"), Value::Null, json!(1.0)));
        s.execute("picture.adjust", &json!({"ids": [id], "brightness": 0.2, "transparency": 0.25})).unwrap();
        for preset in super::super::recolor::presets().into_iter().map(|(id, _)| id) {
            s.execute("picture.recolor", &json!({"ids": [id], "preset": preset})).unwrap();
            assert_eq!(picture(&mut s)["recolor"], json!(preset));
        }
        for (style, _) in super::super::picture_style::STYLES {
            s.execute("picture.style", &json!({"ids": [id], "style": style})).unwrap();
            assert_eq!(picture(&mut s)["style"], json!(style));
        }
        let last = picture(&mut s);
        assert!((last["transparency"].as_f64().unwrap() - 0.25).abs() < 1e-9, "{last}");
    }

    #[test]
    fn shape_inspect_gives_a_tables_style_options_by_their_command_names() {
        let mut s = Session::with_new();
        let id = s.execute("insert.table", &json!({"rows": 3, "cols": 3})).unwrap()["id"].clone();
        s.execute("table.options", &json!({"id": id, "headerRow": false, "bandedColumns": true})).unwrap();
        s.execute("table.style", &json!({"id": id, "style": "light1-accent2"})).unwrap();
        let table = s.execute("shape.inspect", &json!({"id": id})).unwrap()["table"].clone();
        assert_eq!((table["headerRow"].clone(), table["bandedColumns"].clone()), (json!(false), json!(true)));
        assert_eq!(table["style"], "light1-accent2");
    }
}
