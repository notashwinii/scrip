//! The outbox "Send to Scrip" leaves its payload in, drained when the app opens.
//!
//! An App Intent runs in the app (or opens it), but it must return at once rather than wait for
//! the service, so it writes into this directory and lets the app take it. Each entry is a small
//! JSON manifest named for a random id, plus a payload file beside it:
//!
//! ```text
//! {"kind":"text","text":"…"}
//! {"kind":"file","name":"notes.txt","mime":"text/plain","file":"<id>.bin","size":12}
//! ```
//!
//! Nothing in a manifest is trusted: the manifest must be a small regular file with a safe name,
//! its text must fit a shared clip, and a file entry must name a plain file in the same
//! directory whose size fits a shared file. Entries that fail are removed instead of retried
//! forever; entries the app took are removed by the caller once the service handled them. Taking
//! is capped per drain, so a large outbox is worked through a batch at a time.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use scrip_core::files::MAX_FILE_SIZE;
use serde::Deserialize;

use crate::share::{self, MAX_SHARED_TEXT};

/// Longest manifest read; a text entry's own limit is [`MAX_SHARED_TEXT`], and JSON escaping can
/// make a manifest several times its text, so this leaves room for the largest text allowed.
pub const MAX_MANIFEST_BYTES: u64 = 8 * 1024 * 1024;
/// Most entries taken by one drain; the rest wait for the next one.
pub const MAX_PER_DRAIN: usize = share::MAX_SHARED_ENTRIES;

/// What one entry holds, ready to become a shared entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Content {
    Text(String),
    File {
        path: PathBuf,
        name: String,
        size: Option<u64>,
    },
}

/// One outbox entry: its manifest, the payload a file entry names, and what it holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub id: String,
    pub manifest: PathBuf,
    pub payload: Option<PathBuf>,
    pub content: Content,
}

impl Entry {
    /// The shared entry this becomes, through the same plan and route a share takes.
    pub fn shared(&self) -> share::SharedEntry {
        match &self.content {
            Content::Text(text) => share::SharedEntry::Text { text: text.clone() },
            Content::File { path, name, size } => share::SharedEntry::Path {
                path: path.to_string_lossy().into_owned(),
                name: Some(name.clone()),
                size: *size,
            },
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
enum Manifest {
    Text {
        text: String,
    },
    File {
        name: String,
        file: String,
        #[serde(default)]
        mime: Option<String>,
    },
}

/// Reads the entries `dir` holds, in sorted id order, and removes the ones that cannot be used.
/// A missing or unreadable directory is an empty outbox.
pub fn load(dir: &Path) -> Vec<Entry> {
    let Ok(read) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut manifests: Vec<PathBuf> = read
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension().and_then(|e| e.to_str()) == Some("json")
                && path.symlink_metadata().is_ok_and(|meta| meta.is_file())
        })
        .collect();
    manifests.sort();
    let mut entries = Vec::new();
    for manifest in manifests {
        if entries.len() >= MAX_PER_DRAIN {
            break;
        }
        match read_one(dir, &manifest) {
            Ok(Some(entry)) => entries.push(entry),
            Ok(None) => {}
            Err(reason) => {
                tracing::warn!(path = %manifest.display(), reason = %reason, "ignoring an outbox entry");
                remove_manifest_and_payload(dir, &manifest);
            }
        }
    }
    entries
}

/// Whether `dir` holds at least one entry, without reading or removing anything. The app checks
/// this before the clipboard step, so a foreground a shortcut opened for is not also read.
pub fn pending(dir: &Path) -> bool {
    let Ok(read) = std::fs::read_dir(dir) else {
        return false;
    };
    read.flatten().any(|entry| {
        entry.path().extension().and_then(|e| e.to_str()) == Some("json")
            && entry.file_type().is_ok_and(|kind| kind.is_file())
    })
}

/// Removes `entry` once the service handled it.
pub fn remove(entry: &Entry) {
    let _ = std::fs::remove_file(&entry.manifest);
    if let Some(payload) = &entry.payload {
        let _ = std::fs::remove_file(payload);
    }
}

/// Removes leftover `<id>.bin` payloads in `dir` that have no matching `<id>.json` manifest and
/// have sat in the outbox for at least `min_age`.
pub fn sweep_orphans(dir: &Path, min_age: Duration) {
    let Ok(read) = std::fs::read_dir(dir) else {
        return;
    };
    let now = (!min_age.is_zero()).then(SystemTime::now);
    for entry in read.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("bin") {
            continue;
        }
        let Some(id) = path
            .file_stem()
            .and_then(|s| s.to_str())
            .filter(|s| is_hex_id(s))
        else {
            continue;
        };
        let Ok(meta) = path.symlink_metadata() else {
            continue;
        };
        if !meta.is_file() || dir.join(format!("{id}.json")).symlink_metadata().is_ok() {
            continue;
        }
        if let Some(now) = now {
            let old_enough = meta
                .modified()
                .ok()
                .and_then(|modified| now.duration_since(modified).ok())
                .is_some_and(|age| age >= min_age);
            if !old_enough {
                continue;
            }
        }
        let _ = std::fs::remove_file(&path);
    }
}

