//! The iOS half of the mobile shell (the shared Android/iOS shell is [`crate::mobile`]).
//!
//! A free Apple ID cannot use App Groups, so there is no Share Extension: Scrip receives what
//! the person opens "in Scrip" (`CFBundleDocumentTypes`), and the "Drop to Scrip" Shortcut can
//! leave files in `On My iPhone/Scrip/Inbox` (`UIFileSharingEnabled`) and then open
//! `scrip://import`. Text and links from the Shortcut arrive as `scrip://drop?payload=…`.
//!
//! Every path is confirmed in a system dialog before anything is read or saved. A file the
//! system opened in place may be security-scoped: if it cannot be read without a scope the
//! import reports that, and the Inbox route stays available. What an import achieved, and why
//! anything was refused, is shown in a system message: on iOS the window may be behind Files or
//! Messages, so a log line alone would leave the person with no answer.

use std::path::PathBuf;
use std::sync::Arc;

use tauri::{AppHandle, Manager};
use tauri_plugin_dialog::{
    DialogExt, FilePath, MessageDialogButtons, MessageDialogKind, PickerMode,
};
use tauri_plugin_opener::OpenerExt;

use crate::commands::Scrip;
use crate::error::{CommandError, CommandResult};
use crate::share;
use crate::view::ItemView;

/// The name other devices see. `UIDevice.name` needs an entitlement newer iOS versions do not
/// grant to free Apple IDs, so this starts as `iPhone`; a setting can override it later.
pub(crate) fn device_name() -> String {
    crate::inprocess::device_name(None, None, None)
}

/// Creates the Inbox the Shortcut (and "Open in Scrip") writes into, so it is visible in the
/// Files app as `On My iPhone/Scrip/Inbox`.
pub(crate) fn after_start(app: &AppHandle) {
    if let Some(dir) = inbox_dir(app)
        && let Err(e) = std::fs::create_dir_all(&dir)
    {
        tracing::warn!(path = %dir.display(), error = %e, "could not create the Inbox");
    }
}

/// `Documents/Inbox` in the app's container.
pub(crate) fn inbox_dir(app: &AppHandle) -> Option<PathBuf> {
    app.path()
        .document_dir()
        .ok()
        .map(|documents| documents.join("Inbox"))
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
