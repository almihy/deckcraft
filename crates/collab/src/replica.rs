//! A replica: one copy of the synced state (the presentation, every object's fractional position
//! and the ids of the entries the model keeps without ids), and applying changes to it.
//!
//! After FigCraft's `crates/collab/src/replica.rs` (MIT OR Apache-2.0), over DeckCraft's nested
//! model: lists of shapes live in slides, layouts, masters and groups, so an object is found by
//! walking to it rather than by a flat map of nodes.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use deckcraft_model::{
    Animation, Comment, Layout, LayoutId, Master, MasterId, MediaId, MediaItem, Presentation, Section, Shape, ShapeId, ShapeKind, Slide, SlideId,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};

use crate::Error;
use crate::change::{Change, Json, Obj, Owner, Target};
use crate::frac;
use crate::media::{EMPTY_HASH, HASH, MediaBytes, is_hash};

/// Fractional position keys by object.
pub type Positions = BTreeMap<Obj, String>;

/// Largest coordinate or size (points) a synced shape box or slide size may have.
pub const MAX_COORD: f64 = 1e7;

/// Groups nest at most this deep (the model's walks stop there too).
pub(crate) const MAX_DEPTH: usize = 64;

/// The deck's fields that are lists of objects (synced as objects) or not synced at all.
const DECK_SKIP: &[&str] = &["slides", "masters", "sections", "media", "nextId"];
const SLIDE_SKIP: &[&str] = &["id", "shapes", "comments", "animations"];
const MASTER_SKIP: &[&str] = &["id", "shapes", "layouts"];
const LAYOUT_SKIP: &[&str] = &["id", "shapes"];
const ID_ONLY: &[&str] = &["id"];

/// A list objects sit in, in order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum List {
    Masters,
    Slides,
    Sections,
    Media,
    Layouts(u32),
    /// An owner's shapes (`None`) or a group's children.
    Shapes(Owner, Option<u32>),
    Comments(u32),
    Anims(u32),
}

impl List {
    /// The list `obj` sits in under `parent` (`None` when that parent can't hold it).
    pub(crate) fn of(obj: Obj, parent: Option<u32>) -> Option<List> {
        match (obj, parent) {
            (Obj::Master(_), None) => Some(List::Masters),
            (Obj::Slide(_), None) => Some(List::Slides),
            (Obj::Section(_), None) => Some(List::Sections),
            (Obj::Media(_), None) => Some(List::Media),
            (Obj::Layout(_), Some(m)) => Some(List::Layouts(m)),
            (Obj::Shape(o, _), p) => Some(List::Shapes(o, p)),
            (Obj::Comment(s, _), None) => Some(List::Comments(s)),
            (Obj::Anim(s, _), None) => Some(List::Anims(s)),
            _ => None,
        }
    }

    /// The object the list belongs to (none for the deck's own lists).
    pub(crate) fn holder(self) -> Option<Obj> {
        match self {
            List::Masters | List::Slides | List::Sections | List::Media => None,
            List::Layouts(m) => Some(Obj::Master(m)),
            List::Shapes(o, None) => Some(o.obj()),
            List::Shapes(o, Some(g)) => Some(Obj::Shape(o, g)),
            List::Comments(s) | List::Anims(s) => Some(Obj::Slide(s)),
        }
    }

    /// Whether its objects are entries (ids kept beside the model).
    fn entries(self) -> bool {
        matches!(self, List::Comments(_) | List::Anims(_) | List::Sections)
    }

    /// The object at `id` in this list.
    fn obj(self, id: u32) -> Obj {
        match self {
            List::Masters => Obj::Master(id),
            List::Slides => Obj::Slide(id),
            List::Sections => Obj::Section(id),
            List::Media => Obj::Media(id),
            List::Layouts(_) => Obj::Layout(id),
            List::Shapes(o, _) => Obj::Shape(o, id),
            List::Comments(s) => Obj::Comment(s, id),
            List::Anims(s) => Obj::Anim(s, id),
        }
    }
}

/// One object taken out of its list.
enum Item {
    Master(Arc<Master>),
    Layout(Layout),
    Slide(Arc<Slide>),
    Shape(Shape),
    Comment(Comment),
    Anim(Animation),
    Section(Section),
    Media(MediaItem),
}

/// How strictly [`Replica::apply`] treats a change it can't apply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Stop at the first invalid change (the server's mode). The replica is left partly changed:
    /// apply to a clone and keep it only on success.
    Strict,
    /// Skip changes that can't be applied (a client replaying its own unconfirmed edits on top of
    /// newer server state).
    Lenient,
}

/// What [`Replica::apply`] did.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Applied {
    /// Objects created, written, moved or deleted, and the objects whose lists gained or lost one.
    pub touched: BTreeSet<Obj>,
    /// Objects deleted (everything inside them included).
    pub deleted: Vec<Obj>,
    /// Changes skipped in [`Mode::Lenient`].
    pub skipped: usize,
}

/// One copy of the synced state. Every list is ordered by `(key, object)`, so applying the same
/// changes in the same order gives the same presentation everywhere. Cloning is cheap (shared
/// until written).
#[derive(Clone, Debug)]
pub struct Replica {
    doc: Arc<Presentation>,
    pos: Arc<Positions>,
    /// Entry ids in list order: each slide's comments and animations, and the sections.
    ids: Arc<BTreeMap<List, Vec<u32>>>,
    /// The content hash of each media item, by id (an item whose bytes haven't arrived has empty
    /// data; its hash is only here).
    hashes: Arc<BTreeMap<u32, String>>,
    /// The bytes this replica (and every replica it shares them with) has, by hash.
    bytes: MediaBytes,
}

impl PartialEq for Replica {
    /// The id counter outside a session isn't synced, and media compare by hash (whether their
    /// bytes have arrived isn't synced either).
    fn eq(&self, other: &Self) -> bool {
        if self.pos != other.pos || self.ids != other.ids {
            return false;
        }
        let hashes = |r: &Replica| r.doc.media.iter().map(|m| r.hash_of(m)).collect::<Vec<String>>();
        if self.doc.media.len() != other.doc.media.len() || hashes(self) != hashes(other) {
            return false;
        }
        let bare = |r: &Replica| {
            let mut d = (*r.doc).clone();
            d.next_id = 0;
            for m in &mut d.media {
                m.data = Arc::default();
            }
            d
        };
        bare(self) == bare(other)
    }
}

