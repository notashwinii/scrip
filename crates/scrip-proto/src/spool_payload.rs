//! What a personal mesh puts inside a spool envelope: a body signed by the sending device.
//!
//! Sealing an envelope only needs the mesh secret, which an ex-member or a stolen device may
//! still hold. So every payload is also signed with the sending device's own Ed25519 identity
//! key (its iroh secret key, the key behind its `EndpointId`), and receivers check both the
//! signature and that the signer is a current member of their signed membership ledger before
//! applying anything (a removed signer's removal records are the one thing still read, for the
//! epoch it was removed in).
//!
//! Layout (inside the envelope's padded plaintext):
//!
//! ```text
//! version (1) || epoch_be64 || created_secs_be64 || sender (32) || signature (64) || body
//! ```
//!
//! The signature is `Ed25519(sender_key, msg)` with
//! `msg = "scrip-spool-payload-v1" || mailbox_id (32) || version || epoch_be64 ||
//! created_secs_be64 || sender (32) || BLAKE3(body)`, so a payload cannot be moved to another
//! mailbox or epoch, re-dated, re-attributed, or altered. `body` is a postcard-encoded
//! [`SpoolBody`].

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};

use crate::admission::{AdmissionRecord, MAX_ADMISSION_RECORDS};
use crate::envelope::MAX_ENVELOPE_PAYLOAD;
use crate::frames::ContentWire;
use crate::frames::bounded_vec;
use crate::keys::MailboxId;
use crate::removal::{MAX_REMOVAL_RECORDS, RemovalRecord};
use crate::{ProtoError, Result};

pub const PAYLOAD_VERSION: u8 = 1;
const SIGNING_DOMAIN: &[u8] = b"scrip-spool-payload-v1";
const HEADER_LEN: usize = 1 + 8 + 8 + 32 + 64;
/// Largest body that still fits one envelope after the signed header.
pub const MAX_BODY_LEN: usize = MAX_ENVELOPE_PAYLOAD - HEADER_LEN;
/// Most burned ids, content records or blobs one body may carry.
pub const MAX_BODY_RECORDS: usize = 10_000;
pub const MAX_BODY_BLOBS: usize = 64;

/// A verified payload: who signed it, when (by the sender's clock), and the body bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignedPayload<'a> {
    pub epoch: u64,
    pub created_secs: u64,
    /// The signing device's Ed25519 public key (its `EndpointId`).
    pub sender: [u8; 32],
    pub body: &'a [u8],
}

fn signing_message(
    mailbox: &MailboxId,
    epoch: u64,
    created_secs: u64,
    sender: &[u8; 32],
    body: &[u8],
) -> Vec<u8> {
    let mut msg = Vec::with_capacity(SIGNING_DOMAIN.len() + 32 + 1 + 16 + 32 + 32);
    msg.extend_from_slice(SIGNING_DOMAIN);
    msg.extend_from_slice(&mailbox.0);
    msg.push(PAYLOAD_VERSION);
    msg.extend_from_slice(&epoch.to_be_bytes());
    msg.extend_from_slice(&created_secs.to_be_bytes());
    msg.extend_from_slice(sender);
    msg.extend_from_slice(blake3::hash(body).as_bytes());
    msg
}

/// Signs `body` as `device` for `mailbox` in key epoch `epoch`.
pub fn sign_payload(
    device: &SigningKey,
    mailbox: &MailboxId,
    epoch: u64,
    created_secs: u64,
    body: &[u8],
) -> Result<Vec<u8>> {
    if body.len() > MAX_BODY_LEN {
        return Err(ProtoError::TooLarge {
            len: body.len(),
            max: MAX_BODY_LEN,
        });
    }
    let sender = device.verifying_key().to_bytes();
    let signature = device.sign(&signing_message(
        mailbox,
        epoch,
        created_secs,
        &sender,
        body,
    ));
    let mut out = Vec::with_capacity(HEADER_LEN + body.len());
    out.push(PAYLOAD_VERSION);
    out.extend_from_slice(&epoch.to_be_bytes());
    out.extend_from_slice(&created_secs.to_be_bytes());
    out.extend_from_slice(&sender);
    out.extend_from_slice(&signature.to_bytes());
    out.extend_from_slice(body);
    Ok(out)
}

