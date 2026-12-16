//! Filesystem-backed blind envelope store.
//!
//! Layout: `<root>/<mailbox_hex>/<envelope_hex>.<expires_at_secs>`. Encoding the expiry in the
//! file name lets the in-memory index be rebuilt from a directory scan after a restart, so the
//! server keeps no database and never sees anything but ciphertext.
//!
//! Concurrency: the index mutex is only held for bookkeeping. Writes reserve quota under the
//! lock, do disk I/O without it, then commit; deletes and sweeps unlink first and only forget
//! an entry once its file is gone, so a failed unlink never leaks untracked bytes.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use scrip_proto::MailboxId;
use scrip_proto::envelope::is_well_formed_len;
use scrip_proto::spool_auth::REPLAY_WINDOW_SECS;
use serde::Serialize;
use thiserror::Error;
use tokio::sync::Mutex;

/// How long a deleted envelope stays tombstoned: covers the whole signed-request replay window
/// on both sides of the server clock, so a captured `PUT` cannot resurrect it.
pub const TOMBSTONE_SECS: u64 = 2 * REPLAY_WINDOW_SECS + 60;

/// Marks a directory as a spool, so a misconfigured `SCRIP_SPOOL_DIR` cannot be wiped.
pub const MARKER_FILE: &str = ".scrip-spool";

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("refusing to use {0}: it is not empty and has no .scrip-spool marker")]
    NotASpool(PathBuf),
    #[error("mailbox quota exceeded")]
    MailboxFull,
    #[error("spool disk ceiling reached")]
    DiskFull,
    #[error("envelope not found")]
    NotFound,
    #[error("an identical upload is already in progress")]
    InProgress,
    #[error("envelope was deleted")]
    Deleted,
    #[error("storage I/O failed: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Clone, Debug)]
pub struct StoreLimits {
    pub max_mailbox_bytes: u64,
    pub max_mailbox_entries: usize,
    pub max_total_bytes: u64,
    /// Global cap on stored envelopes (each is one file), so tiny uploads cannot exhaust inodes.
    pub max_total_entries: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct EnvelopeMeta {
    #[serde(serialize_with = "hex_id")]
    pub id: [u8; 32],
    pub size: u64,
    pub expires_at: u64,
}

fn hex_id<S: serde::Serializer>(id: &[u8; 32], s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(&hex::encode(id))
}

#[derive(Default)]
struct Mailbox {
    entries: HashMap<[u8; 32], EnvelopeMeta>,
    bytes: u64,
    reserved_bytes: u64,
    reserved_entries: usize,
}

impl Mailbox {
    fn is_unused(&self) -> bool {
        self.entries.is_empty() && self.reserved_entries == 0
    }
}

type Key = (MailboxId, [u8; 32]);

#[derive(Default)]
struct Index {
    mailboxes: HashMap<MailboxId, Mailbox>,
    /// Committed plus reserved bytes across all mailboxes.
    total_bytes: u64,
    /// Committed plus reserved envelopes across all mailboxes.
    total_entries: usize,
    /// Envelopes with a write in flight; a second identical upload waits its turn.
    writing: HashSet<Key>,
    /// Recently deleted envelopes and when their tombstone lapses.
    tombstones: HashMap<Key, u64>,
    /// The same tombstones ordered by expiry, so lapsed ones are popped without a scan.
    tomb_queue: BTreeSet<(u64, Key)>,
    /// Live tombstones per mailbox, ordered by expiry. Each counts against its mailbox's entry
    /// budget and the global entry total exactly like the envelope it replaced, until it lapses,
    /// so deletes are budget-neutral and no mailbox's tombstones crowd out another's uploads.
    tomb_by_mailbox: HashMap<MailboxId, BTreeSet<(u64, [u8; 32])>>,
}

impl Index {
    /// Adds or replaces an entry, keeping byte and entry totals exact either way.
    fn insert(&mut self, mailbox: MailboxId, meta: EnvelopeMeta) {
        let mb = self.mailboxes.entry(mailbox).or_default();
        match mb.entries.insert(meta.id, meta) {
            Some(old) => {
                mb.bytes = mb.bytes.saturating_sub(old.size);
                self.total_bytes = self.total_bytes.saturating_sub(old.size);
            }
            None => self.total_entries += 1,
        }
        mb.bytes += meta.size;
        self.total_bytes += meta.size;
    }

    /// Forgets an entry only if it still matches `expected` (it may have been replaced).
    fn remove_if(&mut self, mailbox: &MailboxId, expected: &EnvelopeMeta) -> bool {
        let Some(mb) = self.mailboxes.get_mut(mailbox) else {
            return false;
        };
        if mb.entries.get(&expected.id) != Some(expected) {
            return false;
        }
        mb.entries.remove(&expected.id);
        mb.bytes = mb.bytes.saturating_sub(expected.size);
        self.total_bytes = self.total_bytes.saturating_sub(expected.size);
        self.total_entries = self.total_entries.saturating_sub(1);
        if mb.is_unused() {
            self.mailboxes.remove(mailbox);
        }
        true
    }

    fn release(&mut self, mailbox: &MailboxId, size: u64) {
        if let Some(mb) = self.mailboxes.get_mut(mailbox) {
            mb.reserved_bytes = mb.reserved_bytes.saturating_sub(size);
            mb.reserved_entries = mb.reserved_entries.saturating_sub(1);
            if mb.is_unused() {
                self.mailboxes.remove(mailbox);
            }
        }
        self.total_bytes = self.total_bytes.saturating_sub(size);
        self.total_entries = self.total_entries.saturating_sub(1);
    }

    /// Forgets a tombstone, returning its expiry if it existed.
    fn forget_tombstone(&mut self, key: &Key) -> Option<u64> {
        let until = self.tombstones.remove(key)?;
        {
            self.tomb_queue.remove(&(until, *key));
            if let Some(set) = self.tomb_by_mailbox.get_mut(&key.0) {
                set.remove(&(until, key.1));
                if set.is_empty() {
                    self.tomb_by_mailbox.remove(&key.0);
                }
            }
            self.total_entries = self.total_entries.saturating_sub(1);
        }
        Some(until)
    }

