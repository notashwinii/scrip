//! Content-addressed file storage: the bytes of file items, kept in an `iroh-blobs` store under
//! `<data_dir>/blobs` (a private `0700` directory).
//!
//! A file item's content record carries a [`BlobRef`] (BLAKE3 hash and size), bound to the item
//! by its content commitment; the bytes themselves live here. Every blob this device keeps is
//! held by a named tag `item:<uuid>` per file item that references it, and nothing else keeps a
//! blob alive: [`BlobStore::sync_tags`] makes the tags match the file items whose content this
//! device retains (see [`crate::Engine::retained_blobs`]), and the store's garbage collector
//! deletes every untagged blob within [`BLOB_GC_INTERVAL`]. So burning an item, or its content
//! expiring past the grace period, removes its file bytes too, while a late pin within the grace
//! period still saves them (the tag is kept as long as the content is).
//!
//! Small blobs are not inlined into the store's database: every blob is its own file, so
//! deleting one deletes its bytes rather than leaving them in free database pages.
//!
//! Serving is narrower than keeping: the store also holds the set of hashes it may serve, each
//! with the time its item leaves the feed ([`crate::engine::FileBlob::visible_until`]), refreshed
//! whenever tags are reconciled. Expired items stay on disk through the grace period but are not
//! served.
//!
//! Imports and downloads stop while the disk has less than [`MIN_FREE_SPACE`] free.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use iroh_blobs::api::blobs::BlobReader;
use iroh_blobs::api::proto::BlobStatus;
use iroh_blobs::api::{Store, TempTag};
use iroh_blobs::store::GcConfig;
use iroh_blobs::store::fs::FsStore;
use iroh_blobs::store::fs::options::{InlineOptions, Options};
use iroh_blobs::store::mem::MemStore;
use iroh_blobs::{Hash, HashAndFormat};

use crate::engine::FileBlob;
use crate::error::{CoreError, Result};
use crate::files::{MAX_FILE_SIZE, format_size};
use crate::model::BlobRef;

/// How often unreferenced blobs are deleted from disk.
pub const BLOB_GC_INTERVAL: Duration = Duration::from_secs(5);
/// Prefix of the tag that keeps an item's blob: `item:<uuid>`.
const ITEM_TAG_PREFIX: &str = "item:";
/// Prefix of the provisional tag holding an imported blob until its item exists:
/// `pending:<hash>`. One left behind by a crash is removed by the next reconcile.
const PENDING_TAG_PREFIX: &str = "pending:";
/// Free disk space imports and downloads always leave (spec §6.7).
pub const MIN_FREE_SPACE: u64 = 512 * 1024 * 1024;
/// While importing, free space is re-checked every this many bytes.
const SPACE_CHECK_EVERY: u64 = 16 * 1024 * 1024;

pub(crate) fn blob_err<E: std::fmt::Display>(e: E) -> CoreError {
    CoreError::Blob(e.to_string())
}

/// The store hash for a lowercase or uppercase hex BLAKE3 hash.
pub fn parse_hash(hex_hash: &str) -> Result<Hash> {
    let mut bytes = [0u8; 32];
    hex::decode_to_slice(hex_hash, &mut bytes)
        .map_err(|_| CoreError::Invalid("malformed blob hash".into()))?;
    Ok(Hash::from_bytes(bytes))
}

/// This device's blob store. Cheap to clone; clones share the store.
#[derive(Clone)]
pub struct BlobStore {
    store: Store,
    /// Keeps the concrete store (and its runtime) alive.
    _owner: Arc<dyn std::any::Any + Send + Sync>,
    /// Serializes tag changes that depend on engine state (adding an item and tagging its blob;
    /// reconciling tags with retained items), so a reconcile can never untag a blob whose item
    /// was created after it read the engine.
    tags: Arc<tokio::sync::Mutex<()>>,
    /// Hashes that may be served: per hash, the items referencing it and when each leaves the
    /// feed. Only hashes whose bytes are fully here are listed.
    servable: Arc<RwLock<HashMap<Hash, HashMap<String, i64>>>>,
    /// The store's directory, for free-space checks (`None` in memory).
    dir: Option<PathBuf>,
}

impl std::fmt::Debug for BlobStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BlobStore").finish_non_exhaustive()
    }
}

impl BlobStore {
    /// Opens (or creates) the store in `dir`, created `0700` if missing.
    pub async fn open(dir: &Path) -> Result<Self> {
        Self::open_with(dir, BLOB_GC_INTERVAL).await
    }

