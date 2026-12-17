//! Watching the system clipboard for new clips.
//!
//! Linux only: a small child process (`wl-paste --watch`) reports every clipboard change, and
//! each change is read back as text or an image. The decision of what to save is kept separate
//! from the process I/O ([`ClipboardSource`]), so it can be tested without a desktop session.
//!
//! Whatever is on the clipboard when watching starts is only remembered, never saved: turning
//! the setting on (or scripd starting at login) must not sync a password copied earlier.
//!
//! What is deliberately skipped: content a password manager marks as sensitive, empty text,
//! content over the normal clip limits (32 KiB for text, 50 MiB for images), duplicates of what
//! Scrip recently added or showed, and changes that arrive within [`DEBOUNCE`] of each other.
//!
//! The other direction of the same setting, putting clips from other devices on the clipboard,
//! lives in [`crate::clipboard_incoming`].

use std::collections::VecDeque;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
use crate::error::CoreError;
use crate::error::Result;
use crate::files::MAX_FILE_SIZE;
use crate::model::MAX_INLINE_TEXT;
use crate::service::Service;
use serde::{Deserialize, Serialize};
#[cfg(target_os = "linux")]
use tokio::io::AsyncBufReadExt;

/// Largest image the clipboard watcher saves. Larger images are left alone rather than filling
/// the mesh with screenshots nobody asked for.
pub const MAX_IMAGE_BYTES: u64 = 50 * 1024 * 1024;
/// Changes this close together are treated as one: the last state is the one saved.
pub const DEBOUNCE: Duration = Duration::from_millis(300);
/// How long content Scrip has seen or added is remembered, so copying it back does not create
/// a second clip.
pub const RECENT_TTL: Duration = Duration::from_secs(15 * 60);
/// Most hashes remembered at once; old entries are dropped first.
pub const RECENT_CAPACITY: usize = 512;

/// Clipboard types password managers use to mark a secret. Matched case-insensitively.
const SENSITIVE_TYPES: [&str; 3] = [
    "x-kde-passwordmanagerhint",
    "application/x-nspasteboard-concealed-type",
    "org.nspasteboard.concealedtype",
];

/// Whether this device's clipboard setting is on, and whether it can run right now. The setting
/// covers both directions: what is copied here becomes clips, and clips from other devices are
/// put on the clipboard.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardStatus {
    /// The stored per-device setting.
    pub enabled: bool,
    /// Whether this platform can sync the clipboard at all.
    pub supported: bool,
    /// Whether the watcher is running now.
    pub active: bool,
    /// Why the clipboard sync is not running, when the person asked for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl ClipboardStatus {
    /// The status of a setting with no watcher running for `detail` (if any).
    pub fn idle(enabled: bool, detail: Option<String>) -> Self {
        Self {
            enabled,
            supported: platform_supported(),
            active: false,
            detail: if platform_supported() { detail } else { None },
        }
    }
}

/// Whether this build can sync the clipboard (only Linux does).
pub const fn platform_supported() -> bool {
    cfg!(target_os = "linux")
}

/// What a change's type list asks us to read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReadPlan {
    Text { mime: String },
    Image { mime: String },
}

/// A normalized clipboard type (lowercase, parameters kept).
fn normalized(entry: &str) -> String {
    entry.trim().to_ascii_lowercase()
}

/// The type name without its `;key=value` parameters.
fn bare_type(entry: &str) -> &str {
    entry.split(';').next().unwrap_or(entry).trim()
}

/// Whether `entry` is one of the hints password managers add to make clipboards ignore them.
pub fn is_sensitive_type(entry: &str) -> bool {
    let name = bare_type(entry).to_ascii_lowercase();
    SENSITIVE_TYPES.contains(&name.as_str())
}

/// Whether any offered type marks the content as a secret.
pub fn any_sensitive(types: &[String]) -> bool {
    types.iter().any(|t| is_sensitive_type(t))
}

