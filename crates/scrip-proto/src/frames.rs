//! Length-prefixed `postcard` frames for the `/scrip/sync/4` and `/scrip/pair/5` ALPNs.

use serde::{Deserialize, Serialize};

use crate::admission::{AdmissionRecord, MAX_ADMISSION_RECORDS};
use crate::removal::{MAX_MESH_DEVICES, MAX_REMOVAL_RECORDS, RemovalRecord};
use crate::{ProtoError, Result};

/// Largest single frame accepted off the wire. Bulk bytes travel over `iroh-blobs`, so sync
/// frames only ever carry CRDT deltas.
pub const MAX_FRAME_LEN: usize = 4 * 1024 * 1024;

/// Most item ids one `Want` frame may list.
pub const MAX_WANT_IDS: usize = 10_000;
/// Most rotations a device can catch up on in one sync: the steps of one rotation chain. One
/// removal adds one epoch.
pub const MAX_ROTATION_STEPS: usize = 64;
/// Most mesh-secret epochs one frame may carry: the secrets a device still accepts for a
/// handshake (the current one and [`MAX_ROTATION_STEPS`] older ones, so a member that missed
/// that many rotations still authenticates), or the pairs a pairing acceptance hands over.
pub const MAX_SECRET_EPOCHS: usize = MAX_ROTATION_STEPS + 1;
/// Largest frame read before the peer has proven it holds a mesh secret (`Challenge`, `Proof`),
/// and for the small control frames around it (`Rotate`, `Leave`, `Left`). A `Proof` carries
/// one mac per secret epoch, up to [`MAX_SECRET_EPOCHS`].
pub const MAX_HANDSHAKE_FRAME: usize = 64 * 1024;
/// Largest `Ledger` frame, and the largest pairing acceptance a joiner reads: room for
/// [`MAX_REMOVAL_RECORDS`] removal records with full surviving sets (about 2.3 KB each) plus
/// [`MAX_ADMISSION_RECORDS`] admissions (about 220 bytes each), so a 64-step chain of
/// member-set-committed records always fits, plus a checkpoint's removed devices.
pub const MAX_ROTATE_FRAME: usize = 640 * 1024;
/// Total CRDT update bytes accepted in one sync, across all `Updates` chunks.
pub const MAX_SYNC_UPDATES: usize = 64 * 1024 * 1024;
/// Total content bytes (ids + salts + bodies) one side sends or accepts in one sync.
pub const MAX_SYNC_CONTENT: usize = 64 * 1024 * 1024;
/// Payload size each `Updates` / `Content` chunk is filled to before `more` is set.
pub const SYNC_CHUNK: usize = 1024 * 1024;

/// One device's proof of holding the mesh secret of a particular epoch. The MAC covers the
/// epoch and the hash of that epoch's secret, so a proof cannot be replayed under another epoch
/// or claimed for another secret.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretProof {
    pub epoch: u64,
    pub mac: [u8; 32],
}

/// The mesh secret of one epoch of the sender's adopted chain. A receiver stores it only if its
/// own chain has a record at `epoch` whose `new_hash` is `BLAKE3(secret)`, so a step can never
/// introduce a secret the signed chain does not name.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RotationStep {
    pub epoch: u64,
    pub secret: [u8; 32],
}

impl std::fmt::Debug for RotationStep {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RotationStep")
            .field("epoch", &self.epoch)
            .field("secret", &"<redacted>")
            .finish()
    }
}

/// Where a device's membership ledger starts: the key epoch, its chain hash and secret hash, and
/// the members at that point. A joiner takes its inviter's checkpoint as given (the person
/// approved the inviter, which hands over the secret anyway); everything after it is checked
/// against signed records.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedgerCheckpoint {
    pub epoch: u64,
    pub chain_hash: [u8; 32],
    pub secret_hash: [u8; 32],
    #[serde(deserialize_with = "bounded_vec::deserialize::<_, [u8; 32], MAX_MESH_DEVICES>")]
    pub members: Vec<[u8; 32]>,
    /// Devices removed before the checkpoint: they can never be admitted again.
    #[serde(deserialize_with = "bounded_vec::deserialize::<_, [u8; 32], MAX_REVOKED_DEVICES>")]
    pub revoked: Vec<[u8; 32]>,
}

