//! Asynchronous delivery through a real Blind Spool (in process, on loopback): devices that are
//! never online together still converge, and only members' envelopes are applied.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use scrip_core::blobs::BlobStore;
use scrip_core::net::{
    APPROVAL_TIMEOUT, MeshNode, NetConfig, SharedEngine, approve_all, with_engine,
};
use scrip_core::spool::{PutOutcome, Spool, SpoolUrl};
use scrip_core::{CoreError, Engine, Item, ItemStatus, NewItem, Result, now_ms};
use scrip_proto::envelope::seal;
use scrip_proto::frames::ContentWire;
use scrip_proto::spool_payload::{SpoolBody, sign_payload};
use scrip_spool_server::http::{UPLOAD_GRACE, UploadTracker};
use scrip_spool_server::{AppState, Store, StoreLimits, router, system_clock};
use tokio::sync::Semaphore;

const POW_BITS: u32 = 8;

fn err<E: std::fmt::Display>(e: E) -> CoreError {
    CoreError::Invalid(e.to_string())
}

fn spool_app(store: Arc<Store>, audience: &str) -> axum::Router {
    router(AppState {
        store,
        pow_difficulty: POW_BITS,
        clock: system_clock(),
        audience: audience.into(),
        upload_slots: Arc::new(Semaphore::new(4)),
        uploads_per_mailbox: UploadTracker::default(),
        download_slots: Arc::new(Semaphore::new(8)),
        downloads_per_mailbox: UploadTracker::default(),
        upload_grace: UPLOAD_GRACE,
    })
}

async fn open_store(dir: &Path) -> Result<Arc<Store>> {
    let limits = StoreLimits {
        max_mailbox_bytes: 200 * 1024 * 1024,
        max_mailbox_entries: 1000,
        max_total_bytes: 1024 * 1024 * 1024,
        max_total_entries: 10_000,
    };
    Ok(Arc::new(
        Store::open(dir, limits, system_clock()())
            .await
            .map_err(err)?,
    ))
}

/// A spool on loopback whose storage can be swapped for an empty one (a spool that lost its
/// data, so mailboxes need proof of work again).
struct SpoolServer {
    url: String,
    audience: String,
    app: Arc<Mutex<axum::Router>>,
}

impl SpoolServer {
    async fn start(dir: &Path) -> Result<Self> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}", listener.local_addr()?);
        // The audience is the URL's host and its non-default (ephemeral) port.
        let audience = url.strip_prefix("http://").unwrap_or(&url).to_owned();
        let app = Arc::new(Mutex::new(spool_app(open_store(dir).await?, &audience)));
        let current = app.clone();
        let front = axum::Router::new().fallback(move |req: axum::extract::Request| {
            let app = current.lock().map(|a| a.clone()).map_err(|_| ());
            async move {
                use axum::response::IntoResponse;
                use tower::ServiceExt;
                match app {
                    Ok(app) => app
                        .oneshot(req)
                        .await
                        .unwrap_or_else(|never| match never {}),
                    Err(_) => axum::http::StatusCode::INTERNAL_SERVER_ERROR.into_response(),
                }
            }
        });
        tokio::spawn(async move { axum::serve(listener, front).await });
        Ok(Self { url, audience, app })
    }

    /// Replaces the storage with a fresh, empty one in `dir`.
    async fn reset(&self, dir: &Path) -> Result<()> {
        let fresh = spool_app(open_store(dir).await?, &self.audience);
        *self.app.lock().map_err(err)? = fresh;
        Ok(())
    }
}

/// Starts a spool on loopback; returns its URL. The store lives in `dir`.
async fn spool_server(dir: &Path) -> Result<String> {
    Ok(SpoolServer::start(dir).await?.url)
}

/// Seals `body` as signed by `signer` (any key: member or not) for the mesh's mailbox.
fn envelope(
    signer: &ed25519_dalek::SigningKey,
    keys: &scrip_proto::SpoolKeys,
    body: &SpoolBody,
) -> Result<Vec<u8>> {
    let created = u64::try_from(now_ms() / 1000).map_err(err)?;
    let payload = sign_payload(
        signer,
        &keys.mailbox_id,
        keys.epoch,
        created,
        &body.encode()?,
    )?;
    Ok(seal(&keys.envelope_key, &keys.mailbox_id, &payload)?)
}

/// The device's own signing key (its iroh identity).
async fn device_key(p: &Peer) -> Result<ed25519_dalek::SigningKey> {
    let secret = with_engine(&p.engine, |e| e.node_secret()).await?;
    Ok(ed25519_dalek::SigningKey::from_bytes(&secret))
}

/// A content record of `id` on `p`, in wire form.
async fn content_wire(p: &Peer, id: &str) -> Result<ContentWire> {
    let id = id.to_owned();
    let (item, rec) = with_engine(&p.engine, move |e| {
        e.export_content(&[id], now_ms(), usize::MAX)
    })
    .await?
    .pop()
    .ok_or_else(|| CoreError::Invalid("no content".into()))?;
    Ok(ContentWire {
        item_id: item,
        salt: rec.salt,
        body: serde_json::to_string(&rec.content).map_err(err)?,
    })
}

struct Peer {
    node: MeshNode,
    engine: SharedEngine,
}

/// Starts (or restarts) a device on the data directory `dir`.
async fn start(dir: &Path, name: &str) -> Result<Peer> {
    let engine: SharedEngine = Arc::new(Mutex::new(Engine::open(dir, name)?));
    let config = NetConfig {
        device_name: name.to_owned(),
        offline: true,
        approve_joiner: approve_all(),
        pair_retry_backoff: Duration::from_millis(1),
        approval_timeout: APPROVAL_TIMEOUT,
        imported: None,
        removal_made: None,
        bind: "127.0.0.1:0".parse().map_err(err)?,
    };
    let blobs = BlobStore::open_with(&dir.join("blobs"), Duration::from_millis(200)).await?;
    let node = MeshNode::spawn(engine.clone(), blobs, config).await?;
    Ok(Peer { node, engine })
}

