//! Signed admission records: how a device becomes a member.
//!
//! A member that admits a device (by pairing it) signs a record with its own iroh identity key,
//! bound to the key epoch it admitted in, the hash of that epoch's secret, and that epoch's chain
//! hash (see [`crate::removal`]):
//!
//! ```text
//! msg = "scrip-admission-record-v1" || version (1) || device (32) || admitted_by (32) ||
//!       epoch_be64 || epoch_secret_hash (32) || prev_chain_hash (32) || at_ms_be64
//! signature = Ed25519(admitted_by_key, msg)
//! ```
//!
//! The first device of a mesh signs a *genesis* record for itself (`device == admitted_by`,
//! epoch 0, `prev_chain_hash = [0; 32]`). A genesis record is only a statement of who started
//! the mesh: a receiver trusts it only for the devices its own pairing told it about, never one
//! that arrives later. Membership is never read from the replicated device list; it is computed
//! from these records and the removal chain (`scrip_core::ledger`).

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};

use crate::removal::{MAX_REMOVAL_EPOCH, is_device_id, signature_bytes};
use crate::{ProtoError, Result};

/// Format version carried in every record.
pub const ADMISSION_VERSION: u8 = 1;
/// Domain separator for the signed message.
pub const ADMISSION_DOMAIN: &[u8] = b"scrip-admission-record-v1";
/// Longest encoded record (fixed fields; exact with headroom).
pub const MAX_ADMISSION_RECORD_LEN: usize = 320;
/// Most admission records one ledger exchange, pairing acceptance or spool body may carry.
pub const MAX_ADMISSION_RECORDS: usize = 256;

/// One admission of `device` into the mesh, signed by `admitted_by`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdmissionRecord {
    pub version: u8,
    /// The admitted device (its iroh/Ed25519 public key).
    pub device: [u8; 32],
    /// The member that admitted it (the signer).
    pub admitted_by: [u8; 32],
    /// The key epoch it was admitted in.
    pub epoch: u64,
    /// `BLAKE3(mesh secret of that epoch)`.
    pub epoch_secret_hash: [u8; 32],
    /// The chain hash of that epoch (`[0; 32]` at epoch 0).
    pub prev_chain_hash: [u8; 32],
    /// The signer's clock, for display only.
    pub at_ms: i64,
    #[serde(with = "signature_bytes")]
    pub signature: [u8; 64],
}

fn signed_message(
    device: &[u8; 32],
    admitted_by: &[u8; 32],
    epoch: u64,
    epoch_secret_hash: &[u8; 32],
    prev_chain_hash: &[u8; 32],
    at_ms: i64,
) -> Vec<u8> {
    let mut msg = Vec::with_capacity(ADMISSION_DOMAIN.len() + 1 + 32 * 4 + 16);
    msg.extend_from_slice(ADMISSION_DOMAIN);
    msg.push(ADMISSION_VERSION);
    msg.extend_from_slice(device);
    msg.extend_from_slice(admitted_by);
    msg.extend_from_slice(&epoch.to_be_bytes());
    msg.extend_from_slice(epoch_secret_hash);
    msg.extend_from_slice(prev_chain_hash);
    msg.extend_from_slice(&at_ms.to_be_bytes());
    msg
}

fn well_formed(device: &[u8; 32], admitted_by: &[u8; 32], epoch: u64, chain: &[u8; 32]) -> bool {
    let genesis_ok = device != admitted_by || (epoch == 0 && *chain == [0; 32]);
    is_device_id(device) && is_device_id(admitted_by) && epoch < MAX_REMOVAL_EPOCH && genesis_ok
}

impl AdmissionRecord {
    /// Signs the admission of `device` by `admitter` in `epoch`.
    pub fn sign(
        admitter: &SigningKey,
        device: [u8; 32],
        epoch: u64,
        epoch_secret_hash: [u8; 32],
        prev_chain_hash: [u8; 32],
        at_ms: i64,
    ) -> Result<Self> {
        let admitted_by = admitter.verifying_key().to_bytes();
        if !well_formed(&device, &admitted_by, epoch, &prev_chain_hash) {
            return Err(ProtoError::Decode(
                "an admission must name a device and a valid epoch; a device admits itself \
                 only at genesis"
                    .into(),
            ));
        }
        let signature = admitter.sign(&signed_message(
            &device,
            &admitted_by,
            epoch,
            &epoch_secret_hash,
            &prev_chain_hash,
            at_ms,
        ));
        Ok(Self {
            version: ADMISSION_VERSION,
            device,
            admitted_by,
            epoch,
            epoch_secret_hash,
            prev_chain_hash,
            at_ms,
            signature: signature.to_bytes(),
        })
    }

    /// The genesis record of a new mesh: `device` admits itself at epoch 0.
    pub fn genesis(device: &SigningKey, secret_hash: [u8; 32], at_ms: i64) -> Result<Self> {
        Self::sign(
            device,
            device.verifying_key().to_bytes(),
            0,
            secret_hash,
            [0; 32],
            at_ms,
        )
    }

