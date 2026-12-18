//! The iOS half of the mobile shell (the shared Android/iOS shell is [`crate::mobile`]).
//!
//! A free Apple ID cannot use App Groups, so there is no Share Extension: Scrip receives what
//! the person opens "in Scrip" (`CFBundleDocumentTypes`), and "Send to Scrip" (an App Intent)
//! leaves its payload in the app's outbox and opens the app (see [`crate::outbox`]).
//!
//! - **The clipboard** goes through the Swift plugin
//!   (`ios/Plugin/Sources/ScripNativePlugin.swift`), not through a generic clipboard API: the
//!   native side checks `hasStrings`/`hasImages` before reading (so an empty clipboard costs no
//!   paste prompt), and every write is local-only (`UIPasteboard.OptionsKey.localOnly`), so what
//!   Scrip copies does not follow the person to another device through Universal Clipboard. An
//!   image is handed over as a file in the app's cache (see [`crate::clipboard_image`]).
//! - **Opened documents and the Inbox** are confirmed in a system dialog before anything is read
//!   or saved; so is what the outbox holds. A file the system opened in place may be
//!   security-scoped: if it cannot be read without a scope the import reports that, and the Inbox
//!   route stays available.
//!
//! What an import achieved, and why anything was refused, is shown in a system message: on iOS
//! the window may be behind Files or Messages, so a log line alone would leave the person with no
//! answer.

use std::path::PathBuf;
use std::sync::Arc;

use tauri::plugin::{PluginHandle, TauriPlugin};
use tauri::{AppHandle, Manager, Wry};
use tauri_plugin_dialog::{
    DialogExt, FilePath, MessageDialogButtons, MessageDialogKind, PickerMode,
};
use tauri_plugin_opener::OpenerExt;

use crate::autopaste::Captured;
use crate::clipboard_image::{self, Reply};
use crate::commands::Scrip;
use crate::error::{CommandError, CommandResult};
use crate::outbox;
use crate::share;
use crate::view::ItemView;

#[cfg(target_os = "ios")]
tauri::ios_plugin_binding!(init_plugin_scrip_native);

/// The name other devices see. `UIDevice.name` needs an entitlement newer iOS versions do not
/// grant to free Apple IDs, so this starts as `iPhone`; a setting can override it later.
pub(crate) fn device_name() -> String {
    crate::inprocess::device_name(None, None, None)
}

/// Registers the Swift plugin: the clipboard image and text commands live there, because
/// `UIPasteboard` has no Rust-safe API and its writes must be local-only.
pub(crate) fn plugin() -> TauriPlugin<Wry> {
    tauri::plugin::Builder::new("scrip-native")
        .setup(|app, api| {
            let handle = api.register_ios_plugin(init_plugin_scrip_native)?;
            app.manage(Native(handle));
            Ok(())
        })
        .build()
}

/// Creates the Inbox the Shortcut (and "Open in Scrip") writes into, so it is visible in the
/// Files app as `On My iPhone/Scrip/Inbox`, and sweeps stale temporary hand-over files and old
/// orphan outbox payloads.
pub(crate) fn after_start(app: &AppHandle) {
    if let Some(dir) = inbox_dir(app)
        && let Err(e) = std::fs::create_dir_all(&dir)
    {
        tracing::warn!(path = %dir.display(), error = %e, "could not create the Inbox");
    }
    if let Some(dir) = clipboard_image::read_dir(app) {
        clipboard_image::sweep(&dir);
    }
    if let Some(dir) = clipboard_image::clipboard_dir(app) {
        clipboard_image::sweep(&dir);
    }
    if let Some(dir) = outbox_dir(app) {
        outbox::sweep_orphans(&dir, std::time::Duration::from_secs(3600));
    }
}

/// `Documents/Inbox` in the app's container.
pub(crate) fn inbox_dir(app: &AppHandle) -> Option<PathBuf> {
    app.path()
        .document_dir()
        .ok()
        .map(|documents| documents.join("Inbox"))
}

/// `Application Support/<bundle id>/outbox`, where the "Send to Scrip" App Intent leaves text and
/// files for the app to confirm and add.
pub(crate) fn outbox_dir(app: &AppHandle) -> Option<PathBuf> {
    app.path().app_data_dir().ok().map(|data| outbox_in(&data))
}

/// The outbox inside the app's data directory `data`; the Swift side names the same directory
/// (see `Outbox.directory` in `ios/AppIntents/SendToScripIntent.swift`).
pub(crate) fn outbox_in(data: &std::path::Path) -> PathBuf {
    data.join("outbox")
}

/// Whether a shortcut left something for this foreground. Checked before the clipboard step, so
/// a run of "Send to Scrip" (which opens the app) is not also a clipboard read: the person came
/// for what the shortcut sent, not for what they copied.
pub(crate) fn outbox_pending(app: &AppHandle) -> bool {
    outbox_dir(app).is_some_and(|dir| outbox::pending(&dir))
}

