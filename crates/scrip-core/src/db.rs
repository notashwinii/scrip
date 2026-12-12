//! Local SQLite materialized view of the CRDT (spec §5.2) plus the persisted document snapshot.
//!
//! The `LoroDoc` is the source of truth; `items` is rebuilt from it after every change so the
//! UI and CLI get indexed, paginated queries without walking the CRDT.

use std::path::Path;

use rusqlite::{Connection, OptionalExtension, params};

use crate::error::Result;
use crate::model::{BlobRef, Item, ItemKind, ItemStatus};

const SCHEMA_VERSION: i64 = 1;

const MIGRATION_1: &str = "
CREATE TABLE meta (
    key   TEXT PRIMARY KEY,
    value BLOB NOT NULL
) STRICT;

CREATE TABLE items (
    id            TEXT PRIMARY KEY,
    kind          TEXT NOT NULL CHECK (kind IN ('text', 'link', 'file')),
    created_at_ms INTEGER NOT NULL,
    author        TEXT NOT NULL,
    status        TEXT NOT NULL CHECK (status IN ('active', 'burned')),
    pinned        INTEGER NOT NULL CHECK (pinned IN (0, 1)),
    expires_at_ms INTEGER NOT NULL,
    inline_text   TEXT,
    raw_url       TEXT,
    title         TEXT,
    mime          TEXT,
    blob_hash     TEXT,
    blob_size     INTEGER CHECK (blob_size >= 0)
) STRICT;

CREATE INDEX items_feed ON items (pinned DESC, created_at_ms DESC, id DESC) WHERE status = 'active';
";

const DOC_KEY: &str = "doc_snapshot";

pub struct Db {
    conn: Connection,
}

impl Db {
    pub fn open(path: &Path) -> Result<Self> {
        Self::init(Connection::open(path)?)
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if version < 1 {
            let tx = conn.unchecked_transaction()?;
            tx.execute_batch(MIGRATION_1)?;
            tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            tx.commit()?;
        }
        Ok(Self { conn })
    }

    pub fn load_snapshot(&self) -> Result<Option<Vec<u8>>> {
        Ok(self
            .conn
            .query_row("SELECT value FROM meta WHERE key = ?1", [DOC_KEY], |r| {
                r.get(0)
            })
            .optional()?)
    }

