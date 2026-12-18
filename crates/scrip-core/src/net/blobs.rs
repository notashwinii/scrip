//! File bytes over `iroh_blobs::ALPN`.
//!
//! **Serving** is gated twice:
//!
//! 1. **Membership, per connection.** [`BlobGate`] checks the peer's TLS-authenticated
//!    `EndpointId` against the signed membership ledger ([`crate::ledger`]) before the blob
//!    protocol reads a single byte, so a device outside the mesh (one never admitted, removed,
//!    or not paired yet) is refused even if it knows a hash.
//! 2. **Visibility, per request.** Every get request is intercepted (the provider's
//!    [`RequestMode::InterceptLog`] hook) and allowed only for a plain blob request (no hash
//!    sequences, so a stored file can never be used as a list of other hashes to serve) whose
//!    hash belongs to a file item that is in the feed right now
//!    ([`BlobStore::is_servable`], an in-memory set refreshed whenever tags change). Bytes of
//!    burned, expired (even within the local grace period), or unknown items are refused even to
//!    members. Get-many, push and observe requests are disabled.
//!
//! Inbound load is bounded: at most [`MAX_INBOUND_BLOB`] connections, [`MAX_REQUESTS_PER_CONN`]
//! concurrent requests per connection and [`MAX_INBOUND_REQUESTS`] overall (each slot is held
//! until its transfer ends). A connection is closed when it has no request open for
//! [`IDLE_CONNECTION`], or when an open request makes no progress for [`SERVE_STALL`].
//!
//! **Fetching** never holds up a sync: after each sync (either side) a background task downloads
//! the blobs of visible file items this device has content for but no bytes, newest first and
//! least-failed first, spending at most [`AUTO_FETCH_BUDGET`] bytes actually received per run,
//! and only while unpinned files here total under [`AUTO_FETCH_QUOTA`] and the disk keeps
//! [`crate::blobs::MIN_FREE_SPACE`] free. An item whose download failed [`MAX_AUTO_FAILURES`]
//! times is left for an explicit fetch ([`MeshNode::fetch_file`](super::MeshNode::fetch_file),
//! used by `grab`/`get`), which also handles files over the budget. Downloads of different
//! hashes run concurrently (at most [`MAX_CONCURRENT_FETCHES`]); two fetches of one hash never
//! overlap. Each download requests only the missing bytes within `0..BlobRef.size`, is verified
//! by BLAKE3 (Bao) as it streams, is abandoned after [`FETCH_STALL`] without progress (and
//! resumed, keeping what arrived, up to [`FETCH_ATTEMPTS`] times), and counts only if the blob is
//! then complete at exactly the stated size, so a peer cannot make this device download more
//! than the item claims.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use iroh::endpoint::Connection;
use iroh::protocol::{AcceptError, ProtocolHandler};
use iroh::{Endpoint, EndpointAddr, EndpointId};
use iroh_blobs::Hash;
use iroh_blobs::api::remote::GetProgressItem;
use iroh_blobs::protocol::{ChunkRanges, ChunkRangesExt, GetRequest};
use iroh_blobs::provider::events::{
    AbortReason, ConnectMode, EventMask, EventSender, ObserveMode, ProviderMessage, RequestMode,
    ThrottleMode,
};
use tokio::sync::Semaphore;

use super::{CONNECT_TIMEOUT, SharedEngine, endpoint_addr, net, refuse, with_engine};
use crate::blobs::{BlobStore, parse_hash};
use crate::engine::{FileBlob, now_ms};
use crate::error::{CoreError, Result};
use crate::files::{AUTO_FETCH_BUDGET, MAX_FILE_SIZE, format_size, guess_mime, sanitize_file_name};
use crate::model::{BlobRef, Item, NewItem};

/// Concurrent inbound blob connections.
pub const MAX_INBOUND_BLOB: usize = 8;
/// Concurrent requests served on one connection.
pub const MAX_REQUESTS_PER_CONN: usize = 4;
/// Concurrent requests served overall.
pub const MAX_INBOUND_REQUESTS: usize = 16;
/// A connection with no open request is closed after this long.
pub const IDLE_CONNECTION: Duration = Duration::from_secs(10);
/// A request whose transfer makes no progress for this long gets its connection closed.
pub const SERVE_STALL: Duration = Duration::from_secs(60);
/// Longest any inbound blob connection lives.
const BLOB_SERVE_TIMEOUT: Duration = Duration::from_secs(6 * 60 * 60);
/// How often the connection watchdog looks.
const WATCHDOG_TICK: Duration = Duration::from_millis(500);

