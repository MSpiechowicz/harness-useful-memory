//! A held `note_update` shown against a note that changed since it was held (see `held save` in
//! [`super`]).

use serde_json::{Map, Value, json};

use super::{Code, Saver};
use crate::held::{HeldItem, HeldTool};
use crate::mcp::user;
use crate::store::Note;

/// For a held `note_update`, the note as it is now (as `current`) when its title, body, kind or
/// tags differ from the held `current`, or an append that goes to the last part of its chain now
/// goes to another note or to one that changed (`appendTo`, see [`user::redirect_of`]); `None` when
/// they do not, or for another tool. A deleted
/// note is `gone`. An edited draft (`edited`) for an update held with no `current`, or one whose
/// `current` has no `revision` (as an older version held it), while the note still cannot be read,
/// is `refused`: queued with no revision it would replace the whole shared note at replay, so only
/// the update as the agent held it may wait.
pub(super) fn stale_current(
    saver: &mut Saver,
    item: &HeldItem,
    edited: Option<&Map<String, Value>>,
) -> Result<Option<Value>, (Code, String)> {
    if item.tool != HeldTool::NoteUpdate {
        return Ok(None);
    }

    let id = item.arguments.get("id").and_then(Value::as_i64).unwrap_or_default();
    let scope = item.arguments.get("scope").and_then(Value::as_str);
    let live = user::note(&mut saver.server, id, scope).map_err(|message| (Code::Refused, message))?;

    match live {
        // A team note that cannot be read now is not known to be deleted: `held save` queues it.
        None if user::unverifiable(&saver.server, id) => {
            let has_revision = item.current.get("revision").and_then(Value::as_i64).is_some();
            let edits = edited.is_some_and(|draft| !draft.is_empty());

            if !has_revision && edits {
                return Err((Code::Refused, unread_edit_message(id)));
            }

            Ok(None)
        }
        None => Err((Code::Gone, format!("note {id} was deleted since the agent changed it"))),
        Some(live) => {
            // The note the append goes to when it is the last part of the chain, not this one.
            let redirect = if item.arguments.get("append").is_some() {
                user::redirect_of(&mut saver.server, scope, &live)
            } else {
                None
            };

            // An edited body replaces the note's, and takes the append away: there is no redirect.
            let edits_body = edited.is_some_and(|draft| draft.contains_key("body"));
            // The held redirect must be the live one, also when either is absent: a chain made after
            // the hold would otherwise send the text to a note that was never shown.
            let reviewed = edits_body || item.current.get("appendTo") == redirect.as_ref();

            if reviewed && shown_as_current(&live, &item.current) {
                return Ok(None);
            }

            let mut current = user::note_current(&live);

            if let Some(redirect) = redirect {
                current["appendTo"] = redirect;
            }

            Ok(Some(current))
        }
    }
}

/// Why an edited update of a note nobody could read is not queued.
fn unread_edit_message(id: i64) -> String {
    format!(
        "note {id} cannot be read while the remote database is unreachable, so an edited update would replace \
         the whole note. Save it unedited, or wait until the remote database is back"
    )
}

/// `note N` for the note a held `note_update` changes.
pub(super) fn note_named(item: &HeldItem) -> String {
    let id = item.arguments.get("id").and_then(Value::as_i64).unwrap_or_default();
    format!("note {id}")
}

/// Why a held update is shown again against `now`, the note as it is now (see [`stale_current`]).
pub(super) fn changed_message(item: &HeldItem, now: &Value) -> String {
    let named = note_named(item);
    let same = ["title", "body", "kind", "tags"]
        .iter()
        .all(|field| now[field] == item.current[field]);

    // Only the note the append goes to changed: it is not the one the user was shown.
    if same {
        return format!("the note the agent's text goes to instead of {named} changed since the update was held");
    }

    format!("{named} changed since the agent's update was held")
}

/// True when the title, body, kind and tags of the note as it is now (`live`) are those of the
/// held `current`, the note the user is shown the update against.
fn shown_as_current(live: &Note, current: &Value) -> bool {
    current["title"] == json!(live.title)
        && current["body"] == json!(live.body)
        && current["kind"] == json!(live.kind.as_str())
        && current["tags"] == json!(live.tags)
}
