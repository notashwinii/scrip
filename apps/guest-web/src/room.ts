/**
 * One guest room as the page sees it: the room's items (fetched and opened on demand), sending
 * new ones, and its remaining lifetime. Free of DOM code so it can be tested against a real spool.
 *
 * Memory stays bounded on small phones: each refresh opens new items only up to
 * [`AUTO_LOAD_BUDGET`] bytes (tiny ones always, so a closing card is never missed), the rest wait
 * for a tap, and opened files beyond [`MAX_RETAINED_BYTES`] are dropped again (oldest first) and
 * can be reloaded.
 */

import type { GuestCard } from "./card.js";
import type { CryptoOps } from "./crypto.js";
import { sealedLen } from "./envelope.js";
import { type RoomKeys, roomKeys } from "./keys.js";
import { type RoomLink, type SpoolUrl, parseSpoolUrl } from "./link.js";
import {
  type Progress,
  type PutTransport,
  SpoolClient,
  SpoolError,
  type UploadStage,
} from "./spool.js";
import { type KeyValue, RoomMemory } from "./storage.js";

const MIB = 1024 * 1024;
/** Envelopes this small (the smallest bucket) are always opened: texts, links, closing cards. */
export const ALWAYS_LOAD_BYTES = sealedLen(0);
/** Bytes of new items one refresh opens without asking. */
export const AUTO_LOAD_BUDGET = 8 * MIB;
/** File bytes kept in memory at most; older opened files are dropped beyond this. */
export const MAX_RETAINED_BYTES = 64 * MIB;
/** The spool's shortest lifetime for an envelope. */
const MIN_TTL_SECS = 60;

export type ItemState = "waiting" | "loading" | "ready" | "refused" | "large";

export interface RoomItem {
  readonly id: string;
  readonly size: number;
  readonly state: ItemState;
  readonly card: GuestCard | null;
  /** Sent from this browser. */
  readonly mine: boolean;
  readonly error: string | null;
  /** When this page first saw it (ms), for ordering items not opened yet. */
  readonly seenAt: number;
  /** When it was opened (ms), to drop the oldest opened files first. */
  readonly loadedAt: number;
}

export interface SendOptions {
  readonly onProgress?: Progress;
  readonly onStage?: (stage: UploadStage) => void;
  /** Cancels this send (a room that is left or expires cancels every send itself). */
  readonly signal?: AbortSignal;
}

export interface RoomDeps {
  readonly crypto: CryptoOps;
  readonly storage: KeyValue | null;
  /** Unix seconds now. */
  readonly now?: () => number;
  readonly put?: PutTransport;
  /** Longest proof of work tried before giving up (ms). */
  readonly powTimeoutMs?: number;
  /** Overrides [`AUTO_LOAD_BUDGET`] (tests). */
  readonly autoLoadBudget?: number;
  /** Overrides [`MAX_RETAINED_BYTES`] (tests). */
  readonly maxRetainedBytes?: number;
  /** Called whenever the list of items or one item's state changes. */
  readonly onChange?: () => void;
  /** Called with download progress (0 to 1) without a full change. */
  readonly onProgress?: (id: string, fraction: number) => void;
  /** The page's `window.location.hostname`, so plain-http spools work only locally. */
  readonly pageHostname?: string;
}

function message(e: unknown): string {
  return e instanceof Error ? e.message : String(e);
}

function fileBytes(item: RoomItem): number {
  return item.card?.body.kind === "file" ? item.card.body.bytes.length : 0;
}

export class Room {
  readonly keys: RoomKeys;
  readonly spool: SpoolUrl;
  readonly expiresAt: number;
  private readonly client: SpoolClient;
  private readonly memory: RoomMemory;
  private readonly now: () => number;
  private readonly items = new Map<string, RoomItem>();
  /** Aborted when the room is left: stops downloads, uploads and proof of work. */
  private readonly life = new AbortController();

  constructor(
    link: RoomLink,
    private readonly deps: RoomDeps,
  ) {
    this.keys = roomKeys(link.key);
    this.spool = parseSpoolUrl(link.spool, deps.pageHostname);
    this.expiresAt = link.expiresAt;
    this.now = deps.now ?? (() => Math.floor(Date.now() / 1000));
    this.client = new SpoolClient(this.spool, this.keys, {
      crypto: deps.crypto,
      now: this.now,
      ...(deps.put ? { put: deps.put } : {}),
      ...(deps.powTimeoutMs !== undefined ? { powTimeoutMs: deps.powTimeoutMs } : {}),
    });
    this.memory = new RoomMemory(deps.storage, this.keys.mailboxHex, link.expiresAt);
  }

  secondsLeft(): number {
    return this.expiresAt - this.now();
  }

  isExpired(): boolean {
    return this.secondsLeft() <= 0;
  }

  /** Whether the room carries a closing card (written by its creator, or by any link holder). */
  isClosed(): boolean {
    return [...this.items.values()].some((i) => i.card?.body.kind === "closed");
  }

  /** Whether this page left the room. */
  isLeft(): boolean {
    return this.life.signal.aborted;
  }

  /** Items, newest first (by the writer's claimed time once opened); closing cards excluded. */
  list(): RoomItem[] {
    const key = (i: RoomItem) => i.card?.createdMs ?? i.seenAt;
    return [...this.items.values()]
      .filter((i) => i.card?.body.kind !== "closed")
      .sort((a, b) => key(b) - key(a) || a.id.localeCompare(b.id));
  }

