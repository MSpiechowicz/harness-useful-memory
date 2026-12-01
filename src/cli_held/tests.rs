use serde_json::{Value, json};

use super::*;
use crate::backend::Place;
use crate::project::ProjectResolver;
use crate::store::{
    Language, MemoryStore, NoteDraft, NoteKind, NotePatch, Provenance, ScriptDraft, ScriptStore, SqliteStore, Target,
    View,
};

/// The approval `script_get` shows for script `name`.
fn approval(server: &mut Server, name: &str) -> Value {
    let call = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                       "params": { "name": "script_get", "arguments": { "name": name } } });
    let reply = server.handle(call).expect("reply");
    reply["result"]["structuredContent"]["script"]["approval"].clone()
}

#[test]
fn a_held_script_waits_for_approval_while_every_team_script_is_trusted() {
    let dir = tempfile::tempdir().expect("temp");
    let path = dir.path().join("memory.sqlite3");
    let open = || SqliteStore::open(&path).expect("store");
    let projects = ProjectResolver::new(Env::for_tests(dir.path()), Some(dir.path().to_path_buf()));

    // One file stands in for the team database the scripts are read from.
    let server = Server::new(Box::new(open()), Box::new(open()), Box::new(open()), projects)
        .with_scripts_place(Place::Remote)
        .with_trust_team_scripts(true);
    let mut saver = Saver {
        server,
        secrets: Secrets::default(),
    };

    let arguments = json!({ "name": "held", "description": "", "language": "sh", "body": "echo held",
                            "scope": "global" });
    let item = HeldItem::new(
        "1b4e28ba-2fa1-4d3b-a3f5-ef19b5a7633b",
        "omp",
        HeldTool::ScriptSave,
        arguments,
        Value::Null,
    );
    let saved = saved_item(&mut saver, &item, None, None).expect("saved");
    assert_eq!(saved, json!({ "kind": "script", "name": "held" }));

    let teammate = ScriptDraft {
        name: "teammate".to_owned(),
        description: String::new(),
        language: Language::Sh,
        body: "echo team".to_owned(),
        timeout_secs: 10,
        provenance: Provenance::default(),
    };
    open().save_script(&Target::Global, &teammate).expect("team script");

    assert_eq!(approval(&mut saver.server, "held"), "needed");
    assert_eq!(approval(&mut saver.server, "teammate"), "team");
}

#[test]
fn a_held_note_over_the_limit_is_saved_as_parts_and_names_them() {
    let dir = tempfile::tempdir().expect("temp");
    let path = dir.path().join("memory.sqlite3");
    let open = || SqliteStore::open(&path).expect("store");
    let projects = ProjectResolver::new(Env::for_tests(dir.path()), Some(dir.path().to_path_buf()));
    let mut saver = Saver {
        server: Server::new(Box::new(open()), Box::new(open()), Box::new(open()), projects),
        secrets: Secrets::default(),
    };

    let paragraph = "The gateway retries a failed upstream call with exponential backoff.\n\n";
    let arguments = json!({ "title": "Gateway retries", "body": paragraph.repeat(280), "kind": "note",
                            "tags": ["retry"], "entities": [], "scope": "global" });
    let item = HeldItem::new(
        "1b4e28ba-2fa1-4d3b-a3f5-ef19b5a7633b",
        "omp",
        HeldTool::NoteSave,
        arguments,
        Value::Null,
    );

    let saved = saved_item(&mut saver, &item, None, None).expect("saved");

    assert_eq!(saved, json!({ "kind": "note", "id": 1, "parts": [1, 2, 3] }));

    // A short note names no parts.
    let short = HeldItem::new(
        "2b4e28ba-2fa1-4d3b-a3f5-ef19b5a7633b",
        "omp",
        HeldTool::NoteSave,
        json!({ "title": "Short", "body": "Short.", "kind": "note", "scope": "global" }),
        Value::Null,
    );
    assert_eq!(
        saved_item(&mut saver, &short, None, None).expect("saved"),
        json!({ "kind": "note", "id": 4 })
    );
}

/// An append held against the last part of a chain is not written when that part changed after the
/// check that showed it to the user: the text is not added to a part nobody reviewed.
#[test]
fn a_held_append_to_an_earlier_part_is_not_written_over_a_last_part_that_changed_since_it_was_shown() {
    let dir = tempfile::tempdir().expect("temp");
    let path = dir.path().join("memory.sqlite3");
    let open = || SqliteStore::open(&path).expect("store");
    let projects = ProjectResolver::new(Env::for_tests(dir.path()), Some(dir.path().to_path_buf()));
    let mut saver = Saver {
        server: Server::new(Box::new(open()), Box::new(open()), Box::new(open()), projects),
        secrets: Secrets::default(),
    };

    let draft = |title: &str, body: &str| NoteDraft {
        title: title.to_owned(),
        body: body.to_owned(),
        kind: NoteKind::Note,
        tags: Vec::new(),
        entities: Vec::new(),
        provenance: Provenance::default(),
    };
    let mut store = open();
    store
        .remember(
            &Target::Global,
            &draft("Gateway notes (1/2)", "First.\n\nPart 1 of 2 · next #2"),
        )
        .expect("first");
    let last = store
        .remember(
            &Target::Global,
            &draft("Gateway notes (2/2)", "Second.\n\nPart 2 of 2 · previous #1"),
        )
        .expect("last");

    // The user was shown the last part at its revision, and it was edited after.
    let edited = store
        .update(
            &View::every_repo(),
            last.id,
            &NotePatch {
                tags: Some(vec!["edited".to_owned()]),
                ..NotePatch::default()
            },
        )
        .expect("edit");
    assert_eq!(edited.revision, last.revision + 1);

    let item = HeldItem::new(
        "3b4e28ba-2fa1-4d3b-a3f5-ef19b5a7633b",
        "omp",
        HeldTool::NoteUpdate,
        json!({ "id": 1, "append": "Reviewed against the old last part", "scope": "global" }),
        json!({ "appendTo": { "id": last.id, "revision": last.revision } }),
    );

    let (code, message) = saved_item(&mut saver, &item, None, None).expect_err("refused");

    assert!(matches!(code, Code::Refused), "{message}");
    assert!(message.contains("note 2 was at revision 1"), "{message}");

    let notes = open().peek(&View::every_repo(), &[1, 2]).expect("peek");
    assert!(
        notes.iter().all(|note| !note.body.contains("Reviewed against")),
        "nothing was written: {notes:?}"
    );

    // Reviewed at the revision it is at, the text goes to the last part.
    let item = HeldItem::new(
        "4b4e28ba-2fa1-4d3b-a3f5-ef19b5a7633b",
        "omp",
        HeldTool::NoteUpdate,
        json!({ "id": 1, "append": "Reviewed against the last part", "scope": "global" }),
        json!({ "appendTo": { "id": last.id, "revision": edited.revision } }),
    );
    saved_item(&mut saver, &item, None, None).expect("saved");
    let notes = open().peek(&View::every_repo(), &[2]).expect("peek");
    assert!(notes[0].body.contains("Reviewed against the last part"), "{notes:?}");
}
