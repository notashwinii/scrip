//! Wire protocol constants, envelope metadata, and self-certifying spool mailbox derivation for Scrip.

/// Persistent bi-directional QUIC ALPN for Loro VersionVector sync and live deltas.
pub const SCRIP_SYNC_ALPN: &[u8] = b"/scrip/sync/1";

/// One-time QR pairing handshake ALPN.
pub const SCRIP_PAIR_ALPN: &[u8] = b"/scrip/pair/1";

/// Domain-separation context for stateless self-certifying Blind Spool mailbox IDs.
pub const MAILBOX_ID_CONTEXT: &str = "scrip-mailbox-id-v1 2026-12-12";

/// Derives a self-certifying 32-byte mailbox identifier directly from an Ed25519 verifying key.
pub fn derive_mailbox_id(mailbox_pubkey_bytes: &[u8; 32]) -> [u8; 32] {
    blake3::derive_key(MAILBOX_ID_CONTEXT, mailbox_pubkey_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mailbox_id_is_deterministic_and_domain_separated() {
        let pubkey = [7u8; 32];
        let id_a = derive_mailbox_id(&pubkey);
        let id_b = derive_mailbox_id(&pubkey);
        assert_eq!(id_a, id_b);
        assert_ne!(id_a, *blake3::hash(&pubkey).as_bytes());
    }
}
