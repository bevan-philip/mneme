use std::collections::BTreeSet;
use std::collections::HashSet;
use std::fmt::Write as _;

use anki::card::CardId;
use anki::cloze::cloze_number_in_fields;
use anki::collection::Collection;
use anki::notes::Note;
use anki::notes::NoteId;
use anki::notetype::ChangeNotetypeInput;
use anki::notetype::NotetypeChangeInfo;
use anki::notetype::NotetypeId;
use anki::notetype::NotetypeKind;
use anki::services::NotetypesService;
use anyhow::Context;
use anyhow::Result;
use anyhow::bail;

use crate::backup;
use crate::cards;
use crate::notetypes;

/// A change of notetype, worked out but not made.
pub struct Plan {
    /// rslib's maps, with any overrides applied to `info.input`.
    info: NotetypeChangeInfo,
    new_notetype_name: String,
    /// Old fields no new field takes its content from.
    dropped: Vec<DroppedField>,
    cards: CardCounts,
    /// The note of each card whose front the change would turn blank.
    blank: Vec<NoteId>,
}

#[derive(Debug, PartialEq, Eq)]
struct DroppedField {
    name: String,
    /// The notes with content in it.
    note_ids: Vec<NoteId>,
}

#[derive(Debug, PartialEq, Eq)]
struct CardCounts {
    kept: usize,
    added: usize,
    deleted: usize,
}

/// Losses the user has accepted.
#[derive(Debug, Clone, Copy, Default)]
pub struct Allow {
    pub dropped_fields: bool,
    pub deleted_cards: bool,
}

/// Work out moving the notes behind `cards` to the notetype named `to`,
/// without changing anything. `overrides` are (new field, old field) pairs
/// replacing entries of rslib's default field map.
pub fn plan(
    col: &mut Collection,
    cards: &[CardId],
    to: &str,
    overrides: &[(String, String)],
) -> Result<Plan> {
    let note_ids = cards::note_ids(col, cards)?;
    let notes = note_ids
        .iter()
        .map(|&nid| {
            col.storage
                .get_note(nid)?
                .context("card references a missing note")
        })
        .collect::<Result<Vec<_>>>()?;
    let old_id = single_notetype(col, &notes)?;
    let new = notetypes::notetype_by_name(col, to)?;
    if new.id == old_id {
        bail!("the selected notes already use notetype `{}`", new.name);
    }

    let mut info = col.notetype_change_info(old_id, new.id)?;
    info.input.note_ids = note_ids;
    override_fields(
        &mut info.input.new_fields,
        &info.new_field_names,
        &info.old_field_names,
        overrides,
    )?;
    let dropped = dropped_fields(&info.input.new_fields, &info.old_field_names, &notes);
    let (cards, blank) = trial(col, &info.input)?;
    Ok(Plan {
        info,
        new_notetype_name: new.name.clone(),
        dropped,
        cards,
        blank,
    })
}

/// The one notetype `notes` use. rslib's `get_single_notetype_of_notes` has
/// the same rule, but doesn't say which notetypes it found.
fn single_notetype(col: &mut Collection, notes: &[Note]) -> Result<NotetypeId> {
    let ids: BTreeSet<NotetypeId> = notes.iter().map(|note| note.notetype_id).collect();
    if ids.len() > 1 {
        let mut names = Vec::new();
        for &id in &ids {
            let notetype = col
                .get_notetype(id)?
                .context("note references a missing notetype")?;
            names.push(format!("`{}`", notetype.name));
        }
        names.sort();
        bail!(
            "the selected notes use more than one notetype ({}); change one at a time, e.g. by \
             adding `note:NAME` to the search",
            names.join(", ")
        );
    }
    ids.into_iter().next().context("no notes selected")
}

/// Replace entries of `map`, which holds the index of an old field for each
/// new one. As in desktop's dialog, the other entries stay as they are, and
/// an old field can fill several new ones.
fn override_fields(
    map: &mut [Option<usize>],
    new_names: &[String],
    old_names: &[String],
    overrides: &[(String, String)],
) -> Result<()> {
    let position = |names: &[String], name: &str, which: &str| {
        names.iter().position(|n| n == name).with_context(|| {
            format!("the {which} notetype has no field `{name}` (it has {names:?})")
        })
    };
    let mut seen = HashSet::new();
    for (new, old) in overrides {
        let new_idx = position(new_names, new, "new")?;
        if !seen.insert(new_idx) {
            bail!("more than one --field for `{new}`");
        }
        map[new_idx] = if old.is_empty() {
            None
        } else {
            Some(position(old_names, old, "old")?)
        };
    }
    Ok(())
}

