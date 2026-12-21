use anki::browser_table::Column;
use anki::card::CardId;
use anki::collection::Collection;
use anki::scheduler::new::NewCardDueOrder;
use anki::scheduler::parse_due_date_str;
use anki::search::SortMode;
use anyhow::Context;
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
    check_due_range(days, col.timing_today()?.days_elapsed)?;
    col.set_due_date(cards, days, None)?;
    Ok(())
}

/// Check Database resets review days past this to today, well before i32 overflow.
/// https://github.com/ankitects/anki/blob/90581f54fce86ecf869154df404fcfe4fda46e4c/rslib/src/storage/card/fix_due_other.sql#L1-L7
const MAX_DUE_DAY: u32 = 100_000;

fn check_due_range(days: &str, today: u32) -> Result<()> {
    let max_days = MAX_DUE_DAY
        .checked_sub(today)
        .context("today is already past Anki's maximum review day; check the collection date")?;
    // parse_due_date_str's fields are private. Check both endpoints of the
    // validated range, as Anki accepts them in either order.
    for endpoint in days.trim_end_matches('!').split('-') {
        if endpoint.parse::<u32>()? > max_days {
            bail!("invalid days `{days}`: use at most {max_days} days from today");
        }
    }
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

/// Search order for `reposition`: the browser's Due column, which sorts new
/// cards by their position in the queue.
pub const QUEUE_ORDER: SortMode = SortMode::Builtin {
    column: Column::Due,
    reverse: false,
};

/// Move the new cards among `cards` in the new-card queue, returning how
/// many moved; other cards are skipped. Unless randomized, positions are
/// handed out in the order of `cards`, one step per note, so a skipped
/// card's note still takes its slot (as in desktop's browser, which passes
/// its selection in display order). This is rslib's `sort_cards`, as
/// desktop's browser calls it, which also saves `randomize` and `shift` as
/// the Reposition dialog's defaults (there's no public way not to).
pub fn reposition(col: &mut Collection, cards: &[CardId], options: Reposition) -> Result<usize> {
    if options.step == 0 {
        bail!("--step must be at least 1");
    }
    check_positions(col, cards.len(), options)?;
    let order = if options.randomize {
        NewCardDueOrder::Random
    } else {
        NewCardDueOrder::Preserve
    };
    Ok(col
        .sort_cards(cards, options.start, options.step, order, options.shift)?
        .output)
}

/// The highest new-card position rslib can store: it computes positions as
/// unchecked `u32`s and casts them to `i32`, so anything past this wraps to
/// a negative position (or panics in a debug build).
const MAX_POSITION: u64 = i32::MAX as u64;

/// Refuse a reposition whose positions wouldn't fit, before anything is
/// written: the last position handed out (one per note, so at most one per
/// card), and, with `shift`, every new card at or after `start` moved along
/// by `step` per card, as rslib's `shift_existing_cards` does.
fn check_positions(col: &mut Collection, card_count: usize, options: Reposition) -> Result<()> {
    let count = card_count as u64;
    let step = u64::from(options.step);
    let last = u64::from(options.start) + step * count.saturating_sub(1);
    if last > MAX_POSITION {
        bail!(
            "positions would go past {MAX_POSITION}, the highest Anki can store; \
             use a smaller --start or --step, or fewer cards"
        );
    }
    if options.shift {
        let shift_by = step * count;
        let pushed_too_far = shift_by > MAX_POSITION
            || !col
                .search_cards(
                    format!(
                        "is:new prop:pos>={} prop:pos>{}",
                        options.start,
                        MAX_POSITION - shift_by
                    )
                    .as_str(),
                    SortMode::NoOrder,
                )?
                .is_empty();
        if pushed_too_far {
            bail!(
                "--shift would move new cards past position {MAX_POSITION}, the highest Anki \
                 can store; use a smaller --step, or fewer cards"
            );
        }
    }
    Ok(())
}

/// The summary line printed after `reposition`.
pub fn describe_reposition(moved: usize, total: usize) -> String {
    if moved == total {
        format!("repositioned {moved} card(s)")
    } else {
        format!(
            "repositioned {moved} of {total} card(s); {} not new",
            total - moved
        )
    }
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
                Default::default(),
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
    fn repeated_ids_reset_each_card_once_in_first_seen_order() {
        let (mut col, cards) = new_cards();
        let ids = [cards[2].0, cards[0].0, cards[2].0];
        let selection = crate::card_state::resolve_cards(&mut col, &ids, None).unwrap();
        assert_eq!(selection, [cards[2], cards[0]]);
        let options = Forget {
            restore_position: false,
            reset_counts: false,
        };
        forget(&mut col, &selection, options).unwrap();
        assert_eq!(col.card_stats(cards[2]).unwrap().revlog.len(), 1);
        assert_eq!(positions(&mut col, &cards), [Some(5), Some(2), Some(4)]);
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

    fn positions(col: &mut Collection, cards: &[CardId]) -> Vec<Option<i32>> {
        cards
            .iter()
            .map(|&cid| col.card_stats(cid).unwrap().due_position)
            .collect()
    }

    fn at(start: u32, step: u32) -> Reposition {
        Reposition {
            start,
            step,
            randomize: false,
            shift: false,
        }
    }

    #[test]
    fn reposition_moves_new_cards_and_skips_the_rest() {
        let (mut col, cards) = new_cards();
        review(&mut col, &cards[1..2]);

        // Positions follow the order given; the reviewed card keeps its
        // own (card info shows its original position) but takes a slot.
        let selection = [cards[2], cards[1], cards[0]];
        assert_eq!(reposition(&mut col, &selection, at(10, 5)).unwrap(), 2);
        assert_eq!(
            positions(&mut col, &cards),
            vec![Some(20), Some(2), Some(10)]
        );
        assert_eq!(
            describe_reposition(2, 3),
            "repositioned 2 of 3 card(s); 1 not new"
        );
        assert!(reposition(&mut col, &cards, at(1, 0)).is_err());
    }

    #[test]
    fn reposition_can_shift_the_cards_already_there() {
        let (mut col, cards) = new_cards();
        let shift = Reposition {
            shift: true,
            ..at(1, 1)
        };
        reposition(&mut col, &cards[2..], shift).unwrap();
        assert_eq!(positions(&mut col, &cards), vec![Some(2), Some(3), Some(1)]);
    }

    #[test]
    fn a_search_for_repositioning_lists_cards_in_queue_order() {
        let (mut col, cards) = new_cards();
        reposition(&mut col, &[cards[2], cards[0], cards[1]], at(1, 1)).unwrap();
        let found =
            crate::card_state::resolve_cards_sorted(&mut col, &[], Some("is:new"), QUEUE_ORDER)
                .unwrap();
        assert_eq!(found, vec![cards[2], cards[0], cards[1]]);
    }

    #[test]
    fn reposition_refuses_positions_past_what_anki_can_store() {
        let (mut col, cards) = new_cards();
        let max = i32::MAX as u32;

        // The last of three cards would land one past the limit.
        assert!(reposition(&mut col, &cards, at(max - 1, 1)).is_err());
        assert!(reposition(&mut col, &cards[..1], at(max + 1, 1)).is_err());
        assert_eq!(positions(&mut col, &cards), vec![Some(1), Some(2), Some(3)]);

        // Right up to the limit is fine.
        assert_eq!(reposition(&mut col, &cards, at(max - 2, 1)).unwrap(), 3);

        // Shifting would push the card at the limit past it.
        let shift = Reposition {
            shift: true,
            ..at(0, 1)
        };
        let err = reposition(&mut col, &cards[..1], shift).unwrap_err();
        assert!(err.to_string().starts_with("--shift would move"), "{err}");
        let max = Some(max as i32);
        assert_eq!(positions(&mut col, &cards)[2], max);
    }

    #[test]
    fn set_due_limit_is_relative_to_today() {
        check_due_range("0-99990!", 10).unwrap();
        let err = check_due_range("99991-0", 10).unwrap_err();
        assert!(err.to_string().contains("99990 days from today"), "{err}");
    }

    #[test]
    fn set_due_rejects_bad_days_without_changing_anything() {
        let (mut col, cards) = new_cards();
        let err = set_due(&mut col, &cards, "soon").unwrap_err();
        assert!(
            err.to_string().starts_with("invalid days `soon`: "),
            "{err}"
        );
        for days in ["-1", "2147483648", "0-4294967295!", "100001-1"] {
            assert!(set_due(&mut col, &cards, days).is_err(), "{days}");
        }
        assert!(col.card_stats(cards[0]).unwrap().revlog.is_empty());
        assert_eq!(count(&mut col, "is:new"), 3);
    }
}
