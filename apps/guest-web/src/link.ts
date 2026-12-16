/**
 * Room links: `<page>#k=<base64url room key>&e=<expiry, unix secs>&s=<percent-encoded spool URL>`,
 * parsed like `scrip_proto::guest::GuestLink::parse`. Only the fragment is ever read; browsers
 * never send it to a server (not in requests, not in `Referer`).
 */

import { base64urlDecode, base64urlEncode } from "./bytes.js";

export interface RoomLink {
  readonly key: Uint8Array;
  readonly expiresAt: number;
  readonly spool: string;
}

export class LinkError extends Error {
  override readonly name = "LinkError";
}

const MAX_SPOOL_LEN = 2048;

export function linkFragment(link: RoomLink): string {
  return `k=${base64urlEncode(link.key)}&e=${link.expiresAt}&s=${encodeURIComponent(link.spool)}`;
}

export function buildLink(page: string, link: RoomLink): string {
  return `${page.split("#")[0] ?? page}#${linkFragment(link)}`;
}

function decodeKey(text: string): Uint8Array {
  const key = text.length === 43 ? base64urlDecode(text) : null;
  if (key === null || key.length !== 32 || base64urlEncode(key) !== text) {
    throw new LinkError("the room key must be 32 bytes of base64url");
  }
  return key;
}

function plausibleSpool(s: string): boolean {
  const lower = s.toLowerCase();
  return (
    s.length > 0 &&
    s.length <= MAX_SPOOL_LEN &&
    (lower.startsWith("https://") || lower.startsWith("http://")) &&
    /^[\x21-\x7e]+$/.test(s) &&
    !s.includes("#")
  );
}

/** Parses a link or just its fragment (with or without `#`). */
export function parseLink(input: string): RoomLink {
  const hash = input.indexOf("#");
  const fragment = hash >= 0 ? input.slice(hash + 1) : input;
  const params = new Map<string, string>();
  for (const pair of fragment.split("&")) {
    if (pair === "") continue;
    const eq = pair.indexOf("=");
    const name = eq >= 0 ? pair.slice(0, eq) : pair;
    const value = eq >= 0 ? pair.slice(eq + 1) : "";
    if (name !== "k" && name !== "e" && name !== "s") continue;
    if (params.has(name)) throw new LinkError("the link repeats a parameter");
    params.set(name, value);
  }
  const k = params.get("k");
  const e = params.get("e");
  const s = params.get("s");
  if (k === undefined) throw new LinkError("the link has no room key");
  const key = decodeKey(k);
  if (e === undefined || !/^[0-9]{1,20}$/.test(e) || !Number.isSafeInteger(Number(e))) {
    throw new LinkError("the link has a bad expiry");
  }
  if (s === undefined) throw new LinkError("the link has no spool");
  let spool: string;
  try {
    spool = decodeURIComponent(s.replace(/\+/g, " "));
  } catch {
    throw new LinkError("the link has a bad spool URL");
  }
  if (!plausibleSpool(spool)) throw new LinkError("the link has a bad spool URL");
  return { key, expiresAt: Number(e), spool };
}

export interface SpoolUrl {
  /** Normalized base, no trailing slash. */
  readonly base: string;
  /** Host, plus `:port` when non-default, bound into every signature. */
  readonly audience: string;
}

function isLoopbackHostname(host: string): boolean {
  return host === "localhost" || /^127\.\d+\.\d+\.\d+$/.test(host) || host === "[::1]";
}

/**
 * Like `scrip_core::spool::SpoolUrl`: https anywhere, or plain http to a loopback host only when
 * the page itself is served from a loopback origin. `pageHostname` is the page's
 * `window.location.hostname`, so a link cannot aim a visitor's browser at their own local
 * services.
 */
export function parseSpoolUrl(input: string, pageHostname?: string): SpoolUrl {
  let url: URL;
  try {
    url = new URL(input.trim());
  } catch {
    throw new LinkError("the spool URL is invalid");
  }
  const host = url.hostname.toLowerCase();
  const loopback = isLoopbackHostname(host);
  const pageLoopback = pageHostname !== undefined && isLoopbackHostname(pageHostname.toLowerCase());
  if (!(url.protocol === "https:" || (url.protocol === "http:" && loopback && pageLoopback))) {
    throw new LinkError(
      loopback ? "the spool must use https outside a loopback page" : "the spool must use https",
    );
  }
  if (url.username !== "" || url.password !== "" || url.search !== "" || url.hash !== "") {
    throw new LinkError("the spool URL must not carry credentials, a query or a fragment");
  }
  if (host === "" || host.length > 255) throw new LinkError("the spool URL needs a host");
  const audience = url.port === "" ? host : `${host}:${url.port}`;
  return { base: url.href.replace(/\/+$/, ""), audience };
}
