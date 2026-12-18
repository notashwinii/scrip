//! Signed, hash-chained device-removal records.
//!
//! Removing a device is an authenticated, auditable act: the member that performs it signs a
//! record with its own iroh identity key (the Ed25519 key behind its endpoint id). Each record
//! moves the mesh from one key epoch to the next and commits to three things:
//!
//! - the secrets on both sides of the step, by hash (`prev_hash`, `new_hash`), so a delivered
//!   secret can be checked without the record revealing it;
//! - the chain it extends (`prev_chain_hash`): `[0; 32]` at epoch 1, otherwise the id of the
//!   record that won `epoch - 1`, or [`contest_hash`] of the records that contested it;
//! - the complete set of members that survive the step (`surviving`), sorted and bounded by
//!   [`MAX_MESH_DEVICES`]. Membership after the step is exactly this set (plus later signed
//!   admissions), so a device the signer did not list, such as one a removed device admitted in
//!   secret, is not a member afterwards.
//!
//! ```text
//! msg = "scrip-removal-record-v2" || version (1) || kind (1) || target (32) || signer (32) ||
//!       epoch_be64 || prev_hash (32) || new_hash (32) || prev_chain_hash (32) ||
//!       count_be32 || surviving (32 each) || at_ms_be64
//! signature = Ed25519(signer_key, msg)
//! ```
//!
//! [`KIND_REMOVE`] removes `target` (never the signer). [`KIND_RECOVER`] has no target: it only
//! follows an epoch where members removed each other, and moves the survivors to a fresh secret
//! that none of the contested devices chose. Being signature-valid is not enough to change
//! anything; the engine also checks the chain, the signer's membership and the surviving set
//! (see `scrip_core::ledger`).
//!
//! Records travel in the CRDT, in the sync handshake's ledger exchange, in a pairing acceptance
//! and (without any secret) in an old-epoch spool notice.

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};

use crate::{ProtoError, Result};

/// Format version carried in every record.
pub const REMOVAL_VERSION: u8 = 2;
/// Domain separator for the signed message.
pub const REMOVAL_DOMAIN: &[u8] = b"scrip-removal-record-v2";
/// Domain separator for the chain hash of an epoch whose records contested each other.
pub const CONTEST_DOMAIN: &[u8] = b"scrip-contest-v2";
/// A record that removes `target`.
pub const KIND_REMOVE: u8 = 0;
/// A record that rotates the survivors of a contested epoch to a fresh secret.
pub const KIND_RECOVER: u8 = 1;
/// Largest accepted key epoch. Epochs are step numbers, never wall-clock time: this leaves room
/// for checked increments and rejects absurd values from a hostile peer.
pub const MAX_REMOVAL_EPOCH: u64 = u32::MAX as u64;
/// Most devices one mesh may have (and one record's surviving set may list).
pub const MAX_MESH_DEVICES: usize = 64;
/// Longest encoded record: the fixed fields plus a full surviving set, with headroom.
pub const MAX_REMOVAL_RECORD_LEN: usize = 4096;
/// Most removal records one ledger exchange, pairing acceptance or spool body may carry.
pub const MAX_REMOVAL_RECORDS: usize = 128;

/// `serde` does not implement arrays longer than 32; signatures travel as bytes.
pub(crate) mod signature_bytes {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(bytes: &[u8; 64], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_bytes(bytes)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<[u8; 64], D::Error> {
        let raw: Vec<u8> = Deserialize::deserialize(d)?;
        <[u8; 64]>::try_from(raw)
            .map_err(|_| serde::de::Error::custom("a signature must be 64 bytes"))
    }
}

/// One device removal (or a recovery after a contested epoch), signed by the member that made
/// it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemovalRecord {
    pub version: u8,
    /// [`KIND_REMOVE`] or [`KIND_RECOVER`].
    pub kind: u8,
    /// The device removed by this record (`[0; 32]` for a recovery).
    pub target: [u8; 32],
    /// The member that signed it (its iroh/Ed25519 public key).
    pub signer: [u8; 32],
    /// The key epoch this record rotates to (`previous + 1`, at least 1).
    pub epoch: u64,
    /// `BLAKE3(previous mesh secret)`.
    pub prev_hash: [u8; 32],
    /// `BLAKE3(new mesh secret)`.
    pub new_hash: [u8; 32],
    /// The chain hash of `epoch - 1` this record extends.
    pub prev_chain_hash: [u8; 32],
    /// Every member after this step, strictly sorted: includes the signer, never the target.
    #[serde(
        deserialize_with = "crate::frames::bounded_vec::deserialize::<_, [u8; 32], MAX_MESH_DEVICES>"
    )]
    pub surviving: Vec<[u8; 32]>,
    /// The signer's clock, for display only (never trusted for validity or ordering).
    pub at_ms: i64,
    #[serde(with = "signature_bytes")]
    pub signature: [u8; 64],
}

