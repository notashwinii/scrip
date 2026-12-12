//! Synchronous facade combining the CRDT document, the local content store, and the SQLite
//! view. Networking layers wrap this behind a mutex and call it from blocking tasks.
//!
//! Sync between two devices has two parts: CRDT updates (`version_vector`, `updates_since`,
//! `apply_remote`), then content for items the receiver lacks (`missing_content`,
//! `export_content`, `import_content`). Content is only served and accepted for live items,
//! and is re-validated on import.

use std::collections::HashMap;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::db::{Db, SaveSet};
use crate::doc::ScripDoc;
use crate::error::Result;
use crate::model::{Item, ItemContent, ItemKind, ItemMeta, ItemStatus, NewItem, validate_content};
use crate::{CoreError, url_clean};

pub const DB_FILE: &str = "scrip.sqlite";

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

pub struct Engine {
    doc: ScripDoc,
    db: Db,
    author: String,
}

impl Engine {
    /// Opens (or creates) the engine state in `data_dir`, which is made private to the user.
    /// Fails if another process already holds the directory.
    pub fn open(data_dir: &Path, author: impl Into<String>) -> Result<Self> {
        create_private_dir(data_dir)?;
        let path = data_dir.join(DB_FILE);
        let db = Db::open(&path)?;
        restrict_files(&path)?;
        Self::with_db(db, author.into())
    }

    pub fn in_memory(author: impl Into<String>) -> Result<Self> {
        Self::with_db(Db::open_in_memory()?, author.into())
    }

    fn with_db(db: Db, author: String) -> Result<Self> {
        let doc = load_doc(&db)?;
        Ok(Self { doc, db, author })
    }

    fn content_for(
        &self,
        meta: &ItemMeta,
        pending: &[(String, ItemContent)],
    ) -> Result<Option<ItemContent>> {
        if let Some((_, c)) = pending.iter().find(|(id, _)| id == &meta.content_id) {
            return Ok(Some(c.clone()));
        }
        self.db.content(&meta.content_id)
    }

    /// Saves snapshot, content changes, and (optionally) the rebuilt view in one transaction.
    /// On failure the in-memory document is reloaded from disk, so memory never runs ahead of
    /// what was durably stored.
    fn persist(
        &mut self,
        now_ms: i64,
        rebuild_view: bool,
        put: &[(String, ItemContent)],
        delete: &[String],
    ) -> Result<()> {
        let result = self.try_persist(now_ms, rebuild_view, put, delete);
        if result.is_err() {
            self.doc = load_doc(&self.db)?;
        }
        result
    }

    fn try_persist(
        &mut self,
        now_ms: i64,
        rebuild_view: bool,
        put: &[(String, ItemContent)],
        delete: &[String],
    ) -> Result<()> {
        let snapshot = self.doc.snapshot()?;
        let view = if rebuild_view {
            let mut items = Vec::new();
            for meta in self.doc.all_items() {
                let content = if meta.status == ItemStatus::Burned {
                    None
                } else {
                    self.content_for(&meta, put)?
                };
                items.push(Item::from_parts(&meta, content));
            }
            Some(items)
        } else {
            None
        };
        self.db.save(
            &snapshot,
            &SaveSet {
                view: view.as_deref(),
                put_content: put,
                delete_content: delete,
                now_ms,
            },
        )?;
        if !delete.is_empty() {
            self.db.scrub()?;
        }
        Ok(())
    }

    pub fn add(&mut self, new: NewItem, now_ms: i64) -> Result<Item> {
        let (kind, content) = build_content(new)?;
        validate_content(kind, &content).map_err(CoreError::Invalid)?;
        let content_id = hex::encode(scrip_proto::keys::random_bytes::<32>()?);
        let meta = self.doc.add_item(kind, &content_id, &self.author, now_ms)?;
        self.persist(now_ms, true, &[(content_id, content.clone())], &[])?;
        Ok(Item::from_parts(&meta, Some(content)))
    }

    pub fn set_pinned(&mut self, id: &str, pinned: bool) -> Result<()> {
        self.doc.set_pinned(id, pinned)?;
        self.persist(now_ms(), true, &[], &[])
    }

    /// Burns an item: tombstones it in the CRDT and destroys its local content.
    pub fn burn(&mut self, id: &str) -> Result<()> {
        let meta = self.doc.item(id)?;
        self.doc.burn(id)?;
        self.persist(now_ms(), true, &[], &[meta.content_id])
    }

    pub fn item(&self, id: &str) -> Result<Item> {
        let meta = self.doc.item(id)?;
        let content = if meta.status == ItemStatus::Burned {
            None
        } else {
            self.db.content(&meta.content_id)?
        };
        Ok(Item::from_parts(&meta, content))
    }

    pub fn scratchpad(&self) -> String {
        self.doc.scratchpad()
    }

