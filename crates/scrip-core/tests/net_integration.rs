//! Real iroh endpoints on loopback (relays disabled): pairing, sync, membership, burns.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use scrip_core::blobs::BlobStore;

use scrip_core::net::{
    APPROVAL_TIMEOUT, Confirm, MeshNode, NetConfig, PairingPrompt, SharedEngine, approve_all,
    with_engine,
};
use scrip_core::{CoreError, Engine, Item, NewItem, Result, now_ms};
use scrip_proto::SCRIP_PAIR_ALPN;
use scrip_proto::frames::{
    PairFrame, SyncFrame, decode_frame, decode_pair_frame, encode_frame, frame_len,
};
use scrip_proto::ticket::PairingTicket;

struct Peer {
    node: MeshNode,
    engine: SharedEngine,
    _dir: tempfile::TempDir,
}

async fn peer(name: &str) -> Result<Peer> {
    peer_with(name, approve_all()).await
}

/// A device whose person has `approval_timeout` to answer every pairing question.
async fn peer_timed(name: &str, approve: Confirm, approval_timeout: Duration) -> Result<Peer> {
    let dir = tempfile::tempdir()?;
    let engine: SharedEngine = Arc::new(Mutex::new(Engine::open(dir.path(), name)?));
    let config = NetConfig {
        device_name: name.to_owned(),
        offline: true,
        approve_joiner: approve,
        pair_retry_backoff: Duration::from_millis(1),
        approval_timeout,
        imported: None,
        bind: "127.0.0.1:0"
            .parse()
            .map_err(|e| CoreError::Invalid(format!("{e}")))?,
    };
    let blobs = BlobStore::open_with(&dir.path().join("blobs"), Duration::from_millis(200)).await?;
    let node = MeshNode::spawn(engine.clone(), blobs, config).await?;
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
    let report = phone.node.join(&ticket, &approve_all()).await?;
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
    phone.node.join(&ticket, &approve_all()).await?;
    let replay = intruder.node.join(&ticket, &approve_all()).await;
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
    b.node.join(&a.node.invite().await?, &approve_all()).await?;
    // C joins via B; A learns about C when it next syncs with B.
    c.node.join(&b.node.invite().await?, &approve_all()).await?;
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
    b.node.join(&a.node.invite().await?, &approve_all()).await?;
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
    b.node.join(&first, &approve_all()).await?;
    let a_secret = mesh_secret(&a).await?;

    // Already paired: b cannot be pulled into c's mesh.
    assert!(
        b.node
            .join(&c.node.invite().await?, &approve_all())
            .await
            .is_err()
    );
    assert_eq!(mesh_secret(&b).await?, a_secret);
    // Self-join is refused.
    assert!(
        c.node
            .join(&c.node.invite().await?, &approve_all())
            .await
            .is_err()
    );

    // a has no open invite now (b redeemed it): a forged ticket is refused at the door.
    let mut forged = first.clone();
    forged.token = [0x42; 16];
    let d = peer("d").await?;
    assert!(d.node.join(&forged, &approve_all()).await.is_err());
    assert_ne!(mesh_secret(&d).await?, a_secret);
    // And with an invite open, a wrong token is still rejected.
    let _open = a.node.invite().await?;
    assert!(d.node.join(&forged, &approve_all()).await.is_err());
    Ok(())
}

/// A member overwriting this device's own entry mid-session cannot make this device consider
/// itself a non-member (the trusted-member model still lets members evict each other; this only
/// guarantees a device never self-bricks).
#[tokio::test(flavor = "multi_thread")]
async fn own_member_entry_is_restored_after_tampering() -> Result<()> {
    let a = peer("a").await?;
    let b = peer("b").await?;
    b.node.join(&a.node.invite().await?, &approve_all()).await?;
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
    bystander
        .node
        .join(&author.node.invite().await?, &approve_all())
        .await?;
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
    b.node.join(&a.node.invite().await?, &approve_all()).await?;
    add(&a, "x").await?;
    let report = a.node.sync_with(b.node.addr()).await?;
    assert!(report.state_matches);
    assert_eq!(report.burns_received, 0);
    Ok(())
}

