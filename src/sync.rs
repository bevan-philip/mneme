use std::collections::BTreeSet;
use std::collections::HashMap;
use std::sync::Arc;

use anki::collection::Collection;
use anki::config::BoolKey;
use anki::decks::DeckId;
use anki::notes::Note;
use anki::notes::NoteId;
use anki::notetype::Notetype;
use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use unicode_normalization::UnicodeNormalization;

use crate::cards::AddOptions;
use crate::cards::add_prepared;
use crate::cards::check_duplicate;
use crate::cards::normal_deck_id;
use crate::cards::note_block_spans;
use crate::cards::parse_note_file;
use crate::cards::set_fields;
use crate::cards::validate_new_note;

/// One note of a `cards sync` file, with its headers resolved: a block's own
/// `# notetype:`/`# deck:`/`# tags:` win, and anything it omits is inherited
/// from the first block, so the top of the file reads as the file's header.
/// `# nid:` is never inherited — it identifies one note.
#[derive(Debug, PartialEq, Eq)]
pub struct SyncNote {
    /// Index of this note's block in `note_block_spans`, for id write-back.
    pub block: usize,
    pub line: usize,
    inherited_from: Option<usize>,
    pub note_id: Option<i64>,
    pub notetype: String,
    /// None leaves an existing note's cards in their current decks.
    pub deck: Option<String>,
    pub tags: Option<Vec<String>>,
    pub fields: Vec<(String, String)>,
}

/// Parse a `cards sync` file into notes with resolved headers. Pure.
pub fn parse_sync_file(text: &str) -> Result<Vec<SyncNote>> {
    parse_blocks(text, true)
}

/// Preview also accepts the deckless output of cards show.
pub(crate) fn parse_blocks(text: &str, require_deck: bool) -> Result<Vec<SyncNote>> {
    let mut notes: Vec<SyncNote> = Vec::new();
    let mut errors = Vec::new();
    let mut line = 1;
    let mut n = 0;
    let mut first_valid = false;
    for (block, span) in note_block_spans(text).into_iter().enumerate() {
        let chunk = &text[span];
        let start = line;
        line += chunk.lines().count() + 1;
        if chunk.trim().is_empty() {
            continue;
        }
        n += 1;
        let start = start + chunk.lines().take_while(|l| l.trim().is_empty()).count();
        // Never inherit a later block's headers if the first one is invalid.
        let first = notes.first().filter(|_| first_valid);
        let result = (|| -> Result<SyncNote> {
            let parsed = parse_note_file(chunk)?;
            let inherited_from = if parsed.notetype.is_none() {
                first.map(|f| f.line)
            } else {
                None
            };
            let notetype = parsed
                .notetype
                .or_else(|| first.map(|f| f.notetype.clone()))
                .context("no `# notetype:` header")?;
            let deck = parsed.deck.or_else(|| first.and_then(|f| f.deck.clone()));
            if require_deck && parsed.note_id.is_none() && deck.is_none() {
                bail!("no `# deck:` header for new note");
            }
            Ok(SyncNote {
                block,
                line: start,
                inherited_from,
                note_id: parsed.note_id,
                notetype,
                deck,
                tags: parsed.tags.or_else(|| first.and_then(|f| f.tags.clone())),
                fields: parsed.fields,
            })
        })();
        if n == 1 {
            first_valid = result.is_ok();
        }
        match result {
            Ok(note) => notes.push(note),
            Err(err) => errors.push(format!("line {start}, note {n}: {err:#}")),
        }
    }
    if !errors.is_empty() {
        bail!("{}", errors.join("\n"));
    }
    if notes.is_empty() {
        bail!("no `## FieldName` sections found");
    }
    Ok(notes)
}

impl SyncNote {
    pub(crate) fn apply_fields(&self, note: &mut Note, nt: &Notetype) -> Result<()> {
        if let Err(err) = set_fields(note, nt, &self.fields) {
            if let Some(line) = self.inherited_from {
                bail!(
                    "{err:#}. Inherited `# notetype: {}` from the first note (line {line}). To override it, add a `# notetype:` header to this block",
                    self.notetype
                );
            }
            return Err(err);
        }
        Ok(())
    }
}

