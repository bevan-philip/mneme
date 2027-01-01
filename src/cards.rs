use std::fmt::Write as _;

use anki::card::CardId;
use anki::collection::Collection;
use anki::decks::DeckId;
use anki::decks::DeckKind;
use anki::notes::Note;
use anki::notes::NoteId;
use anki::notetype::Notetype;
use anki::search::SearchNode;
use anki::search::SortMode;
use anki::text::html_to_text_line;
use anki_proto::notes::note_fields_check_response::State as NoteFieldsState;
use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use clap::ValueEnum;
use serde_json::Value;

use crate::cli::Column;

/// List every card matching `search` (Anki's own search syntax, e.g.
/// `deck:Spanish tag:verb`; an empty string matches everything) as a
/// tab-separated table.
pub fn list_cards(
    col: &mut Collection,
    search: &str,
    columns: &[Column],
    json: bool,
) -> Result<String> {
    let card_ids = crate::card_state::search_cards(col, search, SortMode::NoOrder)?;
    let mut out = String::new();
    let mut objects = Vec::new();
    let need_question = columns.contains(&Column::Question);
    for cid in card_ids {
        let card = col
            .storage
            .get_card(cid)?
            .context("card disappeared mid-listing")?;
        // Metadata-only queries don't need to read note content or run templates.
        let mut question = String::new();
        let mut notetype = String::new();
        if need_question || columns.contains(&Column::Notetype) {
            let note = col
                .storage
                .get_note(card.note_id())?
                .context("card references a missing note")?;
            let nt = col
                .get_notetype(note.notetype_id)?
                .context("note references a missing notetype")?;
            notetype = nt.name.clone();
            if need_question {
                let template = nt.get_template(card.template_idx())?;
                let rendered = col.render_card(&note, &card, &nt, template, false, false)?;
                // Match the browser's Question column, including multiline fronts.
                question = html_to_text_line(&rendered.question(), true).into_owned();
            }
        }
        let did = card.deck_id();
        let proto = anki_proto::cards::Card::from(card);
        let mut object = serde_json::Map::new();
        for (index, column) in columns.iter().enumerate() {
            let value = match column {
                Column::Id => Value::from(cid.0),
                Column::Nid => Value::from(proto.note_id),
                Column::Deck => {
                    let deck = col
                        .get_deck(did)?
                        .context("card references a missing deck")?;
                    Value::from(deck.name.human_name())
                }
                Column::Notetype => Value::from(notetype.as_str()),
                Column::Question => Value::from(question.as_str()),
                Column::Modified => Value::from(proto.mtime_secs),
                Column::Flag => Value::from(proto.flags & 7),
                Column::Queue => Value::from(proto.queue),
            };
            if json {
                let name = column.to_possible_value().unwrap();
                object.insert(name.get_name().to_owned(), value);
            } else {
                if index > 0 {
                    out.push('\t');
                }
                match value {
                    Value::String(s) => out.push_str(&s.replace(['\t', '\n', '\r'], " ")),
                    _ => write!(out, "{value}").unwrap(),
                }
            }
        }
        if json {
            objects.push(object);
        } else {
            out.push('\n');
        }
    }
    if json {
        out = serde_json::to_string(&objects)?;
        out.push('\n');
    }
    Ok(out)
}

/// Dump the note behind `card_id` as an editable text file (see
/// `render_note_file`).
pub fn show(col: &mut Collection, card_id: i64) -> Result<String> {
    let card = col
        .storage
        .get_card(CardId(card_id))?
        .with_context(|| format!("no such card: {card_id}"))?;
    show_note(col, card.note_id())
}

fn show_note(col: &mut Collection, id: NoteId) -> Result<String> {
    let note = col
        .storage
        .get_note(id)?
        .context("card references a missing note")?;
    let notetype = col
        .get_notetype(note.notetype_id)?
        .context("note references a missing notetype")?;
    Ok(render_note_file(&note, &notetype))
}

/// A deck belongs to a card, so even selecting one card doesn't tell us
/// where its siblings belong. Leave placement out of a note export.
pub fn export(col: &mut Collection, cards: &[CardId]) -> Result<String> {
    if cards.is_empty() {
        bail!("no cards matched; nothing exported");
    }
    let mut out = String::new();
    for id in note_ids(col, cards)? {
        if !out.is_empty() {
            writeln!(out, "{NOTE_DELIMITER}").unwrap();
        }
        writeln!(out, "# nid: {id}").unwrap();
        out.push_str(&show_note(col, id)?);
    }
    Ok(out)
}

/// Parse `file_text` (as produced by `show`) and apply it to the note behind
/// `card_id`. Editing one card of a note with several card templates edits
/// all of that note's cards, same as Anki's own editor.
/// Returns the notes the edited note now duplicates, if any (see
/// `check_duplicate`): like Anki's editor, a duplicate is only warned about.
pub fn edit(col: &mut Collection, card_id: i64, file_text: &str) -> Result<Vec<i64>> {
    let card = col
        .storage
        .get_card(CardId(card_id))?
        .with_context(|| format!("no such card: {card_id}"))?;
    let mut note = col
        .storage
        .get_note(card.note_id())?
        .context("card references a missing note")?;
    let notetype = col
        .get_notetype(note.notetype_id)?
        .context("note references a missing notetype")?;

    let parsed = parse_note_file(file_text)?;
    apply_note_file(&mut note, &notetype, &parsed)?;
    col.update_note(&mut note)?;
    check_duplicate(col, &note)
}

#[derive(Debug, Clone, Copy, Default)]
pub struct AddOptions {
    pub refuse_duplicates: bool,
    pub allow_missing_cloze: bool,
}