fn take<const N: usize>(bytes: &[u8], at: usize) -> Result<[u8; N]> {
    bytes
        .get(at..at + N)
        .and_then(|s| s.try_into().ok())
        .ok_or(ProtoError::MalformedEnvelope)
}

/// Parses a payload and verifies its signature for `mailbox` and `epoch`. Membership of the
/// sender is the caller's check.
pub fn open_payload<'a>(
    mailbox: &MailboxId,
    epoch: u64,
    bytes: &'a [u8],
) -> Result<SignedPayload<'a>> {
    let version = *bytes.first().ok_or(ProtoError::MalformedEnvelope)?;
    if version != PAYLOAD_VERSION {
        return Err(ProtoError::UnsupportedVersion(version));
    }
    if bytes.len() < HEADER_LEN {
        return Err(ProtoError::MalformedEnvelope);
    }
    let found = u64::from_be_bytes(take(bytes, 1)?);
    if found != epoch {
        return Err(ProtoError::WrongEpoch {
            expected: epoch,
            found,
        });
    }
    let created_secs = u64::from_be_bytes(take(bytes, 9)?);
    let sender: [u8; 32] = take(bytes, 17)?;
    let signature: [u8; 64] = take(bytes, 49)?;
    let body = &bytes[HEADER_LEN..];
    let key = VerifyingKey::from_bytes(&sender).map_err(|_| ProtoError::InvalidKey)?;
    key.verify_strict(
        &signing_message(mailbox, epoch, created_secs, &sender, body),
        &Signature::from_bytes(&signature),
    )
    .map_err(|_| ProtoError::BadSignature)?;
    Ok(SignedPayload {
        epoch,
        created_secs,
        sender,
        body,
    })
}

/// A small file's bytes, carried so a device can read it without the sender online.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobWire {
    pub item_id: String,
    pub bytes: Vec<u8>,
}

/// What one device hands its mesh through the spool. Every part is applied with the same
/// checks as the matching sync frames, and idempotently (the spool may replay envelopes).
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpoolBody {
    /// Loro updates (possibly empty).
    pub updates: Vec<u8>,
    /// `updates` is the sender's whole state (a full refresh), applicable without any earlier
    /// envelope; readers process these first.
    pub full: bool,
    /// Item ids the sender has seen burned (by value, as in sync).
    #[serde(deserialize_with = "bounded_vec::deserialize::<_, String, MAX_BODY_RECORDS>")]
    pub burned: Vec<String>,
    /// Item content records, each opening its item's commitment.
    #[serde(deserialize_with = "bounded_vec::deserialize::<_, ContentWire, MAX_BODY_RECORDS>")]
    pub content: Vec<ContentWire>,
    /// Bytes of small files whose content records travel here or earlier.
    #[serde(deserialize_with = "bounded_vec::deserialize::<_, BlobWire, MAX_BODY_BLOBS>")]
    pub blobs: Vec<BlobWire>,
    /// Signed removal records, used (without any secret) to tell a member still on the old key
    /// epoch that a device was removed while it was offline.
    #[serde(
        deserialize_with = "bounded_vec::deserialize::<_, RemovalRecord, MAX_REMOVAL_RECORDS>"
    )]
    pub removals: Vec<RemovalRecord>,
    /// Signed admissions that the removal records' surviving sets rest on, so the reader can
    /// check them without a peer online.
    #[serde(
        deserialize_with = "bounded_vec::deserialize::<_, AdmissionRecord, MAX_ADMISSION_RECORDS>"
    )]
    pub admissions: Vec<AdmissionRecord>,
}

impl std::fmt::Debug for SpoolBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never print user content.
        f.debug_struct("SpoolBody")
            .field("updates_len", &self.updates.len())
            .field("full", &self.full)
            .field("burned", &self.burned.len())
            .field("content", &self.content.len())
            .field("blobs", &self.blobs.len())
            .field("removals", &self.removals.len())
            .field("admissions", &self.admissions.len())
            .finish()
    }
}

impl SpoolBody {
    pub fn is_empty(&self) -> bool {
        self.updates.is_empty()
            && self.burned.is_empty()
            && self.content.is_empty()
            && self.blobs.is_empty()
            && self.removals.is_empty()
            && self.admissions.is_empty()
    }

