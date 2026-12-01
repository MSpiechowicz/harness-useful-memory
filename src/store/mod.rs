//! The storage contract of the memory server.
//!
//! [`MemoryStore`] is what the MCP tools call; [`sqlite::SqliteStore`] is the local backend,
//! [`postgres::PostgresStore`], [`libsql::LibsqlStore`] and [`mongo::MongoStore`] are shared team
//! databases, and [`split::SplitStore`] reads notes from a team database and the local file as
//! the routing says, leaving out the team notes [`hidden::HiddenNotes`] hides on this computer
//! ([`split_scripts::SplitScripts`] does the same for scripts, with [`hidden::HiddenScripts`]).
//! Every backend validates its input against [`crate::limits`] and masks secrets with
//! `redact_text` before anything is stored (the helpers in [`clean`] do both), so callers may pass
//! raw agent text.
//!
//! [`ScriptStore`] and [`TrustStore`] (in [`scripts`]) are the script contract, [`TeamDocStore`]
//! (in [`team_docs`]) the contract of the files a team shares through the team database, with
//! [`HookStore`] (in [`hooks`]) and [`RoutineStore`] (in [`routines`]) for each kind; [`Lazy`]
//! opens a store on first use. [`listing`] holds the
//! types of [`MemoryStore::list_notes`].

pub mod author;
pub mod author_list;
pub mod clean;
pub(crate) mod extensions;
pub(crate) mod fuse;
pub mod hidden;
pub mod hooks;
pub mod lazy;
pub mod libsql;
pub mod listing;
pub mod mongo;
pub mod patience;
pub mod pending;
pub mod pending_updates;
pub mod postgres;
pub(crate) mod rank;
pub mod reach;
pub(crate) mod recheck;
pub mod routines;
pub mod scripts;
pub mod split;
pub mod split_scripts;
pub mod sqlite;
pub mod team_docs;

use std::path::PathBuf;

use crate::support::lang::Lang;

pub use author::{Author, Authors};
pub use author_list::{AuthorFacet, AuthorFilter};
pub use hidden::{HiddenEntry, HiddenNote, HiddenNotes, HiddenScripts};
pub use hooks::{HookDelete, HookDraft, HookPage, HookPut, HookStore, TeamHook, checked_hook, hook_sha256};
pub use lazy::Lazy;
pub use libsql::LibsqlStore;
pub use listing::{LangFilter, NoteListQuery, NotePage, NoteRow, NoteSort, UsefulFilter};
pub use mongo::MongoStore;
pub use patience::Patience;
pub use postgres::PostgresStore;
pub use reach::Reach;
pub use routines::{RoutineDelete, RoutineDraft, RoutinePage, RoutinePut, RoutineStore, TeamRoutine, checked_routine};
pub use scripts::{
    Language, PreviousVersion, SavedScript, Script, ScriptDraft, ScriptOrigin, ScriptRef, ScriptStore, ScriptSummary,
    TrustOrigin, TrustRecord, TrustStore, TrustedVersion, checked_draft, declares_encoding, foreign_encoding,
    foreign_encoding_error, hidden_character, hidden_character_error, is_valid_name, script_sha256, visible_body,
};
pub use split::SplitStore;
pub use split_scripts::SplitScripts;
pub use sqlite::SqliteStore;
pub(crate) use sqlite::prepare_new_file;
pub use team_docs::{DocDelete, DocDraft, DocKind, DocPage, DocPut, TeamDoc, TeamDocStore, checked_doc, doc_sha256};

/// Where a note, an entity or a relation lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// Tied to one repository.
    Repo,
    /// Shared by every repository.
    Global,
}

impl Scope {
    /// `repo` or `global`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Repo => "repo",
            Self::Global => "global",
        }
    }
}

/// The identity of a repository (see [`crate::project`]).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ProjectKey {
    /// `git:<host/owner/repo>` or `path:<canonical directory>`.
    pub key: String,
    /// The canonical work-tree (or directory) path.
    pub root: PathBuf,
    /// The normalized `origin` remote (`host/owner/repo`, no credentials).
    pub remote: Option<String>,
}

impl ProjectKey {
    /// The key that stands for every repository in a [`View`] ([`View::every_repo`]); a real key
    /// always starts with `git:` or `path:`, so it never names one.
    pub const EVERY: &'static str = "*";