    /// Like [`BlobStore::open`] with a custom garbage-collection interval (tests).
    pub async fn open_with(dir: &Path, gc_interval: Duration) -> Result<Self> {
        prepare_dir(dir)?;
        let mut options = Options::new(dir);
        options.inline = InlineOptions::NO_INLINE;
        options.gc = Some(GcConfig {
            interval: gc_interval,
            add_protected: None,
        });
        let fs = FsStore::load_with_opts(dir.join("blobs.db"), options)
            .await
            .map_err(blob_err)?;
        let mut store = Self::wrap((*fs).clone(), Arc::new(fs));
        store.dir = Some(dir.to_owned());
        Ok(store)
    }

    /// A store in memory (tests and devices without persistent storage).
    pub fn memory(gc_interval: Duration) -> Self {
        let mem = MemStore::new_with_opts(iroh_blobs::store::mem::Options {
            gc_config: Some(GcConfig {
                interval: gc_interval,
                add_protected: None,
            }),
        });
        Self::wrap((*mem).clone(), Arc::new(mem))
    }

    fn wrap(store: Store, owner: Arc<dyn std::any::Any + Send + Sync>) -> Self {
        Self {
            store,
            _owner: owner,
            tags: Arc::default(),
            servable: Arc::default(),
            dir: None,
        }
    }

    pub(crate) fn store(&self) -> &Store {
        &self.store
    }

    pub(crate) fn tag_lock(&self) -> &tokio::sync::Mutex<()> {
        &self.tags
    }

    /// Whether `hash` belongs to a file item that is visible at `now_ms`.
    pub fn is_servable(&self, hash: &Hash, now_ms: i64) -> bool {
        self.servable.read().is_ok_and(|s| {
            s.get(hash)
                .is_some_and(|items| items.values().any(|until| *until > now_ms))
        })
    }

    /// Stops serving the blobs of `item_ids` at once (they were burned), whatever later
    /// reconciling does or fails to do.
    pub fn revoke_items(&self, item_ids: &[String]) {
        if let Ok(mut set) = self.servable.write() {
            set.retain(|_, items| {
                items.retain(|id, _| !item_ids.contains(id));
                !items.is_empty()
            });
        }
    }

    /// Allows serving `hash` for `item_id` until `until` (its bytes were just stored here).
    pub(crate) fn allow(&self, hash: Hash, item_id: &str, until: i64) {
        if let Ok(mut set) = self.servable.write() {
            set.entry(hash)
                .or_default()
                .insert(item_id.to_owned(), until);
        }
    }

    /// Replaces the servable set with `files` whose bytes are fully here.
    async fn set_servable(&self, files: &[FileBlob]) -> Result<()> {
        let mut next: HashMap<Hash, HashMap<String, i64>> = HashMap::new();
        for f in files {
            if let Ok(hash) = parse_hash(&f.blob.hash)
                && self.has(&f.blob).await?
            {
                next.entry(hash)
                    .or_default()
                    .insert(f.item_id.clone(), f.visible_until);
            }
        }
        if let Ok(mut set) = self.servable.write() {
            *set = next;
        }
        Ok(())
    }

    /// Free bytes on the store's disk (`None` when unknown, e.g. in memory).
    pub fn free_space(&self) -> Option<u64> {
        free_space(self.dir.as_deref()?)
    }

    /// Refuses when storing `incoming` more bytes would leave less than [`MIN_FREE_SPACE`].
    pub fn check_space(&self, incoming: u64) -> Result<()> {
        match self.free_space() {
            Some(free) if free < incoming.saturating_add(MIN_FREE_SPACE) => {
                Err(CoreError::Invalid(format!(
                    "not enough free disk space ({} free; {} must stay free)",
                    format_size(free),
                    format_size(MIN_FREE_SPACE)
                )))
            }
            _ => Ok(()),
        }
    }

