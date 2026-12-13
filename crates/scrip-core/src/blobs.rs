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

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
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

use crate::error::{CoreError, Result};
use crate::files::{MAX_FILE_SIZE, format_size};
use crate::model::BlobRef;

/// How often unreferenced blobs are deleted from disk.
pub const BLOB_GC_INTERVAL: Duration = Duration::from_secs(5);
/// Prefix of the tag that keeps an item's blob: `item:<uuid>`.
const ITEM_TAG_PREFIX: &str = "item:";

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
    /// One download at a time.
    fetching: Arc<tokio::sync::Mutex<()>>,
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
        Ok(Self::wrap((*fs).clone(), Arc::new(fs)))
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
            fetching: Arc::default(),
        }
    }

    pub(crate) fn store(&self) -> &Store {
        &self.store
    }

    pub(crate) fn tag_lock(&self) -> &tokio::sync::Mutex<()> {
        &self.tags
    }

    pub(crate) fn fetch_lock(&self) -> &tokio::sync::Mutex<()> {
        &self.fetching
    }

    /// Streams `data` into the store, refusing more than [`MAX_FILE_SIZE`] bytes. The returned
    /// temporary tag keeps the blob until it is tagged for an item (or dropped).
    pub async fn import<S>(&self, data: S) -> Result<(TempTag, BlobRef)>
    where
        S: Stream<Item = std::io::Result<Bytes>> + Send + 'static,
    {
        let seen = Arc::new(AtomicU64::new(0));
        let counter = seen.clone();
        let limited = data.map(move |chunk| {
            let chunk = chunk?;
            let len = u64::try_from(chunk.len()).unwrap_or(u64::MAX);
            let total = counter
                .fetch_add(len, Ordering::Relaxed)
                .saturating_add(len);
            if total > MAX_FILE_SIZE {
                return Err(std::io::Error::other("file too large"));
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

    /// Makes the item tags match `keep` (item id → blob): drops every tag for an item not in
    /// `keep` (or pointing at another hash), so the collector deletes those bytes, and re-tags
    /// kept blobs that are stored but lost their tag. Callers hold [`BlobStore::tag_lock`] from
    /// reading `keep` until this returns. Returns how many tags were dropped.
    pub(crate) async fn sync_tags(&self, keep: &HashMap<String, BlobRef>) -> Result<usize> {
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
        for (item, blob) in keep {
            if !tagged.contains_key(item) && self.has(blob).await? {
                self.tag(item, parse_hash(&blob.hash)?).await?;
            }
        }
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
        store.tag(item, keep_tag.hash()).await?;
        store
            .tag("0190a1b2-0000-7000-8000-000000000002", drop_tag.hash())
            .await?;
        drop((keep_tag, drop_tag));
        let keep = HashMap::from([(item.to_owned(), kept.clone())]);
        assert_eq!(store.sync_tags(&keep).await?, 1);
        assert_eq!(store.tagged_items().await?, vec![item.to_owned()]);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while store.has(&dropped).await? {
            assert!(tokio::time::Instant::now() < deadline, "never collected");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(store.has(&kept).await?);
        Ok(())
    }

    #[test]
    fn hashes_parse_from_hex_only() {
        assert!(parse_hash(&"ab".repeat(32)).is_ok());
        assert!(parse_hash("../etc").is_err());
        assert!(parse_hash(&"zz".repeat(32)).is_err());
    }
}
