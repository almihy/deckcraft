use super::{
    Bullet, Effects, Fill, Line, ParaProps, Result, RunProps, Session, Shape, Strike, Value, bad, base64_decode, bool_or, current_para, current_run,
    ed, edit_shapes, format_run, has_text_or_shapes, ids_param, json, ok, resolve, str_param,
};

/// Formatting picked up by the Format Painter.
#[derive(Clone, Debug, Default)]
pub struct Painted {
    pub run: Option<RunProps>,
    pub para: Option<ParaProps>,
    pub fill: Option<Fill>,
    pub line: Option<Line>,
    pub effects: Option<Effects>,
    pub style: Option<deckcraft_model::ShapeStyle>,
}

/// Keeps disarming available when the source selection has gone away.
pub(super) fn painter_enabled(s: &Session) -> std::result::Result<(), String> {
    if s.painter.is_some() { Ok(()) } else { has_text_or_shapes(s) }
}

pub(super) fn painter_pick(s: &mut Session, p: &Value) -> Result<Value> {
    if p.get("on").and_then(Value::as_bool) == Some(false) {
        s.painter = None;
        return Ok(json!({"armed": false}));
    }
    has_text_or_shapes(s).map_err(|why| bad("format.painter", why))?;
    let st = s.doc()?;
    let mut painted = Painted::default();
    if let Some(t) = &st.selection.text {
        if let Some(b) = crate::cmd::text::body_of(st, t) {
            let a = t.ordered().0;
            painted.run = Some(ed::props_at(b, (a.0, a.1 + 1)));
            painted.para = b.paragraphs.get(a.0).map(|x| x.props.clone());
        }
    } else if let Some(sh) = st.selected_shapes().first() {
        painted.fill = sh.fill.clone();
        painted.line = sh.line.clone();
        painted.effects = sh.effects.clone();
        painted.style = sh.style.clone();
        painted.run = sh.text.as_ref().and_then(|t| t.paragraphs.first()).and_then(|p| p.runs.first()).map(|r| r.props.clone());
    }
    s.painter = Some((painted, bool_or(p, "sticky", false)));
    Ok(json!({"armed": true}))
}

pub(crate) fn apply_painted(sh: &mut Shape, p: &Painted) {
    if p.fill.is_some() || p.style.is_some() {
        sh.fill.clone_from(&p.fill);
        sh.line.clone_from(&p.line);
        sh.effects.clone_from(&p.effects);
        sh.style.clone_from(&p.style);
    }
    if let (Some(r), Some(t)) = (&p.run, sh.text.as_mut()) {
        ed::format_all(t, &|rp| *rp = r.clone());
    }
}

/// The paragraphs the text selection covers whole: it starts at or before their start and
/// reaches their end. A paragraph the selection only touches the start of (it ends at offset
/// 0, as after a triple-click) is not covered.
fn covered_paragraphs(s: &Session) -> Vec<usize> {
    let Ok(st) = s.doc() else { return vec![] };
    let Some(t) = &st.selection.text else { return vec![] };
    let Some(body) = crate::cmd::text::body_of(st, t) else { return vec![] };
    let (a, b) = t.ordered();
    // A hostile selection can point past the body: walk only the paragraphs it has.
    (a.0..=b.0.min(body.paragraphs.len().saturating_sub(1)))
        .filter(|&pi| {
            let Some(para) = body.paragraphs.get(pi) else { return false };
            let starts = pi > a.0 || a.1 == 0;
            let ends = if pi < b.0 {
                true
            } else if b.0 > a.0 && b.1 == 0 {
                false
            } else {
                b.1 >= para.char_len()
            };
            starts && ends
        })
        .collect()
}

pub(super) fn painter_apply(s: &mut Session, p: &Value) -> Result<Value> {
    let Some((painted, sticky)) = s.painter.clone() else { return Err(bad("format.painterApply", "pick formatting with the Format Painter first")) };
    if !sticky {
        s.painter = None;
    }
    if s.doc()?.selection.text.as_ref().is_some_and(|t| t.is_range()) && ids_param(p, "ids").is_none() {
        if let Some(r) = painted.run.clone() {
            format_run(s, &move |rp| *rp = r.clone())?;
        }
        // Paragraph formatting (bullets, alignment, spacing) goes only onto paragraphs the
        // selection covers whole; painting part of a bulleted line changes just its text.
        let covered = covered_paragraphs(s);
        if let (Some(pp), false) = (painted.para.clone(), covered.is_empty()) {
            crate::cmd::text::edit_text(s, |body, _| {
                for &pi in &covered {
                    if let Some(para) = body.paragraphs.get_mut(pi) {
                        para.props = pp.clone();
                    }
                }
            })?;
        }
        return ok();
    }
    edit_shapes(s, p, "format.painterApply", |sh| {
        apply_painted(sh, &painted);
        Ok(())
    })
}