    /// Atomically persists the document snapshot and rebuilds the item view from `items`.
    pub fn save(&mut self, snapshot: &[u8], items: &[Item]) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2)
             ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            params![DOC_KEY, snapshot],
        )?;
        tx.execute("DELETE FROM items", [])?;
        {
            let mut insert = tx.prepare_cached(
                "INSERT INTO items (id, kind, created_at_ms, author, status, pinned, expires_at_ms,
                                    inline_text, raw_url, title, mime, blob_hash, blob_size)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            )?;
            for item in items {
                let blob_size = item.blob.as_ref().and_then(|b| i64::try_from(b.size).ok());
                insert.execute(params![
                    item.id,
                    item.kind.as_str(),
                    item.created_at_ms,
                    item.author,
                    item.status.as_str(),
                    item.pinned,
                    item.expires_at_ms,
                    item.inline_text,
                    item.raw_url,
                    item.title,
                    item.mime,
                    item.blob.as_ref().map(|b| b.hash.as_str()),
                    blob_size,
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Visible items, pinned first then newest first. `query` filters text, title, and URL
    /// with a case-insensitive substring match.
    pub fn feed(
        &self,
        now_ms: i64,
        query: Option<&str>,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<Item>> {
        let pattern = query.map(|q| format!("%{}%", escape_like(q)));
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, kind, created_at_ms, author, status, pinned, expires_at_ms,
                    inline_text, raw_url, title, mime, blob_hash, blob_size
             FROM items
             WHERE status = 'active'
               AND (pinned = 1 OR expires_at_ms > ?1)
               AND (?2 IS NULL OR inline_text LIKE ?2 ESCAPE '\\'
                    OR title LIKE ?2 ESCAPE '\\' OR raw_url LIKE ?2 ESCAPE '\\')
             ORDER BY pinned DESC, created_at_ms DESC, id DESC
             LIMIT ?3 OFFSET ?4",
        )?;
        let rows = stmt.query_map(params![now_ms, pattern, limit, offset], row_to_item)?;
        let mut out = Vec::new();
        for row in rows {
            if let Some(item) = row? {
                out.push(item);
            }
        }
        Ok(out)
    }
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
    let blob_hash: Option<String> = r.get(11)?;
    let blob_size: Option<i64> = r.get(12)?;
    let (Some(kind), Some(status)) = (ItemKind::parse(&kind), ItemStatus::parse(&status)) else {
        return Ok(None);
    };
    let blob = match (blob_hash, blob_size.and_then(|s| u64::try_from(s).ok())) {
        (Some(hash), Some(size)) => Some(BlobRef { hash, size }),
        _ => None,
    };
    Ok(Some(Item {
        id: r.get(0)?,
        kind,
        created_at_ms: r.get(2)?,
        author: r.get(3)?,
        status,
        pinned: r.get(5)?,
        expires_at_ms: r.get(6)?,
        inline_text: r.get(7)?,
        raw_url: r.get(8)?,
        title: r.get(9)?,
        mime: r.get(10)?,
        blob,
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
            inline_text: Some(text.into()),
            raw_url: None,
            title: None,
            mime: None,
            blob: None,
        }
    }

    #[test]
    fn feed_orders_pinned_first_then_newest_and_hides_expired_or_burned() -> Result<()> {
        let mut db = Db::open_in_memory()?;
        let mut burned = item("d", 40, false, "burned");
        burned.status = ItemStatus::Burned;
        db.save(
            b"snap",
            &[
                item("a", 10, false, "old"),
                item("b", 20, true, "pinned"),
                item("c", 30, false, "new"),
                burned,
            ],
        )?;
        let ids: Vec<_> = db
            .feed(50, None, 10, 0)?
            .into_iter()
            .map(|i| i.id)
            .collect();
        assert_eq!(ids, ["b", "c", "a"]);
        // At t=125 only the pinned and the newest (expires 130) remain.
        let ids: Vec<_> = db
            .feed(125, None, 10, 0)?
            .into_iter()
            .map(|i| i.id)
            .collect();
        assert_eq!(ids, ["b", "c"]);
        assert_eq!(db.feed(50, None, 1, 1)?.len(), 1);
        Ok(())
    }

    #[test]
    fn search_is_substring_and_escapes_wildcards() -> Result<()> {
        let mut db = Db::open_in_memory()?;
        db.save(
            b"s",
            &[
                item("a", 1, false, "100% done"),
                item("b", 2, false, "100 items"),
                item("c", 3, false, "a_b"),
            ],
        )?;
        let hits = |q| -> Result<Vec<String>> {
            Ok(db
                .feed(0, Some(q), 10, 0)?
                .into_iter()
                .map(|i| i.id)
                .collect())
        };
        assert_eq!(hits("100%")?, ["a"]);
        assert_eq!(hits("_")?, ["c"]);
        assert_eq!(hits("ITEMS")?, ["b"]);
        Ok(())
    }

    #[test]
    fn save_replaces_view_and_snapshot_persists_across_reopen() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("scrip.sqlite");
        {
            let mut db = Db::open(&path)?;
            assert_eq!(db.load_snapshot()?, None);
            db.save(b"v1", &[item("a", 1, false, "x")])?;
            db.save(b"v2", &[item("b", 2, false, "y")])?;
        }
        let db = Db::open(&path)?;
        assert_eq!(db.load_snapshot()?, Some(b"v2".to_vec()));
        let ids: Vec<_> = db.feed(0, None, 10, 0)?.into_iter().map(|i| i.id).collect();
        assert_eq!(ids, ["b"]);
        Ok(())
    }
}
