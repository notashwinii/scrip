//! The command handlers the frontend invokes, shared by the desktop and mobile shells.
//!
//! Handlers unwrap their arguments and call [`Scrip`]. Native pieces stay on this side: file
//! dialogs run here (the frontend never hands over a path), links open only if they are
//! http(s), and the clipboard is written here. Pairing codes and spool changes are confirmed in
//! system dialogs, which script in the window cannot answer. None of the plugins is exposed to
//! the frontend directly (see `capabilities/default.json`). Where desktop and mobile differ
//! (picking, saving and opening), the handler calls the platform module.

use std::sync::Arc;

use tauri::ipc::Channel;
use tauri::{AppHandle, Manager, State};
#[cfg(not(any(target_os = "android", target_os = "ios")))]
use tauri_plugin_clipboard_manager::ClipboardExt;
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};

#[cfg(target_os = "android")]
use crate::android as platform;
use crate::commands::Scrip;
#[cfg(desktop)]
use crate::desktop as platform;
use crate::error::{CommandError, CommandResult};
#[cfg(target_os = "ios")]
use crate::ios as platform;
use crate::pairing::{ConfirmFuture, NativeConfirm, Role};
use crate::settings::SettingsStore;
use crate::view::{
    DeviceInfo, InviteResult, ItemView, JoinResult, MobileSettingsView, PairingEvent, StatusView,
    SyncView,
};

/// Every command the window may call (each is also granted in `capabilities/default.json`).
pub fn invoke_handler() -> impl Fn(tauri::ipc::Invoke) -> bool + Send + Sync + 'static {
    tauri::generate_handler![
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
        remove_device,
        dismiss_removal_conflict,
        leave_mesh,
        save_file,
        invite,
        join,
        answer_pairing,
        cancel_pairing,
        take_invite,
        check_invite,
        copy_text,
        open_link,
        mobile_settings,
        set_auto_copy_newest,
        set_auto_add_copied,
    ]
}

/// Asks a yes/no question in a system dialog, outside the web view.
pub(crate) fn ask_native(
    app: &AppHandle,
    title: &str,
    text: String,
    yes: &str,
    no: &str,
) -> ConfirmFuture {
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
pub(crate) fn native_confirm(app: AppHandle) -> NativeConfirm {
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
                    "Both devices show a code now. Does the other device show this one?\n\n    \
                     {code}\n\nContinue only if it is exactly the same."
                ),
                "Codes match",
            ),
        };
        ask_native(&app, "Check the pairing code", text, yes, "They differ")
    })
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