/// Background downloads running at once (of different hashes).
pub const MAX_CONCURRENT_FETCHES: usize = 3;
/// Explicit downloads (`grab`/`get`) running at once, on top of the background ones.
pub const MAX_EXPLICIT_FETCHES: usize = 2;
/// A download with no progress for this long is abandoned (and possibly resumed).
pub const FETCH_STALL: Duration = Duration::from_secs(60);
/// Attempts per download; each resumes with the bytes still missing.
pub const FETCH_ATTEMPTS: u32 = 3;
/// Longest one download may take in total, however steady.
const FETCH_MAX_TIME: Duration = Duration::from_secs(6 * 60 * 60);
/// After this many failed downloads an item is no longer fetched automatically.
pub const MAX_AUTO_FAILURES: u32 = 3;
/// Automatic downloads stop while unpinned files on this device total this much; larger
/// collections are fetched on demand.
pub const AUTO_FETCH_QUOTA: u64 = 2 * 1024 * 1024 * 1024;

// ---- serving ----------------------------------------------------------------------------

/// Open requests and last activity of one inbound connection.
#[derive(Debug)]
struct ConnState {
    active: usize,
    last: Instant,
}

type Conns = Arc<Mutex<HashMap<u64, ConnState>>>;

fn touch(conns: &Conns, id: u64, delta: isize) {
    if let Ok(mut conns) = conns.lock()
        && let Some(c) = conns.get_mut(&id)
    {
        c.active = c.active.saturating_add_signed(delta);
        c.last = Instant::now();
    }
}

/// The blob protocol handler: refuses non-members, then serves only authorized requests.
#[derive(Debug, Clone)]
pub(super) struct BlobGate {
    engine: SharedEngine,
    blobs: BlobStore,
    events: EventSender,
    conns: Conns,
    slots: Arc<Semaphore>,
}

impl BlobGate {
    /// Builds the gate and starts the task that authorizes each request.
    pub(super) fn new(engine: SharedEngine, blobs: &BlobStore) -> Self {
        let mask = EventMask {
            connected: ConnectMode::None,
            get: RequestMode::InterceptLog,
            get_many: RequestMode::Disabled,
            push: RequestMode::Disabled,
            observe: ObserveMode::Disabled,
            throttle: ThrottleMode::None,
        };
        let (events, requests) = EventSender::channel(32, mask);
        let conns: Conns = Arc::default();
        tokio::spawn(authorize_requests(blobs.clone(), conns.clone(), requests));
        Self {
            engine,
            blobs: blobs.clone(),
            events,
            conns,
            slots: Arc::new(Semaphore::new(MAX_INBOUND_BLOB)),
        }
    }
}

impl ProtocolHandler for BlobGate {
    async fn accept(&self, connection: Connection) -> std::result::Result<(), AcceptError> {
        let peer = hex::encode(connection.remote_id().as_bytes());
        let member = with_engine(&self.engine, {
            let peer = peer.clone();
            // A device the mesh removed (it stopped before that epoch) serves nothing.
            move |e| Ok(e.is_device(&peer) && !e.is_stopped())
        })
        .await
        .map_err(AcceptError::from_err)?;
        if !member {
            refuse(&connection, b"not a mesh member");
            return Err(AcceptError::from_err(CoreError::NotAMember(peer)));
        }
        let Ok(_slot) = self.slots.clone().try_acquire_owned() else {
            refuse(&connection, b"busy");
            return Err(AcceptError::from_err(CoreError::Net(
                "too many inbound file transfers".into(),
            )));
        };
        // The provider identifies connections by this id in its request events.
        let id = connection.stable_id() as u64;
        if let Ok(mut conns) = self.conns.lock() {
            conns.insert(
                id,
                ConnState {
                    active: 0,
                    last: Instant::now(),
                },
            );
        }
        let serve = iroh_blobs::provider::handle_connection(
            connection.clone(),
            self.blobs.store().clone(),
            self.events.clone(),
        );
        let reason = tokio::select! {
            () = serve => None,
            why = watchdog(&self.conns, id) => Some(why),
            () = tokio::time::sleep(BLOB_SERVE_TIMEOUT) => Some(&b"too long"[..]),
        };
        if let Some(why) = reason {
            refuse(&connection, why);
        }
        if let Ok(mut conns) = self.conns.lock() {
            conns.remove(&id);
        }
        Ok(())
    }
}

