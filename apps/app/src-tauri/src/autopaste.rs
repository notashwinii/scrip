//! Adding what the person copied when the app opens on a phone.
//!
//! iOS and Android only let an app read the clipboard while it is in the foreground, so a phone
//! has no watcher as Linux does. With the setting on, the app reads the clipboard once each time
//! it comes to the foreground and adds new text or a new image as a clip. The decision is pure:
//! a flag, what the clipboard held, the hashes of what Scrip itself wrote and last added, and the
//! newest clips. Every "add this" and every "skip this" case is tested directly;
//! [`crate::mobile`] reads the clipboard and asks the service.
//!
//! Images are compared by content hash, as text is: the same screenshot added twice is skipped,
//! an image whose bytes are already a clip in the mesh is skipped, and an image Scrip put on the
//! clipboard itself never comes back as a clip. An image over [`MAX_IMAGE_BYTES`] is left alone,
//! and one that is kept becomes a file clip named `copied-YYYYMMDD-HHMMSS.<ext>` (UTC), as on the
//! desktop.
//!
//! [`Written`] remembers what the app put on the clipboard itself (what copy-on-open copied, or
//! the copy button), so opening the app does not turn Scrip's own copy back into a clip.

use std::collections::VecDeque;
use std::sync::Mutex;

use scrip_core::clipboard::{clipboard_file_name, content_hash, image_too_large, text_too_large};
use scrip_core::{Item, ItemKind};

/// What the clipboard held when the app came to the foreground. A clipboard with an image and
/// no text arrives as [`Captured::Image`]; a clipboard with text arrives as text, exactly as it
/// was copied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Captured {
    Text(String),
    Image { mime: String, bytes: Vec<u8> },
}

/// What this foreground adds, with the hash to remember it by.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AddChoice {
    /// Text or a link, added through the composer's path.
    Text { text: String, hash: String },
    /// An image, added as a file clip. The bytes are the caller's: it read them.
    Image { name: String, hash: String },
}

/// How many hashes [`Written`] keeps; the oldest is dropped first.
pub const WRITTEN_CAPACITY: usize = 32;

/// What to add from the clipboard, or `None` when this foreground adds nothing.
///
/// `written` holds the hashes of what the app wrote to the clipboard this run, `last_written`
/// the last one it wrote (kept across restarts), and `last_added` the hash of what this setting
/// added last (also kept across restarts). `recent` is the newest feed: content that is already
/// in the mesh is not added again. `now_ms` names a new image.
///
/// Text is added exactly as it was copied; the core trims it only to decide between a text and
/// a link. The duplicate check compares trimmed forms, since a copied line often carries a
/// final newline that the clip on another device does not.
pub fn decide(
    enabled: bool,
    captured: Option<&Captured>,
    written: &[String],
    last_written: Option<&str>,
    last_added: Option<&str>,
    recent: &[Item],
    now_ms: i64,
) -> Option<AddChoice> {
    if !enabled {
        return None;
    }
    // A denied read on iOS (and an empty clipboard) arrives as `None`.
    match captured? {
        Captured::Text(text) => decide_text(text, written, last_written, last_added, recent),
        Captured::Image { mime, bytes } => {
            let len = u64::try_from(bytes.len()).ok()?;
            image_choice(
                mime,
                len,
                &content_hash(bytes),
                written,
                last_written,
                last_added,
                recent,
                now_ms,
            )
        }
    }
}

/// The text case of [`decide`].
fn decide_text(
    text: &str,
    written: &[String],
    last_written: Option<&str>,
    last_added: Option<&str>,
    recent: &[Item],
) -> Option<AddChoice> {
    if text.trim().is_empty() || text_too_large(text.len()) {
        return None;
    }
    let hash = content_hash(text.as_bytes());
    if remembered(&hash, written, last_written, last_added) {
        return None;
    }
    if recent.iter().any(|item| already_in_mesh(item, text)) {
        return None;
    }
    Some(AddChoice::Text {
        text: text.to_owned(),
        hash,
    })
}

/// The image case of [`decide`], with its length and hash already measured so the size cap is
/// tested at its boundary without holding 50 MiB.
#[allow(clippy::too_many_arguments)]
fn image_choice(
    mime: &str,
    len: u64,
    hash: &str,
    written: &[String],
    last_written: Option<&str>,
    last_added: Option<&str>,
    recent: &[Item],
    now_ms: i64,
) -> Option<AddChoice> {
    if !is_image_mime(mime) || len == 0 || image_too_large(len) {
        return None;
    }
    if remembered(hash, written, last_written, last_added) {
        return None;
    }
    if recent.iter().any(|item| blob_is(item, hash)) {
        return None;
    }
    Some(AddChoice::Image {
        name: clipboard_file_name(now_ms, mime),
        hash: hash.to_owned(),
    })
}

