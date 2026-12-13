//! The Android shell. There is no `scripd` on a phone: the app runs the core in-process
//! ([`Backend::InProcess`]), keeping its data in the app's private data directory (with cloud
//! backup and device-to-device transfer disabled so device keys never leave the phone).
//!
//! - **Start:** the window comes up at once; the service starts in a task and requests wait for
//!   it (see [`crate::inprocess`]).
//! - **Sync:** a loop syncs on a timer and after each change while the app is in the
//!   foreground, at once when it comes back (`WindowEvent::Resumed`), and pauses in the
//!   background (`WindowEvent::Suspended`).
//! - **Share to Scrip:** the activity's intent filters take `ACTION_SEND` and
//!   `ACTION_SEND_MULTIPLE` into a process-wide bounded `ShareInbox` (in Kotlin) that survives
//!   activity recreation. Rust serializes confirmation through a mutex, queries provider details
//!   off the UI thread, asks the person in a system dialog listing what will be saved, and only
//!   then streams approved external `content://` URIs over single-use local Unix sockets on
//!   background threads, showing the outcome as a toast.
//! - **Files:** the system picker hands over `content://` URIs streamed the same way; "create
//!   document" writes through an open descriptor from the content resolver (used from Rust only;
//!   the window cannot reach it).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tauri::plugin::{PluginHandle, TauriPlugin};
use tauri::{AppHandle, Manager, RunEvent, WindowEvent, Wry};
use tauri_plugin_dialog::{DialogExt, FilePath};
use tauri_plugin_fs::{FsExt, OpenOptions};

use crate::backend::{Backend, FileSource, ServiceHandle, ServiceStarter};
use crate::commands::Scrip;
use crate::error::{CommandError, CommandResult};
use crate::handlers::native_confirm;
use crate::inprocess::{SYNC_INTERVAL, SyncTrigger};
use crate::share::{self, OpenFuture, SharedBatch, SharedEntry, StreamOpener};
use crate::view::ItemView;

/// The Kotlin plugin's package and class (`gen/android/app/src/main/java/...`).
const NATIVE_PACKAGE: &str = "com.ashwini.scrip";
const NATIVE_CLASS: &str = "ScripNativePlugin";

/// Serializes share prompts and routing so two quick shares never stack confirmation dialogs.
struct ShareGate(tokio::sync::Mutex<()>);

/// Private directory under cache holding ephemeral single-use stream sockets.
#[derive(Clone)]
struct StreamDir(PathBuf);

/// Runs the Android app until the system ends it.
pub fn run() -> tauri::Result<()> {
    let trigger = Arc::new(SyncTrigger::new(true));
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_fs::init())
        .plugin(native_plugin())
        .setup({
            let trigger = trigger.clone();
            move |app| {
                let data = app.path().app_data_dir()?;
                let stream_dir = app.path().app_cache_dir()?.join("streams");
                let (service, starter) = ServiceHandle::starting();
                let scrip = Scrip::new(Backend::InProcess(service))
                    .with_native_confirm(native_confirm(app.handle().clone()));
                app.manage(scrip);
                app.manage(ShareGate(tokio::sync::Mutex::new(())));
                app.manage(StreamDir(stream_dir));
                tauri::async_runtime::spawn(start(app.handle().clone(), data, starter, trigger));
                Ok(())
            }
        })
        .invoke_handler(crate::handlers::invoke_handler())
        .build(tauri::generate_context!())?;
    // The activity's onResume and onPause arrive as window events.
    app.run(move |app, event| {
        if let RunEvent::WindowEvent { event, .. } = event {
            match event {
                WindowEvent::Resumed => {
                    trigger.resume();
                    tauri::async_runtime::spawn(take_shares(app.clone()));
                }
                WindowEvent::Suspended => trigger.suspend(),
                _ => {}
            }
        }
    });
    Ok(())
}

/// Starts the service under `data`, then the sync loop, then takes whatever was shared while
/// the app was starting.
async fn start(
    app: AppHandle,
    data: std::path::PathBuf,
    starter: ServiceStarter,
    trigger: Arc<SyncTrigger>,
) {
    let name = match native(&app) {
        Some(native) => native.device_name().await,
        None => crate::inprocess::device_name(None, None, None),
    };
    let config = crate::inprocess::service_config(&data, name);
    let Some(service) = crate::inprocess::start(config, starter).await else {
        return;
    };
    tauri::async_runtime::spawn(crate::inprocess::sync_loop(service, trigger, SYNC_INTERVAL));
    let stream_dir = app.state::<StreamDir>().0.clone();
    share::cleanup_stream_sockets(&stream_dir);
    take_shares(app).await;
}

