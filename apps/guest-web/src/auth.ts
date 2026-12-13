/**
 * Spool request signatures, byte for byte like `scrip_proto::spool_auth`:
 *
 *   msg = "scrip-spool-auth-v1" || u8 audience_len || audience || u8 method_tag
 *         || mailbox_id (32) || subject (32) || ttl_secs_be64 || timestamp_be64
 */

import { ed25519 } from "@noble/curves/ed25519.js";
import { concat, toHex, u64be, utf8 } from "./bytes.js";
import { mailboxIdFromPubkey } from "./keys.js";

const DOMAIN = utf8("scrip-spool-auth-v1");

export type SpoolMethod = "put" | "list" | "get" | "delete";

const METHOD_TAG: Record<SpoolMethod, number> = { put: 1, list: 2, get: 3, delete: 4 };

export interface RequestScope {
  /** The spool URL's host name. */
  readonly audience: string;
  readonly method: SpoolMethod;
  /** BLAKE3(body) for PUT, the envelope id for GET/DELETE, 32 zero bytes for LIST. */
  readonly subject: Uint8Array;
  /** The `X-Scrip-TTL` value for PUT, else 0. */
  readonly ttlSecs: number;
}

export function signingMessage(
  scope: RequestScope,
  mailbox: Uint8Array,
  timestamp: number,
): Uint8Array {
  const audience = utf8(scope.audience);
  if (audience.length > 255) {
    throw new Error("spool host name is too long");
  }
  if (scope.subject.length !== 32 || mailbox.length !== 32) {
    throw new Error("subject and mailbox are 32 bytes");
  }
  return concat(
    DOMAIN,
    Uint8Array.of(audience.length),
    audience,
    Uint8Array.of(METHOD_TAG[scope.method]),
    mailbox,
    scope.subject,
    u64be(scope.ttlSecs),
    u64be(timestamp),
  );
}

export interface SignedHeaders {
  readonly "x-scrip-pubkey": string;
  readonly "x-scrip-timestamp": string;
  readonly "x-scrip-sig": string;
}

/** Signs a request with the mailbox key `seed` at unix time `timestamp`. */
export function signRequest(
  seed: Uint8Array,
  scope: RequestScope,
  timestamp: number,
): SignedHeaders {
  const publicKey = ed25519.getPublicKey(seed);
  const message = signingMessage(scope, mailboxIdFromPubkey(publicKey), timestamp);
  return {
    "x-scrip-pubkey": toHex(publicKey),
    "x-scrip-timestamp": String(timestamp),
    "x-scrip-sig": toHex(ed25519.sign(message, seed)),
  };
}
