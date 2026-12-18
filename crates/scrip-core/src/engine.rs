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
//!
//! Membership comes only from the signed ledger ([`crate::ledger`]), persisted append-only in
//! SQLite: [`Engine::admit`] signs an admission, [`Engine::remove_device`] signs a removal record
//! that commits to the surviving members and rotates to a new mesh secret in one write. A secret
//! is adopted only for an epoch whose adopted record names its hash
//! ([`Engine::adopt_rotation`]). The CRDT's `devices` map is display metadata (names) and its
//! record lists are a delivery channel; neither is ever trusted for membership.
//! [`Engine::reset_to_unpaired`] erases everything (used when this device leaves; see
//! [`crate::net`]).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::db::{Db, SaveSet};
use crate::doc::{Device, ScripDoc, is_item_id};
use crate::error::Result;
use crate::ledger::{Checkpoint, DeviceId, Ledger, Node};
use crate::model::{
    BlobRef, ContentRecord, DEFAULT_TTL_MS, Item, ItemContent, ItemKind, ItemMeta, ItemStatus,
    MAX_CLOCK_SKEW_MS, NewItem, validate_content,
};
use scrip_proto::removal::{KIND_RECOVER, KIND_REMOVE, RemovalDraft, secret_hash};
use scrip_proto::{AdmissionRecord, MeshSecret, RemovalRecord};

use crate::{CoreError, url_clean};

/// JSON form of the per-epoch secrets (oldest first).
fn secrets_json(secrets: &BTreeMap<u64, [u8; 32]>) -> Result<Vec<u8>> {
    let entries: Vec<(u64, [u8; 32])> = secrets.iter().map(|(e, s)| (*e, *s)).collect();
    serde_json::to_vec(&entries).map_err(|e| CoreError::Invalid(e.to_string()))
}

fn json<T: serde::Serialize>(value: &T) -> Result<Vec<u8>> {
    serde_json::to_vec(value).map_err(|e| CoreError::Invalid(e.to_string()))
}

fn device_bytes(node_id: &str) -> Result<DeviceId> {
    let mut bytes = [0u8; 32];
    hex::decode_to_slice(node_id.to_ascii_lowercase(), &mut bytes)
        .map_err(|_| CoreError::Invalid("device id must be 32-byte hex".into()))?;
    Ok(bytes)
}

fn now_secs() -> i64 {
    now_ms() / 1000
}

/// Ledger changes waiting for the next write.
#[derive(Default)]
struct LedgerDelta {
    rows: Vec<crate::db::LedgerRow>,
    notices: Vec<crate::db::NoticeRow>,
    legacy: Vec<String>,
    /// The checkpoint, chain or secrets changed (their `meta` values are rewritten).
    state: bool,
    /// The ledger tables are replaced (joining another mesh).
    reset: bool,
    /// Records were appended to the document (its update must be written too).
    crdt: bool,
}

impl LedgerDelta {
    fn is_empty(&self) -> bool {
        self.rows.is_empty()
            && self.notices.is_empty()
            && self.legacy.is_empty()
            && !self.state
            && !self.crdt
    }

    fn absorb(&mut self, merged: &crate::ledger::Merged) -> Result<()> {
        for record in &merged.admissions {
            self.rows.push(crate::db::LedgerRow {
                table: crate::db::LedgerTable::Admissions,
                record_id: hex::encode(record.id()?),
                epoch: i64::try_from(record.epoch).unwrap_or(i64::MAX),
                record: record.encode()?,
            });
        }
        for record in &merged.removals {
            self.rows.push(crate::db::LedgerRow {
                table: crate::db::LedgerTable::Removals,
                record_id: hex::encode(record.id()?),
                epoch: i64::try_from(record.epoch).unwrap_or(i64::MAX),
                record: record.encode()?,
            });
        }
        if !merged.is_empty() {
            self.state = true;
        }
        Ok(())
    }
}

/// An old-epoch spool notice that is due: the signed record (and the admissions its surviving
/// set rests on), sealed for the mailbox of the epoch it rotated away from.
#[derive(Clone)]
pub struct SpoolNotice {
    pub record_id: String,
    pub mailbox_epoch: u64,
    pub secret: [u8; 32],
    pub removals: Vec<RemovalRecord>,
    pub admissions: Vec<AdmissionRecord>,
}

impl std::fmt::Debug for SpoolNotice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpoolNotice")
            .field("record_id", &self.record_id)
            .field("mailbox_epoch", &self.mailbox_epoch)
            .finish_non_exhaustive()
    }
}

/// What an inviter hands a joiner (see [`scrip_proto::frames::PairFrame::Accept`]).
pub struct PairingGrant {
    /// Secrets newest first.
    pub secrets: Vec<(u64, [u8; 32])>,
    pub checkpoint: scrip_proto::frames::LedgerCheckpoint,
    pub admissions: Vec<AdmissionRecord>,
    pub removals: Vec<RemovalRecord>,
}

/// Why a scratchpad save based on an older version was refused (see
/// [`Engine::set_scratchpad_from`]); clients match on this text.
pub const PAD_CHANGED: &str = "the scratchpad changed on another device";

pub const DB_FILE: &str = "scrip.sqlite";
/// Directory (inside the data directory) holding the file blob store.
pub const BLOB_DIR: &str = "blobs";
const NODE_SECRET_KEY: &str = "node_secret";
/// The mesh secret per key epoch (JSON `Vec<(u64, [u8; 32])>`, oldest first). The last entry is
/// current; older ones stay only to authenticate a member that missed a removal and to verify a
/// rotation chain. Bounded by [`scrip_proto::frames::MAX_SECRET_EPOCHS`].
const MESH_SECRETS_KEY: &str = "mesh_secrets";
/// Set before a leave starts; the next start notifies a member (if it can) and finishes the
/// wipe if the leave did not complete.
const LEAVING_KEY: &str = "leaving";
/// The ledger's checkpoint and adopted chain (JSON; see [`crate::ledger`]).
const LEDGER_CHECKPOINT_KEY: &str = "ledger_checkpoint";
const LEDGER_CHAIN_KEY: &str = "ledger_chain";
/// The newest conflict epoch the person dismissed (big-endian `u64`).
const CONFLICT_ACK_KEY: &str = "removal_conflict_ack";
/// How long an old-epoch spool notice is retried (the spool keeps a drop this long).
pub const SPOOL_NOTICE_TTL_SECS: i64 = 48 * 60 * 60;
/// A delivered notice is dropped again this often until it expires, since the removed device
/// still holds the old mailbox's credentials and can delete it.
pub const SPOOL_NOTICE_REPEAT_SECS: i64 = 6 * 60 * 60;
/// A notice that could not be delivered is retried after this long.
pub const SPOOL_NOTICE_RETRY_SECS: i64 = 5 * 60;
/// Most records one duty pass signs (recoveries and re-issued removals).
const MAX_DUTY_STEPS: usize = 8;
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
/// Whether this device watches its system clipboard. Local only, never synced.
const CLIPBOARD_WATCH_KEY: &str = "clipboard_watch";
/// The clip this device last put on its clipboard from another device. Local only.
const CLIPBOARD_PASTED_KEY: &str = "clipboard_pasted";
/// Whether an incoming clip shows a desktop notification. Local only, never synced.
const CLIPBOARD_NOTIFY_KEY: &str = "clipboard_notify";
/// Upload records kept in `spool_sent`.
const SENT_BURN: &str = "burn";
const SENT_CONTENT: &str = "content";
const SENT_BLOB: &str = "blob";
/// Items whose metadata an uploaded version covered.
const SENT_ITEM: &str = "item";
/// Mesh-secret epochs a device keeps (and a rotation chain may span). A device offline across
/// more removals than this cannot catch up and has to pair again.
pub const MAX_MESH_SECRET_HISTORY: usize = scrip_proto::frames::MAX_SECRET_EPOCHS;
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
/// Writes between full CRDT snapshots. In between, each write appends only its own update.
pub const SNAPSHOT_COMPACT_EVERY: u32 = 200;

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

/// One verified spool envelope, ready to apply in a batch.
#[derive(Clone, Debug)]
pub struct SpoolEnvelope {
    /// Hex envelope id, recorded once the whole body is stored.
    pub envelope_id: String,
    /// Hex signing device; membership is re-checked under the engine lock.
    pub sender: String,
    pub updates: Vec<u8>,
    pub burned: Vec<String>,
    pub content: Vec<(String, ContentRecord)>,
    /// Signed removal records announced to this old key epoch (no secrets in them).
    pub removals: Vec<RemovalRecord>,
    /// Signed admissions those records' surviving sets rest on.
    pub admissions: Vec<AdmissionRecord>,
    /// Every item id the envelope names (content and file bytes).
    pub named: Vec<String>,
    /// When the processed envelope id may be forgotten.
    pub until_secs: i64,
    /// False while file bytes still have to be stored, so the envelope is recorded as processed
    /// only after that succeeds.
    pub record_processed: bool,
}

/// How one envelope fared in [`Engine::apply_spool_round`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SpoolEnvelopeOutcome {
    NotMember,
    /// Needs history or item metadata this device lacks; nothing is recorded.
    Pending,
    /// Refused for good (malformed CRDT updates); recorded as processed.
    Rejected(String),
    /// The whole body was applied.
    Applied {
        changed: bool,
        content: usize,
        burns: usize,
    },
}

/// Spool bookkeeping gathered while applying a batch.
#[derive(Default)]
struct SpoolBookkeeping {
    seen: Vec<(String, i64)>,
    sent: BTreeSet<(String, String)>,
    meta: Vec<(String, Vec<u8>)>,
    /// The version reached by the last envelope that left this device's own op count alone;
    /// every item at that version is covered by it.
    clean_vv: Option<Vec<u8>>,
}

impl SpoolBookkeeping {
    fn is_empty(&self) -> bool {
        self.seen.is_empty()
            && self.sent.is_empty()
            && self.meta.is_empty()
            && self.clean_vv.is_none()
    }
}

/// How one envelope failed, so the round knows whether to refuse it alone or to abort: a refusal
/// may have left part of the body in the document and must be undone.
enum EnvelopeFault {
    Refused(String),
    Fatal(CoreError),
}

impl From<CoreError> for EnvelopeFault {
    fn from(e: CoreError) -> Self {
        Self::Fatal(e)
    }
}

/// One pass of a drain round that applied the envelopes it was given (see
/// [`Engine::apply_spool_round`]).
struct RoundResult {
    outcomes: Vec<SpoolEnvelopeOutcome>,
    retried: bool,
    /// The envelope whose partial import must be discarded, with its refusal: the round has to
    /// run again without it.
    refused: Option<(usize, String)>,
}

pub struct Engine {
    doc: ScripDoc,
    db: Db,
    author: String,
    /// Mirror of the `burned` table.
    burned: HashSet<String>,
    /// Mirror of the `purged` table (content garbage-collected here).
    purged: HashSet<String>,
    /// The mesh secret per key epoch, oldest first (the last is current). Every epoch after the
    /// ledger's checkpoint matches the adopted chain.
    secrets: BTreeMap<u64, [u8; 32]>,
    /// Who is in the mesh (see [`crate::ledger`]).
    ledger: Ledger,
    /// CRDT ledger entries already handed to the ledger (memory only).
    seen_entries: HashSet<String>,
    /// Hex of every stored ledger record, to re-assert entries a peer deletes from the CRDT.
    stored_hex: BTreeMap<String, (bool, String)>,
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
    /// Version vector of the document as last written to disk.
    saved_vv: Vec<u8>,
    /// Writes appended to the update log since the last full snapshot.
    writes_since_snapshot: u32,
}

/// Called with the item ids of burns as they are recorded, before anything else can observe
/// them (used to stop serving their files at once).
pub type BurnHook = Arc<dyn Fn(&[String]) + Send + Sync>;

/// Content and bookkeeping changes saved atomically with a snapshot or update.
#[derive(Default)]
struct Changes<'a> {
    put: &'a [(String, ContentRecord)],
    delete: &'a [String],
    burned: &'a [String],
    purged: &'a [String],
    /// Item ids whose view row must be refreshed (their metadata changed locally).
    touched: &'a [String],
    /// Ledger records, notices and state to store.
    ledger: Option<&'a LedgerDelta>,
    meta: &'a [(&'a str, &'a [u8])],
}

/// Effects gathered across several remote envelopes so they reach storage in one write.
#[derive(Default)]
struct Accumulated {
    put: Vec<(String, ContentRecord)>,
    delete: BTreeSet<String>,
    burned: BTreeSet<String>,
    ledger: LedgerDelta,
    touched: BTreeSet<String>,
    /// The document itself changed (an import, a burn or a scratchpad trim).
    crdt_changed: bool,
}