/// Check new notes before writing. Duplicate policy is applied separately
/// at write time, so it also sees notes added earlier in the same batch.
pub(crate) fn validate_new_note(
    col: &mut Collection,
    note: &Note,
    options: AddOptions,
) -> Result<()> {
    match col.note_fields_check(note)? {
        NoteFieldsState::Normal | NoteFieldsState::Duplicate => Ok(()),
        NoteFieldsState::Empty => bail!("first field is empty"),
        // The flag answers desktop's confirmation prompt. It must not
        // suppress other field errors.
        // https://github.com/ankitects/anki/blob/90581f54fce86ecf869154df404fcfe4fda46e4c/ts/routes/editor/NoteEditor.svelte#L550-L586
        NoteFieldsState::MissingCloze if options.allow_missing_cloze => Ok(()),
        NoteFieldsState::MissingCloze => {
            bail!("missing cloze deletion (pass --allow-missing-cloze to confirm)")
        }
        NoteFieldsState::FieldNotCloze => bail!("cloze deletion in a non-cloze field"),
        NoteFieldsState::NotetypeNotCloze => bail!("cloze deletion in a non-cloze notetype"),
    }
}

/// A missing deck may be created by `cards sync --create-deck`, but a
/// filtered deck is never a valid destination for new cards.
pub(crate) fn normal_deck_id(col: &mut Collection, name: &str) -> Result<Option<DeckId>> {
    let Some(id) = col.get_deck_id(name)? else {
        return Ok(None);
    };
    let deck = col
        .get_deck(id)?
        .context("deck disappeared during lookup")?;
    if matches!(deck.kind, DeckKind::Filtered(_)) {
        bail!("cannot add cards to filtered deck `{name}`");
    }
    Ok(Some(id))
}

/// The notes `note` duplicates, if any: same notetype, same first field
/// once HTML is stripped. That's rslib's `note_fields_check`, which Anki's
/// Add dialog and editor use for their duplicate warning; the notes named are
/// what its "Show Duplicates" finds.
pub fn check_duplicate(col: &mut Collection, note: &Note) -> Result<Vec<i64>> {
    // MissingCloze masks Duplicate, so still run the duplicate search when
    // the user confirms a cloze-free note.
    // https://github.com/ankitects/anki/blob/90581f54fce86ecf869154df404fcfe4fda46e4c/rslib/src/notes/mod.rs#L606-L626
    if !matches!(
        col.note_fields_check(note)?,
        NoteFieldsState::Duplicate | NoteFieldsState::MissingCloze
    ) {
        return Ok(Vec::new());
    }
    let search = SearchNode::Duplicates {
        notetype_id: note.notetype_id,
        text: note.fields()[0].clone(),
    };
    let mut existing: Vec<i64> = col
        .search_notes_unordered(search)?
        .into_iter()
        .filter(|&nid| nid != note.id)
        .map(|nid| nid.0)
        .collect();
    existing.sort();
    Ok(existing)
}

/// Name the notes a note duplicates, for a warning or an error.
pub fn describe_duplicates(note_ids: &[i64]) -> String {
    let ids: Vec<String> = note_ids.iter().map(ToString::to_string).collect();
    let noun = if ids.len() == 1 { "note" } else { "notes" };
    format!(
        "duplicate of {noun} {} (same notetype and first field)",
        ids.join(", ")
    )
}

/// Keep the ids available so a preview can identify duplicates within the file.
#[derive(Debug)]
pub(crate) struct RefusedDuplicates(pub Vec<i64>);

impl std::fmt::Display for RefusedDuplicates {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&describe_duplicates(&self.0))
    }
}

impl std::error::Error for RefusedDuplicates {}

/// A note `add` added.
#[derive(Debug)]
pub struct AddedNote {
    pub note_id: i64,
    pub card_count: usize,
    /// The notes it duplicates (see `check_duplicate`).
    pub duplicate_of: Vec<i64>,
}

/// Create a new note of `notetype_name` in `deck_name`, generating its
/// cards. `fields` must name every field of the notetype, in the notetype's
/// own order.
pub fn add(
    col: &mut Collection,
    notetype_name: &str,
    deck_name: &str,
    fields: &[(String, String)],
    tags: &[String],
    options: AddOptions,
) -> Result<AddedNote> {
    let notetype = col
        .get_notetype_by_name(notetype_name)?
        .with_context(|| format!("no such notetype: {notetype_name}"))?;
    let deck_id = normal_deck_id(col, deck_name)?
        .with_context(|| format!("no such deck: {deck_name} (see `decks list`)"))?;

    let mut note = Note::new(&notetype);
    set_fields(&mut note, &notetype, fields)?;
    note.tags = tags.to_vec();

    validate_new_note(col, &note, options)?;
    add_prepared(col, note, deck_id, options)
}

pub(crate) fn add_prepared(
    col: &mut Collection,
    mut note: Note,
    deck_id: DeckId,
    options: AddOptions,
) -> Result<AddedNote> {
    let duplicate_of = check_duplicate(col, &note)?;
    if options.refuse_duplicates && !duplicate_of.is_empty() {
        bail!(RefusedDuplicates(duplicate_of));
    }
    let card_count = col.add_note(&mut note, deck_id)?.output;
    Ok(AddedNote {
        note_id: note.id.0,
        card_count,
        duplicate_of,
    })
}

