/** Pure helpers behind the landing page, kept free of the DOM so they can be tested. */

/** Where guest rooms open, relative to the site root. */
export const ROOM_PAGE = "r/";

export interface Clip {
  readonly kind: "text" | "link" | "code" | "file";
  readonly text: string;
  readonly meta?: string;
}

/**
 * The fragment to forward to the room page when a guest room link was opened at the site root
 * (as links made before rooms moved to `/r/` were), or `null` to show the landing page.
 */
export function roomRedirect(hash: string): string | null {
  if (!hash.startsWith("#")) return null;
  const params = new URLSearchParams(hash.slice(1));
  return params.has("k") ? hash : null;
}

const SHELL = /^(?:sudo |git |npm |pnpm |cargo |ssh |cd |ls\b|curl |docker )/;

/** What the demo shows for something typed into it, or `null` for blank input. */
export function classify(input: string): Clip | null {
  const text = input.trim().slice(0, 120);
  if (text === "") return null;
  if (/^https?:\/\/\S+$/i.test(text)) {
    try {
      return { kind: "link", text, meta: new URL(text).host };
    } catch {
      return { kind: "text", text };
    }
  }
  if (SHELL.test(text) || /[{};]$/.test(text)) return { kind: "code", text };
  return { kind: "text", text };
}
