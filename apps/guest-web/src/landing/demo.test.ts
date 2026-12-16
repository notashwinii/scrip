import { describe, expect, it } from "vitest";
import { ROOM_PAGE, classify, roomRedirect } from "./demo.js";

describe("landing page", () => {
  it("forwards old root-level room links to the room page, fragment intact", () => {
    expect(ROOM_PAGE).toBe("r/");
    expect(roomRedirect("#k=abc&e=123&s=https%3A%2F%2Fspool.example")).toBe(
      "#k=abc&e=123&s=https%3A%2F%2Fspool.example",
    );
    expect(roomRedirect("#e=1&k=abc")).toBe("#e=1&k=abc");
  });

  it("stays on the landing page without a room key", () => {
    expect(roomRedirect("")).toBeNull();
    expect(roomRedirect("#")).toBeNull();
    expect(roomRedirect("#pair-h")).toBeNull();
    expect(roomRedirect("#key=abc")).toBeNull();
    expect(roomRedirect("k=abc")).toBeNull();
  });

  it("shows typed text as the app would", () => {
    expect(classify("   ")).toBeNull();
    expect(classify("https://example.com/a?b=1")).toEqual({
      kind: "link",
      text: "https://example.com/a?b=1",
      meta: "example.com",
    });
    expect(classify("git status")?.kind).toBe("code");
    expect(classify("ls")?.kind).toBe("code");
    expect(classify("lsat prep")?.kind).toBe("text");
    expect(classify("buy milk")).toEqual({ kind: "text", text: "buy milk" });
    expect(classify("x".repeat(500))?.text).toHaveLength(120);
  });
});
