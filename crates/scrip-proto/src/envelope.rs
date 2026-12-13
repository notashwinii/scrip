//! Bucket-padded `XChaCha20-Poly1305` envelopes stored blindly on the spool.
//!
//! Wire layout: `version (1) || nonce (24) || ciphertext`. The plaintext inside the AEAD is
//! `len (u32 LE) || payload || zero padding` so the spool only ever sees bucket sizes. The AAD is
//! `version || mailbox_id`, binding each envelope to one mailbox and one format version.
//!
//! The spool may replay or re-deliver an envelope, so consumers must apply payloads
//! idempotently (Loro imports and UUIDv7-keyed items already are).

use chacha20poly1305::aead::Aead;
use chacha20poly1305::aead::Payload;
use chacha20poly1305::{KeyInit, XChaCha20Poly1305, XNonce};

use crate::keys::{EnvelopeKey, MailboxId, random_bytes};
use crate::{ProtoError, Result};

pub const ENVELOPE_VERSION: u8 = 1;
/// Hard cap on a single envelope's payload.
pub const MAX_ENVELOPE_PAYLOAD: usize = 25 * 1024 * 1024;

const NONCE_LEN: usize = 24;
const TAG_LEN: usize = 16;
const LEN_PREFIX: usize = 4;
const HEADER_LEN: usize = 1 + NONCE_LEN;
const MIB: usize = 1024 * 1024;
const SMALL_BUCKETS: [usize; 4] = [4 * 1024, 64 * 1024, 256 * 1024, MIB];

/// Smallest bucket that fits `framed_len` bytes: 4 KiB, 64 KiB, 256 KiB, 1 MiB, then whole MiB.
pub fn bucket_size(framed_len: usize) -> usize {
    SMALL_BUCKETS
        .iter()
        .copied()
        .find(|&bucket| framed_len <= bucket)
        .unwrap_or_else(|| framed_len.div_ceil(MIB).saturating_mul(MIB))
}

/// Total on-wire size of a sealed envelope for a payload of `payload_len` bytes.
pub fn sealed_len(payload_len: usize) -> usize {
    HEADER_LEN + bucket_size(LEN_PREFIX + payload_len) + TAG_LEN
}

/// Largest valid sealed envelope (a full 25 MiB payload lands in the 26 MiB bucket).
pub fn max_sealed_len() -> usize {
    sealed_len(MAX_ENVELOPE_PAYLOAD)
}

/// Cheap structural check the spool can run without the key: current version byte and a
/// length that is exactly one bucket plus header and tag.
pub fn is_well_formed(envelope: &[u8]) -> bool {
    envelope.first() == Some(&ENVELOPE_VERSION) && is_well_formed_len(envelope.len())
}

pub fn is_well_formed_len(len: usize) -> bool {
    // Bound first, so the bucket arithmetic only ever sees small values.
    len <= max_sealed_len()
        && len
            .checked_sub(HEADER_LEN + TAG_LEN)
            .is_some_and(|padded| padded > 0 && bucket_size(padded) == padded)
}

fn aad(mailbox: &MailboxId) -> [u8; 33] {
    let mut out = [0u8; 33];
    out[0] = ENVELOPE_VERSION;
    out[1..].copy_from_slice(&mailbox.0);
    out
}

fn cipher(key: &EnvelopeKey) -> Result<XChaCha20Poly1305> {
    XChaCha20Poly1305::new_from_slice(&key.0).map_err(|_| ProtoError::InvalidKey)
}

/// Encrypts `payload`, binding it to `mailbox` as associated data so an envelope cannot be
/// replayed into a different mailbox.
pub fn seal(key: &EnvelopeKey, mailbox: &MailboxId, payload: &[u8]) -> Result<Vec<u8>> {
    seal_with_nonce(key, mailbox, payload, random_bytes()?)
}

/// [`seal`] with a caller-chosen nonce: only for known-answer tests (a nonce must never be
/// reused under one key).
pub(crate) fn seal_with_nonce(
    key: &EnvelopeKey,
    mailbox: &MailboxId,
    payload: &[u8],
    nonce_bytes: [u8; NONCE_LEN],
) -> Result<Vec<u8>> {
    if payload.len() > MAX_ENVELOPE_PAYLOAD {
        return Err(ProtoError::TooLarge {
            len: payload.len(),
            max: MAX_ENVELOPE_PAYLOAD,
        });
    }
    let len = u32::try_from(payload.len()).map_err(|_| ProtoError::TooLarge {
        len: payload.len(),
        max: MAX_ENVELOPE_PAYLOAD,
    })?;
    let mut padded = Vec::with_capacity(bucket_size(LEN_PREFIX + payload.len()));
    padded.extend_from_slice(&len.to_le_bytes());
    padded.extend_from_slice(payload);
    padded.resize(bucket_size(padded.len()), 0);

    let nonce = XNonce::from(nonce_bytes);
    let ciphertext = cipher(key)?
        .encrypt(
            &nonce,
            Payload {
                msg: &padded,
                aad: &aad(mailbox),
            },
        )
        .map_err(|_| ProtoError::Decrypt)?;

    let mut out = Vec::with_capacity(HEADER_LEN + ciphertext.len());
    out.push(ENVELOPE_VERSION);
    out.extend_from_slice(&nonce_bytes);
    out.extend_from_slice(&ciphertext);
    Ok(out)
}

