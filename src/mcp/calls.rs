//! `tools/call`: argument parsing, scope resolution and the compact text replies.

use std::path::Path;

use serde::de::{DeserializeOwned, Error as _};
use serde::{Deserialize, Deserializer};
use serde_json::Value;

use super::Server;
use super::blocks::{
    FRAME, hit_block, new_parts_line, note_block, older_parts_line, redirect_line, renumbered_line, rewrite_line,
    saved_line, similar_line, split_line,
};
use super::parts;
use super::parts::save::{self, SavedNote};
use super::parts::update::{self, Updated};
use super::reply::{Capped, now};
use super::scope::{kind, own_root, provenance, scope_arg, target, view};
use crate::backend::Place;
use crate::limits::{
    DEPTH_MAX, FEEDBACK_REASON_MAX, GET_REPLY_MAX, GLOBAL_SLOT_BYTES_MAX, LIST_REPLY_MAX, NEIGHBORS_LIMIT_DEFAULT,
    SEARCH_LIMIT_DEFAULT, SEARCH_LIMIT_MAX, SIMILAR_MAX,
};
use crate::store::{
    Forget, Hit, Link, NoteDraft, NoteOrigin, NotePatch, Scope, SearchQuery, StoreError, Target, View, clean,
};
use crate::support::lang::Lang;

/// A tool result.
pub(super) struct Reply {
    pub text: String,
    pub is_error: bool,
    /// Sent as `structuredContent` next to the text, when set.
    pub structured: Option<Value>,
}

/// Runs tool `name`; `None` when there is no such tool.
pub(super) fn call(server: &mut Server, name: &str, arguments: Value) -> Option<Reply> {
    // A note that is not in English is refused before the guards, so it is never held for review.
    if let Some(reply) = super::english::gate(server, name, &arguments) {
        return Some(reply);
    }

    // The save guards refuse or hold a write before any tool body runs.
    if let Some(reply) = super::guards::gate(server, name, &arguments) {
        return Some(reply);
    }

    // A read says when the user does not plainly let agents save what it reads, in room its
    // capped reply keeps free.
    let notice = super::saving::notice(server, name, &arguments);
    // The notes store decides now whether it is offline, so the notice has room in a capped reply.
    let _ = server.store.ready();
    let offline = server.store.offline() || server.scripts.offline();
    let reserved =
        notice.as_ref().map_or(0, super::saving::Notice::room) + if offline { OFFLINE_NOTICE.len() } else { 0 };
    let mut reply = run(server, name, arguments, reserved)?;

    if let Some(notice) = notice {
        notice.add_to(&mut reply);
    }

    // Said last, so the agent and the user know the notes and scripts they see are this computer's.
    if !reply.is_error && (server.store.offline() || server.scripts.offline()) {
        reply.text.push_str(OFFLINE_NOTICE);
    }

    Some(reply)
}

/// Ends a reply while the offline fallback serves notes or scripts from this computer.
const OFFLINE_NOTICE: &str = "\nOffline: the team database is unreachable, so this reply comes from this computer's \
     notes and scripts. What is saved now is copied to the team database when it is back.";

/// Runs the body of tool `name`, keeping `reserved` bytes of a capped reply free; `None` when
/// there is no such tool.
fn run(server: &mut Server, name: &str, arguments: Value, reserved: usize) -> Option<Reply> {
    let result = match name {
        "note_save" => parse(arguments).and_then(|args| remember(server, args)),
        "note_update" => parse(arguments).and_then(|args| update(server, args)),
        "note_search" => parse(arguments).and_then(|args| search(server, args, reserved)),
        "note_get" => parse(arguments).and_then(|args| get(server, args, reserved)),
        "note_delete" => parse(arguments).and_then(|args| delete_note(server, args)),
        "note_feedback" => parse(arguments).and_then(|args| feedback(server, args)),
        "entity_link" => parse(arguments).and_then(|args| link(server, args)),
        "entity_neighbors" => parse(arguments).and_then(|args| neighbors(server, args, reserved)),
        "entity_delete" => parse(arguments).and_then(|args| delete_entity(server, args)),
        _ => return super::calls_scripts::call(server, name, arguments),
    };

    Some(match result {
        Ok(text) => Reply {
            text,
            is_error: false,
            structured: None,
        },
        Err(text) => Reply {
            text,
            is_error: true,
            structured: None,
        },
    })
}