/// Picks what to read from the offered types: text before images, UTF-8 text first, PNG before
/// other images. `None` means the offer holds nothing this watcher can save.
pub fn plan(types: &[String]) -> Option<ReadPlan> {
    let normalized: Vec<String> = types.iter().map(|t| normalized(t)).collect();
    if any_sensitive(&normalized) {
        return None;
    }
    if let Some(mime) = normalized.iter().find(|t| {
        bare_type(t).eq_ignore_ascii_case("text/plain")
            && t.to_ascii_lowercase().contains("charset=utf-8")
    }) {
        return Some(ReadPlan::Text {
            mime: (*mime).clone(),
        });
    }
    if normalized
        .iter()
        .any(|t| bare_type(t).eq_ignore_ascii_case("text/plain"))
    {
        return Some(ReadPlan::Text {
            mime: "text/plain".to_owned(),
        });
    }
    if normalized
        .iter()
        .any(|t| bare_type(t).eq_ignore_ascii_case("image/png"))
    {
        return Some(ReadPlan::Image {
            mime: "image/png".to_owned(),
        });
    }
    normalized
        .iter()
        .find(|t| bare_type(t).starts_with("image/"))
        .and_then(|mime| mime.split(';').next())
        .map(|mime| ReadPlan::Image {
            mime: mime.trim().to_owned(),
        })
}

/// Why a change was not saved, for a debug log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Skip {
    Sensitive,
    UnsupportedType,
    EmptyText,
    InvalidText,
    TextTooLarge,
    ImageTooLarge,
    Duplicate,
    BeforeWatching,
}

impl Skip {
    pub const fn reason(self) -> &'static str {
        match self {
            Self::Sensitive => "a password manager marked it as sensitive",
            Self::UnsupportedType => "the clipboard offers no text or image",
            Self::EmptyText => "the text is empty",
            Self::InvalidText => "the text is not valid UTF-8",
            Self::TextTooLarge => "the text is larger than a clip",
            Self::ImageTooLarge => "the image is larger than 50 MiB",
            Self::Duplicate => "it is already the newest clip or was just seen",
            Self::BeforeWatching => "it was on the clipboard before watching started",
        }
    }
}

/// Whether an image of `len` bytes fits the clipboard's own cap and the general file cap.
pub fn image_too_large(len: u64) -> bool {
    len > MAX_IMAGE_BYTES || len > MAX_FILE_SIZE
}

