/**
 * The Blind Spool's HTTP API from the browser (like `scrip_core::spool::http`): signed LIST,
 * GET, PUT and DELETE on one room's mailbox, with bounded replies, proof of work on a room's
 * first upload, and progress for large transfers. Requests carry no cookies or credentials.
 */

import { type RequestScope, type SpoolMethod, signRequest } from "./auth.js";
import { fromHex, ownedCopy } from "./bytes.js";
import type { CryptoOps } from "./crypto.js";
import { isWellFormedLen, maxSealedLen } from "./envelope.js";
import type { RoomKeys } from "./keys.js";
import type { SpoolUrl } from "./link.js";
import { MAX_CLIENT_DIFFICULTY, epochOf } from "./pow.js";

export interface Listed {
  /** Hex BLAKE3 of the envelope. */
  readonly id: string;
  readonly size: number;
  readonly expiresAt: number;
}

export class SpoolError extends Error {
  override readonly name = "SpoolError";
  constructor(
    message: string,
    readonly status: number,
    readonly code: string,
  ) {
    super(message);
  }
}

export interface HttpReply {
  readonly status: number;
  readonly text: string;
}

export type Progress = (done: number, total: number) => void;

/** Sends a PUT (a separate hook so the page can report upload progress). */
export type PutTransport = (
  url: string,
  headers: Record<string, string>,
  body: Uint8Array,
  onProgress?: Progress,
) => Promise<HttpReply>;

const MAX_SMALL_REPLY = 64 * 1024;
const MAX_LIST_REPLY = 1024 * 1024;
const MAX_LISTED = 1000;
const ZERO = new Uint8Array(32);

/** Time allowed for a request moving `bytes`: 30 s plus 32 KiB/s (like the Rust client). */
export function transferTimeoutMs(bytes: number): number {
  return 30_000 + Math.ceil(bytes / 32);
}

/** PUT through `fetch` (no upload progress in browsers: it reports only completion). */
export const fetchPut: PutTransport = async (url, headers, body, onProgress) => {
  const resp = await fetch(url, {
    method: "PUT",
    headers,
    body: ownedCopy(body),
    credentials: "omit",
    redirect: "error",
    referrerPolicy: "no-referrer",
    signal: AbortSignal.timeout(transferTimeoutMs(body.length)),
  });
  onProgress?.(body.length, body.length);
  return { status: resp.status, text: (await resp.text()).slice(0, MAX_SMALL_REPLY) };
};

/** PUT through XMLHttpRequest, the one browser API that reports upload progress. */
export const xhrPut: PutTransport = (url, headers, body, onProgress) =>
  new Promise((resolve, reject) => {
    const xhr = new XMLHttpRequest();
    xhr.open("PUT", url);
    xhr.withCredentials = false;
    xhr.timeout = transferTimeoutMs(body.length);
    for (const [name, value] of Object.entries(headers)) xhr.setRequestHeader(name, value);
    xhr.upload.addEventListener("progress", (e) => {
      if (onProgress && e.lengthComputable) onProgress(e.loaded, e.total);
    });
    xhr.addEventListener("load", () =>
      resolve({ status: xhr.status, text: String(xhr.responseText).slice(0, MAX_SMALL_REPLY) }),
    );
    xhr.addEventListener("error", () =>
      reject(new SpoolError("cannot reach the spool", 0, "network")),
    );
    xhr.addEventListener("timeout", () =>
      reject(new SpoolError("the upload timed out", 0, "timeout")),
    );
    xhr.send(new Blob([ownedCopy(body)]));
  });

function errorCode(text: string): { code: string; pow: number | null } {
  try {
    const parsed: unknown = JSON.parse(text);
    if (parsed && typeof parsed === "object") {
      const rec = parsed as Record<string, unknown>;
      const code =
        typeof rec.error === "string" ? rec.error.replace(/[^a-z_]/g, "").slice(0, 32) : "";
      const pow = typeof rec.pow_difficulty === "number" ? rec.pow_difficulty : null;
      return { code, pow };
    }
  } catch {
    // Not JSON: fall through.
  }
  return { code: "", pow: null };
}

