//! Drop-shelf item model.
//!
//! An item is split in two. Metadata (kind, timestamps, pin/burn state, and a salted commitment
//! to the content) lives in the replicated CRDT. Content (text, URLs, titles, file references)
//! lives only in each device's local content store, keyed by item id, and is exchanged between
//! mesh peers out of band. Burning deletes the content everywhere, and CRDT history never
//! contained it, so a device paired later cannot recover burned content from history.
//!
//! The commitment is `BLAKE3_keyed(salt, "scrip-content-commit-v1" || item_id || fields)`,
//! where `fields` is a fixed, language-independent encoding (see [`ContentRecord::commitment`])
//! and the random 32-byte salt travels only with the content. Peers therefore cannot
//! substitute content, cannot re-attach one item's content to another item (so a burned item's
//! content can never be revived under a copy of its metadata), and the metadata alone does not
//! allow a dictionary attack on short secrets.

use serde::{Deserialize, Serialize};

/// Items expire from the feed after this long unless pinned.
pub const DEFAULT_TTL_MS: i64 = 7 * 24 * 60 * 60 * 1000;
/// Text larger than this must travel as a blob, not inline.
pub const MAX_INLINE_TEXT: usize = 32 * 1024;
pub const MAX_URL_LEN: usize = 8 * 1024;
pub const MAX_TITLE_LEN: usize = 512;
pub const MAX_MIME_LEN: usize = 128;
/// BLAKE3 hash of zero bytes, the only valid hash of an empty file.
pub const EMPTY_BLOB_HASH: &str =
    "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262";
/// Remote clocks may run ahead; created times further in the future are clamped when sorting.
pub const MAX_CLOCK_SKEW_MS: i64 = 5 * 60 * 1000;

/// The creation time shown for an item: a peer may write any `i64` into the CRDT, so it is
/// kept between the epoch and [`MAX_CLOCK_SKEW_MS`] after this device first saw the item (the
/// same cap the feed order uses). Every value is then a valid date for any client.
pub fn shown_created_ms(created_at_ms: i64, first_seen_ms: i64) -> i64 {
    created_at_ms
        .min(first_seen_ms.saturating_add(MAX_CLOCK_SKEW_MS))
        .max(0)
}
/// Upper bound on one serialized (JSON) content record: every field at its cap with
/// worst-case JSON escaping (6 bytes per input byte), plus framing.
pub const MAX_CONTENT_RECORD: usize =
    6 * (MAX_INLINE_TEXT + MAX_URL_LEN + MAX_TITLE_LEN + MAX_MIME_LEN) + 1024;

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
    ///
    /// Encoding (all integers big-endian): the domain `"scrip-content-commit-v1"`, then
    /// `u32 len || item_id`, then for each of `inline_text, raw_url, title, mime, blob.hash`
    /// either `0x00` (absent) or `0x01 || u32 len || utf8 bytes`, then for `blob.size` either
    /// `0x00` or `0x01 || u64`. Field order is fixed here, not by any serializer.
    pub fn commitment(&self, item_id: &str) -> Option<String> {
        let mut salt = [0u8; 32];
        hex::decode_to_slice(&self.salt, &mut salt).ok()?;
        let mut h = blake3::Hasher::new_keyed(&salt);
        h.update(b"scrip-content-commit-v1");
        put_str(&mut h, item_id)?;
        let c = &self.content;
        let blob_hash = c.blob.as_ref().map(|b| b.hash.clone());
        for field in [&c.inline_text, &c.raw_url, &c.title, &c.mime, &blob_hash] {
            match field {
                None => {
                    h.update(&[0]);
                }
                Some(v) => {
                    h.update(&[1]);
                    put_str(&mut h, v)?;
                }
            }
        }
        match &c.blob {
            None => h.update(&[0]),
            Some(b) => h.update(&[1]).update(&b.size.to_be_bytes()),
        };
        Some(h.finalize().to_hex().to_string())
    }

    /// Whether this record is the content of `item_id` committed to by `commit`.
    pub fn opens(&self, item_id: &str, commit: &str) -> bool {
        self.commitment(item_id).is_some_and(|c| c == commit)
    }
}

fn put_str(h: &mut blake3::Hasher, s: &str) -> Option<()> {
    h.update(&u32::try_from(s.len()).ok()?.to_be_bytes());
    h.update(s.as_bytes());
    Some(())
}