/// Asks for files in the system picker and adds each. On phones, `photos` opens the system
/// photo picker instead of the document picker (it needs no photo-library permission).
#[tauri::command]
async fn add_files(
    app: AppHandle,
    scrip: State<'_, Scrip>,
    photos: Option<bool>,
) -> CommandResult<Vec<ItemView>> {
    platform::add_files(&app, &scrip, photos.unwrap_or(false)).await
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

/// Removes another device from the mesh, confirmed in a system dialog (the window cannot
/// remove a device on its own), and says what the removed device keeps.
#[tauri::command]
async fn remove_device(
    app: AppHandle,
    scrip: State<'_, Scrip>,
    node_id: String,
) -> CommandResult<()> {
    let devices = scrip.devices().await?;
    let found = devices
        .iter()
        .find(|d| d.node_id == node_id)
        .ok_or_else(|| CommandError::failed("that device is not in this mesh"))?;
    if found.this_device {
        return Err(CommandError::failed(
            "use Leave this mesh to remove this device",
        ));
    }
    // Names are shared metadata any member can edit, so the dialog also shows the id ending
    // the person can check against the device itself.
    let short = &found.node_id[found.node_id.len().saturating_sub(8)..];
    let text = format!(
        "{} ({short}) will stop syncing. It keeps the clips it already has.",
        if found.name.is_empty() {
            "This device"
        } else {
            &found.name
        }
    );
    if !ask_native(&app, "Remove device", text, "Remove", "Cancel").await {
        return Err(CommandError::cancelled());
    }
    scrip.remove_device(node_id).await
}

/// Dismisses the warning about a contested removal.
#[tauri::command]
async fn dismiss_removal_conflict(scrip: State<'_, Scrip>) -> CommandResult<()> {
    scrip.dismiss_removal_conflict().await
}

/// Leaves the mesh: asks in a system dialog, then another device removes this one and this
/// device's clips, files and keys are deleted.
#[tauri::command]
async fn leave_mesh(app: AppHandle, scrip: State<'_, Scrip>) -> CommandResult<()> {
    let text = "This removes this device from the mesh and deletes every clip, file and key on \
                it.\n\nThe other devices keep the clips they already have. This cannot be \
                undone."
        .to_owned();
    if !ask_native(&app, "Leave this mesh", text, "Leave", "Cancel").await {
        return Err(CommandError::cancelled());
    }
    scrip.leave_mesh().await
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
        .as_ref()
        .map(|f| f.name.clone())
        .ok_or_else(|| CommandError::failed("this file's details have not arrived yet"))?;
    platform::save_file(&app, &scrip, &item, name).await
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
/// system dialog; in the app this always returns `false`).
#[tauri::command]
fn answer_pairing(scrip: State<'_, Scrip>, session: String, approve: bool) -> bool {
    scrip.answer_pairing(&session, approve)
}

#[tauri::command]
fn cancel_pairing(scrip: State<'_, Scrip>, session: String) {
    scrip.cancel_pairing(&session);
}

/// The invite a `scrip://pair` deep link opened before the window was ready. It is taken once:
/// the window shows the join form and nothing is joined until the person confirms the code.
#[tauri::command]
fn take_invite(app: AppHandle) -> Option<String> {
    app.try_state::<crate::deeplink::PendingInvite>()?.take()
}

/// The canonical invite in text read from a QR code. Only a `scrip://pair/...` link (or the bare
/// ticket) is accepted, using the same parser as a `scrip://` link; anything else is refused
/// before the window fills its join form.
#[tauri::command]
fn check_invite(text: String) -> CommandResult<String> {
    crate::deeplink::invite_from_text(&text)
        .map_err(|_| CommandError::failed("That QR code is not a Scrip invite."))
}

/// Settings kept on this device only, for the phone settings dialog.
#[tauri::command]
fn mobile_settings(settings: State<'_, Arc<SettingsStore>>) -> MobileSettingsView {
    MobileSettingsView {
        auto_copy_newest: settings.auto_copy_newest(),
        auto_add_copied: settings.auto_add_copied(),
        platform: if cfg!(target_os = "android") {
            "android"
        } else if cfg!(target_os = "ios") {
            "ios"
        } else {
            "desktop"
        },
    }
}

#[tauri::command]
fn set_auto_copy_newest(settings: State<'_, Arc<SettingsStore>>, on: bool) -> CommandResult<()> {
    settings
        .set_auto_copy_newest(on)
        .map_err(CommandError::failed)
}

#[tauri::command]
fn set_auto_add_copied(settings: State<'_, Arc<SettingsStore>>, on: bool) -> CommandResult<()> {
    settings
        .set_auto_add_copied(on)
        .map_err(CommandError::failed)
}

#[tauri::command]
async fn copy_text(app: AppHandle, text: String) -> CommandResult<()> {
    write_clipboard_text(&app, text.clone()).await?;
    note_written(&app, &text);
    Ok(())
}

/// Puts `text` on the clipboard the way this platform needs: Android marks it sensitive, iOS
/// keeps it local, the desktop uses the system clipboard through Tauri's plugin.
pub(crate) async fn write_clipboard_text(app: &AppHandle, text: String) -> CommandResult<()> {
    #[cfg(target_os = "android")]
    let written = crate::android::write_text(app, text).await;
    #[cfg(target_os = "ios")]
    let written = crate::ios::write_text(app, text).await;
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    let written = app
        .clipboard()
        .write_text(text)
        .map_err(|e| format!("copying failed: {e}"));
    written.map_err(CommandError::failed)
}

/// Remembers text the app itself put on the clipboard, so the phone's add-on-open setting does
/// not turn it back into a clip. Only the mobile shell tracks this; the desktop has no setting
/// that reads the clipboard on open, so nothing is written there.
pub(crate) fn note_written(app: &AppHandle, text: &str) {
    note_hash(app, |written| written.note(text));
}

/// Remembers image bytes the app put on the clipboard, by their content hash.
#[cfg(mobile)]
pub(crate) fn note_written_bytes(app: &AppHandle, bytes: &[u8]) {
    note_hash(app, |written| written.note_bytes(bytes));
}

fn note_hash(app: &AppHandle, note: impl FnOnce(&crate::autopaste::Written) -> String) {
    let Some(written) = app.try_state::<crate::autopaste::Written>() else {
        return;
    };
    let hash = note(&written);
    let Some(settings) = app.try_state::<Arc<SettingsStore>>() else {
        return;
    };
    if let Err(e) = settings.remember_written(&hash) {
        tracing::warn!(error = %e, "could not remember what was put on the clipboard");
    }
}

/// Opens an http(s) link in the default browser; anything else is refused.
#[tauri::command]
async fn open_link(app: AppHandle, url: String) -> CommandResult<()> {
    let url = crate::commands::web_link(&url)?;
    platform::open_link(&app, &url).await
}

fn channel_sink(events: Channel<PairingEvent>) -> Arc<dyn crate::pairing::PairingSink> {
    Arc::new(move |event: PairingEvent| {
        if let Err(e) = events.send(event) {
            tracing::warn!(error = %e, "the window stopped listening to pairing");
        }
    })
}