fn dropped_fields(
    map: &[Option<usize>],
    old_names: &[String],
    notes: &[Note],
) -> Vec<DroppedField> {
    unused(map, old_names)
        .map(|(idx, name)| DroppedField {
            name: name.to_string(),
            note_ids: notes
                .iter()
                .filter(|note| {
                    let content = note.fields().get(idx);
                    content.is_some_and(|text| !text.trim().is_empty())
                })
                .map(|note| note.id)
                .collect(),
        })
        .collect()
}

/// The old fields or templates that `map` doesn't use, with their indexes.
fn unused<'a>(
    map: &'a [Option<usize>],
    old_names: &'a [String],
) -> impl Iterator<Item = (usize, &'a str)> {
    old_names
        .iter()
        .map(String::as_str)
        .enumerate()
        .filter(|(idx, _)| !map.contains(&Some(*idx)))
}

/// What the change does to the notes' cards, and the note of each card it
/// turns blank, found by making it on a throwaway copy of the collection:
/// which cards rslib deletes and generates depends on both notetypes' kinds,
/// the templates and the notes' content.
fn trial(col: &Collection, input: &ChangeNotetypeInput) -> Result<(CardCounts, Vec<NoteId>)> {
    let dir = tempfile::tempdir()?;
    let mut copy =
        backup::snapshot(col, dir.path()).context("failed to copy the collection for a trial")?;
    let before = card_ids(&copy, &input.note_ids)?;
    let blank_before = blank_cards(&mut copy, &input.note_ids)?;
    change(&mut copy, input)?;
    let after = card_ids(&copy, &input.note_ids)?;
    let blank = blank_cards(&mut copy, &input.note_ids)?;
    let counts = CardCounts {
        kept: before.intersection(&after).count(),
        added: after.difference(&before).count(),
        deleted: before.difference(&after).count(),
    };
    let turned_blank = blank.difference(&blank_before).map(|&(nid, _)| nid);
    Ok((counts, turned_blank.collect()))
}

/// The cards with nothing to show on the front. rslib renders those as
/// `is_empty`, except a cloze card whose deletion is in a field the template
/// doesn't use as a cloze: it accepts the number from any field. A card that
/// can't be rendered isn't counted, as this is only for a warning, which
/// mustn't stop notes being moved off a broken notetype.
fn blank_cards(col: &mut Collection, note_ids: &[NoteId]) -> Result<BTreeSet<(NoteId, CardId)>> {
    let mut blank = BTreeSet::new();
    for &nid in note_ids {
        let note = col
            .storage
            .get_note(nid)?
            .context("note disappeared during the trial")?;
        let notetype = col
            .get_notetype(note.notetype_id)?
            .context("note references a missing notetype")?;
        let clozes = if notetype.config.kind() == NotetypeKind::Cloze {
            let fields = NotetypesService::get_cloze_field_ords(col, notetype.id.into())?.ords;
            let texts = fields.iter().filter_map(|&f| note.fields().get(f as usize));
            Some(cloze_number_in_fields(texts))
        } else {
            None
        };
        for card in col.storage.all_cards_of_note(nid)? {
            let misplaced = clozes
                .as_ref()
                .is_some_and(|numbers| !numbers.contains(&(card.template_idx() + 1)));
            let empty = col
                .render_existing_card(card.id(), false, false)
                .is_ok_and(|rendered| rendered.is_empty);
            if misplaced || empty {
                blank.insert((nid, card.id()));
            }
        }
    }
    Ok(blank)
}

fn card_ids(col: &Collection, note_ids: &[NoteId]) -> Result<HashSet<CardId>> {
    let mut ids = HashSet::new();
    for &nid in note_ids {
        ids.extend(col.storage.all_cards_of_note(nid)?.iter().map(|c| c.id()));
    }
    Ok(ids)
}

