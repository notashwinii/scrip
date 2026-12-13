/**
 * Guest room keys, derived exactly like `scrip_proto::guest::GuestRoomKey::keys`:
 *
 *   envelope_key = BLAKE3_derive_key("scrip-guest-room-envelope-v1 2026-12-13", room_key)
 *   mailbox_seed = BLAKE3_derive_key("scrip-guest-room-mailbox-auth-v1 2026-12-13", room_key)
 *   mailbox_id   = BLAKE3_derive_key("scrip-mailbox-id-v1 2026-12-12", Ed25519_pub(mailbox_seed))
 */

import { ed25519 } from "@noble/curves/ed25519.js";
import { blake3 } from "@noble/hashes/blake3.js";
import { toHex, utf8 } from "./bytes.js";

export const ROOM_ENVELOPE_CONTEXT = "scrip-guest-room-envelope-v1 2026-12-13";
export const ROOM_MAILBOX_AUTH_CONTEXT = "scrip-guest-room-mailbox-auth-v1 2026-12-13";
export const MAILBOX_ID_CONTEXT = "scrip-mailbox-id-v1 2026-12-12";

/** BLAKE3 in key-derivation mode with a UTF-8 context string. */
export function deriveKey(context: string, input: Uint8Array): Uint8Array {
  return blake3(input, { context: utf8(context) });
}

export function mailboxIdFromPubkey(publicKey: Uint8Array): Uint8Array {
  return deriveKey(MAILBOX_ID_CONTEXT, publicKey);
}

export interface RoomKeys {
  readonly envelopeKey: Uint8Array;
  /** Ed25519 secret key (seed) that owns the room's spool mailbox. */
  readonly seed: Uint8Array;
  readonly publicKey: Uint8Array;
  readonly mailboxId: Uint8Array;
  readonly mailboxHex: string;
}

export function roomKeys(roomKey: Uint8Array): RoomKeys {
  if (roomKey.length !== 32) {
    throw new Error("a room key is 32 bytes");
  }
  const seed = deriveKey(ROOM_MAILBOX_AUTH_CONTEXT, roomKey);
  const publicKey = ed25519.getPublicKey(seed);
  const mailboxId = mailboxIdFromPubkey(publicKey);
  return {
    envelopeKey: deriveKey(ROOM_ENVELOPE_CONTEXT, roomKey),
    seed,
    publicKey,
    mailboxId,
    mailboxHex: toHex(mailboxId),
  };
}
