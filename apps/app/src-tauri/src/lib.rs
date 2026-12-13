//! The Scrip app's native side.
//!
//! - [`commands::Scrip`]: every operation the frontend can ask for, written once against a
//!   [`backend::Backend`]: the local `scripd` over its socket on Linux desktop (the daemon stays
//!   the single owner of the data), or an in-process service on Android, where no daemon exists.
//! - [`handlers`]: the Tauri commands, shared by both shells.
//! - [`pairing`]: carries the invite and the six-digit code out to the person and their answer
//!   back.
//! - [`share`]: what other apps share into Scrip, checked and added.
//! - [`inprocess`]: configuring, starting and syncing a service owned by the app.
//! - Desktop only: `daemon` starts `scripd` when nothing answers on the socket; `desktop` is
//!   the window and tray.
//! - Android only: `android` is the in-process shell (service lifecycle, share sheet, files).

pub mod backend;
pub mod commands;
#[cfg(desktop)]
pub mod daemon;
pub mod error;
pub mod inprocess;
pub mod pairing;
pub mod share;
pub mod view;

#[cfg(target_os = "android")]
mod android;
#[cfg(desktop)]
mod desktop;
#[cfg(any(desktop, target_os = "android"))]
mod handlers;

/// The app's entry point on the desktop and on Android.
#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    #[cfg(desktop)]
    let result = desktop::run();
    #[cfg(target_os = "android")]
    let result = android::run();
    #[cfg(not(any(desktop, target_os = "android")))]
    let result: tauri::Result<()> = Err(tauri::Error::Io(std::io::Error::other(
        "Scrip does not run on this platform yet",
    )));
    if let Err(e) = result {
        eprintln!("scrip-app: {e}");
        std::process::exit(1);
    }
}
