//! QR pairing tickets: `scrip://pair/<base64url(postcard)>`.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};

use crate::frames::decode_exact;
use crate::{ProtoError, Result};

pub const TICKET_PREFIX: &str = "scrip://pair/";
/// Invites are short-lived: long enough to walk to the other device and scan.
pub const TICKET_TTL_SECS: u64 = 10 * 60;
pub const MAX_DIRECT_ADDRS: usize = 16;
pub const MAX_ADDR_LEN: usize = 64;
pub const MAX_RELAY_URL_LEN: usize = 256;
const MAX_ENCODED_LEN: usize = 2048;

/// Everything a joining device needs to dial the inviter and prove it scanned the QR code.
/// `Debug` redacts the admission token, and equality compares it in constant time.
#[derive(Clone, Serialize, Deserialize)]
pub struct PairingTicket {
    /// Inviter's iroh `EndpointId` (Ed25519 public key).
    pub node_id: [u8; 32],
    /// One-time admission token; single use, expires with the invite.
    pub token: [u8; 16],
    /// Unix seconds after which the inviter refuses this token.
    pub expires_at_secs: u64,
    /// Last-known direct socket addresses (helps when mDNS is blocked, e.g. free-account iOS).
    pub direct_addrs: Vec<String>,
    /// Preferred relay URL, if any.
    pub relay_url: Option<String>,
}

impl std::fmt::Debug for PairingTicket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PairingTicket")
            .field("node_id", &hex::encode(self.node_id))
            .field("token", &"<redacted>")
            .field("expires_at_secs", &self.expires_at_secs)
            .field("direct_addrs", &self.direct_addrs)
            .field("relay_url", &self.relay_url)
            .finish()
    }
}

impl PartialEq for PairingTicket {
    fn eq(&self, other: &Self) -> bool {
        self.token_matches(&other.token)
            && self.node_id == other.node_id
            && self.expires_at_secs == other.expires_at_secs
            && self.direct_addrs == other.direct_addrs
            && self.relay_url == other.relay_url
    }
}

impl Eq for PairingTicket {}

impl PairingTicket {
    /// Mints an invite with a fresh random token that expires [`TICKET_TTL_SECS`] after
    /// `now_secs`.
    pub fn new(
        node_id: [u8; 32],
        now_secs: u64,
        direct_addrs: Vec<String>,
        relay_url: Option<String>,
    ) -> Result<Self> {
        let ticket = Self {
            node_id,
            token: crate::keys::random_bytes()?,
            expires_at_secs: now_secs.saturating_add(TICKET_TTL_SECS),
            direct_addrs,
            relay_url,
        };
        ticket.validate()?;
        Ok(ticket)
    }

    /// Constant-time check of a presented admission token.
    pub fn token_matches(&self, presented: &[u8; 16]) -> bool {
        use subtle::ConstantTimeEq;
        self.token.ct_eq(presented).into()
    }

    fn validate(&self) -> Result<()> {
        let too_many = self.direct_addrs.len() > MAX_DIRECT_ADDRS;
        let too_long = self.direct_addrs.iter().any(|a| a.len() > MAX_ADDR_LEN)
            || self
                .relay_url
                .as_ref()
                .is_some_and(|u| u.len() > MAX_RELAY_URL_LEN);
        if too_many || too_long {
            return Err(ProtoError::Decode(
                "pairing ticket exceeds size bounds".into(),
            ));
        }
        if self
            .direct_addrs
            .iter()
            .any(|a| a.parse::<std::net::SocketAddr>().is_err())
        {
            return Err(ProtoError::Decode(
                "pairing ticket has an invalid address".into(),
            ));
        }
        let relay_ok = self.relay_url.as_deref().is_none_or(|u| {
            u.starts_with("https://") && !u.chars().any(|c| c.is_control() || c.is_whitespace())
        });
        if !relay_ok {
            return Err(ProtoError::Decode(
                "pairing ticket relay must be an https URL".into(),
            ));
        }
        Ok(())
    }

    pub fn is_expired(&self, now_secs: u64) -> bool {
        now_secs >= self.expires_at_secs
    }

    pub fn encode(&self) -> Result<String> {
        self.validate()?;
        let bytes = postcard::to_stdvec(self).map_err(|e| ProtoError::Encode(e.to_string()))?;
        Ok(format!("{TICKET_PREFIX}{}", URL_SAFE_NO_PAD.encode(bytes)))
    }

