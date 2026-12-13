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

/** A compact age: `now`, `5m`, `3h`, `2d` (an unusable value shows as `?`). */
export function age(ms: number): string {
  if (!Number.isFinite(ms)) {
    return "?";
  }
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

/** Largest distance from the epoch a JavaScript date can hold. */
const MAX_DATE_MS = 8.64e15;

/** `ms` as an ISO timestamp, or `undefined` for a value no date can hold (never throws). */
export function isoTime(ms: number): string | undefined {
  if (!Number.isFinite(ms) || Math.abs(ms) > MAX_DATE_MS) {
    return undefined;
  }
  return new Date(ms).toISOString();
}

/** How long until `expiresAtMs`, for an unpinned item: `expires in 3d`. */
export function expiresIn(expiresAtMs: number, nowMs: number): string {
  if (!Number.isFinite(expiresAtMs) || !Number.isFinite(nowMs)) {
    return "";
  }
  const left = expiresAtMs - nowMs;
  return left <= 0 ? "expiring" : `expires in ${age(left)}`;
}

/** Formats an invite remaining duration cleanly as `m:ss` (clamping below zero to `0:00`). */
export function formatInviteCountdown(seconds: number): string {
  if (!Number.isFinite(seconds) || seconds <= 0) {
    return "0:00";
  }
  const whole = Math.floor(seconds);
  const mins = Math.floor(whole / 60);
  const secs = whole % 60;
  return `${mins}:${String(secs).padStart(2, "0")}`;
}

/** Short uppercase extension label for a file icon badge (`PDF`, `PNG`, else `FILE`). */
export function fileBadgeLabel(name: string): string {
  const dot = name.lastIndexOf(".");
  if (dot <= 0 || dot === name.length - 1) {
    return "FILE";
  }
  const ext = name
    .slice(dot + 1)
    .replace(/[^a-zA-Z0-9]/g, "")
    .toUpperCase();
  if (ext.length === 0 || ext.length > 4) {
    return ext.length > 4 ? ext.slice(0, 4) : "FILE";
  }
  return ext;
}