/// Adds everything other apps shared since the last call, and says how it went in a toast.
async fn take_shares(app: AppHandle) {
    let gate = app.state::<ShareGate>();
    let _guard = gate.0.lock().await;
    let Some(native) = native(&app) else {
        return;
    };
    let stream_dir = app.state::<StreamDir>().0.clone();
    loop {
        let batch = match native.take_shared().await {
            Ok(batch) => batch,
            Err(e) => {
                tracing::warn!(error = %e, "could not take shared items");
                return;
            }
        };
        if batch.is_empty() {
            return;
        }
        let actions = share::plan_batch(batch, &app.config().identifier);
        let scrip = app.state::<Scrip>();
        // The share activity is exported, so any app can send to it directly, without the system
        // chooser: nothing is read or saved until the person confirms in a system dialog, which
        // script in the window cannot answer.
        let ask = |question: String| {
            crate::handlers::ask_native(&app, "Save to Scrip?", question, "Save to Scrip", "Cancel")
        };
        let opener = Arc::new(ContentOpener {
            native: native.clone(),
            stream_dir: stream_dir.clone(),
        });
        let text = match share::confirm_and_route(&scrip, actions, opener, ask).await {
            Some(report) => report.summary(),
            None => Some("Nothing saved".to_owned()),
        };
        if let Some(text) = text {
            native.toast(text).await;
        }
    }
}

/// Lets the person pick files in the system picker and adds each. Files that cannot be added
/// are reported in a toast; if none could, the reason is the error.
pub(crate) async fn add_files(app: &AppHandle, scrip: &Scrip) -> CommandResult<Vec<ItemView>> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.dialog().file().pick_files(move |picked| {
        let _ = tx.send(picked);
    });
    let picked = rx.await.ok().flatten().unwrap_or_default();
    let Some(native) = native(app) else {
        return Err(CommandError::failed("files cannot be read here"));
    };
    let mut entries = Vec::with_capacity(picked.len());
    let mut from_paths = Vec::new();
    for file in picked {
        match file {
            FilePath::Url(url) => entries.push(native.describe(url.as_str()).await),
            // Not what the Android picker returns, but a plain path is a plain file.
            FilePath::Path(path) => from_paths.push(scrip.add_file(&path).await?),
        }
    }
    let actions = share::plan(entries, &app.config().identifier);
    let stream_dir = app.state::<StreamDir>().0.clone();
    let mut report = share::route(
        scrip,
        actions,
        Arc::new(ContentOpener {
            native: native.clone(),
            stream_dir,
        }),
    )
    .await;
    report.saved.extend(from_paths);
    match (report.saved.is_empty(), report.failed.first()) {
        (true, Some(why)) => Err(CommandError::failed(why.clone())),
        (false, Some(_)) => {
            if let Some(text) = report.summary() {
                native.toast(text).await;
            }
            Ok(report.saved)
        }
        (_, None) => Ok(report.saved),
    }
}

/// Asks where to save file item `item` in the system's "create document" dialog (Downloads,
/// Drive, any document provider) and writes it there. `None` when the person backed out.
pub(crate) async fn save_file(
    app: &AppHandle,
    scrip: &Scrip,
    item: &ItemView,
    name: String,
) -> CommandResult<Option<String>> {
    let mime = item
        .file
        .as_ref()
        .and_then(|f| f.mime.clone())
        .filter(|m| m.contains('/'))
        .unwrap_or_else(|| "application/octet-stream".to_owned());
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.dialog()
        .file()
        .set_file_name(&name)
        .add_filter("File", &[mime.as_str()])
        .save_file(move |chosen| {
            let _ = tx.send(chosen);
        });
    let Some(chosen) = rx.await.ok().flatten() else {
        return Ok(None);
    };
    match chosen {
        FilePath::Url(url) => {
            let app = app.clone();
            let out = tokio::task::spawn_blocking(move || {
                let mut options = OpenOptions::new();
                options.read(false).write(true).truncate(true);
                app.fs().open(FilePath::Url(url), options)
            })
            .await?
            .map_err(|e| CommandError::failed(format!("cannot save there: {e}")))?;
            scrip.write_file_into(&item.id, out).await?;
            Ok(Some(name))
        }
        FilePath::Path(path) => {
            let saved = scrip.save_file(&item.id, &path).await?;
            Ok(Some(saved.display().to_string()))
        }
    }
}

