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
//!
//! A file item's content is only its name, MIME type and [`BlobRef`]; the bytes live in the blob
//! store ([`crate::blobs`]), which keeps exactly the blobs [`Engine::retained_blobs`] names and
//! serves only those of visible items (see [`Engine::file_blobs`]).

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::db::{Db, SaveSet};
use crate::doc::{Device, ScripDoc, is_item_id};
use crate::error::Result;
use crate::model::{
    BlobRef, ContentRecord, DEFAULT_TTL_MS, Item, ItemContent, ItemKind, ItemMeta, ItemStatus,
    MAX_CLOCK_SKEW_MS, NewItem, validate_content,
};
use scrip_proto::MeshSecret;

use crate::{CoreError, url_clean};

/// Why a scratchpad save based on an older version was refused (see
/// [`Engine::set_scratchpad_from`]); clients match on this text.
pub const PAD_CHANGED: &str = "the scratchpad changed on another device";

pub const DB_FILE: &str = "scrip.sqlite";
/// Directory (inside the data directory) holding the file blob store.
pub const BLOB_DIR: &str = "blobs";
const NODE_SECRET_KEY: &str = "node_secret";
const MESH_SECRET_KEY: &str = "mesh_secret";
const PAIRED_KEY: &str = "paired";
/// Spool outbox state (see [`Engine::spool_outbox`]).
const SPOOL_TARGET_KEY: &str = "spool_target";
const SPOOL_VV_KEY: &str = "spool_vv";
const SPOOL_FULL_AT_KEY: &str = "spool_full_at";
/// When a full refresh was last attempted but skipped as too large.
const SPOOL_FULL_TRY_KEY: &str = "spool_full_try";
/// The spool URL this device set itself (trusted even when it is plain-http loopback).
const SPOOL_LOCAL_URL_KEY: &str = "spool_url_local";
/// This device's guest rooms (JSON, secrets included; see [`crate::guest`]). Local only.
const GUEST_ROOMS_KEY: &str = "guest_rooms";
/// Upload records kept in `spool_sent`.
const SENT_BURN: &str = "burn";
const SENT_CONTENT: &str = "content";
const SENT_BLOB: &str = "blob";
/// Items whose metadata an uploaded version covered.
const SENT_ITEM: &str = "item";
/// The mesh's current spool key epoch. Every member uses the same one; rotating it (with a new
/// mesh secret, on revocation) is future work, so it is fixed for now.
pub const SPOOL_EPOCH: u64 = 0;
/// A device re-uploads its whole CRDT state at most this often (with its next change), so a
/// member whose earlier envelopes expired can still catch up from the spool alone.
pub const SPOOL_FULL_REFRESH_SECS: i64 = 24 * 60 * 60;
/// Full refreshes larger than this are skipped (deltas only; P2P sync covers the rest).
pub const SPOOL_FULL_REFRESH_MAX: usize = 8 * 1024 * 1024;
/// Files up to this size travel through the spool with their content records; larger ones are
/// fetched peer to peer only.
pub const SPOOL_MAX_BLOB: u64 = 1024 * 1024;
/// Content of an expired, unpinned item is kept this long so a late pin can still save it
/// (an offline Pin always beats auto-expiry), then destroyed by [`Engine::collect_garbage`].
pub const GC_GRACE_MS: i64 = 72 * 60 * 60 * 1000;

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// A retained file item's blob, for the blob store and its gate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileBlob {
    pub item_id: String,
    pub blob: BlobRef,
    pub pinned: bool,
    /// When the item leaves the feed (`i64::MAX` while pinned). Its bytes are served only
    /// before this, and kept for [`GC_GRACE_MS`] after it.
    pub visible_until: i64,
}

/// What this device has not yet uploaded to its spool target.
#[derive(Clone, Debug, Default)]
pub struct Outbox {
    /// CRDT updates since the last uploaded version (everything, on a full refresh).
    pub updates: Vec<u8>,
    /// The version `updates` brings a reader up to (recorded once uploaded).
    pub vv: Vec<u8>,
    /// Every item id in the document at `vv` (recorded as covered once `updates` is uploaded).
    pub items: Vec<String>,
    /// Items whose metadata a reader already has from earlier uploads: their content can be
    /// sent without this push's updates.
    pub covered: HashSet<String>,
    /// `updates` is a full refresh (record its time once uploaded).
    pub refresh: bool,
    /// A full refresh was due but the state is larger than the limit; a delta is sent instead.
    pub refresh_skipped: bool,
    /// Burned item ids not uploaded yet.
    pub burned: Vec<String>,
    /// Content records not uploaded yet (visible items only), newest first, up to the budget.
    pub content: Vec<(String, ContentRecord)>,
    /// Content records of small files (at most [`SPOOL_MAX_BLOB`]) whose bytes were not
    /// uploaded yet, newest first, up to the budget.
    pub files: Vec<(String, ContentRecord)>,
    /// More content was pending than the budget allowed.
    pub truncated: bool,
}

impl Outbox {
    /// Whether nothing at all is pending (files count only if their bytes are found).
    pub fn is_empty(&self) -> bool {
        self.updates.is_empty()
            && self.burned.is_empty()
            && self.content.is_empty()
            && self.files.is_empty()
    }
}

/// Parts of an [`Outbox`] that reached the spool (or every member directly).
#[derive(Clone, Debug, Default)]
pub struct Uploaded {
    /// Set when the CRDT updates were delivered: the version they covered.
    pub vv: Option<Vec<u8>>,
    /// Items whose metadata those updates covered (recorded only with `vv`).
    pub items: Vec<String>,
    /// The delivered updates were a full refresh.
    pub refresh: bool,
    pub burned: Vec<String>,
    pub content: Vec<String>,
    pub blobs: Vec<String>,
    /// This device's own envelope and how long to remember it, so draining skips it.
    pub envelope: Option<(String, i64)>,
}

