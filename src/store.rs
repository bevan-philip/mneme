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
mod tests {
    use super::*;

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
