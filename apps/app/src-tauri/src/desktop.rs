//! The Tauri shell: window, tray, and the command handlers the frontend invokes.
//!
//! Handlers unwrap their arguments and call [`Scrip`]. Native pieces stay on this side: the
//! save and open dialogs run here (the frontend never hands over a path), links open only if
//! they are http(s), and the clipboard is written here. Pairing codes and spool changes are
//! confirmed in system dialogs, which script in the window cannot answer. None of the plugins is exposed to the
//! frontend directly (see `capabilities/default.json`).

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tauri::ipc::Channel;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Manager, State, WindowEvent};
use tauri_plugin_clipboard_manager::ClipboardExt;
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};

use crate::backend::Backend;
use crate::commands::Scrip;
use crate::daemon::Launcher;
use crate::error::{CommandError, CommandResult};
use crate::pairing::{ConfirmFuture, NativeConfirm, Role};
use crate::view::{
    DeviceInfo, InviteResult, ItemView, JoinResult, PairingEvent, StatusView, SyncView,
};

/// Whether a tray icon exists, so closing the window may hide it instead of quitting.
#[derive(Default)]
struct Tray(AtomicBool);

/// Runs the desktop app until it quits.
pub fn run() -> tauri::Result<()> {
    let socket = scrip_cli::default_socket().unwrap_or_else(|| PathBuf::from("scrip.sock"));
    tauri::Builder::default()
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(tauri_plugin_dialog::init())
        .manage(Tray::default())
        .setup(move |app| {
            let scrip = Scrip::new(Backend::socket(socket.clone(), Launcher::default()))
                .with_native_confirm(native_confirm(app.handle().clone()));
            app.manage(scrip);
            match build_tray(app.handle()) {
                Ok(()) => app.state::<Tray>().0.store(true, Ordering::SeqCst),
                // No tray (e.g. no indicator support): closing the window quits instead.
                Err(e) => tracing::warn!(error = %e, "no tray icon"),
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event
                && window.state::<Tray>().0.load(Ordering::SeqCst)
            {
                api.prevent_close();
                hide_window(window.app_handle());
            }
        })
        .invoke_handler(tauri::generate_handler![
            connect,
            status,
            devices,
            feed,
            add_text,
            add_files,
            pin,
            burn,
            pad,
            set_pad,
            sync,
            set_spool,
            save_file,
            invite,
            join,
            answer_pairing,
            cancel_pairing,
            copy_text,
            open_link,
        ])
        .run(tauri::generate_context!())
}

fn build_tray(app: &AppHandle) -> tauri::Result<()> {
    let show = MenuItem::with_id(app, "show", "Show Scrip", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "Quit Scrip", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show, &quit])?;
    let mut tray = TrayIconBuilder::with_id("scrip")
        .tooltip("Scrip")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "show" => show_window(app),
            "quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                toggle_window(tray.app_handle());
            }
        });
    if let Some(icon) = app.default_window_icon() {
        tray = tray.icon(icon.clone());
    }
    tray.build(app)?;
    Ok(())
}

fn show_window(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

/// Hides the window to the tray. A pairing in progress is cancelled: its invite must not stay
/// usable while nobody can see it.
fn hide_window(app: &AppHandle) {
    if let Some(scrip) = app.try_state::<Scrip>() {
        scrip.cancel_current_pairing();
    }
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.hide();
    }
}

/// Asks a yes/no question in a system dialog, outside the web view.
fn ask_native(app: &AppHandle, title: &str, text: String, yes: &str, no: &str) -> ConfirmFuture {
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.dialog()
        .message(text)
        .title(title)
        .kind(MessageDialogKind::Warning)
        .buttons(MessageDialogButtons::OkCancelCustom(yes.into(), no.into()))
        .show(move |ok| {
            let _ = tx.send(ok);
        });
    Box::pin(async move { rx.await.unwrap_or(false) })
}

/// Pairing codes are confirmed in a system dialog, so script running in the window can never
/// approve a device on the person's behalf.
fn native_confirm(app: AppHandle) -> NativeConfirm {
    Arc::new(move |role: Role, peer_name: &str, code: &str| {
        let name = if peer_name.is_empty() {
            "A device"
        } else {
            peer_name
        };
        let (text, yes) = match role {
            Role::Inviter => (
                format!(
                    "{name} wants to join your devices.\n\nDoes it show this code?\n\n    {code}\n\n\
                     Approve only if it is exactly the same. A different code means someone \
                     else is using your invite."
                ),
                "Codes match, approve",
            ),
            Role::Joiner => (
                format!(
                    "Does the inviting device show this code?\n\n    {code}\n\n\
                     Continue only if it is exactly the same."
                ),
                "Codes match",
            ),
        };
        ask_native(&app, "Check the pairing code", text, yes, "They differ")
    })
}

fn toggle_window(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        if window.is_visible().unwrap_or(false) {
            hide_window(app);
        } else {
            show_window(app);
        }
    }
}

#[tauri::command]
async fn connect(scrip: State<'_, Scrip>) -> CommandResult<StatusView> {
    scrip.connect().await
}

#[tauri::command]
async fn status(scrip: State<'_, Scrip>) -> CommandResult<StatusView> {
    scrip.status().await
}

#[tauri::command]
async fn devices(scrip: State<'_, Scrip>) -> CommandResult<Vec<DeviceInfo>> {
    scrip.devices().await
}