pub struct Engine {
    doc: ScripDoc,
    db: Db,
    author: String,
    /// Mirror of the `burned` table.
    burned: HashSet<String>,
    /// Mirror of the `purged` table (content garbage-collected here).
    purged: HashSet<String>,
    /// First-sight pins: item id → (kind, content commitment, creation time). CRDT data is not
    /// authenticated, so a peer could later rewrite these fields; this device ignores that.
    pins: HashMap<String, (ItemKind, String, i64)>,
    /// Per item: how many syncs asked for its content without receiving it (in memory only).
    fetch_misses: HashMap<String, u32>,
    /// This device's own `(node_id, name)` once networking registered it.
    self_device: Option<(String, String)>,
    /// Told about every burn as it is recorded (local or from a peer).
    on_burn: Option<BurnHook>,
    /// Largest full refresh uploaded to a spool ([`SPOOL_FULL_REFRESH_MAX`]; lowered in tests).
    spool_full_max: usize,
}

/// Called with the item ids of burns as they are recorded, before anything else can observe
/// them (used to stop serving their files at once).
pub type BurnHook = Arc<dyn Fn(&[String]) + Send + Sync>;

/// Content and bookkeeping changes saved atomically with a snapshot.
#[derive(Default)]
struct Changes<'a> {
    put: &'a [(String, ContentRecord)],
    delete: &'a [String],
    burned: &'a [String],
    purged: &'a [String],
    meta: &'a [(&'a str, &'a [u8])],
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
        check_data_dir(data_dir)?;
        let path = data_dir.join(DB_FILE);
        // Tighten an existing database (and side files) before SQLite reads or writes anything.
        restrict_files(&path)?;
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
        let purged = db.purged_ids()?;
        let pins = db.item_pins()?;
        Ok(Self {
            doc,
            db,
            author,
            burned,
            purged,
            pins,
            fetch_misses: HashMap::new(),
            self_device: None,
            on_burn: None,
            spool_full_max: SPOOL_FULL_REFRESH_MAX,
        })
    }

    /// Restores memory from disk after a failed write, so memory never runs ahead of storage.
    fn reload(&mut self) -> Result<()> {
        self.doc = load_doc(&self.db)?;
        self.burned = self.db.burned_ids()?;
        self.purged = self.db.purged_ids()?;
        self.pins = self.db.item_pins()?;
        Ok(())
    }

    /// Reloads all in-memory state from disk, discarding anything not durably stored (used after
    /// a panic poisoned the engine lock).
    pub fn recover(&mut self) -> Result<()> {
        self.reload()
    }

    /// Applies the local burn record and first-sight pins over CRDT metadata.
    fn effective(&self, mut meta: ItemMeta) -> ItemMeta {
        if let Some((kind, commit, created)) = self.pins.get(&meta.id) {
            meta.kind = *kind;
            meta.content_commit.clone_from(commit);
            meta.created_at_ms = *created;
            meta.expires_at_ms = meta
                .expires_at_ms
                .min(created.saturating_add(DEFAULT_TTL_MS));
        }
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

    fn persist(&mut self, now_ms: i64, rebuild_view: bool, changes: &Changes<'_>) -> Result<()> {
        let result = self.try_persist(now_ms, rebuild_view, changes);
        if result.is_err() {
            self.reload()?;
        }
        result
    }

    fn try_persist(
        &mut self,
        now_ms: i64,
        rebuild_view: bool,
        changes: &Changes<'_>,
    ) -> Result<()> {
        self.burned.extend(changes.burned.iter().cloned());
        self.purged.extend(changes.purged.iter().cloned());
        // Conservative: revoked even if saving then fails (a reconcile re-allows a survivor).
        if !changes.burned.is_empty()
            && let Some(hook) = &self.on_burn
        {
            hook(changes.burned);
        }
        let snapshot = self.doc.snapshot()?;
        let view = if rebuild_view {
            // Burned items can never be shown again, so they are left out of the view entirely.
            let mut items = Vec::new();
            // Purged items have no content and never will again, so they are left out too.
            for meta in self
                .metas()
                .into_iter()
                .filter(|m| m.status == ItemStatus::Active && !self.purged.contains(&m.id))
            {
                let content = self.stored_content(&meta.id, changes.put)?;
                items.push(Item::from_parts(&meta, content));
            }
            Some(items)
        } else {
            None
        };
        // Pin the immutable fields of every item this device sees for the first time.
        let new_pins: Vec<(String, ItemKind, String, i64)> = self
            .doc
            .all_items()
            .into_iter()
            .filter(|m| !self.pins.contains_key(&m.id))
            .map(|m| (m.id, m.kind, m.content_commit, m.created_at_ms))
            .collect();
        let set = SaveSet {
            view: view.as_deref(),
            put_content: changes.put,
            delete_content: changes.delete,
            burned: changes.burned,
            purged: changes.purged,
            pins: &new_pins,
            meta: changes.meta,
            now_ms,
        };
        self.db.save(&snapshot, &set)?;
        for (id, kind, commit, created) in new_pins {
            self.pins.insert(id, (kind, commit, created));
        }
        if !changes.delete.is_empty() {
            self.db.scrub()?;
        }
        Ok(())
    }

    pub fn add(&mut self, new: NewItem, now_ms: i64) -> Result<Item> {
        let author = self.author.clone();
        self.add_as(new, &author, now_ms)
    }

    /// [`Engine::add`] credited to `author` instead of this device (guest-room imports say
    /// which room they came from).
    pub fn add_as(&mut self, new: NewItem, author: &str, now_ms: i64) -> Result<Item> {
        self.add_inner(new, author, uuid::Uuid::now_v7().to_string(), now_ms)
    }

    /// Whether this device has ever known item `id` (live, burned or purged).
    pub fn knows_item(&self, id: &str) -> bool {
        self.burned.contains(id) || self.purged.contains(id) || self.item(id).is_ok()
    }

    /// [`Engine::add_as`] under a caller-chosen id (a lowercase hyphenated UUID), refusing an
    /// id this device has ever known: guest imports derive the id from the envelope, so
    /// importing the same envelope twice can never create a second item.
    pub fn add_with_id(
        &mut self,
        new: NewItem,
        author: &str,
        id: &str,
        now_ms: i64,
    ) -> Result<Item> {
        if self.knows_item(id) {
            return Err(CoreError::Invalid(format!("item {id} already exists")));
        }
        self.add_inner(new, author, id.to_owned(), now_ms)
    }

    fn add_inner(&mut self, new: NewItem, author: &str, id: String, now_ms: i64) -> Result<Item> {
        let (kind, content) = build_content(new)?;
        validate_content(kind, &content).map_err(CoreError::Invalid)?;
        let record = ContentRecord::seal(content)?;
        let commit = record
            .commitment(&id)
            .ok_or_else(|| CoreError::Invalid("bad salt".into()))?;
        let meta = self.doc.add_item(&id, kind, &commit, author, now_ms)?;
        let item = Item::from_parts(&meta, Some(record.content.clone()));
        self.persist(
            now_ms,
            true,
            &Changes {
                put: &[(meta.id, record)],
                ..Changes::default()
            },
        )?;
        Ok(item)
    }

    pub fn set_pinned(&mut self, id: &str, pinned: bool) -> Result<()> {
        if self.burned.contains(id) || self.purged.contains(id) {
            return Err(CoreError::Invalid(
                "cannot pin an item whose content is gone".into(),
            ));
        }
        self.doc.set_pinned(id, pinned)?;
        self.persist(now_ms(), true, &Changes::default())
    }

    /// Burns an item: tombstones it in the CRDT, records the burn locally, and destroys its
    /// content, all in one transaction.
    pub fn burn(&mut self, id: &str) -> Result<()> {
        self.doc.item(id)?;
        self.doc.burn(id)?;
        let ids = [id.to_owned()];
        self.persist(
            now_ms(),
            true,
            &Changes {
                delete: &ids,
                burned: &ids,
                ..Changes::default()
            },
        )
    }

    pub fn item(&self, id: &str) -> Result<Item> {
        let mut meta = self.effective(self.doc.item(id)?);
        let first_seen = self.db.first_seen()?;
        let now = now_ms();
        meta.expires_at_ms = Self::clamped_expiry(&meta, &first_seen, now);
        let seen = first_seen.get(&meta.id).copied().unwrap_or(now);
        meta.created_at_ms = crate::model::shown_created_ms(meta.created_at_ms, seen);
        let content = if meta.status == ItemStatus::Burned {
            None
        } else {
            self.stored_content(id, &[])?
        };
        Ok(Item::from_parts(&meta, content))
    }

    /// Registers the hook told about every burn (see [`BurnHook`]).
    pub fn set_burn_hook(&mut self, hook: BurnHook) {
        self.on_burn = Some(hook);
    }

    pub fn scratchpad(&self) -> String {
        self.doc.scratchpad()
    }

    /// Scratchpad edits only touch the snapshot; the feed view is left alone.
    pub fn set_scratchpad(&mut self, text: &str) -> Result<()> {
        self.set_scratchpad_from(None, text)
    }

    /// Replaces the scratchpad with `text`, but only if it still reads `base` (when given):
    /// an editor that started from `base` must not undo a change another device made since.
    /// Fails with [`PAD_CHANGED`] in that case, changing nothing.
    pub fn set_scratchpad_from(&mut self, base: Option<&str>, text: &str) -> Result<()> {
        if let Some(base) = base
            && self.doc.scratchpad() != base
        {
            return Err(CoreError::Invalid(PAD_CHANGED.into()));
        }
        self.doc.set_scratchpad(text)?;
        self.persist(now_ms(), false, &Changes::default())
    }

    pub fn feed(
        &self,
        now_ms: i64,
        query: Option<&str>,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<Item>> {
        self.db.feed(now_ms, query, None, limit, offset)
    }

    /// Like [`Engine::feed`], restricted to items of the given kinds (filtered in the query, so
    /// e.g. the newest text item is found however many files are newer).
    pub fn feed_kinds(
        &self,
        now_ms: i64,
        query: Option<&str>,
        kinds: &[ItemKind],
        limit: u32,
    ) -> Result<Vec<Item>> {
        self.db.feed(now_ms, query, Some(kinds), limit, 0)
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

    /// Key proving membership of this device's mesh during sync (derived from the mesh secret).
    pub fn sync_auth_key(&mut self) -> Result<[u8; 32]> {
        Ok(self.mesh_secret()?.sync_auth_key())
    }

    /// Whether this device already belongs to a mesh with other devices.
    /// This is a local fact (set when this device joins a mesh or admits a joiner), not read
    /// from the CRDT, which any peer could edit to make the device look unpaired.
    pub fn is_paired(&self) -> bool {
        self.db.meta_get(PAIRED_KEY).ok().flatten().is_some()
    }

    /// Admits a joiner: records it as a member and marks this device paired, atomically.
    pub fn admit(&mut self, node_id: &str, name: &str, now_ms: i64) -> Result<()> {
        self.doc.add_device(node_id, name, now_ms)?;
        let meta = [(PAIRED_KEY, [1u8].as_slice())];
        self.persist(
            now_ms,
            false,
            &Changes {
                meta: &meta,
                ..Changes::default()
            },
        )
    }

    /// Whether this device holds anything of its own (items or scratchpad text). Joining a mesh
    /// is refused while it does, so pre-existing private data is never pushed to a new mesh.
    pub fn has_local_data(&self) -> bool {
        !self.doc.all_items().is_empty() || !self.doc.scratchpad().is_empty()
    }

    /// Records locally that this device belongs to a multi-device mesh.
    pub fn mark_paired(&mut self) -> Result<()> {
        self.db.meta_put(PAIRED_KEY, &[1])
    }

    /// Registers this device's own mesh entry; it is re-asserted after every import, so a peer
    /// overwriting it cannot lock this device out of its mesh until a restart.
    pub fn register_self(&mut self, node_id: &str, name: &str, now_ms: i64) -> Result<()> {
        self.self_device = Some((node_id.to_owned(), name.to_owned()));
        self.add_device(node_id, name, now_ms)
    }

    /// Joins the inviter's mesh: adopts its secret and records it as a member, atomically.
    /// Refused if this device is already paired (switching meshes would merge two meshes'
    /// data and membership; that requires an explicit reset).
    pub fn join_mesh(
        &mut self,
        secret: &MeshSecret,
        inviter_id: &str,
        inviter_name: &str,
        now_ms: i64,
    ) -> Result<()> {
        if self.has_local_data() {
            return Err(CoreError::Invalid(
                "this device has local items or notes; reset it before joining a mesh".into(),
            ));
        }
        if self.is_paired() {
            return Err(CoreError::Invalid(
                "this device is already paired; reset it before joining another mesh".into(),
            ));
        }
        self.doc.add_device(inviter_id, inviter_name, now_ms)?;
        let meta = [
            (MESH_SECRET_KEY, secret.as_bytes().as_slice()),
            (PAIRED_KEY, [1u8].as_slice()),
        ];
        self.persist(
            now_ms,
            false,
            &Changes {
                meta: &meta,
                ..Changes::default()
            },
        )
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
        self.persist(now_ms, false, &Changes::default())
    }

    /// Emulates a hostile member overwriting `node_id`'s device entry. Test-only.
    #[doc(hidden)]
    pub fn poison_device_for_test(&mut self, node_id: &str) -> Result<()> {
        self.doc.poison_device_for_test(node_id)?;
        self.persist(now_ms(), false, &Changes::default())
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
        let (changed, burned_in_batch) = self.doc.apply_updates_tracking_burns(updates)?;
        if !changed {
            return Ok(false);
        }
        // Never reject a causally complete import (that would wedge sync forever); instead pull
        // an oversized merged scratchpad back under the cap with a local edit that syncs out.
        self.doc.enforce_scratchpad_cap()?;
        if let Some((id, name)) = self.self_device.clone()
            && !self.doc.is_device(&id)
        {
            self.doc.add_device(&id, &name, now_ms)?;
        }
        // A burn counts if any imported op made it, or if the merged state shows it, however
        // malformed the rest of the item is.
        let mut newly_burned: Vec<String> = burned_in_batch
            .into_iter()
            .chain(self.doc.burned_ids_raw())
            .filter(|id| is_item_id(id) && !self.burned.contains(id))
            .collect();
        newly_burned.sort();
        newly_burned.dedup();
        // Destroy content for burned ids and for anything that no longer resolves to a
        // well-formed item.
        let well_formed: HashSet<String> = self.doc.all_items().into_iter().map(|m| m.id).collect();
        let delete: Vec<String> = self
            .db
            .content_ids()?
            .into_iter()
            .filter(|id| newly_burned.contains(id) || !well_formed.contains(id))
            .collect();
        let changes = Changes {
            delete: &delete,
            burned: &newly_burned,
            ..Changes::default()
        };
        self.try_persist(now_ms, true, &changes)?;
        Ok(true)
    }

    // ---- burns by value ---------------------------------------------------------------

    /// Every item id this device has seen burned, for exchange during sync. CRDT burn operations
    /// can be suppressed by a peer forging operation ids, so burns also travel by value.
    pub fn burned_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self
            .burned
            .iter()
            .filter(|id| is_item_id(id))
            .cloned()
            .collect();
        ids.sort();
        ids
    }

    /// Applies burns a peer reported by value for items this device knows, either in the
    /// document or by holding their content (a hostile member may have deleted the item's
    /// metadata): records them, destroys their content, and re-asserts each burn in the CRDT so
    /// it keeps propagating. Ids matching nothing local are ignored (never stored), so call this
    /// again after the sync's CRDT updates land. Returns how many were new.
    pub fn apply_peer_burns(&mut self, ids: &[String], now_ms: i64) -> Result<usize> {
        let known: HashSet<String> = self.doc.raw_item_ids().into_iter().collect();
        let stored = self.db.content_ids()?;
        let mut fresh: Vec<String> = ids
            .iter()
            .filter(|id| {
                is_item_id(id)
                    && (known.contains(*id) || stored.contains(*id))
                    && !self.burned.contains(*id)
            })
            .cloned()
            .collect();
        fresh.sort();
        fresh.dedup();
        if fresh.is_empty() {
            return Ok(0);
        }
        for id in &fresh {
            if self.doc.item(id).is_ok() {
                self.doc.burn(id)?;
            }
        }
        let delete: Vec<String> = fresh
            .iter()
            .filter(|id| stored.contains(*id))
            .cloned()
            .collect();
        self.persist(
            now_ms,
            true,
            &Changes {
                delete: &delete,
                burned: &fresh,
                ..Changes::default()
            },
        )?;
        Ok(fresh.len())
    }

    /// This device's Loro peer id (exposed for diagnostics and adversarial tests).
    pub fn peer_id(&self) -> u64 {
        self.doc.peer_id()
    }

    /// Canonical digest of the CRDT state; see [`ScripDoc::state_digest`].
    pub fn state_digest(&self) -> [u8; 32] {
        self.doc.state_digest()
    }

    // ---- Blind Spool -----------------------------------------------------------------

    /// The mesh's spool URL, if one is set and valid (a malformed value from a peer is ignored).
    ///
    /// A plain-http loopback URL is honoured only if this device set it itself or
    /// `allow_loopback_http` (offline/test mode): otherwise any member could make every other
    /// device send requests to services on its own loopback interface.
    pub fn spool_url(&self, allow_loopback_http: bool) -> Option<crate::spool::SpoolUrl> {
        let raw = self.doc.spool_url()?;
        let url = crate::spool::SpoolUrl::parse(&raw).ok()?;
        if url.is_plain_http()
            && !allow_loopback_http
            && self
                .db
                .meta_get(SPOOL_LOCAL_URL_KEY)
                .ok()
                .flatten()
                .as_deref()
                != Some(url.as_str().as_bytes())
        {
            return None;
        }
        Some(url)
    }

    /// This device's stored guest rooms (see [`crate::guest`]), if any.
    pub fn guest_rooms(&self) -> Result<Option<Vec<u8>>> {
        self.db.meta_get(GUEST_ROOMS_KEY)
    }

    /// Replaces this device's stored guest rooms (never synced to other devices). With
    /// `scrub`, the write-ahead log is checkpointed afterwards so a forgotten room key does not
    /// linger there (freed database pages are already overwritten by `secure_delete`).
    pub fn set_guest_rooms(&mut self, rooms: &[u8], scrub: bool) -> Result<()> {
        self.db.meta_put(GUEST_ROOMS_KEY, rooms)?;
        if scrub {
            self.db.scrub()?;
        }
        Ok(())
    }

    /// Sets (validated) or clears the spool URL for the whole mesh, remembering that this
    /// device chose it.
    pub fn set_spool_url(&mut self, url: Option<&str>) -> Result<()> {
        let parsed = url.map(crate::spool::SpoolUrl::parse).transpose()?;
        self.doc
            .set_spool_url(parsed.as_ref().map(crate::spool::SpoolUrl::as_str))?;
        let local = parsed
            .as_ref()
            .map_or_else(Vec::new, |u| u.as_str().as_bytes().to_vec());
        let meta = [(SPOOL_LOCAL_URL_KEY, local.as_slice())];
        self.persist(
            now_ms(),
            false,
            &Changes {
                meta: &meta,
                ..Changes::default()
            },
        )
    }

    /// Lowers the full-refresh size limit. Test-only.
    #[doc(hidden)]
    pub fn set_spool_full_refresh_max_for_test(&mut self, max: usize) {
        self.spool_full_max = max;
    }

    /// Switches the outbox to `target` (spool URL and key epoch), forgetting what was uploaded
    /// to any earlier one.
    fn spool_target(&mut self, target: &str) -> Result<()> {
        if self.db.meta_get(SPOOL_TARGET_KEY)?.as_deref() != Some(target.as_bytes()) {
            self.db.spool_reset(
                SPOOL_TARGET_KEY,
                target.as_bytes(),
                &[SPOOL_VV_KEY, SPOOL_FULL_AT_KEY, SPOOL_FULL_TRY_KEY],
            )?;
        }
        Ok(())
    }

    fn meta_secs(&self, key: &str) -> Result<Option<i64>> {
        Ok(self
            .db
            .meta_get(key)?
            .and_then(|b| <[u8; 8]>::try_from(b).ok())
            .map(i64::from_be_bytes))
    }

    /// Everything not yet uploaded to `target`: CRDT updates since the last uploaded version
    /// (the whole state when a refresh is due and small enough), unsent burns, and content
    /// records of visible items (newest first, stopping once `budget` bytes are collected).
    ///
    /// Without `allow_refresh` (a quick look at what is pending), updates are always a delta.
    /// A due refresh that is too large is skipped, logged, and not tried again for
    /// [`SPOOL_FULL_REFRESH_SECS`]; it never counts as done.
    pub fn spool_outbox(
        &mut self,
        target: &str,
        now_ms: i64,
        allow_refresh: bool,
        budget: usize,
    ) -> Result<Outbox> {
        self.spool_target(target)?;
        let mut out = Outbox {
            vv: self.doc.version_vector(),
            items: self.doc.raw_item_ids(),
            ..Outbox::default()
        };
        let sent_vv = self.db.meta_get(SPOOL_VV_KEY)?.unwrap_or_default();
        if self.doc.has_changes_since(&sent_vv) {
            let now_secs = now_ms / 1000;
            let due = |last: Option<i64>| {
                last.is_none_or(|t| now_secs.saturating_sub(t) >= SPOOL_FULL_REFRESH_SECS)
            };
            let try_full = allow_refresh
                && due(self.meta_secs(SPOOL_FULL_AT_KEY)?)
                && due(self.meta_secs(SPOOL_FULL_TRY_KEY)?);
            let full = if try_full {
                let full = self.doc.updates_since(&[])?;
                if full.len() <= self.spool_full_max {
                    Some(full)
                } else {
                    tracing::warn!(
                        len = full.len(),
                        max = self.spool_full_max,
                        "spool full refresh skipped (too large); sending changes only"
                    );
                    out.refresh_skipped = true;
                    self.db
                        .meta_put(SPOOL_FULL_TRY_KEY, &now_secs.to_be_bytes())?;
                    None
                }
            } else {
                None
            };
            out.refresh = full.is_some();
            out.updates = match full {
                Some(full) => full,
                None => self.doc.updates_since(&sent_vv)?,
            };
            out.covered = self.db.spool_sent(SENT_ITEM)?;
        } else {
            // Everything here was uploaded: readers have every item's metadata.
            out.covered = out.items.iter().cloned().collect();
        }
        let sent_burns = self.db.spool_sent(SENT_BURN)?;
        out.burned = self
            .burned_ids()
            .into_iter()
            .filter(|id| !sent_burns.contains(id))
            .collect();
        let sent_content = self.db.spool_sent(SENT_CONTENT)?;
        let sent_blobs = self.db.spool_sent(SENT_BLOB)?;
        let wanted = self.live_items(now_ms, 0)?;
        let mut held: Vec<String> = self
            .db
            .content_ids()?
            .into_iter()
            .filter(|id| wanted.contains_key(id))
            .filter(|id| !sent_content.contains(id) || !sent_blobs.contains(id))
            .collect();
        // UUIDv7 ids sort by creation time: newest first.
        held.sort_by(|a, b| b.cmp(a));
        let mut used = 0usize;
        for id in held {
            let Some(meta) = wanted.get(&id) else {
                continue;
            };
            let Some(rec) = self.db.content(&id)? else {
                continue;
            };
            if !rec.opens(&id, &meta.content_commit) {
                continue;
            }
            let small_file = rec
                .content
                .blob
                .as_ref()
                .filter(|b| b.size <= SPOOL_MAX_BLOB)
                .map(|b| b.size);
            let wants_blob = small_file.is_some() && !sent_blobs.contains(&id);
            let wants_content = !sent_content.contains(&id);
            if !wants_blob && !wants_content {
                continue;
            }
            let size = id.len()
                + rec.salt.len()
                + serde_json::to_vec(&rec.content).map_or(0, |b| b.len())
                + if wants_blob {
                    usize::try_from(small_file.unwrap_or(0)).unwrap_or(usize::MAX)
                } else {
                    0
                };
            if used.saturating_add(size) > budget {
                out.truncated = true;
                break;
            }
            used += size;
            if wants_blob {
                out.files.push((id.clone(), rec.clone()));
            }
            if wants_content {
                out.content.push((id, rec));
            }
        }
        Ok(out)
    }

    /// Records what reached the spool (or every member), in one transaction.
    pub fn spool_mark_uploaded(&mut self, target: &str, up: &Uploaded, now_ms: i64) -> Result<()> {
        self.spool_target(target)?;
        let mut sent: Vec<(String, &str)> = Vec::new();
        sent.extend(up.burned.iter().map(|id| (id.clone(), SENT_BURN)));
        sent.extend(up.content.iter().map(|id| (id.clone(), SENT_CONTENT)));
        sent.extend(up.blobs.iter().map(|id| (id.clone(), SENT_BLOB)));
        let full_at = (now_ms / 1000).to_be_bytes();
        let mut meta: Vec<(&str, &[u8])> = Vec::new();
        if let Some(vv) = &up.vv {
            sent.extend(up.items.iter().map(|id| (id.clone(), SENT_ITEM)));
            meta.push((SPOOL_VV_KEY, vv));
            if up.refresh {
                meta.push((SPOOL_FULL_AT_KEY, &full_at));
            }
        }
        let seen: Vec<(String, i64)> = up.envelope.iter().cloned().collect();
        self.db.spool_record(&seen, &sent, &meta)
    }

    /// Whether every CRDT change here was already uploaded to `target`; if so, returns this
    /// device's own operation count, to tell later whether applying something added local
    /// operations (which would still need uploading).
    pub fn spool_outbox_clean(&mut self, target: &str) -> Result<Option<i32>> {
        self.spool_target(target)?;
        let sent_vv = self.db.meta_get(SPOOL_VV_KEY)?.unwrap_or_default();
        Ok((!self.doc.has_changes_since(&sent_vv)).then(|| self.doc.own_op_count()))
    }

    /// Records what arrived from the spool as already there, so it is not echoed back: the
    /// burns and content records, and the whole current version when nothing was pending
    /// before (`clean` from [`Engine::spool_outbox_clean`]) and applying added no local
    /// operations (e.g. a trimmed scratchpad or a re-asserted membership entry).
    pub fn spool_note_received(
        &mut self,
        target: &str,
        clean: Option<i32>,
        burned: &[String],
        content: &[String],
    ) -> Result<()> {
        let unchanged = clean.is_some_and(|ops| ops == self.doc.own_op_count());
        let up = Uploaded {
            vv: unchanged.then(|| self.doc.version_vector()),
            items: if unchanged {
                self.doc.raw_item_ids()
            } else {
                Vec::new()
            },
            refresh: false,
            burned: burned
                .iter()
                .filter(|id| self.burned.contains(*id))
                .cloned()
                .collect(),
            content: content.to_vec(),
            blobs: Vec::new(),
            envelope: None,
        };
        self.spool_mark_uploaded(target, &up, now_ms())
    }

    /// Of `ids`, those this device knows nothing about: not in the document, never burned or
    /// purged. Content for them arrived before their metadata.
    pub fn spool_unknown_items(&self, ids: &[String]) -> Vec<String> {
        let known: HashSet<String> = self.doc.raw_item_ids().into_iter().collect();
        ids.iter()
            .filter(|id| {
                !known.contains(*id) && !self.burned.contains(*id) && !self.purged.contains(*id)
            })
            .cloned()
            .collect()
    }

    /// Envelopes processed (or uploaded) here whose replays are not yet stale.
    pub fn spool_seen(&self, now_secs: i64) -> Result<HashSet<String>> {
        self.db.spool_seen(now_secs)
    }

    /// Remembers processed envelopes until `until_secs`; forgets those already stale.
    pub fn spool_record_processed(&mut self, ids: &[(String, i64)], now_secs: i64) -> Result<()> {
        self.db.spool_prune_seen(now_secs)?;
        self.db.spool_record(ids, &[], &[])
    }

    /// Forgets every processed envelope, so the next drain re-applies them. Test-only.
    #[doc(hidden)]
    pub fn spool_forget_processed_for_test(&mut self) -> Result<()> {
        self.db.spool_forget_seen_for_test()
    }

    // ---- content sync ----------------------------------------------------------------

    /// Effective expiry: the CRDT expiry capped at `sort + TTL`, where
    /// `sort = min(created, first_seen + skew)`, exactly as the feed view computes it. Items not
    /// seen yet count as first seen at `now_ms`.
    fn clamped_expiry(meta: &ItemMeta, first_seen: &HashMap<String, i64>, now_ms: i64) -> i64 {
        let seen = first_seen.get(&meta.id).copied().unwrap_or(now_ms);
        let sort = meta
            .created_at_ms
            .min(seen.saturating_add(MAX_CLOCK_SKEW_MS));
        meta.expires_at_ms.min(sort.saturating_add(DEFAULT_TTL_MS))
    }

    /// Active, never-purged items whose content is still wanted at `now_ms`: pinned, or not
    /// yet expired plus `grace_ms`.
    fn live_items(&self, now_ms: i64, grace_ms: i64) -> Result<HashMap<String, ItemMeta>> {
        let first_seen = self.db.first_seen()?;
        Ok(self
            .metas()
            .into_iter()
            .filter(|m| {
                m.status == ItemStatus::Active
                    && !self.purged.contains(&m.id)
                    && (m.pinned
                        || Self::clamped_expiry(m, &first_seen, now_ms).saturating_add(grace_ms)
                            > now_ms)
            })
            .map(|m| (m.id.clone(), m))
            .collect())
    }

    /// Item ids this device should fetch content for: visible items only (never expired ones),
    /// newest first by the same clamped sort time the feed uses, with ids that recent syncs
    /// failed to obtain moved to the back so unfillable ids cannot starve the rest.
    pub fn missing_content(&self, now_ms: i64) -> Result<Vec<String>> {
        let stored = self.db.content_ids()?;
        let first_seen = self.db.first_seen()?;
        let mut missing: Vec<(u32, i64, String)> = self
            .live_items(now_ms, 0)?
            .into_values()
            .filter(|m| !stored.contains(&m.id))
            .map(|m| {
                let seen = first_seen.get(&m.id).copied().unwrap_or(now_ms);
                let sort = m.created_at_ms.min(seen.saturating_add(MAX_CLOCK_SKEW_MS));
                (
                    self.fetch_misses.get(&m.id).copied().unwrap_or(0),
                    sort,
                    m.id,
                )
            })
            .collect();
        missing.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)).then(b.2.cmp(&a.2)));
        Ok(missing.into_iter().map(|(_, _, id)| id).collect())
    }

    /// Records that a sync asked for these ids and did not receive them.
    pub fn note_unfulfilled(&mut self, ids: &[String]) {
        for id in ids {
            *self.fetch_misses.entry(id.clone()).or_default() += 1;
        }
    }

    /// Content a peer asked for, while this device still retains it (TTL + grace), stopping
    /// before the serialized total would exceed `budget_bytes`. Burned, purged, unknown, and
    /// duplicate ids are skipped.
    pub fn export_content(
        &self,
        ids: &[String],
        now_ms: i64,
        budget_bytes: usize,
    ) -> Result<Vec<(String, ContentRecord)>> {
        let retained = self.live_items(now_ms, GC_GRACE_MS)?;
        let mut seen: HashSet<&String> = HashSet::new();
        let mut out = Vec::new();
        let mut used = 0usize;
        for id in ids {
            if !retained.contains_key(id) || !seen.insert(id) {
                continue;
            }
            let Some(rec) = self.db.content(id)? else {
                continue;
            };
            // Never serve a record that no longer opens the item's (pinned) commitment.
            if !retained
                .get(id)
                .is_some_and(|m| rec.opens(id, &m.content_commit))
            {
                continue;
            }
            let size = id.len()
                + rec.salt.len()
                + serde_json::to_vec(&rec.content).map_or(usize::MAX, |b| b.len());
            if used.saturating_add(size) > budget_bytes {
                break;
            }
            used += size;
            out.push((id.clone(), rec));
        }
        Ok(out)
    }

    /// Accepts content from a peer only for visible items that do not have content yet, only
    /// if it opens the item's commitment, and only if it is valid for the item's kind. Returns
    /// how many records were stored.
    pub fn import_content(
        &mut self,
        records: Vec<(String, ContentRecord)>,
        now_ms: i64,
    ) -> Result<usize> {
        self.import_content_ids(records, now_ms)
            .map(|ids| ids.len())
    }

    /// Like [`Engine::import_content`] but returns the ids actually stored.
    pub fn import_content_ids(
        &mut self,
        records: Vec<(String, ContentRecord)>,
        now_ms: i64,
    ) -> Result<Vec<String>> {
        let wanted = self.live_items(now_ms, 0)?;
        let mut have = self.db.content_ids()?;
        let mut accepted: Vec<(String, ContentRecord)> = Vec::new();
        for (id, rec) in records {
            let valid = wanted.get(&id).is_some_and(|m| {
                rec.opens(&id, &m.content_commit) && validate_content(m.kind, &rec.content).is_ok()
            });
            if valid && have.insert(id.clone()) {
                accepted.push((id, rec));
            }
        }
        if !accepted.is_empty() {
            self.persist(
                now_ms,
                true,
                &Changes {
                    put: &accepted,
                    ..Changes::default()
                },
            )?;
        }
        let ids: Vec<String> = accepted.into_iter().map(|(id, _)| id).collect();
        for id in &ids {
            self.fetch_misses.remove(id);
        }
        Ok(ids)
    }

    // ---- file blobs ------------------------------------------------------------------

    /// Every file item whose content this device retains (the window [`Engine::export_content`]
    /// serves content in: active, never purged, pinned or within expiry plus [`GC_GRACE_MS`]),
    /// with its blob and until when it is visible. Newest first.
    pub fn file_blobs(&self, now_ms: i64) -> Result<Vec<FileBlob>> {
        let first_seen = self.db.first_seen()?;
        let mut out = Vec::new();
        for (id, meta) in self.live_items(now_ms, GC_GRACE_MS)? {
            if meta.kind != ItemKind::File {
                continue;
            }
            let Some(rec) = self.db.content(&id)? else {
                continue;
            };
            if !rec.opens(&id, &meta.content_commit) {
                continue;
            }
            let Some(blob) = rec.content.blob else {
                continue;
            };
            let visible_until = if meta.pinned {
                i64::MAX
            } else {
                Self::clamped_expiry(&meta, &first_seen, now_ms)
            };
            out.push(FileBlob {
                item_id: id,
                blob,
                pinned: meta.pinned,
                visible_until,
            });
        }
        // UUIDv7 ids sort by creation time.
        out.sort_by(|a, b| b.item_id.cmp(&a.item_id));
        Ok(out)
    }

    /// Blob references of file items whose content this device retains, keyed by item id:
    /// exactly the blobs the blob store keeps (everything else in it is deleted). Includes the
    /// grace period after expiry, so a late pin still saves the bytes.
    pub fn retained_blobs(&self, now_ms: i64) -> Result<HashMap<String, BlobRef>> {
        Ok(self
            .file_blobs(now_ms)?
            .into_iter()
            .map(|f| (f.item_id, f.blob))
            .collect())
    }

    /// File items visible now whose content (and so blob reference) this device has: the blobs
    /// it should hold and may serve. Newest first.
    pub fn wanted_blobs(&self, now_ms: i64) -> Result<Vec<(String, BlobRef)>> {
        Ok(self
            .file_blobs(now_ms)?
            .into_iter()
            .filter(|f| f.visible_until > now_ms)
            .map(|f| (f.item_id, f.blob))
            .collect())
    }

    /// Destroys content that is no longer retained (unpinned and expired past the grace period,
    /// or belonging to items that left the document) and records it as purged so it is never
    /// fetched again; prunes `seen` to live items. Returns the number of records destroyed.
    pub fn collect_garbage(&mut self, now_ms: i64) -> Result<usize> {
        let retained = self.live_items(now_ms, GC_GRACE_MS)?;
        let stale: Vec<String> = self
            .db
            .content_ids()?
            .into_iter()
            .filter(|id| !retained.contains_key(id))
            .collect();
        if !stale.is_empty() {
            let changes = Changes {
                delete: &stale,
                purged: &stale,
                ..Changes::default()
            };
            self.persist(now_ms, true, &changes)?;
        }
        // Keep first-seen times for every item still in the document, even malformed ones, so
        // temporarily corrupting an item cannot reset its clock.
        let live: HashSet<String> = self
            .doc
            .raw_item_ids()
            .into_iter()
            .filter(|id| !self.burned.contains(id))
            .collect();
        self.db.prune_seen(&live)?;
        // Upload records of items that left the document (burns stay recorded).
        let mut keep = live;
        keep.extend(self.burned.iter().cloned());
        self.db.spool_prune_sent(&keep)?;
        let wanted = self.live_items(now_ms, 0)?;
        self.fetch_misses.retain(|id, _| wanted.contains_key(id));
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

/// Erases this device's Scrip data in `data_dir` (database, mesh secret, node identity, items,
/// stored files), returning it to a fresh, unpaired state. The engine for that directory must
/// be closed. Deleted content is not recoverable.
pub fn reset_data_dir(data_dir: &Path) -> Result<()> {
    match std::fs::remove_dir_all(data_dir.join(BLOB_DIR)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
        _ => {}
    }
    for suffix in ["", "-wal", "-shm"] {
        let mut name = data_dir.join(DB_FILE).into_os_string();
        name.push(suffix);
        match std::fs::remove_file(&name) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
    }
    Ok(())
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

/// Refuses a data directory another local user could tamper with: one that is a symlink, is not
/// owned by this user, or is world-writable. One of ours that the group can access is chmodded
/// to 0700, but only while it holds nothing besides this device's database files (each owned by
/// this user), so a shared directory is never silently closed. Also refuses a database path that
/// is a symlink (a planted link could redirect secrets elsewhere). The directory is inspected
/// and changed through one descriptor opened without following symlinks.
#[cfg(unix)]
fn check_data_dir(dir: &Path) -> Result<()> {
    use rustix::fs::{Mode, OFlags};
    let not_real =
        || CoreError::Invalid("data directory must be a real directory, not a symlink".into());
    let fd = rustix::fs::open(
        dir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| match e {
        rustix::io::Errno::LOOP | rustix::io::Errno::NOTDIR => not_real(),
        e => CoreError::Io(e.into()),
    })?;
    let stat = rustix::fs::fstat(&fd).map_err(std::io::Error::from)?;
    let uid = rustix::process::geteuid().as_raw();
    if stat.st_uid != uid {
        return Err(CoreError::Invalid(
            "data directory is owned by another user".into(),
        ));
    }
    // `st_mode` is narrower than u32 on some platforms.
    #[allow(clippy::useless_conversion)]
    let mode = u32::from(stat.st_mode) & 0o7777;
    if mode & 0o002 != 0 {
        return Err(CoreError::Invalid(
            "data directory is writable by all users; chmod it to 0700".into(),
        ));
    }
    let open_to_others = mode & 0o077 != 0;
    check_dir_entries(&fd, uid, open_to_others)?;
    if open_to_others {
        rustix::fs::fchmod(&fd, Mode::from_raw_mode(0o700)).map_err(std::io::Error::from)?;
        // Something may have been planted between the scan and the chmod; nothing can be added
        // after it, so a second scan settles the question.
        check_dir_entries(&fd, uid, true)?;
    }
    Ok(())
}

/// Checks the directory open at `fd` (never by path, so it cannot be swapped underneath): the
/// database files, if present, are regular files of this user; with `only_ours`, the directory
/// holds nothing else.
#[cfg(unix)]
fn check_dir_entries(fd: &rustix::fd::OwnedFd, uid: u32, only_ours: bool) -> Result<()> {
    use rustix::fs::{AtFlags, FileType};
    let io = |e: rustix::io::Errno| CoreError::Io(e.into());
    let ours: Vec<String> = ["", "-wal", "-shm", "-journal", "-lock"]
        .iter()
        .map(|suffix| format!("{DB_FILE}{suffix}"))
        .collect();
    let mut dir = rustix::fs::Dir::read_from(fd).map_err(io)?;
    while let Some(entry) = dir.read() {
        let entry = entry.map_err(io)?;
        let name = entry.file_name();
        if name == c"." || name == c".." {
            continue;
        }
        if name.to_str().is_ok_and(|n| n == BLOB_DIR) {
            let stat = rustix::fs::statat(fd, name, AtFlags::SYMLINK_NOFOLLOW).map_err(io)?;
            if FileType::from_raw_mode(stat.st_mode) != FileType::Directory || stat.st_uid != uid {
                return Err(CoreError::Invalid(
                    "the blob store path is not a directory of this user".into(),
                ));
            }
            continue;
        }
        let is_ours = name.to_str().is_ok_and(|n| ours.iter().any(|o| o == n));
        if !is_ours {
            if only_ours {
                return Err(CoreError::Invalid(
                    "data directory is shared with other files and open to other users; use a \
                     dedicated directory or chmod it to 0700"
                        .into(),
                ));
            }
            continue;
        }
        let stat = rustix::fs::statat(fd, name, AtFlags::SYMLINK_NOFOLLOW).map_err(io)?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
            return Err(CoreError::Invalid(
                "database path is a symlink or not a regular file".into(),
            ));
        }
        if stat.st_uid != uid {
            return Err(CoreError::Invalid(
                "database file is owned by another user".into(),
            ));
        }
    }
    Ok(())
}

#[cfg(not(unix))]
fn check_data_dir(_dir: &Path) -> Result<()> {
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
