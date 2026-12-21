use std::fs;
use std::path::Path;
use std::path::PathBuf;

use anki::collection::Collection;
use anki::media::MediaManager;
use anki::services::CardRenderingService as _;
use anki::services::MediaService;
use anki_proto::generic;
use anki_proto::media::CheckMediaResponse;
use anki_proto::media::TrashMediaFilesRequest;
use anyhow::Context;
use anyhow::Result;

/// The editor's image extensions (`imageSuffixes` in
/// `ts/routes/editor/rich-text-input/data-transfer.ts`).
const IMAGE_EXTENSIONS: &[&str] = &["jpg", "jpeg", "png", "gif", "svg", "webp", "ico", "avif"];

/// The editor's audio and video extensions (`audioSuffixes`, same file).
const AUDIO_EXTENSIONS: &[&str] = &[
    "3gp", "aac", "avi", "flac", "flv", "m4a", "mkv", "mov", "mp3", "mp4", "mpeg", "mpg", "oga",
    "ogg", "ogv", "ogx", "opus", "spx", "swf", "wav", "webm",
];

/// Read a file to add to the media folder: its name, which is all desktop
/// keeps of the path, and its bytes.
fn read_file(path: &Path) -> Result<(String, Vec<u8>)> {
    let name = path
        .file_name()
        .with_context(|| format!("{} has no file name", path.display()))?
        .to_str()
        .with_context(|| format!("{}: file name isn't valid UTF-8", path.display()))?
        .to_string();
    let data = std::fs::read(path).with_context(|| format!("failed to read {}", path.display()))?;
    Ok((name, data))
}

/// Validate and snapshot a batch before writing any of it. Stage bytes on
/// disk so memory scales with the largest individual attachment.
pub fn add_files(col: &mut Collection, paths: &[PathBuf]) -> Result<Vec<(String, String)>> {
    let mut add = |name: &str, data: &[u8]| -> Result<_> {
        let stored = add_file(col, name, data)?;
        let reference = field_reference(col, &stored)?;
        Ok((stored, reference))
    };
    if let [path] = paths {
        let (name, data) = read_file(path)?;
        return Ok(vec![add(&name, &data)?]);
    }

    // Normalization is private and can even leave an empty filename. Use
    // the real writer against a disposable media folder and database.
    // https://github.com/ankitects/anki/blob/90581f54fce86ecf869154df404fcfe4fda46e4c/rslib/src/media/files.rs#L165-L182
    let mut builder = tempfile::Builder::new();
    builder.prefix("mneme-media-");
    #[cfg(unix)]
    builder.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700));
    let staging = builder.tempdir()?;
    let folder = staging.path().join("media");
    let scratch = MediaManager::new(&folder, ":memory:")?;
    let mut entries = Vec::with_capacity(paths.len());
    for (index, path) in paths.iter().enumerate() {
        let (name, data) = read_file(path)?;
        let stored = scratch
            .add_file(&name, &data)
            .with_context(|| format!("invalid media input {}", path.display()))?;
        // Keep snapshots separate even when names normalize identically.
        // Only the real collection should decide which name wins a collision.
        let snapshot = staging.path().join(index.to_string());
        fs::rename(folder.join(stored.as_ref()), &snapshot)?;
        entries.push((name, snapshot));
    }
    entries
        .into_iter()
        .map(|(name, snapshot)| add(&name, &fs::read(snapshot)?))
        .collect()
}

/// Add `data` to the media folder as `name`, returning the name it was
/// stored under: rslib's `add_file`, which desktop's editor uses. It
/// normalizes the name, reuses an identical file already there, and renames
/// (appending a hash) if a different file has the name.
pub fn add_file(col: &mut Collection, name: &str, data: &[u8]) -> Result<String> {
    Ok(col.media()?.add_file(name, data)?.into_owned())
}

/// What desktop's editor stores in a field for the media file `name`: its
/// link (`editor_link`), with the `<img src>` percent-encoding undone the
/// way `NoteEditor.svelte` undoes it before saving, through rslib's
/// `decode_iri_paths`. Media check and rendering expect the stored name.
pub fn field_reference(col: &mut Collection, name: &str) -> Result<String> {
    let link = editor_link(name);
    Ok(col.decode_iri_paths(generic::String { val: link })?.val)
}

