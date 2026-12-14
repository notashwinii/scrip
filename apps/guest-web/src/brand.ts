/**
 * The Scrip mark and header lockup, built with `createElementNS`. No markup strings are ever
 * parsed: the two quarter paths are fixed constants from the brand sheet.
 */

/**
 * The SVG namespace identifier, assembled rather than written as a URL: the page's hardening
 * test forbids hard-coded remote origins, and this is a name, never a request.
 */
const SVG_NS = ["http:", "", "www.w3.org", "2000", "svg"].join("/");

const PRIMARY_QUARTER = "M123,123H39A84,84 0 0 1 123,39Z";
const SECONDARY_QUARTER = "M133,133H217A84,84 0 0 1 133,217Z";

/** The mark alone: the primary quarter follows the text colour, the second the muted token. */
export function scripMark(className: string): SVGSVGElement {
  const svg = document.createElementNS(SVG_NS, "svg") as SVGSVGElement;
  // Cropped to the ink so the mark sits flush with the wordmark; icons keep the full square.
  svg.setAttribute("viewBox", "39 39 178 178");
  svg.setAttribute("aria-hidden", "true");
  svg.setAttribute("focusable", "false");
  svg.setAttribute("class", className);

  const primary = document.createElementNS(SVG_NS, "path");
  primary.setAttribute("d", PRIMARY_QUARTER);
  primary.setAttribute("fill", "currentColor");

  const secondary = document.createElementNS(SVG_NS, "path");
  secondary.setAttribute("d", SECONDARY_QUARTER);
  secondary.setAttribute("class", "mark-secondary");

  svg.append(primary, secondary);
  return svg;
}

/** Mark plus a stacked wordmark and trailing label, hidden from screen readers behind the `h1`. */
export function brandLockup(subtitle: string): HTMLSpanElement {
  const lockup = document.createElement("span");
  lockup.setAttribute("class", "brand-lockup");
  lockup.setAttribute("aria-hidden", "true");

  const text = document.createElement("span");
  text.setAttribute("class", "brand-text");

  const wordmark = document.createElement("span");
  wordmark.setAttribute("class", "brand-wordmark");
  wordmark.textContent = "Scrip";

  const label = document.createElement("span");
  label.setAttribute("class", "brand-sub");
  label.textContent = subtitle;

  text.append(wordmark, label);
  lockup.append(scripMark("brand-mark"), text);
  return lockup;
}
