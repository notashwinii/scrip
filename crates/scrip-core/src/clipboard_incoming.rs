//! Putting clips from other devices on this device's clipboard.
//!
//! Linux only, and only while the per-device clipboard setting is on. The decision of which clip
//! to write is pure ([`choose`]); [`run`] waits for sync rounds and inbound syncs, then writes at
//! most one clip through a [`ClipboardWriter`] (`wl-copy` in production, a fake in tests).
//!
//! Only the newest clip in the feed is written, and only when it is from another device and was
//! created after the watcher started: turning the setting on (or `scripd` starting at login)
//! never dumps old history onto the clipboard. Text and links go in as text, links with their
//! tracking parameters removed exactly as the app's copy button does. Image files up to 50 MiB
//! go in under their own MIME type; other files are skipped, and so is an image whose bytes are
//! not here and cannot be fetched within [`IMAGE_FETCH_TIMEOUT`]. The content hash is recorded
//! before writing, so the outgoing watcher does not turn the write into a new clip.

use std::collections::HashSet;
use std::future::Future;
use std::time::Duration;

use crate::clipboard;
use crate::error::Result;
use crate::model::{BlobRef, Item, ItemKind};
use crate::service::Service;
use crate::url_clean::clean_tracking_url;

/// How long to wait for an image's bytes before leaving it out of this arrival.
pub const IMAGE_FETCH_TIMEOUT: Duration = Duration::from_secs(3);
/// How long `wl-copy` may take to read the clip, and to fork and exit.
pub const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
/// A safety net: look at the feed this often even if no sync signal arrived.
pub const RESCAN: Duration = Duration::from_secs(60);
/// How many recent clips one check looks at.
pub const FEED_WINDOW: u32 = 50;

/// The content to put on the clipboard, with any file bytes already read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outgoing {
    /// Text, or a link with its tracking parameters removed.
    Text(String),
    /// An image file's bytes, offered under its MIME type.
    Image { mime: String, bytes: Vec<u8> },
}

/// A clip chosen to be written, before its file bytes are fetched.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Choice {
    pub id: String,
    pub content: Content,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Content {
    Text(String),
    Image { mime: String, blob: BlobRef },
}

/// What one look at the feed decided.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Pick {
    /// The clip to write now, if any.
    pub write: Option<Choice>,
    /// Other clips from this arrival that must not be written later: an older clip of the same
    /// batch never reaches the clipboard just because the newest one was burned or expired.
    pub seen: Vec<String>,
}

/// Picks the one clip to put on the clipboard.
///
/// `items` is the feed (newest first, though order does not matter). A clip counts only when it
/// is authored by another device and created after `started_at_ms`; the newest such clip is the
/// only candidate. A newer clip authored here wins instead, so a copy made on this device is
/// never replaced by something older that happened to arrive later. `last_written` (persisted)
/// and `already_seen` (this run) keep one arrival from being written twice.
pub fn choose(
    items: &[Item],
    this_device: &str,
    started_at_ms: i64,
    last_written: Option<&str>,
    already_seen: &HashSet<String>,
) -> Pick {
    let newest = items
        .iter()
        .max_by(|a, b| (a.created_at_ms, &a.id).cmp(&(b.created_at_ms, &b.id)));
    let mut seen = Vec::new();
    for item in items {
        // An item whose content has not arrived yet is left out of `seen`: a later sync may
        // bring the content, and it can still be written then.
        if item.author != this_device
            && item.created_at_ms > started_at_ms
            && item.content.is_some()
        {
            seen.push(item.id.clone());
        }
    }
    let write = newest
        .filter(|item| {
            item.author != this_device
                && item.created_at_ms > started_at_ms
                && last_written != Some(item.id.as_str())
                && !already_seen.contains(&item.id)
        })
        .and_then(content_of);
    if let Some(choice) = &write {
        // The chosen clip is added to the seen set only once the write succeeds, so a failed
        // write is retried on the next signal instead of being dropped for good.
        seen.retain(|id| id != &choice.id);
    }
    Pick { write, seen }
}

