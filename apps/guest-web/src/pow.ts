/**
 * First-contact proof of work, like `scrip_proto::pow`: find the first nonce whose
 * `BLAKE3("scrip-pow-v1" || mailbox_id || epoch_be64 || nonce_le64)` has `difficulty` leading
 * zero bits. Runs in a Web Worker in the page (see `crypto.worker.ts`).
 */

import { blake3 } from "@noble/hashes/blake3.js";
import { concat, u64be, utf8 } from "./bytes.js";

export const MAX_CLIENT_DIFFICULTY = 28;
export const POW_EPOCH_SECS = 24 * 60 * 60;
/** Longest the page grinds before giving up (the Rust client's `POW_TIMEOUT`). */
export const POW_TIMEOUT_MS = 60_000;
/** Nonces tried between clock checks. */
const CHECK_EVERY = 8192;
const CONTEXT = utf8("scrip-pow-v1");

export function epochOf(timestampSecs: number): number {
  return Math.floor(timestampSecs / POW_EPOCH_SECS);
}

export function leadingZeroBits(digest: Uint8Array): number {
  let bits = 0;
  for (const byte of digest) {
    if (byte === 0) {
      bits += 8;
      continue;
    }
    return bits + Math.clz32(byte) - 24;
  }
  return bits;
}

/**
 * The first nonce meeting `difficulty`, or `null` when the difficulty is above what clients
 * grind, `limit` nonces were tried, or the clock passed `deadlineMs` (ms since the epoch).
 */
export function solvePow(
  mailbox: Uint8Array,
  epoch: number,
  difficulty: number,
  limit = Number.MAX_SAFE_INTEGER,
  deadlineMs = Number.POSITIVE_INFINITY,
): number | null {
  if (!Number.isInteger(difficulty) || difficulty < 0 || difficulty > MAX_CLIENT_DIFFICULTY) {
    return null;
  }
  const input = concat(CONTEXT, mailbox, u64be(epoch), new Uint8Array(8));
  const view = new DataView(input.buffer);
  const at = input.length - 8;
  for (let nonce = 0; nonce < limit; nonce++) {
    if (nonce % CHECK_EVERY === 0 && Date.now() > deadlineMs) {
      return null;
    }
    // Little-endian u64; nonces stay far below 2^53.
    view.setUint32(at, nonce >>> 0, true);
    view.setUint32(at + 4, Math.floor(nonce / 2 ** 32), true);
    if (leadingZeroBits(blake3(input)) >= difficulty) {
      return nonce;
    }
  }
  return null;
}
