//! Drop-shelf item model (spec §5.1).
//!
//! An item is split in two. Metadata (kind, timestamps, pin/burn state, a random content id)
//! lives in the replicated CRDT. Content (text, URLs, titles, file references) lives only in
//! each device's local content store and is exchanged between mesh peers out of band. Burning
//! deletes the content everywhere, and CRDT history never contained it, so a device paired
//! later cannot recover burned content from history.

use serde::{Deserialize, Serialize};

/// Items expire from the feed after this long unless pinned (spec §3.1).
pub const DEFAULT_TTL_MS: i64 = 7 * 24 * 60 * 60 * 1000;
/// Text larger than this must travel as a blob, not inline.
pub const MAX_INLINE_TEXT: usize = 32 * 1024;
pub const MAX_URL_LEN: usize = 8 * 1024;
pub const MAX_TITLE_LEN: usize = 512;
pub const MAX_MIME_LEN: usize = 128;
/// Remote clocks may run ahead; created times further in the future are clamped when sorting.
pub const MAX_CLOCK_SKEW_MS: i64 = 5 * 60 * 1000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemKind {
    Text,
    Link,
    File,
}

impl ItemKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Link => "link",
            Self::File => "file",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "text" => Some(Self::Text),
            "link" => Some(Self::Link),
            "file" => Some(Self::File),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemStatus {
    Active,
    Burned,
}

impl ItemStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Burned => "burned",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "active" => Some(Self::Active),
            "burned" => Some(Self::Burned),
            _ => None,
        }
    }
}

/// Content-addressed attachment stored in `iroh-blobs`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobRef {
    /// BLAKE3 hash, lowercase hex.
    pub hash: String,
    pub size: u64,
}

/// Replicated item metadata. Contains nothing a user would consider secret.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ItemMeta {
    /// UUIDv7 string: time-ordered and collision-free across devices.
    pub id: String,
    pub kind: ItemKind,
    pub created_at_ms: i64,
    /// Device label of the creator. Untrusted display text.
    pub author: String,
    pub status: ItemStatus,
    pub pinned: bool,
    /// Already clamped to at most `created_at_ms + DEFAULT_TTL_MS`.
    pub expires_at_ms: i64,
    /// Random 32-byte hex key into the local content store.
    pub content_id: String,
}

/// Local-only item content.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemContent {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inline_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blob: Option<BlobRef>,
}

/// What the feed shows: metadata plus content once this device has it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Item {
    pub id: String,
    pub kind: ItemKind,
    pub created_at_ms: i64,
    pub author: String,
    pub status: ItemStatus,
    pub pinned: bool,
    pub expires_at_ms: i64,
    /// `None` while content is still being fetched from a peer, and always after a burn.
    pub content: Option<ItemContent>,
}

impl Item {
    pub fn from_parts(meta: &ItemMeta, content: Option<ItemContent>) -> Self {
        Self {
            id: meta.id.clone(),
            kind: meta.kind,
            created_at_ms: meta.created_at_ms,
            author: meta.author.clone(),
            status: meta.status,
            pinned: meta.pinned,
            expires_at_ms: meta.expires_at_ms,
            content: if meta.status == ItemStatus::Burned {
                None
            } else {
                content
            },
        }
    }

    /// Whether the item belongs in the feed at `now_ms`.
    pub fn is_visible(&self, now_ms: i64) -> bool {
        self.status == ItemStatus::Active && (self.pinned || now_ms < self.expires_at_ms)
    }
}

/// What a caller supplies to create an item; ids, timestamps and author are filled in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NewItem {
    Text {
        text: String,
    },
    Link {
        url: String,
        title: Option<String>,
    },
    File {
        name: String,
        mime: Option<String>,
        blob: BlobRef,
    },
}

fn is_web_url(s: &str) -> bool {
    url::Url::parse(s).is_ok_and(|u| matches!(u.scheme(), "http" | "https"))
}

fn too_long(field: &Option<String>, max: usize) -> bool {
    field.as_ref().is_some_and(|v| v.len() > max)
}