async fn peer_with(name: &str, approve: Confirm) -> Result<Peer> {
    peer_timed(name, approve, APPROVAL_TIMEOUT).await
}

/// Records every prompt shown and answers with `answer`.
fn recording(answer: bool) -> (Confirm, Arc<Mutex<Vec<PairingPrompt>>>) {
    let seen: Arc<Mutex<Vec<PairingPrompt>>> = Arc::default();
    let log = seen.clone();
    let confirm: Confirm = Arc::new(move |p, _report| {
        if let Ok(mut v) = log.lock() {
            v.push(p);
        }
        Box::pin(async move { answer })
    });
    (confirm, seen)
}

/// Records every prompt shown, but answers only once both devices have asked (a `Barrier` of
/// two): a prompt that never appears makes the other side time out and fail the test.
fn meeting(
    answer: bool,
    gate: Arc<tokio::sync::Barrier>,
) -> (Confirm, Arc<Mutex<Vec<PairingPrompt>>>) {
    let seen: Arc<Mutex<Vec<PairingPrompt>>> = Arc::default();
    let log = seen.clone();
    let confirm: Confirm = Arc::new(move |p, _report| {
        if let Ok(mut v) = log.lock() {
            v.push(p);
        }
        let gate = gate.clone();
        Box::pin(async move {
            let both_asked = tokio::time::timeout(Duration::from_secs(5), gate.wait())
                .await
                .is_ok();
            both_asked && answer
        })
    });
    (confirm, seen)
}

#[tokio::test(flavor = "multi_thread")]
async fn both_devices_show_the_same_code_and_both_must_approve() -> Result<()> {
    let (inviter_says, inviter_saw) = recording(true);
    let laptop = peer_with("laptop", inviter_says).await?;
    let phone = peer("phone").await?;
    let (phone_says, phone_saw) = recording(true);
    phone
        .node
        .join(&laptop.node.invite().await?, &phone_says)
        .await?;
    let a = inviter_saw
        .lock()
        .map_err(|_| CoreError::Invalid("lock".into()))?
        .clone();
    let b = phone_saw
        .lock()
        .map_err(|_| CoreError::Invalid("lock".into()))?
        .clone();
    assert_eq!(a.len(), 1);
    assert_eq!(b.len(), 1);
    assert_eq!(a[0].code, b[0].code, "codes must match on both screens");
    assert_eq!(a[0].peer_name, "phone");
    assert_eq!(a[0].peer_id, hex::encode(phone.node.id().as_bytes()));
    assert_eq!(b[0].peer_id, hex::encode(laptop.node.id().as_bytes()));
    Ok(())
}

/// Someone who copied the invite (a screenshot) tries to join first. The person at the laptop
/// sees an unexpected request, declines, and the attacker gets nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_leaked_invite_is_stopped_by_inviter_approval() -> Result<()> {
    let (declines, _) = recording(false);
    let laptop = peer_with("laptop", declines).await?;
    add(&laptop, "private").await?;
    let thief = peer("iPhone (owner)").await?;
    assert!(
        thief
            .node
            .join(&laptop.node.invite().await?, &approve_all())
            .await
            .is_err()
    );
    assert_ne!(mesh_secret(&thief).await?, mesh_secret(&laptop).await?);
    assert_eq!(
        with_engine(&laptop.engine, |e| Ok(e.devices().len())).await?,
        1
    );
    assert!(
        with_engine(&thief.engine, |e| e.feed(now_ms(), None, 10, 0))
            .await?
            .is_empty()
    );
    Ok(())
}

