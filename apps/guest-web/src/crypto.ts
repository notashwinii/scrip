/**
 * The heavy work (sealing, opening and hashing envelopes of up to 26 MiB, and proof of work),
 * behind one interface so the page runs it in a Web Worker (`crypto.worker.ts`) while tests run
 * it inline. Large buffers move to and from the worker by transfer, never by copy.
 */

import { blake3 } from "@noble/hashes/blake3.js";
import { bytesEqual, fromHex, toHex } from "./bytes.js";
import { type GuestCard, decodeCard, encodeCard } from "./card.js";
import { open, seal } from "./envelope.js";
import { POW_TIMEOUT_MS, solvePow } from "./pow.js";

export interface EnvelopeKeys {
  readonly envelopeKey: Uint8Array;
  readonly mailboxId: Uint8Array;
}

export interface Sealed {
  readonly sealed: Uint8Array;
  /** Hex BLAKE3 of the sealed bytes: the envelope's id on the spool. */
  readonly id: string;
  /** The card that was sealed (its bytes may have travelled to the worker and back). */
  readonly card: GuestCard;
}

export interface PowOptions {
  /** Give up after this long (ms). */
  readonly budgetMs?: number;
  readonly signal?: AbortSignal;
}

export class CancelledError extends Error {
  override readonly name = "CancelledError";
  constructor() {
    super("Cancelled.");
  }
}

export interface CryptoOps {
  /** Seals `card`. Its file bytes may be transferred away: use the returned card afterwards. */
  sealCard(card: GuestCard, keys: EnvelopeKeys): Promise<Sealed>;
  /**
   * Checks the bytes hash to `id`, then opens and parses the card (throws otherwise). `sealed`
   * may be transferred away.
   */
  openCard(sealed: Uint8Array, id: string, keys: EnvelopeKeys): Promise<GuestCard>;
  /** A nonce for `difficulty` bits, or `null` if it is too hard or the budget ran out. */
  solvePow(
    mailbox: Uint8Array,
    epoch: number,
    difficulty: number,
    options?: PowOptions,
  ): Promise<number | null>;
}

export function sealCardSync(card: GuestCard, keys: EnvelopeKeys): Sealed {
  const sealed = seal(keys.envelopeKey, keys.mailboxId, encodeCard(card));
  return { sealed, id: toHex(blake3(sealed)), card };
}

export function openCardSync(sealed: Uint8Array, id: string, keys: EnvelopeKeys): GuestCard {
  if (!bytesEqual(blake3(sealed), fromHex(id))) {
    throw new Error("the spool returned different bytes than listed");
  }
  return decodeCard(open(keys.envelopeKey, keys.mailboxId, sealed));
}

/** Runs everything on the calling thread (tests, and a fallback without workers). */
export const inlineCrypto: CryptoOps = {
  sealCard: async (card, keys) => sealCardSync(card, keys),
  openCard: async (sealed, id, keys) => openCardSync(sealed, id, keys),
  solvePow: async (mailbox, epoch, difficulty, options = {}) => {
    if (options.signal?.aborted) throw new CancelledError();
    const deadline = Date.now() + (options.budgetMs ?? POW_TIMEOUT_MS);
    return solvePow(mailbox, epoch, difficulty, Number.MAX_SAFE_INTEGER, deadline);
  },
};

/** Messages to the worker. */
export type WorkerRequest =
  | {
      readonly id: number;
      readonly op: "seal";
      readonly card: GuestCard;
      readonly keys: EnvelopeKeys;
    }
  | {
      readonly id: number;
      readonly op: "open";
      readonly sealed: Uint8Array;
      readonly envelopeId: string;
      readonly keys: EnvelopeKeys;
    }
  | {
      readonly id: number;
      readonly op: "pow";
      readonly mailbox: Uint8Array;
      readonly epoch: number;
      readonly difficulty: number;
      /** Wall-clock deadline, ms since the epoch. */
      readonly deadlineMs: number;
    };

/** Messages from the worker. */
export type WorkerResponse =
  | { readonly id: number; readonly ok: true; readonly value: Sealed | GuestCard | number | null }
  | { readonly id: number; readonly ok: false; readonly error: string };