/// The outcome of syncing one note.
#[derive(Debug)]
pub enum SyncOutcome {
    Added {
        note_id: i64,
        card_count: usize,
        duplicate_of: Vec<i64>,
    },
    Updated {
        note_id: i64,
        duplicate_of: Vec<i64>,
    },
    Unchanged {
        note_id: i64,
    },
    Failed {
        error: anyhow::Error,
    },
}

/// A note that passed validation, ready to write.
enum Prepared<'a> {
    New {
        note: Note,
        deck: &'a str,
    },
    Existing {
        note: Note,
        changed: bool,
        deck: Option<&'a str>,
    },
}

/// Add or update every note in `notes`. Notes with a `# nid:` update that
/// note (fields, tags, and optionally its cards' deck); notes without one
/// are added. Notes deleted from the file are left alone in Anki.
///
/// Everything is validated before anything is written — notetypes exist,
/// fields match, every nid exists and belongs to its notetype, every deck
/// exists (unless `create_decks`) — so a typo fails the whole file, the same
/// guarantee `cards add --input` gives. Past that, each note is written and
/// reported independently. A note that duplicates another (see
/// `check_duplicate`) is reported with it, and under `--refuse-duplicates` a
/// new one fails instead; an edited one is only ever warned about, as in
/// Anki's editor.
pub fn sync(
    col: &mut Collection,
    notes: &[SyncNote],
    create_decks: bool,
    options: AddOptions,
) -> Result<Vec<SyncOutcome>> {
    let mut notetypes: HashMap<&str, Arc<Notetype>> = HashMap::new();
    let mut deck_ids = HashMap::new();
    let mut missing_decks = BTreeSet::new();
    let mut seen_ids = HashMap::new();
    let normalize = col.get_config_bool(BoolKey::NormalizeNoteText);
    let mut prepared = Vec::with_capacity(notes.len());

    let mut errors = Vec::new();
    for (idx, sync_note) in notes.iter().enumerate() {
        let n = idx + 1;
        let result = (|| -> Result<Prepared<'_>> {
            let notetype = match notetypes.get(sync_note.notetype.as_str()) {
                Some(nt) => nt.clone(),
                None => {
                    let nt = col
                        .get_notetype_by_name(&sync_note.notetype)?
                        .with_context(|| {
                            format!(
                                "no such notetype: {} (see `notetypes list`)",
                                sync_note.notetype
                            )
                        })?;
                    notetypes.insert(&sync_note.notetype, nt.clone());
                    nt
                }
            };

            let deck = sync_note.deck.as_deref();
            if let Some(deck) = deck
                && !deck_ids.contains_key(deck)
                && !missing_decks.contains(deck)
            {
                if let Some(id) = normal_deck_id(col, deck)? {
                    deck_ids.insert(deck, id);
                } else if create_decks {
                    // rslib can't create children under a filtered deck either.
                    let mut path = deck;
                    while let Some((parent, _)) = path.rsplit_once("::") {
                        if normal_deck_id(col, parent)?.is_some() {
                            break;
                        }
                        path = parent;
                    }
                    missing_decks.insert(deck);
                } else {
                    bail!("no such deck: {deck} (pass --create-deck to create it)");
                }
            }

            match sync_note.note_id {
                Some(id) => {
                    if let Some(first) = seen_ids.insert(id, n) {
                        bail!("notes {first} and {n} both specify # nid: {id}");
                    }
                    let original = col
                        .storage
                        .get_note(NoteId(id))?
                        .with_context(|| format!("no such note: {id}"))?;
                    if original.notetype_id != notetype.id {
                        bail!(
                            "note {id} is not a `{}` note (use `cards change-notetype` to move it to another notetype)",
                            notetype.name
                        );
                    }
                    let mut note = original.clone();
                    sync_note.apply_fields(&mut note, &notetype)?;
                    note.tags = sync_note.tags.clone().unwrap_or_default();
                    // rslib stores NFC when enabled; don't mark an unchanged file as
                    // edited on every sync just because its accents are decomposed.
                    let fields_changed = note
                        .fields()
                        .iter()
                        .zip(original.fields())
                        .any(|(a, b)| a != b && !(normalize && a.nfc().eq(b.chars())));
                    let changed = fields_changed || !same_tags(&note.tags, &original.tags);
                    Ok(Prepared::Existing {
                        note,
                        changed,
                        deck,
                    })
                }
                None => {
                    let deck = deck.context("no `# deck:` header for new note")?;
                    let mut note = Note::new(&notetype);
                    sync_note.apply_fields(&mut note, &notetype)?;
                    note.tags = sync_note.tags.clone().unwrap_or_default();
                    validate_new_note(col, &note, options)?;
                    Ok(Prepared::New { note, deck })
                }
            }
        })();
        match result {
            Ok(item) => prepared.push(item),
            Err(err) => errors.push(format!("line {}, note {n}: {err:#}", sync_note.line)),
        }
    }
    if !errors.is_empty() {
        bail!("{}", errors.join("\n"));
    }

    for deck in missing_decks {
        deck_ids.insert(deck, col.get_or_create_normal_deck(deck)?.id);
    }

    let mut outcomes = Vec::with_capacity(prepared.len());
    for item in prepared {
        let outcome = match item {
            Prepared::New { note, deck } => {
                add_prepared(col, note, deck_ids[deck], options).map(|added| SyncOutcome::Added {
                    note_id: added.note_id,
                    card_count: added.card_count,
                    duplicate_of: added.duplicate_of,
                })
            }
            Prepared::Existing {
                mut note,
                changed,
                deck,
            } => (|| -> Result<SyncOutcome> {
                let duplicate_of = if changed {
                    let duplicates = check_duplicate(col, &note)?;
                    col.update_note(&mut note)?;
                    duplicates
                } else {
                    Vec::new()
                };
                let deck_id = deck.map(|name| deck_ids[name]);
                let moved = move_cards(col, note.id, deck_id).with_context(|| {
                    if changed {
                        format!("updated note {}, but failed to move its cards", note.id)
                    } else {
                        format!("failed to move cards of note {}", note.id)
                    }
                })?;
                Ok(if changed || moved {
                    SyncOutcome::Updated {
                        note_id: note.id.0,
                        duplicate_of,
                    }
                } else {
                    SyncOutcome::Unchanged { note_id: note.id.0 }
                })
            })(),
        };
        outcomes.push(outcome.unwrap_or_else(|error| SyncOutcome::Failed { error }));
    }
    Ok(outcomes)
}

