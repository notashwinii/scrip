//! "Share to Scrip": what other apps hand over through the system share sheet (Android's
//! `ACTION_SEND` and `ACTION_SEND_MULTIPLE`), turned into clips and files.
//!
//! The native side only collects what arrived ([`SharedEntry`]: text, or a stream URI with the
//! name, size and type its provider reports). Everything that decides what becomes of it is
//! here, in plain Rust that runs on any host: [`plan`] checks each entry (count, size, where a
//! stream comes from) and names files safely, and [`route`] adds the result through
//! [`Scrip`]. Streams are opened through a [`StreamOpener`] (the content resolver on Android,
//! a temp directory in tests), never by path.
//!
//! A stream is accepted only as a `content://` URI from another app's provider: a `file://`
//! URI, or one from this app's own provider, could make Scrip read its own private files (its
//! keys and database) and send them to every device in the mesh.
//!
//! iOS has no share sheet here: documents arrive as [`SharedEntry::Path`] (opened in place or
//! left by the "Drop to Scrip" Shortcut in the app's Inbox, listed by [`inbox_files`]), and
//! text arrives from a `scrip://drop` link through the same plan and route.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use scrip_core::files::{MAX_FILE_SIZE, format_size, sanitize_file_name};
use scrip_core::model::MAX_INLINE_TEXT;
use serde::Deserialize;

use crate::backend::FileSource;
use crate::commands::Scrip;
use crate::view::ItemView;

#[cfg(unix)]
pub use stream_socket::{
    MAX_STREAM_CHUNK, STREAM_ERROR_FRAME, STREAM_TOKEN_LEN, StreamListener, bind_stream_socket,
    cleanup_stream_sockets,
};

/// Most entries taken from one share; the rest are reported as not saved.
pub const MAX_SHARED_ENTRIES: usize = 100;
/// Longest shared text kept (a longer clip than [`MAX_INLINE_TEXT`] is saved as a text file).
pub const MAX_SHARED_TEXT: usize = 1024 * 1024;
/// Name of a text file made from a long shared text.
pub const LONG_TEXT_NAME: &str = "shared.txt";
/// Base name of a shared file whose provider gave no usable name.
const FALLBACK_STEM: &str = "shared";

/// One thing another app shared, as the native side received it.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum SharedEntry {
    /// Text (or a link: a lone http(s) URL is saved as one).
    Text { text: String },
    /// A stream to read through the content resolver; `name`, `size` and `mime` are what its
    /// provider claims and are not trusted.
    Stream {
        uri: String,
        #[serde(default)]
        name: Option<String>,
        #[serde(default, deserialize_with = "deserialize_optional_size")]
        size: Option<u64>,
        #[serde(default)]
        mime: Option<String>,
    },
    /// A local file the system opened in Scrip (iOS "Open in Scrip"), read by path. Only an
    /// absolute path is accepted; the file is read by this process, never sent a stream.
    Path {
        path: String,
        #[serde(default)]
        name: Option<String>,
        #[serde(default, deserialize_with = "deserialize_optional_size")]
        size: Option<u64>,
    },
}

/// Accepts signed integers such as Android's `OpenableColumns.SIZE = -1` (unknown size) and
/// turns negatives into `None` instead of failing the batch.
fn deserialize_optional_size<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum RawSize {
        Unsigned(u64),
        Signed(i64),
    }

    match Option::<RawSize>::deserialize(deserializer)? {
        None => Ok(None),
        Some(RawSize::Unsigned(n)) => Ok(Some(n)),
        Some(RawSize::Signed(n)) => Ok(u64::try_from(n).ok()),
    }
}

/// Everything waiting since the last time the native side was asked.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SharedBatch {
    pub entries: Vec<SharedEntry>,
    pub dropped: usize,
    pub oversized_texts: usize,
    pub malformed: usize,
}

impl SharedBatch {
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
            && self.dropped == 0
            && self.oversized_texts == 0
            && self.malformed == 0
    }
}

impl<'de> Deserialize<'de> for SharedBatch {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct RawBatch {
            #[serde(default)]
            entries: Vec<serde_json::Value>,
            #[serde(default)]
            dropped: usize,
            #[serde(default)]
            oversized_texts: usize,
        }

        let raw = RawBatch::deserialize(deserializer)?;
        let mut entries = Vec::with_capacity(raw.entries.len());
        let mut malformed = 0usize;
        for item in raw.entries {
            match serde_json::from_value::<SharedEntry>(item) {
                Ok(entry) => entries.push(entry),
                Err(e) => {
                    tracing::warn!(error = %e, "ignoring unreadable shared entry");
                    malformed = malformed.saturating_add(1);
                }
            }
        }
        Ok(Self {
            entries,
            dropped: raw.dropped,
            oversized_texts: raw.oversized_texts,
            malformed,
        })
    }
}

/// What to do with one shared entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShareAction {
    /// Add as a clip (the core makes a lone http(s) URL a link).
    Text(String),
    /// Text too long for a clip, kept as a text file.
    TextFile { name: String, text: String },
    /// Read the stream at `uri` into a file item called `name`.
    File {
        uri: String,
        name: String,
        /// What the provider claims (shown when asking; the limit is enforced while reading).
        size: Option<u64>,
    },
    /// Add the local file at `path` (an opened document), read by this process.
    Path {
        path: PathBuf,
        name: String,
        /// The size read from the file, when known.
        size: Option<u64>,
    },
    /// Not saved, and why (shown to the person).
    Refuse(String),
}

/// Decides what becomes of each entry of a share. `own_package` is this app's id: streams from
/// its own content providers are refused (see the module docs).
pub fn plan(entries: Vec<SharedEntry>, own_package: &str) -> Vec<ShareAction> {
    plan_batch(
        SharedBatch {
            entries,
            ..Default::default()
        },
        own_package,
    )
}

