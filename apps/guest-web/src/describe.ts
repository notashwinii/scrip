/**
 * How a card is presented: plain strings only (the page puts them in `textContent`, never in
 * HTML), with untrusted names sanitized and links checked before they become clickable.
 */

import { formatSize } from "@scrip/ui/text";
import type { GuestCard } from "./card.js";
import { oneLine } from "./format.js";
import { sanitizeFileName } from "./names.js";

/** Picture types the page previews (decoded as images only; never scripts or documents). */
const PREVIEWABLE = new Set(["image/png", "image/jpeg", "image/gif", "image/webp", "image/avif"]);

export interface CardView {
  readonly kind: "Text" | "Link" | "File" | "Closed";
  /** One-line title for the item. */
  readonly title: string;
  /** Size and type, for files. */
  readonly detail: string;
  /** The URL to open, only for well-formed http(s) links. */
  readonly href: string | null;
  /** File name to save under (sanitized). */
  readonly fileName: string | null;
  /** MIME type of a picture preview, if the file claims a previewable picture type. */
  readonly preview: string | null;
}

export function linkHost(raw: string): string {
  try {
    return new URL(raw).hostname.replace(/^www\./, "");
  } catch {
    return "";
  }
}

export function safeHref(url: string): string | null {
  try {
    const parsed = new URL(url);
    return parsed.protocol === "https:" || parsed.protocol === "http:" ? parsed.href : null;
  } catch {
    return null;
  }
}

export function describeCard(card: GuestCard): CardView {
  const body = card.body;
  switch (body.kind) {
    case "text":
      return {
        kind: "Text",
        title: oneLine(body.text, 80),
        detail: "",
        href: null,
        fileName: null,
        preview: null,
      };
    case "link":
      return {
        kind: "Link",
        title: oneLine(body.url, 120),
        detail: "",
        href: safeHref(body.url),
        fileName: null,
        preview: null,
      };
    case "closed":
      return {
        kind: "Closed",
        title: "The room was closed",
        detail: "",
        href: null,
        fileName: null,
        preview: null,
      };
    case "file": {
      const fileName = sanitizeFileName(body.name);
      return {
        kind: "File",
        title: fileName,
        detail: [formatSize(body.bytes.length), body.mime].filter(Boolean).join(" · "),
        href: null,
        fileName,
        preview: PREVIEWABLE.has(body.mime) ? body.mime : null,
      };
    }
  }
}