/// Resolves once connection `id` should be closed: idle with no request, or stalled.
async fn watchdog(conns: &Conns, id: u64) -> &'static [u8] {
    loop {
        tokio::time::sleep(WATCHDOG_TICK).await;
        let Ok(conns) = conns.lock() else {
            return b"internal error";
        };
        let Some(c) = conns.get(&id) else {
            return b"gone";
        };
        if c.active == 0 && c.last.elapsed() > IDLE_CONNECTION {
            return b"idle";
        }
        if c.active > 0 && c.last.elapsed() > SERVE_STALL {
            return b"stalled";
        }
    }
}

/// Answers each intercepted get request: only plain blob requests for visible files pass, and
/// only while the connection and the device have request slots free. An admitted request holds
/// its slots until the provider ends its transfer. Anything else that asks for a decision is
/// refused by dropping its reply channel.
async fn authorize_requests(
    blobs: BlobStore,
    conns: Conns,
    mut requests: tokio::sync::mpsc::Receiver<ProviderMessage>,
) {
    let overall = Arc::new(Semaphore::new(MAX_INBOUND_REQUESTS));
    while let Some(message) = requests.recv().await {
        let ProviderMessage::GetRequestReceived(msg) = message else {
            continue;
        };
        let request = &msg.inner.request;
        let conn = msg.inner.connection_id;
        if !request.ranges.is_blob() || !blobs.is_servable(&request.hash, now_ms()) {
            msg.tx.send(Err(AbortReason::Permission)).await.ok();
            continue;
        }
        let conn_free = conns.lock().is_ok_and(|c| {
            c.get(&conn)
                .is_some_and(|s| s.active < MAX_REQUESTS_PER_CONN)
        });
        let slot = overall.clone().try_acquire_owned();
        let (true, Ok(slot)) = (conn_free, slot) else {
            msg.tx.send(Err(AbortReason::RateLimited)).await.ok();
            continue;
        };
        touch(&conns, conn, 1);
        let mut updates = msg.rx;
        msg.tx.send(Ok(())).await.ok();
        let conns = conns.clone();
        tokio::spawn(async move {
            let _slot = slot;
            // Progress events keep the connection alive; the channel closes when the
            // transfer ends.
            while let Ok(Some(_)) = updates.recv().await {
                touch(&conns, conn, 0);
            }
            touch(&conns, conn, -1);
        });
    }
}

// ---- local changes ----------------------------------------------------------------------

/// Makes the blob store's tags match the file items this device retains, so bytes of burned or
/// garbage-collected items are deleted by the store's collector, and refreshes the servable
/// set. Returns how many tags were dropped.
pub(super) async fn reconcile(engine: &SharedEngine, blobs: &BlobStore) -> Result<usize> {
    let _tags = blobs.tag_lock().lock().await;
    let files = with_engine(engine, |e| e.file_blobs(now_ms())).await?;
    blobs.sync_tags(&files).await
}

/// Imports a file and creates its item. The name is sanitized (never a path) and the MIME type
/// guessed from its extension. The blob is tagged provisionally before the item exists, so a
/// failure after creating the item still leaves its bytes in place (the next reconcile moves
/// the tag to the item).
pub(super) async fn add_file<S>(
    engine: &SharedEngine,
    blobs: &BlobStore,
    name: &str,
    author: Option<(String, Option<String>)>,
    data: S,
) -> Result<Item>
where
    S: Stream<Item = std::io::Result<Bytes>> + Send + 'static,
{
    let name = sanitize_file_name(name);
    let mime = guess_mime(&name).map(str::to_owned);
    let (keep, blob) = blobs.import(data).await?;
    let hash = keep.hash();
    let _tags = blobs.tag_lock().lock().await;
    blobs.tag_pending(hash).await?;
    let new = NewItem::File { name, mime, blob };
    let item = match with_engine(engine, move |e| match author {
        Some((author, None)) => e.add_as(new, &author, now_ms()),
        Some((author, Some(id))) => e.add_with_id(new, &author, &id, now_ms()),
        None => e.add(new, now_ms()),
    })
    .await
    {
        Ok(item) => item,
        Err(e) => {
            let _ = blobs.untag_pending(hash).await;
            return Err(e);
        }
    };
    match blobs.tag(&item.id, hash).await {
        Ok(()) => {
            let _ = blobs.untag_pending(hash).await;
        }
        Err(e) => {
            tracing::warn!(error = %e, "tagging a new file failed; the next reconcile retries")
        }
    }
    blobs.allow(hash, &item.id, item.expires_at_ms);
    Ok(item)
}