/// The plain-text format used to dump a note's fields to a file and read
/// them back: a `# notetype:`/`# tags:` header for context, then one
/// `## FieldName` section per field holding that field's raw (HTML)
/// content. Kept close to Markdown so it's comfortable to open in a text
/// editor or browser-based HTML preview.
fn render_note_file(note: &Note, notetype: &Notetype) -> String {
    let mut out = String::new();
    writeln!(out, "# notetype: {}", notetype.name).unwrap();
    writeln!(out, "# tags: {}", note.tags.join(" ")).unwrap();
    out.push('\n');
    for (field, value) in notetype.fields.iter().zip(note.fields()) {
        writeln!(out, "## {}", field.name).unwrap();
        out.push_str(&escape_field(value));
        // A fixed two-newline boundary (not "however many the value
        // already ends with"), so parsing can strip exactly that much back
        // off and recover the value's own trailing newlines untouched.
        out.push('\n');
        out.push('\n');
    }
    out
}

/// The line that separates notes in a multi-note `--input` file (see
/// `parse_note_files_for_add`). Chosen to not collide with the existing
/// `# notetype:`/`## FieldName` header syntax.
const NOTE_DELIMITER: &str = "---";

fn needs_escape(line: &str) -> bool {
    line.starts_with('\\') || line.starts_with("## ") || line == NOTE_DELIMITER
}

