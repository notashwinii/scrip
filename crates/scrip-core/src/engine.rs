//! Synchronous facade combining the CRDT document, the local content store, and the SQLite
//! view. Networking layers wrap this behind a mutex and call it from blocking tasks.
//!
//! Sync between two devices has two parts: CRDT updates (`version_vector`, `updates_since`,
//! `apply_remote`), then content for items the receiver lacks (`missing_content`,
//! `export_content`, `import_content`). Content is keyed by item id, only served and accepted
//! for live items, must open the item's commitment, and is re-validated on import.
//!
//! Burns are final locally: every burn this device sees is recorded in its own `burned` table,
//! so nothing a peer later writes to the CRDT can bring an item or its content back.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::db::{Db, SaveSet};
use crate::doc::{Device, ScripDoc};
use crate::error::Result;
use crate::model::{
    ContentRecord, Item, ItemContent, ItemKind, ItemMeta, ItemStatus, MAX_CONTENT_RECORD, NewItem,
    validate_content,
};
use scrip_proto::MeshSecret;

use crate::{CoreError, url_clean};

pub const DB_FILE: &str = "scrip.sqlite";
const NODE_SECRET_KEY: &str = "node_secret";
const MESH_SECRET_KEY: &str = "mesh_secret";
/// Content of an expired, unpinned item is kept this long so a late pin can still save it
/// (spec §6 edge case 4), then destroyed by [`Engine::collect_garbage`].
pub const GC_GRACE_MS: i64 = 72 * 60 * 60 * 1000;

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

pub struct Engine {
    doc: ScripDoc,
    db: Db,
    author: String,
    /// Mirror of the `burned` table.
    burned: HashSet<String>,
}

impl std::fmt::Debug for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Engine")
            .field("author", &self.author)
            .finish_non_exhaustive()
    }
}