/// What the feed shows: metadata plus content once this device has it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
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
    let text_cap = if kind == ItemKind::Link {
        MAX_URL_LEN
    } else {
        MAX_INLINE_TEXT
    };
    if too_long(&c.inline_text, text_cap)
        || too_long(&c.raw_url, MAX_URL_LEN)
        || too_long(&c.title, MAX_TITLE_LEN)
        || too_long(&c.mime, MAX_MIME_LEN)
    {
        return Err("content field exceeds size limit".into());
    }
    if c.blob.as_ref().is_some_and(|b| !is_blake3_hex(&b.hash)) {
        return Err("malformed blob hash".into());
    }
    if c.blob
        .as_ref()
        .is_some_and(|b| b.size > crate::files::MAX_FILE_SIZE)
    {
        return Err("file exceeds the size limit".into());
    }
    // The empty blob has exactly one hash; anything else claiming size 0 (or the empty hash
    // claiming a size) is a lie that could never be fetched.
    if c.blob
        .as_ref()
        .is_some_and(|b| (b.size == 0) != b.hash.eq_ignore_ascii_case(EMPTY_BLOB_HASH))
    {
        return Err("blob size does not match its hash".into());
    }
    let ok = match kind {
        ItemKind::Text => {
            c.inline_text.is_some()
                && c.raw_url.is_none()
                && c.title.is_none()
                && c.mime.is_none()
                && c.blob.is_none()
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
    if !ok {
        return Err(format!("invalid fields for a {} item", kind.as_str()));
    }
    // The same bound the receiving side enforces, so nothing valid locally is unsyncable.
    if serde_json::to_vec(c).map_or(true, |b| b.len() > MAX_CONTENT_RECORD) {
        return Err("content record too large".into());
    }
    Ok(())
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
    fn commitment_encoding_is_pinned() -> crate::Result<()> {
        // Known-answer vector: any change to the encoding must be a deliberate version bump.
        let rec = ContentRecord {
            salt: "00".repeat(32),
            content: ItemContent {
                inline_text: Some("hi".into()),
                ..Default::default()
            },
        };
        let commit = rec
            .commitment("id")
            .ok_or(crate::CoreError::Invalid("salt".into()))?;
        assert_eq!(commit, KNOWN_COMMIT);
        Ok(())
    }

    const KNOWN_COMMIT: &str = "79a8e1fd9efbc4e53f323a31a4e030116df9a786911868d4d1d52b0354a1eb6a";

    #[test]
    fn worst_case_escaped_text_still_fits_the_record_cap() {
        let quotes = ItemContent {
            inline_text: Some("\u{1b}".repeat(MAX_INLINE_TEXT)),
            ..Default::default()
        };
        assert!(validate_content(ItemKind::Text, &quotes).is_ok());
        let titled = ItemContent {
            inline_text: Some("x".into()),
            title: Some("t".into()),
            ..Default::default()
        };
        assert!(validate_content(ItemKind::Text, &titled).is_err());
        let long_link = "https://a.b/".to_owned() + &"x".repeat(MAX_URL_LEN);
        let link = ItemContent {
            raw_url: Some(long_link.clone()),
            inline_text: Some(long_link),
            ..Default::default()
        };
        assert!(validate_content(ItemKind::Link, &link).is_err());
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
        let huge = ItemContent {
            blob: Some(BlobRef {
                hash: "ab".repeat(32),
                size: crate::files::MAX_FILE_SIZE + 1,
            }),
            ..Default::default()
        };
        assert!(validate_content(ItemKind::File, &huge).is_err());
        let blob = |hash: &str, size| ItemContent {
            blob: Some(BlobRef {
                hash: hash.into(),
                size,
            }),
            ..Default::default()
        };
        assert_eq!(
            EMPTY_BLOB_HASH,
            blake3::hash(b"").to_hex().as_str(),
            "the empty hash is BLAKE3 of nothing"
        );
        assert!(validate_content(ItemKind::File, &blob(EMPTY_BLOB_HASH, 0)).is_ok());
        assert!(validate_content(ItemKind::File, &blob(&"ab".repeat(32), 0)).is_err());
        assert!(validate_content(ItemKind::File, &blob(EMPTY_BLOB_HASH, 1)).is_err());
        assert!(validate_content(ItemKind::File, &file("../../etc")).is_err());
    }
}
