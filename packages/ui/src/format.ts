export interface Sortable {
  readonly id: string;
  readonly pinned: boolean;
  readonly createdAtMs: number;
}

/** Pinned first, then newest first; ties broken by id so the order never flickers. */
export function sortFeed<T extends Sortable>(items: readonly T[]): T[] {
  return [...items].sort((a, b) => {
    if (a.pinned !== b.pinned) {
      return a.pinned ? -1 : 1;
    }
    if (b.createdAtMs !== a.createdAtMs) {
      return b.createdAtMs - a.createdAtMs;
    }
    return b.id.localeCompare(a.id);
  });
}

/** A compact age: `now`, `5m`, `3h`, `2d`. */
export function age(ms: number): string {
  const secs = Math.floor(Math.max(0, ms) / 1000);
  if (secs < 60) {
    return "now";
  }
  if (secs < 3600) {
    return `${Math.floor(secs / 60)}m`;
  }
  if (secs < 86_400) {
    return `${Math.floor(secs / 3600)}h`;
  }
  return `${Math.floor(secs / 86_400)}d`;
}

const UNITS = ["KiB", "MiB", "GiB", "TiB"] as const;

/** `512 B`, `1.5 KiB`, `3.2 GiB`. */
export function formatSize(bytes: number): string {
  if (bytes < 1024) {
    return `${bytes} B`;
  }
  let value = bytes / 1024;
  let unit: string = UNITS[0];
  for (const next of UNITS.slice(1)) {
    if (value < 1024) {
      break;
    }
    value /= 1024;
    unit = next;
  }
  return `${value.toFixed(1)} ${unit}`;
}

/** How long until `expiresAtMs`, for an unpinned item: `expires in 3d`. */
export function expiresIn(expiresAtMs: number, nowMs: number): string {
  const left = expiresAtMs - nowMs;
  return left <= 0 ? "expiring" : `expires in ${age(left)}`;
}