/// Desktop's Change Note Type. rslib refuses `input` if the schema has
/// changed since it was made.
fn change(col: &mut Collection, input: &ChangeNotetypeInput) -> Result<()> {
    col.change_notetype_of_notes(ChangeNotetypeInput {
        current_schema: input.current_schema,
        note_ids: input.note_ids.clone(),
        old_notetype_name: input.old_notetype_name.clone(),
        old_notetype_id: input.old_notetype_id,
        new_notetype_id: input.new_notetype_id,
        new_fields: input.new_fields.clone(),
        new_templates: input.new_templates.clone(),
    })?;
    Ok(())
}

/// The preview of a plan.
pub fn describe(plan: &Plan) -> String {
    let info = &plan.info;
    let mut out = String::new();
    writeln!(
        out,
        "{} note(s) from `{}` to `{}`",
        info.input.note_ids.len(),
        info.old_notetype_name,
        plan.new_notetype_name
    )
    .unwrap();

    out.push_str("fields (new <- old):\n");
    push_map(
        &mut out,
        &info.input.new_fields,
        &info.new_field_names,
        &info.old_field_names,
    );
    for field in &plan.dropped {
        let content = match field.note_ids.len() {
            0 => "empty in every note".to_string(),
            n => format!("has content in {n} note(s)"),
        };
        writeln!(out, "  dropped: {} ({content})", field.name).unwrap();
    }

    match &info.input.new_templates {
        Some(map) => {
            out.push_str("templates (new <- old):\n");
            push_map(
                &mut out,
                map,
                &info.new_template_names,
                &info.old_template_names,
            );
            for (_, name) in unused(map, &info.old_template_names) {
                writeln!(out, "  dropped: {name}").unwrap();
            }
        }
        None => out.push_str("templates: not mapped for cloze; cards keep their number\n"),
    }

    let CardCounts {
        kept,
        added,
        deleted,
    } = plan.cards;
    writeln!(out, "cards: {kept} kept, {added} added, {deleted} deleted").unwrap();
    out
}

fn push_map(out: &mut String, map: &[Option<usize>], new_names: &[String], old_names: &[String]) {
    for (new, old) in new_names.iter().zip(map) {
        let old = old.map_or("(nothing)", |idx| &old_names[idx]);
        writeln!(out, "  {new} <- {old}").unwrap();
    }
}

/// A warning about cards a plan would turn blank, if any. Nothing is lost, so
/// `check` lets it through, but the field map is probably wrong.
pub fn blank_warning(plan: &Plan) -> Option<String> {
    let example = plan.blank.first()?;
    Some(format!(
        "{} card(s) would have a blank front, e.g. of note {example}: check that the fields map \
         as you want",
        plan.blank.len()
    ))
}

/// Refuse a plan that loses something not in `allow`.
pub fn check(plan: &Plan, allow: Allow) -> Result<()> {
    let mut problems = Vec::new();
    if !allow.dropped_fields {
        for field in &plan.dropped {
            if let Some(example) = field.note_ids.first() {
                problems.push(format!(
                    "the content of `{}` would be lost in {} note(s), e.g. {example}: map it to a \
                     new field with --field NEW=OLD, or pass --allow-dropped-fields",
                    field.name,
                    field.note_ids.len()
                ));
            }
        }
    }
    if !allow.deleted_cards && plan.cards.deleted > 0 {
        problems.push(format!(
            "{} card(s) would be deleted: pass --allow-deleted-cards to accept that",
            plan.cards.deleted
        ));
    }
    if !problems.is_empty() {
        bail!("nothing was changed:\n  {}", problems.join("\n  "));
    }
    Ok(())
}

/// Make the change. This marks the schema modified, so the next sync has to
/// be a one-way full sync.
pub fn apply(col: &mut Collection, plan: &Plan) -> Result<()> {
    change(col, &plan.info.input)
}

/// The summary printed after `apply`.
pub fn describe_applied(plan: &Plan) -> String {
    format!(
        "moved {} note(s) to `{}`\n{}",
        plan.info.input.note_ids.len(),
        plan.new_notetype_name,
        notetypes::full_sync_notice("change")
    )
}

#[cfg(test)]
mod tests {
    use anki::collection::CollectionBuilder;
    use anki::search::SortMode;