/// The fields a [`RemovalRecord`] signs, before signing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemovalDraft {
    pub kind: u8,
    pub target: [u8; 32],
    pub epoch: u64,
    pub prev_hash: [u8; 32],
    pub new_hash: [u8; 32],
    pub prev_chain_hash: [u8; 32],
    pub surviving: Vec<[u8; 32]>,
    pub at_ms: i64,
}

pub(crate) fn is_device_id(id: &[u8; 32]) -> bool {
    id.iter().any(|b| *b != 0)
}

fn signed_message(signer: &[u8; 32], d: &RemovalDraft) -> Vec<u8> {
    let mut msg = Vec::with_capacity(REMOVAL_DOMAIN.len() + 250 + 32 * d.surviving.len());
    msg.extend_from_slice(REMOVAL_DOMAIN);
    msg.push(REMOVAL_VERSION);
    msg.push(d.kind);
    msg.extend_from_slice(&d.target);
    msg.extend_from_slice(signer);
    msg.extend_from_slice(&d.epoch.to_be_bytes());
    msg.extend_from_slice(&d.prev_hash);
    msg.extend_from_slice(&d.new_hash);
    msg.extend_from_slice(&d.prev_chain_hash);
    // The count is bounded by MAX_MESH_DEVICES, so it always fits.
    msg.extend_from_slice(
        &u32::try_from(d.surviving.len())
            .unwrap_or(u32::MAX)
            .to_be_bytes(),
    );
    for id in &d.surviving {
        msg.extend_from_slice(id);
    }
    msg.extend_from_slice(&d.at_ms.to_be_bytes());
    msg
}

/// Structural rules shared by signing and verification.
fn well_formed(signer: &[u8; 32], d: &RemovalDraft) -> bool {
    let target_ok = match d.kind {
        KIND_REMOVE => is_device_id(&d.target) && d.target != *signer,
        KIND_RECOVER => d.target == [0; 32],
        _ => false,
    };
    target_ok
        && is_device_id(signer)
        && d.epoch > 0
        && d.epoch < MAX_REMOVAL_EPOCH
        && !d.surviving.is_empty()
        && d.surviving.len() <= MAX_MESH_DEVICES
        && d.surviving.windows(2).all(|w| w[0] < w[1])
        && d.surviving.iter().all(is_device_id)
        && d.surviving.binary_search(signer).is_ok()
        && (d.kind == KIND_RECOVER || d.surviving.binary_search(&d.target).is_err())
}

impl RemovalRecord {
    /// Signs `draft` with `device` (the signer's iroh secret key). The surviving set is sorted
    /// and deduplicated first; a draft that breaks the structural rules (see the module docs) is
    /// refused.
    pub fn sign(device: &SigningKey, mut draft: RemovalDraft) -> Result<Self> {
        draft.surviving.sort_unstable();
        draft.surviving.dedup();
        let signer = device.verifying_key().to_bytes();
        if !well_formed(&signer, &draft) {
            return Err(ProtoError::Decode(
                "a removal must name another device (or none, to recover), a valid epoch and a \
                 surviving set that includes its signer"
                    .into(),
            ));
        }
        let signature = device.sign(&signed_message(&signer, &draft));
        Ok(Self {
            version: REMOVAL_VERSION,
            kind: draft.kind,
            target: draft.target,
            signer,
            epoch: draft.epoch,
            prev_hash: draft.prev_hash,
            new_hash: draft.new_hash,
            prev_chain_hash: draft.prev_chain_hash,
            surviving: draft.surviving,
            at_ms: draft.at_ms,
            signature: signature.to_bytes(),
        })
    }

    fn draft(&self) -> RemovalDraft {
        RemovalDraft {
            kind: self.kind,
            target: self.target,
            epoch: self.epoch,
            prev_hash: self.prev_hash,
            new_hash: self.new_hash,
            prev_chain_hash: self.prev_chain_hash,
            surviving: self.surviving.clone(),
            at_ms: self.at_ms,
        }
    }

