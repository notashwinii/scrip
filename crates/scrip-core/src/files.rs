//! Files on the local disk: size limits, safe names, a small MIME table, and writing a received
//! file into a directory without ever overwriting or escaping it by accident.
//!
//! Names of file items come from other devices and are untrusted. Before one is used as a file
//! name it goes through [`sanitize_file_name`]: path separators, control and bidi-override
//! characters become `_`, and leading/trailing dots and spaces are trimmed, so a name can never
//! be `..`, a hidden dot-file, or a path into another directory.

use std::fs::File;
use std::path::{Path, PathBuf};

use crate::error::{CoreError, Result};

/// Largest file this device stores, imports, or fetches (1 GiB).
pub const MAX_FILE_SIZE: u64 = 1024 * 1024 * 1024;
/// Bytes of file content fetched automatically after one sync. Larger files (or anything past
/// this budget) are fetched on demand, when the file is read or saved.
pub const AUTO_FETCH_BUDGET: u64 = 64 * 1024 * 1024;
/// Longest file name produced by [`sanitize_file_name`] (well under common 255-byte limits,
/// leaving room for the temporary-name prefix used while writing).
pub const MAX_FILE_NAME: usize = 200;
/// Name used when nothing usable is left of a file name.
const FALLBACK_NAME: &str = "file";

/// Whether `c` must not appear in a file name: separators, NUL and other controls, and
/// bidirectional overrides that could disguise an extension (`gpj.exe`).
fn is_unsafe_in_name(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '/' | '\\'
                | '\u{202A}'..='\u{202E}'
                | '\u{2066}'..='\u{2069}'
                | '\u{200E}'
                | '\u{200F}'
                | '\u{061C}'
        )
}

/// A name that is safe to create inside a directory: no separators or controls, no leading or
/// trailing dots and spaces (so never `.`, `..` or a hidden file), at most [`MAX_FILE_NAME`]
/// bytes, and never empty.
pub fn sanitize_file_name(name: &str) -> String {
    let replaced: String = name
        .chars()
        .map(|c| if is_unsafe_in_name(c) { '_' } else { c })
        .collect();
    let trimmed = replaced.trim_matches(|c: char| c == '.' || c.is_whitespace());
    let mut out = String::new();
    for c in trimmed.chars() {
        if out.len() + c.len_utf8() > MAX_FILE_NAME {
            break;
        }
        out.push(c);
    }
    // Cutting may have exposed a trailing dot or space.
    let out = out.trim_end_matches(|c: char| c == '.' || c.is_whitespace());
    if out.is_empty() {
        FALLBACK_NAME.to_owned()
    } else {
        out.to_owned()
    }
}

/// A MIME type guessed from the file name's extension, for common types only.
pub fn guess_mime(name: &str) -> Option<&'static str> {
    let (_, ext) = name.rsplit_once('.')?;
    let mime = match ext.to_ascii_lowercase().as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "heic" => "image/heic",
        "avif" => "image/avif",
        "pdf" => "application/pdf",
        "txt" | "log" => "text/plain",
        "md" => "text/markdown",
        "csv" => "text/csv",
        "html" | "htm" => "text/html",
        "json" => "application/json",
        "zip" => "application/zip",
        "gz" | "tgz" => "application/gzip",
        "tar" => "application/x-tar",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" => "audio/ogg",
        "mp4" => "video/mp4",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        _ => return None,
    };
    Some(mime)
}

/// Human-readable size: `512 B`, `1.5 KiB`, `20.0 MiB`.
pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KiB", "MiB", "GiB", "TiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    // Display only: precision loss on huge values does not matter.
    #[allow(clippy::cast_precision_loss)]
    let mut value = bytes as f64 / 1024.0;
    let mut unit = UNITS[0];
    for next in &UNITS[1..] {
        if value < 1024.0 {
            break;
        }
        value /= 1024.0;
        unit = next;
    }
    format!("{value:.1} {unit}")
}

