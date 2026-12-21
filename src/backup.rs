use std::path::Path;
use std::path::PathBuf;

use anki::collection::Collection;
use anki::timestamp::TimestampSecs;
use anyhow::Context;
use anyhow::Result;

use crate::paths;

/// A directory unique to this exact collection file, since rslib's own
/// backup thinning treats every file in the directory it's given as one
/// collection's retention history: sharing a directory across collections
/// (different profiles, or same-named profiles under different
/// `--anki2-root`s) would let backing up one collection prune another's
/// recovery points. Named from a lossless fingerprint of the full,
/// lexically-absolute collection path; the profile-name suffix is only for
/// browsability; it doesn't need to be collision-resistant itself.
fn backup_root(collection_path: &Path) -> Result<PathBuf> {
    let base = dirs::cache_dir().context("could not determine the platform cache directory")?;
    let absolute = std::path::absolute(collection_path)
        .with_context(|| format!("failed to resolve {}", collection_path.display()))?;
    let label = collection_path
        .parent()
        .and_then(Path::file_name)
        .map(|name| name.to_string_lossy())
        .unwrap_or_default();
    // The fingerprint alone already carries the identity, so bound the
    // label well under typical filesystem per-component name limits (e.g.
    // ext4's 255 bytes) even for a pathologically long profile name.
    let label = paths::truncate_label(&label, 64);
    let namespace = format!("{}-{label}", paths::fingerprint(&absolute));
    Ok(base.join("mneme-anki").join("backups").join(namespace))
}

/// Back up the (already open) collection through rslib's own backup
/// machinery, rather than copying the live `.anki2` file: rslib checkpoints
/// the WAL before reading, so the snapshot reflects committed state instead
/// of a possibly half-written file, and it thins old `.colpkg` backups.
/// Callers should do this before any mutating command runs.
pub fn backup_collection(col: &mut Collection, collection_path: &Path) -> Result<PathBuf> {
    let dir = backup_root(collection_path)?;
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("failed to create backup directory {}", dir.display()))?;
    backup_into(col, dir, TimestampSecs::now())
}

fn backup_into(col: &mut Collection, dir: PathBuf, now: TimestampSecs) -> Result<PathBuf> {
    // rslib's collection/backup.rs uses local seconds and File::create,
    // which truncates on collision. The open collection's exclusive lock
    // serializes mneme writers through the backup thread's join.
    let local = now.datetime(now.local_utc_offset()?)?;
    let target = dir.join(local.format("backup-%Y-%m-%d-%H.%M.%S.colpkg").to_string());
    anyhow::ensure!(
        !target.try_exists()?,
        "backup {} already exists; retry in a second",
        target.display()
    );
    col.maybe_backup(dir.clone(), true)
        .context("failed to back up collection")?
        .context("rslib declined to back up an unchanged collection")?
        .join()
        .map_err(|_| anyhow::anyhow!("backup thread panicked"))?
        .context("failed to back up collection")?;
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use anki::collection::CollectionBuilder;

    use super::*;

    #[test]
    fn refuses_to_replace_a_backup_from_the_same_second() {
        let dir = tempfile::tempdir().unwrap();
        let mut col = CollectionBuilder::new(dir.path().join("collection.anki2"))
            .build()
            .unwrap();
        let now = TimestampSecs(1_700_000_000);
        let local = now.datetime(now.local_utc_offset().unwrap()).unwrap();
        let name = format!("backup-{}.colpkg", local.format("%Y-%m-%d-%H.%M.%S"));
        let existing = dir.path().join(name);
        std::fs::write(&existing, b"previous backup").unwrap();

        let err = backup_into(&mut col, dir.path().to_owned(), now).unwrap_err();
        assert!(err.to_string().contains("already exists"));
        assert_eq!(std::fs::read(existing).unwrap(), b"previous backup");
    }
}
