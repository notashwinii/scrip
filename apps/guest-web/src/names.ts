/**
 * File names from a room are untrusted. The same rules as `scrip_proto::names` (shared vectors
 * keep them equal):
 *
 * 1. Control characters and `/ \ : < > " | ? *` become `_`.
 * 2. Invisible format characters (Unicode Cf: zero-width, bidi marks and overrides, BOM...) go.
 * 3. Leading and trailing dots and spaces are trimmed.
 * 4. At most 200 UTF-8 bytes, cut on a character boundary (then trimmed again).
 * 5. Windows device names (CON, PRN, AUX, NUL, COM0-9, LPT0-9, superscript 1-3, any case, with
 *    or without an extension) get a `_` prefix.
 * 6. Nothing left means `file`.
 */

import { utf8Length } from "./bytes.js";

export const MAX_FILE_NAME = 200;
export const FALLBACK_NAME = "file";

/** Unicode general category Cf, as of Unicode 16 (the same table as the Rust side). */
const FORMAT_RANGES: readonly (readonly [number, number])[] = [
  [0x00ad, 0x00ad],
  [0x0600, 0x0605],
  [0x061c, 0x061c],
  [0x06dd, 0x06dd],
  [0x070f, 0x070f],
  [0x0890, 0x0891],
  [0x08e2, 0x08e2],
  [0x180e, 0x180e],
  [0x200b, 0x200f],
  [0x202a, 0x202e],
  [0x2060, 0x2064],
  [0x2066, 0x206f],
  [0xfeff, 0xfeff],
  [0xfff9, 0xfffb],
  [0x110bd, 0x110bd],
  [0x110cd, 0x110cd],
  [0x13430, 0x1343f],
  [0x1bca0, 0x1bca3],
  [0x1d173, 0x1d17a],
  [0xe0001, 0xe0001],
  [0xe0020, 0xe007f],
];

const REPLACED = new Set(["/", "\\", ":", "<", ">", '"', "|", "?", "*"]);

function codePoint(c: string): number {
  return c.codePointAt(0) ?? 0;
}

export function isFormatChar(c: string): boolean {
  const cp = codePoint(c);
  return FORMAT_RANGES.some(([lo, hi]) => cp >= lo && cp <= hi);
}

function isControl(c: string): boolean {
  const cp = codePoint(c);
  return cp <= 0x1f || (cp >= 0x7f && cp <= 0x9f);
}

function isSpace(c: string): boolean {
  const cp = codePoint(c);
  return (
    cp === 0x20 ||
    cp === 0xa0 ||
    cp === 0x1680 ||
    (cp >= 0x2000 && cp <= 0x200a) ||
    cp === 0x2028 ||
    cp === 0x2029 ||
    cp === 0x202f ||
    cp === 0x205f ||
    cp === 0x3000
  );
}

function isTrimmed(c: string): boolean {
  return c === "." || isSpace(c);
}

function trimStart(chars: string[]): string[] {
  let i = 0;
  while (i < chars.length && isTrimmed(chars[i] ?? "")) i++;
  return chars.slice(i);
}

function trimEnd(chars: string[], pred: (c: string) => boolean = isTrimmed): string[] {
  let end = chars.length;
  while (end > 0 && pred(chars[end - 1] ?? "")) end--;
  return chars.slice(0, end);
}

function cut(chars: string[], max: number): string[] {
  const out: string[] = [];
  let bytes = 0;
  for (const c of chars) {
    const n = utf8Length(c);
    if (bytes + n > max) break;
    bytes += n;
    out.push(c);
  }
  return out;
}

const SUPERSCRIPT_DIGITS = new Set(["¹", "²", "³"]);

function isReserved(name: string): boolean {
  const stem = Array.from(name.split(".")[0] ?? "");
  const upper = trimEnd(stem, isSpace)
    .join("")
    .replace(/[a-z]/g, (c) => c.toUpperCase());
  if (["CON", "PRN", "AUX", "NUL"].includes(upper)) return true;
  const chars = Array.from(upper);
  const prefix = chars.slice(0, 3).join("");
  const digit = chars[3] ?? "";
  return (
    chars.length === 4 &&
    (prefix === "COM" || prefix === "LPT") &&
    (/^[0-9]$/.test(digit) || SUPERSCRIPT_DIGITS.has(digit))
  );
}

export function sanitizeFileName(name: string): string {
  const cleaned = Array.from(name)
    .filter((c) => !isFormatChar(c))
    .map((c) => (isControl(c) || REPLACED.has(c) ? "_" : c));
  const trimmed = trimEnd(trimStart(cleaned));
  const out = trimEnd(cut(trimmed, MAX_FILE_NAME)).join("");
  if (out === "") return FALLBACK_NAME;
  if (isReserved(out)) {
    return trimEnd(cut(Array.from(`_${out}`), MAX_FILE_NAME)).join("");
  }
  return out;
}
