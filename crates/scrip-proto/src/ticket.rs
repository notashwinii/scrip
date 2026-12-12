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
/// `Debug` redacts the admission token.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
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

impl PairingTicket {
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
    fn debug_redacts_token() {
        assert!(format!("{:?}", ticket()).contains("<redacted>"));
    }
}
