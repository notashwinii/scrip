//! Property-based adversarial tests: arbitrary and mutated input must never panic, never be
//! accepted when forged, and valid data must always round-trip.

use proptest::prelude::*;
use scrip_proto::envelope::{is_well_formed, open, seal, sealed_len};
use scrip_proto::frames::{
    PairFrame, SyncFrame, decode_frame, decode_pair_frame, encode_frame, frame_len,
};
use scrip_proto::spool_auth::{RequestScope, SpoolAuth, SpoolMethod, sign_request, verify_request};
use scrip_proto::ticket::PairingTicket;
use scrip_proto::{MailboxId, MeshSecret, pow};

const NOW: u64 = 1_800_000_000;

fn mesh(seed: u8) -> MeshSecret {
    MeshSecret::from_bytes([seed; 32])
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 512, ..ProptestConfig::default() })]

    #[test]
    fn frame_decoders_never_panic(bytes in proptest::collection::vec(any::<u8>(), 0..512)) {
        let _ = decode_frame::<SyncFrame>(&bytes);
        let _ = decode_pair_frame(&bytes);
        if let Ok(header) = <[u8; 4]>::try_from(bytes.get(..4).unwrap_or(&[])) {
            let _ = frame_len(header);
        }
    }

    #[test]
    fn ticket_decoder_never_panics(s in ".{0,600}", tail in proptest::collection::vec(any::<u8>(), 0..300)) {
        let _ = PairingTicket::decode(&s);
        let b64 = format!("scrip://pair/{}", String::from_utf8_lossy(&tail));
        let _ = PairingTicket::decode(&b64);
    }

    #[test]
    fn auth_header_parser_never_panics(pk in ".{0,80}", ts in ".{0,30}", sig in ".{0,140}") {
        let _ = SpoolAuth::from_headers(&pk, &ts, &sig);
    }

    #[test]
    fn envelopes_round_trip_and_reject_any_single_bit_flip(
        payload in proptest::collection::vec(any::<u8>(), 0..6000),
        flip in any::<prop::sample::Index>(),
        bit in 0u8..8,
    ) {
        let m = mesh(1);
        let mailbox = m.mailbox_id();
        let sealed = seal(&m.envelope_key(), &mailbox, &payload).map_err(|e| TestCaseError::fail(e.to_string()))?;
        prop_assert_eq!(sealed.len(), sealed_len(payload.len()));
        prop_assert!(is_well_formed(&sealed));
        prop_assert_eq!(open(&m.envelope_key(), &mailbox, &sealed).ok(), Some(payload));
        let mut tampered = sealed.clone();
        let i = flip.index(tampered.len());
        tampered[i] ^= 1 << bit;
        prop_assert!(open(&m.envelope_key(), &mailbox, &tampered).is_err());
    }

    #[test]
    fn arbitrary_bytes_never_open_as_an_envelope(bytes in proptest::collection::vec(any::<u8>(), 0..5000)) {
        let m = mesh(2);
        prop_assert!(open(&m.envelope_key(), &m.mailbox_id(), &bytes).is_err());
    }

    #[test]
    fn signatures_bind_every_field(
        subject in any::<[u8; 32]>(),
        ttl in any::<u64>(),
        audience in "[a-z.]{1,40}",
        other_ttl in any::<u64>(),
    ) {
        let m = mesh(3);
        let scope = RequestScope { audience: &audience, method: SpoolMethod::Put, subject, ttl_secs: ttl };
        let auth = sign_request(&m.mailbox_signing_key(), &scope, NOW).map_err(|e| TestCaseError::fail(e.to_string()))?;
        prop_assert!(verify_request(&auth, &scope, &m.mailbox_id(), NOW).is_ok());
        if other_ttl != ttl {
            let changed = RequestScope { ttl_secs: other_ttl, ..scope };
            prop_assert!(verify_request(&auth, &changed, &m.mailbox_id(), NOW).is_err());
        }
        let foreign = mesh(4).mailbox_id();
        prop_assert!(verify_request(&auth, &scope, &foreign, NOW).is_err());
    }

    #[test]
    fn pow_verify_never_panics(mailbox in any::<[u8; 32]>(), epoch in any::<u64>(), nonce in any::<u64>(), bits in any::<u32>()) {
        let _ = pow::verify(&MailboxId(mailbox), epoch, nonce, bits);
    }

    #[test]
    fn valid_frames_round_trip(data in proptest::collection::vec(any::<u8>(), 0..2000), more in any::<bool>(), name in "[a-zA-Z0-9 ]{0,64}") {
        let frame = SyncFrame::Updates { data, more };
        let wire = encode_frame(&frame).map_err(|e| TestCaseError::fail(e.to_string()))?;
        prop_assert_eq!(decode_frame::<SyncFrame>(&wire[4..]).ok(), Some(frame));
        let pair = PairFrame::Request { token: [5; 16], device_name: name };
        let wire = encode_frame(&pair).map_err(|e| TestCaseError::fail(e.to_string()))?;
        prop_assert!(decode_pair_frame(&wire[4..]).ok() == Some(pair));
    }
}