impl Accumulated {
    /// Content destroyed before it is ever written must not be inserted afterwards.
    fn delete_content(&mut self, id: &str) {
        self.put.retain(|(put_id, _)| put_id != id);
        self.touched.remove(id);
        self.delete.insert(id.to_owned());
    }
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
        let saved_vv = doc.version_vector();
        let writes_since_snapshot = db.update_count()?;
        let burned = db.burned_ids()?;
        let purged = db.purged_ids()?;
        let pins = db.item_pins()?;
        let mut engine = Self {
            doc,
            db,
            author,
            burned,
            purged,
            secrets: BTreeMap::new(),
            ledger: Ledger::new([0; 32], Checkpoint::genesis(BTreeSet::new(), [0; 32])),
            seen_entries: HashSet::new(),
            stored_hex: BTreeMap::new(),
            pins,
            fetch_misses: HashMap::new(),
            self_device: None,
            on_burn: None,
            spool_full_max: SPOOL_FULL_REFRESH_MAX,
            saved_vv,
            writes_since_snapshot,
        };
        // A database upgraded from the old schema may hold items without first-sight pins.
        engine.ensure_pins()?;
        engine.load_membership()?;
        Ok(engine)
    }

    /// Records first-sight pins for well-formed items the table does not know yet. This is the
    /// one whole-document pass, done only on open, so an ordinary write never scans every item.
    fn ensure_pins(&mut self) -> Result<()> {
        let missing: Vec<(String, ItemKind, String, i64)> = self
            .doc
            .all_items()
            .into_iter()
            .filter(|m| !self.pins.contains_key(&m.id))
            .map(|m| (m.id, m.kind, m.content_commit, m.created_at_ms))
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        self.db.save_pins(&missing)?;
        for (id, kind, commit, created) in missing {
            self.pins.insert(id, (kind, commit, created));
        }
        Ok(())
    }

    /// Restores memory from disk after a failed write, so memory never runs ahead of storage.
    fn reload(&mut self) -> Result<()> {
        self.doc = load_doc(&self.db)?;
        self.saved_vv = self.doc.version_vector();
        self.writes_since_snapshot = self.db.update_count()?;
        self.burned = self.db.burned_ids()?;
        self.purged = self.db.purged_ids()?;
        self.pins = self.db.item_pins()?;
        self.load_membership()?;
        Ok(())
    }

    /// Writes a full CRDT snapshot and drops the update log, so a clean shutdown leaves nothing
    /// to replay. Safe to call at any time; a crash before it simply replays the log on open.
    pub fn checkpoint(&mut self) -> Result<()> {
        if self.writes_since_snapshot == 0 {
            return Ok(());
        }
        let snapshot = self.doc.snapshot()?;
        self.db.save(&snapshot, &SaveSet::default())?;
        self.saved_vv = self.doc.version_vector();
        self.writes_since_snapshot = 0;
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

    fn persist(&mut self, now_ms: i64, scan_view: bool, changes: &Changes<'_>) -> Result<()> {
        let result = self.try_persist(now_ms, scan_view, changes);
        if result.is_err() {
            self.reload()?;
        }
        result
    }

    fn try_persist(&mut self, now_ms: i64, scan_view: bool, changes: &Changes<'_>) -> Result<()> {
        self.burned.extend(changes.burned.iter().cloned());
        self.purged.extend(changes.purged.iter().cloned());
        // Conservative: revoked even if saving then fails (a reconcile re-allows a survivor).
        if !changes.burned.is_empty()
            && let Some(hook) = &self.on_burn
        {
            hook(changes.burned);
        }
        let (upserts, removes) = self.view_changes(scan_view, changes, now_ms)?;
        // Pin the immutable fields of items this device sees for the first time. Only the rows
        // this write touches are considered; everything else is already pinned.
        let new_pins: Vec<(String, ItemKind, String, i64)> = upserts
            .iter()
            .map(|item| item.id.as_str())
            .filter(|id| !self.pins.contains_key(*id))
            .filter_map(|id| {
                self.doc
                    .item(id)
                    .ok()
                    .map(|m| (m.id, m.kind, m.content_commit, m.created_at_ms))
            })
            .collect();
        let ledger_meta = match changes.ledger {
            Some(delta) if delta.state => self.ledger_meta()?,
            _ => Vec::new(),
        };
        let mut meta: Vec<(&str, &[u8])> = changes.meta.to_vec();
        meta.extend(ledger_meta.iter().map(|(k, v)| (*k, v.as_slice())));
        let empty = LedgerDelta::default();
        let delta = changes.ledger.unwrap_or(&empty);
        let set = SaveSet {
            view_upsert: &upserts,
            view_remove: &removes,
            put_content: changes.put,
            delete_content: changes.delete,
            burned: changes.burned,
            purged: changes.purged,
            ledger: &delta.rows,
            notices: &delta.notices,
            legacy_members: &delta.legacy,
            reset_ledger: delta.reset,
            ledger_floor: delta
                .state
                .then(|| i64::try_from(self.ledger.checkpoint().epoch).unwrap_or(i64::MAX)),
            pins: &new_pins,
            meta: &meta,
            now_ms,
        };
        self.write_state(&set)?;
        for (id, kind, commit, created) in new_pins {
            self.pins.insert(id, (kind, commit, created));
        }
        if !changes.delete.is_empty() {
            self.db.scrub()?;
        }
        Ok(())
    }

    /// Persists the effects gathered in `acc` as one write.
    fn persist_accumulated(&mut self, now_ms: i64, acc: &Accumulated) -> Result<()> {
        let delete: Vec<String> = acc.delete.iter().cloned().collect();
        let burned: Vec<String> = acc.burned.iter().cloned().collect();
        let touched: Vec<String> = acc.touched.iter().cloned().collect();
        self.persist(
            now_ms,
            true,
            &Changes {
                put: &acc.put,
                delete: &delete,
                burned: &burned,
                ledger: (!acc.ledger.is_empty()).then_some(&acc.ledger),
                touched: &touched,
                ..Changes::default()
            },
        )
    }

    /// Writes the CRDT change as an appended update, compacting into a full snapshot every
    /// [`SNAPSHOT_COMPACT_EVERY`] writes or on [`Engine::checkpoint`].
    fn write_state(&mut self, set: &SaveSet<'_>) -> Result<()> {
        if self.writes_since_snapshot.saturating_add(1) >= SNAPSHOT_COMPACT_EVERY {
            let snapshot = self.doc.snapshot()?;
            self.db.save(&snapshot, set)?;
            self.writes_since_snapshot = 0;
        } else {
            let updates = self.doc.updates_since(&self.saved_vv)?;
            self.db.save_updates(&updates, set)?;
            self.writes_since_snapshot = self.writes_since_snapshot.saturating_add(1);
        }
        self.saved_vv = self.doc.version_vector();
        Ok(())
    }

    /// The view rows to refresh and remove for this write. Local writes name their touched ids;
    /// remote batches diff the materialized view against the merged document.
    fn view_changes(
        &self,
        scan_view: bool,
        changes: &Changes<'_>,
        _now_ms: i64,
    ) -> Result<(Vec<Item>, Vec<String>)> {
        let mut removes: BTreeSet<String> = changes
            .delete
            .iter()
            .chain(changes.burned.iter())
            .chain(changes.purged.iter())
            .cloned()
            .collect();
        let mut upsert_ids: BTreeSet<String> = changes
            .touched
            .iter()
            .chain(changes.put.iter().map(|(id, _)| id))
            .cloned()
            .collect();
        let mut existing_rows = None;
        if scan_view {
            let wanted: Vec<ItemMeta> = self
                .metas()
                .into_iter()
                .filter(|m| m.status == ItemStatus::Active && !self.purged.contains(&m.id))
                .collect();
            let rows = self.db.view_rows()?;
            let first_seen = self.db.first_seen()?;
            let mut wanted_ids = HashSet::with_capacity(wanted.len());
            for meta in wanted {
                wanted_ids.insert(meta.id.clone());
                let seen = first_seen.get(&meta.id).copied().unwrap_or(_now_ms);
                let sort_ms = meta
                    .created_at_ms
                    .min(seen.saturating_add(MAX_CLOCK_SKEW_MS));
                let shown = crate::model::shown_created_ms(meta.created_at_ms, seen);
                let expires_at_ms = meta
                    .expires_at_ms
                    .min(sort_ms.saturating_add(DEFAULT_TTL_MS));
                let unchanged = rows.get(&meta.id).is_some_and(|row| {
                    row.kind == meta.kind
                        && row.created_at_ms == shown
                        && row.author == meta.author
                        && row.status == meta.status
                        && row.pinned == meta.pinned
                        && row.expires_at_ms == expires_at_ms
                        && row.sort_ms == sort_ms
                });
                if !unchanged {
                    upsert_ids.insert(meta.id);
                }
            }
            for id in rows.keys() {
                if !wanted_ids.contains(id) {
                    removes.insert(id.clone());
                }
            }
            existing_rows = Some(rows);
        }
        // A removed row is never re-inserted in the same write.
        for id in &removes {
            upsert_ids.remove(id);
        }
        let put: HashMap<&str, &ContentRecord> = changes
            .put
            .iter()
            .map(|(id, record)| (id.as_str(), record))
            .collect();
        let mut upserts = Vec::with_capacity(upsert_ids.len());
        for id in upsert_ids {
            let Ok(meta) = self.doc.item(&id) else {
                removes.insert(id);
                continue;
            };
            let meta = self.effective(meta);
            if meta.status != ItemStatus::Active || self.purged.contains(&id) {
                removes.insert(id);
                continue;
            }
            let content = if let Some(record) = put.get(id.as_str()) {
                Some(record.content.clone())
            } else if existing_rows
                .as_ref()
                .is_some_and(|rows| !rows.contains_key(&id))
            {
                // A brand-new remote item has no local content yet.
                None
            } else {
                self.db.content(&id)?.map(|record| record.content)
            };
            upserts.push(Item::from_parts(&meta, content));
        }
        Ok((upserts, removes.into_iter().collect()))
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
        let touched = [meta.id.clone()];
        self.persist(
            now_ms,
            false,
            &Changes {
                put: &[(meta.id, record)],
                touched: &touched,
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
        let touched = [id.to_owned()];
        self.persist(
            now_ms(),
            false,
            &Changes {
                touched: &touched,
                ..Changes::default()
            },
        )
    }

    /// Burns an item: tombstones it in the CRDT, records the burn locally, and destroys its
    /// content, all in one transaction.
    pub fn burn(&mut self, id: &str) -> Result<()> {
        self.doc.item(id)?;
        self.doc.burn(id)?;
        let ids = [id.to_owned()];
        self.persist(
            now_ms(),
            false,
            &Changes {
                delete: &ids,
                burned: &ids,
                ..Changes::default()
            },
        )
    }

    pub fn item(&self, id: &str) -> Result<Item> {
        let mut meta = self.effective(self.doc.item(id)?);
        let now = now_ms();
        let seen = self.db.first_seen_of(&meta.id)?.unwrap_or(now);
        let first_seen = HashMap::from([(meta.id.clone(), seen)]);
        meta.expires_at_ms = Self::clamped_expiry(&meta, &first_seen, now);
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

    /// How many items the feed shows now, without decoding any of them.
    pub fn visible_count(&self, now_ms: i64) -> Result<usize> {
        self.db.visible_count(now_ms)
    }

    /// Ids of the items the feed shows now, in feed order and without content; used to match a
    /// short reference without loading every item.
    pub fn visible_ids(&self, now_ms: i64) -> Result<Vec<String>> {
        self.db.visible_ids(now_ms)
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

    fn signing_key(&mut self) -> Result<ed25519_dalek::SigningKey> {
        let node = zeroize::Zeroizing::new(self.node_secret()?);
        Ok(ed25519_dalek::SigningKey::from_bytes(&node))
    }

    /// This device's id (its node key's public half).
    pub fn self_id(&mut self) -> Result<DeviceId> {
        Ok(self.signing_key()?.verifying_key().to_bytes())
    }

    /// The mesh root secret of the current key epoch. A first device generates one; joining a
    /// mesh replaces it, and an adopted removal rotates it ([`Engine::remove_device`]).
    pub fn mesh_secret(&mut self) -> Result<MeshSecret> {
        if self.secrets.is_empty() {
            let fresh: [u8; 32] = scrip_proto::keys::random_bytes()?;
            self.secrets.insert(0, fresh);
            self.db
                .meta_put(MESH_SECRETS_KEY, &secrets_json(&self.secrets)?)?;
        }
        self.secrets
            .last_key_value()
            .map(|(_, secret)| MeshSecret::from_bytes(*secret))
            .ok_or_else(|| CoreError::Invalid("no mesh secret".into()))
    }

    /// The key epoch of the current secret (0 until the first removal). The ledger may already
    /// know later epochs whose secret has not arrived yet.
    pub fn mesh_epoch(&self) -> u64 {
        self.secrets.keys().next_back().copied().unwrap_or(0)
    }

    /// The latest epoch the membership ledger adopted.
    pub fn ledger_epoch(&self) -> u64 {
        self.ledger.tip()
    }

    /// Whether this device may upload to the spool: only while it holds the secret of the
    /// latest adopted epoch and was not removed. A device that learned of a removal (or a
    /// contested epoch) without the new secret yet would otherwise keep sealing new clips with a
    /// secret the removed device still holds; it only reads until a handshake brings the new
    /// secret.
    pub fn spool_upload_allowed(&self) -> bool {
        self.ledger.tip() <= self.mesh_epoch() && !self.ledger.is_stopped()
    }

    /// Whether the mesh decided an epoch that removes this device. It then shares nothing more:
    /// no sync data, no secret, no file and no spool upload, until a member admits it again.
    pub fn is_stopped(&self) -> bool {
        self.ledger.is_stopped()
    }

    /// The secret of one epoch, if this device still holds it.
    pub fn secret_at(&self, epoch: u64) -> Option<[u8; 32]> {
        self.secrets.get(&epoch).copied()
    }

    /// The current secret and the older ones this device still accepts for a handshake, newest
    /// first: `(epoch, secret, blake3(secret))`, at most
    /// [`scrip_proto::frames::MAX_SECRET_EPOCHS`]. A member that missed a removal proves an
    /// older one, so it can authenticate and be sent the chain.
    pub fn mesh_secret_versions(&mut self) -> Result<Vec<(u64, MeshSecret, [u8; 32])>> {
        self.mesh_secret()?;
        let mut out: Vec<(u64, MeshSecret, [u8; 32])> = self
            .secrets
            .iter()
            .rev()
            .map(|(epoch, secret)| (*epoch, MeshSecret::from_bytes(*secret), secret_hash(secret)))
            .collect();
        out.truncate(scrip_proto::frames::MAX_SECRET_EPOCHS);
        Ok(out)
    }

    /// Whether this device holds the secret of `epoch` (so it can verify a proof there).
    pub fn knows_epoch(&self, epoch: u64) -> bool {
        self.secrets.contains_key(&epoch)
    }

    /// Whether this mesh removed `node_id`. Only signed records the ledger adopted can make this
    /// true, and nothing a peer writes later can make it false again.
    pub fn is_revoked(&self, node_id: &str) -> bool {
        device_bytes(node_id).is_ok_and(|id| self.ledger.is_revoked(&id))
    }

    /// Whether `node_id` was removed in the latest adopted epoch, so it may still answer the
    /// record that removed it with its own (judged as a mutual removal).
    pub fn may_answer_its_removal(&self, node_id: &str) -> bool {
        device_bytes(node_id).is_ok_and(|id| {
            self.ledger.revoked_at(&id) == Some(self.ledger.tip())
                && id != self.ledger.self_id()
                && self.ledger.tip() > self.ledger.checkpoint().epoch
        })
    }

    /// Devices this mesh removed, sorted.
    pub fn revoked_ids(&self) -> Vec<String> {
        self.ledger.revoked().iter().map(hex::encode).collect()
    }

    /// Adopted epochs where a removal was contested (a counter-removal happened).
    pub fn conflict_epochs(&self) -> Vec<u64> {
        self.ledger.conflicts().iter().copied().collect()
    }

    fn conflict_ack(&self) -> u64 {
        self.db
            .meta_get(CONFLICT_ACK_KEY)
            .ok()
            .flatten()
            .and_then(|b| <[u8; 8]>::try_from(b).ok())
            .map_or(0, u64::from_be_bytes)
    }

    /// Whether a contested removal happened that the person has not dismissed yet.
    pub fn has_removal_conflict(&self) -> bool {
        let ack = self.conflict_ack();
        self.ledger.conflicts().iter().any(|epoch| *epoch > ack)
    }

    /// Dismisses the current removal conflicts; a later one shows again.
    pub fn dismiss_removal_conflict(&mut self) -> Result<()> {
        let newest = self.ledger.conflicts().last().copied().unwrap_or(0);
        self.db.meta_put(
            CONFLICT_ACK_KEY,
            &newest.max(self.conflict_ack()).to_be_bytes(),
        )
    }

    /// Every stored removal record (for status and tests).
    pub fn removal_records(&self) -> Vec<RemovalRecord> {
        self.ledger.removals().cloned().collect()
    }

    /// The signed records to hand a peer after the handshake (see [`Ledger::export`]).
    pub fn ledger_export(&self) -> (Vec<AdmissionRecord>, Vec<RemovalRecord>) {
        self.ledger.export()
    }

    /// Key proving membership of this device's mesh during sync (derived from the mesh secret).
    pub fn sync_auth_key(&mut self) -> Result<[u8; 32]> {
        Ok(self.mesh_secret()?.sync_auth_key())
    }

    /// Whether a leave was started but not finished (the next start resumes it).
    pub fn is_leaving(&self) -> bool {
        self.db.meta_get(LEAVING_KEY).ok().flatten().is_some()
    }

    /// Records that this device is leaving. The next start notifies a member (if it still can)
    /// and finishes the wipe if the process dies half-way.
    pub fn mark_leaving(&mut self) -> Result<()> {
        self.db.meta_put(LEAVING_KEY, &[1])
    }

    fn load_secrets(&mut self) -> Result<()> {
        self.secrets.clear();
        if let Some(bytes) = self.db.meta_get(MESH_SECRETS_KEY)? {
            let entries: Vec<(u64, [u8; 32])> = serde_json::from_slice(&bytes)
                .map_err(|_| CoreError::Invalid("corrupt mesh secrets".into()))?;
            self.secrets.extend(entries);
        } else if let Some(secret) = self.db.meta_get("mesh_secret")? {
            // A database from before key epochs: one secret, epoch 0.
            let secret: [u8; 32] = secret
                .try_into()
                .map_err(|_| CoreError::Invalid("corrupt mesh secret".into()))?;
            self.secrets.insert(0, secret);
        }
        Ok(())
    }

    /// Loads secrets and the ledger. A database without a ledger starts one: a new mesh of this
    /// device alone, or (for a database from before signed membership) a one-time snapshot of
    /// the devices it listed, which this device then attests with signed admissions.
    fn load_membership(&mut self) -> Result<()> {
        self.load_secrets()?;
        self.seen_entries.clear();
        let self_id = self.self_id()?;
        let Some(checkpoint) = self.db.meta_get(LEDGER_CHECKPOINT_KEY)? else {
            return self.start_ledger(self_id);
        };
        let checkpoint: Checkpoint = serde_json::from_slice(&checkpoint)
            .map_err(|_| CoreError::Invalid("corrupt ledger checkpoint".into()))?;
        let chain: Vec<Node> = match self.db.meta_get(LEDGER_CHAIN_KEY)? {
            Some(bytes) => serde_json::from_slice(&bytes)
                .map_err(|_| CoreError::Invalid("corrupt ledger chain".into()))?,
            None => Vec::new(),
        };
        let admissions: Vec<AdmissionRecord> = self
            .db
            .ledger_records(crate::db::LedgerTable::Admissions)?
            .iter()
            .filter_map(|bytes| AdmissionRecord::decode(bytes).ok())
            .collect();
        let removals: Vec<RemovalRecord> = self
            .db
            .ledger_records(crate::db::LedgerTable::Removals)?
            .iter()
            .filter_map(|bytes| RemovalRecord::decode(bytes).ok())
            .collect();
        self.ledger = Ledger::restore(self_id, checkpoint, chain, admissions, removals);
        self.reconcile_secrets();
        self.rebuild_stored_hex();
        Ok(())
    }

    /// Genesis records only matter in a pairing acceptance, so they are not published.
    fn rebuild_stored_hex(&mut self) {
        self.stored_hex.clear();
        for r in self.ledger.admissions().filter(|r| !r.is_genesis()) {
            if let (Ok(id), Ok(hex)) = (r.id(), r.to_hex()) {
                self.stored_hex.insert(hex::encode(id), (true, hex));
            }
        }
        for r in self.ledger.removals() {
            if let (Ok(id), Ok(hex)) = (r.id(), r.to_hex()) {
                self.stored_hex.insert(hex::encode(id), (false, hex));
            }
        }
    }

    fn start_ledger(&mut self, self_id: DeviceId) -> Result<()> {
        // A fresh ledger starts at epoch 0 with one secret: the newest one held (a database
        // from an unreleased layout may hold several epochs).
        let secret = *self.mesh_secret()?.as_bytes();
        self.secrets = BTreeMap::from([(0, secret)]);
        let hash = secret_hash(&secret);
        let key = self.signing_key()?;
        let mut members: BTreeSet<DeviceId> = BTreeSet::from([self_id]);
        let mut legacy: Vec<String> = Vec::new();
        if self.is_paired() {
            // Taken once, from the devices this database listed before membership was signed;
            // the snapshot never changes afterwards, whatever the CRDT says later.
            let snapshot = self.db.legacy_members()?;
            let listed: Vec<String> = if snapshot.is_empty() {
                self.doc.devices().into_iter().map(|d| d.node_id).collect()
            } else {
                snapshot
            };
            for id in listed {
                if members.len() >= scrip_proto::removal::MAX_MESH_DEVICES {
                    break;
                }
                if let Ok(id) = device_bytes(&id)
                    && id != [0; 32]
                {
                    members.insert(id);
                }
            }
            legacy = members.iter().map(hex::encode).collect();
        }
        let now = now_ms();
        let mut records = vec![AdmissionRecord::genesis(&key, hash, now)?];
        for member in members.iter().filter(|m| **m != self_id) {
            // Attest every other starting member, so devices whose snapshots differ still
            // agree on who was in the mesh.
            records.push(AdmissionRecord::sign(&key, *member, 0, hash, [0; 32], now)?);
        }
        self.ledger = Ledger::new(self_id, Checkpoint::genesis(members, hash));
        let merged = self.ledger.merge(&records, &[]);
        let mut delta = LedgerDelta {
            legacy,
            state: true,
            ..LedgerDelta::default()
        };
        delta.absorb(&merged)?;
        self.stored_hex.clear();
        self.publish_records(&merged, &mut delta)?;
        // Not `persist`: its rollback reloads, which would start the ledger again.
        self.try_persist(
            now,
            false,
            &Changes {
                ledger: Some(&delta),
                ..Changes::default()
            },
        )
    }

    /// The ledger's `meta` values: checkpoint, adopted chain and secrets.
    fn ledger_meta(&self) -> Result<Vec<(&'static str, Vec<u8>)>> {
        Ok(vec![
            (LEDGER_CHECKPOINT_KEY, json(self.ledger.checkpoint())?),
            (LEDGER_CHAIN_KEY, json(&self.ledger.chain())?),
            (MESH_SECRETS_KEY, secrets_json(&self.secrets)?),
        ])
    }

    /// Appends newly stored records to the CRDT, so members that only meet through the spool
    /// learn them too (genesis records only matter in a pairing acceptance).
    fn publish_records(
        &mut self,
        merged: &crate::ledger::Merged,
        delta: &mut LedgerDelta,
    ) -> Result<()> {
        for record in merged.admissions.iter().filter(|r| !r.is_genesis()) {
            let (id, hex) = (hex::encode(record.id()?), record.to_hex()?);
            self.seen_entries.insert(hex.clone());
            if !self.doc.has_admission(&id, &hex) {
                self.doc.add_admission(&id, &hex)?;
                delta.crdt = true;
            }
            self.stored_hex.insert(id, (true, hex));
        }
        for record in &merged.removals {
            let (id, hex) = (hex::encode(record.id()?), record.to_hex()?);
            self.seen_entries.insert(hex.clone());
            if !self.doc.has_removal(&id, &hex) {
                self.doc.add_removal(&id, &hex)?;
                delta.crdt = true;
            }
            self.stored_hex.insert(id, (false, hex));
        }
        Ok(())
    }

    /// Drops held secrets that no longer match the adopted chain (after a re-base), from the
    /// first mismatching epoch up. Returns whether anything was dropped.
    fn reconcile_secrets(&mut self) -> bool {
        let floor = self.ledger.checkpoint().epoch;
        let cut = self.secrets.iter().find_map(|(epoch, secret)| {
            (*epoch >= floor && self.ledger.new_secret_hash(*epoch) != Some(secret_hash(secret)))
                .then_some(*epoch)
        });
        match cut {
            Some(cut) => {
                self.secrets.retain(|epoch, _| *epoch < cut);
                true
            }
            None => false,
        }
    }

    /// Merges signed records from a peer (its ledger, a spool notice or the CRDT) into the
    /// ledger and persists what was stored. Returns whether anything changed.
    pub fn merge_ledger(
        &mut self,
        admissions: &[AdmissionRecord],
        removals: &[RemovalRecord],
    ) -> Result<bool> {
        let mut delta = LedgerDelta::default();
        let changed = self.merge_ledger_into(admissions, removals, &mut delta)?;
        if !delta.is_empty() {
            self.persist(
                now_ms(),
                false,
                &Changes {
                    ledger: Some(&delta),
                    ..Changes::default()
                },
            )?;
        }
        Ok(changed)
    }

    fn merge_ledger_into(
        &mut self,
        admissions: &[AdmissionRecord],
        removals: &[RemovalRecord],
        delta: &mut LedgerDelta,
    ) -> Result<bool> {
        let merged = self.ledger.merge(admissions, removals);
        let changed = !merged.is_empty();
        delta.absorb(&merged)?;
        self.publish_records(&merged, delta)?;
        if merged.chain_changed && self.reconcile_secrets() {
            delta.state = true;
        }
        self.fulfil_duties(delta)?;
        Ok(changed)
    }

    /// What this device owes the mesh after its ledger changed: the lowest survivor of a
    /// contested epoch rotates everyone to a fresh secret, a removal of this device's own that
    /// lost to a concurrent one (or that a re-base undid) is signed again on top of the winner,
    /// and a device this device admitted that a concurrent removal left out is admitted again.
    fn fulfil_duties(&mut self, delta: &mut LedgerDelta) -> Result<()> {
        let self_id = self.self_id()?;
        if !self.ledger.is_member(&self_id) || self.ledger.is_stopped() {
            return Ok(());
        }
        for _ in 0..MAX_DUTY_STEPS {
            // Never sign two records on one parent: that would be equivocation.
            let (next, parent) = (self.ledger.tip() + 1, self.ledger.tip_chain_hash());
            if self
                .ledger
                .removals()
                .any(|r| r.signer == self_id && r.epoch == next && r.prev_chain_hash == parent)
            {
                break;
            }
            if self.ledger.recovery_due() {
                let (record, secret) = self.sign_rotation(KIND_RECOVER, [0; 32])?;
                self.adopt_own(record, secret, delta)?;
                continue;
            }
            // Only this device's own removals are signed again (one that lost to a concurrent
            // removal, or that a re-base undid): a record another device signed is never
            // re-signed on its behalf, so a removed device cannot launder its removals through
            // an honest one. A contested tip waits for its recovery first.
            if self.ledger.tip_is_contest() {
                break;
            }
            let unfinished = self
                .ledger
                .removals()
                .filter(|r| {
                    r.signer == self_id
                        && r.is_remove()
                        && r.target != self_id
                        && self.ledger.is_member(&r.target)
                })
                .min_by_key(|r| r.epoch)
                .map(|r| r.target);
            if let Some(target) = unfinished {
                let (record, secret) = self.sign_rotation(KIND_REMOVE, target)?;
                self.adopt_own(record, secret, delta)?;
                continue;
            }
            break;
        }
        let tip = self.ledger.tip();
        let chain_hash = self.ledger.tip_chain_hash();
        let left_out: BTreeSet<DeviceId> = self
            .ledger
            .admissions()
            .filter(|a| {
                a.admitted_by == self_id
                    && !a.is_genesis()
                    && !self.ledger.is_member(&a.device)
                    && !self.ledger.is_revoked(&a.device)
            })
            .map(|a| a.device)
            .collect();
        let already: BTreeSet<DeviceId> = self
            .ledger
            .admissions()
            .filter(|a| {
                a.admitted_by == self_id && a.epoch == tip && a.prev_chain_hash == chain_hash
            })
            .map(|a| a.device)
            .collect();
        let again: Vec<DeviceId> = left_out.difference(&already).copied().collect();
        if !again.is_empty() {
            let key = self.signing_key()?;
            let secret_hash = self.ledger.tip_secret_hash();
            let mut records = Vec::with_capacity(again.len());
            for device in again {
                records.push(AdmissionRecord::sign(
                    &key,
                    device,
                    tip,
                    secret_hash,
                    chain_hash,
                    now_ms(),
                )?);
            }
            let merged = self.ledger.merge(&records, &[]);
            delta.absorb(&merged)?;
            self.publish_records(&merged, delta)?;
        }
        Ok(())
    }

    /// Signs a removal (or recovery) on top of the adopted tip, keeping every current member but
    /// `target`, with a fresh secret. A record this device already signed for the same epoch on
    /// the same parent is refused: signing a second one would prove it equivocated, and an
    /// equivocator's records remove no one.
    fn sign_rotation(&mut self, kind: u8, target: DeviceId) -> Result<(RemovalRecord, MeshSecret)> {
        let epoch = self
            .ledger
            .tip()
            .checked_add(1)
            .filter(|epoch| *epoch < scrip_proto::removal::MAX_REMOVAL_EPOCH)
            .ok_or_else(|| CoreError::Invalid("the mesh ran out of key epochs".into()))?;
        let prev_chain_hash = self.ledger.tip_chain_hash();
        let self_id = self.self_id()?;
        if self.ledger.removals().any(|r| {
            r.signer == self_id && r.epoch == epoch && r.prev_chain_hash == prev_chain_hash
        }) {
            return Err(CoreError::Invalid(
                "this device already signed a rotation record for this epoch".into(),
            ));
        }
        let new_secret = MeshSecret::generate()?;
        let surviving: Vec<DeviceId> = self
            .ledger
            .members()
            .iter()
            .copied()
            .filter(|id| *id != target)
            .collect();
        let key = self.signing_key()?;
        let record = RemovalRecord::sign(
            &key,
            RemovalDraft {
                kind,
                target,
                epoch,
                prev_hash: self.ledger.tip_secret_hash(),
                new_hash: secret_hash(new_secret.as_bytes()),
                prev_chain_hash,
                surviving,
                at_ms: now_ms(),
            },
        )?;
        Ok((record, new_secret))
    }

    /// Adopts a record this device just signed: it must become the tip. Stores its secret and
    /// queues an old-epoch spool notice for it.
    fn adopt_own(
        &mut self,
        record: RemovalRecord,
        secret: MeshSecret,
        delta: &mut LedgerDelta,
    ) -> Result<()> {
        let merged = self.ledger.merge(&[], std::slice::from_ref(&record));
        let id = record.id()?;
        if self
            .ledger
            .record_at(record.epoch)
            .and_then(|r| r.id().ok())
            != Some(id)
        {
            // Nothing of it may reach storage or the document: back to what is stored.
            self.reload()?;
            return Err(CoreError::Invalid(
                "the removal could not be applied to this device's chain".into(),
            ));
        }
        delta.absorb(&merged)?;
        self.publish_records(&merged, delta)?;
        self.reconcile_secrets();
        self.secrets.insert(record.epoch, *secret.as_bytes());
        self.trim_secrets();
        delta.state = true;
        // The notice goes to the mailbox of the secret this record rotated away from; when this
        // device never got that secret, to the newest older one it holds (the notice then
        // carries the chain from there).
        if let Some(mailbox_epoch) = self
            .secrets
            .iter()
            .rev()
            .find(|(_, s)| secret_hash(s) == record.prev_hash)
            .or_else(|| {
                self.secrets
                    .iter()
                    .rev()
                    .find(|(epoch, _)| **epoch < record.epoch)
            })
            .map(|(epoch, _)| *epoch)
        {
            let now = now_secs();
            delta.notices.push(crate::db::NoticeRow {
                record_id: hex::encode(id),
                mailbox_epoch: i64::try_from(mailbox_epoch).unwrap_or(i64::MAX),
                record: record.encode()?,
                next_try_secs: now,
                expires_secs: now.saturating_add(SPOOL_NOTICE_TTL_SECS),
            });
        }
        Ok(())
    }

    /// Removes `target` from the mesh: signs a removal record with this device's node key that
    /// keeps every other current member, adopts it, and rotates the mesh secret to the next
    /// epoch, in one write. `by` must be this device's own id; a device cannot remove itself
    /// (that is "leave"). Returns the new epoch and the record. Everything the target already
    /// has (clips, files, the old secret) stays with it; it just cannot get or authenticate
    /// anything new.
    pub fn remove_device(
        &mut self,
        target: &str,
        by: &str,
        now_ms: i64,
    ) -> Result<(u64, RemovalRecord)> {
        let target = device_bytes(target)?;
        let by = device_bytes(by)?;
        let self_id = self.self_id()?;
        if target == by {
            return Err(CoreError::Invalid(
                "use `leave` to remove this device from the mesh".into(),
            ));
        }
        if by != self_id {
            return Err(CoreError::Invalid(
                "only this device's own node key can sign a removal".into(),
            ));
        }
        if !self.ledger.is_member(&self_id) || self.ledger.is_stopped() {
            return Err(CoreError::Invalid(
                "only a member of this mesh can remove a device".into(),
            ));
        }
        if !self.ledger.is_member(&target) {
            return Err(CoreError::Invalid("that device is not in this mesh".into()));
        }
        let (record, secret) = self.sign_rotation(KIND_REMOVE, target)?;
        let mut delta = LedgerDelta::default();
        self.adopt_own(record.clone(), secret, &mut delta)?;
        self.persist(
            now_ms,
            false,
            &Changes {
                ledger: Some(&delta),
                ..Changes::default()
            },
        )?;
        Ok((record.epoch, record))
    }

    /// Drops the oldest epochs so at most [`scrip_proto::frames::MAX_SECRET_EPOCHS`] remain.
    fn trim_secrets(&mut self) {
        while self.secrets.len() > scrip_proto::frames::MAX_SECRET_EPOCHS {
            self.secrets.pop_first();
        }
    }

    /// The secrets of the adopted chain this device holds, oldest first (contested epochs have
    /// none, and epochs whose secret never reached this device are skipped). At most
    /// [`scrip_proto::frames::MAX_ROTATION_STEPS`] steps (the newest).
    pub fn rotation_chain(&self) -> Vec<scrip_proto::frames::RotationStep> {
        let mut steps = Vec::new();
        let first = self.ledger.checkpoint().epoch + 1;
        for epoch in first..=self.ledger.tip() {
            let Some(hash) = self.ledger.new_secret_hash(epoch) else {
                continue;
            };
            match self.secrets.get(&epoch) {
                Some(secret) if secret_hash(secret) == hash => {
                    steps.push(scrip_proto::frames::RotationStep {
                        epoch,
                        secret: *secret,
                    });
                }
                // A gap (a secret this device never got) does not hide the later ones: each
                // step is checked against its own record.
                _ => continue,
            }
        }
        if steps.len() > scrip_proto::frames::MAX_ROTATION_STEPS {
            let drop = steps.len() - scrip_proto::frames::MAX_ROTATION_STEPS;
            steps.drain(..drop);
        }
        steps
    }

    /// Adopts secrets a peer sent: only for epochs of this device's adopted chain whose record
    /// names the secret's hash, so a peer can never introduce a secret the signed chain does not
    /// commit to. Returns whether any secret was new.
    pub fn adopt_rotation(&mut self, steps: &[scrip_proto::frames::RotationStep]) -> Result<bool> {
        let mut changed = false;
        for step in steps {
            if step.epoch > self.ledger.checkpoint().epoch
                && !self.secrets.contains_key(&step.epoch)
                && self.ledger.new_secret_hash(step.epoch) == Some(secret_hash(&step.secret))
            {
                self.secrets.insert(step.epoch, step.secret);
                changed = true;
            }
        }
        if !changed {
            return Ok(false);
        }
        self.trim_secrets();
        let delta = LedgerDelta {
            state: true,
            ..LedgerDelta::default()
        };
        self.persist(
            now_ms(),
            false,
            &Changes {
                ledger: Some(&delta),
                ..Changes::default()
            },
        )?;
        Ok(true)
    }

    /// Old-epoch spool notices that are due now (see [`SpoolNotice`]).
    pub fn due_spool_notices(&self, now_secs: i64) -> Result<Vec<SpoolNotice>> {
        let mut out = Vec::new();
        for row in self.db.spool_notices(now_secs)? {
            if row.next_try_secs > now_secs {
                continue;
            }
            let Ok(epoch) = u64::try_from(row.mailbox_epoch) else {
                continue;
            };
            let (Some(secret), Ok(record)) =
                (self.secrets.get(&epoch), RemovalRecord::decode(&row.record))
            else {
                continue;
            };
            let (removals, admissions) = self.notice_contents(record, epoch);
            out.push(SpoolNotice {
                record_id: row.record_id,
                mailbox_epoch: epoch,
                secret: *secret,
                removals,
                admissions,
            });
        }
        Ok(out)
    }

    /// What a notice for `record`, read by a device still at `mailbox_epoch`, has to carry: every
    /// adopted record from that epoch up to it (a recovery's contested records included), and
    /// the admissions that prove each signer, target and survivor, with their admitters.
    fn notice_contents(
        &self,
        record: RemovalRecord,
        mailbox_epoch: u64,
    ) -> (Vec<RemovalRecord>, Vec<AdmissionRecord>) {
        let mut removals: Vec<RemovalRecord> = self
            .ledger
            .chain_records()
            .into_iter()
            .filter(|r| r.epoch > mailbox_epoch && r.epoch <= record.epoch)
            .collect();
        if !removals.contains(&record) {
            removals.push(record);
        }
        let len = removals.len();
        removals.drain(..len.saturating_sub(scrip_proto::removal::MAX_REMOVAL_RECORDS));
        let mut referenced: BTreeSet<DeviceId> = BTreeSet::new();
        for r in &removals {
            referenced.insert(r.signer);
            referenced.insert(r.target);
            referenced.extend(r.surviving.iter().copied());
        }
        // Follow admitters transitively: an admission only counts if its admitter's own
        // admission travels with it, so a multi-hop chain (D admitted by C, C by B, B by A)
        // has to carry every link or the reader cannot validate the survivor at all.
        loop {
            let before = referenced.len();
            for record in self.ledger.admissions() {
                if referenced.contains(&record.device) {
                    referenced.insert(record.admitted_by);
                }
            }
            if referenced.len() == before {
                break;
            }
        }
        let mut admissions: Vec<&AdmissionRecord> = self
            .ledger
            .admissions()
            .filter(|a| referenced.contains(&a.device))
            .collect();
        admissions.sort_by_key(|a| {
            (
                !self.ledger.is_member(&a.device),
                std::cmp::Reverse(a.epoch),
            )
        });
        let admissions: Vec<AdmissionRecord> = admissions
            .into_iter()
            .take(scrip_proto::admission::MAX_ADMISSION_RECORDS)
            .cloned()
            .collect();
        (removals, admissions)
    }

    /// Records the outcome of one notice: a delivered notice is dropped again later (until it
    /// expires), a failed one is retried soon.
    pub fn spool_notice_done(
        &mut self,
        record_id: &str,
        delivered: bool,
        now_secs: i64,
    ) -> Result<()> {
        let wait = if delivered {
            SPOOL_NOTICE_REPEAT_SECS
        } else {
            SPOOL_NOTICE_RETRY_SECS
        };
        self.db
            .spool_notice_retry(record_id, now_secs.saturating_add(wait), now_secs)
    }

    /// Wipes this device's items, content, keys, secrets and membership, leaving a fresh
    /// unpaired state with a new node key. The caller must have closed the blob store and must
    /// restart networking afterwards (the device gets a new id).
    pub fn reset_to_unpaired(&mut self) -> Result<()> {
        self.db.wipe()?;
        self.doc = ScripDoc::new();
        self.saved_vv = self.doc.version_vector();
        self.writes_since_snapshot = 0;
        self.burned.clear();
        self.purged.clear();
        self.secrets.clear();
        self.pins.clear();
        self.fetch_misses.clear();
        self.self_device = None;
        self.stored_hex.clear();
        self.load_membership()
    }

    /// Whether this device already belongs to a mesh with other devices.
    /// This is a local fact (set when this device joins a mesh or admits a joiner), not read
    /// from the CRDT, which any peer could edit to make the device look unpaired.
    pub fn is_paired(&self) -> bool {
        self.db.meta_get(PAIRED_KEY).ok().flatten().is_some()
    }

    /// Admits a joiner: signs its admission at the current epoch, records its name, and marks
    /// this device paired, atomically. A removed device is never admitted again.
    pub fn admit(&mut self, node_id: &str, name: &str, now_ms: i64) -> Result<()> {
        let device = device_bytes(node_id)?;
        let self_id = self.self_id()?;
        if !self.ledger.is_member(&self_id) || self.ledger.is_stopped() {
            return Err(CoreError::Invalid(
                "this device is no longer a member of its mesh".into(),
            ));
        }
        if self.is_leaving() {
            return Err(CoreError::Invalid("this device is leaving its mesh".into()));
        }
        if self.ledger.is_revoked(&device) {
            return Err(CoreError::Invalid(
                "that device was removed from this mesh; it must leave and pair again".into(),
            ));
        }
        let mut delta = LedgerDelta::default();
        if !self.ledger.is_member(&device) {
            if self.ledger.members().len() >= scrip_proto::removal::MAX_MESH_DEVICES {
                return Err(CoreError::Invalid("this mesh has too many devices".into()));
            }
            let key = self.signing_key()?;
            let record = AdmissionRecord::sign(
                &key,
                device,
                self.ledger.tip(),
                self.ledger.tip_secret_hash(),
                self.ledger.tip_chain_hash(),
                now_ms,
            )?;
            let merged = self.ledger.merge(std::slice::from_ref(&record), &[]);
            delta.absorb(&merged)?;
            self.publish_records(&merged, &mut delta)?;
            if !self.ledger.is_member(&device) {
                return Err(CoreError::Invalid(
                    "the admission could not be recorded".into(),
                ));
            }
        }
        self.doc.add_device(&hex::encode(device), name, now_ms)?;
        let meta = [(PAIRED_KEY, [1u8].as_slice())];
        self.persist(
            now_ms,
            false,
            &Changes {
                ledger: Some(&delta),
                meta: &meta,
                ..Changes::default()
            },
        )
    }

    /// What this device hands a joiner it just admitted: its secrets, its ledger checkpoint, and
    /// the records of its adopted chain and admissions (so the joiner computes the same chain).
    pub fn pairing_grant(&mut self, joiner: Option<&str>) -> Result<PairingGrant> {
        let secrets = self
            .mesh_secret_versions()?
            .into_iter()
            .map(|(epoch, secret, _)| (epoch, *secret.as_bytes()))
            .collect();
        let joiner = joiner.map(device_bytes).transpose()?;
        // The joiner's own admission comes first, so no truncation can ever drop it.
        let admissions = self.ledger.needed_admissions(joiner.as_ref());
        // Keep the newest when the chain is too long for one frame: the tip matters most.
        let mut removals = self.ledger.chain_records();
        let len = removals.len();
        removals.drain(..len.saturating_sub(scrip_proto::removal::MAX_REMOVAL_RECORDS));
        Ok(PairingGrant {
            secrets,
            checkpoint: self.ledger.checkpoint().to_wire(),
            admissions,
            removals,
        })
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

    /// Registers this device's own display entry (name); it is re-asserted after every import.
    /// Membership does not depend on it.
    pub fn register_self(&mut self, node_id: &str, name: &str, now_ms: i64) -> Result<()> {
        self.self_device = Some((node_id.to_owned(), name.to_owned()));
        self.doc.add_device(node_id, name, now_ms)?;
        self.persist(now_ms, false, &Changes::default())
    }

    /// Joins the inviter's mesh: takes its checkpoint, verifies its signed records (which must
    /// make both this device and the inviter members), adopts the secrets that match the chain,
    /// records the inviter's name, and marks this device paired, atomically. Refused if this
    /// device is already paired (switching meshes would merge two meshes' data and membership).
    pub fn join_mesh(
        &mut self,
        grant: &PairingGrant,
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
        let checkpoint = Checkpoint::from_wire(&grant.checkpoint)
            .ok_or_else(|| CoreError::Invalid("the other device sent a malformed ledger".into()))?;
        let self_id = self.self_id()?;
        let inviter = device_bytes(inviter_id)?;
        let mut ledger = Ledger::new(self_id, checkpoint);
        let merged = ledger.merge(&grant.admissions, &grant.removals);
        if !ledger.is_member(&self_id) || !ledger.is_member(&inviter) {
            return Err(CoreError::Invalid(
                "the other device's ledger does not admit this device".into(),
            ));
        }
        let previous = (
            std::mem::replace(&mut self.ledger, ledger),
            self.secrets.clone(),
        );
        self.secrets = grant.secrets.iter().copied().collect();
        self.trim_secrets();
        self.reconcile_secrets();
        // The secret of the newest epoch that chose one must be here and match the chain (the
        // tip's own unless the tip was contested): a joiner never starts on a stale key.
        let newest = (self.ledger.checkpoint().epoch..=self.ledger.tip())
            .rev()
            .find(|e| self.ledger.new_secret_hash(*e).is_some());
        if newest.is_none_or(|e| !self.secrets.contains_key(&e)) {
            (self.ledger, self.secrets) = previous;
            return Err(CoreError::Invalid(
                "the other device sent no mesh secret that matches its ledger".into(),
            ));
        }
        self.doc.add_device(inviter_id, inviter_name, now_ms)?;
        let mut delta = LedgerDelta {
            state: true,
            reset: true,
            ..LedgerDelta::default()
        };
        delta.absorb(&merged)?;
        self.stored_hex.clear();
        self.rebuild_stored_hex();
        let meta = [(PAIRED_KEY, [1u8].as_slice())];
        self.persist(
            now_ms,
            false,
            &Changes {
                ledger: Some(&delta),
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

    /// Writes a device's display entry (its name). This never makes it a member: membership
    /// comes from signed admissions ([`Engine::admit`]).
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

    /// Emulates a hostile member deleting `node_id`'s device entry. Test-only.
    #[doc(hidden)]
    pub fn delete_device_for_test(&mut self, node_id: &str) -> Result<()> {
        self.doc.delete_device_for_test(node_id)?;
        self.persist(now_ms(), false, &Changes::default())
    }

    /// Current members, this device included, with their display names from the CRDT (an
    /// empty name when a member has no entry there).
    pub fn devices(&self) -> Vec<Device> {
        let listed: HashMap<String, Device> = self
            .doc
            .devices()
            .into_iter()
            .map(|d| (d.node_id.clone(), d))
            .collect();
        self.ledger
            .members()
            .iter()
            .map(|id| {
                let node_id = hex::encode(id);
                listed.get(&node_id).cloned().unwrap_or(Device {
                    node_id,
                    name: String::new(),
                    added_at_ms: 0,
                })
            })
            .collect()
    }

    /// Whether `node_id` is a current member, by the signed ledger alone.
    pub fn is_device(&self, node_id: &str) -> bool {
        device_bytes(node_id).is_ok_and(|id| self.ledger.is_member(&id))
    }

    /// Reads the CRDT's record lists: every entry not seen before is offered to the ledger once
    /// (which keeps only what verifies), and stored records a peer deleted from the lists are
    /// appended again.
    fn merge_crdt_ledger(&mut self, acc: &mut Accumulated) -> Result<()> {
        let admission_entries = self.doc.admission_entries();
        let removal_entries = self.doc.removal_entries();
        let admissions: Vec<AdmissionRecord> = admission_entries
            .iter()
            .filter(|e| self.seen_entries.insert((*e).clone()))
            .filter_map(|e| AdmissionRecord::from_hex(e).ok())
            .collect();
        let removals: Vec<RemovalRecord> = removal_entries
            .iter()
            .filter(|e| self.seen_entries.insert((*e).clone()))
            .filter_map(|e| RemovalRecord::from_hex(e).ok())
            .collect();
        if !admissions.is_empty() || !removals.is_empty() {
            self.merge_ledger_into(&admissions, &removals, &mut acc.ledger)?;
        }
        // Keyed by record id: a re-assert writes only what is missing, once, however full the
        // maps are.
        let lost: Vec<(String, bool, String)> = self
            .stored_hex
            .iter()
            .filter(|(id, (admission, hex))| {
                if *admission {
                    !self.doc.has_admission(id, hex)
                } else {
                    !self.doc.has_removal(id, hex)
                }
            })
            .map(|(id, (admission, hex))| (id.clone(), *admission, hex.clone()))
            .collect();
        for (id, admission, hex) in lost {
            if admission {
                self.doc.add_admission(&id, &hex)?;
            } else {
                self.doc.add_removal(&id, &hex)?;
            }
            acc.crdt_changed = true;
        }
        Ok(())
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
        let mut acc = Accumulated::default();
        let mut have = self.db.content_ids()?;
        match self.apply_remote_inner(updates, now_ms, &mut acc, &mut have)? {
            None => Err(CoreError::Invalid(crate::doc::MISSING_HISTORY.into())),
            Some(false) => Ok(false),
            Some(true) => {
                self.persist_accumulated(now_ms, &acc)?;
                Ok(true)
            }
        }
    }

    /// Applies remote updates to the document and records their effects in `acc`. `None` means
    /// the update needs history this device lacks; the caller decides whether that is an error
    /// or something to retry later.
    fn apply_remote_inner(
        &mut self,
        updates: &[u8],
        now_ms: i64,
        acc: &mut Accumulated,
        have: &mut HashSet<String>,
    ) -> Result<Option<bool>> {
        let (changed, burned_in_batch) = match self.doc.apply_updates_tracking_burns(updates) {
            Ok(parts) => parts,
            Err(CoreError::Invalid(message)) if message == crate::doc::MISSING_HISTORY => {
                return Ok(None);
            }
            Err(e) => return Err(e),
        };
        if !changed {
            return Ok(Some(false));
        }
        // Never reject a causally complete import (that would wedge sync forever); instead pull
        // an oversized merged scratchpad back under the cap with a local edit that syncs out.
        self.doc.enforce_scratchpad_cap()?;
        // Re-assert this device's own entry: a peer overwriting it cannot lock this device out.
        if let Some((id, name)) = self.self_device.clone()
            && !self.doc.is_device(&id)
        {
            self.doc.add_device(&id, &name, now_ms)?;
        }
        // The record lists may contain anything: only what the ledger verifies counts, and a
        // record this device stored is appended again if a peer deletes it from the lists.
        self.merge_crdt_ledger(acc)?;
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
        let stored: Vec<String> = have
            .iter()
            .filter(|id| newly_burned.contains(*id) || !well_formed.contains(*id))
            .cloned()
            .collect();
        // Content accepted earlier in the same batch is not in the database yet either.
        let in_batch: Vec<String> = acc
            .put
            .iter()
            .map(|(id, _)| id.clone())
            .filter(|id| newly_burned.contains(id) || !well_formed.contains(id))
            .collect();
        self.burned.extend(newly_burned.iter().cloned());
        for id in &newly_burned {
            acc.burned.insert(id.clone());
        }
        for id in stored.into_iter().chain(in_batch) {
            have.remove(&id);
            acc.delete_content(&id);
        }
        acc.crdt_changed = true;
        Ok(Some(true))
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
        // Cheap filter first: a burn repeated by every sync must not scan the document or the
        // content table when there is nothing new to do.
        let candidates: Vec<String> = ids
            .iter()
            .filter(|id| is_item_id(id) && !self.burned.contains(*id))
            .cloned()
            .collect();
        if candidates.is_empty() {
            return Ok(0);
        }
        let mut have = self.db.content_ids()?;
        let mut acc = Accumulated::default();
        let fresh = self.peer_burns_inner(&candidates, &mut have, &mut acc)?;
        if fresh == 0 {
            return Ok(0);
        }
        self.persist_accumulated(now_ms, &acc)?;
        Ok(fresh)
    }

    /// Applies burns by value for known items and records them in `acc`. `have` is the content
    /// this round holds (including records imported earlier in the same batch).
    fn peer_burns_inner(
        &mut self,
        ids: &[String],
        have: &mut HashSet<String>,
        acc: &mut Accumulated,
    ) -> Result<usize> {
        let candidates: Vec<&String> = ids
            .iter()
            .filter(|id| is_item_id(id) && !self.burned.contains(*id))
            .collect();
        if candidates.is_empty() {
            return Ok(0);
        }
        let known: HashSet<String> = self.doc.raw_item_ids().into_iter().collect();
        let mut fresh: Vec<String> = candidates
            .into_iter()
            .filter(|id| known.contains(*id) || have.contains(*id))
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
        self.burned.extend(fresh.iter().cloned());
        for id in &fresh {
            acc.burned.insert(id.clone());
            if have.remove(id) {
                acc.delete_content(id);
            }
        }
        acc.crdt_changed = true;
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

    /// Whether this device watches its clipboard for new clips. A local setting: other devices
    /// neither read nor change it.
    pub fn clipboard_watch(&self) -> Result<bool> {
        Ok(self
            .db
            .meta_get(CLIPBOARD_WATCH_KEY)?
            .as_deref()
            .is_some_and(|v| v == b"1"))
    }

    /// Turns clipboard watching on or off on this device only.
    pub fn set_clipboard_watch(&mut self, enabled: bool) -> Result<()> {
        self.db
            .meta_put(CLIPBOARD_WATCH_KEY, if enabled { b"1" } else { b"0" })
    }

    /// Whether an incoming clip shows a desktop notification. On unless turned off, and a local
    /// setting like [`Engine::clipboard_watch`].
    pub fn clipboard_notify(&self) -> Result<bool> {
        Ok(self
            .db
            .meta_get(CLIPBOARD_NOTIFY_KEY)?
            .as_deref()
            .is_none_or(|v| v == b"1"))
    }

    /// Turns clipboard arrival notifications on or off on this device only.
    pub fn set_clipboard_notify(&mut self, enabled: bool) -> Result<()> {
        self.db
            .meta_put(CLIPBOARD_NOTIFY_KEY, if enabled { b"1" } else { b"0" })
    }

    /// The clip this device last put on the clipboard from another device, if any. Local only:
    /// it exists so a restart does not write the same clip again.
    pub fn clipboard_pasted(&self) -> Result<Option<String>> {
        Ok(self
            .db
            .meta_get(CLIPBOARD_PASTED_KEY)?
            .and_then(|value| String::from_utf8(value).ok())
            .filter(|id| !id.is_empty()))
    }

    /// Remembers the clip this device last put on the clipboard from another device.
    pub fn set_clipboard_pasted(&mut self, id: Option<&str>) -> Result<()> {
        self.db
            .meta_put(CLIPBOARD_PASTED_KEY, id.unwrap_or_default().as_bytes())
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

    /// Upgrades an outbox built before a sync round to a full refresh when one is due, and drops
    /// any part of it the spool must not receive by now. The outbox may be minutes old: the sync
    /// it waited for runs with the engine lock released, so a burn that arrived (or one made
    /// here) in the meantime would otherwise still be sealed and uploaded.
    pub fn spool_upgrade_refresh(
        &mut self,
        out: Outbox,
        target: &str,
        now_ms: i64,
        budget: usize,
    ) -> Result<Outbox> {
        // An outbox built for another target (the epoch rotated since) is built again.
        let rotated = self.db.meta_get(SPOOL_TARGET_KEY)?.as_deref() != Some(target.as_bytes());
        self.spool_target(target)?;
        if rotated || self.doc.version_vector() != out.vv || self.unsent_burns()? != out.burned {
            // The document or the burned set moved: build the outbox again from what is here now.
            return self.spool_outbox(target, now_ms, true, budget);
        }
        let mut out = out;
        self.prune_outbox(&mut out, now_ms)?;
        if out.updates.is_empty() {
            return Ok(out);
        }
        let now_secs = now_ms / 1000;
        let due = |last: Option<i64>| {
            last.is_none_or(|t| now_secs.saturating_sub(t) >= SPOOL_FULL_REFRESH_SECS)
        };
        if !(due(self.meta_secs(SPOOL_FULL_AT_KEY)?) && due(self.meta_secs(SPOOL_FULL_TRY_KEY)?)) {
            return Ok(out);
        }
        let full = self.doc.updates_since(&[])?;
        if full.len() <= self.spool_full_max {
            out.updates = full;
            out.refresh = true;
            out.refresh_skipped = false;
        } else {
            tracing::warn!(
                len = full.len(),
                max = self.spool_full_max,
                "spool full refresh skipped (too large); sending changes only"
            );
            out.refresh = false;
            out.refresh_skipped = true;
            self.db
                .meta_put(SPOOL_FULL_TRY_KEY, &now_secs.to_be_bytes())?;
        }
        Ok(out)
    }

    /// Burned ids not uploaded to the current spool target yet, in [`Engine::burned_ids`] order.
    fn unsent_burns(&self) -> Result<Vec<String>> {
        let sent = self.db.spool_sent(SENT_BURN)?;
        Ok(self
            .burned_ids()
            .into_iter()
            .filter(|id| !sent.contains(id))
            .collect())
    }

    /// Drops content and file records an outbox may no longer carry: burned, purged, gone from
    /// storage, or no longer wanted (an item that left the document or expired since it was
    /// built).
    fn prune_outbox(&self, out: &mut Outbox, now_ms: i64) -> Result<()> {
        if out.content.is_empty() && out.files.is_empty() {
            return Ok(());
        }
        let first_seen = self.db.first_seen()?;
        let ids: HashSet<String> = out
            .content
            .iter()
            .chain(out.files.iter())
            .map(|(id, _)| id.clone())
            .collect();
        let mut gone: HashSet<String> = HashSet::new();
        for id in ids {
            if !self.content_uploadable(&id, &first_seen, now_ms)? {
                gone.insert(id);
            }
        }
        if gone.is_empty() {
            return Ok(());
        }
        out.content.retain(|(id, _)| !gone.contains(id));
        out.files.retain(|(id, _)| !gone.contains(id));
        Ok(())
    }

    /// Whether content for `id` may still be uploaded at `now_ms`: the item is still here and
    /// wanted, and its record is still stored.
    fn content_uploadable(
        &self,
        id: &str,
        first_seen: &HashMap<String, i64>,
        now_ms: i64,
    ) -> Result<bool> {
        if self.burned.contains(id) || self.purged.contains(id) {
            return Ok(false);
        }
        let Ok(meta) = self.doc.item(id) else {
            return Ok(false);
        };
        Ok(
            Self::wanted_meta(&self.effective(meta), first_seen, now_ms, 0)
                && self.db.content(id)?.is_some(),
        )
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
        self.spool_outbox_clean_at(target, None)
    }

    /// As [`Engine::spool_outbox_clean`], but judged against `clean_vv` (the version an earlier
    /// envelope left clean in the same round) instead of the version last written to storage,
    /// which is only updated at the end of the round.
    fn spool_outbox_clean_at(
        &mut self,
        target: &str,
        clean_vv: Option<&[u8]>,
    ) -> Result<Option<i32>> {
        self.spool_target(target)?;
        let sent_vv = match clean_vv {
            Some(vv) => vv.to_vec(),
            None => self.db.meta_get(SPOOL_VV_KEY)?.unwrap_or_default(),
        };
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

    /// Applies a whole drain round under one lock and one write: every envelope in `envelopes`
    /// in order (full refreshes must already come first), retrying any that needed metadata or
    /// history up to three times when `retry_pending` is set or an envelope applied. Signer
    /// membership is checked here, under the same lock as the apply. Returns one outcome per
    /// envelope, in input order, and whether the retry passes ran. Any failure rolls memory back
    /// to the stored state.
    pub fn apply_spool_round(
        &mut self,
        target: &str,
        now_ms: i64,
        envelopes: &[SpoolEnvelope],
        retry_pending: bool,
    ) -> Result<(Vec<SpoolEnvelopeOutcome>, bool)> {
        let result = self.try_apply_spool_round(target, now_ms, envelopes, retry_pending);
        if result.is_err() {
            self.reload()?;
        }
        result
    }

    /// Runs the round, and when an envelope is refused after part of its body already reached the
    /// document, restores the stored state and runs the round again without that envelope, so no
    /// operation it brought survives (see [`ScripDoc::apply_updates_tracking_burns`]).
    fn try_apply_spool_round(
        &mut self,
        target: &str,
        now_ms: i64,
        envelopes: &[SpoolEnvelope],
        retry_pending: bool,
    ) -> Result<(Vec<SpoolEnvelopeOutcome>, bool)> {
        let mut refused: Vec<Option<String>> = vec![None; envelopes.len()];
        loop {
            let round =
                self.apply_round_once(target, now_ms, envelopes, retry_pending, &refused)?;
            let Some((index, why)) = round.refused else {
                return Ok((round.outcomes, round.retried));
            };
            self.reload()?;
            // The index always names an envelope of this round; if it somehow did not, stopping
            // beats running the same pass forever.
            match refused.get_mut(index) {
                Some(slot) => *slot = Some(why),
                None => return Ok((round.outcomes, round.retried)),
            }
        }
    }

    /// One pass of [`Engine::try_apply_spool_round`]: applies the envelopes in `envelopes` that
    /// are not already `refused`, and reports the first one refused during this pass.
    fn apply_round_once(
        &mut self,
        target: &str,
        now_ms: i64,
        envelopes: &[SpoolEnvelope],
        retry_pending: bool,
        refused: &[Option<String>],
    ) -> Result<RoundResult> {
        self.spool_target(target)?;
        let mut outcomes: Vec<SpoolEnvelopeOutcome> = Vec::with_capacity(envelopes.len());
        let mut acc = Accumulated::default();
        let mut have = self.db.content_ids()?;
        let mut book = SpoolBookkeeping::default();
        let mut progress = false;
        for (index, envelope) in envelopes.iter().enumerate() {
            if let Some(why) = &refused[index] {
                // A member's burns are values, not document edits, so they still apply even
                // though the rest of the body was refused: the sender will not send them again.
                // A stopped device applies nothing at all: it is no longer a member anywhere.
                if !self.is_stopped() && self.is_device(&envelope.sender) {
                    self.peer_burns_inner(&envelope.burned, &mut have, &mut acc)?;
                }
                outcomes.push(SpoolEnvelopeOutcome::Rejected(why.clone()));
                // A refusal is final, so the envelope is recorded whether or not it carried file
                // bytes; otherwise every drain would download and refuse it again.
                book.seen
                    .push((envelope.envelope_id.clone(), envelope.until_secs));
                continue;
            }
            match self
                .apply_spool_envelope(target, envelope, now_ms, &mut acc, &mut have, &mut book)
            {
                Ok(outcome) => {
                    progress |= matches!(outcome, SpoolEnvelopeOutcome::Applied { .. });
                    outcomes.push(outcome);
                }
                Err(EnvelopeFault::Refused(why)) => {
                    outcomes.push(SpoolEnvelopeOutcome::Rejected(why.clone()));
                    return Ok(RoundResult {
                        outcomes,
                        retried: false,
                        refused: Some((index, why)),
                    });
                }
                Err(EnvelopeFault::Fatal(e)) => return Err(e),
            }
        }
        let retried = retry_pending || progress;
        if retried {
            for _ in 0..3 {
                let mut again = false;
                for (index, envelope) in envelopes.iter().enumerate() {
                    if !matches!(outcomes[index], SpoolEnvelopeOutcome::Pending) {
                        continue;
                    }
                    let applied = self.apply_spool_envelope(
                        target, envelope, now_ms, &mut acc, &mut have, &mut book,
                    );
                    match applied {
                        Ok(outcome) => {
                            if matches!(outcome, SpoolEnvelopeOutcome::Applied { .. }) {
                                again = true;
                            }
                            outcomes[index] = outcome;
                        }
                        Err(EnvelopeFault::Refused(why)) => {
                            outcomes[index] = SpoolEnvelopeOutcome::Rejected(why.clone());
                            return Ok(RoundResult {
                                outcomes,
                                retried,
                                refused: Some((index, why)),
                            });
                        }
                        Err(EnvelopeFault::Fatal(e)) => return Err(e),
                    }
                }
                if !again {
                    break;
                }
            }
        }
        if acc.crdt_changed
            || !acc.ledger.is_empty()
            || !acc.put.is_empty()
            || !acc.delete.is_empty()
            || !acc.burned.is_empty()
            || !acc.touched.is_empty()
        {
            self.persist_accumulated(now_ms, &acc)?;
        }
        self.flush_spool_bookkeeping(book)?;
        Ok(RoundResult {
            outcomes,
            retried,
            refused: None,
        })
    }

    /// Applies one envelope's burn, update and content parts. A refusal may leave part of the
    /// body in the document: the caller undoes it by reloading and dropping this envelope.
    fn apply_spool_envelope(
        &mut self,
        target: &str,
        envelope: &SpoolEnvelope,
        now_ms: i64,
        acc: &mut Accumulated,
        have: &mut HashSet<String>,
        book: &mut SpoolBookkeeping,
    ) -> std::result::Result<SpoolEnvelopeOutcome, EnvelopeFault> {
        if !self.is_device(&envelope.sender) {
            // A sender removed earlier in this round (or before) may still carry the removal it
            // made in the epoch it was removed in: only its removal records are judged, nothing
            // else of the envelope is applied.
            if self.is_revoked(&envelope.sender) && !envelope.removals.is_empty() {
                self.merge_ledger_into(&envelope.admissions, &envelope.removals, &mut acc.ledger)?;
            }
            return Ok(SpoolEnvelopeOutcome::NotMember);
        }
        if !envelope.removals.is_empty() || !envelope.admissions.is_empty() {
            self.merge_ledger_into(&envelope.admissions, &envelope.removals, &mut acc.ledger)?;
        }
        if self.is_stopped() || !self.is_device(&envelope.sender) {
            // The ledger may just have taken this device (or the sender) out: a stopped device
            // reads the records and nothing else, so no burn, update or content of a peer's
            // envelope is ever applied here after it stopped.
            return Ok(SpoolEnvelopeOutcome::NotMember);
        }
        // Earlier envelopes in this round count as uploaded already: the version they left clean
        // is not on disk until the round's single write.
        let clean = self.spool_outbox_clean_at(target, book.clean_vv.as_deref())?;
        let mut burns = self.peer_burns_inner(&envelope.burned, have, acc)?;
        let mut changed = false;
        let mut history = true;
        if !envelope.updates.is_empty() {
            match self.apply_remote_inner(&envelope.updates, now_ms, acc, have) {
                Ok(Some(c)) => changed = c,
                Ok(None) => {
                    // Causally incomplete: keep the envelope for a later round. The ops that
                    // did apply are part of the document now, so record that a write is due.
                    history = false;
                    acc.crdt_changed = true;
                }
                Err(CoreError::Crdt(message) | CoreError::Invalid(message)) => {
                    return Err(EnvelopeFault::Refused(message));
                }
                Err(e) => return Err(EnvelopeFault::Fatal(e)),
            }
        }
        // Burns for items that only just arrived with these updates.
        burns += self.peer_burns_inner(&envelope.burned, have, acc)?;
        let content = self.import_content_inner(envelope.content.clone(), now_ms, have, acc)?;
        let complete = history && self.spool_unknown_items(&envelope.named).is_empty();
        if !complete {
            return Ok(SpoolEnvelopeOutcome::Pending);
        }
        if clean.is_some_and(|ops| ops == self.doc.own_op_count()) {
            book.clean_vv = Some(self.doc.version_vector());
        }
        for id in &envelope.burned {
            if self.burned.contains(id) {
                book.sent.insert((id.clone(), SENT_BURN.to_owned()));
            }
        }
        for id in &content {
            book.sent.insert((id.clone(), SENT_CONTENT.to_owned()));
        }
        if envelope.record_processed {
            book.seen
                .push((envelope.envelope_id.clone(), envelope.until_secs));
        }
        Ok(SpoolEnvelopeOutcome::Applied {
            changed,
            content: content.len(),
            burns,
        })
    }

    fn flush_spool_bookkeeping(&mut self, mut book: SpoolBookkeeping) -> Result<()> {
        if let Some(vv) = book.clean_vv.take() {
            // Only enumerate items when the recorded version is still the final one; otherwise
            // the content `covered` set stays conservative (a later read re-sends it).
            if vv == self.doc.version_vector() {
                for id in self.doc.raw_item_ids() {
                    book.sent.insert((id, SENT_ITEM.to_owned()));
                }
            }
            book.meta.push((SPOOL_VV_KEY.to_owned(), vv));
        }
        if book.is_empty() {
            return Ok(());
        }
        book.seen.sort_by(|a, b| a.0.cmp(&b.0));
        book.seen.dedup_by(|a, b| a.0 == b.0);
        let sent: Vec<(String, &str)> = book
            .sent
            .iter()
            .map(|(id, what)| (id.clone(), what.as_str()))
            .collect();
        let meta: Vec<(&str, &[u8])> = book
            .meta
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_slice()))
            .collect();
        self.db.spool_record(&book.seen, &sent, &meta)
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

    /// Whether an item is still wanted at `now_ms`: active here, and pinned or not yet expired
    /// plus `grace_ms`.
    fn wanted_meta(
        meta: &ItemMeta,
        first_seen: &HashMap<String, i64>,
        now_ms: i64,
        grace_ms: i64,
    ) -> bool {
        meta.status == ItemStatus::Active
            && (meta.pinned
                || Self::clamped_expiry(meta, first_seen, now_ms).saturating_add(grace_ms) > now_ms)
    }

    /// Active, never-purged items whose content is still wanted at `now_ms`: pinned, or not
    /// yet expired plus `grace_ms`.
    fn live_items(&self, now_ms: i64, grace_ms: i64) -> Result<HashMap<String, ItemMeta>> {
        let first_seen = self.db.first_seen()?;
        Ok(self
            .metas()
            .into_iter()
            .filter(|m| !self.purged.contains(&m.id))
            .filter(|m| Self::wanted_meta(m, &first_seen, now_ms, grace_ms))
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
        let mut have = self.db.content_ids()?;
        let mut acc = Accumulated::default();
        let ids = self.import_content_inner(records, now_ms, &mut have, &mut acc)?;
        if !acc.put.is_empty() {
            self.persist_accumulated(now_ms, &acc)?;
        }
        Ok(ids)
    }

    /// Validates and records content in `acc` without writing. `have` is updated so repeated
    /// records and records burned in the same batch are handled in order.
    fn import_content_inner(
        &mut self,
        records: Vec<(String, ContentRecord)>,
        now_ms: i64,
        have: &mut HashSet<String>,
        acc: &mut Accumulated,
    ) -> Result<Vec<String>> {
        let wanted = self.live_items(now_ms, 0)?;
        let mut accepted: Vec<(String, ContentRecord)> = Vec::new();
        for (id, rec) in records {
            let valid = wanted.get(&id).is_some_and(|m| {
                rec.opens(&id, &m.content_commit) && validate_content(m.kind, &rec.content).is_ok()
            });
            if valid && have.insert(id.clone()) {
                accepted.push((id, rec));
            }
        }
        let ids: Vec<String> = accepted.iter().map(|(id, _)| id.clone()).collect();
        for id in &ids {
            self.fetch_misses.remove(id);
            acc.touched.insert(id.clone());
            // Content accepted again after this round destroyed it earlier must survive the
            // write, which runs puts before deletes.
            acc.delete.remove(id);
        }
        acc.put.extend(accepted);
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
            self.persist(now_ms, false, &changes)?;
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
    let doc = match db.load_snapshot()? {
        Some(bytes) => ScripDoc::from_snapshot(&bytes)?,
        None => ScripDoc::new(),
    };
    for update in db.load_updates()? {
        doc.apply_updates(&update)?;
    }
    Ok(doc)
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

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_NOW: i64 = 1_800_000_000_000;
    const TEST_TARGET: &str = "https://spool.example epoch=0";

    fn device_id(byte: u8) -> String {
        hex::encode([byte; 32])
    }

    fn text_item(engine: &mut Engine, text: &str) -> Result<Item> {
        engine.add(NewItem::Text { text: text.into() }, TEST_NOW)
    }

    fn envelope(sender: &str, id: u8, updates: Vec<u8>) -> SpoolEnvelope {
        SpoolEnvelope {
            envelope_id: hex::encode([id; 32]),
            sender: sender.to_owned(),
            updates,
            burned: Vec::new(),
            content: Vec::new(),
            removals: Vec::new(),
            admissions: Vec::new(),
            named: Vec::new(),
            until_secs: TEST_NOW / 1000,
            record_processed: true,
        }
    }

    /// A refused envelope is undone, not just reported: none of its operations reach the document
    /// or the disk, however much of the body the import accepted first.
    #[test]
    fn a_refused_envelope_leaves_nothing_behind() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut engine = Engine::open(dir.path(), "phone")?;
        let sender = device_id(1);
        let commit = "ab".repeat(32);

        // A shallow document cannot scan an import for burns, so every import is refused *after*
        // it is accepted. Put the device entry and one item in, then start the document shallow.
        let source = ScripDoc::new();
        source.add_device(&sender, "laptop", TEST_NOW)?;
        let seeded = uuid::Uuid::now_v7().to_string();
        source.add_item(&seeded, ItemKind::Text, &commit, "laptop", TEST_NOW)?;
        let shallow = source.shallow_snapshot_for_test()?;
        // Membership comes from a signed admission, not from the device entry.
        engine.admit(&sender, "laptop", TEST_NOW)?;
        engine.db.save(&shallow, &SaveSet::default())?;
        engine.recover()?;
        assert!(engine.is_device(&sender));
        assert!(engine.item(&seeded).is_ok());

        // Two complete updates from that member, drained as one round: both are refused, and
        // neither may survive the reload that undoes them.
        let mut first = Engine::in_memory("laptop")?;
        let kept = text_item(&mut first, "kept")?;
        let mut second = Engine::in_memory("laptop")?;
        let also_kept = text_item(&mut second, "also kept")?;
        let (outcomes, _) = engine.apply_spool_round(
            TEST_TARGET,
            TEST_NOW,
            &[
                envelope(&sender, 1, first.updates_since(&[])?),
                envelope(&sender, 2, second.updates_since(&[])?),
            ],
            false,
        )?;
        assert!(
            outcomes
                .iter()
                .all(|o| matches!(o, SpoolEnvelopeOutcome::Rejected(_))),
            "{outcomes:?}"
        );
        assert!(
            engine.item(&kept.id).is_err(),
            "a refused import survived the round"
        );
        assert!(engine.item(&also_kept.id).is_err());

        // Memory matches what a later open reads back.
        let digest = engine.state_digest();
        drop(engine);
        let reopened = Engine::open(dir.path(), "phone")?;
        assert_eq!(reopened.state_digest(), digest);
        assert!(reopened.item(&kept.id).is_err());
        Ok(())
    }

    /// A refused envelope still delivers its member's burns (the sender will not send them
    /// again), and is recorded as processed even when it carried file bytes, so it is not
    /// downloaded and refused again on every drain.
    #[test]
    fn a_refused_envelope_keeps_its_burns_and_is_recorded() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut engine = Engine::open(dir.path(), "phone")?;
        let sender = device_id(1);
        let commit = "ab".repeat(32);

        // A shallow document refuses every import after accepting it (see above).
        let source = ScripDoc::new();
        source.add_device(&sender, "laptop", TEST_NOW)?;
        let seeded = uuid::Uuid::now_v7().to_string();
        source.add_item(&seeded, ItemKind::Text, &commit, "laptop", TEST_NOW)?;
        let shallow = source.shallow_snapshot_for_test()?;
        // Membership comes from a signed admission, not from the device entry.
        engine.admit(&sender, "laptop", TEST_NOW)?;
        engine.db.save(&shallow, &SaveSet::default())?;
        engine.recover()?;
        assert!(engine.item(&seeded).is_ok());

        let mut other = Engine::in_memory("laptop")?;
        text_item(&mut other, "refused")?;
        let mut refused = envelope(&sender, 7, other.updates_since(&[])?);
        refused.burned = vec![seeded.clone()];
        refused.record_processed = false;
        let id = refused.envelope_id.clone();
        let (outcomes, _) = engine.apply_spool_round(TEST_TARGET, TEST_NOW, &[refused], false)?;
        assert!(
            matches!(outcomes.as_slice(), [SpoolEnvelopeOutcome::Rejected(_)]),
            "{outcomes:?}"
        );
        assert!(
            engine.burned.contains(&seeded),
            "the member's burn was dropped"
        );
        assert_eq!(engine.item(&seeded)?.status, ItemStatus::Burned);
        assert!(
            engine.spool_seen(TEST_NOW / 1000 - 60)?.contains(&id),
            "a refused envelope with file bytes was not recorded"
        );

        drop(engine);
        let reopened = Engine::open(dir.path(), "phone")?;
        assert!(
            reopened.burned.contains(&seeded),
            "the burn did not reach the disk"
        );
        Ok(())
    }

    /// The outbox is built before a sync round that runs with the lock released: a burn that
    /// lands in that window must not be sealed and uploaded with the pending content.
    #[test]
    fn a_burn_between_pending_and_push_is_not_uploaded() -> Result<()> {
        let mut engine = Engine::in_memory("laptop")?;
        let kept = text_item(&mut engine, "kept")?;
        let doomed = text_item(&mut engine, "burn after reading")?;
        let pending = engine.spool_outbox(TEST_TARGET, TEST_NOW, false, usize::MAX)?;
        assert_eq!(pending.content.len(), 2, "both items start out pending");

        engine.burn(&doomed.id)?;
        let out = engine.spool_upgrade_refresh(pending, TEST_TARGET, TEST_NOW, usize::MAX)?;
        assert!(
            !out.content.iter().any(|(id, _)| id == &doomed.id),
            "burned content stayed in the outbox"
        );
        assert!(out.content.iter().any(|(id, _)| id == &kept.id));
        assert_eq!(out.burned, std::slice::from_ref(&doomed.id));
        Ok(())
    }

    /// Content destroyed and accepted again in the same round must still be written: the round's
    /// single write runs puts before deletes.
    #[test]
    fn content_reimported_after_a_delete_in_the_same_round_is_kept() -> Result<()> {
        let mut engine = Engine::in_memory("laptop")?;
        let item = text_item(&mut engine, "kept")?;
        let records =
            engine.export_content(std::slice::from_ref(&item.id), TEST_NOW, usize::MAX)?;
        let mut acc = Accumulated::default();
        acc.delete_content(&item.id);
        let mut have = HashSet::new();
        let ids = engine.import_content_inner(records, TEST_NOW, &mut have, &mut acc)?;
        assert_eq!(ids, std::slice::from_ref(&item.id));
        assert!(acc.delete.is_empty(), "{:?}", acc.delete);
        assert_eq!(acc.put.len(), 1);
        Ok(())
    }

    fn hex_id(engine: &mut Engine) -> Result<String> {
        Ok(hex::encode(engine.self_id()?))
    }

    /// A mesh of `names.len()` engines: the first admits every other one in turn, and each
    /// joins with the first's grant. Returns the engines and their hex ids.
    fn mesh(names: &[&str]) -> Result<(Vec<Engine>, Vec<String>)> {
        let mut engines = Vec::new();
        let mut ids = Vec::new();
        for name in names {
            let mut engine = Engine::in_memory(*name)?;
            let id = hex_id(&mut engine)?;
            engine.register_self(&id, name, TEST_NOW)?;
            engines.push(engine);
            ids.push(id);
        }
        for i in 1..engines.len() {
            let (first, rest) = engines.split_at_mut(1);
            let inviter = &mut first[0];
            inviter.admit(&ids[i], names[i], TEST_NOW)?;
            let grant = inviter.pairing_grant(Some(&ids[i]))?;
            rest[i - 1].join_mesh(&grant, &ids[0], names[0], TEST_NOW)?;
        }
        for i in 1..engines.len() {
            exchange(&mut engines, 0, i)?;
        }
        Ok((engines, ids))
    }

    /// One handshake's worth of ledger and secret exchange between `engines[x]` and `[y]`.
    fn exchange(engines: &mut [Engine], x: usize, y: usize) -> Result<()> {
        for (from, to) in [(x, y), (y, x)] {
            let (admissions, removals) = engines[from].ledger_export();
            engines[to].merge_ledger(&admissions, &removals)?;
        }
        for (from, to) in [(x, y), (y, x)] {
            let to_id = hex_id(&mut engines[to])?;
            if engines[from].is_device(&to_id) {
                let steps = engines[from].rotation_chain();
                engines[to].adopt_rotation(&steps)?;
            }
        }
        Ok(())
    }

    /// The CRDT half of a sync, one way.
    fn crdt(from: &Engine, to: &mut Engine) -> Result<()> {
        let update = from.updates_since(&to.version_vector())?;
        to.apply_remote(&update, TEST_NOW)?;
        Ok(())
    }

    #[test]
    fn removing_a_device_signs_a_record_rotates_and_queues_a_notice() -> Result<()> {
        let (mut e, ids) = mesh(&["a", "b", "tablet"])?;
        let old_secret = *e[0].mesh_secret()?.as_bytes();
        assert_eq!(e[0].mesh_epoch(), 0);
        let (epoch, record) = e[0].remove_device(&ids[2], &ids[0], TEST_NOW)?;
        assert_eq!(epoch, 1);
        assert!(record.verify());
        assert_eq!(hex::encode(record.signer), ids[0]);
        assert_eq!(hex::encode(record.target), ids[2]);
        assert_eq!(record.surviving.len(), 2);
        assert_eq!(record.prev_hash, secret_hash(&old_secret));
        let new_secret = *e[0].mesh_secret()?.as_bytes();
        assert_ne!(new_secret, old_secret);
        assert_eq!(record.new_hash, secret_hash(&new_secret));
        assert!(e[0].is_revoked(&ids[2]) && !e[0].is_device(&ids[2]));
        assert_eq!(e[0].devices().len(), 2);
        // The old-epoch notice is persisted and due now, sealed for epoch 0's mailbox.
        let notices = e[0].due_spool_notices(now_ms() / 1000 + 1)?;
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].mailbox_epoch, 0);
        assert_eq!(notices[0].secret, old_secret);
        assert_eq!(notices[0].removals, vec![record]);
        // A device cannot remove itself, a non-member, or sign as someone else.
        assert!(e[0].remove_device(&ids[0], &ids[0], TEST_NOW).is_err());
        assert!(
            e[0].remove_device(&device_id(9), &ids[0], TEST_NOW)
                .is_err()
        );
        assert!(e[0].remove_device(&ids[1], &ids[1], TEST_NOW).is_err());
        // B learns everything in one exchange.
        exchange(&mut e, 0, 1)?;
        assert_eq!(e[1].mesh_epoch(), 1);
        assert_eq!(*e[1].mesh_secret()?.as_bytes(), new_secret);
        assert!(e[1].is_revoked(&ids[2]));
        Ok(())
    }

    #[test]
    fn a_forged_crdt_device_entry_is_never_a_member() -> Result<()> {
        let (mut e, ids) = mesh(&["a", "b"])?;
        let forged = device_id(7);
        // A member (or a removed device through a stale peer) writes a device entry.
        e[0].add_device(&forged, "sybil", TEST_NOW)?;
        assert!(!e[0].is_device(&forged));
        let (a, rest) = e.split_at_mut(1);
        crdt(&a[0], &mut rest[0])?;
        assert!(!rest[0].is_device(&forged));
        assert!(rest[0].devices().iter().all(|d| d.node_id != forged));
        // So its proof of an old secret is never asked for: it gets no chain secrets either.
        assert!(rest[0].is_device(&ids[0]));
        Ok(())
    }

    #[test]
    fn records_from_non_members_are_never_stored() -> Result<()> {
        let (mut e, ids) = mesh(&["a", "b"])?;
        let stranger = ed25519_dalek::SigningKey::from_bytes(&[9; 32]);
        let flood: Vec<RemovalRecord> = (0..40u8)
            .filter_map(|i| {
                RemovalRecord::sign(
                    &stranger,
                    RemovalDraft {
                        kind: KIND_REMOVE,
                        target: device_bytes(&ids[1]).ok()?,
                        epoch: 1,
                        prev_hash: [i; 32],
                        new_hash: [i; 32],
                        prev_chain_hash: [0; 32],
                        surviving: vec![stranger.verifying_key().to_bytes()],
                        at_ms: 0,
                    },
                )
                .ok()
            })
            .collect();
        assert!(!e[0].merge_ledger(&[], &flood)?);
        assert!(e[0].removal_records().is_empty());
        assert!(e[0].is_device(&ids[1]));
        // Through the CRDT too.
        for record in &flood {
            e[0].doc
                .add_removal(&hex::encode(record.id()?), &record.to_hex()?)?;
        }
        let (a, rest) = e.split_at_mut(1);
        crdt(&a[0], &mut rest[0])?;
        assert!(rest[0].removal_records().is_empty());
        assert_eq!(rest[0].ledger_epoch(), 0);
        Ok(())
    }

    #[test]
    fn deleting_the_removers_entry_and_restarting_does_not_undo_a_removal() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut e, ids) = mesh(&["a", "t"])?;
        // B lives on disk.
        let mut b = Engine::open(dir.path(), "b")?;
        let b_id = hex_id(&mut b)?;
        b.register_self(&b_id, "b", TEST_NOW)?;
        e[0].admit(&b_id, "b", TEST_NOW)?;
        let grant = e[0].pairing_grant(Some(&b_id))?;
        b.join_mesh(&grant, &ids[0], "a", TEST_NOW)?;
        e[0].remove_device(&ids[1], &ids[0], TEST_NOW)?;
        crdt(&e[0], &mut b)?;
        assert!(b.is_revoked(&ids[1]));
        // A hostile member deletes A's device entry and overwrites T's.
        e[1].delete_device_for_test(&ids[0])?;
        e[1].poison_device_for_test(&ids[1])?;
        crdt(&e[1], &mut b)?;
        b.delete_device_for_test(&ids[0])?;
        drop(b);
        let mut b = Engine::open(dir.path(), "b")?;
        assert!(b.is_revoked(&ids[1]), "a restart must not un-revoke");
        assert!(!b.is_device(&ids[1]));
        assert!(b.is_device(&ids[0]));
        assert!(b.is_device(&b_id));
        assert_eq!(b.ledger_epoch(), 1);
        // A record that arrives before any device entry is still used.
        crdt(&e[0], &mut b)?;
        Ok(())
    }

    #[test]
    fn records_through_the_crdt_alone_update_membership_but_not_the_secret() -> Result<()> {
        let (mut e, ids) = mesh(&["a", "b", "t"])?;
        e[0].remove_device(&ids[2], &ids[0], TEST_NOW)?;
        let (a, rest) = e.split_at_mut(1);
        crdt(&a[0], &mut rest[0])?;
        let b = &mut rest[0];
        assert!(b.is_revoked(&ids[2]));
        assert_eq!(b.ledger_epoch(), 1);
        assert_eq!(b.mesh_epoch(), 0, "the secret only travels in a handshake");
        // A step whose secret the record does not name is refused; so is an epoch off the chain.
        let wrong = scrip_proto::frames::RotationStep {
            epoch: 1,
            secret: [5; 32],
        };
        let beyond = scrip_proto::frames::RotationStep {
            epoch: 2,
            secret: *a[0].mesh_secret()?.as_bytes(),
        };
        assert!(!b.adopt_rotation(&[wrong, beyond])?);
        assert!(b.adopt_rotation(&a[0].rotation_chain())?);
        assert_eq!(b.mesh_epoch(), 1);
        Ok(())
    }

    #[test]
    fn a_mutual_removal_hands_neither_secret_on_and_the_survivor_recovers() -> Result<()> {
        let (mut e, ids) = mesh(&["a", "b", "t"])?;
        let base = *e[1].mesh_secret()?.as_bytes();
        // A removes T while T removes A, both at epoch 1.
        let (_, by_a) = e[0].remove_device(&ids[2], &ids[0], TEST_NOW)?;
        let (_, by_t) = e[2].remove_device(&ids[0], &ids[2], TEST_NOW)?;
        e[1].merge_ledger(&[], &[by_a.clone(), by_t.clone()])?;
        let b = &mut e[1];
        assert!(b.is_revoked(&ids[0]) && b.is_revoked(&ids[2]));
        assert!(b.has_removal_conflict());
        // B, the lowest (and only) survivor, rotated at once with a recovery record.
        assert_eq!(b.ledger_epoch(), 2);
        assert_eq!(b.mesh_epoch(), 2);
        let secret = *b.mesh_secret()?.as_bytes();
        assert!(secret != base && secret_hash(&secret) != by_a.new_hash);
        assert_ne!(secret_hash(&secret), by_t.new_hash);
        assert!(
            b.secret_at(1).is_none(),
            "no secret for the contested epoch"
        );
        let recover = b.ledger.record_at(2).cloned();
        assert_eq!(recover.as_ref().map(|r| r.kind), Some(KIND_RECOVER));
        assert_eq!(recover.map(|r| r.prev_hash), Some(secret_hash(&base)));
        // The person can dismiss the warning.
        b.dismiss_removal_conflict()?;
        assert!(!b.has_removal_conflict());
        // A judges the same records, sees that the epoch removes it too, and stops before it
        // (it neither keeps its own secret nor signs anything more).
        e[0].merge_ledger(&[], &[by_t])?;
        assert_eq!(e[0].ledger_epoch(), 0);
        assert!(e[0].ledger.is_stopped());
        assert!(e[0].remove_device(&ids[1], &ids[0], TEST_NOW).is_err());
        Ok(())
    }

    #[test]
    fn a_removal_that_lost_is_signed_again_on_the_winner() -> Result<()> {
        let (mut e, ids) = mesh(&["a", "b", "u", "v"])?;
        let (_, by_a) = e[0].remove_device(&ids[2], &ids[0], TEST_NOW)?;
        let (_, by_b) = e[1].remove_device(&ids[3], &ids[1], TEST_NOW)?;
        exchange(&mut e, 0, 1)?;
        exchange(&mut e, 0, 1)?;
        // Whichever record won epoch 1, its signer's peer signed its removal again at epoch 2,
        // so both targets are out and both devices agree.
        for engine in &e[..2] {
            assert_eq!(engine.ledger_epoch(), 2);
            assert!(engine.is_revoked(&ids[2]) && engine.is_revoked(&ids[3]));
            assert!(!engine.has_removal_conflict());
        }
        assert_eq!(
            e[0].mesh_secret()?.as_bytes(),
            e[1].mesh_secret()?.as_bytes()
        );
        let _ = (by_a, by_b);
        Ok(())
    }

    #[test]
    fn a_second_rotation_record_on_one_parent_is_refused() -> Result<()> {
        let (mut e, ids) = mesh(&["a", "b", "t"])?;
        let (a_id, t_id) = (e[0].self_id()?, device_bytes(&ids[2])?);
        let checkpoint = e[0].ledger.checkpoint().clone();
        // A genuine record of this device for the next epoch on this parent, left in storage by
        // an older state (it extends a secret the chain no longer names, so it is not adopted).
        let stored = RemovalRecord::sign(
            &e[0].signing_key()?,
            RemovalDraft {
                kind: KIND_REMOVE,
                target: t_id,
                epoch: checkpoint.epoch + 1,
                prev_hash: secret_hash(&[9; 32]),
                new_hash: secret_hash(&[8; 32]),
                prev_chain_hash: checkpoint.chain_hash,
                surviving: vec![a_id],
                at_ms: TEST_NOW,
            },
        )?;
        let stored_id = stored.id()?;
        let admissions: Vec<AdmissionRecord> = e[0].ledger.admissions().cloned().collect();
        e[0].ledger = Ledger::restore(a_id, checkpoint, Vec::new(), admissions, vec![stored]);
        assert_eq!(e[0].ledger.tip(), 0);
        assert!(e[0].ledger.is_member(&t_id));
        assert!(
            e[0].ledger
                .removals()
                .any(|r| r.id().ok() == Some(stored_id))
        );
        // A second record on that parent would prove this device equivocated, so it is refused
        // and nothing is signed.
        let refused = e[0].remove_device(&ids[2], &ids[0], TEST_NOW).err();
        assert!(
            matches!(refused, Some(CoreError::Invalid(ref why)) if why.contains("already signed")),
            "{refused:?}"
        );
        assert_eq!(e[0].ledger.tip(), 0);
        Ok(())
    }

    #[test]
    fn a_secret_that_never_arrived_does_not_hide_later_ones() -> Result<()> {
        let (mut e, ids) = mesh(&["a", "b", "c", "x", "y"])?;
        // A removes X, and goes away after its records reach B and C, but not its secret.
        let (_, r1) = e[0].remove_device(&ids[3], &ids[0], TEST_NOW)?;
        for i in [1, 2] {
            e[i].merge_ledger(&[], std::slice::from_ref(&r1))?;
            assert_eq!(e[i].ledger_epoch(), 1);
            assert_eq!(e[i].mesh_epoch(), 0);
        }
        // B removes Y on top of it: its secret still reaches C.
        let (_, r2) = e[1].remove_device(&ids[4], &ids[1], TEST_NOW)?;
        assert_eq!(r2.epoch, 2);
        let steps = e[1].rotation_chain();
        assert_eq!(steps.iter().map(|s| s.epoch).collect::<Vec<_>>(), vec![2]);
        e[2].merge_ledger(&[], std::slice::from_ref(&r2))?;
        assert!(e[2].adopt_rotation(&steps)?);
        assert_eq!(e[2].secret_at(2), e[1].secret_at(2));
        assert!(e[2].spool_upload_allowed());
        // B's notice goes to the newest mailbox it holds (epoch 0) and carries both records.
        let notices = e[1].due_spool_notices(now_ms() / 1000 + 1)?;
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].mailbox_epoch, 0);
        assert_eq!(notices[0].removals, vec![r1, r2]);
        Ok(())
    }

    /// Removal records signed by this device, newest first.
    fn signed_by(engine: &mut Engine) -> Result<Vec<RemovalRecord>> {
        let own = engine.self_id()?;
        Ok(engine
            .removal_records()
            .into_iter()
            .filter(|r| r.signer == own)
            .collect())
    }

    #[test]
    fn a_rejudged_epoch_never_launders_a_removed_devices_later_removal() -> Result<()> {
        // Stale S sees X remove A and then B; A's removal of X for the same epoch arrives last.
        let (mut e, ids) = mesh(&["s", "x", "a", "b"])?;
        let (_, x_a) = e[1].remove_device(&ids[2], &ids[1], TEST_NOW)?;
        let (_, x_b) = e[1].remove_device(&ids[3], &ids[1], TEST_NOW)?;
        let (_, a_x) = e[2].remove_device(&ids[1], &ids[2], TEST_NOW)?;
        e[0].merge_ledger(&[], &[x_a, x_b])?;
        assert!(e[0].is_revoked(&ids[3]));
        e[0].merge_ledger(&[], &[a_x])?;
        // Epoch 1 is a mutual removal; X's removal of B went with it and nobody signs it again.
        assert!(e[0].is_revoked(&ids[1]) && e[0].is_revoked(&ids[2]));
        assert!(e[0].is_device(&ids[3]) && !e[0].is_revoked(&ids[3]));
        let b = device_bytes(&ids[3])?;
        assert!(
            signed_by(&mut e[0])?
                .iter()
                .all(|r| !r.is_remove() || r.target != b),
            "S must not remove B on X's behalf"
        );
        Ok(())
    }

    #[test]
    fn a_stale_member_never_signs_a_removed_devices_removal() -> Result<()> {
        // B removes U and then A; A's removal of B for epoch 1 competes there.
        let (mut e, ids) = mesh(&["c", "a", "b", "u"])?;
        let (_, b_u) = e[2].remove_device(&ids[3], &ids[2], TEST_NOW)?;
        let (_, b_a) = e[2].remove_device(&ids[1], &ids[2], TEST_NOW)?;
        let (_, a_b) = e[1].remove_device(&ids[2], &ids[1], TEST_NOW)?;
        // When A's answer arrives before B's second step, A wins epoch 1 and B's later removal
        // of A never counts.
        e[0].merge_ledger(&[], &[b_u.clone(), a_b.clone()])?;
        e[0].merge_ledger(&[], std::slice::from_ref(&b_a))?;
        assert!(e[0].is_device(&ids[1]) && e[0].is_revoked(&ids[2]));
        // And C never signs a removal of anyone on B's behalf.
        assert!(signed_by(&mut e[0])?.iter().all(|r| !r.is_remove()));
        Ok(())
    }

    #[test]
    fn a_hidden_sybils_undone_removal_is_never_revived() -> Result<()> {
        // T admits Q, which only B hears of; Q's id sorts above P's, so P's record wins.
        let (mut e, ids) = mesh(&["b", "p", "x", "h", "t"])?;
        let (mut q, q_id) = loop {
            let mut q = Engine::in_memory("q")?;
            let q_id = hex_id(&mut q)?;
            if q_id > ids[1] {
                break (q, q_id);
            }
        };
        e[4].admit(&q_id, "q", TEST_NOW)?;
        let grant = e[4].pairing_grant(Some(&q_id))?;
        q.join_mesh(&grant, &ids[4], "t", TEST_NOW)?;
        let (admissions, removals) = e[4].ledger_export();
        e[0].merge_ledger(&admissions, &removals)?;
        let (_, q_h) = q.remove_device(&ids[3], &q_id, TEST_NOW)?;
        e[0].merge_ledger(&[], std::slice::from_ref(&q_h))?;
        assert!(e[0].is_revoked(&ids[3]));
        // P removes X without knowing Q: P's record wins and leaves Q out.
        let (_, p_x) = e[1].remove_device(&ids[2], &ids[1], TEST_NOW)?;
        e[0].merge_ledger(&[], std::slice::from_ref(&p_x))?;
        assert_eq!(e[0].ledger.record_at(1).map(|r| r.signer), Some(p_x.signer));
        assert!(!e[0].is_device(&q_id));
        // Q's removal of H is not signed again by anyone: H stays.
        assert!(e[0].is_device(&ids[3]) && !e[0].is_revoked(&ids[3]));
        assert!(signed_by(&mut e[0])?.is_empty());
        Ok(())
    }

    #[test]
    fn a_record_that_lost_its_epoch_is_never_revived() -> Result<()> {
        let (mut e, ids) = mesh(&["p", "h", "q", "x"])?;
        // Of P and Q, the higher id signs a removal of H that loses to the lower one's.
        let (low, high) = if ids[0] < ids[2] { (0, 2) } else { (2, 0) };
        let (_, losing) = e[high].remove_device(&ids[1], &ids[high], TEST_NOW)?;
        let (_, winning) = e[low].remove_device(&ids[3], &ids[low], TEST_NOW)?;
        e[1].merge_ledger(&[], &[losing.clone(), winning.clone()])?;
        assert_eq!(
            e[1].ledger.record_at(1).map(|r| r.signer),
            Some(winning.signer)
        );
        // The loser is then removed for good: its losing record stays dead, H stays.
        e[low].merge_ledger(&[], std::slice::from_ref(&losing))?;
        let high_id = ids[high].clone();
        let low_id = ids[low].clone();
        let (_, removal) = e[low].remove_device(&high_id, &low_id, TEST_NOW)?;
        e[1].merge_ledger(&[], std::slice::from_ref(&removal))?;
        assert!(e[1].is_revoked(&high_id));
        assert!(e[1].is_device(&ids[1]) && e[low].is_device(&ids[1]));
        Ok(())
    }

    #[test]
    fn a_joiner_refuses_a_grant_without_the_current_secret() -> Result<()> {
        let (mut e, ids) = mesh(&["a", "t"])?;
        e[0].remove_device(&ids[1], &ids[0], TEST_NOW)?;
        let mut j = Engine::in_memory("j")?;
        let j_id = hex_id(&mut j)?;
        e[0].admit(&j_id, "j", TEST_NOW)?;
        let mut grant = e[0].pairing_grant(Some(&j_id))?;
        assert_eq!(
            grant.admissions.first().map(|a| hex::encode(a.device)),
            Some(j_id.clone())
        );
        // Only the stale epoch-0 secret: refused, and nothing changes.
        grant.secrets.retain(|(epoch, _)| *epoch == 0);
        assert!(j.join_mesh(&grant, &ids[0], "a", TEST_NOW).is_err());
        assert!(!j.is_paired());
        Ok(())
    }

    #[test]
    fn a_device_removed_after_its_own_removal_keeps_both_across_a_restart() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut e, ids) = mesh(&["a", "b", "c"])?;
        let mut d = Engine::open(dir.path(), "d")?;
        let d_id = hex_id(&mut d)?;
        e[0].admit(&d_id, "d", TEST_NOW)?;
        let grant = e[0].pairing_grant(Some(&d_id))?;
        d.join_mesh(&grant, &ids[0], "a", TEST_NOW)?;
        exchange(&mut e, 0, 2)?;
        // A removes B; C removes A; D gets both, with their secrets.
        e[0].remove_device(&ids[1], &ids[0], TEST_NOW)?;
        exchange(&mut e, 0, 2)?;
        e[2].remove_device(&ids[0], &ids[2], TEST_NOW)?;
        let (admissions, removals) = e[2].ledger_export();
        d.merge_ledger(&admissions, &removals)?;
        assert!(d.adopt_rotation(&e[2].rotation_chain())?);
        let secret = *d.mesh_secret()?.as_bytes();
        assert_eq!(d.mesh_epoch(), 2);
        for _ in 0..2 {
            d.merge_ledger(&[], &[])?;
        }
        drop(d);
        let mut d = Engine::open(dir.path(), "d")?;
        assert_eq!(d.ledger_epoch(), 2);
        assert_eq!(d.mesh_epoch(), 2);
        assert_eq!(*d.mesh_secret()?.as_bytes(), secret);
        assert!(d.is_revoked(&ids[0]) && d.is_revoked(&ids[1]));
        assert!(d.secret_at(1).is_some());
        Ok(())
    }

    #[test]
    fn a_device_out_of_a_mutual_removal_shares_nothing_more() -> Result<()> {
        let (mut e, ids) = mesh(&["a", "b", "t"])?;
        e[0].remove_device(&ids[2], &ids[0], TEST_NOW)?;
        assert!(e[0].spool_upload_allowed());
        let (_, by_t) = e[2].remove_device(&ids[0], &ids[2], TEST_NOW)?;
        e[0].merge_ledger(&[], &[by_t])?;
        let a = &mut e[0];
        assert!(a.is_stopped());
        assert!(a.has_removal_conflict(), "the person is told");
        assert!(!a.spool_upload_allowed());
        assert!(a.remove_device(&ids[1], &ids[0], TEST_NOW).is_err());
        Ok(())
    }

    #[test]
    fn an_equivocator_kept_by_the_winner_never_gets_the_next_secret() -> Result<()> {
        let (mut e, ids) = mesh(&["a", "b", "c", "x"])?;
        // A removes B keeping X, and X gets A's secret.
        let (_, a_b) = e[0].remove_device(&ids[1], &ids[0], TEST_NOW)?;
        exchange(&mut e, 0, 3)?;
        assert_eq!(e[3].mesh_epoch(), 1);
        // X then signs two removals for that epoch.
        let x_key = e[3].signing_key()?;
        let base = e[2].ledger.clone();
        let sign = |target: &str, secret: u8| -> Result<RemovalRecord> {
            let target = device_bytes(target)?;
            Ok(RemovalRecord::sign(
                &x_key,
                RemovalDraft {
                    kind: KIND_REMOVE,
                    target,
                    epoch: 1,
                    prev_hash: base.tip_secret_hash(),
                    new_hash: secret_hash(&[secret; 32]),
                    prev_chain_hash: base.tip_chain_hash(),
                    surviving: base
                        .members()
                        .iter()
                        .copied()
                        .filter(|m| *m != target)
                        .collect(),
                    at_ms: TEST_NOW,
                },
            )?)
        };
        let (x1, x2) = (sign(&ids[2], 1)?, sign(&ids[0], 2)?);
        for i in [0, 2] {
            e[i].merge_ledger(&[], &[a_b.clone(), x1.clone(), x2.clone()])?;
            assert!(e[i].ledger.tip_is_contest() || e[i].ledger_epoch() == 2);
            assert!(e[i].is_revoked(&ids[3]) && e[i].is_revoked(&ids[1]));
        }
        exchange(&mut e, 0, 2)?;
        // The lowest survivor rotated; both survivors share the new secret, X does not.
        assert_eq!(e[0].ledger_epoch(), 2);
        assert_eq!(e[0].mesh_epoch(), 2);
        assert_eq!(e[0].secret_at(2), e[2].secret_at(2));
        assert!(
            e[0].secret_at(1).is_none(),
            "A's own secret for epoch 1 is dropped"
        );
        assert!(!e[0].is_device(&ids[3]));
        assert_eq!(e[3].secret_at(2), None);
        // The proof of equivocation travels with a pairing grant and a spool notice.
        let mut j = Engine::in_memory("j")?;
        let j_id = hex_id(&mut j)?;
        e[0].admit(&j_id, "j", TEST_NOW)?;
        let grant = e[0].pairing_grant(Some(&j_id))?;
        assert!(grant.removals.contains(&x1) && grant.removals.contains(&x2));
        let lowest = if e[0].ledger.record_at(2).map(|r| r.signer) == Some(e[0].self_id()?) {
            0
        } else {
            2
        };
        let notices = e[lowest].due_spool_notices(now_ms() / 1000 + 1)?;
        assert!(
            notices
                .iter()
                .any(|n| n.removals.contains(&x1) && n.removals.contains(&x2))
        );
        Ok(())
    }

    #[test]
    fn a_long_chain_catches_up_in_one_exchange() -> Result<()> {
        let (mut e, ids) = mesh(&["a", "b"])?;
        for i in 0..scrip_proto::frames::MAX_ROTATION_STEPS {
            let mut extra = Engine::in_memory("extra")?;
            let extra_id = hex_id(&mut extra)?;
            e[0].admit(&extra_id, &format!("old {i}"), TEST_NOW)?;
            e[0].remove_device(&extra_id, &ids[0], TEST_NOW)?;
        }
        assert_eq!(e[0].mesh_epoch(), 64);
        assert_eq!(e[0].rotation_chain().len(), 64);
        exchange(&mut e, 0, 1)?;
        assert_eq!(e[1].mesh_epoch(), 64);
        assert_eq!(
            e[1].mesh_secret()?.as_bytes(),
            e[0].mesh_secret()?.as_bytes()
        );
        Ok(())
    }

    #[test]
    fn a_database_from_before_signed_membership_snapshots_its_devices_once() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (x, y) = (device_id(0x11), device_id(0x22));
        let own = {
            let mut engine = Engine::open(dir.path(), "laptop")?;
            let own = hex_id(&mut engine)?;
            engine.register_self(&own, "laptop", TEST_NOW)?;
            engine.add_device(&x, "phone", TEST_NOW)?;
            engine.add_device(&y, "tablet", TEST_NOW)?;
            engine.add_device(&hex::encode([0u8; 32]), "nobody", TEST_NOW)?;
            engine.mark_paired()?;
            own
        };
        {
            // Roll the database back to the last released layout: no ledger at all.
            let conn = rusqlite::Connection::open(dir.path().join(DB_FILE))?;
            conn.execute_batch(
                "DROP TABLE admissions; DROP TABLE removals; DROP TABLE legacy_members;
                 DROP TABLE spool_notices;
                 DELETE FROM meta WHERE key IN ('ledger_checkpoint', 'ledger_chain');
                 PRAGMA user_version = 5;",
            )?;
        }
        let mut engine = Engine::open(dir.path(), "laptop")?;
        for id in [&own, &x, &y] {
            assert!(engine.is_device(id), "{id}");
        }
        assert_eq!(engine.db.legacy_members()?.len(), 3);
        // Later CRDT entries never extend the snapshot or the membership.
        let late = device_id(0x33);
        engine.add_device(&late, "late", TEST_NOW)?;
        drop(engine);
        let mut engine = Engine::open(dir.path(), "laptop")?;
        assert!(!engine.is_device(&late));
        assert_eq!(engine.db.legacy_members()?.len(), 3);
        // This device attested the others with signed admissions, so a peer can check them.
        let (admissions, _) = engine.ledger_export();
        assert_eq!(admissions.len(), 3);
        assert!(engine.is_device(&own));
        let _ = hex_id(&mut engine)?;
        Ok(())
    }

    #[test]
    fn a_leave_flag_survives_a_reopen_and_reset_clears_it() -> Result<()> {
        let dir = tempfile::tempdir()?;
        {
            let mut engine = Engine::open(dir.path(), "phone")?;
            engine.mark_leaving()?;
            assert!(engine.is_leaving());
        }
        let mut engine = Engine::open(dir.path(), "phone")?;
        assert!(
            engine.is_leaving(),
            "the leave is resumed on the next start"
        );
        let before = hex_id(&mut engine)?;
        engine.reset_to_unpaired()?;
        assert!(!engine.is_leaving());
        assert_ne!(hex_id(&mut engine)?, before, "a reset gives a new identity");
        drop(engine);
        let reopened = Engine::open(dir.path(), "phone")?;
        assert!(!reopened.is_leaving());
        assert!(!reopened.is_paired());
        Ok(())
    }

    #[test]
    fn a_pending_spool_notice_survives_a_restart() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (record_id, secret) = {
            let mut a = Engine::open(dir.path(), "a")?;
            let a_id = hex_id(&mut a)?;
            let mut t = Engine::in_memory("t")?;
            let t_id = hex_id(&mut t)?;
            a.admit(&t_id, "t", TEST_NOW)?;
            let secret = *a.mesh_secret()?.as_bytes();
            let (_, record) = a.remove_device(&t_id, &a_id, TEST_NOW)?;
            (hex::encode(record.id()?), secret)
        };
        let mut a = Engine::open(dir.path(), "a")?;
        let now = now_ms() / 1000;
        let due = a.due_spool_notices(now)?;
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].record_id, record_id);
        assert_eq!(due[0].secret, secret);
        // A failed attempt is retried soon; a delivered one is repeated until it expires.
        a.spool_notice_done(&record_id, false, now)?;
        assert!(a.due_spool_notices(now)?.is_empty());
        assert_eq!(a.due_spool_notices(now + SPOOL_NOTICE_RETRY_SECS)?.len(), 1);
        a.spool_notice_done(&record_id, true, now)?;
        assert!(
            a.due_spool_notices(now + SPOOL_NOTICE_RETRY_SECS)?
                .is_empty()
        );
        assert_eq!(
            a.due_spool_notices(now + SPOOL_NOTICE_REPEAT_SECS)?.len(),
            1
        );
        assert!(
            a.due_spool_notices(now + SPOOL_NOTICE_TTL_SECS + 1)?
                .is_empty()
        );
        Ok(())
    }

    #[test]
    fn a_notice_carries_a_multi_hop_admission_chain() -> Result<()> {
        // B admits C and C admits D, so D's admission rests on C's, which rests on B's. A
        // removal that keeps only D must carry every link, or a reader that never saw them
        // cannot validate the surviving set at all.
        let (mut e, mut ids) = mesh(&["a", "b"])?;
        let mut c = Engine::in_memory("c")?;
        let c_id = hex_id(&mut c)?;
        e[1].admit(&c_id, "c", TEST_NOW)?;
        let grant = e[1].pairing_grant(Some(&c_id))?;
        c.join_mesh(&grant, &ids[1], "b", TEST_NOW)?;
        let mut d = Engine::in_memory("d")?;
        let d_id = hex_id(&mut d)?;
        c.admit(&d_id, "d", TEST_NOW)?;
        let grant = c.pairing_grant(Some(&d_id))?;
        d.join_mesh(&grant, &c_id, "c", TEST_NOW)?;
        e.push(c);
        e.push(d);
        ids.push(c_id.clone());
        ids.push(d_id.clone());
        exchange(&mut e, 0, 2)?;
        exchange(&mut e, 0, 3)?;
        exchange(&mut e, 0, 1)?;
        let (a_id, b_id, c_bytes, d_bytes) = (
            e[0].self_id()?,
            device_bytes(&ids[1])?,
            device_bytes(&c_id)?,
            device_bytes(&d_id)?,
        );
        assert!(e[0].ledger.is_member(&d_bytes) && e[0].ledger.is_member(&c_bytes));
        // A removes B and keeps only itself and D (C is left out without being named).
        let record = RemovalRecord::sign(
            &e[0].signing_key()?,
            RemovalDraft {
                kind: KIND_REMOVE,
                target: b_id,
                epoch: e[0].ledger.tip() + 1,
                prev_hash: e[0].ledger.tip_secret_hash(),
                new_hash: secret_hash(&[7; 32]),
                prev_chain_hash: e[0].ledger.tip_chain_hash(),
                surviving: vec![a_id, d_bytes],
                at_ms: TEST_NOW,
            },
        )?;
        e[0].merge_ledger(&[], std::slice::from_ref(&record))?;
        assert_eq!(e[0].ledger_epoch(), 1);
        let (removals, admissions) = e[0].notice_contents(record, 0);
        let devices: BTreeSet<DeviceId> = admissions.iter().map(|a| a.device).collect();
        assert!(
            devices.contains(&d_bytes) && devices.contains(&c_bytes),
            "the notice must carry D's admission and C's, which D's rests on"
        );
        // A reader at the same checkpoint replays the notice alone and reaches the same members.
        let mut reader = Ledger::restore(
            a_id,
            e[0].ledger.checkpoint().clone(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
        );
        reader.merge(&admissions, &removals);
        assert_eq!(reader.tip(), 1);
        assert_eq!(reader.members(), e[0].ledger.members());
        assert!(reader.is_member(&d_bytes));
        Ok(())
    }

    #[test]
    fn a_notice_filters_referenced_admissions_before_truncating() -> Result<()> {
        let (mut e, ids) = mesh(&["a", "b"])?;
        let (a_key, b_key) = (e[0].signing_key()?, e[1].signing_key()?);
        let (a_id, b_id) = (e[0].self_id()?, device_bytes(&ids[1])?);
        let fillers: Vec<DeviceId> = (0u8..55)
            .map(|i| {
                ed25519_dalek::SigningKey::from_bytes(&[10 + i; 32])
                    .verifying_key()
                    .to_bytes()
            })
            .collect();
        let epoch0_fillers: Vec<AdmissionRecord> = fillers
            .iter()
            .map(|id| {
                Ok(AdmissionRecord::sign(
                    &a_key,
                    *id,
                    0,
                    e[0].ledger.tip_secret_hash(),
                    e[0].ledger.tip_chain_hash(),
                    TEST_NOW,
                )?)
            })
            .collect::<Result<_>>()?;
        e[0].merge_ledger(&epoch0_fillers, &[])?;

        for epoch in 1u64..=5 {
            let tag = epoch.to_le_bytes()[0];
            let z_id = ed25519_dalek::SigningKey::from_bytes(&[100 + tag; 32])
                .verifying_key()
                .to_bytes();
            let admit_z = AdmissionRecord::sign(
                &a_key,
                z_id,
                epoch - 1,
                e[0].ledger.tip_secret_hash(),
                e[0].ledger.tip_chain_hash(),
                TEST_NOW,
            )?;
            e[0].merge_ledger(&[admit_z], &[])?;
            let mut surviving = vec![a_id, b_id];
            surviving.extend_from_slice(&fillers);
            let remove_z = RemovalRecord::sign(
                &a_key,
                RemovalDraft {
                    kind: KIND_REMOVE,
                    target: z_id,
                    epoch,
                    prev_hash: e[0].ledger.tip_secret_hash(),
                    new_hash: secret_hash(&[tag; 32]),
                    prev_chain_hash: e[0].ledger.tip_chain_hash(),
                    surviving,
                    at_ms: TEST_NOW,
                },
            )?;
            e[0].merge_ledger(&[], std::slice::from_ref(&remove_z))?;
            assert_eq!(e[0].ledger_epoch(), epoch);

            let extra: Vec<AdmissionRecord> = fillers
                .iter()
                .map(|id| {
                    Ok(AdmissionRecord::sign(
                        &a_key,
                        *id,
                        epoch,
                        e[0].ledger.tip_secret_hash(),
                        e[0].ledger.tip_chain_hash(),
                        TEST_NOW,
                    )?)
                })
                .collect::<Result<_>>()?;
            e[0].merge_ledger(&extra, &[])?;
        }

        // Snapshot before C and D exist: the reader has caught up to epoch 5 without them.
        let mut reader = e[0].ledger.clone();
        let c_key = ed25519_dalek::SigningKey::from_bytes(&[200; 32]);
        let d_key = ed25519_dalek::SigningKey::from_bytes(&[201; 32]);
        let c_bytes = c_key.verifying_key().to_bytes();
        let d_bytes = d_key.verifying_key().to_bytes();
        let admit_c = AdmissionRecord::sign(
            &b_key,
            c_bytes,
            5,
            e[0].ledger.tip_secret_hash(),
            e[0].ledger.tip_chain_hash(),
            TEST_NOW,
        )?;
        let admit_d = AdmissionRecord::sign(
            &c_key,
            d_bytes,
            5,
            e[0].ledger.tip_secret_hash(),
            e[0].ledger.tip_chain_hash(),
            TEST_NOW,
        )?;
        e[0].merge_ledger(&[admit_c, admit_d], &[])?;
        assert!(e[0].ledger.is_member(&c_bytes) && e[0].ledger.is_member(&d_bytes));

        // A removes B at epoch 6 keeping only itself and D (leaving C out), then A's filler
        // members retain 7 * 55 = 385 > MAX_ADMISSION_RECORDS stored admissions so an unfiltered
        // ledger export drops non-member C under the frame cap.
        let record = RemovalRecord::sign(
            &a_key,
            RemovalDraft {
                kind: KIND_REMOVE,
                target: b_id,
                epoch: 6,
                prev_hash: e[0].ledger.tip_secret_hash(),
                new_hash: secret_hash(&[7; 32]),
                prev_chain_hash: e[0].ledger.tip_chain_hash(),
                surviving: vec![a_id, d_bytes],
                at_ms: TEST_NOW,
            },
        )?;
        e[0].merge_ledger(&[], std::slice::from_ref(&record))?;
        assert_eq!(e[0].ledger_epoch(), 6);
        let epoch6_fillers: Vec<AdmissionRecord> = fillers
            .iter()
            .map(|id| {
                Ok(AdmissionRecord::sign(
                    &a_key,
                    *id,
                    6,
                    e[0].ledger.tip_secret_hash(),
                    e[0].ledger.tip_chain_hash(),
                    TEST_NOW,
                )?)
            })
            .collect::<Result<_>>()?;
        e[0].merge_ledger(&epoch6_fillers, &[])?;
        assert!(
            e[0].ledger
                .needed_admissions(None)
                .iter()
                .all(|a| a.device != c_bytes)
        );

        let (removals, admissions) = e[0].notice_contents(record, 5);
        assert!(admissions.len() <= scrip_proto::admission::MAX_ADMISSION_RECORDS);
        let devices: BTreeSet<DeviceId> = admissions.iter().map(|a| a.device).collect();
        assert!(devices.contains(&c_bytes) && devices.contains(&d_bytes));

        reader.merge(&admissions, &removals);
        assert_eq!(reader.tip(), 6);
        assert!(reader.is_member(&d_bytes));
        assert!(!reader.is_member(&b_id));
        Ok(())
    }

    #[test]
    fn records_that_arrive_before_any_device_entry_still_count() -> Result<()> {
        let (mut e, ids) = mesh(&["a", "b", "t"])?;
        let mut j = Engine::in_memory("j")?;
        let j_id = hex_id(&mut j)?;
        e[0].admit(&j_id, "j", TEST_NOW)?;
        e[0].remove_device(&ids[2], &ids[0], TEST_NOW)?;
        // B gets the signed records alone, before any CRDT update (so no device entry for J).
        let (admissions, removals) = e[0].ledger_export();
        e[1].merge_ledger(&admissions, &removals)?;
        assert!(e[1].doc.devices().iter().all(|d| d.node_id != j_id));
        assert!(e[1].is_device(&j_id));
        assert!(e[1].is_revoked(&ids[2]));
        // The device entries arriving later change nothing about membership.
        let (a, rest) = e.split_at_mut(1);
        crdt(&a[0], &mut rest[0])?;
        assert!(rest[0].is_device(&j_id) && rest[0].is_revoked(&ids[2]));
        assert!(
            rest[0]
                .devices()
                .iter()
                .any(|d| d.node_id == j_id && d.name == "j")
        );
        Ok(())
    }

    #[test]
    fn a_removed_device_cannot_be_admitted_again() -> Result<()> {
        let (mut e, ids) = mesh(&["a", "t"])?;
        e[0].remove_device(&ids[1], &ids[0], TEST_NOW)?;
        assert!(e[0].admit(&ids[1], "t", TEST_NOW).is_err());
        assert!(!e[0].is_device(&ids[1]));
        Ok(())
    }

    #[test]
    fn resetting_wipes_every_local_secret_item_and_tombstone() -> Result<()> {
        let (mut e, ids) = mesh(&["laptop", "tablet"])?;
        let engine = &mut e[0];
        engine.remove_device(&ids[1], &ids[0], TEST_NOW)?;
        text_item(engine, "gone")?;
        engine.set_scratchpad("gone too")?;
        assert!(engine.is_paired());
        let old_secret = *engine.mesh_secret()?.as_bytes();

        engine.reset_to_unpaired()?;
        assert!(!engine.is_paired());
        assert_eq!(engine.devices().len(), 1, "only the new identity");
        assert_eq!(engine.visible_count(TEST_NOW)?, 0);
        assert_eq!(engine.scratchpad(), "");
        assert!(engine.revoked_ids().is_empty());
        assert_eq!(engine.mesh_epoch(), 0);
        assert_ne!(*engine.mesh_secret()?.as_bytes(), old_secret);
        assert!(engine.due_spool_notices(i64::MAX / 2)?.is_empty());
        Ok(())
    }

    #[test]
    fn clipboard_watching_is_off_by_default_and_stays_local() -> Result<()> {
        let mut engine = Engine::in_memory("laptop")?;
        assert!(!engine.clipboard_watch()?);
        engine.set_clipboard_watch(true)?;
        assert!(engine.clipboard_watch()?);
        // The setting lives in this device's meta table, not the replicated document.
        assert!(
            engine
                .spool_outbox(TEST_TARGET, TEST_NOW, false, usize::MAX)?
                .updates
                .is_empty()
        );
        engine.set_clipboard_watch(false)?;
        assert!(!engine.clipboard_watch()?);
        // Arrival notifications are on until this device turns them off, and stay local too.
        assert!(engine.clipboard_notify()?);
        engine.set_clipboard_notify(false)?;
        assert!(!engine.clipboard_notify()?);
        assert!(
            engine
                .spool_outbox(TEST_TARGET, TEST_NOW, false, usize::MAX)?
                .updates
                .is_empty()
        );
        engine.set_clipboard_notify(true)?;
        assert!(engine.clipboard_notify()?);
        // The last clip put on the clipboard from another device is remembered locally too.
        assert_eq!(engine.clipboard_pasted()?, None);
        engine.set_clipboard_pasted(Some("item-1"))?;
        assert_eq!(engine.clipboard_pasted()?.as_deref(), Some("item-1"));
        engine.set_clipboard_pasted(None)?;
        assert_eq!(engine.clipboard_pasted()?, None);
        Ok(())
    }
}
