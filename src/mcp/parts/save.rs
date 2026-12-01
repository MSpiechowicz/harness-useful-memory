//! `note_save` with a body over [`BODY_MAX`]: saved as linked parts.
//!
//! The ids of the parts exist only once they are inserted, so the parts are inserted in order, each
//! with a footer that names the one before it, and every part but the last is then changed to name
//! the one after it. Saving the same text again updates the same notes, found by their titles
//! (`Base (k/n)`), and a save that stops half way is finished by saving it again.

use super::{Footer, is_part, part_of, part_title, plan, stem, taken, too_long};
use crate::backend::Place;
use crate::limits::{BODY_MAX, PARTS_MAX};
use crate::mcp::Server;
use crate::mcp::vectors;
use crate::store::split::{is_local_id, target_scope};
use crate::store::{Note, NoteDraft, NotePatch, Saved, StoreError, Target, View, clean};

/// A note saved: the note itself, or the first part of the parts it was cut into.
#[derive(Debug, Clone)]
pub(crate) struct SavedNote {
    /// The saved note, or its first part. `not_listed` is set when any of the parts is.
    pub saved: Saved,
    /// Every part in order; empty when the note was not cut.
    pub parts: Vec<i64>,
    /// The first parts of chains of the same title and another size that exist already (see
    /// [`save`]).
    pub older: Vec<i64>,
}

impl SavedNote {
    /// A note saved whole.
    pub(crate) fn whole(saved: Saved) -> Self {
        Self {
            saved,
            parts: Vec::new(),
            older: Vec::new(),
        }
    }
}

/// Saves `draft` (a body over [`BODY_MAX`] characters) in `target` as linked parts, into `place` when
/// one is picked.
///
/// - Each part is titled `Base (k/n)` and keeps the kind, tags and entities.
/// - A title that is taken by a note that is not that part of a chain refuses the save before
///   anything is written. A plain note titled `Base`, when the chain has no first part yet, becomes
///   its first part and keeps its id.
/// - Chains of the same title and another size are left alone and listed in [`SavedNote::older`].
pub(in crate::mcp) fn save(
    server: &mut Server,
    target: &Target,
    draft: &NoteDraft,
    place: Option<Place>,
) -> Result<SavedNote, String> {
    let cleaned = clean::long_draft(draft).map_err(|error| error.to_string())?;
    let tags: Vec<String> = cleaned.tags.split_whitespace().map(str::to_owned).collect();
    let texts = plan(&cleaned.body);
    let count = texts.len();

    if count > PARTS_MAX {
        return Err(too_long(count, cleaned.body.chars().count()));
    }

    let base = cleaned.title;
    let titles: Vec<String> = (1..=count).map(|k| part_title(&base, k, count)).collect();
    let Checked { became_first, kept_in } = checked(server, target, place, &base, &titles)?;

    // Parts of a note kept on this computer are kept here too, not sent to the team database.
    let place = place.or(kept_in);
    let older = older_chains(server, target, place, &base, count)?;

    let mut ids: Vec<i64> = Vec::new();
    let mut first: Option<Saved> = None;
    let mut not_listed = false;

    for (index, text) in texts.iter().enumerate() {
        let k = index + 1;
        let footer = Footer {
            k,
            n: count,
            previous: ids.last().copied(),
            next: None,
        };
        let body = footer.after(text);
        fits(&body, footer.previous).map_err(|message| partly(&message, &ids))?;

        // The plain note a chain takes over is written under its own title first, to be replaced.
        let title = if k == 1 && became_first {
            base.clone()
        } else {
            titles[index].clone()
        };
        let part = NoteDraft {
            title,
            body,
            kind: draft.kind,
            tags: tags.clone(),
            entities: cleaned.entities.clone(),
            provenance: draft.provenance.clone(),
        };

        let saved = match place {
            Some(place) => server.store.remember_to(place, target, &part),
            None => server.store.remember(target, &part),
        }
        .map_err(|error| partly(&error.to_string(), &ids))?;

        not_listed |= saved.not_listed;
        ids.push(saved.id);

        // The last part is final as it is inserted, every other one is changed to name the next.
        if k == count {
            vectors::refresh(server, saved.id);
        }

        if k == 1 {
            first = Some(saved);
        }
    }

    let view = View::around(target);

    for index in 0..count - 1 {
        let k = index + 1;
        let footer = Footer {
            k,
            n: count,
            previous: index.checked_sub(1).map(|before| ids[before]),
            next: Some(ids[k]),
        };
        let patch = NotePatch {
            title: (k == 1 && became_first).then(|| titles[0].clone()),
            body: Some(footer.after(&texts[index])),
            provenance: draft.provenance.clone(),
            ..NotePatch::default()
        };

        let saved = server
            .store
            .update(&view, ids[index], &patch)
            .map_err(|error| partly(&error.to_string(), &ids))?;

        not_listed |= saved.not_listed;

        if k == 1 {
            // The first part was created by the save, though it was changed after it.
            let created = first.as_ref().is_some_and(|inserted| inserted.created);
            first = Some(Saved {
                created,
                ..saved.clone()
            });
        }

        if !saved.queued {
            vectors::refresh(server, ids[index]);
        }
    }

    let Some(first) = first else {
        return Err("nothing was saved".to_owned());
    };

    Ok(SavedNote {
        saved: super::merged(&first, not_listed),
        parts: ids,
        older,
    })
}