/// The JSON fields of `v` (empty when it isn't an object).
pub(crate) fn fields_of<T: Serialize>(v: &T) -> Map<String, Value> {
    match serde_json::to_value(v) {
        Ok(Value::Object(m)) => m,
        _ => Map::new(),
    }
}

fn without(mut m: Map<String, Value>, skip: &[&str]) -> Map<String, Value> {
    for k in skip {
        m.remove(*k);
    }
    m
}

fn read<T: DeserializeOwned>(m: Map<String, Value>, what: &str) -> Result<T, Error> {
    serde_json::from_value(Value::Object(m)).map_err(|e| Error::Invalid(format!("{what}: {e}")))
}

/// The deck without the lists synced as objects.
fn deck_only(p: &Presentation) -> Presentation {
    let mut q = p.clone();
    q.slides = vec![];
    q.masters = vec![];
    q.sections = vec![];
    q.media = vec![];
    q.next_id = 0;
    q
}

/// The deck's synced fields equal.
pub(crate) fn same_deck(a: &Presentation, b: &Presentation) -> bool {
    deck_only(a) == deck_only(b)
}

pub(crate) fn deck_fields(p: &Presentation) -> Map<String, Value> {
    without(fields_of(&deck_only(p)), DECK_SKIP)
}

pub(crate) fn slide_fields(s: &Slide) -> Map<String, Value> {
    let bare = Slide { shapes: vec![], comments: vec![], animations: vec![], ..s.clone() };
    without(fields_of(&bare), SLIDE_SKIP)
}

pub(crate) fn master_fields(m: &Master) -> Map<String, Value> {
    let bare = Master { shapes: vec![], layouts: vec![], ..m.clone() };
    without(fields_of(&bare), MASTER_SKIP)
}

pub(crate) fn layout_fields(l: &Layout) -> Map<String, Value> {
    let bare = Layout { shapes: vec![], ..l.clone() };
    without(fields_of(&bare), LAYOUT_SKIP)
}

/// A shape's fields; a group's `kind` without its children (they are objects of their own).
pub(crate) fn shape_fields(s: &Shape) -> Map<String, Value> {
    let bare = match &s.kind {
        ShapeKind::Group { child, .. } => Shape { kind: ShapeKind::Group { children: vec![], child: *child }, ..s.clone() },
        _ => s.clone(),
    };
    without(fields_of(&bare), ID_ONLY)
}

/// A media item's fields: its bytes as their content hash `hash`.
pub(crate) fn media_fields(m: &MediaItem, hash: String) -> Map<String, Value> {
    let mut f = without(fields_of(m), ID_ONLY);
    f.insert(HASH.to_string(), Value::String(hash));
    f
}

fn is_group(s: &Shape) -> bool {
    matches!(s.kind, ShapeKind::Group { .. })
}

fn children(s: &Shape) -> Option<&Vec<Shape>> {
    match &s.kind {
        ShapeKind::Group { children, .. } => Some(children),
        _ => None,
    }
}

fn children_mut(s: &mut Shape) -> Option<&mut Vec<Shape>> {
    match &mut s.kind {
        ShapeKind::Group { children, .. } => Some(children),
        _ => None,
    }
}

/// Shape `id` in the tree `list` and its parent group.
pub(crate) fn locate(list: &[Shape], id: u32, parent: Option<u32>, depth: usize) -> Option<(Option<u32>, &Shape)> {
    if depth > MAX_DEPTH {
        return None;
    }
    for s in list {
        if s.id.0 == id {
            return Some((parent, s));
        }
        if let Some(c) = children(s)
            && let Some(r) = locate(c, id, Some(s.id.0), depth + 1)
        {
            return Some(r);
        }
    }
    None
}

fn locate_mut(list: &mut [Shape], id: u32, depth: usize) -> Option<&mut Shape> {
    if depth > MAX_DEPTH {
        return None;
    }
    for s in list.iter_mut() {
        if s.id.0 == id {
            return Some(s);
        }
        if let Some(c) = children_mut(s)
            && let Some(r) = locate_mut(c, id, depth + 1)
        {
            return Some(r);
        }
    }
    None
}

/// Every shape of `list` (pre-order, a group before its children) with its parent group.
pub(crate) fn walk_shapes<'a>(list: &'a [Shape], parent: Option<u32>, depth: usize, f: &mut dyn FnMut(&'a Shape, Option<u32>)) {
    if depth > MAX_DEPTH {
        return;
    }
    for s in list {
        f(s, parent);
        if let Some(c) = children(s) {
            walk_shapes(c, Some(s.id.0), depth + 1, f);
        }
    }
}

pub(crate) fn layout_of(doc: &Presentation, id: u32) -> Option<(u32, &Layout)> {
    doc.masters.iter().find_map(|m| m.layouts.iter().find(|l| l.id.0 == id).map(|l| (m.id.0, l)))
}

pub(crate) fn owner_shapes(doc: &Presentation, o: Owner) -> Option<&Vec<Shape>> {
    match o {
        Owner::Slide(s) => doc.slides.iter().find(|x| x.id.0 == s).map(|x| &x.shapes),
        Owner::Master(m) => doc.masters.iter().find(|x| x.id.0 == m).map(|x| &x.shapes),
        Owner::Layout(l) => layout_of(doc, l).map(|(_, x)| &x.shapes),
    }
}

fn slide_mut(doc: &mut Presentation, id: u32) -> Option<&mut Slide> {
    doc.slides.iter_mut().find(|s| s.id.0 == id).map(Arc::make_mut)
}

fn master_mut(doc: &mut Presentation, id: u32) -> Option<&mut Master> {
    doc.masters.iter_mut().find(|s| s.id.0 == id).map(Arc::make_mut)
}

fn layout_mut(doc: &mut Presentation, id: u32) -> Option<&mut Layout> {
    let m = layout_of(doc, id)?.0;
    master_mut(doc, m)?.layouts.iter_mut().find(|l| l.id.0 == id)
}