/// What `item` would put on the clipboard, or why it cannot be written.
fn content_of(item: &Item) -> Option<Choice> {
    let content = item.content.as_ref()?;
    let choice = match item.kind {
        ItemKind::Text => {
            let text = content.inline_text.as_deref()?;
            if text.trim().is_empty() {
                return None;
            }
            Content::Text(text.to_owned())
        }
        ItemKind::Link => {
            let raw = content.raw_url.as_deref()?;
            let text =
                clean_tracking_url(raw).map_or_else(|| raw.to_owned(), |clean| clean.cleaned);
            if text.trim().is_empty() {
                return None;
            }
            Content::Text(text)
        }
        ItemKind::File => {
            let mime = content.mime.as_deref()?;
            if !mime.to_ascii_lowercase().starts_with("image/") {
                return None;
            }
            let blob = content.blob.clone()?;
            if clipboard::image_too_large(blob.size) {
                return None;
            }
            Content::Image {
                mime: mime.to_owned(),
                blob,
            }
        }
    };
    Some(Choice {
        id: item.id.clone(),
        content: choice,
    })
}

/// The hash recorded before writing, so the outgoing watcher treats the write as already seen.
pub fn hash_of(clip: &Outgoing) -> String {
    match clip {
        Outgoing::Text(text) => clipboard::content_hash(text.as_bytes()),
        Outgoing::Image { bytes, .. } => clipboard::content_hash(bytes),
    }
}

/// Writes one clip to the system clipboard.
///
/// Implemented by `wl-copy` on Linux and by fakes in tests.
pub trait ClipboardWriter {
    fn write(&self, clip: &Outgoing) -> impl Future<Output = Result<()>> + Send;
}

/// Writes incoming clips until the task is dropped.
///
/// `started_at_ms` is when the watcher started: clips created before it are history and are
/// never written. Each signal (a sync round, an inbound sync) looks at the feed once.
pub async fn run<W: ClipboardWriter>(
    service: &Service,
    writer: &W,
    started_at_ms: i64,
) -> Result<()> {
    let imports = service.imports();
    let mut seen: HashSet<String> = HashSet::new();
    let mut last_written = service.last_pasted_clip().await?;
    loop {
        tokio::select! {
            () = imports.notified() => {}
            () = tokio::time::sleep(RESCAN) => {}
        }
        let items = service.incoming_items(FEED_WINDOW).await?;
        // Only clips still in the window can ever become the newest one again; forgetting the
        // rest keeps this set small however long `scripd` runs.
        seen.retain(|id| items.iter().any(|item| &item.id == id));
        let pick = choose(
            &items,
            service.device_name(),
            started_at_ms,
            last_written.as_deref(),
            &seen,
        );
        seen.extend(pick.seen);
        let Some(choice) = pick.write else {
            continue;
        };
        let Some(clip) = materialize(service, &choice).await else {
            continue;
        };
        // Before writing: the outgoing watcher must see this content as already known.
        service.note_clipboard_hash(hash_of(&clip));
        match writer.write(&clip).await {
            Ok(()) => {
                if let Err(e) = service.set_last_pasted_clip(Some(&choice.id)).await {
                    tracing::warn!(error = %e, "remembering the pasted clip failed");
                }
                tracing::debug!(id = %choice.id, "put a clip from another device on the clipboard");
                last_written = Some(choice.id.clone());
                seen.insert(choice.id);
            }
            Err(e) => tracing::warn!(error = %e, "putting a clip on the clipboard failed"),
        }
    }
}

/// The bytes of an image clip, fetching them first when another device still holds them.
async fn materialize(service: &Service, choice: &Choice) -> Option<Outgoing> {
    match &choice.content {
        Content::Text(text) => Some(Outgoing::Text(text.clone())),
        Content::Image { mime, blob } => match service.clipboard_image(&choice.id, blob).await {
            Ok(Some(bytes)) => Some(Outgoing::Image {
                mime: mime.clone(),
                bytes,
            }),
            Ok(None) => None,
            Err(e) => {
                tracing::debug!(error = %e, "reading an image clip failed");
                None
            }
        },
    }
}

/// The `wl-copy` child that owns the Wayland selection after a write.
#[cfg(target_os = "linux")]
pub struct WlCopy {
    program: std::path::PathBuf,
    display: std::ffi::OsString,
}

