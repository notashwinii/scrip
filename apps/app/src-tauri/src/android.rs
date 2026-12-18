//! The Android half of the mobile shell (the shared Android/iOS shell is [`crate::mobile`]).
//!
//! - **Share to Scrip:** the activity's intent filters take `ACTION_SEND` and
//!   `ACTION_SEND_MULTIPLE` into a process-wide bounded `ShareInbox` (in Kotlin) that survives
//!   activity recreation. Rust serializes confirmation through a mutex, queries provider details
//!   off the UI thread, asks the person in a system dialog listing what will be saved, and only
//!   then streams approved external `content://` URIs over single-use local Unix sockets on
//!   background threads, showing the outcome as a toast.
//! - **The clipboard:** text and images are read and written through the Kotlin plugin, never
//!   through a generic clipboard API. One command decides what the clipboard holds, skips a
//!   clip Android or another app marked sensitive, and hands an image over as a file (see
//!   [`crate::clipboard_image`]); writes are marked sensitive as Android requires, so other apps
//!   can skip them too.
//! - **Files:** the system picker hands over `content://` URIs streamed the same way; "create
//!   document" writes through an open descriptor from the content resolver (used from Rust only;
//!   the window cannot reach it).
//! - **Links:** `scrip://` URLs are declared in the manifest and handled by the shared shell.
//! - **The Quick Settings tile** (`ScripTileService.kt` and `ClipboardActivity.kt`) reads the
//!   clipboard only after the person taps it, while its own activity has focus, and hands it to
//!   the same `ShareInbox` a share uses before opening the app to confirm. It never saves
//!   anything on its own.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tauri::plugin::{PluginHandle, TauriPlugin};
use tauri::{AppHandle, Manager, Wry};
use tauri_plugin_dialog::{DialogExt, FilePath, PickerMode};
use tauri_plugin_fs::{FsExt, OpenOptions};

use crate::autopaste::Captured;
use crate::backend::FileSource;
use crate::clipboard_image::{self, Reply};
use crate::commands::Scrip;
use crate::error::{CommandError, CommandResult};
use crate::share::{self, OpenFuture, SharedBatch, SharedEntry, StreamOpener};
use crate::view::ItemView;

/// The Kotlin plugin's package and class (`gen/android/app/src/main/java/...`).
const NATIVE_PACKAGE: &str = "com.ashwini.scrip";
const NATIVE_CLASS: &str = "ScripNativePlugin";

/// Private directory under cache holding ephemeral single-use stream sockets.
pub(crate) struct StreamDir(pub PathBuf);

/// Registers the Kotlin plugin and the stream directory; called from the shared mobile shell.
pub(crate) fn setup(app: &tauri::App) -> tauri::Result<()> {
    let stream_dir = app.path().app_cache_dir()?.join("streams");
    app.manage(StreamDir(stream_dir));
    Ok(())
}

/// Cleans up stream sockets left by a crash, then adds whatever was shared while the app was
/// starting. The service is already running when this is called.
pub(crate) async fn after_start(app: &AppHandle) {
    let stream_dir = app.state::<StreamDir>().0.clone();
    share::cleanup_stream_sockets(&stream_dir);
    if let Some(dir) = clipboard_image::read_dir(app) {
        clipboard_image::sweep(&dir);
    }
    take_shares(app.clone()).await;
}

/// The name the person gave the phone (Settings > About), else its maker and model.
pub(crate) async fn device_name(app: &AppHandle) -> String {
    match native(app) {
        Some(native) => native.device_name().await,
        None => crate::inprocess::device_name(None, None, None),
    }
}

/// What the clipboard holds, or `None` when it holds nothing Scrip may add: an Android flag or
/// another app's sensitive mark is respected before any content is read, and an image's bytes
/// are read at once (the grant is only for the current clip) through [`clipboard_image`].
pub(crate) async fn read_clipboard(app: &AppHandle) -> Option<Captured> {
    let native = native(app)?;
    let dir = clipboard_image::read_dir(app)?;
    if let Err(e) = std::fs::create_dir_all(&dir) {
        tracing::debug!(path = %dir.display(), error = %e, "cannot create the clipboard directory");
        return None;
    }
    let reply = match native.read_clipboard(&dir).await {
        Ok(reply) => reply,
        Err(e) => {
            tracing::debug!(error = %e, "reading the clipboard failed");
            return None;
        }
    };
    match reply {
        Reply::Empty => None,
        Reply::Text { text } => Some(Captured::Text(text)),
        Reply::Image { mime, path, size } => {
            match clipboard_image::read(&dir, &mime, &path, size) {
                Ok(bytes) => Some(Captured::Image { mime, bytes }),
                Err(e) => {
                    tracing::debug!(error = %e, "the clipboard image could not be read");
                    None
                }
            }
        }
    }
}

