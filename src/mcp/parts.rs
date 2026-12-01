//! Long notes: a text over [`BODY_MAX`] characters is saved as linked parts.
//!
//! A `note_save` with a longer body is cut into at most [`PARTS_MAX`] notes titled `Base (k/n)`, each
//! ending with a footer line that links its neighbours (`Part 2 of 3 · previous #41 · next #43`), and
//! a `note_update` that appends past the limit continues the note in new parts the same way. The
//! text is masked as a whole before it is cut ([`clean::masked_block`]), so a secret that straddles a
//! cut is masked.
//!
//! This module holds what needs no store: cutting a text, and writing and reading the titles and
//! footers that make a chain. [`save`] and [`update`] write the parts.

pub(super) mod save;
pub(super) mod update;

use crate::limits::{BODY_MAX, PARTS_MAX, TITLE_MAX};
use crate::store::clean::{CleanDraft, CleanPatch};
use crate::store::{Note, NoteDraft, NotePatch, Saved, clean};

/// What the footer of a part may take of its body, in characters, with its two line breaks: the
/// footer of part 10 of 10 with two ids of up to 14 digits.
pub(super) const FOOTER_ROOM: usize = 72;

/// The most characters of text one part holds besides its footer.
pub(super) const ROOM: usize = BODY_MAX - FOOTER_ROOM;

/// How many times a cut is tried again with less room when a part with its footer does not pass
/// [`clean::body`] as it is.
const RETRIES: usize = 6;

/// The footer line of a part: which part it is, and the ids of its neighbours.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Footer {
    pub k: usize,
    pub n: usize,
    pub previous: Option<i64>,
    pub next: Option<i64>,
}

impl Footer {
    /// `Part k of n`, then ` · previous #id` and ` · next #id` when the part has them.
    pub(super) fn line(&self) -> String {
        let mut line = format!("Part {} of {}", self.k, self.n);

        if let Some(id) = self.previous {
            line.push_str(&format!(" · previous #{id}"));
        }

        if let Some(id) = self.next {
            line.push_str(&format!(" · next #{id}"));
        }

        line
    }

    /// `content`, a blank line and the footer.
    pub(super) fn after(&self, content: &str) -> String {
        format!("{content}\n\n{}", self.line())
    }

    /// The footer `line` is, when it is one: `Part k of n` (one or two digits each, k at most n),
    /// then optionally ` · previous #id` and ` · next #id`.
    fn parse(line: &str) -> Option<Self> {
        let rest = line.strip_prefix("Part ")?;
        let (k, rest) = number(rest, 2)?;
        let rest = rest.strip_prefix(" of ")?;
        let (n, mut rest) = number(rest, 2)?;

        let mut footer = Self {
            k,
            n,
            previous: None,
            next: None,
        };

        if let Some(after) = rest.strip_prefix(" · previous #") {
            let (id, after) = id(after)?;
            footer.previous = Some(id);
            rest = after;
        }

        if let Some(after) = rest.strip_prefix(" · next #") {
            let (id, after) = id(after)?;
            footer.next = Some(id);
            rest = after;
        }

        (rest.is_empty() && k >= 1 && k <= n).then_some(footer)
    }
}

/// The leading digits of `text` (at most `digits` of them) as a number, and what follows.
fn number(text: &str, digits: usize) -> Option<(usize, &str)> {
    let length = text.bytes().take_while(u8::is_ascii_digit).count();

    if length == 0 || length > digits {
        return None;
    }

    Some((text[..length].parse().ok()?, &text[length..]))
}

/// The leading digits of `text` as a note id, and what follows.
fn id(text: &str) -> Option<(i64, &str)> {
    let length = text.bytes().take_while(u8::is_ascii_digit).count();

    if length == 0 {
        return None;
    }

    Some((text[..length].parse().ok()?, &text[length..]))
}

/// The text of `body` before its footer, and the footer, when its last line is one and some text
/// comes before it.
pub(super) fn split_footer(body: &str) -> Option<(&str, Footer)> {
    let (content, last) = body.trim_end().rsplit_once('\n')?;
    let footer = Footer::parse(last)?;
    let content = content.trim_end();

    (!content.is_empty()).then_some((content, footer))
}

/// `base` cut so that the title of any part of `n` is at most [`TITLE_MAX`] characters: the base
/// every part of a chain of `n` keeps, whatever its number.
pub(super) fn stem(base: &str, n: usize) -> String {
    let widest = format!(" ({n}/{n})").chars().count();
    let base: String = base.chars().take(TITLE_MAX.saturating_sub(widest)).collect();

    base.trim_end().to_owned()
}

