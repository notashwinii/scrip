//! The mobile shell, shared by Android and iOS. There is no `scripd` on a phone: the app runs
//! the core in-process ([`Backend::InProcess`]), keeping its data in the app's private data
//! directory (Application Support on iOS, the app sandbox on Android; the Android manifest also
//! keeps it out of cloud backup and device transfer, so device keys stay on the phone).
//!
//! - **Start:** the window comes up at once; the service starts in a task and requests wait for
//!   it (see [`crate::inprocess`]).
//! - **Sync:** a loop syncs on a timer and after each change while the app is in the
//!   foreground, at once when it comes back (`WindowEvent::Resumed`), and pauses in the
//!   background (`WindowEvent::Suspended`). iOS suspends an app quickly, so nothing is promised
//!   while it is closed; the spool covers delivery until the app is opened again.
//! - **Links:** `scrip://pair/…`, `scrip://drop?payload=…` and `scrip://import` arrive through
//!   Tauri's deep-link plugin. A pair link only opens the join form: the person still confirms
//!   the six-digit code in a system dialog before anything joins.
//! - **Opened documents:** iOS hands files opened "in Scrip" to [`crate::ios`], which asks
//!   before adding them.
//! - Platform halves live in [`crate::android`] (share sheet, content URIs, toasts, device name)
//!   and [`crate::ios`] (opened files, Inbox import, opener, device name).

use std::path::PathBuf;
use std::sync::Arc;

use tauri::{AppHandle, Emitter, Manager, RunEvent, WindowEvent};
use tauri_plugin_deep_link::DeepLinkExt;

use crate::backend::{Backend, ServiceHandle, ServiceStarter};
use crate::commands::Scrip;
use crate::deeplink::{self, Link, PendingInvite};
use crate::handlers::native_confirm;
use crate::inprocess::{SYNC_INTERVAL, SyncTrigger};
use crate::share::{self, PromptGate, SharedEntry};

/// Runs the app on a phone until the system ends it.
pub fn run() -> tauri::Result<()> {
    let trigger = Arc::new(SyncTrigger::new(true));
    let mut builder = tauri::Builder::default()
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_deep_link::init());
    #[cfg(target_os = "android")]
    {
        builder = builder
            .plugin(tauri_plugin_fs::init())
            .plugin(crate::android::plugin());
    }
    #[cfg(target_os = "ios")]
    {
        builder = builder.plugin(tauri_plugin_opener::init());
    }
    let app = builder
        .setup({
            let trigger = trigger.clone();
            move |app| {
                let data = app.path().app_data_dir()?;
                let (service, starter) = ServiceHandle::starting();
                // The service keeps its keys and database in `data`, so no path into it can be
                // added as a file, whatever the window asks for.
                let scrip = Scrip::new(Backend::InProcess(service))
                    .with_own_data_dirs([data.clone()])
                    .with_native_confirm(native_confirm(app.handle().clone()));
                app.manage(scrip);
                app.manage(PromptGate::default());
                app.manage(PendingInvite::default());
                #[cfg(target_os = "android")]
                crate::android::setup(app)?;

                // A link that opened the app before the window existed is taken once by
                // `take_invite`; one opened while it runs is also emitted here.
                let handle = app.handle().clone();
                app.deep_link().on_open_url(move |event| {
                    handle_urls(&handle, event.urls());
                });
                match app.deep_link().get_current() {
                    Ok(Some(urls)) => handle_urls(app.handle(), urls),
                    Ok(None) => {}
                    Err(e) => tracing::debug!(error = %e, "no deep link at startup"),
                }

                tauri::async_runtime::spawn(start(app.handle().clone(), data, starter, trigger));
                Ok(())
            }
        })
        .invoke_handler(crate::handlers::invoke_handler())
        .build(tauri::generate_context!())?;
    // The activity's onResume and onPause arrive as window events (on iOS: application active
    // and inactive).
    app.run(move |app, event| {
        if let RunEvent::WindowEvent {
            event: WindowEvent::Resumed,
            ..
        } = event
        {
            trigger.resume();
            #[cfg(target_os = "android")]
            tauri::async_runtime::spawn(crate::android::take_shares(app.clone()));
            #[cfg(not(target_os = "android"))]
            let _ = app;
        }
        if let RunEvent::WindowEvent {
            event: WindowEvent::Suspended,
            ..
        } = event
        {
            trigger.suspend();
        }
    });
    Ok(())
}