/// Puts text on the clipboard through the Kotlin plugin, marked sensitive as Android requires.
pub(crate) async fn write_text(app: &AppHandle, text: String) -> Result<(), String> {
    let native = native(app).ok_or_else(|| "the clipboard cannot be written here".to_owned())?;
    native
        .write_clipboard_text(&text)
        .await
        .map_err(|e| format!("copying failed: {e}"))
}

/// Puts image bytes on the clipboard through the Kotlin plugin: a file in the app's cache,
/// exposed by the clipboard FileProvider and marked sensitive.
pub(crate) async fn write_image(app: &AppHandle, mime: &str, bytes: &[u8]) -> Result<(), String> {
    let native = native(app).ok_or_else(|| "the clipboard cannot be written here".to_owned())?;
    let dir = clipboard_image::clipboard_dir(app)
        .ok_or_else(|| "the app's cache is not available".to_owned())?;
    let path = clipboard_image::write(&dir, mime, bytes)?;
    native
        .write_clipboard_image(&path, mime)
        .await
        .map_err(|e| format!("copying failed: {e}"))
}

/// Shows a short message over the app.
pub(crate) async fn toast(app: &AppHandle, text: String) {
    if let Some(native) = native(app) {
        native.toast(text).await;
    }
}

/// Adds everything other apps shared since the last call, and says how it went in a toast.
pub(crate) async fn take_shares(app: AppHandle) {
    let gate = app.state::<share::PromptGate>();
    let _guard = gate.lock().await;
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
/// With `photos`, the system photo picker opens instead (no media permission needed).
pub(crate) async fn add_files(
    app: &AppHandle,
    scrip: &Scrip,
    photos: bool,
) -> CommandResult<Vec<ItemView>> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let picker = app.dialog().file();
    let picker = if photos {
        picker.set_picker_mode(PickerMode::Media)
    } else {
        picker.set_picker_mode(PickerMode::Document)
    };
    picker.pick_files(move |picked| {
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

pub(crate) fn plugin() -> TauriPlugin<Wry> {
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

#[derive(Serialize)]
struct ClipboardDirArgs<'a> {
    dir: &'a str,
}

#[derive(Serialize)]
struct WriteTextArgs<'a> {
    text: &'a str,
}

#[derive(Serialize)]
struct WriteImageArgs<'a> {
    path: &'a str,
    mime: &'a str,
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

    /// What the clipboard holds (text, an image file the native side wrote in `dir`, or nothing).
    async fn read_clipboard(
        &self,
        dir: &Path,
    ) -> Result<Reply, tauri::plugin::mobile::PluginInvokeError> {
        let dir = dir.to_string_lossy();
        self.0
            .run_mobile_plugin_async("readClipboard", ClipboardDirArgs { dir: &dir })
            .await
    }

    /// Sets text on the clipboard, marked sensitive.
    async fn write_clipboard_text(
        &self,
        text: &str,
    ) -> Result<(), tauri::plugin::mobile::PluginInvokeError> {
        self.0
            .run_mobile_plugin_async::<serde::de::IgnoredAny>(
                "writeClipboardText",
                WriteTextArgs { text },
            )
            .await
            .map(|_| ())
    }

    /// Sets an image file from the app's cache on the clipboard, marked sensitive.
    async fn write_clipboard_image(
        &self,
        path: &Path,
        mime: &str,
    ) -> Result<(), tauri::plugin::mobile::PluginInvokeError> {
        let path = path.to_string_lossy();
        let args = WriteImageArgs { path: &path, mime };
        self.0
            .run_mobile_plugin_async::<serde::de::IgnoredAny>("writeClipboardImage", args)
            .await
            .map(|_| ())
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
