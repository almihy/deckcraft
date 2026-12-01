//! Diffing and applying: for random edits of a presentation, applying the diff to the original
//! gives the edited presentation exactly (positions and entry ids included), and a snapshot
//! rebuilds a replica exactly. The engine's tests make the edits with real commands.

use std::sync::Arc;

use deckcraft_model::{
    Animation, ColorRef, Comment, Fill, MediaId, MediaItem, Presentation, Rgba, Section, Shape, ShapeId, ShapeKind, Slide, SlideId, TextBody, Xfrm,
};

use crate::change::{Change, Obj, Owner};
use crate::replica::{Mode, Replica};
use crate::sim::Rng;
use crate::{diff, frac};

/// A deck with a few slides, a group, comments, animations, a section and a picture.
pub(crate) fn base() -> Presentation {
    let mut p = deckcraft_model::defaults::new_presentation(None);
    let layout = p.masters[0].layouts[1].id;
    for i in 0..3 {
        let mut s = deckcraft_model::defaults::new_slide(&mut p, layout).unwrap();
        for j in 0..3 {
            let id = ShapeId(p.alloc_id().unwrap());
            s.shapes.push(rect(id, f64::from(j) * 100.0, f64::from(i) * 10.0));
        }
        if i == 1 {
            let g = ShapeId(p.alloc_id().unwrap());
            let kids = vec![rect(ShapeId(p.alloc_id().unwrap()), 0.0, 0.0), rect(ShapeId(p.alloc_id().unwrap()), 50.0, 50.0)];
            s.shapes.push(Shape {
                id: g,
                name: "Group".into(),
                xfrm: Some(Xfrm::new(0.0, 0.0, 70.0, 70.0)),
                kind: ShapeKind::Group { children: kids, child: Xfrm::new(0.0, 0.0, 70.0, 70.0) },
                ..Default::default()
            });
            s.comments.push(Comment { author: "A".into(), text: "first".into(), ..Default::default() });
            s.comments.push(Comment { author: "B".into(), text: "second".into(), ..Default::default() });
            s.animations.push(Animation { shape: s.shapes[0].id, effect: "fade".into(), ..Default::default() });
        }
        p.slides.push(Arc::new(s));
    }
    p.sections.push(Section { name: "Opening".into(), slides: vec![p.slides[0].id] });
    let m = MediaId(p.alloc_id().unwrap());
    p.media.push(MediaItem { id: m, name: "a.png".into(), content_type: "image/png".into(), data: Arc::new(vec![1, 2, 3]), link: None });
    p
}

pub(crate) fn rect(id: ShapeId, x: f64, y: f64) -> Shape {
    Shape { id, name: format!("Rect {}", id.0), xfrm: Some(Xfrm::new(x, y, 20.0, 20.0)), text: Some(TextBody::default()), ..Default::default() }
}

fn color(rng: &mut Rng) -> Fill {
    Fill::Solid { color: ColorRef::rgb(Rgba::rgb(rng.below(256) as u8, rng.below(256) as u8, 0)) }
}

/// The shape lists of a slide: its own and its groups' (by group id).
fn lists(s: &Slide) -> Vec<Option<u32>> {
    let mut out = vec![None];
    crate::replica::walk_shapes(&s.shapes, None, 0, &mut |x, _| {
        if matches!(x.kind, ShapeKind::Group { .. }) {
            out.push(Some(x.id.0));
        }
    });
    out
}

fn list_mut(s: &mut Slide, g: Option<u32>) -> Option<&mut Vec<Shape>> {
    match g {
        None => Some(&mut s.shapes),
        Some(g) => match &mut s.shape_mut(ShapeId(g))?.kind {
            ShapeKind::Group { children, .. } => Some(children),
            _ => None,
        },
    }
}