/// Most removed devices a checkpoint carries.
pub const MAX_REVOKED_DEVICES: usize = 1024;

impl std::fmt::Debug for SecretProof {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecretProof")
            .field("epoch", &self.epoch)
            .finish()
    }
}

/// One item's content on the wire. `body` is the canonical JSON of the content and `salt`
/// (hex) opens the item's CRDT commitment; the receiver re-validates both.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContentWire {
    pub item_id: String,
    pub salt: String,
    pub body: String,
}

impl std::fmt::Debug for ContentWire {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ContentWire")
            .field("item_id", &self.item_id)
            .field("body_len", &self.body.len())
            .finish()
    }
}

/// Messages on the sync stream. A sync runs a fixed exchange (see `scrip_core::net`):
/// `Challenge`/`Proof` mutual authentication, `Hello` both ways, CRDT `Updates` both ways (chunked), `Want` both ways, `Content` both ways
/// (chunked), then `Bye`. `Debug` never prints user content (CRDT updates contain scratchpad
/// text), only frame kinds and sizes.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SyncFrame {
    /// Opens a sync (initiator to responder): a fresh random nonce the responder must bind its
    /// proof of mesh membership to.
    Challenge { nonce: [u8; 32] },
    /// Proofs of holding the mesh secret, bound to both endpoint ids, both nonces, each epoch
    /// and the hash of that epoch's secret (see `scrip_proto::keys::sync_proof`): one per epoch
    /// the sender still accepts, so a device that has not heard of a removal yet can still
    /// authenticate. `nonce` is the sender's own fresh nonce (the initiator echoes its challenge
    /// nonce). There is no unauthenticated "current epoch" field: adoption follows only the
    /// signed, hash-linked chain in `Ledger`.
    Proof {
        nonce: [u8; 32],
        #[serde(
            deserialize_with = "bounded_vec::deserialize::<_, SecretProof, MAX_SECRET_EPOCHS>"
        )]
        proofs: Vec<SecretProof>,
    },
    /// The signed records the sender's membership rests on, sent by both sides after the
    /// proofs: admissions, and removal records (its adopted chain first). No secrets. A receiver
    /// keeps only records whose signature verifies and whose signer it knows as a member.
    Ledger {
        #[serde(
            deserialize_with = "bounded_vec::deserialize::<_, AdmissionRecord, MAX_ADMISSION_RECORDS>"
        )]
        admissions: Vec<AdmissionRecord>,
        #[serde(
            deserialize_with = "bounded_vec::deserialize::<_, RemovalRecord, MAX_REMOVAL_RECORDS>"
        )]
        removals: Vec<RemovalRecord>,
    },
    /// The secrets of the sender's adopted chain, oldest first: the contiguous prefix it holds,
    /// sent only to a peer that is a current member. Empty when there is nothing to offer.
    Rotate {
        #[serde(
            deserialize_with = "bounded_vec::deserialize::<_, RotationStep, MAX_ROTATION_STEPS>"
        )]
        steps: Vec<RotationStep>,
    },
    /// The initiator is leaving the mesh: the responder removes it and rotates, then answers
    /// [`SyncFrame::Left`]. Nothing else follows on this stream.
    Leave,
    /// A responder's answer to [`SyncFrame::Leave`]: the epoch it rotated to after removing the
    /// leaver.
    Left { epoch: u64 },
    /// The sender's encoded Loro `VersionVector`.
    Hello { version_vector: Vec<u8> },
    /// A chunk of Loro update bytes the receiver is missing; `more` marks further chunks.
    Updates { data: Vec<u8>, more: bool },
    /// Item ids whose content the sender lacks (at most [`MAX_WANT_IDS`], enforced while
    /// decoding so a frame cannot make the receiver allocate far more than its wire size).
    Want {
        #[serde(deserialize_with = "bounded_vec::deserialize::<_, String, MAX_WANT_IDS>")]
        item_ids: Vec<String>,
    },
    /// A chunk of requested content; `more` marks further chunks.
    Content {
        #[serde(deserialize_with = "bounded_vec::deserialize::<_, ContentWire, MAX_WANT_IDS>")]
        records: Vec<ContentWire>,
        more: bool,
    },
    /// Item ids the sender has seen burned, sent by value so a burn reaches every device even
    /// if its CRDT operations were suppressed; `more` marks further chunks.
    Burned {
        #[serde(deserialize_with = "bounded_vec::deserialize::<_, String, MAX_WANT_IDS>")]
        item_ids: Vec<String>,
        more: bool,
    },
    /// Graceful close, carrying a canonical digest of the sender's document state so the two
    /// sides can detect silent divergence (e.g. forged operations).
    Bye { state_digest: [u8; 32] },
}

