import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { useState } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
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

/** A real DOM rect, so placement and spotlight maths see a target. */
function rectOf(top: number, left: number, width: number, height: number): DOMRect {
  const right = left + width;
  const bottom = top + height;
  return {
    top,
    left,
    width,
    height,
    right,
    bottom,
    x: left,
    y: top,
    toJSON: () => ({ top, left, width, height, right, bottom, x: left, y: top }),
  };
}

function stubRect(element: Element, rect: DOMRect): void {
  vi.spyOn(element, "getBoundingClientRect").mockReturnValue(rect);
}

afterEach(() => {
  vi.unstubAllGlobals();
});

describe("Walkthrough", () => {
  it("starts on the first step with its counter, controls and stable layout", () => {
    render(<Walkthrough platform="desktop" onClose={vi.fn()} />);

    const card = screen.getByRole("dialog", { name: "Your clips" });
    expect(card).toBeInTheDocument();
    expect(card).toHaveTextContent("Everything you add shows up on all your paired devices.");
    expect(screen.getByText("Step 1 of 4")).toBeInTheDocument();
    expect(screen.getByText("1 of 4")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Skip" })).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Back" })).toBeNull();
    expect(card.querySelector("[data-walkthrough-back]")).not.toBeNull();
    expect(screen.getByRole("button", { name: "Next" })).toBeInTheDocument();
  });

  it("moves focus to the primary button, not the card, and never rings the card", async () => {
    const user = userEvent.setup();
    render(<Walkthrough platform="desktop" onClose={vi.fn()} />);

    const card = screen.getByRole("dialog", { name: "Your clips" });
    const next = screen.getByRole("button", { name: "Next" });
    expect(next).toHaveFocus();
    expect(card).not.toHaveFocus();
    expect(card.className).not.toMatch(/outline|ring/);
    expect(document.documentElement.dataset.focusMode).toBe("script");

    await user.click(next);
    expect(screen.getByRole("dialog", { name: "Add a clip" })).toBe(next.closest("dialog"));
  });

  it("keeps the same card and Back slot on every step", async () => {
    const user = userEvent.setup();
    render(<Walkthrough platform="desktop" onClose={vi.fn()} />);

    const card = screen.getByRole("dialog", { name: "Your clips" });
    const before = card.className;
    await user.click(screen.getByRole("button", { name: "Next" }));
    expect(screen.getByRole("dialog", { name: "Add a clip" })).toBe(card);
    expect(card.className).toBe(before);
    expect(card.querySelector("[data-walkthrough-back]")).not.toBeNull();
    expect(screen.getByRole("button", { name: "Back" })).toBeInTheDocument();
    expect(screen.getByText("2 of 4")).toBeInTheDocument();
  });

  it("marks seen when skipped and when the tour is finished", async () => {
    const user = userEvent.setup();
    const onClose = vi.fn();
    const onOpenPairing = vi.fn();
    const { unmount } = render(
      <Walkthrough platform="desktop" onClose={onClose} onOpenPairing={onOpenPairing} />,
    );

    await user.click(screen.getByRole("button", { name: "Skip" }));
    expect(onClose).toHaveBeenCalledTimes(1);
    expect(onOpenPairing).not.toHaveBeenCalled();
    expect(window.localStorage.getItem(WALKTHROUGH_KEY)).toBe("1");
    expect(walkthroughSeen()).toBe(true);

    window.localStorage.clear();
    unmount();
    const done = vi.fn();
    render(<Walkthrough platform="desktop" onClose={done} onOpenPairing={onOpenPairing} />);
    await user.click(screen.getByRole("button", { name: "Next" }));
    await user.click(screen.getByRole("button", { name: "Next" }));
    await user.click(screen.getByRole("button", { name: "Next" }));
    expect(screen.getByRole("dialog", { name: "Add a device" })).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "Add a device" }));
    expect(done).toHaveBeenCalledTimes(1);
    await waitFor(() => expect(onOpenPairing).toHaveBeenCalledTimes(1));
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
    expect(phone[2]?.title).toBe("Clipboard on open");
    expect(phone[2]?.body).toContain("when Scrip opens");
    expect(phone[2]?.anchor).toBe("settings");
    expect(phone[3]?.title).toBe("Add a device");
    expect(phone[3]?.anchor).toBe("add-device");

    const desktop = walkthroughSteps("desktop");
    expect(desktop).toHaveLength(4);
    expect(desktop[2]?.title).toBe("Clipboard sync");
    expect(desktop[2]?.body).toContain("scrip clipboard on");
    expect(desktop[3]?.title).toBe("Add a device");
  });

  it("renders a scrim and a spotlight around the target", async () => {
    const user = userEvent.setup();
    const { container } = render(
      <>
        <div data-walkthrough="composer" data-testid="composer" />
        <Walkthrough platform="desktop" onClose={vi.fn()} />
      </>,
    );
    const target = screen.getByTestId("composer");
    stubRect(target, rectOf(100, 100, 200, 40));

    await user.click(screen.getByRole("button", { name: "Next" }));
    const spotlight = await waitFor(() => {
      const found = container.querySelector<HTMLElement>("[data-walkthrough-spotlight]");
      if (found === null) throw new Error("no spotlight yet");
      return found;
    });
    expect(spotlight.style.top).toBe("94px");
    expect(spotlight.style.left).toBe("94px");
    expect(spotlight.style.width).toBe("212px");
    expect(spotlight.style.height).toBe("52px");
    expect(spotlight.style.borderRadius).not.toBe("");
    expect(container.querySelectorAll("[data-walkthrough-scrim]")).toHaveLength(4);
    expect(container.querySelector("[data-walkthrough-arrow]")).not.toBeNull();
    // The card is placed near the target, not in the middle of the window.
    expect(screen.getByRole("dialog", { name: "Add a clip" })).toHaveStyle({ top: "150px" });
  });

  it("recomputes the spotlight when the window or target moves", async () => {
    const user = userEvent.setup();
    const { container } = render(
      <>
        <div data-walkthrough="composer" data-testid="composer" />
        <Walkthrough platform="desktop" onClose={vi.fn()} />
      </>,
    );
    const target = screen.getByTestId("composer");
    stubRect(target, rectOf(100, 100, 200, 40));
    await user.click(screen.getByRole("button", { name: "Next" }));

    const spotlight = await waitFor(() => {
      const found = container.querySelector<HTMLElement>("[data-walkthrough-spotlight]");
      if (found === null) throw new Error("no spotlight yet");
      return found;
    });
    expect(spotlight.style.top).toBe("94px");

    vi.mocked(target.getBoundingClientRect).mockReturnValue(rectOf(200, 120, 200, 40));
    fireEvent(window, new Event("resize"));
    await waitFor(() => expect(spotlight.style.top).toBe("194px"));
    expect(spotlight.style.left).toBe("114px");
  });

  it("tapping the composer ends the tour and puts the cursor in it", async () => {
    const user = userEvent.setup();
    const onClose = vi.fn();
    const onFocusComposer = vi.fn();
    render(
      <>
        <div data-walkthrough="composer" data-testid="composer" />
        <Walkthrough platform="desktop" onClose={onClose} onFocusComposer={onFocusComposer} />
      </>,
    );
    const target = screen.getByTestId("composer");
    stubRect(target, rectOf(100, 100, 200, 40));
    await user.click(screen.getByRole("button", { name: "Next" }));

    await user.click(target);
    expect(onClose).toHaveBeenCalledTimes(1);
    await waitFor(() => expect(onFocusComposer).toHaveBeenCalledTimes(1));
    expect(walkthroughSeen()).toBe(true);
  });

  it("tapping the add-device control lets its own action run and retires the tour", async () => {
    const user = userEvent.setup();
    const onClose = vi.fn();
    const onPair = vi.fn();
    render(
      <>
        <button type="button" data-walkthrough="add-device" onClick={onPair}>
          Add device
        </button>
        <Walkthrough platform="desktop" onClose={onClose} />
      </>,
    );
    const target = screen.getByRole("button", { name: "Add device" });
    stubRect(target, rectOf(20, 700, 120, 32));
    await user.click(screen.getByRole("button", { name: "Next" }));
    await user.click(screen.getByRole("button", { name: "Next" }));
    await user.click(screen.getByRole("button", { name: "Next" }));

    await user.click(target);
    expect(onPair).toHaveBeenCalledTimes(1);
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("opens Settings from the phone step instead of the avatar's own menu", async () => {
    const user = userEvent.setup();
    const onOpenSettings = vi.fn();
    const onAvatar = vi.fn();
    render(
      <>
        <div data-walkthrough="composer" data-testid="composer" />
        <button type="button" data-walkthrough="settings" onClick={onAvatar}>
          Device menu
        </button>
        <Walkthrough platform="phone" onClose={vi.fn()} onOpenSettings={onOpenSettings} />
      </>,
    );
    stubRect(screen.getByTestId("composer"), rectOf(100, 100, 300, 40));
    const avatar = screen.getByRole("button", { name: "Device menu" });
    stubRect(avatar, rectOf(20, 700, 32, 32));

    await user.click(screen.getByRole("button", { name: "Next" }));
    await user.click(screen.getByRole("button", { name: "Next" }));
    expect(screen.getByRole("dialog", { name: "Clipboard on open" })).toBeInTheDocument();

    await user.click(avatar);
    expect(onAvatar).not.toHaveBeenCalled();
    await waitFor(() => expect(onOpenSettings).toHaveBeenCalledTimes(1));
  });

  it("keeps the scrim inert: clicking it does nothing", async () => {
    const user = userEvent.setup();
    const onClose = vi.fn();
    const { container } = render(<Walkthrough platform="desktop" onClose={onClose} />);

    const scrim = container.querySelector<HTMLElement>("[data-walkthrough-scrim]");
    if (scrim === null) throw new Error("no scrim");
    await user.click(scrim);
    expect(onClose).not.toHaveBeenCalled();
  });

  it("uses the reduced-motion path when the person asks for it", () => {
    vi.stubGlobal("matchMedia", (query: string) => ({
      matches: query.includes("prefers-reduced-motion"),
      media: query,
      onchange: null,
      addEventListener: vi.fn(),
      removeEventListener: vi.fn(),
      addListener: vi.fn(),
      removeListener: vi.fn(),
      dispatchEvent: vi.fn(),
    }));
    const { container } = render(<Walkthrough platform="desktop" onClose={vi.fn()} />);
    expect(container.querySelector("[data-walkthrough-layer]")).toHaveAttribute(
      "data-motion",
      "reduced",
    );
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

  it("moves focus into the card's primary button and back where it was", async () => {
    const user = userEvent.setup();
    render(<Harness />);
    const trigger = screen.getByRole("button", { name: "Open tour" });

    await user.click(trigger);
    expect(screen.getByRole("button", { name: "Next" })).toHaveFocus();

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
      side: "below",
      arrow: 100,
    });
  });

  it("puts the card above an anchor near the bottom", () => {
    expect(placeNear({ top: 540, left: 300, width: 40, height: 32 }, card, viewport)).toEqual({
      top: 430,
      left: 220,
      side: "above",
      arrow: 100,
    });
  });

  it("keeps the card inside the viewport and its arrow on the card", () => {
    expect(placeNear({ top: 0, left: 0, width: 40, height: 32 }, card, viewport).left).toBe(12);
    expect(placeNear({ top: 0, left: 780, width: 40, height: 32 }, card, viewport).left).toBe(588);
    expect(placeNear({ top: 0, left: 0, width: 40, height: 32 }, card, viewport).arrow).toBe(18);
    expect(placeNear({ top: 0, left: 780, width: 40, height: 32 }, card, viewport).arrow).toBe(182);
  });
});
