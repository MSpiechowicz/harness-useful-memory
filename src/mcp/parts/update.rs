//! `note_update` with `append`: a note that would grow past [`BODY_MAX`] continues in new parts.
//!
//! A note that is part of a chain (see [`super::part_of`]) keeps its footer as the last line, so an
//! append to one always goes through here, and one to a part that is not the last goes to the last
//! part. The existing note keeps its text up to [`ROOM`] characters, and the rest starts the new
//! parts. Every part is then titled and numbered for the new size of the chain.
//!
//! The writes run in this order: the new parts are inserted and linked, the earlier parts are
//! renumbered, and the note itself is changed last, with the user's own changes. A write that fails
//! deletes the parts this call created and puts back what it changed (best effort, and the error
//! names anything it could not undo).

use super::{Footer, ROOM, cut_at, is_part, part_of, part_title, plan, split_footer, taken, too_long};
use crate::backend::Place;
use crate::limits::{BODY_MAX, PARTS_MAX};
use crate::mcp::calls::UpdateError;
use crate::mcp::{Server, vectors};
use crate::store::split::{is_local_id, read_only_error};
use crate::store::{Forget, Note, NoteDraft, NoteOrigin, NotePatch, Saved, Scope, StoreError, Target, View, clean};
use crate::support::redact::redact_text;

/// What a `note_update` did.
#[derive(Debug, Clone)]
pub(crate) struct Updated {
    /// The note that was changed: the note asked for, or the last part of its chain.
    pub saved: Saved,
    /// The parts the text continued in, as `(id, k, n)`.
    pub added: Vec<(i64, usize, usize)>,
    /// The earlier parts of the chain that were numbered again.
    pub renumbered: Vec<i64>,
    /// The note asked for, and the number of its part and of the parts, when the text went to the
    /// last part of its chain instead.
    pub redirected: Option<(i64, usize, usize)>,
}

impl Updated {
    /// A change to one note.
    pub(crate) fn whole(saved: Saved) -> Self {
        Self {
            saved,
            added: Vec::new(),
            renumbered: Vec::new(),
            redirected: None,
        }
    }

    /// The ids of the parts the text continued in.
    pub(crate) fn new_parts(&self) -> Vec<i64> {
        self.added.iter().map(|(id, ..)| *id).collect()
    }
}

/// The chain of parts a note belongs to, in order.
struct Chain {
    /// The number of the part the call is about.
    k: usize,
    notes: Vec<Note>,
}

/// What a write put back if it fails: the parts it created and the notes it changed.
#[derive(Default)]
struct Undo {
    created: Vec<i64>,
    changed: Vec<Changed>,
}

/// A note a write changed: the note as it was, and the revision the write left it at (`None` when the
/// change is queued for the team database, which has no revision yet).
struct Changed {
    before: Note,
    revision: Option<i64>,
}

