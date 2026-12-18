//! Watching the system clipboard for new clips.
//!
//! Linux (Wayland or X11) and macOS. On Wayland a small child process (`wl-paste --watch`)
//! reports every clipboard change. X11 has no reliable watch, so the clipboard is polled every
//! [`POLL_INTERVAL`] with `xclip`; macOS (`pbpaste`) is polled the same way and text only. Each
//! change is read back as text or, where supported, an image. The decision of what to save is
//! kept separate from the process I/O ([`ClipboardSource`]), so it can be tested without a
//! desktop session.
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

#[cfg(any(target_os = "linux", target_os = "macos"))]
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
/// How often the X11 and macOS clipboards are checked for a change (neither has a watch).
pub const POLL_INTERVAL: Duration = Duration::from_millis(500);
/// How long a clipboard program may take to answer before the read is abandoned.
pub const READ_TIMEOUT: Duration = Duration::from_secs(5);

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
    /// Whether an incoming clip shows a desktop notification. Per device, on by default.
    #[serde(default = "notify_by_default")]
    pub notify: bool,
    /// Why the clipboard sync is not running, when the person asked for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Notifications are on for anyone who has not turned them off.
const fn notify_by_default() -> bool {
    true
}

impl ClipboardStatus {
    /// The status of a setting with no watcher running for `detail` (if any).
    pub fn idle(enabled: bool, notify: bool, detail: Option<String>) -> Self {
        Self {
            enabled,
            supported: platform_supported(),
            active: false,
            notify,
            detail: if platform_supported() { detail } else { None },
        }
    }
}

/// Whether this build can sync the clipboard (Linux and macOS do).
pub const fn platform_supported() -> bool {
    cfg!(any(target_os = "linux", target_os = "macos"))
}

/// Which clipboard implementation a desktop session uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    /// `wl-paste`/`wl-copy` (Linux Wayland).
    Wayland,
    /// Polling and writing with `xclip` (Linux X11).
    X11,
    /// Polling and writing with `pbpaste`/`pbcopy` (macOS).
    MacOs,
}

/// What a session offers: the display it has and the clipboard programs on `PATH`.
///
/// Separate from the environment so the choice can be tested without a desktop.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Session {
    pub wayland: bool,
    pub display: bool,
    pub wl_paste: bool,
    pub wl_copy: bool,
    pub xclip: bool,
    pub pbpaste: bool,
    pub pbcopy: bool,
}

/// Picks the backend a session supports, or says what is missing.
///
/// Wayland wins when a session and `wl-clipboard` are both there; X11 is used when `DISPLAY` is
/// set and `xclip` is installed, including a Wayland session without `wl-clipboard`; macOS uses
/// `pbpaste` and `pbcopy`.
pub fn choose_backend(session: &Session) -> Result<Backend, String> {
    if session.wayland && session.wl_paste && session.wl_copy {
        return Ok(Backend::Wayland);
    }
    if session.display && session.xclip {
        return Ok(Backend::X11);
    }
    if session.pbpaste && session.pbcopy {
        return Ok(Backend::MacOs);
    }
    Err(missing_backend_reason(session))
}

/// Why no backend could be chosen.
fn missing_backend_reason(session: &Session) -> String {
    if session.wayland && !session.wl_copy && session.wl_paste {
        return "wl-copy is not installed (install wl-clipboard)".to_owned();
    }
    if session.wayland && !session.wl_paste && !(session.display && session.xclip) {
        return "wl-paste is not installed (install wl-clipboard)".to_owned();
    }
    if session.display && !session.xclip && !session.wayland {
        return "xclip is not installed (install xclip)".to_owned();
    }
    if !session.wayland && !session.display {
        if cfg!(target_os = "macos") {
            return "pbpaste and pbcopy are not available".to_owned();
        }
        return "no Wayland session found and no DISPLAY set (install wl-clipboard or xclip)"
            .to_owned();
    }
    "install wl-clipboard (Wayland) or xclip (X11)".to_owned()
}

