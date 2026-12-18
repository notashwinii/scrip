//! One clipboard image moving between a phone's native side and this process.
//!
//! Android and iOS each hand the bytes over as a file, never as a string: a 50 MiB screenshot
//! does not belong in a JNI or Swift call. The native half writes what the clipboard held into a
//! directory this side names, and this module decides whether the reply is acceptable — an
//! `image/*` type, a plain file inside that directory with the name it was told to use, at most
//! [`MAX_IMAGE_BYTES`] — reads it once and removes the temporary. The other direction writes the
//! file the native side puts on the clipboard; it stays in the app's cache while the clipboard
//! points at it, and the file it replaces is deleted first so at most one copy is ever on disk.
//!
//! Every check is a pure decision on paths and sizes, so it is tested here without a phone.

use std::io::Read;
use std::path::{Path, PathBuf};

use scrip_core::clipboard::{MAX_IMAGE_BYTES, image_extension};
use serde::Deserialize;

/// The longest image a phone's clipboard is read from or written to.
pub const LIMIT: u64 = MAX_IMAGE_BYTES;

/// Whether `mime` names an image (parameters such as `; charset=…` ignored).
pub fn is_image_mime(mime: &str) -> bool {
    mime.split(';')
        .next()
        .is_some_and(|essence| essence.trim().to_ascii_lowercase().starts_with("image/"))
}

/// The file name for image bytes: `id` (32 lowercase hex digits) and the extension matching
/// `mime`.
pub fn name_for(id: &str, mime: &str) -> String {
    format!("{id}.{}", image_extension(mime))
}

/// A fresh 32-digit hex id for one hand-over file: unpredictable, never reused.
pub fn new_id() -> Result<String, String> {
    scrip_core::random_bytes::<16>()
        .map(hex::encode)
        .map_err(|e| format!("no randomness for a clipboard file: {e}"))
}

/// What the phone's clipboard held, as its native half reports it. Only [`Reply::Text`] carries
/// its content; an image's bytes are read from the file it names.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Reply {
    Empty,
    Text {
        text: String,
    },
    Image {
        mime: String,
        path: PathBuf,
        size: u64,
    },
}

/// The directory clipboard images are written into (`clipboard/` inside the app's cache, exposed
/// by Android's clipboard FileProvider).
#[cfg(mobile)]
pub(crate) fn clipboard_dir(app: &tauri::AppHandle) -> Option<PathBuf> {
    use tauri::Manager;
    app.path()
        .app_cache_dir()
        .ok()
        .map(|dir| dir.join("clipboard"))
}

/// Subdirectory where the phone's native half writes images it read from the clipboard, kept
/// separate from [`clipboard_dir`] so sweeping leftover incoming files never invalidates an image
/// this app put on the clipboard itself.
#[cfg(mobile)]
pub(crate) fn read_dir(app: &tauri::AppHandle) -> Option<PathBuf> {
    clipboard_dir(app).map(|dir| dir.join("in"))
}

/// Reads the image the native side wrote for `dir` and removes it (on failure as well as success,
/// whenever the path sits inside `dir`).
///
/// `mime` and `claimed` are what the native half reported; neither is trusted beyond the checks
/// here: the file must sit exactly in `dir`, be named for that type, be a regular file (a symlink
/// is refused, not followed), and hold between one byte and [`MAX_IMAGE_BYTES`].
pub fn read(dir: &Path, mime: &str, path: &Path, claimed: u64) -> Result<Vec<u8>, String> {
    let parent = path
        .parent()
        .ok_or_else(|| "the image has no directory".to_owned())?
        .canonicalize()
        .map_err(|e| format!("cannot find the image's directory: {e}"))?;
    let expected = dir
        .canonicalize()
        .map_err(|e| format!("cannot find the clipboard directory: {e}"))?;
    if parent != expected {
        return Err("the image is not where it was asked to be".to_owned());
    }
    let result = read_in_dir(mime, path, claimed);
    remove_if_regular(path);
    result
}