// ---- fetching ---------------------------------------------------------------------------

/// Downloads file blobs from members, in the background after syncs or on demand.
#[derive(Clone, Debug)]
pub(super) struct Fetcher {
    inner: Arc<FetcherInner>,
}

#[derive(Debug)]
struct FetcherInner {
    endpoint: Endpoint,
    engine: SharedEngine,
    blobs: BlobStore,
    /// Permits for background (automatic) downloads.
    background: Arc<Semaphore>,
    /// Permits reserved for explicit downloads (`grab`/`get`), so background work never
    /// starves them.
    explicit: Arc<Semaphore>,
    /// One lock per hash being fetched, so a hash is never downloaded twice at once.
    hashes: HashLocks,
    /// Peers with an automatic fetch running (one per peer).
    running: Mutex<HashSet<EndpointId>>,
    /// Failed downloads per item (in memory).
    failures: Mutex<HashMap<String, u32>>,
}

type HashLocks = Arc<Mutex<HashMap<Hash, Arc<tokio::sync::Mutex<()>>>>>;

/// Holds (or waits for) the lock of one hash; removes the map entry once nobody uses it, even
/// when the fetch holding it is cancelled.
struct HashLock {
    map: HashLocks,
    hash: Hash,
    lock: Option<Arc<tokio::sync::Mutex<()>>>,
    guard: Option<tokio::sync::OwnedMutexGuard<()>>,
}

impl HashLock {
    fn new(map: &HashLocks, hash: Hash) -> Self {
        let lock = map
            .lock()
            .ok()
            .map(|mut m| m.entry(hash).or_default().clone());
        Self {
            map: map.clone(),
            hash,
            lock,
            guard: None,
        }
    }

    async fn acquire(&mut self) {
        if let Some(lock) = self.lock.clone() {
            self.guard = Some(lock.lock_owned().await);
        }
    }
}

impl Drop for HashLock {
    fn drop(&mut self) {
        self.guard.take();
        self.lock.take();
        if let Ok(mut map) = self.map.lock()
            && map
                .get(&self.hash)
                .is_some_and(|l| Arc::strong_count(l) == 1)
        {
            map.remove(&self.hash);
        }
    }
}

/// Removes a peer from the running set when its automatic fetch ends.
struct Running<'a> {
    set: &'a Mutex<HashSet<EndpointId>>,
    peer: EndpointId,
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        if let Ok(mut set) = self.set.lock() {
            set.remove(&self.peer);
        }
    }
}

/// A connection to one peer, opened only when a download is ready to use it and reopened if
/// it was closed meanwhile (e.g. by the peer's idle timeout).
struct PeerConn<'a> {
    endpoint: &'a Endpoint,
    peer: EndpointAddr,
    conn: Option<Connection>,
}

impl<'a> PeerConn<'a> {
    fn new(endpoint: &'a Endpoint, peer: EndpointAddr) -> Self {
        Self {
            endpoint,
            peer,
            conn: None,
        }
    }

    async fn get(&mut self) -> Result<Connection> {
        if let Some(c) = &self.conn
            && c.close_reason().is_none()
        {
            return Ok(c.clone());
        }
        let conn = connect(self.endpoint, self.peer.clone()).await?;
        self.conn = Some(conn.clone());
        Ok(conn)
    }

    fn close(self) {
        if let Some(c) = self.conn {
            c.close(0u32.into(), b"done");
        }
    }
}

/// A failed download, and whether it says something about the peer or the file (a transfer
/// or verification failure) rather than about this device or the connection.
struct FetchError {
    error: CoreError,
    counts: bool,
}

