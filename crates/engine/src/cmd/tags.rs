//! Add-in tags: the name/value pairs a shape or slide carries for an add-in or a host page
//! (`p:custDataLst` in .pptx, kept in .deckcraft), read and written by command.

use std::sync::Arc;

use deckcraft_model::ShapeId;
use serde_json::{Map, Value, json};

use super::{CommandSpec, bad, cmd, current_shapes, has_selection, has_slide, opt_usize_param, targets};
use crate::{Result, Session};

pub fn specs() -> Vec<CommandSpec> {
    vec![
        cmd!(
            "shape.tags",
            "Shape Tags",
            [],
            None,
            "{ids?, id?, set?: {name: value}, remove?: [name]} → {tags: {name: value} of the first shape, shapes: [{id, tags}]}; without set or remove it only reads",
            has_selection,
            shape_tags
        ),
        cmd!(
            "slide.tags",
            "Slide Tags",
            [],
            None,
            "{index?, set?: {name: value}, remove?: [name]} → {index, id, tags: {name: value}}; without set or remove it only reads",
            has_slide,
            slide_tags
        ),
    ]
}

/// The changes a call asks for: names to set with their values, then names to remove.
struct Change {
    set: Vec<(String, String)>,
    remove: Vec<String>,
}

impl Change {
    fn parse(p: &Value, cmd: &str) -> Result<Self> {
        let mut set = Vec::new();
        match p.get("set") {
            None | Some(Value::Null) => {}
            Some(Value::Object(fields)) => {
                for (name, value) in fields {
                    let value = match value {
                        Value::String(text) => text.clone(),
                        Value::Number(_) | Value::Bool(_) => value.to_string(),
                        _ => return Err(bad(cmd, format!("tag `{name}` must be a string, number or bool"))),
                    };
                    set.push((name_of(name, cmd)?, value));
                }
            }
            Some(_) => return Err(bad(cmd, "`set` must be an object of name: value")),
        }
        let remove = match p.get("remove") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(names)) => names
                .iter()
                .map(|name| name.as_str().ok_or_else(|| bad(cmd, "`remove` must be a list of names")).and_then(|name| name_of(name, cmd)))
                .collect::<Result<_>>()?,
            Some(_) => return Err(bad(cmd, "`remove` must be a list of names")),
        };
        Ok(Change { set, remove })
    }

    fn is_empty(&self) -> bool {
        self.set.is_empty() && self.remove.is_empty()
    }

    /// Set replaces a name's value where it stands; a new name goes last. Names compare as
    /// PowerPoint's do, ignoring case.
    fn apply(&self, tags: &mut Vec<(String, String)>) {
        for (name, value) in &self.set {
            match tags.iter_mut().find(|(n, _)| n.eq_ignore_ascii_case(name)) {
                Some(tag) => tag.1.clone_from(value),
                None => tags.push((name.clone(), value.clone())),
            }
        }
        tags.retain(|(n, _)| !self.remove.iter().any(|r| r.eq_ignore_ascii_case(n)));
    }
}

/// A tag name, trimmed. Both formats keep a name's case as written.
fn name_of(name: &str, cmd: &str) -> Result<String> {
    let name = name.trim();
    if name.is_empty() {
        return Err(bad(cmd, "a tag name cannot be empty"));
    }
    Ok(name.to_owned())
}

/// Tags as a JSON object, in their order.
pub fn tags_value(tags: &[(String, String)]) -> Value {
    Value::Object(tags.iter().map(|(n, v)| (n.clone(), Value::String(v.clone()))).collect::<Map<_, _>>())
}

fn shape_tags(s: &mut Session, p: &Value) -> Result<Value> {
    const CMD: &str = "shape.tags";
    let change = Change::parse(p, CMD)?;
    let mut ids = targets(s, p)?;
    if ids.is_empty() {
        return Err(bad(CMD, "no shapes selected"));
    }
    let mut seen = std::collections::HashSet::new();
    ids.retain(|id| seen.insert(*id));
    {
        let st = s.doc()?;
        let shapes = current_shapes(&st.doc, &st.selection).ok_or_else(|| bad(CMD, "no slide"))?;
        if let Some(missing) = ids.iter().find(|id| deckcraft_model::find_shape(shapes, **id).is_none()) {
            return Err(bad(CMD, format!("no shape {}", missing.0)));
        }
    }
    if !change.is_empty() {
        s.edit(|doc, sel| {
            let shapes = crate::shapes_mut(doc, sel).ok_or_else(|| bad(CMD, "no slide"))?;
            for id in &ids {
                if let Some(sh) = deckcraft_model::find_shape_mut(shapes, *id) {
                    change.apply(&mut sh.tags);
                }
            }
            Ok(())
        })?;
    }
    let st = s.doc()?;
    let shapes = current_shapes(&st.doc, &st.selection).ok_or_else(|| bad(CMD, "no slide"))?;
    let listed: Vec<(ShapeId, Value)> =
        ids.iter().filter_map(|id| deckcraft_model::find_shape(shapes, *id).map(|sh| (sh.id, tags_value(&sh.tags)))).collect();
    let first = listed.first().map(|(_, tags)| tags.clone()).unwrap_or_else(|| json!({}));
    Ok(json!({"tags": first, "shapes": listed.into_iter().map(|(id, tags)| json!({"id": id, "tags": tags})).collect::<Vec<_>>()}))
}

fn slide_tags(s: &mut Session, p: &Value) -> Result<Value> {
    const CMD: &str = "slide.tags";
    let change = Change::parse(p, CMD)?;
    let index = {
        let st = s.doc()?;
        let index = opt_usize_param(p, "index", CMD)?.unwrap_or(st.selection.slide);
        if index >= st.doc.slides.len() {
            return Err(bad(CMD, format!("no slide {index}")));
        }
        index
    };
    if !change.is_empty() {
        s.edit(|doc, _| {
            if let Some(slide) = doc.slides.get_mut(index) {
                change.apply(&mut Arc::make_mut(slide).tags);
            }
            Ok(())
        })?;
    }
    let st = s.doc()?;
    let slide = st.doc.slides.get(index).ok_or_else(|| bad(CMD, format!("no slide {index}")))?;
    Ok(json!({"index": index, "id": slide.id, "tags": tags_value(&slide.tags)}))
}