/// Whether two tag lists are the same set as Anki sees it: rslib stores
/// tags sorted and matches them case-insensitively, so a file listing
/// `b a` must count as unchanged against a stored `a b`.
fn same_tags(a: &[String], b: &[String]) -> bool {
    let normalize = |tags: &[String]| {
        let mut tags: Vec<String> = tags
            .iter()
            .map(|t| t.nfc().collect::<String>().to_lowercase())
            .collect();
        tags.sort_unstable();
        tags.dedup();
        tags
    };
    normalize(a) == normalize(b)
}

/// Move cards only when a deck was specified or inherited. Returns
/// whether anything moved.
fn move_cards(col: &mut Collection, note_id: NoteId, deck_id: Option<DeckId>) -> Result<bool> {
    let Some(deck_id) = deck_id else {
        return Ok(false);
    };
    let to_move: Vec<_> = col
        .storage
        .all_cards_of_note(note_id)?
        .into_iter()
        .filter(|card| card.deck_id() != deck_id)
        .map(|card| card.id())
        .collect();
    if to_move.is_empty() {
        return Ok(false);
    }
    col.set_deck(&to_move, deck_id)?;
    Ok(true)
}

/// Insert a `# nid: N` line at the start of each newly added note's block,
/// leaving every other byte of `text` untouched. Pure.
pub fn write_note_ids(text: &str, notes: &[SyncNote], outcomes: &[SyncOutcome]) -> String {
    let spans = note_block_spans(text);
    let newline = match text.split_once('\n') {
        Some((first, _)) if first.ends_with('\r') => "\r\n",
        _ => "\n",
    };
    let mut out = String::with_capacity(text.len() + notes.len() * 32);
    let mut copied = 0;
    // Parsing and sync both preserve file order, including failed outcomes.
    for (note, outcome) in notes.iter().zip(outcomes) {
        let SyncOutcome::Added { note_id, .. } = outcome else {
            continue;
        };
        let at = spans[note.block].start;
        out.push_str(&text[copied..at]);
        out.push_str(&format!("# nid: {note_id}{newline}"));
        copied = at;
    }
    out.push_str(&text[copied..]);
    out
}

#[cfg(test)]
mod tests {
    use anki::collection::CollectionBuilder;
    use anki::search::SortMode;

    use super::*;

