//! The app's command layer against real services, with no window: each device is a
//! [`Service`] in this process, served over a Unix socket in a temp dir exactly as `scripd`
//! serves it, and driven through [`Scrip`] as the frontend would.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use scrip_app::backend::Backend;
use scrip_app::commands::Scrip;
use scrip_app::daemon::Launcher;
use scrip_app::error::ErrorKind;
use scrip_app::pairing::PairingSink;
use scrip_app::view::PairingEvent;
use scrip_core::ItemKind;
use scrip_core::service::{Service, ServiceConfig, ipc};

type TestResult = Result<(), Box<dyn std::error::Error>>;

struct Device {
    scrip: Arc<Scrip>,
    _service: Arc<Service>,
    server: tokio::task::JoinHandle<()>,
    dir: tempfile::TempDir,
}

impl Drop for Device {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn start_service(dir: &Path, name: &str) -> Result<Arc<Service>, Box<dyn std::error::Error>> {
    Ok(Arc::new(
        Service::start(ServiceConfig {
            data_dir: dir.join("data"),
            device_name: name.into(),
            offline: true,
            bind: "127.0.0.1:0".parse()?,
        })
        .await?,
    ))
}

/// A device whose app talks to its service over the socket, as on the desktop.
async fn device(name: &str) -> Result<Device, Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let service = start_service(dir.path(), name).await?;
    let socket = dir.path().join("run/scrip.sock");
    let listener = ipc::bind(&socket)?;
    let server = tokio::spawn(ipc::serve(service.clone(), listener));
    // The app must never start a daemon of its own here.
    let launcher = Launcher::with_program(dir.path().join("no-scripd"));
    Ok(Device {
        scrip: Arc::new(Scrip::new(Backend::socket(socket, launcher))),
        _service: service,
        server,
        dir,
    })
}

fn write_sample(dir: &Path, name: &str, len: usize) -> std::io::Result<(PathBuf, Vec<u8>)> {
    let bytes: Vec<u8> = (0..len).map(|i| (i * 31 % 251) as u8).collect();
    let path = dir.join(name);
    std::fs::write(&path, &bytes)?;
    Ok((path, bytes))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_feed_scratchpad_and_files_work_over_the_socket() -> TestResult {
    let mut d = device("laptop").await?;
    let status = d.scrip.connect().await?;
    assert_eq!(status.device_name, "laptop");
    assert!(!status.paired);

    // Text stays text byte for byte, markup included (the frontend renders it as text).
    let hostile = "<img src=x onerror=alert(1)>\u{1b}[2J";
    let text = d.scrip.add_text(hostile.into()).await?;
    assert_eq!(text.kind, ItemKind::Text);
    assert_eq!(text.text.as_deref(), Some(hostile));
    assert!(d.scrip.add_text("   ".into()).await.is_err());

    // A lone URL becomes a link, shown cleaned.
    let link = d
        .scrip
        .add_text("https://example.com/post?utm_source=feed&id=4".into())
        .await?;
    assert_eq!(link.kind, ItemKind::Link);
    let shown = link.link.as_ref().ok_or("link view")?;
    assert_eq!(shown.url, "https://example.com/post?id=4");
    assert_eq!(shown.domain, "example.com");

    let feed = d.scrip.feed(None, None).await?;
    assert_eq!(feed.len(), 2);
    assert_eq!(feed[0].id, link.id, "newest first");

    // Search reaches the daemon.
    let found = d.scrip.feed(Some(" example ".into()), None).await?;
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].id, link.id);

    // Pin and unpin.
    d.scrip.pin(text.id.clone(), true).await?;
    let pinned = d.scrip.feed(None, None).await?;
    assert!(pinned.iter().any(|i| i.id == text.id && i.pinned));
    d.scrip.pin(text.id.clone(), false).await?;
    assert!(d.scrip.feed(None, None).await?.iter().all(|i| !i.pinned));

    // Scratchpad round trip.
    d.scrip
        .set_pad("first line\nsecond line".into(), None)
        .await?;
    assert_eq!(d.scrip.pad().await?, "first line\nsecond line");
    // A save based on the text the editor read goes through...
    d.scrip
        .set_pad(
            "first line\nmine".into(),
            Some("first line\nsecond line".into()),
        )
        .await?;
    // ...one based on an older text is refused as a conflict and changes nothing.
    let err = d
        .scrip
        .set_pad("stale edit".into(), Some("first line\nsecond line".into()))
        .await
        .err()
        .ok_or("a stale save must be refused")?;
    assert_eq!(err.kind, ErrorKind::Conflict);
    assert_eq!(d.scrip.pad().await?, "first line\nmine");

    // A file goes in from disk and comes back out byte for byte, to exactly the chosen path.
    let (source, bytes) = write_sample(d.dir.path(), "photo.jpg", 700_000)?;
    let file = d.scrip.add_file(&source).await?;
    let info = file.file.as_ref().ok_or("file view")?;
    assert_eq!(info.name, "photo.jpg");
    assert_eq!(info.size, 700_000);
    assert!(info.downloaded);
    let out = d.dir.path().join("out");
    std::fs::create_dir(&out)?;
    let target = out.join("holiday.jpg");
    let saved = d.scrip.save_file(&file.id, &target).await?;
    assert_eq!(saved, target);
    assert_eq!(std::fs::read(&target)?, bytes);
    // Saving again replaces it (the save dialog already asked), leaving no temp files.
    std::fs::write(&target, b"old")?;
    d.scrip.save_file(&file.id, &target).await?;
    assert_eq!(std::fs::read(&target)?, bytes);
    assert_eq!(std::fs::read_dir(&out)?.count(), 1);
    // A directory is not a file to add.
    assert!(d.scrip.add_file(d.dir.path()).await.is_err());
    // Saving a text item as a file is refused.
    let err = d
        .scrip
        .save_file(&text.id, &out.join("x"))
        .await
        .err()
        .ok_or("refused")?;
    assert_eq!(err.kind, ErrorKind::Failed);

    // Burn removes it from the feed; unknown ids are a plain failure, not "unreachable".
    d.scrip.burn(link.id.clone()).await?;
    assert!(
        d.scrip
            .feed(None, None)
            .await?
            .iter()
            .all(|i| i.id != link.id)
    );
    let err = d
        .scrip
        .burn("ffffffff".into())
        .await
        .err()
        .ok_or("refused")?;
    assert_eq!(err.kind, ErrorKind::Failed);
    assert!(err.message.contains("no item matches"), "{}", err.message);

    // The spool setting round-trips through the status.
    d.scrip
        .set_spool(Some("https://spool.example".into()))
        .await?;
    assert_eq!(
        d.scrip.status().await?.spool_url.as_deref(),
        Some("https://spool.example")
    );
    d.scrip.set_spool(Some("  ".into())).await?;
    assert_eq!(d.scrip.status().await?.spool_url, None);
    let err = d
        .scrip
        .set_spool(Some("ftp://spool.example".into()))
        .await
        .err()
        .ok_or("refused")?;
    assert_eq!(err.kind, ErrorKind::Failed);

    // With the daemon gone, requests say so (and the app would offer to start it).
    d.server.abort();
    let _ = (&mut d.server).await;
    let _ = std::fs::remove_file(d.dir.path().join("run/scrip.sock"));
    let err = d.scrip.status().await.err().ok_or("unreachable")?;
    assert_eq!(err.kind, ErrorKind::Unreachable);
    Ok(())
}

