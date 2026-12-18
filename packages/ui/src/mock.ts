import {
  ApiError,
  type Device,
  type Item,
  type LinkInfo,
  type PairingHandlers,
  type ScripApi,
  type Status,
} from "./api.js";

const DAY = 86_400_000;
const TTL = 7 * DAY;

export interface MockOptions {
  /** Delay of every call, to make loading states visible. */
  readonly latencyMs?: number;
  readonly now?: () => number;
  /** Starts with a few example clips and a second device. */
  readonly seed?: boolean;
  /** Behaves as if scripd were not running. */
  readonly unreachable?: boolean;
}

/** A {@link ScripApi} over in-memory state, plus hooks to play another device. */
export interface MockApi extends ScripApi {
  /** Adds an item as if it arrived from another device. */
  arrive(item: Item): void;
  /** Changes the scratchpad as if another device edited it. */
  remotePad(text: string): void;
  /** Starts or stops answering, as if scripd went away. */
  setReachable(reachable: boolean): void;
  readonly calls: string[];
}

let counter = 0;

function newId(now: number): string {
  counter += 1;
  const hex = (now * 1000 + counter).toString(16).padStart(12, "0").slice(-12);
  return `0190a1b2-0000-7000-8000-${hex}`;
}

function linkInfo(url: string): LinkInfo {
  const parsed = new URL(url);
  for (const key of [...parsed.searchParams.keys()]) {
    if (key.startsWith("utm_") || key === "fbclid" || key === "gclid") {
      parsed.searchParams.delete(key);
    }
  }
  return {
    url: parsed.toString(),
    rawUrl: url,
    domain: parsed.hostname.replace(/^www\./, ""),
  };
}

function isLoneUrl(text: string): boolean {
  const trimmed = text.trim();
  if (/\s/.test(trimmed)) {
    return false;
  }
  try {
    const url = new URL(trimmed);
    return url.protocol === "http:" || url.protocol === "https:";
  } catch {
    return false;
  }
}