    use super::*;
    use crate::card_state;
    use crate::notetypes::tests::backdate_schema;
    use crate::scheduling;

    const REVERSED: &str = "Basic (and reversed card)";

    /// A clone of notetype `from` with other field names.
    fn clone_with_fields(col: &mut Collection, from: &str, name: &str, fields: &[&str]) {
        notetypes::add_notetype(col, name, from, None).unwrap();
        let mut notetype = (*notetypes::notetype_by_name(col, name).unwrap()).clone();
        for (field, name) in notetype.fields.iter_mut().zip(fields) {
            field.name = name.to_string();
        }
        col.update_notetype(&mut notetype, false).unwrap();
    }

    fn add(col: &mut Collection, notetype: &str, values: [&str; 2]) -> NoteId {
        let names = notetypes::notetype_by_name(col, notetype).unwrap();
        let fields: Vec<_> = names
            .fields
            .iter()
            .map(|f| f.name.clone())
            .zip(values.map(String::from))
            .collect();
        let tags = ["tag".to_string()];
        let added = cards::add(col, notetype, "Default", &fields, &tags, Default::default());
        NoteId(added.unwrap().note_id)
    }

    fn all_cards(col: &mut Collection) -> Vec<CardId> {
        col.search_cards("", SortMode::NoOrder).unwrap()
    }

    fn plan_all(col: &mut Collection, to: &str, overrides: &[(&str, &str)]) -> Result<Plan> {
        let cards = all_cards(col);
        let overrides: Vec<_> = overrides
            .iter()
            .map(|(new, old)| (new.to_string(), old.to_string()))
            .collect();
        plan(col, &cards, to, &overrides)
    }

    fn error<T>(result: Result<T>) -> String {
        format!("{:#}", result.err().expect("should be refused"))
    }

    fn counts(kept: usize, added: usize, deleted: usize) -> CardCounts {
        CardCounts {
            kept,
            added,
            deleted,
        }
    }

    #[test]
    fn previews_the_default_maps() {
        let mut col = CollectionBuilder::default().build().unwrap();
        clone_with_fields(&mut col, REVERSED, "Old", &["Extra", "Front"]);
        let nid = add(&mut col, "Old", ["e", "f"]);
        add(&mut col, "Old", ["e", ""]);

        // `Front` matches by name; `Extra` only fills the gap.
        let plan = plan_all(&mut col, "Basic", &[]).unwrap();
        assert_eq!(
            describe(&plan),
            "2 note(s) from `Old` to `Basic`\n\
             fields (new <- old):\n  Front <- Front\n  Back <- Extra\n\
             templates (new <- old):\n  Card 1 <- Card 1\n  dropped: Card 2\n\
             cards: 2 kept, 0 added, 1 deleted\n"
        );

        let plan = plan_all(&mut col, "Basic", &[("Back", "")]).unwrap();
        let extra = &plan.dropped[0];
        assert_eq!((extra.name.as_str(), extra.note_ids.len()), ("Extra", 2));
        assert!(
            describe(&plan)
                .contains("  Back <- (nothing)\n  dropped: Extra (has content in 2 note(s))\n")
        );

        let plan = plan_all(&mut col, "Basic", &[("Front", "Extra")]).unwrap();
        assert_eq!(plan.info.input.new_fields, [Some(0), Some(0)]);
        assert_eq!(plan.dropped[0].note_ids, [nid]);
    }

    #[test]
    fn counts_the_cards_rslib_would_add_and_delete() {
        let mut col = CollectionBuilder::default().build().unwrap();
        add(&mut col, "Basic", ["f", "b"]);
        // The reversed card needs a back.
        add(&mut col, "Basic", ["g", ""]);
        let plan = plan_all(&mut col, REVERSED, &[]).unwrap();
        assert_eq!(plan.cards, counts(2, 1, 0));

        let mut col = CollectionBuilder::default().build().unwrap();
        add(&mut col, "Cloze", ["{{c1::a}} {{c2::b}} {{c3::c}}", ""]);
        let plan = plan_all(&mut col, REVERSED, &[]).unwrap();
        assert_eq!(plan.cards, counts(2, 0, 1));
        assert!(describe(&plan).contains("templates: not mapped for cloze"));
    }