/** A person-readable reason for a refusal. */
export function refusalMessage(status: number, code: string): string {
  switch (status) {
    case 401:
      return "The spool refused the request. Check that this device's clock is right.";
    case 404:
    case 410:
      return "That item is gone from the room.";
    case 413:
      return "That item is too large for the room.";
    case 507:
      return "The room is full.";
    case 503:
      return code === "spool_full" ? "The spool is full." : "The spool is busy. Try again soon.";
    case 408:
    case 429:
      return "The spool is busy. Try again soon.";
    default:
      return `The spool answered ${status}${code ? ` (${code})` : ""}.`;
  }
}

export interface SpoolClientOptions {
  readonly crypto: CryptoOps;
  /** Unix seconds now (tests inject a clock). */
  readonly now?: () => number;
  readonly put?: PutTransport;
}

export class SpoolClient {
  private readonly now: () => number;
  private readonly put: PutTransport;

  constructor(
    readonly spool: SpoolUrl,
    readonly keys: RoomKeys,
    private readonly options: SpoolClientOptions,
  ) {
    this.now = options.now ?? (() => Math.floor(Date.now() / 1000));
    this.put = options.put ?? fetchPut;
  }

  private url(id?: string): string {
    const base = `${this.spool.base}/v1/mailbox/${this.keys.mailboxHex}`;
    return id === undefined ? base : `${base}/${id}`;
  }

  private headers(method: SpoolMethod, subject: Uint8Array, ttlSecs: number, timestamp: number) {
    const scope: RequestScope = { audience: this.spool.audience, method, subject, ttlSecs };
    return { ...signRequest(this.keys.seed, scope, timestamp) };
  }

  private async get(
    url: string,
    headers: Record<string, string>,
    bytes: number,
  ): Promise<Response> {
    try {
      return await fetch(url, {
        headers,
        credentials: "omit",
        redirect: "error",
        referrerPolicy: "no-referrer",
        cache: "no-store",
        // Covers reading the body too, so a stalled spool cannot hang the page's polling.
        signal: AbortSignal.timeout(transferTimeoutMs(bytes)),
      });
    } catch {
      throw new SpoolError("Cannot reach the spool.", 0, "network");
    }
  }

  private async refusal(resp: Response): Promise<SpoolError> {
    const { code } = errorCode((await resp.text()).slice(0, MAX_SMALL_REPLY));
    return new SpoolError(refusalMessage(resp.status, code), resp.status, code);
  }

  /** The room's live envelopes. */
  async list(): Promise<Listed[]> {
    const resp = await this.get(
      this.url(),
      this.headers("list", ZERO, 0, this.now()),
      MAX_LIST_REPLY,
    );
    if (!resp.ok) throw await this.refusal(resp);
    if (Number(resp.headers.get("content-length") ?? 0) > MAX_LIST_REPLY) {
      throw new SpoolError("The spool's reply is too large.", 200, "");
    }
    const text = await resp.text();
    if (text.length > MAX_LIST_REPLY)
      throw new SpoolError("The spool's reply is too large.", 200, "");
    const parsed: unknown = JSON.parse(text);
    if (!Array.isArray(parsed)) throw new SpoolError("The spool's reply is malformed.", 200, "");
    const out: Listed[] = [];
    for (const entry of parsed.slice(0, MAX_LISTED)) {
      if (!entry || typeof entry !== "object") continue;
      const rec = entry as Record<string, unknown>;
      const { id, size } = rec;
      const expiresAt = rec.expires_at;
      if (
        typeof id === "string" &&
        /^[0-9a-f]{64}$/.test(id) &&
        typeof size === "number" &&
        Number.isSafeInteger(size) &&
        typeof expiresAt === "number" &&
        Number.isSafeInteger(expiresAt)
      ) {
        out.push({ id, size, expiresAt });
      }
    }
    return out;
  }

