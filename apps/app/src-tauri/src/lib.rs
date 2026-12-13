//! The Scrip app's native side.
//!
//! - [`commands::Scrip`]: every operation the frontend can ask for, written once against a
//!   [`backend::Backend`]: the local `scripd` over its socket on Linux desktop (the daemon stays
//!   the single owner of the data), or an in-process service where no daemon exists (mobile).
//! - [`pairing`]: carries the invite and the six-digit code out to the person and their answer
//!   back.
//! - [`daemon`]: starts `scripd` when nothing answers on the socket.
//! - [`desktop`]: the Tauri window, tray and command handlers.

pub mod backend;
pub mod commands;
pub mod daemon;
pub mod desktop;
pub mod error;
pub mod pairing;
pub mod view;

/// The app's entry point (also the mobile entry point once mobile builds exist).
#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    if let Err(e) = desktop::run() {
        eprintln!("scrip-app: {e}");
        std::process::exit(1);
    }
}