impl std::fmt::Debug for SyncFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Challenge { .. } => f.write_str("Challenge"),
            Self::Proof { proofs, .. } => f
                .debug_struct("Proof")
                .field("proofs", &proofs.len())
                .finish(),
            Self::Ledger {
                admissions,
                removals,
            } => f
                .debug_struct("Ledger")
                .field("admissions", &admissions.len())
                .field("removals", &removals.len())
                .finish(),
            Self::Rotate { steps } => f
                .debug_struct("Rotate")
                .field("steps", &steps.len())
                .finish(),
            Self::Leave => f.write_str("Leave"),
            Self::Left { epoch } => f.debug_struct("Left").field("epoch", epoch).finish(),
            Self::Hello { version_vector } => f
                .debug_struct("Hello")
                .field("vv_len", &version_vector.len())
                .finish(),
            Self::Updates { data, more } => f
                .debug_struct("Updates")
                .field("len", &data.len())
                .field("more", more)
                .finish(),
            Self::Want { item_ids } => f
                .debug_struct("Want")
                .field("count", &item_ids.len())
                .finish(),
            Self::Content { records, more } => f
                .debug_struct("Content")
                .field("count", &records.len())
                .field("more", more)
                .finish(),
            Self::Burned { item_ids, more } => f
                .debug_struct("Burned")
                .field("count", &item_ids.len())
                .field("more", more)
                .finish(),
            Self::Bye { .. } => f.write_str("Bye"),
        }
    }
}

/// Deserializes a sequence, refusing more than `N` elements as they are read.
pub(crate) mod bounded_vec {
    use std::marker::PhantomData;

    use serde::de::{Deserialize, Deserializer, Error, SeqAccess, Visitor};

    pub fn deserialize<'de, D, T, const N: usize>(deserializer: D) -> Result<Vec<T>, D::Error>
    where
        D: Deserializer<'de>,
        T: Deserialize<'de>,
    {
        struct Bounded<T, const N: usize>(PhantomData<T>);

        impl<'de, T: Deserialize<'de>, const N: usize> Visitor<'de> for Bounded<T, N> {
            type Value = Vec<T>;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "a sequence of at most {N} elements")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<T>, A::Error> {
                if seq.size_hint().is_some_and(|n| n > N) {
                    return Err(A::Error::custom(format!("more than {N} elements")));
                }
                let mut out = Vec::with_capacity(seq.size_hint().unwrap_or(0).min(N));
                while let Some(item) = seq.next_element()? {
                    if out.len() == N {
                        return Err(A::Error::custom(format!("more than {N} elements")));
                    }
                    out.push(item);
                }
                Ok(out)
            }
        }

        deserializer.deserialize_seq(Bounded::<T, N>(PhantomData))
    }
}

