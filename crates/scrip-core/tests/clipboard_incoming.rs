//! Clips from another device reach this device's clipboard once, and only new ones: history
//! from before watching started and clips authored here are never written. A write that lands
//! announces itself, unless this device turned notifications off.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use scrip_core::clipboard::content_hash;
use scrip_core::clipboard_incoming::{ClipboardWriter, Outgoing, hash_of, run};
use scrip_core::net::PairingPrompt;
use scrip_core::notify::Notifier;
use scrip_core::service::{NoPrompts, Prompter, Request, Response, Service, ServiceConfig};
use scrip_core::{CoreError, Item, Result};

/// Records every clip written to the fake clipboard.
struct FakeWriter {
    written: Mutex<Vec<Outgoing>>,
    changed: tokio::sync::Notify,
}

impl FakeWriter {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            written: Mutex::new(Vec::new()),
            changed: tokio::sync::Notify::new(),
        })
    }

    fn written(&self) -> Vec<Outgoing> {
        self.written
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

impl ClipboardWriter for FakeWriter {
    async fn write(&self, clip: &Outgoing) -> Result<()> {
        self.written
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(clip.clone());
        self.changed.notify_waiters();
        Ok(())
    }
}

/// Records every notification instead of showing it.
#[derive(Default)]
struct FakeNotifier {
    shown: Mutex<Vec<(String, String)>>,
}

impl FakeNotifier {
    fn shown(&self) -> Vec<(String, String)> {
        self.shown.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

impl Notifier for FakeNotifier {
    async fn notify(&self, title: &str, body: &str) -> Result<()> {
        self.shown
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((title.to_owned(), body.to_owned()));
        Ok(())
    }
}

/// Shows the invite and approves both pairing codes without a person.
struct Tickets {
    tickets: tokio::sync::mpsc::UnboundedSender<String>,
}

impl Prompter for Tickets {
    async fn ticket(&mut self, ticket: &str) -> Result<()> {
        self.tickets
            .send(ticket.to_owned())
            .map_err(|_| CoreError::Invalid("the invite was not read".into()))
    }

    async fn confirm(&mut self, _prompt: &PairingPrompt) -> bool {
        true
    }

    async fn closed(&mut self) {
        std::future::pending::<()>().await;
    }
}

async fn service(dir: &Path, name: &str) -> Result<Service> {
    Service::start(ServiceConfig {
        data_dir: dir.join("data"),
        device_name: name.into(),
        offline: true,
        bind: "127.0.0.1:0"
            .parse()
            .map_err(|e| CoreError::Invalid(format!("bad bind address: {e}")))?,
    })
    .await
}

async fn pair(inviter: &Arc<Service>, joiner: &Arc<Service>) -> Result<()> {
    let (tx, mut tickets) = tokio::sync::mpsc::unbounded_channel();
    let inviting = {
        let inviter = inviter.clone();
        tokio::spawn(async move {
            let mut prompts = Tickets { tickets: tx };
            inviter.handle(Request::Invite, &mut prompts).await
        })
    };
    let ticket = tickets
        .recv()
        .await
        .ok_or_else(|| CoreError::Invalid("no invite was shown".into()))?;
    let (tx, _unused) = tokio::sync::mpsc::unbounded_channel();
    let mut prompts = Tickets { tickets: tx };
    joiner
        .handle(Request::Join { ticket }, &mut prompts)
        .await?;
    inviting
        .await
        .map_err(|e| CoreError::Invalid(e.to_string()))??;
    Ok(())
}

async fn add(service: &Service, text: &str) -> Result<Item> {
    match service
        .handle(
            Request::Add {
                text: text.to_owned(),
            },
            &mut NoPrompts,
        )
        .await?
    {
        Response::Item { item } => Ok(item),
        other => Err(CoreError::Invalid(format!("unexpected reply: {other:?}"))),
    }
}

async fn sync(service: &Service) -> Result<()> {
    match service.handle(Request::Sync, &mut NoPrompts).await? {
        Response::Synced { .. } => Ok(()),
        other => Err(CoreError::Invalid(format!("unexpected reply: {other:?}"))),
    }
}

/// Waits for `count` writes, up to a few seconds.
async fn wait_for(writer: &FakeWriter, count: usize) -> Result<Vec<Outgoing>> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let written = writer.written();
        if written.len() >= count {
            return Ok(written);
        }
        if tokio::time::Instant::now() > deadline {
            return Err(CoreError::Invalid(format!(
                "the incoming clipboard wrote {} clips, expected {count}",
                written.len()
            )));
        }
        let _ = tokio::time::timeout(Duration::from_millis(100), writer.changed.notified()).await;
    }
}

/// Waits for `count` notifications, up to a few seconds.
async fn wait_for_notifications(
    notifier: &FakeNotifier,
    count: usize,
) -> Result<Vec<(String, String)>> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let shown = notifier.shown();
        if shown.len() >= count {
            return Ok(shown);
        }
        if tokio::time::Instant::now() > deadline {
            return Err(CoreError::Invalid(format!(
                "{} notification(s) were shown, expected {count}",
                shown.len()
            )));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn new_clips_from_another_device_are_pasted_once_and_old_or_local_ones_are_not() -> Result<()>
{
    let laptop_dir = tempfile::tempdir()?;
    let phone_dir = tempfile::tempdir()?;
    let laptop = Arc::new(service(laptop_dir.path(), "laptop").await?);
    let phone = Arc::new(service(phone_dir.path(), "phone").await?);

    // A clip that exists before watching starts is history: pairing brings it here, but it is
    // never put on the clipboard.
    add(&laptop, "history from before watching").await?;
    pair(&laptop, &phone).await?;

    let writer = FakeWriter::new();
    let notifier = Arc::new(FakeNotifier::default());
    let started_at = scrip_core::now_ms();
    let task = tokio::spawn({
        let phone = phone.clone();
        let writer = writer.clone();
        let notifier = notifier.clone();
        async move { run(&phone, &*writer, &*notifier, started_at).await }
    });

    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(writer.written().is_empty(), "history was pasted");

    // A new link copied on the laptop arrives after a sync, once, without tracking parameters.
    tokio::time::sleep(Duration::from_millis(5)).await;
    add(&laptop, "https://example.com/a?utm_source=phone").await?;
    sync(&laptop).await?;
    let written = wait_for(&writer, 1).await?;
    assert_eq!(written, [Outgoing::Text("https://example.com/a".into())]);
    // The arrival announces itself once, naming the device it came from and previewing the
    // link's host, not the whole URL.
    assert_eq!(
        wait_for_notifications(&notifier, 1).await?,
        [(
            "Clip from laptop · ready to paste".to_owned(),
            "example.com".to_owned()
        )]
    );
    // The write is recorded as recently seen, so the outgoing watcher does not save it back as
    // a new clip.
    assert!(phone.clipboard_seen_recently(&hash_of(&written[0])));

    // Syncing again does not write the same clip a second time.
    sync(&phone).await?;
    sync(&laptop).await?;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(writer.written().len(), 1);

    // A clip authored here is never put back on this device's clipboard.
    tokio::time::sleep(Duration::from_millis(5)).await;
    add(&phone, "typed on the phone").await?;
    sync(&phone).await?;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(writer.written().len(), 1);

    // Turning notifications off is a per-device setting and is read for every arrival.
    assert!(matches!(
        phone
            .handle(
                Request::SetClipboardNotify { enabled: false },
                &mut NoPrompts
            )
            .await?,
        Response::Clipboard { status } if !status.notify
    ));

    // The next new clip from the other device is written, once, and quietly.
    tokio::time::sleep(Duration::from_millis(5)).await;
    add(&laptop, "second from the laptop").await?;
    sync(&laptop).await?;
    let written = wait_for(&writer, 2).await?;
    assert_eq!(written[1], Outgoing::Text("second from the laptop".into()));
    assert!(phone.clipboard_seen_recently(&content_hash(b"second from the laptop")));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        notifier.shown().len(),
        1,
        "a quiet arrival showed a notification"
    );

    task.abort();
    Ok(())
}