/// Runs the append of `patch` to note `id` when it needs new parts, or the note is a part of a
/// chain; `None` when it is an append like any other, which the store makes.
///
/// `expect_target` is the revision the last part of the chain was reviewed at, for an append that goes
/// to it instead of to note `id`: the call fails with [`UpdateError::Stale`] when that part is not at it,
/// also when it changes while the call runs.
pub(in crate::mcp) fn append(
    server: &mut Server,
    view: &View,
    id: i64,
    patch: &NotePatch,
    expect_target: Option<i64>,
) -> Result<Option<Updated>, UpdateError> {
    // A note that cannot be read here (it is not there, or the team database is down) is the
    // store's to answer or to queue.
    let Some(note) = peek(server, view, id) else {
        return Ok(None);
    };

    // What the store would refuse is refused by the store.
    let Ok(cleaned) = clean::long_patch(patch) else {
        return Ok(None);
    };

    let Some(append) = cleaned.append.as_deref() else {
        return Ok(None);
    };

    let chain = chain_of(server, view, &note);

    if chain.is_none() {
        let content = cleaned.body.as_deref().unwrap_or(&note.body);

        if clean::join_masked(content, append).chars().count() <= BODY_MAX {
            return Ok(None);
        }
    }

    cleaned.expects(note.revision).map_err(|error| match error {
        StoreError::Stale(revision) => UpdateError::Stale {
            revision,
            message: error.to_string(),
        },
        other => UpdateError::Failed(other.to_string()),
    })?;

    let chained = chain.is_some();

    let (target, members, redirected) = match chain {
        Some(chain) if chain.k < chain.notes.len() => {
            let count = chain.notes.len();
            let last = chain.notes[count - 1].clone();

            only_append(id, &chain, &cleaned).map_err(UpdateError::Failed)?;

            if let Some(reviewed) = expect_target.filter(|reviewed| *reviewed != last.revision) {
                return Err(UpdateError::Stale {
                    revision: last.revision,
                    message: format!(
                        "note {} was at revision {reviewed} when this append was reviewed and is at revision {} now",
                        last.id, last.revision
                    ),
                });
            }

            (last, chain.notes, Some((id, chain.k, count)))
        }
        Some(chain) => (note.clone(), chain.notes, None),
        None => (note.clone(), vec![note.clone()], None),
    };

    let change = Change {
        server,
        view,
        asked: &note,
        target,
        members,
        chained,
        patch,
        cleaned: &cleaned,
        expect_target,
    };

    change.run(redirected).map(Some)
}

/// Refuses the append of `patch` to `note` when the parts it needs, with those the note's chain has, are
/// more than [`PARTS_MAX`]: the refusal the append makes when it is made, for a call that is held first.
/// What the append would refuse for another reason, or makes no part for, is not its to say.
pub(in crate::mcp) fn check_size(
    server: &mut Server,
    view: &View,
    note: &Note,
    patch: &NotePatch,
) -> Result<(), String> {
    let Ok(cleaned) = clean::long_patch(patch) else {
        return Ok(());
    };

    let Some(append) = cleaned.append.as_deref() else {
        return Ok(());
    };

    // The text goes to the last part of a chain.
    let chain = chain_of(server, view, note);

    if let Some(chain) = &chain {
        only_append(note.id, chain, &cleaned)?;
    }

    let (target, at) = match &chain {
        Some(chain) => (&chain.notes[chain.notes.len() - 1], chain.notes.len()),
        None => (note, 1),
    };

    let content = content_of(cleaned.body.as_deref(), target, chain.is_some());
    let joined = clean::join_masked(&content, append);

    if chain.is_none() && joined.chars().count() <= BODY_MAX {
        return Ok(());
    }

    let (_, tails) = divide(&content, &joined);
    let count = at + tails.len();

    // The write that follows names the scope of the note, and refuses a note of another repository.
    if !tails.is_empty() || chain.is_some() && cleaned.title.is_some() {
        scope_of(view, target)?;
    }

    if count > PARTS_MAX {
        return Err(too_long(count, joined.chars().count()));
    }

    Ok(())
}

/// Refuses an append to note `id`, part `chain.k` of its chain, that is not the last part, when it
/// carries other changes: the text goes to the last part, and the changes could not.
fn only_append(id: i64, chain: &Chain, cleaned: &clean::CleanPatch) -> Result<(), String> {
    let count = chain.notes.len();

    if chain.k >= count {
        return Ok(());
    }

    let alone = cleaned.title.is_none() && cleaned.body.is_none() && cleaned.kind.is_none() && cleaned.tags.is_none();

    if alone {
        return Ok(());
    }

    Err(format!(
        "note {id} is part {} of {count}, so text cannot be appended to it with other changes. \
         Append to the last part, note {}, and change this note in a separate call.",
        chain.k,
        chain.notes[count - 1].id
    ))
}