    pub fn encode(&self) -> Result<Vec<u8>> {
        let bytes = postcard::to_stdvec(self).map_err(|e| ProtoError::Encode(e.to_string()))?;
        if bytes.len() > MAX_BODY_LEN {
            return Err(ProtoError::TooLarge {
                len: bytes.len(),
                max: MAX_BODY_LEN,
            });
        }
        Ok(bytes)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > MAX_BODY_LEN {
            return Err(ProtoError::TooLarge {
                len: bytes.len(),
                max: MAX_BODY_LEN,
            });
        }
        postcard::from_bytes(bytes).map_err(|e| ProtoError::Decode(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys::MeshSecret;

    const NOW: u64 = 1_800_000_000;

    fn device(n: u8) -> SigningKey {
        SigningKey::from_bytes(&[n; 32])
    }

    fn mailbox() -> MailboxId {
        MeshSecret::from_bytes([1; 32]).spool_keys(0).mailbox_id
    }

    #[test]
    fn signed_payload_round_trips_and_names_its_sender() -> Result<()> {
        let signed = sign_payload(&device(7), &mailbox(), 0, NOW, b"body")?;
        let opened = open_payload(&mailbox(), 0, &signed)?;
        assert_eq!(opened.body, b"body");
        assert_eq!(opened.created_secs, NOW);
        assert_eq!(opened.sender, device(7).verifying_key().to_bytes());
        Ok(())
    }

    #[test]
    fn signature_binds_mailbox_epoch_time_sender_and_body() -> Result<()> {
        let signed = sign_payload(&device(7), &mailbox(), 0, NOW, b"body")?;
        let other = MeshSecret::from_bytes([2; 32]).spool_keys(0).mailbox_id;
        assert_eq!(
            open_payload(&other, 0, &signed),
            Err(ProtoError::BadSignature)
        );
        assert!(matches!(
            open_payload(&mailbox(), 1, &signed),
            Err(ProtoError::WrongEpoch { .. })
        ));
        // Every header field and every body byte is covered.
        for at in [9, 17, 49, signed.len() - 1] {
            let mut tampered = signed.clone();
            tampered[at] ^= 1;
            assert!(open_payload(&mailbox(), 0, &tampered).is_err(), "{at}");
        }
        // Re-attributing to another device breaks the signature.
        let mut stolen = signed.clone();
        stolen[17..49].copy_from_slice(&device(8).verifying_key().to_bytes());
        assert_eq!(
            open_payload(&mailbox(), 0, &stolen),
            Err(ProtoError::BadSignature)
        );
        Ok(())
    }

    #[test]
    fn rejects_truncated_unknown_and_oversized() {
        assert_eq!(
            open_payload(&mailbox(), 0, &[]),
            Err(ProtoError::MalformedEnvelope)
        );
        assert_eq!(
            open_payload(&mailbox(), 0, &[PAYLOAD_VERSION; 20]),
            Err(ProtoError::MalformedEnvelope)
        );
        assert_eq!(
            open_payload(&mailbox(), 0, &[9; HEADER_LEN]),
            Err(ProtoError::UnsupportedVersion(9))
        );
        assert!(matches!(
            sign_payload(&device(1), &mailbox(), 0, NOW, &vec![0; MAX_BODY_LEN + 1]),
            Err(ProtoError::TooLarge { .. })
        ));
    }

    #[test]
    fn body_round_trips_bounded_and_never_prints_content() -> Result<()> {
        let body = SpoolBody {
            updates: vec![1, 2, 3],
            full: true,
            burned: vec!["0190a1b2-0000-7000-8000-00000000aaaa".into()],
            content: vec![ContentWire {
                item_id: "a".into(),
                salt: "00".into(),
                body: "secret text".into(),
            }],
            blobs: vec![BlobWire {
                item_id: "b".into(),
                bytes: b"secret bytes".to_vec(),
            }],
            removals: Vec::new(),
            admissions: Vec::new(),
        };
        assert_eq!(SpoolBody::decode(&body.encode()?)?, body);
        assert!(!format!("{body:?}").contains("secret"));
        assert!(SpoolBody::default().is_empty());
        assert!(SpoolBody::decode(&[0xFF; 8]).is_err());

        let too_many = SpoolBody {
            blobs: vec![
                BlobWire {
                    item_id: String::new(),
                    bytes: Vec::new(),
                };
                MAX_BODY_BLOBS + 1
            ],
            ..SpoolBody::default()
        };
        assert!(SpoolBody::decode(&too_many.encode()?).is_err());
        Ok(())
    }
}
