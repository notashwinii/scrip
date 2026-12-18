//! The supervisors that run the two directions of the desktop clipboard setting.
//!
//! `scripd` owns one of each. Both follow the per-device setting: the outgoing supervisor reads
//! the clipboard (watching `wl-paste` on Wayland, polling `xclip` on X11 or `pbpaste` on macOS)
//! so copies here become clips, and the incoming supervisor puts new clips from other devices on
//! the clipboard (`wl-copy`, `xclip` or `pbcopy`). They restart with backoff when a child exits,
//! and record why they cannot run (no session, no clipboard program) so `scrip clipboard` can say
//! so.
//!
//! Each arrival can also show a desktop notification (`notify-send` or `osascript`); that only
//! matters to the incoming direction, and the setting is read again for every clip.

use std::sync::Arc;
use std::time::Duration;

use crate::clipboard::{Source, run_source};
use crate::clipboard_incoming::{SystemWriter, run};
use crate::notify::SystemNotifier;
use crate::service::Service;

/// How soon to retry when the session cannot start a watcher at all.
const UNAVAILABLE_RETRY: Duration = Duration::from_secs(10);
/// A watcher that ran this long is considered healthy: its next restart starts at 1 s again.
const STABLE_RUN: Duration = Duration::from_secs(30);

impl Service {
    /// Runs the clipboard watcher for as long as the service lives. Toggling the setting takes
    /// effect here within a moment, without a restart.
    pub async fn clipboard_loop(self: Arc<Self>) {
        let mut wake = self.clipboard_wake.subscribe();
        let mut failures = 0u32;
        let mut logged_reason: Option<String> = None;
        loop {
            if !*wake.borrow() {
                if wake.changed().await.is_err() {
                    return;
                }
                continue;
            }
            let started = std::time::Instant::now();
            let mut source = match Source::spawn() {
                Ok(source) => {
                    logged_reason = None;
                    self.set_clipboard_runtime(true, None);
                    source
                }
                Err(e) => {
                    let reason = e.to_string();
                    if logged_reason.as_deref() != Some(reason.as_str()) {
                        tracing::info!(reason, "clipboard watching is unavailable");
                        logged_reason = Some(reason.clone());
                    }
                    self.set_clipboard_runtime(false, Some(reason));
                    if wait_or_changed(&mut wake, UNAVAILABLE_RETRY).await {
                        continue;
                    }
                    return;
                }
            };
            let stopped = {
                let watching = run_source(&self, &mut source);
                tokio::pin!(watching);
                loop {
                    tokio::select! {
                        result = &mut watching => break result,
                        changed = wake.changed() => {
                            if changed.is_err() {
                                return;
                            }
                            if !*wake.borrow() {
                                break Ok(());
                            }
                        }
                    }
                }
            };
            drop(source);
            if !*wake.borrow() {
                self.set_clipboard_runtime(false, None);
                continue;
            }
            match stopped {
                Ok(()) => self.set_clipboard_runtime(false, None),
                Err(e) => {
                    let reason = format!("{e}; retrying");
                    tracing::warn!(error = %e, "the clipboard watcher stopped");
                    self.set_clipboard_runtime(false, Some(reason));
                }
            }
            if started.elapsed() >= STABLE_RUN {
                failures = 0;
            }
            let wait = Duration::from_secs((1u64 << failures.min(5)).min(30));
            if !wait_or_changed(&mut wake, wait).await {
                return;
            }
            failures = failures.saturating_add(1);
        }
    }
}

impl Service {
    /// Runs the incoming direction for as long as the service lives: while the setting is on,
    /// new clips from other devices are put on the clipboard. Toggling the setting takes effect
    /// here within a moment, without a restart.
    pub async fn clipboard_incoming_loop(self: Arc<Self>) {
        let mut wake = self.clipboard_wake.subscribe();
        let mut logged_reason: Option<String> = None;
        loop {
            if !*wake.borrow() {
                if wake.changed().await.is_err() {
                    return;
                }
                continue;
            }
            let writer = match SystemWriter::detect() {
                Ok(writer) => {
                    logged_reason = None;
                    writer
                }
                Err(e) => {
                    let reason = e.to_string();
                    if logged_reason.as_deref() != Some(reason.as_str()) {
                        tracing::info!(
                            reason,
                            "putting clips from other devices on the clipboard is unavailable"
                        );
                        logged_reason = Some(reason);
                    }
                    if !wait_or_changed(&mut wake, UNAVAILABLE_RETRY).await {
                        return;
                    }
                    continue;
                }
            };
            // Only clips created from now on are written: enabling the setting (or scripd
            // starting at login) must not put old history on the clipboard.
            let started_at_ms = crate::now_ms();
            let notifier = SystemNotifier::detect();
            let running = run(&self, &writer, &notifier, started_at_ms);
            tokio::pin!(running);
            let stopped = loop {
                tokio::select! {
                    result = &mut running => break result,
                    changed = wake.changed() => {
                        if changed.is_err() || !*wake.borrow() {
                            break Ok(());
                        }
                    }
                }
            };
            if !*wake.borrow() {
                continue;
            }
            match stopped {
                Ok(()) => {}
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        "putting clips from other devices on the clipboard stopped"
                    );
                    if !wait_or_changed(&mut wake, UNAVAILABLE_RETRY).await {
                        return;
                    }
                }
            }
        }
    }
}

/// Waits for the timer or a setting change; `false` when the service is going away.
async fn wait_or_changed(wake: &mut tokio::sync::watch::Receiver<bool>, wait: Duration) -> bool {
    tokio::select! {
        () = tokio::time::sleep(wait) => true,
        changed = wake.changed() => changed.is_ok(),
    }
}