    #[test]
    fn refuses_to_lose_content_or_cards_unless_allowed() {
        let mut col = CollectionBuilder::default().build().unwrap();
        clone_with_fields(&mut col, REVERSED, "Old", &["Front", "Extra"]);
        let nid = add(&mut col, "Old", ["f", "e"]);
        let allow = |dropped_fields, deleted_cards| Allow {
            dropped_fields,
            deleted_cards,
        };

        let both = plan_all(&mut col, "Basic", &[("Back", "")]).unwrap();
        let err = error(check(&both, allow(false, false)));
        let lost = format!("`Extra` would be lost in 1 note(s), e.g. {nid}");
        assert!(err.contains(&lost), "{err}");
        assert!(err.contains("1 card(s) would be deleted"), "{err}");
        assert!(!error(check(&both, allow(true, false))).contains("lost"));
        assert!(!error(check(&both, allow(false, true))).contains("deleted"));
        check(&both, allow(true, true)).unwrap();
    }

    #[test]
    fn dropping_an_empty_field_or_an_unused_template_loses_nothing() {
        let mut col = CollectionBuilder::default().build().unwrap();
        clone_with_fields(&mut col, REVERSED, "Old", &["Front", "Extra"]);
        add(&mut col, "Old", ["f", ""]);
        let plan = plan_all(&mut col, "Basic", &[("Back", "")]).unwrap();
        assert_eq!(plan.dropped.len(), 1);
        check(&plan, Allow::default()).unwrap();
    }

    #[test]
    fn warns_about_cards_that_turn_blank() {
        let mut col = CollectionBuilder::default().build().unwrap();
        clone_with_fields(&mut col, "Cloze", "Old", &["Notes", "Sentence"]);
        // The same template, but with the deletions in its second field.
        let mut old = (*notetypes::notetype_by_name(&mut col, "Old").unwrap()).clone();
        old.templates[0].config.q_format = "{{cloze:Sentence}}".into();
        old.templates[0].config.a_format = "{{cloze:Sentence}}<br>{{Notes}}".into();
        col.update_notetype(&mut old, false).unwrap();
        let nid = add(&mut col, "Old", ["n", "{{c1::a}} {{c2::b}}"]);

        let wrong = plan_all(&mut col, "Cloze", &[]).unwrap();
        assert_eq!(wrong.blank, [nid, nid]);
        assert!(blank_warning(&wrong).unwrap().contains(&nid.to_string()));
        let swapped = [("Text", "Sentence"), ("Back Extra", "Notes")];
        let right = plan_all(&mut col, "Cloze", &swapped).unwrap();
        assert!(blank_warning(&right).is_none());

        let mut col = CollectionBuilder::default().build().unwrap();
        let nid = add(&mut col, "Basic", ["f", ""]);
        assert_eq!(plan_all(&mut col, "Cloze", &[]).unwrap().blank, [nid]);
        let emptied = plan_all(&mut col, REVERSED, &[("Front", "Back")]).unwrap();
        assert_eq!(emptied.blank, [nid]);
    }

    #[test]
    fn does_not_warn_about_cards_that_were_already_blank() {
        let mut col = CollectionBuilder::default().build().unwrap();
        clone_with_fields(&mut col, REVERSED, "New", &["Front", "Back"]);
        let nid = add(&mut col, REVERSED, ["f", "b"]);
        let mut note = col.storage.get_note(nid).unwrap().unwrap();
        note.set_field(1, "").unwrap();
        col.update_note(&mut note).unwrap();
        assert_eq!(blank_cards(&mut col, &[nid]).unwrap().len(), 1);
        assert!(plan_all(&mut col, "New", &[]).unwrap().blank.is_empty());
    }

    #[test]
    fn moves_notes_off_a_notetype_with_a_broken_template() {
        let mut col = CollectionBuilder::default().build().unwrap();
        clone_with_fields(&mut col, "Basic", "Old", &["Front", "Back"]);
        let nid = add(&mut col, "Old", ["f", "b"]);
        let mut old = (*notetypes::notetype_by_name(&mut col, "Old").unwrap()).clone();
        old.templates[0].config.q_format = "{{Missing}}".into();
        col.update_notetype(&mut old, true).unwrap();
        let card = all_cards(&mut col)[0];
        assert!(col.render_existing_card(card, false, false).is_err());

        let plan = plan_all(&mut col, "Basic", &[]).unwrap();
        apply(&mut col, &plan).unwrap();
        assert_eq!(fields(&col, nid), ["f", "b"]);
    }