/// A file being written into a directory. Bytes go to a private temporary file next to the
/// destination, which [`OutputFile::commit`] renames into place, so a failed or interrupted
/// write never leaves a partial file under the real name. Dropping without committing removes
/// the temporary file.
#[derive(Debug)]
pub struct OutputFile {
    file: Option<File>,
    temp: PathBuf,
    target: PathBuf,
}

impl OutputFile {
    /// Starts writing `name` (sanitized first) into `dir`. The temporary file is created
    /// exclusively (`O_EXCL`, never through a symlink) and is owner-only.
    pub fn create(dir: &Path, name: &str) -> Result<Self> {
        let name = sanitize_file_name(name);
        let target = dir.join(&name);
        let suffix = hex::encode(scrip_proto::keys::random_bytes::<6>()?);
        let temp = dir.join(format!(".{name}.{suffix}.part"));
        let file = create_exclusive(&temp)?;
        Ok(Self {
            file: Some(file),
            temp,
            target,
        })
    }

    /// Where the file will be once committed.
    pub fn target(&self) -> &Path {
        &self.target
    }

    /// The temporary file to write into.
    pub fn file(&mut self) -> Result<&mut File> {
        self.file
            .as_mut()
            .ok_or_else(|| CoreError::Invalid("output file already closed".into()))
    }

    /// Flushes the bytes to disk and moves the file to its final name. Without `overwrite`, an
    /// existing file of that name is an error and is left untouched (the check and the rename
    /// are one atomic step). Returns the final path.
    pub fn commit(mut self, overwrite: bool) -> Result<PathBuf> {
        if let Some(file) = self.file.take() {
            file.sync_all()?;
        }
        if overwrite {
            std::fs::rename(&self.temp, &self.target)?;
        } else {
            rename_no_replace(&self.temp, &self.target).map_err(|e| {
                if e.kind() == std::io::ErrorKind::AlreadyExists {
                    CoreError::Invalid(format!(
                        "{} already exists; choose another directory or overwrite it",
                        self.target.display()
                    ))
                } else {
                    CoreError::Io(e)
                }
            })?;
        }
        self.temp = PathBuf::new();
        Ok(self.target.clone())
    }
}

impl Drop for OutputFile {
    fn drop(&mut self) {
        if !self.temp.as_os_str().is_empty() {
            let _ = std::fs::remove_file(&self.temp);
        }
    }
}

#[cfg(unix)]
fn create_exclusive(path: &Path) -> Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    Ok(std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits().cast_signed())
        .open(path)?)
}

#[cfg(not(unix))]
fn create_exclusive(path: &Path) -> Result<File> {
    Ok(std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?)
}

/// Renames `from` to `to` only if `to` does not exist, atomically. Filesystems without
/// `RENAME_NOREPLACE` (some NFS and FUSE mounts) fall back to [`link_no_replace`].
#[cfg(any(target_os = "linux", target_os = "android"))]
fn rename_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    use rustix::io::Errno;
    match renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE) {
        Ok(()) => Ok(()),
        Err(Errno::INVAL | Errno::NOSYS | Errno::OPNOTSUPP) => link_no_replace(from, to),
        Err(e) => Err(e.into()),
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn rename_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    link_no_replace(from, to)
}

