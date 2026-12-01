//! Changes: the unit of synchronisation. A presentation is a set of objects ([`Obj`]: the deck,
//! its masters, layouts, slides, shapes, comments, animations, sections and media) with
//! properties; a [`Change`] creates, writes, moves or deletes one of them, and a batch of changes
//! is one user action.
//!
//! The JSON wrapper [`Json`] is FigCraft's (`crates/collab/src/change.rs`, MIT OR Apache-2.0).

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::Error;

/// A property value. Messages carry it as JSON: the JSON form of a message shows it as is, the
/// binary form as compact JSON text (the model's types use tagged serde representations that only
/// self-describing formats can read back).
#[derive(Clone, Debug, PartialEq)]
pub struct Json(pub serde_json::Value);

impl Json {
    /// The JSON value of `v`.
    pub fn of<T: Serialize + ?Sized>(v: &T) -> Result<Json, Error> {
        serde_json::to_value(v).map(Json).map_err(|e| Error::Encode(e.to_string()))
    }

    /// Read the value as a `T`.
    pub fn read<'a, T: Deserialize<'a>>(&'a self, what: &str) -> Result<T, Error> {
        T::deserialize(&self.0).map_err(|e| Error::Invalid(format!("{what}: {e}")))
    }
}

impl Serialize for Json {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        if s.is_human_readable() {
            self.0.serialize(s)
        } else {
            let text = serde_json::to_string(&self.0).map_err(serde::ser::Error::custom)?;
            s.serialize_str(&text)
        }
    }
}

impl<'de> Deserialize<'de> for Json {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Text;
        impl serde::de::Visitor<'_> for Text {
            type Value = Json;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("JSON text")
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Json, E> {
                // serde_json caps nesting depth, so hostile input can't overflow the stack.
                serde_json::from_str(v).map(Json).map_err(E::custom)
            }
        }
        if d.is_human_readable() { serde_json::Value::deserialize(d).map(Json) } else { d.deserialize_str(Text) }
    }
}

/// What holds a list of shapes. Shape ids are unique only within their owner (a .pptx numbers
/// each slide's shapes on its own, and a duplicated slide keeps its shapes' ids), so a shape is
/// named by its owner and its id.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Owner {
    Slide(u32),
    Master(u32),
    Layout(u32),
}

impl Owner {
    /// The object that owns the shapes.
    pub fn obj(self) -> Obj {
        match self {
            Owner::Slide(s) => Obj::Slide(s),
            Owner::Master(m) => Obj::Master(m),
            Owner::Layout(l) => Obj::Layout(l),
        }
    }
}

/// A synced object. Each has properties (the JSON fields of its model type, less its id and the
/// lists of objects inside it) and, but for the deck, a place: its parent and a fractional
/// position key among its siblings ([`crate::frac`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Obj {
    /// The presentation's own fields (size, show settings, properties, the notes and handout
    /// masters…).
    Deck,
    Master(u32),
    /// A layout; its parent is its master.
    Layout(u32),
    Slide(u32),
    /// A shape of an owner; its parent is a group shape of the same owner, or none (the owner's
    /// own list).
    Shape(Owner, u32),
    /// A comment on a slide (slide, entry id).
    Comment(u32, u32),
    /// An animation of a slide (slide, entry id), in the order they play.
    Anim(u32, u32),
    /// A section of the slide list (entry id).
    Section(u32),
    /// An embedded file.
    Media(u32),
}

impl Obj {
    /// The id this object was made with (its id space is `id >> ID_SPACE_SHIFT`); none for the
    /// deck.
    pub fn own_id(self) -> Option<u32> {
        match self {
            Obj::Deck => None,
            Obj::Master(i) | Obj::Layout(i) | Obj::Slide(i) | Obj::Section(i) | Obj::Media(i) => Some(i),
            Obj::Shape(_, i) | Obj::Comment(_, i) | Obj::Anim(_, i) => Some(i),
        }
    }

    /// Entries: objects with no id in the model, whose ids live beside it in the replica.
    pub fn is_entry(self) -> bool {
        matches!(self, Obj::Comment(..) | Obj::Anim(..) | Obj::Section(_))
    }

    /// The object whose being created in the same batch lets this one keep an id from outside its
    /// creator's space (a duplicated slide keeps its shapes', comments' and animations' ids).
    pub fn owner(self) -> Option<Obj> {
        match self {
            Obj::Shape(o, _) => Some(o.obj()),
            Obj::Comment(s, _) | Obj::Anim(s, _) => Some(Obj::Slide(s)),
            _ => None,
        }
    }
}

/// One change to the presentation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Change {
    /// A new object (or one brought back, e.g. by undo): where it goes and its properties (the
    /// objects inside it are created by changes of their own).
    Create { obj: Obj, parent: Option<u32>, pos: String, value: Json },
    /// Property `prop` of `obj` is now `value`.
    Set { obj: Obj, prop: String, value: Json },
    /// Property `prop` of `obj` is absent (its default). Kept apart from a `null` value: the
    /// model skips some fields when they are empty and writes others as `null`.
    Clear { obj: Obj, prop: String },
    /// `obj` now sits under `parent` at position `pos`.
    Move { obj: Obj, parent: Option<u32>, pos: String },
    /// Delete an object and everything inside it (deleting one that is already gone does
    /// nothing).
    Delete { obj: Obj },
}

impl Change {
    /// The object this change is about.
    pub fn obj(&self) -> Obj {
        match self {
            Change::Create { obj, .. } | Change::Set { obj, .. } | Change::Clear { obj, .. } | Change::Move { obj, .. } | Change::Delete { obj } => {
                *obj
            }
        }
    }

    /// Whether the change is to a comment (what a comment-only participant may send).
    pub fn is_comment(&self) -> bool {
        matches!(self.obj(), Obj::Comment(..))
    }
}

/// What a change writes, for last-writer-wins and per-user undo: one property of an object, or
/// where an object sits (its parent and position together).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Target {
    Field(Obj, String),
    Place(Obj),
}

impl Target {
    /// What `c` writes (none for creating or deleting an object, which is about all of it).
    pub fn of(c: &Change) -> Option<Target> {
        match c {
            Change::Set { obj, prop, .. } | Change::Clear { obj, prop } => Some(Target::Field(*obj, prop.clone())),
            Change::Move { obj, .. } => Some(Target::Place(*obj)),
            Change::Create { .. } | Change::Delete { .. } => None,
        }
    }

    pub fn obj(&self) -> Obj {
        match self {
            Target::Field(o, _) | Target::Place(o) => *o,
        }
    }

    /// The change that writes `value` (a field's JSON, or `[parent, pos]` for a place; `None`: a
    /// field absent).
    pub fn write(&self, value: Option<&Json>) -> Option<Change> {
        match (self, value) {
            (Target::Field(obj, prop), Some(v)) => Some(Change::Set { obj: *obj, prop: prop.clone(), value: v.clone() }),
            (Target::Field(obj, prop), None) => Some(Change::Clear { obj: *obj, prop: prop.clone() }),
            (Target::Place(obj), Some(v)) => {
                let (parent, pos): (Option<u32>, String) = v.read("place").ok()?;
                Some(Change::Move { obj: *obj, parent, pos })
            }
            (Target::Place(_), None) => None,
        }
    }
}
