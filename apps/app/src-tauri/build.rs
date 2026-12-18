//! Declares the app's commands so each must be granted to the window explicitly (see
//! `capabilities/default.json`); anything not granted cannot be invoked from the frontend.

fn main() {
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