/// `Base (k/n)`, the base cut as [`stem`] does.
pub(super) fn part_title(base: &str, k: usize, n: usize) -> String {
    format!("{} ({k}/{n})", stem(base, n))
}

/// The base, `k` and `n` of a title that ends with ` (k/n)`.
fn parse_title(title: &str) -> Option<(&str, usize, usize)> {
    let inner = title.strip_suffix(')')?;
    let (base, numbers) = inner.rsplit_once(" (")?;
    let (k, n) = numbers.split_once('/')?;

    let (k, rest) = number(k, 3)?;
    let (n, tail) = number(n, 3)?;
    let base = base.trim_end();

    (rest.is_empty() && tail.is_empty() && !base.is_empty()).then_some((base, k, n))
}

/// A note that is a part of a chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Part {
    /// The title without ` (k/n)`.
    pub base: String,
    pub footer: Footer,
}

/// What `note` is a part of: its title ends with ` (k/n)` and the last line of its body is the
/// footer of the same part, with 2 to [`PARTS_MAX`] parts. A note titled like a part with no such
/// footer is a plain note.
pub(super) fn part_of(note: &Note) -> Option<Part> {
    let (base, k, n) = parse_title(&note.title)?;
    let (_, footer) = split_footer(&note.body)?;

    ((2..=PARTS_MAX).contains(&n) && footer.k == k && footer.n == n).then(|| Part {
        base: base.to_owned(),
        footer,
    })
}

/// Whether `note` is part `k` of `n` of the chain with `base`.
pub(super) fn is_part(note: &Note, base: &str, k: usize, n: usize) -> bool {
    part_of(note).is_some_and(|part| {
        part.footer.k == k && part.footer.n == n && clean::normalize(&part.base) == clean::normalize(base)
    })
}

/// The refusal for a title another note has.
pub(super) fn taken(id: i64, title: &str) -> String {
    format!("note {id} already has the title \"{title}\". Give this note another title or update note {id}.")
}

/// The refusal for a text that would take more than [`PARTS_MAX`] parts.
pub(super) fn too_long(parts: usize, characters: usize) -> String {
    format!(
        "the text is {characters} characters, which takes {parts} linked parts, and a note has at most {PARTS_MAX} \
         (about {} characters). Shorten it or save it as separate notes.",
        PARTS_MAX * ROOM
    )
}

/// The refusal for a footer that does not fit the room it was given, which only an id of more than 14
/// digits can cause.
pub(super) fn crowded(id: i64) -> String {
    format!("the footer of the part next to note {id} does not fit in the note")
}

/// Refuses a whole `body` for a note that a store would bound by [`BODY_MAX`]: only an append continues
/// a note in parts, and a body that replaces the text has no way to be cut.
pub(super) fn check_whole_body(body: Option<&str>) -> Result<(), String> {
    let Some(body) = body else {
        return Ok(());
    };

    let length = clean::body_length(body);

    if length > BODY_MAX {
        return Err(format!(
            "body would be {length} characters (most {BODY_MAX}). A whole body cannot be split into parts. Save a new \
             note with note_save, which splits long text into linked parts."
        ));
    }

    Ok(())
}

/// `draft` cleaned and checked as a save of it would, with the body unbounded as long as it takes
/// at most [`PARTS_MAX`] parts: for a call that is held before it is saved.
pub(super) fn checked_draft(draft: &NoteDraft) -> Result<CleanDraft, String> {
    let cleaned = clean::long_draft(draft).map_err(|error| error.to_string())?;
    let characters = cleaned.body.chars().count();

    if characters > BODY_MAX {
        let parts = plan(&cleaned.body).len();

        if parts > PARTS_MAX {
            return Err(too_long(parts, characters));
        }
    }

    Ok(cleaned)
}

/// `patch` cleaned and checked as an update of it would, with `append` unbounded as long as it takes
/// at most [`PARTS_MAX`] parts: for a call that is held before it is made.
pub(super) fn checked_patch(patch: &NotePatch) -> Result<CleanPatch, String> {
    let cleaned = clean::long_patch(patch).map_err(|error| error.to_string())?;

    if let Some(append) = &cleaned.append {
        let characters = append.chars().count();
        let parts = characters.div_ceil(ROOM);

        if parts > PARTS_MAX {
            return Err(too_long(parts, characters));
        }
    }

    Ok(cleaned)
}