fn owner_shapes_mut(doc: &mut Presentation, o: Owner) -> Option<&mut Vec<Shape>> {
    match o {
        Owner::Slide(s) => slide_mut(doc, s).map(|x| &mut x.shapes),
        Owner::Master(m) => master_mut(doc, m).map(|x| &mut x.shapes),
        Owner::Layout(l) => layout_mut(doc, l).map(|x| &mut x.shapes),
    }
}

/// The JSON's numbers are all within `max` (and finite).
fn numbers_within(v: &Value, max: f64) -> bool {
    match v {
        Value::Number(n) => n.as_f64().is_some_and(|f| f.is_finite() && f.abs() <= max),
        Value::Array(a) => a.iter().all(|x| numbers_within(x, max)),
        Value::Object(m) => m.values().all(|x| numbers_within(x, max)),
        _ => true,
    }
}

/// A shape's box and a group's child space are finite and in range.
fn check_shape(s: &Shape) -> Result<(), Error> {
    let ok = |v: Value| numbers_within(&v, MAX_COORD);
    let child = match &s.kind {
        ShapeKind::Group { child, .. } => serde_json::to_value(child).unwrap_or(Value::Null),
        _ => Value::Null,
    };
    if !ok(serde_json::to_value(s.xfrm).unwrap_or(Value::Null)) || !ok(child) {
        return Err(Error::Invalid(format!("shape {}: its box is out of range", s.id.0)));
    }
    Ok(())
}

fn check_deck(p: &Presentation) -> Result<(), Error> {
    for s in [p.slide_size, p.notes_size] {
        if !(s.width.is_finite() && s.height.is_finite() && s.width > 0.0 && s.height > 0.0 && s.width <= MAX_COORD && s.height <= MAX_COORD) {
            return Err(Error::Invalid("the slide size is out of range".into()));
        }
    }
    Ok(())
}

fn not_found(obj: Obj) -> Error {
    Error::Unknown(format!("{obj:?}"))
}

impl Replica {
    /// Start syncing `doc`: every object gets a position key in its current order and every entry
    /// an id. Ids used twice where they must be unique (shapes within an owner; slides, layouts,
    /// masters, media) are made unique first. The result is what a snapshot of it gives, so it
    /// equals every copy built from that snapshot. A deck that doesn't read back from its own
    /// snapshot (a box with coordinates out of range, say) can't be shared: that is the error.
    pub fn new(mut doc: Presentation) -> Result<Replica, Error> {
        unique_ids(&mut doc);
        let mut r = Replica { doc: Arc::new(doc), pos: Arc::default(), ids: Arc::default(), hashes: Arc::default(), bytes: MediaBytes::new() };
        r.adopt_media();
        let mut lists = vec![List::Masters, List::Slides, List::Sections, List::Media];
        for m in &r.doc.masters {
            lists.push(List::Layouts(m.id.0));
            let mut owners = vec![Owner::Master(m.id.0)];
            owners.extend(m.layouts.iter().map(|l| Owner::Layout(l.id.0)));
            for o in owners {
                lists.push(List::Shapes(o, None));
                if let Some(sh) = owner_shapes(&r.doc, o) {
                    walk_shapes(sh, None, 0, &mut |s, _| {
                        if is_group(s) {
                            lists.push(List::Shapes(o, Some(s.id.0)));
                        }
                    });
                }
            }
        }
        for s in &r.doc.slides {
            let o = Owner::Slide(s.id.0);
            lists.extend([List::Shapes(o, None), List::Comments(s.id.0), List::Anims(s.id.0)]);
            walk_shapes(&s.shapes, None, 0, &mut |x, _| {
                if is_group(x) {
                    lists.push(List::Shapes(o, Some(x.id.0)));
                }
            });
        }
        let mut ids = BTreeMap::new();
        for l in &lists {
            let n = match l {
                List::Sections => r.doc.sections.len(),
                List::Comments(s) => r.doc.slides.iter().find(|x| x.id.0 == *s).map_or(0, |x| x.comments.len()),
                List::Anims(s) => r.doc.slides.iter().find(|x| x.id.0 == *s).map_or(0, |x| x.animations.len()),
                _ => continue,
            };
            if n > 0 {
                ids.insert(*l, (1..=n as u32).collect::<Vec<u32>>());
            }
        }
        r.ids = Arc::new(ids);
        let mut pos = Positions::new();
        for l in lists {
            let objs = r.list_objs(l).unwrap_or_default();
            for (o, k) in objs.iter().zip(frac::n_between(None, None, objs.len()).unwrap_or_default()) {
                pos.insert(*o, k);
            }
        }
        r.pos = Arc::new(pos);
        // What every client builds from the snapshot (fields that don't read back as written
        // are made the same here).
        let mut s = Replica::from_snapshot_with(r.snapshot()?, r.bytes.clone())?;
        s.document_mut().next_id = r.doc.next_id;
        Ok(s)
    }

    /// `doc` as the edited version of `like` (its media hashes and bytes carried over).
    pub(crate) fn from_parts(doc: Arc<Presentation>, pos: Positions, ids: BTreeMap<List, Vec<u32>>, like: &Replica) -> Replica {
        Replica { doc, pos: Arc::new(pos), ids: Arc::new(ids), hashes: like.hashes.clone(), bytes: like.bytes.clone() }
    }

    /// The bytes this replica has, by content hash (shared with its clones).
    pub fn media_bytes(&self) -> &MediaBytes {
        &self.bytes
    }

    /// The content hash of a media item of this replica's presentation. Bytes this replica keeps
    /// (or none) have the hash noted for the item; others (an edit put them there) are hashed.
    pub(crate) fn hash_of(&self, m: &MediaItem) -> String {
        if let Some(h) = self.hashes.get(&m.id.0)
            && (m.data.is_empty() || self.bytes.get(h).is_some_and(|b| Arc::ptr_eq(&b, &m.data)))
        {
            return h.clone();
        }
        if m.data.is_empty() { EMPTY_HASH.to_string() } else { crate::media::hash(&m.data) }
    }

    /// The content hash of media item `id`.
    pub fn media_hash(&self, id: u32) -> Option<String> {
        self.doc.media.iter().find(|m| m.id.0 == id).map(|m| self.hash_of(m))
    }