fn is_hex_id(stem: &str) -> bool {
    stem.len() == 32 && stem.bytes().all(|b| b.is_ascii_hexdigit())
}

fn manifest_id(manifest: &Path) -> Option<&str> {
    manifest
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.strip_suffix(".json"))
        .filter(|stem| is_hex_id(stem))
}

/// Reads at most [`MAX_MANIFEST_BYTES`] from a plain manifest file (never following symlinks).
fn read_bounded_manifest(manifest: &Path) -> Result<Vec<u8>, String> {
    let file = crate::backend::open_regular_file(manifest).map_err(|e| e.message)?;
    let meta = file
        .metadata()
        .map_err(|e| format!("cannot read the manifest: {e}"))?;
    if meta.len() > MAX_MANIFEST_BYTES {
        return Err("the manifest is too large".to_owned());
    }
    let mut bytes = Vec::new();
    file.take(MAX_MANIFEST_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("cannot read the manifest: {e}"))?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_MANIFEST_BYTES {
        return Err("the manifest is too large".to_owned());
    }
    Ok(bytes)
}

/// Reads one manifest; `Ok(None)` when it is not an outbox entry at all.
fn read_one(dir: &Path, manifest: &Path) -> Result<Option<Entry>, String> {
    let id =
        manifest_id(manifest).ok_or_else(|| "the manifest is not named for an entry".to_owned())?;
    let bytes = read_bounded_manifest(manifest)?;
    let manifest_data: Manifest =
        serde_json::from_slice(&bytes).map_err(|e| format!("the manifest is not JSON: {e}"))?;
    let entry = match manifest_data {
        Manifest::Text { text } => {
            if text.trim().is_empty() {
                return Err("the entry holds no text".to_owned());
            }
            if text.len() > MAX_SHARED_TEXT {
                return Err(format!(
                    "the text is longer than {}",
                    scrip_core::files::format_size(MAX_SHARED_TEXT as u64)
                ));
            }
            Entry {
                id: id.to_owned(),
                manifest: manifest.to_path_buf(),
                payload: None,
                content: Content::Text(text),
            }
        }
        Manifest::File { name, file, mime } => {
            let file_name = Path::new(&file);
            if file_name.file_name().and_then(|n| n.to_str()) != Some(file.as_str())
                || file.is_empty()
            {
                return Err("the entry names a file outside its directory".to_owned());
            }
            let path = dir.join(&file);
            let meta = path
                .symlink_metadata()
                .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
            if !meta.is_file() {
                return Err("the entry's file is not a plain file".to_owned());
            }
            if meta.len() > MAX_FILE_SIZE {
                return Err(format!(
                    "the file is larger than {}",
                    scrip_core::files::format_size(MAX_FILE_SIZE)
                ));
            }
            let raw_name = (!name.trim().is_empty()).then_some(name.as_str());
            let name = share::shared_file_name(raw_name, mime.as_deref());
            Entry {
                id: id.to_owned(),
                manifest: manifest.to_path_buf(),
                payload: Some(path.clone()),
                content: Content::File {
                    path,
                    name,
                    size: Some(meta.len()),
                },
            }
        }
    };
    Ok(Some(entry))
}

/// Removes a manifest that could not be used, and the payload it names when that name is safe
/// (or `<id>.bin` if the manifest could not be read within bounds).
fn remove_manifest_and_payload(dir: &Path, manifest: &Path) {
    let named_payload = read_bounded_manifest(manifest)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Manifest>(&bytes).ok())
        .and_then(|parsed| match parsed {
            Manifest::File { file, .. } => Some(file),
            Manifest::Text { .. } => None,
        })
        .filter(|file| {
            !file.is_empty()
                && Path::new(file).file_name().and_then(|n| n.to_str()) == Some(file.as_str())
        })
        .map(|file| dir.join(file));
    let payload = named_payload
        .or_else(|| manifest_id(manifest).map(|id| dir.join(format!("{id}.bin"))))
        .filter(|path| path.symlink_metadata().is_ok_and(|meta| meta.is_file()));
    if let Some(payload) = payload {
        let _ = std::fs::remove_file(payload);
    }
    let _ = std::fs::remove_file(manifest);
}

#[cfg(test)]
mod tests {
    // Tests may unwrap; production code may not.
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    const ID: &str = "0123456789abcdef0123456789abcdef";
    const OTHER: &str = "fedcba9876543210fedcba9876543210";

