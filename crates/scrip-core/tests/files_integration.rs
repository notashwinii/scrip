//! File items end to end over real iroh endpoints on loopback (relays disabled): blobs travel
//! between members, burns purge them everywhere, and nobody else can download them.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use iroh_blobs::protocol::GetRequest;
use scrip_core::blobs::{BlobStore, parse_hash};
use scrip_core::net::blobs::MAX_AUTO_FAILURES;
use scrip_core::net::{
    APPROVAL_TIMEOUT, MeshNode, NetConfig, SharedEngine, approve_all, with_engine,
};
use scrip_core::service::{Request, Response, Service, ServiceConfig};
use scrip_core::{BlobRef, CoreError, Engine, Item, ItemKind, NewItem, Result, now_ms};

struct Peer {
    node: MeshNode,
    engine: SharedEngine,
    _dir: tempfile::TempDir,
}

fn io<E: std::fmt::Display>(e: E) -> CoreError {
    CoreError::Invalid(e.to_string())
}

async fn peer(name: &str) -> Result<Peer> {
    peer_with_gc(name, Duration::from_millis(100)).await
}

/// A peer whose blob collector runs every `gc_interval`.
async fn peer_with_gc(name: &str, gc_interval: Duration) -> Result<Peer> {
    let dir = tempfile::tempdir()?;
    let engine: SharedEngine = Arc::new(Mutex::new(Engine::open(dir.path(), name)?));
    let blobs = BlobStore::open_with(&dir.path().join("blobs"), gc_interval).await?;
    let config = NetConfig {
        device_name: name.to_owned(),
        offline: true,
        approve_joiner: approve_all(),
        pair_retry_backoff: Duration::from_millis(1),
        approval_timeout: APPROVAL_TIMEOUT,
        imported: None,
        removal_made: None,
        bind: "127.0.0.1:0".parse().map_err(io)?,
    };
    let node = MeshNode::spawn(engine.clone(), blobs, config).await?;
    Ok(Peer {
        node,
        engine,
        _dir: dir,
    })
}

/// Deterministic bytes that are not valid UTF-8 and span many transfer chunks.
fn sample(len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| u8::try_from((i * 7 + i / 251) % 256).unwrap_or(0xff))
        .collect()
}

fn chunks(
    data: &[u8],
) -> impl futures_util::Stream<Item = std::io::Result<Bytes>> + Send + 'static {
    let parts: Vec<std::io::Result<Bytes>> = data
        .chunks(64 * 1024)
        .map(|c| Ok(Bytes::copy_from_slice(c)))
        .collect();
    futures_util::stream::iter(parts)
}

fn blob_of(item: &Item) -> Result<BlobRef> {
    item.content
        .as_ref()
        .and_then(|c| c.blob.clone())
        .ok_or_else(|| CoreError::Invalid("no blob".into()))
}