    /// Note the hash of every media item and keep the bytes of those that have them (after an
    /// edit put new media in the presentation). Items keep their bytes as they are.
    pub(crate) fn adopt_media(&mut self) {
        let mut hashes = BTreeMap::new();
        for m in &self.doc.media {
            let h = self.hash_of(m);
            if !m.data.is_empty() && !self.bytes.contains(&h) {
                self.bytes.insert(&h, m.data.clone());
            }
            hashes.insert(m.id.0, h);
        }
        if *self.hashes != hashes {
            self.hashes = Arc::new(hashes);
        }
    }

    /// Put in the bytes that have arrived (in [`media_bytes`](Self::media_bytes)) for media items
    /// still without theirs. Not an edit: nothing to send. Returns whether any arrived.
    pub fn fill_media(&mut self) -> bool {
        let due: Vec<(usize, Arc<Vec<u8>>)> = (self.doc.media.iter().enumerate())
            .filter(|(_, m)| m.data.is_empty())
            .filter_map(|(i, m)| {
                let h = self.hashes.get(&m.id.0)?;
                (h != EMPTY_HASH).then(|| self.bytes.get(h)).flatten().map(|b| (i, b))
            })
            .collect();
        if due.is_empty() {
            return false;
        }
        let d = Arc::make_mut(&mut self.doc);
        for (i, b) in due {
            if let Some(m) = d.media.get_mut(i) {
                m.data = b;
            }
        }
        true
    }

    /// The content hashes of media items whose bytes this replica lacks.
    pub fn missing_media(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for m in self.doc.media.iter().filter(|m| m.data.is_empty()) {
            if let Some(h) = self.hashes.get(&m.id.0)
                && h != EMPTY_HASH
                && !self.bytes.contains(h)
                && !out.contains(h)
            {
                out.push(h.clone());
            }
        }
        out
    }

    /// The presentation.
    pub fn document(&self) -> &Presentation {
        &self.doc
    }

    /// The presentation, shared (an engine shows it as is).
    pub fn doc_arc(&self) -> &Arc<Presentation> {
        &self.doc
    }

    /// The presentation to change in place (copied first if shared). Changing objects or lists
    /// here without changing the positions breaks the replica: for settings that aren't synced.
    pub fn document_mut(&mut self) -> &mut Presentation {
        Arc::make_mut(&mut self.doc)
    }

    pub fn positions(&self) -> &Positions {
        &self.pos
    }

    pub(crate) fn entry_ids(&self) -> &BTreeMap<List, Vec<u32>> {
        &self.ids
    }

    /// The position key of `obj`.
    pub fn key(&self, obj: Obj) -> Option<&str> {
        self.pos.get(&obj).map(String::as_str)
    }

    /// How many objects there are (the deck not counted).
    pub fn object_count(&self) -> usize {
        self.pos.len()
    }

    /// Where `obj` is: `Some(parent)` (a layout's master, a shape's group) when it exists.
    pub fn parent(&self, obj: Obj) -> Option<Option<u32>> {
        let d = &self.doc;
        match obj {
            Obj::Deck => Some(None),
            Obj::Master(m) => d.masters.iter().any(|x| x.id.0 == m).then_some(None),
            Obj::Slide(s) => d.slides.iter().any(|x| x.id.0 == s).then_some(None),
            Obj::Media(m) => d.media.iter().any(|x| x.id.0 == m).then_some(None),
            Obj::Layout(l) => layout_of(d, l).map(|(m, _)| Some(m)),
            Obj::Shape(o, id) => owner_shapes(d, o).and_then(|sh| locate(sh, id, None, 0)).map(|(p, _)| p),
            Obj::Comment(s, id) => self.ids.get(&List::Comments(s)).is_some_and(|v| v.contains(&id)).then_some(None),
            Obj::Anim(s, id) => self.ids.get(&List::Anims(s)).is_some_and(|v| v.contains(&id)).then_some(None),
            Obj::Section(id) => self.ids.get(&List::Sections).is_some_and(|v| v.contains(&id)).then_some(None),
        }
    }

    pub fn exists(&self, obj: Obj) -> bool {
        self.parent(obj).is_some()
    }

    /// The object `obj` sits in (none for the deck's own lists, or when it doesn't exist).
    pub fn up(&self, obj: Obj) -> Option<Obj> {
        let p = self.parent(obj)?;
        List::of(obj, p).and_then(List::holder)
    }

    /// The objects of `list`, in order (`None` when its holder doesn't exist, or isn't a group).
    pub(crate) fn list_objs(&self, list: List) -> Option<Vec<Obj>> {
        let d = &self.doc;
        let ids: Vec<u32> = match list {
            List::Masters => d.masters.iter().map(|x| x.id.0).collect(),
            List::Slides => d.slides.iter().map(|x| x.id.0).collect(),
            List::Media => d.media.iter().map(|x| x.id.0).collect(),
            List::Layouts(m) => d.masters.iter().find(|x| x.id.0 == m)?.layouts.iter().map(|x| x.id.0).collect(),
            List::Shapes(o, None) => owner_shapes(d, o)?.iter().map(|x| x.id.0).collect(),
            List::Shapes(o, Some(g)) => {
                let (_, s) = locate(owner_shapes(d, o)?, g, None, 0)?;
                children(s)?.iter().map(|x| x.id.0).collect()
            }
            List::Comments(s) | List::Anims(s) => {
                if !d.slides.iter().any(|x| x.id.0 == s) {
                    return None;
                }
                self.ids.get(&list).cloned().unwrap_or_default()
            }
            List::Sections => self.ids.get(&list).cloned().unwrap_or_default(),
        };
        Some(ids.into_iter().map(|i| list.obj(i)).collect())
    }

    /// The objects directly inside `obj`.
    pub fn children(&self, obj: Obj) -> Vec<Obj> {
        let lists: Vec<List> = match obj {
            Obj::Deck => vec![List::Masters, List::Slides, List::Sections, List::Media],
            Obj::Master(m) => vec![List::Shapes(Owner::Master(m), None), List::Layouts(m)],
            Obj::Layout(l) => vec![List::Shapes(Owner::Layout(l), None)],
            Obj::Slide(s) => vec![List::Shapes(Owner::Slide(s), None), List::Comments(s), List::Anims(s)],
            Obj::Shape(o, g) => vec![List::Shapes(o, Some(g))],
            _ => vec![],
        };
        lists.into_iter().filter_map(|l| self.list_objs(l)).flatten().collect()
    }