/// BLAKE3 of clipboard content, as lowercase hex.
pub fn content_hash(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

/// Hashes of content Scrip recently added or showed, so copying it back is not new.
#[derive(Debug, Default)]
pub struct Recent {
    entries: VecDeque<(String, Instant)>,
}

impl Recent {
    /// Whether `hash` is remembered; drops entries older than [`RECENT_TTL`].
    pub fn contains(&mut self, hash: &str, now: Instant) -> bool {
        self.prune(now);
        self.entries.iter().any(|(h, _)| h == hash)
    }

    /// Remembers `hash` at `now`.
    pub fn insert(&mut self, hash: String, now: Instant) {
        self.prune(now);
        self.entries.retain(|(h, _)| *h != hash);
        self.entries.push_back((hash, now));
        while self.entries.len() > RECENT_CAPACITY {
            self.entries.pop_front();
        }
    }

    fn prune(&mut self, now: Instant) {
        while let Some((_, at)) = self.entries.front() {
            if now.saturating_duration_since(*at) <= RECENT_TTL {
                break;
            }
            self.entries.pop_front();
        }
    }
}

/// The clipboard process interface: changes, offered types, and bytes of one type.
///
/// Implemented by the `wl-paste` child on Linux and by fakes in tests.
pub trait ClipboardSource {
    /// Resolves on the next change (the first call returns at once for the current state).
    fn next_change(&mut self) -> impl Future<Output = Result<()>> + Send;
    /// The types currently offered, lowercased.
    fn types(&self) -> impl Future<Output = Result<Vec<String>>> + Send;
    /// The bytes of `mime` as currently offered.
    fn read(&self, mime: &str) -> impl Future<Output = Result<Vec<u8>>> + Send;
}

/// Reads changes from one source until it fails, adding each new piece of content as a clip.
///
/// Changes within [`DEBOUNCE`] of each other are coalesced: the last state is what gets saved.
pub async fn run_source<S: ClipboardSource>(service: &Service, source: &mut S) -> Result<()> {
    let mut first = true;
    loop {
        source.next_change().await?;
        wait_for_quiet(source).await?;
        let save = !std::mem::take(&mut first);
        match capture(service, source, save).await {
            Ok(Some(skip)) => tracing::debug!(reason = skip.reason(), "clipboard change ignored"),
            Ok(None) => {}
            // A clipboard that stops answering is worth a warning, not the watcher's life.
            Err(e) => tracing::warn!(error = %e, "reading the clipboard failed"),
        }
    }
}

/// Waits until no change has arrived for [`DEBOUNCE`], consuming the ones in between.
async fn wait_for_quiet<S: ClipboardSource>(source: &mut S) -> Result<()> {
    loop {
        tokio::select! {
            () = tokio::time::sleep(DEBOUNCE) => return Ok(()),
            changed = source.next_change() => changed?,
        }
    }
}

/// Whether text of `len` bytes is too large for one clip.
pub fn text_too_large(len: usize) -> bool {
    len > MAX_INLINE_TEXT
}

/// Saves one change, or says why it was skipped. With `save` false the content is only
/// remembered, so the same content copied again later is not taken for something new.
async fn capture<S: ClipboardSource>(
    service: &Service,
    source: &S,
    save: bool,
) -> Result<Option<Skip>> {
    let types = source.types().await?;
    if any_sensitive(&types) {
        return Ok(Some(Skip::Sensitive));
    }
    let Some(plan) = plan(&types) else {
        return Ok(Some(Skip::UnsupportedType));
    };
    match plan {
        ReadPlan::Text { mime } => {
            let bytes = source.read(&mime).await?;
            if text_too_large(bytes.len()) {
                return Ok(Some(Skip::TextTooLarge));
            }
            let Ok(text) = String::from_utf8(bytes) else {
                return Ok(Some(Skip::InvalidText));
            };
            if text.trim().is_empty() {
                return Ok(Some(Skip::EmptyText));
            }
            let hash = content_hash(text.as_bytes());
            if !save {
                service.note_clipboard_hash(hash);
                return Ok(Some(Skip::BeforeWatching));
            }
            if service.clipboard_seen_recently(&hash) {
                return Ok(Some(Skip::Duplicate));
            }
            service.add_text_clip(text).await?;
            service.note_clipboard_hash(hash);
            Ok(None)
        }
        ReadPlan::Image { mime } => {
            let bytes = source.read(&mime).await?;
            if image_too_large(u64::try_from(bytes.len()).unwrap_or(u64::MAX)) {
                return Ok(Some(Skip::ImageTooLarge));
            }
            let hash = content_hash(&bytes);
            if !save {
                service.note_clipboard_hash(hash);
                return Ok(Some(Skip::BeforeWatching));
            }
            if service.clipboard_seen_recently(&hash) {
                return Ok(Some(Skip::Duplicate));
            }
            let name = clipboard_file_name(crate::now_ms(), &mime);
            service.add_file_from_bytes(&name, bytes).await?;
            service.note_clipboard_hash(hash);
            Ok(None)
        }
    }
}

/// A name for a pasted image: `copied-YYYYMMDD-HHMMSS.<ext>` (UTC).
pub fn clipboard_file_name(now_ms: i64, mime: &str) -> String {
    let secs = now_ms.div_euclid(1000);
    let days = secs.div_euclid(86_400);
    let of_day = secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let stamp = format!(
        "copied-{year:04}{month:02}{day:02}-{:02}{:02}{:02}",
        of_day / 3600,
        (of_day % 3600) / 60,
        of_day % 60
    );
    format!("{stamp}.{}", image_extension(mime))
}

/// The extension matching an image MIME type.
pub fn image_extension(mime: &str) -> &'static str {
    match bare_type(mime).to_ascii_lowercase().as_str() {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/avif" => "avif",
        "image/heic" => "heic",
        "image/svg+xml" => "svg",
        "image/bmp" => "bmp",
        "image/tiff" => "tiff",
        _ => "img",
    }
}