    /// Scratchpad edits only touch the snapshot; the feed view is left alone.
    pub fn set_scratchpad(&mut self, text: &str) -> Result<()> {
        self.doc.set_scratchpad(text)?;
        self.persist(now_ms(), false, &[], &[])
    }

    pub fn feed(
        &self,
        now_ms: i64,
        query: Option<&str>,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<Item>> {
        self.db.feed(now_ms, query, limit, offset)
    }

    // ---- CRDT sync -------------------------------------------------------------------

    pub fn version_vector(&self) -> Vec<u8> {
        self.doc.version_vector()
    }

    pub fn updates_since(&self, their_vv: &[u8]) -> Result<Vec<u8>> {
        self.doc.updates_since(their_vv)
    }

    /// Imports remote updates, destroys local content of anything they burned, and persists.
    pub fn apply_remote(&mut self, updates: &[u8], now_ms: i64) -> Result<bool> {
        if !self.doc.apply_updates(updates)? {
            return Ok(false);
        }
        let stored: std::collections::HashSet<String> =
            self.db.content_ids()?.into_iter().collect();
        let burned: Vec<String> = self
            .doc
            .all_items()
            .into_iter()
            .filter(|m| m.status == ItemStatus::Burned && stored.contains(&m.content_id))
            .map(|m| m.content_id)
            .collect();
        self.persist(now_ms, true, &[], &burned)?;
        Ok(true)
    }

    // ---- content sync ----------------------------------------------------------------

    fn live_items_by_content(&self) -> HashMap<String, ItemMeta> {
        self.doc
            .all_items()
            .into_iter()
            .filter(|m| m.status == ItemStatus::Active)
            .map(|m| (m.content_id.clone(), m))
            .collect()
    }

    /// Content ids of live items this device has no content for yet.
    pub fn missing_content(&self) -> Result<Vec<String>> {
        let stored: std::collections::HashSet<String> =
            self.db.content_ids()?.into_iter().collect();
        let mut missing: Vec<String> = self
            .live_items_by_content()
            .into_keys()
            .filter(|id| !stored.contains(id))
            .collect();
        missing.sort();
        Ok(missing)
    }

    /// Content a peer asked for. Burned or unknown ids are silently skipped.
    pub fn export_content(&self, ids: &[String]) -> Result<Vec<(String, ItemContent)>> {
        let live = self.live_items_by_content();
        let mut out = Vec::new();
        for id in ids.iter().filter(|id| live.contains_key(*id)) {
            if let Some(content) = self.db.content(id)? {
                out.push((id.clone(), content));
            }
        }
        Ok(out)
    }

    /// Accepts content from a peer only for live items that reference it, and only if it is
    /// valid for the item's kind. Returns how many records were stored.
    pub fn import_content(
        &mut self,
        records: Vec<(String, ItemContent)>,
        now_ms: i64,
    ) -> Result<usize> {
        let live = self.live_items_by_content();
        let accepted: Vec<(String, ItemContent)> = records
            .into_iter()
            .filter(|(id, c)| {
                live.get(id)
                    .is_some_and(|m| validate_content(m.kind, c).is_ok())
            })
            .collect();
        if !accepted.is_empty() {
            self.persist(now_ms, true, &accepted, &[])?;
        }
        Ok(accepted.len())
    }
}

fn load_doc(db: &Db) -> Result<ScripDoc> {
    match db.load_snapshot()? {
        Some(bytes) => ScripDoc::from_snapshot(&bytes),
        None => Ok(ScripDoc::new()),
    }
}

fn build_content(new: NewItem) -> Result<(ItemKind, ItemContent)> {
    Ok(match new {
        NewItem::Text { text } => (
            ItemKind::Text,
            ItemContent {
                inline_text: Some(text),
                ..Default::default()
            },
        ),
        NewItem::Link { url, title } => {
            let raw = url.trim().to_owned();
            let cleaned =
                url_clean::clean_tracking_url(&raw).map_or_else(|| raw.clone(), |c| c.cleaned);
            (
                ItemKind::Link,
                ItemContent {
                    inline_text: Some(cleaned),
                    raw_url: Some(raw),
                    title,
                    ..Default::default()
                },
            )
        }
        NewItem::File { name, mime, blob } => (
            ItemKind::File,
            ItemContent {
                title: Some(name),
                mime,
                blob: Some(blob),
                ..Default::default()
            },
        ),
    })
}

#[cfg(unix)]
fn create_private_dir(dir: &Path) -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    Ok(())
}

#[cfg(not(unix))]
fn create_private_dir(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    Ok(())
}

/// Restricts the database and its WAL/SHM side files to the owner.
#[cfg(unix)]
fn restrict_files(db_path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    for suffix in ["", "-wal", "-shm"] {
        let mut name = db_path.as_os_str().to_owned();
        name.push(suffix);
        match std::fs::set_permissions(&name, std::fs::Permissions::from_mode(0o600)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
    }
    Ok(())
}

#[cfg(not(unix))]
fn restrict_files(_db_path: &Path) -> Result<()> {
    Ok(())
}
