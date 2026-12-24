use std::path::Path;
use std::path::PathBuf;

use anki::collection::Collection;
use anki::collection::CollectionBuilder;
use anki::error::AnkiError;
use anki::error::DbErrorKind;

use crate::paths;

/// Opening the collection can fail because Anki desktop already has it open
/// (a locked sqlite database, or one with a WAL: see `leftover_wal`); those
/// cases get their own variants so callers can show a clean message instead of
/// rslib's raw sqlite error.
#[derive(Debug)]
pub enum OpenError {
    Locked,
    LeftoverWal(PathBuf),
    Other(AnkiError),
}

/// The collection's write-ahead log, if there is one. SQLite creates it on
/// opening the collection and deletes it on a clean close, so it means Anki
/// is running, or that whatever last used the collection was killed.
///
/// Anki's lock can't settle which on Unix: Anki loses it at its first
/// automatic backup (see `backup::snapshot`). Opening the collection then
/// would succeed, and corrupt it, so this has to be checked beforehand.
/// Windows locks belong to the file handle and survive, so there the lock is
/// enough, and SQLite can safely recover a WAL nobody holds.
fn leftover_wal(collection_path: &Path) -> Option<PathBuf> {
    if cfg!(not(unix)) {
        return None;
    }
    // SQLite keeps the WAL beside the real file, not beside a symlink to it.
    let mut wal = collection_path.canonicalize().ok()?.into_os_string();
    wal.push("-wal");
    let wal = PathBuf::from(wal);
    wal.exists().then_some(wal)
}

/// Open a collection file the same way Anki desktop does. rslib has no
/// separate read-only mode, and always maintains undo history and mod-time
/// bookkeeping, so we always go through this rather than touching sqlite
/// directly.
pub fn open_collection(collection_path: &Path) -> Result<Collection, OpenError> {
    if let Some(wal) = leftover_wal(collection_path) {
        return Err(OpenError::LeftoverWal(wal));
    }
    // Desktop's media_paths_from_col_path() returns .media.db2. Collection.reopen()
    // passes it to the backend, which calls set_media_paths() directly.
    // https://github.com/ankitects/anki/blob/90581f54fce86ecf869154df404fcfe4fda46e4c/pylib/anki/media.py#L23-L26
    // https://github.com/ankitects/anki/blob/90581f54fce86ecf869154df404fcfe4fda46e4c/pylib/anki/collection.py#L292-L304
    // https://github.com/ankitects/anki/blob/90581f54fce86ecf869154df404fcfe4fda46e4c/rslib/src/backend/collection.rs#L17-L25
    // with_desktop_media_paths() uses .mdb instead. A separate sync history
    // can replay stale server files over pending local changes.
    // https://github.com/ankitects/anki/blob/90581f54fce86ecf869154df404fcfe4fda46e4c/rslib/src/collection/mod.rs#L92-L101
    let media_folder = paths::media_folder(collection_path);
    std::fs::create_dir_all(&media_folder).map_err(|err| OpenError::Other(err.into()))?;
    CollectionBuilder::new(collection_path)
        .set_media_paths(media_folder, collection_path.with_extension("media.db2"))
        .build()
        .map_err(|err| match &err {
            AnkiError::DbError { source } if source.kind == DbErrorKind::Locked => {
                OpenError::Locked
            }
            _ => OpenError::Other(err),
        })
}

#[cfg(test)]
pub mod tests {
    use std::io::Write;
    use std::process::Command;
    use std::process::Stdio;

    use super::*;

    /// Whether another process can open the collection. It has to be another
    /// process: POSIX locks never conflict within one, and SQLite hides that
    /// by tracking its own connections.
    pub fn another_process_can_open(collection_path: &Path) -> bool {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "store::tests::open_from_stdin",
                "--ignored",
                "--nocapture",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        writeln!(stdin, "{}", collection_path.display()).unwrap();
        drop(stdin);
        let output = String::from_utf8(child.wait_with_output().unwrap().stdout).unwrap();
        match (output.contains("<opened>"), output.contains("<locked>")) {
            (true, false) => true,
            (false, true) => false,
            _ => panic!("unexpected child output: {output}"),
        }
    }

    #[test]
    #[ignore = "launched in a child process by another_process_can_open"]
    fn open_from_stdin() {
        let mut path = String::new();
        std::io::stdin().read_line(&mut path).unwrap();
        if path.is_empty() {
            return;
        }
        match CollectionBuilder::new(path.trim_end()).build() {
            Ok(_) => println!("<opened>"),
            Err(AnkiError::DbError { source }) if source.kind == DbErrorKind::Locked => {
                println!("<locked>")
            }
            Err(err) => panic!("{err:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn refuses_a_collection_anki_has_open_but_no_longer_locks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("collection.anki2");
        let mut anki = CollectionBuilder::new(&path).build().unwrap();
        assert!(!another_process_can_open(&path));
        anki.maybe_backup(dir.path().to_owned(), true)
            .unwrap()
            .unwrap()
            .join()
            .unwrap()
            .unwrap();

        let link = dir.path().join("link.anki2");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        for path in [&path, &link] {
            assert!(matches!(
                open_collection(path),
                Err(OpenError::LeftoverWal(_))
            ));
        }
        // If this fails, rslib keeps its lock now, and `leftover_wal` and
        // `backup::snapshot` may no longer be needed.
        assert!(another_process_can_open(&path));

        drop(anki);
        assert!(open_collection(&path).is_ok());
        assert!(open_collection(&path).is_ok());
    }

    #[test]
    fn blocked_media_folder_returns_an_error() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("collection.media"), b"not a folder").unwrap();
        assert!(matches!(
            open_collection(&dir.path().join("collection.anki2")),
            Err(OpenError::Other(_))
        ));
    }
}
