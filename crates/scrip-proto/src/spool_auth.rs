//! Stateless, self-certifying request authentication for the Blind Spool.
//!
//! The signer proves it owns `mailbox_id` because `mailbox_id == derive(pubkey)`. The signature
//! binds the spool audience (`host`, or `host:port` when the spool URL uses a non-default port),
//! method, mailbox, subject, requested TTL, and timestamp, so a captured request cannot be
//! redirected to another mailbox, have its TTL rewritten, or be replayed outside a ±120 s window.
//! The audience separates spool deployments that use different host names or non-default ports;
//! it does not stop replay at the same audience (a mirror behind the same name cannot be told
//! apart). Replays inside the window are harmless: PUT is idempotent by content hash, and
//! envelopes are applied idempotently by consumers.

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};

use crate::keys::MailboxId;
use crate::{ProtoError, Result};

pub const HEADER_PUBKEY: &str = "x-scrip-pubkey";
pub const HEADER_TIMESTAMP: &str = "x-scrip-timestamp";
pub const HEADER_SIGNATURE: &str = "x-scrip-sig";
/// Hex `BLAKE3(body)` of a `PUT`, declared up front so the signature is checked before upload.
pub const HEADER_BODY_HASH: &str = "x-scrip-body-hash";
/// First-contact proof-of-work nonce (decimal) on a `PUT`.
pub const HEADER_POW: &str = "x-scrip-pow";
/// Requested envelope lifetime in seconds on a `PUT`.
pub const HEADER_TTL: &str = "x-scrip-ttl";
pub const REPLAY_WINDOW_SECS: u64 = 120;

const SIGNING_DOMAIN: &[u8] = b"scrip-spool-auth-v1";
const MAX_AUDIENCE_LEN: usize = 255;

/// HTTP verb covered by a spool signature.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpoolMethod {
    Put,
    List,
    Get,
    Delete,
}

impl SpoolMethod {
    const fn tag(self) -> u8 {
        match self {
            Self::Put => 1,
            Self::List => 2,
            Self::Get => 3,
            Self::Delete => 4,
        }
    }
}

/// Everything a signature covers besides the mailbox (implied by the key) and the timestamp.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RequestScope<'a> {
    /// Spool identity: its public host, plus `:port` when not the scheme default. Binds a
    /// signature to that host and port; a mirror on the same audience is indistinguishable.
    pub audience: &'a str,
    pub method: SpoolMethod,
    /// BLAKE3(body) for `PUT`, the envelope id for `GET`/`DELETE`, all-zero for `LIST`.
    pub subject: [u8; 32],
    /// Requested TTL in seconds for `PUT`; 0 means "server default" and for other methods.
    pub ttl_secs: u64,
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

    /// Ownership and freshness checks that need no body: lets the server reject before it
    /// buffers or hashes an upload.
    pub fn precheck(&self, mailbox: &MailboxId, now_secs: u64) -> Result<()> {
        if MailboxId::from_pubkey(&self.pubkey) != *mailbox {
            return Err(ProtoError::MailboxMismatch);
        }
        if now_secs.abs_diff(self.timestamp_secs) > REPLAY_WINDOW_SECS {
            return Err(ProtoError::StaleTimestamp);
        }
        Ok(())
    }
}

fn signing_message(scope: &RequestScope<'_>, mailbox: &MailboxId, ts: u64) -> Result<Vec<u8>> {
    let audience = scope.audience.as_bytes();
    let audience_len = u8::try_from(audience.len())
        .ok()
        .filter(|_| audience.len() <= MAX_AUDIENCE_LEN)
        .ok_or(ProtoError::TooLarge {
            len: audience.len(),
            max: MAX_AUDIENCE_LEN,
        })?;
    let mut msg = Vec::with_capacity(SIGNING_DOMAIN.len() + 2 + audience.len() + 1 + 64 + 16);
    msg.extend_from_slice(SIGNING_DOMAIN);
    msg.push(audience_len);
    msg.extend_from_slice(audience);
    msg.push(scope.method.tag());
    msg.extend_from_slice(&mailbox.0);
    msg.extend_from_slice(&scope.subject);
    msg.extend_from_slice(&scope.ttl_secs.to_be_bytes());
    msg.extend_from_slice(&ts.to_be_bytes());
    Ok(msg)
}

pub fn sign_request(
    key: &SigningKey,
    scope: &RequestScope<'_>,
    timestamp_secs: u64,
) -> Result<SpoolAuth> {
    let pubkey = key.verifying_key().to_bytes();
    let mailbox = MailboxId::from_pubkey(&pubkey);
    let signature = key.sign(&signing_message(scope, &mailbox, timestamp_secs)?);
    Ok(SpoolAuth {
        pubkey,
        timestamp_secs,
        signature: signature.to_bytes(),
    })
}

