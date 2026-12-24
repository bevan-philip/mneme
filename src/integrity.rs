use anki::collection::Collection;
use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use rusqlite::ErrorCode;

/// The faults SQLite finds in the collection; empty when it's healthy.
///
/// Not `quick_check`, which Anki's Check Database starts with: that doesn't
/// compare indexes with their tables.
pub fn check(col: &Collection) -> Result<Vec<String>> {
    match integrity_check(col) {
        Ok(report) if report == ["ok"] => Ok(Vec::new()),
        Ok(report) => Ok(report),
        // Bad enough damage stops the check itself.
        Err(err)
            if matches!(
                err.sqlite_error_code(),
                Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase)
            ) =>
        {
            Ok(vec![err.to_string()])
        }
        Err(err) => Err(err).context("failed to check the collection's integrity"),
    }
}

fn integrity_check(col: &Collection) -> rusqlite::Result<Vec<String>> {
    col.storage
        .db()
        .prepare("PRAGMA integrity_check")?
        .query_map([], |row| row.get(0))?
        .collect()
}

/// `damage` for the user, with how to fix it: Check Database rebuilds every
/// index (`damaged_indexes_are_found_and_check_database_repairs_them`).
pub fn describe(damage: &[String]) -> String {
    const SHOWN: usize = 5;
    let mut out = String::new();
    for fault in damage.iter().take(SHOWN) {
        out.push_str(&format!("  {fault}\n"));
    }
    if damage.len() > SHOWN {
        out.push_str(&format!("  ({} more)\n", damage.len() - SHOWN));
    }
    out.push_str(
        "Run Tools > Check Database in Anki desktop to repair it, or restore a backup if that fails",
    );
    out
}

/// Run `write` on a collection that is healthy beforehand, and check it again
/// afterwards, so damage is noticed by the command that met or caused it.
/// The second check runs even if `write` fails, since it may have written
/// something first.
pub fn guard_writes(
    col: &mut Collection,
    write: impl FnOnce(&mut Collection) -> Result<()>,
) -> Result<()> {
    let damage = check(col)?;
    if !damage.is_empty() {
        bail!(
            "the collection is damaged, so nothing was changed:\n{}",
            describe(&damage)
        );
    }
    let result = write(col);
    let damage = check(col)?;
    if damage.is_empty() {
        return result;
    }
    if let Err(err) = result {
        eprintln!("error: {err:#}");
    }
    bail!(
        "the collection was healthy before this command, but is damaged now:\n{}",
        describe(&damage)
    );
}

#[cfg(test)]
pub mod tests {
    use anki::collection::CollectionBuilder;
    use anki::services::CollectionService;

    use super::*;

    fn col_with_note() -> Collection {
        let mut col = CollectionBuilder::default().build().unwrap();
        add_note(&mut col).unwrap();
        col
    }

    fn add_note(col: &mut Collection) -> Result<()> {
        let fields = [("Front".into(), "q".into()), ("Back".into(), "a".into())];
        crate::cards::add(col, "Basic", "Default", &fields, &[], Default::default())?;
        Ok(())
    }

    /// Leave `ix_cards_usn` stale, as in issue #22, by hiding it from SQLite
    /// while the cards it covers change.
    pub fn damage_index(col: &Collection) {
        col.storage
            .db()
            .execute_batch(
                "PRAGMA writable_schema = ON;
                 CREATE TEMP TABLE hidden AS
                     SELECT * FROM main.sqlite_schema WHERE name = 'ix_cards_usn';
                 DELETE FROM main.sqlite_schema WHERE name = 'ix_cards_usn';
                 PRAGMA writable_schema = RESET;
                 UPDATE cards SET usn = usn + 100;
                 PRAGMA writable_schema = ON;
                 INSERT INTO main.sqlite_schema SELECT * FROM hidden;
                 PRAGMA writable_schema = RESET;
                 DROP TABLE hidden;",
            )
            .unwrap();
    }

    #[test]
    fn damaged_indexes_are_found_and_check_database_repairs_them() {
        let mut col = col_with_note();
        assert!(check(&col).unwrap().is_empty());

        damage_index(&col);
        let quick: String = col
            .storage
            .db()
            .query_row("PRAGMA quick_check", [], |row| row.get(0))
            .unwrap();
        assert_eq!(quick, "ok");
        let damage = check(&col).unwrap();
        assert_eq!(damage, ["row 1 missing from index ix_cards_usn"]);

        let _ = CollectionService::check_database(&mut col).unwrap();
        assert!(check(&col).unwrap().is_empty());
    }

    #[test]
    fn refuses_to_write_to_a_damaged_collection() {
        let mut col = col_with_note();
        damage_index(&col);
        let err = guard_writes(&mut col, |_| panic!("wrote to it")).unwrap_err();
        assert!(err.to_string().contains("nothing was changed"));
    }

    #[test]
    fn reports_damage_done_by_a_write_even_if_it_failed() {
        for fail in [false, true] {
            let err = guard_writes(&mut col_with_note(), |col| {
                damage_index(col);
                anyhow::ensure!(!fail, "write failed");
                Ok(())
            })
            .unwrap_err();
            assert!(err.to_string().contains("damaged now"));
        }
    }

    #[test]
    fn passes_a_healthy_writes_result_through() {
        let mut col = col_with_note();
        guard_writes(&mut col, add_note).unwrap();
        let err = guard_writes(&mut col, |_| bail!("write failed")).unwrap_err();
        assert_eq!(err.to_string(), "write failed");
    }
}