    fn dir() -> tempfile::TempDir {
        tempfile::tempdir().expect("a temporary directory")
    }

    fn manifest(dir: &Path, id: &str, json: &str) -> PathBuf {
        let path = dir.join(format!("{id}.json"));
        std::fs::write(&path, json).expect("the manifest");
        path
    }

    #[test]
    fn takes_a_text_entry() {
        let dir = dir();
        let path = manifest(
            dir.path(),
            ID,
            r#"{"kind":"text","text":"from a shortcut"}"#,
        );
        let entries = load(dir.path());
        assert_eq!(
            entries,
            vec![Entry {
                id: ID.to_owned(),
                manifest: path,
                payload: None,
                content: Content::Text("from a shortcut".into()),
            }]
        );
    }

    #[test]
    fn takes_a_file_entry_with_its_payload() {
        let dir = dir();
        let payload = dir.path().join(format!("{ID}.bin"));
        std::fs::write(&payload, b"file bytes").expect("the payload");
        let path = manifest(
            dir.path(),
            ID,
            &format!(
                r#"{{"kind":"file","name":"notes.txt","mime":"text/plain","file":"{ID}.bin","size":10}}"#
            ),
        );
        let entries = load(dir.path());
        assert_eq!(
            entries,
            vec![Entry {
                id: ID.to_owned(),
                manifest: path,
                payload: Some(payload.clone()),
                content: Content::File {
                    path: payload,
                    name: "notes.txt".into(),
                    size: Some(10),
                },
            }]
        );
    }

    #[test]
    fn finishes_one_entry_at_a_time_in_name_order() {
        let dir = dir();
        manifest(dir.path(), OTHER, r#"{"kind":"text","text":"second"}"#);
        manifest(dir.path(), ID, r#"{"kind":"text","text":"first"}"#);
        let entries = load(dir.path());
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].id, ID);
        assert_eq!(entries[1].id, OTHER);
        assert_eq!(entries[0].content, Content::Text("first".into()));
    }