/// An append that goes through the parts: the notes it is about and what it changes.
struct Change<'a> {
    server: &'a mut Server,
    view: &'a View,
    /// The note the call named.
    asked: &'a Note,
    /// The note that takes the text: the note asked for, or the last part of its chain.
    target: Note,
    /// The parts of the chain up to and with the target (the target alone when it is a plain note).
    members: Vec<Note>,
    chained: bool,
    patch: &'a NotePatch,
    cleaned: &'a clean::CleanPatch,
    /// The revision the target was reviewed at, when the call is about another note of the chain.
    expect_target: Option<i64>,
}

/// What an append writes.
struct Plan {
    /// The text the target keeps, and the text of each new part.
    head: String,
    tails: Vec<String>,
    /// The title of every part of the chain once the text is in them.
    titles: Vec<String>,
    /// Which part the target is: the parts before it, and the new parts after it.
    at: usize,
    count: usize,
    /// Whether the parts before the target are numbered again, and the target titled again.
    renumbering: bool,
    renames: bool,
    /// Where the new parts are saved and titles are looked up; none when nothing needs either.
    scope: Option<Target>,
    /// The place the target is kept in, when its scope keeps notes in two: the new parts are saved
    /// there too, and titles are looked up there.
    place: Option<Place>,
}

impl Change<'_> {
    fn run(mut self, redirected: Option<(i64, usize, usize)>) -> Result<Updated, UpdateError> {
        let append = self.cleaned.append.clone().unwrap_or_default();
        let content = self.content();
        let joined = clean::join_masked(&content, &append);
        let (head, tails) = divide(&content, &joined);

        // The part the target is, and how many parts there are once the text is in them.
        let at = self.members.len();
        let count = at + tails.len();

        if count > PARTS_MAX {
            return Err(UpdateError::Failed(too_long(count, joined.chars().count())));
        }

        let base = self.cleaned.title.clone().unwrap_or_else(|| self.base());

        // A chain changes size or name: its earlier parts are renumbered. A plain note is part 1.
        let renumbering = self.chained && (count != at || self.cleaned.title.is_some());
        let renames = renumbering || !self.chained;

        let mut plan = Plan {
            head,
            titles: (1..=count).map(|k| part_title(&base, k, count)).collect(),
            tails,
            at,
            count,
            renumbering,
            renames,
            scope: None,
            place: place_of(self.server, &self.target),
        };

        self.check_origins(renumbering)?;

        if !plan.tails.is_empty() || renames {
            plan.scope = Some(scope_of(self.view, &self.target).map_err(UpdateError::Failed)?);
        }

        self.check_titles(&plan)?;

        let mut undo = Undo::default();

        match self.write(&plan, &mut undo) {
            Ok((saved, added)) => {
                let renumbered = if renumbering && count != at {
                    self.members[..at - 1].iter().map(|note| note.id).collect()
                } else {
                    Vec::new()
                };

                self.refresh(&saved, &added, renumbering);

                Ok(Updated {
                    saved,
                    added: added
                        .iter()
                        .enumerate()
                        .map(|(offset, id)| (*id, at + 1 + offset, count))
                        .collect(),
                    renumbered,
                    redirected,
                })
            }
            Err(error) => Err(self.undo(&plan, undo, error)),
        }
    }

    /// The text of the target that the append follows: its body without the footer, or the body the
    /// call replaces it with.
    fn content(&self) -> String {
        content_of(self.cleaned.body.as_deref(), &self.target, self.chained)
    }

    /// The base the titles of the chain have now.
    fn base(&self) -> String {
        match part_of(&self.target) {
            Some(part) if self.chained => part.base,
            _ => self.target.title.clone(),
        }
    }

    /// Refuses a change to a team note this computer may not change, before anything is written.
    fn check_origins(&self, renumbering: bool) -> Result<(), UpdateError> {
        let touched = if renumbering {
            &self.members[..]
        } else {
            &self.members[self.members.len() - 1..]
        };

        for note in touched {
            if self.server.store.origin(note.id, note.scope) == (NoteOrigin::Team { read_only: true }) {
                return Err(UpdateError::Failed(read_only_error(note.id, note.scope).to_string()));
            }
        }

        Ok(())
    }

    /// Refuses a title another note has, among the titles a new part or a renamed part gets.
    fn check_titles(&mut self, plan: &Plan) -> Result<(), UpdateError> {
        let Some(scope) = &plan.scope else {
            return Ok(());
        };

        for (index, title) in plan.titles.iter().enumerate() {
            let member = self.members.get(index);

            // A part that is not renamed, or is named as it is, takes no title.
            let unchanged = member.is_some_and(|note| clean::normalize(&note.title) == clean::normalize(title));

            if member.is_some() && (unchanged || !plan.renames) {
                continue;
            }

            // A new part is saved beside the target, and a part that is renamed stays where it is:
            // a note of that title on the other side cannot clash with either.
            let place = match member {
                Some(note) => place_of(self.server, note),
                None => plan.place,
            };

            let found = self
                .server
                .store
                .find_by_title_for_save(place, scope, title)
                .map_err(|error| UpdateError::Failed(error.to_string()))?;

            if let Some(found) = found.iter().find(|found| member.is_none_or(|note| note.id != found.id)) {
                return Err(UpdateError::Failed(taken(found.id, title)));
            }
        }

        Ok(())
    }

    /// Makes the writes; the target's saved result and the ids of the new parts.
    fn write(&mut self, plan: &Plan, undo: &mut Undo) -> Result<(Saved, Vec<i64>), UpdateError> {
        let (added, not_listed) = self.insert_parts(plan, undo)?;

        // Each new part but the last names the one after it.
        for (offset, text) in plan.tails.iter().enumerate().take(added.len().saturating_sub(1)) {
            let footer = Footer {
                k: plan.at + 1 + offset,
                n: plan.count,
                previous: Some(if offset == 0 { self.target.id } else { added[offset - 1] }),
                next: Some(added[offset + 1]),
            };

            self.change(added[offset], None, footer.after(text), None)?;
        }

        if plan.renumbering {
            self.renumber(plan, undo)?;
        }

        let mut saved = self.change_target(plan, added.first().copied())?;

        // A new part that could not be listed for the team database is not copied with its note: say so.
        saved.not_listed |= not_listed;

        Ok((saved, added))
    }

    /// Inserts the new parts, each naming the part before it; their ids, and whether any of them could
    /// not be listed as waiting for the team database.
    fn insert_parts(&mut self, plan: &Plan, undo: &mut Undo) -> Result<(Vec<i64>, bool), UpdateError> {
        let (kind, tags) = (
            self.patch.kind.unwrap_or(self.target.kind),
            self.patch.tags.clone().unwrap_or_else(|| self.target.tags.clone()),
        );
        let mut added: Vec<i64> = Vec::new();
        let mut not_listed = false;

        // Only an append with no new part has no scope.
        let Some(scope) = &plan.scope else {
            return Ok((added, not_listed));
        };

        for (offset, text) in plan.tails.iter().enumerate() {
            let footer = Footer {
                k: plan.at + 1 + offset,
                n: plan.count,
                previous: Some(added.last().copied().unwrap_or(self.target.id)),
                next: None,
            };
            let body = footer.after(text);
            fits(&body, footer.previous)?;

            let part = NoteDraft {
                title: plan.titles[plan.at + offset].clone(),
                body,
                kind,
                tags: tags.clone(),
                entities: self.target.entities.clone(),
                provenance: self.patch.provenance.clone(),
            };

            // A note waiting for the team database takes its new parts with it.
            let saved = match plan.place {
                Some(place) => self.server.store.remember_beside(place, scope, &part, self.target.id),
                None => self.server.store.remember(scope, &part),
            }
            .map_err(failed)?;

            undo.created.push(saved.id);
            added.push(saved.id);
            not_listed |= saved.not_listed;
        }

        Ok((added, not_listed))
    }

    /// Numbers the parts before the target again, for the new size of the chain.
    fn renumber(&mut self, plan: &Plan, undo: &mut Undo) -> Result<(), UpdateError> {
        let earlier: Vec<Note> = self.members[..plan.at - 1].to_vec();

        for (index, note) in earlier.iter().enumerate() {
            let content = split_footer(&note.body).map_or(note.body.as_str(), |(content, _)| content);
            let footer = Footer {
                k: index + 1,
                n: plan.count,
                previous: index.checked_sub(1).map(|before| self.members[before].id),
                next: Some(self.members[index + 1].id),
            };

            // A part that was edited since it was read is not written over: the call fails and
            // what it wrote is put back.
            let saved = self
                .change(
                    note.id,
                    Some(plan.titles[index].clone()),
                    footer.after(content),
                    Some(note.revision),
                )
                .map_err(|error| match error {
                    UpdateError::Stale { .. } => UpdateError::Failed(format!(
                        "note {} was changed while this call ran, so it was not numbered again. Call note_update \
                         again to continue.",
                        note.id
                    )),
                    other => other,
                })?;

            undo.changed.push(Changed {
                before: note.clone(),
                revision: (!saved.queued).then_some(saved.revision),
            });
        }

        Ok(())
    }

    /// Changes the target as the call asks, with its text and its footer, naming `next`.
    fn change_target(&mut self, plan: &Plan, next: Option<i64>) -> Result<Saved, UpdateError> {
        let footer = Footer {
            k: plan.at,
            n: plan.count,
            previous: plan.at.checked_sub(2).map(|before| self.members[before].id),
            next,
        };
        let body = footer.after(&plan.head);
        fits(&body, footer.previous)?;

        let patch = NotePatch {
            title: plan.renames.then(|| plan.titles[plan.at - 1].clone()),
            body: Some(body),
            kind: self.patch.kind,
            tags: self.patch.tags.clone(),
            provenance: self.patch.provenance.clone(),
            // The note the call named is the one whose revision it expects, else the note as it was
            // read, or as it was reviewed when the text goes to another part.
            expected_revision: if self.target.id == self.asked.id {
                self.cleaned.expected_revision.or(Some(self.target.revision))
            } else {
                self.expect_target.or(Some(self.target.revision))
            },
            ..NotePatch::default()
        };

        self.server
            .store
            .update(self.view, self.target.id, &patch)
            .map_err(failed)
    }

    /// Changes the title and body of note `id`, when it is still at revision `expected` (if given).
    fn change(
        &mut self,
        id: i64,
        title: Option<String>,
        body: String,
        expected: Option<i64>,
    ) -> Result<Saved, UpdateError> {
        let patch = NotePatch {
            title,
            body: Some(body),
            provenance: self.patch.provenance.clone(),
            expected_revision: expected,
            ..NotePatch::default()
        };

        self.server.store.update(self.view, id, &patch).map_err(failed)
    }

    /// Tells the embedder the notes it holds changed.
    fn refresh(&mut self, saved: &Saved, added: &[i64], renumbering: bool) {
        if !saved.queued {
            vectors::refresh(self.server, saved.id);
        }

        for id in added {
            vectors::refresh(self.server, *id);
        }

        if renumbering {
            for note in &self.members[..self.members.len() - 1] {
                vectors::refresh(self.server, note.id);
            }
        }
    }

    /// Puts back what `undo` holds after `error`, and returns `error`, naming what could not be put
    /// back.
    fn undo(&mut self, plan: &Plan, undo: Undo, error: UpdateError) -> UpdateError {
        let mut left: Vec<String> = Vec::new();
        let scope = plan.scope.clone().unwrap_or(Target::Global);

        for id in undo.created.iter().rev() {
            match self.server.store.forget(self.view, &scope, &Forget::Note(*id)) {
                Ok(_) => vectors::forgot(self.server, *id),
                Err(_) => left.push(format!("note {id} was created and is not deleted")),
            }
        }

        // A note is put back only if nobody changed it since this call did.
        for changed in undo.changed.iter().rev() {
            let note = &changed.before;
            let patch = NotePatch {
                title: Some(note.title.clone()),
                body: Some(note.body.clone()),
                provenance: self.patch.provenance.clone(),
                expected_revision: changed.revision,
                ..NotePatch::default()
            };

            match self.server.store.update(self.view, note.id, &patch) {
                Ok(_) => {}
                Err(StoreError::Stale(_)) => {
                    left.push(format!(
                        "note {} was changed since and keeps its new title and body",
                        note.id
                    ));
                }
                Err(_) => left.push(format!("note {} keeps its new title and body", note.id)),
            }
        }

        if left.is_empty() {
            return error;
        }

        let note = format!("Not undone: {}", left.join(", "));

        match error {
            UpdateError::Stale { revision, message } => UpdateError::Stale {
                revision,
                message: format!("{}. {note}", message.trim_end_matches('.')),
            },
            UpdateError::Failed(message) => UpdateError::Failed(format!("{}. {note}", message.trim_end_matches('.'))),
        }
    }
}