impl FetchError {
    fn local(error: CoreError) -> Self {
        Self {
            error,
            counts: false,
        }
    }

    fn transfer(error: CoreError) -> Self {
        Self {
            error,
            counts: true,
        }
    }
}

impl From<CoreError> for FetchError {
    fn from(error: CoreError) -> Self {
        Self::local(error)
    }
}

impl Fetcher {
    pub(super) fn new(endpoint: Endpoint, engine: SharedEngine, blobs: BlobStore) -> Self {
        Self {
            inner: Arc::new(FetcherInner {
                endpoint,
                engine,
                blobs,
                background: Arc::new(Semaphore::new(MAX_CONCURRENT_FETCHES)),
                explicit: Arc::new(Semaphore::new(MAX_EXPLICIT_FETCHES)),
                hashes: HashLocks::default(),
                running: Mutex::default(),
                failures: Mutex::default(),
            }),
        }
    }

    /// How many times downloading `item_id` has failed.
    pub(super) fn failures(&self, item_id: &str) -> u32 {
        self.inner
            .failures
            .lock()
            .map_or(0, |f| f.get(item_id).copied().unwrap_or(0))
    }

    /// Hashes with a download running or waiting (diagnostics and tests).
    pub(super) fn in_flight(&self) -> usize {
        self.inner.hashes.lock().map_or(0, |m| m.len())
    }

    fn note(&self, item_id: &str, outcome: &std::result::Result<(), FetchError>) {
        if let Ok(mut f) = self.inner.failures.lock() {
            match outcome {
                Ok(()) => {
                    f.remove(item_id);
                }
                Err(e) if e.counts => *f.entry(item_id.to_owned()).or_default() += 1,
                Err(_) => {}
            }
        }
    }

    /// Starts an automatic fetch from `peer` in the background, unless one is running.
    pub(super) fn spawn_auto(&self, peer: EndpointAddr) {
        let id = peer.id;
        let fresh = self
            .inner
            .running
            .lock()
            .is_ok_and(|mut set| set.insert(id));
        if !fresh {
            return;
        }
        let this = self.clone();
        tokio::spawn(async move {
            let _running = Running {
                set: &this.inner.running,
                peer: id,
            };
            match this.auto(peer).await {
                Ok(n) if n > 0 => tracing::debug!(files = n, "fetched files after sync"),
                Ok(_) => {}
                Err(e) => tracing::debug!(error = %e, "fetching files after sync failed"),
            }
        });
    }

    /// Downloads what this device wants from `peer` within the automatic limits. Returns how
    /// many blobs were stored.
    pub(super) async fn auto(&self, peer: EndpointAddr) -> Result<usize> {
        let inner = &self.inner;
        let now = now_ms();
        let files = with_engine(&inner.engine, |e| e.file_blobs(now_ms())).await?;
        let mut unpinned_here = 0u64;
        let mut todo: Vec<(u32, FileBlob)> = Vec::new();
        for f in files {
            if inner.blobs.has(&f.blob).await? {
                if !f.pinned {
                    unpinned_here = unpinned_here.saturating_add(f.blob.size);
                }
                continue;
            }
            if f.visible_until <= now {
                continue;
            }
            let failures = self.failures(&f.item_id);
            if failures >= MAX_AUTO_FAILURES {
                tracing::debug!(item = %f.item_id, "not fetching a file that keeps failing");
                continue;
            }
            todo.push((failures, f));
        }
        // Least-failed first, then newest (already newest first, and the sort is stable).
        todo.sort_by_key(|(failures, _)| *failures);
        let mut conn = PeerConn::new(&inner.endpoint, peer);
        let mut spent = 0u64;
        let mut stored = 0;
        for (_, f) in todo {
            let size = f.blob.size;
            let skip = if size > AUTO_FETCH_BUDGET.saturating_sub(spent) {
                Some("over the automatic download budget")
            } else if !f.pinned && unpinned_here.saturating_add(size) > AUTO_FETCH_QUOTA {
                Some("over the automatic storage quota")
            } else if inner.blobs.check_space(size).is_err() {
                Some("not enough free disk space")
            } else {
                None
            };
            if let Some(why) = skip {
                tracing::info!(
                    item = %f.item_id,
                    size = %format_size(size),
                    "file not downloaded automatically ({why}); `scrip grab` fetches it"
                );
                continue;
            }
            let (result, received) = self
                .fetch(&inner.background, &mut conn, &f.item_id, &f.blob)
                .await;
            spent = spent.saturating_add(received);
            match result {
                Ok(()) => {
                    stored += 1;
                    if !f.pinned {
                        unpinned_here = unpinned_here.saturating_add(size);
                    }
                }
                Err(e) => {
                    tracing::debug!(item = %f.item_id, error = %e, "file download failed");
                    // The peer is unreachable: the rest would fail the same way.
                    let connected = conn
                        .conn
                        .as_ref()
                        .is_some_and(|c| c.close_reason().is_none());
                    if !e.counts && !connected {
                        break;
                    }
                }
            }
        }
        conn.close();
        Ok(stored)
    }