  /**
   * Downloads one envelope of exactly its listed size (the caller checks its hash), or `null`
   * when it is gone.
   */
  async download(listed: Listed, onProgress?: Progress): Promise<Uint8Array | null> {
    if (!isWellFormedLen(listed.size)) {
      throw new SpoolError("The spool listed an item of an impossible size.", 200, "");
    }
    const resp = await this.get(
      this.url(listed.id),
      this.headers("get", fromHex(listed.id), 0, this.now()),
      listed.size,
    );
    if (resp.status === 404 || resp.status === 410) return null;
    if (!resp.ok) throw await this.refusal(resp);
    const out = new Uint8Array(listed.size);
    let done = 0;
    const reader = resp.body?.getReader();
    if (!reader) throw new SpoolError("The download failed.", resp.status, "");
    for (;;) {
      let chunk: ReadableStreamReadResult<Uint8Array>;
      try {
        chunk = await reader.read();
      } catch {
        throw new SpoolError("The download stalled or was cut off.", resp.status, "network");
      }
      const { done: finished, value } = chunk;
      if (finished) break;
      if (done + value.length > out.length) {
        await reader.cancel();
        throw new SpoolError("The spool sent more than it listed.", resp.status, "");
      }
      out.set(value, done);
      done += value.length;
      onProgress?.(done, out.length);
    }
    if (done !== out.length) throw new SpoolError("The download was cut short.", resp.status, "");
    return out;
  }

  /**
   * Uploads a sealed envelope (`id` = its hex BLAKE3) to live `ttlSecs`, solving the spool's
   * proof of work if it asks (a room's first upload).
   */
  async upload(
    sealed: Uint8Array,
    id: string,
    ttlSecs: number,
    onProgress?: Progress,
  ): Promise<void> {
    if (sealed.length > maxSealedLen())
      throw new SpoolError("That item is too large.", 0, "too_large");
    let nonce: { epoch: number; value: number } | null = null;
    for (let attempt = 0; attempt < 3; attempt++) {
      const now = this.now();
      const headers: Record<string, string> = {
        ...this.headers("put", fromHex(id), ttlSecs, now),
        "x-scrip-body-hash": id,
        "x-scrip-ttl": String(ttlSecs),
        "content-type": "application/octet-stream",
      };
      if (nonce && nonce.epoch === epochOf(now)) headers["x-scrip-pow"] = String(nonce.value);
      let reply: HttpReply;
      try {
        reply = await this.put(this.url(), headers, sealed, onProgress);
      } catch (e) {
        if (e instanceof SpoolError) throw e;
        throw new SpoolError("Cannot reach the spool.", 0, "network");
      }
      if (reply.status === 201) return;
      const { code, pow } = errorCode(reply.text);
      if (reply.status === 428 && pow !== null && attempt < 2) {
        if (pow > MAX_CLIENT_DIFFICULTY) {
          throw new SpoolError("The spool asks for too much proof of work.", 428, code);
        }
        const epoch = epochOf(this.now());
        const value = await this.options.crypto.solvePow(this.keys.mailboxId, epoch, pow);
        if (value === null) throw new SpoolError("The proof of work failed.", 428, code);
        nonce = { epoch, value };
        continue;
      }
      if (reply.status === 410) throw new SpoolError("That item was already deleted.", 410, code);
      throw new SpoolError(refusalMessage(reply.status, code), reply.status, code);
    }
    throw new SpoolError("The spool keeps refusing the proof of work.", 428, "pow_required");
  }

  /** Deletes one envelope; `false` if it was already gone. */
  async remove(id: string): Promise<boolean> {
    let resp: Response;
    try {
      resp = await fetch(this.url(id), {
        method: "DELETE",
        headers: this.headers("delete", fromHex(id), 0, this.now()),
        credentials: "omit",
        redirect: "error",
        referrerPolicy: "no-referrer",
        signal: AbortSignal.timeout(transferTimeoutMs(0)),
      });
    } catch {
      throw new SpoolError("Cannot reach the spool.", 0, "network");
    }
    if (resp.status === 204 || resp.status === 200) return true;
    if (resp.status === 404 || resp.status === 410) return false;
    throw await this.refusal(resp);
  }
}