    /// `obj` and everything inside it, outermost first.
    pub fn subtree(&self, obj: Obj) -> Vec<Obj> {
        if !self.exists(obj) {
            return vec![];
        }
        let mut out = vec![];
        let mut stack = vec![(obj, 0usize)];
        while let Some((o, depth)) = stack.pop() {
            out.push(o);
            if depth <= MAX_DEPTH + 3 {
                let kids = self.children(o);
                stack.extend(kids.into_iter().rev().map(|k| (k, depth + 1)));
            }
        }
        out
    }

    /// The synced fields of `obj`.
    pub fn fields(&self, obj: Obj) -> Option<Map<String, Value>> {
        let d = &self.doc;
        Some(match obj {
            Obj::Deck => deck_fields(d),
            Obj::Master(m) => master_fields(d.masters.iter().find(|x| x.id.0 == m)?),
            Obj::Layout(l) => layout_fields(layout_of(d, l)?.1),
            Obj::Slide(s) => slide_fields(d.slides.iter().find(|x| x.id.0 == s)?),
            Obj::Shape(o, id) => shape_fields(locate(owner_shapes(d, o)?, id, None, 0)?.1),
            Obj::Media(m) => {
                let item = d.media.iter().find(|x| x.id.0 == m)?;
                media_fields(item, self.hash_of(item))
            }
            Obj::Comment(..) | Obj::Anim(..) | Obj::Section(_) => {
                let (list, idx) = self.entry_at(obj)?;
                match list {
                    List::Comments(s) => fields_of(d.slides.iter().find(|x| x.id.0 == s)?.comments.get(idx)?),
                    List::Anims(s) => fields_of(d.slides.iter().find(|x| x.id.0 == s)?.animations.get(idx)?),
                    _ => fields_of(d.sections.get(idx)?),
                }
            }
        })
    }

    fn entry_at(&self, obj: Obj) -> Option<(List, usize)> {
        let list = List::of(obj, None)?;
        let id = obj.own_id()?;
        Some((list, self.ids.get(&list)?.iter().position(|x| *x == id)?))
    }

    /// The value `t` has (a field's JSON, `None` when absent; a place as `[parent, key]`, `None`
    /// when the object doesn't exist).
    pub fn value(&self, t: &Target) -> Option<Json> {
        match t {
            Target::Field(o, p) => self.fields(*o)?.remove(p).map(Json),
            Target::Place(o) => {
                let parent = self.parent(*o)?;
                Some(Json(serde_json::json!([parent, self.key(*o)?])))
            }
        }
    }

    /// The change that creates `obj` as it is here (its children not included).
    pub fn create_change(&self, obj: Obj) -> Option<Change> {
        let parent = self.parent(obj)?;
        Some(Change::Create { obj, parent, pos: self.key(obj)?.to_string(), value: Json(Value::Object(self.fields(obj)?)) })
    }

    /// Every id an object or entry was made with.
    pub fn each_id(&self, f: &mut dyn FnMut(u32)) {
        for o in self.pos.keys() {
            if let Some(i) = o.own_id() {
                f(i);
            }
        }
    }

    /// The changes that build this replica from nothing: the deck's fields, then every object
    /// outermost first.
    pub fn snapshot(&self) -> Result<Vec<Change>, Error> {
        let mut out: Vec<Change> = deck_fields(&self.doc).into_iter().map(|(prop, v)| Change::Set { obj: Obj::Deck, prop, value: Json(v) }).collect();
        for top in self.children(Obj::Deck) {
            for o in self.subtree(top) {
                out.push(self.create_change(o).ok_or_else(|| not_found(o))?);
            }
        }
        Ok(out)
    }

    /// Rebuild a replica from a [`snapshot`](Self::snapshot) (strictly: a snapshot that doesn't
    /// apply is refused). Media bytes aren't in a snapshot: its media items wait for theirs.
    pub fn from_snapshot(changes: Vec<Change>) -> Result<Replica, Error> {
        Replica::from_snapshot_with(changes, MediaBytes::new())
    }

    /// [`from_snapshot`](Self::from_snapshot), with the media bytes already at hand (shared).
    pub fn from_snapshot_with(changes: Vec<Change>, bytes: MediaBytes) -> Result<Replica, Error> {
        let mut deck = Map::new();
        let mut rest = Vec::with_capacity(changes.len());
        for c in changes {
            match c {
                Change::Set { obj: Obj::Deck, prop, value } if !DECK_SKIP.contains(&prop.as_str()) => {
                    deck.insert(prop, value.0);
                }
                c => rest.push(c),
            }
        }
        let doc: Presentation = read(deck, "the deck")?;
        check_deck(&doc)?;
        let mut r = Replica { doc: Arc::new(deck_only(&doc)), pos: Arc::default(), ids: Arc::default(), hashes: Arc::default(), bytes };
        r.apply(&rest, Mode::Strict)?;
        Ok(r)
    }

    /// Apply `changes` in order. In [`Mode::Strict`] the first change that doesn't apply (an object
    /// that exists already or no longer does, a parent that can't hold it, a cycle, a malformed
    /// key or value) is the error; in [`Mode::Lenient`] it is skipped.
    pub fn apply(&mut self, changes: &[Change], mode: Mode) -> Result<Applied, Error> {
        let mut applied = Applied::default();
        for c in changes {
            match self.one(c, &mut applied) {
                Ok(()) => {}
                Err(e) if mode == Mode::Strict => return Err(e),
                Err(_) => applied.skipped += 1,
            }
        }
        Ok(applied)
    }