#[derive(Deserialize)]
pub(super) struct RememberArgs {
    pub title: String,
    pub body: String,
    pub kind: String,
    pub tags: Option<Vec<String>>,
    pub entities: Option<Vec<String>>,
    pub scope: Option<String>,
    pub project_path: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct UpdateArgs {
    pub id: i64,
    pub title: Option<String>,
    pub body: Option<String>,
    pub append: Option<String>,
    pub kind: Option<String>,
    pub tags: Option<Vec<String>>,
    pub scope: Option<String>,
    pub project_path: Option<String>,
    /// Not an argument of the tool: set by the user's own commands (`notes update
    /// --expect-revision`, `held save`), never read from what an agent sends.
    #[serde(skip)]
    pub expect_revision: Option<i64>,
    /// Not an argument of the tool either: the revision the user reviewed the last part of a chain at,
    /// for an append that goes there from another part (`held save`).
    #[serde(skip)]
    pub expect_target_revision: Option<i64>,
}

#[derive(Deserialize)]
struct SearchArgs {
    query: Option<String>,
    kind: Option<String>,
    limit: Option<i64>,
    scope: Option<String>,
    project_path: Option<String>,
    same_checkout: Option<bool>,
}

#[derive(Deserialize)]
struct GetArgs {
    /// Also read from `id` and from a bare number: an agent that guesses the arguments of a tool
    /// whose schema it has not loaded often sends `{"id": 12}`.
    #[serde(alias = "id", deserialize_with = "one_or_many")]
    ids: Vec<i64>,
    scope: Option<String>,
    project_path: Option<String>,
}

/// Reads a list of note ids, or one id as a list of one.
fn one_or_many<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<i64>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Ids {
        One(i64),
        Many(Vec<i64>),
    }

    match Ids::deserialize(deserializer) {
        Ok(Ids::One(id)) => Ok(vec![id]),
        Ok(Ids::Many(ids)) => Ok(ids),
        Err(_) => Err(D::Error::custom("ids must be a list of note ids, such as [12, 15]")),
    }
}

#[derive(Deserialize)]
struct LinkArgs {
    from: String,
    relation: String,
    to: String,
    note_id: Option<i64>,
    scope: Option<String>,
    project_path: Option<String>,
}