/// Longest device name accepted during pairing.
pub const MAX_DEVICE_NAME: usize = 64;

/// Messages on the one-time pairing stream. `Debug` redacts the token and mesh secret, and
/// equality compares them in constant time.
///
/// Both devices show the six-digit code at the same time, so the joiner sends its request
/// before anyone is asked to approve:
///
/// ```text
/// J → I  Request{token, device_name}
/// I → J  Proceed                              (the invite was accepted at the door)
///        both devices now show the code and ask their person
/// J → I  Decision{approve}
/// I → J  Accept{secrets, ledger, inviter_name} (only if both approved)
///   or   Reject{reason}
/// ```
///
/// A device that was just admitted may retry after a lost reply: the inviter answers `Proceed`
/// again and takes the joiner's `Decision`, but does not ask its own person a second time. The
/// inviter never sends `Accept` before it has both its own person's approval and a
/// `Decision{approve: true}`, and the joiner never adopts a secret it did not answer a prompt for.
#[derive(Clone, Serialize, Deserialize)]
pub enum PairFrame {
    /// Joiner proves it scanned the ticket by echoing its one-time token.
    Request {
        token: [u8; 16],
        device_name: String,
    },
    /// The inviter accepted the token and is asking its person; the joiner may now ask its own.
    Proceed,
    /// The joiner's person approved (or declined) the code.
    Decision {
        approve: bool,
    },
    /// Inviter admits the joiner: the mesh secret of every epoch it holds (newest first), its
    /// ledger checkpoint, and the signed admissions (the joiner's own included) and removal
    /// records it knows, so the joiner starts with the same trust state and can authenticate a
    /// member that is still behind.
    Accept {
        #[serde(
            deserialize_with = "bounded_vec::deserialize::<_, (u64, [u8; 32]), MAX_SECRET_EPOCHS>"
        )]
        secrets: Vec<(u64, [u8; 32])>,
        checkpoint: LedgerCheckpoint,
        #[serde(
            deserialize_with = "bounded_vec::deserialize::<_, AdmissionRecord, MAX_ADMISSION_RECORDS>"
        )]
        admissions: Vec<AdmissionRecord>,
        #[serde(
            deserialize_with = "bounded_vec::deserialize::<_, RemovalRecord, MAX_REMOVAL_RECORDS>"
        )]
        removals: Vec<RemovalRecord>,
        inviter_name: String,
    },
    Reject {
        reason: String,
    },
}

impl PartialEq for PairFrame {
    fn eq(&self, other: &Self) -> bool {
        use subtle::ConstantTimeEq;
        match (self, other) {
            (
                Self::Request {
                    token: a,
                    device_name: n,
                },
                Self::Request {
                    token: b,
                    device_name: m,
                },
            ) => bool::from(a.ct_eq(b)) && n == m,
            (
                Self::Accept {
                    secrets: a,
                    checkpoint: ac,
                    admissions: aa,
                    removals: ar,
                    inviter_name: n,
                },
                Self::Accept {
                    secrets: b,
                    checkpoint: bc,
                    admissions: ba,
                    removals: br,
                    inviter_name: m,
                },
            ) => {
                a.len() == b.len()
                    && a.iter()
                        .zip(b)
                        .all(|((ae, asec), (be, bsec))| ae == be && bool::from(asec.ct_eq(bsec)))
                    && ac == bc
                    && aa == ba
                    && ar == br
                    && n == m
            }
            (Self::Proceed, Self::Proceed) => true,
            (Self::Decision { approve: a }, Self::Decision { approve: b }) => a == b,
            (Self::Reject { reason: a }, Self::Reject { reason: b }) => a == b,
            _ => false,
        }
    }
}

impl Eq for PairFrame {}

