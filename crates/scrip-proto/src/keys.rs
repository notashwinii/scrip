//! Key hierarchy: one random `MeshSecret` per personal mesh (or guest room) derives every
//! other key through domain-separated BLAKE3 `derive_key`.

use ed25519_dalek::SigningKey;
use subtle::ConstantTimeEq;
use zeroize::{Zeroize, ZeroizeOnDrop};

use crate::{ProtoError, Result};

const ENVELOPE_KEY_CONTEXT: &str = "scrip-envelope-key-v1 2026-12-12";
const MAILBOX_AUTH_CONTEXT: &str = "scrip-mailbox-auth-v1 2026-12-12";
const MAILBOX_ID_CONTEXT: &str = "scrip-mailbox-id-v1 2026-12-12";
const MESH_TAG_CONTEXT: &str = "scrip-mesh-tag-v1 2026-12-13";

/// Fills a fixed-size array from the operating system CSPRNG.
pub fn random_bytes<const N: usize>() -> Result<[u8; N]> {
    let mut out = [0u8; N];
    getrandom::fill(&mut out).map_err(|_| ProtoError::Rng)?;
    Ok(out)
}

/// Root secret shared by every device in a mesh. Never leaves a device except inside the
/// encrypted pairing handshake (or a guest URL `#fragment`). Zeroized on drop; compared in
/// constant time.
#[derive(Clone, Zeroize, ZeroizeOnDrop)]
pub struct MeshSecret([u8; 32]);

impl PartialEq for MeshSecret {
    fn eq(&self, other: &Self) -> bool {
        self.0.ct_eq(&other.0).into()
    }
}

impl Eq for MeshSecret {}

impl MeshSecret {
    pub fn generate() -> Result<Self> {
        random_bytes().map(Self)
    }

    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// Symmetric key for `XChaCha20-Poly1305` spool envelopes.
    pub fn envelope_key(&self) -> EnvelopeKey {
        EnvelopeKey(blake3::derive_key(ENVELOPE_KEY_CONTEXT, &self.0))
    }

    /// Ed25519 keypair that proves ownership of this mesh's spool mailbox.
    pub fn mailbox_signing_key(&self) -> SigningKey {
        let seed = zeroize::Zeroizing::new(blake3::derive_key(MAILBOX_AUTH_CONTEXT, &self.0));
        SigningKey::from_bytes(&seed)
    }

    /// Public identifier of this mesh, exchanged at the start of every sync so devices of
    /// different meshes never exchange data (even if relayed history lists them as members).
    pub fn mesh_tag(&self) -> [u8; 32] {
        blake3::derive_key(MESH_TAG_CONTEXT, &self.0)
    }

    /// The mailbox this mesh reads and writes on the Blind Spool.
    pub fn mailbox_id(&self) -> MailboxId {
        MailboxId::from_pubkey(&self.mailbox_signing_key().verifying_key().to_bytes())
    }
}

impl std::fmt::Debug for MeshSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MeshSecret(<redacted>)")
    }
}

#[derive(Clone, Zeroize, ZeroizeOnDrop)]
pub struct EnvelopeKey(pub(crate) [u8; 32]);

impl PartialEq for EnvelopeKey {
    fn eq(&self, other: &Self) -> bool {
        self.0.ct_eq(&other.0).into()
    }
}

impl Eq for EnvelopeKey {}

impl EnvelopeKey {
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }
}

impl std::fmt::Debug for EnvelopeKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("EnvelopeKey(<redacted>)")
    }
}

/// Self-certifying spool mailbox address: `BLAKE3_derive_key(ctx, MailboxAuthPubKey)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct MailboxId(pub [u8; 32]);

impl MailboxId {
    pub fn from_pubkey(pubkey: &[u8; 32]) -> Self {
        Self(blake3::derive_key(MAILBOX_ID_CONTEXT, pubkey))
    }

    pub fn to_hex(&self) -> String {
        hex::encode(self.0)
    }

    pub fn from_hex(s: &str) -> Result<Self> {
        let mut out = [0u8; 32];
        hex::decode_to_slice(s, &mut out).map_err(|e| ProtoError::Decode(e.to_string()))?;
        Ok(Self(out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derived_keys_are_deterministic_and_distinct() {
        let secret = MeshSecret::from_bytes([9; 32]);
        assert_eq!(secret.envelope_key(), secret.envelope_key());
        assert_eq!(secret.mailbox_id(), secret.mailbox_id());
        assert_ne!(
            secret.envelope_key().0,
            secret.mailbox_signing_key().to_bytes()
        );
    }

    #[test]
    fn mailbox_id_is_domain_separated_from_plain_hash() {
        let pubkey = [7u8; 32];
        assert_ne!(
            MailboxId::from_pubkey(&pubkey).0,
            *blake3::hash(&pubkey).as_bytes()
        );
    }

    #[test]
    fn mailbox_id_hex_round_trips_and_rejects_garbage() {
        let id = MeshSecret::from_bytes([1; 32]).mailbox_id();
        assert_eq!(MailboxId::from_hex(&id.to_hex()), Ok(id));
        assert!(MailboxId::from_hex("zz").is_err());
        assert!(MailboxId::from_hex(&"ab".repeat(31)).is_err());
    }

    #[test]
    fn debug_output_never_leaks_secrets() {
        let secret = MeshSecret::from_bytes([0xAB; 32]);
        assert!(!format!("{secret:?}").contains("171"));
        assert!(!format!("{:?}", secret.envelope_key()).contains("171"));
    }

    #[test]
    fn generated_secrets_differ() -> Result<()> {
        assert_ne!(MeshSecret::generate()?, MeshSecret::generate()?);
        Ok(())
    }
}
