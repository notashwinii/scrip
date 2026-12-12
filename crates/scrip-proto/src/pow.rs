//! Hashcash-style proof of work required before a spool accepts a never-seen mailbox.
//!
//! Preimage: `b"scrip-pow-v1" || mailbox_id (32) || epoch_be64 || nonce_le64`, where
//! `epoch = signed_request_timestamp / POW_EPOCH_SECS`. Binding the epoch stops a solved nonce
//! from reviving a lapsed mailbox forever; it is valid for at most two epochs.

use crate::keys::MailboxId;
use crate::{ProtoError, Result};

/// ~1M hashes on average: roughly 350 ms on a mid-range phone.
pub const NEW_MAILBOX_DIFFICULTY: u32 = 20;
/// Clients refuse to grind harder than this, whatever a (possibly hostile) spool demands.
pub const MAX_CLIENT_DIFFICULTY: u32 = 28;
/// Proof-of-work validity bucket.
pub const POW_EPOCH_SECS: u64 = 24 * 60 * 60;

pub const fn epoch_of(timestamp_secs: u64) -> u64 {
    timestamp_secs / POW_EPOCH_SECS
}

const POW_CONTEXT: &[u8] = b"scrip-pow-v1";

fn leading_zero_bits(mailbox: &MailboxId, epoch: u64, nonce: u64) -> u32 {
    let mut hasher = blake3::Hasher::new();
    hasher.update(POW_CONTEXT);
    hasher.update(&mailbox.0);
    hasher.update(&epoch.to_be_bytes());
    hasher.update(&nonce.to_le_bytes());
    let digest = hasher.finalize();
    let mut bits = 0;
    for byte in digest.as_bytes() {
        bits += byte.leading_zeros();
        if *byte != 0 {
            break;
        }
    }
    bits
}

/// Searches for the first nonce meeting `difficulty`. Run off the UI thread. Returns `None`
/// when `difficulty` exceeds [`MAX_CLIENT_DIFFICULTY`].
pub fn solve(mailbox: &MailboxId, epoch: u64, difficulty: u32) -> Option<u64> {
    if difficulty > MAX_CLIENT_DIFFICULTY {
        return None;
    }
    (0..u64::MAX).find(|&nonce| leading_zero_bits(mailbox, epoch, nonce) >= difficulty)
}

pub fn verify(mailbox: &MailboxId, epoch: u64, nonce: u64, difficulty: u32) -> Result<()> {
    if leading_zero_bits(mailbox, epoch, nonce) >= difficulty {
        Ok(())
    } else {
        Err(ProtoError::InsufficientWork)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn solved_nonce_verifies_and_is_mailbox_and_epoch_bound() {
        let mailbox = MailboxId([1; 32]);
        let Some(nonce) = solve(&mailbox, 7, 12) else {
            panic!("difficulty 12 is solvable");
        };
        assert_eq!(verify(&mailbox, 7, nonce, 12), Ok(()));
        // Each alternative is overwhelmingly likely to fail at the same nonce; only assert when
        // the alternative genuinely does not meet the target.
        let other = MailboxId([2; 32]);
        for (mb, epoch) in [(other, 7), (mailbox, 8)] {
            if leading_zero_bits(&mb, epoch, nonce) < 12 {
                assert_eq!(
                    verify(&mb, epoch, nonce, 12),
                    Err(ProtoError::InsufficientWork)
                );
            }
        }
    }

    #[test]
    fn known_answer_vector() {
        // Pins the preimage layout for other implementations (guest-web).
        let mailbox = MailboxId([0; 32]);
        let Some(nonce) = solve(&mailbox, 0, 8) else {
            panic!("difficulty 8 is solvable");
        };
        assert_eq!(nonce, KNOWN_NONCE);
        assert_eq!(epoch_of(POW_EPOCH_SECS * 3 + 5), 3);
    }

    const KNOWN_NONCE: u64 = 91;

    #[test]
    fn refuses_hostile_difficulty() {
        assert_eq!(
            solve(&MailboxId([0; 32]), 0, MAX_CLIENT_DIFFICULTY + 1),
            None
        );
        assert_eq!(solve(&MailboxId([0; 32]), 0, 1000), None);
    }

    #[test]
    fn zero_difficulty_accepts_anything() {
        assert_eq!(verify(&MailboxId([0; 32]), 0, 0, 0), Ok(()));
    }

    #[test]
    fn rejects_unsolved_nonce_at_max_difficulty() {
        assert_eq!(
            verify(&MailboxId([0; 32]), 0, 0, 256),
            Err(ProtoError::InsufficientWork)
        );
    }
}