fn read_in_dir(mime: &str, path: &Path, claimed: u64) -> Result<Vec<u8>, String> {
    if !is_image_mime(mime) {
        return Err("the clipboard holds no image".to_owned());
    }
    if claimed == 0 || claimed > LIMIT {
        return Err(format!(
            "the image is empty or larger than {} MiB",
            LIMIT / (1024 * 1024)
        ));
    }
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| "the image has no name".to_owned())?;
    let extension = image_extension(mime);
    let stem = name
        .strip_suffix(&format!(".{extension}"))
        .ok_or_else(|| "the image does not match its type".to_owned())?;
    if stem.len() != 32 || !stem.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("the image has an unexpected name".to_owned());
    }
    let file = crate::backend::open_regular_file(path).map_err(|e| e.message)?;
    let metadata = file
        .metadata()
        .map_err(|e| format!("cannot read the image: {e}"))?;
    if metadata.len() == 0 || metadata.len() > LIMIT {
        return Err(format!(
            "the image is empty or larger than {} MiB",
            LIMIT / (1024 * 1024)
        ));
    }
    let mut bytes = Vec::new();
    let mut reader = file.take(LIMIT + 1);
    reader
        .read_to_end(&mut bytes)
        .map_err(|e| format!("cannot read the image: {e}"))?;
    if bytes.is_empty() || u64::try_from(bytes.len()).unwrap_or(u64::MAX) > LIMIT {
        return Err(format!(
            "the image is empty or larger than {} MiB",
            LIMIT / (1024 * 1024)
        ));
    }
    Ok(bytes)
}

fn remove_if_regular(path: &Path) {
    if path.symlink_metadata().is_ok_and(|meta| meta.is_file()) {
        let _ = std::fs::remove_file(path);
    }
}

/// Writes `bytes` as an image in `dir` for the native side to put on the clipboard, and returns
/// the file's path. Any earlier clipboard image is removed first: the clipboard points at the
/// newest file only.
pub fn write(dir: &Path, mime: &str, bytes: &[u8]) -> Result<PathBuf, String> {
    if !is_image_mime(mime) {
        return Err("only an image can be copied as an image".to_owned());
    }
    if bytes.is_empty() {
        return Err("the image is empty".to_owned());
    }
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > LIMIT {
        return Err(format!(
            "the image is larger than {} MiB",
            LIMIT / (1024 * 1024)
        ));
    }
    std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    sweep(dir);
    let path = dir.join(name_for(&new_id()?, mime));
    std::fs::write(&path, bytes).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    Ok(path)
}