    /// Makes sure the bytes of file item `item_id` are here, downloading them (up to
    /// [`MAX_FILE_SIZE`], ignoring the automatic limits) from the first member that has them.
    pub(super) async fn fetch_file(&self, item_id: &str, own_id: &str) -> Result<()> {
        let inner = &self.inner;
        let id = item_id.to_owned();
        let (blob, peers) = with_engine(&inner.engine, move |e| {
            let blob = e
                .wanted_blobs(now_ms())?
                .into_iter()
                .find(|(i, _)| *i == id)
                .map(|(_, b)| b);
            let peers: Vec<String> = e.devices().into_iter().map(|d| d.node_id).collect();
            Ok((blob, peers))
        })
        .await?;
        let blob = blob.ok_or_else(|| {
            CoreError::Invalid("this file's details have not arrived yet; run `scrip sync`".into())
        })?;
        if blob.size > MAX_FILE_SIZE {
            return Err(CoreError::Invalid("file exceeds the size limit".into()));
        }
        if inner.blobs.has(&blob).await? {
            return Ok(());
        }
        inner.blobs.check_space(blob.size)?;
        let mut last = None;
        for peer in peers.into_iter().filter(|p| p != own_id) {
            let Ok(addr) = endpoint_addr(&peer) else {
                continue;
            };
            let mut conn = PeerConn::new(&inner.endpoint, addr);
            let (result, _) = self.fetch(&inner.explicit, &mut conn, item_id, &blob).await;
            conn.close();
            match result {
                Ok(()) => return Ok(()),
                Err(e) => last = Some(e),
            }
        }
        Err(CoreError::Net(match last {
            Some(e) => format!("no device could send this file ({e})"),
            None => "no other device could send this file".into(),
        }))
    }

    /// Downloads one blob and tags it for `item_id`, using a permit from `slots`. Returns the
    /// outcome (whose `counts` says whether it was a transfer failure) and the payload bytes
    /// actually received. Only transfer failures count against the item.
    async fn fetch(
        &self,
        slots: &Arc<Semaphore>,
        conn: &mut PeerConn<'_>,
        item_id: &str,
        blob: &BlobRef,
    ) -> (std::result::Result<(), FetchOutcome>, u64) {
        let mut received = 0;
        let result = self
            .try_fetch(slots, conn, item_id, blob, &mut received)
            .await;
        self.note(item_id, &result);
        let result = result.map_err(|e| FetchOutcome {
            counts: e.counts,
            error: e.error,
        });
        (result, received)
    }

