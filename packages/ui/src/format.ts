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

/**
 * How long a pairing invite stays valid, in milliseconds. Kept in step with
 * `TICKET_TTL_SECS` in `crates/scrip-proto/src/ticket.rs`.
 */
export const INVITE_TTL_MS = 10 * 60_000;

/**
 * Whether shared text reads as code rather than prose. Only cues that are rare in prose count:
 * indentation, braces, a line-ending semicolon, or a shell prompt.
 */
export function looksLikeCode(text: string): boolean {
  if (/^[ \t]+\S/m.test(text)) {
    return true;
  }
  if (/[{}]/.test(text)) {
    return true;
  }
  if (/;(?:[ \t]*$)/m.test(text)) {
    return true;
  }
  return /^[ \t]*\$[ \t]+\S/m.test(text);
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

/** Monochrome graphite shades for device and author avatars (never a rainbow). */
export type AvatarTone = "graphite" | "ash" | "slate" | "stone";

const AVATAR_TONES: readonly AvatarTone[] = ["graphite", "ash", "slate", "stone"];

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

/** Graphite category for a file-extension tile; the stylesheet keeps every category monochrome. */
export function fileBadgeTone(name: string): "pdf" | "image" | "code" | "archive" | "neutral" {
  const label = fileBadgeLabel(name);
  if (label === "PDF") {
    return "pdf";
  }
  if (
    label === "PNG" ||
    label === "JPG" ||
    label === "JPEG" ||
    label === "GIF" ||
    label === "WEBP" ||
    label === "AVIF" ||
    label === "HEIC" ||
    label === "SVG"
  ) {
    return "image";
  }
  if (
    label === "ZIP" ||
    label === "TAR" ||
    label === "GZ" ||
    label === "TGZ" ||
    label === "7Z" ||
    label === "RAR" ||
    label === "BZ2" ||
    label === "XZ"
  ) {
    return "archive";
  }
  if (
    label === "RS" ||
    label === "TS" ||
    label === "TSX" ||
    label === "JS" ||
    label === "JSX" ||
    label === "JSON" ||
    label === "MD" ||
    label === "SH" ||
    label === "PY" ||
    label === "GO" ||
    label === "TOML" ||
    label === "YAML" ||
    label === "YML" ||
    label === "SQL" ||
    label === "CSS" ||
    label === "HTML"
  ) {
    return "code";
  }
  return "neutral";
}

/**
 * Deterministic 1-2 character uppercase initials for a device or author monogram. Empty when
 * the name has no usable letters or numbers, so the caller can show a device glyph instead.
 */
export function avatarInitials(name: string): string {
  const tokens = name
    .trim()
    .split(/[\s._-]+/)
    .filter((token) => /^[\p{L}\p{N}]/u.test(token));
  if (tokens.length >= 2) {
    const first = [...(tokens[0] ?? "")][0] ?? "";
    const second = [...(tokens[1] ?? "")][0] ?? "";
    return `${first}${second}`.toUpperCase();
  }
  if (tokens.length === 1) {
    const clean = [...(tokens[0] ?? "").replace(/[^\p{L}\p{N}]/gu, "")].slice(0, 2).join("");
    if (clean.length > 0) {
      return clean.toUpperCase();
    }
  }
  return "";
}

/** Deterministic graphite tone computed from an identity seed via 32-bit FNV-1a. */
export function avatarTone(seed: string): AvatarTone {
  if (seed === "") {
    return "graphite";
  }
  let hash = 0x811c9dc5;
  for (let i = 0; i < seed.length; i += 1) {
    hash ^= seed.charCodeAt(i);
    hash = Math.imul(hash, 0x01000193);
  }
  return AVATAR_TONES[(hash >>> 0) % AVATAR_TONES.length] ?? "graphite";
}

/** Leading uppercase domain monogram (`rust-lang.org` -> `R`, fallback `W`). */
export function domainInitial(domain: string): string {
  const stripped = domain.trim().replace(/^www\./i, "");
  const match = /[a-zA-Z0-9]/.exec(stripped);
  return match?.[0]?.toUpperCase() ?? "W";
}
