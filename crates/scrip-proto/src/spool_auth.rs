//! Stateless, self-certifying request authentication for the Blind Spool (spec §5.3).
//!
//! The signer proves it owns `mailbox_id` because `mailbox_id == derive(pubkey)`, and the
//! signature binds method, mailbox, body hash, and timestamp so captured requests cannot be
//! redirected or replayed outside a ±120 s window.

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};

use crate::keys::MailboxId;
use crate::{ProtoError, Result};

pub const HEADER_PUBKEY: &str = "x-scrip-pubkey";
pub const HEADER_TIMESTAMP: &str = "x-scrip-timestamp";
pub const HEADER_SIGNATURE: &str = "x-scrip-sig";
pub const REPLAY_WINDOW_SECS: u64 = 120;

const SIGNING_DOMAIN: &[u8] = b"scrip-spool-auth-v1";

/// HTTP verb covered by a spool signature.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpoolMethod {
    Put,
    List,
    Get,
    Delete,
}

impl SpoolMethod {
    const fn tag(self) -> &'static [u8] {
        match self {
            Self::Put => b"PUT",
            Self::List => b"LIST",
            Self::Get => b"GET",
            Self::Delete => b"DELETE",
        }
    }
}

/// Values a client attaches as `x-scrip-*` headers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpoolAuth {
    pub pubkey: [u8; 32],
    pub timestamp_secs: u64,
    pub signature: [u8; 64],
}

impl SpoolAuth {
    pub fn pubkey_hex(&self) -> String {
        hex::encode(self.pubkey)
    }

    pub fn signature_hex(&self) -> String {
        hex::encode(self.signature)
    }

    /// Parses the three header values (hex pubkey, decimal timestamp, hex signature).
    pub fn from_headers(pubkey: &str, timestamp: &str, signature: &str) -> Result<Self> {
        let mut pk = [0u8; 32];
        hex::decode_to_slice(pubkey, &mut pk).map_err(|_| ProtoError::InvalidKey)?;
        let mut sig = [0u8; 64];
        hex::decode_to_slice(signature, &mut sig).map_err(|_| ProtoError::InvalidKey)?;
        let timestamp_secs = timestamp.parse().map_err(|_| ProtoError::StaleTimestamp)?;
        Ok(Self {
            pubkey: pk,
            timestamp_secs,
            signature: sig,
        })
    }
}

/// `subject` is the body's BLAKE3 hash for `PUT`, the target envelope id for `GET`/`DELETE`,
/// and all-zero for `LIST`.
fn signing_message(
    method: SpoolMethod,
    mailbox: &MailboxId,
    subject: &[u8; 32],
    ts: u64,
) -> Vec<u8> {
    let tag = method.tag();
    let mut msg = Vec::with_capacity(SIGNING_DOMAIN.len() + tag.len() + 2 + 64 + 8);
    msg.extend_from_slice(SIGNING_DOMAIN);
    msg.push(0);
    msg.extend_from_slice(tag);
    msg.push(0);
    msg.extend_from_slice(&mailbox.0);
    msg.extend_from_slice(subject);
    msg.extend_from_slice(&ts.to_be_bytes());
    msg
}

pub fn sign_request(
    key: &SigningKey,
    method: SpoolMethod,
    subject: &[u8; 32],
    timestamp_secs: u64,
) -> SpoolAuth {
    let pubkey = key.verifying_key().to_bytes();
    let mailbox = MailboxId::from_pubkey(&pubkey);
    let signature = key.sign(&signing_message(method, &mailbox, subject, timestamp_secs));
    SpoolAuth {
        pubkey,
        timestamp_secs,
        signature: signature.to_bytes(),
    }
}

