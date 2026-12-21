use std::fmt::Write as _;

use anki::card::CardId;
use anki::collection::Collection;
use anki::prelude::I18n;
use anki::scheduler::timespan::answer_button_time;
use anki::scheduler::timespan::time_span;
use anki::timestamp::TimestampSecs;
use anki_proto::stats::CardStatsResponse;
use anki_proto::stats::card_stats_response::StatsRevlogEntry;
use anki_proto::stats::revlog_entry::ReviewKind;
use anyhow::Result;

const DAY: f32 = 86_400.0;

/// What Anki's Card Info screen shows for each of `cards`, one block per
/// card, separated by a blank line.
pub fn card_info(col: &mut Collection, cards: &[CardId]) -> Result<String> {
    let tr = I18n::template_only();
    let mut blocks = Vec::with_capacity(cards.len());
    for &cid in cards {
        let stats = col.card_stats(cid)?;
        blocks.push(render_card_info(&stats, &tr, &local_time)?);
    }
    Ok(blocks.join("\n"))
}

/// Format a Unix timestamp in the local time zone with a strftime `format`.
fn local_time(secs: i64, format: &str) -> Result<String> {
    let ts = TimestampSecs(secs);
    Ok(ts
        .datetime(ts.local_utc_offset()?)?
        .format(format)
        .to_string())
}

/// Render `stats` as `key: value` lines, in the order and under the
/// conditions desktop's Card Info shows them (`ts/routes/card-info/lib.ts`
/// and `Revlog.svelte`), except that the ids come first to identify the
/// block, then the review history as a tab-separated table, newest first.
/// `time` formats a timestamp with a strftime format.
fn render_card_info(
    stats: &CardStatsResponse,
    tr: &I18n,
    time: &dyn Fn(i64, &str) -> Result<String>,
) -> Result<String> {
    let date = |secs| time(secs, "%Y-%m-%d");
    let mut rows: Vec<(&str, String)> = vec![
        ("card id", stats.card_id.to_string()),
        ("note id", stats.note_id.to_string()),
        ("added", date(stats.added)?),
    ];
    if let Some(secs) = stats.first_review {
        rows.push(("first review", date(secs)?));
    }
    if let Some(secs) = stats.latest_review {
        rows.push(("latest review", date(secs)?));
    }
    if let Some(secs) = stats.due_date {
        rows.push(("due", date(secs)?));
    }
    if let Some(position) = stats.due_position {
        rows.push(("new card position", position.to_string()));
    }
    if stats.interval != 0 {
        rows.push(("interval", time_span(stats.interval as f32 * DAY, tr, true)));
    }
    if let Some(memory) = &stats.memory_state {
        let mut stability = time_span(memory.stability * DAY, tr, false);
        if memory.stability > 31.0 {
            let days = tr.scheduling_time_span_days(memory.stability.round());
            write!(stability, " ({days})").unwrap();
        }
        rows.push(("stability", stability));
        let difficulty = (memory.difficulty - 1.0) / 9.0 * 100.0;
        rows.push(("difficulty", format!("{difficulty:.0}%")));
        if let Some(r) = stats.fsrs_retrievability.filter(|&r| r != 0.0) {
            rows.push(("retrievability", format!("{:.0}%", r * 100.0)));
        }
    } else if stats.ease != 0 && !stats.fsrs_enabled {
        rows.push(("ease", format!("{}%", stats.ease as f32 / 10.0)));
    }
    rows.push(("reviews", stats.reviews.to_string()));
    rows.push(("lapses", stats.lapses.to_string()));
    if stats.total_secs != 0.0 {
        rows.push(("average time", time_span(stats.average_secs, tr, true)));
        rows.push(("total time", time_span(stats.total_secs, tr, true)));
    }
    rows.push(("card type", stats.card_type.clone()));
    rows.push(("notetype", stats.notetype.clone()));
    rows.push((
        "deck",
        match &stats.original_deck {
            Some(home) => format!("{} ({home})", stats.deck),
            None => stats.deck.clone(),
        },
    ));
    rows.push(("preset", stats.preset.clone()));
    if !stats.custom_data.is_empty() {
        rows.push(("custom data", stats.custom_data.clone()));
    }

    let mut out = String::new();
    for (key, value) in rows {
        writeln!(out, "{key}: {value}").unwrap();
    }
    if !stats.revlog.is_empty() {
        out.push_str("review history:\ndate\ttype\trating\tinterval\tease\ttime\n");
        for entry in &stats.revlog {
            writeln!(
                out,
                "{}\t{}\t{}\t{}\t{}\t{}",
                time(entry.time, "%Y-%m-%d %H:%M")?,
                review_kind(entry, tr),
                entry.button_chosen,
                time_span(entry.interval as f32, tr, true),
                ease_or_difficulty(entry.ease),
                answer_button_time(entry.taken_secs, tr),
            )
            .unwrap();
        }
    }
    Ok(out)
}

fn review_kind(entry: &StatsRevlogEntry, tr: &I18n) -> String {
    match ReviewKind::try_from(entry.review_kind) {
        Ok(ReviewKind::Learning) => tr.card_stats_review_log_type_learn(),
        Ok(ReviewKind::Review) => tr.card_stats_review_log_type_review(),
        Ok(ReviewKind::Relearning) => tr.card_stats_review_log_type_relearn(),
        Ok(ReviewKind::Filtered) => tr.card_stats_review_log_type_filtered(),
        Ok(ReviewKind::Manual) => tr.card_stats_review_log_type_manual(),
        Ok(ReviewKind::Rescheduled) => tr.card_stats_review_log_type_rescheduled(),
        Err(_) => return String::new(),
    }
    .into()
}

