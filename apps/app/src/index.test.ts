import { describe, expect, it } from "vitest";
import { prepareShelfFeed } from "./index.js";

describe("prepareShelfFeed", () => {
  it("returns empty feed cleanly", () => {
    expect(prepareShelfFeed([])).toEqual([]);
  });
});