/// The session this process is running in, gathered from the environment and `PATH`.
pub fn detect_session() -> Session {
    #[cfg(target_os = "linux")]
    {
        Session {
            wayland: wayland_display().is_some(),
            display: std::env::var_os("DISPLAY").is_some_and(|value| !value.is_empty()),
            wl_paste: find_executable("wl-paste").is_some(),
            wl_copy: find_executable("wl-copy").is_some(),
            xclip: find_executable("xclip").is_some(),
            pbpaste: false,
            pbcopy: false,
        }
    }
    #[cfg(target_os = "macos")]
    {
        Session {
            pbpaste: find_executable("pbpaste").is_some(),
            pbcopy: find_executable("pbcopy").is_some(),
            ..Session::default()
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        Session::default()
    }
}

/// The backend this session supports right now.
pub fn detect_backend() -> Result<Backend, String> {
    choose_backend(&detect_session())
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
    if !platform_supported() {
        return Some("clipboard sync is only available on Linux and macOS".to_owned());
    }
    detect_backend().err()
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

// ---- X11 ---------------------------------------------------------------------------------

/// Turns `xclip -selection clipboard -o -t TARGETS` output into the type names [`plan`]
/// understands. X11 names text as the `UTF8_STRING` and `STRING` atoms rather than MIME types,
/// and lists the selection protocol's own targets, which are not content.
pub fn parse_targets(output: &str) -> Vec<String> {
    let mut types: Vec<String> = Vec::new();
    for line in output.lines() {
        let target = line.trim();
        if target.is_empty() {
            continue;
        }
        let mapped = match target {
            "UTF8_STRING" => "text/plain;charset=utf-8".to_owned(),
            "STRING" => "text/plain".to_owned(),
            // These describe how to ask for the selection, not what it holds.
            "TARGETS" | "MULTIPLE" | "TIMESTAMP" | "DELETE" | "INSERT_SELECTION"
            | "INSERT_PROPERTY" | "COMPOUND_TEXT" | "TEXT" => continue,
            other => other.to_ascii_lowercase(),
        };
        if !types.contains(&mapped) {
            types.push(mapped);
        }
    }
    types
}

/// Reads at most `limit + 1` bytes of a child's output, so a huge clipboard is detected without
/// being loaded whole. The child is reaped either way.
#[cfg(any(target_os = "linux", target_os = "macos"))]
async fn read_capped(program: &Path, args: &[&str], limit: usize) -> Result<Vec<u8>> {
    use std::process::Stdio;
    use tokio::io::AsyncReadExt;

    let mut child = tokio::process::Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| CoreError::Invalid(format!("cannot run {}: {e}", program.display())))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| CoreError::Invalid(format!("{} has no output", program.display())))?;
    let mut bytes = Vec::new();
    // One byte past the cap is enough to know the content is too large.
    let cap = u64::try_from(limit).unwrap_or(u64::MAX).saturating_add(1);
    let read = async {
        let mut limited = stdout.take(cap);
        limited.read_to_end(&mut bytes).await
    };
    match tokio::time::timeout(READ_TIMEOUT, read).await {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => {
            let _ = child.start_kill();
            let _ = child.wait().await;
            return Err(CoreError::Io(e));
        }
        Err(_) => {
            let _ = child.start_kill();
            let _ = child.wait().await;
            return Err(CoreError::Invalid(format!(
                "{} did not answer in time",
                program.display()
            )));
        }
    }
    // Past the cap the clipboard is larger than anything Scrip saves: stop the reader.
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) >= cap {
        let _ = child.start_kill();
        let _ = child.wait().await;
        return Ok(bytes);
    }
    match tokio::time::timeout(READ_TIMEOUT, child.wait()).await {
        Ok(Ok(status)) if status.success() => Ok(bytes),
        Ok(Ok(status)) => Err(CoreError::Invalid(format!(
            "{} exited with {status}",
            program.display()
        ))),
        Ok(Err(e)) => Err(CoreError::Io(e)),
        Err(_) => {
            let _ = child.start_kill();
            let _ = child.wait().await;
            Err(CoreError::Invalid(format!(
                "{} did not exit in time",
                program.display()
            )))
        }
    }
}

/// The `xclip` clipboard on X11. There is no reliable watch there, so it is polled.
#[cfg(target_os = "linux")]
pub struct X11Clipboard {
    program: PathBuf,
    state: PollState,
}