    fn one(&mut self, c: &Change, applied: &mut Applied) -> Result<(), Error> {
        match c {
            Change::Create { obj, parent, pos, value } => {
                if self.exists(*obj) {
                    return Err(Error::Invalid(format!("{obj:?} exists already")));
                }
                frac::validate(pos).map_err(|e| Error::Invalid(e.to_string()))?;
                let list = List::of(*obj, *parent).ok_or_else(|| Error::Invalid(format!("{obj:?} can't go there")))?;
                if self.list_objs(list).is_none() {
                    return Err(Error::Invalid(format!("{obj:?}: its parent doesn't exist")));
                }
                let m = match &value.0 {
                    Value::Object(m) => m.clone(),
                    _ => return Err(Error::Invalid(format!("{obj:?}: not an object"))),
                };
                let (item, hash) = self.make_item(*obj, m, None)?;
                let at = self.index_for(list, *obj, pos);
                self.put(list, at, *obj, item)?;
                if let (Obj::Media(id), Some(h)) = (obj, hash) {
                    Arc::make_mut(&mut self.hashes).insert(*id, h);
                }
                Arc::make_mut(&mut self.pos).insert(*obj, pos.clone());
                applied.touched.insert(*obj);
                applied.touched.extend(list.holder());
            }
            Change::Set { obj, prop, value } => {
                let mut m = self.writable(*obj, prop)?;
                m.insert(prop.clone(), value.0.clone());
                self.set_fields(*obj, m)?;
                applied.touched.insert(*obj);
            }
            Change::Clear { obj, prop } => {
                let mut m = self.writable(*obj, prop)?;
                m.remove(prop);
                self.set_fields(*obj, m)?;
                applied.touched.insert(*obj);
            }
            Change::Move { obj, parent, pos } => {
                let now = self.parent(*obj).ok_or_else(|| not_found(*obj))?;
                frac::validate(pos).map_err(|e| Error::Invalid(e.to_string()))?;
                let to = List::of(*obj, *parent).ok_or_else(|| Error::Invalid(format!("{obj:?} can't go there")))?;
                if self.list_objs(to).is_none() {
                    return Err(Error::Invalid(format!("{obj:?}: the parent it moves to doesn't exist")));
                }
                if let (Obj::Shape(o, _), Some(g)) = (obj, parent)
                    && self.subtree(*obj).contains(&Obj::Shape(*o, *g))
                {
                    return Err(Error::Invalid(format!("{obj:?} can't go inside itself")));
                }
                let from = List::of(*obj, now).ok_or_else(|| not_found(*obj))?;
                let item = self.take(from, *obj).ok_or_else(|| not_found(*obj))?;
                Arc::make_mut(&mut self.pos).insert(*obj, pos.clone());
                let at = self.index_for(to, *obj, pos);
                self.put(to, at, *obj, item)?;
                applied.touched.insert(*obj);
                applied.touched.extend(from.holder());
                applied.touched.extend(to.holder());
            }
            Change::Delete { obj } => {
                if *obj == Obj::Deck {
                    return Err(Error::Invalid("the deck can't be deleted".into()));
                }
                let Some(now) = self.parent(*obj) else { return Ok(()) };
                let gone = self.subtree(*obj);
                let list = List::of(*obj, now).ok_or_else(|| not_found(*obj))?;
                self.take(list, *obj).ok_or_else(|| not_found(*obj))?;
                let pos = Arc::make_mut(&mut self.pos);
                for o in &gone {
                    pos.remove(o);
                }
                if let Obj::Slide(s) = obj {
                    let ids = Arc::make_mut(&mut self.ids);
                    ids.remove(&List::Comments(*s));
                    ids.remove(&List::Anims(*s));
                }
                if let Obj::Media(m) = obj {
                    Arc::make_mut(&mut self.hashes).remove(m);
                }
                applied.touched.insert(*obj);
                applied.touched.extend(list.holder());
                applied.deleted.extend(gone);
            }
        }
        Ok(())
    }

    /// The fields of `obj`, to change `prop` of.
    fn writable(&self, obj: Obj, prop: &str) -> Result<Map<String, Value>, Error> {
        let skip: &[&str] = match obj {
            Obj::Deck => DECK_SKIP,
            Obj::Slide(_) => SLIDE_SKIP,
            Obj::Master(_) => MASTER_SKIP,
            Obj::Layout(_) => LAYOUT_SKIP,
            Obj::Shape(..) | Obj::Media(_) => ID_ONLY,
            Obj::Comment(..) | Obj::Anim(..) | Obj::Section(_) => &[],
        };
        if skip.contains(&prop) {
            return Err(Error::Invalid(format!("{prop} of {obj:?} isn't a property")));
        }
        self.fields(obj).ok_or_else(|| not_found(obj))
    }

