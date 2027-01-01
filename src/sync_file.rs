use std::fs;
use std::io::Write;
use std::path::Path;

use anki::collection::Collection;
use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use tempfile::NamedTempFile;

use crate::cards::AddOptions;
use crate::sync;
use crate::sync::SyncOutcome;

pub(crate) fn read_input(input: &Path) -> Result<(Vec<u8>, String, Vec<sync::SyncNote>)> {
    let bytes = fs::read(input).with_context(|| format!("failed to read {}", input.display()))?;
    let text = crate::decode_preserving_lines(&bytes)
        .with_context(|| format!("failed to decode {}", input.display()))?;
    // encoding_rs_io may replace malformed UTF-16 with U+FFFD. Don't import
    // the replacement characters, even when the file doesn't need new IDs.
    if matches!(bytes.as_slice(), [0xff, 0xfe, ..] | [0xfe, 0xff, ..]) {
        ensure!(
            encode_like(&bytes, &text) == bytes,
            "malformed UTF-16 in {}",
            input.display()
        );
    }
    let notes = sync::parse_sync_file(&text)?;
    Ok((bytes, text, notes))
}

/// Check write-back before modifying Anki. Persist IDs before printing anything:
/// even a broken stdout pipe shouldn't leave an apparently unsynced file.
pub fn run(
    col: &mut Collection,
    input: &Path,
    create_decks: bool,
    write_ids: bool,
    options: AddOptions,
) -> Result<Vec<SyncOutcome>> {
    let (bytes, text, notes) = read_input(input)?;
    if !write_ids || notes.iter().all(|note| note.note_id.is_some()) {
        return sync::sync(col, &notes, create_decks, options);
    }

    // Follow a symlink instead of replacing it. Use the same directory so
    // persist can atomically replace the original, even on another volume.
    let path = input.canonicalize()?;
    let temp = prepare(&path).with_context(|| {
        format!(
            "cannot write ids to {} (use --no-write-ids to opt out)",
            input.display()
        )
    })?;

    let outcomes = sync::sync(col, &notes, create_decks, options)?;
    if outcomes
        .iter()
        .any(|outcome| matches!(outcome, SyncOutcome::Added { .. }))
    {
        let written = sync::write_note_ids(&text, &notes, &outcomes);
        replace(temp, &path, &bytes, &written).with_context(|| {
            // File replacement and SQLite commits can't be a single transaction.
            let mut message = format!(
                "Anki was updated but {} was not. Insert these IDs before retrying to avoid duplicates:",
                input.display()
            );
            for (i, outcome) in outcomes.iter().enumerate() {
                if let SyncOutcome::Added { note_id, .. } = outcome {
                    message.push_str(&format!("\nnote {}: # nid: {note_id}", i + 1));
                }
            }
            message
        })?;
    }
    Ok(outcomes)
}

// Atomic replacement updates one directory entry, leaving any hard-linked
// aliases without IDs. Refuse before adding notes and recheck before commit.
fn check_write_back(path: &Path) -> Result<fs::Permissions> {
    let file = fs::OpenOptions::new().write(true).open(path)?;
    let metadata = file.metadata()?;
    ensure!(metadata.is_file(), "not a regular file");
    let permissions = metadata.permissions();
    ensure!(!permissions.readonly(), "file is read-only");
    #[cfg(unix)]
    let links = std::os::unix::fs::MetadataExt::nlink(&metadata);
    #[cfg(windows)]
    let links = winapi_util::file::information(&file)?.number_of_links();
    #[cfg(any(unix, windows))]
    ensure!(links == 1, "cannot replace a hard-linked note file");
    Ok(permissions)
}

fn prepare(path: &Path) -> Result<NamedTempFile> {
    let permissions = check_write_back(path)?;
    let temp = NamedTempFile::new_in(path.parent().context("missing parent directory")?)?;
    temp.as_file().set_permissions(permissions)?;
    Ok(temp)
}

fn replace(mut temp: NamedTempFile, path: &Path, original: &[u8], text: &str) -> Result<()> {
    temp.write_all(&encode_like(original, text))?;
    temp.as_file().sync_all()?;
    check_write_back(path)?;
    ensure!(fs::read(path)? == original, "file changed during sync");
    temp.persist(path)?;
    Ok(())
}