    /// Structural checks followed by strict signature verification. Chain, membership and
    /// surviving-set checks belong to the engine.
    pub fn verify(&self) -> bool {
        let draft = self.draft();
        self.version == REMOVAL_VERSION
            && well_formed(&self.signer, &draft)
            && VerifyingKey::from_bytes(&self.signer).is_ok_and(|key| {
                key.verify_strict(
                    &signed_message(&self.signer, &draft),
                    &Signature::from_bytes(&self.signature),
                )
                .is_ok()
            })
    }

    /// Whether this record removes a device (rather than recovering from a contest).
    pub fn is_remove(&self) -> bool {
        self.kind == KIND_REMOVE
    }

    /// Whether `device` is in the surviving set.
    pub fn keeps(&self, device: &[u8; 32]) -> bool {
        self.surviving.binary_search(device).is_ok()
    }

    /// The record's identity: the BLAKE3 hash of its whole encoding.
    pub fn id(&self) -> Result<[u8; 32]> {
        let bytes = self.encode()?;
        Ok(*blake3::hash(&bytes).as_bytes())
    }

    /// Postcard encoding (no secrets: only hashes travel).
    pub fn encode(&self) -> Result<Vec<u8>> {
        let bytes = postcard::to_stdvec(self).map_err(|e| ProtoError::Encode(e.to_string()))?;
        if bytes.len() > MAX_REMOVAL_RECORD_LEN {
            return Err(ProtoError::TooLarge {
                len: bytes.len(),
                max: MAX_REMOVAL_RECORD_LEN,
            });
        }
        Ok(bytes)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > MAX_REMOVAL_RECORD_LEN {
            return Err(ProtoError::TooLarge {
                len: bytes.len(),
                max: MAX_REMOVAL_RECORD_LEN,
            });
        }
        crate::frames::decode_exact(bytes)
    }

    /// Hex encoding, for the CRDT (whose list holds strings).
    pub fn to_hex(&self) -> Result<String> {
        Ok(hex::encode(self.encode()?))
    }

    pub fn from_hex(text: &str) -> Result<Self> {
        if text.len() > 2 * MAX_REMOVAL_RECORD_LEN {
            return Err(ProtoError::TooLarge {
                len: text.len() / 2,
                max: MAX_REMOVAL_RECORD_LEN,
            });
        }
        let bytes = hex::decode(text).map_err(|e| ProtoError::Decode(e.to_string()))?;
        Self::decode(&bytes)
    }
}

impl std::fmt::Debug for RemovalRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemovalRecord")
            .field("kind", &self.kind)
            .field("target", &hex::encode(self.target))
            .field("signer", &hex::encode(self.signer))
            .field("epoch", &self.epoch)
            .field("surviving", &self.surviving.len())
            .finish_non_exhaustive()
    }
}

/// `BLAKE3(secret)`, as carried by removal and admission records.
pub fn secret_hash(secret: &[u8; 32]) -> [u8; 32] {
    *blake3::hash(secret).as_bytes()
}

