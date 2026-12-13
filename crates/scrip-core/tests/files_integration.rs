//! File items end to end over real iroh endpoints on loopback (relays disabled): blobs travel
//! between members, burns purge them everywhere, and nobody else can download them.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use iroh_blobs::protocol::GetRequest;
use scrip_core::blobs::{BlobStore, parse_hash};
use scrip_core::net::{MeshNode, NetConfig, SharedEngine, approve_all, with_engine};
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
    let dir = tempfile::tempdir()?;
    let engine: SharedEngine = Arc::new(Mutex::new(Engine::open(dir.path(), name)?));
    let blobs = BlobStore::open_with(&dir.path().join("blobs"), Duration::from_millis(100)).await?;
    let config = NetConfig {
        device_name: name.to_owned(),
        offline: true,
        approve_joiner: approve_all(),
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

    // The receiving device initiates: it gets the metadata, the content, then the bytes.
    let report = b.node.sync_with(a.node.addr()).await?;
    assert_eq!(report.content_received, 1);
    assert_eq!(report.blobs_received, 1);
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
    assert!(b.node.blobs().has(&blob).await?);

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
    with_engine(&a.engine, move |e| e.add_device(&member_id, "m", now_ms())).await?;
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
    // ...nor a file once it is burned.
    let id = item.id.clone();
    with_engine(&a.engine, move |e| e.burn(&id)).await?;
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
    assert_eq!(report.blobs_received, 1, "only the small file is fetched");
    assert!(b.node.blobs().has(&blob_of(&small)?).await?);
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
            },
            &mut quiet,
        )
        .await?;
    assert!(matches!(listed, Response::Items { items } if items.len() == 1));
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
