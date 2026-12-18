//! Cross-module flows as two devices sharing a mesh and a spool would run them.

use scrip_proto::envelope::{open, seal};
use scrip_proto::frames::{PairFrame, decode_pair_frame, encode_frame, frame_len};
use scrip_proto::spool_auth::{RequestScope, SpoolAuth, SpoolMethod, sign_request, verify_request};
use scrip_proto::ticket::PairingTicket;
use scrip_proto::{
    AdmissionRecord, MailboxId, MeshSecret, OLDER_PAIR_ALPNS, OLDER_SYNC_ALPNS, ProtoError, Result,
    SCRIP_PAIR_ALPN, SCRIP_PAIR_ALPN_V1, SCRIP_SYNC_ALPN, pow,
};

const NOW: u64 = 1_800_000_000;
const AUDIENCE: &str = "spool.test";

fn scope(method: SpoolMethod, subject: [u8; 32]) -> RequestScope<'static> {
    RequestScope {
        audience: AUDIENCE,
        method,
        subject,
        ttl_secs: 0,
    }
}

#[test]
fn protocol_alpns_are_versioned_and_distinct() {
    assert_ne!(SCRIP_SYNC_ALPN, SCRIP_PAIR_ALPN);
    assert!(SCRIP_SYNC_ALPN.starts_with(b"/scrip/"));
    assert_eq!(SCRIP_SYNC_ALPN, b"/scrip/sync/4");
    assert_eq!(SCRIP_PAIR_ALPN, b"/scrip/pair/5");
    // The older protocols are only ever dialled to recognise an outdated peer.
    assert_eq!(SCRIP_PAIR_ALPN_V1, b"/scrip/pair/1");
    assert!(!OLDER_PAIR_ALPNS.contains(&SCRIP_PAIR_ALPN));
    assert!(!OLDER_SYNC_ALPNS.contains(&SCRIP_SYNC_ALPN));
    assert!(OLDER_PAIR_ALPNS.contains(&SCRIP_PAIR_ALPN_V1));
    assert!(OLDER_SYNC_ALPNS.contains(&b"/scrip/sync/1".as_slice()));
}

/// Device A pairs device B, then drops an item to the spool while B is asleep; the spool
/// (which only sees headers and ciphertext) admits it; B later fetches and decrypts.
#[test]
fn pair_then_async_spool_handoff() -> Result<()> {
    // Pairing: A shows a QR ticket, B scans it and receives the mesh secret over the wire.
    let mesh_a = MeshSecret::generate()?;
    let inviter = ed25519_dalek::SigningKey::from_bytes(&[0xA1; 32]);
    let ticket = PairingTicket {
        node_id: [0xA1; 32],
        token: [0x5E; 16],
        expires_at_secs: NOW + 600,
        direct_addrs: vec!["10.0.0.2:4000".into()],
        relay_url: None,
    };
    let scanned = PairingTicket::decode(&ticket.encode()?)?;
    let request = PairFrame::Request {
        token: scanned.token,
        device_name: "phone".into(),
    };
    let request_wire = encode_frame(&request)?;
    let PairFrame::Request { token, .. } = decode_pair_frame(&request_wire[4..])? else {
        return Err(ProtoError::Decode("expected request".into()));
    };
    assert!(ticket.token_matches(&token));
    // The inviter accepted the token and asks its person; the joiner asks its own and answers.
    let proceed = encode_frame(&PairFrame::Proceed)?;
    assert_eq!(decode_pair_frame(&proceed[4..])?, PairFrame::Proceed);
    let decision = encode_frame(&PairFrame::Decision { approve: true })?;
    assert_eq!(
        decode_pair_frame(&decision[4..])?,
        PairFrame::Decision { approve: true }
    );
    let accept = encode_frame(&PairFrame::Accept {
        secrets: vec![(0, *mesh_a.as_bytes())],
        checkpoint: scrip_proto::frames::LedgerCheckpoint {
            epoch: 0,
            chain_hash: [0; 32],
            secret_hash: scrip_proto::removal::secret_hash(mesh_a.as_bytes()),
            members: vec![inviter.verifying_key().to_bytes()],
            revoked: Vec::new(),
        },
        admissions: vec![AdmissionRecord::genesis(
            &inviter,
            scrip_proto::removal::secret_hash(mesh_a.as_bytes()),
            0,
        )?],
        removals: Vec::new(),
        inviter_name: "laptop".into(),
    })?;
    let header: [u8; 4] = accept[..4]
        .try_into()
        .map_err(|_| ProtoError::MalformedEnvelope)?;
    assert_eq!(frame_len(header)?, accept.len() - 4);
    let PairFrame::Accept { secrets, .. } = decode_pair_frame(&accept[4..])? else {
        return Err(ProtoError::Decode("expected accept".into()));
    };
    let mesh_b = MeshSecret::from_bytes(
        secrets
            .first()
            .ok_or_else(|| ProtoError::Decode("no secret".into()))?
            .1,
    );
    assert_eq!(mesh_a.mailbox_id(), mesh_b.mailbox_id());

    // A seals and signs a PUT for the shared mailbox, including first-contact PoW.
    let mailbox = mesh_a.mailbox_id();
    let envelope = seal(
        &mesh_a.envelope_key(),
        &mailbox,
        b"https://example.com/article",
    )?;
    let body_hash = *blake3::hash(&envelope).as_bytes();
    let put = sign_request(
        &mesh_a.mailbox_signing_key(),
        &scope(SpoolMethod::Put, body_hash),
        NOW,
    )?;
    let nonce = pow::solve(&mailbox, pow::epoch_of(NOW), 8).ok_or(ProtoError::InsufficientWork)?;

    // Spool side: parse headers, verify statelessly, check PoW.
    let parsed =
        SpoolAuth::from_headers(&put.pubkey_hex(), &NOW.to_string(), &put.signature_hex())?;
    let addressed = MailboxId::from_hex(&mailbox.to_hex())?;
    verify_request(
        &parsed,
        &scope(SpoolMethod::Put, body_hash),
        &addressed,
        NOW + 30,
    )?;
    pow::verify(&addressed, pow::epoch_of(parsed.timestamp_secs), nonce, 8)?;

    // B wakes up, lists with its own derived key, and decrypts.
    let list = sign_request(
        &mesh_b.mailbox_signing_key(),
        &scope(SpoolMethod::List, [0; 32]),
        NOW + 60,
    )?;
    verify_request(
        &list,
        &scope(SpoolMethod::List, [0; 32]),
        &addressed,
        NOW + 60,
    )?;
    assert_eq!(
        open(&mesh_b.envelope_key(), &addressed, &envelope)?,
        b"https://example.com/article"
    );
    Ok(())
}

