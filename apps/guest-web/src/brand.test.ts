// @vitest-environment jsdom
import { describe, expect, it } from "vitest";
import { brandLockup, scripMark } from "./brand.js";

describe("guest brand", () => {
  it("builds the mark from SVG elements with the two quarter paths", () => {
    const svg = scripMark("brand-mark");
    expect(svg.namespaceURI).toBe(["http:", "", "www.w3.org", "2000", "svg"].join("/"));
    expect(svg.getAttribute("aria-hidden")).toBe("true");
    expect(svg.getAttribute("viewBox")).toBe("39 39 178 178");
    expect(svg.textContent).toBe("");
    const paths = svg.querySelectorAll("path");
    expect(paths).toHaveLength(2);
    expect(paths[0]?.getAttribute("fill")).toBe("currentColor");
    expect(paths[1]?.getAttribute("class")).toBe("mark-secondary");
  });

  it("builds the header lockup with a wordmark and subtitle, hidden from screen readers", () => {
    const lockup = brandLockup("Guest room");
    expect(lockup.getAttribute("aria-hidden")).toBe("true");
    expect(lockup.querySelector("svg.brand-mark")).not.toBeNull();
    expect(lockup.querySelector(".brand-wordmark")?.textContent).toBe("Scrip");
    expect(lockup.querySelector(".brand-sub")?.textContent).toBe("Guest room");
  });
});