/// What the clipboard holds, or `None` when there is nothing to read (the Swift side checks
/// `hasStrings`/`hasImages` first, so an empty clipboard costs no paste prompt).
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

/// Puts text on the clipboard, local-only, through the Swift plugin.
pub(crate) async fn write_text(app: &AppHandle, text: String) -> Result<(), String> {
    let native = native(app).ok_or_else(|| "the clipboard cannot be written here".to_owned())?;
    native
        .write_clipboard_text(&text)
        .await
        .map_err(|e| format!("copying failed: {e}"))
}

/// Puts image bytes on the clipboard, local-only, through the Swift plugin.
pub(crate) async fn write_image(app: &AppHandle, mime: &str, bytes: &[u8]) -> Result<(), String> {
    let native = native(app).ok_or_else(|| "the clipboard cannot be written here".to_owned())?;
    let dir = clipboard_image::clipboard_dir(app)
        .ok_or_else(|| "the app's cache is not available".to_owned())?;
    let path = clipboard_image::write(&dir, mime, bytes)?;
    let result = native.write_clipboard_image(&path, mime).await;
    let _ = std::fs::remove_file(&path);
    result.map_err(|e| format!("copying failed: {e}"))
}

/// Wakes whenever `SendToScripIntent` finishes writing an outbox entry while the app is open or
/// resumed before `perform()` finished writing.
pub(crate) async fn watch_outbox(app: AppHandle) {
    loop {
        let Some(native) = native(&app) else {
            return;
        };
        match native.wait_for_outbox().await {
            Ok(()) => {
                crate::mobile::note_foreign_entry(&app);
                drain_outbox(app.clone()).await;
            }
            Err(e) => {
                tracing::debug!(error = %e, "waiting for outbox failed");
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
        }
    }
}

/// Takes what "Send to Scrip" left in the outbox, asks once in a system dialog, adds what the
/// person approved, and removes the entries that were handled. Runs at start and on every
/// resume: the intent opens the app, and this is where the app meets the service.
pub(crate) async fn drain_outbox(app: AppHandle) {
    let Some(dir) = outbox_dir(&app) else {
        return;
    };
    let report = {
        let gate = app.state::<share::PromptGate>();
        let _guard = gate.lock().await;
        let entries = outbox::load(&dir);
        if entries.is_empty() {
            return;
        }
        let Some(scrip) = app.try_state::<Scrip>() else {
            return;
        };
        let actions = share::plan(
            entries.iter().map(outbox::Entry::shared).collect(),
            &app.config().identifier,
        );
        let ask = |question: String| {
            crate::handlers::ask_native(&app, "Add to Scrip?", question, "Add", "Cancel")
        };
        let report =
            share::confirm_and_route(&scrip, actions, Arc::new(share::NoStreams), ask).await;
        // The Shortcut ran once: whatever happened, these entries are done. The person can run
        // it again; leaving them would ask about the same thing at every open.
        for entry in &entries {
            outbox::remove(entry);
        }
        report
    };
    match report {
        None => tracing::info!("what the Shortcut left was not added"),
        Some(report) if !report.failed.is_empty() => {
            if let Some(text) = report.summary() {
                say(&app, text).await;
            }
        }
        Some(report) => {
            if let Some(text) = report.summary() {
                tracing::info!(message = %text, "scrip");
            }
        }
    }
}

/// Lets the person pick files (or, with `photos`, photos and videos in the system photo picker,
/// which needs no library permission) and adds each; stops at the first failure.
pub(crate) async fn add_files(
    app: &AppHandle,
    scrip: &Scrip,
    photos: bool,
) -> CommandResult<Vec<ItemView>> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let picker = app.dialog().file().set_title("Add files");
    let picker = if photos {
        picker.set_picker_mode(PickerMode::Media)
    } else {
        picker.set_picker_mode(PickerMode::Document)
    };
    picker.pick_files(move |picked| {
        let _ = tx.send(picked);
    });
    let picked = rx.await.ok().flatten().unwrap_or_default();
    let mut added = Vec::with_capacity(picked.len());
    for file in picked {
        let path = path_of(file)?;
        added.push(scrip.add_file(&path).await?);
    }
    Ok(added)
}

/// Asks where to save file item `item` (suggesting `name`) and saves it there. `None` when the
/// person closed the dialog.
pub(crate) async fn save_file(
    app: &AppHandle,
    scrip: &Scrip,
    item: &ItemView,
    name: String,
) -> CommandResult<Option<String>> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.dialog()
        .file()
        .set_title("Save file")
        .set_file_name(name)
        .save_file(move |chosen| {
            let _ = tx.send(chosen);
        });
    let Some(chosen) = rx.await.ok().flatten() else {
        return Ok(None);
    };
    let target = path_of(chosen)?;
    let saved = scrip.save_file(&item.id, &target).await?;
    Ok(Some(saved.display().to_string()))
}

