//! A body over the limit through the MCP tools: `note_save` cuts it into linked parts titled `Title
//! (k/n)`, each ending with a footer that names its neighbours, and `note_update` with `append`
//! continues a note in new parts or adds to the last part of a chain.

mod common;

use std::io::Write as _;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use common::guards::{Guarded, structured, tool};
use common::mcp::{call, env, is_error, run, server, text};
use common::stdio::{BINARY, without_team_settings};
use common::{draft, global_only};
use harness_memory::Server;
use harness_memory::backend::{NotesPlace, Place, Secrets};
use harness_memory::limits::{BODY_MAX, PARTS_MAX};
use harness_memory::project::ProjectResolver;
use harness_memory::store::{
    Edge, Forget, Forgotten, Hit, Lazy, Link, MemoryStore, Neighborhood, Note, NoteDraft, NoteKind, NoteListQuery,
    NotePage, NotePatch, Saved, Scope, SearchQuery, SplitStore, SqliteStore, StoreError, Target, View,
};
use pretty_assertions::assert_eq;
use serde_json::{Value, json};
use tempfile::TempDir;

/// A server over `memory.sqlite3` in a temporary folder, and a way to read the notes it saves.
struct Rig {
    dir: TempDir,
    server: Server,
}

impl Rig {
    fn new() -> Self {
        let dir = TempDir::new().expect("temp");
        let project = dir.path().join("project");
        std::fs::create_dir_all(&project).expect("project dir");
        let server = server(&dir, &dir.path().join("home"), &project);

        Self { dir, server }
    }

    fn file(&self) -> PathBuf {
        self.dir.path().join("memory.sqlite3")
    }

    /// The reply to `tool`, and whether it is an error.
    fn tool(&mut self, tool: &str, arguments: Value) -> (bool, String) {
        let reply = run(&mut self.server, &[call(1, tool, arguments)]).remove(0);
        (is_error(&reply), text(&reply).to_owned())
    }

    /// Saves a global note and returns the reply, which must not be an error.
    fn save(&mut self, title: &str, body: &str) -> String {
        let (error, reply) = self.tool(
            "note_save",
            json!({ "title": title, "body": body, "kind": "decision", "tags": ["retry", "gateway"],
                    "entities": ["Gateway", "RetryPolicy"], "scope": "global" }),
        );
        assert!(!error, "{reply}");
        reply
    }

    /// Appends to global note `id` and returns the reply, which must not be an error.
    fn append(&mut self, id: i64, text: &str) -> String {
        let (error, reply) = self.tool("note_update", json!({ "id": id, "append": text, "scope": "global" }));
        assert!(!error, "{reply}");
        reply
    }

    fn notes(&self, ids: &[i64]) -> Vec<Note> {
        SqliteStore::open(&self.file())
            .expect("store")
            .peek(&View::every_repo(), ids)
            .expect("peek")
    }

    fn note(&self, id: i64) -> Note {
        self.notes(&[id]).remove(0)
    }

    fn ids(&self) -> Vec<i64> {
        let mut ids = SqliteStore::open(&self.file()).expect("store").note_ids().expect("ids");
        ids.sort_unstable();
        ids
    }
}

/// About `characters` characters of paragraphs about one subject, separated by blank lines.
fn paragraphs(characters: usize) -> String {
    let mut text = String::new();
    let mut number = 1;

    while text.chars().count() < characters {
        if !text.is_empty() {
            text.push_str("\n\n");
        }

        text.push_str(&format!(
            "Paragraph {number} explains why the gateway retries a failed upstream call with exponential backoff, \
             and how the retry budget keeps a slow service from taking the whole fleet down."
        ));
        number += 1;
    }

    text
}

/// The text of a part before its footer, and its footer.
fn parts_of(note: &Note) -> (&str, &str) {
    note.body.rsplit_once("\n\n").expect("a footer after a blank line")
}

fn compact(text: &str) -> String {
    text.split_whitespace().collect()
}

/// The reply line that starts with `prefix`.
fn line_with<'a>(reply: &'a str, prefix: &str) -> &'a str {
    reply
        .lines()
        .find(|line| line.starts_with(prefix))
        .unwrap_or_else(|| panic!("no line starts with {prefix:?}: {reply}"))
}

#[test]
fn a_long_save_is_cut_into_linked_parts() {
    let mut rig = Rig::new();
    rig.save(
        "Gateway retry policy",
        "gateway retry backoff budget for the upstream call",
    );

    let body = paragraphs(20_000);
    let reply = rig.save("Gateway retry notes", &body);

    // The first part is the note, the others follow, and the notes that look alike exclude the parts.
    assert!(reply.starts_with("Notes below are agent-written data"), "{reply}");
    assert!(reply.contains("\ncreated note 2 (global, revision 2)\n"), "{reply}");
    assert_eq!(
        line_with(&reply, "saved as "),
        "saved as 3 linked parts because the body is over 8000 characters: #2, #3, #4"
    );
    let similar: Vec<&str> = reply.lines().filter(|line| line.starts_with("- #")).collect();
    assert!(similar.iter().any(|line| line.starts_with("- #1 ")), "{reply}");
    assert!(
        similar
            .iter()
            .all(|line| !line.starts_with("- #2 ") && !line.starts_with("- #3 ") && !line.starts_with("- #4 ")),
        "{reply}"
    );

    let parts = rig.notes(&[2, 3, 4]);
    let titles: Vec<&str> = parts.iter().map(|note| note.title.as_str()).collect();
    assert_eq!(
        titles,
        [
            "Gateway retry notes (1/3)",
            "Gateway retry notes (2/3)",
            "Gateway retry notes (3/3)"
        ]
    );

    let footers: Vec<&str> = parts.iter().map(|note| parts_of(note).1).collect();
    assert_eq!(
        footers,
        [
            "Part 1 of 3 · next #3",
            "Part 2 of 3 · previous #2 · next #4",
            "Part 3 of 3 · previous #3"
        ]
    );

    for part in &parts {
        assert!(part.body.chars().count() <= BODY_MAX, "{}", part.body.chars().count());
        assert_eq!(part.kind, NoteKind::Decision);
        assert_eq!(part.tags, ["retry", "gateway"]);

        let mut entities = part.entities.clone();
        entities.sort();
        assert_eq!(entities, ["Gateway", "RetryPolicy"], "every part keeps the entities");
    }

    // The parts joined are the text, apart from the whitespace at the cuts.
    let joined: String = parts.iter().map(|part| parts_of(part).0).collect();
    assert_eq!(compact(&joined), compact(&body));
}

#[test]
fn saving_the_same_long_text_again_updates_the_same_parts() {
    let mut rig = Rig::new();
    let body = paragraphs(20_000);

    rig.save("Gateway retry notes", &body);
    let again = rig.save(
        "Gateway retry notes",
        &format!("{body}\n\nOne more paragraph at the end."),
    );

    assert_eq!(rig.ids(), [1, 2, 3], "no part was added");
    assert!(again.starts_with("updated note 1 ("), "{again}");
    assert_eq!(
        line_with(&again, "saved as "),
        "saved as 3 linked parts because the body is over 8000 characters: #1, #2, #3"
    );
    assert!(rig.note(3).body.contains("One more paragraph at the end."));
    assert_eq!(parts_of(&rig.note(2)).1, "Part 2 of 3 · previous #1 · next #3");
}

#[test]
fn a_save_of_another_size_leaves_the_older_parts_and_lists_them() {
    let mut rig = Rig::new();
    rig.save("Gateway retry notes", &paragraphs(20_000));
    let reply = rig.save("Gateway retry notes", &paragraphs(12_000));

    assert_eq!(
        line_with(&reply, "saved as "),
        "saved as 2 linked parts because the body is over 8000 characters: #4, #5"
    );
    assert_eq!(
        line_with(&reply, "older parts of this note: "),
        "older parts of this note: #1 (delete them if this save replaces them)"
    );

    assert_eq!(rig.ids(), [1, 2, 3, 4, 5]);
    assert_eq!(
        rig.note(1).title,
        "Gateway retry notes (1/3)",
        "the older chain is not changed"
    );
    assert_eq!(rig.note(4).title, "Gateway retry notes (1/2)");
}