/// Escape a line that would otherwise be misread as a `## FieldName`
/// section boundary, a note delimiter, or as an escaped line, when the
/// field's raw content contains it verbatim.
pub(crate) fn escape_field(value: &str) -> String {
    value
        .split('\n')
        .map(|line| {
            if needs_escape(line) {
                format!("\\{line}")
            } else {
                line.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Undo `escape_field`, one already-split line at a time (parsing already
/// works line by line).
pub(crate) fn unescape_field_line(line: &str) -> &str {
    // A hand-written line may start with literal MathJax, e.g. \(x\).
    line.strip_prefix('\\')
        .filter(|rest| needs_escape(rest))
        .unwrap_or(line)
}

#[derive(Default, Debug, PartialEq, Eq)]
pub(crate) struct ParsedNoteFile {
    pub(crate) notetype: Option<String>,
    pub(crate) deck: Option<String>,
    pub(crate) note_id: Option<i64>,
    pub(crate) tags: Option<Vec<String>>,
    pub(crate) fields: Vec<(String, String)>,
}

pub(crate) fn parse_note_file(text: &str) -> Result<ParsedNoteFile> {
    let mut parsed = ParsedNoteFile::default();
    let (preamble, sections) = split_sections(text.lines());

    for line in preamble {
        if let Some(rest) = line.strip_prefix("# notetype:") {
            parsed.notetype = Some(rest.trim().to_string());
        } else if let Some(rest) = line.strip_prefix("# deck:") {
            parsed.deck = Some(rest.trim().to_string());
        } else if let Some(rest) = line.strip_prefix("# nid:") {
            if parsed.note_id.is_some() {
                bail!("multiple `# nid:` headers in one note");
            }
            let rest = rest.trim();
            parsed.note_id = Some(
                rest.parse()
                    .with_context(|| format!("`# nid:` is not a note id: {rest}"))?,
            );
        } else if let Some(rest) = line.strip_prefix("# tags:") {
            // rslib's tags::is_tag_separator uses spaces and ideographic
            // spaces. Other Unicode whitespace can be part of a stored tag.
            // Keep accepting tabs as separators in hand-written files.
            parsed.tags = Some(
                rest.split([' ', '\u{3000}', '\t'])
                    .filter(|tag| !tag.is_empty())
                    .map(str::to_string)
                    .collect(),
            );
        }
    }

    parsed.fields = sections
        .into_iter()
        .map(|(name, content)| (name.trim().to_string(), trim_field(content)))
        .collect();
    if parsed.fields.is_empty() {
        bail!("no `## FieldName` sections found");
    }

    Ok(parsed)
}

/// Split a file into its preamble (the lines before the first `## `
/// heading) and its sections, each a heading (after `## `) and its
/// unescaped content with every line's newline kept, for `trim_field`.
pub(crate) fn split_sections<'a>(
    lines: impl Iterator<Item = &'a str>,
) -> (Vec<&'a str>, Vec<(&'a str, String)>) {
    let mut lines = lines.peekable();
    let is_heading = |line: &&str| line.starts_with("## ");
    let preamble = std::iter::from_fn(|| lines.next_if(|l| !is_heading(l))).collect();
    let mut sections = vec![];
    while let Some(heading) = lines.next().and_then(|l| l.strip_prefix("## ")) {
        let mut content = String::new();
        while let Some(line) = lines.next_if(|l| !is_heading(l)) {
            content.push_str(unescape_field_line(line));
            content.push('\n');
        }
        sections.push((heading, content));
    }
    (preamble, sections)
}

/// Strip exactly the two-newline boundary `render_note_file` always adds
/// after a field's value, leaving any trailing newlines that were actually
/// part of the value untouched. A hand-edited file that omits the trailing
/// blank line (e.g. no blank line before EOF) just has fewer than two to
/// strip, which is fine.
pub(crate) fn trim_field(mut content: String) -> String {
    for _ in 0..2 {
        if content.ends_with('\n') {
            content.pop();
        } else {
            break;
        }
    }
    content
}

fn apply_note_file(note: &mut Note, notetype: &Notetype, parsed: &ParsedNoteFile) -> Result<()> {
    if let Some(expected) = &parsed.notetype
        && expected != &notetype.name
    {
        bail!(
            "file is for notetype `{expected}`, but this note uses `{}`",
            notetype.name
        );
    }

    set_fields(note, notetype, &parsed.fields)?;

    if let Some(tags) = &parsed.tags {
        note.tags = tags.clone();
    }

    Ok(())
}

/// Set every field of `note` from `fields`, which must name exactly the
/// notetype's own fields, in the notetype's own order: field content is
/// free-form HTML, so matching by position rather than reordering by name
/// avoids guessing at intent when a name is misspelled.
pub(crate) fn set_fields(
    note: &mut Note,
    notetype: &Notetype,
    fields: &[(String, String)],
) -> Result<()> {
    let expected: Vec<&str> = notetype.fields.iter().map(|f| f.name.as_str()).collect();
    let given: Vec<&str> = fields.iter().map(|(name, _)| name.as_str()).collect();
    if given != expected {
        bail!(
            "fields {given:?} don't match notetype `{}` fields {expected:?}",
            notetype.name
        );
    }

    for (idx, (_, value)) in fields.iter().enumerate() {
        note.set_field(idx, value.clone())?;
    }

    Ok(())
}

/// Split a `--input` file into one chunk per note, on a line that's
/// exactly `NOTE_DELIMITER` *and* immediately preceded by a blank line (or
/// is the first line of the file) — the same position every `## ` section
/// header occupies, per `render_note_file`'s fixed two-newline field
/// boundary. `escape_field` unconditionally escapes a field body line
/// that's exactly `---` (regardless of what surrounds it), so a file dumped
/// after this delimiter existed is never ambiguous. But a file dumped
/// *before* it existed could contain a legitimate, unescaped `---` line as
/// part of a field's own content; requiring the blank line keeps such a
/// line, so long as it isn't already isolated as its own paragraph, from
/// being misread as a note boundary instead of being preserved as content.
/// A file with no recognized delimiter line at all is just one chunk (the
/// whole file), so single-note files parse exactly as before.
fn split_note_blocks(text: &str) -> Vec<&str> {
    note_block_spans(text)
        .into_iter()
        .map(|span| &text[span])
        .collect()
}

/// The byte ranges of `split_note_blocks`'s blocks within `text`, excluding
/// the delimiter lines themselves. Kept as ranges into the original text
/// (rather than re-joined lines) so `cards sync` can write note ids back
/// into the file at a block's exact position, leaving every other byte
/// untouched.
pub(crate) fn note_block_spans(text: &str) -> Vec<std::ops::Range<usize>> {
    let mut spans = Vec::new();
    let mut block_start = 0;
    let mut offset = 0;
    let mut previous_blank = true;
    for raw_line in text.split_inclusive('\n') {
        let line = raw_line
            .strip_suffix("\r\n")
            .or_else(|| raw_line.strip_suffix('\n'))
            .unwrap_or(raw_line);
        if line == NOTE_DELIMITER && previous_blank {
            spans.push(block_start..offset);
            block_start = offset + raw_line.len();
        }
        previous_blank = line.trim().is_empty();
        offset += raw_line.len();
    }
    spans.push(block_start..text.len());
    spans
}

/// Parse one or more notes for `cards add --input`. Don't silently succeed
/// on an empty or whitespace-only file.
pub fn parse_note_files_for_add(text: &str) -> Result<Vec<ParsedNoteFile>> {
    let notes = split_note_blocks(text)
        .into_iter()
        .filter(|block| !block.trim().is_empty())
        .map(parse_note_file)
        .collect::<Result<Vec<_>>>()?;
    if notes.is_empty() {
        bail!("no `## FieldName` sections found");
    }
    Ok(notes)
}

/// The outcome of adding one note from a `cards add --input` batch.
#[derive(Debug)]
pub enum NoteOutcome {
    Added {
        note_id: i64,
        card_count: usize,
        duplicate_of: Vec<i64>,
    },
    Failed {
        error: String,
    },
}

/// Add every note in `parsed_notes` (as produced by
/// `parse_note_files_for_add`) to `deck_name`, all under `notetype_name`.
///
/// Check headers, fields and note contents before adding anything. Once
/// validation passes, report individual failures (e.g. refused duplicates)
/// without blocking the rest of the batch.
pub fn add_many(
    col: &mut Collection,
    notetype_name: &str,
    deck_name: &str,
    parsed_notes: &[ParsedNoteFile],
    options: AddOptions,
) -> Result<Vec<NoteOutcome>> {
    let notetype = col
        .get_notetype_by_name(notetype_name)?
        .with_context(|| format!("no such notetype: {notetype_name}"))?;
    let deck_id = normal_deck_id(col, deck_name)?
        .with_context(|| format!("no such deck: {deck_name} (see `decks list`)"))?;

    let mut prepared = Vec::with_capacity(parsed_notes.len());
    for (idx, parsed) in parsed_notes.iter().enumerate() {
        if let Some(file_notetype) = &parsed.notetype
            && file_notetype != notetype_name
        {
            bail!(
                "note {}: file is for notetype `{file_notetype}`, but --notetype was `{notetype_name}`",
                idx + 1
            );
        }
        let mut note = Note::new(&notetype);
        set_fields(&mut note, &notetype, &parsed.fields)
            .and_then(|()| validate_new_note(col, &note, options))
            .with_context(|| format!("note {}", idx + 1))?;
        note.tags = parsed.tags.clone().unwrap_or_default();
        prepared.push(note);
    }

    let mut outcomes = Vec::with_capacity(prepared.len());
    for note in prepared {
        match add_prepared(col, note, deck_id, options) {
            Ok(added) => outcomes.push(NoteOutcome::Added {
                note_id: added.note_id,
                card_count: added.card_count,
                duplicate_of: added.duplicate_of,
            }),
            Err(err) => outcomes.push(NoteOutcome::Failed {
                error: err.to_string(),
            }),
        }
    }
    Ok(outcomes)
}

/// What `delete` removed.
#[derive(Debug, PartialEq, Eq)]
pub struct Deletion {
    pub notes: usize,
    pub cards: usize,
}

/// The notes behind `cards`, each once, sorted by id.
pub(crate) fn note_ids(col: &Collection, cards: &[CardId]) -> Result<Vec<NoteId>> {
    let mut note_ids = Vec::new();
    for &cid in cards {
        let card = col
            .storage
            .get_card(cid)?
            .with_context(|| format!("no such card: {cid}"))?;
        note_ids.push(card.note_id());
    }
    note_ids.sort();
    note_ids.dedup();
    Ok(note_ids)
}

/// Delete the notes behind `cards`, with all of those notes' cards: a card
/// is generated from its note, so this is what Anki's browser does too
/// (`remove_notes` on the selected cards' notes).
pub fn delete(col: &mut Collection, cards: &[CardId]) -> Result<Deletion> {
    let note_ids = note_ids(col, cards)?;
    let cards = col.remove_notes(&note_ids)?.output;
    Ok(Deletion {
        notes: note_ids.len(),
        cards,
    })
}

/// The summary line printed after `delete`.
pub fn describe_deletion(deletion: &Deletion) -> String {
    format!(
        "deleted {} note(s) ({} card(s))",
        deletion.notes, deletion.cards
    )
}

/// Parse repeated `--field NAME=VALUE` arguments into ordered pairs.
pub fn parse_field_args(args: &[String]) -> Result<Vec<(String, String)>> {
    args.iter()
        .map(|arg| {
            let (name, value) = arg
                .split_once('=')
                .with_context(|| format!("expected NAME=VALUE, got `{arg}`"))?;
            Ok((name.to_string(), value.to_string()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use anki::collection::CollectionBuilder;

    use super::*;

    #[test]
    fn deleting_one_card_deletes_its_note_and_all_its_cards() {
        let mut col = CollectionBuilder::default().build().unwrap();
        col.get_or_create_normal_deck("Default").unwrap();
        let fields = |front: &str| {
            vec![
                ("Front".to_string(), front.to_string()),
                ("Back".to_string(), "back".to_string()),
            ]
        };
        add(
            &mut col,
            "Basic (and reversed card)",
            "Default",
            &fields("one"),
            &[],
            Default::default(),
        )
        .unwrap();
        add(
            &mut col,
            "Basic",
            "Default",
            &fields("two"),
            &[],
            Default::default(),
        )
        .unwrap();
        let reversed = col.search_cards("front:one", SortMode::NoOrder).unwrap();
        assert_eq!(reversed.len(), 2);

        // Both cards of the same note, to check it's only deleted once.
        let deletion = delete(&mut col, &reversed).unwrap();

        assert_eq!(deletion, Deletion { notes: 1, cards: 2 });
        assert_eq!(
            describe_deletion(&deletion),
            "deleted 1 note(s) (2 card(s))"
        );
        assert_eq!(col.search_cards("", SortMode::NoOrder).unwrap().len(), 1);
        assert_eq!(col.search_notes_unordered("").unwrap().len(), 1);
        assert!(delete(&mut col, &reversed).is_err());
    }

    fn basic_deck_and_notetype(col: &mut Collection) -> (String, String) {
        col.get_or_create_normal_deck("Default").unwrap();
        let notetype = col.get_notetype_by_name("Basic").unwrap().unwrap();
        ("Default".to_string(), notetype.name.clone())
    }

    #[test]
    fn round_trips_a_note_through_show_and_edit() {
        let mut col = CollectionBuilder::default().build().unwrap();
        let (deck, notetype) = basic_deck_and_notetype(&mut col);
        let fields = vec![
            ("Front".to_string(), "What is 2+2?".to_string()),
            ("Back".to_string(), "<b>4</b>".to_string()),
        ];
        let added = add(&mut col, &notetype, &deck, &fields, &[], Default::default()).unwrap();
        assert_eq!(added.card_count, 1);

        let card_id = col
            .search_cards("", SortMode::NoOrder)
            .unwrap()
            .into_iter()
            .next()
            .unwrap();
        let dumped = show(&mut col, card_id.0).unwrap();
        assert!(dumped.contains("# notetype: Basic"));
        assert!(dumped.contains("## Front\nWhat is 2+2?\n"));
        assert!(dumped.contains("## Back\n<b>4</b>\n"));

        let edited = dumped.replace("<b>4</b>", "four");
        edit(&mut col, card_id.0, &edited).unwrap();

        let redumped = show(&mut col, card_id.0).unwrap();
        assert!(redumped.contains("## Back\nfour\n"));
    }

    #[test]
    fn preserves_trailing_newlines_through_show_and_edit() {
        use anki::notes::NoteId;

        let mut col = CollectionBuilder::default().build().unwrap();
        let (deck, notetype) = basic_deck_and_notetype(&mut col);
        let fields = vec![
            ("Front".to_string(), "Q".to_string()),
            ("Back".to_string(), "line1\nline2\n".to_string()),
        ];
        let note_id = add(&mut col, &notetype, &deck, &fields, &[], Default::default())
            .unwrap()
            .note_id;

        let card_id = col
            .search_cards("", SortMode::NoOrder)
            .unwrap()
            .into_iter()
            .next()
            .unwrap();
        // Re-applying an unedited dump must be a no-op on the stored field.
        let dumped = show(&mut col, card_id.0).unwrap();
        edit(&mut col, card_id.0, &dumped).unwrap();

        let note = col.storage.get_note(NoteId(note_id)).unwrap().unwrap();
        assert_eq!(note.fields()[1], "line1\nline2\n");
    }

    #[test]
    fn hand_written_mathjax_keeps_its_leading_backslashes() {
        let text = r"## Front
\(x\)

## Back
\[
\frac{1}{2}
\]";
        let note = parse_note_file(text).unwrap();
        assert_eq!(note.fields, front_back(r"\(x\)", "\\[\n\\frac{1}{2}\n\\]"));
    }

    #[test]
    fn preserves_field_lines_that_look_like_section_headers() {
        use anki::notes::NoteId;

        let mut col = CollectionBuilder::default().build().unwrap();
        let (deck, notetype) = basic_deck_and_notetype(&mut col);
        let back = "before\n## Not a heading\n\\## Also not one\nafter";
        let fields = vec![
            ("Front".to_string(), "Q".to_string()),
            ("Back".to_string(), back.to_string()),
        ];
        let note_id = add(&mut col, &notetype, &deck, &fields, &[], Default::default())
            .unwrap()
            .note_id;

        let card_id = col
            .search_cards("", SortMode::NoOrder)
            .unwrap()
            .into_iter()
            .next()
            .unwrap();
        let dumped = show(&mut col, card_id.0).unwrap();
        edit(&mut col, card_id.0, &dumped).unwrap();

        let note = col.storage.get_note(NoteId(note_id)).unwrap().unwrap();
        assert_eq!(note.fields()[1], back);
    }

    #[test]
    fn rslib_normalizes_carriage_returns_out_of_fields() {
        // rslib's own field normalization (`notes::invalid_char_for_field`)
        // strips every ASCII control character except `\n`/`\t` on every
        // `add_note`/`update_note`, so a stored field can never contain a
        // `\r` regardless of what cards.rs's own parsing does with one.
        // Pinned here so nobody "fixes" the line-splitting in
        // `parse_note_file` to chase a CRLF that can't reach storage in the
        // first place.
        use anki::notes::NoteId;

        let mut col = CollectionBuilder::default().build().unwrap();
        let (deck, notetype) = basic_deck_and_notetype(&mut col);
        let fields = vec![
            ("Front".to_string(), "Q".to_string()),
            ("Back".to_string(), "line1\r\nline2".to_string()),
        ];
        let note_id = add(&mut col, &notetype, &deck, &fields, &[], Default::default())
            .unwrap()
            .note_id;

        let note = col.storage.get_note(NoteId(note_id)).unwrap().unwrap();
        assert_eq!(note.fields()[1], "line1\nline2");
    }

    #[test]
    fn sanitizes_tabs_in_card_list_columns() {
        let mut col = CollectionBuilder::default().build().unwrap();
        let fields = front_back("<b>a\tb</b>\nsecond line", "back");
        add(
            &mut col,
            "Basic",
            "Default",
            &fields,
            &[],
            Default::default(),
        )
        .unwrap();
        let cid = col.search_cards("", SortMode::NoOrder).unwrap()[0];
        let listing = list_cards(
            &mut col,
            "",
            &[Column::Id, Column::Deck, Column::Notetype, Column::Question],
            false,
        )
        .unwrap();
        assert_eq!(listing, format!("{cid}\tDefault\tBasic\ta b second line\n"));
        col.set_card_flag(&[cid], 3).unwrap();
        let columns = [Column::Nid, Column::Modified, Column::Queue, Column::Flag];
        let rows: Value =
            serde_json::from_str(&list_cards(&mut col, "", &columns, true).unwrap()).unwrap();
        let row = &rows[0];
        assert_eq!(
            row["nid"],
            col.storage.get_card(cid).unwrap().unwrap().note_id().0
        );
        assert_eq!(row["flag"], 3);
        assert_eq!(row["queue"], 0);
        assert!(row["modified"].as_i64().unwrap() > 0);
        assert_eq!(
            list_cards(&mut col, "nid:0", &columns, true).unwrap(),
            "[]\n"
        );
    }

    #[test]
    fn rejects_a_field_mismatch() {
        let mut col = CollectionBuilder::default().build().unwrap();
        let (deck, notetype) = basic_deck_and_notetype(&mut col);
        let fields = vec![("Front".to_string(), "only one field".to_string())];
        let err = add(&mut col, &notetype, &deck, &fields, &[], Default::default()).unwrap_err();
        assert!(err.to_string().contains("don't match notetype"));
    }

    #[test]
    fn rejects_multiple_note_ids_in_one_block() {
        let err = parse_note_file("# nid: 1\n# nid: 2\n## Front\nQ").unwrap_err();
        assert!(err.to_string().contains("# nid:"));
    }

    #[test]
    fn parses_multiple_notes_separated_by_delimiter() {
        let text = "## Front\nhola\n\n## Back\nhello\n\n---\n## Front\nadios\n\n## Back\nbye\n";
        let parsed = parse_note_files_for_add(text).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(
            parsed[0].fields,
            vec![
                ("Front".to_string(), "hola".to_string()),
                ("Back".to_string(), "hello".to_string()),
            ]
        );
        assert_eq!(
            parsed[1].fields,
            vec![
                ("Front".to_string(), "adios".to_string()),
                ("Back".to_string(), "bye".to_string()),
            ]
        );
    }

    #[test]
    fn single_note_file_without_delimiter_still_parses_as_one_note() {
        let text = "# notetype: Basic\n\n## Front\nhola\n\n## Back\nhello\n";
        let parsed = parse_note_files_for_add(text).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].notetype.as_deref(), Some("Basic"));
    }

    #[test]
    fn rejects_an_empty_input_file() {
        let err = parse_note_files_for_add("").unwrap_err();
        assert!(err.to_string().contains("no `## FieldName` sections found"));

        let err = parse_note_files_for_add("   \n\n  \n").unwrap_err();
        assert!(err.to_string().contains("no `## FieldName` sections found"));
    }

    #[test]
    fn a_delimiter_line_not_preceded_by_a_blank_line_is_kept_as_field_content() {
        // Simulates a file dumped by a `cards show` from before this
        // delimiter existed, where a field's own `---` line was never
        // escaped: since it isn't isolated on its own blank-preceded line,
        // it must be read back as ordinary content, not a note boundary.
        let text = "## Front\nQ\n\n## Back\nline1\n---\nline2\n";
        let parsed = parse_note_files_for_add(text).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].fields[1].1, "line1\n---\nline2");
    }

    #[test]
    fn field_value_containing_the_delimiter_round_trips() {
        let mut col = CollectionBuilder::default().build().unwrap();
        let (deck, notetype) = basic_deck_and_notetype(&mut col);
        let fields = vec![
            ("Front".to_string(), "Q".to_string()),
            ("Back".to_string(), "before\n---\nafter".to_string()),
        ];
        add(&mut col, &notetype, &deck, &fields, &[], Default::default()).unwrap();

        let card_id = col
            .search_cards("", SortMode::NoOrder)
            .unwrap()
            .into_iter()
            .next()
            .unwrap();
        let dumped = show(&mut col, card_id.0).unwrap();

        // A dumped field body line matching the note delimiter must have
        // been escaped, or a multi-note parse would misread it as a
        // boundary.
        let parsed = parse_note_files_for_add(&dumped).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].fields[1].1, "before\n---\nafter");
    }

    fn front_back(front: &str, back: &str) -> Vec<(String, String)> {
        vec![
            ("Front".to_string(), front.to_string()),
            ("Back".to_string(), back.to_string()),
        ]
    }

    #[test]
    fn rejects_empty_first_fields_and_misplaced_clozes_before_adding() {
        let mut col = CollectionBuilder::default().build().unwrap();
        let (deck, _) = basic_deck_and_notetype(&mut col);
        let misplaced = parse_note_file("## Text\nQ\n\n## Back Extra\n{{c1::a}}").unwrap();
        for (notetype, fields, reason) in [
            ("Basic", front_back("<br>", "A"), "empty"),
            ("Basic", front_back("Q", "{{c1::a}}"), "non-cloze notetype"),
            ("Cloze", misplaced.fields, "non-cloze field"),
        ] {
            let err = add(&mut col, notetype, &deck, &fields, &[], Default::default()).unwrap_err();
            assert!(err.to_string().contains(reason), "{err}");
        }
        assert!(col.search_notes_unordered("").unwrap().is_empty());
    }

    #[test]
    fn missing_cloze_fails_the_whole_batch() {
        let mut col = CollectionBuilder::default().build().unwrap();
        let (deck, _) = basic_deck_and_notetype(&mut col);
        let text =
            "## Text\n{{c1::a}}\n\n## Back Extra\n\n---\n## Text\nno deletion\n\n## Back Extra\n";
        let parsed = parse_note_files_for_add(text).unwrap();
        let err = add_many(&mut col, "Cloze", &deck, &parsed, Default::default()).unwrap_err();
        assert!(format!("{err:#}").contains("note 2: missing cloze"));
        assert!(col.search_notes_unordered("").unwrap().is_empty());
    }

    #[test]
    fn confirming_missing_cloze_keeps_duplicate_and_field_checks() {
        let mut col = CollectionBuilder::default().build().unwrap();
        let options = AddOptions {
            allow_missing_cloze: true,
            refuse_duplicates: true,
        };
        let text = "## Text\nno deletion\n\n## Back Extra\n";
        let parsed = parse_note_files_for_add(&format!("{text}\n---\n{text}")).unwrap();
        let outcomes = add_many(&mut col, "Cloze", "Default", &parsed, options).unwrap();
        assert!(matches!(outcomes[0], NoteOutcome::Added { .. }));
        assert!(
            matches!(&outcomes[1], NoteOutcome::Failed { error } if error.contains("duplicate of note"))
        );
        let misplaced = parse_note_file("## Text\nQ\n\n## Back Extra\n{{c1::a}}").unwrap();
        let err = add(
            &mut col,
            "Cloze",
            "Default",
            &misplaced.fields,
            &[],
            options,
        )
        .unwrap_err();
        assert!(err.to_string().contains("non-cloze field"));
        assert_eq!(col.search_notes_unordered("").unwrap().len(), 1);
    }

    #[test]
    fn filtered_decks_are_not_add_destinations() {
        use anki::decks::Deck;
        use anki::decks::NativeDeckName;

        let mut col = CollectionBuilder::default().build().unwrap();
        let mut deck = Deck::new_filtered();
        deck.name = NativeDeckName::from_human_name("Study");
        col.add_deck(&mut deck).unwrap();
        let note = parse_note_file("## Front\nQ\n\n## Back\nA").unwrap();
        let err = add(
            &mut col,
            "Basic",
            "Study",
            &note.fields,
            &[],
            Default::default(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("filtered deck"));
        let err = add_many(&mut col, "Basic", "Study", &[note], Default::default()).unwrap_err();
        assert!(err.to_string().contains("filtered deck"));
        assert!(col.search_notes_unordered("").unwrap().is_empty());
    }

    #[test]
    fn flags_a_note_whose_first_field_duplicates_one_of_the_same_notetype() {
        let mut col = CollectionBuilder::default().build().unwrap();
        let (deck, notetype) = basic_deck_and_notetype(&mut col);
        let add_front = |col: &mut Collection, notetype: &str, front: &str, policy| {
            add(
                col,
                notetype,
                &deck,
                &front_back(front, "back"),
                &[],
                policy,
            )
        };
        let first = add_front(&mut col, &notetype, "<b>hola</b>", Default::default())
            .unwrap()
            .note_id;

        // Markup is ignored, as Anki's Add dialog ignores it, and a
        // duplicate is still added unless refused.
        let second = add_front(&mut col, &notetype, "hola", Default::default()).unwrap();
        assert_eq!(second.duplicate_of, vec![first]);

        // Another notetype's notes aren't duplicates.
        let reversed = add_front(
            &mut col,
            "Basic (and reversed card)",
            "hola",
            Default::default(),
        )
        .unwrap();
        assert!(reversed.duplicate_of.is_empty());

        let err = add_front(
            &mut col,
            &notetype,
            "hola",
            AddOptions {
                refuse_duplicates: true,
                ..Default::default()
            },
        )
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            format!(
                "duplicate of notes {first}, {} (same notetype and first field)",
                second.note_id
            )
        );
        assert_eq!(col.search_notes_unordered("").unwrap().len(), 3);
    }

    #[test]
    fn a_batch_flags_duplicates_of_notes_earlier_in_the_batch() {
        let text = "## Front\nhola\n\n## Back\nhello\n\n---\n## Front\nhola\n\n## Back\nhi\n\n---\n## Front\nadios\n\n## Back\nbye\n";
        let parsed = parse_note_files_for_add(text).unwrap();

        let mut col = CollectionBuilder::default().build().unwrap();
        let (deck, notetype) = basic_deck_and_notetype(&mut col);
        let outcomes = add_many(&mut col, &notetype, &deck, &parsed, Default::default()).unwrap();
        let NoteOutcome::Added { note_id: first, .. } = outcomes[0] else {
            panic!("{outcomes:?}");
        };
        assert!(
            matches!(&outcomes[1], NoteOutcome::Added { duplicate_of, .. } if *duplicate_of == [first])
        );
        assert!(
            matches!(&outcomes[2], NoteOutcome::Added { duplicate_of, .. } if duplicate_of.is_empty())
        );

        // Refused, the duplicate fails and the rest of the batch is added.
        let mut col = CollectionBuilder::default().build().unwrap();
        let (deck, notetype) = basic_deck_and_notetype(&mut col);
        let outcomes = add_many(
            &mut col,
            &notetype,
            &deck,
            &parsed,
            AddOptions {
                refuse_duplicates: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            matches!(&outcomes[1], NoteOutcome::Failed { error } if error.starts_with("duplicate of note "))
        );
        assert!(matches!(outcomes[2], NoteOutcome::Added { .. }));
        assert_eq!(col.search_notes_unordered("").unwrap().len(), 2);
    }

    #[test]
    fn editing_a_note_into_a_duplicate_flags_it_but_saves_the_edit() {
        let mut col = CollectionBuilder::default().build().unwrap();
        let (deck, notetype) = basic_deck_and_notetype(&mut col);
        let add_front = |col: &mut Collection, front: &str| {
            add(
                col,
                &notetype,
                &deck,
                &front_back(front, "back"),
                &[],
                Default::default(),
            )
            .unwrap()
            .note_id
        };
        let hola = add_front(&mut col, "hola");
        let adios = add_front(&mut col, "adios");
        let card = col
            .search_cards(format!("nid:{adios}").as_str(), SortMode::NoOrder)
            .unwrap()[0];

        let unchanged = show(&mut col, card.0).unwrap();
        assert!(edit(&mut col, card.0, &unchanged).unwrap().is_empty());

        let duplicate = unchanged.replace("adios", "hola");
        assert_eq!(edit(&mut col, card.0, &duplicate).unwrap(), vec![hola]);
        assert_eq!(col.search_notes_unordered("front:hola").unwrap().len(), 2);
    }

    #[test]
    fn batch_with_one_invalid_notetype_header_fails_without_adding_any() {
        let mut col = CollectionBuilder::default().build().unwrap();
        let (deck, notetype) = basic_deck_and_notetype(&mut col);

        let text = "## Front\nhola\n\n## Back\nhello\n\n---\n# notetype: NoSuchNotetype\n\n## Front\nadios\n\n## Back\nbye\n";
        let parsed = parse_note_files_for_add(text).unwrap();
        let err = add_many(&mut col, &notetype, &deck, &parsed, Default::default()).unwrap_err();
        assert!(err.to_string().contains("note 2"));

        let remaining = col.search_cards("", SortMode::NoOrder).unwrap();
        assert!(remaining.is_empty());
    }

    #[test]
    fn adds_a_batch_of_notes_and_reports_each_ones_id() {
        let mut col = CollectionBuilder::default().build().unwrap();
        let (deck, notetype) = basic_deck_and_notetype(&mut col);

        let text = "## Front\nhola\n\n## Back\nhello\n\n---\n## Front\nadios\n\n## Back\nbye\n";
        let parsed = parse_note_files_for_add(text).unwrap();
        let outcomes = add_many(&mut col, &notetype, &deck, &parsed, Default::default()).unwrap();

        assert_eq!(outcomes.len(), 2);
        for outcome in &outcomes {
            assert!(matches!(outcome, NoteOutcome::Added { card_count: 1, .. }));
        }

        let remaining = col.search_cards("", SortMode::NoOrder).unwrap();
        assert_eq!(remaining.len(), 2);
    }

    #[test]
    fn parses_tags_and_fields() {
        let text = "# notetype: Basic\n# tags: verb spanish\n\n## Front\nhola\n\n## Back\nhello\n";
        let parsed = parse_note_file(text).unwrap();
        assert_eq!(parsed.notetype.as_deref(), Some("Basic"));
        assert_eq!(
            parsed.tags,
            Some(vec!["verb".to_string(), "spanish".to_string()])
        );
        assert_eq!(
            parsed.fields,
            vec![
                ("Front".to_string(), "hola".to_string()),
                ("Back".to_string(), "hello".to_string()),
            ]
        );
    }
}