/// Starts the service under `data`, then the sync loop, then anything the platform held back.
async fn start(app: AppHandle, data: PathBuf, starter: ServiceStarter, trigger: Arc<SyncTrigger>) {
    let name = device_name(&app).await;
    let config = crate::inprocess::service_config(&data, name);
    let Some(service) = crate::inprocess::start(config, starter).await else {
        return;
    };
    tauri::async_runtime::spawn(crate::inprocess::sync_loop(service, trigger, SYNC_INTERVAL));
    #[cfg(target_os = "android")]
    crate::android::after_start(&app).await;
    #[cfg(target_os = "ios")]
    crate::ios::after_start(&app);
}

/// The name other devices see. Android reads the phone's settings; iOS uses its fallback (see
/// [`crate::inprocess::FALLBACK_DEVICE_NAME`]).
async fn device_name(app: &AppHandle) -> String {
    #[cfg(target_os = "android")]
    {
        crate::android::device_name(app).await
    }
    #[cfg(target_os = "ios")]
    {
        let _ = app;
        crate::ios::device_name()
    }
}

/// Routes every URL the system opened: `scrip://` links, and files opened in Scrip (iOS).
fn handle_urls(app: &AppHandle, urls: Vec<url::Url>) {
    for url in urls {
        if url.scheme() == "file" {
            #[cfg(target_os = "ios")]
            {
                let app = app.clone();
                tauri::async_runtime::spawn(async move { crate::ios::open_in(app, url).await });
            }
            #[cfg(target_os = "android")]
            tracing::info!("ignoring a file opened on Android");
            continue;
        }
        match deeplink::parse(url.as_str()) {
            Ok(Link::Pair { ticket }) => {
                if let Some(pending) = app.try_state::<PendingInvite>() {
                    pending.set(ticket.clone());
                }
                if let Err(e) = app.emit(deeplink::INVITE_EVENT, ticket) {
                    tracing::debug!(error = %e, "the window is not listening for the invite yet");
                }
            }
            Ok(Link::Drop { text }) => {
                let app = app.clone();
                tauri::async_runtime::spawn(async move { drop_text(app, text).await });
            }
            Ok(Link::Import) => {
                #[cfg(target_os = "ios")]
                {
                    let app = app.clone();
                    tauri::async_runtime::spawn(async move { crate::ios::import_inbox(app).await });
                }
                #[cfg(target_os = "android")]
                tracing::info!("scrip://import is for the iOS Inbox");
            }
            Err(e) => tracing::info!(link = %url, reason = e.message(), "ignored link"),
        }
    }
}

/// Adds text from a `scrip://drop` link, after the person confirms in a system dialog.
async fn drop_text(app: AppHandle, text: String) {
    let gate = app.state::<PromptGate>();
    let _guard = gate.lock().await;
    let Some(scrip) = app.try_state::<Scrip>() else {
        return;
    };
    let actions = share::plan(vec![SharedEntry::Text { text }], &app.config().identifier);
    let ask = |question: String| {
        crate::handlers::ask_native(&app, "Add to Scrip?", question, "Add", "Cancel")
    };
    if let Some(report) =
        share::confirm_and_route(&scrip, actions, Arc::new(share::NoStreams), ask).await
        && let Some(text) = report.summary()
    {
        say(&app, text).await;
    }
}

/// Says what happened where the platform has a quick way to (a toast on Android; a system
/// message on iOS, which has neither a toast nor a place the window can be seen from).
async fn say(app: &AppHandle, text: String) {
    #[cfg(target_os = "android")]
    crate::android::toast(app, text).await;
    #[cfg(target_os = "ios")]
    crate::ios::say(app, text).await;
}
