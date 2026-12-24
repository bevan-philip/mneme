use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::path::PathBuf;

use anki::collection::Collection;
use anyhow::Context;
use anyhow::Result;

use crate::integrity;
use crate::paths;

pub struct Backup {
    /// The directory holding this collection's backups.
    pub dir: PathBuf,
    /// What `integrity::check` found in the backed-up collection.
    pub damage: Vec<String>,
}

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
pub fn backup_collection(col: &mut Collection, collection_path: &Path) -> Result<Backup> {
    let dir = backup_root(collection_path)?;
    fs::create_dir_all(&dir)
        .with_context(|| format!("failed to create backup directory {}", dir.display()))?;
    let damage = integrity::check(col)?;
    backup_into(col, &dir)?;
    Ok(Backup { dir, damage })
}

fn backup_into(col: &mut Collection, dir: &Path) -> Result<()> {
    // The writer picks its own local second and truncates any existing file.
    // Thinning only needs filenames, so let rslib prune empty stand-ins instead.
    // https://github.com/ankitects/anki/blob/90581f54fce86ecf869154df404fcfe4fda46e4c/rslib/src/collection/backup.rs#L84-L111
    // https://github.com/ankitects/anki/blob/90581f54fce86ecf869154df404fcfe4fda46e4c/rslib/src/import_export/package/colpkg/export.rs#L135-L137
    let staging = tempfile::tempdir_in(dir)?;
    let mut previous = HashSet::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if name
            .to_str()
            .is_some_and(|s| s.starts_with("backup-") && s.ends_with(".colpkg"))
            && entry.file_type()?.is_file()
        {
            fs::File::create_new(staging.path().join(&name))?;
            previous.insert(name);
        }
    }
    write_backup(col, staging.path())?;

    let mut written = None;
    for entry in fs::read_dir(staging.path())? {
        let entry = entry?;
        previous.remove(&entry.file_name());
        if entry.metadata()?.len() > 0 {
            anyhow::ensure!(written.is_none(), "rslib wrote multiple backup files");
            written = Some(entry.path());
        }
    }
    publish(&written.context("rslib produced no backup file")?, dir)?;
    // Only prune after the replacement recovery point is safely in place.
    for obsolete in previous {
        let path = dir.join(obsolete);
        if let Err(err) = fs::remove_file(&path) {
            eprintln!("warning: failed to prune {}: {err}", path.display());
        }
    }
    Ok(())
}

fn write_backup(col: &mut Collection, staging: &Path) -> Result<()> {
    col.maybe_backup(staging.to_owned(), true)
        .context("failed to back up collection")?
        .context("rslib declined to back up an unchanged collection")?
        .join()
        .map_err(|_| anyhow::anyhow!("backup thread panicked"))?
        .context("failed to back up collection")
}

fn publish(written: &Path, dir: &Path) -> Result<()> {
    let target = dir.join(written.file_name().context("backup has no filename")?);
    if let Err(err) = tempfile::TempPath::try_from_path(written)?.persist_noclobber(&target) {
        if err.error.kind() == std::io::ErrorKind::AlreadyExists {
            anyhow::bail!(
                "backup {} already exists; retry in a second",
                target.display()
            );
        }
        return Err(err.error).with_context(|| format!("failed to publish {}", target.display()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use anki::collection::CollectionBuilder;

    use super::*;

    #[test]
    fn refuses_a_collision_on_the_name_chosen_by_the_backup_thread() {
        let dir = tempfile::tempdir().unwrap();
        let mut col = CollectionBuilder::new(dir.path().join("collection.anki2"))
            .build()
            .unwrap();
        let staging = tempfile::tempdir_in(dir.path()).unwrap();
        write_backup(&mut col, staging.path()).unwrap();
        let written = fs::read_dir(staging.path())
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
        let existing = dir.path().join(written.file_name());
        fs::write(&existing, b"previous backup").unwrap();

        let err = publish(&written.path(), dir.path()).unwrap_err();
        assert!(err.to_string().contains("already exists"));
        assert_eq!(fs::read(existing).unwrap(), b"previous backup");
    }

    #[test]
    fn publishes_a_real_package_and_applies_rslib_retention() {
        let dir = tempfile::tempdir().unwrap();
        let mut col = CollectionBuilder::new(dir.path().join("collection.anki2"))
            .build()
            .unwrap();
        let backups = tempfile::tempdir_in(dir.path()).unwrap();
        let older = backups.path().join("backup-2020-01-01-12.00.00.colpkg");
        let newer = backups.path().join("backup-2020-01-01-13.00.00.colpkg");
        fs::write(&older, b"obsolete").unwrap();
        fs::write(&newer, b"keep").unwrap();

        backup_into(&mut col, backups.path()).unwrap();
        assert!(!older.exists());
        assert_eq!(fs::read(&newer).unwrap(), b"keep");
        let mut packages = fs::read_dir(backups.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path != &newer);
        assert!(
            fs::read(packages.next().unwrap())
                .unwrap()
                .starts_with(b"PK")
        );
        assert!(packages.next().is_none());
    }
}