    /// The key of [`View::every_repo`]: it only reads, it has no work-tree.
    pub fn every() -> Self {
        Self {
            key: Self::EVERY.to_owned(),
            root: PathBuf::new(),
            remote: None,
        }
    }

    /// Whether this is [`ProjectKey::every`].
    pub fn is_every(&self) -> bool {
        self.key == Self::EVERY
    }
}

/// The scope an operation writes to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// The given repository.
    Repo(ProjectKey),
    /// The global scope.
    Global,
}

/// What an operation may read: the current repository (when known) and/or the global scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct View {
    /// The repository whose notes are visible.
    pub repo: Option<ProjectKey>,
    /// Whether global notes are visible.
    pub global: bool,
}

impl View {
    /// Every repository's notes or scripts and the global ones, to read and to change one by id.
    /// Backends that do not know it see no repository.
    pub fn every_repo() -> Self {
        Self {
            repo: Some(ProjectKey::every()),
            global: true,
        }
    }

    /// Whether the view reads every repository.
    pub fn sees_every_repo(&self) -> bool {
        self.repo.as_ref().is_some_and(ProjectKey::is_every)
    }

    /// The scope `target` writes to, plus the global scope.
    pub fn around(target: &Target) -> Self {
        match target {
            Target::Repo(key) => Self {
                repo: Some(key.clone()),
                global: true,
            },
            Target::Global => Self {
                repo: None,
                global: true,
            },
        }
    }
}

/// The kind of a note.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoteKind {
    Outcome,
    Problem,
    Fix,
    Optimisation,
    Location,
    Decision,
    Note,
}

impl NoteKind {
    /// Every kind, in the order the tool schemas list them.
    pub const ALL: [NoteKind; 7] = [
        Self::Outcome,
        Self::Problem,
        Self::Fix,
        Self::Optimisation,
        Self::Location,
        Self::Decision,
        Self::Note,
    ];

    /// The stored name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Outcome => "outcome",
            Self::Problem => "problem",
            Self::Fix => "fix",
            Self::Optimisation => "optimisation",
            Self::Location => "location",
            Self::Decision => "decision",
            Self::Note => "note",
        }
    }

    /// Parses a stored or agent-supplied name (`optimization` is accepted too).
    pub fn parse(raw: &str) -> Option<Self> {
        let raw = raw.trim().to_lowercase();

        if raw == "optimization" {
            return Some(Self::Optimisation);
        }

        Self::ALL.into_iter().find(|kind| kind.as_str() == raw)
    }
}

/// Where the latest write to a note came from. The repository key is only an identifier (any
/// folder can claim any `origin`), so replies show this next to each note for the reader to judge.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Provenance {
    /// The canonical root of the checkout (or folder) the writer ran in, also when it named
    /// another repository with `project_path`; `None` when unknown or outside one.
    pub root: Option<PathBuf>,
    /// The client that wrote it (`clientInfo.name`).
    pub source: Option<String>,
    /// True when the agent named the repository with `project_path` and it is not the one the
    /// server runs in.
    pub via_override: bool,
    /// The person behind the write (see [`Author`]); stored as who changed the record last, and
    /// as who added it when the write creates it. `None` when no git name was found.
    pub author: Option<Author>,
    /// Only when a record is copied to another store: who added the original. A record the copy
    /// creates takes it instead of `author` as who added it (`Some(None)`: the original has no
    /// author).
    pub original_added_by: Option<Option<Author>>,
}

/// A note to create (or to update when a note with the same title exists in the scope).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoteDraft {
    pub title: String,
    pub body: String,
    pub kind: NoteKind,
    pub tags: Vec<String>,
    /// Entity names linked to the note (created in the note's scope when missing).
    pub entities: Vec<String>,
    pub provenance: Provenance,
}

/// Changes to an existing note; `None` keeps a field.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NotePatch {
    pub title: Option<String>,
    pub body: Option<String>,
    /// Text added to the end of the body (after `body` when both are given).
    pub append: Option<String>,
    pub kind: Option<NoteKind>,
    /// Replaces every tag.
    pub tags: Option<Vec<String>>,
    /// The writer, recorded on the note (an unknown one too: the note then names no writer).
    pub provenance: Provenance,
    /// When given, the change is made only if the note is still at this revision, checked in the
    /// same step as the write; any other revision fails with [`StoreError::Stale`] and nothing is
    /// changed.
    pub expected_revision: Option<i64>,
}