    /// Replace the fields of `obj` with `m` (its id and the objects inside it stay).
    fn set_fields(&mut self, obj: Obj, m: Map<String, Value>) -> Result<(), Error> {
        if let Obj::Deck = obj {
            let mut q: Presentation = read(m, "the deck")?;
            check_deck(&q)?;
            let d = Arc::make_mut(&mut self.doc);
            q.slides = std::mem::take(&mut d.slides);
            q.masters = std::mem::take(&mut d.masters);
            q.sections = std::mem::take(&mut d.sections);
            q.media = std::mem::take(&mut d.media);
            q.next_id = d.next_id;
            q.id_space = d.id_space.clone();
            *d = q;
            return Ok(());
        }
        let list = List::of(obj, self.parent(obj).ok_or_else(|| not_found(obj))?).ok_or_else(|| not_found(obj))?;
        // A media item whose hash stays keeps its bytes.
        let kept = match obj {
            Obj::Media(id) => self.doc.media.iter().find(|x| x.id.0 == id).map(|x| (self.hash_of(x), x.data.clone())),
            _ => None,
        };
        let (new, hash) = self.make_item(obj, m, kept)?;
        if let (Obj::Media(id), Some(h)) = (obj, hash) {
            Arc::make_mut(&mut self.hashes).insert(id, h);
        }
        let entry = self.entry_at(obj).map(|(_, i)| i);
        let d = Arc::make_mut(&mut self.doc);
        match (obj, new) {
            (Obj::Master(id), Item::Master(n)) => {
                let cur = master_mut(d, id).ok_or_else(|| not_found(obj))?;
                let mut n = Arc::unwrap_or_clone(n);
                n.shapes = std::mem::take(&mut cur.shapes);
                n.layouts = std::mem::take(&mut cur.layouts);
                *cur = n;
            }
            (Obj::Layout(id), Item::Layout(mut n)) => {
                let cur = layout_mut(d, id).ok_or_else(|| not_found(obj))?;
                n.shapes = std::mem::take(&mut cur.shapes);
                *cur = n;
            }
            (Obj::Slide(id), Item::Slide(n)) => {
                let cur = slide_mut(d, id).ok_or_else(|| not_found(obj))?;
                let mut n = Arc::unwrap_or_clone(n);
                n.shapes = std::mem::take(&mut cur.shapes);
                n.comments = std::mem::take(&mut cur.comments);
                n.animations = std::mem::take(&mut cur.animations);
                *cur = n;
            }
            (Obj::Shape(o, id), Item::Shape(mut n)) => {
                let list = owner_shapes_mut(d, o).ok_or_else(|| not_found(obj))?;
                let cur = locate_mut(list, id, 0).ok_or_else(|| not_found(obj))?;
                if is_group(cur) != is_group(&n) {
                    return Err(Error::Invalid(format!("{obj:?} can't become a group or stop being one")));
                }
                if let (Some(a), Some(b)) = (children_mut(cur), children_mut(&mut n)) {
                    *b = std::mem::take(a);
                }
                *cur = n;
            }
            (Obj::Media(id), Item::Media(n)) => {
                let cur = d.media.iter_mut().find(|x| x.id.0 == id).ok_or_else(|| not_found(obj))?;
                *cur = n;
            }
            (_, Item::Comment(n)) => {
                let List::Comments(s) = list else { return Err(not_found(obj)) };
                *slide_mut(d, s).and_then(|x| x.comments.get_mut(entry?)).ok_or_else(|| not_found(obj))? = n;
            }
            (_, Item::Anim(n)) => {
                let List::Anims(s) = list else { return Err(not_found(obj)) };
                *slide_mut(d, s).and_then(|x| x.animations.get_mut(entry?)).ok_or_else(|| not_found(obj))? = n;
            }
            (_, Item::Section(n)) => {
                *d.sections.get_mut(entry.ok_or_else(|| not_found(obj))?).ok_or_else(|| not_found(obj))? = n;
            }
            _ => return Err(not_found(obj)),
        }
        Ok(())
    }

    /// Where `obj` with key `pos` goes in `list` (which doesn't hold it).
    fn index_for(&self, list: List, obj: Obj, pos: &str) -> usize {
        let objs = self.list_objs(list).unwrap_or_default();
        objs.iter().position(|o| (self.key(*o).unwrap_or(""), *o) > (pos, obj)).unwrap_or(objs.len())
    }

    /// Take `obj` out of `list`.
    fn take(&mut self, list: List, obj: Obj) -> Option<Item> {
        let id = obj.own_id()?;
        if list.entries() {
            let i = self.ids.get(&list)?.iter().position(|x| *x == id)?;
            let item = {
                let d = Arc::make_mut(&mut self.doc);
                match list {
                    List::Comments(s) => Item::Comment(slide_mut(d, s).filter(|x| i < x.comments.len())?.comments.remove(i)),
                    List::Anims(s) => Item::Anim(slide_mut(d, s).filter(|x| i < x.animations.len())?.animations.remove(i)),
                    _ => Item::Section((i < d.sections.len()).then(|| d.sections.remove(i))?),
                }
            };
            let ids = Arc::make_mut(&mut self.ids);
            if let Some(v) = ids.get_mut(&list) {
                v.remove(i);
                if v.is_empty() {
                    ids.remove(&list);
                }
            }
            return Some(item);
        }
        let d = Arc::make_mut(&mut self.doc);
        fn out<T>(v: &mut Vec<T>, f: impl Fn(&T) -> bool) -> Option<T> {
            let i = v.iter().position(f)?;
            Some(v.remove(i))
        }
        Some(match list {
            List::Masters => Item::Master(out(&mut d.masters, |x| x.id.0 == id)?),
            List::Slides => Item::Slide(out(&mut d.slides, |x| x.id.0 == id)?),
            List::Media => Item::Media(out(&mut d.media, |x| x.id.0 == id)?),
            List::Layouts(m) => Item::Layout(out(&mut master_mut(d, m)?.layouts, |x| x.id.0 == id)?),
            List::Shapes(o, None) => Item::Shape(out(owner_shapes_mut(d, o)?, |x| x.id.0 == id)?),
            List::Shapes(o, Some(g)) => {
                let group = locate_mut(owner_shapes_mut(d, o)?, g, 0)?;
                Item::Shape(out(children_mut(group)?, |x| x.id.0 == id)?)
            }
            List::Comments(_) | List::Anims(_) | List::Sections => return None,
        })
    }

    /// Put `item` (object `obj`) at index `at` of `list`.
    fn put(&mut self, list: List, at: usize, obj: Obj, item: Item) -> Result<(), Error> {
        let id = obj.own_id().ok_or_else(|| not_found(obj))?;
        let missing = || Error::Invalid(format!("{obj:?}: its parent doesn't exist"));
        let d = Arc::make_mut(&mut self.doc);
        fn ins<T>(v: &mut Vec<T>, at: usize, x: T) {
            v.insert(at.min(v.len()), x);
        }
        match (list, item) {
            (List::Masters, Item::Master(x)) => ins(&mut d.masters, at, x),
            (List::Slides, Item::Slide(x)) => ins(&mut d.slides, at, x),
            (List::Media, Item::Media(x)) => ins(&mut d.media, at, x),
            (List::Layouts(m), Item::Layout(x)) => ins(&mut master_mut(d, m).ok_or_else(missing)?.layouts, at, x),
            (List::Shapes(o, None), Item::Shape(x)) => ins(owner_shapes_mut(d, o).ok_or_else(missing)?, at, x),
            (List::Shapes(o, Some(g)), Item::Shape(x)) => {
                let group = owner_shapes_mut(d, o).and_then(|l| locate_mut(l, g, 0)).ok_or_else(missing)?;
                ins(children_mut(group).ok_or_else(|| Error::Invalid(format!("{obj:?}: its parent isn't a group")))?, at, x)
            }
            (List::Comments(s), Item::Comment(x)) => ins(&mut slide_mut(d, s).ok_or_else(missing)?.comments, at, x),
            (List::Anims(s), Item::Anim(x)) => ins(&mut slide_mut(d, s).ok_or_else(missing)?.animations, at, x),
            (List::Sections, Item::Section(x)) => ins(&mut d.sections, at, x),
            _ => return Err(Error::Invalid(format!("{obj:?} can't go there"))),
        }
        if list.entries() {
            let v = Arc::make_mut(&mut self.ids).entry(list).or_default();
            v.insert(at.min(v.len()), id);
        }
        Ok(())
    }