#[tauri::command]
async fn feed(
    scrip: State<'_, Scrip>,
    query: Option<String>,
    limit: Option<u32>,
) -> CommandResult<Vec<ItemView>> {
    scrip.feed(query, limit).await
}

#[tauri::command]
async fn add_text(scrip: State<'_, Scrip>, text: String) -> CommandResult<ItemView> {
    scrip.add_text(text).await
}

/// Asks for files in the system dialog and adds each; stops at the first that fails.
#[tauri::command]
async fn add_files(app: AppHandle, scrip: State<'_, Scrip>) -> CommandResult<Vec<ItemView>> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.dialog()
        .file()
        .set_title("Add files")
        .pick_files(move |picked| {
            let _ = tx.send(picked);
        });
    let picked = rx.await.ok().flatten().unwrap_or_default();
    let mut added = Vec::with_capacity(picked.len());
    for file in picked {
        let path = file
            .into_path()
            .map_err(|e| CommandError::failed(format!("that file cannot be read here: {e}")))?;
        added.push(scrip.add_file(&path).await?);
    }
    Ok(added)
}

#[tauri::command]
async fn pin(scrip: State<'_, Scrip>, id: String, pinned: bool) -> CommandResult<()> {
    scrip.pin(id, pinned).await
}

#[tauri::command]
async fn burn(scrip: State<'_, Scrip>, id: String) -> CommandResult<()> {
    scrip.burn(id).await
}

#[tauri::command]
async fn pad(scrip: State<'_, Scrip>) -> CommandResult<String> {
    scrip.pad().await
}

#[tauri::command]
async fn set_pad(scrip: State<'_, Scrip>, text: String, base: Option<String>) -> CommandResult<()> {
    scrip.set_pad(text, base).await
}

#[tauri::command]
async fn sync(scrip: State<'_, Scrip>) -> CommandResult<SyncView> {
    scrip.sync().await
}

#[tauri::command]
async fn set_spool(
    app: AppHandle,
    scrip: State<'_, Scrip>,
    url: Option<String>,
) -> CommandResult<()> {
    // The spool receives every device's changes (encrypted), so changing it is confirmed
    // outside the window, showing exactly the canonical URL that will be stored.
    let choice = crate::commands::spool_choice(url.as_deref())?;
    let text = match &choice {
        Some(choice) => format!(
            "Send this mesh's changes for offline devices through this spool?\n\n\
             Host:\n    {}\n\nURL:\n    {}\n\nThis applies to every device in the mesh.",
            choice.host, choice.url
        ),
        None => "Turn the spool off for every device in the mesh?".to_owned(),
    };
    if !ask_native(&app, "Change the spool", text, "Change spool", "Cancel").await {
        return Err(CommandError::cancelled());
    }
    scrip.set_spool(choice.map(|c| c.url)).await
}

/// Asks where to save file item `id` (suggesting its name) and saves it there. `None` when
/// the person closed the dialog.
#[tauri::command]
async fn save_file(
    app: AppHandle,
    scrip: State<'_, Scrip>,
    id: String,
) -> CommandResult<Option<String>> {
    let item = scrip.item(&id).await?;
    let name = item
        .file
        .map(|f| f.name)
        .ok_or_else(|| CommandError::failed("this file's details have not arrived yet"))?;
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
    let target = chosen
        .into_path()
        .map_err(|e| CommandError::failed(format!("cannot save there: {e}")))?;
    let saved = scrip.save_file(&item.id, &target).await?;
    Ok(Some(saved.display().to_string()))
}

#[tauri::command]
async fn invite(
    scrip: State<'_, Scrip>,
    session: String,
    events: Channel<PairingEvent>,
) -> CommandResult<InviteResult> {
    scrip.invite(&session, channel_sink(events)).await
}

#[tauri::command]
async fn join(
    scrip: State<'_, Scrip>,
    ticket: String,
    session: String,
    events: Channel<PairingEvent>,
) -> CommandResult<JoinResult> {
    scrip.join(&ticket, &session, channel_sink(events)).await
}

/// Answers pairing session `session` from the window (only where codes are not confirmed in a
/// system dialog; on the desktop this always returns `false`).
#[tauri::command]
fn answer_pairing(scrip: State<'_, Scrip>, session: String, approve: bool) -> bool {
    scrip.answer_pairing(&session, approve)
}

#[tauri::command]
fn cancel_pairing(scrip: State<'_, Scrip>, session: String) {
    scrip.cancel_pairing(&session);
}

#[tauri::command]
fn copy_text(app: AppHandle, text: String) -> CommandResult<()> {
    app.clipboard()
        .write_text(text)
        .map_err(|e| CommandError::failed(format!("copying failed: {e}")))
}

/// Opens an http(s) link in the default browser; anything else is refused.
#[tauri::command]
fn open_link(url: String) -> CommandResult<()> {
    let url = crate::commands::web_link(&url)?;
    open::that_detached(url.as_str())
        .map_err(|e| CommandError::failed(format!("opening the link failed: {e}")))
}

fn channel_sink(events: Channel<PairingEvent>) -> Arc<dyn crate::pairing::PairingSink> {
    Arc::new(move |event: PairingEvent| {
        if let Err(e) = events.send(event) {
            tracing::warn!(error = %e, "the window stopped listening to pairing");
        }
    })
}
