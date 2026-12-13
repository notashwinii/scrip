//! File bytes over `iroh_blobs::ALPN`, gated twice:
//!
//! 1. **Membership, per connection.** [`BlobGate`] checks the peer's TLS-authenticated
//!    `EndpointId` against the `devices` map before the blob protocol reads a single byte, so a
//!    device outside the mesh (or one not paired yet) is refused even if it knows a hash.
//! 2. **Retention, per request.** Every get request is intercepted (the provider's
//!    [`RequestMode::Intercept`] hook) and allowed only for a plain blob request (no hash
//!    sequences, so a stored file can never be used as a list of other hashes to serve) whose
//!    hash belongs to a file item this device currently retains content for
//!    ([`Engine::retained_blobs`]). The store is never a generic content oracle: bytes of burned,
//!    expired or unknown items are refused even to members. Other request kinds (get-many,
//!    push, observe) are disabled.
//!
//! Fetching is the reverse: after a sync, the initiator downloads the blobs of visible file items
//! it has content for but no bytes, newest first, up to
//! [`AUTO_FETCH_BUDGET`](crate::files::AUTO_FETCH_BUDGET) bytes per sync;
//! the responder does the same in the background. Larger files are fetched on demand
//! ([`MeshNode::fetch_file`](super::MeshNode::fetch_file)). Each download requests exactly the
//! byte range `0..BlobRef.size`, is verified by BLAKE3 (Bao) as it streams in, and counts only if
//! the stored blob is then complete with exactly that size, so a peer cannot make this device
//! download more than the item claims.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use futures_util::Stream;
use iroh::endpoint::Connection;
use iroh::protocol::{AcceptError, ProtocolHandler};
use iroh::{Endpoint, EndpointAddr};
use iroh_blobs::Hash;
use iroh_blobs::api::Store;
use iroh_blobs::protocol::{ChunkRanges, ChunkRangesExt, GetRequest};
use iroh_blobs::provider::events::{
    AbortReason, ConnectMode, EventMask, EventSender, ObserveMode, ProviderMessage, RequestMode,
    ThrottleMode,
};
use tokio::sync::Semaphore;

use super::{CONNECT_TIMEOUT, SharedEngine, net, refuse, with_engine};
use crate::blobs::{BlobStore, parse_hash};
use crate::engine::now_ms;
use crate::error::{CoreError, Result};
use crate::files::{guess_mime, sanitize_file_name};
use crate::model::{BlobRef, Item, NewItem};

/// Concurrent inbound blob connections.
const MAX_INBOUND_BLOB: usize = 8;
/// Longest an inbound blob connection is served (members are trusted, but nothing is forever).
const BLOB_SERVE_TIMEOUT: Duration = Duration::from_secs(3 * 60 * 60);
/// Slowest transfer rate a download may average before it is abandoned (plus a fixed allowance).
const MIN_FETCH_RATE: u64 = 128 * 1024;
const FETCH_ALLOWANCE: Duration = Duration::from_secs(60);

/// How long a download of `size` bytes may take.
fn fetch_timeout(size: u64) -> Duration {
    FETCH_ALLOWANCE + Duration::from_secs(size / MIN_FETCH_RATE)
}

/// The blob protocol handler: refuses non-members, then serves only authorized requests.
#[derive(Debug, Clone)]
pub(super) struct BlobGate {
    engine: SharedEngine,
    store: Store,
    events: EventSender,
    slots: Arc<Semaphore>,
}