/** Buffers that can be transferred without detaching anything else (whole, unshared). */
export function transferables(...arrays: (Uint8Array | null | undefined)[]): ArrayBuffer[] {
  const out = new Set<ArrayBuffer>();
  for (const a of arrays) {
    if (
      a &&
      a.buffer instanceof ArrayBuffer &&
      a.byteOffset === 0 &&
      a.byteLength === a.buffer.byteLength
    ) {
      out.add(a.buffer);
    }
  }
  return [...out];
}

function cardBytes(card: GuestCard): Uint8Array | null {
  return card.body.kind === "file" ? card.body.bytes : null;
}

/** What to transfer back with a response. */
export function responseTransfers(response: WorkerResponse): ArrayBuffer[] {
  if (!response.ok || response.value === null || typeof response.value !== "object") return [];
  const value = response.value;
  if ("sealed" in value) return transferables(value.sealed, cardBytes(value.card));
  return transferables(cardBytes(value));
}

/** What the worker does with one request (pure, so tests can call it directly). */
export function handleWorkerRequest(req: WorkerRequest): WorkerResponse {
  try {
    switch (req.op) {
      case "seal":
        return { id: req.id, ok: true, value: sealCardSync(req.card, req.keys) };
      case "open":
        return { id: req.id, ok: true, value: openCardSync(req.sealed, req.envelopeId, req.keys) };
      case "pow":
        return {
          id: req.id,
          ok: true,
          value: solvePow(
            req.mailbox,
            req.epoch,
            req.difficulty,
            Number.MAX_SAFE_INTEGER,
            req.deadlineMs,
          ),
        };
    }
  } catch (e) {
    return { id: req.id, ok: false, error: e instanceof Error ? e.message : String(e) };
  }
}

/** A request before it gets its id (distributes over the union). */
type Unnumbered<T> = T extends unknown ? Omit<T, "id"> : never;

type Pending = { resolve: (v: unknown) => void; reject: (e: Error) => void };

/**
 * Crypto in a dedicated module worker, so the page stays responsive. Cancelling a proof of work
 * terminates the worker (a fresh one starts for the next request), so a cancelled or abandoned
 * room stops burning the device's battery at once.
 */
export function workerCrypto(makeWorker: () => Worker): CryptoOps {
  let next = 1;
  let worker: Worker | null = null;
  const pending = new Map<number, Pending>();

  const failAll = (error: Error) => {
    for (const waiter of pending.values()) waiter.reject(error);
    pending.clear();
  };
  const current = (): Worker => {
    if (worker) return worker;
    const w = makeWorker();
    w.addEventListener("message", (event: MessageEvent<WorkerResponse>) => {
      const msg = event.data;
      const waiter = pending.get(msg.id);
      if (!waiter) return;
      pending.delete(msg.id);
      if (msg.ok) waiter.resolve(msg.value);
      else waiter.reject(new Error(msg.error));
    });
    w.addEventListener("error", () => {
      if (worker === w) worker = null;
      w.terminate();
      failAll(new Error("the crypto worker failed"));
    });
    worker = w;
    return w;
  };
  const restart = () => {
    worker?.terminate();
    worker = null;
    failAll(new CancelledError());
  };
  const call = <T>(req: Unnumbered<WorkerRequest>, transfer: ArrayBuffer[]): Promise<T> =>
    new Promise<T>((resolve, reject) => {
      const id = next++;
      pending.set(id, { resolve: (v) => resolve(v as T), reject });
      current().postMessage({ ...req, id }, transfer);
    });
  return {
    sealCard: (card, keys) =>
      call<Sealed>({ op: "seal", card, keys }, transferables(cardBytes(card))),
    openCard: (sealed, envelopeId, keys) =>
      call<GuestCard>({ op: "open", sealed, envelopeId, keys }, transferables(sealed)),
    solvePow: async (mailbox, epoch, difficulty, options = {}) => {
      const { signal } = options;
      if (signal?.aborted) throw new CancelledError();
      const deadlineMs = Date.now() + (options.budgetMs ?? POW_TIMEOUT_MS);
      const onAbort = () => restart();
      signal?.addEventListener("abort", onAbort, { once: true });
      try {
        return await call<number | null>({ op: "pow", mailbox, epoch, difficulty, deadlineMs }, []);
      } finally {
        signal?.removeEventListener("abort", onAbort);
      }
    },
  };
}
