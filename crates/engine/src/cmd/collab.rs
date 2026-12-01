//! Editing together: following someone in the live session (`collab.follow`). Presence itself
//! needs no command: the host reports the pointer and the view, the session the rest.

use serde_json::{Value, json};

use super::{CommandSpec, bad, cmd};
use crate::{Result, Session};

pub fn specs() -> Vec<CommandSpec> {
    vec![cmd!(
        query "collab.follow",
        "Follow",
        [],
        None,
        "{client?: id (absent or null: stop following)} → {following}: go to their slide and show their view as they move; going to another slide yourself stops it",
        in_session,
        follow
    )]
}

fn in_session(s: &Session) -> std::result::Result<(), String> {
    if s.collab().is_some_and(|l| l.client.is_some()) { Ok(()) } else { Err("not in a live session".into()) }
}

fn follow(s: &mut Session, p: &Value) -> Result<Value> {
    let who = match p.get("client") {
        None | Some(Value::Null) => None,
        Some(v) => Some(v.as_u64().and_then(|v| u32::try_from(v).ok()).ok_or_else(|| bad("collab.follow", "`client` is a client id"))?),
    };
    s.collab_follow(who).map_err(|e| bad("collab.follow", e))?;
    Ok(json!({"following": s.collab_following()}))
}