/// The chain hash of an epoch whose records all contested each other:
/// `BLAKE3("scrip-contest-v2" || sorted, deduplicated record ids)`.
pub fn contest_hash(record_ids: &[[u8; 32]]) -> [u8; 32] {
    let mut ids = record_ids.to_vec();
    ids.sort_unstable();
    ids.dedup();
    let mut h = blake3::Hasher::new();
    h.update(CONTEST_DOMAIN);
    for id in &ids {
        h.update(id);
    }
    *h.finalize().as_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    type Tamper = Box<dyn Fn(&mut RemovalRecord)>;
    type DraftCase = Box<dyn Fn(&mut RemovalDraft)>;

    fn device(byte: u8) -> SigningKey {
        SigningKey::from_bytes(&[byte; 32])
    }

    fn id(byte: u8) -> [u8; 32] {
        device(byte).verifying_key().to_bytes()
    }

    fn draft() -> RemovalDraft {
        RemovalDraft {
            kind: KIND_REMOVE,
            target: id(2),
            epoch: 3,
            prev_hash: secret_hash(&[4; 32]),
            new_hash: secret_hash(&[5; 32]),
            prev_chain_hash: [6; 32],
            surviving: vec![id(3), id(1)],
            at_ms: 1_800_000_000_000,
        }
    }

    fn record() -> Result<RemovalRecord> {
        RemovalRecord::sign(&device(1), draft())
    }

    #[test]
    fn records_round_trip_sort_their_survivors_and_name_their_signer() -> Result<()> {
        let signed = record()?;
        assert!(signed.verify());
        assert_eq!(signed.signer, id(1));
        assert!(signed.surviving.windows(2).all(|w| w[0] < w[1]));
        assert!(signed.keeps(&id(1)) && signed.keeps(&id(3)) && !signed.keeps(&id(2)));
        assert_eq!(RemovalRecord::decode(&signed.encode()?)?, signed);
        assert_eq!(RemovalRecord::from_hex(&signed.to_hex()?)?, signed);
        assert!(!format!("{signed:?}").contains("secret"));
        Ok(())
    }

    #[test]
    fn every_field_and_the_signature_are_covered() -> Result<()> {
        let signed = record()?;
        let tampers: Vec<Tamper> = vec![
            Box::new(|r| r.kind = KIND_RECOVER),
            Box::new(|r| r.target = id(4)),
            Box::new(|r| r.signer = id(3)),
            Box::new(|r| r.epoch += 1),
            Box::new(|r| r.prev_hash[0] ^= 1),
            Box::new(|r| r.new_hash[0] ^= 1),
            Box::new(|r| r.prev_chain_hash[0] ^= 1),
            Box::new(|r| r.surviving.retain(|s| *s != id(3))),
            Box::new(|r| {
                r.surviving.push([0xff; 32]);
            }),
            Box::new(|r| r.at_ms += 1),
            Box::new(|r| r.signature[0] ^= 1),
            Box::new(|r| r.version = 1),
        ];
        for tamper in tampers {
            let mut tampered = signed.clone();
            tamper(&mut tampered);
            assert!(!tampered.verify(), "{tampered:?}");
        }
        Ok(())
    }

    #[test]
    fn malformed_drafts_are_refused() {
        let cases: Vec<DraftCase> = vec![
            // A record cannot remove its own signer, or keep its target.
            Box::new(|d| d.target = id(1)),
            Box::new(|d| d.surviving.push(id(2))),
            // The signer must survive, and epochs stay in range.
            Box::new(|d| d.surviving = vec![id(3)]),
            Box::new(|d| d.epoch = 0),
            Box::new(|d| d.epoch = MAX_REMOVAL_EPOCH),
            Box::new(|d| d.surviving.push([0; 32])),
            Box::new(|d| d.surviving = (0..=MAX_MESH_DEVICES as u8).map(id).collect()),
            // A recovery has no target; a removal must have one; unknown kinds are refused.
            Box::new(|d| d.kind = KIND_RECOVER),
            Box::new(|d| d.target = [0; 32]),
            Box::new(|d| d.kind = 7),
        ];
        for case in cases {
            let mut d = draft();
            case(&mut d);
            assert!(RemovalRecord::sign(&device(1), d.clone()).is_err(), "{d:?}");
        }
        let mut recover = draft();
        recover.kind = KIND_RECOVER;
        recover.target = [0; 32];
        recover.surviving = vec![id(1), id(2)];
        assert!(
            RemovalRecord::sign(&device(1), recover).is_ok_and(|r| r.verify() && !r.is_remove())
        );
    }

    #[test]
    fn a_full_surviving_set_fits_one_record() -> Result<()> {
        let mut d = draft();
        d.surviving = (1..=MAX_MESH_DEVICES as u8).map(id).collect();
        d.surviving.retain(|s| *s != id(2));
        d.surviving.push(id(100));
        let signed = RemovalRecord::sign(&device(1), d)?;
        assert!(signed.verify());
        assert!(signed.encode()?.len() <= MAX_REMOVAL_RECORD_LEN);
        Ok(())
    }

    #[test]
    fn another_key_cannot_sign_for_the_record() -> Result<()> {
        let mut signed = record()?;
        signed.signer = id(3);
        assert!(!signed.verify());
        let mut zero = record()?;
        zero.signature = [0; 64];
        assert!(!zero.verify());
        Ok(())
    }

    #[test]
    fn contest_hashes_ignore_order_and_duplicates() {
        let (a, b) = ([1; 32], [2; 32]);
        assert_eq!(contest_hash(&[a, b]), contest_hash(&[b, a, a]));
        assert_ne!(contest_hash(&[a, b]), contest_hash(&[a]));
        assert_ne!(contest_hash(&[a]), [0; 32]);
    }
}