/// Polls `check` until it holds (blob GC and background fetches are asynchronous).
async fn eventually<F, Fut>(what: &str, mut check: F) -> Result<()>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<bool>>,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while !check().await? {
        if tokio::time::Instant::now() > deadline {
            return Err(CoreError::Invalid(format!("timed out waiting for {what}")));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Ok(())
}

async fn has_eventually(p: &Peer, blob: &BlobRef) -> Result<()> {
    let (store, blob) = (p.node.blobs().clone(), blob.clone());
    eventually("the file to arrive", move || {
        let (store, blob) = (store.clone(), blob.clone());
        async move { store.has(&blob).await }
    })
    .await
}

async fn paired() -> Result<(Peer, Peer)> {
    let a = peer("laptop").await?;
    let b = peer("phone").await?;
    b.node.join(&a.node.invite().await?, &approve_all()).await?;
    Ok((a, b))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_file_arrives_byte_identical() -> Result<()> {
    let (a, b) = paired().await?;
    let data = sample(700_000);
    let item = a
        .node
        .add_file("../holiday photo.JPG", chunks(&data))
        .await?;
    assert_eq!(item.kind, ItemKind::File);
    let content = item.content.clone().ok_or_else(|| io("no content"))?;
    assert_eq!(content.title.as_deref(), Some("_holiday photo.JPG"));
    assert_eq!(content.mime.as_deref(), Some("image/jpeg"));
    let blob = blob_of(&item)?;
    assert_eq!(blob.size, 700_000);
    assert_eq!(blob.hash, blake3::hash(&data).to_hex().to_string());

    // The receiving device initiates: it gets the metadata and content, then (in the
    // background) the bytes.
    let report = b.node.sync_with(a.node.addr()).await?;
    assert_eq!(report.content_received, 1);
    has_eventually(&b, &blob).await?;
    assert_eq!(b.node.blobs().read_to_vec(&blob).await?, data);

    // The sending device initiates: the receiver fetches in the background.
    let second = sample(5_000);
    let item2 = a.node.add_file("notes.bin", chunks(&second)).await?;
    let blob2 = blob_of(&item2)?;
    a.node.sync_with(b.node.addr()).await?;
    eventually("the background fetch", || {
        let (store, blob) = (b.node.blobs().clone(), blob2.clone());
        async move { store.has(&blob).await }
    })
    .await?;
    assert_eq!(b.node.blobs().read_to_vec(&blob2).await?, second);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn burning_a_file_purges_its_bytes_on_every_device() -> Result<()> {
    let (a, b) = paired().await?;
    let item = a
        .node
        .add_file("secret.pdf", chunks(&sample(40_000)))
        .await?;
    let blob = blob_of(&item)?;
    b.node.sync_with(a.node.addr()).await?;
    has_eventually(&b, &blob).await?;

    let id = item.id.clone();
    with_engine(&a.engine, move |e| e.burn(&id)).await?;
    a.node.reconcile_blobs().await?;
    a.node.sync_with(b.node.addr()).await?;
    for (who, node) in [("laptop", &a.node), ("phone", &b.node)] {
        let store = node.blobs().clone();
        let blob = blob.clone();
        eventually(&format!("the {who} to delete the bytes"), move || {
            let (store, blob) = (store.clone(), blob.clone());
            async move { Ok(!store.has(&blob).await?) }
        })
        .await?;
        assert!(node.blobs().tagged_items().await?.is_empty());
    }
    Ok(())
}

/// Downloads `request` from `target` over the blob protocol from a separate endpoint.
async fn try_download(
    endpoint: &iroh::Endpoint,
    target: &MeshNode,
    request: GetRequest,
) -> std::result::Result<(), String> {
    let store = iroh_blobs::store::mem::MemStore::new();
    let conn = endpoint
        .connect(target.addr(), iroh_blobs::ALPN)
        .await
        .map_err(|e| e.to_string())?;
    let hash = request.hash;
    store
        .remote()
        .execute_get(conn, request)
        .await
        .map_err(|e| e.to_string())?;
    match store
        .blobs()
        .status(hash)
        .await
        .map_err(|e| e.to_string())?
    {
        iroh_blobs::api::proto::BlobStatus::Complete { .. } => Ok(()),
        other => Err(format!("incomplete: {other:?}")),
    }
}

async fn raw_endpoint() -> Result<iroh::Endpoint> {
    iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
        .relay_mode(iroh::RelayMode::Disabled)
        .clear_address_lookup()
        .bind_addr("127.0.0.1:0".parse::<std::net::SocketAddr>().map_err(io)?)
        .map_err(io)?
        .bind()
        .await
        .map_err(io)
}

#[tokio::test(flavor = "multi_thread")]
async fn only_members_can_download_and_only_retained_files() -> Result<()> {
    let a = peer("laptop").await?;
    let item = a
        .node
        .add_file("private.txt", chunks(b"for my devices only"))
        .await?;
    let hash = parse_hash(&blob_of(&item)?.hash)?;

    // A device that was never paired, knowing the hash, is refused before anything is served.
    let stranger = raw_endpoint().await?;
    assert!(
        try_download(&stranger, &a.node, GetRequest::blob(hash))
            .await
            .is_err()
    );

    // Once listed as a member, the same endpoint may download the retained file...
    let member_id = hex::encode(stranger.id().as_bytes());
    with_engine(&a.engine, move |e| e.admit(&member_id, "m", now_ms())).await?;
    try_download(&stranger, &a.node, GetRequest::blob(hash))
        .await
        .map_err(io)?;
    // ...but not as a hash sequence (which would serve whatever hashes the file contains)...
    assert!(
        try_download(&stranger, &a.node, GetRequest::all(hash))
            .await
            .is_err()
    );
    // ...nor bytes in the store that no retained item references...
    let (_held, stray) = a.node.blobs().import(chunks(b"not an item")).await?;
    assert!(
        try_download(
            &stranger,
            &a.node,
            GetRequest::blob(parse_hash(&stray.hash)?)
        )
        .await
        .is_err()
    );
    // ...nor via get-many, push, or observe requests...
    refused_other_requests(&stranger, &a.node, hash).await?;
    // ...nor a file once it is burned.
    let id = item.id.clone();
    with_engine(&a.engine, move |e| e.burn(&id)).await?;
    a.node.reconcile_blobs().await?;
    assert!(
        try_download(&stranger, &a.node, GetRequest::blob(hash))
            .await
            .is_err()
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn large_files_wait_for_an_explicit_fetch() -> Result<()> {
    let (a, b) = paired().await?;
    // Content arrives with sync; bytes beyond the auto-fetch budget do not.
    let big = BlobRef {
        hash: blake3::hash(b"pretend").to_hex().to_string(),
        size: scrip_core::files::AUTO_FETCH_BUDGET + 1,
    };
    with_engine(&a.engine, move |e| {
        e.add(
            NewItem::File {
                name: "big.iso".into(),
                mime: None,
                blob: big,
            },
            now_ms(),
        )
    })
    .await?;
    let small = a.node.add_file("small.bin", chunks(&sample(1000))).await?;
    let report = b.node.sync_with(a.node.addr()).await?;
    assert_eq!(report.content_received, 2);
    has_eventually(&b, &blob_of(&small)?).await?;
    // Skipped for size, not failed; and listed as not here yet.
    let listed = list(&b).await?;
    assert_eq!(listed.len(), 2);
    let big_id = listed
        .iter()
        .find(|i| i.content.as_ref().and_then(|c| c.title.as_deref()) == Some("big.iso"))
        .map(|i| i.id.clone())
        .ok_or_else(|| io("big file not listed"))?;
    assert_eq!(b.node.fetch_failures(&big_id), 0);
    Ok(())
}

#[test]
fn retained_blobs_follow_burns_and_garbage_collection() -> Result<()> {
    let mut e = Engine::in_memory("solo")?;
    let blob = BlobRef {
        hash: "ab".repeat(32),
        size: 3,
    };
    let now = now_ms();
    let item = e.add(
        NewItem::File {
            name: "a.txt".into(),
            mime: Some("text/plain".into()),
            blob: blob.clone(),
        },
        now,
    )?;
    e.add(NewItem::Text { text: "t".into() }, now)?;
    assert_eq!(e.retained_blobs(now)?.get(&item.id), Some(&blob));
    assert_eq!(e.wanted_blobs(now)?, vec![(item.id.clone(), blob.clone())]);
    // Expired but within the grace period: still kept (a late pin can save it), not wanted.
    let expired = now + scrip_core::model::DEFAULT_TTL_MS + 1;
    assert!(e.retained_blobs(expired)?.contains_key(&item.id));
    assert!(e.wanted_blobs(expired)?.is_empty());
    let gone = expired + scrip_core::engine::GC_GRACE_MS;
    assert!(e.retained_blobs(gone)?.is_empty());

    e.burn(&item.id)?;
    assert!(e.retained_blobs(now)?.is_empty());
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn the_service_saves_files_without_clobbering() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let service = Service::start(ServiceConfig {
        data_dir: dir.path().join("data"),
        device_name: "solo".into(),
        offline: true,
        bind: "127.0.0.1:0".parse().map_err(io)?,
    })
    .await?;
    let data = sample(123_457);
    let item = service.add_file("report.pdf", chunks(&data)).await?;
    let out = dir.path().join("out");
    std::fs::create_dir(&out)?;
    let reference = &item.id[item.id.len() - 6..];
    let saved = service.save_file(reference, &out, false).await?;
    assert_eq!(saved, out.join("report.pdf"));
    assert_eq!(std::fs::read(&saved)?, data);
    assert!(service.save_file(reference, &out, false).await.is_err());
    service.save_file(reference, &out, true).await?;

    // The feed lists it, and a text item is not a file.
    let mut quiet = scrip_core::service::NoPrompts;
    let listed = service
        .handle(
            Request::List {
                limit: 10,
                query: None,
                kinds: None,
            },
            &mut quiet,
        )
        .await?;
    assert!(matches!(listed, Response::Items { items, .. } if items.len() == 1));
    let note = service
        .handle(Request::Add { text: "hi".into() }, &mut quiet)
        .await?;
    let Response::Item { item: note } = note else {
        return Err(io("no item"));
    };
    assert!(service.open_file(&note.id).await.is_err());

    // Burning deletes the bytes from disk (after the collector runs).
    service
        .handle(
            Request::Burn {
                id: item.id.clone(),
            },
            &mut quiet,
        )
        .await?;
    let blob = blob_of(&item)?;
    let data_dir = dir.path().join("data/blobs/data");
    let file_name = format!("{}.data", blob.hash);
    eventually("the burned file to leave the disk", || {
        let path = data_dir.join(&file_name);
        async move { Ok(!path.exists()) }
    })
    .await?;
    service.shutdown().await
}

async fn list(p: &Peer) -> Result<Vec<Item>> {
    with_engine(&p.engine, |e| e.feed(now_ms(), None, 100, 0)).await
}

/// Get-many, push and observe requests are refused even to a member, for a servable hash.
async fn refused_other_requests(
    endpoint: &iroh::Endpoint,
    target: &MeshNode,
    hash: iroh_blobs::Hash,
) -> Result<()> {
    use futures_util::StreamExt;
    use iroh_blobs::protocol::{ChunkRangesSeq, GetManyRequest, ObserveRequest, PushRequest};
    let store = iroh_blobs::store::mem::MemStore::new();
    let conn = endpoint
        .connect(target.addr(), iroh_blobs::ALPN)
        .await
        .map_err(io)?;
    let many = store
        .remote()
        .execute_get_many(
            conn.clone(),
            GetManyRequest::new(vec![hash], ChunkRangesSeq::all()),
        )
        .await;
    let got_many = matches!(
        store.blobs().status(hash).await.map_err(io)?,
        iroh_blobs::api::proto::BlobStatus::Complete { .. }
    );
    assert!(many.is_err() || !got_many, "get-many must be refused");
    let pushed = store
        .remote()
        .execute_push(
            conn.clone(),
            PushRequest::new(iroh_blobs::Hash::EMPTY, ChunkRangesSeq::all()),
        )
        .await;
    assert!(pushed.is_err(), "push must be refused");
    let mut observed = std::pin::pin!(store.remote().observe(conn, ObserveRequest::new(hash)));
    let first = tokio::time::timeout(Duration::from_secs(10), observed.next())
        .await
        .map_err(io)?;
    assert!(
        !matches!(first, Some(Ok(_))),
        "observe must be refused: {first:?}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn empty_files_round_trip() -> Result<()> {
    let (a, b) = paired().await?;
    let item = a.node.add_file("empty.txt", chunks(b"")).await?;
    let blob = blob_of(&item)?;
    assert_eq!(blob.size, 0);
    assert_eq!(blob.hash, scrip_core::model::EMPTY_BLOB_HASH);
    b.node.sync_with(a.node.addr()).await?;
    let id = item.id.clone();
    let store = b.node.blobs().clone();
    eventually("the empty file to be kept", move || {
        let (store, id) = (store.clone(), id.clone());
        async move { Ok(store.tagged_items().await?.contains(&id)) }
    })
    .await?;
    b.node.fetch_file(&item.id).await?;
    assert!(b.node.blobs().read_to_vec(&blob).await?.is_empty());
    assert_eq!(b.node.fetch_failures(&item.id), 0);
    Ok(())
}

/// A peer claiming a size its blob does not have is not retried forever, and its file does
/// not use up the automatic budget of the honest files behind it.
#[tokio::test(flavor = "multi_thread")]
async fn a_size_lying_file_neither_starves_others_nor_retries_forever() -> Result<()> {
    let (a, b) = paired().await?;
    let honest = a.node.add_file("honest.bin", chunks(&sample(4000))).await?;
    // Newer, so tried first: claims the whole automatic budget but is 1 KiB.
    let (_held, real) = a.node.blobs().import(chunks(&sample(1024))).await?;
    let lie = BlobRef {
        hash: real.hash.clone(),
        size: scrip_core::files::AUTO_FETCH_BUDGET,
    };
    let liar = with_engine(&a.engine, move |e| {
        e.add(
            NewItem::File {
                name: "liar.bin".into(),
                mime: None,
                blob: lie,
            },
            now_ms(),
        )
    })
    .await?;
    a.node.reconcile_blobs().await?;

    // One sync, one background run: the honest file still arrives.
    b.node.sync_with(a.node.addr()).await?;
    has_eventually(&b, &blob_of(&honest)?).await?;
    let id = liar.id.clone();
    eventually("the lie to be noticed", || {
        let failures = b.node.fetch_failures(&id);
        async move { Ok(failures >= 1) }
    })
    .await?;
    for _ in 0..(MAX_AUTO_FAILURES + 2) {
        b.node.fetch_from(a.node.addr()).await?;
    }
    let settled = b.node.fetch_failures(&liar.id);
    assert!(settled >= MAX_AUTO_FAILURES, "{settled}");
    b.node.fetch_from(a.node.addr()).await?;
    assert_eq!(b.node.fetch_failures(&liar.id), settled, "no longer tried");
    assert!(!b.node.blobs().has(&blob_of(&liar)?).await?);
    Ok(())
}

/// A long on-demand download never holds up a sync.
#[tokio::test(flavor = "multi_thread")]
async fn syncs_do_not_wait_for_downloads() -> Result<()> {
    let (a, b) = paired().await?;
    let data = sample(usize::try_from(scrip_core::files::AUTO_FETCH_BUDGET).map_err(io)? + 4096);
    let item = a.node.add_file("big.bin", chunks(&data)).await?;
    let blob = blob_of(&item)?;
    drop(data);
    b.node.sync_with(a.node.addr()).await?;
    let b = Arc::new(b);
    let grab = tokio::spawn({
        let (b, id) = (b.clone(), item.id.clone());
        async move { b.node.fetch_file(&id).await }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    for _ in 0..3 {
        let started = tokio::time::Instant::now();
        b.node.sync_with(a.node.addr()).await?;
        assert!(started.elapsed() < Duration::from_secs(5), "sync waited");
    }
    grab.await.map_err(io)??;
    assert!(b.node.blobs().has(&blob).await?);
    assert_eq!(b.node.fetches_in_flight(), 0);

    // A grab cancelled part way (Ctrl-C) leaves no lock behind.
    let other = a
        .node
        .add_file("other.bin", chunks(&sample(8 * 1024 * 1024)))
        .await?;
    b.node.sync_with(a.node.addr()).await?;
    let cancelled = tokio::spawn({
        let (b, id) = (b.clone(), other.id.clone());
        async move { b.node.fetch_file(&id).await }
    });
    tokio::time::sleep(Duration::from_millis(5)).await;
    cancelled.abort();
    let _ = cancelled.await;
    let node = b.clone();
    eventually("download locks to be released", move || {
        let busy = node.node.fetches_in_flight();
        async move { Ok(busy == 0) }
    })
    .await?;
    Ok(())
}

/// Bytes are served only while the item is in the feed; after expiry they are kept (a late pin
/// can still save them) but no longer served.
#[tokio::test(flavor = "multi_thread")]
async fn serving_stops_when_the_item_expires() -> Result<()> {
    let a = peer("laptop").await?;
    let (_held, blob) = a.node.blobs().import(chunks(b"short-lived")).await?;
    let hash = parse_hash(&blob.hash)?;
    // Expires 1.2 s from here: served now, gone after the sleep below.
    let created = now_ms() - scrip_core::model::DEFAULT_TTL_MS + 1_200;
    let item = with_engine(&a.engine, {
        let blob = blob.clone();
        move |e| {
            e.add(
                NewItem::File {
                    name: "brief.txt".into(),
                    mime: None,
                    blob,
                },
                created,
            )
        }
    })
    .await?;
    a.node.reconcile_blobs().await?;
    let member = raw_endpoint().await?;
    let member_id = hex::encode(member.id().as_bytes());
    with_engine(&a.engine, move |e| e.admit(&member_id, "m", now_ms())).await?;
    try_download(&member, &a.node, GetRequest::blob(hash))
        .await
        .map_err(io)?;
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    assert!(
        try_download(&member, &a.node, GetRequest::blob(hash))
            .await
            .is_err()
    );
    a.node.reconcile_blobs().await?;
    assert!(a.node.blobs().tagged_items().await?.contains(&item.id));
    Ok(())
}

/// An upload whose local source fails mid-way reports that failure at once and adds nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_failing_upload_reports_the_real_error_quickly() -> Result<()> {
    struct Failing(usize);
    impl std::io::Read for Failing {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.0 == 0 {
                return Err(std::io::Error::other("disk on fire"));
            }
            let n = buf.len().min(self.0);
            buf[..n].fill(7);
            self.0 -= n;
            Ok(n)
        }
    }
    let dir = tempfile::tempdir()?;
    let service = Arc::new(
        Service::start(ServiceConfig {
            data_dir: dir.path().join("data"),
            device_name: "solo".into(),
            offline: true,
            bind: "127.0.0.1:0".parse().map_err(io)?,
        })
        .await?,
    );
    let socket = dir.path().join("scrip.sock");
    let listener = scrip_core::service::ipc::bind(&socket)?;
    let server = tokio::spawn(scrip_core::service::ipc::serve(service.clone(), listener));
    let started = tokio::time::Instant::now();
    let sent = tokio::task::spawn_blocking({
        let socket = socket.clone();
        move || scrip_core::service::ipc::send_file(&socket, "x.bin", &mut Failing(3_000_000))
    })
    .await
    .map_err(io)?;
    let err = sent.err().ok_or_else(|| io("the upload succeeded"))?;
    assert!(err.to_string().contains("disk on fire"), "{err}");
    assert!(started.elapsed() < Duration::from_secs(5));
    let listed = tokio::task::spawn_blocking(move || {
        scrip_core::service::ipc::call(
            &socket,
            &Request::List {
                limit: 10,
                query: None,
                kinds: None,
            },
            &mut NoClientPrompts,
        )
    })
    .await
    .map_err(io)??;
    assert!(matches!(listed, Response::Items { items, .. } if items.is_empty()));
    server.abort();
    Ok(())
}

struct NoClientPrompts;

impl scrip_core::service::ipc::ClientPrompts for NoClientPrompts {
    fn ticket(&mut self, _ticket: &str) {}

    fn confirm(&mut self, _peer_id: &str, _peer_name: &str, _code: &str) -> bool {
        false
    }
}

/// A burn stops serving the file at once, on the local and the peer path, without waiting
/// for the blob store to be reconciled.
#[tokio::test(flavor = "multi_thread")]
async fn burns_stop_serving_immediately() -> Result<()> {
    let a = peer("laptop").await?;
    let mine = a.node.add_file("mine.txt", chunks(b"burn me here")).await?;
    let theirs = a
        .node
        .add_file("theirs.txt", chunks(b"burned elsewhere"))
        .await?;
    let member = raw_endpoint().await?;
    let member_id = hex::encode(member.id().as_bytes());
    with_engine(&a.engine, move |e| e.admit(&member_id, "m", now_ms())).await?;
    for item in [&mine, &theirs] {
        let hash = parse_hash(&blob_of(item)?.hash)?;
        try_download(&member, &a.node, GetRequest::blob(hash))
            .await
            .map_err(io)?;
    }
    let (local, remote) = (mine.id.clone(), theirs.id.clone());
    with_engine(&a.engine, move |e| {
        e.burn(&local)?;
        e.apply_peer_burns(&[remote], now_ms())
    })
    .await?;
    for item in [&mine, &theirs] {
        let hash = parse_hash(&blob_of(item)?.hash)?;
        assert!(
            try_download(&member, &a.node, GetRequest::blob(hash))
                .await
                .is_err()
        );
    }
    Ok(())
}

/// Files already on a device are servable from the first request after it starts.
#[tokio::test(flavor = "multi_thread")]
async fn a_restarted_node_serves_from_the_start() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let engine: SharedEngine = Arc::new(Mutex::new(Engine::open(dir.path(), "laptop")?));
    let blobs = BlobStore::open_with(&dir.path().join("blobs"), Duration::from_millis(100)).await?;
    let (held, blob) = blobs.import(chunks(b"kept across restarts")).await?;
    let member = raw_endpoint().await?;
    let member_id = hex::encode(member.id().as_bytes());
    with_engine(&engine, {
        let blob = blob.clone();
        move |e| {
            e.admit(&member_id, "m", now_ms())?;
            e.add(
                NewItem::File {
                    name: "kept.txt".into(),
                    mime: None,
                    blob,
                },
                now_ms(),
            )
        }
    })
    .await?;
    let node = MeshNode::spawn(
        engine,
        blobs,
        NetConfig {
            device_name: "laptop".into(),
            offline: true,
            approve_joiner: approve_all(),
            pair_retry_backoff: Duration::from_millis(1),
            approval_timeout: APPROVAL_TIMEOUT,
            imported: None,
            removal_made: None,
            bind: "127.0.0.1:0".parse().map_err(io)?,
        },
    )
    .await?;
    drop(held);
    try_download(&member, &node, GetRequest::blob(parse_hash(&blob.hash)?))
        .await
        .map_err(io)?;
    Ok(())
}

/// Only files whose bytes are fully here are servable.
#[tokio::test(flavor = "multi_thread")]
async fn only_stored_files_are_servable() -> Result<()> {
    let a = peer("laptop").await?;
    let blob = BlobRef {
        hash: blake3::hash(b"pretend").to_hex().to_string(),
        size: 7,
    };
    let hash = parse_hash(&blob.hash)?;
    with_engine(&a.engine, {
        let blob = blob.clone();
        move |e| {
            e.add(
                NewItem::File {
                    name: "p.txt".into(),
                    mime: None,
                    blob,
                },
                now_ms(),
            )
        }
    })
    .await?;
    a.node.reconcile_blobs().await?;
    assert!(!a.node.blobs().is_servable(&hash, now_ms()));
    let (_held, stored) = a.node.blobs().import(chunks(b"pretend")).await?;
    assert_eq!(stored, blob);
    a.node.reconcile_blobs().await?;
    assert!(a.node.blobs().is_servable(&hash, now_ms()));
    Ok(())
}

/// A lost or unreachable peer is not the file's fault: it does not count as a failure.
#[tokio::test(flavor = "multi_thread")]
async fn unreachable_peers_do_not_count_as_failures() -> Result<()> {
    let (a, b) = paired().await?;
    // Over the automatic budget, so only an explicit fetch tries it.
    let big = a
        .node
        .add_file(
            "big.bin",
            chunks(&sample(
                usize::try_from(scrip_core::files::AUTO_FETCH_BUDGET).map_err(io)? + 1,
            )),
        )
        .await?;
    b.node.sync_with(a.node.addr()).await?;
    a.node.shutdown().await?;
    assert!(b.node.fetch_file(&big.id).await.is_err());
    assert_eq!(b.node.fetch_failures(&big.id), 0);
    Ok(())
}

/// A downloaded blob stays protected until its item tag is set: with the collector running
/// constantly, every fetched file must survive.
#[tokio::test(flavor = "multi_thread")]
async fn downloads_survive_a_busy_collector() -> Result<()> {
    let a = peer("laptop").await?;
    let b = peer_with_gc("phone", Duration::from_millis(1)).await?;
    b.node.join(&a.node.invite().await?, &approve_all()).await?;
    let mut blobs = Vec::new();
    for i in 0..20u8 {
        let data = [sample(3000), vec![i]].concat();
        let item = a.node.add_file(&format!("f{i}.bin"), chunks(&data)).await?;
        blobs.push(blob_of(&item)?);
    }
    b.node.sync_with(a.node.addr()).await?;
    for blob in &blobs {
        has_eventually(&b, blob).await?;
    }
    // Still there a while later: tagged, not just briefly present.
    tokio::time::sleep(Duration::from_millis(300)).await;
    for blob in &blobs {
        assert!(b.node.blobs().has(blob).await?);
    }
    Ok(())
}
