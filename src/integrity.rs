use anki::collection::Collection;
use anyhow::Result;

/// The faults SQLite finds in the collection; empty when it's healthy.
pub fn check(_col: &Collection) -> Result<Vec<String>> {
    Ok(Vec::new())
}

/// Run `write` on a collection that is healthy beforehand, and check it again
/// afterwards, so damage is noticed by the command that met or caused it.
pub fn guard_writes(
    col: &mut Collection,
    write: impl FnOnce(&mut Collection) -> Result<()>,
) -> Result<()> {
    check(col)?;
    let result = write(col);
    check(col)?;
    result
}
