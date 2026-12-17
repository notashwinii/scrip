import { render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { useState } from "react";
import { describe, expect, it, vi } from "vitest";
import {
  WALKTHROUGH_KEY,
  Walkthrough,
  placeNear,
  walkthroughSeen,
  walkthroughSteps,
} from "./Walkthrough.js";

function Harness() {
  const [open, setOpen] = useState(false);
  return (
    <>
      <button type="button" onClick={() => setOpen(true)}>
        Open tour
      </button>
      {open && <Walkthrough platform="desktop" onClose={() => setOpen(false)} />}
    </>
  );
}

describe("Walkthrough", () => {
  it("starts on the first step with its dots and controls", () => {
    render(<Walkthrough platform="desktop" onClose={vi.fn()} />);

    const card = screen.getByRole("dialog", { name: "Your clips" });
    expect(card).toBeInTheDocument();
    expect(card).toHaveTextContent("Everything you add shows up on all your paired devices.");
    expect(screen.getByText("Step 1 of 4")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Skip" })).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Back" })).toBeNull();
    expect(screen.getByRole("button", { name: "Next" })).toBeInTheDocument();
  });

  it("moves between steps and finishes with Done", async () => {
    const user = userEvent.setup();
    render(<Walkthrough platform="desktop" onClose={vi.fn()} />);

    const next = screen.getByRole("button", { name: "Next" });
    await user.click(next);
    expect(next).toHaveFocus();
    expect(screen.getByRole("dialog", { name: "Add a clip" })).toBeInTheDocument();
    expect(screen.getByText("Step 2 of 4")).toBeInTheDocument();

    await user.click(screen.getByRole("button", { name: "Back" }));
    expect(screen.getByRole("dialog", { name: "Your clips" })).toBeInTheDocument();

    await user.click(screen.getByRole("button", { name: "Next" }));
    await user.click(screen.getByRole("button", { name: "Next" }));
    await user.click(screen.getByRole("button", { name: "Next" }));
    expect(screen.getByRole("dialog", { name: "Clipboard sync" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Done" })).toBeInTheDocument();
  });

  it("marks seen when skipped and when finished", async () => {
    const user = userEvent.setup();
    const onClose = vi.fn();
    const { unmount } = render(<Walkthrough platform="desktop" onClose={onClose} />);

    await user.click(screen.getByRole("button", { name: "Skip" }));
    expect(onClose).toHaveBeenCalledTimes(1);
    expect(window.localStorage.getItem(WALKTHROUGH_KEY)).toBe("1");
    expect(walkthroughSeen()).toBe(true);

    window.localStorage.clear();
    unmount();
    const done = vi.fn();
    render(<Walkthrough platform="desktop" onClose={done} />);
    await user.click(screen.getByRole("button", { name: "Next" }));
    await user.click(screen.getByRole("button", { name: "Next" }));
    await user.click(screen.getByRole("button", { name: "Next" }));
    await user.click(screen.getByRole("button", { name: "Done" }));
    expect(done).toHaveBeenCalledTimes(1);
    expect(walkthroughSeen()).toBe(true);
  });

  it("closes and marks seen with Escape", async () => {
    const user = userEvent.setup();
    const onClose = vi.fn();
    render(<Walkthrough platform="desktop" onClose={onClose} />);

    await user.keyboard("{Escape}");
    expect(onClose).toHaveBeenCalledTimes(1);
    expect(walkthroughSeen()).toBe(true);
  });

  it("shows the clipboard step for the platform", () => {
    const phone = walkthroughSteps("phone");
    expect(phone).toHaveLength(4);
    expect(phone[3]?.title).toBe("Clipboard on open");
    expect(phone[3]?.body).toContain("Phones only let apps use the clipboard");

    const desktop = walkthroughSteps("desktop");
    expect(desktop).toHaveLength(4);
    expect(desktop[3]?.title).toBe("Clipboard sync");
    expect(desktop[3]?.body).toContain("scrip clipboard on");
  });

  it("renders the phone clipboard step with its settings anchor", () => {
    render(<Walkthrough platform="phone" onClose={vi.fn()} />);
    expect(screen.getByRole("dialog", { name: "Your clips" })).toBeInTheDocument();
    expect(walkthroughSteps("phone")[3]?.anchor).toBe("settings");
  });

  it("still renders when storage throws", async () => {
    const user = userEvent.setup();
    vi.spyOn(Storage.prototype, "getItem").mockImplementation(() => {
      throw new Error("storage denied");
    });
    vi.spyOn(Storage.prototype, "setItem").mockImplementation(() => {
      throw new Error("storage denied");
    });

    expect(walkthroughSeen()).toBe(false);
    const onClose = vi.fn();
    render(<Walkthrough platform="desktop" onClose={onClose} />);
    expect(screen.getByRole("dialog", { name: "Your clips" })).toBeInTheDocument();

    await user.click(screen.getByRole("button", { name: "Skip" }));
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("moves focus into the card and back where it was", async () => {
    const user = userEvent.setup();
    render(<Harness />);
    const trigger = screen.getByRole("button", { name: "Open tour" });

    await user.click(trigger);
    expect(screen.getByRole("dialog", { name: "Your clips" })).toHaveFocus();

    await user.keyboard("{Escape}");
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(trigger).toHaveFocus();
  });
});

describe("placeNear", () => {
  const card = { width: 200, height: 100 };
  const viewport = { width: 800, height: 600 };

  it("puts the card below an anchor when there is room", () => {
    expect(placeNear({ top: 100, left: 300, width: 40, height: 32 }, card, viewport)).toEqual({
      top: 142,
      left: 220,
    });
  });

  it("puts the card above an anchor near the bottom", () => {
    expect(placeNear({ top: 540, left: 300, width: 40, height: 32 }, card, viewport)).toEqual({
      top: 430,
      left: 220,
    });
  });

  it("keeps the card inside the viewport", () => {
    expect(placeNear({ top: 0, left: 0, width: 40, height: 32 }, card, viewport).left).toBe(12);
    expect(placeNear({ top: 0, left: 780, width: 40, height: 32 }, card, viewport).left).toBe(588);
  });
});
