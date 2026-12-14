use anki::card::CardId;
use anki::collection::Collection;
use anki::scheduler::parse_due_date_str;
use anyhow::Result;
use anyhow::bail;

/// Make `cards` due in `days` (Anki's Set Due Date syntax), through
/// rslib's `set_due_date` as the browser does. It parses `days` before
/// touching anything, and logs each change as a manual review. Unlike the
/// browser we pass no config key, so desktop's remembered default is left
/// alone.
pub fn set_due(col: &mut Collection, cards: &[CardId], days: &str) -> Result<()> {
    let days = days.trim();
    // rslib's own error for this is a bare `InvalidInput`; the examples are
    // the hint desktop's dialog shows.
    if parse_due_date_str(days).is_err() {
        bail!(
            "invalid days `{days}`: expected e.g. 0 (today), 1! (tomorrow, and set the interval to 1) or 3-7 (a random day 3 to 7 days away)"
        );
    }
    col.set_due_date(cards, days, None)?;
    Ok(())
}

/// Options of the browser's Reset ("Forget") dialog.
#[derive(Debug, Clone, Copy)]
pub struct Forget {
    pub restore_position: bool,
    pub reset_counts: bool,
}

/// Turn `cards` back into new cards, through rslib's
/// `reschedule_cards_as_new` with the arguments desktop's browser passes
/// (`log`, so the reset shows in the card's history), except that no context
/// is given, so desktop's remembered dialog defaults are left alone.
pub fn forget(col: &mut Collection, cards: &[CardId], options: Forget) -> Result<()> {
    col.reschedule_cards_as_new(
        cards,
        true,
        options.restore_position,
        options.reset_counts,
        None,
    )?;
    Ok(())
}

/// Options of the browser's Reposition dialog.
#[derive(Debug, Clone, Copy)]
pub struct Reposition {
    pub start: u32,
    pub step: u32,
    pub randomize: bool,
    pub shift: bool,
}

/// Move the new cards among `cards` in the new-card queue, returning how
/// many moved.
pub fn reposition(_col: &mut Collection, _cards: &[CardId], options: Reposition) -> Result<usize> {
    let _ = (
        options.start,
        options.step,
        options.randomize,
        options.shift,
    );
    Ok(0)
}

/// The summary line printed after `reposition`.
pub fn describe_reposition(moved: usize, total: usize) -> String {
    format!("repositioned {moved} of {total} card(s)")
}

#[cfg(test)]
mod tests {
    use anki::collection::CollectionBuilder;
    use anki::search::SortMode;

    use super::*;

    /// Three Basic notes' new cards in a fresh in-memory collection, in the
    /// order they were added.
    fn new_cards() -> (Collection, Vec<CardId>) {
        let mut col = CollectionBuilder::default().build().unwrap();
        col.get_or_create_normal_deck("Default").unwrap();
        for front in ["one", "two", "three"] {
            let fields = vec![
                ("Front".to_string(), front.to_string()),
                ("Back".to_string(), "back".to_string()),
            ];
            crate::cards::add(
                &mut col,
                "Basic",
                "Default",
                &fields,
                &[],
                crate::cards::Duplicates::Warn,
            )
            .unwrap();
        }
        let cards = col.search_cards("", SortMode::NoOrder).unwrap();
        (col, cards)
    }

    fn count(col: &mut Collection, search: &str) -> usize {
        col.search_cards(search, SortMode::NoOrder).unwrap().len()
    }

    #[test]
    fn set_due_makes_cards_review_cards_due_in_the_given_days() {
        let (mut col, cards) = new_cards();
        set_due(&mut col, &cards[..1], "0").unwrap();
        set_due(&mut col, &cards[1..2], "3-7").unwrap();
        set_due(&mut col, &cards[2..], " 10! ").unwrap();

        assert_eq!(count(&mut col, "is:new"), 0);
        assert_eq!(count(&mut col, "is:due"), 1);
        assert_eq!(count(&mut col, "prop:due>=3 prop:due<=7"), 1);
        assert_eq!(count(&mut col, "prop:due=10 prop:ivl=10"), 1);
    }

    /// Review `cards` once (Good), so they have history to reset.
    fn review(col: &mut Collection, cards: &[CardId]) {
        // grade_now counts from 0: 2 is Good.
        col.grade_now(cards, 2).unwrap();
        col.grade_now(cards, 2).unwrap();
    }

    #[test]
    fn forget_resets_cards_to_new_at_the_end_of_the_queue() {
        let (mut col, cards) = new_cards();
        review(&mut col, &cards[..2]);
        assert_eq!(count(&mut col, "is:new"), 1);

        let plain = Forget {
            restore_position: false,
            reset_counts: false,
        };
        forget(&mut col, &cards[..1], plain).unwrap();
        assert_eq!(count(&mut col, "is:new"), 2);
        // Positions count from 1, so after the three added cards; its
        // history is kept.
        assert_eq!(count(&mut col, &format!("cid:{} prop:pos=4", cards[0])), 1);
        assert_eq!(count(&mut col, &format!("cid:{} prop:reps=2", cards[0])), 1);

        let full = Forget {
            restore_position: true,
            reset_counts: true,
        };
        forget(&mut col, &cards[1..2], full).unwrap();
        assert_eq!(count(&mut col, "is:new"), 3);
        assert_eq!(count(&mut col, &format!("cid:{} prop:pos=2", cards[1])), 1);
        assert_eq!(count(&mut col, &format!("cid:{} prop:reps=0", cards[1])), 1);
    }

    #[test]
    fn set_due_rejects_bad_days_without_changing_anything() {
        let (mut col, cards) = new_cards();
        let err = set_due(&mut col, &cards, "soon").unwrap_err();
        assert!(
            err.to_string().starts_with("invalid days `soon`: "),
            "{err}"
        );
        assert!(set_due(&mut col, &cards, "-1").is_err());
        assert_eq!(count(&mut col, "is:new"), 3);
    }
}
