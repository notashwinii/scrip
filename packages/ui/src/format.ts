import { age } from "./text.js";

export {
  age,
  avatarInitials,
  avatarTone,
  domainInitial,
  fileBadgeLabel,
  fileBadgeTone,
  formatSize,
  isoTime,
  looksLikeCode,
} from "./text.js";
export type { AvatarTone, FileBadgeTone } from "./text.js";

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

/** How long until `expiresAtMs`, for an unpinned item: `expires in 3d`. */
export function expiresIn(expiresAtMs: number, nowMs: number): string {
  if (!Number.isFinite(expiresAtMs) || !Number.isFinite(nowMs)) {
    return "";
  }
  const left = expiresAtMs - nowMs;
  return left <= 0 ? "expiring" : `expires in ${age(left)}`;
}

/**
 * How long a pairing invite stays valid, in milliseconds. Kept in step with
 * `TICKET_TTL_SECS` in `crates/scrip-proto/src/ticket.rs`.
 */
export const INVITE_TTL_MS = 10 * 60_000;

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
