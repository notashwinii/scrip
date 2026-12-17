//! Adding what the person copied when the app opens on a phone.
//!
//! iOS and Android only let an app read the clipboard while it is in the foreground, so a phone
//! has no watcher as Linux does. With the setting on, the app reads the clipboard once each time
//! it comes to the foreground and adds new text as a clip. The decision is pure: a flag, the
//! clipboard text, the hashes of what Scrip itself wrote and last added, and the newest clips.
//! Every "add this" and every "skip this" case is tested directly; [`crate::mobile`] reads the
//! clipboard and asks the service.
//!
//! [`Written`] remembers what the app put on the clipboard itself (what copy-on-open copied, or
//! the copy button), so opening the app does not turn Scrip's own copy back into a clip.

use std::collections::VecDeque;
use std::sync::Mutex;

use scrip_core::clipboard::{content_hash, text_too_large};
use scrip_core::{Item, ItemKind};

/// Text taken from the clipboard, with the hash to remember it by.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AddChoice {
    pub text: String,
    pub hash: String,
}

/// How many hashes [`Written`] keeps; the oldest is dropped first.
pub const WRITTEN_CAPACITY: usize = 32;

/// The clipboard text to add, or `None` when this foreground adds nothing.
///
/// `written` holds the hashes of what the app wrote to the clipboard this run, `last_written`
/// the last one it wrote (kept across restarts), and `last_added` the hash of the text this
/// setting added last (also kept across restarts). `recent` is the newest feed: text that is
/// already in the mesh is not added again.
///
/// Text is added exactly as it was copied; the core trims it only to decide between a text and
/// a link. The duplicate check compares trimmed forms, since a copied line often carries a
/// final newline that the clip on another device does not.
pub fn decide(
    enabled: bool,
    clipboard: Option<&str>,
    written: &[String],
    last_written: Option<&str>,
    last_added: Option<&str>,
    recent: &[Item],
) -> Option<AddChoice> {
    if !enabled {
        return None;
    }
    // A denied read on iOS (and an empty clipboard) arrives as `None`.
    let text = clipboard?;
    if text.trim().is_empty() || text_too_large(text.len()) {
        return None;
    }
    let hash = content_hash(text.as_bytes());
    if last_added == Some(hash.as_str()) || last_written == Some(hash.as_str()) {
        return None;
    }
    if written.iter().any(|written| written == &hash) {
        return None;
    }
    if recent.iter().any(|item| already_in_mesh(item, text)) {
        return None;
    }
    Some(AddChoice {
        text: text.to_owned(),
        hash,
    })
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

/// The hashes of what Scrip itself put on the clipboard this run.
#[derive(Debug, Default)]
pub struct Written {
    hashes: Mutex<VecDeque<String>>,
}

impl Written {
    /// Records `text` as written by the app and returns its hash.
    pub fn note(&self, text: &str) -> String {
        let hash = content_hash(text.as_bytes());
        let mut hashes = self.hashes.lock().unwrap_or_else(|e| e.into_inner());
        // The same text written twice in a row is one entry, so the list keeps more history.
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

#[cfg(test)]
mod tests {
    use super::*;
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

    fn decide_text(text: &str) -> Option<AddChoice> {
        decide(true, Some(text), &[], None, None, &[])
    }

    #[test]
    fn adds_new_clipboard_text_with_its_hash() {
        let Some(choice) = decide_text("hello from another app") else {
            panic!("new text is added");
        };
        assert_eq!(choice.text, "hello from another app");
        assert_eq!(choice.hash, content_hash(b"hello from another app"));
    }

    #[test]
    fn keeps_the_text_exactly_as_copied() {
        let Some(choice) = decide_text("line one\nline two\n") else {
            panic!("new text is added");
        };
        assert_eq!(choice.text, "line one\nline two\n");
    }

    #[test]
    fn skips_while_the_setting_is_off() {
        assert_eq!(decide(false, Some("hello"), &[], None, None, &[]), None);
    }

    #[test]
    fn skips_a_denied_or_empty_read() {
        assert_eq!(decide(true, None, &[], None, None, &[]), None);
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
                Some(text),
                std::slice::from_ref(&hash),
                None,
                None,
                &[]
            ),
            None
        );
        // The last write survives a restart in settings.json.
        assert_eq!(
            decide(true, Some(text), &[], Some(hash.as_str()), None, &[]),
            None
        );
    }

    #[test]
    fn skips_text_added_this_way_before_so_a_restart_does_not_repeat_it() {
        let text = "added before the restart";
        let hash = content_hash(text.as_bytes());
        assert_eq!(
            decide(true, Some(text), &[], None, Some(hash.as_str()), &[]),
            None
        );
    }

    #[test]
    fn a_different_text_is_still_added_next_to_the_remembered_hashes() {
        let other = content_hash(b"something else");
        let Some(choice) = decide(
            true,
            Some("new text"),
            std::slice::from_ref(&other),
            Some(other.as_str()),
            Some(other.as_str()),
            &[],
        ) else {
            panic!("unrelated text is still new");
        };
        assert_eq!(choice.text, "new text");
    }

    #[test]
    fn skips_text_that_is_already_a_text_clip() {
        let recent = vec![item("a", ItemKind::Text, "already in the mesh")];
        assert_eq!(
            decide(true, Some("already in the mesh"), &[], None, None, &recent),
            None
        );
        // A copied line often has a final newline the clip does not.
        assert_eq!(
            decide(
                true,
                Some("already in the mesh\n"),
                &[],
                None,
                None,
                &recent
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
                Some("https://example.com/page?utm_source=mail"),
                &[],
                None,
                None,
                &recent
            ),
            None
        );
    }

    #[test]
    fn a_files_name_is_not_text_already_in_the_mesh() {
        let recent = vec![item("a", ItemKind::File, "notes.txt")];
        assert!(decide(true, Some("notes.txt"), &[], None, None, &recent).is_some());
    }

    #[test]
    fn a_clip_whose_content_has_not_arrived_is_not_a_match() {
        let mut pending = item("a", ItemKind::Text, "somewhere");
        pending.content = None;
        let Some(choice) = decide(true, Some("somewhere"), &[], None, None, &[pending]) else {
            panic!("unknown content cannot match");
        };
        assert_eq!(choice.text, "somewhere");
    }

    #[test]
    fn written_remembers_hashes_and_returns_them() {
        let written = Written::default();
        let hash = written.note("copied here");
        assert_eq!(hash, content_hash(b"copied here"));
        assert_eq!(written.hashes(), vec![hash]);
    }

    #[test]
    fn written_keeps_the_latest_text_once() {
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
}
