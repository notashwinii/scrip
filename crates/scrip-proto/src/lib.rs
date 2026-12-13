//! Wire protocol for Scrip: ALPNs, key hierarchy, spool envelopes and signed spool payloads,
//! self-certifying spool auth, proof of work, guest rooms (keys, links and cards), sync/pair
//! frames, and pairing tickets. Pure logic, no I/O.

pub mod envelope;
pub mod error;
pub mod frames;
pub mod guest;
pub mod keys;
pub mod names;
pub mod pow;
pub mod spool_auth;
pub mod spool_payload;
pub mod ticket;

pub use error::{ProtoError, Result};
pub use guest::{GuestRoomKey, GuestRoomKeys};
pub use keys::{EnvelopeKey, MailboxCredentials, MailboxId, MeshSecret, SpoolKeys};

/// Persistent bi-directional QUIC ALPN for Loro VersionVector sync and live deltas.
pub const SCRIP_SYNC_ALPN: &[u8] = b"/scrip/sync/1";

/// One-time QR pairing handshake ALPN.
pub const SCRIP_PAIR_ALPN: &[u8] = b"/scrip/pair/1";