#[cfg(target_os = "linux")]
impl WlCopy {
    /// Finds `wl-copy` and the Wayland display to talk to.
    pub fn detect() -> Result<Self> {
        use crate::error::CoreError;

        let program = clipboard::find_executable("wl-copy").ok_or_else(|| {
            CoreError::Invalid("wl-copy is not installed (install wl-clipboard)".into())
        })?;
        let display = clipboard::wayland_display()
            .ok_or_else(|| CoreError::Invalid("no Wayland session found".into()))?;
        Ok(Self { program, display })
    }
}

#[cfg(target_os = "linux")]
impl ClipboardWriter for WlCopy {
    async fn write(&self, clip: &Outgoing) -> Result<()> {
        use crate::error::CoreError;
        use tokio::io::AsyncWriteExt;
        use tokio::process::Command;

        let mut command = Command::new(&self.program);
        command
            .env("WAYLAND_DISPLAY", &self.display)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        if let Outgoing::Image { mime, .. } = clip {
            command.args(["--type", mime]);
        }
        let mut child = command
            .spawn()
            .map_err(|e| CoreError::Invalid(format!("cannot start wl-copy: {e}")))?;
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| CoreError::Invalid("wl-copy has no input".into()))?;
        let bytes: &[u8] = match clip {
            Outgoing::Text(text) => text.as_bytes(),
            Outgoing::Image { bytes, .. } => bytes,
        };
        let feed = async {
            stdin.write_all(bytes).await?;
            stdin.shutdown().await
        };
        match tokio::time::timeout(WRITE_TIMEOUT, feed).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return Err(CoreError::Io(e)),
            Err(_) => {
                let _ = child.start_kill();
                let _ = child.wait().await;
                return Err(CoreError::Invalid(
                    "wl-copy did not read the clip in time".into(),
                ));
            }
        }
        drop(stdin);
        // `wl-copy` forks a child that serves the selection; this process only has to exit.
        match tokio::time::timeout(WRITE_TIMEOUT, child.wait()).await {
            Ok(Ok(status)) if status.success() => Ok(()),
            Ok(Ok(status)) => Err(CoreError::Invalid(format!("wl-copy exited with {status}"))),
            Ok(Err(e)) => Err(CoreError::Io(e)),
            Err(_) => {
                let _ = child.start_kill();
                let _ = child.wait().await;
                Err(CoreError::Invalid("wl-copy did not exit in time".into()))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clipboard::MAX_IMAGE_BYTES;
    use crate::model::{ItemContent, ItemStatus};

    fn item(id: &str, kind: ItemKind, author: &str, created_at_ms: i64) -> Item {
        let content = match kind {
            ItemKind::Text => ItemContent {
                inline_text: Some(format!("{id} body")),
                ..Default::default()
            },
            ItemKind::Link => ItemContent {
                inline_text: Some(format!("https://example.com/{id}")),
                raw_url: Some(format!("https://example.com/{id}?utm_source=x")),
                ..Default::default()
            },
            ItemKind::File => ItemContent {
                title: Some("photo.png".into()),
                mime: Some("image/png".into()),
                blob: Some(BlobRef {
                    hash: "aa".repeat(32),
                    size: 4,
                }),
                ..Default::default()
            },
        };
        Item {
            id: id.into(),
            kind,
            created_at_ms,
            author: author.into(),
            status: ItemStatus::Active,
            pinned: false,
            expires_at_ms: i64::MAX,
            content: Some(content),
        }
    }

    fn choose_none(items: &[Item]) -> Pick {
        choose(items, "laptop", 100, None, &HashSet::new())
    }

    #[test]
    fn writes_the_newest_clip_from_another_device_after_the_start() {
        let items = vec![
            item("newer", ItemKind::Text, "phone", 200),
            item("older", ItemKind::Text, "phone", 150),
        ];
        let pick = choose_none(&items);
        assert_eq!(
            pick.write,
            Some(Choice {
                id: "newer".into(),
                content: Content::Text("newer body".into()),
            })
        );
        // The older clip of the same arrival is remembered so it is never written later.
        assert_eq!(pick.seen, ["older"]);
    }

    #[test]
    fn history_before_the_watcher_started_is_never_written() {
        let items = vec![item("old", ItemKind::Text, "phone", 99)];
        assert_eq!(choose_none(&items), Pick::default());
        let at_start = vec![item("at start", ItemKind::Text, "phone", 100)];
        assert_eq!(choose_none(&at_start), Pick::default());
    }

    #[test]
    fn a_clip_authored_here_is_never_written() {
        let items = vec![
            item("mine", ItemKind::Text, "laptop", 200),
            item("theirs", ItemKind::Text, "phone", 150),
        ];
        // A newer local copy wins: it must not be replaced by an older clip from a peer, and
        // the peer's clip is not written later either.
        let pick = choose_none(&items);
        assert_eq!(pick.write, None);
        assert_eq!(pick.seen, ["theirs"]);
    }

    #[test]
    fn a_clip_already_written_is_not_written_again() {
        let items = vec![item("a", ItemKind::Text, "phone", 200)];
        assert_eq!(
            choose(&items, "laptop", 100, Some("a"), &HashSet::new()).write,
            None
        );
        let mut seen = HashSet::new();
        seen.insert("a".to_owned());
        assert_eq!(choose(&items, "laptop", 100, None, &seen).write, None);
    }

    #[test]
    fn a_link_loses_its_tracking_parameters() {
        let items = vec![item("a", ItemKind::Link, "phone", 200)];
        assert_eq!(
            choose_none(&items).write.map(|choice| choice.content),
            Some(Content::Text("https://example.com/a".into()))
        );
    }

    #[test]
    fn images_are_chosen_and_other_files_or_oversized_images_are_skipped() {
        let image = vec![item("a", ItemKind::File, "phone", 200)];
        assert_eq!(
            choose_none(&image).write.map(|choice| choice.content),
            Some(Content::Image {
                mime: "image/png".into(),
                blob: BlobRef {
                    hash: "aa".repeat(32),
                    size: 4,
                },
            })
        );

        let mut pdf = item("b", ItemKind::File, "phone", 200);
        pdf.content = Some(ItemContent {
            title: Some("notes.pdf".into()),
            mime: Some("application/pdf".into()),
            blob: Some(BlobRef {
                hash: "bb".repeat(32),
                size: 10,
            }),
            ..Default::default()
        });
        assert_eq!(choose_none(&[pdf]).write, None);

        let mut huge = item("c", ItemKind::File, "phone", 200);
        if let Some(content) = huge.content.as_mut()
            && let Some(blob) = content.blob.as_mut()
        {
            blob.size = MAX_IMAGE_BYTES + 1;
        }
        assert_eq!(choose_none(&[huge]).write, None);
    }

    #[test]
    fn text_that_has_not_arrived_or_is_blank_is_skipped() {
        let mut missing = item("a", ItemKind::Text, "phone", 200);
        missing.content = None;
        // Left unseen: the content may still arrive, and it can be written then.
        assert_eq!(choose_none(&[missing]), Pick::default());

        let mut blank = item("b", ItemKind::Text, "phone", 200);
        blank.content = Some(ItemContent {
            inline_text: Some(" \n ".into()),
            ..Default::default()
        });
        assert_eq!(choose_none(&[blank]).write, None);
    }

    #[test]
    fn a_tie_on_time_is_broken_by_id_so_the_choice_is_stable() {
        let items = vec![
            item("a", ItemKind::Text, "phone", 200),
            item("b", ItemKind::Text, "phone", 200),
        ];
        assert_eq!(
            choose_none(&items).write.map(|choice| choice.id),
            Some("b".into())
        );
    }

    #[test]
    fn the_recorded_hash_matches_the_written_bytes() {
        assert_eq!(
            hash_of(&Outgoing::Text("hello".into())),
            clipboard::content_hash(b"hello")
        );
        assert_eq!(
            hash_of(&Outgoing::Image {
                mime: "image/png".into(),
                bytes: vec![1, 2, 3],
            }),
            clipboard::content_hash(&[1, 2, 3])
        );
    }
}