/// Opens an http(s) link (already checked) in the browser, through an `ACTION_VIEW` intent.
pub(crate) async fn open_link(app: &AppHandle, url: &url::Url) -> CommandResult<()> {
    let native = native(app).ok_or_else(|| CommandError::failed("links cannot open here"))?;
    native
        .0
        .run_mobile_plugin_async::<serde::de::IgnoredAny>("openUrl", UrlArgs { url: url.as_str() })
        .await
        .map(|_| ())
        .map_err(|e| CommandError::failed(format!("opening the link failed: {e}")))
}

/// Streams external `content://` URIs through the Kotlin plugin over a single-use Unix socket.
struct ContentOpener {
    native: Native,
    stream_dir: PathBuf,
}

impl StreamOpener for ContentOpener {
    fn open<'a>(&'a self, uri: &'a str) -> OpenFuture<'a> {
        Box::pin(async move {
            let listener = share::bind_stream_socket(&self.stream_dir)?;
            let sock_path = listener.socket_path().to_string_lossy().into_owned();
            let token_hex = listener.token_hex();
            if let Err(e) = self.native.open_stream(uri, &sock_path, &token_hex).await {
                return Err(std::io::Error::other(e.to_string()));
            }
            let stream = listener.accept(Duration::from_secs(10)).await?;
            Ok(FileSource::Stream(stream))
        })
    }
}

/// The Kotlin side: shared items, content URI details, links, toasts and the device's name.
#[derive(Clone)]
struct Native(PluginHandle<Wry>);

fn native_plugin() -> TauriPlugin<Wry> {
    tauri::plugin::Builder::new("scrip-native")
        .setup(|app, api| {
            let handle = api.register_android_plugin(NATIVE_PACKAGE, NATIVE_CLASS)?;
            app.manage(Native(handle));
            Ok(())
        })
        .build()
}

fn native(app: &AppHandle) -> Option<Native> {
    app.try_state::<Native>().map(|n| n.inner().clone())
}

#[derive(Deserialize)]
struct DeviceNameReply {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    manufacturer: Option<String>,
    #[serde(default)]
    model: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct OpenStreamArgs<'a> {
    uri: &'a str,
    socket_path: &'a str,
    token_hex: &'a str,
}

#[derive(Serialize)]
struct UriArgs<'a> {
    uri: &'a str,
}

#[derive(Serialize)]
struct UrlArgs<'a> {
    url: &'a str,
}

#[derive(Serialize)]
struct ToastArgs {
    text: String,
}

impl Native {
    async fn device_name(&self) -> String {
        let reply = self
            .0
            .run_mobile_plugin_async::<DeviceNameReply>("deviceName", ())
            .await;
        match reply {
            Ok(r) => crate::inprocess::device_name(
                r.name.as_deref(),
                r.manufacturer.as_deref(),
                r.model.as_deref(),
            ),
            Err(e) => {
                tracing::warn!(error = %e, "no device name from the system");
                crate::inprocess::device_name(None, None, None)
            }
        }
    }

    async fn take_shared(&self) -> Result<SharedBatch, tauri::plugin::mobile::PluginInvokeError> {
        self.0.run_mobile_plugin_async("takeShared", ()).await
    }

    async fn open_stream(
        &self,
        uri: &str,
        socket_path: &str,
        token_hex: &str,
    ) -> Result<(), tauri::plugin::mobile::PluginInvokeError> {
        self.0
            .run_mobile_plugin_async::<serde::de::IgnoredAny>(
                "openStream",
                OpenStreamArgs {
                    uri,
                    socket_path,
                    token_hex,
                },
            )
            .await
            .map(|_| ())
    }

    /// What the provider says about `uri`; just the URI if it says nothing.
    async fn describe(&self, uri: &str) -> SharedEntry {
        let described = self
            .0
            .run_mobile_plugin_async::<SharedEntry>("describe", UriArgs { uri })
            .await;
        match described {
            Ok(entry @ SharedEntry::Stream { .. }) => entry,
            _ => SharedEntry::Stream {
                uri: uri.to_owned(),
                name: None,
                size: None,
                mime: None,
            },
        }
    }

    async fn toast(&self, text: String) {
        if let Err(e) = self
            .0
            .run_mobile_plugin_async::<serde::de::IgnoredAny>("toast", ToastArgs { text })
            .await
        {
            tracing::warn!(error = %e, "could not show a toast");
        }
    }
}
