use anki::card::CardId;
use anki::collection::Collection;
use anyhow::Result;

/// What Anki's Card Info screen shows for each of `cards`.
pub fn card_info(_col: &mut Collection, cards: &[CardId]) -> Result<String> {
    Ok(cards
        .iter()
        .map(|cid| format!("card id: {cid}\n"))
        .collect())
}
