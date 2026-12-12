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

    let ticket = laptop.node.invite().await?;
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
    let ticket = laptop.node.invite().await?;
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
    b.node.join(&a.node.invite().await?).await?;
    // C joins via B; A learns about C when it next syncs with B.
    c.node.join(&b.node.invite().await?).await?;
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
    b.node.join(&a.node.invite().await?).await?;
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
    let first = a.node.invite().await?;
    b.node.join(&first).await?;
    let a_secret = mesh_secret(&a).await?;

    // Already paired: b cannot be pulled into c's mesh.
    assert!(b.node.join(&c.node.invite().await?).await.is_err());
    assert_eq!(mesh_secret(&b).await?, a_secret);
    // Self-join is refused.
    assert!(c.node.join(&c.node.invite().await?).await.is_err());

    // a has no open invite now (b redeemed it): a forged ticket is refused at the door.
    let mut forged = first.clone();
    forged.token = [0x42; 16];
    let d = peer("d").await?;
    assert!(d.node.join(&forged).await.is_err());
    assert_ne!(mesh_secret(&d).await?, a_secret);
    // And with an invite open, a wrong token is still rejected.
    let _open = a.node.invite().await?;
    assert!(d.node.join(&forged).await.is_err());
    Ok(())
}

/// A member overwriting this device's own entry mid-session cannot make this device consider
/// itself a non-member (the trusted-member model still lets members evict each other; this only
/// guarantees a device never self-bricks).
#[tokio::test(flavor = "multi_thread")]
async fn own_member_entry_is_restored_after_tampering() -> Result<()> {
    let a = peer("a").await?;
    let b = peer("b").await?;
    b.node.join(&a.node.invite().await?).await?;
    let b_id = hex::encode(b.node.id().as_bytes());

    let victim = b_id.clone();
    with_engine(&a.engine, move |e| e.poison_device_for_test(&victim)).await?;
    let b_vv = with_engine(&b.engine, |e| Ok(e.version_vector())).await?;
    let poisoned = with_engine(&a.engine, move |e| e.updates_since(&b_vv)).await?;
    with_engine(&b.engine, move |e| e.apply_remote(&poisoned, now_ms())).await?;

    assert!(with_engine(&b.engine, move |e| Ok(e.is_device(&b_id))).await?);
    Ok(())
}

/// A member forges operations under the author's Loro peer id and delivers them to a bystander
/// first, so the author's real burn operations later collide and are silently dropped there.
/// Burns also travel by value during sync, so the bystander still purges the item.
#[tokio::test(flavor = "multi_thread")]
async fn burn_survives_forged_operation_ids() -> Result<()> {
    let author = peer("author").await?;
    let bystander = peer("bystander").await?;
    bystander.node.join(&author.node.invite().await?).await?;
    let secret = add(&author, "hunter2 bank pin").await?;
    author.node.sync_with(bystander.node.addr()).await?;
    assert!(text(&bystander, &secret.id).await?.is_some());

    // The rogue copies the author's state, impersonates its peer id, and feeds the bystander.
    let author_updates = with_engine(&author.engine, |e| e.updates_since(&[])).await?;
    let author_peer = with_engine(&author.engine, |e| Ok(e.peer_id())).await?;
    let rogue = scrip_core::doc::ScripDoc::new();
    rogue.apply_updates(&author_updates)?;
    rogue.impersonate_peer_for_test(author_peer)?;
    rogue.set_scratchpad("forged edit")?;
    let by_vv = with_engine(&bystander.engine, |e| Ok(e.version_vector())).await?;
    let forged = rogue.updates_since(&by_vv)?;
    with_engine(&bystander.engine, move |e| {
        e.apply_remote(&forged, now_ms())
    })
    .await?;

    let id = secret.id.clone();
    with_engine(&author.engine, move |e| e.burn(&id)).await?;
    // The forged ids break the CRDT exchange between author and bystander (it fails, or ends
    // with mismatched digests), but burns travel by value first, so the purge still happens.
    let outcome = author.node.sync_with(bystander.node.addr()).await;
    assert!(
        outcome.is_err() || outcome.as_ref().is_ok_and(|r| !r.state_matches),
        "divergence must surface"
    );
    assert_eq!(
        text(&bystander, &secret.id).await?,
        None,
        "burn must reach the bystander"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn honest_sync_reports_matching_state() -> Result<()> {
    let a = peer("a").await?;
    let b = peer("b").await?;
    b.node.join(&a.node.invite().await?).await?;
    add(&a, "x").await?;
    let report = a.node.sync_with(b.node.addr()).await?;
    assert!(report.state_matches);
    assert_eq!(report.burns_received, 0);
    Ok(())
}
