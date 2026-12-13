/**
 * The heavy work (sealing, opening and hashing envelopes of up to 26 MiB, and proof of work),
 * behind one interface so the page runs it in a Web Worker (`crypto.worker.ts`) while tests run
 * it inline.
 */

import { blake3 } from "@noble/hashes/blake3.js";
import { bytesEqual, fromHex, toHex } from "./bytes.js";
import { type GuestCard, decodeCard, encodeCard } from "./card.js";
import { open, seal } from "./envelope.js";
import { solvePow } from "./pow.js";

export interface EnvelopeKeys {
  readonly envelopeKey: Uint8Array;
  readonly mailboxId: Uint8Array;
}

export interface Sealed {
  readonly sealed: Uint8Array;
  /** Hex BLAKE3 of the sealed bytes: the envelope's id on the spool. */
  readonly id: string;
}

export interface CryptoOps {
  sealCard(card: GuestCard, keys: EnvelopeKeys): Promise<Sealed>;
  /** Checks the bytes hash to `id`, then opens and parses the card (throws otherwise). */
  openCard(sealed: Uint8Array, id: string, keys: EnvelopeKeys): Promise<GuestCard>;
  /** A nonce for `difficulty` bits, or `null` if it is too hard. */
  solvePow(mailbox: Uint8Array, epoch: number, difficulty: number): Promise<number | null>;
}

export function sealCardSync(card: GuestCard, keys: EnvelopeKeys): Sealed {
  const sealed = seal(keys.envelopeKey, keys.mailboxId, encodeCard(card));
  return { sealed, id: toHex(blake3(sealed)) };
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
  solvePow: async (mailbox, epoch, difficulty) => solvePow(mailbox, epoch, difficulty),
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
    };

/** Messages from the worker. */
export type WorkerResponse =
  | { readonly id: number; readonly ok: true; readonly value: Sealed | GuestCard | number | null }
  | { readonly id: number; readonly ok: false; readonly error: string };

/** What the worker does with one request (pure, so tests can call it directly). */
export function handleWorkerRequest(req: WorkerRequest): WorkerResponse {
  try {
    switch (req.op) {
      case "seal":
        return { id: req.id, ok: true, value: sealCardSync(req.card, req.keys) };
      case "open":
        return { id: req.id, ok: true, value: openCardSync(req.sealed, req.envelopeId, req.keys) };
      case "pow":
        return { id: req.id, ok: true, value: solvePow(req.mailbox, req.epoch, req.difficulty) };
    }
  } catch (e) {
    return { id: req.id, ok: false, error: e instanceof Error ? e.message : String(e) };
  }
}

/** A request before it gets its id (distributes over the union). */
type Unnumbered<T> = T extends unknown ? Omit<T, "id"> : never;

type Pending = { resolve: (v: unknown) => void; reject: (e: Error) => void };

/** Crypto in a dedicated module worker, so the page stays responsive. */
export function workerCrypto(worker: Worker): CryptoOps {
  let next = 1;
  const pending = new Map<number, Pending>();
  worker.addEventListener("message", (event: MessageEvent<WorkerResponse>) => {
    const msg = event.data;
    const waiter = pending.get(msg.id);
    if (!waiter) return;
    pending.delete(msg.id);
    if (msg.ok) waiter.resolve(msg.value);
    else waiter.reject(new Error(msg.error));
  });
  worker.addEventListener("error", () => {
    for (const waiter of pending.values()) waiter.reject(new Error("the crypto worker failed"));
    pending.clear();
  });
  const call = <T>(req: Unnumbered<WorkerRequest>, transfer: Transferable[] = []): Promise<T> =>
    new Promise<T>((resolve, reject) => {
      const id = next++;
      pending.set(id, { resolve: (v) => resolve(v as T), reject });
      worker.postMessage({ ...req, id }, transfer);
    });
  return {
    sealCard: (card, keys) => call<Sealed>({ op: "seal", card, keys }),
    openCard: (sealed, envelopeId, keys) =>
      call<GuestCard>({ op: "open", sealed, envelopeId, keys }),
    solvePow: (mailbox, epoch, difficulty) =>
      call<number | null>({ op: "pow", mailbox, epoch, difficulty }),
  };
}