/// Both devices show the code at the same time: each person is asked only once the other device's
/// question is open too (the answers meet at a barrier).
#[tokio::test(flavor = "multi_thread")]
async fn both_devices_show_the_code_before_either_person_answers() -> Result<()> {
    let gate = Arc::new(tokio::sync::Barrier::new(2));
    let (inviter_says, inviter_saw) = meeting(true, gate.clone());
    let laptop = peer_with("laptop", inviter_says).await?;
    let phone = peer("phone").await?;
    let (phone_says, phone_saw) = meeting(true, gate);
    phone
        .node
        .join(&laptop.node.invite().await?, &phone_says)
        .await?;
    let asked_inviter = inviter_saw
        .lock()
        .map_err(|_| CoreError::Invalid("lock".into()))?
        .clone();
    let asked_joiner = phone_saw
        .lock()
        .map_err(|_| CoreError::Invalid("lock".into()))?
        .clone();
    assert_eq!(
        asked_inviter.len(),
        1,
        "the inviting device asked its person"
    );
    assert_eq!(asked_joiner.len(), 1, "the joining device asked its person");
    assert_eq!(asked_inviter[0].code, asked_joiner[0].code);
    Ok(())
}

/// The inviter's person approves, but the joiner's person declines. The inviter must not record
/// the joiner, and the invite must stay usable for the right device.
#[tokio::test(flavor = "multi_thread")]
async fn a_joiner_that_declines_is_not_admitted() -> Result<()> {
    let (inviter_says, inviter_saw) = recording(true);
    let laptop = peer_with("laptop", inviter_says).await?;
    let phone = peer("phone").await?;
    let (declines, _) = recording(false);
    let ticket = laptop.node.invite().await?;
    assert!(phone.node.join(&ticket, &declines).await.is_err());
    // The inviter showed the code (both devices asked at the same time) but recorded nobody.
    assert_eq!(
        inviter_saw
            .lock()
            .map_err(|_| CoreError::Invalid("lock".into()))?
            .len(),
        1
    );
    assert_eq!(
        with_engine(&laptop.engine, |e| Ok(e.devices().len())).await?,
        1
    );
    assert_ne!(mesh_secret(&phone).await?, mesh_secret(&laptop).await?);

    // At the protocol level a decline does not use the invite up (the service running an
    // invitation withdraws it instead, see the service tests), so the intended device can still
    // join with it here.
    let intended = peer("phone2").await?;
    intended.node.join(&ticket, &approve_all()).await?;
    assert_eq!(
        with_engine(&laptop.engine, |e| Ok(e.devices().len())).await?,
        2
    );
    Ok(())
}

/// The inviter's person never answers: the joiner approves, but nobody is admitted and the joiner
/// adopts no secret.
#[tokio::test(flavor = "multi_thread")]
async fn an_unanswered_inviter_adds_nobody() -> Result<()> {
    let silent: Confirm = Arc::new(|_, _| Box::pin(std::future::pending()));
    let laptop = peer_timed("laptop", silent, Duration::from_millis(150)).await?;
    let phone = peer("phone").await?;
    assert!(
        phone
            .node
            .join(&laptop.node.invite().await?, &approve_all())
            .await
            .is_err()
    );
    assert_eq!(
        with_engine(&laptop.engine, |e| Ok(e.devices().len())).await?,
        1
    );
    assert_ne!(mesh_secret(&phone).await?, mesh_secret(&laptop).await?);
    Ok(())
}

/// The joiner's person never answers: the inviter approves, but nobody is admitted.
#[tokio::test(flavor = "multi_thread")]
async fn an_unanswered_joiner_adopts_nothing() -> Result<()> {
    let (inviter_says, inviter_saw) = recording(true);
    let laptop = peer_timed("laptop", inviter_says, Duration::from_secs(30)).await?;
    let phone = peer_timed("phone", approve_all(), Duration::from_millis(150)).await?;
    let silent: Confirm = Arc::new(|_, _| Box::pin(std::future::pending()));
    assert!(
        phone
            .node
            .join(&laptop.node.invite().await?, &silent)
            .await
            .is_err()
    );
    assert_eq!(
        inviter_saw
            .lock()
            .map_err(|_| CoreError::Invalid("lock".into()))?
            .len(),
        1
    );
    assert_eq!(
        with_engine(&laptop.engine, |e| Ok(e.devices().len())).await?,
        1
    );
    assert_ne!(mesh_secret(&phone).await?, mesh_secret(&laptop).await?);
    Ok(())
}