impl BlobGate {
    /// Builds the gate and starts the task that authorizes each request.
    pub(super) fn new(engine: SharedEngine, blobs: &BlobStore) -> Self {
        let mask = EventMask {
            connected: ConnectMode::None,
            get: RequestMode::Intercept,
            get_many: RequestMode::Disabled,
            push: RequestMode::Disabled,
            observe: ObserveMode::Disabled,
            throttle: ThrottleMode::None,
        };
        let (events, requests) = EventSender::channel(32, mask);
        tokio::spawn(authorize_requests(engine.clone(), requests));
        Self {
            engine,
            store: blobs.store().clone(),
            events,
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
        let serve = iroh_blobs::provider::handle_connection(
            connection.clone(),
            self.store.clone(),
            self.events.clone(),
        );
        if tokio::time::timeout(BLOB_SERVE_TIMEOUT, serve)
            .await
            .is_err()
        {
            refuse(&connection, b"too long");
        }
        Ok(())
    }
}

/// Answers each intercepted get request: only plain blob requests for retained files pass.
/// Anything else that asks for a decision is refused by dropping its reply channel.
async fn authorize_requests(
    engine: SharedEngine,
    mut requests: tokio::sync::mpsc::Receiver<ProviderMessage>,
) {
    while let Some(message) = requests.recv().await {
        if let ProviderMessage::GetRequestReceived(msg) = message {
            let request = &msg.inner.request;
            let allowed = request.ranges.is_blob() && is_retained(&engine, request.hash).await;
            let verdict = if allowed {
                Ok(())
            } else {
                Err(AbortReason::Permission)
            };
            msg.tx.send(verdict).await.ok();
        }
    }
}

async fn is_retained(engine: &SharedEngine, hash: Hash) -> bool {
    with_engine(engine, move |e| {
        Ok(e.retained_blobs(now_ms())?
            .values()
            .any(|b| parse_hash(&b.hash).is_ok_and(|h| h == hash)))
    })
    .await
    .unwrap_or(false)
}

/// Makes the blob store's tags match the file items this device retains, so bytes of burned or
/// garbage-collected items are deleted by the store's collector. Returns how many were dropped.
pub(super) async fn reconcile(engine: &SharedEngine, blobs: &BlobStore) -> Result<usize> {
    let _tags = blobs.tag_lock().lock().await;
    let keep = with_engine(engine, |e| e.retained_blobs(now_ms())).await?;
    blobs.sync_tags(&keep).await
}

/// Imports a file and creates its item. The name is sanitized (never a path) and the MIME type
/// guessed from its extension.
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
    let _tags = blobs.tag_lock().lock().await;
    let new = NewItem::File { name, mime, blob };
    let item = with_engine(engine, move |e| e.add(new, now_ms())).await?;
    blobs.tag(&item.id, keep.hash()).await?;
    Ok(item)
}

/// Downloads from `peer` the blobs of visible file items that this device has content for but
/// not the bytes, newest first, skipping any that would take the total past `budget` bytes.
/// With `only`, just that item's blob. Returns how many blobs were stored.
pub(super) async fn fetch_missing(
    endpoint: &Endpoint,
    engine: &SharedEngine,
    blobs: &BlobStore,
    peer: EndpointAddr,
    budget: u64,
    only: Option<&str>,
) -> Result<usize> {
    let wanted = with_engine(engine, |e| e.wanted_blobs(now_ms())).await?;
    let mut todo = Vec::new();
    let mut planned = 0u64;
    for (id, blob) in wanted {
        if only.is_some_and(|o| o != id) || blobs.has(&blob).await? {
            continue;
        }
        if blob.size > budget.saturating_sub(planned) {
            continue;
        }
        planned += blob.size;
        todo.push((id, blob));
    }
    if todo.is_empty() {
        return Ok(0);
    }
    let conn = tokio::time::timeout(CONNECT_TIMEOUT, endpoint.connect(peer, iroh_blobs::ALPN))
        .await
        .map_err(|_| CoreError::Net("peer unreachable".into()))?
        .map_err(net)?;
    let mut stored = 0;
    let mut last_error = None;
    for (id, blob) in todo {
        match fetch_one(&conn, engine, blobs, &id, &blob).await {
            Ok(()) => stored += 1,
            Err(e) => {
                tracing::debug!(item = %id, error = %e, "file download failed");
                last_error = Some(e);
                if conn.close_reason().is_some() {
                    break;
                }
            }
        }
    }
    conn.close(0u32.into(), b"done");
    match (stored, last_error) {
        (0, Some(e)) => Err(e),
        _ => Ok(stored),
    }
}

async fn fetch_one(
    conn: &Connection,
    engine: &SharedEngine,
    blobs: &BlobStore,
    id: &str,
    blob: &BlobRef,
) -> Result<()> {
    let hash = parse_hash(&blob.hash)?;
    let _one_at_a_time = blobs.fetch_lock().lock().await;
    if blobs.has(blob).await? {
        return tag_if_retained(engine, blobs, id, blob, hash).await;
    }
    // Held until the blob is tagged, so the collector cannot sweep it in between.
    let _protected = blobs.protect(hash).await?;
    let request = GetRequest::builder()
        .root(ChunkRanges::bytes(..blob.size))
        .build(hash);
    tokio::time::timeout(
        fetch_timeout(blob.size),
        blobs.store().remote().execute_get(conn.clone(), request),
    )
    .await
    .map_err(|_| CoreError::Net("file download timed out".into()))?
    .map_err(net)?;
    if !blobs.has(blob).await? {
        return Err(CoreError::Net(
            "peer did not deliver the whole file at its stated size".into(),
        ));
    }
    tag_if_retained(engine, blobs, id, blob, hash).await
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn download_time_limits_scale_with_size() {
        assert_eq!(fetch_timeout(0), FETCH_ALLOWANCE);
        assert!(fetch_timeout(crate::files::MAX_FILE_SIZE) > Duration::from_secs(8000));
    }
}
