#![expect(dead_code, reason = "stubs")]

use anki::card::CardId;
use anki::collection::Collection;
use anki::notetype::NotetypeChangeInfo;
use anyhow::Result;
use anyhow::bail;

/// A change of notetype, worked out but not made.
pub struct Plan {
    /// rslib's maps, with any overrides applied to `info.input`.
    info: NotetypeChangeInfo,
    new_notetype_name: String,
    /// Old fields no new field takes its content from.
    dropped: Vec<DroppedField>,
    cards: CardCounts,
}

struct DroppedField {
    name: String,
    /// The notes with content in it.
    note_ids: Vec<i64>,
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
    _col: &mut Collection,
    _cards: &[CardId],
    _to: &str,
    _overrides: &[(String, String)],
) -> Result<Plan> {
    bail!("not implemented yet")
}

/// The preview of a plan.
pub fn describe(_plan: &Plan) -> String {
    String::new()
}

/// Refuse a plan that loses something not in `allow`.
pub fn check(_plan: &Plan, _allow: Allow) -> Result<()> {
    bail!("not implemented yet")
}

/// Make the change. This marks the schema modified, so the next sync has to
/// be a one-way full sync.
pub fn apply(_col: &mut Collection, _plan: &Plan) -> Result<()> {
    bail!("not implemented yet")
}

/// The summary printed after `apply`.
pub fn describe_applied(_plan: &Plan) -> String {
    String::new()
}
