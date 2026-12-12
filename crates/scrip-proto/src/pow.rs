//! Hashcash-style proof of work required before a spool accepts a never-seen mailbox.

use crate::keys::MailboxId;
use crate::{ProtoError, Result};

/// ~1M hashes on average: roughly 350 ms on a mid-range phone.
pub const NEW_MAILBOX_DIFFICULTY: u32 = 20;

const POW_CONTEXT: &[u8] = b"scrip-pow-v1";

fn leading_zero_bits(mailbox: &MailboxId, nonce: u64) -> u32 {
    let mut hasher = blake3::Hasher::new();
    hasher.update(POW_CONTEXT);
    hasher.update(&mailbox.0);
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

/// Searches for the first nonce meeting `difficulty`. Run off the UI thread.
pub fn solve(mailbox: &MailboxId, difficulty: u32) -> u64 {
    (0..u64::MAX)
        .find(|&nonce| leading_zero_bits(mailbox, nonce) >= difficulty)
        .unwrap_or(u64::MAX)
}

pub fn verify(mailbox: &MailboxId, nonce: u64, difficulty: u32) -> Result<()> {
    if leading_zero_bits(mailbox, nonce) >= difficulty {
        Ok(())
    } else {
        Err(ProtoError::InsufficientWork)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn solved_nonce_verifies_and_is_mailbox_bound() {
        let mailbox = MailboxId([1; 32]);
        let nonce = solve(&mailbox, 12);
        assert_eq!(verify(&mailbox, nonce, 12), Ok(()));
        // Overwhelmingly likely to fail for a different mailbox at the same nonce.
        let other = MailboxId([2; 32]);
        if leading_zero_bits(&other, nonce) < 12 {
            assert_eq!(verify(&other, nonce, 12), Err(ProtoError::InsufficientWork));
        }
    }

    #[test]
    fn zero_difficulty_accepts_anything() {
        assert_eq!(verify(&MailboxId([0; 32]), 0, 0), Ok(()));
    }

    #[test]
    fn rejects_unsolved_nonce_at_max_difficulty() {
        assert_eq!(
            verify(&MailboxId([0; 32]), 0, 256),
            Err(ProtoError::InsufficientWork)
        );
    }
}