  /** File bytes currently held in memory. */
  retainedBytes(): number {
    let total = 0;
    for (const item of this.items.values()) total += fileBytes(item);
    return total;
  }

  private set(item: RoomItem): void {
    this.items.set(item.id, item);
    this.deps.onChange?.();
  }

  /** Lists the room, drops what is gone, and opens new items within the budget. */
  async refresh(): Promise<void> {
    if (this.isExpired() || this.isLeft()) {
      this.items.clear();
      return;
    }
    const listed = await this.client.list(this.life.signal);
    const live = new Set(listed.map((l) => l.id));
    let changed = false;
    for (const id of [...this.items.keys()]) {
      if (!live.has(id)) {
        this.items.delete(id);
        changed = true;
      }
    }
    const mine = this.memory.mine();
    const nowMs = Date.now();
    let budget = this.deps.autoLoadBudget ?? AUTO_LOAD_BUDGET;
    for (const l of listed) {
      if (this.items.has(l.id)) continue;
      changed = true;
      const auto = l.size <= ALWAYS_LOAD_BYTES || l.size <= budget;
      if (auto && l.size > ALWAYS_LOAD_BYTES) budget -= l.size;
      this.items.set(l.id, {
        id: l.id,
        size: l.size,
        state: auto ? "waiting" : "large",
        card: null,
        mine: mine.has(l.id),
        error: null,
        seenAt: nowMs,
        loadedAt: 0,
      });
    }
    if (changed) this.deps.onChange?.();
    for (const item of [...this.items.values()]) {
      if (item.state === "waiting") await this.load(item.id);
    }
  }

  /** Downloads and opens one item (a refused one stays refused). */
  async load(id: string, onProgress?: Progress): Promise<void> {
    const item = this.items.get(id);
    if (!item || item.state === "ready" || item.state === "loading" || item.state === "refused") {
      return;
    }
    this.set({ ...item, state: "loading", error: null });
    // Every later step re-checks that the item is still listed: a refresh may have dropped it.
    const still = () => this.items.has(id) && !this.isLeft();
    try {
      const bytes = await this.client.download(
        { id, size: item.size, expiresAt: this.expiresAt },
        (done, total) => {
          if (total > 0) this.deps.onProgress?.(id, done / total);
          onProgress?.(done, total);
        },
        this.life.signal,
      );
      if (!still()) return;
      if (bytes === null) {
        this.items.delete(id);
        this.deps.onChange?.();
        return;
      }
      let card: GuestCard;
      try {
        card = await this.deps.crypto.openCard(bytes, id, this.keys);
      } catch (e) {
        if (still()) this.set({ ...item, state: "refused", error: message(e) });
        return;
      }
      if (!still()) return;
      this.set({ ...item, state: "ready", card, error: null, loadedAt: Date.now() });
      this.trim(id);
    } catch (e) {
      if (!still()) return;
      // A transfer problem: try again on a tap.
      this.set({ ...item, state: "large", error: message(e) });
      if (!(e instanceof SpoolError)) throw e;
    }
  }

  /** Drops the oldest opened files until at most [`MAX_RETAINED_BYTES`] are held. */
  private trim(keep: string): void {
    const cap = this.deps.maxRetainedBytes ?? MAX_RETAINED_BYTES;
    let total = this.retainedBytes();
    if (total <= cap) return;
    const opened = [...this.items.values()]
      .filter((i) => i.id !== keep && fileBytes(i) > 0)
      .sort((a, b) => a.loadedAt - b.loadedAt);
    for (const item of opened) {
      if (total <= cap) break;
      total -= fileBytes(item);
      this.items.set(item.id, { ...item, state: "large", card: null, loadedAt: 0 });
    }
    this.deps.onChange?.();
  }

  /** Seals and uploads one card for the rest of the room's life. */
  async send(card: GuestCard, options: SendOptions = {}): Promise<void> {
    const left = this.secondsLeft();
    if (left <= 0) throw new SpoolError("This room has expired.", 0, "expired");
    if (this.isLeft()) throw new SpoolError("You left this room.", 0, "cancelled");
    if (this.isClosed()) throw new SpoolError("This room was closed.", 0, "closed");
    const signal = options.signal
      ? AbortSignal.any([options.signal, this.life.signal])
      : this.life.signal;
    const sealed = await this.deps.crypto.sealCard(card, this.keys);
    await this.client.upload(sealed.sealed, sealed.id, Math.max(MIN_TTL_SECS, left), {
      ...(options.onProgress ? { onProgress: options.onProgress } : {}),
      ...(options.onStage ? { onStage: options.onStage } : {}),
      signal,
    });
    this.memory.remember(sealed.id);
    this.set({
      id: sealed.id,
      size: sealed.sealed.length,
      state: "ready",
      card: sealed.card,
      mine: true,
      error: null,
      seenAt: Date.now(),
      loadedAt: Date.now(),
    });
    this.trim(sealed.id);
  }

  /**
   * Leaves the room on this page: cancels transfers and proof of work and forgets what the page
   * held and stored about it. The spool keeps the room until it expires.
   */
  leave(): void {
    this.life.abort();
    this.items.clear();
    this.memory.forget();
    this.deps.onChange?.();
  }
}
