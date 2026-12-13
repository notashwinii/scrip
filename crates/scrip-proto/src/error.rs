//! Typed errors for every fallible protocol operation.

use thiserror::Error;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ProtoError {
    #[error("operating system random source unavailable")]
    Rng,
    #[error("payload of {len} bytes exceeds the {max}-byte limit")]
    TooLarge { len: usize, max: usize },
    #[error("envelope is malformed or truncated")]
    MalformedEnvelope,
    #[error("unsupported envelope version {0}")]
    UnsupportedVersion(u8),
    #[error("envelope authentication failed")]
    Decrypt,
    #[error("invalid Ed25519 public key or signature encoding")]
    InvalidKey,
    #[error("public key does not own this mailbox")]
    MailboxMismatch,
    #[error("request timestamp is outside the allowed replay window")]
    StaleTimestamp,
    #[error("request signature is invalid")]
    BadSignature,
    #[error("proof of work does not meet the required difficulty")]
    InsufficientWork,
    #[error("payload is for key epoch {found}, expected {expected}")]
    WrongEpoch { expected: u64, found: u64 },
    #[error("frame encoding failed: {0}")]
    Encode(String),
    #[error("frame decoding failed: {0}")]
    Decode(String),
}

pub type Result<T, E = ProtoError> = std::result::Result<T, E>;