/// A stored note.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Note {
    pub id: i64,
    pub scope: Scope,
    /// The repository key, for repository notes.
    pub project: Option<String>,
    pub kind: NoteKind,
    pub title: String,
    pub body: String,
    pub tags: Vec<String>,
    pub entities: Vec<String>,
    pub provenance: Provenance,
    /// Unix seconds.
    pub created_at: i64,
    /// Unix seconds.
    pub updated_at: i64,
    pub revision: i64,
    pub hits: i64,
    /// The language a store looked at: `None` when it did not (an older server wrote the note, or
    /// the database has no `lang`) or was not certain.
    pub lang: Option<Lang>,
    /// How often the note was shown to an agent and found useful; `None` when the database has no
    /// such counters (a read-only role on a database an older server made).
    pub usage: Option<NoteUsage>,
    /// Who added the note and who changed it last; none when the database has no author columns
    /// (a read-only role on a database no newer server extended) or a note has none.
    pub authors: Authors,
}

/// The usefulness counters of a note: how often an agent was shown it in search results, how often
/// it said the note helped, and when it last did. Counted by [`MemoryStore::record_shown`] and
/// [`MemoryStore::record_useful`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NoteUsage {
    pub shown: i64,
    pub useful: i64,
    /// Unix seconds; `None` until an agent said the note helped.
    pub last_useful_at: Option<i64>,
}

/// Which of the notes asked for may be counted found useful ([`MemoryStore::countable`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Countable {
    /// The notes visible to the caller.
    pub visible: Vec<i64>,
    /// The notes that could not be checked (their database or the hidden list could not be read),
    /// so they are neither counted nor known to be missing.
    pub unchecked: Vec<i64>,
}

/// The result of a write to a note.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Saved {
    pub id: i64,
    /// True when the note was created, false when an existing one was updated.
    pub created: bool,
    pub revision: i64,
    pub scope: Scope,
    pub project: Option<String>,
    /// True when the change to a team note was not made yet: the team database is unreachable, so it
    /// is kept on this computer and applied when the database is back (see
    /// [`pending_updates`]). `id` is the note asked for, and `revision` is 0 (not known).
    pub queued: bool,
    /// True when the note was saved on this computer while the team database was unreachable but
    /// could not be put on the list of what waits to be copied ([`pending`]): it stays here and
    /// is not copied automatically.
    pub not_listed: bool,
}

/// A search.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchQuery {
    /// Free text; empty lists the most recent notes.
    pub text: String,
    pub view: View,
    pub kind: Option<NoteKind>,
    /// Number of rows (clamped to [`crate::limits::SEARCH_LIMIT_MAX`]).
    pub limit: usize,
    /// When set, only repository notes last written from this checkout root without
    /// `project_path` ([`Provenance::root`] equal to it, not [`Provenance::via_override`]); global
    /// notes are left out too. Memory recall searches this way.
    pub checkout: Option<PathBuf>,
    /// Note ids left out (the team notes hidden on this computer), at most
    /// [`crate::limits::HIDDEN_MAX`].
    pub exclude: Vec<i64>,
}

/// The text of a stored note and where it belongs, as the embedder reads it
/// ([`MemoryStore::notes_since`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoteText {
    pub id: i64,
    /// The repository key, `None` for a global note.
    pub project: Option<String>,
    pub title: String,
    pub body: String,
    pub tags: Vec<String>,
    /// Unix seconds.
    pub updated_at: i64,
}

/// One search row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
    pub id: i64,
    pub kind: NoteKind,
    pub scope: Scope,
    pub title: String,
    /// A short excerpt around the match (the start of the body without a query).
    pub snippet: String,
    /// Unix seconds.
    pub updated_at: i64,
    pub entities: Vec<String>,
    pub provenance: Provenance,
    /// The search score in thousandths (see `rank`), 0 for a list of recent notes or of similar
    /// notes. Hits of one query compare by it, also across databases.
    pub score_milli: u32,
    /// The factor in thousandths the score was multiplied by for the repository and for a query
    /// word naming the note (see `rank`): 1000 for none, and for a list that is not ranked. A
    /// hybrid search takes it off to rank by the keyword relevance alone, then applies it once
    /// to the fused score.
    pub boost_milli: u32,
}