/// The text of `target` that an append follows: the `body` the call replaces it with, else its body
/// without the footer when it is a part of a chain.
fn content_of(body: Option<&str>, target: &Note, chained: bool) -> String {
    if let Some(body) = body {
        return body.to_owned();
    }

    match split_footer(&target.body) {
        Some((content, _)) if chained => content.to_owned(),
        _ => target.body.clone(),
    }
}

/// The head of `joined`, which stays in the target, and the text that continues in new parts.
///
/// `content` is the text the append follows. When it fits the room it is the head and the append
/// starts the new parts. Otherwise the head is its start up to the room, and the rest of it goes into
/// the first new part, in front of the append. A text that fits the room has no new parts.
fn divide(content: &str, joined: &str) -> (String, Vec<String>) {
    let chars: Vec<char> = joined.chars().collect();

    if chars.len() <= ROOM {
        return (joined.to_owned(), Vec::new());
    }

    // Where the content ends in the joined text, unless masking the join changed it (a secret that
    // straddles it).
    let masked = redact_text(content);
    let boundary = joined
        .strip_prefix(masked.as_str())
        .filter(|rest| rest.starts_with('\n'))
        .map(|_| masked.chars().count());

    let cut = match boundary {
        Some(boundary) if boundary > 0 && boundary <= ROOM => boundary,
        _ => cut_at(&chars, ROOM),
    };

    let head: String = chars[..cut].iter().collect();
    let rest: String = chars[cut..].iter().collect();

    (head.trim_end().to_owned(), plan(rest.trim()))
}