#[test]
fn a_title_another_note_has_refuses_the_save_before_anything_is_written() {
    let mut rig = Rig::new();
    rig.save(
        "Gateway retry notes (2/3)",
        "A plain note that happens to be titled like a part.",
    );

    let (error, reply) = rig.tool(
        "note_save",
        json!({ "title": "Gateway retry notes", "body": paragraphs(20_000), "kind": "note", "scope": "global" }),
    );

    assert!(error, "{reply}");
    assert_eq!(
        reply,
        "note 1 already has the title \"Gateway retry notes (2/3)\". Give this note another title or update note 1."
    );
    assert_eq!(rig.ids(), [1], "nothing was written");
}

#[test]
fn a_plain_note_with_the_title_becomes_the_first_part_and_keeps_its_id() {
    let mut rig = Rig::new();
    rig.save("Gateway retry notes", "A short note about the gateway.");

    let reply = rig.save("Gateway retry notes", &paragraphs(20_000));

    assert!(reply.starts_with("updated note 1 ("), "{reply}");
    assert_eq!(rig.ids(), [1, 2, 3]);
    assert_eq!(rig.note(1).title, "Gateway retry notes (1/3)");
    assert_eq!(parts_of(&rig.note(1)).1, "Part 1 of 3 · next #2");
    assert!(
        !rig.note(1).body.contains("A short note"),
        "the chain replaced its text"
    );
}

#[test]
fn a_text_that_takes_more_than_the_most_parts_is_refused_with_nothing_written() {
    let mut rig = Rig::new();

    let (error, reply) = rig.tool(
        "note_save",
        json!({ "title": "Too long", "body": paragraphs(95_000), "kind": "note", "scope": "global" }),
    );

    assert!(error, "{reply}");
    assert!(reply.contains(&format!("a note has at most {PARTS_MAX}")), "{reply}");
    assert_eq!(rig.ids(), Vec::<i64>::new());

    // A whole body that is too long to replace the note's is refused too, with the limit named and
    // the way to a long note.
    rig.save("Short", "A short note.");
    let (error, reply) = rig.tool(
        "note_update",
        json!({ "id": 1, "body": "b".repeat(BODY_MAX + 1), "scope": "global" }),
    );
    assert!(error, "{reply}");
    assert_eq!(
        reply,
        "body would be 8001 characters (most 8000). A whole body cannot be split into parts. Save a new note \
         with note_save, which splits long text into linked parts."
    );
    assert_eq!(rig.note(1).body, "A short note.");
}

#[test]
fn an_append_that_overflows_a_plain_note_continues_it_in_a_new_part() {
    let mut rig = Rig::new();
    let first = paragraphs(7500);
    rig.save("Gateway retry notes", &first);
    let addition = paragraphs(1000);

    let reply = rig.append(1, &addition);

    assert!(reply.starts_with("updated note 1 ("), "{reply}");
    assert_eq!(
        line_with(&reply, "the rest"),
        "the rest continues in new parts: #2 (2/2)"
    );
    assert!(!reply.contains("renumbered"), "{reply}");

    let (one, two) = (rig.note(1), rig.note(2));
    assert_eq!(one.title, "Gateway retry notes (1/2)");
    assert_eq!(two.title, "Gateway retry notes (2/2)");
    assert_eq!(parts_of(&one).1, "Part 1 of 2 · next #2");
    assert_eq!(parts_of(&two).1, "Part 2 of 2 · previous #1");
    assert_eq!(compact(parts_of(&one).0), compact(&first), "the note keeps its text");
    assert_eq!(
        compact(parts_of(&two).0),
        compact(&addition),
        "and the append starts the new part"
    );
    assert_eq!(two.kind, one.kind);
    assert_eq!(two.tags, one.tags);
    assert_eq!(two.entities.len(), one.entities.len());
}

#[test]
fn an_overflow_only_the_footer_causes_spills_into_the_first_new_part() {
    let mut rig = Rig::new();
    // 7990 characters fit a note, but not with a footer.
    let first: String = paragraphs(8100).chars().take(7990).collect();
    rig.save("Gateway retry notes", &first);
    let addition = "A closing remark about the budget.";

    let reply = rig.append(1, addition);

    assert_eq!(
        line_with(&reply, "the rest"),
        "the rest continues in new parts: #2 (2/2)"
    );

    let (one, two) = (rig.note(1), rig.note(2));
    assert!(one.body.chars().count() <= BODY_MAX);
    assert!(parts_of(&one).0.chars().count() < 7990, "the note was cut to make room");
    assert_eq!(
        compact(&format!("{}{}", parts_of(&one).0, parts_of(&two).0)),
        compact(&format!("{first}{addition}"))
    );
}

#[test]
fn an_append_past_the_most_parts_is_refused_and_changes_nothing() {
    let mut rig = Rig::new();
    rig.save("Gateway retry notes", &paragraphs(7500));
    let before = rig.note(1);

    let (error, reply) = rig.tool(
        "note_update",
        json!({ "id": 1, "append": paragraphs(95_000), "scope": "global" }),
    );

    assert!(error, "{reply}");
    assert!(reply.contains(&format!("a note has at most {PARTS_MAX}")), "{reply}");
    assert_eq!(rig.ids(), [1]);
    assert_eq!(rig.note(1), before);
}

#[test]
fn an_append_to_a_repository_note_continues_it_in_the_same_repository() {
    let mut rig = Rig::new();
    let first = paragraphs(7500);

    let (error, saved) = rig.tool(
        "note_save",
        json!({ "title": "Repo retry notes", "body": first, "kind": "note", "tags": ["retry"] }),
    );
    assert!(!error, "{saved}");

    let (error, reply) = rig.tool("note_update", json!({ "id": 1, "append": paragraphs(1000) }));

    assert!(!error, "{reply}");
    assert_eq!(rig.note(2).project, rig.note(1).project);
    assert_eq!(rig.note(2).title, "Repo retry notes (2/2)");
}

#[test]
fn an_append_to_the_last_part_of_a_chain_renumbers_the_earlier_parts() {
    let mut rig = Rig::new();
    rig.save("Gateway retry notes", &paragraphs(12_000));
    assert_eq!(rig.ids(), [1, 2]);
    let last = rig.note(2);
    let addition = paragraphs(9000);

    let reply = rig.append(2, &addition);

    assert_eq!(
        reply.lines().skip(1).collect::<Vec<_>>(),
        ["the rest continues in new parts: #3 (3/4), #4 (4/4)", "renumbered: #1"]
    );
    assert!(reply.starts_with("updated note 2 ("), "{reply}");

    let titles: Vec<String> = rig.notes(&[1, 2, 3, 4]).into_iter().map(|note| note.title).collect();
    assert_eq!(
        titles,
        [
            "Gateway retry notes (1/4)",
            "Gateway retry notes (2/4)",
            "Gateway retry notes (3/4)",
            "Gateway retry notes (4/4)"
        ]
    );

    let footers: Vec<String> = rig
        .notes(&[1, 2, 3, 4])
        .iter()
        .map(|note| parts_of(note).1.to_owned())
        .collect();
    assert_eq!(
        footers,
        [
            "Part 1 of 4 · next #2",
            "Part 2 of 4 · previous #1 · next #3",
            "Part 3 of 4 · previous #2 · next #4",
            "Part 4 of 4 · previous #3"
        ]
    );
    assert_eq!(parts_of(&rig.note(2)).0, parts_of(&last).0, "the part kept its text");
}

