//! DeckCraft's reader for the browser: a PowerPoint file (.pptx, .potx, .ppsx) drawn as a PDF, with no window, for a page to
//! show it as it shows any PDF (Arqiflow's Files). The web build embeds only Inter (crates/fonts/build.rs): a deck is opened,
//! asked which faces it wants ([`Deck::wanted`]), given those the page has ([`add_font`]), then drawn ([`Deck::pdf`]).

use std::collections::HashSet;

use deckcraft_fonts::FontDb;
use deckcraft_model::resolve::{self, Ctx};
use deckcraft_model::text::{Bullet, TextBody};
use deckcraft_model::{Presentation, Shape, ShapeKind};
use wasm_bindgen::prelude::*;

/// A font file (TTF, OTF or TTC) for the decks drawn after: the number of faces added (0 for one already there).
#[wasm_bindgen]
pub fn add_font(bytes: Vec<u8>) -> usize {
    FontDb::global().add_font(bytes)
}

/// A deck, opened.
#[wasm_bindgen]
pub struct Deck {
    deck: Presentation,
}

#[wasm_bindgen]
impl Deck {
    /// The deck in `bytes`; the faces embedded in it are added at once.
    #[wasm_bindgen(constructor)]
    pub fn open(bytes: &[u8]) -> Result<Deck, JsError> {
        let deck = deckcraft_pptx::import(bytes).map_err(|e| JsError::new(&e.to_string()))?;
        install_embedded_fonts(&deck);
        Ok(Deck { deck })
    }

    /// What it wants to be drawn in its own faces, as JSON: `families`, each family its text is in with the open faces that
    /// stand in for it, in order (`[["Calibri", "Carlito", "Liberation Sans", …]]`), those not here yet only; and the scripts
    /// beyond Latin its text is in (`scripts`: "arab", "hebr").
    pub fn wanted(&self) -> String {
        let db = FontDb::global();
        let families: Vec<Vec<String>> = used_fonts(&self.deck)
            .into_iter()
            .filter(|f| !f.starts_with('.') && !db.has_family(f))
            .map(|f| {
                let mut chain = vec![f.clone()];
                chain.extend(deckcraft_fonts::substitutes(&f).iter().map(|s| (*s).to_string()));
                chain
            })
            .collect();
        let mut arab = false;
        let mut hebr = false;
        for c in deck_text(&self.deck).chars() {
            arab |= matches!(c, '\u{0600}'..='\u{06FF}' | '\u{0750}'..='\u{077F}' | '\u{08A0}'..='\u{08FF}' | '\u{FB50}'..='\u{FDFF}' | '\u{FE70}'..='\u{FEFF}');
            hebr |= matches!(c, '\u{0590}'..='\u{05FF}' | '\u{FB1D}'..='\u{FB4F}');
        }
        let scripts: Vec<&str> = [("arab", arab), ("hebr", hebr)].into_iter().filter(|(_, on)| *on).map(|(s, _)| s).collect();
        format!(
            "{{\"families\":{},\"scripts\":{}}}",
            json_list(families.iter().map(|chain| json_list(chain.iter().map(|s| json_str(s))))),
            json_list(scripts.iter().map(|s| json_str(s)))
        )
    }

    /// How many slides it has.
    pub fn slides(&self) -> usize {
        self.deck.slides.len()
    }

    /// Its slides as a PDF (hidden slides left out, as a slide show does), each slide's artwork drawn at `dpi` dots to the
    /// inch under its text, which stays selectable.
    pub fn pdf(&self, dpi: f64) -> Result<Vec<u8>, JsError> {
        let opts = deckcraft_pdf::PdfOptions { dpi, ..Default::default() };
        deckcraft_pdf::export(&self.deck, &opts).map_err(|e| JsError::new(&e.to_string()))
    }
}

fn json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn json_list(items: impl Iterator<Item = String>) -> String {
    format!("[{}]", items.collect::<Vec<_>>().join(","))
}

/// Each face embedded in the deck, added to the font database (as the editor does: crates/engine/src/fonts.rs).
fn install_embedded_fonts(p: &Presentation) {
    let db = FontDb::global();
    let mut seen = HashSet::new();
    for font in &p.embedded_fonts {
        for id in font.faces().into_iter().flatten() {
            if !seen.insert(id) {
                continue;
            }
            let Some(item) = p.media(id) else { continue };
            let Some(sfnt) = deckcraft_fonts::embedded_sfnt(&item.data) else { continue };
            db.add_font(sfnt.to_vec());
        }
    }
}

/// The families the slides' text runs and bullets are drawn in, theme fonts resolved (crates/engine/src/fonts.rs used_fonts).
fn used_fonts(p: &Presentation) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut add = |f: String| {
        let f = f.trim().to_string();
        if !f.is_empty() && seen.insert(f.to_ascii_lowercase()) {
            out.push(f);
        }
    };
    for slide in &p.slides {
        let Some(ctx) = Ctx::for_slide(p, slide) else { continue };
        deckcraft_model::walk(&slide.shapes, &mut |s, _| {
            if let Some(body) = &s.text {
                body_fonts(&ctx, s, body, &mut add);
            }
            if let ShapeKind::Table(t) = &s.kind {
                for cell in t.rows.iter().flat_map(|r| &r.cells) {
                    body_fonts(&ctx, s, &cell.text, &mut add);
                }
            }
        });
    }
    out
}

fn body_fonts(ctx: &Ctx, s: &Shape, body: &TextBody, add: &mut dyn FnMut(String)) {
    for para in &body.paragraphs {
        if !para.runs.iter().any(|r| !r.text.trim().is_empty()) {
            continue;
        }
        for run in para.runs.iter().filter(|r| !r.text.trim().is_empty()) {
            let r = resolve::run(ctx, s, para, &run.props);
            add(resolve::font_family(ctx, &r));
        }
        let pp = resolve::para(ctx, s, para);
        if matches!(pp.bullet, Some(Bullet::Char { .. }))
            && let Some(f) = pp.bullet_font.as_deref()
        {
            add(ctx.master.theme.font(f));
        }
    }
}

/// All the text on the slides (shapes and tables), to tell its scripts.
fn deck_text(p: &Presentation) -> String {
    let mut out = String::new();
    let mut body_text = |body: &TextBody| {
        for para in &body.paragraphs {
            for run in &para.runs {
                out.push_str(&run.text);
            }
        }
    };
    for slide in &p.slides {
        deckcraft_model::walk(&slide.shapes, &mut |s, _| {
            if let Some(body) = &s.text {
                body_text(body);
            }
            if let ShapeKind::Table(t) = &s.kind {
                for cell in t.rows.iter().flat_map(|r| &r.cells) {
                    body_text(&cell.text);
                }
            }
        });
    }
    out
}
