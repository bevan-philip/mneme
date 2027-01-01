use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::path::PathBuf;

use anki::collection::Collection;
use anki::collection::CollectionBuilder;
use anyhow::Context;
use anyhow::Result;
use rusqlite::Connection;
use rusqlite::backup::StepResult;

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
/// machinery, which writes a `.colpkg` and thins old ones, working from a
/// `snapshot` so the live collection stays locked.
/// Callers should do this before any mutating command runs.
pub fn backup_collection(col: &Collection, collection_path: &Path) -> Result<Backup> {
    let dir = backup_root(collection_path)?;
    fs::create_dir_all(&dir)
        .with_context(|| format!("failed to create backup directory {}", dir.display()))?;
    let damage = backup_into(col, &dir)?;
    Ok(Backup { dir, damage })
}

/// Copy the collection, page for page, to a new file in `dir` and open that.
///
/// rslib's `maybe_backup` reads the collection file itself. On Unix, closing
/// any descriptor for a file drops all of the process's POSIX locks on it,
/// SQLite's included, so calling it on the live collection lets Anki open
/// and write the same file while we're still using it. That corrupts it.
/// https://sqlite.org/howtocorrupt.html (section 2.2)
/// https://github.com/ankitects/anki/blob/90581f54fce86ecf869154df404fcfe4fda46e4c/rslib/src/collection/backup.rs#L41-L42
pub(crate) fn snapshot(col: &Collection, dir: &Path) -> Result<Collection> {
    let path = dir.join("collection.anki2");
    let mut copy = Connection::open(&path)?;
    let step = rusqlite::backup::Backup::new(col.storage.db(), &mut copy)?.step(-1)?;
    anyhow::ensure!(step == StepResult::Done, "incomplete snapshot: {step:?}");
    drop(copy);
    Ok(CollectionBuilder::new(path).build()?)
}

/// Returns the damage found in what was backed up.
fn backup_into(col: &Collection, dir: &Path) -> Result<Vec<String>> {
    // rslib timestamps filenames to the second. Retry only a publish
    // collision, with a new snapshot (maybe_backup marks its copy backed up).
    retry_collision(
        || backup_once(col, dir),
        || std::thread::sleep(std::time::Duration::from_secs(1)),
    )
}

fn retry_collision<T>(mut attempt: impl FnMut() -> Result<T>, wait: impl FnOnce()) -> Result<T> {
    match attempt() {
        Err(err) if err.is::<Collision>() => {
            wait();
            attempt()
        }
        result => result,
    }
}

#[derive(Debug)]
struct Collision(PathBuf);

impl std::fmt::Display for Collision {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "backup {} already exists", self.0.display())
    }
}

fn backup_once(col: &Collection, dir: &Path) -> Result<Vec<String>> {
    let scratch = tempfile::tempdir_in(dir)?;
    let mut snapshot =
        snapshot(col, scratch.path()).context("failed to snapshot the collection")?;
    let damage = integrity::check(&snapshot)?;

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
    write_backup(&mut snapshot, staging.path())?;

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
    if !damage.is_empty() {
        // Every healthy backup is older than this one, so keep them all.
        return Ok(damage);
    }
    // Only prune after the replacement recovery point is safely in place.
    for obsolete in previous {
        let path = dir.join(obsolete);
        if let Err(err) = fs::remove_file(&path) {
            eprintln!("warning: failed to prune {}: {err}", path.display());
        }
    }
    Ok(damage)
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
            return Err(err.error).context(Collision(target));
        }
        return Err(err.error).with_context(|| format!("failed to publish {}", target.display()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::integrity::tests::damage_index;
    use crate::store::tests::another_process_can_open;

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
        assert!(err.is::<Collision>());
        assert!(err.to_string().contains("already exists"));
        assert_eq!(fs::read(existing).unwrap(), b"previous backup");
    }

    #[test]
    fn retries_only_a_filename_collision_and_only_once() {
        let mut count = 0;
        let attempt = || {
            count += 1;
            if count == 1 {
                return Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists))
                    .context(Collision("prior".into()));
            }
            Ok(42)
        };
        assert_eq!(retry_collision(attempt, || {}).unwrap(), 42);
        assert_eq!(count, 2);
        let mut count = 0;
        let error = retry_collision(
            || -> Result<()> {
                count += 1;
                Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists))
                    .context(Collision("prior".into()))
            },
            || {},
        )
        .unwrap_err();
        assert!(error.is::<Collision>());
        assert_eq!(count, 2);
        assert!(
            retry_collision(|| -> Result<()> { anyhow::bail!("disk full") }, || panic!()).is_err()
        );
    }

    #[test]
    fn a_damaged_collection_is_backed_up_without_pruning_older_backups() {
        let dir = tempfile::tempdir().unwrap();
        let mut col = CollectionBuilder::new(dir.path().join("collection.anki2"))
            .build()
            .unwrap();
        let fields = [("Front".into(), "q".into()), ("Back".into(), "a".into())];
        crate::cards::add(
            &mut col,
            "Basic",
            "Default",
            &fields,
            &[],
            Default::default(),
        )
        .unwrap();
        damage_index(&col);
        let backups = tempfile::tempdir().unwrap();
        // The next test shows a healthy backup prunes the first of these.
        for hour in [12, 13] {
            let name = format!("backup-2020-01-01-{hour}.00.00.colpkg");
            fs::write(backups.path().join(name), b"older").unwrap();
        }

        let damage = backup_into(&col, backups.path()).unwrap();
        assert_eq!(damage, integrity::check(&col).unwrap());
        assert!(!damage.is_empty());
        assert_eq!(fs::read_dir(backups.path()).unwrap().count(), 3);
    }

    #[test]
    fn the_collection_stays_locked_after_a_backup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("collection.anki2");
        let col = CollectionBuilder::new(&path).build().unwrap();
        let backups = tempfile::tempdir().unwrap();
        backup_into(&col, backups.path()).unwrap();
        assert!(!another_process_can_open(&path));
    }

    #[test]
    fn publishes_a_real_package_and_applies_rslib_retention() {
        let dir = tempfile::tempdir().unwrap();
        let col = CollectionBuilder::new(dir.path().join("collection.anki2"))
            .build()
            .unwrap();
        let backups = tempfile::tempdir_in(dir.path()).unwrap();
        let older = backups.path().join("backup-2020-01-01-12.00.00.colpkg");
        let newer = backups.path().join("backup-2020-01-01-13.00.00.colpkg");
        fs::write(&older, b"obsolete").unwrap();
        fs::write(&newer, b"keep").unwrap();

        backup_into(&col, backups.path()).unwrap();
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
