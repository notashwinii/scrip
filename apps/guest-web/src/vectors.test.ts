/**
 * Cross-language parity: every value here was computed by the Rust implementation
 * (`scrip-proto` guest.rs tests, which assert the same file), and the page must reproduce it
 * byte for byte.
 */

import { blake3 } from "@noble/hashes/blake3.js";
import { describe, expect, it } from "vitest";
import vectors from "../../../crates/scrip-proto/tests/vectors/guest-v1.json";
import { type SpoolMethod, signRequest, signingMessage } from "./auth.js";
import { base64urlEncode, fromHex, toHex } from "./bytes.js";
import { concat, u64be, u64le, utf8 } from "./bytes.js";
import { type GuestCard, decodeCard, encodeCard } from "./card.js";
import { bucketSize, open, sealWithNonce } from "./envelope.js";
import { mailboxIdFromPubkey, roomKeys } from "./keys.js";
import { buildLink, parseLink } from "./link.js";
import { sanitizeFileName } from "./names.js";
import { epochOf, leadingZeroBits, solvePow } from "./pow.js";

const roomKey = fromHex(vectors.room_key);

function vectorCard(v: (typeof vectors.cards)[number]): GuestCard {
  if ("text" in v) return { createdMs: v.created_ms, body: { kind: "text", text: String(v.text) } };
  if ("link" in v) return { createdMs: v.created_ms, body: { kind: "link", url: String(v.link) } };
  if ("closed" in v) return { createdMs: v.created_ms, body: { kind: "closed" } };
  if ("file_name" in v && "mime" in v && "bytes" in v) {
    return {
      createdMs: v.created_ms,
      body: {
        kind: "file",
        name: String(v.file_name),
        mime: String(v.mime),
        bytes: fromHex(String(v.bytes)),
      },
    };
  }
  throw new Error("unknown card vector");
}

describe("room keys", () => {
  it("derive the same envelope key, mailbox key and mailbox id as Rust", () => {
    const keys = roomKeys(roomKey);
    expect(toHex(keys.envelopeKey)).toBe(vectors.room.envelope_key);
    expect(toHex(keys.publicKey)).toBe(vectors.room.mailbox_pubkey);
    expect(keys.mailboxHex).toBe(vectors.room.mailbox_id);
    expect(toHex(mailboxIdFromPubkey(keys.publicKey))).toBe(vectors.room.mailbox_id);
    expect(base64urlEncode(roomKey)).toBe(vectors.room_key_base64url);
  });

  it("never coincide with a mesh's keys from the same bytes", () => {
    const keys = roomKeys(roomKey);
    expect(toHex(keys.envelopeKey)).not.toBe(vectors.mesh_from_same_bytes.envelope_key);
    expect(keys.mailboxHex).not.toBe(vectors.mesh_from_same_bytes.mailbox_id);
  });

  it("refuse keys of the wrong length", () => {
    expect(() => roomKeys(new Uint8Array(31))).toThrow();
  });
});

describe("links", () => {
  it("build and parse exactly like Rust", () => {
    const link = { key: roomKey, expiresAt: vectors.link.expires_at, spool: vectors.link.spool };
    expect(buildLink(vectors.link.web, link)).toBe(vectors.link.url);
    const parsed = parseLink(vectors.link.url);
    expect(toHex(parsed.key)).toBe(vectors.room_key);
    expect(parsed.expiresAt).toBe(vectors.link.expires_at);
    expect(parsed.spool).toBe(vectors.link.spool);
  });
});

describe("link expiry bounds", () => {
  for (const [value, accepted] of vectors.link.expiry_bounds) {
    it(`${accepted ? "accepts" : "refuses"} e=${value}`, () => {
      const fragment = `k=${vectors.room_key_base64url}&e=${value}&s=https%3A%2F%2Fa`;
      if (accepted) expect(parseLink(fragment).expiresAt).toBe(Number(value));
      else expect(() => parseLink(fragment)).toThrow();
    });
  }
});

