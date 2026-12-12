//! Length-prefixed `postcard` frames for the `/scrip/sync/1` and `/scrip/pair/1` ALPNs.

use serde::{Deserialize, Serialize};

use crate::{ProtoError, Result};

/// Largest single frame accepted off the wire. Bulk bytes travel over `iroh-blobs`, so sync
/// frames only ever carry CRDT deltas.
pub const MAX_FRAME_LEN: usize = 4 * 1024 * 1024;

/// Messages on the persistent sync stream.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SyncFrame {
    /// Opening message: sender's encoded Loro `VersionVector`.
    Hello { version_vector: Vec<u8> },
    /// Loro update bytes the receiver is missing (initial catch-up or a live delta).
    Updates { data: Vec<u8> },
    /// Graceful close.
    Bye,
}

/// Longest device name accepted during pairing.
pub const MAX_DEVICE_NAME: usize = 64;

/// Messages on the one-time pairing stream. `Debug` redacts the token and mesh secret.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PairFrame {
    /// Joiner proves it scanned the ticket by echoing its one-time token.
    Request {
        token: [u8; 16],
        device_name: String,
    },
    /// Inviter admits the joiner and hands over the mesh root secret.
    Accept {
        mesh_secret: [u8; 32],
        inviter_name: String,
    },
    Reject {
        reason: String,
    },
}

impl std::fmt::Debug for PairFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Request { device_name, .. } => f
                .debug_struct("Request")
                .field("token", &"<redacted>")
                .field("device_name", device_name)
                .finish(),
            Self::Accept { inviter_name, .. } => f
                .debug_struct("Accept")
                .field("mesh_secret", &"<redacted>")
                .field("inviter_name", inviter_name)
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
            SyncFrame::Hello {
                version_vector: vec![1, 2, 3],
            },
            SyncFrame::Updates {
                data: vec![9; 1000],
            },
            SyncFrame::Bye,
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
    fn rejects_trailing_bytes() -> Result<()> {
        let mut bytes = encode_frame(&SyncFrame::Bye)?;
        bytes.push(0);
        assert!(decode_frame::<SyncFrame>(&bytes[4..]).is_err());
        Ok(())
    }

    #[test]
    fn debug_redacts_pairing_secrets() {
        let accept = PairFrame::Accept {
            mesh_secret: [0xAB; 32],
            inviter_name: "laptop".into(),
        };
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