    /// Streams `data` into the store, refusing more than [`MAX_FILE_SIZE`] bytes. The returned
    /// temporary tag keeps the blob until it is tagged for an item (or dropped).
    pub async fn import<S>(&self, data: S) -> Result<(TempTag, BlobRef)>
    where
        S: Stream<Item = std::io::Result<Bytes>> + Send + 'static,
    {
        self.check_space(0)?;
        let seen = Arc::new(AtomicU64::new(0));
        let counter = seen.clone();
        let no_space = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let out_of_space = no_space.clone();
        let dir = self.dir.clone();
        let limited = data.map(move |chunk| {
            let chunk = chunk?;
            let len = u64::try_from(chunk.len()).unwrap_or(u64::MAX);
            let before = counter.fetch_add(len, Ordering::Relaxed);
            let total = before.saturating_add(len);
            if total > MAX_FILE_SIZE {
                return Err(std::io::Error::other("file too large"));
            }
            if before / SPACE_CHECK_EVERY != total / SPACE_CHECK_EVERY
                && dir
                    .as_deref()
                    .and_then(free_space)
                    .is_some_and(|free| free < MIN_FREE_SPACE)
            {
                out_of_space.store(true, Ordering::Relaxed);
                return Err(std::io::Error::other("disk almost full"));
            }
            Ok(chunk)
        });
        let added = self
            .store
            .blobs()
            .add_stream(limited)
            .await
            .temp_tag()
            .await;
        if no_space.load(Ordering::Relaxed) {
            return Err(CoreError::Invalid(format!(
                "not enough free disk space ({} must stay free)",
                format_size(MIN_FREE_SPACE)
            )));
        }
        if seen.load(Ordering::Relaxed) > MAX_FILE_SIZE {
            return Err(CoreError::Invalid(format!(
                "file is larger than the {} limit",
                format_size(MAX_FILE_SIZE)
            )));
        }
        let tag = added.map_err(blob_err)?;
        let size = match self
            .store
            .blobs()
            .status(tag.hash())
            .await
            .map_err(blob_err)?
        {
            BlobStatus::Complete { size } => size,
            _ => return Err(CoreError::Blob("import did not complete".into())),
        };
        let blob = BlobRef {
            hash: tag.hash().to_hex(),
            size,
        };
        Ok((tag, blob))
    }

    /// Whether the complete blob is stored here with exactly the size `blob` names.
    pub async fn has(&self, blob: &BlobRef) -> Result<bool> {
        let hash = parse_hash(&blob.hash)?;
        Ok(matches!(
            self.store.blobs().status(hash).await.map_err(blob_err)?,
            BlobStatus::Complete { size } if size == blob.size
        ))
    }

    /// Reads a complete blob.
    pub async fn reader(&self, blob: &BlobRef) -> Result<BlobReader> {
        if !self.has(blob).await? {
            return Err(CoreError::Invalid("the file is not on this device".into()));
        }
        Ok(self.store.blobs().reader(parse_hash(&blob.hash)?))
    }

    /// Reads a whole complete blob into memory (tests and small files).
    pub async fn read_to_vec(&self, blob: &BlobRef) -> Result<Vec<u8>> {
        use tokio::io::AsyncReadExt;
        let mut out = Vec::new();
        self.reader(blob).await?.read_to_end(&mut out).await?;
        Ok(out)
    }

    /// Protects `hash` from garbage collection while the returned tag lives (e.g. while it is
    /// being downloaded).
    pub(crate) async fn protect(&self, hash: Hash) -> Result<TempTag> {
        self.store
            .tags()
            .temp_tag(HashAndFormat::raw(hash))
            .await
            .map_err(blob_err)
    }

    /// Keeps `hash` provisionally, before its item exists, so a failure between creating the
    /// item and tagging it never leaves an item without bytes. Callers hold
    /// [`BlobStore::tag_lock`].
    pub(crate) async fn tag_pending(&self, hash: Hash) -> Result<()> {
        self.store
            .tags()
            .set(
                format!("{PENDING_TAG_PREFIX}{}", hash.to_hex()),
                HashAndFormat::raw(hash),
            )
            .await
            .map_err(blob_err)
    }

    /// Drops the provisional tag of `hash`.
    pub(crate) async fn untag_pending(&self, hash: Hash) -> Result<()> {
        self.store
            .tags()
            .delete(format!("{PENDING_TAG_PREFIX}{}", hash.to_hex()))
            .await
            .map(|_| ())
            .map_err(blob_err)
    }

    /// Keeps `hash` for `item_id`. Callers hold [`BlobStore::tag_lock`].
    pub(crate) async fn tag(&self, item_id: &str, hash: Hash) -> Result<()> {
        self.store
            .tags()
            .set(
                format!("{ITEM_TAG_PREFIX}{item_id}"),
                HashAndFormat::raw(hash),
            )
            .await
            .map_err(blob_err)
    }