/// Removes whatever regular hand-over files `dir` holds, leaving subdirectories alone. A file
/// that cannot be removed is left alone: it is in the app's cache and the system clears it if
/// space runs out.
pub fn sweep(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if entry.file_type().is_ok_and(|kind| kind.is_file()) {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    // Tests may unwrap; production code may not.
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    const ID: &str = "0123456789abcdef0123456789abcdef";

    fn dir() -> tempfile::TempDir {
        tempfile::tempdir().expect("a temporary directory")
    }

    fn placed(dir: &Path, id: &str, mime: &str, bytes: &[u8]) -> PathBuf {
        let path = dir.join(name_for(id, mime));
        std::fs::write(&path, bytes).expect("the image file");
        path
    }

    #[test]
    fn names_files_for_their_type() {
        assert_eq!(name_for(ID, "image/png"), format!("{ID}.png"));
        assert_eq!(name_for(ID, "image/jpeg"), format!("{ID}.jpg"));
        assert_eq!(name_for(ID, "image/heic"), format!("{ID}.heic"));
        assert_eq!(name_for(ID, "image/x-odd"), format!("{ID}.img"));
    }

    #[test]
    fn new_ids_are_32_lowercase_hex_digits() {
        let id = new_id().expect("an id");
        assert_eq!(id.len(), 32);
        assert!(
            id.bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        );
        assert_ne!(id, new_id().expect("another id"));
    }

    #[test]
    fn reads_an_image_and_removes_it() {
        let dir = dir();
        let path = placed(dir.path(), ID, "image/png", b"png bytes");
        assert_eq!(
            read(dir.path(), "image/png", &path, 9).expect("a valid image"),
            b"png bytes"
        );
        assert!(!path.exists());
    }

    #[test]
    fn refuses_a_type_that_is_not_an_image() {
        let dir = dir();
        let path = placed(dir.path(), ID, "image/png", b"png bytes");
        assert!(read(dir.path(), "application/pdf", &path, 9).is_err());
        assert!(!path.exists());
    }

    #[test]
    fn refuses_an_empty_file_and_a_claim_over_the_cap() {
        let dir = dir();
        let path = dir.path().join(name_for(ID, "image/png"));
        std::fs::write(&path, b"").expect("the empty file");
        assert!(read(dir.path(), "image/png", &path, 0).is_err());
        assert!(!path.exists());

        let path = placed(dir.path(), ID, "image/png", b"png bytes");
        assert!(read(dir.path(), "image/png", &path, LIMIT + 1).is_err());
        assert!(!path.exists());
    }

    #[test]
    fn refuses_a_file_outside_the_directory_it_was_asked_for() {
        let first = dir();
        let other = dir();
        let path = placed(other.path(), ID, "image/png", b"png bytes");
        assert!(read(first.path(), "image/png", &path, 9).is_err());
        assert!(path.exists());
    }

    #[test]
    fn refuses_a_name_that_does_not_match_the_type_or_an_id() {
        let dir = dir();
        let wrong_ext = placed(dir.path(), ID, "image/jpeg", b"jpeg bytes");
        assert!(read(dir.path(), "image/png", &wrong_ext, 10).is_err());
        assert!(!wrong_ext.exists());

        let bad_name = dir.path().join("not-an-id.png");
        std::fs::write(&bad_name, b"png bytes").expect("the image file");
        assert!(read(dir.path(), "image/png", &bad_name, 9).is_err());
        assert!(!bad_name.exists());

        let long_name = dir.path().join(format!("{ID}0.png"));
        std::fs::write(&long_name, b"png bytes").expect("the image file");
        assert!(read(dir.path(), "image/png", &long_name, 9).is_err());
        assert!(!long_name.exists());
    }

    #[cfg(unix)]
    #[test]
    fn refuses_a_symlink_instead_of_following_it() {
        let dir = dir();
        let target = dir.path().join("elsewhere.png");
        std::fs::write(&target, b"png bytes").expect("the target file");
        let link = dir.path().join(name_for(ID, "image/png"));
        std::os::unix::fs::symlink(&target, &link).expect("a symlink");
        assert!(read(dir.path(), "image/png", &link, 9).is_err());
        assert!(target.exists());
    }

    #[test]
    fn writes_an_image_with_the_right_name_and_bytes() {
        let dir = dir();
        let path = write(&dir.path().join("clipboard"), "image/png", b"png bytes")
            .expect("a written image");
        assert_eq!(path.extension().and_then(|e| e.to_str()), Some("png"));
        assert_eq!(std::fs::read(&path).expect("the file"), b"png bytes");
        let stem = path.file_stem().and_then(|s| s.to_str()).expect("a name");
        assert_eq!(stem.len(), 32);
        assert!(path.parent().is_some_and(|p| p.ends_with("clipboard")));
    }

    #[test]
    fn replaces_the_previous_image_instead_of_collecting_them() {
        let dir = dir();
        let path = dir.path().join("clipboard");
        let first = write(&path, "image/png", b"first").expect("the first image");
        let second = write(&path, "image/jpeg", b"second").expect("the second image");
        assert!(!first.exists());
        assert!(second.exists());
        let names: Vec<String> = std::fs::read_dir(&path)
            .expect("the directory")
            .flatten()
            .filter_map(|entry| entry.file_name().to_str().map(str::to_owned))
            .collect();
        assert_eq!(names.len(), 1);
    }

    #[test]
    fn refuses_to_write_an_empty_or_non_image() {
        let dir = dir();
        let path = dir.path().join("clipboard");
        assert!(write(&path, "image/png", b"").is_err());
        assert!(write(&path, "text/plain", b"hello").is_err());
    }

    #[test]
    fn sweep_removes_stale_files_in_the_handover_directory() {
        let dir = dir();
        let stale = placed(dir.path(), ID, "image/png", b"stale");
        let subdir = dir.path().join("in");
        std::fs::create_dir(&subdir).expect("subdir");
        let nested = subdir.join("keep.png");
        std::fs::write(&nested, b"nested").expect("nested");
        sweep(dir.path());
        assert!(!stale.exists());
        assert!(subdir.is_dir());
        assert!(nested.exists());
    }
}