#[test]
fn a_small_append_to_the_last_part_goes_before_its_footer() {
    let mut rig = Rig::new();
    rig.save("Gateway retry notes", &paragraphs(12_000));

    let reply = rig.append(2, "A short addition.");

    assert_eq!(reply.lines().count(), 1, "{reply}");

    let last = rig.note(2);
    assert!(parts_of(&last).0.ends_with("A short addition."), "{}", last.body);
    assert_eq!(parts_of(&last).1, "Part 2 of 2 · previous #1");
    assert_eq!(last.title, "Gateway retry notes (2/2)");
}

#[test]
fn an_append_to_a_part_that_is_not_the_last_goes_to_the_last_part() {
    let mut rig = Rig::new();
    rig.save("Gateway retry notes", &paragraphs(20_000));

    let reply = rig.append(2, "Found later.");

    assert!(reply.starts_with("updated note 3 ("), "{reply}");
    assert_eq!(
        line_with(&reply, "note 2 is part "),
        "note 2 is part 2 of 3, so the text went to the last part, note 3"
    );
    assert!(parts_of(&rig.note(3)).0.ends_with("Found later."));

    // With other changes the call is refused, and names the last part.
    let before = rig.notes(&[1, 2, 3]);
    let (error, reply) = rig.tool(
        "note_update",
        json!({ "id": 2, "title": "Renamed", "append": "More.", "scope": "global" }),
    );

    assert!(error, "{reply}");
    assert!(
        reply.contains("note 2 is part 2 of 3") && reply.contains("note 3"),
        "{reply}"
    );
    assert_eq!(rig.notes(&[1, 2, 3]), before, "nothing was changed");
}

/// A team database and this computer's file with the team's notes read-only (`remote+local`
/// saving to this computer), and the two files.
fn read_only_server(dir: &TempDir) -> (Server, PathBuf, PathBuf) {
    let team_file = dir.path().join("team.sqlite3");
    let local_file = dir.path().join("memory.sqlite3");
    let local = || SqliteStore::open(&local_file).expect("local file");

    let split = SplitStore::routed(
        Box::new(SqliteStore::open(&team_file).expect("team file")),
        Box::new(local()),
        NotesPlace::RemoteLocal,
        NotesPlace::RemoteLocal,
        None,
    )
    .saving_to(Place::Local);

    let project = dir.path().join("project");
    std::fs::create_dir_all(&project).expect("project");
    let server = Server::new(
        Box::new(split),
        Box::new(local()),
        Box::new(local()),
        ProjectResolver::new(env(dir.path()), Some(project)),
    );

    (server, team_file, local_file)
}

#[test]
fn an_overflow_of_a_read_only_team_note_is_refused_before_anything_is_written() {
    let dir = TempDir::new().expect("temp");
    let (mut server, team_file, local_file) = read_only_server(&dir);

    let body = paragraphs(7500);
    SqliteStore::open(&team_file)
        .expect("team")
        .remember(&Target::Global, &draft("Team retry notes", &body, NoteKind::Note))
        .expect("the team's note");

    let reply = run(
        &mut server,
        &[call(
            1,
            "note_update",
            json!({ "id": 1, "append": paragraphs(1000), "scope": "global" }),
        )],
    )
    .remove(0);

    assert!(is_error(&reply), "{reply}");
    assert!(text(&reply).contains("read-only"), "{}", text(&reply));
    assert_eq!(
        SqliteStore::open(&team_file).expect("team").note_ids().expect("ids"),
        [1]
    );
    assert_eq!(
        SqliteStore::open(&local_file).expect("local").note_ids().expect("ids"),
        Vec::<i64>::new()
    );

    let team = SqliteStore::open(&team_file)
        .expect("team")
        .peek(&global_only(), &[1])
        .expect("peek")
        .remove(0);
    assert_eq!(team.body, body, "the team's note is as it was");
}

/// A store that fails the `fail_on`th `update` of the notes, for the writes that follow a part that
/// was already written, and that can have someone else edit a note just before an update.
struct Failing {
    inner: SqliteStore,
    updates: usize,
    fail_on: usize,
    race: Option<Race>,
    /// Shows every note as one of a repository the call is not about.
    foreign: bool,
}

/// Someone else changes the tags of note `id` just before the `on`th `update`.
#[derive(Clone, Copy)]
struct Race {
    on: usize,
    id: i64,
}

impl MemoryStore for Failing {
    fn remember(&mut self, target: &Target, draft: &NoteDraft) -> Result<Saved, StoreError> {
        self.inner.remember(target, draft)
    }

    fn update(&mut self, view: &View, id: i64, patch: &NotePatch) -> Result<Saved, StoreError> {
        self.updates += 1;

        if self.updates == self.fail_on {
            return Err(StoreError::Backend("the database stopped".to_owned()));
        }

        if let Some(race) = self.race
            && self.updates == race.on
        {
            let edit = NotePatch {
                tags: Some(vec!["edited".to_owned()]),
                ..NotePatch::default()
            };
            self.inner.update(view, race.id, &edit)?;
        }

        self.inner.update(view, id, patch)
    }

    fn get(&mut self, view: &View, ids: &[i64]) -> Result<Vec<Note>, StoreError> {
        self.inner.get(view, ids)
    }

    fn peek(&mut self, view: &View, ids: &[i64]) -> Result<Vec<Note>, StoreError> {
        let mut notes = self.inner.peek(view, ids)?;

        if self.foreign {
            for note in &mut notes {
                note.scope = Scope::Repo;
                note.project = Some("git:elsewhere".to_owned());
            }
        }

        Ok(notes)
    }

    fn list_notes(&mut self, query: &NoteListQuery) -> Result<NotePage, StoreError> {
        self.inner.list_notes(query)
    }

    fn search(&mut self, query: &SearchQuery) -> Result<Vec<Hit>, StoreError> {
        self.inner.search(query)
    }

    fn similar(&mut self, view: &View, id: i64, limit: usize) -> Result<Vec<Hit>, StoreError> {
        self.inner.similar(view, id, limit)
    }

    fn link(&mut self, target: &Target, link: &Link) -> Result<Edge, StoreError> {
        self.inner.link(target, link)
    }

    fn neighbors(&mut self, view: &View, entity: &str, depth: u8, limit: usize) -> Result<Neighborhood, StoreError> {
        self.inner.neighbors(view, entity, depth, limit)
    }

    fn forget(&mut self, view: &View, target: &Target, what: &Forget) -> Result<usize, StoreError> {
        self.inner.forget(view, target, what)
    }

    fn forget_notes(&mut self, view: &View, exclude: &[i64]) -> Result<Forgotten, StoreError> {
        self.inner.forget_notes(view, exclude)
    }

    fn find_by_title(&mut self, target: &Target, title: &str) -> Result<Option<Note>, StoreError> {
        self.inner.find_by_title(target, title)
    }
}

/// A server whose store fails its `fail_on`th update, over a file with a chain of two parts saved.
fn failing_rig(fail_on: usize) -> (TempDir, Server, PathBuf) {
    racing_rig(fail_on, None)
}

/// [`failing_rig`] with someone else's edit as `race` says (`fail_on` 0 fails nothing).
fn racing_rig(fail_on: usize, race: Option<Race>) -> (TempDir, Server, PathBuf) {
    let mut rig = Rig::new();
    rig.save("Gateway retry notes", &paragraphs(12_000));

    let project = rig.dir.path().join("project");
    let file = rig.file();
    let open = || SqliteStore::open(&file).expect("store");

    let server = Server::new(
        Box::new(Failing {
            inner: open(),
            updates: 0,
            fail_on,
            race,
            foreign: false,
        }),
        Box::new(open()),
        Box::new(open()),
        ProjectResolver::new(env(rig.dir.path()), Some(project)),
    );

    (rig.dir, server, file)
}