/// Verifies ownership, freshness, and signature. `now_secs` is injected for testability.
pub fn verify_request(
    auth: &SpoolAuth,
    scope: &RequestScope<'_>,
    mailbox: &MailboxId,
    now_secs: u64,
) -> Result<()> {
    auth.precheck(mailbox, now_secs)?;
    let key = VerifyingKey::from_bytes(&auth.pubkey).map_err(|_| ProtoError::InvalidKey)?;
    let sig = Signature::from_bytes(&auth.signature);
    key.verify_strict(&signing_message(scope, mailbox, auth.timestamp_secs)?, &sig)
        .map_err(|_| ProtoError::BadSignature)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys::MeshSecret;

    const NOW: u64 = 1_800_000_000;

    fn scope(method: SpoolMethod) -> RequestScope<'static> {
        RequestScope {
            audience: "spool.test",
            method,
            subject: [9; 32],
            ttl_secs: 3600,
        }
    }

    fn setup() -> (SigningKey, MailboxId) {
        let secret = MeshSecret::from_bytes([5; 32]);
        (secret.mailbox_signing_key(), secret.mailbox_id())
    }

    #[test]
    fn valid_request_verifies_within_window() -> Result<()> {
        let (key, mailbox) = setup();
        let auth = sign_request(&key, &scope(SpoolMethod::Put), NOW)?;
        verify_request(&auth, &scope(SpoolMethod::Put), &mailbox, NOW + 120)?;
        verify_request(&auth, &scope(SpoolMethod::Put), &mailbox, NOW - 120)?;
        Ok(())
    }

    #[test]
    fn rejects_stale_and_future_timestamps() -> Result<()> {
        let (key, mailbox) = setup();
        let auth = sign_request(&key, &scope(SpoolMethod::Put), NOW)?;
        let verify = |now| verify_request(&auth, &scope(SpoolMethod::Put), &mailbox, now);
        assert_eq!(verify(NOW + 121), Err(ProtoError::StaleTimestamp));
        assert_eq!(verify(NOW - 121), Err(ProtoError::StaleTimestamp));
        Ok(())
    }

    #[test]
    fn rejects_foreign_mailbox() -> Result<()> {
        let (key, _) = setup();
        let other = MeshSecret::from_bytes([6; 32]).mailbox_id();
        let auth = sign_request(&key, &scope(SpoolMethod::Put), NOW)?;
        assert_eq!(auth.precheck(&other, NOW), Err(ProtoError::MailboxMismatch));
        assert_eq!(
            verify_request(&auth, &scope(SpoolMethod::Put), &other, NOW),
            Err(ProtoError::MailboxMismatch)
        );
        Ok(())
    }

    #[test]
    fn signature_binds_every_scoped_field() -> Result<()> {
        let (key, mailbox) = setup();
        let signed = scope(SpoolMethod::Put);
        let auth = sign_request(&key, &signed, NOW)?;
        let tampered = [
            RequestScope {
                method: SpoolMethod::Delete,
                ..signed
            },
            RequestScope {
                subject: [0; 32],
                ..signed
            },
            RequestScope {
                ttl_secs: 60,
                ..signed
            },
            RequestScope {
                audience: "evil.spool",
                ..signed
            },
        ];
        for t in tampered {
            assert_eq!(
                verify_request(&auth, &t, &mailbox, NOW),
                Err(ProtoError::BadSignature),
                "{t:?}"
            );
        }
        let shifted = SpoolAuth {
            timestamp_secs: NOW + 1,
            ..auth
        };
        assert_eq!(
            verify_request(&shifted, &signed, &mailbox, NOW),
            Err(ProtoError::BadSignature)
        );
        Ok(())
    }

    #[test]
    fn rejects_small_order_key_and_noncanonical_signature() -> Result<()> {
        // The identity point is a small-order key; `verify_strict` must refuse it even though
        // the mailbox id is correctly derived from it.
        let mut identity = [0u8; 32];
        identity[0] = 1;
        let mailbox = MailboxId::from_pubkey(&identity);
        let auth = SpoolAuth {
            pubkey: identity,
            timestamp_secs: NOW,
            signature: [0; 64],
        };
        assert!(verify_request(&auth, &scope(SpoolMethod::List), &mailbox, NOW).is_err());

        // S >= group order is non-canonical and must be rejected.
        let (key, mailbox) = setup();
        let mut auth = sign_request(&key, &scope(SpoolMethod::List), NOW)?;
        auth.signature[32..].copy_from_slice(&[0xFF; 32]);
        assert_eq!(
            verify_request(&auth, &scope(SpoolMethod::List), &mailbox, NOW),
            Err(ProtoError::BadSignature)
        );
        Ok(())
    }

    #[test]
    fn oversized_audience_is_rejected() {
        let (key, _) = setup();
        let long = "a".repeat(256);
        let s = RequestScope {
            audience: &long,
            ..scope(SpoolMethod::Put)
        };
        assert!(matches!(
            sign_request(&key, &s, NOW),
            Err(ProtoError::TooLarge { .. })
        ));
    }

    #[test]
    fn header_round_trip_and_malformed_headers() -> Result<()> {
        let (key, _) = setup();
        let auth = sign_request(&key, &scope(SpoolMethod::List), NOW)?;
        let parsed =
            SpoolAuth::from_headers(&auth.pubkey_hex(), &NOW.to_string(), &auth.signature_hex())?;
        assert_eq!(parsed, auth);
        assert!(SpoolAuth::from_headers("nothex", "1", &auth.signature_hex()).is_err());
        assert!(SpoolAuth::from_headers(&auth.pubkey_hex(), "-1", &auth.signature_hex()).is_err());
        assert!(SpoolAuth::from_headers(&auth.pubkey_hex(), "1", "abcd").is_err());
        Ok(())
    }
}