export function createMockApi(options: MockOptions = {}): MockApi {
  const now = options.now ?? Date.now;
  const latency = options.latencyMs ?? 0;
  let reachable = options.unreachable !== true;
  let items: Item[] = [];
  let pad = "";
  let spoolUrl: string | undefined;
  let autoCopyNewest = false;
  let autoAddCopied = false;
  let paired = false;
  let devices: Device[] = [{ nodeId: "a1".repeat(32), name: "arch-laptop", thisDevice: true }];
  /** The running pairing session (as the app's native side tracks it). */
  let pairing: { session: string; resolve: (approve: boolean) => void } | null = null;
  let cancelPairing: { session: string; run: () => void } | null = null;
  const calls: string[] = [];

  if (options.seed === true) {
    const t = now();
    paired = true;
    devices.push({ nodeId: "b2".repeat(32), name: "pixel-8", thisDevice: false });
    pad = "groceries: oat milk, lemons\nreturn library books before Fri";
    const seedItems: Item[] = [
      {
        id: newId(t),
        kind: "link",
        createdAtMs: t - 4 * 60_000,
        expiresAtMs: t - 4 * 60_000 + TTL,
        author: "pixel-8",
        pinned: false,
        pending: false,
        link: linkInfo(
          "https://www.rust-lang.org/learn/get-started?utm_source=newsletter&utm_medium=email",
        ),
      },
      {
        id: newId(t),
        kind: "text",
        createdAtMs: t - 40 * 60_000,
        expiresAtMs: t - 40 * 60_000 + TTL,
        author: "arch-laptop",
        pinned: false,
        pending: false,
        text: "ssh -L 5432:localhost:5432 deploy@10.0.4.12\n# then: psql -h localhost -U app",
      },
      {
        id: newId(t),
        kind: "file",
        createdAtMs: t - 3 * 3_600_000,
        expiresAtMs: t - 3 * 3_600_000 + TTL,
        author: "pixel-8",
        pinned: false,
        pending: false,
        file: {
          name: "boarding-pass.pdf",
          size: 184_320,
          mime: "application/pdf",
          downloaded: false,
        },
      },
      {
        id: newId(t),
        kind: "text",
        createdAtMs: t - 2 * DAY,
        expiresAtMs: t - 2 * DAY + TTL,
        author: "arch-laptop",
        pinned: true,
        pending: false,
        text: "wifi: fridge-5G / the password is on the fridge",
      },
      {
        id: newId(t),
        kind: "file",
        createdAtMs: t - 26 * 3_600_000,
        expiresAtMs: t - 26 * 3_600_000 + TTL,
        author: "arch-laptop",
        pinned: false,
        pending: false,
        file: {
          name: "screenshot-2026-12-12.png",
          size: 2_411_724,
          mime: "image/png",
          downloaded: true,
        },
      },
      {
        id: newId(t),
        kind: "text",
        createdAtMs: t - 5 * DAY,
        expiresAtMs: t - 5 * DAY + TTL,
        author: "pixel-8",
        pinned: false,
        pending: true,
      },
    ];
    items = seedItems;
  }

  async function call<T>(name: string, run: () => T): Promise<T> {
    calls.push(name);
    if (latency > 0) {
      await new Promise((resolve) => setTimeout(resolve, latency));
    }
    if (!reachable) {
      throw new ApiError(
        "unreachable",
        "cannot reach scripd at /run/user/1000/scrip.sock (Connection refused); is it running?",
      );
    }
    return run();
  }

  function find(id: string): Item {
    const item = items.find((i) => i.id === id);
    if (item === undefined) {
      throw new ApiError("failed", `no item matches ${id.slice(-8)}`);
    }
    return item;
  }

  function status(): Status {
    const base = {
      nodeId: devices[0]?.nodeId ?? "",
      deviceName: "arch-laptop",
      paired,
      devices: devices.length,
      items: items.length,
    };
    return spoolUrl === undefined ? base : { ...base, spoolUrl };
  }

  return {
    calls,
    arrive(item) {
      items = [item, ...items];
    },
    remotePad(text) {
      pad = text;
    },
    setReachable(next) {
      reachable = next;
    },
    connect: () => call("connect", status),
    status: () => call("status", status),
    devices: () => call("devices", () => [...devices]),
    removeDevice: (nodeId) =>
      call("removeDevice", () => {
        const found = devices.find((d) => d.nodeId === nodeId && !d.thisDevice);
        if (found === undefined) {
          throw new ApiError("failed", "that device is not in this mesh");
        }
        devices = devices.filter((d) => d !== found);
      }),
    dismissRemovalConflict: () => call("dismissRemovalConflict", () => undefined),
    leaveMesh: () =>
      call("leaveMesh", () => {
        devices = devices.filter((d) => d.thisDevice);
        items = [];
        pad = "";
        spoolUrl = undefined;
        paired = false;
      }),
    feed: (query) =>
      call("feed", () => {
        const q = query?.trim().toLowerCase() ?? "";
        const visible = items.filter((i) => i.pinned || i.expiresAtMs > now());
        if (q === "") {
          return visible;
        }
        return visible.filter((i) =>
          [i.text, i.link?.url, i.link?.domain, i.file?.name].some((v) =>
            v?.toLowerCase().includes(q),
          ),
        );
      }),
    addText: (text) =>
      call("addText", () => {
        if (text.trim() === "") {
          throw new ApiError("failed", "nothing to add");
        }
        const t = now();
        const base = {
          id: newId(t),
          createdAtMs: t,
          expiresAtMs: t + TTL,
          author: "arch-laptop",
          pinned: false,
          pending: false,
        };
        const item: Item = isLoneUrl(text)
          ? { ...base, kind: "link", link: linkInfo(text.trim()) }
          : { ...base, kind: "text", text };
        items = [item, ...items];
        return item;
      }),
    addFiles: () => call("addFiles", () => []),
    pin: (id, pinned) =>
      call("pin", () => {
        const item = find(id);
        items = items.map((i) => (i === item ? { ...i, pinned } : i));
      }),
    burn: (id) =>
      call("burn", () => {
        const item = find(id);
        items = items.filter((i) => i !== item);
      }),
    pad: () => call("pad", () => pad),
    setPad: (text, base) =>
      call("setPad", () => {
        if (base !== undefined && base !== pad) {
          throw new ApiError("conflict", "the scratchpad changed on another device");
        }
        pad = text;
      }),
    sync: () =>
      call("sync", () => ({
        peers: devices
          .filter((d) => !d.thisDevice)
          .map((d) => ({ nodeId: d.nodeId, name: d.name, reached: true })),
      })),
    setSpool: (url) =>
      call("setSpool", () => {
        if (url !== null && !url.startsWith("https://")) {
          throw new ApiError("failed", "the spool URL must use https");
        }
        spoolUrl = url ?? undefined;
      }),
    mobileSettings: () =>
      call("mobileSettings", () => ({
        autoCopyNewest,
        autoAddCopied,
        platform: "android" as const,
      })),
    setAutoCopyNewest: (on) =>
      call("setAutoCopyNewest", () => {
        autoCopyNewest = on;
      }),
    setAutoAddCopied: (on) =>
      call("setAutoAddCopied", () => {
        autoAddCopied = on;
      }),
    saveFile: (id) =>
      call("saveFile", () => {
        const item = find(id);
        return `/home/you/Downloads/${item.file?.name ?? "file"}`;
      }),
    copyText: (text) => call("copyText", () => void text),
    openLink: (url) => call("openLink", () => void url),
    invite: (session: string, handlers: PairingHandlers) =>
      call("invite", () => undefined).then(
        () =>
          new Promise<{ peerName: string }>((resolve, reject) => {
            const timers: ReturnType<typeof setTimeout>[] = [];
            cancelPairing = {
              session,
              run: () => {
                for (const t of timers) clearTimeout(t);
                reject(new ApiError("cancelled", "cancelled"));
              },
            };
            timers.push(
              setTimeout(
                () =>
                  handlers.onTicket?.(
                    "scrip://pair/k5f3x2q9mjw7c4h8d6n1r0tbyzvau3elpgsoi2xq7c9m4k8w1d6n3h5j0r2t7y9b",
                  ),
                Math.max(latency, 300),
              ),
            );
            timers.push(
              setTimeout(() => {
                pairing = {
                  session,
                  resolve: (approve) => {
                    if (approve) {
                      paired = true;
                      devices.push({ nodeId: "c3".repeat(32), name: "pixel-8", thisDevice: false });
                      resolve({ peerName: "pixel-8" });
                    } else {
                      reject(new ApiError("failed", "pairing declined on this device"));
                    }
                  },
                };
                handlers.onConfirm({
                  peerId: "c3".repeat(32),
                  peerName: "pixel-8",
                  code: "482-193",
                });
              }, 2500),
            );
          }),
      ),
    join: (ticket, session, handlers) =>
      call("join", () => {
        if (!ticket.startsWith("scrip://pair/")) {
          throw new ApiError("failed", "this is not a Scrip invite");
        }
      }).then(
        () =>
          new Promise<{ synced: boolean }>((resolve, reject) => {
            cancelPairing = {
              session,
              run: () => reject(new ApiError("cancelled", "cancelled")),
            };
            pairing = {
              session,
              resolve: (approve) => {
                if (approve) {
                  paired = true;
                  resolve({ synced: true });
                } else {
                  reject(new ApiError("failed", "pairing declined on this device"));
                }
              },
            };
            handlers.onConfirm({ peerId: "d4".repeat(32), peerName: "desk", code: "615-027" });
          }),
      ),
    answerPairing: (session, approve) =>
      call("answerPairing", () => {
        const open = pairing;
        if (open?.session !== session) {
          return;
        }
        pairing = null;
        open.resolve(approve);
      }),
    cancelPairing: (session) =>
      call("cancelPairing", () => {
        if (cancelPairing?.session !== session) {
          return;
        }
        pairing = null;
        cancelPairing.run();
        cancelPairing = null;
      }),
  };
}
