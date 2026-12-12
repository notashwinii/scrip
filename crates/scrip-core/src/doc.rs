//! The replicated mesh state: one `LoroDoc` holding the scratchpad text and the item shelf.
//!
//! Every item is its own nested `LoroMap`, so concurrent edits to different fields (pin on one
//! device, burn on another) merge field-by-field instead of one write clobbering the other.

use loro::{
    ExportMode, LoroDoc, LoroMap, LoroValue, UpdateOptions, ValueOrContainer, VersionVector,
};

use crate::error::{Result, crdt};
use crate::model::{BlobRef, DEFAULT_TTL_MS, Item, ItemKind, ItemStatus, MAX_INLINE_TEXT, NewItem};
use crate::{CoreError, url_clean};

const SCRATCHPAD: &str = "scratchpad";
const ITEMS: &str = "items";

/// Fields wiped from an item when it is burned. The tombstone (id, kind, status, timestamps)
/// stays so the burn wins over stale offline copies.
const CONTENT_FIELDS: [&str; 6] = [
    "inline_text",
    "raw_url",
    "title",
    "mime",
    "blob_hash",
    "blob_size",
];

pub struct ScripDoc {
    doc: LoroDoc,
}

impl Default for ScripDoc {
    fn default() -> Self {
        Self::new()
    }
}

impl ScripDoc {
    /// Fresh document. Loro assigns a random peer id per instance, so reopening a saved
    /// snapshot never reuses a peer id with diverging history.
    pub fn new() -> Self {
        Self {
            doc: LoroDoc::new(),
        }
    }

    pub fn from_snapshot(bytes: &[u8]) -> Result<Self> {
        let doc = LoroDoc::new();
        doc.import(bytes).map_err(crdt)?;
        Ok(Self { doc })
    }

    pub fn snapshot(&self) -> Result<Vec<u8>> {
        self.doc.export(ExportMode::Snapshot).map_err(crdt)
    }

    // ---- sync primitives -------------------------------------------------------------

    pub fn version_vector(&self) -> Vec<u8> {
        self.doc.oplog_vv().encode()
    }

    /// Updates the holder of `their_vv` is missing. An empty/garbled vector exports everything.
    pub fn updates_since(&self, their_vv: &[u8]) -> Result<Vec<u8>> {
        let vv = VersionVector::decode(their_vv).unwrap_or_default();
        self.doc.export(ExportMode::updates(&vv)).map_err(crdt)
    }

    /// Imports remote updates. Returns whether the document changed.
    pub fn apply_updates(&self, bytes: &[u8]) -> Result<bool> {
        let before = self.doc.oplog_vv();
        self.doc.import(bytes).map_err(crdt)?;
        Ok(self.doc.oplog_vv() != before)
    }

    // ---- scratchpad ------------------------------------------------------------------

    pub fn scratchpad(&self) -> String {
        self.doc.get_text(SCRATCHPAD).to_string()
    }

    /// Replaces the scratchpad with `text` by diffing, so concurrent remote edits to untouched
    /// regions survive.
    pub fn set_scratchpad(&self, text: &str) -> Result<()> {
        self.doc
            .get_text(SCRATCHPAD)
            .update(text, UpdateOptions::default())
            .map_err(|e| CoreError::Crdt(format!("{e:?}")))?;
        self.doc.commit();
        Ok(())
    }

    // ---- items -----------------------------------------------------------------------

    fn items(&self) -> LoroMap {
        self.doc.get_map(ITEMS)
    }

    fn item_map(&self, id: &str) -> Result<LoroMap> {
        match self.items().get(id) {
            Some(ValueOrContainer::Container(c)) => c
                .into_map()
                .map_err(|_| CoreError::ItemNotFound(id.to_owned())),
            _ => Err(CoreError::ItemNotFound(id.to_owned())),
        }
    }

