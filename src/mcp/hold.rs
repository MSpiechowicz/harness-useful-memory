//! Holding a `note_save`, `note_update` or `script_save` for the user's review (see
//! [`super::guards`] and [`crate::held`]). The arguments are checked first as the tool would
//! check them, so an invalid call gets the tool's own error and nothing waits that could not be
//! saved. They are held in normal form: only the fields the tool knows (others are dropped), the
//! scope, kind and language as the tool reads them, the note text, tags and entities and the
//! script description masked as the store masks them (a script body is kept as sent). A
//! `note_update` needs the note it changes, and records it as `current`; a `script_save` that
//! replaces a script of the same name in its scope records that script. A team note that cannot be
//! read because the team database is unreachable is held with a null `current` (the note is not
//! known to be gone): `held save` then reads the note as it is, and shows the item against it when it
//! can, or queues the change when it still cannot ([`crate::cli_held`]).

use std::path::PathBuf;

use serde_json::{Map, Value, json};

use super::Server;
use super::calls::{RememberArgs, Reply, UpdateArgs, parse};
use super::calls_scripts::{SaveArgs, draft_of};
use super::guards::{Reason, held, kind_of, refused};
use super::parts::update;
use super::parts::{check_whole_body, checked_draft, checked_patch};
use super::scope::{kind, provenance, scope_arg, target, view};
use super::script_blocks::shown_text;
use crate::held::{HeldItem, HeldStore, HeldTool, HoldError};
use crate::store::{NoteDraft, NotePatch, Provenance, ScriptRef, Target, View};
use crate::support::redact::redact_text;

/// The longest client name a held item shows.
const CLIENT_MAX: usize = 64;

/// Holds the call of `tool` with `arguments` for chat `chat`, in the data folder `data`: the
/// held reply, a refusal (`held-limit`, or `guard-unreadable` when the item cannot be written),
/// or the tool's error for arguments it would refuse. `chat_root` is the chat's project root from
/// its guard file, the item's repository when the call's own is unknown.
pub(super) fn hold(
    server: &mut Server,
    tool: HeldTool,
    arguments: &Value,
    chat: &str,
    data: PathBuf,
    chat_root: Option<String>,
) -> Reply {
    let name = tool_name(tool);

    let (normal, current) = match checked(server, tool, arguments) {
        Ok(checked) => checked,
        Err(text) => {
            return Reply {
                text,
                is_error: true,
                structured: None,
            };
        }
    };

    let client = server
        .client
        .as_deref()
        .map_or_else(|| "unknown".to_owned(), |client| shown_text(client, CLIENT_MAX));
    let (project_path, project_root) = call_folder(server, arguments);
    let repo_root = project_root.clone().or(chat_root);

    let mut item = HeldItem::new(chat, &client, tool, Value::Object(normal), current);
    item.project_path = project_path;
    item.repo_root = repo_root;
    item.project_root = Some(project_root);
    item.author = provenance(server, arguments.get("project_path").and_then(Value::as_str)).author;

    match HeldStore::in_folder(data).hold(item) {
        Ok(held_id) => held(&held_id),
        Err(HoldError::Limit) => refused(Reason::HeldLimit, kind_of(tool), name),
        Err(HoldError::Failed(_)) => refused(Reason::GuardUnreadable, kind_of(tool), name),
    }
}

fn tool_name(tool: HeldTool) -> &'static str {
    match tool {
        HeldTool::NoteSave => "note_save",
        HeldTool::NoteUpdate => "note_update",
        HeldTool::ScriptSave => "script_save",
    }
}

/// The arguments to hold, in normal form (see the module docs), and the `current` note or
/// script, after checking them as the tool would; the tool's error otherwise.
fn checked(server: &mut Server, tool: HeldTool, arguments: &Value) -> Result<(Map<String, Value>, Value), String> {
    match tool {
        HeldTool::NoteSave => note_save(server, arguments),
        HeldTool::NoteUpdate => note_update(server, arguments),
        HeldTool::ScriptSave => script_save(server, arguments),
    }
}

fn note_save(server: &mut Server, arguments: &Value) -> Result<(Map<String, Value>, Value), String> {
    let args: RememberArgs = parse(arguments.clone())?;
    let scope = scope_arg(args.scope.as_deref(), "repo")?;
    target(server, Some(scope), args.project_path.as_deref())?;

    let draft = NoteDraft {
        title: args.title,
        body: args.body,
        kind: kind(&args.kind)?,
        tags: args.tags.unwrap_or_default(),
        entities: args.entities.unwrap_or_default(),
        provenance: Provenance::default(),
    };
    let cleaned = checked_draft(&draft)?;
    let tags: Vec<&str> = cleaned.tags.split_whitespace().collect();

    let mut normal = Map::new();
    normal.insert("title".to_owned(), json!(redact_text(&draft.title)));
    normal.insert("body".to_owned(), json!(redact_text(&draft.body)));
    normal.insert("kind".to_owned(), json!(draft.kind.as_str()));
    normal.insert("tags".to_owned(), json!(tags));
    normal.insert("entities".to_owned(), json!(cleaned.entities));
    normal.insert("scope".to_owned(), json!(scope));
    insert_project_path(&mut normal, args.project_path.as_deref());

    Ok((normal, Value::Null))
}

