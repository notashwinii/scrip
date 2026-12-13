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
        "save_file",
        "invite",
        "join",
        "answer_pairing",
        "cancel_pairing",
        "copy_text",
        "open_link",
    ];
    let attributes = tauri_build::Attributes::new()
        .app_manifest(tauri_build::AppManifest::new().commands(commands));
    if let Err(e) = tauri_build::try_build(attributes) {
        println!("cargo::error={e}");
    }
}