    /// Adds an item and returns it as stored.
    pub fn add_item(&self, new: NewItem, author: &str, now_ms: i64) -> Result<Item> {
        let id = uuid::Uuid::now_v7().to_string();
        let mut item = Item {
            id: id.clone(),
            kind: ItemKind::Text,
            created_at_ms: now_ms,
            author: author.to_owned(),
            status: ItemStatus::Active,
            pinned: false,
            expires_at_ms: now_ms.saturating_add(DEFAULT_TTL_MS),
            inline_text: None,
            raw_url: None,
            title: None,
            mime: None,
            blob: None,
        };
        match new {
            NewItem::Text { text } => {
                if text.len() > MAX_INLINE_TEXT {
                    return Err(CoreError::InlineTooLarge {
                        len: text.len(),
                        max: MAX_INLINE_TEXT,
                    });
                }
                item.inline_text = Some(text);
            }
            NewItem::Link { url, title } => {
                let trimmed = url.trim();
                let parsed =
                    url::Url::parse(trimmed).map_err(|e| CoreError::Invalid(e.to_string()))?;
                if !matches!(parsed.scheme(), "http" | "https") {
                    return Err(CoreError::Invalid(format!(
                        "unsupported URL scheme {}",
                        parsed.scheme()
                    )));
                }
                item.kind = ItemKind::Link;
                item.inline_text = Some(
                    url_clean::clean_tracking_url(trimmed)
                        .map_or_else(|| trimmed.to_owned(), |c| c.cleaned),
                );
                item.raw_url = Some(trimmed.to_owned());
                item.title = title;
            }
            NewItem::File { name, mime, blob } => {
                item.kind = ItemKind::File;
                item.title = Some(name);
                item.mime = mime;
                item.blob = Some(blob);
            }
        }

        let map = self
            .items()
            .insert_container(&id, LoroMap::new())
            .map_err(crdt)?;
        write_item(&map, &item)?;
        self.doc.commit();
        Ok(item)
    }

    pub fn set_pinned(&self, id: &str, pinned: bool) -> Result<()> {
        let map = self.item_map(id)?;
        map.insert("pinned", pinned).map_err(crdt)?;
        self.doc.commit();
        Ok(())
    }

    /// Tombstones an item and strips its content from the live state.
    pub fn burn(&self, id: &str) -> Result<()> {
        let map = self.item_map(id)?;
        map.insert("status", ItemStatus::Burned.as_str())
            .map_err(crdt)?;
        map.insert("pinned", false).map_err(crdt)?;
        for field in CONTENT_FIELDS {
            map.delete(field).map_err(crdt)?;
        }
        self.doc.commit();
        Ok(())
    }

    pub fn item(&self, id: &str) -> Result<Item> {
        read_item(id, &self.item_map(id)?).ok_or_else(|| CoreError::ItemNotFound(id.to_owned()))
    }

    /// Every well-formed item, including burned tombstones. Malformed entries (e.g. written by a
    /// future schema) are skipped rather than failing the whole read.
    pub fn all_items(&self) -> Vec<Item> {
        let items = self.items();
        let mut out = Vec::with_capacity(items.len());
        items.for_each(|key, value| {
            if let ValueOrContainer::Container(c) = value
                && let Ok(map) = c.into_map()
                && let Some(item) = read_item(key, &map)
            {
                out.push(item);
            }
        });
        out
    }
}

