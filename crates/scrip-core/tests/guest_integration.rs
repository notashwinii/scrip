//! Guest rooms end to end over a real Blind Spool on loopback: a device creates a room, a guest
//! (played here by the same client code a native guest would use, which shares its crypto with
//! guest-web through the protocol vectors) reads it and replies, and the device imports the
//! replies, refusing anything that is not a valid card of the room.

use std::path::Path;
use std::sync::Arc;

use bytes::Bytes;
use scrip_core::files::sanitize_file_name;
use scrip_core::guest::{GuestRoom, RoomState};
use scrip_core::service::{NoPrompts, Request, Response, Service, ServiceConfig};
use scrip_core::spool::{Listed, PutOutcome, SpoolHttp, SpoolUrl};
use scrip_core::{CoreError, ItemKind, Result, now_ms};
use scrip_proto::envelope::seal;
use scrip_proto::guest::{CardBody, GuestCard, GuestLink};
use scrip_proto::{EnvelopeKey, GuestRoomKey};
use scrip_spool_server::http::{UPLOAD_GRACE, UploadTracker};
use scrip_spool_server::{AppState, Store, StoreLimits, router, system_clock};
use tokio::sync::Semaphore;

const POW_BITS: u32 = 8;

fn err<E: std::fmt::Display>(e: E) -> CoreError {
    CoreError::Invalid(e.to_string())
}