impl Hit {
    /// [`Hit::boost_milli`] of a hit no boost applies to.
    pub const NO_BOOST: u32 = 1000;
}

/// Where the vectors of one physical store are searched: the notes of the repositories `projects`
/// lists (`None` is the global notes) of the store in `place`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VectorTarget {
    /// The local file or the team database. The embedder names a store by a key that only the
    /// caller knows (see `crate::embed::store_key_local`).
    pub place: crate::backend::Place,
    pub projects: Vec<Option<String>>,
    /// Added to the store's own note id to get the id this store shows (see
    /// [`crate::store::SplitStore`]).
    pub id_offset: i64,
}

impl VectorTarget {
    /// The target for the notes `view` shows in the store at `place`; `None` when it shows none
    /// the embedder can name (a view of every repository reads without a list of them).
    pub fn of_view(place: crate::backend::Place, view: &View, id_offset: i64) -> Option<Self> {
        if view.sees_every_repo() {
            return None;
        }

        let mut projects: Vec<Option<String>> = Vec::new();

        if let Some(repo) = &view.repo {
            projects.push(Some(repo.key.clone()));
        }

        if view.global {
            projects.push(None);
        }

        (!projects.is_empty()).then_some(Self {
            place,
            projects,
            id_offset,
        })
    }
}

/// A relation between two entities (`from relation to`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    pub from: String,
    pub relation: String,
    pub to: String,
    /// A note explaining the relation.
    pub note_id: Option<i64>,
}

/// A stored relation as [`MemoryStore::neighbors`] returns it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edge {
    pub from: String,
    pub relation: String,
    pub to: String,
    pub scope: Scope,
    pub note_id: Option<i64>,
}

/// The graph around an entity.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Neighborhood {
    /// Relations within the requested depth (at most the requested limit).
    pub edges: Vec<Edge>,
    /// Relations left out by the limit.
    pub more_edges: usize,
    /// Notes linked to the reached entities or to the relations: `(id, title)`.
    pub notes: Vec<(i64, String)>,
}

/// What [`MemoryStore::forget`] deletes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Forget {
    /// A note (visible in the view).
    Note(i64),
    /// An entity with its relations.
    Entity(String),
    /// One relation.
    Relation { from: String, relation: String, to: String },
}

/// Where a note lives ([`MemoryStore::origin`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoteOrigin {
    /// The only database of a store over one (local or team).
    Single,
    /// The team database of a [`SplitStore`]; `read_only` in a scope routed `remote+local`.
    Team { read_only: bool },
    /// The local SQLite file of a [`SplitStore`].
    Local,
}

/// How many notes [`MemoryStore::forget_notes`] deleted, by scope.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Forgotten {
    pub repo: usize,
    pub global: usize,
}

impl Forgotten {
    /// The notes of both scopes.
    pub fn total(self) -> usize {
        self.repo + self.global
    }

    /// The notes of `scope`.
    pub fn of(self, scope: Scope) -> usize {
        match scope {
            Scope::Repo => self.repo,
            Scope::Global => self.global,
        }
    }
}

impl std::ops::Add for Forgotten {
    type Output = Self;

    fn add(self, other: Self) -> Self {
        Self {
            repo: self.repo + other.repo,
            global: self.global + other.global,
        }
    }
}

/// Store failures; every message is safe to show to the agent.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// The input breaks a limit or a rule.
    #[error("{0}")]
    Invalid(String),
    /// The note, entity or relation does not exist in the visible scopes.
    #[error("{0}")]
    NotFound(String),
    /// A repository note with this title exists but was last written from another checkout, or the
    /// write named the repository with `project_path`; nothing was saved (the id of that note).
    #[error(
        "note {0} already has this title and was written from another checkout, or this call named the \
         repository with project_path, so nothing was saved: read it with note_get, then call note_update \
         with id {0} to replace it, or use another title"
    )]
    Conflict(i64),
    /// The database was written by a newer server; nothing is read or written.
    #[error("memory database is newer than this server")]
    NewerSchema,
    /// The database failed (the message carries no stored text).
    #[error("memory database error: {0}")]
    Backend(String),
    /// The database could not be reached: no route, nothing listening, a host that does not resolve,
    /// no answer in time or a server that takes no connections right now. Only this starts the
    /// cooldown of a [`Reach`] and the offline fallback: a server that answered with a refusal or a
    /// failed migration is reachable, and is a [`StoreError::Backend`].
    #[error("memory database error: {0}")]
    Unreachable(String),
    /// The note is not at the revision the change expected ([`NotePatch::expected_revision`]), so it
    /// was changed by someone else since it was read: nothing was changed (the revision it is at
    /// now).
    #[error("the note changed since it was read (it is at revision {0} now), so nothing was changed")]
    Stale(i64),
}