/// Moves `from` to `to` only if `to` does not exist: a hard link fails if it does (and never
/// follows a symlink at `to`), then the old name is removed. Once the link exists the file is
/// in place, so failing to remove the old name is not an error (the stray name is left).
fn link_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::hard_link(from, to)?;
    if let Err(e) = std::fs::remove_file(from) {
        tracing::warn!(error = %e, "could not remove a temporary file name");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn names_never_escape_or_hide() {
        assert_eq!(sanitize_file_name("photo.jpg"), "photo.jpg");
        assert_eq!(sanitize_file_name("../../etc/passwd"), "_.._etc_passwd");
        assert_eq!(sanitize_file_name(".."), "file");
        assert_eq!(sanitize_file_name("."), "file");
        assert_eq!(sanitize_file_name(""), "file");
        assert_eq!(sanitize_file_name(" .bashrc "), "bashrc");
        assert_eq!(sanitize_file_name("a\\b"), "a_b");
        assert_eq!(sanitize_file_name("x\0y\n\u{1b}[2J"), "x_y__[2J");
        assert_eq!(sanitize_file_name("gpj\u{202E}.exe"), "gpj_.exe");
        assert_eq!(sanitize_file_name("trailing. . "), "trailing");
        for hostile in ["/", "//", "./..", "\u{202E}", "...", "a/../../b"] {
            let safe = sanitize_file_name(hostile);
            assert!(!safe.contains('/') && safe != "." && safe != "..", "{safe}");
            assert!(!safe.starts_with('.'), "{safe}");
        }
    }

    #[test]
    fn long_names_are_cut_on_a_character_boundary() {
        let long = "é".repeat(300);
        let safe = sanitize_file_name(&long);
        assert!(safe.len() <= MAX_FILE_NAME);
        assert!(safe.chars().all(|c| c == 'é'));
        let dotted = format!("{}.{}", "a".repeat(MAX_FILE_NAME - 1), "txt");
        assert!(!sanitize_file_name(&dotted).ends_with('.'));
    }

    #[test]
    fn mime_types_come_from_a_small_table() {
        assert_eq!(guess_mime("a.PNG"), Some("image/png"));
        assert_eq!(guess_mime("x.tar.gz"), Some("application/gzip"));
        assert_eq!(guess_mime("notes.md"), Some("text/markdown"));
        assert_eq!(guess_mime("README"), None);
        assert_eq!(guess_mime("weird.xyz"), None);
        assert_eq!(guess_mime("."), None);
    }

    #[test]
    fn sizes_are_human_readable() {
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(1023), "1023 B");
        assert_eq!(format_size(1536), "1.5 KiB");
        assert_eq!(format_size(20 * 1024 * 1024), "20.0 MiB");
        assert_eq!(format_size(MAX_FILE_SIZE), "1.0 GiB");
        const { assert!(AUTO_FETCH_BUDGET < MAX_FILE_SIZE) };
    }

    #[test]
    fn output_files_never_overwrite_unless_asked() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut out = OutputFile::create(dir.path(), "../a.txt")?;
        assert_eq!(out.target(), dir.path().join("_a.txt"));
        out.file()?.write_all(b"one")?;
        let path = out.commit(false)?;
        assert_eq!(std::fs::read(&path)?, b"one");

        let mut again = OutputFile::create(dir.path(), "_a.txt")?;
        again.file()?.write_all(b"two")?;
        assert!(again.commit(false).is_err());
        assert_eq!(std::fs::read(&path)?, b"one", "existing file untouched");

        let mut forced = OutputFile::create(dir.path(), "_a.txt")?;
        forced.file()?.write_all(b"three")?;
        forced.commit(true)?;
        assert_eq!(std::fs::read(&path)?, b"three");

        // An abandoned write leaves nothing behind, and no temp files linger.
        drop(OutputFile::create(dir.path(), "gone.bin")?);
        let names: Vec<_> = std::fs::read_dir(dir.path())?
            .filter_map(|e| e.ok().map(|e| e.file_name()))
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("_a.txt")]);
        Ok(())
    }

    #[test]
    fn the_link_fallback_never_replaces() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        std::fs::write(&a, b"new")?;
        std::fs::write(&b, b"old")?;
        assert!(link_no_replace(&a, &b).is_err());
        assert_eq!(std::fs::read(&b)?, b"old");
        std::fs::remove_file(&b)?;
        link_no_replace(&a, &b)?;
        assert_eq!(std::fs::read(&b)?, b"new");
        assert!(!a.exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn output_files_do_not_follow_a_planted_symlink() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let victim = dir.path().join("victim");
        std::fs::write(&victim, b"keep")?;
        std::os::unix::fs::symlink(&victim, dir.path().join("x.txt"))?;
        let mut out = OutputFile::create(dir.path(), "x.txt")?;
        out.file()?.write_all(b"evil")?;
        assert!(out.commit(false).is_err());
        assert_eq!(std::fs::read(&victim)?, b"keep");
        Ok(())
    }
}