    #[test]
    fn plans_for_every_note_and_card_behind_the_selection() {
        let mut col = CollectionBuilder::default().build().unwrap();
        clone_with_fields(&mut col, REVERSED, "New", &["Front", "Back"]);
        let nid = add(&mut col, REVERSED, ["f", "b"]);
        add(&mut col, REVERSED, ["g", "b"]);
        let card = col.storage.all_cards_of_note(nid).unwrap()[1].id();

        let plan = plan(&mut col, &[card], "New", &[]).unwrap();
        assert_eq!(plan.info.input.note_ids, [nid]);
        assert_eq!(plan.cards, counts(2, 0, 0));
    }

    #[test]
    fn refuses_a_mixed_selection_or_an_unusable_target() {
        let mut col = CollectionBuilder::default().build().unwrap();
        add(&mut col, "Basic", ["f", "b"]);
        assert!(error(plan_all(&mut col, "Basic", &[])).contains("already use"));
        assert!(error(plan_all(&mut col, "Basik", &[])).contains("no such notetype"));

        add(&mut col, REVERSED, ["f", "b"]);
        let err = error(plan_all(&mut col, "Cloze", &[]));
        assert!(
            err.contains("more than one notetype (`Basic (and reversed card)`, `Basic`)"),
            "{err}"
        );
    }

    #[test]
    fn refuses_unknown_or_repeated_field_overrides() {
        let mut col = CollectionBuilder::default().build().unwrap();
        add(&mut col, "Basic", ["f", "b"]);
        for (overrides, expected) in [
            (
                &[("Front", "Back")][..],
                "new notetype has no field `Front`",
            ),
            (&[("Text", "Text")], "old notetype has no field `Text`"),
            (
                &[("Text", "Front"), ("Text", "Back")],
                "more than one --field",
            ),
        ] {
            let err = error(plan_all(&mut col, "Cloze", overrides));
            assert!(err.contains(expected), "{err}");
        }
    }

    #[test]
    fn planning_leaves_the_collection_unchanged() {
        let mut col = CollectionBuilder::default().build().unwrap();
        clone_with_fields(&mut col, REVERSED, "Old", &["Q", "A"]);
        add(&mut col, "Old", ["q", "a"]);
        let cards = all_cards(&mut col);
        let rows_written = |col: &Collection| -> i64 {
            let db = col.storage.db();
            db.query_row("select total_changes()", [], |row| row.get(0))
                .unwrap()
        };
        let before = rows_written(&col);
        plan(&mut col, &cards, "Basic", &[]).unwrap();
        assert_eq!(rows_written(&col), before);
    }

    /// Every row `sql` returns, as text.
    fn rows(col: &Collection, sql: &str) -> Vec<String> {
        let mut statement = col.storage.db().prepare(sql).unwrap();
        let columns = statement.column_count();
        let rows = statement.query_map([], |row| {
            let values = (0..columns).map(|i| Ok(format!("{:?}", row.get_ref(i)?)));
            Ok(values.collect::<rusqlite::Result<Vec<_>>>()?.join(" "))
        });
        rows.unwrap().map(Result::unwrap).collect()
    }

    fn fields(col: &Collection, nid: NoteId) -> Vec<String> {
        col.storage.get_note(nid).unwrap().unwrap().fields().clone()
    }