    /// Whether this is a self-signed genesis record.
    pub fn is_genesis(&self) -> bool {
        self.device == self.admitted_by
    }

    /// Structural checks followed by strict signature verification.
    pub fn verify(&self) -> bool {
        self.version == ADMISSION_VERSION
            && well_formed(
                &self.device,
                &self.admitted_by,
                self.epoch,
                &self.prev_chain_hash,
            )
            && VerifyingKey::from_bytes(&self.admitted_by).is_ok_and(|key| {
                key.verify_strict(
                    &signed_message(
                        &self.device,
                        &self.admitted_by,
                        self.epoch,
                        &self.epoch_secret_hash,
                        &self.prev_chain_hash,
                        self.at_ms,
                    ),
                    &Signature::from_bytes(&self.signature),
                )
                .is_ok()
            })
    }

    /// The record's identity: the BLAKE3 hash of its encoding.
    pub fn id(&self) -> Result<[u8; 32]> {
        Ok(*blake3::hash(&self.encode()?).as_bytes())
    }

    pub fn encode(&self) -> Result<Vec<u8>> {
        let bytes = postcard::to_stdvec(self).map_err(|e| ProtoError::Encode(e.to_string()))?;
        if bytes.len() > MAX_ADMISSION_RECORD_LEN {
            return Err(ProtoError::TooLarge {
                len: bytes.len(),
                max: MAX_ADMISSION_RECORD_LEN,
            });
        }
        Ok(bytes)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > MAX_ADMISSION_RECORD_LEN {
            return Err(ProtoError::TooLarge {
                len: bytes.len(),
                max: MAX_ADMISSION_RECORD_LEN,
            });
        }
        crate::frames::decode_exact(bytes)
    }

    /// Hex encoding, for the CRDT.
    pub fn to_hex(&self) -> Result<String> {
        Ok(hex::encode(self.encode()?))
    }

    pub fn from_hex(text: &str) -> Result<Self> {
        if text.len() > 2 * MAX_ADMISSION_RECORD_LEN {
            return Err(ProtoError::TooLarge {
                len: text.len() / 2,
                max: MAX_ADMISSION_RECORD_LEN,
            });
        }
        let bytes = hex::decode(text).map_err(|e| ProtoError::Decode(e.to_string()))?;
        Self::decode(&bytes)
    }
}

impl std::fmt::Debug for AdmissionRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AdmissionRecord")
            .field("device", &hex::encode(self.device))
            .field("admitted_by", &hex::encode(self.admitted_by))
            .field("epoch", &self.epoch)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Tamper = Box<dyn Fn(&mut AdmissionRecord)>;

    fn key(byte: u8) -> SigningKey {
        SigningKey::from_bytes(&[byte; 32])
    }

    fn admission() -> Result<AdmissionRecord> {
        AdmissionRecord::sign(&key(1), [7; 32], 2, [3; 32], [4; 32], 1_800_000_000_000)
    }

    #[test]
    fn admissions_round_trip_and_verify() -> Result<()> {
        let signed = admission()?;
        assert!(signed.verify());
        assert!(!signed.is_genesis());
        assert_eq!(AdmissionRecord::decode(&signed.encode()?)?, signed);
        assert_eq!(AdmissionRecord::from_hex(&signed.to_hex()?)?, signed);
        let genesis = AdmissionRecord::genesis(&key(1), [3; 32], 0)?;
        assert!(genesis.verify() && genesis.is_genesis());
        assert_eq!(genesis.epoch, 0);
        Ok(())
    }

    #[test]
    fn every_field_and_the_signature_are_covered() -> Result<()> {
        let signed = admission()?;
        let tampers: Vec<Tamper> = vec![
            Box::new(|r| r.device[0] ^= 1),
            Box::new(|r| r.admitted_by = key(2).verifying_key().to_bytes()),
            Box::new(|r| r.epoch += 1),
            Box::new(|r| r.epoch_secret_hash[0] ^= 1),
            Box::new(|r| r.prev_chain_hash[0] ^= 1),
            Box::new(|r| r.at_ms += 1),
            Box::new(|r| r.signature[0] ^= 1),
            Box::new(|r| r.version = 2),
        ];
        for tamper in tampers {
            let mut tampered = signed.clone();
            tamper(&mut tampered);
            assert!(!tampered.verify(), "{tampered:?}");
        }
        Ok(())
    }

    #[test]
    fn a_device_admits_itself_only_at_genesis() {
        let own = key(1).verifying_key().to_bytes();
        assert!(AdmissionRecord::sign(&key(1), own, 1, [3; 32], [4; 32], 0).is_err());
        assert!(AdmissionRecord::sign(&key(1), own, 0, [3; 32], [4; 32], 0).is_err());
        assert!(AdmissionRecord::sign(&key(1), [0; 32], 0, [3; 32], [0; 32], 0).is_err());
        assert!(
            AdmissionRecord::sign(&key(1), [7; 32], MAX_REMOVAL_EPOCH, [3; 32], [4; 32], 0)
                .is_err()
        );
    }
}