/// Verifies ownership, freshness, and signature. `now_secs` is injected for testability.
pub fn verify_request(
    auth: &SpoolAuth,
    method: SpoolMethod,
    mailbox: &MailboxId,
    subject: &[u8; 32],
    now_secs: u64,
) -> Result<()> {
    if MailboxId::from_pubkey(&auth.pubkey) != *mailbox {
        return Err(ProtoError::MailboxMismatch);
    }
    if now_secs.abs_diff(auth.timestamp_secs) > REPLAY_WINDOW_SECS {
        return Err(ProtoError::StaleTimestamp);
    }
    let key = VerifyingKey::from_bytes(&auth.pubkey).map_err(|_| ProtoError::InvalidKey)?;
    let sig = Signature::from_bytes(&auth.signature);
    key.verify_strict(
        &signing_message(method, mailbox, subject, auth.timestamp_secs),
        &sig,
    )
    .map_err(|_| ProtoError::BadSignature)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys::MeshSecret;

    const NOW: u64 = 1_800_000_000;

    fn setup() -> (SigningKey, MailboxId, [u8; 32]) {
        let secret = MeshSecret::from_bytes([5; 32]);
        (
            secret.mailbox_signing_key(),
            secret.mailbox_id(),
            *blake3::hash(b"body").as_bytes(),
        )
    }

    #[test]
    fn valid_request_verifies_within_window() {
        let (key, mailbox, subject) = setup();
        let auth = sign_request(&key, SpoolMethod::Put, &subject, NOW);
        assert_eq!(
            verify_request(&auth, SpoolMethod::Put, &mailbox, &subject, NOW + 120),
            Ok(())
        );
        assert_eq!(
            verify_request(&auth, SpoolMethod::Put, &mailbox, &subject, NOW - 120),
            Ok(())
        );
    }

    #[test]
    fn rejects_stale_and_future_timestamps() {
        let (key, mailbox, subject) = setup();
        let auth = sign_request(&key, SpoolMethod::Put, &subject, NOW);
        let verify = |now| verify_request(&auth, SpoolMethod::Put, &mailbox, &subject, now);
        assert_eq!(verify(NOW + 121), Err(ProtoError::StaleTimestamp));
        assert_eq!(verify(NOW - 121), Err(ProtoError::StaleTimestamp));
    }

    #[test]
    fn rejects_foreign_mailbox() {
        let (key, _, subject) = setup();
        let other = MeshSecret::from_bytes([6; 32]).mailbox_id();
        let auth = sign_request(&key, SpoolMethod::Put, &subject, NOW);
        assert_eq!(
            verify_request(&auth, SpoolMethod::Put, &other, &subject, NOW),
            Err(ProtoError::MailboxMismatch)
        );
    }

    #[test]
    fn signature_binds_method_subject_and_timestamp() {
        let (key, mailbox, subject) = setup();
        let auth = sign_request(&key, SpoolMethod::Put, &subject, NOW);
        assert_eq!(
            verify_request(&auth, SpoolMethod::Delete, &mailbox, &subject, NOW),
            Err(ProtoError::BadSignature)
        );
        assert_eq!(
            verify_request(&auth, SpoolMethod::Put, &mailbox, &[0; 32], NOW),
            Err(ProtoError::BadSignature)
        );
        let shifted = SpoolAuth {
            timestamp_secs: NOW + 1,
            ..auth
        };
        assert_eq!(
            verify_request(&shifted, SpoolMethod::Put, &mailbox, &subject, NOW),
            Err(ProtoError::BadSignature)
        );
    }

    #[test]
    fn header_round_trip_and_malformed_headers() -> Result<()> {
        let (key, _, subject) = setup();
        let auth = sign_request(&key, SpoolMethod::List, &subject, NOW);
        let parsed =
            SpoolAuth::from_headers(&auth.pubkey_hex(), &NOW.to_string(), &auth.signature_hex())?;
        assert_eq!(parsed, auth);
        assert!(SpoolAuth::from_headers("nothex", "1", &auth.signature_hex()).is_err());
        assert!(SpoolAuth::from_headers(&auth.pubkey_hex(), "-1", &auth.signature_hex()).is_err());
        assert!(SpoolAuth::from_headers(&auth.pubkey_hex(), "1", "abcd").is_err());
        Ok(())
    }
}