/// Rejects content that is wrong for `kind`, oversized, or (for links) not plain http(s).
/// Applied to local input and to every record received from a peer.
pub fn validate_content(kind: ItemKind, c: &ItemContent) -> Result<(), String> {
    if too_long(&c.inline_text, MAX_INLINE_TEXT) {
        return Err(format!("inline text exceeds {MAX_INLINE_TEXT} bytes"));
    }
    if too_long(&c.raw_url, MAX_URL_LEN)
        || too_long(&c.title, MAX_TITLE_LEN)
        || too_long(&c.mime, MAX_MIME_LEN)
    {
        return Err("content field exceeds size limit".into());
    }
    match kind {
        ItemKind::Text if c.inline_text.is_none() => Err("text item without text".into()),
        ItemKind::Link => {
            let urls_ok = [&c.raw_url, &c.inline_text]
                .iter()
                .all(|u| u.as_deref().is_some_and(is_web_url));
            if urls_ok {
                Ok(())
            } else {
                Err("link must be an http(s) URL".into())
            }
        }
        ItemKind::File
            if c.blob.as_ref().is_none_or(|b| {
                b.hash.len() != 64 || !b.hash.bytes().all(|x| x.is_ascii_hexdigit())
            }) =>
        {
            Err("file item needs a BLAKE3 blob reference".into())
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(status: ItemStatus, pinned: bool) -> ItemMeta {
        ItemMeta {
            id: "x".into(),
            kind: ItemKind::Text,
            created_at_ms: 0,
            author: "a".into(),
            status,
            pinned,
            expires_at_ms: 100,
            content_id: "c".into(),
        }
    }

    #[test]
    fn visibility_rules() {
        let item = |s, p| Item::from_parts(&meta(s, p), None);
        assert!(item(ItemStatus::Active, false).is_visible(99));
        assert!(!item(ItemStatus::Active, false).is_visible(100));
        assert!(item(ItemStatus::Active, true).is_visible(1_000_000));
        assert!(!item(ItemStatus::Burned, true).is_visible(0));
    }

    #[test]
    fn burned_items_never_carry_content() {
        let content = ItemContent {
            inline_text: Some("secret".into()),
            ..Default::default()
        };
        assert_eq!(
            Item::from_parts(&meta(ItemStatus::Burned, false), Some(content)).content,
            None
        );
    }

    #[test]
    fn enum_strings_round_trip() {
        for k in [ItemKind::Text, ItemKind::Link, ItemKind::File] {
            assert_eq!(ItemKind::parse(k.as_str()), Some(k));
        }
        for s in [ItemStatus::Active, ItemStatus::Burned] {
            assert_eq!(ItemStatus::parse(s.as_str()), Some(s));
        }
        assert_eq!(ItemKind::parse("video"), None);
        assert_eq!(ItemStatus::parse(""), None);
    }

    #[test]
    fn content_validation() {
        let link = |raw: &str, shown: &str| ItemContent {
            raw_url: Some(raw.into()),
            inline_text: Some(shown.into()),
            ..Default::default()
        };
        assert!(validate_content(ItemKind::Link, &link("https://a.b/x", "https://a.b/x")).is_ok());
        assert!(
            validate_content(ItemKind::Link, &link("javascript:alert(1)", "https://a.b")).is_err()
        );
        assert!(
            validate_content(ItemKind::Link, &link("https://a.b", "data:text/html,x")).is_err()
        );
        let big = ItemContent {
            inline_text: Some("x".repeat(MAX_INLINE_TEXT + 1)),
            ..Default::default()
        };
        assert!(validate_content(ItemKind::Text, &big).is_err());
        assert!(validate_content(ItemKind::Text, &ItemContent::default()).is_err());
        let file = |hash: &str| ItemContent {
            blob: Some(BlobRef {
                hash: hash.into(),
                size: 1,
            }),
            ..Default::default()
        };
        assert!(validate_content(ItemKind::File, &file(&"ab".repeat(32))).is_ok());
        assert!(validate_content(ItemKind::File, &file("../../etc")).is_err());
    }
}
