use anki::collection::Collection;
use anki::decks::DeckId;
use anki_proto::decks::DeckTreeNode;
use anyhow::Context;
use anyhow::Result;
use anyhow::bail;

/// Fetch the deck tree via rslib's own scheduler-aware search, and render it.
pub fn list_decks(col: &mut Collection) -> Result<String> {
    let tree = col.deck_tree(None)?;
    Ok(render_deck_tree(&tree))
}

/// Create a new deck named `name` (which may be `::`-nested, e.g.
/// "Spanish::Vocab::Week3"), erroring if a deck with that exact name already
/// exists rather than silently returning the existing one:
/// `get_or_create_normal_deck` is happy to do the latter, but that's the
/// wrong default for a command whose entire point is "make a new deck", per
/// this codebase's usual typo-safety stance. Any missing parent segments of
/// a nested name are created automatically by rslib's own
/// `match_or_create_parents`, the same as Anki's deck picker.
pub fn add_deck(col: &mut Collection, name: &str) -> Result<i64> {
    if col.get_deck_id(name)?.is_some() {
        bail!("deck `{name}` already exists");
    }
    let deck = col
        .get_or_create_normal_deck(name)
        .with_context(|| format!("failed to create deck `{name}`"))?;
    Ok(deck.id.0)
}

/// What `delete_deck` removed.
#[derive(Debug, PartialEq, Eq)]
pub struct DeckDeletion {
    pub name: String,
    pub child_decks: usize,
    pub cards: usize,
    /// The Default deck can't be removed: rslib empties it and keeps it.
    pub kept_default: bool,
}

/// The id of the deck named `name`. A name that doesn't exist is an error,
/// so a typo can't look like a successful no-op.
pub fn resolve_deck(col: &Collection, name: &str) -> Result<DeckId> {
    col.get_deck_id(name)?
        .with_context(|| format!("no deck named `{name}`; see `decks list`"))
}

/// Delete a deck, its child decks and their cards, through the same rslib
/// call as Anki's deck browser.
pub fn delete_deck(col: &mut Collection, did: DeckId) -> Result<DeckDeletion> {
    let decks = col.get_deck_and_child_names(did)?;
    let cards = col.remove_decks_and_child_decks(&[did])?.output;
    Ok(DeckDeletion {
        name: decks[0].1.clone(),
        child_decks: decks.len() - 1,
        cards,
        kept_default: did == DeckId(1),
    })
}

/// The summary line printed after `delete_deck`.
pub fn describe_deletion(deletion: &DeckDeletion) -> String {
    let what = if deletion.kept_default {
        format!(
            "emptied deck {} (the Default deck can't be removed)",
            deletion.name
        )
    } else {
        format!("deleted deck {}", deletion.name)
    };
    format!(
        "{what}, {} child deck(s) and {} card(s)",
        deletion.child_decks, deletion.cards
    )
}

/// Turn a deck tree into an indented listing, one deck per line.
fn render_deck_tree(node: &DeckTreeNode) -> String {
    let mut out = String::new();
    for child in &node.children {
        render_node(child, &mut out);
    }
    out
}

fn render_node(node: &DeckTreeNode, out: &mut String) {
    out.push_str(&"  ".repeat(node.level.saturating_sub(1) as usize));
    out.push_str(&node.name);
    out.push('\n');
    for child in &node.children {
        render_node(child, out);
    }
}

#[cfg(test)]
mod tests {
    use anki::collection::CollectionBuilder;

    use super::*;

    /// Pins rslib's deck-tree level numbering, verified against a real
    /// (in-memory) collection: the synthetic root is level 0, so real
    /// top-level decks are level 1 and get no indentation. Worth guarding
    /// explicitly since rslib has no semver guarantees on this.
    #[test]
    fn indents_nested_decks_by_level() {
        let mut col = CollectionBuilder::default().build().unwrap();
        col.get_or_create_normal_deck("Parent").unwrap();
        col.get_or_create_normal_deck("Parent::Child").unwrap();
        col.get_or_create_normal_deck("Other").unwrap();

        let listing = list_decks(&mut col).unwrap();

        assert_eq!(listing, "Other\nParent\n  Child\n");
    }

    #[test]
    fn creates_nested_deck_with_missing_parents() {
        let mut col = CollectionBuilder::default().build().unwrap();

        add_deck(&mut col, "Parent::Child").unwrap();

        let listing = list_decks(&mut col).unwrap();
        assert_eq!(listing, "Parent\n  Child\n");
    }

    /// One Basic card in `deck`.
    fn add_card(col: &mut Collection, deck: &str) {
        let fields = vec![
            ("Front".to_string(), deck.to_string()),
            ("Back".to_string(), "back".to_string()),
        ];
        crate::cards::add(
            col,
            "Basic",
            deck,
            &fields,
            &[],
            crate::cards::Duplicates::Warn,
        )
        .unwrap();
    }

    fn card_count(col: &mut Collection) -> usize {
        col.search_cards("", anki::search::SortMode::NoOrder)
            .unwrap()
            .len()
    }

    #[test]
    fn deletes_a_deck_with_its_children_and_their_cards() {
        let mut col = CollectionBuilder::default().build().unwrap();
        for deck in ["Parent", "Parent::Child", "Parent::Child::Leaf", "Other"] {
            col.get_or_create_normal_deck(deck).unwrap();
            add_card(&mut col, deck);
        }

        let did = resolve_deck(&col, "Parent").unwrap();
        let deletion = delete_deck(&mut col, did).unwrap();

        assert_eq!(
            describe_deletion(&deletion),
            "deleted deck Parent, 2 child deck(s) and 3 card(s)"
        );
        assert_eq!(list_decks(&mut col).unwrap(), "Other\n");
        assert_eq!(card_count(&mut col), 1);
    }

    #[test]
    fn deleting_the_default_deck_empties_it() {
        let mut col = CollectionBuilder::default().build().unwrap();
        add_card(&mut col, "Default");

        let deletion = delete_deck(&mut col, DeckId(1)).unwrap();

        assert!(deletion.kept_default);
        assert_eq!(card_count(&mut col), 0);
        assert!(col.get_deck_id("Default").unwrap().is_some());
    }

    #[test]
    fn rejects_deleting_a_deck_that_does_not_exist() {
        let col = CollectionBuilder::default().build().unwrap();

        let err = resolve_deck(&col, "Missing").unwrap_err();
        assert!(err.to_string().contains("no deck named"));
    }

    #[test]
    fn rejects_creating_a_deck_that_already_exists() {
        let mut col = CollectionBuilder::default().build().unwrap();
        col.get_or_create_normal_deck("Existing").unwrap();

        let err = add_deck(&mut col, "Existing").unwrap_err();
        assert!(err.to_string().contains("already exists"));
    }
}
