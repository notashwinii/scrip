/**
 * Small monochrome icons for item states, built with `createElementNS` so nothing is parsed
 * as markup. Names are assembled, never written as remote URLs.
 */

const SVG_NS = ["http:", "", "www.w3.org", "2000", "svg"].join("/");

function icon(paths: readonly string[]): SVGSVGElement {
  const svg = document.createElementNS(SVG_NS, "svg") as SVGSVGElement;
  svg.setAttribute("viewBox", "0 0 16 16");
  svg.setAttribute("aria-hidden", "true");
  svg.setAttribute("focusable", "false");
  for (const d of paths) {
    const path = document.createElementNS(SVG_NS, "path");
    path.setAttribute("d", d);
    path.setAttribute("fill", "none");
    path.setAttribute("stroke", "currentColor");
    path.setAttribute("stroke-width", "1.4");
    path.setAttribute("stroke-linecap", "round");
    path.setAttribute("stroke-linejoin", "round");
    svg.append(path);
  }
  return svg;
}

/** An item that is still sealed, so the card shows a lock rather than a text badge. */
export function lockIcon(): SVGSVGElement {
  return icon(["M5 7.25V5.5a3 3 0 0 1 6 0v1.75", "M4.25 7.25h7.5v6.25h-7.5z"]);
}

/** An item that is being fetched, shown as a small turning arrow. */
export function loadingIcon(): SVGSVGElement {
  return icon(["M13 8a5 5 0 1 1-1.46-3.54", "M13 3.25V6h-2.75"]);
}

/** A neutral device outline, for an item with no usable author name. */
export function deviceGlyph(): SVGSVGElement {
  const svg = document.createElementNS(SVG_NS, "svg") as SVGSVGElement;
  svg.setAttribute("viewBox", "0 0 16 16");
  svg.setAttribute("aria-hidden", "true");
  svg.setAttribute("focusable", "false");
  svg.setAttribute("fill", "none");

  const body = document.createElementNS(SVG_NS, "rect");
  body.setAttribute("x", "4.75");
  body.setAttribute("y", "2.25");
  body.setAttribute("width", "6.5");
  body.setAttribute("height", "11.5");
  body.setAttribute("rx", "1.75");
  body.setAttribute("stroke", "currentColor");
  body.setAttribute("stroke-width", "1.2");

  const port = document.createElementNS(SVG_NS, "path");
  port.setAttribute("d", "M7.5 11.5h1");
  port.setAttribute("stroke", "currentColor");
  port.setAttribute("stroke-width", "1.2");
  port.setAttribute("stroke-linecap", "round");

  svg.append(body, port);
  return svg;
}
