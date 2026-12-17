//! The clipboard watcher against a fake clipboard: clips appear for text and images, and
//! copies Scrip has already seen do not come back as new clips.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use scrip_core::clipboard::{ClipboardSource, content_hash, run_source};
use scrip_core::service::{NoPrompts, Request, Response, Service, ServiceConfig};
use scrip_core::{Item, ItemKind, Result};

#[derive(Default)]
struct Offered {
    types: Vec<String>,
    bytes: Vec<u8>,
}

struct FakeClipboard {
    events: tokio::sync::mpsc::UnboundedReceiver<Offered>,
    current: Offered,
}

impl ClipboardSource for FakeClipboard {
    async fn next_change(&mut self) -> Result<()> {
        match self.events.recv().await {
            Some(next) => {
                self.current = next;
                Ok(())
            }
            None => Err(scrip_core::CoreError::Invalid(
                "the fake clipboard closed".into(),
            )),
        }
    }

    async fn types(&self) -> Result<Vec<String>> {
        Ok(self.current.types.clone())
    }

    async fn read(&self, _mime: &str) -> Result<Vec<u8>> {
        Ok(self.current.bytes.clone())
    }
}

async fn service(dir: &Path) -> Result<Service> {
    Service::start(ServiceConfig {
        data_dir: dir.join("data"),
        device_name: "laptop".into(),
        offline: true,
        bind: "127.0.0.1:0"
            .parse()
            .map_err(|e| scrip_core::CoreError::Invalid(format!("bad bind address: {e}")))?,
    })
    .await
}

async fn items(service: &Service, kinds: Option<Vec<ItemKind>>) -> Result<Vec<Item>> {
    let response = service
        .handle(
            Request::List {
                limit: 50,
                query: None,
                kinds,
            },
            &mut NoPrompts,
        )
        .await?;
    match response {
        Response::Items { items, .. } => Ok(items),
        other => Err(scrip_core::CoreError::Invalid(format!(
            "unexpected reply: {other:?}"
        ))),
    }
}

/// Waits for the watcher to catch up, up to a few seconds.
async fn wait_until(service: &Service, mut done: impl FnMut(&[Item]) -> bool) -> Result<Vec<Item>> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let feed = items(service, None).await?;
        if done(&feed) {
            return Ok(feed);
        }
        if tokio::time::Instant::now() > deadline {
            return Err(scrip_core::CoreError::Invalid(
                "the watcher did not save the clipboard in time".into(),
            ));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn copied_text_and_images_become_clips_and_duplicates_are_skipped() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let service = Arc::new(service(dir.path()).await?);

    let (events, receiver) = tokio::sync::mpsc::unbounded_channel();
    let task = tokio::spawn({
        let service = service.clone();
        async move {
            let mut source = FakeClipboard {
                events: receiver,
                current: Offered::default(),
            };
            run_source(&service, &mut source).await
        }
    });

    let text_type = || vec!["text/plain;charset=utf-8".to_owned()];

    // What is already on the clipboard when watching starts is not saved, and copying it
    // again later is not taken for something new.
    events
        .send(Offered {
            types: text_type(),
            bytes: b"copied before watching".to_vec(),
        })
        .map_err(|_| scrip_core::CoreError::Invalid("watcher stopped early".into()))?;
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert!(items(&service, None).await?.is_empty());

    events
        .send(Offered {
            types: text_type(),
            bytes: b"https://example.com/a".to_vec(),
        })
        .map_err(|_| scrip_core::CoreError::Invalid("watcher stopped early".into()))?;
    let feed = wait_until(&service, |feed| feed.len() == 1).await?;
    assert_eq!(feed[0].kind, ItemKind::Link);
    assert_eq!(
        feed[0].content.as_ref().and_then(|c| c.raw_url.as_deref()),
        Some("https://example.com/a")
    );

    // The same bytes copied again are the clip that is already there.
    events
        .send(Offered {
            types: text_type(),
            bytes: b"https://example.com/a".to_vec(),
        })
        .map_err(|_| scrip_core::CoreError::Invalid("watcher stopped early".into()))?;
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(items(&service, None).await?.len(), 1);

    // Password-manager hints are never read.
    events
        .send(Offered {
            types: vec![
                "text/plain".to_owned(),
                "x-kde-passwordManagerHint".to_owned(),
            ],
            bytes: b"correct horse battery staple".to_vec(),
        })
        .map_err(|_| scrip_core::CoreError::Invalid("watcher stopped early".into()))?;
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(items(&service, None).await?.len(), 1);

    // An image becomes a file clip with a timestamped name.
    events
        .send(Offered {
            types: vec!["image/png".to_owned()],
            bytes: vec![0x89, b'P', b'N', b'G', 1, 2, 3, 4],
        })
        .map_err(|_| scrip_core::CoreError::Invalid("watcher stopped early".into()))?;
    let feed = wait_until(&service, |feed| feed.len() == 2).await?;
    let file = feed
        .iter()
        .find(|item| item.kind == ItemKind::File)
        .ok_or_else(|| scrip_core::CoreError::Invalid("no file clip".into()))?;
    let name = file
        .content
        .as_ref()
        .and_then(|c| c.title.as_deref())
        .unwrap_or_default();
    assert!(
        name.starts_with("copied-") && name.ends_with(".png"),
        "{name}"
    );

    // Reading text Scrip already shows (as `scrip paste` does) is not a new clip.
    assert!(
        items(&service, Some(vec![ItemKind::Text, ItemKind::Link]))
            .await?
            .iter()
            .any(|i| i.kind == ItemKind::Link)
    );
    events
        .send(Offered {
            types: text_type(),
            bytes: b"https://example.com/a".to_vec(),
        })
        .map_err(|_| scrip_core::CoreError::Invalid("watcher stopped early".into()))?;
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(items(&service, None).await?.len(), 2);

    task.abort();
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn content_written_by_the_incoming_direction_is_not_saved_back() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let service = Arc::new(service(dir.path()).await?);

    let (events, receiver) = tokio::sync::mpsc::unbounded_channel();
    let task = tokio::spawn({
        let service = service.clone();
        async move {
            let mut source = FakeClipboard {
                events: receiver,
                current: Offered::default(),
            };
            run_source(&service, &mut source).await
        }
    });

    let text_type = || vec!["text/plain;charset=utf-8".to_owned()];

    // The first change is only remembered, so the watcher is watching from here on.
    events
        .send(Offered {
            types: text_type(),
            bytes: b"copied before watching".to_vec(),
        })
        .map_err(|_| scrip_core::CoreError::Invalid("watcher stopped early".into()))?;
    tokio::time::sleep(Duration::from_millis(700)).await;

    // The incoming direction records the hash before it writes a clip with `wl-copy`; the
    // watcher must treat the resulting clipboard change as something Scrip just showed.
    let written = b"https://example.com/from-phone";
    service.note_clipboard_hash(content_hash(written));
    events
        .send(Offered {
            types: text_type(),
            bytes: written.to_vec(),
        })
        .map_err(|_| scrip_core::CoreError::Invalid("watcher stopped early".into()))?;
    tokio::time::sleep(Duration::from_millis(700)).await;

    assert!(
        items(&service, None).await?.is_empty(),
        "a clip written by the incoming direction came back as a new clip"
    );
    task.abort();
    Ok(())
}
