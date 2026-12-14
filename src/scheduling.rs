use anki::card::CardId;
use anki::collection::Collection;
use anyhow::Result;

/// Make `cards` due in `days` (Anki's Set Due Date syntax).
pub fn set_due(_col: &mut Collection, _cards: &[CardId], _days: &str) -> Result<()> {
    Ok(())
}

/// Options of the browser's Reset ("Forget") dialog.
#[derive(Debug, Clone, Copy)]
pub struct Forget {
    pub restore_position: bool,
    pub reset_counts: bool,
}

/// Turn `cards` back into new cards.
pub fn forget(_col: &mut Collection, _cards: &[CardId], options: Forget) -> Result<()> {
    let _ = (options.restore_position, options.reset_counts);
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