/// A review's ease column as desktop shows it: SM-2 ease as a percentage,
/// or FSRS difficulty (stored shifted by 100 per mille) as `D:n%`.
fn ease_or_difficulty(ease: u32) -> String {
    let percent = ease as f32 / 10.0;
    match ease {
        0 => String::new(),
        _ if percent <= 110.0 => format!("D:{:.0}%", percent - 10.0),
        _ => format!("{percent:.0}%"),
    }
}

#[cfg(test)]
mod tests {
    use anki::collection::CollectionBuilder;
    use anki::search::SortMode;
    use anki_proto::cards::FsrsMemoryState;

    use super::*;
    use crate::cards::AddOptions;

    fn fake_time(secs: i64, format: &str) -> Result<String> {
        let kind = if format.contains("%H") {
            "time"
        } else {
            "date"
        };
        Ok(format!("<{kind} {secs}>"))
    }

    #[test]
    fn renders_an_fsrs_card_in_a_filtered_deck_as_desktop_does() {
        let stats = CardStatsResponse {
            card_id: 11,
            note_id: 22,
            deck: "Cram".into(),
            original_deck: Some("Spanish".into()),
            added: 100,
            first_review: Some(200),
            latest_review: Some(300),
            due_date: Some(400),
            interval: 40,
            ease: 2500,
            memory_state: Some(FsrsMemoryState {
                stability: 45.6,
                difficulty: 5.5,
            }),
            fsrs_retrievability: Some(0.904),
            fsrs_enabled: true,
            reviews: 2,
            lapses: 1,
            average_secs: 6.0,
            total_secs: 12.0,
            card_type: "Card 1".into(),
            notetype: "Basic".into(),
            preset: "Default".into(),
            revlog: vec![
                StatsRevlogEntry {
                    time: 300,
                    review_kind: ReviewKind::Review as i32,
                    button_chosen: 3,
                    interval: 40 * 86_400,
                    ease: 550,
                    taken_secs: 4.0,
                    ..Default::default()
                },
                StatsRevlogEntry {
                    time: 200,
                    review_kind: ReviewKind::Learning as i32,
                    button_chosen: 1,
                    interval: 600,
                    ease: 0,
                    taken_secs: 8.0,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let out = render_card_info(&stats, &I18n::template_only(), &fake_time).unwrap();

        assert_eq!(
            out,
            "card id: 11\n\
             note id: 22\n\
             added: <date 100>\n\
             first review: <date 200>\n\
             latest review: <date 300>\n\
             due: <date 400>\n\
             interval: 1.32 months\n\
             stability: 1.5 months (46 days)\n\
             difficulty: 50%\n\
             retrievability: 90%\n\
             reviews: 2\n\
             lapses: 1\n\
             average time: 6 seconds\n\
             total time: 12 seconds\n\
             card type: Card 1\n\
             notetype: Basic\n\
             deck: Cram (Spanish)\n\
             preset: Default\n\
             review history:\n\
             date\ttype\trating\tinterval\tease\ttime\n\
             <time 300>\tReview\t3\t1.32 months\tD:45%\t4s\n\
             <time 200>\tLearn\t1\t10 minutes\t\t8s\n"
        );
    }

    #[test]
    fn shows_a_new_cards_position_and_a_reviewed_cards_history() {
        let mut col = CollectionBuilder::default().build().unwrap();
        col.get_or_create_normal_deck("Default").unwrap();
        let fields = |front: &str| {
            vec![
                ("Front".to_string(), front.to_string()),
                ("Back".to_string(), "back".to_string()),
            ]
        };
        for front in ["one", "two"] {
            crate::cards::add(
                &mut col,
                "Basic",
                "Default",
                &fields(front),
                &[],
                AddOptions {
                    refuse_duplicates: true,
                    ..Default::default()
                },
            )
            .unwrap();
        }
        let new = col.search_cards("front:one", SortMode::NoOrder).unwrap();
        let reviewed = col.search_cards("front:two", SortMode::NoOrder).unwrap();
        // grade_now counts from 0: 3 is Easy, which graduates the card and
        // is logged as button 4.
        col.grade_now(&reviewed, 3).unwrap();

        let out = card_info(&mut col, &[new[0], reviewed[0]]).unwrap();
        let (new_block, reviewed_block) = out.split_once("\n\n").unwrap();

        assert!(new_block.starts_with(&format!("card id: {}\n", new[0])));
        assert!(new_block.contains("new card position: 1\n"));
        assert!(new_block.contains("reviews: 0\n"));
        assert!(!new_block.contains("review history:"));

        assert!(reviewed_block.starts_with(&format!("card id: {}\n", reviewed[0])));
        assert!(reviewed_block.contains("reviews: 1\n"));
        assert!(reviewed_block.contains("ease: 250%\n"), "{reviewed_block}");
        let history = reviewed_block.split_once("review history:\n").unwrap().1;
        let lines: Vec<&str> = history.lines().collect();
        assert_eq!(lines[0], "date\ttype\trating\tinterval\tease\ttime");
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[1].split('\t').nth(2), Some("4"));
    }
}
