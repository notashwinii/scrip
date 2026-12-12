//! Drop-shelf item model (spec §5.1).
//!
//! An item is split in two. Metadata (kind, timestamps, pin/burn state, and a salted commitment
//! to the content) lives in the replicated CRDT. Content (text, URLs, titles, file references)
//! lives only in each device's local content store, keyed by item id, and is exchanged between
//! mesh peers out of band. Burning deletes the content everywhere, and CRDT history never
//! contained it, so a device paired later cannot recover burned content from history.
//!
//! The commitment is `BLAKE3_keyed(salt, item_id || 0 || canonical_json(content))` with a random
//! 32-byte salt that travels only with the content. Peers therefore cannot substitute content,
//! cannot re-attach one item's content to another item (so a burned item's content can never be
//! revived under a copy of its metadata), and the metadata alone does not allow a dictionary
//! attack on short secrets.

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
/// Upper bound on one serialized content record.
pub const MAX_CONTENT_RECORD: usize =
    MAX_INLINE_TEXT + MAX_URL_LEN + MAX_TITLE_LEN + MAX_MIME_LEN + 1024;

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
    /// Hex `BLAKE3_keyed(salt, content)`; see the module docs.
    pub content_commit: String,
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

/// Content plus the salt that opens its commitment; what peers exchange.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContentRecord {
    /// Hex, 32 bytes.
    pub salt: String,
    pub content: ItemContent,
}

impl ContentRecord {
    /// Seals `content` under a fresh random salt.
    pub fn seal(content: ItemContent) -> crate::Result<Self> {
        Ok(Self {
            salt: hex::encode(scrip_proto::keys::random_bytes::<32>()?),
            content,
        })
    }

    /// Hex commitment binding this content to `item_id`, or `None` if the salt is malformed.
    pub fn commitment(&self, item_id: &str) -> Option<String> {
        let mut salt = [0u8; 32];
        hex::decode_to_slice(&self.salt, &mut salt).ok()?;
        let mut hasher = blake3::Hasher::new_keyed(&salt);
        hasher.update(item_id.as_bytes());
        hasher.update(&[0]);
        hasher.update(&serde_json::to_vec(&self.content).ok()?);
        Some(hasher.finalize().to_hex().to_string())
    }

    /// Whether this record is the content of `item_id` committed to by `commit`.
    pub fn opens(&self, item_id: &str, commit: &str) -> bool {
        self.commitment(item_id).is_some_and(|c| c == commit)
    }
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

fn is_blake3_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Rejects content that is wrong for `kind`: missing required fields, fields that do not belong
/// to the kind, oversized fields, non-http(s) links, or malformed blob hashes. Applied to local
/// input and to every record received from a peer.
pub fn validate_content(kind: ItemKind, c: &ItemContent) -> Result<(), String> {
    if too_long(&c.inline_text, MAX_INLINE_TEXT)
        || too_long(&c.raw_url, MAX_URL_LEN)
        || too_long(&c.title, MAX_TITLE_LEN)
        || too_long(&c.mime, MAX_MIME_LEN)
    {
        return Err("content field exceeds size limit".into());
    }
    if c.blob.as_ref().is_some_and(|b| !is_blake3_hex(&b.hash)) {
        return Err("malformed blob hash".into());
    }
    let ok = match kind {
        ItemKind::Text => {
            c.inline_text.is_some() && c.raw_url.is_none() && c.mime.is_none() && c.blob.is_none()
        }
        ItemKind::Link => {
            [&c.raw_url, &c.inline_text]
                .iter()
                .all(|u| u.as_deref().is_some_and(is_web_url))
                && c.mime.is_none()
                && c.blob.is_none()
        }
        ItemKind::File => c.blob.is_some() && c.inline_text.is_none() && c.raw_url.is_none(),
    };
    if ok {
        Ok(())
    } else {
        Err(format!("invalid fields for a {} item", kind.as_str()))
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
            content_commit: "c".into(),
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
    fn commitments_bind_content_and_need_the_salt() -> crate::Result<()> {
        let rec = ContentRecord::seal(ItemContent {
            inline_text: Some("4411".into()),
            ..Default::default()
        })?;
        let commit = rec
            .commitment("item-a")
            .ok_or(crate::CoreError::Invalid("salt".into()))?;
        assert!(rec.opens("item-a", &commit));
        // The same record cannot be attached to another item that copied the commitment.
        assert!(!rec.opens("item-b", &commit));
        let swapped = ContentRecord {
            content: ItemContent {
                inline_text: Some("4412".into()),
                ..Default::default()
            },
            ..rec.clone()
        };
        assert!(!swapped.opens("item-a", &commit));
        let resalted = ContentRecord::seal(rec.content.clone())?;
        assert_ne!(resalted.commitment("item-a"), Some(commit.clone()));
        assert!(
            !ContentRecord {
                salt: "zz".into(),
                ..rec
            }
            .opens("item-a", &commit)
        );
        Ok(())
    }

    #[test]
    fn content_validation_rejects_foreign_fields() {
        let text = |c: ItemContent| validate_content(ItemKind::Text, &c);
        let base = ItemContent {
            inline_text: Some("hi".into()),
            ..Default::default()
        };
        assert!(text(base.clone()).is_ok());
        assert!(
            text(ItemContent {
                raw_url: Some("javascript:alert(1)".into()),
                ..base.clone()
            })
            .is_err()
        );
        let bad_blob = Some(BlobRef {
            hash: "x".repeat(5_000_000),
            size: 1,
        });
        assert!(
            text(ItemContent {
                blob: bad_blob,
                ..base
            })
            .is_err()
        );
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
