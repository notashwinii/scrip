//! The Android app's path end to end, on the host: a service owned by the app (started in the
//! background while requests wait for it, as on a phone), "Share to Scrip" routing text, links
//! and files into it, and the background sync loop syncing two such devices.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use scrip_app::backend::{Backend, FileSource, ServiceHandle};
use scrip_app::commands::Scrip;
use scrip_app::error::ErrorKind;
use scrip_app::inprocess::{self, SyncTrigger};
use scrip_app::pairing::PairingSink;
use scrip_app::share::{self, OpenFuture, SharedEntry, StreamOpener};
use scrip_app::view::PairingEvent;
use scrip_core::ItemKind;
use scrip_core::model::MAX_INLINE_TEXT;
use scrip_core::service::{NoPrompts, Request, Response, Service, ServiceConfig};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const OWN: &str = "com.ashwini.scrip";

/// Content URIs backed by files in a temp directory, standing in for the content resolver.
struct TempProvider(HashMap<String, PathBuf>);

impl StreamOpener for TempProvider {
    fn open<'a>(&'a self, uri: &'a str) -> OpenFuture<'a> {
        Box::pin(async move {
            let path = self
                .0
                .get(uri)
                .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, uri.to_owned()))?;
            Ok(FileSource::File(std::fs::File::open(path)?))
        })
    }
}

/// The phone's configuration, kept offline on loopback so the test needs no network.
fn phone_config(app_data: &Path, name: &str) -> Result<ServiceConfig, Box<dyn std::error::Error>> {
    let mut config = inprocess::service_config(app_data, name.into());
    config.offline = true;
    config.bind = "127.0.0.1:0".parse()?;
    Ok(config)
}