/// Decides what becomes of each entry of a batch, including counts dropped or refused before
/// reaching Rust (excess entries, over-long texts, unreadable payloads).
pub fn plan_batch(batch: SharedBatch, own_package: &str) -> Vec<ShareAction> {
    let total = batch.entries.len();
    let mut actions: Vec<ShareAction> = batch
        .entries
        .into_iter()
        .take(MAX_SHARED_ENTRIES)
        .filter_map(|entry| plan_one(entry, own_package))
        .collect();
    let left_out = total
        .saturating_sub(MAX_SHARED_ENTRIES)
        .saturating_add(batch.dropped);
    if left_out > 0 {
        actions.push(ShareAction::Refuse(format!(
            "only {MAX_SHARED_ENTRIES} items are taken from one share; {left_out} were left out"
        )));
    }
    if batch.oversized_texts == 1 {
        actions.push(ShareAction::Refuse(format!(
            "the shared text is longer than {}",
            format_size(MAX_SHARED_TEXT as u64)
        )));
    } else if batch.oversized_texts > 1 {
        actions.push(ShareAction::Refuse(format!(
            "{} shared texts are longer than {}",
            batch.oversized_texts,
            format_size(MAX_SHARED_TEXT as u64)
        )));
    }
    if batch.malformed == 1 {
        actions.push(ShareAction::Refuse(
            "a shared item could not be read".to_owned(),
        ));
    } else if batch.malformed > 1 {
        actions.push(ShareAction::Refuse(format!(
            "{} shared items could not be read",
            batch.malformed
        )));
    }
    actions
}

fn plan_one(entry: SharedEntry, own_package: &str) -> Option<ShareAction> {
    match entry {
        SharedEntry::Text { text } => {
            if text.trim().is_empty() {
                return None;
            }
            Some(if text.len() > MAX_SHARED_TEXT {
                ShareAction::Refuse(format!(
                    "the shared text is longer than {}",
                    format_size(MAX_SHARED_TEXT as u64)
                ))
            } else if text.len() > MAX_INLINE_TEXT {
                ShareAction::TextFile {
                    name: LONG_TEXT_NAME.to_owned(),
                    text,
                }
            } else {
                ShareAction::Text(text)
            })
        }
        SharedEntry::Stream {
            uri,
            name,
            size,
            mime,
        } => {
            let name = shared_file_name(name.as_deref(), mime.as_deref());
            if let Err(why) = check_stream_uri(&uri, own_package) {
                return Some(ShareAction::Refuse(format!("{name}: {why}")));
            }
            if let Some(size) = size
                && size > MAX_FILE_SIZE
            {
                return Some(ShareAction::Refuse(format!(
                    "{name} is larger than the {} limit",
                    format_size(MAX_FILE_SIZE)
                )));
            }
            Some(ShareAction::File { uri, name, size })
        }
        SharedEntry::Path { path, name, size } => {
            let name = shared_file_name(name.as_deref(), None);
            let path = PathBuf::from(path);
            if !path.is_absolute() {
                return Some(ShareAction::Refuse(format!(
                    "{name}: only files opened from the system can be added"
                )));
            }
            if let Some(size) = size
                && size > MAX_FILE_SIZE
            {
                return Some(ShareAction::Refuse(format!(
                    "{name} is larger than the {} limit",
                    format_size(MAX_FILE_SIZE)
                )));
            }
            Some(ShareAction::Path { path, name, size })
        }
    }
}

/// A [`SharedEntry::Path`] for a regular file, with its name and size. Directories, symlinks
/// and unreadable paths are ignored, so an opened document is either a plain file or nothing.
///
/// The file is opened exactly as it will be read ([`crate::backend::open_regular_file`]: no
/// symlink followed, metadata from the open handle), so a path swapped for a symlink after it
/// was listed is refused at the open rather than read.
pub fn path_entry(path: &std::path::Path) -> Option<SharedEntry> {
    let file = crate::backend::open_regular_file(path).ok()?;
    let size = file.metadata().ok()?.len();
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty());
    Some(SharedEntry::Path {
        path: path.to_string_lossy().into_owned(),
        name,
        size: Some(size),
    })
}

/// The regular files the iOS Shortcut left for `scrip://import`: at most
/// [`MAX_SHARED_ENTRIES`], in name order, so what one import takes is bounded and the same
/// every time. Directories, symlinks and unreadable entries are left behind (and an empty
/// list is returned for a missing or unreadable directory).
pub fn inbox_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path_entry(path).is_some())
        .collect();
    files.sort();
    files.truncate(MAX_SHARED_ENTRIES);
    files
}

/// Accepts only `content://` URIs from another app's provider.
///
/// The authority must be a plain provider name (letters, digits, `.`, `_`, `-`): Android
/// percent-decodes authorities and strips a `user@` prefix before finding the provider, so an
/// encoded (`scrip%2Efileprovider`), prefixed (`0@…`) or port-carrying form could otherwise
/// name this app's own provider while passing the comparison below.
pub fn check_stream_uri(uri: &str, own_package: &str) -> Result<(), String> {
    let parsed = url::Url::parse(uri).map_err(|_| "not a shareable address".to_owned())?;
    if parsed.scheme() != "content" {
        return Err(format!(
            "{}: addresses are not accepted, only shared content",
            parsed.scheme()
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() || parsed.port().is_some() {
        return Err("the shared content names its provider oddly".to_owned());
    }
    let authority = parsed
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| "the shared content has no provider".to_owned())?
        .to_ascii_lowercase();
    if !authority
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err("the shared content names its provider oddly".to_owned());
    }
    let authority = authority.trim_end_matches('.');
    let own = own_package.to_ascii_lowercase();
    if authority == own || authority.starts_with(&format!("{own}.")) {
        return Err("Scrip does not share its own files with itself".to_owned());
    }
    Ok(())
}

/// A safe file name for a shared stream: the provider's display name made safe (no separators,
/// controls, hidden-file dots or over-long names), given an extension from its type if it has
/// none.
pub fn shared_file_name(name: Option<&str>, mime: Option<&str>) -> String {
    let given = name.map(str::trim).filter(|n| !n.is_empty());
    let base = sanitize_file_name(given.unwrap_or(FALLBACK_STEM));
    let has_extension = base
        .rsplit_once('.')
        .is_some_and(|(stem, ext)| !stem.is_empty() && !ext.is_empty());
    match mime.and_then(extension_for) {
        Some(ext) if !has_extension => sanitize_file_name(&format!("{base}.{ext}")),
        _ => base,
    }
}

/// A file extension for common MIME types (parameters such as `; charset=…` ignored).
pub fn extension_for(mime: &str) -> Option<&'static str> {
    let essence = mime.split(';').next()?.trim().to_ascii_lowercase();
    let ext = match essence.as_str() {
        "image/jpeg" => "jpg",
        "image/png" => "png",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/heic" => "heic",
        "image/avif" => "avif",
        "application/pdf" => "pdf",
        "text/plain" => "txt",
        "text/markdown" => "md",
        "text/csv" => "csv",
        "text/html" => "html",
        "application/json" => "json",
        "application/zip" => "zip",
        "audio/mpeg" => "mp3",
        "audio/ogg" => "ogg",
        "video/mp4" => "mp4",
        "video/webm" => "webm",
        "video/quicktime" => "mov",
        _ => return None,
    };
    Some(ext)
}

