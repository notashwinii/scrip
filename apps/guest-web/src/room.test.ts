/**
 * The room's memory and race rules, against a scripted spool (`fetch` stubbed): what a refresh
 * opens on its own, how much it keeps, and that an item dropped mid-download stays dropped.
 */

import { afterEach, describe, expect, it, vi } from "vitest";
import type { GuestCard } from "./card.js";
import { inlineCrypto, sealCardSync } from "./crypto.js";
import { roomKeys } from "./keys.js";
import { ALWAYS_LOAD_BYTES, Room } from "./room.js";

const key = new Uint8Array(32).fill(5);
const keys = roomKeys(key);
const SPOOL = "https://spool.test";

interface Envelope {
  readonly id: string;
  readonly sealed: Uint8Array;
}

function envelope(card: GuestCard): Envelope {
  const { sealed, id } = sealCardSync(card, keys);
  return { id, sealed };
}

const file = (n: number, size: number): GuestCard => ({
  createdMs: n,
  body: { kind: "file", name: `f${n}.bin`, mime: "", bytes: new Uint8Array(size).fill(n) },
});

/** A spool serving `listed()` and the envelopes in `stored`; `hold` delays chosen downloads. */
function stubSpool(listed: () => Envelope[], hold = new Map<string, Promise<void>>()) {
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input);
    const id = url.split("/").pop() ?? "";
    if (url.endsWith(keys.mailboxHex)) {
      const body = listed().map((e) => ({ id: e.id, size: e.sealed.length, expires_at: 9e9 }));
      return new Response(JSON.stringify(body), { status: 200 });
    }
    await hold.get(id);
    const found = listed().find((e) => e.id === id);
    return found
      ? new Response(found.sealed.slice(), { status: 200 })
      : new Response("", { status: 404 });
  });
  vi.stubGlobal("fetch", fetchMock);
  return fetchMock;
}

function room(extra: Partial<ConstructorParameters<typeof Room>[1]> = {}): Room {
  return new Room(
    { key, expiresAt: Math.floor(Date.now() / 1000) + 600, spool: SPOOL },
    { crypto: inlineCrypto, storage: null, ...extra },
  );
}

afterEach(() => {
  vi.unstubAllGlobals();
});

describe("loopback spools", () => {
  it("accept a plain-http spool only when the page itself is on loopback", () => {
    const link = {
      key,
      expiresAt: Math.floor(Date.now() / 1000) + 600,
      spool: "http://127.0.0.1:8787",
    };
    expect(() => new Room(link, { crypto: inlineCrypto, storage: null })).toThrow();
    expect(
      new Room(link, {
        crypto: inlineCrypto,
        storage: null,
        pageHostname: "127.0.0.1",
      }).spool.audience,
    ).toBe("127.0.0.1:8787");
  });
});

describe("room memory limits", () => {
  it("opens new items only within the refresh budget, tiny ones always", async () => {
    // 64 KiB-bucket envelopes: two fit the budget, the third waits for a tap.
    const big = [1, 2, 3].map((n) => envelope(file(n, 50_000)));
    const tiny = envelope({ createdMs: 9, body: { kind: "text", text: "hi" } });
    expect(tiny.sealed.length).toBeLessThanOrEqual(ALWAYS_LOAD_BYTES);
    stubSpool(() => [...big, tiny]);
    const r = room({ autoLoadBudget: 140_000 });
    await r.refresh();
    const states = r.list().map((i) => i.state);
    expect(states.filter((s) => s === "ready")).toHaveLength(3); // two files and the text
    expect(states.filter((s) => s === "large")).toHaveLength(1);
    const waiting = r.list().find((i) => i.state === "large");
    await r.load(waiting?.id ?? "");
    expect(r.list().every((i) => i.state === "ready")).toBe(true);
  });

  it("drops the oldest opened files beyond the retained cap", async () => {
    const files = [1, 2, 3].map((n) => envelope(file(n, 400_000)));
    stubSpool(() => files);
    const r = room({ autoLoadBudget: 0, maxRetainedBytes: 900_000 });
    await r.refresh();
    for (const f of files) await r.load(f.id);
    expect(r.retainedBytes()).toBeLessThanOrEqual(900_000);
    const byId = new Map(r.list().map((i) => [i.id, i]));
    expect(byId.get(files[0]?.id ?? "")?.state).toBe("large");
    expect(byId.get(files[2]?.id ?? "")?.state).toBe("ready");
  });

  it("never re-adds an item that a refresh removed during its download", async () => {
    const item = envelope(file(1, 2_000_000));
    let present = true;
    let release = () => {};
    const held = new Promise<void>((r) => {
      release = r;
    });
    const hold = new Map([[item.id, held]]);
    const fetchMock = stubSpool(() => (present ? [item] : []), hold);
    const r = room({ autoLoadBudget: 0 });
    await r.refresh();
    const loading = r.load(item.id);
    await vi.waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(2));
    present = false;
    await r.refresh();
    expect(r.list()).toEqual([]);
    present = true; // the bytes still arrive
    release();
    await loading;
    expect(r.list()).toEqual([]);
  });

  it("stops at a closing card and refuses to send", async () => {
    const closed = envelope({ createdMs: 1, body: { kind: "closed" } });
    const text = envelope({ createdMs: 2, body: { kind: "text", text: "x" } });
    stubSpool(() => [closed, text]);
    const r = room();
    await r.refresh();
    expect(r.isClosed()).toBe(true);
    expect(r.list().map((i) => i.card?.body.kind)).toEqual(["text"]);
    await expect(r.send({ createdMs: 3, body: { kind: "text", text: "late" } })).rejects.toThrow(
      /closed/,
    );
  });

  it("leaving cancels everything and forgets the items", async () => {
    const text = envelope({ createdMs: 2, body: { kind: "text", text: "x" } });
    stubSpool(() => [text]);
    const r = room();
    await r.refresh();
    expect(r.list()).toHaveLength(1);
    r.leave();
    expect(r.isLeft()).toBe(true);
    expect(r.list()).toEqual([]);
    await r.refresh();
    expect(r.list()).toEqual([]);
    await expect(r.send({ createdMs: 3, body: { kind: "text", text: "late" } })).rejects.toThrow(
      /left/,
    );
  });
});