impl StoreError {
    /// The message without the prefix of `Display`, for a failure of the database itself.
    pub fn reason(&self) -> String {
        match self {
            Self::Backend(message) | Self::Unreachable(message) => message.clone(),
            other => other.to_string(),
        }
    }
}

impl From<rusqlite::Error> for StoreError {
    fn from(error: rusqlite::Error) -> Self {
        let message = match &error {
            rusqlite::Error::SqliteFailure(code, _) => format!("{:?}", code.code),
            other => other.to_string(),
        };

        Self::Backend(message.chars().take(200).collect())
    }
}

/// A project memory backend. Writes and reads take `&mut self`; one store serves one process.
pub trait MemoryStore: Send {
    /// Creates a note, or updates the note with the same title in the scope (its revision grows).
    /// A repository note last written from another root or through `project_path`, or one a write
    /// through `project_path` would replace, is not replaced: [`StoreError::Conflict`].
    fn remember(&mut self, target: &Target, draft: &NoteDraft) -> Result<Saved, StoreError>;

    /// Changes a note visible in `view`.
    fn update(&mut self, view: &View, id: i64, patch: &NotePatch) -> Result<Saved, StoreError>;

    /// The notes among `ids` visible in `view` (in the order asked); counts a hit on each.
    fn get(&mut self, view: &View, ids: &[i64]) -> Result<Vec<Note>, StoreError>;

    /// The notes [`MemoryStore::get`] reads, without counting a hit (for showing a note, not
    /// recalling it).
    fn peek(&mut self, view: &View, ids: &[i64]) -> Result<Vec<Note>, StoreError>;

    /// One page of the notes `query` keeps, with their total and the counts per kind and per
    /// scope; counts no hit (see [`listing`]).
    fn list_notes(&mut self, query: &NoteListQuery) -> Result<NotePage, StoreError>;

    /// Ranked notes: the repository first, then relevance, then the most recently updated.
    fn search(&mut self, query: &SearchQuery) -> Result<Vec<Hit>, StoreError>;

    /// Where the vectors of the notes `view` shows are searched: one target per physical store
    /// that is read for it. The default has none (no vectors to search).
    fn vector_targets(&mut self, view: &View) -> Vec<VectorTarget> {
        let _ = view;
        Vec::new()
    }

    /// The notes among `ids` (as this store shows them) that `query` may see: its view, kind,
    /// checkout and exclusions, none of them ranked. The snippet is the start of the body and the
    /// score is 0 with [`Hit::boost_milli`] set for the words of `query` (see
    /// [`MemoryStore::search`]). A hybrid search reads the notes the embedder finds this way. The
    /// default finds none.
    fn hits_for(&mut self, query: &SearchQuery, ids: &[i64]) -> Result<Vec<Hit>, StoreError> {
        let _ = (query, ids);
        Ok(Vec::new())
    }

    /// Which of `ids` (as this store shows them) are visible in `view` for counting them
    /// ([`Self::record_useful`]), reading no hit. A read that fails never fails the call: the notes
    /// it covered are [`Countable::unchecked`]. The default reads with [`Self::peek`], all or
    /// nothing.
    fn countable(&mut self, view: &View, ids: &[i64]) -> Countable {
        let mut found = Countable::default();

        for chunk in ids.chunks(crate::limits::GET_IDS_MAX) {
            match self.peek(view, chunk) {
                Ok(notes) => found
                    .visible
                    .extend(chunk.iter().filter(|id| notes.iter().any(|note| note.id == **id))),
                Err(_) => found.unchecked.extend_from_slice(chunk),
            }
        }

        found
    }