    /// Makes the item tags match `files` (the retained file items): drops every tag for an item
    /// not among them (or pointing at another hash), so the collector deletes those bytes,
    /// re-tags kept blobs that are stored but lost their tag, then drops provisional tags left
    /// by an interrupted import (their items, if created, were just re-tagged), and refreshes
    /// the servable set. Callers hold [`BlobStore::tag_lock`] from reading `files` until this
    /// returns. Returns how many item tags were dropped.
    pub(crate) async fn sync_tags(&self, files: &[FileBlob]) -> Result<usize> {
        let keep: HashMap<String, BlobRef> = files
            .iter()
            .map(|f| (f.item_id.clone(), f.blob.clone()))
            .collect();
        let mut tagged: HashMap<String, Hash> = HashMap::new();
        let mut stale = Vec::new();
        let mut tags = self
            .store
            .tags()
            .list_prefix(ITEM_TAG_PREFIX)
            .await
            .map_err(blob_err)?;
        while let Some(tag) = tags.next().await {
            let tag = tag.map_err(blob_err)?;
            let name = String::from_utf8_lossy(tag.name.as_ref()).into_owned();
            let item = name.strip_prefix(ITEM_TAG_PREFIX).unwrap_or_default();
            let wanted = keep
                .get(item)
                .is_some_and(|b| parse_hash(&b.hash).is_ok_and(|h| h == tag.hash));
            if wanted {
                tagged.insert(item.to_owned(), tag.hash);
            } else {
                stale.push(tag.name);
            }
        }
        for name in &stale {
            self.store.tags().delete(name).await.map_err(blob_err)?;
        }
        for (item, blob) in &keep {
            if !tagged.contains_key(item) && self.has(blob).await? {
                self.tag(item, parse_hash(&blob.hash)?).await?;
            }
        }
        self.store
            .tags()
            .delete_prefix(PENDING_TAG_PREFIX)
            .await
            .map_err(blob_err)?;
        self.set_servable(files).await?;
        Ok(stale.len())
    }

    /// Item ids whose blobs are currently tagged (diagnostics and tests).
    pub async fn tagged_items(&self) -> Result<Vec<String>> {
        let mut out = Vec::new();
        let mut tags = self
            .store
            .tags()
            .list_prefix(ITEM_TAG_PREFIX)
            .await
            .map_err(blob_err)?;
        while let Some(tag) = tags.next().await {
            let tag = tag.map_err(blob_err)?;
            let name = String::from_utf8_lossy(tag.name.as_ref()).into_owned();
            if let Some(item) = name.strip_prefix(ITEM_TAG_PREFIX) {
                out.push(item.to_owned());
            }
        }
        Ok(out)
    }

    /// Flushes and stops the store.
    pub async fn shutdown(&self) -> Result<()> {
        self.store.shutdown().await.map_err(blob_err)
    }
}

/// Overwrites every regular file under `dir` with zeros, syncs it, and only then unlinks it and
/// removes the directories (symlinks and other special entries are only unlinked, never
/// followed). Blocking: call it off the async runtime. Used when a device leaves: unlinking
/// alone leaves the bytes on disk, while this gives the platform a chance to drop them
/// (copy-on-write filesystems and flash translation layers may still retain copies; best effort,
/// never a guarantee).
pub fn shred_dir(dir: &Path) -> Result<()> {
    use std::io::Write;

    fn walk(dir: &Path) -> std::io::Result<bool> {
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e),
        };
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            let meta = std::fs::symlink_metadata(&path)?;
            if meta.file_type().is_dir() {
                walk(&path)?;
                let _ = std::fs::remove_dir(&path);
            } else if !meta.file_type().is_file() {
                // A symlink, socket or other special entry: never followed or written, only
                // unlinked, so the directory can still be removed.
                let _ = std::fs::remove_file(&path);
            } else {
                if let Ok(file) = std::fs::OpenOptions::new().write(true).open(&path) {
                    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
                    let zeros = [0u8; 64 * 1024];
                    let mut written = 0u64;
                    let mut file = file;
                    while written < len {
                        let n = usize::try_from((len - written).min(zeros.len() as u64))
                            .unwrap_or(zeros.len());
                        if file.write_all(&zeros[..n]).is_err() {
                            break;
                        }
                        written += n as u64;
                    }
                    let _ = file.flush();
                    let _ = file.sync_all();
                    let _ = file.set_len(0);
                }
                let _ = std::fs::remove_file(&path);
            }
        }
        Ok(true)
    }

    walk(dir).map_err(CoreError::from)?;
    match std::fs::remove_dir(dir) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

#[cfg(all(test, unix))]
mod shred_tests {
    use super::*;

    #[test]
    fn shredding_removes_files_symlinks_and_directories_without_following_links() -> Result<()> {
        let root = tempfile::tempdir()?;
        let outside = root.path().join("outside");
        std::fs::write(&outside, b"keep me")?;
        let dir = root.path().join("blobs");
        std::fs::create_dir_all(dir.join("nested"))?;
        std::fs::write(dir.join("nested").join("blob"), b"secret bytes")?;
        std::os::unix::fs::symlink(&outside, dir.join("link"))?;
        shred_dir(&dir)?;
        assert!(!dir.exists());
        assert_eq!(std::fs::read(&outside)?, b"keep me");
        // A missing directory is fine.
        shred_dir(&dir)?;
        Ok(())
    }
}