/// Match the BOM-aware reader, without rewriting the user's line endings.
fn encode_like(original: &[u8], text: &str) -> Vec<u8> {
    match original {
        [0xff, 0xfe, ..] => std::iter::once(0xfeff)
            .chain(text.encode_utf16())
            .flat_map(u16::to_le_bytes)
            .collect(),
        [0xfe, 0xff, ..] => std::iter::once(0xfeff)
            .chain(text.encode_utf16())
            .flat_map(u16::to_be_bytes)
            .collect(),
        [0xef, 0xbb, 0xbf, ..] => [b"\xef\xbb\xbf", text.as_bytes()].concat(),
        _ => text.as_bytes().to_vec(),
    }
}

#[cfg(test)]
mod tests {
    use anki::collection::CollectionBuilder;

    use super::*;

    const TEXT: &str = "# notetype: Basic\r\n# deck: Default\r\n## Front\r\ncafé\r\n\r\n## Back\r\nx\r\n\r\n---\r\n## Front\ny\n\n## Back\nz";

    #[test]
    fn only_ids_change_on_disk_and_the_second_run_is_a_noop() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.txt");
        for bom in [&b""[..], b"\xef\xbb\xbf", b"\xff\xfe", b"\xfe\xff"] {
            let mut col = CollectionBuilder::default().build().unwrap();
            fs::write(&path, encode_like(bom, TEXT)).unwrap();
            let outcomes = run(&mut col, &path, false, true, Default::default()).unwrap();
            let [
                SyncOutcome::Added { note_id: first, .. },
                SyncOutcome::Added {
                    note_id: second, ..
                },
            ] = outcomes.as_slice()
            else {
                panic!("{outcomes:?}");
            };
            let written = format!("# nid: {first}\r\n{TEXT}")
                .replace("---\r\n", &format!("---\r\n# nid: {second}\r\n"));
            assert_eq!(fs::read(&path).unwrap(), encode_like(bom, &written));
            let outcomes = run(&mut col, &path, false, true, Default::default()).unwrap();
            assert!(
                outcomes
                    .iter()
                    .all(|o| matches!(o, SyncOutcome::Unchanged { .. }))
            );
        }
    }

    #[test]
    fn read_only_input_fails_before_adding_unless_write_back_is_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.txt");
        fs::write(&path, TEXT).unwrap();
        let mut permissions = path.metadata().unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&path, permissions).unwrap();
        let mut col = CollectionBuilder::default().build().unwrap();
        let err = run(&mut col, &path, false, true, Default::default()).unwrap_err();
        assert!(err.to_string().contains("--no-write-ids"));
        assert!(col.search_notes_unordered("").unwrap().is_empty());
        run(&mut col, &path, false, false, Default::default()).unwrap();
        assert_eq!(col.search_notes_unordered("").unwrap().len(), 2);
        assert_eq!(fs::read_to_string(path).unwrap(), TEXT);
    }

    #[test]
    fn hard_links_fail_before_import_only_when_ids_need_writing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.txt");
        let alias = dir.path().join("alias.txt");
        fs::write(&path, TEXT).unwrap();
        fs::hard_link(&path, &alias).unwrap();
        let mut col = CollectionBuilder::default().build().unwrap();
        let err = run(&mut col, &path, false, true, Default::default()).unwrap_err();
        assert!(format!("{err:#}").contains("hard-linked"));
        assert!(col.search_notes_unordered("").unwrap().is_empty());
        assert_eq!(fs::read_to_string(&alias).unwrap(), TEXT);
        run(&mut col, &path, false, false, Default::default()).unwrap();
        assert_eq!(col.search_notes_unordered("").unwrap().len(), 2);
        assert_eq!(fs::read_to_string(path).unwrap(), TEXT);
    }

    #[test]
    fn malformed_utf16_is_not_imported_as_replacement_characters() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.txt");
        let mut bytes = encode_like(b"\xff\xfe", TEXT);
        bytes.extend(0xd800u16.to_le_bytes()); // unpaired surrogate
        fs::write(&path, &bytes).unwrap();
        let mut col = CollectionBuilder::default().build().unwrap();
        assert!(run(&mut col, &path, false, true, Default::default()).is_err());
        assert!(col.search_notes_unordered("").unwrap().is_empty());
        assert_eq!(fs::read(path).unwrap(), bytes);
    }

    #[test]
    fn refuses_to_overwrite_an_edit_made_during_sync() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.txt");
        fs::write(&path, TEXT).unwrap();
        let temp = prepare(&path).unwrap();
        fs::write(&path, "edited").unwrap();
        assert!(replace(temp, &path, TEXT.as_bytes(), "stale").is_err());
        assert_eq!(fs::read_to_string(path).unwrap(), "edited");
    }
}