describe("cards", () => {
  for (const v of vectors.cards) {
    it(`encode and decode the ${v.name} vector`, () => {
      const card = vectorCard(v);
      expect(toHex(encodeCard(card))).toBe(v.encoded);
      expect(decodeCard(fromHex(v.encoded))).toEqual(card);
    });
  }
});

describe("envelopes", () => {
  it("seal with a fixed nonce to the same bytes and open them", () => {
    const keys = roomKeys(roomKey);
    const payload = fromHex(vectors.envelope.payload);
    const sealed = sealWithNonce(
      keys.envelopeKey,
      keys.mailboxId,
      payload,
      fromHex(vectors.envelope.nonce),
    );
    expect(toHex(sealed)).toBe(vectors.envelope.sealed);
    expect(toHex(open(keys.envelopeKey, keys.mailboxId, fromHex(vectors.envelope.sealed)))).toBe(
      vectors.envelope.payload,
    );
  });

  it("refuse tampering, the wrong mailbox and the wrong key", () => {
    const keys = roomKeys(roomKey);
    const sealed = fromHex(vectors.envelope.sealed);
    const flipped = sealed.slice();
    flipped[flipped.length - 1] = (flipped[flipped.length - 1] ?? 0) ^ 1;
    expect(() => open(keys.envelopeKey, keys.mailboxId, flipped)).toThrow();
    expect(() => open(keys.envelopeKey, new Uint8Array(32), sealed)).toThrow();
    expect(() => open(new Uint8Array(32), keys.mailboxId, sealed)).toThrow();
    expect(() =>
      open(keys.envelopeKey, keys.mailboxId, sealed.subarray(0, sealed.length - 1)),
    ).toThrow();
    expect(() => open(keys.envelopeKey, keys.mailboxId, new Uint8Array(0))).toThrow();
  });

  it("pad to the same buckets", () => {
    for (const [framed, bucket] of vectors.buckets) {
      expect(bucketSize(framed ?? 0)).toBe(bucket);
    }
  });
});

describe("request signatures", () => {
  for (const r of vectors.auth.requests) {
    it(`sign ${r.method} like Rust`, () => {
      const keys = roomKeys(roomKey);
      const scope = {
        audience: vectors.auth.audience,
        method: r.method as SpoolMethod,
        subject: fromHex(r.subject),
        ttlSecs: r.ttl_secs,
      };
      const headers = signRequest(keys.seed, scope, r.timestamp);
      expect(headers["x-scrip-pubkey"]).toBe(r.pubkey);
      expect(headers["x-scrip-timestamp"]).toBe(String(r.timestamp));
      expect(headers["x-scrip-sig"]).toBe(r.signature);
      // The message layout, spelled out once more.
      const expected = concat(
        utf8("scrip-spool-auth-v1"),
        Uint8Array.of(vectors.auth.audience.length),
        utf8(vectors.auth.audience),
        Uint8Array.of({ put: 1, list: 2, get: 3, delete: 4 }[r.method as SpoolMethod]),
        fromHex(vectors.auth.mailbox_id),
        fromHex(r.subject),
        u64be(r.ttl_secs),
        u64be(r.timestamp),
      );
      expect(toHex(signingMessage(scope, keys.mailboxId, r.timestamp))).toBe(toHex(expected));
    });
  }
});

describe("proof of work", () => {
  for (const p of vectors.pow) {
    it(`finds the same first nonce at ${p.difficulty} bits`, () => {
      expect(solvePow(fromHex(p.mailbox_id), p.epoch, p.difficulty)).toBe(p.nonce);
      const digest = blake3(
        concat(utf8("scrip-pow-v1"), fromHex(p.mailbox_id), u64be(p.epoch), u64le(p.nonce)),
      );
      expect(leadingZeroBits(digest)).toBeGreaterThanOrEqual(p.difficulty);
    });
  }

  it("uses the same epochs", () => {
    expect(epochOf(1_800_000_000)).toBe(vectors.pow[0]?.epoch);
  });
});

describe("file names", () => {
  for (const [input, expected] of vectors.sanitize) {
    it(`sanitize ${JSON.stringify(input).slice(0, 40)}`, () => {
      expect(sanitizeFileName(input ?? "")).toBe(expected);
    });
  }
});