/// `saved` of a chain's first part with `not_listed` set when any of its parts is not listed.
pub(super) fn merged(first: &Saved, not_listed: bool) -> Saved {
    Saved {
        not_listed: first.not_listed || not_listed,
        ..first.clone()
    }
}

/// `masked` (a text that is masked already) cut into parts of at most [`ROOM`] characters, or less
/// when a part with its footer would not pass [`clean::body`] as it is: masking a part must not change
/// it, or the parts would no longer join to the text.
pub(super) fn plan(masked: &str) -> Vec<String> {
    let widest = Footer {
        k: PARTS_MAX,
        n: PARTS_MAX,
        previous: Some(99_999_999_999),
        next: Some(99_999_999_999),
    };
    let fits = |part: &String| {
        let body = widest.after(part);
        clean::body(&body).is_ok_and(|checked| checked == body)
    };

    let mut room = ROOM;
    let mut parts = split(masked, room);

    for _ in 0..RETRIES {
        if parts.iter().all(fits) {
            break;
        }

        room -= room / 16;
        parts = split(masked, room);
    }

    parts
}

/// `text` (trimmed) cut into parts of at most `room` characters, each trimmed and none empty.
///
/// A cut is the last point within `room` and not before half of it, in this order of preference: a
/// blank line, a line break, the end of a sentence, any whitespace. Without one the text is cut at
/// `room`, moved back so that it never lands inside a run of mask characters. The whitespace at a cut
/// is dropped, so the parts joined are the text, apart from it.
pub(super) fn split(text: &str, room: usize) -> Vec<String> {
    let chars: Vec<char> = text.trim().chars().collect();
    let mut parts: Vec<String> = Vec::new();
    let mut start = 0;

    while chars.len() - start > room {
        let cut = cut_at(&chars[start..], room);
        parts.push(trimmed(&chars[start..start + cut]));
        start += cut;

        while chars.get(start).is_some_and(|character| character.is_whitespace()) {
            start += 1;
        }
    }

    if start < chars.len() {
        parts.push(trimmed(&chars[start..]));
    }

    parts
}

fn trimmed(chars: &[char]) -> String {
    chars.iter().collect::<String>().trim_end().to_owned()
}