impl PairFrame {
    /// Rejects names and reasons longer than [`MAX_DEVICE_NAME`] bytes or containing control
    /// characters (which could inject terminal escapes wherever a name is printed).
    pub fn validate(&self) -> Result<()> {
        if let Self::Accept {
            secrets,
            checkpoint,
            admissions,
            removals,
            ..
        } = self
        {
            if secrets.is_empty() {
                return Err(ProtoError::Decode(
                    "a pairing acceptance needs a mesh secret".into(),
                ));
            }
            let mut previous: Option<u64> = None;
            for (epoch, secret) in secrets {
                if secret.iter().all(|b| *b == 0) {
                    return Err(ProtoError::Decode("zero mesh secret".into()));
                }
                if previous.is_some_and(|p| *epoch >= p) {
                    return Err(ProtoError::Decode(
                        "pairing secrets must be newest first".into(),
                    ));
                }
                previous = Some(*epoch);
            }
            if removals.iter().any(|record| !record.verify())
                || admissions.iter().any(|record| !record.verify())
            {
                return Err(ProtoError::Decode(
                    "a pairing acceptance carries an invalid signed record".into(),
                ));
            }
            if checkpoint.members.is_empty() || !checkpoint.members.windows(2).all(|w| w[0] < w[1])
            {
                return Err(ProtoError::Decode(
                    "a pairing checkpoint must list its members, sorted".into(),
                ));
            }
        }
        let name = match self {
            Self::Request { device_name, .. } => device_name,
            Self::Accept { inviter_name, .. } => inviter_name,
            Self::Reject { reason } => reason,
            Self::Proceed | Self::Decision { .. } => return Ok(()),
        };
        if name.len() > MAX_DEVICE_NAME {
            return Err(ProtoError::TooLarge {
                len: name.len(),
                max: MAX_DEVICE_NAME,
            });
        }
        if name.chars().any(char::is_control) {
            return Err(ProtoError::Decode(
                "control characters in a pairing name".into(),
            ));
        }
        Ok(())
    }
}

/// Decodes and validates a pairing frame body.
pub fn decode_pair_frame(body: &[u8]) -> Result<PairFrame> {
    let frame: PairFrame = decode_exact(body)?;
    frame.validate()?;
    Ok(frame)
}

impl std::fmt::Debug for PairFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Request { device_name, .. } => f
                .debug_struct("Request")
                .field("token", &"<redacted>")
                .field("device_name", device_name)
                .finish(),
            Self::Accept {
                secrets,
                checkpoint,
                admissions,
                removals,
                inviter_name,
            } => f
                .debug_struct("Accept")
                .field("secrets", &"<redacted>")
                .field("epochs", &secrets.len())
                .field("checkpoint_epoch", &checkpoint.epoch)
                .field("admissions", &admissions.len())
                .field("removals", &removals.len())
                .field("inviter_name", inviter_name)
                .finish(),
            Self::Proceed => f.write_str("Proceed"),
            Self::Decision { approve } => f
                .debug_struct("Decision")
                .field("approve", approve)
                .finish(),
            Self::Reject { reason } => f.debug_struct("Reject").field("reason", reason).finish(),
        }
    }
}

/// Encodes `msg` as `len (u32 BE) || postcard bytes`.
pub fn encode_frame<T: Serialize>(msg: &T) -> Result<Vec<u8>> {
    let body = postcard::to_stdvec(msg).map_err(|e| ProtoError::Encode(e.to_string()))?;
    if body.len() > MAX_FRAME_LEN {
        return Err(ProtoError::TooLarge {
            len: body.len(),
            max: MAX_FRAME_LEN,
        });
    }
    let len = u32::try_from(body.len()).map_err(|_| ProtoError::TooLarge {
        len: body.len(),
        max: MAX_FRAME_LEN,
    })?;
    let mut out = Vec::with_capacity(4 + body.len());
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(&body);
    Ok(out)
}

