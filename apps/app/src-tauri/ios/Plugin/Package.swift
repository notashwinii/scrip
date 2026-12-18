// swift-tools-version:5.3
// The Swift half of Scrip's iOS native side (the Rust half is `src/ios.rs`).
//
// `build.rs` builds this package for the iOS target and links it into the app's Rust library,
// which is how the Rust `ios::plugin` finds `init_plugin_scrip_native`. The Tauri Swift API it
// imports is copied next to this package at build time (`ios/.tauri/tauri-api`), the same way a
// Tauri plugin crate reaches it, so nothing generated here is committed.
//
// The tools version matches Tauri's own Swift packages (5.3): SwiftPM builds this package for iOS
// while it compiles the manifest for the host, and `link_apple_library` in `build.rs` is what
// gives it the right environment. Tools 5.3 has no `.v15` case for iOS, hence the string below.

import PackageDescription

let package = Package(
  name: "ScripPlugin",
  platforms: [
    .macOS(.v10_13),
    // The app runs on iOS 15 and later; tools 5.3 has no `v15` case.
    .iOS("15.0"),
  ],
  products: [
    .library(name: "ScripPlugin", type: .static, targets: ["ScripPlugin"])
  ],
  dependencies: [
    .package(name: "Tauri", path: "../.tauri/tauri-api")
  ],
  targets: [
    .target(
      name: "ScripPlugin",
      dependencies: [.byName(name: "Tauri")],
      path: "Sources"
    )
  ]
)