/// The note `id` among the notes `view` shows, without counting a hit.
fn peek(server: &mut Server, view: &View, id: i64) -> Option<Note> {
    server.store.peek(view, &[id]).ok()?.into_iter().next()
}

/// Where an append to `note` goes when that is not the note itself: the last part of its chain, as
/// `{"id", "revision"}` of it as it is now.
pub(in crate::mcp) fn redirect_of(server: &mut Server, view: &View, note: &Note) -> Option<serde_json::Value> {
    let chain = chain_of(server, view, note)?;
    let last = chain.notes.last().filter(|_| chain.k < chain.notes.len())?;

    Some(serde_json::json!({ "id": last.id, "revision": last.revision }))
}

/// The scope `note` is in, as the target of a write.
fn scope_of(view: &View, note: &Note) -> Result<Target, String> {
    match (note.scope, &view.repo) {
        (Scope::Global, _) => Ok(Target::Global),
        (Scope::Repo, Some(key)) if note.project.as_deref() == Some(key.key.as_str()) => Ok(Target::Repo(key.clone())),
        _ => Err(format!(
            "note {} is in another repository than the one this call is about, so its text cannot continue in a \
             new part. Call note_update again with the project_path of that repository.",
            note.id
        )),
    }
}

/// The chain `note` is a part of, when it is one and every part of it is found. A part is found by
/// the id its neighbour's footer names, or else by its title.
fn chain_of(server: &mut Server, view: &View, note: &Note) -> Option<Chain> {
    let part = part_of(note)?;
    let (k, n) = (part.footer.k, part.footer.n);
    let scope = scope_of(view, note).ok();
    let place = place_of(server, note);

    let mut notes: Vec<Option<Note>> = vec![None; n];
    notes[k - 1] = Some(note.clone());

    let mut current = note.clone();
    for wanted in (1..k).rev() {
        let link = part_of(&current)?.footer.previous;
        current = neighbour(
            server,
            view,
            (note, scope.as_ref(), place),
            link,
            (&part.base, wanted, n),
        )?;
        notes[wanted - 1] = Some(current.clone());
    }

    let mut current = note.clone();
    for wanted in k + 1..=n {
        let link = part_of(&current)?.footer.next;
        current = neighbour(
            server,
            view,
            (note, scope.as_ref(), place),
            link,
            (&part.base, wanted, n),
        )?;
        notes[wanted - 1] = Some(current.clone());
    }

    Some(Chain {
        k,
        notes: notes.into_iter().collect::<Option<Vec<_>>>()?,
    })
}

