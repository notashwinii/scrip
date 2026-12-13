/**
 * One guest room as the page sees it: the room's items (fetched and opened on demand), sending
 * new ones, and its remaining lifetime. Free of DOM code so it can be tested against a real spool.
 */

import type { GuestCard } from "./card.js";
import type { CryptoOps } from "./crypto.js";
import { sealedLen } from "./envelope.js";
import { type RoomKeys, roomKeys } from "./keys.js";
import { type RoomLink, type SpoolUrl, parseSpoolUrl } from "./link.js";
import { type Progress, type PutTransport, SpoolClient, SpoolError } from "./spool.js";
import { type KeyValue, RoomMemory } from "./storage.js";

/** Items whose envelope is at most this large are fetched without asking. */
export const AUTO_LOAD_BYTES = sealedLen(1024 * 1024 - 4);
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
  /** Download progress, 0 to 1, while loading. */
  readonly progress: number | null;
  readonly error: string | null;
  /** When this page first saw it (ms), for ordering items not opened yet. */
  readonly seenAt: number;
}

export interface RoomDeps {
  readonly crypto: CryptoOps;
  readonly storage: KeyValue | null;
  /** Unix seconds now. */
  readonly now?: () => number;
  readonly put?: PutTransport;
  /** Called whenever an item changes. */
  readonly onChange?: () => void;
}

function message(e: unknown): string {
  return e instanceof Error ? e.message : String(e);
}

export class Room {
  readonly keys: RoomKeys;
  readonly spool: SpoolUrl;
  readonly expiresAt: number;
  private readonly client: SpoolClient;
  private readonly memory: RoomMemory;
  private readonly now: () => number;
  private readonly items = new Map<string, RoomItem>();

  constructor(
    link: RoomLink,
    private readonly deps: RoomDeps,
  ) {
    this.keys = roomKeys(link.key);
    this.spool = parseSpoolUrl(link.spool);
    this.expiresAt = link.expiresAt;
    this.now = deps.now ?? (() => Math.floor(Date.now() / 1000));
    const options = {
      crypto: deps.crypto,
      now: this.now,
      ...(deps.put ? { put: deps.put } : {}),
    };
    this.client = new SpoolClient(this.spool, this.keys, options);
    this.memory = new RoomMemory(deps.storage, this.keys.mailboxHex, link.expiresAt);
  }

  secondsLeft(): number {
    return this.expiresAt - this.now();
  }

  isExpired(): boolean {
    return this.secondsLeft() <= 0;
  }

  /** Items, newest first (by the writer's claimed time once opened). */
  list(): RoomItem[] {
    const key = (i: RoomItem) => i.card?.createdMs ?? i.seenAt;
    return [...this.items.values()].sort((a, b) => key(b) - key(a) || a.id.localeCompare(b.id));
  }

  private set(item: RoomItem): void {
    this.items.set(item.id, item);
    this.deps.onChange?.();
  }

  /** Lists the room, drops what is gone, and opens new small items. */
  async refresh(): Promise<void> {
    if (this.isExpired()) {
      this.items.clear();
      return;
    }
    const listed = await this.client.list();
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
    for (const l of listed) {
      if (this.items.has(l.id)) continue;
      changed = true;
      this.items.set(l.id, {
        id: l.id,
        size: l.size,
        state: l.size <= AUTO_LOAD_BYTES ? "waiting" : "large",
        card: null,
        mine: mine.has(l.id),
        progress: null,
        error: null,
        seenAt: nowMs,
      });
    }
    if (changed) this.deps.onChange?.();
    for (const item of this.list()) {
      if (item.state === "waiting") await this.load(item.id);
    }
  }

  /** Downloads and opens one item (a refused one stays refused). */
  async load(id: string, onProgress?: Progress): Promise<void> {
    const item = this.items.get(id);
    if (!item || item.state === "ready" || item.state === "loading" || item.state === "refused") {
      return;
    }
    this.set({ ...item, state: "loading", progress: 0, error: null });
    try {
      const bytes = await this.client.download(
        { id, size: item.size, expiresAt: this.expiresAt },
        (done, total) => {
          const current = this.items.get(id);
          if (current) this.set({ ...current, progress: total > 0 ? done / total : null });
          onProgress?.(done, total);
        },
      );
      if (bytes === null) {
        this.items.delete(id);
        this.deps.onChange?.();
        return;
      }
      try {
        const card = await this.deps.crypto.openCard(bytes, id, this.keys);
        this.set({ ...item, state: "ready", card, progress: null, error: null });
      } catch (e) {
        this.set({ ...item, state: "refused", progress: null, error: message(e) });
      }
    } catch (e) {
      // A transfer problem: try again on the next refresh or tap.
      const retry: ItemState = item.size <= AUTO_LOAD_BYTES ? "waiting" : "large";
      this.set({ ...item, state: retry, progress: null, error: message(e) });
      if (!(e instanceof SpoolError)) throw e;
    }
  }

  /** Seals and uploads one card for the rest of the room's life. */
  async send(card: GuestCard, onProgress?: Progress): Promise<void> {
    const left = this.secondsLeft();
    if (left <= 0) throw new SpoolError("This room has expired.", 0, "expired");
    const { sealed, id } = await this.deps.crypto.sealCard(card, this.keys);
    await this.client.upload(sealed, id, Math.max(MIN_TTL_SECS, left), onProgress);
    this.memory.remember(id);
    this.set({
      id,
      size: sealed.length,
      state: "ready",
      card,
      mine: true,
      progress: null,
      error: null,
      seenAt: Date.now(),
    });
  }

  /** Forgets everything this page holds about the room (local only; the spool keeps it). */
  forget(): void {
    this.items.clear();
    this.memory.forget();
    this.deps.onChange?.();
  }
}