/// Future resolving to an open stream or file for one shared URI.
pub type OpenFuture<'a> = Pin<Box<dyn Future<Output = std::io::Result<FileSource>> + Send + 'a>>;

/// Opens a shared stream for reading.
pub trait StreamOpener: Send + Sync {
    fn open<'a>(&'a self, uri: &'a str) -> OpenFuture<'a>;
}

/// An opener for batches that only ever contain text and local paths (opened documents).
/// A stream that unexpectedly appears is refused rather than read.
pub struct NoStreams;

impl StreamOpener for NoStreams {
    fn open<'a>(&'a self, uri: &'a str) -> OpenFuture<'a> {
        Box::pin(async move {
            Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                format!("{uri} cannot be opened here"),
            ))
        })
    }
}

/// Serializes the system dialog that confirms a share or an opened document, so two quick
/// arrivals never stack prompts.
#[derive(Default)]
pub struct PromptGate(tokio::sync::Mutex<()>);

impl PromptGate {
    pub async fn lock(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.0.lock().await
    }
}

/// What a share achieved.
#[derive(Debug, Default)]
pub struct ShareReport {
    pub saved: Vec<ItemView>,
    /// Local files that were added, in the order they were saved (the Inbox import removes
    /// exactly these afterwards).
    pub saved_paths: Vec<PathBuf>,
    /// Why each entry that was not saved was not.
    pub failed: Vec<String>,
}

impl ShareReport {
    /// The one line shown to the person (a toast on Android); `None` when nothing was shared.
    pub fn summary(&self) -> Option<String> {
        summary_line(self.saved.len(), &self.failed)
    }
}

/// The toast for `saved` items saved and `failed` reasons for the rest.
pub fn summary_line(saved: usize, failed: &[String]) -> Option<String> {
    let first = failed.first().map_or("", String::as_str);
    match (saved, failed.len()) {
        (0, 0) => None,
        (1, 0) => Some("Saved to Scrip".to_owned()),
        (n, 0) => Some(format!("Saved {n} items to Scrip")),
        (0, _) => Some(format!("Not saved: {first}")),
        (n, f) => Some(format!("Saved {n} of {} to Scrip. {first}", n + f)),
    }
}

/// Carries out `actions` against `scrip`, one at a time, opening streams through `opener` on a
/// blocking thread (the content resolver may be slow, and on Android calls into Java).
pub async fn route(
    scrip: &Scrip,
    actions: Vec<ShareAction>,
    opener: Arc<dyn StreamOpener>,
) -> ShareReport {
    let mut report = ShareReport::default();
    for action in actions {
        let mut saved_path = None;
        let added = match action {
            ShareAction::Text(text) => scrip.add_text(text).await.map_err(|e| e.message),
            ShareAction::TextFile { name, text } => scrip
                .add_stream(&name, FileSource::Bytes(text.into_bytes()))
                .await
                .map_err(|e| e.message),
            ShareAction::File { uri, name, .. } => match opener.open(&uri).await {
                Ok(source) => scrip
                    .add_stream(&name, source)
                    .await
                    .map_err(|e| format!("{name}: {}", e.message)),
                Err(e) => Err(format!("{name} could not be read: {e}")),
            },
            ShareAction::Path { path, name, .. } => {
                let added = scrip
                    .add_file_as(&path, &name)
                    .await
                    .map_err(|e| format!("{name}: {}", e.message));
                if added.is_ok() {
                    saved_path = Some(path);
                }
                added
            }
            ShareAction::Refuse(why) => Err(why),
        };
        match added {
            Ok(item) => {
                report.saved.push(item);
                if let Some(path) = saved_path {
                    report.saved_paths.push(path);
                }
            }
            Err(why) => {
                tracing::warn!(reason = %why, "a shared item was not saved");
                report.failed.push(why);
            }
        }
    }
    report
}

/// Most items listed one by one when asking; the rest are counted.
pub const MAX_LISTED: usize = 10;
/// Longest text preview shown when asking, in characters.
pub const PREVIEW_CHARS: usize = 80;

/// The question put to the person before anything shared is saved, listing exactly what
/// [`confirm_and_route`] will save: a preview of each text (cleaned and cut short), each file's
/// name and claimed size, the count and the total. `None` when nothing could be saved (only
/// refusals), so there is nothing to ask.
pub fn confirmation_text(actions: &[ShareAction]) -> Option<String> {
    let mut lines = Vec::new();
    let (mut count, mut total, mut has_files, mut unknown) = (0usize, 0u64, false, false);
    for action in actions {
        let line = match action {
            ShareAction::Text(text) => {
                total = total.saturating_add(text.len() as u64);
                format!("• Text: “{}”", preview(text))
            }
            ShareAction::TextFile { name, text } => {
                total = total.saturating_add(text.len() as u64);
                format!(
                    "• Text, as file {name} ({}): “{}”",
                    format_size(text.len() as u64),
                    preview(text)
                )
            }
            ShareAction::File { name, size, .. } | ShareAction::Path { name, size, .. } => {
                has_files = true;
                let size = match size {
                    Some(size) => {
                        total = total.saturating_add(*size);
                        format!("{} reported", format_size(*size))
                    }
                    None => {
                        unknown = true;
                        "size unknown".to_owned()
                    }
                };
                format!("• File: {} ({size})", preview(name))
            }
            ShareAction::Refuse(_) => continue,
        };
        count += 1;
        if lines.len() < MAX_LISTED {
            lines.push(line);
        }
    }
    if count == 0 {
        return None;
    }
    if count > MAX_LISTED {
        lines.push(format!("…and {} more", count - MAX_LISTED));
    }
    let refused = actions
        .iter()
        .filter(|a| matches!(a, ShareAction::Refuse(_)))
        .count();
    let items = if count == 1 {
        "1 item".to_owned()
    } else {
        format!("{count} items")
    };
    let summary_size = if has_files {
        let limit = format_size(MAX_FILE_SIZE);
        if unknown && total == 0 {
            format!("size unknown (up to {limit} per file)")
        } else if unknown {
            format!(
                "{} reported plus files of unknown size (up to {limit} per file)",
                format_size(total)
            )
        } else {
            format!("{} reported (up to {limit} per file)", format_size(total))
        }
    } else {
        format_size(total)
    };
    let mut text = format!(
        "Another app shared this with Scrip. Save it? It will sync to every device in your \
         mesh.\n\n{}\n\n{items}, {summary_size}",
        lines.join("\n"),
    );
    if refused > 0 {
        text.push_str(&format!("\n{refused} other item(s) cannot be saved."));
    }
    Some(text)
}