/// Where the first part of `chars`, which has more than `room` characters, ends: the number of
/// characters it keeps (see [`split`]). It is more than 0.
pub(super) fn cut_at(chars: &[char], room: usize) -> usize {
    let least = room / 2;

    // The last start of a whitespace run within the window, by what the run holds.
    let [mut blank, mut line, mut sentence, mut space] = [None; 4];

    for at in 1..=room.min(chars.len() - 1) {
        let starts_run = chars[at].is_whitespace() && !chars[at - 1].is_whitespace();

        if !starts_run || at < least {
            continue;
        }

        let run = chars[at..].iter().take_while(|character| character.is_whitespace());
        let breaks = run.filter(|character| **character == '\n').count();

        if breaks >= 2 {
            blank = Some(at);
        } else if breaks == 1 {
            line = Some(at);
        } else if matches!(chars[at - 1], '.' | '!' | '?') {
            sentence = Some(at);
        } else {
            space = Some(at);
        }
    }

    if let Some(at) = blank.or(line).or(sentence).or(space) {
        return at;
    }

    // No whitespace to cut at: a hard cut, never between two mask characters.
    let mut at = room;

    while at > 0 && chars[at - 1] == '•' && chars[at] == '•' {
        at -= 1;
    }

    if at == 0 { room } else { at }
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;
    use crate::store::{Authors, NoteKind, Provenance, Scope};

    fn note(title: &str, body: &str) -> Note {
        Note {
            id: 1,
            scope: Scope::Repo,
            project: None,
            kind: NoteKind::Note,
            title: title.to_owned(),
            body: body.to_owned(),
            tags: Vec::new(),
            entities: Vec::new(),
            provenance: Provenance::default(),
            created_at: 0,
            updated_at: 0,
            revision: 1,
            hits: 0,
            lang: None,
            usage: None,
            authors: Authors::default(),
        }
    }

    fn lengths(parts: &[String]) -> Vec<usize> {
        parts.iter().map(|part| part.chars().count()).collect()
    }

    fn compact(text: &str) -> String {
        text.split_whitespace().collect()
    }

    #[test]
    fn a_text_that_fits_is_one_part_as_it_is() {
        assert_eq!(split("  short text\n", 100), vec!["short text".to_owned()]);
    }

    #[test]
    fn a_blank_line_is_cut_at_before_a_line_break_a_sentence_end_and_a_space() {
        // A blank line wins over the line break, the sentence end and the spaces after it.
        assert_eq!(split("aaaa bbbb. cccc\n\ndddd eeee ffff", 24)[0], "aaaa bbbb. cccc");

        // Without one, the last line break wins.
        assert_eq!(split("aaaa bbbb. cccc\ndddd eeee ffff gggg", 24)[0], "aaaa bbbb. cccc");

        // Without a line break, the end of a sentence wins over a later space.
        assert_eq!(split("aaaa bbbb cccc. dddd eeee ffff gggg", 24)[0], "aaaa bbbb cccc.");
        assert_eq!(
            split("aaaa bbbb. cccc dddd eeee. ffff gggg hhhh", 28)[0],
            "aaaa bbbb. cccc dddd eeee."
        );

        // Without a sentence end, the last space.
        assert_eq!(
            split("aaaa bbbb cccc dddd eeee ffff gggg", 24)[0],
            "aaaa bbbb cccc dddd eeee"
        );
    }

    #[test]
    fn a_cut_is_never_before_half_of_the_room() {
        // The only whitespace is at 5, before half of 20: a hard cut at 20.
        let parts = split("aaaaa bbbbbbbbbbbbbbbbbbbbbbbbbb", 20);
        assert_eq!(lengths(&parts), vec![20, 12]);
        assert_eq!(parts[0], "aaaaa bbbbbbbbbbbbbb");
    }

    #[test]
    fn parts_hold_multi_byte_characters_by_characters_and_none_is_empty() {
        let text = "żółć 😀 ".repeat(40);
        let parts = split(&text, 30);

        assert!(parts.len() > 1);
        assert!(
            lengths(&parts).iter().all(|length| (1..=30).contains(length)),
            "{:?}",
            lengths(&parts)
        );
        assert_eq!(compact(&parts.join(" ")), compact(&text));

        let hard = "ż".repeat(95);
        let parts = split(&hard, 40);
        assert_eq!(lengths(&parts), vec![40, 40, 15]);
    }

    #[test]
    fn the_parts_joined_are_the_text_apart_from_the_whitespace_at_the_cuts() {
        let text = "One line.\n\nSecond paragraph, with   spaces and a tab\there.\nThird line\n\n\nFourth. ".repeat(30);
        let parts = split(&text, 200);

        assert!(parts.len() > 3);
        assert!(parts.iter().all(|part| part == part.trim() && !part.is_empty()));
        assert_eq!(compact(&parts.concat()), compact(&text));
    }

    #[test]
    fn a_hard_cut_never_lands_inside_a_run_of_mask_characters() {
        let text = format!("{}{}{}", "a".repeat(18), "••••", "b".repeat(30));
        let parts = split(&text, 20);

        // 18 letters, then a cut before the mask rather than in it.
        assert_eq!(parts[0], "a".repeat(18));
        assert!(parts[1].starts_with("••••b"), "{}", parts[1]);

        // A run that fills the text is cut at the room all the same.
        let only = "•".repeat(50);
        assert_eq!(lengths(&split(&only, 20)), vec![20, 20, 10]);
    }

    #[test]
    fn a_secret_across_a_cut_is_masked_in_every_stored_part() {
        let secret = format!("{}{}", ["gh", "p_"].concat(), "A1b2C3d4E5f6G7h8I9j0K1l2M3n4O5p6");
        let text = format!("{} {secret} {}", "word ".repeat(1585), "tail ".repeat(100));
        let masked = clean::masked_block(&text);
        assert!(!masked.contains(&secret));

        // The secret starts a few characters before the cut at the room.
        let parts = plan(&masked);
        assert!(parts.len() > 1);
        assert!(
            parts
                .iter()
                .all(|part| !part.contains("ghp_") && !part.contains("A1b2C3"))
        );
        assert!(parts.iter().any(|part| part.contains("••••")));
        assert!(parts.iter().all(|part| part.chars().count() <= ROOM));
        assert_eq!(compact(&parts.concat()), compact(&masked));
    }

    #[test]
    fn a_plan_keeps_every_part_with_its_footer_within_the_body_limit() {
        let text = "sentence. ".repeat(3000);
        let parts = plan(&text);

        assert_eq!(parts.len(), 4);
        for part in &parts {
            let body = Footer {
                k: 4,
                n: 4,
                previous: Some(99_999_999_999),
                next: None,
            }
            .after(part);
            assert!(body.chars().count() <= BODY_MAX, "{}", body.chars().count());
        }
    }

    #[test]
    fn a_footer_is_written_and_read_back() {
        for footer in [
            Footer {
                k: 1,
                n: 3,
                previous: None,
                next: Some(42),
            },
            Footer {
                k: 2,
                n: 3,
                previous: Some(41),
                next: Some(43),
            },
            Footer {
                k: 3,
                n: 3,
                previous: Some(42),
                next: None,
            },
            Footer {
                k: 10,
                n: 10,
                previous: Some(1_000_000_007),
                next: None,
            },
            Footer {
                k: 1,
                n: 2,
                previous: None,
                next: None,
            },
        ] {
            let body = footer.after("The text.\n\nSecond paragraph.");
            assert_eq!(
                split_footer(&body),
                Some(("The text.\n\nSecond paragraph.", footer)),
                "{body}"
            );
        }

        assert_eq!(
            Footer {
                k: 2,
                n: 3,
                previous: Some(41),
                next: Some(43)
            }
            .line(),
            "Part 2 of 3 · previous #41 · next #43"
        );
    }

    #[test]
    fn a_last_line_that_only_looks_like_a_footer_is_not_one() {
        for last in [
            "Part 2 of 3 · previous #",
            "Part 2 of 3 · previous #4x",
            "Part 2 of 3 · next #5 · previous #4",
            "Part 2 of 3 and more",
            "Part 4 of 3",
            "Part 0 of 3",
            "Part 2 of 100",
            "part 2 of 3",
            "Part 2 of 3 - previous #4",
            "  Part 2 of 3",
        ] {
            let body = format!("text\n\n{last}");
            assert_eq!(split_footer(&body).map(|(_, footer)| footer), None, "{last:?}");
        }

        // The footer must be the last line, and some text must come before it.
        assert_eq!(split_footer("Part 1 of 2\n\nmore text"), None);
        assert_eq!(split_footer("Part 1 of 2"), None);
        assert_eq!(split_footer("\nPart 1 of 2"), None);
    }

    #[test]
    fn a_title_with_a_base_cut_for_the_widest_suffix_stays_within_the_title_limit() {
        let base = "b".repeat(TITLE_MAX);

        for k in 1..=10 {
            let title = part_title(&base, k, 10);
            assert!(title.chars().count() <= TITLE_MAX, "{title}");
            assert_eq!(
                parse_title(&title).map(|(base, k, n)| (base.len(), k, n)),
                Some((112, k, 10))
            );
        }

        assert_eq!(part_title("Deploy notes", 2, 3), "Deploy notes (2/3)");
        assert_eq!(
            part_title(&format!("{}  ", "c".repeat(112)), 1, 10),
            format!("{} (1/10)", "c".repeat(112))
        );
    }

    #[test]
    fn only_a_title_and_a_footer_that_agree_make_a_part() {
        let part = note("Deploy (2/3)", "text\n\nPart 2 of 3 · previous #1 · next #3");
        assert_eq!(
            part_of(&part).map(|part| (part.base, part.footer.k, part.footer.n)),
            Some(("Deploy".to_owned(), 2, 3))
        );
        assert!(is_part(&part, "deploy", 2, 3));
        assert!(!is_part(&part, "Deploy", 1, 3));
        assert!(!is_part(&part, "Other", 2, 3));

        // A plain title that ends like a part has no footer.
        assert_eq!(part_of(&note("Deploy (1/2)", "text only")), None);
        // A footer of another part, or of another size, does not agree.
        assert_eq!(
            part_of(&note("Deploy (1/2)", "text\n\nPart 2 of 2 · previous #4")),
            None
        );
        assert_eq!(
            part_of(&note("Deploy (2/3)", "text\n\nPart 2 of 4 · previous #1 · next #3")),
            None
        );
        // A title with no base, no numbers or too many parts is not a part either.
        assert_eq!(part_of(&note("(1/2)", "text\n\nPart 1 of 2 · next #2")), None);
        assert_eq!(part_of(&note("Deploy (a/2)", "text\n\nPart 1 of 2 · next #2")), None);
        assert_eq!(part_of(&note("Deploy (1/11)", "text\n\nPart 1 of 11 · next #2")), None);
        assert_eq!(part_of(&note("Deploy (1/1)", "text\n\nPart 1 of 1")), None);
    }
}
