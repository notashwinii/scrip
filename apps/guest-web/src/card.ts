/**
 * Guest cards, byte for byte like `scrip_proto::guest::GuestCard` (big-endian integers):
 *
 *   version (0x01) || kind (1 text, 2 link, 3 file) || created_ms (u64)
 *     || name_len (u16) || name || mime_len (u8) || mime || body
 *
 * Everything decoded from a room is untrusted: decoding validates every field, and names are
 * sanitized before they are shown or used for a download.
 */

import { concat, fromUtf8, u64be, utf8 } from "./bytes.js";
import { MAX_ENVELOPE_PAYLOAD } from "./envelope.js";

export const CARD_VERSION = 1;
export const MAX_CARD_TEXT = 32 * 1024;
export const MAX_CARD_LINK = 8 * 1024;
export const MAX_CARD_NAME = 255;
export const MAX_CARD_MIME = 127;
export const MAX_CARD_FILE = MAX_ENVELOPE_PAYLOAD - 512;
const FIXED_HEADER = 1 + 1 + 8 + 2 + 1;

const KIND_TEXT = 1;
const KIND_LINK = 2;
const KIND_FILE = 3;
const KIND_CLOSED = 4;

export type CardBody =
  | { readonly kind: "text"; readonly text: string }
  | { readonly kind: "link"; readonly url: string }
  | {
      readonly kind: "file";
      /** As sent: untrusted. Use `sanitizeFileName` before showing or saving it. */
      readonly name: string;
      readonly mime: string;
      readonly bytes: Uint8Array;
    }
  /** The room's creator closed it (anyone with the link could write this too). */
  | { readonly kind: "closed" };

export interface GuestCard {
  /** The writer's claimed creation time (ms); display only. */
  readonly createdMs: number;
  readonly body: CardBody;
}

export class CardError extends Error {
  override readonly name = "CardError";
}

function token(t: string): boolean {
  return /^[a-z0-9][a-z0-9!#$&^_.+-]*$/.test(t);
}

/** Lowercase `type/subtype` of RFC 6838 token characters, at most 127 bytes. */
export function isValidMime(mime: string): boolean {
  const parts = mime.split("/");
  return (
    mime.length <= MAX_CARD_MIME &&
    parts.length === 2 &&
    token(parts[0] ?? "") &&
    token(parts[1] ?? "")
  );
}

/** An `http(s)` URL of printable ASCII, at most 8 KiB. */
export function isValidLink(link: string): boolean {
  const lower = link.slice(0, 8).toLowerCase();
  const rest = lower.startsWith("https://")
    ? link.slice(8)
    : lower.startsWith("http://")
      ? link.slice(7)
      : null;
  return (
    link.length <= MAX_CARD_LINK && rest !== null && rest.length > 0 && /^[\x21-\x7e]+$/.test(link)
  );
}

export function validateCard(card: GuestCard): void {
  if (!Number.isSafeInteger(card.createdMs) || card.createdMs < 0) {
    throw new CardError("bad creation time");
  }
  const body = card.body;
  switch (body.kind) {
    case "text": {
      const len = utf8(body.text).length;
      if (len === 0) throw new CardError("empty text");
      if (len > MAX_CARD_TEXT) throw new CardError("text is too long");
      return;
    }
    case "link":
      if (!isValidLink(body.url)) throw new CardError("link is not an http(s) URL");
      return;
    case "closed":
      return;
    case "file": {
      const nameLen = utf8(body.name).length;
      if (nameLen === 0 || nameLen > MAX_CARD_NAME) throw new CardError("bad file name");
      if (body.mime !== "" && !isValidMime(body.mime)) throw new CardError("bad MIME type");
      if (body.bytes.length > MAX_CARD_FILE) throw new CardError("file is too large");
      return;
    }
  }
}

export function encodeCard(card: GuestCard): Uint8Array {
  validateCard(card);
  const body = card.body;
  const [kind, name, mime, content] =
    body.kind === "text"
      ? [KIND_TEXT, "", "", utf8(body.text)]
      : body.kind === "link"
        ? [KIND_LINK, "", "", utf8(body.url)]
        : body.kind === "closed"
          ? [KIND_CLOSED, "", "", new Uint8Array(0)]
          : [KIND_FILE, body.name, body.mime, body.bytes];
  const nameBytes = utf8(name);
  const mimeBytes = utf8(mime);
  const nameLen = new Uint8Array(2);
  new DataView(nameLen.buffer).setUint16(0, nameBytes.length, false);
  return concat(
    Uint8Array.of(CARD_VERSION, kind),
    u64be(card.createdMs),
    nameLen,
    nameBytes,
    Uint8Array.of(mimeBytes.length),
    mimeBytes,
    content,
  );
}

function text(bytes: Uint8Array): string {
  try {
    return fromUtf8(bytes);
  } catch {
    throw new CardError("not UTF-8");
  }
}

/** Parses and validates a card; anything malformed, unknown or oversized throws. */
export function decodeCard(bytes: Uint8Array): GuestCard {
  if (bytes.length < FIXED_HEADER) throw new CardError("truncated");
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  if (view.getUint8(0) !== CARD_VERSION) throw new CardError("unknown version");
  const kind = view.getUint8(1);
  const created = view.getBigUint64(2, false);
  const nameLen = view.getUint16(10, false);
  let offset = 12;
  if (offset + nameLen + 1 > bytes.length) throw new CardError("truncated");
  const name = bytes.subarray(offset, offset + nameLen);
  offset += nameLen;
  const mimeLen = view.getUint8(offset);
  offset += 1;
  if (offset + mimeLen > bytes.length) throw new CardError("truncated");
  const mime = bytes.subarray(offset, offset + mimeLen);
  const content = bytes.subarray(offset + mimeLen);
  // Display only: a claim beyond 2^53 ms is clamped rather than refused.
  const createdMs = Number(
    created > BigInt(Number.MAX_SAFE_INTEGER) ? Number.MAX_SAFE_INTEGER : created,
  );
  let body: CardBody;
  if (
    (kind === KIND_TEXT || kind === KIND_LINK || kind === KIND_CLOSED) &&
    (nameLen > 0 || mimeLen > 0)
  ) {
    throw new CardError("a name on a text, link or closing card");
  }
  if (kind === KIND_TEXT) {
    body = { kind: "text", text: text(content) };
  } else if (kind === KIND_LINK) {
    body = { kind: "link", url: text(content) };
  } else if (kind === KIND_CLOSED) {
    if (content.length > 0) throw new CardError("closing card has a body");
    body = { kind: "closed" };
  } else if (kind === KIND_FILE) {
    body = { kind: "file", name: text(name), mime: text(mime), bytes: content.slice() };
  } else {
    throw new CardError("unknown kind");
  }
  const card = { createdMs, body };
  validateCard(card);
  return card;
}

/** The card a typed text becomes: a lone http(s) URL is a link, anything else text. */
export function textCard(input: string, createdMs: number): GuestCard {
  const trimmed = input.trim();
  if (trimmed === "") throw new CardError("nothing to send");
  let isUrl = false;
  try {
    isUrl = isValidLink(trimmed) && new URL(trimmed).href.length > 0;
  } catch {
    isUrl = false;
  }
  const card: GuestCard = isUrl
    ? { createdMs, body: { kind: "link", url: trimmed } }
    : { createdMs, body: { kind: "text", text: input } };
  validateCard(card);
  return card;
}