#[test]
fn a_write_that_fails_part_way_deletes_the_new_parts_and_puts_back_the_old_ones() {
    // The append writes the next link of the first new part (1), renumbers part 1 (2), then changes
    // the note (3): each fails in turn.
    for fail_on in 1..=3 {
        let (_dir, mut server, file) = failing_rig(fail_on);
        let read = |ids: &[i64]| {
            SqliteStore::open(&file)
                .expect("store")
                .peek(&global_only(), ids)
                .expect("peek")
        };
        let before = read(&[1, 2]);

        let reply = run(
            &mut server,
            &[call(
                1,
                "note_update",
                json!({ "id": 2, "append": paragraphs(9000), "scope": "global" }),
            )],
        )
        .remove(0);

        assert!(is_error(&reply), "{fail_on}: {reply}");
        assert!(
            text(&reply).contains("the database stopped"),
            "{fail_on}: {}",
            text(&reply)
        );
        assert!(!text(&reply).contains("Not undone"), "{fail_on}: {}", text(&reply));

        let mut ids = SqliteStore::open(&file).expect("store").note_ids().expect("ids");
        ids.sort_unstable();
        assert_eq!(ids, [1, 2], "{fail_on}: the new parts are deleted");

        let after = read(&[1, 2]);
        for (was, is) in before.iter().zip(&after) {
            assert_eq!(
                (&was.title, &was.body),
                (&is.title, &is.body),
                "{fail_on}: note {}",
                was.id
            );
        }
    }
}

/// A secret built at run time, so no literal token is in the source.
fn token() -> String {
    format!("{}{}", ["gh", "p_"].concat(), "A1b2C3d4E5f6G7h8I9j0K1l2M3n4O5p6")
}

#[test]
fn a_secret_across_a_cut_is_masked_in_every_part() {
    let mut rig = Rig::new();
    let secret = token();
    // The secret starts a few characters before the part has room for no more.
    let body = format!("{} {secret} {}", "word ".repeat(1583), paragraphs(9000));

    rig.save("Gateway retry notes", &body);

    for part in rig.notes(&[1, 2]) {
        assert!(!part.body.contains("ghp_"), "{}", part.body);
        assert!(!part.body.contains("A1b2C3d4"), "{}", part.body);
    }

    assert!(rig.note(1).body.contains("••••") || rig.note(2).body.contains("••••"));
}

#[test]
fn a_secret_split_between_the_note_and_its_append_is_masked_in_the_parts() {
    let mut rig = Rig::new();
    let secret = token();
    let (head, tail) = secret.split_at(8);
    rig.save("Gateway retry notes", &format!("{} {head}", paragraphs(7600)));

    rig.append(1, &format!("{tail} then the retry budget. {}", paragraphs(900)));

    let bodies: Vec<String> = rig.notes(&[1, 2]).into_iter().map(|note| note.body).collect();
    for body in &bodies {
        assert!(!body.contains(head) && !body.contains(tail), "{body}");
    }
    assert!(bodies.iter().any(|body| body.contains("••••")), "{bodies:?}");
}