/// Whether `mime` names an image (parameters such as `; charset=…` ignored).
fn is_image_mime(mime: &str) -> bool {
    mime.split(';')
        .next()
        .is_some_and(|essence| essence.trim().to_ascii_lowercase().starts_with("image/"))
}

/// Whether `hash` is something this setting added or the app wrote before.
fn remembered(
    hash: &str,
    written: &[String],
    last_written: Option<&str>,
    last_added: Option<&str>,
) -> bool {
    last_added == Some(hash) || last_written == Some(hash) || written.iter().any(|w| w == hash)
}

/// Whether `text` is the content of `item` (text and link clips; a file has no text to match).
fn already_in_mesh(item: &Item, text: &str) -> bool {
    let content = item.content.as_ref();
    let existing = match item.kind {
        ItemKind::Text => content.and_then(|c| c.inline_text.as_deref()),
        ItemKind::Link => content.and_then(|c| c.raw_url.as_deref()),
        ItemKind::File => None,
    };
    existing.is_some_and(|existing| existing.trim() == text.trim())
}

/// Whether `hash` is the bytes of `item` (a file clip whose blob has already arrived).
fn blob_is(item: &Item, hash: &str) -> bool {
    item.kind == ItemKind::File
        && item
            .content
            .as_ref()
            .and_then(|c| c.blob.as_ref())
            .is_some_and(|blob| blob.hash == hash)
}

/// The hashes of what Scrip itself put on the clipboard this run.
#[derive(Debug, Default)]
pub struct Written {
    hashes: Mutex<VecDeque<String>>,
}

impl Written {
    /// Records `text` as written by the app and returns its hash.
    pub fn note(&self, text: &str) -> String {
        self.note_bytes(text.as_bytes())
    }

    /// Records content as written by the app and returns its hash.
    pub fn note_bytes(&self, bytes: &[u8]) -> String {
        self.record(content_hash(bytes))
    }

    fn record(&self, hash: String) -> String {
        let mut hashes = self.hashes.lock().unwrap_or_else(|e| e.into_inner());
        // The same content written twice in a row is one entry, so the list keeps more history.
        if hashes.back() != Some(&hash) {
            hashes.push_back(hash.clone());
            while hashes.len() > WRITTEN_CAPACITY {
                hashes.pop_front();
            }
        }
        hash
    }

    /// The hashes recorded this run, oldest first.
    pub fn hashes(&self) -> Vec<String> {
        self.hashes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned()
            .collect()
    }
}

/// Outcome of claiming one phone foreground for the clipboard-on-open check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ForegroundClaim {
    /// This foreground generation was already claimed (e.g. a duplicate system resume).
    Duplicate,
    /// The app came up for a `scrip://` link, opened document, or outbox item: skip the
    /// clipboard read once without leaving the mark stale for later resumes.
    Foreign,
    /// Normal foreground entry that may read the clipboard when the setting is on.
    Normal,
}

#[derive(Debug, Default)]
struct ForegroundState {
    generation: u64,
    handled: u64,
    in_foreground: bool,
    foreign: bool,
}

/// Tracks foreground transitions and foreign-entry markers without leaking a mark from an
/// already-claimed foreground into future opens.
#[derive(Debug, Default)]
pub struct Foreground(Mutex<ForegroundState>);

impl Foreground {
    /// Marks a new foreground.
    pub fn resume(&self) {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        state.generation = state.generation.saturating_add(1);
        state.in_foreground = true;
    }

    /// Marks returning to the background and clears any unconsumed foreign-entry marker.
    pub fn suspend(&self) {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        state.in_foreground = false;
        state.foreign = false;
    }

    /// Records that this foreground came from a `scrip://` link, an opened document, or a
    /// Shortcut outbox handoff. Ignored when the current foreground was already claimed, so it
    /// cannot linger into the next normal open.
    pub fn note_foreign_entry(&self) {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if state.in_foreground && state.generation > 0 && state.handled == state.generation {
            return;
        }
        state.foreign = true;
    }