/// A peer that only speaks the first pairing protocol is an older build. The new side says so
/// instead of waiting for a handshake that cannot complete.
#[tokio::test(flavor = "multi_thread")]
async fn an_older_peer_is_asked_to_update() -> Result<()> {
    let old = raw_endpoint().await?;
    let router = iroh::protocol::Router::builder(old.clone())
        .accept(scrip_proto::SCRIP_PAIR_ALPN_V1, V1Only)
        .spawn();
    let mut ticket = scrip_proto::ticket::PairingTicket::new(
        *old.id().as_bytes(),
        u64::try_from(now_ms() / 1000).unwrap_or(0),
        Vec::new(),
        None,
    )?;
    ticket.direct_addrs = old
        .bound_sockets()
        .iter()
        .map(ToString::to_string)
        .collect();
    let phone = peer("phone").await?;
    let err = match phone.node.join(&ticket, &approve_all()).await {
        Ok(_) => {
            return Err(CoreError::Invalid(
                "an older peer must not be paired with".into(),
            ));
        }
        Err(e) => e,
    };
    assert!(
        err.to_string().contains("update Scrip on the other device"),
        "{err}"
    );
    router.shutdown().await.map_err(io)?;
    old.close().await;
    Ok(())
}

/// Answers the first pairing ALPN (as an older build would) and nothing else.
#[derive(Debug, Clone, Copy)]
struct V1Only;

impl iroh::protocol::ProtocolHandler for V1Only {
    async fn accept(
        &self,
        _connection: iroh::endpoint::Connection,
    ) -> std::result::Result<(), iroh::protocol::AcceptError> {
        Ok(())
    }
}

/// Scanning an invite must not push this device's existing private data into another mesh.
#[tokio::test(flavor = "multi_thread")]
async fn a_device_with_local_data_cannot_join() -> Result<()> {
    let laptop = peer("laptop").await?;
    let phone = peer("phone").await?;
    add(&phone, "my bank PIN 4921").await?;
    let err = phone
        .node
        .join(&laptop.node.invite().await?, &approve_all())
        .await;
    assert!(err.is_err());
    assert_eq!(
        with_engine(&laptop.engine, |e| e.feed(now_ms(), None, 10, 0))
            .await?
            .len(),
        0
    );
    Ok(())
}

/// Relayed history can list another mesh's devices, but the two meshes' devices still refuse
/// to exchange anything because neither can prove it holds the other's mesh secret.
#[tokio::test(flavor = "multi_thread")]
async fn devices_of_different_meshes_never_sync() -> Result<()> {
    let a = peer("a").await?;
    let b = peer("b").await?;
    b.node.join(&a.node.invite().await?, &approve_all()).await?;
    let c = peer("c").await?;
    let d = peer("d").await?;
    d.node.join(&c.node.invite().await?, &approve_all()).await?;
    add(&c, "mesh two secret").await?;

    // Simulate the relay: each side now lists the other as a member.
    let (a_id, c_id) = (
        hex::encode(a.node.id().as_bytes()),
        hex::encode(c.node.id().as_bytes()),
    );
    with_engine(&a.engine, move |e| e.add_device(&c_id, "c", now_ms())).await?;
    with_engine(&c.engine, move |e| e.add_device(&a_id, "a", now_ms())).await?;

    assert!(matches!(
        a.node.sync_with(c.node.addr()).await,
        Err(CoreError::NotAMember(_))
    ));
    assert!(matches!(
        c.node.sync_with(a.node.addr()).await,
        Err(CoreError::NotAMember(_))
    ));
    assert!(
        with_engine(&a.engine, |e| e.feed(now_ms(), None, 10, 0))
            .await?
            .is_empty()
    );
    Ok(())
}