    pub fn decode(s: &str) -> Result<Self> {
        let body = s
            .trim()
            .strip_prefix(TICKET_PREFIX)
            .ok_or_else(|| ProtoError::Decode("missing scrip://pair/ prefix".into()))?;
        if body.len() > MAX_ENCODED_LEN {
            return Err(ProtoError::TooLarge {
                len: body.len(),
                max: MAX_ENCODED_LEN,
            });
        }
        let bytes = URL_SAFE_NO_PAD
            .decode(body)
            .map_err(|e| ProtoError::Decode(e.to_string()))?;
        let ticket: Self = decode_exact(&bytes)?;
        ticket.validate()?;
        Ok(ticket)
    }
}

/// Short authentication string both devices display during pairing: six digits derived from
/// the inviter's and joiner's node ids and the invite token. Users compare it on both screens
/// and approve on both, so a leaked invite (a screenshot, a pasted link) cannot admit an
/// attacker unnoticed, and a joiner sees which mesh it is about to join.
pub fn pairing_code(inviter: &[u8; 32], joiner: &[u8; 32], token: &[u8; 16]) -> String {
    let mut input = Vec::with_capacity(80);
    input.extend_from_slice(inviter);
    input.extend_from_slice(joiner);
    input.extend_from_slice(token);
    let digest = blake3::derive_key("scrip-pairing-code-v1 2026-12-13", &input);
    let n = u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]) % 1_000_000;
    format!("{:03}-{:03}", n / 1000, n % 1000)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ticket() -> PairingTicket {
        PairingTicket {
            node_id: [1; 32],
            token: [2; 16],
            expires_at_secs: 1000,
            direct_addrs: vec!["192.168.1.4:41641".into()],
            relay_url: Some("https://relay.example".into()),
        }
    }

    #[test]
    fn round_trips_and_tolerates_whitespace() -> Result<()> {
        let encoded = ticket().encode()?;
        assert!(encoded.starts_with(TICKET_PREFIX));
        assert_eq!(PairingTicket::decode(&format!(" {encoded}\n"))?, ticket());
        Ok(())
    }

    #[test]
    fn rejects_wrong_prefix_corrupt_body_and_trailing_bytes() -> Result<()> {
        assert!(PairingTicket::decode("https://pair/abc").is_err());
        assert!(PairingTicket::decode("scrip://pair/!!!").is_err());
        assert!(PairingTicket::decode("scrip://pair/AAAA").is_err());
        let mut bytes =
            postcard::to_stdvec(&ticket()).map_err(|e| ProtoError::Encode(e.to_string()))?;
        bytes.push(0);
        assert!(
            PairingTicket::decode(&format!("{TICKET_PREFIX}{}", URL_SAFE_NO_PAD.encode(bytes)))
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn enforces_bounds_and_expiry() {
        let mut t = ticket();
        t.direct_addrs = vec!["1.1.1.1:1".into(); MAX_DIRECT_ADDRS + 1];
        assert!(t.encode().is_err());
        let mut t = ticket();
        t.relay_url = Some("x".repeat(MAX_RELAY_URL_LEN + 1));
        assert!(t.encode().is_err());
        assert!(!ticket().is_expired(999));
        assert!(ticket().is_expired(1000));
    }

    #[test]
    fn minted_tickets_expire_after_ttl_and_match_only_their_token() -> Result<()> {
        let t = PairingTicket::new([1; 32], 1000, vec![], None)?;
        assert_eq!(t.expires_at_secs, 1000 + TICKET_TTL_SECS);
        assert!(t.token_matches(&t.token.clone()));
        let mut wrong = t.token;
        wrong[0] ^= 1;
        assert!(!t.token_matches(&wrong));
        assert_ne!(
            PairingTicket::new([1; 32], 1000, vec![], None)?.token,
            t.token
        );
        Ok(())
    }

    #[test]
    fn pairing_codes_bind_both_devices_and_the_token() {
        let code = pairing_code(&[1; 32], &[2; 32], &[3; 16]);
        assert_eq!(code.len(), 7);
        assert_eq!(code, pairing_code(&[1; 32], &[2; 32], &[3; 16]));
        assert_ne!(
            code,
            pairing_code(&[1; 32], &[9; 32], &[3; 16]),
            "a different joiner sees a different code"
        );
        assert_ne!(code, pairing_code(&[1; 32], &[2; 32], &[4; 16]));
    }

    #[test]
    fn debug_redacts_token() {
        assert!(format!("{:?}", ticket()).contains("<redacted>"));
    }
}