/// Opens an http(s) link (already checked) in the default browser, through the system.
pub(crate) async fn open_link(app: &AppHandle, url: &url::Url) -> CommandResult<()> {
    app.opener()
        .open_url(url.as_str(), None::<&str>)
        .map_err(|e| CommandError::failed(format!("opening the link failed: {e}")))
}

/// A document the system opened "in Scrip", confirmed and added.
pub(crate) async fn open_in(app: AppHandle, url: url::Url) {
    match url.to_file_path() {
        Ok(path) => import_paths(app, vec![path], false).await,
        Err(()) => tracing::warn!(%url, "opened a file that is not a local path"),
    }
}

/// Adds every regular file the Shortcut left in the Inbox and removes the ones that were added.
pub(crate) async fn import_inbox(app: AppHandle) {
    let Some(dir) = inbox_dir(&app) else {
        tracing::warn!("no document directory to import from");
        return;
    };
    import_paths(app, share::inbox_files(&dir), true).await;
}

/// Asks once, then adds `paths`. Returns without reading anything if the person cancels.
///
/// Anything that was not saved is reported in a system message, so a refusal is never silent.
async fn import_paths(app: AppHandle, paths: Vec<PathBuf>, remove_after: bool) {
    if paths.is_empty() {
        return;
    }
    // The gate only covers asking and saving; the result is shown after it is released.
    let report = {
        let gate = app.state::<share::PromptGate>();
        let _guard = gate.lock().await;
        let Some(scrip) = app.try_state::<Scrip>() else {
            return;
        };
        let entries = paths
            .iter()
            .filter_map(|path| share::path_entry(path))
            .collect();
        let actions = share::plan(entries, &app.config().identifier);
        let ask = |question: String| {
            crate::handlers::ask_native(&app, "Add to Scrip?", question, "Add", "Cancel")
        };
        share::confirm_and_route(&scrip, actions, Arc::new(share::NoStreams), ask).await
    };
    let Some(report) = report else {
        tracing::info!("opened files were not added");
        return;
    };
    if remove_after {
        for path in &report.saved_paths {
            if let Err(e) = std::fs::remove_file(path) {
                tracing::warn!(path = %path.display(), error = %e, "could not remove an imported file");
            }
        }
    }
    match report.summary() {
        // The README promises a refusal is reported: with anything left unsaved, say so where
        // the person can see it.
        Some(text) if !report.failed.is_empty() => say(&app, text).await,
        Some(text) => tracing::info!(message = %text, "scrip"),
        None => {}
    }
}

/// Shows what happened in a system message. iOS has no toast, and the window may be behind
/// another app when a document is opened from Files or Messages.
pub(crate) async fn say(app: &AppHandle, text: String) {
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.dialog()
        .message(text)
        .title("Scrip")
        .kind(MessageDialogKind::Info)
        .buttons(MessageDialogButtons::Ok)
        .show(move |_ok| {
            let _ = tx.send(());
        });
    let _ = rx.await;
}

/// A path from the system picker or save dialog.
fn path_of(file: FilePath) -> CommandResult<PathBuf> {
    match file {
        FilePath::Path(path) => Ok(path),
        FilePath::Url(url) => url
            .to_file_path()
            .map_err(|()| CommandError::failed("that file cannot be opened here")),
    }
}

/// The Swift side: the clipboard, through `ScripNativePlugin.swift`.
#[derive(Clone)]
struct Native(PluginHandle<Wry>);

fn native(app: &AppHandle) -> Option<Native> {
    app.try_state::<Native>().map(|n| n.inner().clone())
}

#[derive(serde::Serialize)]
struct ClipboardDirArgs<'a> {
    dir: &'a str,
}

#[derive(serde::Serialize)]
struct WriteTextArgs<'a> {
    text: &'a str,
}

#[derive(serde::Serialize)]
struct EmptyArgs {}

#[derive(serde::Serialize)]
struct WriteImageArgs<'a> {
    path: &'a str,
    mime: &'a str,
}

impl Native {
    async fn wait_for_outbox(&self) -> Result<(), tauri::plugin::mobile::PluginInvokeError> {
        self.0
            .run_mobile_plugin_async::<serde::de::IgnoredAny>("waitForOutbox", EmptyArgs {})
            .await
            .map(|_| ())
    }

    async fn read_clipboard(
        &self,
        dir: &std::path::Path,
    ) -> Result<Reply, tauri::plugin::mobile::PluginInvokeError> {
        let dir = dir.to_string_lossy();
        self.0
            .run_mobile_plugin_async("readClipboard", ClipboardDirArgs { dir: &dir })
            .await
    }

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

    async fn write_clipboard_image(
        &self,
        path: &std::path::Path,
        mime: &str,
    ) -> Result<(), tauri::plugin::mobile::PluginInvokeError> {
        let path = path.to_string_lossy();
        self.0
            .run_mobile_plugin_async::<serde::de::IgnoredAny>(
                "writeClipboardImage",
                WriteImageArgs { path: &path, mime },
            )
            .await
            .map(|_| ())
    }
}
