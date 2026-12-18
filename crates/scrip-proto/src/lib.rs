//! Wire protocol for Scrip: ALPNs, key hierarchy, spool envelopes and signed spool payloads,
//! self-certifying spool auth, proof of work, guest rooms (keys, links and cards), sync/pair
//! frames, and pairing tickets. Pure logic, no I/O.

pub mod admission;
pub mod envelope;
pub mod error;
pub mod frames;
pub mod guest;
pub mod keys;
pub mod names;
pub mod pow;
pub mod removal;
pub mod spool_auth;
pub mod spool_payload;
pub mod ticket;

pub use admission::AdmissionRecord;
pub use error::{ProtoError, Result};
pub use guest::{GuestRoomKey, GuestRoomKeys};
pub use keys::{EnvelopeKey, MailboxCredentials, MailboxId, MeshSecret, SpoolKeys};
pub use removal::RemovalRecord;

/// Persistent bi-directional QUIC ALPN for Loro VersionVector sync and live deltas.
pub const SCRIP_SYNC_ALPN: &[u8] = b"/scrip/sync/1";

/// One-time QR pairing handshake ALPN. Bumped to 2 when both devices started showing the
/// six-digit code at the same time (see [`frames::PairFrame`]).
pub const SCRIP_PAIR_ALPN: &[u8] = b"/scrip/pair/2";

/// The first pairing ALPN. Still dialled, never served: a peer that answers here is an older
/// build, and the new side says so instead of waiting for a handshake that cannot happen.
pub const SCRIP_PAIR_ALPN_V1: &[u8] = b"/scrip/pair/1";
