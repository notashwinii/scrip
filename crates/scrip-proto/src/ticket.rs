//! QR pairing tickets: `scrip://pair/<base64url(postcard)>`.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};

use crate::{ProtoError, Result};

pub const TICKET_PREFIX: &str = "scrip://pair/";

/// Everything a joining device needs to dial the inviter and prove it scanned the QR code.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairingTicket {
    /// Inviter's iroh `EndpointId` (Ed25519 public key).
    pub node_id: [u8; 32],
    /// One-time admission token; single use, expires with the invite.
    pub token: [u8; 16],
    /// Last-known direct socket addresses (helps when mDNS is blocked, e.g. free-account iOS).
    pub direct_addrs: Vec<String>,
    /// Preferred relay URL, if any.
    pub relay_url: Option<String>,
}

impl PairingTicket {
    pub fn encode(&self) -> Result<String> {
        let bytes = postcard::to_stdvec(self).map_err(|e| ProtoError::Encode(e.to_string()))?;
        Ok(format!("{TICKET_PREFIX}{}", URL_SAFE_NO_PAD.encode(bytes)))
    }

    pub fn decode(s: &str) -> Result<Self> {
        let body = s
            .trim()
            .strip_prefix(TICKET_PREFIX)
            .ok_or_else(|| ProtoError::Decode("missing scrip://pair/ prefix".into()))?;
        let bytes = URL_SAFE_NO_PAD
            .decode(body)
            .map_err(|e| ProtoError::Decode(e.to_string()))?;
        postcard::from_bytes(&bytes).map_err(|e| ProtoError::Decode(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ticket() -> PairingTicket {
        PairingTicket {
            node_id: [1; 32],
            token: [2; 16],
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
    fn rejects_wrong_prefix_and_corrupt_body() {
        assert!(PairingTicket::decode("https://pair/abc").is_err());
        assert!(PairingTicket::decode("scrip://pair/!!!").is_err());
        assert!(PairingTicket::decode("scrip://pair/AAAA").is_err());
    }
}
