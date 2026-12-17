//! Running the core inside the app, where no `scripd` exists (Android and iOS): how the service
//! is configured, started without blocking the window, and kept in sync while the app is in
//! use.
//!
//! Nothing here touches the platform, so it all runs (and is tested) on any host; the mobile
//! shell in `crate::mobile` only feeds it the app's data directory, the device's name and the
//! app's foreground and background transitions.

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use scrip_core::service::{Service, ServiceConfig};
use tokio::sync::{Notify, watch};

use crate::backend::ServiceStarter;

/// The service's directory inside the app's private data directory. Tauri resolves the app's
/// data directory to Application Support on both phones.
pub const DATA_SUBDIR: &str = "scrip";
/// The device's name when the system offers none.
#[cfg(target_os = "android")]
pub const FALLBACK_DEVICE_NAME: &str = "Android phone";
/// On iOS, `UIDevice.name` needs an entitlement that newer iOS versions do not grant to free
/// Apple IDs, so the app starts with the model every phone reports. A future setting can
/// override it.
#[cfg(target_os = "ios")]
pub const FALLBACK_DEVICE_NAME: &str = "iPhone";
/// The fallback used by tests and any other build of this module.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub const FALLBACK_DEVICE_NAME: &str = "Scrip device";
/// Longest device name passed on (the core trims names to this many bytes too).
const MAX_NAME: usize = scrip_core::doc::MAX_DEVICE_NAME;
/// Background sync interval while the app is in the foreground (as `scripd`'s default).
pub const SYNC_INTERVAL: Duration = Duration::from_secs(60);
/// After a local change, wait this long for more before syncing.
pub const DEBOUNCE: Duration = Duration::from_millis(500);

/// The service configuration on a phone: data in `app_data/scrip` (Application Support on iOS),
/// relays and address lookup on (phones move between networks, so direct addresses alone rarely
/// suffice), listening on any free port.
pub fn service_config(app_data: &Path, device_name: String) -> ServiceConfig {
    ServiceConfig {
        data_dir: app_data.join(DATA_SUBDIR),
        device_name,
        offline: false,
        bind: SocketAddr::from(([0, 0, 0, 0], 0)),
    }
}

/// The name this device shows other devices: the name the person gave the phone in its
/// settings, else its maker and model ("Google Pixel 8"), else the platform's fallback.
/// Control characters are dropped and the result is cut to the core's limit on a character
/// boundary.
pub fn device_name(
    user_set: Option<&str>,
    manufacturer: Option<&str>,
    model: Option<&str>,
) -> String {
    device_name_with_fallback(user_set, manufacturer, model, FALLBACK_DEVICE_NAME)
}

/// [`device_name`] with an explicit fallback, for platforms (iOS) that have no name to read
/// without an entitlement, and for tests.
pub fn device_name_with_fallback(
    user_set: Option<&str>,
    manufacturer: Option<&str>,
    model: Option<&str>,
    fallback: &str,
) -> String {
    let clean = |s: Option<&str>| -> Option<String> {
        let s: String = s?.chars().filter(|c| !c.is_control()).collect();
        let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
        (!s.is_empty()).then_some(s)
    };
    let name = clean(user_set).or_else(|| {
        let model = clean(model);
        match (clean(manufacturer), model) {
            // Models often repeat the maker ("Google" + "Pixel 8" vs "samsung" + "SM-G991B").
            (Some(maker), Some(model))
                if model.to_lowercase().starts_with(&maker.to_lowercase()) =>
            {
                Some(model)
            }
            (Some(maker), Some(model)) => Some(format!("{} {model}", capitalized(&maker))),
            (None, model) => model,
            (Some(maker), None) => Some(capitalized(&maker)),
        }
    });
    let name = name.unwrap_or_else(|| fallback.to_owned());
    let mut cut = name.len().min(MAX_NAME);
    while !name.is_char_boundary(cut) {
        cut -= 1;
    }
    name[..cut].trim_end().to_owned()
}