    /// [`make`], and for a media item its content hash, with its bytes when this replica has them
    /// (`kept`: the hash and bytes it had, kept while the hash stays).
    fn make_item(&self, obj: Obj, mut m: Map<String, Value>, kept: Option<(String, Arc<Vec<u8>>)>) -> Result<(Item, Option<String>), Error> {
        let Obj::Media(_) = obj else { return Ok((make(obj, m)?, None)) };
        let hash = match m.remove(HASH) {
            Some(Value::String(h)) if is_hash(&h) => h,
            _ => return Err(Error::Invalid(format!("{obj:?}: no content hash"))),
        };
        let mut item = make(obj, m)?;
        if let Item::Media(x) = &mut item {
            x.data = match kept {
                Some((h, data)) if h == hash => data,
                _ => self.bytes.get(&hash).unwrap_or_default(),
            };
        }
        Ok((item, Some(hash)))
    }
}

/// The object `obj` made from its fields `m` (its id from `obj`, the lists of objects inside it
/// empty), checked.
fn make(obj: Obj, mut m: Map<String, Value>) -> Result<Item, Error> {
    let what = format!("{obj:?}");
    Ok(match obj {
        Obj::Deck => return Err(Error::Invalid("the deck isn't created".into())),
        Obj::Master(id) => {
            let mut x: Master = read(without(m, MASTER_SKIP), &what)?;
            x.id = MasterId(id);
            Item::Master(Arc::new(x))
        }
        Obj::Layout(id) => {
            let mut x: Layout = read(without(m, LAYOUT_SKIP), &what)?;
            x.id = LayoutId(id);
            Item::Layout(x)
        }
        Obj::Slide(id) => {
            let mut x: Slide = read(without(m, SLIDE_SKIP), &what)?;
            x.id = SlideId(id);
            Item::Slide(Arc::new(x))
        }
        Obj::Shape(_, id) => {
            let mut x: Shape = read(without(m, ID_ONLY), &what)?;
            x.id = ShapeId(id);
            if let Some(c) = children_mut(&mut x) {
                c.clear();
            }
            check_shape(&x)?;
            Item::Shape(x)
        }
        Obj::Media(id) => {
            m.remove(HASH);
            let mut x: MediaItem = read(without(m, ID_ONLY), &what)?;
            x.id = MediaId(id);
            x.data = Arc::default();
            Item::Media(x)
        }
        Obj::Comment(..) => Item::Comment(read(m, &what)?),
        Obj::Anim(..) => Item::Anim(read(m, &what)?),
        Obj::Section(_) => Item::Section(read(m, &what)?),
    })
}

/// Give a fresh id to every object whose id is used twice where it must be unique (a file can
/// arrive that way): slides, masters, layouts and media across the deck, shapes within their
/// owner.
fn unique_ids(doc: &mut Presentation) {
    doc.fix_next_id();
    let mut next = doc.next_id;
    let mut bump = |seen: &mut BTreeSet<u32>, id: &mut u32| {
        if !seen.insert(*id) {
            next = next.saturating_add(1);
            *id = next;
            seen.insert(next);
        }
    };
    let mut tops = BTreeSet::new();
    for s in doc.slides.iter_mut() {
        if tops.contains(&s.id.0) {
            bump(&mut tops, &mut Arc::make_mut(s).id.0);
        }
        tops.insert(s.id.0);
    }
    let (mut masters, mut layouts, mut media) = (BTreeSet::new(), BTreeSet::new(), BTreeSet::new());
    for m in doc.masters.iter_mut() {
        let dup_m = masters.contains(&m.id.0);
        let dup_l = m.layouts.iter().any(|l| layouts.contains(&l.id.0)) || {
            let mut s = BTreeSet::new();
            m.layouts.iter().any(|l| !s.insert(l.id.0))
        };
        if dup_m || dup_l {
            let m = Arc::make_mut(m);
            bump(&mut masters, &mut m.id.0);
            for l in m.layouts.iter_mut() {
                bump(&mut layouts, &mut l.id.0);
            }
        } else {
            masters.insert(m.id.0);
            layouts.extend(m.layouts.iter().map(|l| l.id.0));
        }
    }
    for x in doc.media.iter_mut() {
        bump(&mut media, &mut x.id.0);
    }
    let mut fix = |list: &mut Vec<Shape>| {
        let mut seen = BTreeSet::new();
        let mut dup = false;
        walk_shapes(list, None, 0, &mut |s, _| dup |= !seen.insert(s.id.0));
        if dup {
            let mut seen = BTreeSet::new();
            renumber(list, &mut seen, &mut bump, 0);
        }
    };
    for s in doc.slides.iter_mut() {
        let mut seen = BTreeSet::new();
        let mut dup = false;
        walk_shapes(&s.shapes, None, 0, &mut |x, _| dup |= !seen.insert(x.id.0));
        if dup {
            fix(&mut Arc::make_mut(s).shapes);
        }
    }
    for m in doc.masters.iter_mut() {
        let mut dup = false;
        for list in std::iter::once(&m.shapes).chain(m.layouts.iter().map(|l| &l.shapes)) {
            let mut seen = BTreeSet::new();
            walk_shapes(list, None, 0, &mut |x, _| dup |= !seen.insert(x.id.0));
        }
        if dup {
            let m = Arc::make_mut(m);
            fix(&mut m.shapes);
            for l in m.layouts.iter_mut() {
                fix(&mut l.shapes);
            }
        }
    }
    doc.fix_next_id();
}

fn renumber(list: &mut [Shape], seen: &mut BTreeSet<u32>, bump: &mut dyn FnMut(&mut BTreeSet<u32>, &mut u32), depth: usize) {
    if depth > MAX_DEPTH {
        return;
    }
    for s in list.iter_mut() {
        bump(seen, &mut s.id.0);
        if let Some(c) = children_mut(s) {
            renumber(c, seen, bump, depth + 1);
        }
    }
}