    const TWO_NOTES: &str = "# notetype: Basic\n# deck: Spanish\n# tags: verb\n\n## Front\nhola\n\n## Back\nhello\n\n---\n## Front\nadios\n\n## Back\nbye\n";

    fn col_with_deck(name: &str) -> Collection {
        let mut col = CollectionBuilder::default().build().unwrap();
        col.get_or_create_normal_deck(name).unwrap();
        col
    }

    fn sync_text(col: &mut Collection, text: &str, create: bool) -> (Vec<SyncOutcome>, String) {
        let notes = parse_sync_file(text).unwrap();
        let outcomes = sync(col, &notes, create, Default::default()).unwrap();
        let written = write_note_ids(text, &notes, &outcomes);
        (outcomes, written)
    }

    #[test]
    fn later_blocks_inherit_the_first_blocks_headers() {
        let text = "# notetype: Basic\n# deck: A\n# tags: x y\n\n## Front\n1\n\n## Back\n1\n\n---\n# deck: B\n\n## Front\n2\n\n## Back\n2\n";
        let notes = parse_sync_file(text).unwrap();
        assert_eq!(notes[1].notetype, "Basic");
        assert_eq!(notes[1].deck.as_deref(), Some("B"));
        assert_eq!(notes[1].tags, Some(vec!["x".to_string(), "y".to_string()]));
        assert_eq!(notes[1].block, 1);
    }

    #[test]
    fn collects_field_and_note_errors_with_their_source_lines_before_creating_decks() {
        let mut col = CollectionBuilder::default().build().unwrap();
        let text = "# notetype: Basic\n# deck: New\n## Front\nQ\n\n## Back\nA\n\n---\n\n## Text\nbad\n\n---\n# nid: 12345\n## Front\nQ\n\n## Back\nB";
        let notes = parse_sync_file(&text.replace('\n', "\r\n")).unwrap();
        let err = sync(&mut col, &notes, true, Default::default())
            .unwrap_err()
            .to_string();
        assert!(err.contains("line 11, note 2: fields"), "{err}");
        assert!(err.contains("Inherited `# notetype: Basic` from the first note (line 1)"));
        assert!(err.contains("line 15, note 3: no such note: 12345"));
        assert!(col.get_deck_id("New").unwrap().is_none());
        assert!(col.search_notes_unordered("").unwrap().is_empty());
    }

    #[test]
    fn reports_each_malformed_block_without_inheriting_from_a_later_note() {
        let err=parse_sync_file("# nid: oops\n## Text\nA\n\n---\n# notetype: Basic\n# deck: Default\n## Front\nQ\n\n---\n## Front\nB").unwrap_err().to_string();
        assert!(err.contains("line 1, note 1"));
        assert!(err.contains("line 12, note 3: no `# notetype:` header"));
    }

    #[test]
    fn requires_a_notetype_and_deck() {
        let err = parse_sync_file("# notetype: Basic\n\n## Front\nq\n\n## Back\na\n").unwrap_err();
        assert!(err.to_string().contains("no `# deck:` header"));
    }

    #[test]
    fn export_round_trips_mixed_notes_once_each_and_preserves_split_decks() {
        let mut col = col_with_deck("Spanish");
        let text = "# notetype: Basic (and reversed card)\n# deck: Spanish\n# tags: verb\u{a0}phrase\n\n\
                    ## Front\nhablar\n\n## Back\n<b>to speak</b>\n\n\\---\n\\## heading\n\n\n\
                    ---\n# notetype: Basic\n# tags: \n\n## Front\nhola\n\n## Back\nhello\n\n";
        let (_, written) = sync_text(&mut col, text, false);
        let mut cards = col.search_cards("", SortMode::NoOrder).unwrap();
        let siblings = col.search_cards("front:hablar", SortMode::NoOrder).unwrap();
        assert_eq!(siblings.len(), 2);
        let other = col.get_or_create_normal_deck("Reverse").unwrap().id;
        col.set_deck(&siblings[1..], other).unwrap();

        cards.reverse();
        cards.push(siblings[0]);
        let exported = crate::cards::export(&mut col, &cards).unwrap();
        assert_eq!(exported, written.replace("# deck: Spanish\n", ""));
        let (outcomes, _) = sync_text(&mut col, &exported, false);
        assert!(matches!(
            outcomes.as_slice(),
            [SyncOutcome::Unchanged { .. }, SyncOutcome::Unchanged { .. }]
        ));

        let edited = crate::cards::export(&mut col, &siblings[..1])
            .unwrap()
            .replace("to speak", "to talk")
            .replace("# tags: verb\u{a0}phrase", "# tags: reviewed");
        let (outcomes, _) = sync_text(&mut col, &edited, false);
        assert!(matches!(outcomes.as_slice(), [SyncOutcome::Updated { .. }]));
        assert_eq!(
            col.search_cards("deck:Reverse", SortMode::NoOrder).unwrap(),
            siblings[1..]
        );
        assert_eq!(
            col.search_cards("tag:reviewed", SortMode::NoOrder)
                .unwrap()
                .len(),
            2
        );
        assert_eq!(crate::cards::export(&mut col, &siblings).unwrap(), edited);

        let with_new = format!("{exported}---\n## Front\nnew\n\n## Back\nx");
        let err = parse_sync_file(&with_new).unwrap_err();
        assert!(err.to_string().contains("note 3: no `# deck:` header"));
    }