/// What [`checked`] found.
struct Checked {
    /// Whether the plain note titled `base` becomes the first part.
    became_first: bool,
    /// The place the notes the save replaces are kept in, when the save picked none and the scope
    /// keeps notes in two places: this computer, when they are all here.
    kept_in: Option<Place>,
}

/// Checks the titles of the parts before anything is written, and says whether the plain note
/// titled `base` becomes the first part (there is no first part yet, and a note that is not a part
/// of a chain has the title), and where the notes the save replaces are kept.
///
/// A title is looked up wherever the save may write it (see [`find`]), so a note of that title that
/// the write would replace is found. A save that picks no place and would replace notes kept on this
/// computer and in the team database is refused: the parts of a chain stay on one side.
fn checked(
    server: &mut Server,
    target: &Target,
    place: Option<Place>,
    base: &str,
    titles: &[String],
) -> Result<Checked, String> {
    let count = titles.len();
    let stem = stem(base, count);
    let mut first_exists = false;
    let mut replaced: Vec<i64> = Vec::new();

    for (index, title) in titles.iter().enumerate() {
        for found in find(server, target, place, title)? {
            if !is_part(&found, &stem, index + 1, count) {
                return Err(taken(found.id, title));
            }

            first_exists |= index == 0;
            replaced.push(found.id);
        }
    }

    let mut became_first = false;

    if !first_exists {
        let plain: Vec<i64> = find(server, target, place, base)?
            .iter()
            .filter(|note| part_of(note).is_none())
            .map(|note| note.id)
            .collect();

        // A save of a title kept on this computer updates that note, whatever the team database has.
        let kept = plain
            .iter()
            .copied()
            .find(|id| is_local_id(*id))
            .or(plain.first().copied());

        became_first = kept.is_some();
        replaced.extend(kept);
    }

    let kept_in = if place.is_none() && server.store.picks_place(target_scope(target)) {
        let here = replaced.iter().filter(|id| is_local_id(**id)).count();

        if here == replaced.len() && here > 0 {
            Some(Place::Local)
        } else if here > 0 {
            return Err(split_chain(base));
        } else {
            None
        }
    } else {
        None
    };

    Ok(Checked { became_first, kept_in })
}

/// The refusal for a chain whose parts are kept both on this computer and in the team database.
fn split_chain(base: &str) -> String {
    format!(
        "the parts of \"{base}\" are kept both on this computer and in the team database, so the text cannot \
         continue in them. Delete the notes of one side or give this note another title."
    )
}

/// The ids of the first parts of the chains titled like `base` with another number of parts than
/// `count`.
fn older_chains(
    server: &mut Server,
    target: &Target,
    place: Option<Place>,
    base: &str,
    count: usize,
) -> Result<Vec<i64>, String> {
    let mut older = Vec::new();

    for size in (2..=PARTS_MAX).filter(|size| *size != count) {
        let title = part_title(base, 1, size);

        for found in find(server, target, place, &title)? {
            if is_part(&found, &stem(base, size), 1, size) {
                older.push(found.id);
            }
        }
    }

    Ok(older)
}

/// The notes titled `title` that a save into `place` may write to or replace: with the notes of one
/// place that is the one note of the title, with a place of this computer and a team database the
/// notes of both that the save can reach.
fn find(server: &mut Server, target: &Target, place: Option<Place>, title: &str) -> Result<Vec<Note>, String> {
    server
        .store
        .find_by_title_for_save(place, target, title)
        .map_err(|error: StoreError| error.to_string())
}

/// Fails when `body` is longer than a note body, which only an id of more than 14 digits in the
/// footer can cause.
fn fits(body: &str, previous: Option<i64>) -> Result<(), String> {
    if body.chars().count() > BODY_MAX {
        return Err(super::crowded(previous.unwrap_or_default()));
    }

    Ok(())
}

/// `message`, with the parts saved before it and what to do about them.
fn partly(message: &str, ids: &[i64]) -> String {
    if ids.is_empty() {
        return message.to_owned();
    }

    let saved: Vec<String> = ids.iter().map(|id| format!("#{id}")).collect();

    format!(
        "{}. Parts saved before it failed: {}. Save the same note again to finish it.",
        message.trim_end_matches('.'),
        saved.join(", ")
    )
}