/// Days since the Unix epoch to a proleptic Gregorian (year, month, day).
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };
    (year, month, day)
}

/// Why no watcher can run here, if that is known now.
pub fn unavailable_reason() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        if wayland_display().is_none() {
            return Some("no Wayland session found (only Wayland is supported)".to_owned());
        }
        if find_executable("wl-paste").is_none() {
            return Some("wl-paste is not installed (install wl-clipboard)".to_owned());
        }
        if find_executable("wl-copy").is_none() {
            return Some("wl-copy is not installed (install wl-clipboard)".to_owned());
        }
        None
    }
    #[cfg(not(target_os = "linux"))]
    {
        Some("clipboard sync is only available on Linux".to_owned())
    }
}

/// The Wayland display to talk to: `WAYLAND_DISPLAY`, or else the first `wayland-N` socket in
/// `XDG_RUNTIME_DIR`. `scripd` often starts at login before the compositor has exported its
/// environment, so the variable alone would leave the watcher unavailable for the whole session.
#[cfg(target_os = "linux")]
pub fn wayland_display() -> Option<std::ffi::OsString> {
    if let Some(display) = std::env::var_os("WAYLAND_DISPLAY").filter(|v| !v.is_empty()) {
        return Some(display);
    }
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")?;
    find_wayland_socket(Path::new(&runtime))
}

/// The first `wayland-N` socket (by name) in `dir`, skipping lock files.
#[cfg(target_os = "linux")]
fn find_wayland_socket(dir: &Path) -> Option<std::ffi::OsString> {
    use std::os::unix::fs::FileTypeExt;
    let mut names: Vec<std::ffi::OsString> = std::fs::read_dir(dir)
        .ok()?
        .filter_map(std::result::Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|t| t.is_socket()))
        .map(|entry| entry.file_name())
        .filter(|name| {
            name.to_str()
                .and_then(|n| n.strip_prefix("wayland-"))
                .is_some_and(|rest| !rest.is_empty() && !rest.ends_with(".lock"))
        })
        .collect();
    names.sort();
    names.into_iter().next()
}

/// Finds `name` in `PATH`, if it is an executable file.
pub fn find_executable(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|candidate| is_executable(candidate))
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata()
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

// ---- Wayland -----------------------------------------------------------------------------

/// The `wl-paste` child watching the Wayland clipboard.
#[cfg(target_os = "linux")]
pub struct WaylandClipboard {
    wl_paste: PathBuf,
    display: std::ffi::OsString,
    _child: tokio::process::Child,
    lines: tokio::io::Lines<tokio::io::BufReader<tokio::process::ChildStdout>>,
}

#[cfg(target_os = "linux")]
impl WaylandClipboard {
    /// Starts `wl-paste --watch` for the current session.
    pub fn spawn() -> Result<Self> {
        use tokio::process::Command;

        if let Some(reason) = unavailable_reason() {
            return Err(CoreError::Invalid(reason));
        }
        let wl_paste = find_executable("wl-paste").ok_or_else(|| {
            CoreError::Invalid("wl-paste is not installed (install wl-clipboard)".into())
        })?;
        let display = wayland_display()
            .ok_or_else(|| CoreError::Invalid("no Wayland session found".into()))?;
        let mut child = Command::new(&wl_paste)
            .env("WAYLAND_DISPLAY", &display)
            .args(["--watch", "echo", "changed"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| CoreError::Invalid(format!("cannot start wl-paste: {e}")))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| CoreError::Invalid("wl-paste has no output".into()))?;
        Ok(Self {
            wl_paste,
            display,
            _child: child,
            lines: tokio::io::BufReader::new(stdout).lines(),
        })
    }

