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
//! - **Clipboard on open:** phones only let an app read the clipboard while it is in the
//!   foreground, so there is no watcher. Two opt-in settings stand in: first, new text or an
//!   image on the clipboard is added as a clip ([`crate::autopaste`]); then the newest clip from
//!   another device is copied ([`crate::autocopy`]). Adding first means a copy made on the phone
//!   is authored here, which the copy step then skips (it never copies a clip this device wrote).
//!   A foreground opened by a `scrip://` link or an "Open in Scrip" document does not read the
//!   clipboard at all: the person came for that, not for what they copied before. Android skips
//!   a clip another app (or Android itself) marked sensitive, and both platforms mark Scrip's own
//!   writes sensitive or local-only, so they do not leak into other apps or other devices.
//! - **Links:** `scrip://pair/…`, `scrip://drop?payload=…` and `scrip://import` arrive through
//!   Tauri's deep-link plugin. A pair link only opens the join form: the person still confirms
//!   the six-digit code in a system dialog before anything joins.
//! - **Opened documents:** iOS hands files opened "in Scrip" to [`crate::ios`], which asks
//!   before adding them; so does the outbox "Send to Scrip" leaves behind ([`crate::outbox`]).
//! - Platform halves live in [`crate::android`] (share sheet, content URIs, the clipboard, the
//!   Quick Settings tile, toasts, device name) and [`crate::ios`] (the Swift clipboard plugin,
//!   opened files, Inbox and outbox import, opener, device name).

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use scrip_core::service::{NoPrompts, Request, Response, Service};
use tauri::{AppHandle, Emitter, Manager, RunEvent, WindowEvent};
use tauri_plugin_deep_link::DeepLinkExt;
use tokio::sync::Notify;

use crate::autocopy::{self, CopyChoice};
use crate::autopaste::{self, AddChoice, Captured};
use crate::backend::{Backend, ServiceHandle, ServiceStarter};
use crate::commands::Scrip;
use crate::deeplink::{self, Link, PendingInvite};
use crate::handlers::native_confirm;
use crate::inprocess::{SYNC_INTERVAL, SyncTrigger};
use crate::settings::SettingsStore;
use crate::share::{self, PromptGate, SharedEntry};

/// How long a resume waits for the sync round it started before looking at the feed anyway.
const AUTO_COPY_WAIT: Duration = Duration::from_secs(2);
/// Feed entries scanned for the newest clip, and for text that is already in the mesh (newest
/// wins regardless of list order).
const AUTO_COPY_SCAN: u32 = 50;
/// How long a clipboard read waits for the window to take input focus on Android.
#[cfg(target_os = "android")]
const FOCUS_WAIT: Duration = Duration::from_millis(1500);
/// The first pause between focus checks; it doubles up to [`FOCUS_STEP_MAX`].
#[cfg(target_os = "android")]
const FOCUS_STEP: Duration = Duration::from_millis(25);
#[cfg(target_os = "android")]
const FOCUS_STEP_MAX: Duration = Duration::from_millis(300);

/// Which foreground the clipboard was read for. The first start and every resume begin one; a
/// repeated resume (the system sometimes delivers the one that started the app twice) does not
/// make it read twice.
#[derive(Debug, Default)]
struct Foreground {
    generation: std::sync::atomic::AtomicU64,
    handled: std::sync::atomic::AtomicU64,
    /// The app was opened for a link or a document, not to look at what was copied: the next
    /// clipboard read is skipped.
    foreign: AtomicBool,
}

impl Foreground {
    /// Marks a new foreground.
    fn resume(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
    }

    /// Whether the current foreground has not been handled yet; marks it handled when it had
    /// not been.
    fn claim(&self) -> bool {
        let generation = self.generation.load(Ordering::SeqCst);
        self.handled.swap(generation, Ordering::SeqCst) != generation
    }

    /// Records that the app was opened by a `scrip://` link or an "Open in Scrip" document.
    fn note_foreign_entry(&self) {
        self.foreign.store(true, Ordering::SeqCst);
    }

    /// Whether the current foreground came from one of those, clearing the mark.
    fn take_foreign_entry(&self) -> bool {
        self.foreign.swap(false, Ordering::SeqCst)
    }
}

/// Whether the window has input focus. Android only lets the focused app read the clipboard, and
/// focus arrives after `Resumed`, so the first read waits for this.
#[cfg(target_os = "android")]
#[derive(Debug, Default)]
struct WindowFocus(std::sync::atomic::AtomicBool);

#[cfg(target_os = "android")]
impl WindowFocus {
    fn set(&self, focused: bool) {
        self.0.store(focused, std::sync::atomic::Ordering::Relaxed);
    }