/// Decrypts and unpads an envelope produced by [`seal`].
pub fn open(key: &EnvelopeKey, mailbox: &MailboxId, envelope: &[u8]) -> Result<Vec<u8>> {
    let (&version, rest) = envelope
        .split_first()
        .ok_or(ProtoError::MalformedEnvelope)?;
    if version != ENVELOPE_VERSION {
        return Err(ProtoError::UnsupportedVersion(version));
    }
    // Reject anything that is not exactly one bucket before spending any work on it (a hostile
    // spool could otherwise make a client allocate and decrypt arbitrarily large bodies).
    if !is_well_formed_len(envelope.len()) {
        return Err(ProtoError::MalformedEnvelope);
    }
    let (nonce_bytes, ciphertext) = rest.split_at(NONCE_LEN);
    let nonce_arr: [u8; NONCE_LEN] = nonce_bytes
        .try_into()
        .map_err(|_| ProtoError::MalformedEnvelope)?;
    let padded = cipher(key)?
        .decrypt(
            &XNonce::from(nonce_arr),
            Payload {
                msg: ciphertext,
                aad: &aad(mailbox),
            },
        )
        .map_err(|_| ProtoError::Decrypt)?;

    let (len_bytes, body) = padded
        .split_at_checked(LEN_PREFIX)
        .ok_or(ProtoError::MalformedEnvelope)?;
    let len_arr: [u8; LEN_PREFIX] = len_bytes
        .try_into()
        .map_err(|_| ProtoError::MalformedEnvelope)?;
    let len =
        usize::try_from(u32::from_le_bytes(len_arr)).map_err(|_| ProtoError::MalformedEnvelope)?;
    if len > MAX_ENVELOPE_PAYLOAD {
        return Err(ProtoError::MalformedEnvelope);
    }
    let (payload, padding) = body
        .split_at_checked(len)
        .ok_or(ProtoError::MalformedEnvelope)?;
    // Padding must be all zero, so each plaintext has exactly one valid encoding.
    if padding.iter().any(|&b| b != 0) {
        return Err(ProtoError::MalformedEnvelope);
    }
    Ok(payload.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys::MeshSecret;

    fn fixture() -> (EnvelopeKey, MailboxId) {
        let secret = MeshSecret::from_bytes([3; 32]);
        (secret.envelope_key(), secret.mailbox_id())
    }

    #[test]
    fn bucket_boundaries() {
        assert_eq!(bucket_size(0), 4096);
        assert_eq!(bucket_size(4096), 4096);
        assert_eq!(bucket_size(4097), 64 * 1024);
        assert_eq!(bucket_size(MIB), MIB);
        assert_eq!(bucket_size(MIB + 1), 2 * MIB);
        assert_eq!(bucket_size(25 * MIB), 25 * MIB);
    }

    #[test]
    fn round_trip_preserves_payload_including_empty() -> Result<()> {
        let (key, mailbox) = fixture();
        for payload in [&b""[..], b"hello", &[0u8; 5000][..]] {
            let sealed = seal(&key, &mailbox, payload)?;
            assert_eq!(sealed.len(), sealed_len(payload.len()));
            assert_eq!(open(&key, &mailbox, &sealed)?, payload);
        }
        Ok(())
    }

    #[test]
    fn same_bucket_payloads_are_indistinguishable_by_length() -> Result<()> {
        let (key, mailbox) = fixture();
        assert_eq!(
            seal(&key, &mailbox, b"a")?.len(),
            seal(&key, &mailbox, &[1; 4000])?.len()
        );
        Ok(())
    }

    #[test]
    fn nonces_are_fresh_per_seal() -> Result<()> {
        let (key, mailbox) = fixture();
        assert_ne!(seal(&key, &mailbox, b"x")?, seal(&key, &mailbox, b"x")?);
        Ok(())
    }

    #[test]
    fn rejects_tampering_wrong_key_and_wrong_mailbox() -> Result<()> {
        let (key, mailbox) = fixture();
        let mut sealed = seal(&key, &mailbox, b"secret")?;
        let other = MeshSecret::from_bytes([4; 32]);
        assert_eq!(
            open(&other.envelope_key(), &mailbox, &sealed),
            Err(ProtoError::Decrypt)
        );
        assert_eq!(
            open(&key, &other.mailbox_id(), &sealed),
            Err(ProtoError::Decrypt)
        );
        if let Some(byte) = sealed.last_mut() {
            *byte ^= 1;
        }
        assert_eq!(open(&key, &mailbox, &sealed), Err(ProtoError::Decrypt));
        Ok(())
    }

    #[test]
    fn rejects_malformed_and_unknown_versions() {
        let (key, mailbox) = fixture();
        assert_eq!(
            open(&key, &mailbox, &[]),
            Err(ProtoError::MalformedEnvelope)
        );
        assert_eq!(
            open(&key, &mailbox, &[1; 10]),
            Err(ProtoError::MalformedEnvelope)
        );
        assert_eq!(
            open(&key, &mailbox, &[9; 100]),
            Err(ProtoError::UnsupportedVersion(9))
        );
    }

    #[test]
    fn structural_check_accepts_only_bucket_shaped_current_version() -> Result<()> {
        let (key, mailbox) = fixture();
        for len in [0, 5000] {
            assert!(
                is_well_formed(&seal(&key, &mailbox, &vec![0; len])?),
                "{len}"
            );
        }
        for len in [MIB, MAX_ENVELOPE_PAYLOAD] {
            assert!(is_well_formed_len(sealed_len(len)), "{len}");
        }
        assert!(!is_well_formed(&[]));
        assert!(!is_well_formed(&[ENVELOPE_VERSION]));
        assert!(!is_well_formed(&vec![ENVELOPE_VERSION; sealed_len(0) - 1]));
        assert!(!is_well_formed(&vec![2; sealed_len(0)]));
        assert!(!is_well_formed_len(max_sealed_len() + MIB));
        Ok(())
    }

    #[test]
    fn length_checks_never_overflow_or_accept_absurd_sizes() {
        assert!(!is_well_formed_len(usize::MAX));
        assert!(!is_well_formed_len(usize::MAX - 5));
        assert_eq!(
            bucket_size(usize::MAX),
            usize::MAX,
            "saturates instead of overflowing"
        );
    }

    #[test]
    fn open_rejects_wrong_sizes_before_decrypting() {
        let (key, mailbox) = fixture();
        let mut huge = vec![0u8; max_sealed_len() + MIB];
        huge[0] = ENVELOPE_VERSION;
        assert_eq!(
            open(&key, &mailbox, &huge),
            Err(ProtoError::MalformedEnvelope)
        );
        let mut odd = vec![0u8; sealed_len(0) + 1];
        odd[0] = ENVELOPE_VERSION;
        assert_eq!(
            open(&key, &mailbox, &odd),
            Err(ProtoError::MalformedEnvelope)
        );
    }

    #[test]
    fn open_rejects_nonzero_padding_and_oversized_length_prefix() -> Result<()> {
        // Build plaintexts by hand that seal() would never produce, encrypted under the real key.
        let (key, mailbox) = fixture();
        let forge = |plain: &[u8]| -> Result<Vec<u8>> {
            let nonce_bytes: [u8; NONCE_LEN] = random_bytes()?;
            let ct = cipher(&key)?
                .encrypt(
                    &XNonce::from(nonce_bytes),
                    Payload {
                        msg: plain,
                        aad: &aad(&mailbox),
                    },
                )
                .map_err(|_| ProtoError::Decrypt)?;
            let mut out = vec![ENVELOPE_VERSION];
            out.extend_from_slice(&nonce_bytes);
            out.extend_from_slice(&ct);
            Ok(out)
        };
        let mut dirty = vec![0u8; 4096];
        dirty[..4].copy_from_slice(&1u32.to_le_bytes());
        dirty[4] = b'x';
        dirty[100] = 7;
        assert_eq!(
            open(&key, &mailbox, &forge(&dirty)?),
            Err(ProtoError::MalformedEnvelope)
        );
        let mut lying = vec![0u8; 4096];
        lying[..4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(
            open(&key, &mailbox, &forge(&lying)?),
            Err(ProtoError::MalformedEnvelope)
        );
        Ok(())
    }

    #[test]
    fn rejects_oversized_payload() {
        let (key, mailbox) = fixture();
        let big = vec![0u8; MAX_ENVELOPE_PAYLOAD + 1];
        assert!(matches!(
            seal(&key, &mailbox, &big),
            Err(ProtoError::TooLarge { .. })
        ));
    }
}
