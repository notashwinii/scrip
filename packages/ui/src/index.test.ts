import { describe, expect, it } from "vitest";
import { sortDropCards } from "./index.js";

describe("sortDropCards", () => {
  it("orders pinned cards above newer unpinned cards, then newest first", () => {
    const sorted = sortDropCards([
      { id: "01", kind: "text", title: "Older unpinned", pinned: false, createdAtMs: 100 },
      { id: "02", kind: "link", title: "Older pinned", pinned: true, createdAtMs: 50 },
      { id: "03", kind: "code", title: "Newer unpinned", pinned: false, createdAtMs: 200 },
    ]);

    expect(sorted.map((c) => c.id)).toEqual(["02", "03", "01"]);
  });
});