    async fn try_fetch(
        &self,
        slots: &Arc<Semaphore>,
        conn: &mut PeerConn<'_>,
        item_id: &str,
        blob: &BlobRef,
        received: &mut u64,
    ) -> std::result::Result<(), FetchError> {
        let inner = &self.inner;
        let hash = parse_hash(&blob.hash)?;
        if blob.size == 0 {
            // Nothing to download, and an empty request is not a blob request a gate allows.
            if hash != Hash::EMPTY {
                return Err(FetchError::transfer(CoreError::Invalid(
                    "an empty file must have the empty hash".into(),
                )));
            }
            let (_keep, _) = inner.blobs.import(futures_util::stream::empty()).await?;
            return Ok(tag_if_retained(&inner.engine, &inner.blobs, item_id, blob, hash).await?);
        }
        // Wait for a slot and the hash before connecting, so no connection sits idle (the
        // serving side closes idle ones).
        let _slot = slots
            .acquire()
            .await
            .map_err(|_| CoreError::Net("fetcher stopped".into()))?;
        let mut lock = HashLock::new(&inner.hashes, hash);
        lock.acquire().await;
        // Held from before the download until after the item tag is set (it must outlive the
        // tagging below): between the two, a collector run would otherwise see neither tag and
        // delete the freshly downloaded blob. It also keeps partial data across attempts.
        let _protected = inner.blobs.protect(hash).await?;
        if !inner.blobs.has(blob).await? {
            inner.blobs.check_space(blob.size)?;
            let connection = conn.get().await?;
            tokio::time::timeout(
                FETCH_MAX_TIME,
                download(&inner.blobs, &connection, hash, blob.size, received),
            )
            .await
            .map_err(|_| {
                FetchError::transfer(CoreError::Net("file download took too long".into()))
            })??;
            if !inner.blobs.has(blob).await? {
                return Err(FetchError::transfer(CoreError::Net(
                    "peer did not deliver the whole file at its stated size".into(),
                )));
            }
        }
        Ok(tag_if_retained(&inner.engine, &inner.blobs, item_id, blob, hash).await?)
    }
}

/// Why a fetch failed, and whether it counted against the item.
#[derive(Debug)]
pub(super) struct FetchOutcome {
    pub(super) error: CoreError,
    pub(super) counts: bool,
}

impl std::fmt::Display for FetchOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.error.fmt(f)
    }
}

async fn connect(endpoint: &Endpoint, peer: EndpointAddr) -> Result<Connection> {
    tokio::time::timeout(CONNECT_TIMEOUT, endpoint.connect(peer, iroh_blobs::ALPN))
        .await
        .map_err(|_| CoreError::Net("peer unreachable".into()))?
        .map_err(net)
}

/// Requests the bytes of `0..size` that are still missing, resuming after stalls; adds the
/// payload bytes received to `received`. Errors after the connection was lost do not count
/// against the file.
async fn download(
    blobs: &BlobStore,
    conn: &Connection,
    hash: Hash,
    size: u64,
    received: &mut u64,
) -> std::result::Result<(), FetchError> {
    let remote = blobs.store().remote();
    let mut last_error = None;
    for _ in 0..FETCH_ATTEMPTS {
        let wanted = GetRequest::builder()
            .root(ChunkRanges::bytes(..size))
            .build(hash);
        let local = remote.local_for_request(wanted).await.map_err(net)?;
        if local.is_complete() {
            return Ok(());
        }
        let stream = remote.execute_get(conn.clone(), local.missing()).stream();
        let mut stream = std::pin::pin!(stream);
        let mut so_far = 0u64;
        let outcome = loop {
            match tokio::time::timeout(FETCH_STALL, stream.next()).await {
                Err(_) => break Err(CoreError::Net("file download stalled".into())),
                Ok(None) => break Err(CoreError::Net("file download ended early".into())),
                Ok(Some(GetProgressItem::Progress(total))) => {
                    *received = received.saturating_add(total.saturating_sub(so_far));
                    so_far = so_far.max(total);
                }
                Ok(Some(GetProgressItem::Done(_))) => break Ok(()),
                Ok(Some(GetProgressItem::Error(e))) => break Err(net(e)),
            }
        };
        match outcome {
            Ok(()) => return Ok(()),
            Err(e) if conn.close_reason().is_some() => return Err(FetchError::local(e)),
            Err(e) => last_error = Some(e),
        }
    }
    Err(FetchError::transfer(last_error.unwrap_or_else(|| {
        CoreError::Net("file download failed".into())
    })))
}

/// Tags a downloaded blob for `id`, unless the item was burned or dropped meanwhile, and allows
/// serving it while the item is in the feed.
async fn tag_if_retained(
    engine: &SharedEngine,
    blobs: &BlobStore,
    id: &str,
    blob: &BlobRef,
    hash: Hash,
) -> Result<()> {
    let _tags = blobs.tag_lock().lock().await;
    let file = with_engine(engine, {
        let id = id.to_owned();
        move |e| {
            Ok(e.file_blobs(now_ms())?
                .into_iter()
                .find(|f| f.item_id == id))
        }
    })
    .await?;
    if let Some(file) = file.filter(|f| f.blob == *blob) {
        blobs.tag(id, hash).await?;
        blobs.allow(hash, id, file.visible_until);
    }
    Ok(())
}
