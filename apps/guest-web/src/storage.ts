/**
 * What the page remembers between visits: only which envelopes this browser sent to each room
 * (to label them "You") and when the room expires. Never the room key, never content. Entries
 * of expired rooms are wiped whenever the page starts or a room expires.
 */

/** The subset of `Storage` used (so tests can pass a map). */
export interface KeyValue {
  getItem(key: string): string | null;
  setItem(key: string, value: string): void;
  removeItem(key: string): void;
  key(index: number): string | null;
  readonly length: number;
}

const PREFIX = "scrip-guest:";
const MAX_IDS = 2000;

interface Entry {
  expiresAt: number;
  mine: string[];
}

function read(store: KeyValue, key: string): Entry | null {
  try {
    const parsed: unknown = JSON.parse(store.getItem(key) ?? "null");
    if (!parsed || typeof parsed !== "object") return null;
    const rec = parsed as Record<string, unknown>;
    const mine = Array.isArray(rec.mine)
      ? rec.mine.filter((x): x is string => typeof x === "string" && /^[0-9a-f]{64}$/.test(x))
      : [];
    const expiresAt = typeof rec.expiresAt === "number" ? rec.expiresAt : 0;
    return { expiresAt, mine };
  } catch {
    return null;
  }
}

export class RoomMemory {
  constructor(
    private readonly store: KeyValue | null,
    private readonly mailboxHex: string,
    private readonly expiresAt: number,
  ) {}

  private get key(): string {
    return `${PREFIX}${this.mailboxHex}`;
  }

  mine(): Set<string> {
    if (!this.store) return new Set();
    return new Set(read(this.store, this.key)?.mine ?? []);
  }

  remember(id: string): void {
    if (!this.store) return;
    const mine = [...this.mine(), id].slice(-MAX_IDS);
    try {
      this.store.setItem(this.key, JSON.stringify({ expiresAt: this.expiresAt, mine }));
    } catch {
      // Storage full or blocked: labels are a convenience only.
    }
  }

  forget(): void {
    try {
      this.store?.removeItem(this.key);
    } catch {
      // Nothing to do.
    }
  }
}

/** Removes every remembered room that has expired (or is unreadable). Returns how many. */
export function wipeExpired(store: KeyValue | null, nowSecs: number): number {
  if (!store) return 0;
  const doomed: string[] = [];
  for (let i = 0; i < store.length; i++) {
    const key = store.key(i);
    if (key?.startsWith(PREFIX)) {
      const entry = read(store, key);
      if (!entry || entry.expiresAt <= nowSecs) doomed.push(key);
    }
  }
  for (const key of doomed) store.removeItem(key);
  return doomed.length;
}

/** `localStorage` if this browser allows it, else `null`. */
export function browserStorage(): KeyValue | null {
  try {
    const store = globalThis.localStorage;
    const probe = `${PREFIX}probe`;
    store.setItem(probe, "1");
    store.removeItem(probe);
    return store;
  } catch {
    return null;
  }
}