/// One line of untrusted text, safe to show: controls, direction marks and invisible
/// characters become spaces, runs of whitespace one space, and it is cut to
/// [`PREVIEW_CHARS`] characters.
pub fn preview(text: &str) -> String {
    let cleaned: String = text
        .chars()
        .map(|c| {
            if crate::commands::is_deceptive(c) {
                ' '
            } else {
                c
            }
        })
        .collect();
    let words = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if words.chars().count() > PREVIEW_CHARS {
        let cut: String = words.chars().take(PREVIEW_CHARS - 1).collect();
        format!("{}…", cut.trim_end())
    } else {
        words
    }
}

/// Asks the person (through `confirm`, a system dialog in the app that script in the window
/// cannot answer) before saving anything shared. On "Save to Scrip" the planned actions are
/// routed exactly as listed; on "Cancel" nothing is read or saved. Returns `None` when the
/// person cancelled, else what was saved (refusals only: nothing is asked).
pub async fn confirm_and_route<F, Fut>(
    scrip: &Scrip,
    actions: Vec<ShareAction>,
    opener: Arc<dyn StreamOpener>,
    confirm: F,
) -> Option<ShareReport>
where
    F: FnOnce(String) -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    if let Some(question) = confirmation_text(&actions)
        && !confirm(question).await
    {
        return None;
    }
    Some(route(scrip, actions, opener).await)
}

#[cfg(unix)]
mod stream_socket {
    use std::fmt::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use bytes::BytesMut;
    use tokio::io::AsyncReadExt;
    use tokio::net::{UnixListener, UnixStream};

    use crate::backend::ByteStream;

    /// Length in bytes of the handshake token required on each single-use stream connection.
    pub const STREAM_TOKEN_LEN: usize = 32;
    /// Largest payload chunk accepted per frame (headroom over the 64 KiB reader chunks).
    pub const MAX_STREAM_CHUNK: usize = 256 * 1024;
    /// Frame header sentinel sent by the peer when the underlying stream fails mid-read.
    pub const STREAM_ERROR_FRAME: u32 = u32::MAX;

    /// Single-use local Unix socket waiting for one content stream. Unlinks the socket file on
    /// accept or when dropped.
    pub struct StreamListener {
        listener: UnixListener,
        path: PathBuf,
        token: [u8; STREAM_TOKEN_LEN],
    }

    impl StreamListener {
        pub fn socket_path(&self) -> &Path {
            &self.path
        }

        pub fn token_hex(&self) -> String {
            let mut out = String::with_capacity(self.token.len() * 2);
            for b in self.token {
                let _ = write!(out, "{b:02x}");
            }
            out
        }

        /// Waits at most `timeout` for the writer to connect and send the 32-byte token, unlinks
        /// the socket file immediately, and returns the framed stream of payload chunks.
        pub async fn accept(mut self, timeout: Duration) -> std::io::Result<ByteStream> {
            let (mut stream, _) = tokio::time::timeout(timeout, self.listener.accept())
                .await
                .map_err(|_| {
                    std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "timed out waiting for the stream",
                    )
                })??;
            let _ = std::fs::remove_file(&self.path);
            self.path.clear();