    #[test]
    fn syncing_an_export_leaves_filtered_cards_in_place() {
        use anki::decks::Deck;
        use anki::decks::NativeDeckName;

        let mut col = col_with_deck("Spanish");
        sync_text(&mut col, TWO_NOTES, false);
        let mut deck = Deck::new_filtered();
        deck.name = NativeDeckName::from_human_name("Cram");
        col.add_deck(&mut deck).unwrap();
        assert_eq!(col.rebuild_filtered_deck(deck.id).unwrap().output, 2);
        let cards = col.search_cards("deck:Cram", SortMode::NoOrder).unwrap();
        let exported = crate::cards::export(&mut col, &cards).unwrap();
        sync_text(&mut col, &exported.replace("hello", "hi"), false);
        assert_eq!(
            col.search_cards("deck:Cram", SortMode::NoOrder).unwrap(),
            cards
        );
        col.empty_filtered_deck(deck.id).unwrap();
        assert_eq!(
            col.search_cards("deck:Spanish", SortMode::NoOrder)
                .unwrap()
                .len(),
            2
        );
    }

    #[test]
    fn adds_notes_and_writes_their_ids_back() {
        let mut col = col_with_deck("Spanish");
        let (outcomes, written) = sync_text(&mut col, TWO_NOTES, false);
        assert!(
            outcomes
                .iter()
                .all(|o| matches!(o, SyncOutcome::Added { card_count: 1, .. }))
        );
        assert_eq!(written.matches("# nid: ").count(), 2);
        assert!(written.starts_with("# nid: "));
        assert!(written.contains("---\n# nid: "));

        let note = col
            .storage
            .get_note(NoteId(
                parse_sync_file(&written).unwrap()[0].note_id.unwrap(),
            ))
            .unwrap()
            .unwrap();
        assert_eq!(note.tags, vec!["verb".to_string()]);
    }

    #[test]
    fn resyncing_the_written_file_adds_nothing() {
        let mut col = col_with_deck("Spanish");
        let (_, written) = sync_text(&mut col, TWO_NOTES, false);
        let (outcomes, rewritten) = sync_text(&mut col, &written, false);
        assert!(
            outcomes
                .iter()
                .all(|o| matches!(o, SyncOutcome::Unchanged { .. }))
        );
        assert_eq!(rewritten, written);
        assert_eq!(col.search_cards("", SortMode::NoOrder).unwrap().len(), 2);
    }

    #[test]
    fn tags_in_a_different_order_or_case_are_unchanged() {
        let mut col = col_with_deck("Spanish");
        let text = TWO_NOTES.replace("# tags: verb", "# tags: verb Spanish basics");
        let (_, written) = sync_text(&mut col, &text, false);
        let (outcomes, _) = sync_text(&mut col, &written, false);
        assert!(
            outcomes
                .iter()
                .all(|o| matches!(o, SyncOutcome::Unchanged { .. }))
        );

        let reordered =
            written.replace("# tags: verb Spanish basics", "# tags: basics VERB spanish");
        let (outcomes, _) = sync_text(&mut col, &reordered, false);
        assert!(
            outcomes
                .iter()
                .all(|o| matches!(o, SyncOutcome::Unchanged { .. }))
        );
    }

