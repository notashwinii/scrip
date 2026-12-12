//! Drop-shelf item model shared by the CRDT document and the SQLite view (spec §5.1).

use serde::{Deserialize, Serialize};

/// Items expire from the feed after this long unless pinned (spec §3.1).
pub const DEFAULT_TTL_MS: i64 = 7 * 24 * 60 * 60 * 1000;
/// Text larger than this must travel as a blob, not inline in the CRDT.
pub const MAX_INLINE_TEXT: usize = 32 * 1024;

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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Item {
    /// UUIDv7 string: time-ordered and collision-free across devices.
    pub id: String,
    pub kind: ItemKind,
    pub created_at_ms: i64,
    /// Hex `EndpointId` (or local device label before networking is up).
    pub author: String,
    pub status: ItemStatus,
    pub pinned: bool,
    pub expires_at_ms: i64,
    pub inline_text: Option<String>,
    pub raw_url: Option<String>,
    pub title: Option<String>,
    pub mime: Option<String>,
    pub blob: Option<BlobRef>,
}

impl Item {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn item(status: ItemStatus, pinned: bool) -> Item {
        Item {
            id: "x".into(),
            kind: ItemKind::Text,
            created_at_ms: 0,
            author: "a".into(),
            status,
            pinned,
            expires_at_ms: 100,
            inline_text: None,
            raw_url: None,
            title: None,
            mime: None,
            blob: None,
        }
    }

    #[test]
    fn visibility_rules() {
        assert!(item(ItemStatus::Active, false).is_visible(99));
        assert!(!item(ItemStatus::Active, false).is_visible(100));
        assert!(item(ItemStatus::Active, true).is_visible(1_000_000));
        assert!(!item(ItemStatus::Burned, true).is_visible(0));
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
}