    /// Records a tombstone. A mailbox keeps at most `per_mailbox` of them; eviction (soonest
    /// lapsing first) only ever touches the deleting mailbox's own tombstones. O(log n).
    /// Returns `(until, dropped)`: the new expiry and any tombstones it replaced or evicted
    /// (whose marker files the caller removes outside the lock).
    fn add_tombstone(&mut self, key: Key, now: u64, per_mailbox: usize) -> (u64, Vec<(Key, u64)>) {
        let until = now.saturating_add(TOMBSTONE_SECS);
        let mut dropped = Vec::new();
        if let Some(old) = self.forget_tombstone(&key) {
            // Refresh: re-file under the new expiry.
            dropped.push((key, old));
        } else if self.mailbox_tombstones(&key.0) >= per_mailbox {
            let oldest = self
                .tomb_by_mailbox
                .get(&key.0)
                .and_then(|set| set.first().copied());
            if let Some((_, id)) = oldest
                && let Some(old) = self.forget_tombstone(&(key.0, id))
            {
                dropped.push(((key.0, id), old));
            }
        }
        self.restore_tombstone(key, until);
        (until, dropped)
    }

    /// Files a tombstone with a known expiry (also used when rebuilding from marker files).
    fn restore_tombstone(&mut self, key: Key, until: u64) {
        self.tombstones.insert(key, until);
        self.tomb_queue.insert((until, key));
        self.tomb_by_mailbox
            .entry(key.0)
            .or_default()
            .insert((until, key.1));
        self.total_entries += 1;
    }

    /// Drops lapsed tombstones, returning their budget and the dropped entries.
    /// O(lapsed · log n).
    fn prune_tombstones(&mut self, now: u64) -> Vec<(Key, u64)> {
        let mut dropped = Vec::new();
        while let Some(&(until, key)) = self.tomb_queue.first() {
            if until > now {
                break;
            }
            self.forget_tombstone(&key);
            dropped.push((key, until));
        }
        dropped
    }

    fn mailbox_tombstones(&self, mailbox: &MailboxId) -> usize {
        self.tomb_by_mailbox.get(mailbox).map_or(0, BTreeSet::len)
    }

    fn is_tombstoned(&self, key: &Key, now: u64) -> bool {
        self.tombstones.get(key).is_some_and(|&until| until > now)
    }
}

pub struct Store {
    root: PathBuf,
    limits: StoreLimits,
    index: Mutex<Index>,
}

enum PutPlan {
    Done(EnvelopeMeta),
    Write { stale: Option<EnvelopeMeta> },
}

impl Store {
    /// Opens (creating if needed) the spool directory and rebuilds the index. Expired, torn
    /// (wrong-size), temporary, duplicate, and unrecognised files are removed; a bad entry never
    /// stops the server from starting.
    pub async fn open(
        root: impl Into<PathBuf>,
        limits: StoreLimits,
        now: u64,
    ) -> Result<Self, StoreError> {
        let root = root.into();
        tokio::fs::create_dir_all(&root).await?;
        claim_directory(&root).await?;
        let mut index = Index::default();
        let mut dirs = tokio::fs::read_dir(&root).await?;
        while let Some(dir) = dirs.next_entry().await? {
            let Some(mailbox) = dir
                .file_name()
                .to_str()
                .and_then(|n| MailboxId::from_hex(n).ok())
            else {
                continue;
            };
            if !dir.file_type().await.is_ok_and(|t| t.is_dir()) {
                continue;
            }
            if let Err(e) = scan_mailbox(&dir.path(), mailbox, now, &mut index).await {
                tracing::warn!(mailbox = %mailbox.to_hex(), error = %e, "skipping unreadable mailbox");
            }
            if !index.mailboxes.contains_key(&mailbox) {
                let _ = tokio::fs::remove_dir(dir.path()).await;
            }
        }
        Ok(Self {
            root,
            limits,
            index: Mutex::new(index),
        })
    }

    fn mailbox_dir(&self, mailbox: &MailboxId) -> PathBuf {
        self.root.join(mailbox.to_hex())
    }

    fn envelope_path(&self, mailbox: &MailboxId, meta: &EnvelopeMeta) -> PathBuf {
        self.mailbox_dir(mailbox)
            .join(format!("{}.{}", hex::encode(meta.id), meta.expires_at))
    }

    /// Whether the mailbox holds (or is about to hold) any envelope; unknown mailboxes must
    /// present proof of work.
    pub async fn mailbox_exists(&self, mailbox: &MailboxId) -> bool {
        self.index.lock().await.mailboxes.contains_key(mailbox)
    }

    /// How full the spool is, as the larger of its byte and entry fill ratios (0.0..=1.0+).
    pub async fn fill_ratio(&self) -> f64 {
        let index = self.index.lock().await;
        #[allow(clippy::cast_precision_loss)]
        let bytes = index.total_bytes as f64 / self.limits.max_total_bytes.max(1) as f64;
        #[allow(clippy::cast_precision_loss)]
        let entries = index.total_entries as f64 / self.limits.max_total_entries.max(1) as f64;
        bytes.max(entries)
    }

    /// Stores `body` under its BLAKE3 hash (computed here). See [`Store::put_hashed`].
    pub async fn put(
        &self,
        mailbox: MailboxId,
        body: &[u8],
        expires_at: u64,
        now: u64,
    ) -> Result<EnvelopeMeta, StoreError> {
        let id = *blake3::hash(body).as_bytes();
        self.put_hashed(mailbox, id, body, expires_at, now).await
    }

