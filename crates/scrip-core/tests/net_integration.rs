//! Real iroh endpoints on loopback (relays disabled): pairing, sync, membership, burns.

use std::sync::{Arc, Mutex};

use scrip_core::net::{MeshNode, NetConfig, SharedEngine, with_engine};
use scrip_core::{CoreError, Engine, Item, NewItem, Result, now_ms};

struct Peer {
    node: MeshNode,
    engine: SharedEngine,
    _dir: tempfile::TempDir,
}

async fn peer(name: &str) -> Result<Peer> {
    let dir = tempfile::tempdir()?;
    let engine: SharedEngine = Arc::new(Mutex::new(Engine::open(dir.path(), name)?));
    let config = NetConfig {
        device_name: name.to_owned(),
        offline: true,
        bind: "127.0.0.1:0"
            .parse()
            .map_err(|e| CoreError::Invalid(format!("{e}")))?,
    };
    let node = MeshNode::spawn(engine.clone(), config).await?;
    Ok(Peer {
        node,
        engine,
        _dir: dir,
    })
}

async fn add(p: &Peer, text: &str) -> Result<Item> {
    let text = text.to_owned();
    with_engine(&p.engine, move |e| e.add(NewItem::Text { text }, now_ms())).await
}

async fn text(p: &Peer, id: &str) -> Result<Option<String>> {
    let id = id.to_owned();
    with_engine(&p.engine, move |e| {
        Ok(e.item(&id)?.content.and_then(|c| c.inline_text))
    })
    .await
}

async fn mesh_secret(p: &Peer) -> Result<[u8; 32]> {
    with_engine(&p.engine, |e| Ok(*e.mesh_secret()?.as_bytes())).await
}

#[tokio::test(flavor = "multi_thread")]
async fn pair_then_sync_both_ways() -> Result<()> {
    let laptop = peer("laptop").await?;
    let phone = peer("phone").await?;
    let note = add(&laptop, "from laptop").await?;
    with_engine(&laptop.engine, |e| e.set_scratchpad("shared pad")).await?;

    let ticket = laptop.node.invite()?;
    let report = phone.node.join(&ticket).await?;
    assert!(report.crdt_changed);
    assert_eq!(report.content_received, 1);
    assert_eq!(
        text(&phone, &note.id).await?.as_deref(),
        Some("from laptop")
    );
    assert_eq!(
        with_engine(&phone.engine, |e| Ok(e.scratchpad())).await?,
        "shared pad"
    );
    assert_eq!(mesh_secret(&phone).await?, mesh_secret(&laptop).await?);
    for p in [&laptop, &phone] {
        assert_eq!(with_engine(&p.engine, |e| Ok(e.devices().len())).await?, 2);
    }

    // Phone adds something and pushes it back.
    let reply = add(&phone, "from phone").await?;
    let report = phone.node.sync_with(laptop.node.addr()).await?;
    assert_eq!(report.content_sent, 1);
    assert_eq!(
        text(&laptop, &reply.id).await?.as_deref(),
        Some("from phone")
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn invites_are_single_use() -> Result<()> {
    let laptop = peer("laptop").await?;
    let phone = peer("phone").await?;
    let intruder = peer("intruder").await?;
    let ticket = laptop.node.invite()?;
    phone.node.join(&ticket).await?;
    let replay = intruder.node.join(&ticket).await;
    assert!(
        replay.is_err(),
        "a redeemed invite must not admit a second device"
    );
    assert_ne!(mesh_secret(&intruder).await?, mesh_secret(&laptop).await?);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn non_members_are_refused_on_both_sides() -> Result<()> {
    let laptop = peer("laptop").await?;
    let outsider = peer("outsider").await?;
    add(&laptop, "private").await?;

    // Outbound: the outsider's own node refuses to dial a non-member.
    assert!(matches!(
        outsider.node.sync_with(laptop.node.addr()).await,
        Err(CoreError::NotAMember(_))
    ));

    // Inbound: even if the outsider lists the laptop, the laptop refuses the connection.
    let laptop_id = hex::encode(laptop.node.id().as_bytes());
    with_engine(&outsider.engine, move |e| {
        e.add_device(&laptop_id, "laptop", now_ms())
    })
    .await?;
    assert!(outsider.node.sync_with(laptop.node.addr()).await.is_err());
    assert!(
        with_engine(&outsider.engine, |e| e.feed(now_ms(), None, 10, 0))
            .await?
            .is_empty()
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn members_admitted_elsewhere_are_trusted_mesh_wide() -> Result<()> {
    let a = peer("a").await?;
    let b = peer("b").await?;
    let c = peer("c").await?;
    b.node.join(&a.node.invite()?).await?;
    // C joins via B; A learns about C when it next syncs with B.
    c.node.join(&b.node.invite()?).await?;
    a.node.sync_with(b.node.addr()).await?;
    let from_c = add(&c, "hello from c").await?;
    c.node.sync_with(a.node.addr()).await?;
    assert_eq!(text(&a, &from_c.id).await?.as_deref(), Some("hello from c"));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn burns_propagate_and_purge_over_the_network() -> Result<()> {
    let a = peer("a").await?;
    let b = peer("b").await?;
    let secret = add(&a, "burn after reading").await?;
    b.node.join(&a.node.invite()?).await?;
    assert!(text(&b, &secret.id).await?.is_some());

    let id = secret.id.clone();
    with_engine(&a.engine, move |e| e.burn(&id)).await?;
    a.node.sync_with(b.node.addr()).await?;
    assert_eq!(text(&b, &secret.id).await?, None);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn joins_are_refused_when_paired_self_or_uninvited() -> Result<()> {
    let a = peer("a").await?;
    let b = peer("b").await?;
    let c = peer("c").await?;
    b.node.join(&a.node.invite()?).await?;
    let a_secret = mesh_secret(&a).await?;

    // Already paired: b cannot be pulled into c's mesh.
    assert!(b.node.join(&c.node.invite()?).await.is_err());
    assert_eq!(mesh_secret(&b).await?, a_secret);
    // Self-join is refused.
    assert!(c.node.join(&c.node.invite()?).await.is_err());

    // A forged ticket for a node with no open invite is refused before any token check.
    let mut forged = a.node.invite()?;
    let d = peer("d").await?;
    forged.token = [0x42; 16];
    assert!(d.node.join(&forged).await.is_err());
    assert_ne!(mesh_secret(&d).await?, a_secret);
    Ok(())
}