/// An app whose service starts in the background; returns once it is up.
async fn phone(
    app_data: &Path,
    name: &str,
) -> Result<(Arc<Scrip>, Arc<Service>), Box<dyn std::error::Error>> {
    let (handle, starter) = ServiceHandle::starting();
    // As the shell does: the app's own data directory is never a source of files.
    let scrip = Arc::new(
        Scrip::new(Backend::InProcess(handle.clone())).with_own_data_dirs([app_data.to_owned()]),
    );
    // A request made while the service is starting waits for it.
    let early = tokio::spawn({
        let scrip = scrip.clone();
        async move { scrip.connect().await }
    });
    let service = inprocess::start(phone_config(app_data, name)?, starter)
        .await
        .ok_or("the service did not start")?;
    let status = early.await??;
    assert_eq!(status.device_name, name);
    assert!(handle.now().is_some());
    Ok((scrip, service))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shared_text_links_and_files_arrive_as_items() -> TestResult {
    let dir = tempfile::tempdir()?;
    let (scrip, _service) = phone(&dir.path().join("app"), "Pixel 8").await?;
    assert!(dir.path().join("app").join(inprocess::DATA_SUBDIR).is_dir());

    let photo: Vec<u8> = (0..200_000u32).map(|i| (i * 7 % 251) as u8).collect();
    let photo_path = dir.path().join("IMG_0001");
    std::fs::write(&photo_path, &photo)?;
    let long_text = "line of a long log\n".repeat(MAX_INLINE_TEXT / 10);
    let provider = TempProvider(HashMap::from([(
        "content://com.android.providers.media/images/1".to_owned(),
        photo_path,
    )]));

    let entries = vec![
        SharedEntry::Text {
            text: "the wifi password is on the fridge".into(),
        },
        SharedEntry::Text {
            text: "https://example.com/article?utm_source=share".into(),
        },
        SharedEntry::Text {
            text: long_text.clone(),
        },
        SharedEntry::Stream {
            uri: "content://com.android.providers.media/images/1".into(),
            name: Some("IMG_0001".into()),
            size: Some(photo.len() as u64),
            mime: Some("image/jpeg".into()),
        },
        // Refused: the app's own provider, a file URI, and a stream too large to take.
        SharedEntry::Stream {
            uri: "content://com.ashwini.scrip.fileprovider/my_cache_images/x".into(),
            name: Some("x".into()),
            size: Some(1),
            mime: None,
        },
        SharedEntry::Stream {
            uri: "file:///etc/passwd".into(),
            name: Some("passwd".into()),
            size: None,
            mime: None,
        },
        SharedEntry::Stream {
            uri: "content://com.android.providers.media/videos/9".into(),
            name: Some("film.mp4".into()),
            size: Some(scrip_core::files::MAX_FILE_SIZE + 1),
            mime: Some("video/mp4".into()),
        },
        // The provider lost it between share and read.
        SharedEntry::Stream {
            uri: "content://com.android.providers.media/images/404".into(),
            name: Some("gone.png".into()),
            size: Some(10),
            mime: Some("image/png".into()),
        },
    ];
    let report = share::route(&scrip, share::plan(entries, OWN), Arc::new(provider)).await;
    assert_eq!(report.saved.len(), 4, "{:?}", report.failed);
    assert_eq!(report.failed.len(), 4, "{:?}", report.failed);
    assert!(report.failed[0].contains("its own files"));
    assert!(report.failed[1].contains("only shared content"));
    assert!(report.failed[2].contains("larger than"));
    assert!(report.failed[3].contains("gone.png could not be read"));
    assert_eq!(
        report.summary().as_deref(),
        Some("Saved 4 of 8 to Scrip. x: Scrip does not share its own files with itself")
    );

    let feed = scrip.feed(None, None).await?;
    let text = feed
        .iter()
        .find(|i| i.kind == ItemKind::Text)
        .ok_or("no text item")?;
    assert_eq!(
        text.text.as_deref(),
        Some("the wifi password is on the fridge")
    );
    let link = feed
        .iter()
        .find(|i| i.kind == ItemKind::Link)
        .and_then(|i| i.link.clone())
        .ok_or("no link item")?;
    assert_eq!(link.url, "https://example.com/article");
    assert_eq!(link.raw_url, "https://example.com/article?utm_source=share");

    let files: Vec<_> = feed.iter().filter(|i| i.kind == ItemKind::File).collect();
    assert_eq!(files.len(), 2);
    let photo_item = files
        .iter()
        .find(|i| i.file.as_ref().is_some_and(|f| f.name == "IMG_0001.jpg"))
        .ok_or("no photo item")?;
    let text_file = files
        .iter()
        .find(|i| {
            i.file
                .as_ref()
                .is_some_and(|f| f.name == share::LONG_TEXT_NAME)
        })
        .ok_or("no long-text file")?;

    // Saving into an open destination (what Android's "create document" hands over).
    let out_path = dir.path().join("saved.jpg");
    let written = scrip
        .write_file_into(&photo_item.id, std::fs::File::create(&out_path)?)
        .await?;
    assert_eq!(written, photo.len() as u64);
    assert_eq!(std::fs::read(&out_path)?, photo);
    let saved = scrip
        .save_file(&text_file.id, &dir.path().join("out").join("log.txt"))
        .await;
    // The folder does not exist: saving into it fails without creating anything.
    assert!(saved.is_err());
    std::fs::create_dir(dir.path().join("out"))?;
    let saved = scrip
        .save_file(&text_file.id, &dir.path().join("out").join("log.txt"))
        .await?;
    assert_eq!(std::fs::read_to_string(saved)?, long_text);
    Ok(())
}

/// Counts every stream opened, so a test can show nothing was read.
struct Counting(TempProvider, Arc<std::sync::atomic::AtomicUsize>);

impl StreamOpener for Counting {
    fn open<'a>(&'a self, uri: &'a str) -> OpenFuture<'a> {
        self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.0.open(uri)
    }
}

fn shared_note_and_file(dir: &Path) -> std::io::Result<(Vec<SharedEntry>, TempProvider)> {
    let path = dir.join("doc");
    std::fs::write(&path, b"%PDF-1.7 not really")?;
    let entries = vec![
        SharedEntry::Text {
            text: "a note from another app".into(),
        },
        SharedEntry::Stream {
            uri: "content://com.example.files/doc/1".into(),
            name: Some("report.pdf".into()),
            size: Some(19),
            mime: Some("application/pdf".into()),
        },
        SharedEntry::Stream {
            uri: "file:///data/data/com.ashwini.scrip/files/scrip/meta".into(),
            name: Some("meta".into()),
            size: None,
            mime: None,
        },
    ];
    let provider = TempProvider(HashMap::from([(
        "content://com.example.files/doc/1".to_owned(),
        path,
    )]));
    Ok((entries, provider))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancelled_share_reads_and_saves_nothing() -> TestResult {
    let dir = tempfile::tempdir()?;
    let (scrip, _service) = phone(&dir.path().join("app"), "phone").await?;
    let (entries, provider) = shared_note_and_file(dir.path())?;
    let opened = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let asked = Arc::new(std::sync::Mutex::new(None::<String>));
    let report = share::confirm_and_route(
        &scrip,
        share::plan(entries, OWN),
        Arc::new(Counting(provider, opened.clone())),
        |question| {
            let asked = asked.clone();
            async move {
                *asked.lock().unwrap_or_else(|e| e.into_inner()) = Some(question);
                false
            }
        },
    )
    .await;
    assert!(report.is_none());
    assert_eq!(opened.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert!(scrip.feed(None, None).await?.is_empty());
    let asked = asked.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let asked = asked.ok_or("the person was not asked")?;
    assert!(asked.contains("a note from another app"), "{asked}");
    assert!(asked.contains("report.pdf"), "{asked}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_confirmed_share_saves_exactly_what_was_listed() -> TestResult {
    let dir = tempfile::tempdir()?;
    let (scrip, _service) = phone(&dir.path().join("app"), "phone").await?;
    let (entries, provider) = shared_note_and_file(dir.path())?;
    let opened = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let report = share::confirm_and_route(
        &scrip,
        share::plan(entries, OWN),
        Arc::new(Counting(provider, opened.clone())),
        |question| async move {
            assert!(question.contains("2 items"), "{question}");
            assert!(
                question.contains("1 other item(s) cannot be saved"),
                "{question}"
            );
            true
        },
    )
    .await
    .ok_or("cancelled")?;
    assert_eq!(report.saved.len(), 2);
    assert_eq!(report.failed.len(), 1, "{:?}", report.failed);
    // Only the listed file was read.
    assert_eq!(opened.load(std::sync::atomic::Ordering::SeqCst), 1);
    let feed = scrip.feed(None, None).await?;
    assert_eq!(feed.len(), 2);
    assert!(
        feed.iter()
            .any(|i| i.text.as_deref() == Some("a note from another app"))
    );
    assert!(
        feed.iter()
            .any(|i| i.file.as_ref().is_some_and(|f| f.name == "report.pdf"))
    );
    Ok(())
}

/// The iOS shell's two ways in: a document the system opened (or the Shortcut left in the
/// Inbox) and text from a `scrip://drop` link. Both are planned and routed as on the phone,
/// with the confirmation already answered.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_opened_document_and_a_drop_link_become_items() -> TestResult {
    let dir = tempfile::tempdir()?;
    let (scrip, _service) = phone(&dir.path().join("app"), "iPhone").await?;

    let inbox = dir.path().join("Documents").join("Inbox");
    std::fs::create_dir_all(&inbox)?;
    std::fs::write(inbox.join("notes.txt"), b"from the Files app")?;
    std::fs::create_dir(inbox.join("folder"))?;
    let paths = share::inbox_files(&inbox);
    assert_eq!(paths, vec![inbox.join("notes.txt")]);
    let entries = paths
        .iter()
        .filter_map(|path| share::path_entry(path))
        .collect();
    let report = share::confirm_and_route(
        &scrip,
        share::plan(entries, OWN),
        Arc::new(share::NoStreams),
        |question| async move {
            assert!(question.contains("notes.txt"), "{question}");
            true
        },
    )
    .await
    .ok_or("cancelled")?;
    assert_eq!(report.saved.len(), 1, "{:?}", report.failed);
    assert_eq!(report.saved_paths, vec![inbox.join("notes.txt")]);
    // An import removes only what was added; the folder and the file itself are untouched by
    // routing (the shell removes the file afterwards).
    assert!(inbox.join("notes.txt").exists());
    assert!(inbox.join("folder").exists());

    let link = scrip_app::deeplink::parse("scrip://drop?payload=a%20clip%20from%20the%20Shortcut")?;
    let scrip_app::deeplink::Link::Drop { text } = link else {
        return Err("not a drop link".into());
    };
    let actions = share::plan(vec![SharedEntry::Text { text }], OWN);
    let report = share::route(&scrip, actions, Arc::new(share::NoStreams)).await;
    assert_eq!(report.summary().as_deref(), Some("Saved to Scrip"));

    let feed = scrip.feed(None, None).await?;
    assert_eq!(feed.len(), 2);
    assert!(
        feed.iter()
            .any(|i| i.file.as_ref().is_some_and(|f| f.name == "notes.txt"))
    );
    assert!(
        feed.iter()
            .any(|i| i.text.as_deref() == Some("a clip from the Shortcut"))
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_apps_own_data_is_never_added_as_a_file() -> TestResult {
    let dir = tempfile::tempdir()?;
    let app_data = dir.path().join("app");
    let (scrip, _service) = phone(&app_data, "iPhone").await?;
    let data = app_data.join(inprocess::DATA_SUBDIR);
    let secret = data.join("keys.txt");
    std::fs::write(&secret, b"the keys stay on this phone")?;

    // A path into the app's own data is refused, and so is a link that reaches it.
    let err = scrip
        .add_file(&secret)
        .await
        .err()
        .ok_or("own file accepted")?;
    assert!(err.message.contains("own files"), "{}", err.message);
    let link = dir.path().join("notes.txt");
    std::os::unix::fs::symlink(&secret, &link)?;
    let err = scrip
        .add_file(&link)
        .await
        .err()
        .ok_or("own file accepted")?;
    assert!(err.message.contains("own files"), "{}", err.message);

    // A link to somebody else's file is not read either (no symlink is followed), while a
    // plain file outside the data directory still goes in.
    let plain = dir.path().join("real.txt");
    std::fs::write(&plain, b"hello")?;
    let outside = dir.path().join("outside.txt");
    std::os::unix::fs::symlink(&plain, &outside)?;
    assert!(scrip.add_file(&outside).await.is_err());
    let added = scrip.add_file(&plain).await?;
    assert_eq!(
        added.file.as_ref().map(|f| f.name.as_str()),
        Some("real.txt")
    );
    assert!(scrip.feed(None, None).await?.len() == 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_service_that_cannot_start_reports_why() -> TestResult {
    let dir = tempfile::tempdir()?;
    // The data directory's place is taken by a file.
    let app_data = dir.path().join("app");
    std::fs::create_dir(&app_data)?;
    std::fs::write(app_data.join(inprocess::DATA_SUBDIR), b"not a directory")?;
    let (handle, starter) = ServiceHandle::starting();
    let scrip = Scrip::new(Backend::InProcess(handle));
    assert!(
        inprocess::start(phone_config(&app_data, "phone")?, starter)
            .await
            .is_none()
    );
    let err = scrip.status().await.err().ok_or("expected an error")?;
    assert_eq!(err.kind, ErrorKind::Unreachable);
    assert!(
        err.message.starts_with("Scrip could not start"),
        "{}",
        err.message
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sync_loop_carries_shares_to_a_paired_device() -> TestResult {
    let dir = tempfile::tempdir()?;
    let (phone_app, phone_service) = phone(&dir.path().join("phone"), "phone").await?;
    let (laptop_app, laptop_service) = phone(&dir.path().join("laptop"), "laptop").await?;

    // Pair them; the window answers the code here (no system dialog in a test).
    let (ticket_tx, ticket_rx) = std::sync::mpsc::channel();
    let inviting = tokio::spawn({
        let app = laptop_app.clone();
        let approver = laptop_app.clone();
        let sink: Arc<dyn PairingSink> = Arc::new(move |event| match event {
            PairingEvent::Ticket { ticket } => {
                let _ = ticket_tx.send(ticket);
            }
            PairingEvent::Confirm { .. } => {
                approver.answer_pairing("laptop-invite", true);
            }
            PairingEvent::Started { .. }
            | PairingEvent::Waiting { .. }
            | PairingEvent::Cancelled => {}
        });
        async move { app.invite("laptop-invite", sink).await }
    });
    let ticket =
        tokio::task::spawn_blocking(move || ticket_rx.recv_timeout(Duration::from_secs(30)))
            .await??;
    let approver = phone_app.clone();
    let sink: Arc<dyn PairingSink> = Arc::new(move |event| {
        if let PairingEvent::Confirm { .. } = event {
            approver.answer_pairing("phone-join", true);
        }
    });
    phone_app.join(&ticket, "phone-join", sink).await?;
    inviting.await??;
    assert_eq!(phone_app.devices().await?.len(), 2);

    // The phone's sync loop, in the foreground, sends what was shared without being asked.
    let trigger = Arc::new(SyncTrigger::new(true));
    let syncing = tokio::spawn(inprocess::sync_loop(
        phone_service.clone(),
        trigger.clone(),
        Duration::from_secs(3600),
        None,
    ));
    let report = share::route(
        &phone_app,
        share::plan(
            vec![SharedEntry::Text {
                text: "shared from the phone".into(),
            }],
            OWN,
        ),
        Arc::new(TempProvider(HashMap::new())),
    )
    .await;
    assert_eq!(report.summary().as_deref(), Some("Saved to Scrip"));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let feed = laptop_app.feed(None, None).await?;
        if feed
            .iter()
            .any(|i| i.text.as_deref() == Some("shared from the phone"))
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the share never arrived"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    syncing.abort();
    drop(laptop_service);
    Ok(())
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn framed_socket_streams_import_and_reject_truncation() -> TestResult {
    use tokio::io::AsyncWriteExt;

    fn parse_token(hex: &str) -> Result<[u8; share::STREAM_TOKEN_LEN], &'static str> {
        if hex.len() != share::STREAM_TOKEN_LEN * 2 {
            return Err("unexpected token length");
        }
        let mut out = [0u8; share::STREAM_TOKEN_LEN];
        for (i, slot) in out.iter_mut().enumerate() {
            *slot = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).map_err(|_| "bad hex")?;
        }
        Ok(out)
    }

    struct SocketOpener {
        streams_dir: PathBuf,
        payloads: HashMap<String, (Vec<u8>, bool)>,
    }

    impl StreamOpener for SocketOpener {
        fn open<'a>(&'a self, uri: &'a str) -> OpenFuture<'a> {
            Box::pin(async move {
                let (bytes, complete) = self
                    .payloads
                    .get(uri)
                    .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, uri))?
                    .clone();
                let listener = share::bind_stream_socket(&self.streams_dir)?;
                let sock_path = listener.socket_path().to_owned();
                let token = parse_token(&listener.token_hex()).map_err(std::io::Error::other)?;
                tokio::spawn(async move {
                    if let Ok(mut sock) = tokio::net::UnixStream::connect(&sock_path).await {
                        let _ = sock.write_all(&token).await;
                        for chunk in bytes.chunks(16 * 1024) {
                            let len = u32::try_from(chunk.len()).unwrap_or(0);
                            let _ = sock.write_all(&len.to_be_bytes()).await;
                            let _ = sock.write_all(chunk).await;
                        }
                        if complete {
                            let _ = sock.write_all(&0u32.to_be_bytes()).await;
                        }
                        let _ = sock.flush().await;
                    }
                });
                let stream = listener.accept(Duration::from_secs(5)).await?;
                Ok(FileSource::Stream(stream))
            })
        }
    }

    let dir = tempfile::tempdir()?;
    let (scrip, _service) = phone(&dir.path().join("phone"), "phone").await?;
    let payload: Vec<u8> = (0..100_000u32).map(|i| (i * 13 % 251) as u8).collect();
    let opener = SocketOpener {
        streams_dir: dir.path().join("streams"),
        payloads: HashMap::from([
            (
                "content://com.android.providers.media/good.bin".to_owned(),
                (payload.clone(), true),
            ),
            (
                "content://com.android.providers.media/cut.bin".to_owned(),
                (b"partial".to_vec(), false),
            ),
        ]),
    };

    let entries = vec![
        SharedEntry::Stream {
            uri: "content://com.android.providers.media/good.bin".into(),
            name: Some("good.bin".into()),
            size: Some(payload.len() as u64),
            mime: None,
        },
        SharedEntry::Stream {
            uri: "content://com.android.providers.media/cut.bin".into(),
            name: Some("cut.bin".into()),
            size: Some(7),
            mime: None,
        },
    ];
    let report = share::route(&scrip, share::plan(entries, OWN), Arc::new(opener)).await;
    assert_eq!(report.saved.len(), 1, "{:?}", report.failed);
    assert_eq!(report.failed.len(), 1);
    assert!(report.failed[0].contains("cut.bin"), "{:?}", report.failed);

    let feed = scrip.feed(None, None).await?;
    assert_eq!(feed.len(), 1);
    let saved_item = &feed[0];
    assert_eq!(
        saved_item.file.as_ref().map(|f| f.name.as_str()),
        Some("good.bin")
    );
    let out_path = dir.path().join("roundtrip.bin");
    let saved_path = scrip.save_file(&saved_item.id, &out_path).await?;
    assert_eq!(std::fs::read(saved_path)?, payload);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn outbox_entries_confirm_and_route_keep_manifest_name_and_clean_up() -> TestResult {
    let dir = tempfile::tempdir()?;
    let app_data = dir.path().join("app");
    let outbox = app_data.join("outbox");
    std::fs::create_dir_all(&outbox)?;

    let (handle, starter) = ServiceHandle::starting();
    let scrip = Arc::new(
        Scrip::new(Backend::InProcess(handle))
            .with_own_data_dirs([app_data.clone()])
            .with_handed_in_dirs([outbox.clone()]),
    );
    let _service = inprocess::start(phone_config(&app_data, "iPhone")?, starter)
        .await
        .ok_or("the service did not start")?;
    scrip.connect().await?;

    let id1 = "0123456789abcdef0123456789abcdef";
    let photo_bytes: Vec<u8> = (0..16_384u32).map(|i| (i * 11 % 251) as u8).collect();
    std::fs::write(outbox.join(format!("{id1}.bin")), &photo_bytes)?;
    std::fs::write(
        outbox.join(format!("{id1}.json")),
        format!(
            r#"{{"kind":"file","name":"vacation-photo.jpg","mime":"image/jpeg","file":"{id1}.bin"}}"#
        ),
    )?;

    let id2 = "11111111111111111111111111111111";
    let pdf_bytes = b"%PDF-1.4\n%scrip\n".to_vec();
    std::fs::write(outbox.join(format!("{id2}.bin")), &pdf_bytes)?;
    std::fs::write(
        outbox.join(format!("{id2}.json")),
        format!(r#"{{"kind":"file","name":"scan","mime":"application/pdf","file":"{id2}.bin"}}"#),
    )?;

    let id3 = "22222222222222222222222222222222";
    std::fs::write(
        outbox.join(format!("{id3}.json")),
        r#"{"kind":"text","text":"copied in shortcuts"}"#,
    )?;

    let id4 = "33333333333333333333333333333333";
    let long_text = "x".repeat(100 * 1024);
    std::fs::write(
        outbox.join(format!("{id4}.json")),
        format!(r#"{{"kind":"text","text":"{long_text}"}}"#),
    )?;

    let id5 = "44444444444444444444444444444444";
    std::fs::write(outbox.join(format!("{id5}.bin")), b"oversized payload")?;
    std::fs::write(
        outbox.join(format!("{id5}.json")),
        vec![b' '; (scrip_app::outbox::MAX_MANIFEST_BYTES + 1) as usize],
    )?;

    // Scrip's own data remains unreadable directly or via a symlink placed in the outbox.
    let secret = app_data.join(inprocess::DATA_SUBDIR).join("own-keys.db");
    std::fs::write(&secret, b"device keys")?;
    assert!(scrip.add_file(&secret).await.is_err());
    #[cfg(unix)]
    {
        let link = outbox.join("smuggled.txt");
        std::os::unix::fs::symlink(&secret, &link)?;
        assert!(scrip.add_file(&link).await.is_err());
        std::fs::remove_file(&link)?;
    }

    let entries = scrip_app::outbox::load(&outbox);
    assert_eq!(entries.len(), 4);
    assert!(!outbox.join(format!("{id5}.json")).exists());
    assert!(!outbox.join(format!("{id5}.bin")).exists());

    let asked = Arc::new(std::sync::Mutex::new(None::<String>));
    let actions = share::plan(
        entries
            .iter()
            .map(scrip_app::outbox::Entry::shared)
            .collect(),
        OWN,
    );
    let report =
        share::confirm_and_route(&scrip, actions, Arc::new(share::NoStreams), |question| {
            let asked = asked.clone();
            async move {
                *asked.lock().unwrap_or_else(|e| e.into_inner()) = Some(question);
                true
            }
        })
        .await
        .ok_or("cancelled")?;
    assert_eq!(report.saved.len(), 4, "{:?}", report.failed);
    for entry in &entries {
        scrip_app::outbox::remove(entry);
    }
    assert_eq!(std::fs::read_dir(&outbox)?.count(), 0);

    let asked = asked
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .ok_or("the person was not asked")?;
    assert!(asked.contains("vacation-photo.jpg"), "{asked}");
    assert!(asked.contains("scan.pdf"), "{asked}");
    assert!(!asked.contains(".bin"), "{asked}");

    let feed = scrip.feed(None, None).await?;
    assert_eq!(feed.len(), 4);
    let photo_item = feed
        .iter()
        .find(|i| {
            i.file
                .as_ref()
                .is_some_and(|f| f.name == "vacation-photo.jpg")
        })
        .ok_or("missing vacation-photo.jpg")?;
    let saved_photo = scrip
        .save_file(&photo_item.id, &dir.path().join("out-photo.jpg"))
        .await?;
    assert_eq!(std::fs::read(saved_photo)?, photo_bytes);

    let pdf_item = feed
        .iter()
        .find(|i| i.file.as_ref().is_some_and(|f| f.name == "scan.pdf"))
        .ok_or("missing scan.pdf")?;
    let saved_pdf = scrip
        .save_file(&pdf_item.id, &dir.path().join("out-scan.pdf"))
        .await?;
    assert_eq!(std::fs::read(saved_pdf)?, pdf_bytes);

    let text_file_item = feed
        .iter()
        .find(|i| {
            i.file
                .as_ref()
                .is_some_and(|f| f.name == share::LONG_TEXT_NAME)
        })
        .ok_or("missing shared.txt")?;
    let saved_text = scrip
        .save_file(&text_file_item.id, &dir.path().join("out-shared.txt"))
        .await?;
    assert_eq!(std::fs::read(saved_text)?, long_text.as_bytes());

    assert!(
        feed.iter()
            .any(|i| i.text.as_deref() == Some("copied in shortcuts"))
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn phone_clipboard_images_sync_and_skip_echo() -> TestResult {
    let dir = tempfile::tempdir()?;
    let (phone_a, service_a) = phone(&dir.path().join("phone_a"), "Phone A").await?;
    let (phone_b, service_b) = phone(&dir.path().join("phone_b"), "Phone B").await?;

    let (ticket_tx, ticket_rx) = std::sync::mpsc::channel();
    let inviting = tokio::spawn({
        let app = phone_a.clone();
        let approver = phone_a.clone();
        let sink: Arc<dyn PairingSink> = Arc::new(move |event| match event {
            PairingEvent::Ticket { ticket } => {
                let _ = ticket_tx.send(ticket);
            }
            PairingEvent::Confirm { .. } => {
                approver.answer_pairing("a-invite", true);
            }
            PairingEvent::Started { .. }
            | PairingEvent::Waiting { .. }
            | PairingEvent::Cancelled => {}
        });
        async move { app.invite("a-invite", sink).await }
    });
    let ticket =
        tokio::task::spawn_blocking(move || ticket_rx.recv_timeout(Duration::from_secs(30)))
            .await??;
    let approver = phone_b.clone();
    let sink: Arc<dyn PairingSink> = Arc::new(move |event| {
        if let PairingEvent::Confirm { .. } = event {
            approver.answer_pairing("b-join", true);
        }
    });
    phone_b.join(&ticket, "b-join", sink).await?;
    inviting.await??;
    assert_eq!(phone_b.devices().await?.len(), 2);

    let jpeg_bytes: Vec<u8> = (0..8_192u32).map(|i| ((i * 19 + 3) % 251) as u8).collect();
    let read_dir = dir.path().join("cache_a").join("clipboard").join("in");
    std::fs::create_dir_all(&read_dir)?;
    let id = scrip_app::clipboard_image::new_id().map_err(std::io::Error::other)?;
    let staged = read_dir.join(scrip_app::clipboard_image::name_for(&id, "image/jpeg"));
    std::fs::write(&staged, &jpeg_bytes)?;
    let bytes =
        scrip_app::clipboard_image::read(&read_dir, "image/jpeg", &staged, jpeg_bytes.len() as u64)
            .map_err(std::io::Error::other)?;
    assert!(!staged.exists());

    let captured = scrip_app::autopaste::Captured::Image {
        mime: "image/jpeg".into(),
        bytes: bytes.clone(),
    };
    let Some(scrip_app::autopaste::AddChoice::Image { name, hash }) = scrip_app::autopaste::decide(
        true,
        Some(&captured),
        &[],
        None,
        None,
        &[],
        1_700_000_000_000,
    ) else {
        return Err("expected autopaste to accept staged image".into());
    };
    let item = service_a.add_file_from_bytes(&name, bytes).await?;

    service_b.sync_now().await?;
    let mut prompts = NoPrompts;
    let Response::Items { items, not_here } = service_b
        .handle(
            Request::List {
                limit: 10,
                query: None,
                kinds: None,
            },
            &mut prompts,
        )
        .await?
    else {
        return Err("expected list items".into());
    };
    assert!(not_here.contains(&item.id));
    assert!(scrip_app::autocopy::choose(true, "Phone B", None, &items, &not_here).is_none());

    service_b.save_file(&item.id, dir.path(), true).await?;
    let Response::Items { items, not_here } = service_b
        .handle(
            Request::List {
                limit: 10,
                query: None,
                kinds: None,
            },
            &mut prompts,
        )
        .await?
    else {
        return Err("expected list items".into());
    };
    assert!(!not_here.contains(&item.id));
    assert_eq!(
        scrip_app::autocopy::choose(true, "Phone B", None, &items, &not_here),
        Some(scrip_app::autocopy::CopyChoice::Image {
            id: item.id.clone(),
            mime: "image/jpeg".into(),
        })
    );

    let read_back = phone_b.read_image_bytes(&item.id).await?;
    assert_eq!(read_back, jpeg_bytes);
    let write_dir = dir.path().join("cache_b").join("clipboard");
    let written_path = scrip_app::clipboard_image::write(&write_dir, "image/jpeg", &read_back)
        .map_err(std::io::Error::other)?;
    assert_eq!(std::fs::read(&written_path)?, jpeg_bytes);

    let written = scrip_app::autopaste::Written::default();
    let written_hash = written.note_bytes(&read_back);
    assert_eq!(written_hash, hash);
    assert!(
        scrip_app::autopaste::decide(
            true,
            Some(&scrip_app::autopaste::Captured::Image {
                mime: "image/jpeg".into(),
                bytes: read_back,
            }),
            &written.hashes(),
            Some(&written_hash),
            None,
            &items,
            1_700_000_005_000,
        )
        .is_none()
    );

    drop(service_a);
    drop(service_b);
    Ok(())
}