/// What the last poll saw, so unchanged content is not read or reported again.
#[cfg(target_os = "linux")]
#[derive(Debug, Default)]
struct PollState {
    /// The offered types, as the last poll normalized them.
    types: Vec<String>,
    /// The bytes read during the poll, with the type [`plan`] chose for them.
    cached: Option<(String, Vec<u8>)>,
    /// The content signature last reported to the watcher.
    signature: Option<String>,
    /// The offer the cached image was read under.
    observed: Option<String>,
    /// The cached image's content hash.
    image_signature: Option<String>,
}

#[cfg(target_os = "linux")]
impl X11Clipboard {
    /// Finds `xclip`.
    pub fn detect() -> Result<Self> {
        let program = find_executable("xclip")
            .ok_or_else(|| CoreError::Invalid("xclip is not installed (install xclip)".into()))?;
        Ok(Self {
            program,
            state: PollState::default(),
        })
    }

    async fn targets(&self) -> Result<Vec<String>> {
        let out = read_capped(
            &self.program,
            &["-selection", "clipboard", "-o", "-t", "TARGETS"],
            MAX_INLINE_TEXT.saturating_add(1),
        )
        .await?;
        Ok(parse_targets(&String::from_utf8_lossy(&out)))
    }

    /// Reads the clipboard once and returns a signature of what it holds.
    ///
    /// Text is read and hashed every poll, so a copy over the same offer is still seen. An image
    /// is read only when the offered types changed: re-reading and hashing up to 50 MiB every
    /// half second while it sits on the clipboard would cost more than it is worth. A second
    /// image with exactly the same type list is therefore not noticed on X11.
    async fn poll(&mut self, types: &[String]) -> Result<String> {
        let offer = types.join("\n");
        let signature = match plan(types) {
            None => {
                self.state.cached = None;
                self.state.image_signature = None;
                "none".to_owned()
            }
            Some(ReadPlan::Text { mime }) => {
                let bytes = self.read_target(&mime).await?;
                let signature = content_hash(&bytes);
                self.state.cached = Some((mime, bytes));
                self.state.image_signature = None;
                signature
            }
            Some(ReadPlan::Image { mime }) => {
                if self.state.observed.as_deref() == Some(offer.as_str())
                    && self.state.cached.is_some()
                    && let Some(signature) = self.state.image_signature.clone()
                {
                    signature
                } else {
                    let bytes = self.read_target(&mime).await?;
                    let signature = content_hash(&bytes);
                    self.state.cached = Some((mime, bytes));
                    self.state.image_signature = Some(signature.clone());
                    signature
                }
            }
        };
        Ok(signature)
    }

    /// The X11 target to ask for when `plan` chose `mime`, trying the standard text atoms.
    async fn read_target(&self, mime: &str) -> Result<Vec<u8>> {
        let mut candidates = vec![mime.to_owned()];
        if bare_type(mime).eq_ignore_ascii_case("text/plain") {
            if !mime.to_ascii_lowercase().contains("charset=utf-8") {
                candidates.push("UTF8_STRING".to_owned());
            }
            candidates.push("STRING".to_owned());
        }
        let limit = if mime.to_ascii_lowercase().starts_with("image/") {
            usize::try_from(MAX_IMAGE_BYTES)
                .unwrap_or(usize::MAX)
                .saturating_add(1)
        } else {
            MAX_INLINE_TEXT.saturating_add(1)
        };
        let mut last = None;
        for target in candidates {
            let args = ["-selection", "clipboard", "-o", "-t", target.as_str()];
            match read_capped(&self.program, &args, limit).await {
                Ok(bytes) => return Ok(bytes),
                Err(e) => last = Some(e),
            }
        }
        Err(last.unwrap_or_else(|| CoreError::Invalid("xclip could not read the clipboard".into())))
    }
}