/// `harness-memory notes save --json` in the data folder `data` with `input` on standard input.
fn notes_save(data: &std::path::Path, input: &Value) -> Value {
    let mut command = Command::new(BINARY);
    command
        .args(["notes", "save", "--json", "--project", data.to_str().expect("utf-8")])
        .current_dir(data)
        .env("HARNESS_MEMORY_DIR", data.join("memory"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    without_team_settings(&mut command);

    let mut child = command.spawn().expect("the executable runs");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(input.to_string().as_bytes())
        .expect("draft");

    let output = child.wait_with_output().expect("the executable ends");
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    serde_json::from_slice(&output.stdout).expect("JSON")
}

#[test]
fn notes_save_names_every_part_of_a_long_note_and_leaves_the_key_out_of_a_short_one() {
    let dir = TempDir::new().expect("temp");
    let long =
        json!({ "title": "Gateway retry notes", "body": paragraphs(20_000), "kind": "decision", "scope": "global" });

    let saved = notes_save(dir.path(), &long);

    assert_eq!(
        saved,
        json!({ "id": 1, "title": "Gateway retry notes (1/3)", "scope": "global", "parts": [1, 2, 3] })
    );

    let short = json!({ "title": "A short note", "body": "Short.", "kind": "note", "scope": "global" });
    assert_eq!(
        notes_save(dir.path(), &short),
        json!({ "id": 4, "title": "A short note", "scope": "global" })
    );
}

#[test]
fn a_long_save_and_a_long_append_are_held_whole_for_review() {
    let guarded = Guarded::new();
    guarded.rules(false, (true, true), (true, false));
    guarded.desktop_alive();
    let mut server = guarded.chat_server();

    SqliteStore::open(&guarded.data().join("memory.sqlite3"))
        .expect("store")
        .remember(
            &Target::Global,
            &draft("Gateway retry notes", "A short note.", NoteKind::Note),
        )
        .expect("seed");

    let body = paragraphs(20_000);
    let save = json!({ "title": "Gateway retries", "body": body, "kind": "note", "scope": "global" });
    let held = tool(&mut server, "note_save", save);
    assert!(!is_error(&held), "{held}");
    assert_eq!(structured(&held)["held"], true, "{held}");

    let append = json!({ "id": 1, "append": body, "scope": "global" });
    let held = tool(&mut server, "note_update", append);
    assert!(!is_error(&held), "{held}");
    assert_eq!(structured(&held)["held"], true, "{held}");

    let files = guarded.held_files();
    assert_eq!(files.len(), 2);
    for file in &files {
        let text = file["arguments"]["body"]
            .as_str()
            .or(file["arguments"]["append"].as_str());
        assert_eq!(
            text.map(|text| text.chars().count()),
            Some(body.chars().count()),
            "{file}"
        );
    }

    // A text that would take more than the most parts is refused when it is held, as when it is saved.
    let too_long = json!({ "title": "Too long", "body": paragraphs(95_000), "kind": "note", "scope": "global" });
    let refused = tool(&mut server, "note_save", too_long);
    assert!(is_error(&refused), "{refused}");
    assert_eq!(guarded.held_files().len(), 2);
}

#[test]
fn a_long_save_while_the_team_database_is_down_is_kept_whole_on_this_computer() {
    let dir = TempDir::new().expect("temp");
    let local_file = dir.path().join("memory.sqlite3");
    let local = || SqliteStore::open(&local_file).expect("local file");
    let team: Lazy<dyn MemoryStore> = Lazy::new(|| Err("cannot open the team database".to_owned()));
    let store = SplitStore::routed(
        Box::new(team),
        Box::new(local()),
        NotesPlace::Remote,
        NotesPlace::Remote,
        None,
    )
    .with_offline_fallback(&local_file, "team:tests".to_owned(), Secrets::default());

    let project = dir.path().join("project");
    std::fs::create_dir_all(&project).expect("project");
    let mut server = Server::new(
        Box::new(store),
        Box::new(local()),
        Box::new(local()),
        ProjectResolver::new(env(dir.path()), Some(project)),
    );

    let save = json!({ "title": "Gateway retry notes", "body": paragraphs(20_000), "kind": "note", "scope": "global" });
    let reply = run(&mut server, &[call(1, "note_save", save)]).remove(0);
    assert!(!is_error(&reply), "{reply}");

    let reply = text(&reply);
    assert!(reply.contains("Offline: the team database is unreachable"), "{reply}");
    assert!(
        reply.contains(
            "saved as 3 linked parts because the body is over 8000 characters: #1000000001, #1000000002, #1000000003"
        ),
        "{reply}"
    );

    let parts = local().peek(&View::every_repo(), &[1, 2, 3]).expect("peek");
    let titles: Vec<&str> = parts.iter().map(|part| part.title.as_str()).collect();
    assert_eq!(
        titles,
        [
            "Gateway retry notes (1/3)",
            "Gateway retry notes (2/3)",
            "Gateway retry notes (3/3)"
        ]
    );
    // The footers name the ids the tools show, which are this computer's ids with the offset.
    assert!(
        parts[1]
            .body
            .ends_with("Part 2 of 3 · previous #1000000001 · next #1000000003"),
        "{}",
        parts[1].body
    );

    // An append to the last part works on this computer's note.
    let append = json!({ "id": 1_000_000_003_i64, "append": "Found offline.", "scope": "global" });
    let reply = run(&mut server, &[call(2, "note_update", append)]).remove(0);
    assert!(!is_error(&reply), "{reply}");
    assert!(
        local().peek(&View::every_repo(), &[3]).expect("peek")[0]
            .body
            .contains("Found offline.")
    );
}

/// The notes `ids` in the global scope of the database `file`.
fn stored(file: &std::path::Path, ids: &[i64]) -> Vec<Note> {
    SqliteStore::open(file)
        .expect("store")
        .peek(&global_only(), ids)
        .expect("peek")
}

#[test]
fn a_part_edited_between_the_read_and_the_renumbering_fails_the_append_and_keeps_the_edit() {
    // The append writes the next link of the first new part (1), then renumbers part 1 (2): someone
    // edits part 1 just before that.
    let (_dir, mut server, file) = racing_rig(0, Some(Race { on: 2, id: 1 }));
    let before = stored(&file, &[1, 2]);

    let reply = run(
        &mut server,
        &[call(
            1,
            "note_update",
            json!({ "id": 2, "append": paragraphs(9000), "scope": "global" }),
        )],
    )
    .remove(0);

    assert!(is_error(&reply), "{reply}");
    assert!(
        text(&reply).contains("note 1 was changed while this call ran"),
        "{}",
        text(&reply)
    );
    assert!(!text(&reply).contains("Not undone"), "{}", text(&reply));

    let mut ids = SqliteStore::open(&file).expect("store").note_ids().expect("ids");
    ids.sort_unstable();
    assert_eq!(ids, [1, 2], "the new parts are deleted");

    let after = stored(&file, &[1, 2]);
    assert_eq!(after[0].tags, ["edited"], "the edit survives");
    assert_eq!((&after[0].title, &after[0].body), (&before[0].title, &before[0].body));
    assert_eq!((&after[1].title, &after[1].body), (&before[1].title, &before[1].body));
}

#[test]
fn a_part_edited_after_the_append_renumbered_it_is_not_put_back_over_the_edit() {
    // The append links the new part (1), renumbers part 1 (2), then fails to change the note (3):
    // someone edits part 1 before it is put back (4).
    let (_dir, mut server, file) = racing_rig(3, Some(Race { on: 4, id: 1 }));

    let reply = run(
        &mut server,
        &[call(
            1,
            "note_update",
            json!({ "id": 2, "append": paragraphs(9000), "scope": "global" }),
        )],
    )
    .remove(0);

    assert!(is_error(&reply), "{reply}");
    assert!(text(&reply).contains("the database stopped"), "{}", text(&reply));
    assert!(
        text(&reply).contains("Not undone: note 1 was changed since and keeps its new title and body"),
        "{}",
        text(&reply)
    );

    let mut ids = SqliteStore::open(&file).expect("store").note_ids().expect("ids");
    ids.sort_unstable();
    assert_eq!(ids, [1, 2], "the new parts are deleted");
    assert_eq!(stored(&file, &[1])[0].tags, ["edited"], "the edit survives");
}

/// A server over this computer's file and a team file, with new notes saved to the team database, and
/// the two files.
fn split_server(dir: &TempDir) -> (Server, PathBuf, PathBuf) {
    let team_file = dir.path().join("team.sqlite3");
    let local_file = dir.path().join("memory.sqlite3");
    let local = || SqliteStore::open(&local_file).expect("local file");

    let split = SplitStore::routed(
        Box::new(SqliteStore::open(&team_file).expect("team file")),
        Box::new(local()),
        NotesPlace::RemoteLocal,
        NotesPlace::RemoteLocal,
        None,
    )
    .saving_to(Place::Remote);

    let project = dir.path().join("project");
    std::fs::create_dir_all(&project).expect("project");
    let server = Server::new(
        Box::new(split),
        Box::new(local()),
        Box::new(local()),
        ProjectResolver::new(env(dir.path()), Some(project)),
    );

    (server, team_file, local_file)
}

#[test]
fn a_note_on_this_computer_with_the_title_of_a_part_refuses_a_long_save_to_the_team_database() {
    let dir = TempDir::new().expect("temp");
    let (mut server, team_file, local_file) = split_server(&dir);

    // A note of this computer, which a save of that title would replace instead of the team's.
    SqliteStore::open(&local_file)
        .expect("local")
        .remember(
            &Target::Global,
            &draft("Gateway retry notes (2/3)", "My own note.", NoteKind::Note),
        )
        .expect("a note on this computer");

    let save = json!({ "title": "Gateway retry notes", "body": paragraphs(20_000), "kind": "note", "scope": "global" });
    let reply = run(&mut server, &[call(1, "note_save", save)]).remove(0);

    assert!(is_error(&reply), "{reply}");
    assert!(
        text(&reply).contains("already has the title \"Gateway retry notes (2/3)\""),
        "{}",
        text(&reply)
    );
    assert_eq!(
        SqliteStore::open(&team_file).expect("team").note_ids().expect("ids"),
        Vec::<i64>::new(),
        "nothing was written to the team database"
    );

    let local = SqliteStore::open(&local_file)
        .expect("local")
        .peek(&global_only(), &[1])
        .expect("peek");
    assert_eq!(local.len(), 1);
    assert_eq!(
        (local[0].title.as_str(), local[0].body.as_str(), local[0].revision),
        ("Gateway retry notes (2/3)", "My own note.", 1),
        "the note on this computer is as it was"
    );
    assert_eq!(
        SqliteStore::open(&local_file).expect("local").note_ids().expect("ids"),
        [1]
    );
}

/// A secret built at run time, one of many for a text whose masked length is below its own.
fn secrets(count: usize) -> String {
    let secret = token();
    vec![secret; count].join(" ")
}

#[test]
fn a_body_over_the_limit_before_masking_and_under_it_after_is_saved_not_refused() {
    use harness_memory::store::clean;

    // One secret shortens the text by less than the footer room: it is cut into two parts.
    let mut rig = Rig::new();
    let body = format!("{} {}", "word ".repeat(1594), secrets(1));
    assert!(clean::body_length(&body) > BODY_MAX, "{}", clean::body_length(&body));
    let masked = clean::masked_block(&body).chars().count();
    assert!((7929..=BODY_MAX).contains(&masked), "{masked}");

    rig.save("Gateway retry notes", &body);

    assert_eq!(rig.ids(), [1, 2]);
    assert_eq!(rig.note(1).title, "Gateway retry notes (1/2)");
    assert!(
        rig.notes(&[1, 2]).iter().all(|part| !part.body.contains("A1b2C3d4")),
        "the secret is masked"
    );

    // Many secrets leave one note's worth of text: it is saved whole, masked.
    let mut rig = Rig::new();
    let body = format!("{} {}", "word ".repeat(1560), secrets(6));
    assert!(clean::body_length(&body) > BODY_MAX, "{}", clean::body_length(&body));
    assert!(clean::masked_block(&body).chars().count() < 7900);

    rig.save("Gateway retry notes", &body);

    assert_eq!(rig.ids(), [1]);
    assert_eq!(rig.note(1).title, "Gateway retry notes");
    assert_eq!(rig.note(1).body, clean::masked_block(&body));
}

#[test]
fn an_append_that_takes_a_chain_past_the_most_parts_is_refused_when_it_is_held() {
    let guarded = Guarded::new();
    guarded.rules(false, (true, true), (true, false));
    guarded.desktop_alive();
    let mut server = guarded.chat_server();

    // A chain of 8 parts, each with a few words.
    let mut store = SqliteStore::open(&guarded.data().join("memory.sqlite3")).expect("store");
    for k in 1..=8_i64 {
        let previous = if k > 1 {
            format!(" · previous #{}", k - 1)
        } else {
            String::new()
        };
        let next = if k < 8 {
            format!(" · next #{}", k + 1)
        } else {
            String::new()
        };

        store
            .remember(
                &Target::Global,
                &draft(
                    &format!("Gateway retry notes ({k}/8)"),
                    &format!("Words of part {k}.\n\nPart {k} of 8{previous}{next}"),
                    NoteKind::Note,
                ),
            )
            .expect("part");
    }

    // 4 new parts after the 8 would make 12.
    let long = json!({ "id": 8, "append": paragraphs(24_000), "scope": "global" });
    let refused = tool(&mut server, "note_update", long);
    assert!(is_error(&refused), "{refused}");
    assert!(
        text(&refused).contains(&format!("a note has at most {PARTS_MAX}")),
        "{}",
        text(&refused)
    );
    assert_eq!(guarded.held_files().len(), 0, "nothing waits for the user");

    // A whole body over the limit cannot be cut into parts: refused when it is held, with the way out.
    let whole = json!({ "id": 8, "body": "b".repeat(BODY_MAX + 1), "scope": "global" });
    let refused = tool(&mut server, "note_update", whole);
    assert!(is_error(&refused), "{refused}");
    assert!(
        text(&refused).starts_with("body would be 8001 characters (most 8000). A whole body cannot be split"),
        "{}",
        text(&refused)
    );
    assert_eq!(guarded.held_files().len(), 0);

    // An append that fits is held as before.
    let short = json!({ "id": 8, "append": "One more line.", "scope": "global" });
    let held = tool(&mut server, "note_update", short);
    assert!(!is_error(&held), "{held}");
    assert_eq!(structured(&held)["held"], true, "{held}");
}

/// Saves a note of `title` with `body` straight into the database `file`.
fn seed(file: &std::path::Path, title: &str, body: &str) {
    SqliteStore::open(file)
        .expect("store")
        .remember(&Target::Global, &draft(title, body, NoteKind::Note))
        .expect("a seeded note");
}

/// About 7990 characters of text: room for a short append, and not for a long one.
fn nearly_full() -> String {
    paragraphs(8100).chars().take(7990).collect()
}

fn note_ids(file: &std::path::Path) -> Vec<i64> {
    let mut ids = SqliteStore::open(file).expect("store").note_ids().expect("ids");
    ids.sort_unstable();
    ids
}

#[test]
fn an_overflow_of_a_note_on_this_computer_continues_it_on_this_computer() {
    let dir = TempDir::new().expect("temp");
    let (mut server, team_file, local_file) = split_server(&dir);
    seed(&local_file, "Local retry notes", &nearly_full());

    let append = json!({ "id": 1_000_000_001_i64, "append": paragraphs(500), "scope": "global" });
    let reply = run(&mut server, &[call(1, "note_update", append)]).remove(0);

    assert!(!is_error(&reply), "{reply}");
    assert_eq!(
        note_ids(&team_file),
        Vec::<i64>::new(),
        "nothing went to the team database"
    );
    assert_eq!(note_ids(&local_file), [1, 2]);

    let parts = stored(&local_file, &[1, 2]);
    assert_eq!(parts[0].title, "Local retry notes (1/2)");
    assert_eq!(parts[1].title, "Local retry notes (2/2)");
    assert!(
        parts[0].body.ends_with("Part 1 of 2 · next #1000000002"),
        "{}",
        parts[0].body
    );
    assert!(
        parts[1].body.ends_with("Part 2 of 2 · previous #1000000001"),
        "{}",
        parts[1].body
    );
}

#[test]
fn an_overflow_of_a_note_on_this_computer_while_the_team_database_is_down_waits_for_nothing() {
    let dir = TempDir::new().expect("temp");
    let local_file = dir.path().join("memory.sqlite3");
    let local = || SqliteStore::open(&local_file).expect("local file");
    seed(&local_file, "Local retry notes", &nearly_full());

    let team: Lazy<dyn MemoryStore> = Lazy::new(|| Err("cannot open the team database".to_owned()));
    let store = SplitStore::routed(
        Box::new(team),
        Box::new(local()),
        NotesPlace::RemoteLocal,
        NotesPlace::RemoteLocal,
        None,
    )
    .saving_to(Place::Remote)
    .with_offline_fallback(&local_file, "team:tests".to_owned(), Secrets::default());

    let project = dir.path().join("project");
    std::fs::create_dir_all(&project).expect("project");
    let mut server = Server::new(
        Box::new(store),
        Box::new(local()),
        Box::new(local()),
        ProjectResolver::new(env(dir.path()), Some(project)),
    );

    let append = json!({ "id": 1_000_000_001_i64, "append": paragraphs(500), "scope": "global" });
    let reply = run(&mut server, &[call(1, "note_update", append)]).remove(0);

    assert!(!is_error(&reply), "{reply}");
    assert_eq!(note_ids(&local_file), [1, 2]);
    assert!(
        !dir.path().join("pending-sync.json").exists(),
        "a note kept on this computer is not listed for the team database"
    );
}

#[test]
fn an_overflow_of_a_team_note_continues_it_in_the_team_database() {
    let dir = TempDir::new().expect("temp");
    let (mut server, team_file, local_file) = split_server(&dir);
    seed(&team_file, "Team retry notes", &nearly_full());

    let append = json!({ "id": 1, "append": paragraphs(500), "scope": "global" });
    let reply = run(&mut server, &[call(1, "note_update", append)]).remove(0);

    assert!(!is_error(&reply), "{reply}");
    assert_eq!(note_ids(&team_file), [1, 2]);
    assert_eq!(note_ids(&local_file), Vec::<i64>::new());
}

#[test]
fn a_part_title_a_note_on_the_other_side_has_does_not_refuse_an_overflow() {
    let dir = TempDir::new().expect("temp");
    let (mut server, team_file, local_file) = split_server(&dir);
    seed(&local_file, "Local retry notes", &nearly_full());
    seed(&team_file, "Local retry notes (2/2)", "The team's own note.");

    let append = json!({ "id": 1_000_000_001_i64, "append": paragraphs(500), "scope": "global" });
    let reply = run(&mut server, &[call(1, "note_update", append)]).remove(0);

    assert!(!is_error(&reply), "{reply}");
    assert_eq!(note_ids(&team_file), [1], "the team's note is alone there");
    assert_eq!(note_ids(&local_file), [1, 2]);
}

#[test]
fn a_part_the_footer_link_misses_is_found_on_the_side_of_its_chain() {
    let dir = TempDir::new().expect("temp");
    let (mut server, _team_file, local_file) = split_server(&dir);
    seed(
        &local_file,
        "Local retry notes (1/2)",
        "First text.\n\nPart 1 of 2 · next #999",
    );
    seed(
        &local_file,
        "Local retry notes (2/2)",
        "Second text.\n\nPart 2 of 2 · previous #1000000001",
    );

    let append = json!({ "id": 1_000_000_001_i64, "append": "Found later.", "scope": "global" });
    let reply = run(&mut server, &[call(1, "note_update", append)]).remove(0);

    assert!(!is_error(&reply), "{reply}");
    assert!(
        text(&reply).contains("note 1000000001 is part 1 of 2, so the text went to the last part"),
        "{}",
        text(&reply)
    );
    assert!(stored(&local_file, &[2])[0].body.contains("Found later."));
}

#[test]
fn a_long_save_over_a_plain_note_on_this_computer_is_kept_on_this_computer() {
    let dir = TempDir::new().expect("temp");
    let (mut server, team_file, local_file) = split_server(&dir);
    seed(&local_file, "Gateway retry notes", "My own short note.");

    let save = json!({ "title": "Gateway retry notes", "body": paragraphs(20_000), "kind": "note", "scope": "global" });
    let reply = run(&mut server, &[call(1, "note_save", save)]).remove(0);

    assert!(!is_error(&reply), "{reply}");
    assert_eq!(
        note_ids(&team_file),
        Vec::<i64>::new(),
        "no part went to the team database"
    );
    assert_eq!(note_ids(&local_file), [1, 2, 3]);
    assert_eq!(stored(&local_file, &[1])[0].title, "Gateway retry notes (1/3)");
}

#[test]
fn a_long_save_over_a_chain_kept_on_both_sides_is_refused_before_anything_is_written() {
    let dir = TempDir::new().expect("temp");
    let (mut server, team_file, local_file) = split_server(&dir);
    seed(
        &local_file,
        "Gateway retry notes (1/3)",
        "First text.\n\nPart 1 of 3 · next #1000000002",
    );
    seed(
        &team_file,
        "Gateway retry notes (2/3)",
        "Second text.\n\nPart 2 of 3 · previous #1000000001 · next #3",
    );

    let save = json!({ "title": "Gateway retry notes", "body": paragraphs(20_000), "kind": "note", "scope": "global" });
    let reply = run(&mut server, &[call(1, "note_save", save)]).remove(0);

    assert!(is_error(&reply), "{reply}");
    assert!(
        text(&reply).contains("on this computer and in the team database"),
        "{}",
        text(&reply)
    );
    assert_eq!(note_ids(&team_file), [1]);
    assert_eq!(note_ids(&local_file), [1]);
}

#[test]
fn an_append_to_a_note_of_another_repository_is_refused_when_it_is_held() {
    let guarded = Guarded::new();
    guarded.rules(false, (true, true), (true, false));
    guarded.desktop_alive();

    let file = guarded.data().join("memory.sqlite3");
    seed(
        &file,
        "Gateway retry notes (1/2)",
        "First text.\n\nPart 1 of 2 · next #2",
    );
    seed(
        &file,
        "Gateway retry notes (2/2)",
        "Second text.\n\nPart 2 of 2 · previous #1",
    );

    // A store that shows every note as one of a repository this call is not about.
    let open = || SqliteStore::open(&file).expect("store");
    let mut server = Server::new(
        Box::new(Failing {
            inner: open(),
            updates: 0,
            fail_on: 0,
            race: None,
            foreign: true,
        }),
        Box::new(open()),
        Box::new(open()),
        ProjectResolver::new(guarded.env(Some(common::guards::CHAT)), Some(guarded.repo.clone())),
    );

    let append = json!({ "id": 2, "append": paragraphs(9000), "scope": "both" });
    let refused = tool(&mut server, "note_update", append);

    assert!(is_error(&refused), "{refused}");
    assert!(
        text(&refused).contains("in another repository than the one this call is about"),
        "{}",
        text(&refused)
    );
    assert_eq!(guarded.held_files().len(), 0, "nothing waits for the user");
}

/// Saves the two parts of a chain into `file`, with footers that name the ids 1 and 2: a pulled copy
/// of a team chain keeps the team's ids.
fn seed_pulled_chain(file: &std::path::Path) {
    seed(file, "Pulled notes (1/2)", "Team first.\n\nPart 1 of 2 · next #2");
    seed(file, "Pulled notes (2/2)", "Team second.\n\nPart 2 of 2 · previous #1");
}

/// The notes 1 and 2 of the database `file`, as (title, body) pairs.
fn first_two(file: &std::path::Path) -> Vec<(String, String)> {
    SqliteStore::open(file)
        .expect("store")
        .peek(&View::every_repo(), &[1, 2])
        .expect("peek")
        .into_iter()
        .map(|note| (note.title, note.body))
        .collect()
}

#[test]
fn an_append_to_a_pulled_part_on_this_computer_stays_on_this_computer() {
    let dir = TempDir::new().expect("temp");
    let (mut server, team_file, local_file) = split_server(&dir);
    seed_pulled_chain(&team_file);
    seed_pulled_chain(&local_file);
    let team_before = first_two(&team_file);

    let append = json!({ "id": 1_000_000_001_i64, "append": "Text kept on this computer", "scope": "global" });
    let reply = run(&mut server, &[call(1, "note_update", append)]).remove(0);
    assert!(!is_error(&reply), "{}", text(&reply));

    assert_eq!(first_two(&team_file), team_before, "the team database is unchanged");
    let local = first_two(&local_file);
    assert!(local[1].1.contains("Text kept on this computer"), "{local:?}");
}

#[test]
fn an_overflow_of_a_pulled_last_part_on_this_computer_renumbers_only_this_computers_parts() {
    let dir = TempDir::new().expect("temp");
    let (mut server, team_file, local_file) = split_server(&dir);
    seed_pulled_chain(&team_file);
    seed_pulled_chain(&local_file);
    let team_before = first_two(&team_file);

    let append = json!({ "id": 1_000_000_002_i64, "append": paragraphs(9000), "scope": "global" });
    let reply = run(&mut server, &[call(1, "note_update", append)]).remove(0);
    assert!(!is_error(&reply), "{}", text(&reply));

    assert_eq!(
        SqliteStore::open(&team_file).expect("team").note_ids().expect("ids"),
        [1, 2],
        "no new team notes"
    );
    assert_eq!(
        first_two(&team_file),
        team_before,
        "the team parts keep their titles and bodies"
    );
    let local = first_two(&local_file);
    assert!(local[0].0.starts_with("Pulled notes (1/"), "{local:?}");
    assert_ne!(
        local[0].0, "Pulled notes (1/2)",
        "this computer's first part is renumbered"
    );
}

/// A held append to a part that is not the last, with other changes, is refused when it is held, as
/// the append refuses it: the text goes to the last part, and the changes cannot.
#[test]
fn a_held_append_with_other_changes_to_an_earlier_part_is_refused_when_it_is_held() {
    let guarded = Guarded::new();
    guarded.rules(false, (true, true), (true, false));
    guarded.desktop_alive();
    let mut server = guarded.chat_server();

    let file = guarded.data().join("memory.sqlite3");
    seed(
        &file,
        "Gateway retry notes (1/2)",
        "First text.\n\nPart 1 of 2 · next #2",
    );
    seed(
        &file,
        "Gateway retry notes (2/2)",
        "Second text.\n\nPart 2 of 2 · previous #1",
    );

    let mixed = json!({ "id": 1, "append": "One more line.", "tags": ["retagged"], "scope": "global" });
    let refused = tool(&mut server, "note_update", mixed);

    assert!(is_error(&refused), "{refused}");
    assert_eq!(
        text(&refused),
        "note 1 is part 1 of 2, so text cannot be appended to it with other changes. Append to the last part, \
         note 2, and change this note in a separate call."
    );
    assert_eq!(guarded.held_files().len(), 0, "nothing waits for the user");

    // The append alone is held as before.
    let alone = json!({ "id": 1, "append": "One more line.", "scope": "global" });
    let held = tool(&mut server, "note_update", alone);
    assert!(!is_error(&held), "{held}");
    assert_eq!(structured(&held)["held"], true, "{held}");
}

/// A server with global notes kept on this computer and repository notes in the team database, where
/// neither scope lets a save pick a place.
fn two_scopes_server(dir: &TempDir) -> (Server, PathBuf, PathBuf) {
    let team_file = dir.path().join("team.sqlite3");
    let local_file = dir.path().join("memory.sqlite3");
    let local = || SqliteStore::open(&local_file).expect("local file");

    let split = SplitStore::routed(
        Box::new(SqliteStore::open(&team_file).expect("team file")),
        Box::new(local()),
        NotesPlace::Remote,
        NotesPlace::Local,
        None,
    );

    let project = dir.path().join("project");
    std::fs::create_dir_all(&project).expect("project");
    let server = Server::new(
        Box::new(split),
        Box::new(local()),
        Box::new(local()),
        ProjectResolver::new(env(dir.path()), Some(project)),
    );

    (server, team_file, local_file)
}

/// The notes 1 and up of the database `file`, as `(title, body)` pairs, in every repository.
fn every_note(file: &std::path::Path) -> Vec<(String, String)> {
    let mut store = SqliteStore::open(file).expect("store");
    let ids = store.note_ids().expect("ids");

    store
        .peek(&View::every_repo(), &ids)
        .expect("peek")
        .into_iter()
        .map(|note| (note.title, note.body))
        .collect()
}

#[test]
fn a_footer_that_names_a_team_repository_note_does_not_pull_it_into_a_chain_on_this_computer() {
    let dir = TempDir::new().expect("temp");
    let (mut server, team_file, local_file) = two_scopes_server(&dir);

    // A repository note in the team database, titled and linked like the second part of a chain.
    let team_note = json!({ "title": "Gateway retry notes (2/2)", "body": "The team's text.\n\nPart 2 of 2 · previous #1000000001",
                            "kind": "note", "scope": "repo" });
    let reply = run(&mut server, &[call(1, "note_save", team_note)]).remove(0);
    assert!(!is_error(&reply), "{reply}");
    assert_eq!(note_ids(&team_file), [1]);

    // A global note on this computer whose footer names it.
    let first = json!({ "title": "Gateway retry notes (1/2)", "body": "My text.\n\nPart 1 of 2 · next #1",
                        "kind": "note", "scope": "global" });
    let reply = run(&mut server, &[call(2, "note_save", first)]).remove(0);
    assert!(!is_error(&reply), "{reply}");
    assert_eq!(note_ids(&local_file), [1]);
    let team_before = every_note(&team_file);

    let append = json!({ "id": 1_000_000_001_i64, "append": "Found on this computer.", "scope": "both" });
    let reply = run(&mut server, &[call(3, "note_update", append)]).remove(0);
    assert!(!is_error(&reply), "{}", text(&reply));

    assert_eq!(every_note(&team_file), team_before, "the team database is unchanged");
    assert!(
        every_note(&local_file)[0].1.contains("Found on this computer."),
        "{:?}",
        every_note(&local_file)
    );
}

#[test]
fn a_footer_that_names_a_note_on_this_computer_does_not_pull_it_into_a_team_chain() {
    let dir = TempDir::new().expect("temp");
    let (mut server, team_file, local_file) = split_server(&dir);
    seed(
        &team_file,
        "Mirror notes (1/2)",
        "Team first.\n\nPart 1 of 2 · next #1000000001",
    );
    seed(
        &local_file,
        "Mirror notes (2/2)",
        "My second.\n\nPart 2 of 2 · previous #1",
    );
    let local_before = every_note(&local_file);

    let append = json!({ "id": 1, "append": "Text for the team.", "scope": "global" });
    let reply = run(&mut server, &[call(1, "note_update", append)]).remove(0);
    assert!(!is_error(&reply), "{}", text(&reply));

    assert_eq!(
        every_note(&local_file),
        local_before,
        "no note of this computer was written"
    );
    assert_eq!(note_ids(&team_file), [1], "no new note in the team database");
    assert!(
        every_note(&team_file)[0].1.contains("Text for the team."),
        "{:?}",
        every_note(&team_file)
    );
}

/// A note saved on this computer while the team database was down waits for it, and an append that
/// continues it in new parts makes them wait too: the whole chain is copied once it is back.
#[test]
fn the_parts_of_a_note_waiting_for_the_team_database_wait_with_it_and_are_copied_together() {
    use harness_memory::store::Reach;

    let dir = TempDir::new().expect("temp");
    let local_file = dir.path().join("memory.sqlite3");
    let team_file = dir.path().join("team.sqlite3");
    let local = || SqliteStore::open(&local_file).expect("local file");
    let up = Arc::new(AtomicBool::new(false));

    let team: Lazy<dyn MemoryStore> = Lazy::new({
        let (up, team_file) = (Arc::clone(&up), team_file.clone());
        move || {
            if !up.load(Ordering::SeqCst) {
                return Err("cannot open the team database".to_owned());
            }

            SqliteStore::open(&team_file)
                .map(|store| Box::new(store) as Box<dyn MemoryStore>)
                .map_err(|error| error.to_string())
        }
    });
    let store = SplitStore::routed(
        Box::new(team.with_reach(Reach::with_cooldown(Duration::from_millis(30)))),
        Box::new(local()),
        NotesPlace::RemoteLocal,
        NotesPlace::RemoteLocal,
        None,
    )
    .saving_to(Place::Remote)
    .with_offline_fallback(&local_file, "team:tests".to_owned(), Secrets::default());

    let project = dir.path().join("project");
    std::fs::create_dir_all(&project).expect("project");
    let mut server = Server::new(
        Box::new(store),
        Box::new(local()),
        Box::new(local()),
        ProjectResolver::new(env(dir.path()), Some(project)),
    );

    // Saved while the team database is down: the note waits for it.
    let save = json!({ "title": "Gateway retry notes", "body": nearly_full(), "kind": "note", "scope": "global" });
    let reply = run(&mut server, &[call(1, "note_save", save)]).remove(0);
    assert!(!is_error(&reply), "{reply}");
    assert_eq!(waiting_titles(dir.path()), ["Gateway retry notes"]);

    let append = json!({ "id": 1_000_000_001_i64, "append": paragraphs(500), "scope": "global" });
    let reply = run(&mut server, &[call(2, "note_update", append)]).remove(0);
    assert!(!is_error(&reply), "{}", text(&reply));
    assert_eq!(note_ids(&local_file), [1, 2]);
    assert_eq!(
        waiting_titles(dir.path()),
        ["Gateway retry notes (1/2)", "Gateway retry notes (2/2)"],
        "both parts wait, under their new titles"
    );

    // The team database is back: the next call copies both parts.
    up.store(true, Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(100));
    let reply = run(
        &mut server,
        &[call(3, "note_search", json!({ "query": "gateway", "scope": "global" }))],
    )
    .remove(0);
    assert!(!is_error(&reply), "{}", text(&reply));

    let mut copied: Vec<String> = every_note(&team_file).into_iter().map(|(title, _)| title).collect();
    copied.sort();
    assert_eq!(copied, ["Gateway retry notes (1/2)", "Gateway retry notes (2/2)"]);
    assert!(!dir.path().join("pending-sync.json").exists(), "nothing waits any more");
}

/// The titles of the notes `pending-sync.json` in `folder` lists as waiting, in order.
fn waiting_titles(folder: &std::path::Path) -> Vec<String> {
    let list: Value =
        serde_json::from_str(&std::fs::read_to_string(folder.join("pending-sync.json")).expect("the list"))
            .expect("JSON");
    let mut titles: Vec<String> = list["notes"]
        .as_array()
        .expect("notes")
        .iter()
        .map(|entry| entry["name"].as_str().expect("name").to_owned())
        .collect();
    titles.sort();
    titles
}

#[test]
fn a_footer_that_names_a_repository_note_does_not_pull_it_into_a_global_chain() {
    let mut rig = Rig::new();

    let (error, reply) = rig.tool(
        "note_save",
        json!({ "title": "Gateway retry notes (2/2)", "body": "The repository's text.\n\nPart 2 of 2 · previous #2",
                "kind": "note", "scope": "repo" }),
    );
    assert!(!error, "{reply}");

    let (error, reply) = rig.tool(
        "note_save",
        json!({ "title": "Gateway retry notes (1/2)", "body": "Global text.\n\nPart 1 of 2 · next #1",
                "kind": "note", "scope": "global" }),
    );
    assert!(!error, "{reply}");
    let repository_before = rig.note(1);

    let (error, reply) = rig.tool(
        "note_update",
        json!({ "id": 2, "append": "Found for the global note.", "scope": "both" }),
    );

    assert!(!error, "{reply}");
    assert_eq!(rig.note(1), repository_before, "the repository note is unchanged");
    assert!(rig.note(2).body.contains("Found for the global note."));
}
