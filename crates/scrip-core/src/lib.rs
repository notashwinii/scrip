//! Core Tauri-free P2P + CRDT + SQLite engine for Scrip.

pub mod blobs;
pub mod clipboard;
pub mod clipboard_incoming;
pub mod db;
pub mod doc;
pub mod engine;
pub mod error;
pub mod files;
pub mod guest;
pub mod ledger;
pub mod model;
pub mod net;
pub mod notify;
pub mod service;
pub mod spool;
pub mod url_clean;

pub use engine::{Engine, PAD_CHANGED, now_ms, reset_data_dir};
pub use error::{CoreError, Result};
pub use model::{BlobRef, Item, ItemContent, ItemKind, ItemMeta, ItemStatus, NewItem};
pub use scrip_proto::keys::random_bytes;
pub use scrip_proto::{SCRIP_PAIR_ALPN, SCRIP_SYNC_ALPN};
pub use url_clean::{CleanedUrl, clean_tracking_url};

/// App-level reverse-DNS bundle identifier shared across iOS (`xtool`) and Android.
pub const APP_BUNDLE_ID: &str = "com.ashwini.scrip";
