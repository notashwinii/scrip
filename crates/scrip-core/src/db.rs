//! Local SQLite store: the persisted CRDT snapshot, the local-only content table, and a
//! materialized feed view.
//!
//! The connection runs in exclusive locking mode, so only one engine (on Linux, `scripd`) can
//! own a data directory. `secure_delete` overwrites freed pages, and burns (and every open)
//! truncate the WAL, so burned content does not linger on disk.

use std::collections::HashSet;
use std::path::Path;

use rusqlite::{Connection, ErrorCode, OptionalExtension, params};

use crate::CoreError;
use crate::error::Result;
use crate::model::{
    ContentRecord, DEFAULT_TTL_MS, Item, ItemContent, ItemKind, ItemStatus, MAX_CLOCK_SKEW_MS,
};

const SCHEMA_VERSION: i64 = 8;
/// Longest search string accepted; longer queries are truncated.
pub const MAX_QUERY_LEN: usize = 256;

/// v2 → v3: first-sight pins of each item's immutable fields.
const MIGRATION_3: &str = "
CREATE TABLE item_pins (
    item_id        TEXT PRIMARY KEY,
    kind           TEXT NOT NULL CHECK (kind IN ('text', 'link', 'file')),
    content_commit TEXT NOT NULL,
    created_at_ms  INTEGER NOT NULL
) STRICT;
";

/// v3 → v4: Blind Spool bookkeeping.
const MIGRATION_4: &str = "
-- Spool envelopes this device has processed or uploaded, kept until a replay would be stale.
CREATE TABLE spool_seen (
    envelope_id TEXT PRIMARY KEY CHECK (length(envelope_id) = 64),
    until_secs  INTEGER NOT NULL
) STRICT;

-- What this device has already uploaded to its current spool target.
CREATE TABLE spool_sent (
    item_id TEXT NOT NULL,
    what    TEXT NOT NULL CHECK (what IN ('burn', 'content', 'blob', 'item')),
    PRIMARY KEY (item_id, what)
) STRICT;
";

/// v4 → v5: CRDT updates appended since the last full snapshot. A reader replays them on top
/// of the snapshot, so an ordinary write no longer exports and rewrites the whole document.
const MIGRATION_5: &str = "
CREATE TABLE doc_updates (
    seq   INTEGER PRIMARY KEY AUTOINCREMENT,
    bytes BLOB NOT NULL
) STRICT;
";

/// v5 → v8: the membership ledger. Signed admission and removal records (append-only), the
/// one-time snapshot of the devices a database from before signed membership listed, and
/// old-epoch spool notices still to be delivered. Tables from unreleased layouts (`revoked`,
/// the first `removals`) are replaced.
const MIGRATION_8: &str = "
DROP TABLE IF EXISTS revoked;
DROP TABLE IF EXISTS removals;
CREATE TABLE removals (
    record_id TEXT PRIMARY KEY CHECK (length(record_id) = 64),
    epoch     INTEGER NOT NULL,
    record    BLOB NOT NULL
) STRICT;
CREATE TABLE admissions (
    record_id TEXT PRIMARY KEY CHECK (length(record_id) = 64),
    epoch     INTEGER NOT NULL,
    record    BLOB NOT NULL
) STRICT;
CREATE TABLE legacy_members (
    node_id TEXT PRIMARY KEY CHECK (length(node_id) = 64)
) STRICT;
CREATE TABLE spool_notices (
    record_id     TEXT PRIMARY KEY CHECK (length(record_id) = 64),
    mailbox_epoch INTEGER NOT NULL,
    record        BLOB NOT NULL,
    next_try_secs INTEGER NOT NULL,
    expires_secs  INTEGER NOT NULL
) STRICT;
";

const MIGRATION_1: &str = "
CREATE TABLE meta (
    key   TEXT PRIMARY KEY,
    value BLOB NOT NULL
) STRICT;

-- Local-only item content, keyed by item id; `salt` opens the CRDT commitment.
CREATE TABLE content (
    item_id TEXT PRIMARY KEY,
    salt    TEXT NOT NULL CHECK (length(salt) = 64),
    body    TEXT NOT NULL
) STRICT;

-- Every item this device has ever seen burned. Never shrinks, whatever the CRDT says later.
CREATE TABLE burned (
    item_id TEXT PRIMARY KEY
) STRICT;

-- Items whose content this device garbage-collected; never fetched or accepted again.
CREATE TABLE purged (
    item_id TEXT PRIMARY KEY
) STRICT;

-- When this device first saw each item. Caps how far a remote clock can push an item up.
CREATE TABLE seen (
    id            TEXT PRIMARY KEY,
    first_seen_ms INTEGER NOT NULL
) STRICT;

CREATE TABLE items (
    id            TEXT PRIMARY KEY,
    kind          TEXT NOT NULL CHECK (kind IN ('text', 'link', 'file')),
    created_at_ms INTEGER NOT NULL,
    author        TEXT NOT NULL,
    status        TEXT NOT NULL CHECK (status IN ('active', 'burned')),
    pinned        INTEGER NOT NULL CHECK (pinned IN (0, 1)),
    expires_at_ms INTEGER NOT NULL,
    sort_ms       INTEGER NOT NULL,
    content       TEXT,
    search_text   TEXT
) STRICT;

CREATE INDEX items_feed ON items (pinned DESC, sort_ms DESC, id DESC) WHERE status = 'active';
";

const DOC_KEY: &str = "doc_snapshot";

/// One materialized feed row, without the content JSON (compare with a freshly computed item
/// to decide whether a remote change actually touched it).
pub(crate) struct ViewRow {
    pub kind: ItemKind,
    pub created_at_ms: i64,
    pub author: String,
    pub status: ItemStatus,
    pub pinned: bool,
    pub expires_at_ms: i64,
    pub sort_ms: i64,
}

/// Which ledger table a [`LedgerRow`] belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LedgerTable {
    Admissions,
    Removals,
}

/// One signed ledger record, as stored locally (append-only).
#[derive(Clone, Debug)]
pub struct LedgerRow {
    pub table: LedgerTable,
    pub record_id: String,
    pub epoch: i64,
    pub record: Vec<u8>,
}