/// Reads the 4-byte big-endian length header and validates it against [`MAX_FRAME_LEN`].
pub fn frame_len(header: [u8; 4]) -> Result<usize> {
    let len = usize::try_from(u32::from_be_bytes(header))
        .map_err(|_| ProtoError::Decode("frame length overflow".into()))?;
    if len > MAX_FRAME_LEN {
        return Err(ProtoError::TooLarge {
            len,
            max: MAX_FRAME_LEN,
        });
    }
    Ok(len)
}

/// Decodes a frame body (without its length header). Trailing bytes are rejected so every
/// message has exactly one encoding.
pub fn decode_frame<'a, T: Deserialize<'a>>(body: &'a [u8]) -> Result<T> {
    decode_exact(body)
}

pub(crate) fn decode_exact<'a, T: Deserialize<'a>>(bytes: &'a [u8]) -> Result<T> {
    let (value, rest) =
        postcard::take_from_bytes(bytes).map_err(|e| ProtoError::Decode(e.to_string()))?;
    if !rest.is_empty() {
        return Err(ProtoError::Decode(format!("{} trailing bytes", rest.len())));
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(byte: u8) -> ed25519_dalek::SigningKey {
        ed25519_dalek::SigningKey::from_bytes(&[byte; 32])
    }

    /// A signed removal record for frame round-trips.
    fn test_removal() -> Result<RemovalRecord> {
        RemovalRecord::sign(
            &key(1),
            crate::removal::RemovalDraft {
                kind: crate::removal::KIND_REMOVE,
                target: [2; 32],
                epoch: 1,
                prev_hash: [3; 32],
                new_hash: [4; 32],
                prev_chain_hash: [0; 32],
                surviving: vec![key(1).verifying_key().to_bytes()],
                at_ms: 0,
            },
        )
    }

    fn test_admission() -> Result<AdmissionRecord> {
        AdmissionRecord::sign(&key(1), [2; 32], 0, [3; 32], [0; 32], 0)
    }

    fn checkpoint() -> LedgerCheckpoint {
        LedgerCheckpoint {
            epoch: 0,
            chain_hash: [0; 32],
            secret_hash: [3; 32],
            members: vec![key(1).verifying_key().to_bytes()],
            revoked: Vec::new(),
        }
    }

    fn accept(secrets: Vec<(u64, [u8; 32])>) -> Result<PairFrame> {
        Ok(PairFrame::Accept {
            secrets,
            checkpoint: checkpoint(),
            admissions: vec![test_admission()?],
            removals: vec![test_removal()?],
            inviter_name: "laptop".into(),
        })
    }

    fn round_trip<T>(msg: &T) -> Result<T>
    where
        T: Serialize + for<'a> Deserialize<'a>,
    {
        let bytes = encode_frame(msg)?;
        let (header, body) = bytes.split_at(4);
        let header: [u8; 4] = header
            .try_into()
            .map_err(|_| ProtoError::Decode("hdr".into()))?;
        assert_eq!(frame_len(header)?, body.len());
        decode_frame(body)
    }

    #[test]
    fn sync_and_pair_frames_round_trip() -> Result<()> {
        let sync = [
            SyncFrame::Challenge { nonce: [3; 32] },
            SyncFrame::Proof {
                nonce: [4; 32],
                proofs: vec![
                    SecretProof {
                        epoch: 2,
                        mac: [5; 32],
                    },
                    SecretProof {
                        epoch: 1,
                        mac: [7; 32],
                    },
                ],
            },
            SyncFrame::Ledger {
                admissions: vec![test_admission()?],
                removals: vec![test_removal()?],
            },
            SyncFrame::Rotate {
                steps: vec![RotationStep {
                    epoch: 1,
                    secret: [8; 32],
                }],
            },
            SyncFrame::Leave,
            SyncFrame::Left { epoch: 2 },
            SyncFrame::Hello {
                version_vector: vec![1, 2, 3],
            },
            SyncFrame::Updates {
                data: vec![9; 1000],
                more: true,
            },
            SyncFrame::Want {
                item_ids: vec!["a".into()],
            },
            SyncFrame::Content {
                records: vec![ContentWire {
                    item_id: "a".into(),
                    salt: "00".into(),
                    body: "{}".into(),
                }],
                more: false,
            },
            SyncFrame::Burned {
                item_ids: vec!["b".into()],
                more: false,
            },
            SyncFrame::Bye {
                state_digest: [3; 32],
            },
        ];
        for frame in &sync {
            assert_eq!(&round_trip(frame)?, frame);
        }
        let pair = PairFrame::Request {
            token: [7; 16],
            device_name: "arch".into(),
        };
        assert_eq!(round_trip(&pair)?, pair);
        Ok(())
    }

    #[test]
    fn rejects_oversized_length_header() {
        let header = u32::try_from(MAX_FRAME_LEN + 1)
            .map(u32::to_be_bytes)
            .unwrap_or([0xFF; 4]);
        assert!(matches!(
            frame_len(header),
            Err(ProtoError::TooLarge { .. })
        ));
    }

    #[test]
    fn pair_frames_enforce_name_bound_and_compare_tokens() -> Result<()> {
        let ok = PairFrame::Request {
            token: [1; 16],
            device_name: "x".repeat(MAX_DEVICE_NAME),
        };
        let bytes = encode_frame(&ok)?;
        assert_eq!(decode_pair_frame(&bytes[4..])?, ok);
        let long = PairFrame::Request {
            token: [1; 16],
            device_name: "x".repeat(MAX_DEVICE_NAME + 1),
        };
        let bytes = encode_frame(&long)?;
        assert!(matches!(
            decode_pair_frame(&bytes[4..]),
            Err(ProtoError::TooLarge { .. })
        ));
        assert_ne!(
            ok,
            PairFrame::Request {
                token: [2; 16],
                device_name: "x".repeat(MAX_DEVICE_NAME)
            }
        );
        Ok(())
    }

    #[test]
    fn pairing_acceptance_carries_secret_history_newest_first() -> Result<()> {
        let good = accept(vec![(2, [2; 32]), (1, [1; 32]), (0, [3; 32])])?;
        let wire = encode_frame(&good)?;
        assert_eq!(decode_pair_frame(&wire[4..])?, good);
        let mut forged = test_admission()?;
        forged.epoch = 9;
        let mut unsorted = checkpoint();
        unsorted.members = vec![[2; 32], [1; 32]];
        for bad in [
            // Newest first is the one order every producer uses.
            accept(vec![(0, [1; 32]), (1, [2; 32])])?,
            // A pairing with no secret cannot make a member.
            accept(Vec::new())?,
            accept(vec![(0, [0; 32])])?,
            // Every signed record must verify, and the checkpoint must be well formed.
            PairFrame::Accept {
                secrets: vec![(0, [1; 32])],
                checkpoint: checkpoint(),
                admissions: vec![forged],
                removals: Vec::new(),
                inviter_name: "laptop".into(),
            },
            PairFrame::Accept {
                secrets: vec![(0, [1; 32])],
                checkpoint: unsorted,
                admissions: Vec::new(),
                removals: Vec::new(),
                inviter_name: "laptop".into(),
            },
        ] {
            let wire = encode_frame(&bad)?;
            assert!(decode_pair_frame(&wire[4..]).is_err());
        }
        Ok(())
    }

    #[test]
    fn the_two_step_approval_frames_round_trip() -> Result<()> {
        for frame in [
            PairFrame::Proceed,
            PairFrame::Decision { approve: true },
            PairFrame::Decision { approve: false },
        ] {
            let bytes = encode_frame(&frame)?;
            assert_eq!(decode_pair_frame(&bytes[4..])?, frame);
        }
        assert_ne!(
            PairFrame::Decision { approve: true },
            PairFrame::Decision { approve: false }
        );
        assert_ne!(PairFrame::Proceed, PairFrame::Decision { approve: true });
        Ok(())
    }

    #[test]
    fn oversized_lists_are_rejected_while_decoding() -> Result<()> {
        // 4 MiB of empty strings would expand ~24x in memory; the bound stops it at the count.
        let ids = vec![String::new(); MAX_WANT_IDS + 1];
        let wire = encode_frame(&SyncFrame::Want { item_ids: ids })?;
        assert!(decode_frame::<SyncFrame>(&wire[4..]).is_err());
        let records = vec![
            ContentWire {
                item_id: String::new(),
                salt: String::new(),
                body: String::new()
            };
            MAX_WANT_IDS + 1
        ];
        let wire = encode_frame(&SyncFrame::Content {
            records,
            more: false,
        })?;
        assert!(decode_frame::<SyncFrame>(&wire[4..]).is_err());
        let ok = encode_frame(&SyncFrame::Want {
            item_ids: vec![String::new(); MAX_WANT_IDS],
        })?;
        assert!(decode_frame::<SyncFrame>(&ok[4..]).is_ok());

        // A membership proof carries at most one mac per still-accepted secret.
        let too_many = vec![
            SecretProof {
                epoch: 0,
                mac: [0; 32]
            };
            MAX_SECRET_EPOCHS + 1
        ];
        let wire = encode_frame(&SyncFrame::Proof {
            nonce: [0; 32],
            proofs: too_many,
        })?;
        assert!(decode_frame::<SyncFrame>(&wire[4..]).is_err());
        Ok(())
    }

    #[test]
    fn pairing_names_reject_control_characters() -> Result<()> {
        let evil = PairFrame::Request {
            token: [1; 16],
            device_name: "phone\u{1b}[2J".into(),
        };
        let wire = encode_frame(&evil)?;
        assert!(decode_pair_frame(&wire[4..]).is_err());
        Ok(())
    }

    #[test]
    fn sync_frame_debug_never_prints_payloads() {
        let frame = SyncFrame::Updates {
            data: b"wifi password hunter2".to_vec(),
            more: false,
        };
        let text = format!("{frame:?}");
        assert!(!text.contains("104") && !text.contains("hunter2"), "{text}");
    }

    #[test]
    fn rejects_trailing_bytes() -> Result<()> {
        let mut bytes = encode_frame(&SyncFrame::Bye {
            state_digest: [0; 32],
        })?;
        bytes.push(0);
        assert!(decode_frame::<SyncFrame>(&bytes[4..]).is_err());
        Ok(())
    }

    #[test]
    fn debug_redacts_rotated_secrets_and_proofs() {
        let rotate = SyncFrame::Rotate {
            steps: vec![RotationStep {
                epoch: 1,
                secret: [0x5A; 32],
            }],
        };
        let text = format!("{rotate:?}");
        assert!(text.contains("steps"), "{text}");
        assert!(!text.contains("90"), "{text}");
        let proof = SyncFrame::Proof {
            nonce: [1; 32],
            proofs: vec![SecretProof {
                epoch: 3,
                mac: [0xAB; 32],
            }],
        };
        let text = format!("{proof:?}");
        assert!(!text.contains("171"), "{text}");
    }

    #[test]
    fn debug_redacts_pairing_secrets() {
        let accept = accept(vec![(3, [0xAB; 32])]).unwrap_or_else(|_| unreachable!());
        let request = PairFrame::Request {
            token: [0xCD; 16],
            device_name: "phone".into(),
        };
        for text in [format!("{accept:?}"), format!("{request:?}")] {
            assert!(text.contains("<redacted>"));
            assert!(!text.contains("171") && !text.contains("205"), "{text}");
        }
    }

    #[test]
    fn rejects_garbage_body() {
        assert!(decode_frame::<SyncFrame>(&[0xFF, 0xFF]).is_err());
        assert!(decode_frame::<PairFrame>(&[]).is_err());
    }
}