fn write_item(map: &LoroMap, item: &Item) -> Result<()> {
    map.insert("kind", item.kind.as_str()).map_err(crdt)?;
    map.insert("created_at_ms", item.created_at_ms)
        .map_err(crdt)?;
    map.insert("author", item.author.as_str()).map_err(crdt)?;
    map.insert("status", item.status.as_str()).map_err(crdt)?;
    map.insert("pinned", item.pinned).map_err(crdt)?;
    map.insert("expires_at_ms", item.expires_at_ms)
        .map_err(crdt)?;
    let optional = [
        ("inline_text", &item.inline_text),
        ("raw_url", &item.raw_url),
        ("title", &item.title),
        ("mime", &item.mime),
    ];
    for (key, value) in optional {
        if let Some(v) = value {
            map.insert(key, v.as_str()).map_err(crdt)?;
        }
    }
    if let Some(blob) = &item.blob {
        map.insert("blob_hash", blob.hash.as_str()).map_err(crdt)?;
        let size =
            i64::try_from(blob.size).map_err(|_| CoreError::Invalid("blob too large".into()))?;
        map.insert("blob_size", size).map_err(crdt)?;
    }
    Ok(())
}

fn value(map: &LoroMap, key: &str) -> Option<LoroValue> {
    match map.get(key)? {
        ValueOrContainer::Value(v) => Some(v),
        ValueOrContainer::Container(_) => None,
    }
}

fn string(map: &LoroMap, key: &str) -> Option<String> {
    match value(map, key)? {
        LoroValue::String(s) => Some(s.to_string()),
        _ => None,
    }
}

fn int(map: &LoroMap, key: &str) -> Option<i64> {
    match value(map, key)? {
        LoroValue::I64(n) => Some(n),
        _ => None,
    }
}