    fn is_focused(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// Runs the app on a phone until the system ends it.
pub fn run() -> tauri::Result<()> {
    let trigger = Arc::new(SyncTrigger::new(true));
    let rounds = Arc::new(Notify::new());
    let wake = Arc::new(Notify::new());
    // The clipboard is not Tauri's plugin on a phone: each platform's own half reads and writes
    // it (text and images), because only it can honour the sensitivity flags and local-only
    // writes their stores require.
    let mut builder = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_deep_link::init())
        // The camera is opened only to scan an invite QR code on the join form; the window gets
        // no other barcode-scanner permission (see `capabilities/mobile.json`).
        .plugin(tauri_plugin_barcode_scanner::init());
    #[cfg(target_os = "android")]
    {
        builder = builder
            .plugin(tauri_plugin_fs::init())
            .plugin(crate::android::plugin());
    }
    #[cfg(target_os = "ios")]
    {
        builder = builder
            .plugin(tauri_plugin_opener::init())
            .plugin(crate::ios::plugin());
    }
    let app = builder
        .setup({
            let trigger = trigger.clone();
            let rounds = rounds.clone();
            let wake = wake.clone();
            move |app| {
                let data = app.path().app_data_dir()?;
                let (service, starter) = ServiceHandle::starting();
                // The service keeps its keys and database in `data`, so no path into it can be
                // added as a file, whatever the window asks for. The one exception is the
                // outbox "Send to Scrip" fills from outside the app (see `ios::outbox_in`).
                let scrip = {
                    let scrip = Scrip::new(Backend::InProcess(service))
                        .with_own_data_dirs([data.clone()])
                        .with_native_confirm(native_confirm(app.handle().clone()));
                    #[cfg(target_os = "ios")]
                    let scrip = scrip.with_handed_in_dirs([crate::ios::outbox_in(&data)]);
                    scrip
                };
                app.manage(scrip);
                app.manage(PromptGate::default());
                app.manage(PendingInvite::default());
                app.manage(crate::autopaste::Written::default());
                app.manage(Foreground::default());
                let settings = Arc::new(SettingsStore::open(&data));
                app.manage(settings.clone());
                #[cfg(target_os = "android")]
                {
                    app.manage(WindowFocus::default());
                    crate::android::setup(app)?;
                }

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

                tauri::async_runtime::spawn(start(
                    app.handle().clone(),
                    data,
                    starter,
                    trigger,
                    settings,
                    wake,
                    rounds,
                ));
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
            if let Some(foreground) = app.try_state::<Foreground>() {
                foreground.resume();
            }
            // A shortcut run opened the app for what it sent, not for the clipboard. Checked
            // before the clipboard step is woken, while the outbox still holds the entry.
            #[cfg(target_os = "ios")]
            if crate::ios::outbox_pending(app) {
                note_foreign_entry(app);
            }
            // A resume syncs at once; add what was copied, then copy the newest clip once that
            // round settles.
            wake.notify_one();
            #[cfg(target_os = "android")]
            tauri::async_runtime::spawn(crate::android::take_shares(app.clone()));
            #[cfg(target_os = "ios")]
            tauri::async_runtime::spawn(crate::ios::drain_outbox(app.clone()));
        }
        if let RunEvent::WindowEvent {
            event: WindowEvent::Suspended,
            ..
        } = event
        {
            trigger.suspend();
        }
        // Android only lets the app with input focus read the clipboard, and focus arrives after
        // `Resumed`, so the first read waits for it.
        #[cfg(target_os = "android")]
        if let RunEvent::WindowEvent {
            event: WindowEvent::Focused(focused),
            ..
        } = event
            && let Some(focus) = app.try_state::<WindowFocus>()
        {
            focus.set(focused);
        }
    });
    Ok(())
}

/// Starts the service under `data`, then the sync loop, then anything the platform held back.
#[allow(clippy::too_many_arguments)]
async fn start(
    app: AppHandle,
    data: PathBuf,
    starter: ServiceStarter,
    trigger: Arc<SyncTrigger>,
    settings: Arc<SettingsStore>,
    wake: Arc<Notify>,
    rounds: Arc<Notify>,
) {
    let name = device_name(&app).await;
    let config = crate::inprocess::service_config(&data, name);
    let Some(service) = crate::inprocess::start(config, starter).await else {
        return;
    };
    tauri::async_runtime::spawn(crate::inprocess::sync_loop(
        service.clone(),
        trigger.clone(),
        SYNC_INTERVAL,
        Some(rounds.clone()),
    ));
    tauri::async_runtime::spawn(on_open_loop(
        app.clone(),
        service,
        settings,
        trigger,
        rounds,
        wake.clone(),
    ));
    // First start counts as coming to the foreground.
    if let Some(foreground) = app.try_state::<Foreground>() {
        foreground.resume();
    }
    #[cfg(target_os = "ios")]
    if crate::ios::outbox_pending(&app) {
        note_foreign_entry(&app);
    }
    wake.notify_one();
    #[cfg(target_os = "android")]
    crate::android::after_start(&app).await;
    #[cfg(target_os = "ios")]
    {
        crate::ios::after_start(&app);
        tauri::async_runtime::spawn(crate::ios::drain_outbox(app.clone()));
    }
}

/// Runs the clipboard steps of a foreground (first start and every resume), on the settings the
/// person turned on. The clipboard is read first, then the newest clip is copied, so text copied
/// on the phone is added here and the copy step then skips it (a clip this device wrote is never
/// copied).
async fn on_open_loop(
    app: AppHandle,
    service: Arc<Service>,
    settings: Arc<SettingsStore>,
    trigger: Arc<SyncTrigger>,
    rounds: Arc<Notify>,
    wake: Arc<Notify>,
) {
    loop {
        wake.notified().await;
        if !trigger.is_foreground() {
            continue;
        }
        let copy_on = settings.auto_copy_newest();
        // Register for the round the resume started before the clipboard step, so a round that
        // settles while the clipboard is being read is not missed.
        let round = rounds.notified();
        tokio::pin!(round);
        if copy_on {
            let _ = round.as_mut().enable();
        }
        if settings.auto_add_copied()
            && let Err(e) = add_copied(&app, &service, &settings).await
        {
            tracing::debug!(error = %e, "adding the clipboard on open failed");
        }
        if !copy_on {
            continue;
        }
        tokio::select! {
            () = &mut round => {}
            () = tokio::time::sleep(AUTO_COPY_WAIT) => {}
        }
        // The app may have gone back to the background while the round ran.
        if !trigger.is_foreground() {
            continue;
        }
        if let Err(e) = copy_newest(&app, &service, &settings).await {
            tracing::debug!(error = %e, "copy on open failed");
        }
    }
}

/// Reads the clipboard once for `foreground` and adds new text or a new image as a clip, through
/// the same path the composer uses (so a lone link becomes a link). Nothing is read twice for one
/// foreground: Android occasionally delivers the resume that started the app twice, and on iOS
/// every read may show the system's paste prompt. A foreground that came from a link or an opened
/// document is not read at all.
async fn add_copied(
    app: &AppHandle,
    service: &Service,
    settings: &SettingsStore,
) -> Result<(), String> {
    let Some(foreground) = app.try_state::<Foreground>() else {
        return Ok(());
    };
    if !foreground.claim() {
        return Ok(());
    }
    if foreground.take_foreign_entry() {
        tracing::debug!("the app was opened for a link or a document, not for the clipboard");
        return Ok(());
    }
    #[cfg(target_os = "android")]
    if !wait_for_input_focus(app).await {
        // Read anyway: the window may be focused without the event reaching us, and a read that
        // is not allowed yet comes back empty or fails, which is skipped like anything else.
        tracing::debug!("no focus before reading the clipboard");
    }
    // A denied read (the system's paste prompt, refused) is as quiet as an empty clipboard; a
    // clip marked sensitive is not read at all on Android.
    let captured = read_clipboard(app).await;
    let mut prompts = NoPrompts;
    let feed = service
        .handle(
            Request::List {
                limit: AUTO_COPY_SCAN,
                query: None,
                kinds: None,
            },
            &mut prompts,
        )
        .await
        .map_err(|e| e.to_string())?;
    let Response::Items { items, .. } = feed else {
        return Ok(());
    };
    let written = app
        .try_state::<crate::autopaste::Written>()
        .map(|written| written.hashes())
        .unwrap_or_default();
    let last_written = settings.last_written_hash();
    let last_added = settings.last_auto_added();
    let Some(choice) = autopaste::decide(
        settings.auto_add_copied(),
        captured.as_ref(),
        &written,
        last_written.as_deref(),
        last_added.as_deref(),
        &items,
        scrip_core::now_ms(),
    ) else {
        return Ok(());
    };
    match choice {
        AddChoice::Text { text, hash } => {
            service
                .add_text_clip(text)
                .await
                .map_err(|e| e.to_string())?;
            settings.remember_auto_added(&hash)?;
        }
        AddChoice::Image { name, hash } => {
            let Some(Captured::Image { bytes, .. }) = captured else {
                return Ok(());
            };
            service
                .add_file_from_bytes(&name, bytes)
                .await
                .map_err(|e| e.to_string())?;
            settings.remember_auto_added(&hash)?;
        }
    }
    Ok(())
}

/// What the phone's clipboard holds, through its own native half.
async fn read_clipboard(app: &AppHandle) -> Option<Captured> {
    #[cfg(target_os = "android")]
    {
        crate::android::read_clipboard(app).await
    }
    #[cfg(target_os = "ios")]
    {
        crate::ios::read_clipboard(app).await
    }
}

/// Writes text to the clipboard so the phone treats it as sensitive (Android) and keeps it off
/// Universal Clipboard (iOS).
async fn write_clipboard_text(app: &AppHandle, text: String) -> Result<(), String> {
    #[cfg(target_os = "android")]
    {
        crate::android::write_text(app, text).await
    }
    #[cfg(target_os = "ios")]
    {
        crate::ios::write_text(app, text).await
    }
}

/// Writes image bytes to the clipboard the same way.
async fn write_clipboard_image(app: &AppHandle, mime: &str, bytes: &[u8]) -> Result<(), String> {
    #[cfg(target_os = "android")]
    {
        crate::android::write_image(app, mime, bytes).await
    }
    #[cfg(target_os = "ios")]
    {
        crate::ios::write_image(app, mime, bytes).await
    }
}

/// Waits until the window has input focus, or [`FOCUS_WAIT`] passes. Pauses double from
/// [`FOCUS_STEP`] up to [`FOCUS_STEP_MAX`], so focus that arrives at once costs one short wait.
#[cfg(target_os = "android")]
async fn wait_for_input_focus(app: &AppHandle) -> bool {
    let Some(focus) = app.try_state::<WindowFocus>() else {
        return true;
    };
    let start = tokio::time::Instant::now();
    let mut step = FOCUS_STEP;
    while !focus.is_focused() {
        let left = FOCUS_WAIT.saturating_sub(start.elapsed());
        if left.is_zero() {
            return false;
        }
        tokio::time::sleep(step.min(left)).await;
        step = (step * 2).min(FOCUS_STEP_MAX);
    }
    true
}

/// Reads the feed and copies the clip [`crate::autocopy::choose`] picks, remembering its id and
/// the content it wrote to the clipboard. Text goes in as text (a link without its tracking
/// parameters); an image goes in as its bytes, which must already be on this device.
async fn copy_newest(
    app: &AppHandle,
    service: &Service,
    settings: &SettingsStore,
) -> Result<(), String> {
    let mut prompts = NoPrompts;
    let status = service
        .handle(Request::Status, &mut prompts)
        .await
        .map_err(|e| e.to_string())?;
    let Response::Status(status) = status else {
        return Ok(());
    };
    let feed = service
        .handle(
            Request::List {
                limit: AUTO_COPY_SCAN,
                query: None,
                kinds: None,
            },
            &mut prompts,
        )
        .await
        .map_err(|e| e.to_string())?;
    let Response::Items { items, not_here } = feed else {
        return Ok(());
    };
    let last = settings.last_auto_copied();
    let Some(choice) = autocopy::choose(
        settings.auto_copy_newest(),
        &status.name,
        last.as_deref(),
        &items,
        &not_here,
    ) else {
        return Ok(());
    };
    match &choice {
        CopyChoice::Text { text, .. } => {
            write_clipboard_text(app, text.clone()).await?;
            // Remember the write before the id: a failed second save only copies this clip once
            // more, while a missed write would make the next open add Scrip's own copy as a new
            // clip.
            crate::handlers::note_written(app, text);
        }
        CopyChoice::Image { id, mime } => {
            let Some(scrip) = app.try_state::<Scrip>() else {
                return Ok(());
            };
            let bytes = scrip.read_image_bytes(id).await.map_err(|e| e.message)?;
            write_clipboard_image(app, mime, &bytes).await?;
            // The hash of the bytes, not of the file's name, is what the add-on-open setting
            // compares against.
            crate::handlers::note_written_bytes(app, &bytes);
        }
    }
    settings.remember_auto_copied(choice.id())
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

/// Routes every URL the system opened: `scrip://` links, and files opened in Scrip (iOS). Any of
/// these is why the app came to the foreground, so that foreground does not read the clipboard:
/// the person came for the link or the document, not for what they copied before.
fn handle_urls(app: &AppHandle, urls: Vec<url::Url>) {
    for url in urls {
        if url.scheme() == "file" {
            note_foreign_entry(app);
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
                note_foreign_entry(app);
                if let Some(pending) = app.try_state::<PendingInvite>() {
                    pending.set(ticket.clone());
                }
                if let Err(e) = app.emit(deeplink::INVITE_EVENT, ticket) {
                    tracing::debug!(error = %e, "the window is not listening for the invite yet");
                }
            }
            Ok(Link::Drop { text }) => {
                note_foreign_entry(app);
                let app = app.clone();
                tauri::async_runtime::spawn(async move { drop_text(app, text).await });
            }
            Ok(Link::Import) => {
                note_foreign_entry(app);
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

/// Marks the next clipboard read as one the person did not open the app for.
fn note_foreign_entry(app: &AppHandle) {
    if let Some(foreground) = app.try_state::<Foreground>() {
        foreground.note_foreign_entry();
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
