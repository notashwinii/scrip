/**
 * Frame busting. The host sends `Content-Security-Policy: frame-ancestors 'none'` and
 * `X-Frame-Options: DENY` (see `public/_headers`), but a page served from somewhere else may not
 * get those headers. A framed guest page would let the embedding page click through the UI and
 * read what the person types, so it refuses to open the room at all.
 */

/** Shown instead of the room when the page does not own its window. */
export const FRAMED_NOTICE =
  "This page cannot be opened inside another page. Open the guest link directly.";

/** The parts of `window` the guard needs, so it can be tested without a browser. */
export interface FrameTarget {
  readonly top: unknown;
  readonly self: unknown;
}

/** Whether this document is embedded in another page (an iframe, embed or object). */
export function isFramed(target: FrameTarget): boolean {
  return target.top !== target.self;
}

/** The notice to show instead of the room, or `null` when the page owns its window. */
export function frameRefusal(target: FrameTarget): string | null {
  return isFramed(target) ? FRAMED_NOTICE : null;
}