/// Shuts a device down completely, releasing its data directory.
async fn stop(peer: Peer) -> Result<()> {
    let Peer { node, engine } = peer;
    node.shutdown().await?;
    for _ in 0..100 {
        if Arc::strong_count(&engine) == 1 {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Err(CoreError::Invalid(
        "engine still in use after shutdown".into(),
    ))
}

async fn add(p: &Peer, new: NewItem) -> Result<Item> {
    with_engine(&p.engine, move |e| e.add(new, now_ms())).await
}

async fn spool_of(p: &Peer) -> Result<Spool> {
    let url = with_engine(&p.engine, |e| Ok(e.spool_url(true)))
        .await?
        .ok_or_else(|| CoreError::Invalid("no spool URL".into()))?;
    Spool::new(url)
}

/// Items as a person sees them: id, kind, status and content (local times aside).
async fn feed(p: &Peer) -> Result<Vec<(String, String, Option<String>)>> {
    let items = with_engine(&p.engine, |e| e.feed(now_ms(), None, 100, 0)).await?;
    Ok(items
        .into_iter()
        .map(|i| {
            (
                i.id,
                i.kind.as_str().to_owned(),
                i.content.and_then(|c| serde_json::to_string(&c).ok()),
            )
        })
        .collect())
}

async fn digest(p: &Peer) -> Result<[u8; 32]> {
    with_engine(&p.engine, |e| Ok(e.state_digest())).await
}

/// Two devices paired on loopback with the spool set mesh-wide (by the inviter, learned by the
/// joiner through their first sync).
async fn paired(
    root: &Path,
    url: &str,
    before_pairing: Option<NewItem>,
) -> Result<(Peer, Peer, Option<Item>)> {
    let a = start(&root.join("a"), "laptop").await?;
    let b = start(&root.join("b"), "phone").await?;
    let url = url.to_owned();
    with_engine(&a.engine, move |e| e.set_spool_url(Some(&url))).await?;
    let early = match before_pairing {
        Some(new) => Some(add(&a, new).await?),
        None => None,
    };
    b.node.join(&a.node.invite().await?, &approve_all()).await?;
    let learned = with_engine(&b.engine, |e| Ok(e.spool_url(true))).await?;
    let expected = with_engine(&a.engine, |e| Ok(e.spool_url(true))).await?;
    assert_eq!(learned, expected, "the spool URL is a mesh-wide setting");
    Ok((a, b, early))
}

/// Gate 1: A drops items while B sleeps, then exits; B boots later with A gone, drains the
/// spool, and ends with exactly A's state (items, content, file bytes, burns, scratchpad).
#[tokio::test(flavor = "multi_thread")]
async fn sleep_mode_handoff_through_the_spool() -> Result<()> {
    let root = tempfile::tempdir()?;
    let url = spool_server(&root.path().join("spool")).await?;
    let (a, b, doomed) = paired(
        root.path(),
        &url,
        Some(NewItem::Text {
            text: "burn after reading".into(),
        }),
    )
    .await?;
    let doomed = doomed.ok_or_else(|| CoreError::Invalid("no item".into()))?;
    let doomed_id = doomed.id.clone();
    let id = doomed_id.clone();
    assert!(
        with_engine(&b.engine, move |e| e.item(&id))
            .await?
            .content
            .is_some()
    );
    stop(b).await?;

    // B is asleep: A adds a note, a link and a small file, edits the pad, burns the old item.
    let note = add(
        &a,
        NewItem::Text {
            text: "hello while you slept".into(),
        },
    )
    .await?;
    let link = add(
        &a,
        NewItem::Link {
            url: "https://example.com/article?utm_source=feed&id=7".into(),
            title: None,
        },
    )
    .await?;
    let bytes = Bytes::from(vec![42u8; 300 * 1024]);
    let file = a
        .node
        .add_file(
            "photo.jpg",
            futures_util::stream::once(async move { Ok(bytes) }),
        )
        .await?;
    with_engine(&a.engine, |e| e.set_scratchpad("pad written offline")).await?;
    let id = doomed_id.clone();
    with_engine(&a.engine, move |e| e.burn(&id)).await?;

    let spool = spool_of(&a).await?;
    let pushed = spool.push(&a.engine, a.node.blobs()).await?;
    assert!(pushed.envelopes >= 1);
    assert!(
        pushed.pow,
        "first contact with the mailbox needs proof of work"
    );
    assert_eq!(pushed.blobs, 1);
    assert!(pushed.burns >= 1);
    assert!(!pushed.remaining);
    // Nothing new: the next push uploads nothing.
    assert_eq!(spool.push(&a.engine, a.node.blobs()).await?.envelopes, 0);

    let a_digest = digest(&a).await?;
    let a_feed = feed(&a).await?;
    stop(a).await?;

    // B wakes up with A gone for good.
    let b = start(&root.path().join("b"), "phone").await?;
    let spool = spool_of(&b).await?;
    let drained = spool.drain(&b.engine, b.node.blobs()).await?;
    assert!(drained.applied >= 1, "{drained:?}");
    assert_eq!(drained.rejected + drained.not_member + drained.pending, 0);
    assert!(drained.crdt_changed);
    assert_eq!(drained.content_received, 3);
    assert_eq!(drained.blobs_received, 1);

    assert_eq!(digest(&b).await?, a_digest);
    assert_eq!(feed(&b).await?, a_feed);
    assert_eq!(
        with_engine(&b.engine, |e| Ok(e.scratchpad())).await?,
        "pad written offline"
    );
    for id in [&note.id, &link.id, &file.id] {
        let id = id.clone();
        assert!(
            with_engine(&b.engine, move |e| e.item(&id))
                .await?
                .content
                .is_some()
        );
    }
    let id = doomed_id.clone();
    let burned = with_engine(&b.engine, move |e| e.item(&id)).await?;
    assert_eq!(burned.status, ItemStatus::Burned);
    assert_eq!(burned.content, None);
    // The small file's bytes came through the spool too.
    let blob = file
        .content
        .and_then(|c| c.blob)
        .ok_or_else(|| CoreError::Invalid("no blob".into()))?;
    assert!(b.node.blobs().has(&blob).await?);
    assert_eq!(
        b.node.blobs().read_to_vec(&blob).await?,
        vec![42u8; 300 * 1024]
    );

    // What arrived from the spool is not echoed back to it.
    let pending = spool.pending(&b.engine).await?;
    assert!(pending.content.is_empty() && pending.burned.is_empty());

    // Draining again downloads nothing: processed envelopes are remembered.
    let again = spool.drain(&b.engine, b.node.blobs()).await?;
    assert_eq!(again.fetched, 0);
    assert_eq!(again.listed, drained.listed);

    // A replay (forgotten bookkeeping, same envelopes) is applied idempotently.
    with_engine(&b.engine, |e| e.spool_forget_processed_for_test()).await?;
    let replay = spool.drain(&b.engine, b.node.blobs()).await?;
    assert!(replay.applied >= 1);
    assert!(!replay.crdt_changed);
    assert_eq!(replay.content_received + replay.burns_received, 0);
    assert_eq!(replay.blobs_received, 0);
    assert_eq!(digest(&b).await?, a_digest);
    assert_eq!(feed(&b).await?, a_feed);
    stop(b).await?;
    Ok(())
}

/// Someone holding the mesh secret but not listed as a member (an ex-member, a stolen secret)
/// can seal and upload envelopes, but members refuse them before applying anything.
#[tokio::test(flavor = "multi_thread")]
async fn envelopes_signed_by_non_members_are_refused() -> Result<()> {
    let root = tempfile::tempdir()?;
    let url = spool_server(&root.path().join("spool")).await?;
    let (a, b, _) = paired(root.path(), &url, None).await?;

    // The intruder has its own identity and some data, and has stolen the mesh secret.
    let mut intruder = Engine::in_memory("intruder")?;
    let planted = intruder.add(
        NewItem::Text {
            text: "planted".into(),
        },
        now_ms(),
    )?;
    let updates = intruder.updates_since(&[])?;
    let intruder_key = ed25519_dalek::SigningKey::from_bytes(&intruder.node_secret()?);
    let keys = Spool::keys(&a.engine).await?;
    let body = SpoolBody {
        removals: Vec::new(),
        updates,
        ..SpoolBody::default()
    };
    let sealed = envelope(&intruder_key, &keys, &body)?;
    let spool = Spool::new(SpoolUrl::parse(&url)?)?;
    assert!(matches!(
        spool.put_envelope(&keys, Bytes::from(sealed)).await?,
        PutOutcome::Stored { .. }
    ));

    let drained = spool.drain(&b.engine, b.node.blobs()).await?;
    assert_eq!(drained.not_member, 1, "{drained:?}");
    assert_eq!(drained.applied, 0);
    assert!(!drained.crdt_changed);
    let id = planted.id.clone();
    assert!(with_engine(&b.engine, move |e| e.item(&id)).await.is_err());
    // It stays refused (and is not even downloaded again) while membership is unchanged, and
    // is reported as a cached skip, not as a fresh refusal.
    let again = spool.drain(&b.engine, b.node.blobs()).await?;
    assert_eq!(
        (again.fetched, again.not_member, again.not_member_cached),
        (0, 0, 1)
    );

    // A member's envelope in the same mailbox is applied as usual.
    let note = add(
        &a,
        NewItem::Text {
            text: "from a member".into(),
        },
    )
    .await?;
    spool.push(&a.engine, a.node.blobs()).await?;
    let drained = spool.drain(&b.engine, b.node.blobs()).await?;
    assert_eq!(drained.applied, 1, "{drained:?}");
    let id = note.id.clone();
    assert!(
        with_engine(&b.engine, move |e| e.item(&id))
            .await?
            .content
            .is_some()
    );
    // A device's own envelopes are skipped without downloading.
    let own = spool.drain(&a.engine, a.node.blobs()).await?;
    assert_eq!(own.applied, 0);
    stop(a).await?;
    stop(b).await?;
    Ok(())
}

/// Garbage and envelopes sealed for another epoch are refused and remembered, never applied.
#[tokio::test(flavor = "multi_thread")]
async fn unreadable_envelopes_are_refused_once() -> Result<()> {
    let root = tempfile::tempdir()?;
    let url = spool_server(&root.path().join("spool")).await?;
    let (a, b, _) = paired(root.path(), &url, None).await?;
    let keys = Spool::keys(&a.engine).await?;
    let mesh = with_engine(&a.engine, |e| e.mesh_secret()).await?;
    let next = mesh.spool_keys(keys.epoch + 1);
    // Sealed with the next epoch's key but posted to this epoch's mailbox.
    let wrong_epoch = seal(&next.envelope_key, &keys.mailbox_id, b"not for this epoch")?;
    let spool = Spool::new(SpoolUrl::parse(&url)?)?;
    spool.put_envelope(&keys, Bytes::from(wrong_epoch)).await?;
    let drained = spool.drain(&b.engine, b.node.blobs()).await?;
    assert_eq!((drained.rejected, drained.applied), (1, 0), "{drained:?}");
    assert_eq!(spool.drain(&b.engine, b.node.blobs()).await?.fetched, 0);
    stop(a).await?;
    stop(b).await?;
    Ok(())
}

/// The outbox holds exactly what was not uploaded to the current target, survives restarts, and
/// starts over for a new spool.
#[test]
fn the_outbox_tracks_uploads_per_target() -> Result<()> {
    use scrip_core::engine::Uploaded;

    let dir = tempfile::tempdir()?;
    let (t1, t2) = ("https://one.example epoch=0", "https://two.example epoch=0");
    let mut e = Engine::open(dir.path(), "laptop")?;
    assert!(e.spool_outbox(t1, now_ms(), true, usize::MAX)?.is_empty());
    let a = e.add(NewItem::Text { text: "a".into() }, now_ms())?;
    let b = e.add(NewItem::Text { text: "b".into() }, now_ms())?;
    e.burn(&b.id)?;
    let out = e.spool_outbox(t1, now_ms(), true, usize::MAX)?;
    assert!(!out.updates.is_empty() && out.refresh);
    assert_eq!(out.burned, std::slice::from_ref(&b.id));
    assert_eq!(
        out.content.iter().map(|(id, _)| id).collect::<Vec<_>>(),
        [&a.id]
    );
    e.spool_mark_uploaded(
        t1,
        &Uploaded {
            vv: Some(out.vv.clone()),
            refresh: true,
            burned: out.burned.clone(),
            content: vec![a.id.clone()],
            ..Uploaded::default()
        },
        now_ms(),
    )?;
    drop(e);

    let mut e = Engine::open(dir.path(), "laptop")?;
    assert!(e.spool_outbox(t1, now_ms(), true, usize::MAX)?.is_empty());
    // A new change is a delta (the full refresh was just done) with only the new item.
    let c = e.add(NewItem::Text { text: "c".into() }, now_ms())?;
    let out = e.spool_outbox(t1, now_ms(), true, usize::MAX)?;
    assert!(!out.refresh && !out.updates.is_empty());
    assert_eq!(
        out.content.iter().map(|(id, _)| id).collect::<Vec<_>>(),
        [&c.id]
    );
    assert!(out.burned.is_empty());
    // A different spool starts from scratch.
    let fresh = e.spool_outbox(t2, now_ms(), true, usize::MAX)?;
    assert!(fresh.refresh);
    assert_eq!(fresh.burned, [b.id]);
    assert_eq!(fresh.content.len(), 2);
    Ok(())
}

/// Every envelope drained in one round counts as received: what the round brought is not echoed
/// back to the spool by the next push.
#[tokio::test(flavor = "multi_thread")]
async fn a_whole_round_is_not_echoed_back_to_the_spool() -> Result<()> {
    let root = tempfile::tempdir()?;
    let url = spool_server(&root.path().join("spool")).await?;
    let (a, b, _) = paired(root.path(), &url, None).await?;
    // B has uploaded everything it holds, so what arrives can be recognised as already here.
    let spool = spool_of(&b).await?;
    spool.push(&b.engine, b.node.blobs()).await?;
    assert!(spool.pending(&b.engine).await?.updates.is_empty());

    // A pushes three separate changes, so B drains three envelopes in one round.
    let from_a = spool_of(&a).await?;
    for text in ["one", "two", "three"] {
        add(&a, NewItem::Text { text: text.into() }).await?;
        assert!(from_a.push(&a.engine, a.node.blobs()).await?.envelopes >= 1);
    }
    let drained = spool.drain(&b.engine, b.node.blobs()).await?;
    assert!(drained.applied >= 3, "{drained:?}");

    let pending = spool.pending(&b.engine).await?;
    assert!(
        pending.updates.is_empty(),
        "the round was echoed back: {} bytes pending",
        pending.updates.len()
    );
    assert!(pending.content.is_empty() && pending.burned.is_empty());
    stop(a).await?;
    stop(b).await?;
    Ok(())
}

/// Content that arrives before its item's metadata (a reordering spool, or a pending delta) is
/// kept and applied once the metadata arrives, never silently dropped.
#[tokio::test(flavor = "multi_thread")]
async fn content_arriving_before_its_metadata_is_not_lost() -> Result<()> {
    let root = tempfile::tempdir()?;
    let url = spool_server(&root.path().join("spool")).await?;
    let (a, b, _) = paired(root.path(), &url, None).await?;
    let item = add(
        &a,
        NewItem::Text {
            text: "content first".into(),
        },
    )
    .await?;
    let keys = Spool::keys(&a.engine).await?;
    let signer = device_key(&a).await?;
    let spool = Spool::new(SpoolUrl::parse(&url)?)?;
    let content_only = SpoolBody {
        removals: Vec::new(),
        content: vec![content_wire(&a, &item.id).await?],
        ..SpoolBody::default()
    };
    spool
        .put_envelope(&keys, Bytes::from(envelope(&signer, &keys, &content_only)?))
        .await?;
    let first = spool.drain(&b.engine, b.node.blobs()).await?;
    assert_eq!((first.applied, first.pending), (0, 1), "{first:?}");
    assert_eq!(first.content_received, 0);
    // Nothing new: the pending envelope is neither downloaded nor retried again.
    let idle = spool.drain(&b.engine, b.node.blobs()).await?;
    assert_eq!((idle.fetched, idle.pending), (0, 1), "{idle:?}");

    // The metadata arrives: the waiting content applies with it.
    let updates = with_engine(&a.engine, |e| e.updates_since(&[])).await?;
    let metadata = SpoolBody {
        removals: Vec::new(),
        updates,
        ..SpoolBody::default()
    };
    spool
        .put_envelope(&keys, Bytes::from(envelope(&signer, &keys, &metadata)?))
        .await?;
    let second = spool.drain(&b.engine, b.node.blobs()).await?;
    assert_eq!((second.applied, second.pending), (2, 0), "{second:?}");
    assert_eq!(second.content_received, 1);
    let id = item.id.clone();
    let got = with_engine(&b.engine, move |e| e.item(&id)).await?;
    assert_eq!(
        got.content.and_then(|c| c.inline_text).as_deref(),
        Some("content first")
    );
    stop(a).await?;
    stop(b).await?;
    Ok(())
}

/// A pending envelope whose sender is removed while it waits is refused, not applied.
#[tokio::test(flavor = "multi_thread")]
async fn a_pending_envelope_is_refused_once_its_sender_leaves() -> Result<()> {
    let root = tempfile::tempdir()?;
    let url = spool_server(&root.path().join("spool")).await?;
    let (a, b, _) = paired(root.path(), &url, None).await?;
    let item = add(
        &a,
        NewItem::Text {
            text: "from a device about to leave".into(),
        },
    )
    .await?;
    let keys = Spool::keys(&a.engine).await?;
    let signer = device_key(&a).await?;
    let spool = Spool::new(SpoolUrl::parse(&url)?)?;
    let content_only = SpoolBody {
        removals: Vec::new(),
        content: vec![content_wire(&a, &item.id).await?],
        ..SpoolBody::default()
    };
    spool
        .put_envelope(&keys, Bytes::from(envelope(&signer, &keys, &content_only)?))
        .await?;
    let first = spool.drain(&b.engine, b.node.blobs()).await?;
    assert_eq!((first.applied, first.pending), (0, 1), "{first:?}");

    // A third member removes A while A's envelope waits. B learns the signed record (without
    // the new secret yet, so it still drains the same mailbox); then A's metadata arrives
    // through some other path (here: applied directly), which would otherwise complete the
    // waiting body.
    let mut c = scrip_core::Engine::in_memory("c")?;
    let c_id = hex::encode(c.self_id()?);
    let b_id = b.node.id().to_string();
    let grant = with_engine(&b.engine, {
        let c_id = c_id.clone();
        move |e| {
            e.admit(&c_id, "c", now_ms())?;
            e.pairing_grant(Some(&c_id))
        }
    })
    .await?;
    c.join_mesh(&grant, &b_id, "b", now_ms())?;
    let (_, removal) = c.remove_device(&a.node.id().to_string(), &c_id, now_ms())?;
    with_engine(&b.engine, move |e| e.merge_ledger(&[], &[removal])).await?;
    assert_eq!(with_engine(&b.engine, |e| Ok(e.mesh_epoch())).await?, 0);
    let updates = with_engine(&a.engine, |e| e.updates_since(&[])).await?;
    with_engine(&b.engine, move |e| e.apply_remote(&updates, now_ms())).await?;

    let second = spool.drain(&b.engine, b.node.blobs()).await?;
    assert_eq!(second.applied, 0, "{second:?}");
    assert_eq!(second.not_member, 1, "{second:?}");
    let id = item.id.clone();
    let got = with_engine(&b.engine, move |e| e.item(&id)).await?;
    assert!(
        got.content.is_none(),
        "content from an ex-member was applied"
    );
    stop(a).await?;
    stop(b).await?;
    Ok(())
}

/// File bytes that could not be stored (a full disk) are not consumed: the envelope is retried.
#[tokio::test(flavor = "multi_thread")]
async fn a_blob_storage_failure_is_retried_on_a_later_drain() -> Result<()> {
    let root = tempfile::tempdir()?;
    let url = spool_server(&root.path().join("spool")).await?;
    let (a, b, _) = paired(root.path(), &url, None).await?;
    let bytes = Bytes::from(vec![7u8; 64 * 1024]);
    let file = a
        .node
        .add_file(
            "notes.bin",
            futures_util::stream::once(async move { Ok(bytes) }),
        )
        .await?;
    let blob = file
        .content
        .and_then(|c| c.blob)
        .ok_or_else(|| CoreError::Invalid("no blob".into()))?;
    let spool = spool_of(&a).await?;
    assert_eq!(spool.push(&a.engine, a.node.blobs()).await?.blobs, 1);

    let reader = spool_of(&b).await?;
    reader.fail_blob_storage_for_test(true);
    let failed = reader.drain(&b.engine, b.node.blobs()).await?;
    assert_eq!((failed.applied, failed.failed), (0, 1), "{failed:?}");
    assert!(failed.more);
    assert!(!b.node.blobs().has(&blob).await?);
    // Backing off: not retried at once.
    reader.fail_blob_storage_for_test(false);
    let waiting = reader.drain(&b.engine, b.node.blobs()).await?;
    assert_eq!((waiting.fetched, waiting.applied), (0, 0));
    assert!(waiting.more);
    reader.clear_failures_for_test();
    let retried = reader.drain(&b.engine, b.node.blobs()).await?;
    assert_eq!(
        (retried.applied, retried.blobs_received),
        (1, 1),
        "{retried:?}"
    );
    assert_eq!(
        b.node.blobs().read_to_vec(&blob).await?,
        vec![7u8; 64 * 1024]
    );
    stop(a).await?;
    stop(b).await?;
    Ok(())
}

/// A spool that fails one entry (an error, a vanished entry, substituted bytes) does not stop
/// the drain: the other envelopes still apply.
#[tokio::test(flavor = "multi_thread")]
async fn a_bad_entry_does_not_block_later_envelopes() -> Result<()> {
    use axum::extract::Path as UrlPath;
    use axum::http::StatusCode;
    use axum::response::IntoResponse;

    let root = tempfile::tempdir()?;
    let url = spool_server(&root.path().join("spool")).await?;
    let (a, b, _) = paired(root.path(), &url, None).await?;
    let item = add(
        &a,
        NewItem::Text {
            text: "after the bad ones".into(),
        },
    )
    .await?;
    let keys = Spool::keys(&a.engine).await?;
    let updates = with_engine(&a.engine, |e| e.updates_since(&[])).await?;
    let good = envelope(
        &device_key(&a).await?,
        &keys,
        &SpoolBody {
            removals: Vec::new(),
            updates,
            content: vec![content_wire(&a, &item.id).await?],
            ..SpoolBody::default()
        },
    )?;
    let good_id = hex::encode(blake3::hash(&good).as_bytes());
    let (broken, gone, swapped) = ("01".repeat(32), "02".repeat(32), "03".repeat(32));
    let expires = now_ms() / 1000 + 3600;
    let size = good.len();
    // The bad entries are listed first (they expire earlier).
    let listing = serde_json::json!([
        {"id": broken, "size": size, "expires_at": expires - 3},
        {"id": gone, "size": size, "expires_at": expires - 2},
        {"id": swapped, "size": size, "expires_at": expires - 1},
        {"id": good_id, "size": size, "expires_at": expires},
    ]);
    let served = Bytes::from(good);
    let mock = axum::Router::new()
        .route(
            "/v1/mailbox/{mailbox}",
            axum::routing::get(move || {
                let listing = listing.clone();
                async move { axum::Json(listing) }
            }),
        )
        .route(
            "/v1/mailbox/{mailbox}/{id}",
            axum::routing::get(move |UrlPath((_, id)): UrlPath<(String, String)>| {
                let served = served.clone();
                async move {
                    match id.as_str() {
                        "0101010101010101010101010101010101010101010101010101010101010101" => {
                            StatusCode::INTERNAL_SERVER_ERROR.into_response()
                        }
                        "0202020202020202020202020202020202020202020202020202020202020202" => {
                            StatusCode::NOT_FOUND.into_response()
                        }
                        _ => served.into_response(),
                    }
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let mock_url = format!("http://{}", listener.local_addr()?);
    tokio::spawn(async move { axum::serve(listener, mock).await });

    let spool = Spool::new(SpoolUrl::parse(&mock_url)?)?;
    let drained = spool.drain(&b.engine, b.node.blobs()).await?;
    assert_eq!(drained.applied, 1, "{drained:?}");
    assert_eq!(drained.failed, 2, "the error and the substituted bytes");
    assert!(drained.more);
    let id = item.id.clone();
    assert!(
        with_engine(&b.engine, move |e| e.item(&id))
            .await?
            .content
            .is_some()
    );
    stop(a).await?;
    stop(b).await?;
    Ok(())
}

/// Envelopes stuck waiting (here: content for items nobody has) do not fill the drain's
/// bounds: they are kept aside, and newer envelopes are still reached.
#[tokio::test(flavor = "multi_thread")]
async fn pending_envelopes_do_not_starve_newer_ones() -> Result<()> {
    use scrip_core::spool::MAX_DRAIN_ENVELOPES;

    let root = tempfile::tempdir()?;
    let url = spool_server(&root.path().join("spool")).await?;
    let (a, b, _) = paired(root.path(), &url, None).await?;
    let keys = Spool::keys(&a.engine).await?;
    let signer = device_key(&a).await?;
    let spool = Spool::new(SpoolUrl::parse(&url)?)?;
    let stuck = MAX_DRAIN_ENVELOPES + 6;
    for _ in 0..stuck {
        let body = SpoolBody {
            removals: Vec::new(),
            content: vec![ContentWire {
                item_id: uuid::Uuid::now_v7().to_string(),
                salt: "ab".repeat(32),
                body: "{}".into(),
            }],
            ..SpoolBody::default()
        };
        // The real envelope must be strictly the newest, and the drain orders by expiry (whole
        // seconds, from the signed upload time) then by id. Asking for the shortest lifetime the
        // spool allows keeps these strictly older without waiting for the clock to tick over.
        spool
            .put_envelope_with_ttl(&keys, Bytes::from(envelope(&signer, &keys, &body)?), 60)
            .await?;
    }
    assert_eq!(spool.pow_solves(), 1, "proof of work is solved once");
    let item = add(
        &a,
        NewItem::Text {
            text: "newest".into(),
        },
    )
    .await?;
    spool.push(&a.engine, a.node.blobs()).await?;

    let reader = spool_of(&b).await?;
    let first = reader.drain(&b.engine, b.node.blobs()).await?;
    assert_eq!(first.fetched, MAX_DRAIN_ENVELOPES, "{first:?}");
    assert!(first.more);
    let second = reader.drain(&b.engine, b.node.blobs()).await?;
    assert_eq!(
        second.fetched,
        stuck + 1 - MAX_DRAIN_ENVELOPES,
        "{second:?}"
    );
    assert_eq!(second.applied, 1);
    assert_eq!(second.pending, stuck);
    let id = item.id.clone();
    assert!(
        with_engine(&b.engine, move |e| e.item(&id))
            .await?
            .content
            .is_some()
    );
    stop(a).await?;
    stop(b).await?;
    Ok(())
}

/// A solved proof of work is cached for the mailbox and PoW epoch: a spool that lost its data
/// asks again, and the cached nonce answers without another search.
#[tokio::test(flavor = "multi_thread")]
async fn proof_of_work_is_solved_once_and_reused() -> Result<()> {
    let root = tempfile::tempdir()?;
    let server = SpoolServer::start(&root.path().join("spool")).await?;
    let (a, b, _) = paired(root.path(), &server.url, None).await?;
    let spool = spool_of(&a).await?;
    add(&a, NewItem::Text { text: "one".into() }).await?;
    let first = spool.push(&a.engine, a.node.blobs()).await?;
    assert_eq!((first.envelopes, first.pow_solves), (1, 1), "{first:?}");

    server.reset(&root.path().join("spool-after-loss")).await?;
    add(&a, NewItem::Text { text: "two".into() }).await?;
    let second = spool.push(&a.engine, a.node.blobs()).await?;
    assert_eq!((second.envelopes, second.pow_solves), (1, 0), "{second:?}");
    assert_eq!(spool.pow_solves(), 1);
    stop(a).await?;
    stop(b).await?;
    Ok(())
}

/// A plain-http loopback spool URL is honoured only by the device that set it (or in offline
/// mode): through the CRDT, a member could otherwise aim every device at local services.
#[test]
fn loopback_http_spool_urls_from_other_devices_are_refused() -> Result<()> {
    let mut a = Engine::in_memory("a")?;
    let mut b = Engine::in_memory("b")?;
    a.set_spool_url(Some("http://127.0.0.1:6379/prefix"))?;
    b.apply_remote(&a.updates_since(&[])?, now_ms())?;
    assert!(a.spool_url(false).is_some(), "set here");
    assert_eq!(b.spool_url(false), None, "arrived through the CRDT");
    assert!(b.spool_url(true).is_some(), "offline/test mode");
    // An https URL from another device is fine.
    a.set_spool_url(Some("https://spool.example"))?;
    b.apply_remote(&a.updates_since(&b.version_vector())?, now_ms())?;
    assert_eq!(
        b.spool_url(false).map(|u| u.as_str().to_owned()).as_deref(),
        Some("https://spool.example")
    );
    // Setting it locally makes it trusted here.
    b.set_spool_url(Some("http://localhost:8787"))?;
    assert!(b.spool_url(false).is_some());
    Ok(())
}

/// A due full refresh that is too large falls back to changes only, is reported, and is not
/// recorded as done: it is attempted again after the retry interval.
#[test]
fn a_full_refresh_too_large_is_not_recorded_as_done() -> Result<()> {
    use scrip_core::engine::{SPOOL_FULL_REFRESH_SECS, Uploaded};

    let target = "https://one.example epoch=0";
    let hour = 3_600_000;
    let t0 = now_ms();
    let mut e = Engine::in_memory("laptop")?;
    e.add(NewItem::Text { text: "a".into() }, t0)?;
    e.set_spool_full_refresh_max_for_test(16);
    let out = e.spool_outbox(target, t0, true, usize::MAX)?;
    assert!(out.refresh_skipped && !out.refresh);
    assert!(!out.updates.is_empty(), "changes still go");
    e.spool_mark_uploaded(
        target,
        &Uploaded {
            vv: Some(out.vv.clone()),
            items: out.items.clone(),
            refresh: out.refresh,
            ..Uploaded::default()
        },
        t0 + 20 * hour,
    )?;
    e.set_spool_full_refresh_max_for_test(usize::MAX);
    e.add(NewItem::Text { text: "b".into() }, t0)?;
    // Attempts are rate-limited apart from successes...
    let soon = e.spool_outbox(target, t0 + 20 * hour + 1000, true, usize::MAX)?;
    assert!(!soon.refresh && !soon.refresh_skipped);
    // ...and once the interval since the skipped attempt passes, the refresh happens (it would
    // not, had the skip been recorded as a refresh at upload time).
    let later = t0 + (SPOOL_FULL_REFRESH_SECS + 3600) * 1000;
    assert!(later < t0 + 20 * hour + SPOOL_FULL_REFRESH_SECS * 1000);
    let out = e.spool_outbox(target, later, true, usize::MAX)?;
    assert!(out.refresh, "{out:?}");
    Ok(())
}

/// A spool that drops the first connection (as a closed keep-alive connection looks when it is
/// reused) is retried once on a fresh connection; a second failure is an error.
#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_connection_is_retried_once() -> Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn serve(listener: tokio::net::TcpListener, drop_first: usize) -> std::io::Result<()> {
        let mut served = 0;
        loop {
            let (mut sock, _) = listener.accept().await?;
            let mut buf = vec![0u8; 16 * 1024];
            let _ = sock.read(&mut buf).await?;
            served += 1;
            if served <= drop_first {
                drop(sock);
                continue;
            }
            sock.write_all(
                b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 2\r\n\r\n[]",
            )
            .await?;
        }
    }

    let keys = scrip_proto::MeshSecret::from_bytes([5; 32]).spool_keys(0);
    for (drops, ok) in [(1, true), (2, false)] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}", listener.local_addr()?);
        tokio::spawn(serve(listener, drops));
        let spool = Spool::new(SpoolUrl::parse(&url)?)?;
        let listed = spool.http().list(&keys).await;
        assert_eq!(listed.is_ok(), ok, "{drops} dropped: {listed:?}");
        if let Err(e) = listed {
            // The cause is part of the message, not just "error sending request".
            assert!(e.to_string().contains(": "), "{e}");
        }
    }
    Ok(())
}

/// A removal is announced to the *old* key epoch mailbox (a persisted notice: the signed record
/// and the admissions it rests on, no secret), so a member that has not synced since the
/// rotation still learns to reject the removed device. A forged record from a non-member is
/// ignored.
#[tokio::test(flavor = "multi_thread")]
async fn a_removal_reaches_a_stale_member_through_the_old_mailbox() -> Result<()> {
    use scrip_proto::RemovalRecord;
    use scrip_proto::removal::{KIND_REMOVE, RemovalDraft, secret_hash};
    let root = tempfile::tempdir()?;
    let url = spool_server(&root.path().join("spool")).await?;
    let (a, b, _) = paired(root.path(), &url, None).await?;
    let a_hex = hex::encode(a.node.id().as_bytes());
    let c_key = ed25519_dalek::SigningKey::from_bytes(&[0xcc; 32]);
    let c_bytes = c_key.verifying_key().to_bytes();
    let c_hex = hex::encode(c_bytes);
    with_engine(&a.engine, {
        let c = c_hex.clone();
        move |e| e.admit(&c, "tablet", now_ms())
    })
    .await?;
    // B learns the admission (as a sync's ledger exchange would deliver it).
    let (admissions, removals) = with_engine(&a.engine, |e| Ok(e.ledger_export())).await?;
    with_engine(&b.engine, move |e| e.merge_ledger(&admissions, &removals)).await?;
    let a_id = a_hex;
    with_engine(&a.engine, {
        let c = c_hex.clone();
        move |e| e.remove_device(&c, &a_id, now_ms())
    })
    .await?;
    let spool = Spool::new(SpoolUrl::parse(&url)?)?;
    assert_eq!(spool.announce_due(&a.engine).await, 1);
    // Delivered notices wait before they are dropped again.
    assert_eq!(spool.announce_due(&a.engine).await, 0);

    // B is still at epoch 0 and drains the old mailbox.
    assert_eq!(with_engine(&b.engine, |e| Ok(e.mesh_epoch())).await?, 0);
    assert!(
        with_engine(&b.engine, {
            let c = c_hex.clone();
            move |e| Ok(e.is_device(&c))
        })
        .await?
    );
    spool.drain(&b.engine, b.node.blobs()).await?;
    assert!(
        with_engine(&b.engine, {
            let c = c_hex.clone();
            move |e| Ok(e.is_revoked(&c))
        })
        .await?
    );
    // B knows of the removal but not the new secret yet: it seals nothing new with the old
    // one, which the removed device still holds.
    add(
        &b,
        NewItem::Text {
            text: "after the removal".into(),
        },
    )
    .await?;
    assert!(!with_engine(&b.engine, |e| Ok(e.spool_upload_allowed())).await?);
    let pushed = spool.push(&b.engine, b.node.blobs()).await?;
    assert_eq!(pushed.envelopes, 0, "{pushed:?}");

    // A signed record from a device that is not a member changes nothing, even when a member
    // delivers it through the spool.
    let outsider = ed25519_dalek::SigningKey::from_bytes(&[0x33; 32]);
    let forged = RemovalRecord::sign(
        &outsider,
        RemovalDraft {
            kind: KIND_REMOVE,
            target: c_bytes,
            epoch: 2,
            prev_hash: secret_hash(&[4; 32]),
            new_hash: secret_hash(&[5; 32]),
            prev_chain_hash: [0; 32],
            surviving: vec![outsider.verifying_key().to_bytes()],
            at_ms: now_ms(),
        },
    )?;
    let body = SpoolBody {
        removals: vec![forged],
        ..SpoolBody::default()
    };
    let for_b = url.clone();
    with_engine(&b.engine, move |e| e.set_spool_url(Some(&for_b))).await?;
    let keys = Spool::keys(&b.engine).await?;
    let sealed = envelope(&device_key(&a).await?, &keys, &body)?;
    spool
        .put_envelope_with_ttl(&keys, Bytes::from(sealed), 0)
        .await?;
    let before = with_engine(&b.engine, |e| Ok(e.revoked_ids())).await?;
    spool.drain(&b.engine, b.node.blobs()).await?;
    let after = with_engine(&b.engine, |e| Ok(e.revoked_ids())).await?;
    assert_eq!(before, after, "a non-member's record changed membership");

    // Everything the notice taught B is on disk: after a restart C is still removed, B still
    // uploads nothing on the old key, and draining again (the envelopes are recorded as
    // processed) changes nothing.
    stop(b).await?;
    let b = start(&root.path().join("b"), "phone").await?;
    let check = c_hex.clone();
    assert!(with_engine(&b.engine, move |e| Ok(e.is_revoked(&check))).await?);
    assert!(!with_engine(&b.engine, |e| Ok(e.spool_upload_allowed())).await?);
    spool.drain(&b.engine, b.node.blobs()).await?;
    let check = c_hex.clone();
    assert!(with_engine(&b.engine, move |e| Ok(e.is_revoked(&check))).await?);
    assert_eq!(spool.push(&b.engine, b.node.blobs()).await?.envelopes, 0);
    stop(a).await?;
    stop(b).await?;
    Ok(())
}

/// A removed device's counter-removal reaches an offline member's old mailbox before the honest
/// removal does. The member still reads the honest one (its sender is removed by then, so only
/// its removal record is read) and ends where everyone does: both devices out, neither secret
/// adopted, and a fresh secret of its own.
#[tokio::test(flavor = "multi_thread")]
async fn a_counter_removal_notice_first_cannot_hide_the_honest_one() -> Result<()> {
    let root = tempfile::tempdir()?;
    let url = spool_server(&root.path().join("spool")).await?;
    let (a, b, _) = paired(root.path(), &url, None).await?;
    let t = start(&root.path().join("t"), "tablet").await?;
    t.node.join(&a.node.invite().await?, &approve_all()).await?;
    a.node.sync_with(b.node.addr()).await?;
    let (a_id, b_id, t_id) = (
        a.node.id().to_string(),
        b.node.id().to_string(),
        t.node.id().to_string(),
    );
    assert!(
        with_engine(&b.engine, {
            let t_id = t_id.clone();
            move |e| Ok(e.is_device(&t_id))
        })
        .await?
    );
    stop(b).await?;

    // A removes T while T removes A; T's notice is dropped first.
    let (_, by_t) = with_engine(&t.engine, {
        let (a_id, t_id) = (a_id.clone(), t_id.clone());
        move |e| e.remove_device(&a_id, &t_id, now_ms())
    })
    .await?;
    let (_, by_a) = with_engine(&a.engine, {
        let (a_id, t_id) = (a_id.clone(), t_id.clone());
        move |e| e.remove_device(&t_id, &a_id, now_ms())
    })
    .await?;
    let spool = Spool::new(SpoolUrl::parse(&url)?)?;
    assert_eq!(spool.announce_due(&t.engine).await, 1);
    // Whole seconds order the drops: the honest one comes strictly later.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert_eq!(spool.announce_due(&a.engine).await, 1);

    let b = start(&root.path().join("b"), "phone").await?;
    spool.drain(&b.engine, b.node.blobs()).await?;
    let (revoked, epoch, secret) = with_engine(&b.engine, |e| {
        Ok((
            e.revoked_ids(),
            e.mesh_epoch(),
            *e.mesh_secret()?.as_bytes(),
        ))
    })
    .await?;
    assert!(
        revoked.contains(&a_id) && revoked.contains(&t_id),
        "{revoked:?}"
    );
    let hash = scrip_proto::removal::secret_hash(&secret);
    assert!(hash != by_t.new_hash && hash != by_a.new_hash);
    // B was the lowest (only) survivor, so it rotated to a fresh secret of its own.
    assert_eq!(epoch, 2);
    let still = b_id.clone();
    assert!(with_engine(&b.engine, move |e| Ok(e.is_device(&still))).await?);
    // The recovery and its secret were written with the round: a restart keeps them.
    stop(b).await?;
    let b = start(&root.path().join("b"), "phone").await?;
    let (revoked_again, epoch_again, secret_again) = with_engine(&b.engine, |e| {
        Ok((
            e.revoked_ids(),
            e.mesh_epoch(),
            *e.mesh_secret()?.as_bytes(),
        ))
    })
    .await?;
    assert_eq!(
        (revoked_again, epoch_again, secret_again),
        (revoked, epoch, secret)
    );
    assert!(with_engine(&b.engine, |e| Ok(e.spool_upload_allowed())).await?);
    stop(a).await?;
    stop(b).await?;
    stop(t).await?;
    Ok(())
}

/// The honest removal's notice carries the admission its surviving set rests on (C admitted D,
/// which the offline reader never heard of). It still counts after T's counter-removal notice
/// arrived first and removed its sender.
#[tokio::test(flavor = "multi_thread")]
async fn a_late_honest_notice_brings_the_admission_it_rests_on() -> Result<()> {
    let root = tempfile::tempdir()?;
    let url = spool_server(&root.path().join("spool")).await?;
    let (a, b, _) = paired(root.path(), &url, None).await?;
    let t = start(&root.path().join("t"), "tablet").await?;
    let c = start(&root.path().join("c"), "desktop").await?;
    t.node.join(&a.node.invite().await?, &approve_all()).await?;
    c.node.join(&a.node.invite().await?, &approve_all()).await?;
    a.node.sync_with(b.node.addr()).await?;
    t.node.sync_with(a.node.addr()).await?;
    stop(b).await?;
    // C admits D (which B never hears of directly), and A learns it.
    let mut d = scrip_core::Engine::in_memory("d")?;
    let d_id = hex::encode(d.self_id()?);
    with_engine(&c.engine, {
        let d_id = d_id.clone();
        move |e| e.admit(&d_id, "d", now_ms())
    })
    .await?;
    a.node.sync_with(c.node.addr()).await?;
    let (a_id, t_id) = (a.node.id().to_string(), t.node.id().to_string());
    let (_, by_a) = with_engine(&a.engine, {
        let (a_id, t_id) = (a_id.clone(), t_id.clone());
        move |e| e.remove_device(&t_id, &a_id, now_ms())
    })
    .await?;
    let d_bytes = {
        let mut bytes = [0u8; 32];
        hex::decode_to_slice(&d_id, &mut bytes).map_err(|e| CoreError::Invalid(e.to_string()))?;
        bytes
    };
    assert!(by_a.keeps(&d_bytes));
    with_engine(&t.engine, {
        let (a_id, t_id) = (a_id.clone(), t_id.clone());
        move |e| e.remove_device(&a_id, &t_id, now_ms())
    })
    .await?;
    let spool = Spool::new(SpoolUrl::parse(&url)?)?;
    assert_eq!(spool.announce_due(&t.engine).await, 1);
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert_eq!(spool.announce_due(&a.engine).await, 1);

    let b = start(&root.path().join("b"), "phone").await?;
    spool.drain(&b.engine, b.node.blobs()).await?;
    let revoked = with_engine(&b.engine, |e| Ok(e.revoked_ids())).await?;
    assert!(
        revoked.contains(&a_id) && revoked.contains(&t_id),
        "{revoked:?}"
    );
    let _ = &mut d;
    stop(a).await?;
    stop(b).await?;
    stop(c).await?;
    stop(t).await?;
    Ok(())
}

/// A device the mesh removed reads the ledger and nothing else. An epoch-0 envelope from a
/// device that is still a member in its stale view must not burn its clips or rewrite its
/// scratchpad, whether it is already stopped or stops while the same round is being applied.
#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_device_applies_no_peer_envelope() -> Result<()> {
    let root = tempfile::tempdir()?;
    let url = spool_server(&root.path().join("spool")).await?;
    let (a, b, _) = paired(root.path(), &url, None).await?;
    let t = start(&root.path().join("t"), "tablet").await?;
    t.node.join(&a.node.invite().await?, &approve_all()).await?;
    a.node.sync_with(b.node.addr()).await?;
    let first = add(
        &a,
        NewItem::Text {
            text: "keep me".into(),
        },
    )
    .await?;
    let second = add(
        &a,
        NewItem::Text {
            text: "keep me too".into(),
        },
    )
    .await?;
    with_engine(&a.engine, |e| e.set_scratchpad("a's pad")).await?;
    // T sees everything, then burns the first clip and rewrites the scratchpad in one envelope.
    t.node.sync_with(a.node.addr()).await?;
    with_engine(&t.engine, |e| e.set_scratchpad("tampered")).await?;
    let updates = with_engine(&t.engine, |e| e.updates_since(&[])).await?;
    let spool = Spool::new(SpoolUrl::parse(&url)?)?;

    // B removes A while it sleeps: the notice lands in A's old mailbox first, and T's envelope
    // (created later, so applied after it) is still in the same drain round.
    let (a_id, b_id) = (a.node.id().to_string(), b.node.id().to_string());
    with_engine(&b.engine, {
        let (a_id, b_id) = (a_id.clone(), b_id.clone());
        move |e| e.remove_device(&a_id, &b_id, now_ms())
    })
    .await?;
    assert_eq!(spool.announce_due(&b.engine).await, 1);
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let keys = Spool::keys(&t.engine).await?;
    let body = SpoolBody {
        updates,
        burned: vec![first.id.clone()],
        ..SpoolBody::default()
    };
    let sealed = envelope(&device_key(&t).await?, &keys, &body)?;
    spool.put_envelope(&keys, Bytes::from(sealed)).await?;

    let drained = spool.drain(&a.engine, a.node.blobs()).await?;
    assert!(with_engine(&a.engine, |e| Ok(e.is_stopped())).await?);
    assert_eq!(drained.burns_received, 0, "{drained:?}");
    assert_eq!(
        with_engine(&a.engine, |e| Ok(e.scratchpad())).await?,
        "a's pad"
    );
    let id = first.id.clone();
    let kept = with_engine(&a.engine, move |e| e.item(&id)).await?;
    assert_eq!(kept.status, ItemStatus::Active);
    assert!(kept.content.is_some(), "a stopped device lost a clip");

    // A second envelope from T, now that A is stopped, is refused before it is even applied.
    let body = SpoolBody {
        burned: vec![second.id.clone()],
        ..SpoolBody::default()
    };
    let sealed = envelope(&device_key(&t).await?, &keys, &body)?;
    spool.put_envelope(&keys, Bytes::from(sealed)).await?;
    let drained = spool.drain(&a.engine, a.node.blobs()).await?;
    assert_eq!(drained.applied, 0, "{drained:?}");
    assert_eq!(drained.burns_received, 0, "{drained:?}");
    assert!(drained.not_member >= 1, "{drained:?}");
    let id = second.id.clone();
    let kept = with_engine(&a.engine, move |e| e.item(&id)).await?;
    assert_eq!(kept.status, ItemStatus::Active);
    stop(a).await?;
    stop(b).await?;
    stop(t).await?;
    Ok(())
}
