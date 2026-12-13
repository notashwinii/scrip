/** The spool client's defences against a hostile or broken spool (`fetch` and XHR stubbed). */

import { afterEach, describe, expect, it, vi } from "vitest";
import { CancelledError, inlineCrypto } from "./crypto.js";
import { roomKeys } from "./keys.js";
import { SpoolClient, SpoolError, readCapped, xhrPut } from "./spool.js";

const keys = roomKeys(new Uint8Array(32).fill(2));
const spool = { base: "https://spool.test", audience: "spool.test" };

afterEach(() => {
  vi.unstubAllGlobals();
});

describe("capped replies", () => {
  it("refuses bodies over the cap, whether or not the length is declared", async () => {
    await expect(readCapped(new Response("x".repeat(100)), 10)).rejects.toThrow(/too large/);
    const declared = new Response("x", { headers: { "content-length": "1000000" } });
    await expect(readCapped(declared, 10)).rejects.toThrow(/too large/);
    expect(await readCapped(new Response("abc"), 10)).toEqual(new Uint8Array([97, 98, 99]));
  });

  it("refuses a huge LIST and still explains a refusal with a huge body", async () => {
    vi.stubGlobal("fetch", async () => new Response("[".padEnd(2 * 1024 * 1024, " ")));
    const client = new SpoolClient(spool, keys, { crypto: inlineCrypto });
    await expect(client.list()).rejects.toThrow(/too large/);
    vi.stubGlobal("fetch", async () => new Response("x".repeat(200_000), { status: 507 }));
    await expect(client.list()).rejects.toThrow("The room is full.");
  });
});

describe("uploads", () => {
  it("give up on proof of work past the time budget, or when cancelled", async () => {
    const put = vi.fn(async () => ({
      status: 428,
      text: '{"error":"pow_required","pow_difficulty":28}',
    }));
    const sealed = new Uint8Array(4137);
    const id = "00".repeat(32);
    const slow = new SpoolClient(spool, keys, { crypto: inlineCrypto, put, powTimeoutMs: -1 });
    await expect(slow.upload(sealed, id, 60)).rejects.toMatchObject({ code: "pow_timeout" });
    const cancel = new AbortController();
    cancel.abort();
    const client = new SpoolClient(spool, keys, { crypto: inlineCrypto, put });
    await expect(client.upload(sealed, id, 60, { signal: cancel.signal })).rejects.toThrow(
      /Cancelled/,
    );
    const stages: string[] = [];
    const cancelLater = new AbortController();
    const ops = {
      ...inlineCrypto,
      solvePow: async () => {
        cancelLater.abort();
        throw new CancelledError();
      },
    };
    const reporting = new SpoolClient(spool, keys, { crypto: ops, put });
    await expect(
      reporting.upload(sealed, id, 60, {
        signal: cancelLater.signal,
        onStage: (s) => stages.push(s),
      }),
    ).rejects.toThrow(CancelledError);
    expect(stages).toEqual(["uploading", "proof-of-work"]);
  });

  it("refuse a redirected XMLHttpRequest reply", async () => {
    class FakeXhr {
      status = 201;
      responseText = "{}";
      responseURL = "https://elsewhere.test/v1/mailbox/x";
      timeout = 0;
      withCredentials = true;
      upload = { addEventListener: () => {} };
      private readonly listeners = new Map<string, () => void>();
      open() {}
      setRequestHeader() {}
      addEventListener(type: string, fn: () => void) {
        this.listeners.set(type, fn);
      }
      send() {
        this.listeners.get("load")?.();
      }
      abort() {}
    }
    vi.stubGlobal("XMLHttpRequest", FakeXhr);
    const signal = new AbortController().signal;
    await expect(
      xhrPut("https://spool.test/v1/mailbox/x", {}, new Uint8Array(1), { signal }),
    ).rejects.toThrow(SpoolError);
    await expect(
      xhrPut("https://spool.test/v1/mailbox/x", {}, new Uint8Array(1), { signal }),
    ).rejects.toThrow(/redirect/);
  });
});