/// One old-epoch spool notice still to be delivered (see [`Db::spool_notices`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NoticeRow {
    pub record_id: String,
    pub mailbox_epoch: i64,
    pub record: Vec<u8>,
    pub next_try_secs: i64,
    pub expires_secs: i64,
}

/// Changes to apply atomically with a snapshot save.
#[derive(Default)]
pub struct SaveSet<'a> {
    /// Feed rows to insert or update (only the touched items).
    pub view_upsert: &'a [Item],
    /// Item ids to remove from the feed view.
    pub view_remove: &'a [String],
    /// `(item_id, record)` pairs to store (first write wins).
    pub put_content: &'a [(String, ContentRecord)],
    /// Item ids whose content is destroyed.
    pub delete_content: &'a [String],
    /// Item ids to record as burned forever.
    pub burned: &'a [String],
    /// Item ids whose content was garbage-collected; recorded forever.
    pub purged: &'a [String],
    /// Signed ledger records to store (only ones the ledger accepted).
    pub ledger: &'a [LedgerRow],
    /// Old-epoch spool notices to queue.
    pub notices: &'a [NoticeRow],
    /// The snapshot of a database from before signed membership (written once).
    pub legacy_members: &'a [String],
    /// Empties the ledger tables first (this device is joining another mesh).
    pub reset_ledger: bool,
    /// The ledger's checkpoint epoch: records folded into it are deleted.
    pub ledger_floor: Option<i64>,
    /// First-sight pins to record: `(item_id, kind, content_commit, created_at_ms)`.
    pub pins: &'a [(String, ItemKind, String, i64)],
    /// Local-only `meta` values written in the same transaction (e.g. a newly adopted secret).
    pub meta: &'a [(&'a str, &'a [u8])],
    /// Recorded as the first-seen time of items new to this device.
    pub now_ms: i64,
}

pub struct Db {
    conn: Connection,
}