fn capitalized(word: &str) -> String {
    let mut chars = word.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// Starts the service and hands it to the [`ServiceHandle`] behind `starter`, whose requests
/// have been waiting for it (the window is up long before the service, so this runs in a task
/// of its own). Returns the service, or `None` if it could not start; the handle then reports
/// why.
pub async fn start(config: ServiceConfig, starter: ServiceStarter) -> Option<Arc<Service>> {
    match Service::start(config).await {
        Ok(service) => {
            let service = Arc::new(service);
            starter.finish(Ok(service.clone()));
            Some(service)
        }
        Err(e) => {
            tracing::error!(error = %e, "the service did not start");
            starter.finish(Err(e.to_string()));
            None
        }
    }
}

/// When to sync: on a timer and soon after local changes while the app is in the foreground,
/// at once when it comes back to the foreground, and not at all while it is in the background
/// (Android freezes background apps anyway; this keeps the radio quiet until then).
pub struct SyncTrigger {
    foreground: watch::Sender<bool>,
    kick: Notify,
}

impl SyncTrigger {
    pub fn new(foreground: bool) -> Self {
        Self {
            foreground: watch::Sender::new(foreground),
            kick: Notify::new(),
        }
    }

    /// The app came to the foreground: sync now and resume the timer.
    pub fn resume(&self) {
        self.foreground
            .send_if_modified(|fg| !std::mem::replace(fg, true));
        // One sync for coming back, whether the loop is waiting or busy with a round (a kick
        // is remembered until the loop next waits, and several count once).
        self.kick.notify_one();
    }

    /// The app went to the background: stop syncing on the timer.
    pub fn suspend(&self) {
        self.foreground
            .send_if_modified(|fg| std::mem::replace(fg, false));
    }

    /// Ask for a sync now (if in the foreground).
    pub fn kick(&self) {
        self.kick.notify_one();
    }

    pub fn is_foreground(&self) -> bool {
        *self.foreground.borrow()
    }

    /// Waits until the next sync is due: `interval` has passed, `changed` was signalled (plus
    /// [`DEBOUNCE`]), a sync was asked for, or the app came back to the foreground. Never
    /// returns while the app is in the background.
    pub async fn next(&self, interval: Duration, changed: &Notify) {
        let mut foreground = self.foreground.subscribe();
        loop {
            if !*foreground.borrow_and_update() {
                // `resume` also kicks, so the wait below returns at once once back. A closed
                // channel cannot happen while `self` lives; if it did, fall through.
                let _ = foreground.wait_for(|fg| *fg).await;
                continue;
            }
            tokio::select! {
                // A pending kick (coming back, or asked for) wins over waiting for more changes.
                biased;
                () = self.kick.notified() => return,
                () = tokio::time::sleep(interval) => return,
                () = changed.notified() => {
                    tokio::time::sleep(DEBOUNCE).await;
                    return;
                }
                // Went to the background meanwhile: wait for the foreground again.
                _ = foreground.changed() => {}
            }
        }
    }
}

/// Syncs with every device (and the mesh's spool) when `trigger` says so, after housekeeping,
/// until the task is dropped. The first round runs at once. `rounds` is signalled after every
/// attempt, so work that waits for fresh data (copy-on-open) can continue as soon as it lands.
pub async fn sync_loop(
    service: Arc<Service>,
    trigger: Arc<SyncTrigger>,
    interval: Duration,
    rounds: Option<Arc<Notify>>,
) {
    let changed = service.changed();
    let mut first = true;
    loop {
        if !std::mem::take(&mut first) {
            trigger.next(interval, &changed).await;
        }
        if let Err(e) = service.maintain().await {
            tracing::warn!(error = %e, "housekeeping failed");
        }
        if !service.is_paired().await.unwrap_or(false) {
            continue;
        }
        let result = service.sync_round().await;
        if let Some(rounds) = &rounds {
            rounds.notify_waiters();
        }
        match result {
            Ok((results, spool)) => {
                let reached = results.iter().filter(|r| r.error.is_none()).count();
                tracing::debug!(reached, devices = results.len(), "background sync");
                if let Some(error) = spool.and_then(|s| s.error) {
                    tracing::warn!(%error, "spool round failed");
                }
            }
            Err(e) => tracing::warn!(error = %e, "background sync failed"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phones_keep_their_data_in_the_app_directory_and_go_online() {
        let config = service_config(
            Path::new("/data/user/0/com.ashwini.scrip"),
            "Pixel 8".into(),
        );
        assert_eq!(
            config.data_dir,
            Path::new("/data/user/0/com.ashwini.scrip/scrip")
        );
        assert_eq!(config.device_name, "Pixel 8");
        assert!(!config.offline);
        assert!(config.bind.ip().is_unspecified());
        assert_eq!(config.bind.port(), 0);
    }

    #[test]
    fn ios_keeps_its_data_in_application_support() {
        let support = Path::new(
            "/var/mobile/Containers/Data/Application/ABC/Library/Application Support/com.ashwini.scrip",
        );
        let config = service_config(
            support,
            device_name_with_fallback(None, None, None, "iPhone"),
        );
        assert_eq!(
            config.data_dir,
            support.join("scrip"),
            "the app's data directory is Application Support on iOS"
        );
        assert_eq!(config.device_name, "iPhone");
        assert!(!config.offline);
        assert!(config.bind.ip().is_unspecified());
        assert_eq!(config.bind.port(), 0);
    }

    #[test]
    fn each_phone_platform_names_itself_when_the_system_does_not() {
        assert_eq!(
            device_name_with_fallback(None, None, None, "Android phone"),
            "Android phone"
        );
        assert_eq!(
            device_name_with_fallback(None, None, None, "iPhone"),
            "iPhone"
        );
        assert_eq!(
            device_name_with_fallback(Some("Ash's iPhone"), None, None, "iPhone"),
            "Ash's iPhone"
        );
    }

    #[test]
    fn device_names_prefer_the_persons_choice() {
        assert_eq!(
            device_name(Some("  Ash's   phone "), Some("Google"), Some("Pixel 8")),
            "Ash's phone"
        );
        assert_eq!(
            device_name(None, Some("Google"), Some("Pixel 8")),
            "Google Pixel 8"
        );
        assert_eq!(
            device_name(Some(""), Some("samsung"), Some("SM-G991B")),
            "Samsung SM-G991B"
        );
        assert_eq!(
            device_name(None, Some("OnePlus"), Some("OnePlus 12")),
            "OnePlus 12"
        );
        assert_eq!(
            device_name(None, Some("motorola"), Some("Motorola edge")),
            "Motorola edge"
        );
        assert_eq!(device_name(None, None, Some("Pixel 8")), "Pixel 8");
        assert_eq!(device_name(None, Some("Fairphone"), None), "Fairphone");
        assert_eq!(device_name(None, None, None), FALLBACK_DEVICE_NAME);
        assert_eq!(device_name(Some("\u{1b}[2J\n "), None, None), "[2J");
        assert_eq!(
            device_name(Some("\u{7}\t"), None, Some(" ")),
            FALLBACK_DEVICE_NAME
        );
    }

    #[test]
    fn device_names_are_cut_on_a_character_boundary() {
        let long = "é".repeat(100);
        let name = device_name(Some(&long), None, None);
        assert!(name.len() <= MAX_NAME);
        assert!(name.chars().all(|c| c == 'é'));
    }

    #[tokio::test(start_paused = true)]
    async fn the_timer_fires_only_in_the_foreground() {
        let trigger = Arc::new(SyncTrigger::new(true));
        let changed = Arc::new(Notify::new());
        let waiting = tokio::spawn({
            let (trigger, changed) = (trigger.clone(), changed.clone());
            async move { trigger.next(SYNC_INTERVAL, &changed).await }
        });
        tokio::time::sleep(SYNC_INTERVAL + Duration::from_millis(1)).await;
        assert!(waiting.await.is_ok());

        trigger.suspend();
        assert!(!trigger.is_foreground());
        let waiting = tokio::spawn({
            let (trigger, changed) = (trigger.clone(), changed.clone());
            async move { trigger.next(SYNC_INTERVAL, &changed).await }
        });
        tokio::time::sleep(SYNC_INTERVAL * 10).await;
        changed.notify_one();
        trigger.kick();
        tokio::time::sleep(SYNC_INTERVAL).await;
        assert!(!waiting.is_finished(), "synced in the background");

        // Back in the foreground: sync at once.
        trigger.resume();
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert!(waiting.is_finished());
    }

    #[tokio::test(start_paused = true)]
    async fn changes_and_kicks_sync_early() {
        let trigger = Arc::new(SyncTrigger::new(true));
        let changed = Arc::new(Notify::new());
        let waiting = tokio::spawn({
            let (trigger, changed) = (trigger.clone(), changed.clone());
            async move { trigger.next(SYNC_INTERVAL, &changed).await }
        });
        tokio::time::sleep(Duration::from_millis(1)).await;
        changed.notify_one();
        tokio::time::sleep(DEBOUNCE / 2).await;
        assert!(!waiting.is_finished(), "did not wait for more changes");
        tokio::time::sleep(DEBOUNCE).await;
        assert!(waiting.is_finished());

        let waiting = tokio::spawn({
            let (trigger, changed) = (trigger.clone(), changed.clone());
            async move { trigger.next(SYNC_INTERVAL, &changed).await }
        });
        tokio::time::sleep(Duration::from_millis(1)).await;
        trigger.kick();
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert!(waiting.is_finished());
    }

    #[tokio::test(start_paused = true)]
    async fn coming_back_during_a_round_syncs_once_more() {
        let trigger = Arc::new(SyncTrigger::new(true));
        let changed = Arc::new(Notify::new());
        // Leave and come back while the loop is busy (not waiting in `next`).
        trigger.suspend();
        trigger.resume();
        trigger.resume();
        let next = |trigger: Arc<SyncTrigger>, changed: Arc<Notify>| {
            tokio::spawn(async move { trigger.next(SYNC_INTERVAL, &changed).await })
        };
        let waiting = next(trigger.clone(), changed.clone());
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert!(waiting.is_finished(), "the resume was lost");
        // Only once: the next wait runs the full interval.
        let waiting = next(trigger.clone(), changed.clone());
        tokio::time::sleep(SYNC_INTERVAL / 2).await;
        assert!(!waiting.is_finished(), "synced twice for one resume");
    }

    #[tokio::test(start_paused = true)]
    async fn going_to_the_background_mid_wait_pauses_the_timer() {
        let trigger = Arc::new(SyncTrigger::new(true));
        let changed = Arc::new(Notify::new());
        let waiting = tokio::spawn({
            let (trigger, changed) = (trigger.clone(), changed.clone());
            async move { trigger.next(SYNC_INTERVAL, &changed).await }
        });
        tokio::time::sleep(SYNC_INTERVAL / 2).await;
        trigger.suspend();
        tokio::time::sleep(SYNC_INTERVAL * 3).await;
        assert!(!waiting.is_finished());
        trigger.resume();
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert!(waiting.is_finished());
    }
}