/// Two devices race to use the same invite: only one approval prompt opens.
#[tokio::test(flavor = "multi_thread")]
async fn only_one_approval_prompt_per_invite() -> Result<()> {
    let prompts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = prompts.clone();
    let slow: Confirm = Arc::new(move |_, _report| {
        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Box::pin(async {
            // Long enough for the second joiner to reach the inviter while the prompt is open;
            // the outcome is the same if it arrives after, so this only has to cover a loopback
            // connect.
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            true
        })
    });
    let laptop = peer_with("laptop", slow).await?;
    let ticket = laptop.node.invite().await?;
    let p1 = peer("p1").await?;
    let p2 = peer("p2").await?;
    let ok = approve_all();
    let (r1, r2) = tokio::join!(p1.node.join(&ticket, &ok), p2.node.join(&ticket, &ok));
    assert_eq!(
        usize::from(r1.is_ok()) + usize::from(r2.is_ok()),
        1,
        "exactly one device pairs"
    );
    assert_eq!(
        prompts.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "only one prompt was shown"
    );
    Ok(())
}

fn io<E: std::fmt::Display>(e: E) -> CoreError {
    CoreError::Net(e.to_string())
}

async fn read_sync_frame(recv: &mut iroh::endpoint::RecvStream) -> Result<SyncFrame> {
    let mut header = [0u8; 4];
    recv.read_exact(&mut header).await.map_err(io)?;
    let mut body = vec![0u8; frame_len(header).map_err(io)?];
    recv.read_exact(&mut body).await.map_err(io)?;
    decode_frame(&body).map_err(io)
}

/// A bare loopback endpoint that speaks the wire protocol by hand.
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

/// A listed device without the mesh secret cannot hold the sync slots: it gets one connection
/// at a time, and silent connections never reach a slot, so real members still sync.
#[tokio::test(flavor = "multi_thread")]
async fn silent_listed_device_cannot_exhaust_sync_slots() -> Result<()> {
    let a = peer("a").await?;
    let b = peer("b").await?;
    b.node.join(&a.node.invite().await?, &approve_all()).await?;
    let intruder = raw_endpoint().await?;
    let intruder_id = hex::encode(intruder.id().as_bytes());
    with_engine(&a.engine, move |e| {
        e.add_device(&intruder_id, "x", now_ms())
    })
    .await?;

    let mut held = Vec::new();
    for _ in 0..12 {
        if let Ok(conn) = intruder.connect(a.node.addr(), b"/scrip/sync/1").await {
            // Open a stream and send nothing.
            if let Ok((send, recv)) = conn.open_bi().await {
                held.push((conn, send, recv));
            }
        }
    }
    let note = add(&b, "still syncs").await?;
    let report = tokio::time::timeout(
        std::time::Duration::from_secs(8),
        b.node.sync_with(a.node.addr()),
    )
    .await
    .map_err(|_| CoreError::Net("honest sync was blocked".into()))??;
    assert!(report.state_matches);
    assert_eq!(text(&a, &note.id).await?.as_deref(), Some("still syncs"));
    drop(held);
    intruder.close().await;
    Ok(())
}