fn note_update(server: &mut Server, arguments: &Value) -> Result<(Map<String, Value>, Value), String> {
    let args: UpdateArgs = parse(arguments.clone())?;
    let scope = args
        .scope
        .as_deref()
        .filter(|raw| !raw.trim().is_empty())
        .map(|raw| scope_arg(Some(raw), "both"))
        .transpose()?;
    let view = view(server, scope, args.project_path.as_deref())?;

    let patch = NotePatch {
        title: args.title,
        body: args.body,
        append: args.append,
        kind: args.kind.as_deref().map(kind).transpose()?,
        tags: args.tags,
        provenance: Provenance::default(),
        expected_revision: None,
    };
    check_whole_body(patch.body.as_deref())?;
    let cleaned = checked_patch(&patch)?;

    let note = server
        .store
        .peek(&view, &[args.id])
        .map_err(|error| error.to_string())?
        .into_iter()
        .next();

    // An append that would take the chain past the most parts is refused now, not when it is approved.
    if let Some(note) = &note {
        update::check_size(server, &view, note, &patch)?;
    }

    let current = match note {
        Some(note) => {
            let mut current = super::user::note_current(&note);

            // An append to a part that is not the last goes to the last part: the review records
            // which one, so an approval can tell when it has changed.
            if patch.append.is_some()
                && let Some(last) = update::redirect_of(server, &view, &note)
            {
                current["appendTo"] = last;
            }

            current
        }
        None if super::user::unverifiable(server, args.id) => Value::Null,
        None => {
            return Err(format!(
                "note {} not found in this repository or the global scope",
                args.id
            ));
        }
    };

    let mut normal = Map::new();
    normal.insert("id".to_owned(), json!(args.id));

    let texts = [
        ("title", &patch.title),
        ("body", &patch.body),
        ("append", &patch.append),
    ];

    for (field, text) in texts {
        if let Some(text) = text {
            normal.insert(field.to_owned(), json!(redact_text(text)));
        }
    }

    if let Some(kind) = patch.kind {
        normal.insert("kind".to_owned(), json!(kind.as_str()));
    }

    if let Some(tags) = cleaned.tags {
        normal.insert("tags".to_owned(), json!(tags));
    }

    if let Some(scope) = scope {
        normal.insert("scope".to_owned(), json!(scope));
    }

    insert_project_path(&mut normal, args.project_path.as_deref());

    Ok((normal, current))
}

fn script_save(server: &mut Server, arguments: &Value) -> Result<(Map<String, Value>, Value), String> {
    let args: SaveArgs = parse(arguments.clone())?;
    let project_path = args.project_path.clone();
    let (target, draft) = draft_of(server, args)?;

    let (scope_name, scope) = match &target {
        Target::Repo(key) => (
            "repo",
            View {
                repo: Some(key.clone()),
                global: false,
            },
        ),
        Target::Global => (
            "global",
            View {
                repo: None,
                global: true,
            },
        ),
    };

    let replaced = server
        .scripts
        .get_script(&scope, &ScriptRef::Name(draft.name.clone()))
        .map_err(|error| error.to_string())?;

    let current = replaced.map_or(Value::Null, |script| {
        json!({
            "name": script.summary.name,
            "description": script.summary.description,
            "language": script.summary.language.as_str(),
            "body": script.body,
            "timeoutSecs": script.summary.timeout_secs,
            "scope": script.summary.scope.as_str(),
        })
    });

    // `checked_draft` trimmed the name and masked the description as the store keeps them.
    let mut normal = Map::new();
    normal.insert("name".to_owned(), json!(draft.name));
    normal.insert("description".to_owned(), json!(draft.description));
    normal.insert("language".to_owned(), json!(draft.language.as_str()));
    normal.insert("body".to_owned(), json!(draft.body));
    normal.insert("timeout_secs".to_owned(), json!(draft.timeout_secs));
    normal.insert("scope".to_owned(), json!(scope_name));
    insert_project_path(&mut normal, project_path.as_deref());

    Ok((normal, current))
}

/// Adds `project_path`, trimmed, when it is given and not blank.
fn insert_project_path(normal: &mut Map<String, Value>, project_path: Option<&str>) {
    if let Some(path) = project_path.map(str::trim).filter(|path| !path.is_empty()) {
        normal.insert("project_path".to_owned(), json!(path));
    }
}

/// The folder the call is about (canonical) and the root of its project, as the guard checked
/// them: the call's `project_path` when it resolves, else the server's working folder.
///
/// A `project_path` that does not resolve (a `~/` path, a folder that is gone) was passed over by
/// the guard, which checked the working folder. It is dropped: no folder is kept for a later save
/// to resolve differently (`held save` expands a `~/` the guard did not), and the item stays tied
/// to the root the guard checked. The root is `None` for a folder that is no project (the home
/// folder).
fn call_folder(server: &mut Server, arguments: &Value) -> (Option<String>, Option<String>) {
    let given = arguments
        .get("project_path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|raw| !raw.is_empty());

    let usable = given.filter(|raw| server.projects.resolve(Some(raw)).is_ok());

    let folder = match given {
        Some(_) if usable.is_none() => None,
        _ => server.projects.folder(usable).ok().flatten(),
    };
    let root = server
        .projects
        .resolve(usable)
        .ok()
        .flatten()
        .map(|project| project.root);
    let text = |path: PathBuf| path.to_string_lossy().into_owned();

    (folder.map(text), root.map(text))
}