    /// Claims the current foreground generation once and consumes any pending foreign-entry mark.
    pub fn claim(&self) -> ForegroundClaim {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if state.handled == state.generation {
            return ForegroundClaim::Duplicate;
        }
        state.handled = state.generation;
        if std::mem::take(&mut state.foreign) {
            ForegroundClaim::Foreign
        } else {
            ForegroundClaim::Normal
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use scrip_core::clipboard::MAX_IMAGE_BYTES;
    use scrip_core::model::MAX_INLINE_TEXT;
    use scrip_core::{ItemContent, ItemStatus};

    fn item(id: &str, kind: ItemKind, text: &str) -> Item {
        let content = match kind {
            ItemKind::Text => ItemContent {
                inline_text: Some(text.into()),
                ..Default::default()
            },
            ItemKind::Link => ItemContent {
                raw_url: Some(text.into()),
                ..Default::default()
            },
            ItemKind::File => ItemContent {
                title: Some(text.into()),
                ..Default::default()
            },
        };
        Item {
            id: id.into(),
            kind,
            created_at_ms: 1_000,
            author: "phone".into(),
            status: ItemStatus::Active,
            pinned: false,
            expires_at_ms: i64::MAX,
            content: Some(content),
        }
    }

    /// A file clip whose blob is `bytes`.
    fn image_item(id: &str, bytes: &[u8]) -> Item {
        let mut item = item(id, ItemKind::File, "copied.png");
        item.content = Some(ItemContent {
            title: Some("copied.png".into()),
            mime: Some("image/png".into()),
            blob: Some(scrip_core::BlobRef {
                hash: content_hash(bytes),
                size: u64::try_from(bytes.len()).unwrap_or_default(),
            }),
            ..Default::default()
        });
        item
    }

    fn decide_text(text: &str) -> Option<AddChoice> {
        decide(
            true,
            Some(&Captured::Text(text.to_owned())),
            &[],
            None,
            None,
            &[],
            0,
        )
    }

    fn decide_image(mime: &str, bytes: &[u8]) -> Option<AddChoice> {
        decide(
            true,
            Some(&Captured::Image {
                mime: mime.to_owned(),
                bytes: bytes.to_vec(),
            }),
            &[],
            None,
            None,
            &[],
            1_797_510_896_000,
        )
    }

    #[test]
    fn adds_new_clipboard_text_with_its_hash() {
        let Some(AddChoice::Text { text, hash }) = decide_text("hello from another app") else {
            panic!("new text is added");
        };
        assert_eq!(text, "hello from another app");
        assert_eq!(hash, content_hash(b"hello from another app"));
    }

    #[test]
    fn keeps_the_text_exactly_as_copied() {
        let Some(AddChoice::Text { text, .. }) = decide_text("line one\nline two\n") else {
            panic!("new text is added");
        };
        assert_eq!(text, "line one\nline two\n");
    }

    #[test]
    fn skips_while_the_setting_is_off() {
        assert_eq!(
            decide(
                false,
                Some(&Captured::Text("hello".into())),
                &[],
                None,
                None,
                &[],
                0
            ),
            None
        );
    }

    #[test]
    fn skips_a_denied_or_empty_read() {
        assert_eq!(decide(true, None, &[], None, None, &[], 0), None);
    }

    #[test]
    fn skips_empty_and_whitespace_only_text() {
        assert_eq!(decide_text(""), None);
        assert_eq!(decide_text(" \n\t "), None);
    }

    #[test]
    fn skips_text_over_the_inline_limit_but_takes_the_limit_exactly() {
        let largest = "x".repeat(MAX_INLINE_TEXT);
        assert!(decide_text(&largest).is_some());

        let too_large = "x".repeat(MAX_INLINE_TEXT + 1);
        assert_eq!(decide_text(&too_large), None);
    }

    #[test]
    fn skips_what_the_app_itself_wrote() {
        let text = "copied by Scrip";
        let hash = content_hash(text.as_bytes());
        assert_eq!(
            decide(
                true,
                Some(&Captured::Text(text.into())),
                std::slice::from_ref(&hash),
                None,
                None,
                &[],
                0
            ),
            None
        );
        // The last write survives a restart in settings.json.
        assert_eq!(
            decide(
                true,
                Some(&Captured::Text(text.into())),
                &[],
                Some(hash.as_str()),
                None,
                &[],
                0
            ),
            None
        );
    }

    #[test]
    fn skips_text_added_this_way_before_so_a_restart_does_not_repeat_it() {
        let text = "added before the restart";
        let hash = content_hash(text.as_bytes());
        assert_eq!(
            decide(
                true,
                Some(&Captured::Text(text.into())),
                &[],
                None,
                Some(hash.as_str()),
                &[],
                0
            ),
            None
        );
    }

    #[test]
    fn a_different_text_is_still_added_next_to_the_remembered_hashes() {
        let other = content_hash(b"something else");
        let Some(AddChoice::Text { text, .. }) = decide(
            true,
            Some(&Captured::Text("new text".into())),
            std::slice::from_ref(&other),
            Some(other.as_str()),
            Some(other.as_str()),
            &[],
            0,
        ) else {
            panic!("unrelated text is still new");
        };
        assert_eq!(text, "new text");
    }

    #[test]
    fn skips_text_that_is_already_a_text_clip() {
        let recent = vec![item("a", ItemKind::Text, "already in the mesh")];
        assert_eq!(
            decide(
                true,
                Some(&Captured::Text("already in the mesh".into())),
                &[],
                None,
                None,
                &recent,
                0
            ),
            None
        );
        // A copied line often has a final newline the clip does not.
        assert_eq!(
            decide(
                true,
                Some(&Captured::Text("already in the mesh\n".into())),
                &[],
                None,
                None,
                &recent,
                0
            ),
            None
        );
    }

    #[test]
    fn skips_a_link_that_is_already_a_link_clip() {
        let recent = vec![item(
            "a",
            ItemKind::Link,
            "https://example.com/page?utm_source=mail",
        )];
        assert_eq!(
            decide(
                true,
                Some(&Captured::Text(
                    "https://example.com/page?utm_source=mail".into()
                )),
                &[],
                None,
                None,
                &recent,
                0
            ),
            None
        );
    }

    #[test]
    fn a_files_name_is_not_text_already_in_the_mesh() {
        let recent = vec![item("a", ItemKind::File, "notes.txt")];
        assert!(
            decide(
                true,
                Some(&Captured::Text("notes.txt".into())),
                &[],
                None,
                None,
                &recent,
                0
            )
            .is_some()
        );
    }

    #[test]
    fn a_clip_whose_content_has_not_arrived_is_not_a_match() {
        let mut pending = item("a", ItemKind::Text, "somewhere");
        pending.content = None;
        let Some(AddChoice::Text { text, .. }) = decide(
            true,
            Some(&Captured::Text("somewhere".into())),
            &[],
            None,
            None,
            &[pending],
            0,
        ) else {
            panic!("unknown content cannot match");
        };
        assert_eq!(text, "somewhere");
    }

    #[test]
    fn adds_a_new_clipboard_image_as_a_named_file() {
        let bytes = b"\x89PNG\r\n\x1a\n fake image".to_vec();
        let Some(AddChoice::Image { name, hash }) = decide_image("image/png", &bytes) else {
            panic!("a new image is added");
        };
        assert_eq!(hash, content_hash(&bytes));
        assert_eq!(
            name,
            scrip_core::clipboard::clipboard_file_name(1_797_510_896_000, "image/png")
        );
        assert!(name.starts_with("copied-") && name.ends_with(".png"));
    }

    #[test]
    fn names_a_jpeg_image_with_its_own_extension() {
        let Some(AddChoice::Image { name, .. }) = decide_image("image/jpeg", b"jpeg bytes") else {
            panic!("a new image is added");
        };
        assert!(name.ends_with(".jpg"));
    }

    #[test]
    fn skips_an_empty_image_or_one_that_is_not_an_image() {
        assert_eq!(decide_image("image/png", b""), None);
        assert_eq!(decide_image("application/pdf", b"not an image"), None);
        assert_eq!(decide_image("text/plain", b"hello"), None);
    }

    #[test]
    fn takes_an_image_at_the_size_cap_but_not_one_over_it() {
        let hash = content_hash(b"pretend");
        let at_cap = image_choice("image/png", MAX_IMAGE_BYTES, &hash, &[], None, None, &[], 0);
        assert!(at_cap.is_some());
        assert_eq!(
            image_choice(
                "image/png",
                MAX_IMAGE_BYTES + 1,
                &hash,
                &[],
                None,
                None,
                &[],
                0
            ),
            None
        );
        assert_eq!(
            image_choice("image/png", 0, &hash, &[], None, None, &[], 0),
            None
        );
    }

    #[test]
    fn skips_an_image_the_app_itself_put_on_the_clipboard() {
        let bytes = b"an image Scrip copied";
        let hash = content_hash(bytes);
        assert_eq!(
            decide(
                true,
                Some(&Captured::Image {
                    mime: "image/png".into(),
                    bytes: bytes.to_vec()
                }),
                std::slice::from_ref(&hash),
                None,
                None,
                &[],
                0
            ),
            None
        );
        assert_eq!(
            decide(
                true,
                Some(&Captured::Image {
                    mime: "image/png".into(),
                    bytes: bytes.to_vec()
                }),
                &[],
                Some(hash.as_str()),
                None,
                &[],
                0
            ),
            None
        );
        assert_eq!(
            decide(
                true,
                Some(&Captured::Image {
                    mime: "image/png".into(),
                    bytes: bytes.to_vec()
                }),
                &[],
                None,
                Some(hash.as_str()),
                &[],
                0
            ),
            None
        );
    }

    #[test]
    fn skips_an_image_already_in_the_mesh_by_its_bytes() {
        let bytes = b"a screenshot from another device";
        let recent = vec![image_item("a", bytes)];
        assert_eq!(
            decide(
                true,
                Some(&Captured::Image {
                    mime: "image/png".into(),
                    bytes: bytes.to_vec()
                }),
                &[],
                None,
                None,
                &recent,
                0
            ),
            None
        );
    }

    #[test]
    fn a_different_image_is_still_new_next_to_one_in_the_mesh() {
        let recent = vec![image_item("a", b"one image")];
        assert!(
            decide(
                true,
                Some(&Captured::Image {
                    mime: "image/png".into(),
                    bytes: b"another image".to_vec()
                }),
                &[],
                None,
                None,
                &recent,
                0
            )
            .is_some()
        );
    }

    #[test]
    fn written_remembers_hashes_and_returns_them() {
        let written = Written::default();
        let hash = written.note("copied here");
        assert_eq!(hash, content_hash(b"copied here"));
        assert_eq!(written.hashes(), vec![hash]);
    }

    #[test]
    fn written_remembers_image_bytes_by_the_same_hash() {
        let written = Written::default();
        let hash = written.note_bytes(b"image bytes");
        assert_eq!(hash, content_hash(b"image bytes"));
        assert_eq!(written.hashes(), vec![hash]);
    }

    #[test]
    fn written_keeps_the_latest_content_once() {
        let written = Written::default();
        let hash = written.note("same text");
        written.note("same text");
        assert_eq!(written.hashes(), vec![hash.clone()]);
    }

    #[test]
    fn written_forgets_the_oldest_beyond_its_capacity() {
        let written = Written::default();
        for i in 0..=WRITTEN_CAPACITY {
            written.note(&format!("text {i}"));
        }
        let hashes = written.hashes();
        assert_eq!(hashes.len(), WRITTEN_CAPACITY);
        assert!(!hashes.contains(&content_hash(b"text 0")));
        assert!(hashes.contains(&content_hash(format!("text {WRITTEN_CAPACITY}").as_bytes())));
    }

    #[test]
    fn foreground_cold_launch_foreign_before_resume_claims_once() {
        let fg = Foreground::default();
        fg.note_foreign_entry();
        fg.resume();
        assert_eq!(fg.claim(), ForegroundClaim::Foreign);
        assert_eq!(fg.claim(), ForegroundClaim::Duplicate);
    }

    #[test]
    fn foreground_background_foreign_then_resume_returns_foreign() {
        let fg = Foreground::default();
        fg.resume();
        assert_eq!(fg.claim(), ForegroundClaim::Normal);
        fg.suspend();
        fg.note_foreign_entry();
        fg.resume();
        assert_eq!(fg.claim(), ForegroundClaim::Foreign);
    }

    #[test]
    fn foreground_resume_then_foreign_before_claim_returns_foreign() {
        let fg = Foreground::default();
        fg.resume();
        fg.note_foreign_entry();
        assert_eq!(fg.claim(), ForegroundClaim::Foreign);
    }

    #[test]
    fn foreground_claimed_then_foreign_then_suspend_does_not_leak() {
        let fg = Foreground::default();
        fg.resume();
        assert_eq!(fg.claim(), ForegroundClaim::Normal);
        fg.note_foreign_entry();
        fg.suspend();
        fg.resume();
        assert_eq!(fg.claim(), ForegroundClaim::Normal);
    }

    #[test]
    fn foreground_claiming_while_auto_add_is_off_consumes_foreign_mark() {
        let fg = Foreground::default();
        fg.note_foreign_entry();
        fg.resume();
        // Simulated foreground where auto_add_copied is off still calls claim().
        assert_eq!(fg.claim(), ForegroundClaim::Foreign);
        fg.suspend();
        fg.resume();
        assert_eq!(fg.claim(), ForegroundClaim::Normal);
    }
}
