//! The Scrip app's native side.
//!
//! - [`commands::Scrip`]: every operation the frontend can ask for, written once against a
//!   [`backend::Backend`]: the local `scripd` over its socket on Linux desktop (the daemon stays
//!   the single owner of the data), or an in-process service on Android and iOS, where no daemon
//!   exists.
//! - [`handlers`]: the Tauri commands, shared by every shell.
//! - [`deeplink`]: `scrip://` links opened from outside, parsed without touching a platform.
//! - [`pairing`]: carries the invite and the six-digit code out to the person and their answer
//!   back.
//! - [`share`]: what other apps share into Scrip, checked and added.
//! - [`outbox`]: what "Send to Scrip" (an App Intent) leaves for the app to confirm and add.
//! - [`inprocess`]: configuring, starting and syncing a service owned by the app.
//! - [`settings`]: settings that belong to this device only (never synced).
//! - [`autocopy`]: choosing the clip to copy when a phone opens the app.
//! - [`autopaste`]: deciding what a phone adds from its clipboard when the app opens.
//! - [`clipboard_image`]: one clipboard image, checked and moved between a phone's native half
//!   and this process.
//! - Desktop only: `daemon` starts `scripd` when nothing answers on the socket; `desktop` is
//!   the window and tray.
//! - Mobile only: `mobile` is the shared Android/iOS shell; `android` adds the Kotlin plugin
//!   (share inbox, content URIs, the clipboard, the Quick Settings tile, toasts); `ios` adds the
//!   Swift clipboard plugin, documents opened in place and outbox import.

pub mod backend;
pub mod clipboard_image;
pub mod commands;
#[cfg(desktop)]
pub mod daemon;
pub mod deeplink;
pub mod error;
pub mod inprocess;
pub mod outbox;
pub mod pairing;
pub mod settings;
pub mod share;
pub mod view;

pub mod autocopy;
pub mod autopaste;

#[cfg(target_os = "android")]
mod android;
#[cfg(desktop)]
mod desktop;
#[cfg(any(desktop, mobile))]
mod handlers;
#[cfg(target_os = "ios")]
mod ios;
#[cfg(mobile)]
mod mobile;

/// The app's entry point on the desktop and on phones.
#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    #[cfg(desktop)]
    let result = desktop::run();
    #[cfg(mobile)]
    let result = mobile::run();
    #[cfg(not(any(desktop, mobile)))]
    let result: tauri::Result<()> = Err(tauri::Error::Io(std::io::Error::other(
        "Scrip does not run on this platform yet",
    )));
    if let Err(e) = result {
        eprintln!("scrip-app: {e}");
        std::process::exit(1);
    }
}