/// Part `wanted` of `n` of the chain `base`: the note `link` names when it is that part, else the
/// note with that title in the `place` of the part that links to it. A note the link names is a part
/// only when it is kept like `anchor`, a note of the chain: in the same scope and repository, and on the
/// same side (this computer or the team database).
fn neighbour(
    server: &mut Server,
    view: &View,
    (anchor, scope, place): (&Note, Option<&Target>, Option<Place>),
    link: Option<i64>,
    (base, wanted, n): (&str, usize, usize),
) -> Option<Note> {
    // A footer can name a note kept elsewhere (a pulled copy keeps the team's ids, and a footer can
    // name a note of another scope): such a note is never part of this chain, or text kept on this
    // computer would reach the team database.
    let named = link
        .and_then(|id| peek(server, view, id))
        .filter(|found| same_keeping(found, anchor))
        .filter(|found| place_of(server, found) == place)
        .filter(|found| is_part(found, base, wanted, n));

    if named.is_some() {
        return named;
    }

    let found = server
        .store
        .find_by_title_for_save(place, scope?, &part_title(base, wanted, n))
        .ok()?;

    found.into_iter().find(|found| is_part(found, base, wanted, n))
}

/// True when notes `a` and `b` are kept alike: in the same scope and repository, and on the same side
/// (a note of this computer is never one of the team database, whether or not the scope picks a place).
fn same_keeping(a: &Note, b: &Note) -> bool {
    a.scope == b.scope && a.project == b.project && is_local_id(a.id) == is_local_id(b.id)
}

/// The place `note` is kept in, when its scope keeps notes in two (this computer and the team
/// database): what is added to it goes there too, and never to the other place.
fn place_of(server: &Server, note: &Note) -> Option<Place> {
    if !server.store.picks_place(note.scope) {
        return None;
    }

    Some(if is_local_id(note.id) {
        Place::Local
    } else {
        Place::Remote
    })
}

/// Fails when `body` is longer than a note body, which only an id of more than 14 digits in the
/// footer can cause.
fn fits(body: &str, previous: Option<i64>) -> Result<(), UpdateError> {
    if body.chars().count() > BODY_MAX {
        return Err(UpdateError::Failed(super::crowded(previous.unwrap_or_default())));
    }

    Ok(())
}

fn failed(error: StoreError) -> UpdateError {
    match error {
        StoreError::Stale(revision) => UpdateError::Stale {
            revision,
            message: StoreError::Stale(revision).to_string(),
        },
        other => UpdateError::Failed(other.to_string()),
    }
}