/// One random edit of `doc`, the way a command would make it (new ids from its id space).
pub(crate) fn random_edit(doc: &mut Presentation, rng: &mut Rng) {
    let n = doc.slides.len();
    if n == 0 {
        let layout = doc.masters[0].layouts[0].id;
        if let Some(s) = deckcraft_model::defaults::new_slide(doc, layout) {
            doc.slides.push(Arc::new(s));
        }
        return;
    }
    let si = rng.below(n);
    match rng.below(20) {
        0 | 1 => {
            // Add a shape to the slide or one of its groups.
            let Some(id) = doc.alloc_id() else { return };
            let s = Arc::make_mut(&mut doc.slides[si]);
            let ls = lists(s);
            let g = *rng.pick(&ls).unwrap_or(&None);
            if let Some(l) = list_mut(s, g) {
                let at = rng.below(l.len() + 1);
                l.insert(at, rect(ShapeId(id), rng.below(500) as f64, rng.below(500) as f64));
            }
        }
        2 | 3 => {
            // Move or fill a shape.
            let s = Arc::make_mut(&mut doc.slides[si]);
            let mut ids = vec![];
            crate::replica::walk_shapes(&s.shapes, None, 0, &mut |x, _| ids.push(x.id));
            if let Some(id) = rng.pick(&ids).copied()
                && let Some(sh) = s.shape_mut(id)
            {
                if rng.chance(0.5) {
                    sh.fill = Some(color(rng));
                } else if let Some(x) = sh.xfrm.as_mut() {
                    x.x += rng.below(50) as f64;
                }
            }
        }
        4 => {
            // Delete a shape (a group with what is inside).
            let s = Arc::make_mut(&mut doc.slides[si]);
            let ls = lists(s);
            let g = *rng.pick(&ls).unwrap_or(&None);
            if let Some(l) = list_mut(s, g)
                && !l.is_empty()
            {
                let at = rng.below(l.len());
                l.remove(at);
            }
        }
        5 => {
            // Reorder a list.
            let s = Arc::make_mut(&mut doc.slides[si]);
            let ls = lists(s);
            let g = *rng.pick(&ls).unwrap_or(&None);
            if let Some(l) = list_mut(s, g)
                && l.len() > 1
            {
                let x = l.remove(rng.below(l.len()));
                let at = rng.below(l.len() + 1);
                l.insert(at, x);
            }
        }
        6 => {
            // Group two top-level shapes.
            let Some(gid) = doc.alloc_id() else { return };
            let s = Arc::make_mut(&mut doc.slides[si]);
            if s.shapes.len() >= 2 {
                let a = s.shapes.remove(0);
                let b = s.shapes.remove(0);
                let g = Shape {
                    id: ShapeId(gid),
                    name: "G".into(),
                    xfrm: Some(Xfrm::new(0.0, 0.0, 100.0, 100.0)),
                    kind: ShapeKind::Group { children: vec![a, b], child: Xfrm::new(0.0, 0.0, 100.0, 100.0) },
                    ..Default::default()
                };
                let at = rng.below(s.shapes.len() + 1);
                s.shapes.insert(at, g);
            }
        }
        7 => {
            // Ungroup the first group.
            let s = Arc::make_mut(&mut doc.slides[si]);
            if let Some(i) = s.shapes.iter().position(|x| matches!(x.kind, ShapeKind::Group { .. })) {
                let g = s.shapes.remove(i);
                if let ShapeKind::Group { children, .. } = g.kind {
                    for (k, c) in children.into_iter().enumerate() {
                        s.shapes.insert(i + k, c);
                    }
                }
            }
        }
        8 => {
            // A new slide with a shape.
            let layout = doc.masters[0].layouts[rng.below(doc.masters[0].layouts.len())].id;
            let Some(mut s) = deckcraft_model::defaults::new_slide(doc, layout) else { return };
            if let Some(id) = doc.alloc_id() {
                s.shapes.push(rect(ShapeId(id), 10.0, 10.0));
            }
            let at = rng.below(n + 1);
            doc.slides.insert(at, Arc::new(s));
        }
        9 => {
            // Duplicate a slide: shapes, comments and animations keep their ids.
            let Some(id) = doc.alloc_id() else { return };
            let mut s = (*doc.slides[si]).clone();
            s.id = SlideId(id);
            doc.slides.insert(si + 1, Arc::new(s));
        }
        10 => {
            if n > 1 {
                doc.slides.remove(si);
            }
        }
        11 => {
            let s = doc.slides.remove(si);
            let at = rng.below(doc.slides.len() + 1);
            doc.slides.insert(at, s);
        }
        12 => {
            let s = Arc::make_mut(&mut doc.slides[si]);
            let at = rng.below(s.comments.len() + 1);
            s.comments.insert(at, Comment { author: "R".into(), text: format!("c{}", rng.below(1000)), ..Default::default() });
        }
        13 => {
            let s = Arc::make_mut(&mut doc.slides[si]);
            if !s.comments.is_empty() {
                let i = rng.below(s.comments.len());
                if rng.chance(0.5) {
                    s.comments.remove(i);
                } else {
                    s.comments[i].resolved = !s.comments[i].resolved;
                    s.comments[i].replies.push(Comment { text: "reply".into(), ..Default::default() });
                }
            }
        }
        14 => {
            let s = Arc::make_mut(&mut doc.slides[si]);
            let target = s.shapes.first().map(|x| x.id).unwrap_or_default();
            if rng.chance(0.6) || s.animations.is_empty() {
                let at = rng.below(s.animations.len() + 1);
                s.animations
                    .insert(at, Animation { shape: target, effect: if rng.chance(0.5) { "fly" } else { "zoom" }.into(), ..Default::default() });
            } else {
                let x = s.animations.remove(rng.below(s.animations.len()));
                let at = rng.below(s.animations.len() + 1);
                s.animations.insert(at, x);
            }
        }
        15 => {
            if rng.chance(0.5) || doc.sections.is_empty() {
                let at = rng.below(doc.sections.len() + 1);
                let sid = doc.slides[si].id;
                doc.sections.insert(at, Section { name: format!("S{}", rng.below(100)), slides: vec![sid] });
            } else {
                let i = rng.below(doc.sections.len());
                if rng.chance(0.5) {
                    doc.sections.remove(i);
                } else {
                    doc.sections[i].name.push('!');
                }
            }
        }
        16 => {
            // A shape on a layout or the master.
            let Some(id) = doc.alloc_id() else { return };
            let m = Arc::make_mut(&mut doc.masters[0]);
            if rng.chance(0.5) {
                m.shapes.push(rect(ShapeId(id), 5.0, 5.0));
            } else {
                let li = rng.below(m.layouts.len());
                let l = &mut m.layouts[li];
                if rng.chance(0.5) || l.shapes.is_empty() {
                    l.shapes.push(rect(ShapeId(id), 5.0, 5.0));
                } else {
                    l.shapes[0].fill = Some(color(rng));
                }
            }
        }
        17 => {
            doc.props.title = format!("Deck {}", rng.below(100));
            if rng.chance(0.3) {
                doc.raw_ext = if doc.raw_ext.is_some() { None } else { Some("<x/>".into()) };
            }
        }
        18 => {
            if rng.chance(0.5) || doc.media.is_empty() {
                let Some(id) = doc.alloc_id() else { return };
                doc.media.push(MediaItem {
                    id: MediaId(id),
                    name: "b.png".into(),
                    content_type: "image/png".into(),
                    data: Arc::new(vec![rng.below(256) as u8; 4]),
                    link: None,
                });
            } else {
                doc.media.remove(rng.below(doc.media.len()));
            }
        }
        _ => {
            // Slide-level fields: notes and hidden.
            let s = Arc::make_mut(&mut doc.slides[si]);
            s.hidden = !s.hidden;
            s.notes = TextBody { paragraphs: vec![deckcraft_model::text::Paragraph::new(&format!("n{}", rng.below(9)))], ..Default::default() };
        }
    }
}

