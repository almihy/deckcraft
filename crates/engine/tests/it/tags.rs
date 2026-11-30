//! Tags written by command survive a save and reopen in both formats, and undo as one step.

use deckcraft_engine::Session;
use serde_json::{Value, json};

fn tagged() -> (Session, Value) {
    let mut s = Session::with_new();
    s.execute("slide.new", &json!({"layout": "blank"})).expect("slide");
    let id = s.execute("shape.insert", &json!({"preset": "rect", "rect": [100, 100, 200, 100]})).expect("shape")["id"].clone();
    s.execute("shape.tags", &json!({"id": id, "set": {"host:block": "plan-7", "host:ref": "a1"}})).expect("shape tags");
    s.execute("shape.tags", &json!({"id": id, "set": {"HOST:REF": "a2"}, "remove": ["missing"]})).expect("shape tags again");
    s.execute("slide.tags", &json!({"set": {"host:task": "t-42"}})).expect("slide tags");
    (s, id)
}

#[test]
fn tags_set_by_command_survive_deckcraft_and_pptx() {
    for format in ["deckcraft", "pptx"] {
        let (mut s, id) = tagged();
        let index = s.doc().expect("doc").selection.slide;
        let data = s.execute("file.saveBytes", &json!({"format": format})).expect("save")["data"].clone();
        s.execute("file.openBytes", &json!({"name": format!("tags.{format}"), "data": data})).expect("reopen");
        let slide = s.execute("slide.inspect", &json!({"index": index})).expect("slide");
        assert_eq!(slide["tags"], json!({"host:task": "t-42"}), "{format}: slide tags come back");
        let shape = slide["shapes"].as_array().expect("shapes").iter().find(|sh| sh["id"] == id).cloned().expect("the tagged shape");
        // Setting a name in another case changes the tag already there, as PowerPoint matches names.
        assert_eq!(shape["tags"], json!({"host:block": "plan-7", "host:ref": "a2"}), "{format}: shape tags come back");
    }
}

#[test]
fn tag_edits_undo_and_reads_add_no_step() {
    let (mut s, id) = tagged();
    let steps = s.doc().expect("doc").history.undo.len();
    let read = s.execute("shape.tags", &json!({"id": id})).expect("read");
    assert_eq!(read["tags"]["host:block"], "plan-7");
    assert_eq!(s.doc().expect("doc").history.undo.len(), steps, "a read is not an undo step");
    s.execute("shape.tags", &json!({"id": id, "remove": ["host:block"]})).expect("remove");
    assert!(s.execute("shape.inspect", &json!({"id": id})).expect("inspect")["tags"].get("host:block").is_none());
    s.execute("edit.undo", &json!({})).expect("undo");
    assert_eq!(s.execute("shape.inspect", &json!({"id": id})).expect("inspect")["tags"]["host:block"], "plan-7");
    assert!(s.execute("shape.tags", &json!({"id": id, "set": {"": "x"}})).is_err(), "an empty name is refused");
}