async fn spool_server(dir: &Path) -> Result<String> {
    let limits = StoreLimits {
        max_mailbox_bytes: 200 * 1024 * 1024,
        max_mailbox_entries: 1000,
        max_total_bytes: 1024 * 1024 * 1024,
        max_total_entries: 10_000,
    };
    let store = Arc::new(
        Store::open(dir, limits, system_clock()())
            .await
            .map_err(err)?,
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let app = router(AppState {
        store,
        pow_difficulty: POW_BITS,
        clock: system_clock(),
        // The audience is the URL's host, and this URL carries a non-default (ephemeral) port.
        audience: listener.local_addr()?.to_string().into(),
        upload_slots: Arc::new(Semaphore::new(4)),
        uploads_per_mailbox: UploadTracker::default(),
        download_slots: Arc::new(Semaphore::new(8)),
        downloads_per_mailbox: UploadTracker::default(),
        upload_grace: UPLOAD_GRACE,
    });
    let url = format!("http://{}", listener.local_addr()?);
    tokio::spawn(async move { axum::serve(listener, app).await });
    Ok(url)
}

async fn service(dir: &Path) -> Result<Service> {
    Service::start(ServiceConfig {
        data_dir: dir.join("data"),
        device_name: "laptop".into(),
        offline: true,
        bind: "127.0.0.1:0".parse().map_err(err)?,
    })
    .await
}

async fn ask(s: &Service, request: Request) -> Result<Response> {
    s.handle(request, &mut NoPrompts).await
}

fn now_secs() -> u64 {
    u64::try_from(now_ms() / 1000).unwrap_or(0)
}

/// Reads every card in the room, oldest first.
async fn cards(room: &GuestRoom) -> Result<Vec<GuestCard>> {
    let mut out = Vec::new();
    for listed in room.list().await? {
        match room.read(&listed).await? {
            Some(scrip_core::guest::RoomEntry::Card(card)) => out.push(card),
            other => return Err(err(format!("unexpected entry {other:?}"))),
        }
    }
    Ok(out)
}

#[tokio::test]
async fn a_guest_reads_the_room_replies_and_the_owner_imports_and_closes() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let spool = spool_server(&dir.path().join("spool")).await?;
    let owner = service(dir.path()).await?;

    let created = ask(
        &owner,
        Request::GuestCreate {
            ttl_secs: 3600,
            spool: Some(spool.clone()),
            web: Some("http://localhost:5173/".into()),
            texts: vec!["hello guest".into(), " https://example.com/x ".into()],
        },
    )
    .await?;
    let Response::GuestRoom { room: view } = created else {
        return Err(err("expected a room"));
    };
    assert_eq!(view.sent, 2);
    let (page, fragment) = view.url.split_once('#').ok_or_else(|| err("no fragment"))?;
    assert_eq!(page, "http://localhost:5173/");
    let link = GuestLink::parse(fragment)?;
    assert_eq!(link.spool, spool);
    assert!(link.expires_at.abs_diff(now_secs() + 3600) <= 5);
    assert!(!page.contains(&link.key.to_base64url()));

    let photo: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    let Response::GuestRoom { room: after } = owner
        .guest_add_file(&view.room, "../photo.png", photo.clone())
        .await?
    else {
        return Err(err("expected a room"));
    };
    assert_eq!(after.sent, 3);

    // The guest opens the link and sees the three items, in order, with the room's lifetime.
    let guest = GuestRoom::from_link(&view.url)?;
    let listed = guest.list().await?;
    assert_eq!(listed.len(), 3);
    for l in &listed {
        assert!(l.expires_at.abs_diff(link.expires_at) <= 5, "{l:?}");
    }
    // Envelopes of one room expire together, so the spool lists them in no useful order.
    let seen: Vec<CardBody> = cards(&guest).await?.into_iter().map(|c| c.body).collect();
    for expected in [
        CardBody::Text("hello guest".into()),
        CardBody::Link("https://example.com/x".into()),
        CardBody::File {
            name: "_photo.png".into(),
            mime: "image/png".into(),
            bytes: photo,
        },
    ] {
        assert!(seen.contains(&expected));
    }

    // The guest replies: text, a link, and a file with a hostile name and a lying MIME type.
    let created_ms = u64::try_from(now_ms()).map_err(err)?;
    let hostile = "..\\evil\u{202E}gnp.exe";
    for body in [
        CardBody::Text("thanks <script>alert(1)</script>".into()),
        CardBody::Link("https://example.org/reply".into()),
        CardBody::File {
            name: hostile.into(),
            mime: "image/png".into(),
            bytes: b"MZ not really a png".to_vec(),
        },
    ] {
        guest.post(&GuestCard { created_ms, body }).await?;
    }
    // And two envelopes that must be refused: one sealed with another key, one whose card is
    // malformed. Both carry valid signatures for the room's mailbox.
    let http = SpoolHttp::new(SpoolUrl::parse(&spool)?)?;
    let keys = guest.keys();
    let wrong = seal(
        &EnvelopeKey::from_bytes([9; 32]),
        &keys.mailbox_id,
        b"\x01\x01junk",
    )?;
    let garbage = seal(&keys.envelope_key, &keys.mailbox_id, b"\x01\x09not a card")?;
    for sealed in [wrong, garbage] {
        let out = http
            .put_with_ttl(keys, Bytes::from(sealed), now_secs(), None, 600)
            .await?;
        assert!(matches!(out, PutOutcome::Stored { .. }), "{out:?}");
    }

    let Response::GuestPulled { report } = ask(&owner, Request::GuestPull { room: None }).await?
    else {
        return Err(err("expected a pull report"));
    };
    assert_eq!(report.rooms, 1);
    assert_eq!(report.imported.len(), 3, "{report:?}");
    assert_eq!(report.rejected, 2);
    assert!(report.errors.is_empty() && !report.more);
    let author = format!("guest room {}", view.room);
    assert!(report.imported.iter().all(|i| i.author == author));
    let of_kind = |kind| {
        report
            .imported
            .iter()
            .find(|i| i.kind == kind)
            .ok_or_else(|| err(format!("no {kind:?} imported")))
    };
    let text = of_kind(ItemKind::Text)?;
    assert_eq!(
        text.content.as_ref().and_then(|c| c.inline_text.as_deref()),
        Some("thanks <script>alert(1)</script>")
    );
    of_kind(ItemKind::Link)?;
    let file = of_kind(ItemKind::File)?;
    let content = file.content.as_ref().ok_or_else(|| err("no content"))?;
    assert_eq!(
        content.title.as_deref(),
        Some(sanitize_file_name(hostile).as_str())
    );
    assert_eq!(content.title.as_deref(), Some("_evilgnp.exe"));
    // The MIME type comes from the sanitized name, never from the guest's claim.
    assert_ne!(content.mime.as_deref(), Some("image/png"));
    let (_, blob, mut reader) = owner.open_file(&file.id).await?;
    let mut bytes = Vec::new();
    tokio::io::AsyncReadExt::read_to_end(&mut reader, &mut bytes).await?;
    assert_eq!(bytes, b"MZ not really a png");
    assert_eq!(blob.size, 19);

    // Imported items are ordinary feed items, and a second pull imports nothing again.
    let Response::Items { items, .. } = ask(
        &owner,
        Request::List {
            limit: 50,
            query: None,
            kinds: None,
        },
    )
    .await?
    else {
        return Err(err("expected items"));
    };
    assert_eq!(items.len(), 3);
    let Response::GuestPulled { report } = ask(
        &owner,
        Request::GuestPull {
            room: Some(view.room.clone()),
        },
    )
    .await?
    else {
        return Err(err("expected a pull report"));
    };
    assert!(report.imported.is_empty() && report.rejected == 0);

    // Even if the record of what was handled is lost after importing, nothing is imported twice:
    // an envelope's item id is derived from the room and the envelope.
    owner.guest_forget_seen_for_test(&view.room).await?;
    let Response::GuestPulled { report } = ask(&owner, Request::GuestPull { room: None }).await?
    else {
        return Err(err("expected a pull report"));
    };
    assert!(report.imported.is_empty(), "{report:?}");
    let Response::Items { items, .. } = ask(
        &owner,
        Request::List {
            limit: 50,
            query: None,
            kinds: None,
        },
    )
    .await?
    else {
        return Err(err("expected items"));
    };
    assert_eq!(items.len(), 3);

    let Response::GuestRooms { rooms } = ask(&owner, Request::GuestRooms).await? else {
        return Err(err("expected rooms"));
    };
    assert_eq!(rooms.len(), 1);
    assert_eq!((rooms[0].sent, rooms[0].received), (3, 5));
    assert_eq!(rooms[0].state, RoomState::Open);

    // Closing deletes every envelope and leaves only a closing marker for guest pages.
    let Response::GuestClosed {
        deleted, forget_at, ..
    } = ask(
        &owner,
        Request::GuestClose {
            room: view.room.clone(),
        },
    )
    .await?
    else {
        return Err(err("expected closed"));
    };
    assert_eq!(deleted, 8);
    assert!(forget_at >= link.expires_at + 48 * 3600);
    let left = cards(&guest).await?;
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].body, CardBody::Closed);

    // A link holder can still write to the mailbox: the device keeps the key to delete it
    // again (housekeeping does this every few minutes; closing again does it now), sparing
    // its own marker, and never reads the room again.
    guest.post(&GuestCard::text("after closing", 9)).await?;
    assert_eq!(guest.list().await?.len(), 2);
    let Response::GuestClosed { deleted, .. } = ask(
        &owner,
        Request::GuestClose {
            room: view.room.clone(),
        },
    )
    .await?
    else {
        return Err(err("expected closed"));
    };
    assert_eq!(deleted, 1);
    assert_eq!(cards(&guest).await?.len(), 1);
    let Response::GuestRooms { rooms } = ask(&owner, Request::GuestRooms).await? else {
        return Err(err("expected rooms"));
    };
    assert_eq!(rooms[0].state, RoomState::Closed);
    let pull_closed = Request::GuestPull {
        room: Some(view.room.clone()),
    };
    assert!(ask(&owner, pull_closed).await.is_err());
    assert!(
        owner
            .guest_add_file(&view.room, "x", vec![1])
            .await
            .is_err()
    );
    let Response::GuestPulled { report } = ask(&owner, Request::GuestPull { room: None }).await?
    else {
        return Err(err("expected a pull report"));
    };
    assert_eq!(report.rooms, 0);
    owner.shutdown().await
}