#[derive(Deserialize)]
struct NeighborsArgs {
    entity: String,
    depth: Option<i64>,
    limit: Option<i64>,
    scope: Option<String>,
    project_path: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NoteDeleteArgs {
    id: i64,
    scope: Option<String>,
    project_path: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FeedbackArgs {
    ids: Vec<i64>,
    reason: Option<String>,
    scope: Option<String>,
    project_path: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EntityDeleteArgs {
    entity: Option<String>,
    from: Option<String>,
    relation: Option<String>,
    to: Option<String>,
    scope: Option<String>,
    project_path: Option<String>,
}

fn remember(server: &mut Server, args: RememberArgs) -> Result<String, String> {
    let (target, written) = save_note(server, args)?;
    let SavedNote { saved, parts, older } = written;

    let mut lines = vec![saved_line(&saved)];

    if !parts.is_empty() {
        lines.push(split_line(&parts));
    }

    if !older.is_empty() {
        lines.push(older_parts_line(&older));
    }

    // The parts of the note resemble each other, so they are not listed as similar notes.
    let similar: Vec<Hit> = server
        .store
        .similar(&View::around(&target), saved.id, SIMILAR_MAX + parts.len())
        .map_err(|error| error.to_string())?
        .into_iter()
        .filter(|hit| !parts.contains(&hit.id))
        .take(SIMILAR_MAX)
        .collect();

    if similar.is_empty() {
        return Ok(lines.join("\n"));
    }

    let now = now();
    let home = server.projects.home();
    let mut text = format!(
        "{FRAME}\n{}\nsimilar notes (update or delete them if outdated or duplicate):",
        lines.join("\n")
    );

    for hit in &similar {
        text.push('\n');
        text.push_str(&similar_line(hit, now, &home));

        if server.store.origin(hit.id, hit.scope) == (NoteOrigin::Team { read_only: true }) {
            text.push_str(" (team, read-only)");
        }
    }

    Ok(text)
}

/// Saves the note `args` describe (the body of `note_save`): where it went, and the result.
pub(super) fn save_note(server: &mut Server, args: RememberArgs) -> Result<(Target, SavedNote), String> {
    save_note_to(server, args, None)
}

/// [`save_note`] into the store `place` names (`None`: where the routing sends new notes). Only the
/// user's own save asks for a place, never an MCP call.
///
/// A body over [`crate::limits::BODY_MAX`] characters is saved as linked parts (see [`super::parts`]).
pub(super) fn save_note_to(
    server: &mut Server,
    args: RememberArgs,
    place: Option<Place>,
) -> Result<(Target, SavedNote), String> {
    let target = target(server, args.scope.as_deref(), args.project_path.as_deref())?;
    let mut draft = NoteDraft {
        title: args.title,
        body: args.body,
        kind: kind(&args.kind)?,
        tags: args.tags.unwrap_or_default(),
        entities: args.entities.unwrap_or_default(),
        provenance: provenance(server, args.project_path.as_deref()),
    };

    // A store bounds the lines of a body before it masks them, so a body whose lines are over the limit
    // takes parts even when masking shortens it under it.
    if clean::is_long(&draft.body) {
        let masked = clean::masked_block(&draft.body);

        if masked.chars().count() > parts::ROOM {
            let written = save::save(server, &target, &draft, place)?;
            return Ok((target, written));
        }

        // Too short for a second part: the masked text is the whole note.
        draft.body = masked;
    }

    let saved = match place {
        Some(place) => server.store.remember_to(place, &target, &draft),
        None => server.store.remember(&target, &draft),
    }
    .map_err(|error| error.to_string())?;

    super::vectors::refresh(server, saved.id);

    Ok((target, SavedNote::whole(saved)))
}

fn update(server: &mut Server, args: UpdateArgs) -> Result<String, String> {
    parts::check_whole_body(args.body.as_deref())?;

    let updated = update_note(server, args)?;
    let mut lines = vec![saved_line(&updated.saved)];

    if !updated.added.is_empty() {
        lines.push(new_parts_line(&updated.added));
    }

    if !updated.renumbered.is_empty() {
        lines.push(renumbered_line(&updated.renumbered));
    }

    if let Some((asked, k, n)) = updated.redirected {
        lines.push(redirect_line(asked, k, n, updated.saved.id));
    }

    Ok(lines.join("\n"))
}

/// Why [`update_note_typed`] changed nothing.
pub(crate) enum UpdateError {
    /// The note is not at the revision the caller expected (`revision` is where it is now).
    Stale { revision: i64, message: String },
    /// Any other failure, as the message the caller shows.
    Failed(String),
}

impl UpdateError {
    /// The message to show.
    pub(crate) fn message(self) -> String {
        match self {
            Self::Stale { message, .. } | Self::Failed(message) => message,
        }
    }
}

/// Changes the note `args` name (the body of `note_update`).
pub(super) fn update_note(server: &mut Server, args: UpdateArgs) -> Result<Updated, String> {
    update_note_typed(server, args).map_err(UpdateError::message)
}

/// [`update_note`], telling a note that is not at the expected revision apart from other failures.
///
/// An append that would take a note past [`crate::limits::BODY_MAX`] characters continues it in new parts, and an
/// append to a part of a linked chain goes to the last part (see [`super::parts`]).
pub(super) fn update_note_typed(server: &mut Server, args: UpdateArgs) -> Result<Updated, UpdateError> {
    let view = view(server, args.scope.as_deref(), args.project_path.as_deref()).map_err(UpdateError::Failed)?;
    let patch = NotePatch {
        title: args.title,
        body: args.body,
        append: args.append,
        kind: args
            .kind
            .as_deref()
            .map(kind)
            .transpose()
            .map_err(UpdateError::Failed)?,
        tags: args.tags,
        provenance: provenance(server, args.project_path.as_deref()),
        expected_revision: args.expect_revision,
    };

    if patch.append.is_some()
        && let Some(updated) = update::append(server, &view, args.id, &patch, args.expect_target_revision)?
    {
        return Ok(updated);
    }

    let saved = match server.store.update(&view, args.id, &patch) {
        Ok(saved) => saved,
        Err(StoreError::Stale(revision)) => {
            return Err(UpdateError::Stale {
                revision,
                message: StoreError::Stale(revision).to_string(),
            });
        }
        Err(error) => return Err(UpdateError::Failed(error.to_string())),
    };

    // A change that waits for the team database is not in it yet, so there is nothing to index.
    if !saved.queued {
        super::vectors::refresh(server, saved.id);
    }

    Ok(Updated::whole(saved))
}

fn search(server: &mut Server, args: SearchArgs, reserved: usize) -> Result<String, String> {
    let view = view(server, args.scope.as_deref(), args.project_path.as_deref())?;
    let limit = args
        .limit
        .map_or(SEARCH_LIMIT_DEFAULT, |limit| usize::try_from(limit.max(1)).unwrap_or(1));
    let checkout = if args.same_checkout.unwrap_or(false) {
        Some(own_root(server)?)
    } else {
        None
    };

    // Only a recall (a server of its own, see [`Server::for_recall`]) holds a place for a global
    // note, so no argument of a tool call can ask for it. It needs a repository whose notes could
    // crowd the global ones out, and room for more than one note.
    let reserve = server.recall && limit > 1 && view.repo.is_some() && view.global;

    let query = SearchQuery {
        text: args.query.unwrap_or_default(),
        kind: args.kind.as_deref().map(kind).transpose()?,
        view,
        limit: if reserve { SEARCH_LIMIT_MAX } else { limit },
        checkout,
        exclude: Vec::new(),
    };

    let found = super::vectors::search(server, &query).map_err(|error| error.to_string())?;
    let home = server.projects.home();
    let hits = if reserve {
        with_global_slot(found.hits, limit, found.fused, &home)
    } else {
        found.hits
    };
    let scripts = super::search_scripts::block(server, &query.view, &query.text);

    // The saved scripts always fit: the notes get the room they and the notice leave.
    let room = scripts.as_ref().map_or(0, |block| block.len() + 1);
    let mut reply = Capped::new(LIST_REPLY_MAX.saturating_sub(room + reserved));

    if !hits.is_empty() {
        reply.push(FRAME);
    }

    if query.view.repo.is_none() && query.view.global && scope_arg(args.scope.as_deref(), "both")? == "both" {
        reply.push("(repository unknown: global notes only; pass project_path for this repository's notes)");
    }

    if let Some(notice) = found.notice {
        reply.push(notice);
    }

    if hits.is_empty() {
        reply.push("no matching notes");
    }

    // Only the notes the reply really shows are counted as shown: the cap can leave some out.
    let mut shown: Vec<i64> = Vec::new();

    for hit in &hits {
        if reply.push(&hit_block(hit, &home)) {
            shown.push(hit.id);
        }
    }

    let mut text = reply.finish();

    // The counter is written after the reply (see [`Server::after_reply`]) and never fails the
    // search. A recall prints less than this reply (its block has a byte limit) and counts the notes
    // it prints itself. Harness Desktop's own searches are not counted ([`Server::queue_shown`]).
    if !server.recall && !shown.is_empty() {
        server.queue_shown(&shown);
    }

    if let Some(block) = scripts {
        text.push('\n');
        text.push_str(&block);
    }

    Ok(text)
}

/// The least share of the best note's score a global note needs for the place a recall keeps for it
/// when the search was by keywords alone: a guaranteed place must not go to a weak match next to a
/// strong answer from the repository. A keyword score is the note's relevance, so shares compare.
const GLOBAL_SLOT_SHARE: f64 = 0.5;

/// The least fused score, in thousandths, a global note needs for that place when the keyword and
/// vector lists were fused, which is what a note found by both lists has. A fused score depends on
/// ranks alone (`(1 / (60 + keyword rank) + 1 / (60 + vector rank)) * 61 / 2`, times the context
/// boost, at most 1.15, which a global note can get), so a share of the best score tells nothing:
/// - a note in one list scores at most `61 / 2 / 61 * 1.15 = 0.575`, in the first place of its list,
/// - a note in both lists scores at least `61 / 80 = 0.762`, with both ranks at 20, the deepest
///   either list goes (`SEARCH_LIMIT_MAX`).
///
/// Anything between separates the two.
const GLOBAL_SLOT_BOTH_LISTS_MILLI: u32 = 660;

/// The first `limit` of the ranked `hits`, with the last of them given to the best global hit that is
/// eligible when none of those is global: a repository's notes never push every global note that
/// answers the query out of a short list. A global note is eligible when its block is within
/// [`GLOBAL_SLOT_BYTES_MAX`] (shown with `home`), and it answers the query: both lists found it when
/// the hits are `fused`, else its score is [`GLOBAL_SLOT_SHARE`] of the best hit's.
fn with_global_slot(mut hits: Vec<Hit>, limit: usize, fused: bool, home: &Path) -> Vec<Hit> {
    let wider = hits.split_off(limit.min(hits.len()));

    if hits.iter().any(|hit| hit.scope == Scope::Global) {
        return hits;
    }

    let best_score = f64::from(hits.first().map_or(0, |hit| hit.score_milli));
    let answers = |hit: &Hit| {
        if fused {
            hit.score_milli >= GLOBAL_SLOT_BOTH_LISTS_MILLI
        } else {
            f64::from(hit.score_milli) >= best_score * GLOBAL_SLOT_SHARE
        }
    };

    let global = wider
        .into_iter()
        .filter(|hit| hit.scope == Scope::Global)
        .find(|hit| answers(hit) && hit_block(hit, home).len() <= GLOBAL_SLOT_BYTES_MAX);

    if let (Some(global), Some(last)) = (global, hits.last_mut()) {
        *last = global;
    }

    hits
}

/// The body of `note_feedback`: counts the notes among `args.ids` this caller can see as useful.
/// The reason is for the agent to word its answer: harness-memory keeps none of it.
fn feedback(server: &mut Server, args: FeedbackArgs) -> Result<String, String> {
    if args.ids.len() > SEARCH_LIMIT_MAX {
        return Err(format!("ids must list at most {SEARCH_LIMIT_MAX} note ids"));
    }

    if args
        .reason
        .as_deref()
        .is_some_and(|reason| reason.chars().count() > FEEDBACK_REASON_MAX)
    {
        return Err(format!("reason must be at most {FEEDBACK_REASON_MAX} characters"));
    }

    let view = view(server, args.scope.as_deref(), args.project_path.as_deref())?;

    // Each id once, in the order asked.
    let mut asked: Vec<i64> = Vec::with_capacity(args.ids.len());

    for id in &args.ids {
        if !asked.contains(id) {
            asked.push(*id);
        }
    }

    // A read that counts no hit: the notes hidden on this computer or out of the view are not found,
    // and a note whose database (or hidden list) cannot be read is not checked, so not counted.
    let checked = server.store.countable(&view, &asked);
    let visible: Vec<i64> = asked
        .iter()
        .copied()
        .filter(|id| checked.visible.contains(id))
        .collect();

    // Written after the reply, once per note and session; a counter never fails the call.
    if !visible.is_empty() {
        server.queue_useful(&visible, now());
    }

    let mut text = match visible.len() {
        0 => "marked no notes useful".to_owned(),
        1 => format!("marked 1 note useful: #{}", visible[0]),
        count => {
            let marked: Vec<String> = visible.iter().map(|id| format!("#{id}")).collect();
            format!("marked {count} notes useful: {}", marked.join(", "))
        }
    };

    let listed = |wanted: &dyn Fn(&i64) -> bool| -> Vec<String> {
        asked.iter().filter(|id| wanted(id)).map(i64::to_string).collect()
    };
    let missing = listed(&|id| !checked.visible.contains(id) && !checked.unchecked.contains(id));
    let unchecked = listed(&|id| !checked.visible.contains(id) && checked.unchecked.contains(id));

    if !missing.is_empty() {
        text.push_str(&format!("\nnot found: {}", missing.join(", ")));
    }

    if !unchecked.is_empty() {
        text.push_str(&format!("\nnot checked: {}", unchecked.join(", ")));
    }

    Ok(text)
}

fn get(server: &mut Server, args: GetArgs, reserved: usize) -> Result<String, String> {
    let view = view(server, args.scope.as_deref(), args.project_path.as_deref())?;
    let notes = server.store.get(&view, &args.ids).map_err(|error| error.to_string())?;
    let now = now();
    let home = server.projects.home();
    let mut reply = Capped::new(GET_REPLY_MAX.saturating_sub(reserved));

    let missing: Vec<String> = args
        .ids
        .iter()
        .filter(|id| !notes.iter().any(|note| note.id == **id))
        .map(i64::to_string)
        .collect();

    if notes.is_empty() {
        return Err(format!("not found: {}", missing.join(", ")));
    }

    reply.push(FRAME);

    if !missing.is_empty() {
        reply.push(&format!("not found: {}", missing.join(", ")));
    }

    // The setting is read only when a note could use the hint; one that cannot be read gives none.
    let flagged = notes.iter().any(|note| note.lang == Some(Lang::Other));
    let rewrite = flagged && server.store.english_notes().unwrap_or(false);

    for (index, note) in notes.iter().enumerate() {
        let mut block = note_block(note, now, &home);

        // The hint asks for a `note_update`, so only a note the caller may change gets it (a team
        // note in a `remote+local` scope is read-only here).
        let writable = server.store.origin(note.id, note.scope) != (NoteOrigin::Team { read_only: true });

        if rewrite && writable && note.lang == Some(Lang::Other) {
            block.push('\n');
            block.push_str(&rewrite_line(note));
        }

        let block = if index == 0 { block } else { format!("\n{block}") };
        reply.push_cut(&block);
    }

    Ok(reply.finish())
}

fn link(server: &mut Server, args: LinkArgs) -> Result<String, String> {
    let target = target(server, args.scope.as_deref(), args.project_path.as_deref())?;
    let link = Link {
        from: args.from,
        relation: args.relation,
        to: args.to,
        note_id: args.note_id,
    };

    let edge = server.store.link(&target, &link).map_err(|error| error.to_string())?;
    let note = edge.note_id.map(|id| format!(", note #{id}")).unwrap_or_default();

    Ok(format!(
        "linked {} {} {} ({}{note})",
        clean::line(&edge.from),
        clean::line(&edge.relation),
        clean::line(&edge.to),
        edge.scope.as_str()
    ))
}

fn neighbors(server: &mut Server, args: NeighborsArgs, reserved: usize) -> Result<String, String> {
    let view = view(server, args.scope.as_deref(), args.project_path.as_deref())?;
    let depth = u8::try_from(args.depth.unwrap_or(1).clamp(1, i64::from(DEPTH_MAX))).unwrap_or(1);
    let limit = args.limit.map_or(NEIGHBORS_LIMIT_DEFAULT, |limit| {
        usize::try_from(limit.max(1)).unwrap_or(1)
    });

    let around = server
        .store
        .neighbors(&view, &args.entity, depth, limit)
        .map_err(|error| error.to_string())?;

    let mut reply = Capped::new(LIST_REPLY_MAX.saturating_sub(reserved));

    if !around.edges.is_empty() || !around.notes.is_empty() {
        reply.push(FRAME);
    }

    if around.edges.is_empty() {
        reply.push("no relations");
    }

    for edge in &around.edges {
        let note = edge.note_id.map(|id| format!(" (note #{id})")).unwrap_or_default();
        reply.push(&format!(
            "- {} {} {} [{}]{note}",
            clean::line(&edge.from),
            clean::line(&edge.relation),
            clean::line(&edge.to),
            edge.scope.as_str()
        ));
    }

    if around.more_edges > 0 {
        reply.push(&format!("- … {} more relations (raise limit)", around.more_edges));
    }

    if !around.notes.is_empty() {
        reply.push("notes:");
    }

    for (id, title) in &around.notes {
        reply.push(&format!("- #{id} {}", clean::line(title)));
    }

    Ok(reply.finish())
}

fn delete_note(server: &mut Server, args: NoteDeleteArgs) -> Result<String, String> {
    // A note is looked up in this repository and the global scope unless a scope is named.
    let scope = args.scope.as_deref().unwrap_or("both");
    let view = view(server, Some(scope), args.project_path.as_deref())?;

    forget_with(server, &view, &Target::Global, &Forget::Note(args.id))?;
    super::vectors::forgot(server, args.id);

    Ok(format!("forgot note {}", args.id))
}

fn delete_entity(server: &mut Server, args: EntityDeleteArgs) -> Result<String, String> {
    let relation_form = args.from.is_some() || args.relation.is_some() || args.to.is_some();
    let forms = usize::from(args.entity.is_some()) + usize::from(relation_form);

    if forms != 1 {
        return Err("give exactly one of: entity | from + relation + to".to_owned());
    }

    let target = target(server, args.scope.as_deref(), args.project_path.as_deref())?;
    let view = View::around(&target);

    if let Some(name) = args.entity {
        let deleted = forget_with(server, &view, &target, &Forget::Entity(name.clone()))?;
        return Ok(format!(
            "forgot entity {} and {} relations",
            clean::line(&name),
            deleted.saturating_sub(1)
        ));
    }

    let (Some(from), Some(relation), Some(to)) = (args.from, args.relation, args.to) else {
        return Err("a relation needs from, relation and to".to_owned());
    };

    let what = Forget::Relation {
        from: from.clone(),
        relation: relation.clone(),
        to: to.clone(),
    };
    forget_with(server, &view, &target, &what)?;
    Ok(format!(
        "forgot relation {} {} {}",
        clean::line(&from),
        clean::line(&relation),
        clean::line(&to)
    ))
}

fn forget_with(server: &mut Server, view: &View, target: &Target, what: &Forget) -> Result<usize, String> {
    server
        .store
        .forget(view, target, what)
        .map_err(|error| error.to_string())
}

/// Parses tool arguments; serde's message names the offending field.
pub(super) fn parse<T: DeserializeOwned>(arguments: Value) -> Result<T, String> {
    serde_json::from_value(arguments).map_err(|error| {
        format!(
            "invalid arguments: {error}. Check the tool's input schema in tools/list for the required fields, then \
             call the tool again with the fixed arguments."
        )
    })
}

#[cfg(test)]
mod global_slot_tests {
    use super::*;
    use crate::store::{NoteKind, Provenance};

    fn hit(id: i64, scope: Scope, score_milli: u32) -> Hit {
        Hit {
            id,
            kind: NoteKind::Note,
            scope,
            title: format!("note {id}"),
            snippet: String::new(),
            updated_at: 0,
            entities: Vec::new(),
            provenance: Provenance::default(),
            score_milli,
            boost_milli: Hit::NO_BOOST,
        }
    }

    fn ids(hits: &[Hit]) -> Vec<i64> {
        hits.iter().map(|hit| hit.id).collect()
    }

    fn repo_notes() -> Vec<Hit> {
        vec![
            hit(1, Scope::Repo, 1000),
            hit(2, Scope::Repo, 980),
            hit(3, Scope::Repo, 960),
            hit(4, Scope::Repo, 940),
        ]
    }

    fn slotted(hits: Vec<Hit>, fused: bool) -> Vec<i64> {
        ids(&with_global_slot(hits, 3, fused, Path::new("/home/nobody")))
    }

    #[test]
    fn by_keywords_a_global_note_that_answers_the_query_takes_the_last_place() {
        let mut hits = repo_notes();
        hits.push(hit(5, Scope::Global, 500));

        assert_eq!(slotted(hits, false), [1, 2, 5]);
    }

    #[test]
    fn by_keywords_a_weak_global_note_next_to_a_strong_answer_takes_no_place() {
        let mut hits = repo_notes();
        hits.push(hit(5, Scope::Global, 499));

        assert_eq!(slotted(hits, false), [1, 2, 3]);
    }

    #[test]
    fn fused_only_a_global_note_both_lists_found_takes_the_last_place() {
        // In one list a note scores 575 at most (first, with the context boost), in both at least 762.
        let mut one_list = repo_notes();
        one_list.push(hit(5, Scope::Global, 575));
        assert_eq!(slotted(one_list, true), [1, 2, 3]);

        let mut both = repo_notes();
        both.push(hit(5, Scope::Global, 762));
        assert_eq!(slotted(both, true), [1, 2, 5]);
    }

    #[test]
    fn the_best_eligible_global_note_gets_the_place() {
        let mut hits = repo_notes();
        hits.push(hit(5, Scope::Global, 600));
        hits.push(hit(6, Scope::Global, 800));
        hits.push(hit(7, Scope::Global, 790));

        // The first (best) global note is in one list only: the next one gets the place.
        assert_eq!(slotted(hits, true), [1, 2, 6]);
    }

    #[test]
    fn a_global_note_too_large_takes_no_place_and_the_repository_notes_stay() {
        let mut large = hit(5, Scope::Global, 900);
        large.entities = (0..10).map(|number| format!("{number}{}", "e".repeat(79))).collect();
        let mut hits = repo_notes();
        hits.push(large);

        assert_eq!(slotted(hits.clone(), true), [1, 2, 3]);
        assert_eq!(slotted(hits, false), [1, 2, 3]);

        // The same note with a few entities fits.
        let mut small = hit(5, Scope::Global, 900);
        small.entities = vec!["Gateway".to_owned()];
        let mut hits = repo_notes();
        hits.push(small);

        assert_eq!(slotted(hits, true), [1, 2, 5]);
    }

    #[test]
    fn a_global_note_already_kept_changes_nothing() {
        let hits = vec![
            hit(1, Scope::Repo, 1000),
            hit(2, Scope::Global, 980),
            hit(3, Scope::Repo, 960),
            hit(4, Scope::Global, 940),
        ];

        assert_eq!(slotted(hits, true), [1, 2, 3]);
    }
}

#[cfg(test)]
mod get_args_tests {
    use serde_json::json;

    use super::*;

    fn ids(arguments: Value) -> Result<Vec<i64>, String> {
        parse::<GetArgs>(arguments).map(|args| args.ids)
    }

    #[test]
    fn reads_a_list_of_ids() {
        assert_eq!(ids(json!({ "ids": [12, 15] })), Ok(vec![12, 15]));
    }

    #[test]
    fn reads_one_id_under_either_name() {
        assert_eq!(ids(json!({ "id": 1000000040 })), Ok(vec![1000000040]));
        assert_eq!(ids(json!({ "ids": 12 })), Ok(vec![12]));
        assert_eq!(ids(json!({ "id": [12] })), Ok(vec![12]));
    }

    #[test]
    fn refuses_missing_or_wrong_ids() {
        assert!(ids(json!({})).unwrap_err().contains("missing field `ids`"));
        assert!(ids(json!({ "ids": ["12"] })).unwrap_err().contains("such as [12, 15]"));
        assert!(ids(json!({ "id": 1, "ids": [2] })).is_err());
    }
}
