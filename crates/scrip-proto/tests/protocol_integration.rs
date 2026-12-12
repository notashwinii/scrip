use scrip_proto::{SCRIP_PAIR_ALPN, SCRIP_SYNC_ALPN, derive_mailbox_id};

#[test]
fn protocol_alpns_are_versioned_and_distinct() {
    assert_ne!(SCRIP_SYNC_ALPN, SCRIP_PAIR_ALPN);
    assert!(SCRIP_SYNC_ALPN.starts_with(b"/scrip/"));
    assert!(SCRIP_PAIR_ALPN.starts_with(b"/scrip/"));
}

#[test]
fn different_verifying_keys_produce_unlinkable_mailbox_ids() {
    let key_a = [0x11u8; 32];
    let key_b = [0x22u8; 32];
    assert_ne!(derive_mailbox_id(&key_a), derive_mailbox_id(&key_b));
}