#[test]
fn outsider_cannot_write_or_read_mesh_mailbox() -> Result<()> {
    let mesh = MeshSecret::generate()?;
    let outsider = MeshSecret::generate()?;
    let mailbox = mesh.mailbox_id();

    let forged = sign_request(
        &outsider.mailbox_signing_key(),
        &scope(SpoolMethod::Put, [1; 32]),
        NOW,
    )?;
    assert_eq!(
        verify_request(&forged, &scope(SpoolMethod::Put, [1; 32]), &mailbox, NOW),
        Err(ProtoError::MailboxMismatch)
    );

    let envelope = seal(&mesh.envelope_key(), &mailbox, b"private")?;
    assert_eq!(
        open(&outsider.envelope_key(), &mailbox, &envelope),
        Err(ProtoError::Decrypt)
    );
    Ok(())
}

/// A device signs its body, seals it under the epoch's envelope key, and a member opens it,
/// learning which device signed it. A payload signed by anyone else (e.g. an ex-member still
/// holding the mesh secret) opens too, but names that signer, so membership decides.
#[test]
fn signed_spool_payload_through_an_epoch_envelope() -> Result<()> {
    use scrip_proto::spool_payload::{SpoolBody, open_payload, sign_payload};

    let mesh = MeshSecret::generate()?;
    let keys = mesh.spool_keys(0);
    let device = ed25519_dalek::SigningKey::from_bytes(&[0x42; 32]);
    let body = SpoolBody {
        updates: vec![9; 100],
        burned: vec!["0190a1b2-0000-7000-8000-00000000aaaa".into()],
        ..SpoolBody::default()
    };
    let payload = sign_payload(&device, &keys.mailbox_id, 0, NOW, &body.encode()?)?;
    let envelope = seal(&keys.envelope_key, &keys.mailbox_id, &payload)?;

    let opened = open(&keys.envelope_key, &keys.mailbox_id, &envelope)?;
    let signed = open_payload(&keys.mailbox_id, 0, &opened)?;
    assert_eq!(signed.sender, device.verifying_key().to_bytes());
    assert_eq!(SpoolBody::decode(signed.body)?, body);

    // Another epoch's keys cannot open it.
    let next = mesh.spool_keys(1);
    assert_eq!(
        open(&next.envelope_key, &next.mailbox_id, &envelope),
        Err(ProtoError::Decrypt)
    );
    Ok(())
}