/// What desktop's editor inserts into a field for the media file `name`
/// (`filenameToLink` in `data-transfer.ts`): an `<img>` for images, a
/// `[sound:]` tag for audio and video, and the bare name otherwise.
fn editor_link(name: &str) -> String {
    // Like the editor, the extension is after the last dot, or the whole
    // name if there is none.
    let ext = name.rsplit('.').next().unwrap_or(name).to_lowercase();
    if IMAGE_EXTENSIONS.contains(&ext.as_str()) {
        format!("<img src=\"{}\">", encode_uri(name))
    } else if AUDIO_EXTENSIONS.contains(&ext.as_str()) {
        let escaped = name
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        format!("[sound:{escaped}]")
    } else {
        name.to_string()
    }
}

/// JavaScript's `encodeURI`: percent-encode the UTF-8 bytes of everything
/// but letters, digits and `;,/?:@&=+$-_.!~*'()#`.
fn encode_uri(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b";,/?:@&=+$-_.!~*'()#".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Check the media folder against the notes that use it: rslib's
/// `check_media`, the service call behind desktop's Check Media, including
/// the report it shows.
pub fn check(col: &mut Collection) -> Result<CheckMediaResponse> {
    Ok(col.check_media()?)
}

/// Desktop's Check Media report, then the notes that use missing files
/// (which desktop only offers to tag), so they can be found with `nid:`.
pub fn describe_check(response: &CheckMediaResponse) -> String {
    let mut out = response.report.trim_end().to_string();
    out.push('\n');
    if !response.missing_media_notes.is_empty() {
        let ids: Vec<String> = response
            .missing_media_notes
            .iter()
            .map(ToString::to_string)
            .collect();
        out.push_str(&format!("\nnotes using missing files: {}\n", ids.join(" ")));
    }
    out
}

/// Move `files` to the media trash, as Check Media's Delete Unused does.
pub fn trash(col: &mut Collection, files: &[String]) -> Result<()> {
    col.trash_media_files(TrashMediaFilesRequest {
        fnames: files.to_vec(),
    })?;
    Ok(())
}

/// Put back every file in the media trash, as Check Media's Restore
/// Deleted does.
pub fn restore_trash(col: &mut Collection) -> Result<()> {
    MediaService::restore_trash(col)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use anki::collection::CollectionBuilder;

    use super::*;

    #[test]
    fn links_media_the_way_the_editor_does() {
        assert_eq!(editor_link("cat.JPG"), r#"<img src="cat.JPG">"#);
        assert_eq!(
            editor_link("my cat & \u{e9}.png"),
            r#"<img src="my%20cat%20&%20%C3%A9.png">"#
        );
        assert_eq!(
            editor_link("a<b> & c.mp3"),
            "[sound:a&lt;b&gt; &amp; c.mp3]"
        );
        assert_eq!(editor_link("clip.webm"), "[sound:clip.webm]");
        assert_eq!(editor_link("notes.pdf"), "notes.pdf");
        assert_eq!(editor_link("png"), r#"<img src="png">"#);
    }

    #[test]
    fn adds_files_reusing_identical_ones_and_renaming_clashes() {
        let dir = tempfile::tempdir().unwrap();
        let mut col = CollectionBuilder::new(dir.path().join("collection.anki2"))
            .with_desktop_media_paths()
            .build()
            .unwrap();
        let media = dir.path().join("collection.media");

        assert_eq!(add_file(&mut col, "cat.png", b"one").unwrap(), "cat.png");
        assert_eq!(add_file(&mut col, "cat.png", b"one").unwrap(), "cat.png");
        let renamed = add_file(&mut col, "cat.png", b"two").unwrap();
        assert_ne!(renamed, "cat.png");
        assert!(
            renamed.starts_with("cat-") && renamed.ends_with(".png"),
            "{renamed}"
        );

        assert_eq!(std::fs::read(media.join("cat.png")).unwrap(), b"one");
        assert_eq!(std::fs::read(media.join(&renamed)).unwrap(), b"two");
        // Stored with the name decoded, as the editor saves it.
        assert_eq!(
            field_reference(&mut col, "my cat & \u{e9}.png").unwrap(),
            "<img src=\"my cat & \u{e9}.png\">"
        );
    }

    #[test]
    fn checks_trashes_and_restores_media_like_desktop() {
        let dir = tempfile::tempdir().unwrap();
        let mut col = CollectionBuilder::new(dir.path().join("collection.anki2"))
            .with_desktop_media_paths()
            .build()
            .unwrap();
        let media = dir.path().join("collection.media");
        col.get_or_create_normal_deck("Default").unwrap();
        add_file(&mut col, "used.png", b"used").unwrap();
        add_file(&mut col, "unused.png", b"unused").unwrap();
        let fields = vec![
            (
                "Front".to_string(),
                r#"<img src="used.png"><img src="missing.png">"#.to_string(),
            ),
            ("Back".to_string(), "back".to_string()),
        ];
        let nid = crate::cards::add(
            &mut col,
            "Basic",
            "Default",
            &fields,
            &[],
            Default::default(),
        )
        .unwrap()
        .note_id;

        let report = check(&mut col).unwrap();
        assert_eq!(report.unused, vec!["unused.png".to_string()]);
        assert_eq!(report.missing, vec!["missing.png".to_string()]);
        assert_eq!(report.missing_media_notes, vec![nid]);
        let described = describe_check(&report);
        assert!(described.contains("Missing: missing.png"), "{described}");
        assert!(described.contains("Unused: unused.png"), "{described}");
        assert!(described.ends_with(&format!("\nnotes using missing files: {nid}\n")));

        trash(&mut col, &report.unused).unwrap();
        assert!(!media.join("unused.png").exists());
        let report = check(&mut col).unwrap();
        assert!(report.unused.is_empty());
        assert!(report.have_trash);

        restore_trash(&mut col).unwrap();
        assert_eq!(std::fs::read(media.join("unused.png")).unwrap(), b"unused");
        assert!(media.join("used.png").exists());
    }

    #[test]
    fn missing_input_leaves_the_entire_media_batch_unwritten() {
        let dir = tempfile::tempdir().unwrap();
        let mut col = crate::store::open_collection(&dir.path().join("collection.anki2")).unwrap();
        let paths = [dir.path().join("cat.png"), dir.path().join("dog.png")];
        std::fs::write(&paths[0], b"cat").unwrap();
        assert!(add_files(&mut col, &paths).is_err());
        let media = dir.path().join("collection.media");
        assert!(!media.join("cat.png").exists());

        std::fs::write(&paths[1], b"puppy").unwrap();
        let added = add_files(&mut col, &paths).unwrap();
        assert_eq!(added[0].0, "cat.png");
        assert_eq!(added[1].0, "dog.png");
        assert_eq!(std::fs::read(media.join("cat.png")).unwrap(), b"cat");
        assert_eq!(std::fs::read(media.join("dog.png")).unwrap(), b"puppy");
    }

    #[test]
    fn invalid_normalized_name_leaves_the_entire_media_batch_unwritten() {
        let dir = tempfile::tempdir().unwrap();
        let mut col = crate::store::open_collection(&dir.path().join("collection.anki2")).unwrap();
        let paths = [dir.path().join("cat.png"), dir.path().join("[]")];
        for path in &paths {
            fs::write(path, b"content").unwrap();
        }
        let err = add_files(&mut col, &paths).unwrap_err();
        assert!(err.to_string().contains("[]"));
        assert!(!dir.path().join("collection.media/cat.png").exists());
        assert!(!dir.path().join("collection.media.db2").exists());
    }

    #[test]
    fn batch_keeps_distinct_bytes_when_names_normalize_identically() {
        let dir = tempfile::tempdir().unwrap();
        let mut col = crate::store::open_collection(&dir.path().join("collection.anki2")).unwrap();
        let paths = [dir.path().join("cat.png"), dir.path().join("[cat].png")];
        fs::write(&paths[0], b"one").unwrap();
        fs::write(&paths[1], b"two").unwrap();
        let added = add_files(&mut col, &paths).unwrap();
        let media = dir.path().join("collection.media");
        assert_eq!(added[0].0, "cat.png");
        assert_eq!(fs::read(media.join(&added[0].0)).unwrap(), b"one");
        assert_eq!(fs::read(media.join(&added[1].0)).unwrap(), b"two");
    }

    #[test]
    fn reads_a_files_name_and_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sound.mp3");
        std::fs::write(&path, b"data").unwrap();
        assert_eq!(
            read_file(&path).unwrap(),
            ("sound.mp3".to_string(), b"data".to_vec())
        );
        assert!(read_file(&dir.path().join("missing.mp3")).is_err());
    }
}
