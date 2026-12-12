//! Synchronous facade combining the CRDT document, its persistence, and the SQLite view.
//! Networking layers wrap this behind a mutex and call it from blocking tasks.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::db::Db;
use crate::doc::ScripDoc;
use crate::error::Result;
use crate::model::{Item, NewItem};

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
    /// Opens (or creates) the engine state in `data_dir`.
    pub fn open(data_dir: &Path, author: impl Into<String>) -> Result<Self> {
        std::fs::create_dir_all(data_dir)?;
        Self::with_db(Db::open(&data_dir.join(DB_FILE))?, author.into())
    }

    pub fn in_memory(author: impl Into<String>) -> Result<Self> {
        Self::with_db(Db::open_in_memory()?, author.into())
    }

    fn with_db(db: Db, author: String) -> Result<Self> {
        let doc = match db.load_snapshot()? {
            Some(bytes) => ScripDoc::from_snapshot(&bytes)?,
            None => ScripDoc::new(),
        };
        Ok(Self { doc, db, author })
    }

    fn persist(&mut self) -> Result<()> {
        let snapshot = self.doc.snapshot()?;
        self.db.save(&snapshot, &self.doc.all_items())
    }

    pub fn add(&mut self, new: NewItem, now_ms: i64) -> Result<Item> {
        let item = self.doc.add_item(new, &self.author, now_ms)?;
        self.persist()?;
        Ok(item)
    }

    pub fn set_pinned(&mut self, id: &str, pinned: bool) -> Result<()> {
        self.doc.set_pinned(id, pinned)?;
        self.persist()
    }

    pub fn burn(&mut self, id: &str) -> Result<()> {
        self.doc.burn(id)?;
        self.persist()
    }

    pub fn item(&self, id: &str) -> Result<Item> {
        self.doc.item(id)
    }

    pub fn scratchpad(&self) -> String {
        self.doc.scratchpad()
    }

    pub fn set_scratchpad(&mut self, text: &str) -> Result<()> {
        self.doc.set_scratchpad(text)?;
        self.persist()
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

    pub fn version_vector(&self) -> Vec<u8> {
        self.doc.version_vector()
    }

    pub fn updates_since(&self, their_vv: &[u8]) -> Result<Vec<u8>> {
        self.doc.updates_since(their_vv)
    }

    /// Imports remote updates and persists only when something changed.
    pub fn apply_remote(&mut self, updates: &[u8]) -> Result<bool> {
        let changed = self.doc.apply_updates(updates)?;
        if changed {
            self.persist()?;
        }
        Ok(changed)
    }
}