    /// Stores `body`, whose BLAKE3 hash the caller has already verified to be `id`.
    ///
    /// Re-uploading bytes that are still live is a no-op that returns the existing entry (the
    /// TTL is never extended); bytes whose copy has expired but not yet been swept are stored
    /// afresh; bytes deleted within [`TOMBSTONE_SECS`] are refused, so a replayed request cannot
    /// resurrect them. Only one write per envelope runs at a time.
    pub async fn put_hashed(
        &self,
        mailbox: MailboxId,
        id: [u8; 32],
        body: &[u8],
        expires_at: u64,
        now: u64,
    ) -> Result<EnvelopeMeta, StoreError> {
        let size = u64::try_from(body.len()).map_err(|_| StoreError::DiskFull)?;
        let meta = EnvelopeMeta {
            id,
            size,
            expires_at,
        };
        let key = (mailbox, id);

        // Return lapsed tombstones' budget before judging the limits below (cheap: pops only
        // what has lapsed), and remove their marker files.
        let lapsed = self.index.lock().await.prune_tombstones(now);
        self.remove_markers(&lapsed).await;

        let plan = {
            let mut index = self.index.lock().await;
            if index.is_tombstoned(&key, now) {
                return Err(StoreError::Deleted);
            }
            if index.writing.contains(&key) {
                return Err(StoreError::InProgress);
            }
            let existing = index
                .mailboxes
                .get(&mailbox)
                .and_then(|mb| mb.entries.get(&id))
                .copied();
            match existing {
                Some(live) if live.expires_at > now => PutPlan::Done(live),
                stale => {
                    // An expired duplicate is about to be replaced, so it does not count against
                    // the checks. It stays indexed until the new copy commits, so any failure
                    // leaves it tracked for the sweeper rather than orphaned on disk.
                    let stale_size = stale.map_or(0, |m| m.size);
                    let stale_count = usize::from(stale.is_some());
                    if index.total_bytes - stale_size.min(index.total_bytes) + size
                        > self.limits.max_total_bytes
                        || index.total_entries - stale_count.min(index.total_entries)
                            >= self.limits.max_total_entries
                    {
                        return Err(StoreError::DiskFull);
                    }
                    // Live tombstones occupy entry slots just like the envelopes they replaced.
                    let tombs = index.mailbox_tombstones(&mailbox);
                    let fits = match index.mailboxes.get(&mailbox) {
                        Some(mb) => {
                            let entries = mb.entries.len() - stale_count;
                            entries + mb.reserved_entries + tombs < self.limits.max_mailbox_entries
                                && mb.bytes - stale_size.min(mb.bytes) + mb.reserved_bytes + size
                                    <= self.limits.max_mailbox_bytes
                        }
                        None => {
                            tombs < self.limits.max_mailbox_entries
                                && size <= self.limits.max_mailbox_bytes
                        }
                    };
                    if !fits {
                        return Err(StoreError::MailboxFull);
                    }
                    let mb = index.mailboxes.entry(mailbox).or_default();
                    mb.reserved_bytes += size;
                    mb.reserved_entries += 1;
                    index.total_bytes += size;
                    index.total_entries += 1;
                    index.writing.insert(key);
                    PutPlan::Write { stale }
                }
            }
        };

        let stale = match plan {
            PutPlan::Done(live) => return Ok(live),
            PutPlan::Write { stale } => stale,
        };

        let io = async {
            if let Some(old) = &stale {
                remove_file_if_present(&self.envelope_path(&mailbox, old)).await?;
            }
            self.write_durably(&mailbox, &meta, body).await
        }
        .await;

        let mut index = self.index.lock().await;
        // Every path below releases the reservation and the write claim exactly once.
        index.release(&mailbox, size);
        index.writing.remove(&key);
        io?;
        // A delete cannot race this write (it refuses while the key is in flight), but re-check
        // the tombstone at commit anyway so nothing deleted is ever re-indexed.
        if index.is_tombstoned(&key, now) {
            drop(index);
            remove_file_if_present(&self.envelope_path(&mailbox, &meta)).await?;
            return Err(StoreError::Deleted);
        }
        if let Some(old) = &stale {
            index.remove_if(&mailbox, old);
        }
        index.insert(mailbox, meta);
        Ok(meta)
    }

    async fn write_durably(
        &self,
        mailbox: &MailboxId,
        meta: &EnvelopeMeta,
        body: &[u8],
    ) -> Result<(), StoreError> {
        use tokio::io::AsyncWriteExt;

        let dir = self.mailbox_dir(mailbox);
        tokio::fs::create_dir_all(&dir).await?;
        let suffix: [u8; 8] =
            scrip_proto::keys::random_bytes().map_err(|_| std::io::Error::other("rng"))?;
        let tmp = dir.join(format!(
            "{}.{}.tmp",
            hex::encode(meta.id),
            hex::encode(suffix)
        ));
        let result = async {
            let mut file = match tokio::fs::File::create(&tmp).await {
                // A concurrent delete may have pruned the (empty) directory; recreate once.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    tokio::fs::create_dir_all(&dir).await?;
                    tokio::fs::File::create(&tmp).await?
                }
                other => other?,
            };
            file.write_all(body).await?;
            file.sync_all().await?;
            drop(file);
            tokio::fs::rename(&tmp, self.envelope_path(mailbox, meta)).await?;
            tokio::fs::File::open(&dir).await?.sync_all().await
        }
        .await;
        if result.is_err() {
            let _ = tokio::fs::remove_file(&tmp).await;
        }
        Ok(result?)
    }

    pub async fn list(&self, mailbox: &MailboxId, now: u64) -> Vec<EnvelopeMeta> {
        let index = self.index.lock().await;
        let mut out: Vec<_> = index
            .mailboxes
            .get(mailbox)
            .map(|mb| {
                mb.entries
                    .values()
                    .filter(|m| m.expires_at > now && !index.is_tombstoned(&(*mailbox, m.id), now))
                    .copied()
                    .collect()
            })
            .unwrap_or_default();
        out.sort_by_key(|m| (m.expires_at, m.id));
        out
    }

    /// Opens a live envelope for streaming; returns the file and its length.
    pub async fn open_envelope(
        &self,
        mailbox: &MailboxId,
        id: &[u8; 32],
        now: u64,
    ) -> Result<(tokio::fs::File, u64), StoreError> {
        let (path, size) = {
            let index = self.index.lock().await;
            let meta = index
                .mailboxes
                .get(mailbox)
                .and_then(|mb| mb.entries.get(id))
                .filter(|m| m.expires_at > now && !index.is_tombstoned(&(*mailbox, *id), now))
                .ok_or(StoreError::NotFound)?;
            (self.envelope_path(mailbox, meta), meta.size)
        };
        match tokio::fs::File::open(path).await {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(StoreError::NotFound),
            other => Ok((other?, size)),
        }
    }

    /// Reads a whole envelope (tests and small tools; the HTTP layer streams instead).
    pub async fn get(
        &self,
        mailbox: &MailboxId,
        id: &[u8; 32],
        now: u64,
    ) -> Result<Vec<u8>, StoreError> {
        use tokio::io::AsyncReadExt;
        let (mut file, size) = self.open_envelope(mailbox, id, now).await?;
        let mut out = Vec::with_capacity(usize::try_from(size).unwrap_or(0));
        file.read_to_end(&mut out).await?;
        Ok(out)
    }