/// Records pairing events and approves every code session `session` is shown. An answer
/// naming another session is ignored first.
fn approver(
    scrip: Arc<Scrip>,
    session: &'static str,
    seen: Arc<Mutex<Vec<PairingEvent>>>,
) -> Arc<dyn PairingSink> {
    Arc::new(move |event: PairingEvent| {
        let confirm = matches!(event, PairingEvent::Confirm { .. });
        seen.lock().unwrap_or_else(|e| e.into_inner()).push(event);
        if confirm {
            // The question is open before its event is sent, so it can be answered here.
            assert!(!scrip.answer_pairing("some-other-session", true));
            assert!(scrip.answer_pairing(session, true));
        }
    })
}

fn codes(events: &Mutex<Vec<PairingEvent>>) -> Vec<String> {
    events
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter_map(|e| match e {
            PairingEvent::Confirm { code, .. } => Some(code.clone()),
            _ => None,
        })
        .collect()
}

async fn wait_for_ticket(
    events: &Mutex<Vec<PairingEvent>>,
) -> Result<String, Box<dyn std::error::Error>> {
    for _ in 0..600 {
        let ticket = events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find_map(|e| match e {
                PairingEvent::Ticket { ticket } => Some(ticket.clone()),
                _ => None,
            });
        if let Some(ticket) = ticket {
            return Ok(ticket);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Err("no invite was shown".into())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_devices_pair_through_the_app_and_share_a_clip() -> TestResult {
    let a = device("laptop").await?;
    // The joining device runs its service in process, as the mobile app will.
    let b_dir = tempfile::tempdir()?;
    let b_service = start_service(b_dir.path(), "phone").await?;
    let b = Arc::new(Scrip::new(Backend::in_process(b_service.clone())));

    let (a_seen, b_seen) = (Arc::default(), Arc::default());
    let a_sink = approver(a.scrip.clone(), "laptop-invite", Arc::clone(&a_seen));
    let b_sink = approver(b.clone(), "phone-join", Arc::clone(&b_seen));

    let inviting = tokio::spawn({
        let scrip = a.scrip.clone();
        async move { scrip.invite("laptop-invite", a_sink).await }
    });
    let ticket = wait_for_ticket(&a_seen).await?;
    assert!(ticket.starts_with("scrip://pair/"), "{ticket}");
    let joined = b
        .join(&format!("  {ticket}\n"), "phone-join", b_sink)
        .await?;
    let invited = inviting.await??;
    assert_eq!(invited.peer_name, "phone");
    let _ = joined.synced;

    // Each channel named its session first.
    let first = a_seen
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .first()
        .cloned();
    assert_eq!(
        first,
        Some(PairingEvent::Started {
            session: "laptop-invite".into()
        })
    );

    // Both people were shown the same code.
    let (a_codes, b_codes) = (codes(&a_seen), codes(&b_seen));
    assert_eq!(a_codes.len(), 1);
    assert_eq!(a_codes, b_codes);
    assert!(a.scrip.status().await?.paired);
    assert_eq!(b.devices().await?.len(), 2);

    // A clip added on the laptop reaches the phone.
    let added = a
        .scrip
        .add_text("the wifi password is on the fridge".into())
        .await?;
    let mut arrived = false;
    for _ in 0..20 {
        b.sync().await?;
        let feed = b.feed(None, None).await?;
        if feed.iter().any(|i| i.id == added.id && !i.pending) {
            arrived = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert!(arrived, "the clip never reached the other device");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancelling_an_invite_withdraws_it() -> TestResult {
    let a = device("laptop").await?;
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink: Arc<dyn PairingSink> = Arc::new({
        let seen = seen.clone();
        move |e: PairingEvent| seen.lock().unwrap_or_else(|e| e.into_inner()).push(e)
    });
    let inviting = tokio::spawn({
        let scrip = a.scrip.clone();
        async move { scrip.invite("invite-1", sink).await }
    });
    let ticket = wait_for_ticket(&seen).await?;
    // A cancel naming another session leaves this one running.
    a.scrip.cancel_pairing("invite-0");
    assert!(!inviting.is_finished());
    a.scrip.cancel_pairing("invite-1");
    let result = tokio::time::timeout(Duration::from_secs(10), inviting).await??;
    assert_eq!(result.err().map(|e| e.kind), Some(ErrorKind::Cancelled));

    // The cancelled invite admits nobody: a device trying it is refused.
    let b_dir = tempfile::tempdir()?;
    let b_service = start_service(b_dir.path(), "phone").await?;
    let b = Arc::new(Scrip::new(Backend::in_process(b_service.clone())));
    // The person on the joining device approves the code it shows; the inviter is gone.
    let b_sink = approver(b.clone(), "join-1", Arc::default());
    let joined =
        tokio::time::timeout(Duration::from_secs(60), b.join(&ticket, "join-1", b_sink)).await?;
    assert!(joined.is_err());
    assert!(!a.scrip.status().await?.paired);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancel_that_arrives_first_still_stops_the_pairing() -> TestResult {
    let a = device("laptop").await?;
    // The window closed the dialog before its invite call reached the app.
    a.scrip.cancel_pairing("raced-1");
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink: Arc<dyn PairingSink> = Arc::new({
        let seen = seen.clone();
        move |e: PairingEvent| seen.lock().unwrap_or_else(|e| e.into_inner()).push(e)
    });
    let result = tokio::time::timeout(
        Duration::from_secs(10),
        a.scrip.invite("raced-1", sink.clone()),
    )
    .await?;
    assert_eq!(result.err().map(|e| e.kind), Some(ErrorKind::Cancelled));
    assert!(
        !seen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|e| matches!(e, PairingEvent::Ticket { .. })),
        "no invite may be shown"
    );

    // A later session is not affected by that cancel.
    let inviting = tokio::spawn({
        let scrip = a.scrip.clone();
        async move { scrip.invite("fresh-2", sink).await }
    });
    wait_for_ticket(&seen).await?;
    // Hiding the window cancels whatever pairing runs.
    a.scrip.cancel_current_pairing();
    let result = tokio::time::timeout(Duration::from_secs(10), inviting).await??;
    assert_eq!(result.err().map(|e| e.kind), Some(ErrorKind::Cancelled));
    // A malformed session id is refused before anything starts.
    let bad: Arc<dyn PairingSink> = Arc::new(|_e: PairingEvent| {});
    assert!(a.scrip.invite("not an id", bad).await.is_err());
    Ok(())
}