#[test]
fn applying_a_diff_gives_the_edited_presentation_and_a_snapshot_rebuilds_it() {
    for seed in 0..300 {
        let mut rng = Rng::new(seed);
        let mut a = Replica::new(base()).unwrap();
        a.document_mut().set_id_space(Some(3));
        for round in 0..6 {
            let mut b = a.document().clone();
            for _ in 0..1 + rng.below(4) {
                random_edit(&mut b, &mut rng);
            }
            let b = Arc::new(b);
            let d = diff(&a, &b).unwrap();
            assert!(Arc::ptr_eq(d.replica.doc_arc(), &b), "the edited presentation is kept as it is");
            let mut applied = a.clone();
            applied.apply(&d.changes, Mode::Strict).unwrap_or_else(|e| panic!("seed {seed} round {round}: {e}\n{:#?}", d.changes));
            assert!(applied == d.replica, "seed {seed} round {round}: {}", crate::sim::describe(&d.replica, &applied));
            let again = Replica::from_snapshot(d.replica.snapshot().unwrap()).unwrap();
            assert!(again == d.replica, "seed {seed} round {round}: snapshot: {}", crate::sim::describe(&d.replica, &again));
            for k in d.replica.positions().values() {
                assert!(frac::validate(k).is_ok());
            }
            a = d.replica;
        }
    }
}

#[test]
fn an_untouched_edit_is_no_change_and_one_fill_is_one_write() {
    let a = Replica::new(base()).unwrap();
    let same = Arc::new(a.document().clone());
    assert!(diff(&a, &same).unwrap().changes.is_empty());
    let mut b = a.document().clone();
    let s = Arc::make_mut(&mut b.slides[0]);
    let id = s.shapes[1].id.0;
    s.shapes[1].fill = Some(Fill::Solid { color: ColorRef::rgb(Rgba::rgb(1, 2, 3)) });
    let d = diff(&a, &Arc::new(b)).unwrap();
    let slide = a.document().slides[0].id.0;
    assert!(
        matches!(d.changes.as_slice(), [Change::Set { obj: Obj::Shape(Owner::Slide(s), i), prop, .. }] if *s == slide && *i == id && prop == "fill")
    );
}