    #[test]
    fn keeps_everything_but_the_notetype_and_card_order() {
        // `sync_meta` needs a collection on disk.
        let dir = tempfile::tempdir().unwrap();
        let mut col = CollectionBuilder::new(dir.path().join("collection.anki2"))
            .build()
            .unwrap();
        clone_with_fields(&mut col, REVERSED, "New", &["Q", "A"]);
        // Swapped names make rslib renumber the cards.
        let mut new = (*notetypes::notetype_by_name(&mut col, "New").unwrap()).clone();
        new.templates[0].name = "Card 2".into();
        new.templates[1].name = "Card 1".into();
        col.update_notetype(&mut new, false).unwrap();

        let nid = add(&mut col, REVERSED, ["f", "b"]);
        let other = add(&mut col, REVERSED, ["g", "b"]);
        let cards: Vec<CardId> = card_ids(&col, &[nid]).unwrap().into_iter().collect();
        let deck = col.get_or_create_normal_deck("Spanish").unwrap().id;
        col.set_deck(&cards, deck).unwrap();
        scheduling::set_due(&mut col, &cards[..1], "5!").unwrap();
        card_state::apply(&mut col, &cards[1..], card_state::StateChange::Suspend).unwrap();
        card_state::apply(&mut col, &cards, card_state::StateChange::Flag(3)).unwrap();

        let kept = "select id, nid, did, type, queue, due, ivl, factor, reps, lapses, left, odue, \
                    odid, flags, data from cards order by id";
        let orders = "select ord from cards order by id";
        let state = |col: &Collection| {
            [
                kept,
                "select * from revlog order by id",
                "select id, guid, tags, flds from notes order by id",
            ]
            .map(|sql| rows(col, sql))
        };
        let before = state(&col);
        assert_eq!(before[1].len(), 1);
        assert_eq!(
            rows(&col, orders),
            ["Integer(0)", "Integer(1)", "Integer(0)", "Integer(1)"]
        );
        let schema = backdate_schema(&col);

        let plan = plan(&mut col, &cards, "New", &[]).unwrap();
        assert_eq!(col.sync_meta().unwrap().schema, schema);
        check(&plan, Allow::default()).unwrap();
        apply(&mut col, &plan).unwrap();

        assert_eq!(state(&col), before);
        assert_eq!(
            rows(&col, orders),
            ["Integer(1)", "Integer(0)", "Integer(0)", "Integer(1)"]
        );
        let notetype = |nid| col.storage.get_note(nid).unwrap().unwrap().notetype_id;
        assert_eq!(notetype(nid), new.id);
        assert_ne!(notetype(other), new.id);
        assert_ne!(col.sync_meta().unwrap().schema, schema);
    }

    #[test]
    fn moves_content_by_the_default_or_overridden_map() {
        for (overrides, expected) in [
            (&[][..], ["f", "e"]),
            (&[("Front", "Extra"), ("Back", "Front")], ["e", "f"]),
        ] {
            let mut col = CollectionBuilder::default().build().unwrap();
            clone_with_fields(&mut col, "Basic", "Old", &["Extra", "Front"]);
            let nid = add(&mut col, "Old", ["e", "f"]);
            let plan = plan_all(&mut col, "Basic", overrides).unwrap();
            apply(&mut col, &plan).unwrap();
            assert_eq!(fields(&col, nid), expected);
        }
    }

    #[test]
    fn cloze_cards_survive_a_move_to_another_cloze_notetype() {
        let mut col = CollectionBuilder::default().build().unwrap();
        clone_with_fields(&mut col, "Cloze", "Old", &["Sentence", "Notes"]);
        let nid = add(&mut col, "Old", ["{{c1::a}} {{c3::b}}", "n"]);
        let cards = "select id, ord, due from cards order by id";
        let before = rows(&col, cards);
        assert_eq!(before.len(), 2);

        let plan = plan_all(&mut col, "Cloze", &[]).unwrap();
        assert_eq!(plan.cards, counts(2, 0, 0));
        apply(&mut col, &plan).unwrap();
        assert_eq!(rows(&col, cards), before);
        assert_eq!(fields(&col, nid), ["{{c1::a}} {{c3::b}}", "n"]);
    }

    #[test]
    fn makes_the_card_changes_it_planned() {
        let mut col = CollectionBuilder::default().build().unwrap();
        let nid = add(&mut col, "Cloze", ["{{c1::a}} {{c3::b}}", "extra"]);
        let before = card_ids(&col, &[nid]).unwrap();
        // Card 3 has no template to go to, and Card 2 is generated.
        let plan = plan_all(&mut col, REVERSED, &[]).unwrap();
        assert_eq!(plan.cards, counts(1, 1, 1));
        apply(&mut col, &plan).unwrap();
        let after = card_ids(&col, &[nid]).unwrap();
        assert_eq!((after.len(), after.intersection(&before).count()), (2, 1));
    }
}