/// A listed device that does not hold the mesh secret gets nothing. Reflecting the responder's
/// own proof back is refused, and the `Hello` and burn list sent right behind it are never read.
#[tokio::test(flavor = "multi_thread")]
async fn reflected_sync_proof_is_refused_before_anything_is_read() -> Result<()> {
    let a = peer("a").await?;
    let item = add(&a, "keep me").await?;
    let intruder = raw_endpoint().await?;
    let intruder_id = hex::encode(intruder.id().as_bytes());
    with_engine(&a.engine, move |e| {
        e.add_device(&intruder_id, "x", now_ms())
    })
    .await?;

    let conn = intruder
        .connect(a.node.addr(), b"/scrip/sync/1")
        .await
        .map_err(io)?;
    let (mut send, mut recv) = conn.open_bi().await.map_err(io)?;
    let nonce = [7u8; 32];
    send.write_all(&encode_frame(&SyncFrame::Challenge { nonce }).map_err(io)?)
        .await
        .map_err(io)?;
    let SyncFrame::Proof { mac, .. } = read_sync_frame(&mut recv).await? else {
        return Err(CoreError::Net("expected the responder's proof".into()));
    };
    for frame in [
        SyncFrame::Proof { nonce, mac },
        SyncFrame::Hello {
            version_vector: Vec::new(),
        },
        SyncFrame::Burned {
            item_ids: vec![item.id.clone()],
            more: false,
        },
    ] {
        // The responder may already have closed the connection.
        let Ok(bytes) = encode_frame(&frame) else {
            break;
        };
        if send.write_all(&bytes).await.is_err() {
            break;
        }
    }
    assert!(
        read_sync_frame(&mut recv).await.is_err(),
        "nothing follows a refused proof"
    );
    let id = item.id.clone();
    let kept = with_engine(&a.engine, move |e| e.item(&id)).await?;
    assert_eq!(text(&a, &kept.id).await?.as_deref(), Some("keep me"));
    assert!(
        with_engine(&a.engine, |e| Ok(e.burned_ids()))
            .await?
            .is_empty()
    );
    intruder.close().await;
    Ok(())
}

/// After pairing, members reach each other by node id alone, in both directions.
#[tokio::test(flavor = "multi_thread")]
async fn paired_devices_sync_by_node_id() -> Result<()> {
    let laptop = peer("laptop").await?;
    let phone = peer("phone").await?;
    phone
        .node
        .join(&laptop.node.invite().await?, &approve_all())
        .await?;
    let from_phone = add(&phone, "dialled by id").await?;
    let laptop_id = hex::encode(laptop.node.id().as_bytes());
    let report = phone.node.sync_device(&laptop_id).await?;
    assert!(report.state_matches);
    assert_eq!(
        text(&laptop, &from_phone.id).await?.as_deref(),
        Some("dialled by id")
    );

    let from_laptop = add(&laptop, "and back").await?;
    let results = laptop.node.sync_all().await?;
    assert_eq!(results.len(), 1);
    assert!(results.iter().all(|(_, r)| r.is_ok()));
    assert_eq!(
        text(&phone, &from_laptop.id).await?.as_deref(),
        Some("and back")
    );
    assert!(phone.node.sync_device("not hex").await.is_err());
    Ok(())
}

/// Writes one length-prefixed pairing frame (the same encoding `FrameWriter` uses).
async fn send_pair_frame(send: &mut iroh::endpoint::SendStream, frame: &PairFrame) -> Result<()> {
    let bytes = encode_frame(frame).map_err(io)?;
    send.write_all(&bytes).await.map_err(io)
}

/// Reads one length-prefixed pairing frame.
async fn read_pair_frame(recv: &mut iroh::endpoint::RecvStream) -> Result<PairFrame> {
    let mut header = [0u8; 4];
    recv.read_exact(&mut header).await.map_err(io)?;
    let mut body = vec![0u8; frame_len(header).map_err(io)?];
    recv.read_exact(&mut body).await.map_err(io)?;
    decode_pair_frame(&body).map_err(io)
}

/// A ticket that dials `endpoint` directly, with its own token.
fn ticket_for(endpoint: &iroh::Endpoint) -> Result<PairingTicket> {
    let mut ticket = PairingTicket::new(
        *endpoint.id().as_bytes(),
        u64::try_from(now_ms() / 1000).unwrap_or(0),
        Vec::new(),
        None,
    )?;
    ticket.direct_addrs = endpoint
        .bound_sockets()
        .iter()
        .map(ToString::to_string)
        .collect();
    Ok(ticket)
}

