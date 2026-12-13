/**
 * Bucket-padded XChaCha20-Poly1305 envelopes, byte for byte like `scrip_proto::envelope`.
 *
 * Wire layout: `version (1) || nonce (24) || ciphertext+tag`. The plaintext is
 * `len (u32 LE) || payload || zero padding` up to a bucket (4 KiB, 64 KiB, 256 KiB, 1 MiB, then
 * whole MiB), and the AAD is `version || mailbox_id`.
 */

import { xchacha20poly1305 } from "@noble/ciphers/chacha.js";
import { concat } from "./bytes.js";

export const ENVELOPE_VERSION = 1;
const MIB = 1024 * 1024;
export const MAX_ENVELOPE_PAYLOAD = 25 * MIB;
const NONCE_LEN = 24;
const TAG_LEN = 16;
const LEN_PREFIX = 4;
const HEADER_LEN = 1 + NONCE_LEN;
const SMALL_BUCKETS = [4 * 1024, 64 * 1024, 256 * 1024, MIB] as const;

export function bucketSize(framedLen: number): number {
  for (const bucket of SMALL_BUCKETS) {
    if (framedLen <= bucket) {
      return bucket;
    }
  }
  return Math.ceil(framedLen / MIB) * MIB;
}

export function sealedLen(payloadLen: number): number {
  return HEADER_LEN + bucketSize(LEN_PREFIX + payloadLen) + TAG_LEN;
}

export function maxSealedLen(): number {
  return sealedLen(MAX_ENVELOPE_PAYLOAD);
}

/** Whether `len` is exactly one bucket plus header and tag (checked before any work). */
export function isWellFormedLen(len: number): boolean {
  const padded = len - HEADER_LEN - TAG_LEN;
  return (
    Number.isSafeInteger(len) &&
    len <= maxSealedLen() &&
    padded > 0 &&
    bucketSize(padded) === padded
  );
}

function aad(mailbox: Uint8Array): Uint8Array {
  return concat(Uint8Array.of(ENVELOPE_VERSION), mailbox);
}

/** Seals with a caller-chosen nonce: known-answer tests only (never reuse a nonce). */
export function sealWithNonce(
  key: Uint8Array,
  mailbox: Uint8Array,
  payload: Uint8Array,
  nonce: Uint8Array,
): Uint8Array {
  if (payload.length > MAX_ENVELOPE_PAYLOAD) {
    throw new Error("payload too large for one envelope");
  }
  if (nonce.length !== NONCE_LEN) {
    throw new Error("nonce must be 24 bytes");
  }
  const padded = new Uint8Array(bucketSize(LEN_PREFIX + payload.length));
  new DataView(padded.buffer).setUint32(0, payload.length, true);
  padded.set(payload, LEN_PREFIX);
  // Encrypt straight into the envelope, after its header: no extra copy of up to 26 MiB.
  const out = new Uint8Array(HEADER_LEN + padded.length + TAG_LEN);
  out[0] = ENVELOPE_VERSION;
  out.set(nonce, 1);
  xchacha20poly1305(key, nonce, aad(mailbox)).encrypt(padded, out.subarray(HEADER_LEN));
  return out;
}

export function seal(key: Uint8Array, mailbox: Uint8Array, payload: Uint8Array): Uint8Array {
  return sealWithNonce(key, mailbox, payload, crypto.getRandomValues(new Uint8Array(NONCE_LEN)));
}

/** Decrypts and unpads; throws on anything malformed, foreign or tampered with. */
export function open(key: Uint8Array, mailbox: Uint8Array, envelope: Uint8Array): Uint8Array {
  if (envelope[0] !== ENVELOPE_VERSION) {
    throw new Error("unsupported or empty envelope");
  }
  if (!isWellFormedLen(envelope.length)) {
    throw new Error("malformed envelope");
  }
  const nonce = envelope.subarray(1, HEADER_LEN);
  const padded = xchacha20poly1305(key, nonce, aad(mailbox)).decrypt(envelope.subarray(HEADER_LEN));
  const len = new DataView(padded.buffer, padded.byteOffset, padded.byteLength).getUint32(0, true);
  if (len > MAX_ENVELOPE_PAYLOAD || LEN_PREFIX + len > padded.length) {
    throw new Error("malformed envelope");
  }
  for (let i = LEN_PREFIX + len; i < padded.length; i++) {
    if (padded[i] !== 0) {
      throw new Error("malformed envelope");
    }
  }
  // A view, not a copy: the card decoder copies out what it keeps.
  return padded.subarray(LEN_PREFIX, LEN_PREFIX + len);
}