    async fn query(&self, args: &[&str]) -> Result<Vec<u8>> {
        let out = tokio::process::Command::new(&self.wl_paste)
            .env("WAYLAND_DISPLAY", &self.display)
            .args(args)
            .output()
            .await
            .map_err(|e| CoreError::Invalid(format!("cannot run wl-paste: {e}")))?;
        if !out.status.success() {
            return Err(CoreError::Invalid(format!(
                "wl-paste {} failed",
                args.join(" ")
            )));
        }
        Ok(out.stdout)
    }
}

#[cfg(target_os = "linux")]
impl ClipboardSource for WaylandClipboard {
    async fn next_change(&mut self) -> Result<()> {
        match self.lines.next_line().await {
            Ok(Some(_)) => Ok(()),
            Ok(None) => Err(CoreError::Invalid("wl-paste exited".into())),
            Err(e) => Err(CoreError::Invalid(format!("reading wl-paste failed: {e}"))),
        }
    }

    async fn types(&self) -> Result<Vec<String>> {
        let out = self.query(&["--list-types"]).await?;
        Ok(String::from_utf8_lossy(&out)
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect())
    }

    async fn read(&self, mime: &str) -> Result<Vec<u8>> {
        self.query(&["--type", mime, "--no-newline"]).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    #[allow(clippy::unwrap_used)]
    fn finds_the_first_wayland_socket_and_skips_locks_and_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("wayland-0.lock"), b"").unwrap();
        std::fs::write(dir.path().join("wayland-9"), b"not a socket").unwrap();
        assert_eq!(find_wayland_socket(dir.path()), None);
        let _b = std::os::unix::net::UnixListener::bind(dir.path().join("wayland-2")).unwrap();
        let _a = std::os::unix::net::UnixListener::bind(dir.path().join("wayland-1")).unwrap();
        assert_eq!(
            find_wayland_socket(dir.path()),
            Some(std::ffi::OsString::from("wayland-1"))
        );
    }

    fn types(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn text_wins_and_utf8_text_wins_over_plain() {
        assert_eq!(
            plan(&types(&[
                "text/plain;charset=utf-8",
                "text/plain",
                "image/png"
            ])),
            Some(ReadPlan::Text {
                mime: "text/plain;charset=utf-8".into()
            })
        );
        assert_eq!(
            plan(&types(&["image/png", "text/plain"])),
            Some(ReadPlan::Text {
                mime: "text/plain".into()
            })
        );
        assert_eq!(
            plan(&types(&["image/webp", "image/png"])),
            Some(ReadPlan::Image {
                mime: "image/png".into()
            })
        );
        assert_eq!(
            plan(&types(&["image/webp"])),
            Some(ReadPlan::Image {
                mime: "image/webp".into()
            })
        );
        assert_eq!(plan(&types(&["text/uri-list", "text/html"])), None);
        assert_eq!(plan(&[]), None);
    }

    #[test]
    fn sensitive_hints_are_matched_without_case() {
        for hint in [
            "x-kde-passwordManagerHint",
            "X-KDE-PASSWORDMANAGERHINT",
            "application/x-nspasteboard-concealed-type",
            "org.nspasteboard.ConcealedType",
        ] {
            assert!(is_sensitive_type(hint), "{hint}");
        }
        assert!(!is_sensitive_type("text/plain"));
        assert!(!is_sensitive_type("image/png;charset=binary"));
        assert!(any_sensitive(&types(&[
            "text/plain",
            "X-KDE-PasswordManagerHint"
        ])));
        // A hint makes the whole change secret, even when text is also offered.
        assert_eq!(
            plan(&types(&["text/plain", "org.nspasteboard.ConcealedType"])),
            None
        );
    }

    #[test]
    fn recent_hashes_expire_and_drop_the_oldest() {
        let now = Instant::now();
        let mut recent = Recent::default();
        assert!(!recent.contains("a", now));
        recent.insert("a".into(), now);
        assert!(recent.contains("a", now + Duration::from_secs(1)));
        assert!(recent.contains("a", now + RECENT_TTL));
        assert!(!recent.contains("a", now + RECENT_TTL + Duration::from_secs(1)));
        // Re-inserting moves a hash to the front of the queue.
        recent.insert("a".into(), now);
        recent.insert("a".into(), now);
        assert_eq!(recent.entries.len(), 1);
        for i in 0..RECENT_CAPACITY + 10 {
            recent.insert(format!("h{i}"), now);
        }
        assert_eq!(recent.entries.len(), RECENT_CAPACITY);
        assert!(!recent.contains("a", now));
        assert!(recent.contains(&format!("h{}", RECENT_CAPACITY + 9), now));
    }

    #[test]
    fn image_names_are_utc_timestamps_with_the_right_extension() {
        // 2026-12-17T12:34:56Z.
        assert_eq!(
            clipboard_file_name(1_797_510_896_000, "image/png"),
            "copied-20261217-123456.png"
        );
        assert_eq!(
            clipboard_file_name(0, "image/jpeg"),
            "copied-19700101-000000.jpg"
        );
        assert_eq!(
            clipboard_file_name(1_797_510_896_000, "image/svg+xml"),
            "copied-20261217-123456.svg"
        );
        assert_eq!(
            clipboard_file_name(1_797_510_896_000, "image/x-unknown"),
            "copied-20261217-123456.img"
        );
    }

    #[test]
    fn image_limits_are_bounded() {
        assert!(!image_too_large(0));
        assert!(!image_too_large(MAX_IMAGE_BYTES));
        assert!(image_too_large(MAX_IMAGE_BYTES + 1));
        assert!(image_too_large(u64::MAX));
        assert!(!text_too_large(MAX_INLINE_TEXT));
        assert!(text_too_large(MAX_INLINE_TEXT + 1));
    }

    /// A source that only records how many changes were consumed.
    struct Burst {
        changes: tokio::sync::mpsc::UnboundedReceiver<()>,
        seen: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl ClipboardSource for Burst {
        async fn next_change(&mut self) -> Result<()> {
            match self.changes.recv().await {
                Some(()) => {
                    self.seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Ok(())
                }
                None => Err(CoreError::Invalid("closed".into())),
            }
        }

        async fn types(&self) -> Result<Vec<String>> {
            Ok(Vec::new())
        }

        async fn read(&self, _mime: &str) -> Result<Vec<u8>> {
            Ok(Vec::new())
        }
    }

    #[tokio::test]
    async fn rapid_changes_are_coalesced_into_the_last_one() -> Result<()> {
        let (tx, changes) = tokio::sync::mpsc::unbounded_channel();
        let seen = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut source = Burst {
            changes,
            seen: seen.clone(),
        };
        for _ in 0..3 {
            tx.send(())
                .map_err(|_| CoreError::Invalid("closed".into()))?;
        }
        let started = Instant::now();
        tokio::time::timeout(Duration::from_secs(2), wait_for_quiet(&mut source))
            .await
            .map_err(|_| CoreError::Invalid("debounce did not settle".into()))??;
        assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 3);
        assert!(
            started.elapsed() >= DEBOUNCE,
            "changes should wait for a quiet period"
        );
        Ok(())
    }

    #[test]
    fn hashes_match_the_same_bytes() {
        assert_eq!(content_hash(b"hello"), content_hash(b"hello"));
        assert_ne!(content_hash(b"hello"), content_hash(b"hello "));
    }
}