#[cfg(target_os = "linux")]
impl ClipboardSource for X11Clipboard {
    async fn next_change(&mut self) -> Result<()> {
        loop {
            // An empty X11 clipboard makes `xclip -t TARGETS` exit with an error, and a selection
            // owner can go away mid-read. Neither is a reason to restart the watcher.
            let types = match self.targets().await {
                Ok(types) => types,
                Err(e) => {
                    tracing::debug!(error = %e, "reading the X11 clipboard types failed");
                    Vec::new()
                }
            };
            let offer = types.join("\n");
            let signature = match self.poll(&types).await {
                Ok(signature) => signature,
                Err(e) => {
                    tracing::debug!(error = %e, "reading the X11 clipboard failed");
                    self.state.cached = None;
                    self.state.image_signature = None;
                    "error".to_owned()
                }
            };
            self.state.observed = Some(offer);
            self.state.types = types;
            if self.state.signature.as_deref() != Some(signature.as_str()) {
                self.state.signature = Some(signature);
                return Ok(());
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    async fn types(&self) -> Result<Vec<String>> {
        if self.state.observed.is_some() {
            return Ok(self.state.types.clone());
        }
        self.targets().await
    }

    async fn read(&self, mime: &str) -> Result<Vec<u8>> {
        if let Some((cached, bytes)) = &self.state.cached
            && cached == mime
        {
            return Ok(bytes.clone());
        }
        self.read_target(mime).await
    }
}

// ---- macOS -------------------------------------------------------------------------------

/// The macOS clipboard, polled with `pbpaste`. Text only: an image on the clipboard is not
/// saved, and a password manager's concealed items cannot be recognized through `pbpaste`.
#[cfg(target_os = "macos")]
pub struct MacClipboard {
    program: PathBuf,
    bytes: Option<Vec<u8>>,
    signature: Option<String>,
}

#[cfg(target_os = "macos")]
impl MacClipboard {
    /// Finds `pbpaste`.
    pub fn detect() -> Result<Self> {
        let program = find_executable("pbpaste")
            .ok_or_else(|| CoreError::Invalid("pbpaste is not available".into()))?;
        Ok(Self {
            program,
            bytes: None,
            signature: None,
        })
    }
}

#[cfg(target_os = "macos")]
impl ClipboardSource for MacClipboard {
    async fn next_change(&mut self) -> Result<()> {
        loop {
            let bytes = read_capped(
                &self.program,
                &["-Prefer", "txt"],
                MAX_INLINE_TEXT.saturating_add(1),
            )
            .await?;
            let signature = content_hash(&bytes);
            self.bytes = Some(bytes);
            if self.signature.as_deref() != Some(signature.as_str()) {
                self.signature = Some(signature);
                return Ok(());
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    async fn types(&self) -> Result<Vec<String>> {
        Ok(vec!["text/plain;charset=utf-8".to_owned()])
    }

    async fn read(&self, _mime: &str) -> Result<Vec<u8>> {
        self.bytes
            .clone()
            .ok_or_else(|| CoreError::Invalid("the clipboard has not been read yet".into()))
    }
}

// ---- Backend choice ----------------------------------------------------------------------

/// The clipboard source this session uses; the supervisor only sees one type.
pub enum Source {
    #[cfg(target_os = "linux")]
    Wayland(WaylandClipboard),
    #[cfg(target_os = "linux")]
    X11(X11Clipboard),
    #[cfg(target_os = "macos")]
    Mac(MacClipboard),
}

#[cfg(target_os = "linux")]
impl Source {
    /// Starts the source the session supports.
    pub fn spawn() -> Result<Self> {
        match detect_backend().map_err(CoreError::Invalid)? {
            Backend::Wayland => WaylandClipboard::spawn().map(Self::Wayland),
            Backend::X11 => X11Clipboard::detect().map(Self::X11),
            Backend::MacOs => Err(CoreError::Invalid(
                "clipboard sync is only available on Linux and macOS".into(),
            )),
        }
    }
}

#[cfg(target_os = "macos")]
impl Source {
    /// Starts the source the session supports.
    pub fn spawn() -> Result<Self> {
        match detect_backend().map_err(CoreError::Invalid)? {
            Backend::MacOs => MacClipboard::detect().map(Self::Mac),
            _ => Err(CoreError::Invalid(
                "clipboard sync is only available on Linux and macOS".into(),
            )),
        }
    }
}

#[cfg(target_os = "linux")]
impl ClipboardSource for Source {
    async fn next_change(&mut self) -> Result<()> {
        match self {
            Self::Wayland(source) => source.next_change().await,
            Self::X11(source) => source.next_change().await,
        }
    }

    async fn types(&self) -> Result<Vec<String>> {
        match self {
            Self::Wayland(source) => source.types().await,
            Self::X11(source) => source.types().await,
        }
    }

    async fn read(&self, mime: &str) -> Result<Vec<u8>> {
        match self {
            Self::Wayland(source) => source.read(mime).await,
            Self::X11(source) => source.read(mime).await,
        }
    }
}

#[cfg(target_os = "macos")]
impl ClipboardSource for Source {
    async fn next_change(&mut self) -> Result<()> {
        match self {
            Self::Mac(source) => source.next_change().await,
        }
    }

    async fn types(&self) -> Result<Vec<String>> {
        match self {
            Self::Mac(source) => source.types().await,
        }
    }

    async fn read(&self, mime: &str) -> Result<Vec<u8>> {
        match self {
            Self::Mac(source) => source.read(mime).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backend_choice_prefers_wayland_then_x11_then_macos() {
        let wayland = Session {
            wayland: true,
            wl_paste: true,
            wl_copy: true,
            ..Session::default()
        };
        assert_eq!(choose_backend(&wayland), Ok(Backend::Wayland));
        // A Wayland session without its tools can still use X11 through XWayland.
        let without_tools = Session {
            wayland: true,
            display: true,
            xclip: true,
            ..Session::default()
        };
        assert_eq!(choose_backend(&without_tools), Ok(Backend::X11));
        let x11 = Session {
            display: true,
            xclip: true,
            ..Session::default()
        };
        assert_eq!(choose_backend(&x11), Ok(Backend::X11));
        let mac = Session {
            pbpaste: true,
            pbcopy: true,
            ..Session::default()
        };
        assert_eq!(choose_backend(&mac), Ok(Backend::MacOs));
        // A partial macOS install is not enough.
        let mac_partial = Session {
            pbpaste: true,
            ..Session::default()
        };
        assert!(choose_backend(&mac_partial).is_err());
    }

    #[test]
    fn backend_choice_explains_what_is_missing() {
        let nothing = Session::default();
        let reason = choose_backend(&nothing).err().unwrap_or_default();
        if cfg!(target_os = "macos") {
            assert!(reason.contains("pbpaste"), "{reason}");
        } else {
            assert!(reason.contains("no Wayland session"), "{reason}");
            assert!(reason.contains("xclip"), "{reason}");
        }

        let no_xclip = Session {
            display: true,
            ..Session::default()
        };
        assert!(
            choose_backend(&no_xclip)
                .err()
                .unwrap_or_default()
                .contains("xclip")
        );

        let no_wl_paste = Session {
            wayland: true,
            wl_copy: true,
            ..Session::default()
        };
        assert!(
            choose_backend(&no_wl_paste)
                .err()
                .unwrap_or_default()
                .contains("wl-paste")
        );
    }

    #[test]
    fn x11_targets_become_the_types_the_planner_knows() {
        let targets = parse_targets(
            "TARGETS\nMULTIPLE\nTIMESTAMP\nUTF8_STRING\nSTRING\nTEXT\nCOMPOUND_TEXT\n\
             text/plain;charset=utf-8\nimage/png\nx-kde-passwordManagerHint\n",
        );
        assert_eq!(
            targets,
            [
                "text/plain;charset=utf-8",
                "text/plain",
                "image/png",
                "x-kde-passwordmanagerhint",
            ]
        );
        // The same offer twice is one type.
        assert_eq!(
            parse_targets("UTF8_STRING\nUTF8_STRING\n"),
            ["text/plain;charset=utf-8"]
        );
        assert!(parse_targets(" \nTARGETS\n").is_empty());
    }

    #[test]
    fn x11_plans_reuse_the_shared_rules() {
        assert_eq!(
            plan(&parse_targets("TIMESTAMP\nUTF8_STRING\nimage/png\n")),
            Some(ReadPlan::Text {
                mime: "text/plain;charset=utf-8".into()
            })
        );
        assert_eq!(
            plan(&parse_targets("image/png\nimage/jpeg\n")),
            Some(ReadPlan::Image {
                mime: "image/png".into()
            })
        );
        // A password manager's hint makes the whole selection secret.
        assert_eq!(
            plan(&parse_targets("UTF8_STRING\nx-kde-passwordManagerHint\n")),
            None
        );
        assert_eq!(plan(&parse_targets("TARGETS\nTIMESTAMP\n")), None);
    }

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