    /// Deletes an envelope and tombstones it for [`TOMBSTONE_SECS`].
    ///
    /// The key is claimed like an in-flight upload for the whole delete, so a concurrent upload
    /// of the same id is refused rather than interleaving with it. The tombstone marker is made
    /// durable before the envelope is unlinked: a failure part-way leaves the envelope deleted
    /// later rather than deleted without replay protection.
    pub async fn delete(
        &self,
        mailbox: &MailboxId,
        id: &[u8; 32],
        now: u64,
    ) -> Result<(), StoreError> {
        let key = (*mailbox, *id);
        let meta = {
            let mut index = self.index.lock().await;
            if index.writing.contains(&key) {
                return Err(StoreError::InProgress);
            }
            let meta = index
                .mailboxes
                .get(mailbox)
                .and_then(|mb| mb.entries.get(id))
                .copied()
                .ok_or(StoreError::NotFound)?;
            index.writing.insert(key);
            meta
        };
        let until = now.saturating_add(TOMBSTONE_SECS);
        let io = async {
            self.write_marker(mailbox, id, until).await?;
            if let Err(e) = remove_file_if_present(&self.envelope_path(mailbox, &meta)).await {
                let _ = tokio::fs::remove_file(self.marker_path(mailbox, id, until)).await;
                return Err(e);
            }
            Ok(())
        }
        .await;
        let dropped = {
            let mut index = self.index.lock().await;
            index.writing.remove(&key);
            io?;
            index.remove_if(mailbox, &meta);
            let (_, dropped) = index.add_tombstone(key, now, self.limits.max_mailbox_entries);
            dropped
        };
        // A refreshed tombstone with the same expiry shares the marker just written; keep it.
        let stale: Vec<(Key, u64)> = dropped
            .into_iter()
            .filter(|entry| *entry != (key, until))
            .collect();
        self.remove_markers(&stale).await;
        Ok(())
    }

    fn marker_path(&self, mailbox: &MailboxId, id: &[u8; 32], until: u64) -> PathBuf {
        self.mailbox_dir(mailbox)
            .join(format!("{}.{until}.del", hex::encode(id)))
    }

    async fn write_marker(
        &self,
        mailbox: &MailboxId,
        id: &[u8; 32],
        until: u64,
    ) -> Result<(), StoreError> {
        let dir = self.mailbox_dir(mailbox);
        tokio::fs::create_dir_all(&dir).await?;
        let path = self.marker_path(mailbox, id, until);
        let written = async {
            tokio::fs::File::create(&path).await?.sync_all().await?;
            tokio::fs::File::open(&dir).await?.sync_all().await
        }
        .await;
        if let Err(e) = written {
            let _ = tokio::fs::remove_file(&path).await;
            return Err(e.into());
        }
        Ok(())
    }

    async fn remove_markers(&self, dropped: &[(Key, u64)]) {
        for ((mailbox, id), until) in dropped {
            let _ = tokio::fs::remove_file(self.marker_path(mailbox, id, *until)).await;
        }
    }

    /// Deletes every envelope whose TTL has passed, prunes emptied mailbox directories and
    /// lapsed tombstones. Per-file failures are logged and retried on the next sweep. Returns
    /// how many envelopes were removed.
    pub async fn sweep_expired(&self, now: u64) -> usize {
        let lapsed: Vec<(Key, u64)>;
        let expired: Vec<(MailboxId, EnvelopeMeta)> = {
            let mut index = self.index.lock().await;
            lapsed = index.prune_tombstones(now);
            index
                .mailboxes
                .iter()
                .flat_map(|(mb, v)| {
                    v.entries
                        .values()
                        .filter(|m| m.expires_at <= now)
                        .map(|m| (*mb, *m))
                })
                .collect()
        };
        self.remove_markers(&lapsed).await;
        for ((mailbox, _), _) in &lapsed {
            // Fails harmlessly while the directory still holds envelopes or other markers.
            let _ = tokio::fs::remove_dir(self.mailbox_dir(mailbox)).await;
        }
        let mut removed = Vec::with_capacity(expired.len());
        for (mailbox, meta) in expired {
            match remove_file_if_present(&self.envelope_path(&mailbox, &meta)).await {
                Ok(()) => removed.push((mailbox, meta)),
                Err(e) => tracing::warn!(error = %e, "failed to remove expired envelope"),
            }
        }
        let mut emptied = Vec::new();
        {
            let mut index = self.index.lock().await;
            for (mailbox, meta) in &removed {
                if index.remove_if(mailbox, meta) && !index.mailboxes.contains_key(mailbox) {
                    emptied.push(*mailbox);
                }
            }
        }
        for mailbox in emptied {
            let _ = tokio::fs::remove_dir(self.mailbox_dir(&mailbox)).await;
        }
        removed.len()
    }

    pub async fn total_bytes(&self) -> u64 {
        self.index.lock().await.total_bytes
    }

    pub async fn total_entries(&self) -> usize {
        self.index.lock().await.total_entries
    }
}

