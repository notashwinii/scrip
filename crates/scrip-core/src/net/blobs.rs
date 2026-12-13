//! File bytes over `iroh_blobs::ALPN`.
//!
//! **Serving** is gated twice:
//!
//! 1. **Membership, per connection.** [`BlobGate`] checks the peer's TLS-authenticated
//!    `EndpointId` against the `devices` map before the blob protocol reads a single byte, so a
//!    device outside the mesh (or one not paired yet) is refused even if it knows a hash.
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

/// Downloads running at once (of different hashes).
pub const MAX_CONCURRENT_FETCHES: usize = 3;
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
            move |e| Ok(e.is_device(&peer))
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
    let item = match with_engine(engine, move |e| e.add(new, now_ms())).await {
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
    blobs.allow(hash, item.expires_at_ms);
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
    slots: Arc<Semaphore>,
    /// One lock per hash being fetched, so a hash is never downloaded twice at once.
    hashes: Mutex<HashMap<Hash, Arc<tokio::sync::Mutex<()>>>>,
    /// Peers with an automatic fetch running (one per peer).
    running: Mutex<HashSet<EndpointId>>,
    /// Failed downloads per item (in memory).
    failures: Mutex<HashMap<String, u32>>,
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

impl Fetcher {
    pub(super) fn new(endpoint: Endpoint, engine: SharedEngine, blobs: BlobStore) -> Self {
        Self {
            inner: Arc::new(FetcherInner {
                endpoint,
                engine,
                blobs,
                slots: Arc::new(Semaphore::new(MAX_CONCURRENT_FETCHES)),
                hashes: Mutex::default(),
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

    fn note(&self, item_id: &str, ok: bool) {
        if let Ok(mut f) = self.inner.failures.lock() {
            if ok {
                f.remove(item_id);
            } else {
                *f.entry(item_id.to_owned()).or_default() += 1;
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
        let mut conn = None;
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
            let conn = match &conn {
                Some(c) => c,
                None => conn.insert(connect(&inner.endpoint, peer.clone()).await?),
            };
            let (result, received) = self.fetch(conn, &f.item_id, &f.blob).await;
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
                    if conn.close_reason().is_some() {
                        break;
                    }
                }
            }
        }
        if let Some(conn) = conn {
            conn.close(0u32.into(), b"done");
        }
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
            let conn = match connect(&inner.endpoint, addr).await {
                Ok(c) => c,
                Err(e) => {
                    last = Some(e);
                    continue;
                }
            };
            let (result, _) = self.fetch(&conn, item_id, &blob).await;
            conn.close(0u32.into(), b"done");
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

    /// Downloads one blob over `conn` and tags it for `item_id`. Returns the outcome and the
    /// payload bytes actually received.
    async fn fetch(&self, conn: &Connection, item_id: &str, blob: &BlobRef) -> (Result<()>, u64) {
        let mut received = 0;
        let result = self.try_fetch(conn, item_id, blob, &mut received).await;
        self.note(item_id, result.is_ok());
        (result, received)
    }

    async fn try_fetch(
        &self,
        conn: &Connection,
        item_id: &str,
        blob: &BlobRef,
        received: &mut u64,
    ) -> Result<()> {
        let inner = &self.inner;
        let hash = parse_hash(&blob.hash)?;
        if blob.size == 0 {
            // Nothing to download, and an empty request is not a blob request a gate allows.
            if hash != Hash::EMPTY {
                return Err(CoreError::Invalid(
                    "an empty file must have the empty hash".into(),
                ));
            }
            let (_keep, _) = inner.blobs.import(futures_util::stream::empty()).await?;
            return tag_if_retained(&inner.engine, &inner.blobs, item_id, blob, hash).await;
        }
        let _slot = inner
            .slots
            .acquire()
            .await
            .map_err(|_| CoreError::Net("fetcher stopped".into()))?;
        let lock = {
            let mut hashes = inner
                .hashes
                .lock()
                .map_err(|_| CoreError::Net("fetcher lock poisoned".into()))?;
            hashes.entry(hash).or_default().clone()
        };
        let guard = lock.lock().await;
        let result = async {
            if !inner.blobs.has(blob).await? {
                inner.blobs.check_space(blob.size)?;
                // Held across attempts (so partial data survives) until the blob is tagged.
                let _protected = inner.blobs.protect(hash).await?;
                tokio::time::timeout(
                    FETCH_MAX_TIME,
                    download(&inner.blobs, conn, hash, blob.size, received),
                )
                .await
                .map_err(|_| CoreError::Net("file download took too long".into()))??;
                if !inner.blobs.has(blob).await? {
                    return Err(CoreError::Net(
                        "peer did not deliver the whole file at its stated size".into(),
                    ));
                }
                return tag_if_retained(&inner.engine, &inner.blobs, item_id, blob, hash).await;
            }
            tag_if_retained(&inner.engine, &inner.blobs, item_id, blob, hash).await
        }
        .await;
        drop(guard);
        if let Ok(mut hashes) = inner.hashes.lock()
            && hashes.get(&hash).is_some_and(|l| Arc::strong_count(l) <= 2)
        {
            hashes.remove(&hash);
        }
        result
    }
}

async fn connect(endpoint: &Endpoint, peer: EndpointAddr) -> Result<Connection> {
    tokio::time::timeout(CONNECT_TIMEOUT, endpoint.connect(peer, iroh_blobs::ALPN))
        .await
        .map_err(|_| CoreError::Net("peer unreachable".into()))?
        .map_err(net)
}

/// Requests the bytes of `0..size` that are still missing, resuming after stalls; adds the
/// payload bytes received to `received`.
async fn download(
    blobs: &BlobStore,
    conn: &Connection,
    hash: Hash,
    size: u64,
    received: &mut u64,
) -> Result<()> {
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
            Err(e) => {
                last_error = Some(e);
                if conn.close_reason().is_some() {
                    break;
                }
            }
        }
    }
    Err(last_error.unwrap_or_else(|| CoreError::Net("file download failed".into())))
}

/// Tags a downloaded blob for `id`, unless the item was burned or dropped meanwhile.
async fn tag_if_retained(
    engine: &SharedEngine,
    blobs: &BlobStore,
    id: &str,
    blob: &BlobRef,
    hash: Hash,
) -> Result<()> {
    let _tags = blobs.tag_lock().lock().await;
    let still = with_engine(engine, {
        let (id, blob) = (id.to_owned(), blob.clone());
        move |e| Ok(e.retained_blobs(now_ms())?.get(&id) == Some(&blob))
    })
    .await?;
    if still {
        blobs.tag(id, hash).await?;
    }
    Ok(())
}