/// A fake inviter that releases the secret right after `Proceed`, without ever reading a
/// decision. The joining device must refuse it: its own person has not approved.
#[derive(Debug, Clone, Copy)]
struct EarlySecret;

impl iroh::protocol::ProtocolHandler for EarlySecret {
    async fn accept(
        &self,
        connection: iroh::endpoint::Connection,
    ) -> std::result::Result<(), iroh::protocol::AcceptError> {
        let Ok((mut send, mut recv)) = connection.accept_bi().await else {
            return Ok(());
        };
        let _ = read_pair_frame(&mut recv).await;
        let _ = send_pair_frame(&mut send, &PairFrame::Proceed).await;
        let _ = send_pair_frame(
            &mut send,
            &PairFrame::Accept {
                mesh_secret: [0x11; 32],
                inviter_name: "laptop".into(),
            },
        )
        .await;
        let _ = send.finish();
        let _ = tokio::time::timeout(Duration::from_secs(1), connection.closed()).await;
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_joiner_refuses_a_secret_sent_before_its_person_approves() -> Result<()> {
    let fake = raw_endpoint().await?;
    let router = iroh::protocol::Router::builder(fake.clone())
        .accept(SCRIP_PAIR_ALPN, EarlySecret)
        .spawn();
    let ticket = ticket_for(&fake)?;
    let phone = peer("phone").await?;
    // Nobody answers the code question: an early `Accept` can only be a refusal.
    let answering: Confirm = Arc::new(|_, _| Box::pin(std::future::pending()));
    let refused = phone.node.join(&ticket, &answering).await;
    assert!(refused.is_err(), "an early secret must not be adopted");
    assert!(!with_engine(&phone.engine, |e| Ok(e.is_paired())).await?);
    router.shutdown().await.map_err(io)?;
    fake.close().await;
    Ok(())
}

/// Sends the request and takes the `Proceed`, so the test can then misbehave.
async fn start_raw_pairing(
    inviter: &Peer,
    ticket: &PairingTicket,
    joiner: &iroh::Endpoint,
) -> Result<(
    iroh::endpoint::Connection,
    iroh::endpoint::SendStream,
    iroh::endpoint::RecvStream,
)> {
    let conn = joiner
        .connect(inviter.node.addr(), SCRIP_PAIR_ALPN)
        .await
        .map_err(io)?;
    let (mut send, mut recv) = conn.open_bi().await.map_err(io)?;
    send_pair_frame(
        &mut send,
        &PairFrame::Request {
            token: ticket.token,
            device_name: "raw".into(),
        },
    )
    .await?;
    assert_eq!(read_pair_frame(&mut recv).await?, PairFrame::Proceed);
    Ok((conn, send, recv))
}

#[tokio::test(flavor = "multi_thread")]
async fn an_inviter_treats_a_bad_decision_as_a_decline() -> Result<()> {
    let (inviter_says, inviter_saw) = recording(true);
    let laptop = peer_with("laptop", inviter_says).await?;
    let ticket = laptop.node.invite().await?;

    // A second Request instead of the decision.
    let raw = raw_endpoint().await?;
    let (conn, mut send, mut recv) = start_raw_pairing(&laptop, &ticket, &raw).await?;
    send_pair_frame(
        &mut send,
        &PairFrame::Request {
            token: ticket.token,
            device_name: "raw".into(),
        },
    )
    .await?;
    let reply = read_pair_frame(&mut recv).await;
    assert!(
        matches!(reply, Ok(PairFrame::Reject { .. }) | Err(_)),
        "a second request must not be answered with a secret: {reply:?}"
    );
    conn.close(0u32.into(), b"done");

    // Garbage instead of the decision.
    let raw = raw_endpoint().await?;
    let (conn, mut send, mut recv) = start_raw_pairing(&laptop, &ticket, &raw).await?;
    send.write_all(&[0, 0, 0, 1, 0xFF]).await.map_err(io)?;
    let reply = read_pair_frame(&mut recv).await;
    assert!(
        matches!(reply, Ok(PairFrame::Reject { .. }) | Err(_)),
        "garbage must not be answered with a secret: {reply:?}"
    );
    conn.close(0u32.into(), b"done");

    assert_eq!(
        with_engine(&laptop.engine, |e| Ok(e.devices().len())).await?,
        1,
        "nobody was admitted"
    );
    assert_eq!(
        inviter_saw
            .lock()
            .map_err(|_| CoreError::Invalid("lock".into()))?
            .len(),
        2,
        "each attempt asked the inviter's person and was then declined"
    );
    raw.close().await;
    Ok(())
}

/// Admits `joiner` with `ticket` (its person approves; the raw endpoint just follows the wire).
async fn admit_raw(inviter: &Peer, ticket: &PairingTicket, joiner: &iroh::Endpoint) -> Result<()> {
    let (conn, mut send, mut recv) = start_raw_pairing(inviter, ticket, joiner).await?;
    send_pair_frame(&mut send, &PairFrame::Decision { approve: true }).await?;
    let accept = read_pair_frame(&mut recv).await?;
    assert!(
        matches!(accept, PairFrame::Accept { .. }),
        "the first device is admitted: {accept:?}"
    );
    let _ = send.finish();
    conn.close(0u32.into(), b"done");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn an_admitted_token_is_not_admitted_to_another_device() -> Result<()> {
    let laptop = peer("laptop").await?;
    let ticket = laptop.node.invite().await?;
    let admitted = raw_endpoint().await?;
    admit_raw(&laptop, &ticket, &admitted).await?;
    assert_eq!(
        with_engine(&laptop.engine, |e| Ok(e.devices().len())).await?,
        2
    );

    // A different key presenting the same (already redeemed) token gets nothing.
    let stranger = raw_endpoint().await?;
    let refusal = async {
        let conn = stranger
            .connect(laptop.node.addr(), SCRIP_PAIR_ALPN)
            .await
            .map_err(io)?;
        let (mut send, mut recv) = conn.open_bi().await.map_err(io)?;
        send_pair_frame(
            &mut send,
            &PairFrame::Request {
                token: ticket.token,
                device_name: "stranger".into(),
            },
        )
        .await?;
        let reply = read_pair_frame(&mut recv).await;
        conn.close(0u32.into(), b"done");
        reply
    }
    .await;
    assert!(
        !matches!(refusal, Ok(PairFrame::Accept { .. })),
        "a redeemed invite must not release the secret again: {refusal:?}"
    );
    assert_eq!(
        with_engine(&laptop.engine, |e| Ok(e.devices().len())).await?,
        2,
        "the stranger was not recorded"
    );
    admitted.close().await;
    stranger.close().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_declined_replay_gets_no_secret() -> Result<()> {
    let laptop = peer("laptop").await?;
    let ticket = laptop.node.invite().await?;
    let joiner = raw_endpoint().await?;
    admit_raw(&laptop, &ticket, &joiner).await?;

    // The same admitted device retries after a lost reply, and declines this time.
    let (conn, mut send, mut recv) = start_raw_pairing(&laptop, &ticket, &joiner).await?;
    send_pair_frame(&mut send, &PairFrame::Decision { approve: false }).await?;
    let reply = read_pair_frame(&mut recv).await;
    assert!(
        !matches!(reply, Ok(PairFrame::Accept { .. })),
        "a declined replay must not release the secret: {reply:?}"
    );
    assert!(matches!(reply, Ok(PairFrame::Reject { .. }) | Err(_)));
    conn.close(0u32.into(), b"done");
    assert_eq!(
        with_engine(&laptop.engine, |e| Ok(e.devices().len())).await?,
        2
    );
    joiner.close().await;
    Ok(())
}