impl Engine {
    /// Opens (or creates) the engine state in `data_dir`. A directory this call creates is
    /// private to the user; database files are always `0600`. Fails if another process already
    /// holds the directory.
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
        let burned = db.burned_ids()?;
        Ok(Self {
            doc,
            db,
            author,
            burned,
        })
    }

    /// Restores memory from disk after a failed write, so memory never runs ahead of storage.
    fn reload(&mut self) -> Result<()> {
        self.doc = load_doc(&self.db)?;
        self.burned = self.db.burned_ids()?;
        Ok(())
    }

    /// Applies the local burn record over CRDT metadata.
    fn effective(&self, mut meta: ItemMeta) -> ItemMeta {
        if self.burned.contains(&meta.id) {
            meta.status = ItemStatus::Burned;
            meta.pinned = false;
        }
        meta
    }

    fn metas(&self) -> Vec<ItemMeta> {
        self.doc
            .all_items()
            .into_iter()
            .map(|m| self.effective(m))
            .collect()
    }

    fn stored_content(
        &self,
        item_id: &str,
        pending: &[(String, ContentRecord)],
    ) -> Result<Option<ItemContent>> {
        if let Some((_, rec)) = pending.iter().find(|(id, _)| id == item_id) {
            return Ok(Some(rec.content.clone()));
        }
        Ok(self.db.content(item_id)?.map(|r| r.content))
    }

    fn persist(
        &mut self,
        now_ms: i64,
        rebuild_view: bool,
        put: &[(String, ContentRecord)],
        delete: &[String],
        burned: &[String],
    ) -> Result<()> {
        let result = self.try_persist(now_ms, rebuild_view, put, delete, burned);
        if result.is_err() {
            self.reload()?;
        }
        result
    }

    fn try_persist(
        &mut self,
        now_ms: i64,
        rebuild_view: bool,
        put: &[(String, ContentRecord)],
        delete: &[String],
        burned: &[String],
    ) -> Result<()> {
        self.burned.extend(burned.iter().cloned());
        let snapshot = self.doc.snapshot()?;
        let view = if rebuild_view {
            let mut items = Vec::new();
            for meta in self.metas() {
                let content = if meta.status == ItemStatus::Burned {
                    None
                } else {
                    self.stored_content(&meta.id, put)?
                };
                items.push(Item::from_parts(&meta, content));
            }
            Some(items)
        } else {
            None
        };
        let set = SaveSet {
            view: view.as_deref(),
            put_content: put,
            delete_content: delete,
            burned,
            now_ms,
        };
        self.db.save(&snapshot, &set)?;
        if !delete.is_empty() {
            self.db.scrub()?;
        }
        Ok(())
    }

    pub fn add(&mut self, new: NewItem, now_ms: i64) -> Result<Item> {
        let (kind, content) = build_content(new)?;
        validate_content(kind, &content).map_err(CoreError::Invalid)?;
        let record = ContentRecord::seal(content)?;
        let id = uuid::Uuid::now_v7().to_string();
        let commit = record
            .commitment(&id)
            .ok_or_else(|| CoreError::Invalid("bad salt".into()))?;
        let meta = self
            .doc
            .add_item(&id, kind, &commit, &self.author, now_ms)?;
        let item = Item::from_parts(&meta, Some(record.content.clone()));
        self.persist(now_ms, true, &[(meta.id, record)], &[], &[])?;
        Ok(item)
    }

    pub fn set_pinned(&mut self, id: &str, pinned: bool) -> Result<()> {
        if self.burned.contains(id) {
            return Err(CoreError::Invalid("cannot pin a burned item".into()));
        }
        self.doc.set_pinned(id, pinned)?;
        self.persist(now_ms(), true, &[], &[], &[])
    }

    /// Burns an item: tombstones it in the CRDT, records the burn locally, and destroys its
    /// content, all in one transaction.
    pub fn burn(&mut self, id: &str) -> Result<()> {
        self.doc.item(id)?;
        self.doc.burn(id)?;
        let ids = [id.to_owned()];
        self.persist(now_ms(), true, &[], &ids, &ids)
    }

    pub fn item(&self, id: &str) -> Result<Item> {
        let meta = self.effective(self.doc.item(id)?);
        let content = if meta.status == ItemStatus::Burned {
            None
        } else {
            self.stored_content(id, &[])?
        };
        Ok(Item::from_parts(&meta, content))
    }

    pub fn scratchpad(&self) -> String {
        self.doc.scratchpad()
    }

    /// Scratchpad edits only touch the snapshot; the feed view is left alone.
    pub fn set_scratchpad(&mut self, text: &str) -> Result<()> {
        self.doc.set_scratchpad(text)?;
        self.persist(now_ms(), false, &[], &[], &[])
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

    // ---- identity & membership -------------------------------------------------------

    /// This device's iroh secret key, generated and persisted on first use.
    pub fn node_secret(&mut self) -> Result<[u8; 32]> {
        self.secret_or_generate(NODE_SECRET_KEY)
    }

    /// The mesh root secret. A first device generates one; joining a mesh replaces it.
    pub fn mesh_secret(&mut self) -> Result<MeshSecret> {
        self.secret_or_generate(MESH_SECRET_KEY)
            .map(MeshSecret::from_bytes)
    }

    /// Adopts the inviter's mesh secret after a successful pairing.
    pub fn adopt_mesh_secret(&mut self, secret: &MeshSecret) -> Result<()> {
        self.db.meta_put(MESH_SECRET_KEY, secret.as_bytes())
    }

    fn secret_or_generate(&mut self, key: &str) -> Result<[u8; 32]> {
        if let Some(bytes) = self.db.meta_get(key)? {
            return bytes
                .try_into()
                .map_err(|_| CoreError::Invalid(format!("corrupt {key}")));
        }
        let fresh: [u8; 32] = scrip_proto::keys::random_bytes()?;
        self.db.meta_put(key, &fresh)?;
        Ok(fresh)
    }

    pub fn add_device(&mut self, node_id: &str, name: &str, now_ms: i64) -> Result<()> {
        self.doc.add_device(node_id, name, now_ms)?;
        self.persist(now_ms, false, &[], &[], &[])
    }

    pub fn devices(&self) -> Vec<Device> {
        self.doc.devices()
    }

    pub fn is_device(&self, node_id: &str) -> bool {
        self.doc.is_device(node_id)
    }

    // ---- CRDT sync -------------------------------------------------------------------

    pub fn version_vector(&self) -> Vec<u8> {
        self.doc.version_vector()
    }

    pub fn updates_since(&self, their_vv: &[u8]) -> Result<Vec<u8>> {
        self.doc.updates_since(their_vv)
    }

    /// Imports remote updates, records and purges anything they burned, trims an oversized
    /// scratchpad, and persists. Any failure rolls memory back to the stored state.
    pub fn apply_remote(&mut self, updates: &[u8], now_ms: i64) -> Result<bool> {
        let result = self.try_apply_remote(updates, now_ms);
        if result.is_err() {
            self.reload()?;
        }
        result
    }

    fn try_apply_remote(&mut self, updates: &[u8], now_ms: i64) -> Result<bool> {
        if !self.doc.apply_updates(updates)? {
            return Ok(false);
        }
        // Never reject a causally complete import (that would wedge sync forever); instead pull
        // an oversized merged scratchpad back under the cap with a local edit that syncs out.
        self.doc.enforce_scratchpad_cap()?;
        let newly_burned: Vec<String> = self
            .doc
            .burned_ids_raw()
            .into_iter()
            .filter(|id| !self.burned.contains(id))
            .collect();
        // Destroy content for burned ids and for anything that no longer resolves to a
        // well-formed item.
        let well_formed: HashSet<String> = self.doc.all_items().into_iter().map(|m| m.id).collect();
        let delete: Vec<String> = self
            .db
            .content_ids()?
            .into_iter()
            .filter(|id| newly_burned.contains(id) || !well_formed.contains(id))
            .collect();
        self.try_persist(now_ms, true, &[], &delete, &newly_burned)?;
        Ok(true)
    }

    // ---- content sync ----------------------------------------------------------------

    /// Active items whose content is still wanted at `now_ms` (pinned, or within TTL + grace).
    fn wanted_items(&self, now_ms: i64) -> HashMap<String, ItemMeta> {
        self.metas()
            .into_iter()
            .filter(|m| {
                m.status == ItemStatus::Active
                    && (m.pinned || m.expires_at_ms.saturating_add(GC_GRACE_MS) > now_ms)
            })
            .map(|m| (m.id.clone(), m))
            .collect()
    }

    /// Item ids this device should fetch content for.
    pub fn missing_content(&self, now_ms: i64) -> Result<Vec<String>> {
        let stored = self.db.content_ids()?;
        let mut missing: Vec<String> = self
            .wanted_items(now_ms)
            .into_keys()
            .filter(|id| !stored.contains(id))
            .collect();
        missing.sort();
        Ok(missing)
    }

    /// Content a peer asked for. Burned, expired, or unknown ids are silently skipped.
    pub fn export_content(
        &self,
        ids: &[String],
        now_ms: i64,
    ) -> Result<Vec<(String, ContentRecord)>> {
        let wanted = self.wanted_items(now_ms);
        let mut out = Vec::new();
        for id in ids.iter().filter(|id| wanted.contains_key(*id)) {
            if let Some(rec) = self.db.content(id)? {
                out.push((id.clone(), rec));
            }
        }
        Ok(out)
    }

    /// Accepts content from a peer only for wanted items, only if it opens the item's
    /// commitment, and only if it is valid for the item's kind and size limits. Returns how
    /// many records were stored.
    pub fn import_content(
        &mut self,
        records: Vec<(String, ContentRecord)>,
        now_ms: i64,
    ) -> Result<usize> {
        let wanted = self.wanted_items(now_ms);
        let accepted: Vec<(String, ContentRecord)> = records
            .into_iter()
            .filter(|(id, rec)| {
                wanted.get(id).is_some_and(|m| {
                    rec.opens(id, &m.content_commit)
                        && validate_content(m.kind, &rec.content).is_ok()
                        && serde_json::to_vec(&rec.content)
                            .is_ok_and(|b| b.len() <= MAX_CONTENT_RECORD)
                })
            })
            .collect();
        if !accepted.is_empty() {
            self.persist(now_ms, true, &accepted, &[], &[])?;
        }
        Ok(accepted.len())
    }

    /// Destroys content that is no longer wanted (expired past the grace period and unpinned,
    /// or belonging to items that left the document) and prunes bookkeeping. Returns the number
    /// of content records destroyed.
    pub fn collect_garbage(&mut self, now_ms: i64) -> Result<usize> {
        let wanted = self.wanted_items(now_ms);
        let stale: Vec<String> = self
            .db
            .content_ids()?
            .into_iter()
            .filter(|id| !wanted.contains_key(id))
            .collect();
        if !stale.is_empty() {
            self.persist(now_ms, true, &[], &stale, &[])?;
        }
        let live: HashSet<String> = self.doc.all_items().into_iter().map(|m| m.id).collect();
        self.db.prune_seen(&live)?;
        Ok(stale.len())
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
    use std::os::unix::fs::DirBuilderExt;
    // Only directories created here get 0700; an existing directory chosen by the caller keeps
    // its mode (the database files inside are still restricted to 0600).
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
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
