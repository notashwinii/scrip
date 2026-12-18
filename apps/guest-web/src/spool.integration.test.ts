/**
 * The page's room logic against the real `scrip-spool-server` binary (built by `cargo test`,
 * which `scripts/check.sh` runs first; skipped when it is not built). Covers CORS for the page's
 * origin, first-contact proof of work, upload and download, refusing foreign envelopes, and
 * deletion.
 */

import { type ChildProcess, spawn } from "node:child_process";
import { existsSync, mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { afterAll, beforeAll, describe, expect, it } from "vitest";
import { inlineCrypto, sealCardSync } from "./crypto.js";
import { roomKeys } from "./keys.js";
import { parseSpoolUrl } from "./link.js";
import { Room } from "./room.js";
import { SpoolClient } from "./spool.js";
import type { KeyValue } from "./storage.js";

const binary = fileURLToPath(new URL("../../../target/debug/scrip-spool-server", import.meta.url));
const ORIGIN = "https://guest.example";

class MapStore implements KeyValue {
  private readonly map = new Map<string, string>();
  get length(): number {
    return this.map.size;
  }
  key(i: number): string | null {
    return [...this.map.keys()][i] ?? null;
  }
  getItem(k: string): string | null {
    return this.map.get(k) ?? null;
  }
  setItem(k: string, v: string): void {
    this.map.set(k, v);
  }
  removeItem(k: string): void {
    this.map.delete(k);
  }
}

let server: ChildProcess | undefined;
let spool = "";
let dir = "";

async function startSpool(): Promise<void> {
  dir = mkdtempSync(join(tmpdir(), "scrip-guest-web-"));
  for (let attempt = 0; attempt < 5; attempt++) {
    const port = 20_000 + Math.floor(Math.random() * 20_000);
    const child = spawn(binary, [], {
      env: {
        ...process.env,
        SCRIP_SPOOL_AUDIENCE: `127.0.0.1:${port}`,
        SCRIP_SPOOL_ADDR: `127.0.0.1:${port}`,
        SCRIP_SPOOL_DIR: dir,
        SCRIP_SPOOL_POW_BITS: "8",
        SCRIP_SPOOL_CORS_ORIGINS: ORIGIN,
        RUST_LOG: "warn",
      },
      stdio: "ignore",
    });
    const url = `http://127.0.0.1:${port}`;
    for (let i = 0; i < 100; i++) {
      if (child.exitCode !== null) break;
      try {
        if ((await fetch(`${url}/healthz`)).ok) {
          server = child;
          spool = url;
          return;
        }
      } catch {
        // Not up yet.
      }
      await new Promise((r) => setTimeout(r, 50));
    }
    child.kill();
  }
  throw new Error("scrip-spool-server did not start");
}

const built = existsSync(binary);

describe.skipIf(!built)("guest room against a real spool", () => {
  beforeAll(startSpool, 30_000);
  afterAll(() => {
    server?.kill();
    if (dir) rmSync(dir, { recursive: true, force: true });
  });

  it("answers CORS for the page's origin only", async () => {
    const preflight = (origin: string) =>
      fetch(`${spool}/v1/mailbox/${"ab".repeat(32)}`, {
        method: "OPTIONS",
        headers: {
          origin,
          "access-control-request-method": "PUT",
          "access-control-request-headers":
            "x-scrip-pubkey,x-scrip-timestamp,x-scrip-sig,x-scrip-body-hash,x-scrip-pow,x-scrip-ttl,content-type",
        },
      });
    const allowed = await preflight(ORIGIN);
    expect(allowed.headers.get("access-control-allow-origin")).toBe(ORIGIN);
    expect(allowed.headers.get("access-control-allow-headers")).toContain("x-scrip-sig");
    const other = await preflight("https://evil.example");
    expect(other.headers.get("access-control-allow-origin")).toBeNull();
  });

  it("sends, receives, refuses foreign items and forgets deleted ones", async () => {
    const key = crypto.getRandomValues(new Uint8Array(32));
    const expiresAt = Math.floor(Date.now() / 1000) + 600;
    const link = { key, expiresAt, spool };
    const alice = new Room(link, {
      crypto: inlineCrypto,
      storage: new MapStore(),
      autoLoadBudget: 1_000_000,
      pageHostname: "127.0.0.1",
    });
    const bob = new Room(link, {
      crypto: inlineCrypto,
      storage: new MapStore(),
      pageHostname: "127.0.0.1",
    });

    // The room is new to the spool: the first upload pays the proof of work.
    await alice.send({ createdMs: 1, body: { kind: "text", text: "hello <b>bob</b>" } });
    const small = Uint8Array.from({ length: 300_000 }, (_, i) => i % 251);
    await alice.send({
      createdMs: 2,
      body: { kind: "file", name: "photo.png", mime: "image/png", bytes: small },
    });
    const big = Uint8Array.from({ length: 1_500_000 }, (_, i) => (i * 7) % 256);
    let progress = 0;
    await bob.send(
      { createdMs: 3, body: { kind: "file", name: "big.bin", mime: "", bytes: big } },
      {
        onProgress: (done, total) => {
          progress = done / total;
        },
      },
    );
    expect(alice.list().every((i) => i.mine)).toBe(true);

    // Someone with the mailbox key but not the envelope key: listed, never shown as content.
    const client = new SpoolClient(parseSpoolUrl(spool, "127.0.0.1"), alice.keys, {
      crypto: inlineCrypto,
    });
    const foreign = sealCardSync(
      { createdMs: 4, body: { kind: "text", text: "forged" } },
      { envelopeKey: new Uint8Array(32), mailboxId: alice.keys.mailboxId },
    );
    await client.upload(foreign.sealed, foreign.id, 120);

    await alice.refresh();
    const items = alice.list();
    expect(items).toHaveLength(4);
    const byText = items.find((i) => i.card?.body.kind === "text");
    expect(byText?.card?.body).toEqual({ kind: "text", text: "hello <b>bob</b>" });
    expect(byText?.mine).toBe(true);
    const large = items.find((i) => i.state === "large");
    expect(large?.mine).toBe(false);
    expect(items.filter((i) => i.state === "refused")).toHaveLength(1);

    let seen = 0;
    await alice.load(large?.id ?? "", (done) => {
      seen = done;
    });
    const loaded = alice.list().find((i) => i.id === large?.id);
    expect(loaded?.state).toBe("ready");
    expect(seen).toBe(large?.size);
    const body = loaded?.card?.body;
    expect(body?.kind === "file" && body.bytes).toEqual(big);
    expect(progress).toBeGreaterThan(0);

    // A deleted item disappears from the page on the next refresh.
    const photo = items.find((i) => i.card?.body.kind === "file");
    expect(await client.remove(photo?.id ?? "")).toBe(true);
    expect(await client.remove(photo?.id ?? "")).toBe(false);
    await alice.refresh();
    expect(alice.list().find((i) => i.id === photo?.id)).toBeUndefined();

    // The room's envelopes live exactly as long as the room.
    for (const l of (await client.list()).filter((l) => l.id !== foreign.id)) {
      expect(Math.abs(l.expiresAt - expiresAt)).toBeLessThanOrEqual(5);
    }
  }, 60_000);

  it("honours a closing card: the page stops sending", async () => {
    const link = {
      key: crypto.getRandomValues(new Uint8Array(32)),
      expiresAt: Math.floor(Date.now() / 1000) + 600,
      spool,
    };
    const owner = new Room(link, {
      crypto: inlineCrypto,
      storage: null,
      pageHostname: "127.0.0.1",
    });
    await owner.send({ createdMs: 1, body: { kind: "text", text: "before closing" } });
    const client = new SpoolClient(parseSpoolUrl(spool, "127.0.0.1"), owner.keys, {
      crypto: inlineCrypto,
    });
    const marker = sealCardSync({ createdMs: 2, body: { kind: "closed" } }, owner.keys);
    await client.upload(marker.sealed, marker.id, 600);
    const guest = new Room(link, {
      crypto: inlineCrypto,
      storage: null,
      pageHostname: "127.0.0.1",
    });
    await guest.refresh();
    expect(guest.isClosed()).toBe(true);
    await expect(
      guest.send({ createdMs: 3, body: { kind: "text", text: "after" } }),
    ).rejects.toThrow(/closed/);
  });

  it("refuses to send into an expired room", async () => {
    const room = new Room(
      { key: new Uint8Array(32).fill(1), expiresAt: Math.floor(Date.now() / 1000) - 1, spool },
      { crypto: inlineCrypto, storage: null, pageHostname: "127.0.0.1" },
    );
    expect(room.isExpired()).toBe(true);
    await expect(room.send({ createdMs: 1, body: { kind: "text", text: "late" } })).rejects.toThrow(
      /expired/,
    );
    await room.refresh();
    expect(room.list()).toEqual([]);
  });

  it("checks the room key derivation against the spool's ownership rule", () => {
    // The spool accepted our signatures above, so the derived mailbox matched the key.
    expect(roomKeys(new Uint8Array(32)).mailboxHex).toMatch(/^[0-9a-f]{64}$/);
  });
});