    #[test]
    fn an_edited_field_updates_the_note() {
        let mut col = col_with_deck("Spanish");
        let (_, written) = sync_text(&mut col, TWO_NOTES, false);
        let edited = written.replace("hello", "hi");
        let (outcomes, _) = sync_text(&mut col, &edited, false);
        assert!(matches!(outcomes[0], SyncOutcome::Updated { .. }));
        assert!(matches!(outcomes[1], SyncOutcome::Unchanged { .. }));

        let id = parse_sync_file(&edited).unwrap()[0].note_id.unwrap();
        let note = col.storage.get_note(NoteId(id)).unwrap().unwrap();
        assert_eq!(note.fields()[1], "hi");
    }

    #[test]
    fn duplicate_ids_fail_before_either_edit_is_applied() {
        let mut col = col_with_deck("Spanish");
        let (_, written) = sync_text(&mut col, TWO_NOTES, false);
        let mut notes = parse_sync_file(&written.replace("hello", "changed")).unwrap();
        notes[1].note_id = notes[0].note_id;
        let err = sync(&mut col, &notes, false, Default::default()).unwrap_err();
        assert!(err.to_string().contains("notes 1 and 2"));
        assert!(col.search_notes_unordered("changed").unwrap().is_empty());
    }

    #[test]
    fn filtered_deck_is_rejected_before_editing_or_creating_decks() {
        use anki::decks::Deck;
        use anki::decks::NativeDeckName;

        let mut col = col_with_deck("Spanish");
        let mut filtered = Deck::new_filtered();
        filtered.name = NativeDeckName::from_human_name("Filtered");
        col.add_deck(&mut filtered).unwrap();
        let (_, written) = sync_text(&mut col, TWO_NOTES, false);
        let mut notes = parse_sync_file(&written.replace("hello", "changed")).unwrap();
        notes[0].deck = Some("New".into());
        for name in ["Filtered", "Filtered::Child"] {
            notes[1].deck = Some(name.into());
            let err = sync(&mut col, &notes, true, Default::default()).unwrap_err();
            assert!(err.to_string().contains("filtered"));
            assert!(col.get_deck_id("New").unwrap().is_none());
            assert!(col.search_notes_unordered("changed").unwrap().is_empty());
        }
    }

    #[test]
    fn empty_first_field_aborts_before_deck_creation() {
        let mut col = CollectionBuilder::default().build().unwrap();
        let notes = parse_sync_file(&TWO_NOTES.replace("adios", "")).unwrap();
        let err = sync(&mut col, &notes, true, Default::default()).unwrap_err();
        assert!(err.to_string().contains("note 2"));
        assert!(col.get_deck_id("Spanish").unwrap().is_none());
        assert!(col.search_notes_unordered("").unwrap().is_empty());
    }

    #[test]
    fn sync_requires_confirmation_for_new_notes_missing_a_cloze() {
        let mut col = CollectionBuilder::default().build().unwrap();
        let notes =
            parse_sync_file("# notetype: Cloze\n# deck: Default\n## Text\nQ\n\n## Back Extra\nA")
                .unwrap();
        let err = sync(&mut col, &notes, false, Default::default()).unwrap_err();
        assert!(format!("{err:#}").contains("--allow-missing-cloze"));
        assert!(col.search_notes_unordered("").unwrap().is_empty());
        let options = AddOptions {
            allow_missing_cloze: true,
            ..Default::default()
        };
        let outcomes = sync(&mut col, &notes, false, options).unwrap();
        assert!(matches!(outcomes[0], SyncOutcome::Added { .. }));
    }

    #[test]
    fn decomposed_accents_are_compared_using_the_collection_setting() {
        let mut col = col_with_deck("Spanish");
        let text = TWO_NOTES.replace("adios", "adio\u{301}s");
        let (_, written) = sync_text(&mut col, &text, false);
        let (outcomes, _) = sync_text(&mut col, &written, false);
        assert!(matches!(outcomes[1], SyncOutcome::Unchanged { .. }));
        col.set_config_bool(BoolKey::NormalizeNoteText, false, false)
            .unwrap();
        let (outcomes, _) = sync_text(&mut col, &written, false);
        assert!(matches!(outcomes[1], SyncOutcome::Updated { .. }));
    }