    /// Counts one more time shown on each of the notes `ids` (as this store shows them, each
    /// counted once) in one write. It touches no other field of a note, so a revision, a hit
    /// count, the update time and the search indexes stay as they are, and it also counts the notes
    /// of a read-only scope. Ids of notes that do not exist are ignored. A single attempt: a
    /// database whose write lock is taken fails the call at once instead of waiting for it (a caller
    /// drops the count). The default counts nothing.
    fn record_shown(&mut self, ids: &[i64]) -> Result<(), StoreError> {
        let _ = ids;
        Ok(())
    }

    /// Counts one more time found useful on each of the notes `ids` (as [`Self::record_shown`])
    /// and sets their last useful time to `at` (Unix seconds). The default counts nothing.
    fn record_useful(&mut self, ids: &[i64], at: i64) -> Result<(), StoreError> {
        let _ = (ids, at);
        Ok(())
    }

    /// Up to `limit` notes in `view` resembling note `id` (which is left out).
    fn similar(&mut self, view: &View, id: i64, limit: usize) -> Result<Vec<Hit>, StoreError>;

    /// Up to `limit` notes in `view` resembling a note of another store, given as its `(title,
    /// body)` ([`crate::store::SplitStore`] looks in both stores this way). The default finds none.
    fn similar_text(&mut self, view: &View, text: (&str, &str), limit: usize) -> Result<Vec<Hit>, StoreError> {
        let _ = (view, text, limit);
        Ok(Vec::new())
    }

    /// Up to `limit` notes last updated at `cursor` (Unix seconds) or later, oldest first, every
    /// repository's and the global ones, for the embedder to index. Several notes can share one
    /// second, so a caller pages by moving the cursor to the last note's `updated_at`. The default
    /// fails: only a store over one database has one id space to read.
    fn notes_since(&mut self, cursor: i64, limit: usize) -> Result<Vec<NoteText>, StoreError> {
        let _ = (cursor, limit);
        Err(StoreError::Invalid(
            "this store cannot list its notes for indexing".to_owned(),
        ))
    }

    /// The id of every note, for the embedder to find the ones that were deleted.
    fn note_ids(&mut self) -> Result<Vec<i64>, StoreError> {
        Err(StoreError::Invalid(
            "this store cannot list its notes for indexing".to_owned(),
        ))
    }

    /// Where note `id` of `scope` (as this store shows it) lives, and whether it can be changed
    /// here. A store over one database keeps every note in one place: [`NoteOrigin::Single`].
    fn origin(&self, id: i64, scope: Scope) -> NoteOrigin {
        let _ = (id, scope);
        NoteOrigin::Single
    }

    /// Records `link` in the target scope, creating its entities when missing.
    fn link(&mut self, target: &Target, link: &Link) -> Result<Edge, StoreError>;

    /// The relations within `depth` hops of `entity` in `view`.
    fn neighbors(&mut self, view: &View, entity: &str, depth: u8, limit: usize) -> Result<Neighborhood, StoreError>;

    /// Deletes a note (visible in `view`), or an entity or relation in the scope `target`.
    /// Returns the number of deleted rows (relations included for an entity).
    fn forget(&mut self, view: &View, target: &Target, what: &Forget) -> Result<usize, StoreError>;

    /// Deletes every note visible in `view` but those `exclude` names (at most
    /// [`crate::limits::HIDDEN_MAX`], as [`NoteListQuery::exclude`]) in one write, as
    /// [`MemoryStore::forget`] deletes one: the relations stay (without their note), and an entity
    /// of those scopes that no note or relation uses any more goes.
    fn forget_notes(&mut self, view: &View, exclude: &[i64]) -> Result<Forgotten, StoreError>;

    /// The note in the scope `target` (not the global scope too) whose title compares equal to
    /// `title` the way [`MemoryStore::remember`] compares titles. `harness-memory push` uses it to
    /// decide between adding, updating and skipping a note.
    ///
    /// The default searches for the title and reads the best exact match, which counts a hit and
    /// can miss when more than [`crate::limits::SEARCH_LIMIT_MAX`] notes outrank it; backends
    /// override it with an exact lookup that counts no hit.
    fn find_by_title(&mut self, target: &Target, title: &str) -> Result<Option<Note>, StoreError> {
        let wanted = clean::normalize(&clean::title(title)?);
        let view = match target {
            Target::Repo(key) => View {
                repo: Some(key.clone()),
                global: false,
            },
            Target::Global => View {
                repo: None,
                global: true,
            },
        };

        let query = SearchQuery {
            text: title.chars().take(crate::limits::QUERY_MAX).collect(),
            view: view.clone(),
            kind: None,
            limit: crate::limits::SEARCH_LIMIT_MAX,
            checkout: None,
            exclude: Vec::new(),
        };

        let found = self
            .search(&query)?
            .into_iter()
            .find(|hit| clean::normalize(&hit.title) == wanted);

        match found {
            Some(hit) => Ok(self.get(&view, &[hit.id])?.into_iter().next()),
            None => Ok(None),
        }
    }