#[cfg(unix)]
fn free_space(dir: &Path) -> Option<u64> {
    let stat = rustix::fs::statvfs(dir).ok()?;
    Some(stat.f_bavail.saturating_mul(stat.f_frsize))
}

#[cfg(not(unix))]
fn free_space(_dir: &Path) -> Option<u64> {
    None
}

/// Creates `dir` as a private directory, refusing a symlink or another user's directory.
#[cfg(unix)]
fn prepare_dir(dir: &Path) -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => return Err(e.into()),
        _ => {}
    }
    let meta = std::fs::symlink_metadata(dir)?;
    if !meta.file_type().is_dir() {
        return Err(CoreError::Invalid(
            "blob directory must be a real directory, not a symlink".into(),
        ));
    }
    if meta.uid() != rustix::process::geteuid().as_raw() {
        return Err(CoreError::Invalid(
            "blob directory is owned by another user".into(),
        ));
    }
    if meta.mode() & 0o077 != 0 {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn prepare_dir(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one_chunk(data: &[u8]) -> impl Stream<Item = std::io::Result<Bytes>> + Send + 'static {
        futures_util::stream::iter(vec![Ok(Bytes::copy_from_slice(data))])
    }

    #[tokio::test]
    async fn imports_are_content_addressed_and_readable() -> Result<()> {
        let store = BlobStore::memory(BLOB_GC_INTERVAL);
        let (_tag, blob) = store.import(one_chunk(b"hello blobs")).await?;
        assert_eq!(blob.hash, blake3::hash(b"hello blobs").to_hex().to_string());
        assert_eq!(blob.size, 11);
        assert!(store.has(&blob).await?);
        assert_eq!(store.read_to_vec(&blob).await?, b"hello blobs");
        // The size must match exactly.
        assert!(
            !store
                .has(&BlobRef {
                    size: 12,
                    ..blob.clone()
                })
                .await?
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_failing_source_stores_nothing() -> Result<()> {
        let store = BlobStore::memory(BLOB_GC_INTERVAL);
        let broken = futures_util::stream::iter(vec![
            Ok(Bytes::from_static(b"partial")),
            Err(std::io::Error::other("cut off")),
        ]);
        assert!(store.import(broken).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn untagged_blobs_are_collected_and_tagged_ones_kept() -> Result<()> {
        let store = BlobStore::memory(Duration::from_millis(50));
        let (keep_tag, kept) = store.import(one_chunk(b"keep me")).await?;
        let (drop_tag, dropped) = store.import(one_chunk(b"drop me")).await?;
        let item = "0190a1b2-0000-7000-8000-000000000001";
        // Provisionally kept (an import whose item was never tagged), then reconciled.
        store.tag_pending(keep_tag.hash()).await?;
        store
            .tag("0190a1b2-0000-7000-8000-000000000002", drop_tag.hash())
            .await?;
        drop((keep_tag, drop_tag));
        let keep = [FileBlob {
            item_id: item.to_owned(),
            blob: kept.clone(),
            pinned: false,
            visible_until: 100,
        }];
        assert_eq!(store.sync_tags(&keep).await?, 1);
        assert_eq!(store.tagged_items().await?, vec![item.to_owned()]);
        let hash = parse_hash(&kept.hash)?;
        assert!(store.is_servable(&hash, 99));
        assert!(!store.is_servable(&hash, 100), "not served once expired");
        assert!(!store.is_servable(&parse_hash(&dropped.hash)?, 0));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while store.has(&dropped).await? {
            assert!(tokio::time::Instant::now() < deadline, "never collected");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(store.has(&kept).await?);
        Ok(())
    }

    #[tokio::test]
    async fn space_checks_keep_a_reserve() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let free = free_space(dir.path()).ok_or(CoreError::Invalid("statvfs".into()))?;
        assert!(free > 0);
        let mut store = BlobStore::memory(BLOB_GC_INTERVAL);
        assert!(
            store.check_space(u64::MAX).is_ok(),
            "unknown free space never blocks"
        );
        store.dir = Some(dir.path().to_owned());
        assert!(store.check_space(u64::MAX - MIN_FREE_SPACE).is_err());
        Ok(())
    }

    #[test]
    fn hashes_parse_from_hex_only() {
        assert!(parse_hash(&"ab".repeat(32)).is_ok());
        assert!(parse_hash("../etc").is_err());
        assert!(parse_hash(&"zz".repeat(32)).is_err());
    }
}
