import { afterEach, describe, expect, it } from "vitest";
import { suppressFocusRing, trackFocusMode } from "./focus.js";

afterEach(() => {
  delete document.documentElement.dataset.focusMode;
});

describe("trackFocusMode", () => {
  it("marks a pointer press, then a Tab, as how focus arrived", () => {
    const stop = trackFocusMode(document);
    document.dispatchEvent(new Event("pointerdown", { bubbles: true }));
    expect(document.documentElement.dataset.focusMode).toBe("pointer");

    // Typing does not turn the keyboard ring on: the person is still editing what they clicked.
    document.dispatchEvent(new KeyboardEvent("keydown", { key: "a", bubbles: true }));
    expect(document.documentElement.dataset.focusMode).toBe("pointer");

    document.dispatchEvent(new KeyboardEvent("keydown", { key: "Tab", bubbles: true }));
    expect(document.documentElement.dataset.focusMode).toBe("keyboard");
    stop();
  });

  it("stops following when removed", () => {
    const stop = trackFocusMode(document);
    stop();
    document.dispatchEvent(new Event("pointerdown", { bubbles: true }));
    expect(document.documentElement.dataset.focusMode).toBeUndefined();
  });

  it("quiets the ring for focus moved by code until Tab or a press", () => {
    const stop = trackFocusMode(document);
    suppressFocusRing(document);
    expect(document.documentElement.dataset.focusMode).toBe("script");

    document.dispatchEvent(new KeyboardEvent("keydown", { key: "Tab", bubbles: true }));
    expect(document.documentElement.dataset.focusMode).toBe("keyboard");

    suppressFocusRing(document);
    document.dispatchEvent(new Event("pointerdown", { bubbles: true }));
    expect(document.documentElement.dataset.focusMode).toBe("pointer");
    stop();
  });
});
