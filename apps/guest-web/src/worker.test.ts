import { describe, expect, it } from "vitest";
import {
  type CryptoOps,
  type WorkerResponse,
  handleWorkerRequest,
  inlineCrypto,
} from "./crypto.js";
import { roomKeys } from "./keys.js";
import { MAX_CLIENT_DIFFICULTY, leadingZeroBits, solvePow } from "./pow.js";

const keys = roomKeys(new Uint8Array(32).fill(7));

function value(r: WorkerResponse): unknown {
  if (!r.ok) throw new Error(r.error);
  return r.value;
}

describe("proof of work", () => {
  it("counts leading zero bits", () => {
    expect(leadingZeroBits(Uint8Array.of(0, 0, 1))).toBe(23);
    expect(leadingZeroBits(Uint8Array.of(0x80))).toBe(0);
    expect(leadingZeroBits(Uint8Array.of(0, 0x0f))).toBe(12);
    expect(leadingZeroBits(new Uint8Array(4))).toBe(32);
  });

  it("solves low difficulties and refuses hostile ones", () => {
    const nonce = solvePow(keys.mailboxId, 3, 10);
    expect(nonce).not.toBeNull();
    expect(solvePow(keys.mailboxId, 3, MAX_CLIENT_DIFFICULTY + 1)).toBeNull();
    expect(solvePow(keys.mailboxId, 3, -1)).toBeNull();
    expect(solvePow(keys.mailboxId, 3, 1.5)).toBeNull();
    expect(solvePow(keys.mailboxId, 3, 24, 10)).toBeNull();
  });
});

describe("crypto worker protocol", () => {
  it("seals, opens and solves through messages, echoing request ids", () => {
    const card = { createdMs: 9, body: { kind: "text", text: "hello" } } as const;
    const sealed = handleWorkerRequest({ id: 1, op: "seal", card, keys });
    expect(sealed.id).toBe(1);
    const s = value(sealed) as { sealed: Uint8Array; id: string };
    const opened = handleWorkerRequest({
      id: 2,
      op: "open",
      sealed: s.sealed,
      envelopeId: s.id,
      keys,
    });
    expect(value(opened)).toEqual(card);
    const pow = handleWorkerRequest({
      id: 3,
      op: "pow",
      mailbox: keys.mailboxId,
      epoch: 1,
      difficulty: 6,
    });
    expect(typeof value(pow)).toBe("number");
  });

  it("reports failures instead of throwing", () => {
    const card = { createdMs: 9, body: { kind: "text", text: "hello" } } as const;
    const s = value(handleWorkerRequest({ id: 1, op: "seal", card, keys })) as {
      sealed: Uint8Array;
      id: string;
    };
    const wrongId = handleWorkerRequest({
      id: 4,
      op: "open",
      sealed: s.sealed,
      envelopeId: "00".repeat(32),
      keys,
    });
    expect(wrongId).toMatchObject({ id: 4, ok: false });
    const other = roomKeys(new Uint8Array(32).fill(8));
    const wrongKey = handleWorkerRequest({
      id: 5,
      op: "open",
      sealed: s.sealed,
      envelopeId: s.id,
      keys: other,
    });
    expect(wrongKey).toMatchObject({ id: 5, ok: false });
    const badCard = handleWorkerRequest({
      id: 6,
      op: "seal",
      card: { createdMs: 1, body: { kind: "link", url: "javascript:alert(1)" } },
      keys,
    });
    expect(badCard).toMatchObject({ id: 6, ok: false });
  });

  it("inline crypto behaves the same", async () => {
    const ops: CryptoOps = inlineCrypto;
    const card = { createdMs: 1, body: { kind: "link", url: "https://example.com" } } as const;
    const s = await ops.sealCard(card, keys);
    await expect(ops.openCard(s.sealed, s.id, keys)).resolves.toEqual(card);
    await expect(ops.openCard(s.sealed.slice(1), s.id, keys)).rejects.toThrow();
  });
});