    /// The notes a save of `title` into `place` (where the routing sends new notes when `None`)
    /// could replace, as [`MemoryStore::remember`] compares titles: [`MemoryStore::find_by_title`]
    /// for a store of one place. A store of two places looks in each one the save may write to, so
    /// a note with the title in either is found.
    fn find_by_title_for_save(
        &mut self,
        place: Option<crate::backend::Place>,
        target: &Target,
        title: &str,
    ) -> Result<Vec<Note>, StoreError> {
        let _ = place;
        Ok(self.find_by_title(target, title)?.into_iter().collect())
    }

    /// Whether notes have to be English (the English notes setting, kept in the database so a
    /// team shares it). On when nothing is stored. The default is on, for a store that keeps no
    /// settings.
    fn english_notes(&mut self) -> Result<bool, StoreError> {
        Ok(true)
    }

    /// Stores the English notes setting. The default keeps nothing.
    fn set_english_notes(&mut self, on: bool) -> Result<(), StoreError> {
        let _ = on;
        Ok(())
    }

    /// Whether the store can be used now: `false` for a [`Lazy`] store whose database cannot be
    /// reached (that open is not tried again for a while, see [`reach`]). A database that answered
    /// and failed to open counts as usable, so the call that needs it fails with the real reason
    /// instead of falling back. The default is `true`.
    fn ready(&mut self) -> bool {
        true
    }

    /// Whether notes meant for the team database are served from this computer right now (the
    /// offline fallback of a [`SplitStore`]). The default is `false`.
    fn offline(&self) -> bool {
        false
    }

    /// The connection to the database dropped while a call ran (`reason` is safe to show): a
    /// [`Lazy`] store closes it, so the next call connects again. With `cooldown`, because the
    /// caller serves from elsewhere meanwhile, it also starts the cooldown of its [`Reach`], so
    /// the calls until it ends fail at once instead of each waiting for a connection timeout.
    /// Without it the next call opens the database at once (the server may be up, and a failed open
    /// starts the cooldown anyway). Returns the message the call fails with: `reason`, with what to
    /// do about it when the store knows. The default has no connection to drop.
    fn connection_lost(&mut self, reason: &str, cooldown: bool) -> String {
        let _ = cooldown;
        reason.to_owned()
    }

    /// [`Self::remember`] into the store `place` names, for a scope routed `remote+local`: new
    /// notes go where `remote_local_saves` says unless the user picks a place. Saving to the team
    /// database that cannot be reached fails with [`StoreError::Unreachable`]: the note is neither
    /// kept on this computer nor recorded as waiting, and a note saved to this computer is not
    /// recorded as waiting either. A store of one place has none to pick, so the
    /// default refuses.
    fn remember_to(
        &mut self,
        place: crate::backend::Place,
        target: &Target,
        draft: &NoteDraft,
    ) -> Result<Saved, StoreError> {
        let _ = (place, target, draft);
        Err(StoreError::Invalid(
            "this store keeps its notes in one place".to_owned(),
        ))
    }

    /// [`Self::remember_to`] for a note that continues note `beside` (a part of the same chain): it is
    /// kept where `beside` is, and is recorded as waiting for the team database when `beside` is, so
    /// that a chain saved offline is copied whole. The default is [`Self::remember_to`].
    fn remember_beside(
        &mut self,
        place: crate::backend::Place,
        target: &Target,
        draft: &NoteDraft,
        beside: i64,
    ) -> Result<Saved, StoreError> {
        let _ = beside;
        self.remember_to(place, target, draft)
    }

    /// Whether the notes of `scope` are kept in two places a save can pick between
    /// ([`MemoryStore::remember_to`]): a scope routed `remote+local`. The default is `false`.
    fn picks_place(&self, scope: Scope) -> bool {
        let _ = scope;
        false
    }
}
