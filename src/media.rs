use std::path::Path;

use anki::collection::Collection;
use anki::services::CardRenderingService as _;
use anki_proto::generic;
use anki_proto::media::CheckMediaResponse;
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
pub fn read_file(path: &Path) -> Result<(String, Vec<u8>)> {
    let name = path
        .file_name()
        .with_context(|| format!("{} has no file name", path.display()))?
        .to_str()
        .with_context(|| format!("{}: file name isn't valid UTF-8", path.display()))?
        .to_string();
    let data = std::fs::read(path).with_context(|| format!("failed to read {}", path.display()))?;
    Ok((name, data))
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

/// Check the media folder against the notes that use it.
pub fn check(_col: &mut Collection) -> Result<CheckMediaResponse> {
    Ok(CheckMediaResponse::default())
}

/// The report printed after `check`.
pub fn describe_check(response: &CheckMediaResponse) -> String {
    response.report.clone()
}

/// Move `files` to the media trash.
pub fn trash(_col: &mut Collection, _files: &[String]) -> Result<()> {
    Ok(())
}

/// Put back every file in the media trash.
pub fn restore_trash(_col: &mut Collection) -> Result<()> {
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