impl Db {
    pub fn open(path: &Path) -> Result<Self> {
        precreate_private(path)?;
        let mut wal = path.as_os_str().to_owned();
        wal.push("-wal");
        // A WAL left non-empty by a crash between a burn's commit and its scrub may still hold
        // burned content; flush it before doing anything else.
        let leftover_wal = std::fs::metadata(&wal).is_ok_and(|m| m.len() > 0);
        let db = Self::init(Connection::open(path)?)?;
        if leftover_wal {
            db.scrub()?;
        }
        Ok(db)
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        configure(&conn).map_err(|e| match e.sqlite_error_code() {
            Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked) => {
                CoreError::Invalid("data directory is already open in another process".into())
            }
            _ => e.into(),
        })?;
        let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if version > SCHEMA_VERSION {
            return Err(CoreError::Invalid(format!(
                "database schema v{version} is newer than this build (v{SCHEMA_VERSION})"
            )));
        }
        if version == 1 {
            return Err(CoreError::Invalid(
                "pre-release database layout (schema v1); remove the data directory".into(),
            ));
        }
        if version < 1 {
            let tx = conn.unchecked_transaction()?;
            tx.execute_batch(MIGRATION_1)?;
            tx.execute_batch(MIGRATION_3)?;
            tx.execute_batch(MIGRATION_4)?;
            tx.execute_batch(MIGRATION_5)?;
            tx.execute_batch(MIGRATION_8)?;
            tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            tx.commit()?;
        } else if version < SCHEMA_VERSION {
            let tx = conn.unchecked_transaction()?;
            if version == 2 {
                tx.execute_batch(MIGRATION_3)?;
            }
            if version < 4 {
                tx.execute_batch(MIGRATION_4)?;
            }
            if version < 5 {
                tx.execute_batch(MIGRATION_5)?;
            }
            tx.execute_batch(MIGRATION_8)?;
            tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            tx.commit()?;
        }
        Ok(Self { conn })
    }

    /// Reads a local-only value (identity keys, mesh secret) from `meta`.
    pub fn meta_get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        Ok(self
            .conn
            .query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
            .optional()?)
    }

    pub fn meta_put(&self, key: &str, value: &[u8]) -> Result<()> {
        self.conn.execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2) ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    // ---- spool bookkeeping -------------------------------------------------------------

    /// Envelope ids recorded as processed (or uploaded by this device) and not yet stale.
    pub fn spool_seen(&self, now_secs: i64) -> Result<HashSet<String>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT envelope_id FROM spool_seen WHERE until_secs >= ?1")?;
        let rows = stmt.query_map([now_secs], |r| r.get(0))?;
        rows.collect::<rusqlite::Result<_>>().map_err(Into::into)
    }

    /// Forgets processed envelopes whose replays would now be rejected as stale anyway.
    pub fn spool_prune_seen(&self, now_secs: i64) -> Result<usize> {
        Ok(self
            .conn
            .execute("DELETE FROM spool_seen WHERE until_secs < ?1", [now_secs])?)
    }

    /// Item ids already uploaded to the current spool target as `what`.
    pub fn spool_sent(&self, what: &str) -> Result<HashSet<String>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT item_id FROM spool_sent WHERE what = ?1")?;
        let rows = stmt.query_map([what], |r| r.get(0))?;
        rows.collect::<rusqlite::Result<_>>().map_err(Into::into)
    }

    /// Records, in one transaction, processed or uploaded envelopes, uploaded parts, and
    /// outbox `meta` values.
    pub fn spool_record(
        &mut self,
        seen: &[(String, i64)],
        sent: &[(String, &str)],
        meta: &[(&str, &[u8])],
    ) -> Result<()> {
        let tx = self.conn.transaction()?;
        for (id, until) in seen {
            tx.execute(
                "INSERT INTO spool_seen (envelope_id, until_secs) VALUES (?1, ?2)
                 ON CONFLICT (envelope_id) DO UPDATE SET until_secs = max(until_secs, excluded.until_secs)",
                params![id, until],
            )?;
        }
        for (item_id, what) in sent {
            tx.execute(
                "INSERT OR IGNORE INTO spool_sent (item_id, what) VALUES (?1, ?2)",
                params![item_id, what],
            )?;
        }
        for (key, value) in meta {
            tx.execute(
                "INSERT INTO meta (key, value) VALUES (?1, ?2)
                 ON CONFLICT (key) DO UPDATE SET value = excluded.value",
                params![key, value],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Starts the outbox afresh (a new spool target): forgets what was uploaded and the given
    /// `meta` keys, and sets `target_key` to `target`.
    pub fn spool_reset(&mut self, target_key: &str, target: &[u8], keys: &[&str]) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM spool_sent", [])?;
        for key in keys {
            tx.execute("DELETE FROM meta WHERE key = ?1", [key])?;
        }
        tx.execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2)
             ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            params![target_key, target],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Drops upload records of items that are gone from the document and were never burned.
    pub fn spool_prune_sent(&self, keep: &HashSet<String>) -> Result<usize> {
        let ids: Vec<String> = {
            let mut stmt = self
                .conn
                .prepare_cached("SELECT DISTINCT item_id FROM spool_sent")?;
            let rows = stmt.query_map([], |r| r.get(0))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        let mut removed = 0;
        for id in ids.iter().filter(|id| !keep.contains(*id)) {
            removed += self
                .conn
                .execute("DELETE FROM spool_sent WHERE item_id = ?1", [id])?;
        }
        Ok(removed)
    }

    /// Forgets every processed envelope (tests replay envelopes with this).
    #[doc(hidden)]
    pub fn spool_forget_seen_for_test(&self) -> Result<()> {
        self.conn.execute("DELETE FROM spool_seen", [])?;
        Ok(())
    }

    pub fn load_snapshot(&self) -> Result<Option<Vec<u8>>> {
        Ok(self
            .conn
            .query_row("SELECT value FROM meta WHERE key = ?1", [DOC_KEY], |r| {
                r.get(0)
            })
            .optional()?)
    }

    /// CRDT updates appended since the stored snapshot, oldest first.
    pub fn load_updates(&self) -> Result<Vec<Vec<u8>>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT bytes FROM doc_updates ORDER BY seq")?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        rows.collect::<rusqlite::Result<_>>().map_err(Into::into)
    }

    /// How many updates are waiting to be compacted into a snapshot.
    pub fn update_count(&self) -> Result<u32> {
        let count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM doc_updates", [], |r| r.get(0))?;
        Ok(u32::try_from(count).unwrap_or(u32::MAX))
    }

    pub fn content(&self, item_id: &str) -> Result<Option<ContentRecord>> {
        let row: Option<(String, String)> = self
            .conn
            .query_row(
                "SELECT salt, body FROM content WHERE item_id = ?1",
                [item_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        row.map(|(salt, body)| {
            let content =
                serde_json::from_str(&body).map_err(|e| CoreError::Invalid(e.to_string()))?;
            Ok(ContentRecord { salt, content })
        })
        .transpose()
    }

    /// Item ids that have stored content.
    pub fn content_ids(&self) -> Result<HashSet<String>> {
        let mut stmt = self.conn.prepare_cached("SELECT item_id FROM content")?;
        let ids = stmt
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(ids)
    }

    /// First-sight pins: item id → (kind, content commitment, creation time).
    pub fn item_pins(&self) -> Result<std::collections::HashMap<String, (ItemKind, String, i64)>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT item_id, kind, content_commit, created_at_ms FROM item_pins")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get(2)?,
                r.get(3)?,
            ))
        })?;
        let mut out = std::collections::HashMap::new();
        for row in rows {
            let (id, kind, commit, created) = row?;
            if let Some(kind) = ItemKind::parse(&kind) {
                out.insert(id, (kind, commit, created));
            }
        }
        Ok(out)
    }

    /// Records first-sight pins outside a snapshot save (used when opening a database that
    /// predates the pins table, so the one-time reconcile is not a full document write).
    pub fn save_pins(&mut self, pins: &[(String, ItemKind, String, i64)]) -> Result<()> {
        let tx = self.conn.transaction()?;
        for (item_id, kind, commit, created) in pins {
            tx.execute(
                "INSERT OR IGNORE INTO item_pins (item_id, kind, content_commit, created_at_ms)
                 VALUES (?1, ?2, ?3, ?4)",
                params![item_id, kind.as_str(), commit, created],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn purged_ids(&self) -> Result<HashSet<String>> {
        let mut stmt = self.conn.prepare_cached("SELECT item_id FROM purged")?;
        let ids = stmt
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(ids)
    }

    /// When this device first saw each item (see the `seen` table).
    pub fn first_seen(&self) -> Result<std::collections::HashMap<String, i64>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT id, first_seen_ms FROM seen")?;
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// When this device first saw one item, without loading the whole table.
    pub fn first_seen_of(&self, id: &str) -> Result<Option<i64>> {
        Ok(self
            .conn
            .query_row("SELECT first_seen_ms FROM seen WHERE id = ?1", [id], |r| {
                r.get(0)
            })
            .optional()?)
    }

    /// Every materialized feed row's metadata, without decoding its content.
    pub(crate) fn view_rows(&self) -> Result<std::collections::HashMap<String, ViewRow>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, kind, created_at_ms, author, status, pinned, expires_at_ms, sort_ms
             FROM items",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, bool>(5)?,
                r.get::<_, i64>(6)?,
                r.get::<_, i64>(7)?,
            ))
        })?;
        let mut out = std::collections::HashMap::new();
        for row in rows {
            let (id, kind, created_at_ms, author, status, pinned, expires_at_ms, sort_ms) = row?;
            let (Some(kind), Some(status)) = (ItemKind::parse(&kind), ItemStatus::parse(&status))
            else {
                continue;
            };
            out.insert(
                id,
                ViewRow {
                    kind,
                    created_at_ms,
                    author,
                    status,
                    pinned,
                    expires_at_ms,
                    sort_ms,
                },
            );
        }
        Ok(out)
    }

    /// How many items the feed shows at `now_ms`; the same predicate as [`Db::feed`].
    pub fn visible_count(&self, now_ms: i64) -> Result<usize> {
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM items
             WHERE status = 'active' AND (pinned = 1 OR expires_at_ms > ?1)",
            [now_ms],
            |r| r.get(0),
        )?;
        Ok(usize::try_from(count).unwrap_or(usize::MAX))
    }

    /// Ids of the items the feed shows at `now_ms`, in feed order and without any content.
    pub fn visible_ids(&self, now_ms: i64) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id FROM items
             WHERE status = 'active' AND (pinned = 1 OR expires_at_ms > ?1)
             ORDER BY pinned DESC, sort_ms DESC, id DESC",
        )?;
        let rows = stmt.query_map([now_ms], |r| r.get(0))?;
        rows.collect::<rusqlite::Result<_>>().map_err(Into::into)
    }

    /// Stored ledger records of one table, oldest epoch first.
    pub fn ledger_records(&self, table: LedgerTable) -> Result<Vec<Vec<u8>>> {
        let sql = match table {
            LedgerTable::Admissions => "SELECT record FROM admissions ORDER BY epoch, record_id",
            LedgerTable::Removals => "SELECT record FROM removals ORDER BY epoch, record_id",
        };
        let mut stmt = self.conn.prepare_cached(sql)?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        rows.collect::<rusqlite::Result<_>>().map_err(Into::into)
    }

    /// The one-time snapshot of members a database from before signed membership listed.
    pub fn legacy_members(&self) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT node_id FROM legacy_members ORDER BY node_id")?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        rows.collect::<rusqlite::Result<_>>().map_err(Into::into)
    }

    /// Old-epoch spool notices not yet expired, due ones first.
    pub fn spool_notices(&self, now_secs: i64) -> Result<Vec<NoticeRow>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT record_id, mailbox_epoch, record, next_try_secs, expires_secs
             FROM spool_notices WHERE expires_secs > ?1 ORDER BY next_try_secs, record_id",
        )?;
        let rows = stmt.query_map([now_secs], |r| {
            Ok(NoticeRow {
                record_id: r.get(0)?,
                mailbox_epoch: r.get(1)?,
                record: r.get(2)?,
                next_try_secs: r.get(3)?,
                expires_secs: r.get(4)?,
            })
        })?;
        rows.collect::<rusqlite::Result<_>>().map_err(Into::into)
    }

    /// Reschedules a notice, and forgets every expired one.
    pub fn spool_notice_retry(
        &self,
        record_id: &str,
        next_try_secs: i64,
        now_secs: i64,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE spool_notices SET next_try_secs = ?2 WHERE record_id = ?1",
            params![record_id, next_try_secs],
        )?;
        self.conn.execute(
            "DELETE FROM spool_notices WHERE expires_secs <= ?1",
            [now_secs],
        )?;
        Ok(())
    }

    pub fn burned_ids(&self) -> Result<HashSet<String>> {
        let mut stmt = self.conn.prepare_cached("SELECT item_id FROM burned")?;
        let ids = stmt
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(ids)
    }

    /// Drops `seen` rows for items no longer in the document.
    pub fn prune_seen(&mut self, live_ids: &HashSet<String>) -> Result<usize> {
        let tx = self.conn.transaction()?;
        let stale: Vec<String> = {
            let mut stmt = tx.prepare("SELECT id FROM seen")?;
            let ids: Vec<String> = stmt
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            ids.into_iter()
                .filter(|id| !live_ids.contains(id))
                .collect()
        };
        for id in &stale {
            tx.execute("DELETE FROM seen WHERE id = ?1", [id])?;
        }
        tx.commit()?;
        Ok(stale.len())
    }

    /// Atomically writes a full snapshot (compacting the update log) together with content and
    /// view changes.
    pub fn save(&mut self, snapshot: &[u8], set: &SaveSet<'_>) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2)
             ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            params![DOC_KEY, snapshot],
        )?;
        tx.execute("DELETE FROM doc_updates", [])?;
        Self::apply_set(&tx, set)?;
        tx.commit()?;
        Ok(())
    }

    /// Atomically appends one CRDT update together with content and view changes. The snapshot
    /// and every appended update are replayed on open, so a write never exports the whole
    /// document.
    pub fn save_updates(&mut self, updates: &[u8], set: &SaveSet<'_>) -> Result<()> {
        let tx = self.conn.transaction()?;
        if !updates.is_empty() {
            tx.execute("INSERT INTO doc_updates (bytes) VALUES (?1)", [updates])?;
        }
        Self::apply_set(&tx, set)?;
        tx.commit()?;
        Ok(())
    }

    fn apply_set(tx: &rusqlite::Transaction<'_>, set: &SaveSet<'_>) -> Result<()> {
        for (item_id, record) in set.put_content {
            let body = serde_json::to_string(&record.content)
                .map_err(|e| CoreError::Invalid(e.to_string()))?;
            tx.execute(
                "INSERT INTO content (item_id, salt, body) VALUES (?1, ?2, ?3) ON CONFLICT (item_id) DO NOTHING",
                params![item_id, record.salt, body],
            )?;
        }
        for item_id in set.delete_content {
            tx.execute("DELETE FROM content WHERE item_id = ?1", [item_id])?;
        }
        for item_id in set.burned {
            tx.execute(
                "INSERT OR IGNORE INTO burned (item_id) VALUES (?1)",
                [item_id],
            )?;
        }
        for (key, value) in set.meta {
            tx.execute(
                "INSERT INTO meta (key, value) VALUES (?1, ?2)
                 ON CONFLICT (key) DO UPDATE SET value = excluded.value",
                params![key, value],
            )?;
        }
        for (item_id, kind, commit, created) in set.pins {
            tx.execute(
                "INSERT OR IGNORE INTO item_pins (item_id, kind, content_commit, created_at_ms)
                 VALUES (?1, ?2, ?3, ?4)",
                params![item_id, kind.as_str(), commit, created],
            )?;
        }
        for item_id in set.purged {
            tx.execute(
                "INSERT OR IGNORE INTO purged (item_id) VALUES (?1)",
                [item_id],
            )?;
        }
        if set.reset_ledger {
            for table in ["admissions", "removals", "spool_notices", "legacy_members"] {
                tx.execute(&format!("DELETE FROM {table}"), [])?;
            }
        }
        for row in set.ledger {
            let sql = match row.table {
                LedgerTable::Admissions => {
                    "INSERT OR IGNORE INTO admissions (record_id, epoch, record) VALUES (?1, ?2, ?3)"
                }
                LedgerTable::Removals => {
                    "INSERT OR IGNORE INTO removals (record_id, epoch, record) VALUES (?1, ?2, ?3)"
                }
            };
            tx.execute(sql, params![row.record_id, row.epoch, row.record])?;
        }
        // After the inserts, so a record folded in the same write is not left behind.
        if let Some(floor) = set.ledger_floor {
            tx.execute("DELETE FROM removals WHERE epoch <= ?1", [floor])?;
            tx.execute("DELETE FROM admissions WHERE epoch < ?1", [floor])?;
        }
        for row in set.notices {
            tx.execute(
                "INSERT OR IGNORE INTO spool_notices
                     (record_id, mailbox_epoch, record, next_try_secs, expires_secs)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    row.record_id,
                    row.mailbox_epoch,
                    row.record,
                    row.next_try_secs,
                    row.expires_secs
                ],
            )?;
        }
        if !set.legacy_members.is_empty() {
            // Written once: a snapshot that exists is never extended or replaced.
            let existing: i64 =
                tx.query_row("SELECT COUNT(*) FROM legacy_members", [], |r| r.get(0))?;
            if existing == 0 {
                for id in set.legacy_members {
                    tx.execute(
                        "INSERT OR IGNORE INTO legacy_members (node_id) VALUES (?1)",
                        [id],
                    )?;
                }
            }
        }
        for item_id in set.view_remove {
            tx.execute("DELETE FROM items WHERE id = ?1", [item_id])?;
        }
        let mut seen = tx.prepare_cached(
            "INSERT INTO seen (id, first_seen_ms) VALUES (?1, ?2)
             ON CONFLICT (id) DO UPDATE SET first_seen_ms = first_seen_ms
             RETURNING first_seen_ms",
        )?;
        let mut upsert = tx.prepare_cached(
            "INSERT INTO items (id, kind, created_at_ms, author, status, pinned, expires_at_ms,
                                sort_ms, content, search_text)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT (id) DO UPDATE SET
                 kind = excluded.kind,
                 created_at_ms = excluded.created_at_ms,
                 author = excluded.author,
                 status = excluded.status,
                 pinned = excluded.pinned,
                 expires_at_ms = excluded.expires_at_ms,
                 sort_ms = excluded.sort_ms,
                 content = excluded.content,
                 search_text = excluded.search_text",
        )?;
        for item in set.view_upsert {
            let seen_ms: i64 = seen.query_row(params![item.id, set.now_ms], |r| r.get(0))?;
            let sort_ms = item
                .created_at_ms
                .min(seen_ms.saturating_add(MAX_CLOCK_SKEW_MS));
            let expires_at_ms = item
                .expires_at_ms
                .min(sort_ms.saturating_add(DEFAULT_TTL_MS));
            let content = item
                .content
                .as_ref()
                .map(serde_json::to_string)
                .transpose()
                .map_err(|e| CoreError::Invalid(e.to_string()))?;
            upsert.execute(params![
                item.id,
                item.kind.as_str(),
                crate::model::shown_created_ms(item.created_at_ms, seen_ms),
                item.author,
                item.status.as_str(),
                item.pinned,
                expires_at_ms,
                sort_ms,
                content,
                item.content.as_ref().map(search_text),
            ])?;
        }
        Ok(())
    }

    /// Erases everything this device stores, leaving a fresh database (used when the device
    /// leaves its mesh). Every page is overwritten (`secure_delete`), the file is rebuilt by
    /// `VACUUM`, and the WAL is truncated, so no clip, key or membership survives on disk.
    pub fn wipe(&mut self) -> Result<()> {
        let tx = self.conn.transaction()?;
        for table in [
            "meta",
            "content",
            "burned",
            "purged",
            "removals",
            "admissions",
            "legacy_members",
            "spool_notices",
            "seen",
            "items",
            "item_pins",
            "spool_seen",
            "spool_sent",
            "doc_updates",
        ] {
            tx.execute(&format!("DELETE FROM {table}"), [])?;
        }
        tx.commit()?;
        self.conn.execute_batch("VACUUM;")?;
        self.scrub()
    }

    /// Forces freed pages out of the WAL file after a burn.
    pub fn scrub(&self) -> Result<()> {
        let busy: i64 = self
            .conn
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))?;
        if busy != 0 {
            return Err(CoreError::Invalid("WAL checkpoint was blocked".into()));
        }
        Ok(())
    }

    /// Visible items, pinned first then newest first. An item sorts by its creation time, capped
    /// at [`MAX_CLOCK_SKEW_MS`] after this device first saw it, so a remote clock cannot pin an
    /// item to the top. `query` is an ASCII-case-insensitive substring match over text, title,
    /// and URL.
    /// Visible items, newest first; optionally matching `query` and of one of `kinds`.
    pub fn feed(
        &self,
        now_ms: i64,
        query: Option<&str>,
        kinds: Option<&[ItemKind]>,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<Item>> {
        let pattern = query.map(|q| {
            let q: String = q.chars().take(MAX_QUERY_LEN).collect();
            format!("%{}%", escape_like(&q))
        });
        // `,text,link,`: matched with instr so one prepared statement serves every filter.
        let kinds = kinds.map(|ks| {
            let mut list = String::from(",");
            for k in ks {
                list.push_str(k.as_str());
                list.push(',');
            }
            list
        });
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, kind, created_at_ms, author, status, pinned, expires_at_ms, content
             FROM items
             WHERE status = 'active'
               AND (pinned = 1 OR expires_at_ms > ?1)
               AND (?2 IS NULL OR search_text LIKE ?2 ESCAPE '\\')
               AND (?5 IS NULL OR instr(?5, ',' || kind || ',') > 0)
             ORDER BY pinned DESC, sort_ms DESC, id DESC
             LIMIT ?3 OFFSET ?4",
        )?;
        let rows = stmt.query_map(params![now_ms, pattern, limit, offset, kinds], row_to_item)?;
        let mut out = Vec::new();
        for row in rows {
            if let Some(item) = row? {
                out.push(item);
            }
        }
        Ok(out)
    }
}