fn read_item(id: &str, map: &LoroMap) -> Option<Item> {
    let blob = match (string(map, "blob_hash"), int(map, "blob_size")) {
        (Some(hash), Some(size)) => Some(BlobRef {
            hash,
            size: u64::try_from(size).ok()?,
        }),
        _ => None,
    };
    Some(Item {
        id: id.to_owned(),
        kind: ItemKind::parse(&string(map, "kind")?)?,
        created_at_ms: int(map, "created_at_ms")?,
        author: string(map, "author").unwrap_or_default(),
        status: ItemStatus::parse(&string(map, "status")?)?,
        pinned: matches!(value(map, "pinned"), Some(LoroValue::Bool(true))),
        expires_at_ms: int(map, "expires_at_ms")?,
        inline_text: string(map, "inline_text"),
        raw_url: string(map, "raw_url"),
        title: string(map, "title"),
        mime: string(map, "mime"),
        blob,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000_000;

    fn text(s: &str) -> NewItem {
        NewItem::Text { text: s.into() }
    }

    /// Full bidirectional sync between two docs via version vectors.
    fn sync(a: &ScripDoc, b: &ScripDoc) -> Result<()> {
        b.apply_updates(&a.updates_since(&b.version_vector())?)?;
        a.apply_updates(&b.updates_since(&a.version_vector())?)?;
        Ok(())
    }

    #[test]
    fn add_and_read_items_of_each_kind() -> Result<()> {
        let doc = ScripDoc::new();
        let t = doc.add_item(text("hello"), "dev-a", NOW)?;
        let l = doc.add_item(
            NewItem::Link {
                url: " https://x.com/a?utm_source=t&id=1 ".into(),
                title: None,
            },
            "dev-a",
            NOW,
        )?;
        let f = doc.add_item(
            NewItem::File {
                name: "a.png".into(),
                mime: Some("image/png".into()),
                blob: BlobRef {
                    hash: "ab".into(),
                    size: 9,
                },
            },
            "dev-a",
            NOW,
        )?;
        assert_eq!(doc.item(&t.id)?, t);
        assert_eq!(
            doc.item(&l.id)?.inline_text.as_deref(),
            Some("https://x.com/a?id=1")
        );
        assert_eq!(
            doc.item(&l.id)?.raw_url.as_deref(),
            Some("https://x.com/a?utm_source=t&id=1")
        );
        assert_eq!(doc.item(&f.id)?, f);
        assert_eq!(t.expires_at_ms, NOW + DEFAULT_TTL_MS);
        assert_eq!(doc.all_items().len(), 3);
        Ok(())
    }

    #[test]
    fn rejects_oversized_text_and_non_http_links() {
        let doc = ScripDoc::new();
        assert!(matches!(
            doc.add_item(text(&"x".repeat(MAX_INLINE_TEXT + 1)), "a", NOW),
            Err(CoreError::InlineTooLarge { .. })
        ));
        for bad in ["javascript:alert(1)", "file:///etc/passwd", "not a url"] {
            assert!(
                doc.add_item(
                    NewItem::Link {
                        url: bad.into(),
                        title: None
                    },
                    "a",
                    NOW
                )
                .is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn burn_strips_content_and_unknown_ids_error() -> Result<()> {
        let doc = ScripDoc::new();
        let item = doc.add_item(text("secret"), "a", NOW)?;
        doc.set_pinned(&item.id, true)?;
        doc.burn(&item.id)?;
        let burned = doc.item(&item.id)?;
        assert_eq!(burned.status, ItemStatus::Burned);
        assert!(!burned.pinned);
        assert_eq!(burned.inline_text, None);
        assert!(matches!(doc.burn("nope"), Err(CoreError::ItemNotFound(_))));
        Ok(())
    }

    #[test]
    fn concurrent_offline_edits_converge() -> Result<()> {
        let a = ScripDoc::new();
        let b = ScripDoc::new();
        a.set_scratchpad("hello world")?;
        let shared = a.add_item(text("shared"), "a", NOW)?;
        sync(&a, &b)?;

        // Offline: A appends to the scratchpad and pins; B prepends and adds an item.
        a.set_scratchpad("hello world!")?;
        a.set_pinned(&shared.id, true)?;
        b.set_scratchpad(">> hello world")?;
        let from_b = b.add_item(text("from b"), "b", NOW + 1)?;

        sync(&a, &b)?;
        assert_eq!(a.scratchpad(), b.scratchpad());
        assert_eq!(a.scratchpad(), ">> hello world!");
        assert!(b.item(&shared.id)?.pinned);
        assert_eq!(a.item(&from_b.id)?.inline_text.as_deref(), Some("from b"));
        Ok(())
    }

    #[test]
    fn burn_beats_concurrent_pin() -> Result<()> {
        let a = ScripDoc::new();
        let b = ScripDoc::new();
        let item = a.add_item(text("x"), "a", NOW)?;
        sync(&a, &b)?;
        a.burn(&item.id)?;
        b.set_pinned(&item.id, true)?;
        sync(&a, &b)?;
        // Status is only ever set to burned, so it wins regardless of the pin race.
        assert_eq!(a.item(&item.id)?.status, ItemStatus::Burned);
        assert_eq!(b.item(&item.id)?.status, ItemStatus::Burned);
        assert!(!a.item(&item.id)?.is_visible(NOW));
        Ok(())
    }

    #[test]
    fn snapshot_round_trip_and_garbage_input() -> Result<()> {
        let doc = ScripDoc::new();
        doc.set_scratchpad("persist me")?;
        let item = doc.add_item(text("x"), "a", NOW)?;
        let restored = ScripDoc::from_snapshot(&doc.snapshot()?)?;
        assert_eq!(restored.scratchpad(), "persist me");
        assert_eq!(restored.item(&item.id)?, item);
        assert!(ScripDoc::from_snapshot(b"garbage").is_err());
        assert!(doc.apply_updates(b"garbage").is_err());
        // Unknown version vector bytes fall back to a full export.
        assert!(ScripDoc::new().apply_updates(&doc.updates_since(b"\xff")?)?);
        Ok(())
    }

    #[test]
    fn apply_reports_no_change_for_duplicate_updates() -> Result<()> {
        let a = ScripDoc::new();
        let b = ScripDoc::new();
        a.add_item(text("x"), "a", NOW)?;
        let updates = a.updates_since(&b.version_vector())?;
        assert!(b.apply_updates(&updates)?);
        assert!(!b.apply_updates(&updates)?);
        Ok(())
    }
}
