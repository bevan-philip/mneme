use std::path::Path;

use anki::collection::Collection;
use anki_proto::media::CheckMediaResponse;
use anyhow::Result;

/// Read a file to add to the media folder: its name, and its bytes.
pub fn read_file(path: &Path) -> Result<(String, Vec<u8>)> {
    Ok((path.display().to_string(), Vec::new()))
}

/// Add `data` to the media folder as `name`, returning the name it was
/// stored under.
pub fn add_file(_col: &mut Collection, name: &str, _data: &[u8]) -> Result<String> {
    Ok(name.to_string())
}

/// What to put in a note field to use the media file `name`.
pub fn field_reference(name: &str) -> String {
    name.to_string()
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