/// Creates the database file owner-only before SQLite opens it, so it never exists with a
/// broader mode, even briefly.
#[cfg(unix)]
fn precreate_private(path: &Path) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)?;
    Ok(())
}

#[cfg(not(unix))]
fn precreate_private(_path: &Path) -> Result<()> {
    Ok(())
}

/// Connection settings, then an immediate exclusive transaction so the lock is taken now
/// rather than at the first write.
fn configure(conn: &Connection) -> rusqlite::Result<()> {
    conn.busy_timeout(std::time::Duration::from_millis(250))?;
    conn.pragma_update(None, "locking_mode", "EXCLUSIVE")?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "FULL")?;
    conn.pragma_update(None, "secure_delete", "ON")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    conn.execute_batch("BEGIN EXCLUSIVE; COMMIT;")
}

fn search_text(c: &ItemContent) -> String {
    [&c.inline_text, &c.title, &c.raw_url]
        .into_iter()
        .flatten()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join("\n")
}

fn escape_like(q: &str) -> String {
    let mut out = String::with_capacity(q.len());
    for c in q.chars() {
        if matches!(c, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn row_to_item(r: &rusqlite::Row<'_>) -> rusqlite::Result<Option<Item>> {
    let kind: String = r.get(1)?;
    let status: String = r.get(4)?;
    let content: Option<String> = r.get(7)?;
    let (Some(kind), Some(status)) = (ItemKind::parse(&kind), ItemStatus::parse(&status)) else {
        return Ok(None);
    };
    Ok(Some(Item {
        id: r.get(0)?,
        kind,
        created_at_ms: r.get(2)?,
        author: r.get(3)?,
        status,
        pinned: r.get(5)?,
        expires_at_ms: r.get(6)?,
        content: content.and_then(|c| serde_json::from_str(&c).ok()),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: &str, created: i64, pinned: bool, text: &str) -> Item {
        Item {
            id: id.into(),
            kind: ItemKind::Text,
            created_at_ms: created,
            author: "a".into(),
            status: ItemStatus::Active,
            pinned,
            expires_at_ms: created + 100,
            content: Some(ItemContent {
                inline_text: Some(text.into()),
                ..Default::default()
            }),
        }
    }

    fn view(db: &mut Db, items: &[Item]) -> Result<()> {
        db.save(
            b"snap",
            &SaveSet {
                view_upsert: items,
                ..Default::default()
            },
        )
    }

    fn ids(items: Vec<Item>) -> Vec<String> {
        items.into_iter().map(|i| i.id).collect()
    }

    #[test]
    fn feed_orders_pinned_first_then_newest_and_hides_expired_or_burned() -> Result<()> {
        let mut db = Db::open_in_memory()?;
        let mut burned = item("d", 40, false, "burned");
        burned.status = ItemStatus::Burned;
        view(
            &mut db,
            &[
                item("a", 10, false, "old"),
                item("b", 20, true, "pinned"),
                item("c", 30, false, "new"),
                burned,
            ],
        )?;
        assert_eq!(ids(db.feed(50, None, None, 10, 0)?), ["b", "c", "a"]);
        assert_eq!(ids(db.feed(125, None, None, 10, 0)?), ["b", "c"]);
        assert_eq!(db.feed(50, None, None, 1, 1)?.len(), 1);
        Ok(())
    }

    #[test]
    fn far_future_created_times_are_capped_at_first_seen_plus_skew() -> Result<()> {
        let mut db = Db::open_in_memory()?;
        let t0 = 1_000_000;
        let liar = item("liar", i64::MAX - 1_000, false, "x");
        db.save(
            b"s",
            &SaveSet {
                view_upsert: std::slice::from_ref(&liar),
                now_ms: t0,
                ..Default::default()
            },
        )?;
        // An hour later an honest item arrives; it must outrank the liar.
        let honest = item("honest", t0 + 3_600_000, false, "y");
        db.save(
            b"s",
            &SaveSet {
                view_upsert: &[liar, honest],
                now_ms: t0 + 3_600_000,
                ..Default::default()
            },
        )?;
        assert_eq!(ids(db.feed(0, None, None, 10, 0)?), ["honest", "liar"]);
        // The shown creation time is capped the same way, so it is always a valid date.
        let shown = db.feed(0, None, None, 10, 0)?;
        assert_eq!(shown[1].created_at_ms, t0 + MAX_CLOCK_SKEW_MS);
        // ...and it still expires a TTL after it was first seen.
        let expiry = t0 + MAX_CLOCK_SKEW_MS + DEFAULT_TTL_MS;
        assert!(ids(db.feed(expiry - 1, None, None, 10, 0)?).contains(&"liar".to_owned()));
        assert!(!ids(db.feed(expiry, None, None, 10, 0)?).contains(&"liar".to_owned()));
        Ok(())
    }

    #[test]
    fn shown_creation_times_stay_within_valid_dates() -> Result<()> {
        let mut db = Db::open_in_memory()?;
        let t0 = 1_800_000_000_000;
        // Pinned, so neither ever expires from the feed: a bad time must still be shown safely.
        let mut ancient = item("ancient", 0, true, "x");
        ancient.created_at_ms = i64::MIN;
        let mut future = item("future", 0, true, "y");
        future.created_at_ms = i64::MAX;
        db.save(
            b"s",
            &SaveSet {
                view_upsert: &[ancient, future],
                now_ms: t0,
                ..Default::default()
            },
        )?;
        let shown = db.feed(t0, None, None, 10, 0)?;
        let at = |id: &str| shown.iter().find(|i| i.id == id).map(|i| i.created_at_ms);
        assert_eq!(at("ancient"), Some(0));
        assert_eq!(at("future"), Some(t0 + MAX_CLOCK_SKEW_MS));
        assert_eq!(crate::model::shown_created_ms(i64::MIN, i64::MAX), 0);
        assert_eq!(crate::model::shown_created_ms(5, i64::MAX), 5);
        Ok(())
    }

    #[test]
    fn search_is_substring_escapes_wildcards_and_caps_length() -> Result<()> {
        let mut db = Db::open_in_memory()?;
        view(
            &mut db,
            &[
                item("a", 1, false, "100% done"),
                item("b", 2, false, "100 items"),
                item("c", 3, false, "a_b"),
            ],
        )?;
        assert_eq!(ids(db.feed(0, Some("100%"), None, 10, 0)?), ["a"]);
        assert_eq!(ids(db.feed(0, Some("_"), None, 10, 0)?), ["c"]);
        assert_eq!(ids(db.feed(0, Some("ITEMS"), None, 10, 0)?), ["b"]);
        assert!(
            db.feed(0, Some(&"x".repeat(100_000)), None, 10, 0)?
                .is_empty()
        );
        // Kind filters apply in the query, before the limit.
        assert_eq!(ids(db.feed(0, None, Some(&[ItemKind::Text]), 1, 0)?), ["c"]);
        assert!(db.feed(0, None, Some(&[ItemKind::File]), 10, 0)?.is_empty());
        assert!(db.feed(0, None, Some(&[]), 10, 0)?.is_empty());
        Ok(())
    }

    #[test]
    fn content_put_is_insert_once_delete_removes_and_burns_persist() -> Result<()> {
        let mut db = Db::open_in_memory()?;
        let id = "item-1".to_owned();
        let rec = |t: &str| ContentRecord {
            salt: "ab".repeat(32),
            content: ItemContent {
                inline_text: Some(t.into()),
                ..Default::default()
            },
        };
        db.save(
            b"s",
            &SaveSet {
                put_content: &[(id.clone(), rec("one"))],
                ..Default::default()
            },
        )?;
        db.save(
            b"s",
            &SaveSet {
                put_content: &[(id.clone(), rec("two"))],
                ..Default::default()
            },
        )?;
        assert_eq!(db.content(&id)?, Some(rec("one")));
        let ids = std::slice::from_ref(&id);
        db.save(
            b"s",
            &SaveSet {
                delete_content: ids,
                burned: ids,
                ..Default::default()
            },
        )?;
        assert_eq!(db.content(&id)?, None);
        assert!(db.burned_ids()?.contains(&id));
        db.scrub()?;
        Ok(())
    }

    #[test]
    fn refuses_a_prerelease_v1_layout() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("scrip.sqlite");
        {
            let conn = Connection::open(&path)?;
            conn.pragma_update(None, "user_version", 1)?;
        }
        assert!(matches!(Db::open(&path), Err(CoreError::Invalid(_))));
        Ok(())
    }

    #[test]
    fn persists_across_reopen_and_locks_out_a_second_opener() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("scrip.sqlite");
        {
            let mut db = Db::open(&path)?;
            assert_eq!(db.load_snapshot()?, None);
            view(&mut db, &[item("a", 1, false, "x")])?;
            assert!(matches!(Db::open(&path), Err(CoreError::Invalid(_))));
        }
        let db = Db::open(&path)?;
        assert_eq!(db.load_snapshot()?, Some(b"snap".to_vec()));
        assert_eq!(ids(db.feed(0, None, None, 10, 0)?), ["a"]);
        Ok(())
    }

    #[test]
    fn refuses_a_newer_schema() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("scrip.sqlite");
        {
            let conn = Connection::open(&path)?;
            conn.pragma_update(None, "user_version", SCHEMA_VERSION + 1)?;
        }
        assert!(matches!(Db::open(&path), Err(CoreError::Invalid(_))));
        Ok(())
    }

    #[test]
    fn migrates_older_databases_to_the_current_schema() -> Result<()> {
        for (from, drop) in [
            (
                2,
                "DROP TABLE item_pins; DROP TABLE spool_seen; DROP TABLE spool_sent;
                 DROP TABLE doc_updates; DROP TABLE removals; DROP TABLE admissions;
                 DROP TABLE legacy_members; DROP TABLE spool_notices;",
            ),
            (
                3,
                "DROP TABLE spool_seen; DROP TABLE spool_sent; DROP TABLE doc_updates;
                 DROP TABLE removals; DROP TABLE admissions; DROP TABLE legacy_members;
                 DROP TABLE spool_notices;",
            ),
            (
                4,
                "DROP TABLE doc_updates; DROP TABLE removals; DROP TABLE admissions;
                 DROP TABLE legacy_members; DROP TABLE spool_notices;",
            ),
            (
                5,
                "DROP TABLE removals; DROP TABLE admissions; DROP TABLE legacy_members;
                 DROP TABLE spool_notices;",
            ),
            // An unreleased layout: its `revoked` and old-format `removals` are replaced.
            (
                7,
                "DROP TABLE removals; DROP TABLE admissions; DROP TABLE legacy_members;
                 DROP TABLE spool_notices; CREATE TABLE revoked (node_id TEXT);
                 CREATE TABLE removals (record_id TEXT, target TEXT, signer TEXT, epoch INTEGER,
                                        record BLOB);",
            ),
        ] {
            let dir = tempfile::tempdir()?;
            let path = dir.path().join("scrip.sqlite");
            {
                let db = Db::open(&path)?;
                db.conn.execute_batch(drop)?;
                db.conn.pragma_update(None, "user_version", from)?;
            }
            let db = Db::open(&path)?;
            let version: i64 = db
                .conn
                .pragma_query_value(None, "user_version", |r| r.get(0))?;
            assert_eq!(version, SCHEMA_VERSION);
            assert!(db.item_pins()?.is_empty());
            assert!(db.spool_seen(0)?.is_empty());
            assert!(db.load_updates()?.is_empty());
            assert!(db.ledger_records(LedgerTable::Removals)?.is_empty());
            assert!(db.ledger_records(LedgerTable::Admissions)?.is_empty());
            assert!(db.legacy_members()?.is_empty());
            assert!(db.spool_notices(0)?.is_empty());
        }
        Ok(())
    }

    #[test]
    fn the_legacy_snapshot_is_written_once_and_notices_expire() -> Result<()> {
        let mut db = Db::open_in_memory()?;
        let first = vec!["a".repeat(64), "b".repeat(64)];
        db.save_updates(
            &[],
            &SaveSet {
                legacy_members: &first,
                ..SaveSet::default()
            },
        )?;
        let later = vec!["c".repeat(64)];
        db.save_updates(
            &[],
            &SaveSet {
                legacy_members: &later,
                ..SaveSet::default()
            },
        )?;
        assert_eq!(db.legacy_members()?, first);
        let notice = NoticeRow {
            record_id: "d".repeat(64),
            mailbox_epoch: 0,
            record: vec![1, 2],
            next_try_secs: 10,
            expires_secs: 100,
        };
        db.save_updates(
            &[],
            &SaveSet {
                notices: std::slice::from_ref(&notice),
                ..SaveSet::default()
            },
        )?;
        assert_eq!(db.spool_notices(50)?, vec![notice.clone()]);
        db.spool_notice_retry(&notice.record_id, 60, 50)?;
        assert_eq!(db.spool_notices(50)?[0].next_try_secs, 60);
        assert!(db.spool_notices(100)?.is_empty());
        db.spool_notice_retry(&notice.record_id, 70, 100)?;
        assert!(db.spool_notices(0)?.is_empty());
        Ok(())
    }

    #[test]
    fn view_upserts_only_touched_rows_and_removes_the_rest() -> Result<()> {
        let mut db = Db::open_in_memory()?;
        let t0 = 1_000_000;
        let a = item("a", 10, false, "old");
        let b = item("b", 20, false, "new");
        db.save(
            b"s",
            &SaveSet {
                view_upsert: &[a.clone(), b.clone()],
                now_ms: t0,
                ..Default::default()
            },
        )?;
        // Touching `a` must keep `b`, keep `a`'s first-seen clock, and drop `b` on request.
        let mut pinned = a.clone();
        pinned.pinned = true;
        db.save(
            b"s",
            &SaveSet {
                view_upsert: &[pinned],
                now_ms: t0 + 10_000,
                ..Default::default()
            },
        )?;
        assert_eq!(ids(db.feed(0, None, None, 10, 0)?), ["a", "b"]);
        let first_seen = db
            .first_seen_of("a")?
            .ok_or_else(|| CoreError::Invalid("missing first-seen row".into()))?;
        assert_eq!(first_seen, t0);
        db.save(
            b"s",
            &SaveSet {
                view_remove: &["b".to_owned()],
                ..Default::default()
            },
        )?;
        assert_eq!(ids(db.feed(0, None, None, 10, 0)?), ["a"]);
        Ok(())
    }

    #[test]
    fn visible_lookups_use_the_feed_predicate_without_content() -> Result<()> {
        let mut db = Db::open_in_memory()?;
        let t0 = 1_000_000;
        let mut expired = item("expired", t0 - 10, false, "x");
        expired.expires_at_ms = t0 - 1;
        let pinned = item("pinned", t0, true, "y");
        let live = item("live", t0 + 1, false, "z");
        db.save(
            b"s",
            &SaveSet {
                view_upsert: &[expired, pinned, live],
                now_ms: t0,
                ..Default::default()
            },
        )?;
        assert_eq!(db.visible_count(t0)?, 2);
        assert_eq!(db.visible_ids(t0)?, ["pinned", "live"]);
        Ok(())
    }

    #[test]
    fn visible_count_has_no_window_cap() -> Result<()> {
        let mut db = Db::open_in_memory()?;
        // `feed` used to be asked for at most 10 000 items to count them.
        let items: Vec<Item> = (0..10_001)
            .map(|n| item(&format!("id-{n}"), 1, false, "x"))
            .collect();
        db.save(
            b"s",
            &SaveSet {
                view_upsert: &items,
                ..Default::default()
            },
        )?;
        assert_eq!(db.visible_count(0)?, items.len());
        assert_eq!(db.visible_ids(0)?.len(), items.len());
        Ok(())
    }

    #[test]
    fn updates_append_until_a_snapshot_compacts_them() -> Result<()> {
        let mut db = Db::open_in_memory()?;
        db.save_updates(b"one", &SaveSet::default())?;
        db.save_updates(b"two", &SaveSet::default())?;
        assert_eq!(db.update_count()?, 2);
        assert_eq!(db.load_updates()?, vec![b"one".to_vec(), b"two".to_vec()]);
        db.save(b"snapshot", &SaveSet::default())?;
        assert_eq!(db.update_count()?, 0);
        assert!(db.load_updates()?.is_empty());
        assert_eq!(db.load_snapshot()?, Some(b"snapshot".to_vec()));
        Ok(())
    }

    #[test]
    fn processed_envelopes_persist_until_stale_then_prune() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("scrip.sqlite");
        let (a, b) = ("a".repeat(64), "b".repeat(64));
        {
            let mut db = Db::open(&path)?;
            db.spool_record(&[(a.clone(), 100), (b.clone(), 200)], &[], &[])?;
            // Re-recording never shortens how long an id is remembered.
            db.spool_record(&[(b.clone(), 150)], &[], &[])?;
        }
        let db = Db::open(&path)?;
        assert_eq!(db.spool_seen(100)?, HashSet::from([a.clone(), b.clone()]));
        assert_eq!(db.spool_seen(101)?, HashSet::from([b.clone()]));
        assert_eq!(db.spool_prune_seen(101)?, 1);
        assert_eq!(db.spool_seen(0)?, HashSet::from([b.clone()]));
        assert_eq!(db.spool_prune_seen(201)?, 1);
        assert!(db.spool_seen(0)?.is_empty());
        Ok(())
    }

    #[test]
    fn upload_records_reset_with_the_target_and_prune_gone_items() -> Result<()> {
        let mut db = Db::open_in_memory()?;
        db.spool_record(
            &[],
            &[
                ("x".into(), "content"),
                ("x".into(), "blob"),
                ("y".into(), "burn"),
            ],
            &[("spool_vv", b"vv".as_slice())],
        )?;
        assert_eq!(db.spool_sent("content")?, HashSet::from(["x".to_owned()]));
        assert_eq!(db.spool_sent("burn")?, HashSet::from(["y".to_owned()]));
        assert_eq!(db.spool_prune_sent(&HashSet::from(["y".to_owned()]))?, 2);
        assert!(db.spool_sent("content")?.is_empty());
        db.spool_reset("spool_target", b"t2", &["spool_vv"])?;
        assert!(db.spool_sent("burn")?.is_empty());
        assert_eq!(db.meta_get("spool_vv")?, None);
        assert_eq!(db.meta_get("spool_target")?, Some(b"t2".to_vec()));
        Ok(())
    }
}
