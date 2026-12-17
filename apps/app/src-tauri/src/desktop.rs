//! The desktop shell: the window, the tray, and the desktop halves of the native pieces (file
//! dialogs that hand over paths, links opened in the default browser). The app talks to the
//! local `scripd` over its socket, starting it if needed.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Manager, WindowEvent};
use tauri_plugin_dialog::DialogExt;

use crate::backend::Backend;
use crate::commands::Scrip;
use crate::daemon::Launcher;
use crate::error::{CommandError, CommandResult};
use crate::handlers::native_confirm;
use crate::settings::SettingsStore;
use crate::view::ItemView;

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
            if let Ok(data) = app.path().app_data_dir() {
                app.manage(Arc::new(SettingsStore::open(&data)));
            }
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
        .invoke_handler(crate::handlers::invoke_handler())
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

fn toggle_window(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        if window.is_visible().unwrap_or(false) {
            hide_window(app);
        } else {
            show_window(app);
        }
    }
}

/// Asks for files in the system dialog and adds each; stops at the first that fails. Desktops
/// have one picker, so `_photos` changes nothing here.
pub(crate) async fn add_files(
    app: &AppHandle,
    scrip: &Scrip,
    _photos: bool,
) -> CommandResult<Vec<ItemView>> {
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
    let target = chosen
        .into_path()
        .map_err(|e| CommandError::failed(format!("cannot save there: {e}")))?;
    let saved = scrip.save_file(&item.id, &target).await?;
    Ok(Some(saved.display().to_string()))
}

/// Opens an http(s) link (already checked) in the default browser. (Async to match the Android
/// version, which waits for the system.)
pub(crate) async fn open_link(_app: &AppHandle, url: &url::Url) -> CommandResult<()> {
    open::that_detached(url.as_str())
        .map_err(|e| CommandError::failed(format!("opening the link failed: {e}")))
}