    #[test]
    fn a_changed_deck_header_moves_the_cards() {
        let mut col = col_with_deck("Spanish");
        col.get_or_create_normal_deck("Other").unwrap();
        let (_, written) = sync_text(&mut col, TWO_NOTES, false);
        let moved = written.replace("# deck: Spanish", "# deck: Other");
        let (outcomes, _) = sync_text(&mut col, &moved, false);
        assert!(
            outcomes
                .iter()
                .all(|o| matches!(o, SyncOutcome::Updated { .. }))
        );
        assert_eq!(
            col.search_cards("deck:Other", SortMode::NoOrder)
                .unwrap()
                .len(),
            2
        );
    }

    #[test]
    fn a_missing_deck_is_an_error_unless_creation_is_requested() {
        let mut col = CollectionBuilder::default().build().unwrap();
        let notes = parse_sync_file(TWO_NOTES).unwrap();
        let err = sync(&mut col, &notes, false, Default::default()).unwrap_err();
        assert!(err.to_string().contains("--create-deck"));
        assert!(col.get_deck_id("Spanish").unwrap().is_none());

        let outcomes = sync(&mut col, &notes, true, Default::default()).unwrap();
        assert_eq!(outcomes.len(), 2);
        assert!(col.get_deck_id("Spanish").unwrap().is_some());
    }

    #[test]
    fn an_unknown_note_id_fails_the_whole_file_before_writing() {
        let mut col = col_with_deck("Spanish");
        let text = TWO_NOTES.replace("---\n", "---\n# nid: 12345\n");
        let notes = parse_sync_file(&text).unwrap();
        let err = sync(&mut col, &notes, false, Default::default()).unwrap_err();
        assert!(err.to_string().contains("note 2: no such note: 12345"));
        assert!(col.search_cards("", SortMode::NoOrder).unwrap().is_empty());
    }

    #[test]
    fn a_note_of_another_notetype_fails_the_whole_file() {
        let mut col = col_with_deck("Spanish");
        let (_, written) = sync_text(&mut col, TWO_NOTES, false);
        let retyped = written.replacen(
            "# notetype: Basic",
            "# notetype: Basic (and reversed card)",
            1,
        );
        let notes = parse_sync_file(&retyped).unwrap();
        let err = sync(&mut col, &notes, false, Default::default()).unwrap_err();
        assert!(err.to_string().contains("cards change-notetype"));
    }

    #[test]
    fn flags_new_and_edited_notes_that_duplicate_others() {
        let mut col = col_with_deck("Spanish");
        let (outcomes, written) = sync_text(&mut col, TWO_NOTES, false);
        let SyncOutcome::Added { note_id: hola, .. } = outcomes[0] else {
            panic!("{outcomes:?}");
        };

        // The same file again, without the ids written back: both blocks
        // are new, and both duplicate the notes the first sync added.
        let notes = parse_sync_file(TWO_NOTES).unwrap();
        let outcomes = sync(
            &mut col,
            &notes,
            false,
            AddOptions {
                refuse_duplicates: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(outcomes.iter().all(|o| matches!(
            o,
            SyncOutcome::Failed { error } if error.to_string().starts_with("duplicate of note ")
        )));
        let outcomes = sync(&mut col, &notes, false, Default::default()).unwrap();
        assert!(outcomes.iter().all(|o| matches!(
            o,
            SyncOutcome::Added { duplicate_of, .. } if duplicate_of.len() == 1
        )));
        assert_eq!(col.search_notes_unordered("").unwrap().len(), 4);

        // An edit is only ever flagged, even when duplicates are refused.
        let edited = written.replace("adios", "hola");
        let notes = parse_sync_file(&edited).unwrap();
        let outcomes = sync(
            &mut col,
            &notes,
            false,
            AddOptions {
                refuse_duplicates: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(matches!(&outcomes[0], SyncOutcome::Unchanged { .. }));
        let SyncOutcome::Updated { duplicate_of, .. } = &outcomes[1] else {
            panic!("{outcomes:?}");
        };
        assert_eq!(duplicate_of.len(), 2);
        assert!(duplicate_of.contains(&hola));
    }

    #[test]
    fn write_back_preserves_every_other_byte() {
        let mut col = col_with_deck("Spanish");
        let (_, written) = sync_text(&mut col, TWO_NOTES, false);
        let without_ids: String = written
            .split_inclusive('\n')
            .filter(|line| !line.starts_with("# nid: "))
            .collect();
        assert_eq!(without_ids, TWO_NOTES);
    }
}