            let mut offered = [0u8; STREAM_TOKEN_LEN];
            tokio::time::timeout(timeout, stream.read_exact(&mut offered))
                .await
                .map_err(|_| {
                    std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "timed out waiting for stream authentication",
                    )
                })??;
            let diff = offered
                .iter()
                .zip(self.token.iter())
                .fold(0u8, |acc, (a, b)| acc | (a ^ b));
            if diff != 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "unexpected stream client",
                ));
            }
            Ok(framed_stream(stream))
        }
    }

    impl Drop for StreamListener {
        fn drop(&mut self) {
            if !self.path.as_os_str().is_empty() {
                let _ = std::fs::remove_file(&self.path);
            }
        }
    }

    /// Creates `dir` (`0700`) if needed and binds a fresh single-use Unix socket inside it.
    pub fn bind_stream_socket(dir: &Path) -> std::io::Result<StreamListener> {
        std::fs::create_dir_all(dir)?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        let name: [u8; 8] = scrip_core::random_bytes().map_err(std::io::Error::other)?;
        let token: [u8; STREAM_TOKEN_LEN] =
            scrip_core::random_bytes().map_err(std::io::Error::other)?;
        let mut hex_name = String::with_capacity(name.len() * 2 + 7);
        hex_name.push_str("s-");
        for b in name {
            let _ = write!(hex_name, "{b:02x}");
        }
        hex_name.push_str(".sock");
        let path = dir.join(hex_name);
        let listener = UnixListener::bind(&path)?;
        Ok(StreamListener {
            listener,
            path,
            token,
        })
    }

    /// Removes stale `*.sock` files left behind in `dir` after a crash.
    pub fn cleanup_stream_sockets(dir: &Path) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_some_and(|e| e == "sock") {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    fn framed_stream(stream: UnixStream) -> ByteStream {
        Box::pin(futures_util::stream::try_unfold(
            stream,
            |mut stream| async move {
                let mut header = [0u8; 4];
                if let Err(e) = stream.read_exact(&mut header).await {
                    return Err(if e.kind() == std::io::ErrorKind::UnexpectedEof {
                        std::io::Error::new(
                            std::io::ErrorKind::UnexpectedEof,
                            "the provider stopped sending the file",
                        )
                    } else {
                        e
                    });
                }
                let len = u32::from_be_bytes(header);
                if len == 0 {
                    return Ok(None);
                }
                if len == STREAM_ERROR_FRAME {
                    return Err(std::io::Error::other(
                        "the provider failed while reading the file",
                    ));
                }
                let len = usize::try_from(len).map_err(|_| {
                    std::io::Error::new(std::io::ErrorKind::InvalidData, "stream chunk too large")
                })?;
                if len > MAX_STREAM_CHUNK {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "stream chunk exceeded limit",
                    ));
                }
                let mut buf = BytesMut::zeroed(len);
                stream.read_exact(&mut buf).await.map_err(|e| {
                    if e.kind() == std::io::ErrorKind::UnexpectedEof {
                        std::io::Error::new(
                            std::io::ErrorKind::UnexpectedEof,
                            "the provider stopped sending the file",
                        )
                    } else {
                        e
                    }
                })?;
                Ok(Some((buf.freeze(), stream)))
            },
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OWN: &str = "com.ashwini.scrip";

    fn stream(uri: &str, name: Option<&str>, size: Option<u64>, mime: Option<&str>) -> SharedEntry {
        SharedEntry::Stream {
            uri: uri.into(),
            name: name.map(Into::into),
            size,
            mime: mime.map(Into::into),
        }
    }

    #[test]
    fn the_native_payload_parses_resiliently() -> Result<(), serde_json::Error> {
        let batch: SharedBatch = serde_json::from_str(
            r#"{"entries":[
                {"kind":"text","text":"https://example.com/a"},
                {"kind":"stream","uri":"content://media/external/images/1","name":"IMG_1.jpg","size":42,"mime":"image/jpeg"},
                {"kind":"stream","uri":"content://media/external/docs/2","size":-1},
                {"kind":"path","path":"/var/mobile/Inbox/notes.txt","name":"notes.txt","size":12},
                {"kind":"blob"},
                {"kind":"stream","uri":"content://x/y"}
            ],"dropped":3,"oversizedTexts":1}"#,
        )?;
        assert_eq!(
            batch.entries,
            vec![
                SharedEntry::Text {
                    text: "https://example.com/a".into()
                },
                stream(
                    "content://media/external/images/1",
                    Some("IMG_1.jpg"),
                    Some(42),
                    Some("image/jpeg")
                ),
                stream("content://media/external/docs/2", None, None, None),
                SharedEntry::Path {
                    path: "/var/mobile/Inbox/notes.txt".into(),
                    name: Some("notes.txt".into()),
                    size: Some(12),
                },
                stream("content://x/y", None, None, None),
            ]
        );
        assert_eq!(batch.dropped, 3);
        assert_eq!(batch.oversized_texts, 1);
        assert_eq!(batch.malformed, 1);
        let empty: SharedBatch = serde_json::from_str("{}")?;
        assert!(empty.is_empty());
        Ok(())
    }

    #[test]
    fn text_and_links_become_clips_and_blank_text_is_dropped() {
        let actions = plan(
            vec![
                SharedEntry::Text {
                    text: "https://example.com/?utm_source=x".into(),
                },
                SharedEntry::Text {
                    text: "  a note  ".into(),
                },
                SharedEntry::Text {
                    text: " \n\t ".into(),
                },
            ],
            OWN,
        );
        assert_eq!(
            actions,
            vec![
                ShareAction::Text("https://example.com/?utm_source=x".into()),
                ShareAction::Text("  a note  ".into()),
            ]
        );
    }

    #[test]
    fn long_text_becomes_a_file_and_huge_text_is_refused() {
        let long = "x".repeat(MAX_INLINE_TEXT + 1);
        let exact = "y".repeat(MAX_INLINE_TEXT);
        let huge = "z".repeat(MAX_SHARED_TEXT + 1);
        let actions = plan(
            vec![
                SharedEntry::Text { text: long.clone() },
                SharedEntry::Text {
                    text: exact.clone(),
                },
                SharedEntry::Text { text: huge },
            ],
            OWN,
        );
        assert_eq!(actions.len(), 3);
        assert_eq!(
            actions[0],
            ShareAction::TextFile {
                name: LONG_TEXT_NAME.into(),
                text: long
            }
        );
        assert_eq!(actions[1], ShareAction::Text(exact));
        assert!(matches!(&actions[2], ShareAction::Refuse(why) if why.contains("longer than")));
    }

    #[test]
    fn streams_must_be_content_from_another_app() {
        assert!(check_stream_uri("content://com.android.providers.media/x/1", OWN).is_ok());
        assert!(check_stream_uri("content://com.ashwini.scripted.files/1", OWN).is_ok());
        for bad in [
            "file:///data/data/com.ashwini.scrip/files/scrip/scrip.db",
            "content://com.ashwini.scrip.fileprovider/my_cache_images/x",
            "content://COM.ASHWINI.SCRIP/x",
            "content://com.ashwini.scrip%2Efileprovider/my_cache_images/x",
            "content://com%2Eashwini%2Escrip.fileprovider/x",
            "content://0@com.ashwini.scrip.fileprovider/x",
            "content://user:pw@com.android.providers.media/x",
            "content://com.ashwini.scrip.fileprovider:80/x",
            "content://com.ashwini.scrip./x",
            "content://com.ashwini.scrip.fileprovider./x",
            "content:///no-authority",
            "https://example.com/file.pdf",
            "not a uri",
            "",
        ] {
            assert!(check_stream_uri(bad, OWN).is_err(), "{bad}");
        }
        let actions = plan(
            vec![stream(
                "file:///data/data/com.ashwini.scrip/files/scrip/meta",
                Some("meta"),
                Some(10),
                None,
            )],
            OWN,
        );
        assert!(matches!(&actions[..], [ShareAction::Refuse(why)] if why.starts_with("meta:")));
    }

    #[test]
    fn oversized_streams_are_refused_before_reading() {
        let actions = plan(
            vec![
                stream(
                    "content://p/1",
                    Some("big.iso"),
                    Some(MAX_FILE_SIZE + 1),
                    None,
                ),
                stream("content://p/2", Some("ok.iso"), Some(MAX_FILE_SIZE), None),
                stream("content://p/3", Some("unknown.bin"), None, None),
            ],
            OWN,
        );
        assert!(
            matches!(&actions[0], ShareAction::Refuse(why) if why.starts_with("big.iso is larger"))
        );
        assert_eq!(
            actions[1],
            ShareAction::File {
                uri: "content://p/2".into(),
                name: "ok.iso".into(),
                size: Some(MAX_FILE_SIZE)
            }
        );
        assert_eq!(
            actions[2],
            ShareAction::File {
                uri: "content://p/3".into(),
                name: "unknown.bin".into(),
                size: None
            }
        );
    }

    #[test]
    fn opened_files_are_planned_as_paths() {
        let actions = plan(
            vec![SharedEntry::Path {
                path: "/var/mobile/Containers/Data/Application/ABC/Documents/Inbox/photo.png"
                    .into(),
                name: Some("photo.png".into()),
                size: Some(4096),
            }],
            OWN,
        );
        assert_eq!(
            actions,
            vec![ShareAction::Path {
                path: "/var/mobile/Containers/Data/Application/ABC/Documents/Inbox/photo.png"
                    .into(),
                name: "photo.png".into(),
                size: Some(4096),
            }]
        );
    }

    #[test]
    fn opened_paths_must_be_absolute_regular_and_small_enough() {
        let actions = plan(
            vec![
                SharedEntry::Path {
                    path: "relative/notes.txt".into(),
                    name: Some("notes.txt".into()),
                    size: Some(1),
                },
                SharedEntry::Path {
                    path: "/tmp/big.iso".into(),
                    name: Some("big.iso".into()),
                    size: Some(MAX_FILE_SIZE + 1),
                },
                SharedEntry::Path {
                    path: "/tmp/tiny".into(),
                    name: None,
                    size: Some(1),
                },
            ],
            OWN,
        );
        assert!(
            matches!(&actions[0], ShareAction::Refuse(why) if why.contains("opened from the system"))
        );
        assert!(
            matches!(&actions[1], ShareAction::Refuse(why) if why.starts_with("big.iso is larger"))
        );
        assert_eq!(
            actions[2],
            ShareAction::Path {
                path: "/tmp/tiny".into(),
                name: "shared".into(),
                size: Some(1),
            }
        );
    }

    #[test]
    fn an_opened_file_is_listed_in_the_question() -> Result<(), &'static str> {
        let actions = plan(
            vec![SharedEntry::Path {
                path: "/var/mobile/Inbox/report.pdf".into(),
                name: Some("report.pdf".into()),
                size: Some(2048),
            }],
            OWN,
        );
        let text = confirmation_text(&actions).ok_or("nothing to ask")?;
        assert!(
            text.contains("• File: report.pdf (2.0 KiB reported)"),
            "{text}"
        );
        Ok(())
    }

    #[test]
    fn path_entries_are_regular_files_only() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("notes.txt");
        std::fs::write(&file, b"hi")?;
        let entry = path_entry(&file).ok_or("no entry")?;
        assert!(matches!(entry, SharedEntry::Path { size: Some(2), .. }));
        assert!(path_entry(dir.path()).is_none());
        assert!(path_entry(&dir.path().join("missing")).is_none());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_not_opened() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("real.txt");
        std::fs::write(&file, b"hi")?;
        let link = dir.path().join("link.txt");
        std::os::unix::fs::symlink(&file, &link)?;
        assert!(path_entry(&link).is_none());
        Ok(())
    }

    #[test]
    fn the_inbox_is_taken_in_name_order() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let inbox = dir.path().join("Inbox");
        std::fs::create_dir(&inbox)?;
        for name in ["b.txt", "a.png", "c.pdf"] {
            std::fs::write(inbox.join(name), b"x")?;
        }
        std::fs::create_dir(inbox.join("folder"))?;
        assert_eq!(
            inbox_files(&inbox),
            vec![
                inbox.join("a.png"),
                inbox.join("b.txt"),
                inbox.join("c.pdf")
            ]
        );
        // Nothing to take, or no Inbox at all: an empty list, never an error.
        assert!(inbox_files(&inbox.join("missing")).is_empty());
        std::fs::remove_file(inbox.join("a.png"))?;
        std::fs::remove_file(inbox.join("b.txt"))?;
        std::fs::remove_file(inbox.join("c.pdf"))?;
        assert!(inbox_files(&inbox).is_empty());
        Ok(())
    }

    #[test]
    fn the_inbox_takes_at_most_a_share() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        for i in 0..MAX_SHARED_ENTRIES + 5 {
            std::fs::write(dir.path().join(format!("{i:03}.txt")), b"x")?;
        }
        let files = inbox_files(dir.path());
        assert_eq!(files.len(), MAX_SHARED_ENTRIES);
        assert_eq!(files.first(), Some(&dir.path().join("000.txt")));
        assert_eq!(
            files.last(),
            Some(
                &dir.path()
                    .join(format!("{:03}.txt", MAX_SHARED_ENTRIES - 1))
            )
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn the_inbox_skips_symlinks() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let real = dir.path().join("real.txt");
        std::fs::write(&real, b"hi")?;
        std::os::unix::fs::symlink(&real, dir.path().join("link.txt"))?;
        assert_eq!(inbox_files(dir.path()), vec![real]);
        Ok(())
    }

    #[test]
    fn the_question_lists_exactly_what_will_be_saved() -> Result<(), &'static str> {
        let actions = plan(
            vec![
                SharedEntry::Text {
                    text: "line one\nline\u{202E} two\u{1b}[2J".into(),
                },
                stream("content://p/1", Some("IMG_1.jpg"), Some(2048), None),
                stream("content://p/2", Some("clip"), None, Some("video/mp4")),
                stream("file:///etc/passwd", Some("passwd"), None, None),
            ],
            OWN,
        );
        let text = confirmation_text(&actions).ok_or("nothing to ask")?;
        assert!(text.contains("• Text: “line one line two [2J”"), "{text}");
        assert!(
            text.contains("• File: IMG_1.jpg (2.0 KiB reported)"),
            "{text}"
        );
        assert!(text.contains("• File: clip.mp4 (size unknown)"), "{text}");
        assert!(
            text.contains(
                "3 items, 2.0 KiB reported plus files of unknown size (up to 1.0 GiB per file)"
            ),
            "{text}"
        );
        assert!(text.contains("1 other item(s) cannot be saved"), "{text}");
        assert!(!text.contains("passwd"), "{text}");
        assert!(!text.chars().any(|c| c == '\u{202E}' || c == '\u{1b}'));
        // Only refusals: nothing to ask.
        let refused = plan(vec![stream("file:///x", None, None, None)], OWN);
        assert_eq!(confirmation_text(&refused), None);

        // Files whose size is completely unknown avoid implying "0 B reported".
        let unknown_only = plan(
            vec![stream("content://p/1", Some("doc.pdf"), None, None)],
            OWN,
        );
        let unknown_text = confirmation_text(&unknown_only).ok_or("nothing to ask")?;
        assert!(
            unknown_text.contains("1 item, size unknown (up to 1.0 GiB per file)"),
            "{unknown_text}"
        );

        // Reported-size-only file batch omits "plus files of unknown size".
        let reported_only = plan(
            vec![stream("content://p/1", Some("doc.pdf"), Some(4096), None)],
            OWN,
        );
        let reported_text = confirmation_text(&reported_only).ok_or("nothing to ask")?;
        assert!(
            reported_text.contains("1 item, 4.0 KiB reported (up to 1.0 GiB per file)"),
            "{reported_text}"
        );

        // Text-only batch prints exact text length without "reported".
        let text_only = plan(
            vec![SharedEntry::Text {
                text: "hello".into(),
            }],
            OWN,
        );
        let text_only_prompt = confirmation_text(&text_only).ok_or("nothing to ask")?;
        assert!(
            text_only_prompt.contains("1 item, 5 B"),
            "{text_only_prompt}"
        );
        assert!(!text_only_prompt.contains("reported"), "{text_only_prompt}");

        // Preview strips full Unicode Cf range (soft hyphen, Mongolian vowel sep, interlinear, tag).
        let sneak = "he\u{00AD}ll\u{180E}o\u{FFF9}\u{E0041}world";
        let shown = preview(sneak);
        assert_eq!(shown, "he ll o world");
        Ok(())
    }

    #[test]
    fn long_shares_are_summarised() -> Result<(), &'static str> {
        let entries = (0..MAX_LISTED + 5)
            .map(|i| SharedEntry::Text {
                text: format!("clip {i} {}", "word ".repeat(40)),
            })
            .collect();
        let text = confirmation_text(&plan(entries, OWN)).ok_or("nothing to ask")?;
        assert_eq!(text.matches("• Text").count(), MAX_LISTED);
        assert!(text.contains("…and 5 more"), "{text}");
        assert!(text.contains(&format!("{} items", MAX_LISTED + 5)));
        let long = preview(&"é".repeat(500));
        assert_eq!(long.chars().count(), PREVIEW_CHARS);
        assert!(long.ends_with('…'));
        Ok(())
    }

    #[test]
    fn a_share_takes_at_most_the_limit() {
        let entries = (0..MAX_SHARED_ENTRIES + 3)
            .map(|i| SharedEntry::Text {
                text: format!("clip {i}"),
            })
            .collect();
        let actions = plan(entries, OWN);
        assert_eq!(actions.len(), MAX_SHARED_ENTRIES + 1);
        assert!(
            matches!(actions.last(), Some(ShareAction::Refuse(why)) if why.contains("3 were left out"))
        );

        let batch = SharedBatch {
            entries: vec![SharedEntry::Text { text: "ok".into() }],
            dropped: 2,
            oversized_texts: 2,
            malformed: 1,
        };
        let batch_actions = plan_batch(batch, OWN);
        assert_eq!(batch_actions.len(), 4);
        assert!(
            matches!(&batch_actions[1], ShareAction::Refuse(why) if why.contains("2 were left out"))
        );
        assert!(
            matches!(&batch_actions[2], ShareAction::Refuse(why) if why.contains("2 shared texts are longer"))
        );
        assert!(
            matches!(&batch_actions[3], ShareAction::Refuse(why) if why == "a shared item could not be read")
        );
    }

    #[test]
    fn shared_names_are_made_safe() {
        assert_eq!(
            shared_file_name(Some("IMG_2024.jpg"), Some("image/jpeg")),
            "IMG_2024.jpg"
        );
        assert_eq!(
            shared_file_name(Some("photo"), Some("image/png")),
            "photo.png"
        );
        assert_eq!(
            shared_file_name(None, Some("application/pdf")),
            "shared.pdf"
        );
        assert_eq!(shared_file_name(Some("   "), None), "shared");
        assert_eq!(
            shared_file_name(Some("../../shared_prefs/keys.xml"), None),
            "_.._shared_prefs_keys.xml"
        );
        assert_eq!(shared_file_name(Some(".hidden"), None), "hidden");
        assert_eq!(shared_file_name(Some("a\u{202E}gpj.exe"), None), "agpj.exe");
        assert_eq!(
            shared_file_name(Some("notes"), Some("text/plain; charset=utf-8")),
            "notes.txt"
        );
        assert_eq!(
            shared_file_name(Some("data"), Some("application/x-unknown")),
            "data"
        );
        let long = shared_file_name(Some(&"n".repeat(1000)), Some("image/png"));
        assert!(
            long.len() <= scrip_core::files::MAX_FILE_NAME,
            "{}",
            long.len()
        );
    }

    #[test]
    fn summaries_say_what_happened() {
        assert_eq!(ShareReport::default().summary(), None);
        assert_eq!(summary_line(1, &[]).as_deref(), Some("Saved to Scrip"));
        assert_eq!(
            summary_line(2, &[]).as_deref(),
            Some("Saved 2 items to Scrip")
        );
        let failed = vec!["big.iso is larger than the 1.0 GiB limit".to_owned()];
        assert_eq!(
            summary_line(2, &failed).as_deref(),
            Some("Saved 2 of 3 to Scrip. big.iso is larger than the 1.0 GiB limit")
        );
        assert_eq!(
            summary_line(0, &failed).as_deref(),
            Some("Not saved: big.iso is larger than the 1.0 GiB limit")
        );
    }

    #[cfg(unix)]
    fn decode_hex_32(hex: &str) -> Result<[u8; STREAM_TOKEN_LEN], &'static str> {
        if hex.len() != STREAM_TOKEN_LEN * 2 {
            return Err("bad hex token length");
        }
        let mut out = [0u8; STREAM_TOKEN_LEN];
        for (i, slot) in out.iter_mut().enumerate() {
            *slot = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).map_err(|_| "bad hex")?;
        }
        Ok(out)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stream_socket_transfers_chunks_and_unlinks_socket()
    -> Result<(), Box<dyn std::error::Error>> {
        use futures_util::TryStreamExt;
        use tokio::io::AsyncWriteExt;

        let dir = tempfile::tempdir()?;
        let streams = dir.path().join("streams");
        let stale = streams.join("stale.sock");
        std::fs::create_dir_all(&streams)?;
        std::fs::write(&stale, b"stale")?;
        let keep = streams.join("keep.txt");
        std::fs::write(&keep, b"keep")?;
        cleanup_stream_sockets(&streams);
        assert!(!stale.exists());
        assert!(keep.exists());

        // Multi-chunk transfer succeeds and unlinks its socket on accept.
        let listener = bind_stream_socket(&streams)?;
        let sock_path = listener.socket_path().to_owned();
        let token = decode_hex_32(&listener.token_hex())?;
        assert!(sock_path.exists());
        let writer = tokio::spawn({
            let sock_path = sock_path.clone();
            async move {
                let mut sock = tokio::net::UnixStream::connect(&sock_path).await?;
                sock.write_all(&token).await?;
                sock.write_all(&5u32.to_be_bytes()).await?;
                sock.write_all(b"hello").await?;
                sock.write_all(&6u32.to_be_bytes()).await?;
                sock.write_all(b" world").await?;
                sock.write_all(&0u32.to_be_bytes()).await?;
                sock.flush().await?;
                Ok::<_, std::io::Error>(())
            }
        });
        let stream = listener.accept(std::time::Duration::from_secs(5)).await?;
        assert!(!sock_path.exists());
        let chunks: Vec<bytes::Bytes> = stream.try_collect().await?;
        writer.await??;
        let combined: Vec<u8> = chunks.into_iter().flat_map(|c| c.to_vec()).collect();
        assert_eq!(combined, b"hello world");

        // Zero-byte file (EOF trailer immediately after handshake) produces empty bytes.
        let listener = bind_stream_socket(&streams)?;
        let sock_path = listener.socket_path().to_owned();
        let token = decode_hex_32(&listener.token_hex())?;
        let writer = tokio::spawn(async move {
            let mut sock = tokio::net::UnixStream::connect(&sock_path).await?;
            sock.write_all(&token).await?;
            sock.write_all(&0u32.to_be_bytes()).await?;
            sock.flush().await?;
            Ok::<_, std::io::Error>(())
        });
        let stream = listener.accept(std::time::Duration::from_secs(5)).await?;
        let chunks: Vec<bytes::Bytes> = stream.try_collect().await?;
        writer.await??;
        assert!(chunks.is_empty());

        // Dropping an unused listener removes the socket file.
        let unused = bind_stream_socket(&streams)?;
        let unused_path = unused.socket_path().to_owned();
        assert!(unused_path.exists());
        drop(unused);
        assert!(!unused_path.exists());
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stream_socket_rejects_bad_auth_truncation_errors_and_oversized_frames()
    -> Result<(), Box<dyn std::error::Error>> {
        use futures_util::TryStreamExt;
        use tokio::io::AsyncWriteExt;

        let dir = tempfile::tempdir()?;
        let streams = dir.path().join("streams");

        // Wrong handshake token -> PermissionDenied.
        let listener = bind_stream_socket(&streams)?;
        let sock_path = listener.socket_path().to_owned();
        let writer = tokio::spawn(async move {
            let mut sock = tokio::net::UnixStream::connect(&sock_path).await?;
            sock.write_all(&[0xAAu8; STREAM_TOKEN_LEN]).await?;
            sock.flush().await?;
            Ok::<_, std::io::Error>(())
        });
        let err = match listener.accept(std::time::Duration::from_secs(5)).await {
            Ok(_) => return Err("expected permission denied".into()),
            Err(e) => e,
        };
        writer.await??;
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);

        // Truncated stream (closes without 0-length EOF trailer) -> UnexpectedEof.
        let listener = bind_stream_socket(&streams)?;
        let sock_path = listener.socket_path().to_owned();
        let token = decode_hex_32(&listener.token_hex())?;
        let writer = tokio::spawn(async move {
            let mut sock = tokio::net::UnixStream::connect(&sock_path).await?;
            sock.write_all(&token).await?;
            sock.write_all(&4u32.to_be_bytes()).await?;
            sock.write_all(b"part").await?;
            sock.flush().await?;
            Ok::<_, std::io::Error>(())
        });
        let stream = listener.accept(std::time::Duration::from_secs(5)).await?;
        let err = stream
            .try_collect::<Vec<_>>()
            .await
            .err()
            .ok_or("expected truncation error")?;
        writer.await??;
        assert_eq!(err.kind(), std::io::ErrorKind::UnexpectedEof);

        // Error frame from provider -> error.
        let listener = bind_stream_socket(&streams)?;
        let sock_path = listener.socket_path().to_owned();
        let token = decode_hex_32(&listener.token_hex())?;
        let writer = tokio::spawn(async move {
            let mut sock = tokio::net::UnixStream::connect(&sock_path).await?;
            sock.write_all(&token).await?;
            sock.write_all(&STREAM_ERROR_FRAME.to_be_bytes()).await?;
            sock.flush().await?;
            Ok::<_, std::io::Error>(())
        });
        let stream = listener.accept(std::time::Duration::from_secs(5)).await?;
        let err = stream
            .try_collect::<Vec<_>>()
            .await
            .err()
            .ok_or("expected error frame failure")?;
        writer.await??;
        assert!(err.to_string().contains("failed while reading"));

        // Oversized chunk frame -> InvalidData.
        let listener = bind_stream_socket(&streams)?;
        let sock_path = listener.socket_path().to_owned();
        let token = decode_hex_32(&listener.token_hex())?;
        let writer = tokio::spawn(async move {
            let mut sock = tokio::net::UnixStream::connect(&sock_path).await?;
            sock.write_all(&token).await?;
            let too_big = u32::try_from(MAX_STREAM_CHUNK + 1).unwrap_or(u32::MAX - 1);
            sock.write_all(&too_big.to_be_bytes()).await?;
            sock.flush().await?;
            Ok::<_, std::io::Error>(())
        });
        let stream = listener.accept(std::time::Duration::from_secs(5)).await?;
        let err = stream
            .try_collect::<Vec<_>>()
            .await
            .err()
            .ok_or("expected invalid data")?;
        writer.await??;
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        Ok(())
    }
}
