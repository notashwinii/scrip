//! Declares the app's commands so each must be granted to the window explicitly (see
//! `capabilities/default.json`); anything not granted cannot be invoked from the frontend.

fn main() {
    link_ios_plugin();
    let commands = &[
        "connect",
        "status",
        "devices",
        "feed",
        "add_text",
        "add_files",
        "pin",
        "burn",
        "pad",
        "set_pad",
        "sync",
        "set_spool",
        "remove_device",
        "dismiss_removal_conflict",
        "leave_mesh",
        "save_file",
        "invite",
        "join",
        "answer_pairing",
        "cancel_pairing",
        "take_invite",
        "check_invite",
        "copy_text",
        "open_link",
        "mobile_settings",
        "set_auto_copy_newest",
        "set_auto_add_copied",
    ];
    // Without Tauri's `custom-protocol` feature the window loads the development server with
    // the development CSP. That is fine for `cargo build` / `cargo test`, never for a release:
    // `pnpm --filter @scrip/app bundle` (tauri build) enables it and embeds the built window.
    println!("cargo::rerun-if-env-changed=PROFILE");
    if std::env::var("PROFILE").as_deref() == Ok("release") && tauri_build::is_dev() {
        println!(
            "cargo::error=a release build of scrip-app must embed its window: build it with \
             `pnpm --filter @scrip/app bundle` (or pass `--features tauri/custom-protocol` after \
             `pnpm --filter @scrip/app build`), not a plain `cargo build --release`"
        );
        return;
    }
    let attributes = tauri_build::Attributes::new()
        .app_manifest(tauri_build::AppManifest::new().commands(commands));
    if let Err(e) = tauri_build::try_build(attributes) {
        println!("cargo::error={e}");
    }
}

/// Builds the Swift half of the iOS plugin (`ios/Plugin`) and links it into this library, which
/// is how `ios::plugin`'s `init_plugin_scrip_native` gets a definition. A Swift package reaches
/// another one by path, so Tauri's Swift API (exported by the `tauri` crate) is copied next to
/// the package first; both are build output and stay out of git.
///
/// `link_apple_library` is Tauri's own way of building a Swift package for iOS (it is the code
/// behind every plugin's Swift half): it drops the `SDKROOT` the iOS build sets, which SwiftPM
/// would otherwise use for the package manifest as well.
fn link_ios_plugin() {
    #[cfg(target_os = "macos")]
    {
        if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("ios") {
            return;
        }
        let Ok(api) = std::env::var("DEP_TAURI_IOS_LIBRARY_PATH") else {
            println!("cargo::error=the `tauri` crate did not export its iOS Swift API path");
            return;
        };
        let package = std::path::Path::new("ios/Plugin");
        let api_copy = std::path::Path::new("ios").join(".tauri").join("tauri-api");
        println!("cargo::rerun-if-changed={}", package.display());
        println!("cargo::rerun-if-changed={api}");
        if let Err(e) = copy_tree(std::path::Path::new(&api), &api_copy) {
            println!("cargo::error=cannot copy the Tauri Swift API: {e}");
            return;
        }
        tauri_utils::build::link_apple_library("ScripPlugin", package);
    }
}

/// Copies the files of `from` into `to`, replacing what was there. A Swift package needs no
/// tests or build leftovers from the package it copies.
#[cfg(target_os = "macos")]
fn copy_tree(from: &std::path::Path, to: &std::path::Path) -> std::io::Result<()> {
    const SKIP: [&str; 3] = ["Tests", ".build", "Package.resolved"];
    let _ = std::fs::remove_dir_all(to);
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        if SKIP.contains(&entry.file_name().to_string_lossy().as_ref()) {
            continue;
        }
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}