#[tokio::test]
async fn rooms_need_a_spool_a_sane_lifetime_and_refuse_writes_after_expiry() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let spool = spool_server(&dir.path().join("spool")).await?;
    let owner = service(dir.path()).await?;
    let create = |ttl_secs, spool: Option<String>, web: Option<String>| Request::GuestCreate {
        ttl_secs,
        spool,
        web,
        texts: Vec::new(),
    };
    // No mesh spool configured and none given.
    assert!(ask(&owner, create(3600, None, None)).await.is_err());
    for ttl in [0, 59, 24 * 3600 + 1] {
        assert!(
            ask(&owner, create(ttl, Some(spool.clone()), None))
                .await
                .is_err()
        );
    }
    assert!(
        ask(
            &owner,
            create(3600, Some("http://spool.example".into()), None)
        )
        .await
        .is_err()
    );
    assert!(
        ask(
            &owner,
            create(
                3600,
                Some(spool.clone()),
                Some("http://evil.example/".into())
            )
        )
        .await
        .is_err()
    );
    // An empty room: the guest's first write pays the proof of work.
    let Response::GuestRoom { room } = ask(&owner, create(60, Some(spool.clone()), None)).await?
    else {
        return Err(err("expected a room"));
    };
    assert_eq!(room.sent, 0);
    assert!(room.url.starts_with(scrip_core::guest::DEFAULT_GUEST_WEB));
    let guest = GuestRoom::from_link(&room.url)?;
    guest.post(&GuestCard::text("first", 1)).await?;
    let listed: Vec<Listed> = guest.list().await?;
    assert_eq!(listed.len(), 1);
    assert!(listed[0].expires_at <= now_secs() + 61);

    // A room past its expiry refuses writes before contacting the spool.
    let expired = GuestRoom::new(
        GuestRoomKey::generate()?,
        &SpoolUrl::parse(&spool)?,
        now_secs().saturating_sub(1),
    )?;
    assert!(expired.post(&GuestCard::text("late", 1)).await.is_err());
    owner.shutdown().await
}
