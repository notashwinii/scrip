//! Core Tauri-free P2P + CRDT + SQLite engine for Scrip.

pub use scrip_proto::{SCRIP_PAIR_ALPN, SCRIP_SYNC_ALPN};

/// App-level reverse-DNS bundle identifier shared across iOS (`xtool`) and Android.
pub const APP_BUNDLE_ID: &str = "com.ashwini.scrip";
