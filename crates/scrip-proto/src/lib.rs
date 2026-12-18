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

/// Persistent bi-directional QUIC ALPN for Loro VersionVector sync, burns and live deltas.
/// Bumped to 4 when membership became a ledger of signed admissions and member-set-committed,
/// hash-chained removal records (see [`frames::SyncFrame`], [`admission`] and [`removal`]).
pub const SCRIP_SYNC_ALPN: &[u8] = b"/scrip/sync/4";

/// Earlier sync ALPNs, newest first. Still dialled, never served: a peer that answers one is an
/// older build, and the new side says so instead of waiting for a handshake that cannot happen.
pub const OLDER_SYNC_ALPNS: [&[u8]; 3] = [b"/scrip/sync/3", b"/scrip/sync/2", b"/scrip/sync/1"];

/// One-time QR pairing handshake ALPN. Bumped to 5 when the acceptance started carrying the
/// inviter's ledger checkpoint and signed admission and removal records (see
/// [`frames::PairFrame`]).
pub const SCRIP_PAIR_ALPN: &[u8] = b"/scrip/pair/5";

/// The first pairing ALPN (an older build that is still dialled to say so).
pub const SCRIP_PAIR_ALPN_V1: &[u8] = b"/scrip/pair/1";

/// Earlier pairing ALPNs, newest first. Still dialled, never served (see [`OLDER_SYNC_ALPNS`]).
pub const OLDER_PAIR_ALPNS: [&[u8]; 4] = [
    b"/scrip/pair/4",
    b"/scrip/pair/3",
    b"/scrip/pair/2",
    SCRIP_PAIR_ALPN_V1,
];
