use std::path::Path;

use anki::collection::Collection;
use anki::collection::CollectionBuilder;
use anki::error::AnkiError;
use anki::error::DbErrorKind;

use crate::paths;

/// Opening the collection can fail because Anki desktop already has it open
/// (a locked sqlite database); that case gets its own variant so callers can
/// show a clean message instead of rslib's raw sqlite error.
#[derive(Debug)]
pub enum OpenError {
    Locked,
    Other(AnkiError),
}

/// Open a collection file the same way Anki desktop does. rslib has no
/// separate read-only mode, and always maintains undo history and mod-time
/// bookkeeping, so we always go through this rather than touching sqlite
/// directly.
pub fn open_collection(collection_path: &Path) -> Result<Collection, OpenError> {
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