    #[test]
    fn takes_text_longer_than_a_short_manifest() {
        let dir = dir();
        let text = "x".repeat(100 * 1024);
        manifest(
            dir.path(),
            ID,
            &format!(r#"{{"kind":"text","text":"{text}"}}"#),
        );
        let entries = load(dir.path());
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].content, Content::Text(text));
    }

    #[test]
    fn ignores_and_removes_entries_it_cannot_use() {
        let dir = dir();
        manifest(dir.path(), ID, "{not json");
        manifest(dir.path(), OTHER, r#"{"kind":"text","text":"  "}"#);
        let too_long = "x".repeat(MAX_SHARED_TEXT + 1);
        manifest(
            dir.path(),
            "11111111111111111111111111111111",
            &format!(r#"{{"kind":"text","text":"{too_long}"}}"#),
        );
        assert!(load(dir.path()).is_empty());
        assert_eq!(
            std::fs::read_dir(dir.path())
                .expect("the directory")
                .count(),
            0
        );
    }

    #[test]
    fn refuses_a_file_entry_that_points_outside_the_outbox() {
        let dir = dir();
        let outside = dir.path().join("..").join("elsewhere.bin");
        manifest(
            dir.path(),
            ID,
            r#"{"kind":"file","name":"x","file":"../elsewhere.bin"}"#,
        );
        assert!(load(dir.path()).is_empty());
        assert!(!outside.exists());
        assert_eq!(
            std::fs::read_dir(dir.path())
                .expect("the directory")
                .count(),
            0
        );
    }

    #[test]
    fn refuses_a_file_entry_whose_payload_is_missing_or_a_directory() {
        let dir = dir();
        manifest(
            dir.path(),
            ID,
            &format!(r#"{{"kind":"file","name":"x","file":"{ID}.bin"}}"#),
        );
        manifest(
            dir.path(),
            OTHER,
            &format!(r#"{{"kind":"file","name":"x","file":"{OTHER}.bin"}}"#),
        );
        std::fs::create_dir(dir.path().join(format!("{OTHER}.bin"))).expect("a directory");
        assert!(load(dir.path()).is_empty());
    }

    #[test]
    fn refuses_a_manifest_that_is_too_large_or_named_wrong() {
        let dir = dir();
        std::fs::write(
            dir.path().join("notes.json"),
            r#"{"kind":"text","text":"hello"}"#,
        )
        .expect("the manifest");
        let big = dir.path().join(format!("{ID}.json"));
        std::fs::write(&big, vec![b' '; (MAX_MANIFEST_BYTES + 1) as usize]).expect("the manifest");
        assert!(load(dir.path()).is_empty());
        assert_eq!(
            std::fs::read_dir(dir.path())
                .expect("the directory")
                .count(),
            0
        );
    }

    #[test]
    fn ignores_files_that_are_not_manifests() {
        let dir = dir();
        std::fs::write(dir.path().join("payload.bin"), b"bytes").expect("the payload");
        std::fs::write(dir.path().join("README"), b"notes").expect("the text file");
        assert!(load(dir.path()).is_empty());
        assert_eq!(
            std::fs::read_dir(dir.path())
                .expect("the directory")
                .count(),
            2
        );
    }

    #[test]
    fn takes_at_most_a_batch_and_leaves_the_rest_for_next_time() {
        let dir = dir();
        for i in 0..(MAX_PER_DRAIN + 1) {
            let id = format!("{i:032x}");
            manifest(dir.path(), &id, r#"{"kind":"text","text":"batch"}"#);
        }
        assert_eq!(load(dir.path()).len(), MAX_PER_DRAIN);
        assert_eq!(
            std::fs::read_dir(dir.path())
                .expect("the directory")
                .count(),
            MAX_PER_DRAIN + 1
        );
    }

    #[test]
    fn a_pending_entry_is_seen_without_being_taken() {
        let dir = dir();
        assert!(!pending(dir.path()));
        let path = manifest(dir.path(), ID, r#"{"kind":"text","text":"waiting"}"#);
        assert!(pending(dir.path()));
        // Still there: checking is not draining.
        assert!(path.exists());
        remove(&load(dir.path()).remove(0));
        assert!(!pending(dir.path()));
    }

    #[test]
    fn removing_an_entry_removes_its_payload_too() {
        let dir = dir();
        let payload = dir.path().join(format!("{ID}.bin"));
        std::fs::write(&payload, b"file bytes").expect("the payload");
        manifest(
            dir.path(),
            ID,
            &format!(r#"{{"kind":"file","name":"notes.txt","file":"{ID}.bin"}}"#),
        );
        let entries = load(dir.path());
        assert_eq!(entries.len(), 1);
        remove(&entries[0]);
        assert!(!entries[0].manifest.exists());
        assert!(!payload.exists());
    }

    #[test]
    fn a_shared_entry_is_planned_like_a_share() {
        let dir = dir();
        manifest(dir.path(), ID, r#"{"kind":"text","text":"hello"}"#);
        let entry = load(dir.path()).remove(0);
        assert_eq!(
            share::plan(vec![entry.shared()], "com.ashwini.scrip"),
            vec![share::ShareAction::Text("hello".into())]
        );
    }

    #[test]
    fn oversized_manifest_with_companion_payload_is_removed_without_parsing() {
        let dir = dir();
        let payload = dir.path().join(format!("{ID}.bin"));
        std::fs::write(&payload, b"orphan bytes").expect("the payload");
        let big = dir.path().join(format!("{ID}.json"));
        std::fs::write(&big, vec![b' '; (MAX_MANIFEST_BYTES + 1) as usize]).expect("the manifest");
        assert!(load(dir.path()).is_empty());
        assert!(!big.exists());
        assert!(!payload.exists());
        assert_eq!(
            std::fs::read_dir(dir.path())
                .expect("the directory")
                .count(),
            0
        );
    }

    #[test]
    fn sweep_orphans_removes_old_orphan_bins_only() {
        let dir = dir();
        let orphan = dir.path().join(format!("{ID}.bin"));
        std::fs::write(&orphan, b"leftover").expect("orphan");
        let paired = dir.path().join(format!("{OTHER}.bin"));
        std::fs::write(&paired, b"paired").expect("paired");
        manifest(
            dir.path(),
            OTHER,
            &format!(r#"{{"kind":"file","name":"keep.txt","file":"{OTHER}.bin"}}"#),
        );
        let unrelated = dir.path().join("other.bin");
        std::fs::write(&unrelated, b"unrelated").expect("unrelated");

        // Fresh orphan is kept when a non-zero age window is requested.
        sweep_orphans(dir.path(), Duration::from_secs(3600));
        assert!(orphan.exists());

        // Immediate sweep removes only the orphan `<id>.bin`.
        sweep_orphans(dir.path(), Duration::ZERO);
        assert!(!orphan.exists());
        assert!(paired.exists());
        assert!(unrelated.exists());
    }

    #[test]
    fn extensionless_file_entry_gets_extension_from_mime() {
        let dir = dir();
        let payload = dir.path().join(format!("{ID}.bin"));
        std::fs::write(&payload, b"jpeg bytes").expect("the payload");
        manifest(
            dir.path(),
            ID,
            &format!(r#"{{"kind":"file","name":"scan","mime":"image/jpeg","file":"{ID}.bin"}}"#),
        );
        let entries = load(dir.path());
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].content,
            Content::File {
                path: payload,
                name: "scan.jpg".into(),
                size: Some(10),
            }
        );
    }
}
