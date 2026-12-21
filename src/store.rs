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
    // rslib's with_desktop_media_paths() uses .mdb, not the .media.db2
    // desktop passes in pylib/anki/media.py. A separate sync history can
    // replay stale server files over pending local changes.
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