#[test]
fn a_reordered_comment_keeps_its_id_and_an_edited_one_too() {
    let a = Replica::new(base()).unwrap();
    let si = a.document().slides.iter().position(|s| !s.comments.is_empty()).unwrap();
    let slide = a.document().slides[si].id.0;
    let ids = |r: &Replica| r.children(Obj::Slide(slide)).into_iter().filter(|o| matches!(o, Obj::Comment(..))).collect::<Vec<_>>();
    let before = ids(&a);
    let mut b = a.document().clone();
    let s = Arc::make_mut(&mut b.slides[si]);
    s.comments.swap(0, 1);
    let d = diff(&a, &Arc::new(b)).unwrap();
    let after = ids(&d.replica);
    assert_eq!(after, before.iter().rev().copied().collect::<Vec<_>>(), "a reorder is a move");
    assert!(d.changes.iter().all(|c| matches!(c, Change::Move { .. })));
    let mut c = d.replica.document().clone();
    Arc::make_mut(&mut c.slides[si]).comments[0].text = "edited".into();
    let e = diff(&d.replica, &Arc::new(c)).unwrap();
    assert!(matches!(e.changes.as_slice(), [Change::Set { prop, .. }] if prop == "text"), "{:?}", e.changes);
}

#[test]
fn values_that_dont_read_or_lie_out_of_range_are_refused() {
    let a = Replica::new(base()).unwrap();
    let slide = a.document().slides[0].id.0;
    let id = a.document().slides[0].shapes[0].id.0;
    let shape = Obj::Shape(Owner::Slide(slide), id);
    let bad = [
        Change::Set { obj: shape, prop: "xfrm".into(), value: crate::Json(serde_json::json!({"x": 1e300, "y": 0, "w": 1, "h": 1})) },
        Change::Set { obj: shape, prop: "fill".into(), value: crate::Json(serde_json::json!(42)) },
        Change::Set { obj: shape, prop: "id".into(), value: crate::Json(serde_json::json!(7)) },
        Change::Set { obj: Obj::Slide(slide), prop: "shapes".into(), value: crate::Json(serde_json::json!([])) },
        Change::Move { obj: shape, parent: None, pos: "not a key".into() },
        Change::Set { obj: Obj::Shape(Owner::Slide(slide), 999_999), prop: "name".into(), value: crate::Json(serde_json::json!("x")) },
    ];
    for c in bad {
        assert!(a.clone().apply(std::slice::from_ref(&c), Mode::Strict).is_err(), "{c:?}");
    }
}

#[test]
fn a_group_cant_go_inside_itself() {
    let mut a = Replica::new(base()).unwrap();
    let s = a.document().slides.iter().find(|s| !s.comments.is_empty()).unwrap();
    let o = Owner::Slide(s.id.0);
    let g = s.shapes.iter().find(|x| matches!(x.kind, ShapeKind::Group { .. })).unwrap().id.0;
    // A group inside the group, then the outer group moved into it.
    let inner = Shape { kind: ShapeKind::Group { children: vec![], child: Xfrm::new(0.0, 0.0, 1.0, 1.0) }, ..rect(ShapeId(9999), 0.0, 0.0) };
    let value = crate::Json(serde_json::Value::Object(crate::replica::shape_fields(&inner)));
    a.apply(&[Change::Create { obj: Obj::Shape(o, 9999), parent: Some(g), pos: "a5".into(), value }], Mode::Strict).unwrap();
    let mv = Change::Move { obj: Obj::Shape(o, g), parent: Some(9999), pos: "a0".into() };
    assert!(a.clone().apply(&[mv], Mode::Strict).is_err());
}

#[test]
#[ignore = "prints how long one edit's diff takes on a large deck: cargo test -p deckcraft-collab --release -- --ignored --nocapture diff_cost"]
fn diff_cost_on_a_large_deck() {
    let mut p = base();
    let layout = p.masters[0].layouts[1].id;
    for _ in 0..200 {
        let mut s = deckcraft_model::defaults::new_slide(&mut p, layout).unwrap();
        for j in 0..40 {
            let id = ShapeId(p.alloc_id().unwrap());
            s.shapes.push(rect(id, f64::from(j), 0.0));
        }
        p.slides.push(Arc::new(s));
    }
    let a = Replica::new(p).unwrap();
    let mut b = a.document().clone();
    Arc::make_mut(&mut b.slides[100]).shapes[3].fill = Some(Fill::Solid { color: ColorRef::rgb(Rgba::rgb(9, 9, 9)) });
    let b = Arc::new(b);
    let t = std::time::Instant::now();
    let n = 20;
    for _ in 0..n {
        let d = diff(&a, &b).unwrap();
        assert_eq!(d.changes.len(), 1);
    }
    println!("{} objects: one fill diffs in {:?}", a.object_count(), t.elapsed() / n);
}
