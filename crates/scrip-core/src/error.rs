//! Typed engine errors.

use thiserror::Error;

#[derive(Debug, Error)]
pub enum CoreError {
    #[error("CRDT operation failed: {0}")]
    Crdt(String),
    #[error("database error: {0}")]
    Db(#[from] rusqlite::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("item {0} not found")]
    ItemNotFound(String),
    #[error("inline text of {len} bytes exceeds the {max}-byte limit")]
    InlineTooLarge { len: usize, max: usize },
    #[error("invalid input: {0}")]
    Invalid(String),
    #[error(transparent)]
    Proto(#[from] scrip_proto::ProtoError),
    #[error("spool: {0}")]
    Spool(String),
    #[error("network error: {0}")]
    Net(String),
    #[error("blob store error: {0}")]
    Blob(String),
    #[error("peer {0} is not a member of this mesh")]
    NotAMember(String),
}

pub type Result<T, E = CoreError> = std::result::Result<T, E>;

pub(crate) fn crdt<E: std::fmt::Display>(e: E) -> CoreError {
    CoreError::Crdt(e.to_string())
}