pub(super) fn state(s: &mut Session, _p: &Value) -> Result<Value> {
    let r = current_run(s);
    let pp = current_para(s);
    let st = s.doc()?;
    let family = crate::cmd::text::ctx_for(&st.doc, &st.selection).map(|c| resolve::font_family(&c, &r)).unwrap_or_default();
    let text = text_state(st, &r);
    Ok(json!({
        "font": family,
        "fontRef": r.font,
        "size": r.size,
        "bold": r.bold.unwrap_or(false),
        "italic": r.italic.unwrap_or(false),
        "underline": r.underline.as_deref().is_some_and(|u| u != "none"),
        "strike": r.strike.is_some_and(|x| x != Strike::None),
        "superscript": r.baseline.unwrap_or(0.0) > 0.0,
        "subscript": r.baseline.unwrap_or(0.0) < 0.0,
        "align": pp.align.map(|a| a.xml()),
        "bullets": matches!(pp.bullet, Some(Bullet::Char { .. })),
        "numbering": matches!(pp.bullet, Some(Bullet::AutoNum { .. })),
        "lang": r.lang,
        "lineSpacing": serde_json::to_value(pp.line_spacing).unwrap_or_default(),
        "painter": s.painter.is_some(),
        "color": text.as_ref().map(|t| t.color.clone()),
        "highlight": text.as_ref().map(|t| t.highlight.clone()),
        "characterSpacing": text.as_ref().map(|_| r.spacing.unwrap_or(0.0)),
        "caps": text.as_ref().map(|_| serde_json::to_value(r.caps.unwrap_or(deckcraft_model::text::Caps::None)).unwrap_or_default()),
        "spaceBefore": text.as_ref().map(|_| serde_json::to_value(pp.space_before).unwrap_or_default()),
        "spaceAfter": text.as_ref().map(|_| serde_json::to_value(pp.space_after).unwrap_or_default()),
        "bullet": text.as_ref().map(|_| bullet_state(pp.bullet.as_ref())),
        "level": text.as_ref().map(|t| t.level),
        "indentLeft": text.as_ref().map(|_| pp.margin_left.unwrap_or(0.0)),
        "firstLineIndent": text.as_ref().map(|_| pp.indent.unwrap_or(0.0)),
        "anchor": text.as_ref().map(|t| t.anchor),
        "autofit": text.as_ref().map(|t| t.autofit),
    }))
}

/// What `format.state` reads from the text body itself, resolved through the shape, its layout and master.
struct TextState {
    color: Value,
    highlight: Value,
    level: u8,
    anchor: &'static str,
    /// `none`, `shrink` or `resize` as `format.autofit` takes them; null in a table cell, which has none.
    autofit: Option<&'static str>,
}

/// The text the selection formats: the caret's paragraph, else the first paragraph of the first selected shape.
/// `None` with no text to format (no selection, or a shape such as a picture with no text body).
fn text_state(st: &crate::DocState, r: &RunProps) -> Option<TextState> {
    let ctx = crate::cmd::text::ctx_for(&st.doc, &st.selection)?;
    let (shape, para, cell) = match &st.selection.text {
        Some(t) => {
            let body = crate::cmd::text::body_of(st, t)?;
            (st.shape(t.shape)?, body.paragraphs.get(t.caret.0)?, t.cell)
        }
        None => {
            let sh = *st.selected_shapes().first()?;
            (sh, sh.text.as_ref()?.paragraphs.first()?, None)
        }
    };
    let rgba = resolve::text_color(&ctx, r);
    let color = if rgba.a == 0 { json!("none") } else { json!(format!("#{}", rgba.hex())) };
    let highlight = r.highlight.as_ref().map_or(Value::Null, |c| json!(format!("#{}", ctx.color(c, None).hex())));
    let (anchor, autofit) = match (cell, &shape.kind) {
        (Some((row, col)), deckcraft_model::ShapeKind::Table(table)) => {
            (table.cell(row, col).and_then(|c| c.anchor).unwrap_or(deckcraft_model::text::Anchor::Top), None)
        }
        _ => {
            let body = resolve::body(&ctx, shape);
            let autofit = match body.autofit {
                Some(deckcraft_model::text::AutoFit::Shrink { .. }) => "shrink",
                Some(deckcraft_model::text::AutoFit::Shape) => "resize",
                _ => "none",
            };
            (body.anchor.unwrap_or(deckcraft_model::text::Anchor::Top), Some(autofit))
        }
    };
    use deckcraft_model::text::Anchor;
    // The names `format.anchor` takes.
    let anchor = match anchor {
        Anchor::Top => "top",
        Anchor::Middle => "middle",
        Anchor::Bottom => "bottom",
        Anchor::Justified => "justified",
        Anchor::Distributed => "distributed",
    };
    Some(TextState { color, highlight, level: para.level, anchor, autofit })
}

/// The paragraph's bullet: `{type: none}`, `{type: char, char}`, `{type: number, scheme, startAt}` or `{type: picture}`.
fn bullet_state(bullet: Option<&Bullet>) -> Value {
    match bullet {
        Some(Bullet::Char { char }) => json!({"type": "char", "char": char}),
        Some(Bullet::AutoNum { scheme, start_at }) => json!({"type": "number", "scheme": scheme, "startAt": start_at}),
        Some(Bullet::Picture { .. }) => json!({"type": "picture"}),
        Some(Bullet::None) | None => json!({"type": "none"}),
    }
}

/// Registers font bytes through the catalogue adapter shared by rendering and the picker.
pub(super) fn font_add(_s: &mut Session, p: &Value) -> Result<Value> {
    let data = str_param(p, "data").and_then(base64_decode).ok_or_else(|| bad("font.add", "missing or invalid base64 `data`"))?;
    if data.len() > 64 << 20 {
        return Err(bad("font.add", "font file larger than 64 MB"));
    }
    let faces = deckcraft_fonts::FontDb::global().add_font(data);
    if faces == 0 {
        return Err(bad("font.add", "not a font DeckCraft can read (or already added)"));
    }
    Ok(json!({"faces": faces}))
}

/// Refreshes installed fonts through the catalogue adapter shared by rendering and the picker.
pub(super) fn font_rescan(_s: &mut Session, _p: &Value) -> Result<Value> {
    let db = deckcraft_fonts::FontDb::global();
    let faces = db.load_system_fonts();
    Ok(json!({"faces": faces, "families": db.families().len()}))
}