/// Ensures `root` is a spool before anything in it is scanned or deleted.
///
/// A fresh or empty directory gets the marker. An older spool (mailbox directories but no
/// marker, from a version that predates it) is adopted, so an upgrade starts cleanly. Anything
/// else is refused: the startup scan removes unrecognised files inside mailbox directories, and
/// that must never happen to a directory the operator did not mean to point at the spool.
async fn claim_directory(root: &Path) -> Result<(), StoreError> {
    let marker = root.join(MARKER_FILE);
    match tokio::fs::metadata(&marker).await {
        Ok(meta) if meta.is_file() => return Ok(()),
        Ok(_) => return Err(StoreError::NotASpool(root.to_path_buf())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let mut entries = tokio::fs::read_dir(root).await?;
    while let Some(entry) = entries.next_entry().await? {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            return Err(StoreError::NotASpool(root.to_path_buf()));
        };
        if name == MARKER_FILE {
            continue;
        }
        // A mailbox directory from a spool that predates the marker.
        if MailboxId::from_hex(name).is_err() || !entry.file_type().await?.is_dir() {
            return Err(StoreError::NotASpool(root.to_path_buf()));
        }
    }
    tokio::fs::write(&marker, b"scrip-spool\n").await?;
    Ok(())
}

async fn scan_mailbox(
    dir: &Path,
    mailbox: MailboxId,
    now: u64,
    index: &mut Index,
) -> std::io::Result<()> {
    let mut files = tokio::fs::read_dir(dir).await?;
    while let Some(file) = files.next_entry().await? {
        // Tombstone markers: `<id>.<until>.del`. Live ones are restored, lapsed ones removed.
        if let Some((id, until)) = file.file_name().to_str().and_then(parse_marker_name) {
            // Several markers for one id (a crash between writing a refresh and removing the
            // old one): keep the longest-lived.
            let key = (mailbox, id);
            let known = index.tombstones.get(&key).copied();
            if until <= now || known.is_some_and(|k| k >= until) {
                remove_logged(&file.path()).await;
            } else {
                if let Some(k) = known {
                    index.forget_tombstone(&key);
                    remove_logged(&dir.join(format!("{}.{k}.del", hex::encode(id)))).await;
                }
                index.restore_tombstone(key, until);
            }
            continue;
        }
        let parsed = file.file_name().to_str().and_then(parse_file_name);
        let size = file.metadata().await.map(|m| m.len()).unwrap_or(0);
        let keep = parsed
            .filter(|(_, expires_at)| *expires_at > now)
            .filter(|_| usize::try_from(size).is_ok_and(is_well_formed_len));
        let Some((id, expires_at)) = keep else {
            remove_logged(&file.path()).await;
            continue;
        };
        let meta = EnvelopeMeta {
            id,
            size,
            expires_at,
        };
        // Two files for one envelope (a crash mid-replace): keep the later expiry, drop the other.
        let existing = index
            .mailboxes
            .get(&mailbox)
            .and_then(|mb| mb.entries.get(&id))
            .copied();
        match existing {
            Some(old) if old.expires_at >= expires_at => remove_logged(&file.path()).await,
            Some(old) => {
                remove_logged(&dir.join(format!("{}.{}", hex::encode(id), old.expires_at))).await;
                index.insert(mailbox, meta);
            }
            None => index.insert(mailbox, meta),
        }
    }
    // A crash after a delete wrote its marker but before it unlinked the envelope: finish it.
    let deleted: Vec<EnvelopeMeta> = index
        .mailboxes
        .get(&mailbox)
        .map(|mb| {
            mb.entries
                .values()
                .filter(|m| index.is_tombstoned(&(mailbox, m.id), now))
                .copied()
                .collect()
        })
        .unwrap_or_default();
    for meta in deleted {
        remove_logged(&dir.join(format!("{}.{}", hex::encode(meta.id), meta.expires_at))).await;
        index.remove_if(&mailbox, &meta);
    }
    Ok(())
}

async fn remove_logged(path: &Path) {
    if let Err(e) = tokio::fs::remove_file(path).await {
        tracing::warn!(path = %path.display(), error = %e, "failed to remove stale spool file");
    }
}

async fn remove_file_if_present(path: &Path) -> Result<(), StoreError> {
    match tokio::fs::remove_file(path).await {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

fn parse_marker_name(name: &str) -> Option<([u8; 32], u64)> {
    parse_file_name(name.strip_suffix(".del")?)
}

fn parse_file_name(name: &str) -> Option<([u8; 32], u64)> {
    let (id_hex, expires) = name.split_once('.')?;
    let mut id = [0u8; 32];
    hex::decode_to_slice(id_hex, &mut id).ok()?;
    Some((id, expires.parse().ok()?))
}

#[cfg(test)]
mod tests {
    use scrip_proto::envelope::sealed_len;

    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    const MB_A: MailboxId = MailboxId([1; 32]);
    const MB_B: MailboxId = MailboxId([2; 32]);

    /// Smallest well-formed envelope size, so files survive the restart shape check.
    fn env(fill: u8) -> Vec<u8> {
        vec![fill; sealed_len(0)]
    }

    fn limits(envelopes_per_mailbox: u64, total_envelopes: u64, max_entries: usize) -> StoreLimits {
        let one = u64::try_from(sealed_len(0)).unwrap_or(u64::MAX);
        StoreLimits {
            max_mailbox_bytes: envelopes_per_mailbox * one,
            max_mailbox_entries: max_entries,
            max_total_bytes: total_envelopes * one,
            max_total_entries: 10_000,
        }
    }

    #[tokio::test]
    async fn open_marks_a_fresh_directory_and_accepts_it_again() -> TestResult {
        let dir = tempfile::tempdir()?;
        Store::open(dir.path(), limits(1, 1, 1), 0).await?;
        assert!(dir.path().join(MARKER_FILE).is_file());
        // A marker plus unrelated files is fine: they are not touched by the scan.
        std::fs::write(dir.path().join("notes.txt"), b"keep me")?;
        Store::open(dir.path(), limits(1, 1, 1), 0).await?;
        assert_eq!(std::fs::read(dir.path().join("notes.txt"))?, b"keep me");
        Ok(())
    }

    #[tokio::test]
    async fn open_refuses_a_non_empty_directory_without_a_marker() -> TestResult {
        let dir = tempfile::tempdir()?;
        std::fs::write(dir.path().join("notes.txt"), b"keep me")?;
        let before = std::fs::read_dir(dir.path())?.count();
        assert!(matches!(
            Store::open(dir.path(), limits(1, 1, 1), 0).await,
            Err(StoreError::NotASpool(path)) if path == dir.path()
        ));
        // Nothing was deleted or created.
        assert_eq!(std::fs::read_dir(dir.path())?.count(), before);
        assert_eq!(std::fs::read(dir.path().join("notes.txt"))?, b"keep me");
        assert!(!dir.path().join(MARKER_FILE).exists());
        Ok(())
    }

    #[tokio::test]
    async fn open_adopts_an_existing_mailbox_directory_without_a_marker() -> TestResult {
        let dir = tempfile::tempdir()?;
        let mb_dir = dir.path().join(MB_A.to_hex());
        std::fs::create_dir(&mb_dir)?;
        let id = *blake3::hash(&env(1)).as_bytes();
        std::fs::write(mb_dir.join(format!("{}.1000", hex::encode(id))), env(1))?;
        // A regular file named like a mailbox is not an upgrade case.
        std::fs::write(dir.path().join(MB_B.to_hex()), b"not a mailbox")?;
        assert!(matches!(
            Store::open(dir.path(), limits(10, 10, 10), 0).await,
            Err(StoreError::NotASpool(_))
        ));
        std::fs::remove_file(dir.path().join(MB_B.to_hex()))?;

        let store = Store::open(dir.path(), limits(10, 10, 10), 0).await?;
        assert!(dir.path().join(MARKER_FILE).is_file());
        let listed = store.list(&MB_A, 0).await;
        assert_eq!(listed.len(), 1);
        assert_eq!(store.get(&MB_A, &listed[0].id, 0).await?, env(1));
        Ok(())
    }

    #[test]
    fn parses_only_well_formed_names() {
        let id = [0xAB; 32];
        assert_eq!(
            parse_file_name(&format!("{}.42", hex::encode(id))),
            Some((id, 42))
        );
        assert_eq!(
            parse_file_name(&format!("{}.abcd.tmp", hex::encode(id))),
            None
        );
        assert_eq!(parse_file_name("abc.42"), None);
        assert_eq!(parse_file_name("noext"), None);
    }

    #[tokio::test]
    async fn put_is_idempotent_and_enforces_byte_entry_and_disk_quotas() -> TestResult {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path(), limits(2, 3, 10), 0).await?;
        let a = store.put(MB_A, &env(1), 100, 0).await?;
        assert_eq!(store.put(MB_A, &env(1), 100, 0).await?, a);
        store.put(MB_A, &env(2), 100, 0).await?;
        assert!(matches!(
            store.put(MB_A, &env(3), 100, 0).await,
            Err(StoreError::MailboxFull)
        ));
        store.put(MB_B, &env(4), 100, 0).await?;
        assert!(matches!(
            store.put(MB_B, &env(5), 100, 0).await,
            Err(StoreError::DiskFull)
        ));
        // Failed reservations are fully released.
        assert_eq!(store.total_bytes().await, 3 * u64::try_from(sealed_len(0))?);

        let capped = Store::open(dir.path().join("c"), limits(100, 100, 1), 0).await?;
        capped.put(MB_A, &env(1), 100, 0).await?;
        assert!(matches!(
            capped.put(MB_A, &env(2), 100, 0).await,
            Err(StoreError::MailboxFull)
        ));
        Ok(())
    }

    #[tokio::test]
    async fn retry_after_expiry_restores_but_live_retry_never_extends() -> TestResult {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path(), limits(10, 10, 10), 0).await?;
        store.put(MB_A, &env(1), 100, 0).await?;
        // Retried after expiry but before any sweep: visible again with the new TTL.
        let again = store.put(MB_A, &env(1), 300, 200).await?;
        assert_eq!(again.expires_at, 300);
        assert_eq!(store.list(&MB_A, 200).await, [again]);
        // A live retry is a no-op: the hard TTL cannot be pushed out by re-uploading.
        assert_eq!(store.put(MB_A, &env(1), 900, 250).await?, again);
        assert_eq!(store.total_bytes().await, u64::try_from(sealed_len(0))?);
        Ok(())
    }

    #[tokio::test]
    async fn failed_stale_unlink_releases_reservation_and_keeps_entry_tracked() -> TestResult {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path(), limits(10, 10, 1), 0).await?;
        let first = store.put(MB_A, &env(1), 100, 0).await?;
        // Make the expired file impossible to unlink: replace it with a non-empty directory.
        let path = store.envelope_path(&MB_A, &first);
        std::fs::remove_file(&path)?;
        std::fs::create_dir(&path)?;
        std::fs::write(path.join("x"), b"x")?;
        assert!(matches!(
            store.put(MB_A, &env(1), 300, 200).await,
            Err(StoreError::Io(_))
        ));
        // Nothing leaked: the expired entry is still accounted for and the sweeper owns it.
        assert_eq!(store.total_bytes().await, u64::try_from(sealed_len(0))?);
        assert!(store.mailbox_exists(&MB_A).await);
        std::fs::remove_dir_all(&path)?;
        assert_eq!(store.sweep_expired(200).await, 1);
        assert_eq!(store.total_bytes().await, 0);
        store.put(MB_A, &env(2), 300, 200).await?;
        Ok(())
    }

    #[tokio::test]
    async fn concurrent_put_delete_sweep_never_orphans_files() -> TestResult {
        let dir = tempfile::tempdir()?;
        let store = std::sync::Arc::new(Store::open(dir.path(), limits(100, 100, 100), 0).await?);
        for round in 0..50u64 {
            let now = round * 10;
            let body = env(u8::try_from(round % 7).unwrap_or(0));
            // Bodies repeat every 7 rounds; a recently deleted one is tombstoned, which is fine.
            match store.put(MB_A, &body, now + 5, now).await {
                Ok(_) | Err(StoreError::Deleted) => {}
                Err(e) => return Err(e.into()),
            }
            let id = *blake3::hash(&body).as_bytes();
            let (s1, s2, s3) = (store.clone(), store.clone(), store.clone());
            let (b1, b2) = (body.clone(), body.clone());
            let put_live =
                tokio::spawn(async move { s1.put(MB_A, &b1, now + 50, now + 1).await.map(|_| ()) });
            let put_stale =
                tokio::spawn(async move { s2.put(MB_A, &b2, now + 60, now + 6).await.map(|_| ()) });
            let del = tokio::spawn(async move {
                let _ = s3.delete(&MB_A, &id, 0).await;
                s3.sweep_expired(now + 6).await;
            });
            let _ = put_live.await?;
            let _ = put_stale.await?;
            del.await?;
        }
        // Every file on disk must be in the index, and the index must survive a restart intact.
        let before = store.list(&MB_A, 0).await;
        let files = std::fs::read_dir(dir.path().join(MB_A.to_hex())).map_or(0, |d| d.count());
        assert_eq!(files, before.len());
        drop(store);
        let reopened = Store::open(dir.path(), limits(100, 100, 100), 0).await?;
        assert_eq!(reopened.list(&MB_A, 0).await, before);
        Ok(())
    }

    #[tokio::test]
    async fn delete_frees_quota_and_prunes_directory() -> TestResult {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path(), limits(1, 10, 10), 0).await?;
        let meta = store.put(MB_A, &env(1), 100, 0).await?;
        store.delete(&MB_A, &meta.id, 0).await?;
        assert!(!store.mailbox_exists(&MB_A).await);
        // The tombstone marker keeps the directory until it lapses; the sweeper then prunes it.
        assert!(dir.path().join(MB_A.to_hex()).exists());
        store.sweep_expired(TOMBSTONE_SECS + 1).await;
        assert!(!dir.path().join(MB_A.to_hex()).exists());
        assert!(matches!(
            store.delete(&MB_A, &meta.id, 0).await,
            Err(StoreError::NotFound)
        ));
        store.put(MB_A, &env(2), 100, 0).await?;
        Ok(())
    }

    #[tokio::test]
    async fn expired_envelopes_are_hidden_then_swept_with_their_directory() -> TestResult {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path(), limits(10, 10, 10), 0).await?;
        let short = store.put(MB_A, &env(1), 10, 0).await?;
        store.put(MB_B, &env(2), 10, 0).await?;
        store.put(MB_A, &env(3), 1000, 0).await?;
        assert_eq!(store.list(&MB_A, 10).await.len(), 1);
        assert!(matches!(
            store.get(&MB_A, &short.id, 10).await,
            Err(StoreError::NotFound)
        ));
        assert_eq!(store.sweep_expired(10).await, 2);
        assert_eq!(store.total_bytes().await, u64::try_from(sealed_len(0))?);
        assert!(!dir.path().join(MB_B.to_hex()).exists());
        assert!(!store.mailbox_exists(&MB_B).await);
        Ok(())
    }

    #[tokio::test]
    async fn concurrent_identical_puts_store_once() -> TestResult {
        let dir = tempfile::tempdir()?;
        let store = std::sync::Arc::new(Store::open(dir.path(), limits(10, 10, 10), 0).await?);
        let tasks: Vec<_> = (0..8)
            .map(|_| {
                let store = store.clone();
                tokio::spawn(async move { store.put(MB_A, &env(7), 100, 0).await })
            })
            .collect();
        for t in tasks {
            // Losers of the race are told an identical upload is already in progress.
            match t.await? {
                Ok(_) | Err(StoreError::InProgress) => {}
                Err(e) => return Err(e.into()),
            }
        }
        assert_eq!(store.list(&MB_A, 0).await.len(), 1);
        assert_eq!(store.total_bytes().await, u64::try_from(sealed_len(0))?);
        let files = std::fs::read_dir(dir.path().join(MB_A.to_hex()))?.count();
        assert_eq!(files, 1);
        Ok(())
    }

    #[tokio::test]
    async fn reopen_rebuilds_index_and_drops_expired_torn_and_temp_files() -> TestResult {
        let dir = tempfile::tempdir()?;
        {
            let store = Store::open(dir.path(), limits(10, 10, 10), 0).await?;
            store.put(MB_A, &env(1), 1000, 0).await?;
            store.put(MB_A, &env(2), 50, 0).await?;
        }
        let mb_dir = dir.path().join(MB_A.to_hex());
        let stray = mb_dir.join("deadbeef.0011.tmp");
        tokio::fs::write(&stray, b"partial").await?;
        let torn = mb_dir.join(format!("{}.9999", hex::encode([9u8; 32])));
        tokio::fs::write(&torn, b"short").await?;
        // A hex-named regular file at the root must not abort startup.
        tokio::fs::write(dir.path().join(MB_B.to_hex()), b"oops").await?;

        let store = Store::open(dir.path(), limits(10, 10, 10), 100).await?;
        let listed = store.list(&MB_A, 100).await;
        assert_eq!(listed.len(), 1);
        assert_eq!(store.get(&MB_A, &listed[0].id, 100).await?, env(1));
        assert!(!stray.exists());
        assert!(!torn.exists());
        Ok(())
    }

    #[tokio::test]
    async fn deleted_envelopes_cannot_be_resurrected_by_replay() -> TestResult {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path(), limits(10, 10, 10), 0).await?;
        let meta = store.put(MB_A, &env(1), 1000, 0).await?;
        store.delete(&MB_A, &meta.id, 100).await?;
        assert!(matches!(
            store.put(MB_A, &env(1), 1000, 150).await,
            Err(StoreError::Deleted)
        ));
        // Once the tombstone lapses the same bytes may be stored again (a fresh, signed upload).
        assert_eq!(store.sweep_expired(100 + TOMBSTONE_SECS).await, 0);
        store
            .put(
                MB_A,
                &env(1),
                100 + TOMBSTONE_SECS + 500,
                100 + TOMBSTONE_SECS,
            )
            .await?;
        Ok(())
    }

    #[tokio::test]
    async fn global_entry_cap_limits_file_count() -> TestResult {
        let dir = tempfile::tempdir()?;
        let mut l = limits(100, 100, 100);
        l.max_total_entries = 2;
        let store = Store::open(dir.path(), l, 0).await?;
        store.put(MB_A, &env(1), 100, 0).await?;
        store.put(MB_B, &env(2), 100, 0).await?;
        assert!(matches!(
            store.put(MB_B, &env(3), 100, 0).await,
            Err(StoreError::DiskFull)
        ));
        assert_eq!(store.total_entries().await, 2);
        Ok(())
    }

    #[tokio::test]
    async fn duplicate_files_on_restart_are_counted_once() -> TestResult {
        let dir = tempfile::tempdir()?;
        let meta = {
            let store = Store::open(dir.path(), limits(10, 10, 10), 0).await?;
            store.put(MB_A, &env(1), 500, 0).await?
        };
        // Simulate a crash mid-replace leaving a second copy with another expiry.
        let mb_dir = dir.path().join(MB_A.to_hex());
        let first = mb_dir.join(format!("{}.500", hex::encode(meta.id)));
        let second = mb_dir.join(format!("{}.900", hex::encode(meta.id)));
        std::fs::copy(&first, &second)?;
        let store = Store::open(dir.path(), limits(10, 10, 10), 0).await?;
        assert_eq!(store.total_bytes().await, u64::try_from(sealed_len(0))?);
        assert_eq!(store.total_entries().await, 1);
        assert_eq!(store.list(&MB_A, 0).await[0].expires_at, 900);
        assert!(!first.exists());
        Ok(())
    }

    #[tokio::test]
    async fn identical_uploads_never_write_concurrently() -> TestResult {
        let dir = tempfile::tempdir()?;
        let store = std::sync::Arc::new(Store::open(dir.path(), limits(10, 10, 10), 0).await?);
        let tasks: Vec<_> = (0..8)
            .map(|i| {
                let store = store.clone();
                tokio::spawn(async move { store.put(MB_A, &env(7), 100 + i, 0).await })
            })
            .collect();
        let mut ok = 0;
        for t in tasks {
            match t.await? {
                Ok(_) => ok += 1,
                Err(StoreError::InProgress) => {}
                Err(e) => return Err(e.into()),
            }
        }
        assert!(ok >= 1);
        assert_eq!(store.total_entries().await, 1);
        let files = std::fs::read_dir(dir.path().join(MB_A.to_hex()))?.count();
        assert_eq!(files, 1);
        Ok(())
    }

    #[tokio::test]
    async fn tombstones_use_their_own_mailbox_budget_only() -> TestResult {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path(), limits(100, 100, 3), 0).await?;
        // Mailbox B burns one envelope; its tombstone must survive A's churn.
        let b = store.put(MB_B, &env(99), 1000, 0).await?;
        store.delete(&MB_B, &b.id, 0).await?;
        // A churns through its own budget: three deletes leave three live tombstones...
        for fill in 1..=3u8 {
            let meta = store.put(MB_A, &env(fill), 1000, 0).await?;
            store.delete(&MB_A, &meta.id, 0).await?;
        }
        // ...which hold A's slots until they lapse, without affecting B.
        assert!(matches!(
            store.put(MB_A, &env(4), 1000, 0).await,
            Err(StoreError::MailboxFull)
        ));
        store.put(MB_B, &env(5), 1000, 0).await?;
        assert!(store.index.lock().await.is_tombstoned(&(MB_B, b.id), 0));
        // Once they lapse, A may upload again and the global count is back to live entries.
        let later = TOMBSTONE_SECS + 1;
        store.put(MB_A, &env(4), later + 1000, later).await?;
        assert_eq!(store.total_entries().await, 2);
        Ok(())
    }

    #[tokio::test]
    async fn tombstones_survive_a_restart() -> TestResult {
        let dir = tempfile::tempdir()?;
        let meta = {
            let store = Store::open(dir.path(), limits(10, 10, 10), 0).await?;
            let meta = store.put(MB_A, &env(1), 1000, 0).await?;
            store.delete(&MB_A, &meta.id, 100).await?;
            meta
        };
        let store = Store::open(dir.path(), limits(10, 10, 10), 150).await?;
        assert!(matches!(
            store.put(MB_A, &env(1), 1000, 150).await,
            Err(StoreError::Deleted)
        ));
        // After it lapses, a restart clears the marker and the bytes may be stored again.
        let later = 100 + TOMBSTONE_SECS + 1;
        let store = Store::open(dir.path(), limits(10, 10, 10), later).await?;
        store.put(MB_A, &env(1), later + 1000, later).await?;
        assert!(store.get(&MB_A, &meta.id, later).await.is_ok());
        Ok(())
    }

    fn marker_files(dir: &Path) -> std::io::Result<Vec<String>> {
        let mut out = Vec::new();
        for mb in std::fs::read_dir(dir)? {
            let mb = mb?;
            if !mb.file_type()?.is_dir() {
                continue;
            }
            for f in std::fs::read_dir(mb.path())? {
                let name = f?.file_name().to_string_lossy().into_owned();
                if name.ends_with(".del") {
                    out.push(name);
                }
            }
        }
        Ok(out)
    }

    #[tokio::test]
    async fn uploads_remove_markers_of_lapsed_tombstones() -> TestResult {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path(), limits(10, 10, 10), 0).await?;
        let meta = store.put(MB_A, &env(1), 1000, 0).await?;
        store.delete(&MB_A, &meta.id, 100).await?;
        assert_eq!(marker_files(dir.path())?.len(), 1);
        let later = 100 + TOMBSTONE_SECS + 1;
        store.put(MB_B, &env(2), later + 1000, later).await?;
        assert!(marker_files(dir.path())?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn restart_keeps_the_longest_lived_of_duplicate_markers() -> TestResult {
        let dir = tempfile::tempdir()?;
        let id = {
            let store = Store::open(dir.path(), limits(10, 10, 10), 0).await?;
            let meta = store.put(MB_A, &env(1), 1000, 0).await?;
            store.delete(&MB_A, &meta.id, 100).await?;
            // A stale shorter-lived marker for the same id, as a crash could leave behind.
            store.write_marker(&MB_A, &meta.id, 150).await?;
            meta.id
        };
        let store = Store::open(dir.path(), limits(10, 10, 10), 120).await?;
        assert_eq!(
            store
                .index
                .lock()
                .await
                .tombstones
                .get(&(MB_A, id))
                .copied(),
            Some(100 + TOMBSTONE_SECS)
        );
        assert_eq!(marker_files(dir.path())?.len(), 1);
        // Still refused after the stale marker's expiry would have passed.
        assert!(matches!(
            store.put(MB_A, &env(1), 1000, 200).await,
            Err(StoreError::Deleted)
        ));
        Ok(())
    }

    #[tokio::test]
    async fn an_upload_is_refused_while_its_delete_is_in_flight() -> TestResult {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path(), limits(10, 10, 10), 0).await?;
        let meta = store.put(MB_A, &env(1), 1000, 0).await?;
        store.index.lock().await.writing.insert((MB_A, meta.id));
        assert!(matches!(
            store.delete(&MB_A, &meta.id, 100).await,
            Err(StoreError::InProgress)
        ));
        store.index.lock().await.writing.remove(&(MB_A, meta.id));
        store.delete(&MB_A, &meta.id, 100).await?;
        assert!(!store.index.lock().await.writing.contains(&(MB_A, meta.id)));
        assert!(matches!(
            store.get(&MB_A, &meta.id, 100).await,
            Err(StoreError::NotFound)
        ));
        Ok(())
    }

    #[tokio::test]
    async fn restart_finishes_a_delete_interrupted_after_its_marker() -> TestResult {
        let dir = tempfile::tempdir()?;
        let id = {
            let store = Store::open(dir.path(), limits(10, 10, 10), 0).await?;
            let meta = store.put(MB_A, &env(1), 1000, 0).await?;
            // The marker is durable but the envelope was never unlinked.
            store
                .write_marker(&MB_A, &meta.id, 100 + TOMBSTONE_SECS)
                .await?;
            meta.id
        };
        let store = Store::open(dir.path(), limits(10, 10, 10), 120).await?;
        assert!(store.list(&MB_A, 120).await.is_empty());
        assert!(matches!(
            store.get(&MB_A, &id, 120).await,
            Err(StoreError::NotFound)
        ));
        assert_eq!(store.total_entries().await, 1, "only the tombstone remains");
        Ok(())
    }
}
