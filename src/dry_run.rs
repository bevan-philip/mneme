use std::fmt::Write;

use anki::collection::Collection;
use anki::notes::NoteId;
use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;

use crate::cards::AddOptions;
use crate::cli::SyncInput;
use crate::sync::SyncOutcome;

/// Run the actual sync on a copy, including duplicate checks against earlier
/// additions. Never return a temporary note id as an id for the user to save.
pub fn report(live: &Collection, file: &SyncInput) -> Result<String> {
    let (_, _, notes) = crate::sync_file::read_input(&file.input)?;
    let dir = tempfile::tempdir()?;
    let mut copy = crate::backup::snapshot(live, dir.path())?;
    let options = AddOptions {
        refuse_duplicates: file.refuse_duplicates,
        allow_missing_cloze: file.allow_missing_cloze,
    };
    let outcomes = crate::sync::sync(&mut copy, &notes, file.create_deck, options)?;
    let mut new_notes = std::collections::HashMap::new();
    let mut out = String::from("Dry run (no changes saved)\n");
    for (_, name) in copy.get_all_deck_names(false)? {
        if live.get_deck_id(&name)?.is_none() {
            writeln!(out, "would create deck {name}")?;
        }
    }
    let (mut added, mut updated, mut unchanged, mut failed, mut cards) = (0, 0, 0, 0, 0);
    for (i, (input, outcome)) in notes.iter().zip(&outcomes).enumerate() {
        if let SyncOutcome::Unchanged { note_id } = outcome {
            debug_assert_eq!(input.note_id, Some(*note_id));
            unchanged += 1;
            continue;
        }
        write!(out, "line {}, note {}: ", input.line, i + 1)?;
        let duplicates = match outcome {
            SyncOutcome::Added {
                card_count,
                duplicate_of,
                note_id,
            } => {
                new_notes.insert(*note_id, i + 1);
                added += 1;
                cards += card_count;
                writeln!(out, "would add ({card_count} card(s))")?;
                duplicate_of
            }
            SyncOutcome::Updated {
                note_id,
                duplicate_of,
            } => {
                updated += 1;
                writeln!(out, "would update {note_id}")?;
                let id = NoteId(*note_id);
                let before = live
                    .storage
                    .get_note(id)?
                    .context("missing original note")?;
                let after = copy
                    .storage
                    .get_note(id)?
                    .context("missing simulated note")?;
                for ((name, _), (a, b)) in input
                    .fields
                    .iter()
                    .zip(before.fields().iter().zip(after.fields()))
                {
                    if a != b {
                        writeln!(out, "  change field {name}")?;
                    }
                }
                if before.tags != after.tags {
                    writeln!(out, "  tags: {:?} -> {:?}", before.tags, after.tags)?;
                }
                for card in live.storage.all_cards_of_note(id)? {
                    if let Some(next) = copy.storage.get_card(card.id())?
                        && next.deck_id() != card.deck_id()
                    {
                        let from = copy
                            .get_deck(card.deck_id())?
                            .context("missing original deck")?;
                        let to = copy
                            .get_deck(next.deck_id())?
                            .context("missing destination deck")?;
                        writeln!(
                            out,
                            "  move card {}: {} -> {}",
                            card.id(),
                            from.name.human_name(),
                            to.name.human_name()
                        )?;
                    }
                }
                duplicate_of
            }
            SyncOutcome::Failed { error } => {
                failed += 1;
                if let Some(duplicates) = error.downcast_ref::<crate::cards::RefusedDuplicates>() {
                    writeln!(out, "would fail")?;
                    &duplicates.0
                } else {
                    writeln!(out, "would fail: {error:#}")?;
                    continue;
                }
            }
            SyncOutcome::Unchanged { .. } => unreachable!(),
        };
        for duplicate in duplicates {
            if let Some(block) = new_notes.get(duplicate) {
                writeln!(out, "  duplicate of input note {block}")?;
            } else {
                writeln!(out, "  duplicate of note {duplicate}")?;
            }
        }
    }
    writeln!(
        out,
        "{added} to add ({cards} card(s)), {updated} to update, {unchanged} unchanged, {failed} failed"
    )?;
    ensure!(failed == 0, "{out}");
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn names_duplicates_in_the_file_by_block_instead_of_temporary_ids() {
        let col = anki::collection::CollectionBuilder::default()
            .build()
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("notes.md");
        std::fs::write(&input,"# notetype: Basic\n# deck: Default\n## Front\nQ\n\n## Back\nA\n\n---\n## Front\nQ\n\n## Back\nB").unwrap();
        let mut file = SyncInput {
            input,
            create_deck: false,
            refuse_duplicates: false,
            allow_missing_cloze: false,
        };
        assert!(
            report(&col, &file)
                .unwrap()
                .contains("duplicate of input note 1")
        );
        file.refuse_duplicates = true;
        assert!(
            report(&col, &file)
                .unwrap_err()
                .to_string()
                .contains("duplicate of input note 1")
        );
    }

    #[test]
    fn previews_edits_moves_new_decks_and_duplicates_without_saving() {
        let mut col = anki::collection::CollectionBuilder::default()
            .build()
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("notes.md");
        let initial = "# notetype: Basic\n# deck: Default\n## Front\nQ\n\n## Back\nA";
        std::fs::write(&input, initial).unwrap();
        crate::sync_file::run(&mut col, &input, false, true, AddOptions::default()).unwrap();
        let text = std::fs::read_to_string(&input)
            .unwrap()
            .replace("Default", "New::Deck\n# tags: x")
            .replace("Back\nA", "Back\nB");
        let text = format!("{text}\n\n---\n## Front\nQ\n\n## Back\nOther");
        std::fs::write(&input, &text).unwrap();
        let mut file = SyncInput {
            input,
            create_deck: true,
            refuse_duplicates: false,
            allow_missing_cloze: false,
        };
        let result = report(&col, &file).unwrap();
        for phrase in [
            "would create deck New::Deck",
            "change field Back",
            "tags:",
            "move card",
            "Default -> New::Deck",
            "1 to add",
            "1 to update",
            "duplicate of note",
        ] {
            assert!(result.contains(phrase), "{result}");
        }
        file.refuse_duplicates = true;
        assert!(
            report(&col, &file)
                .unwrap_err()
                .to_string()
                .contains("1 failed")
        );
        assert_eq!(std::fs::read_to_string(&file.input).unwrap(), text);
        assert!(col.get_deck_id("New").unwrap().is_none());
        let ids = col.search_notes_unordered("").unwrap();
        assert_eq!(ids.len(), 1);
        let stored = col.storage.get_note(ids[0]).unwrap().unwrap();
        assert_eq!(stored.fields()[1], "A");
        assert!(stored.tags.is_empty());
    }
}
