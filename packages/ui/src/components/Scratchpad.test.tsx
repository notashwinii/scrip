import { act, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { Scratchpad } from "./Scratchpad.js";

function textarea(): HTMLTextAreaElement {
  return screen.getByLabelText(/scratchpad text/i);
}

async function settle() {
  await act(async () => {
    await Promise.resolve();
  });
}

describe("Scratchpad", () => {
  beforeEach(() => {
    vi.useFakeTimers();
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it("saves once, after typing pauses, with the final text", async () => {
    const onSave = vi.fn(async (_text: string) => {});
    render(<Scratchpad remote="" onSave={onSave} delayMs={500} />);
    fireEvent.change(textarea(), { target: { value: "h" } });
    act(() => vi.advanceTimersByTime(300));
    fireEvent.change(textarea(), { target: { value: "he" } });
    act(() => vi.advanceTimersByTime(300));
    fireEvent.change(textarea(), { target: { value: "hey" } });
    act(() => vi.advanceTimersByTime(499));
    expect(onSave).not.toHaveBeenCalled();
    act(() => vi.advanceTimersByTime(1));
    await settle();
    expect(onSave).toHaveBeenCalledTimes(1);
    expect(onSave).toHaveBeenCalledWith("hey");
    expect(screen.getByText("Saved")).toBeInTheDocument();
  });

  it("saves at once when the field loses focus", async () => {
    const onSave = vi.fn(async (_text: string) => {});
    render(<Scratchpad remote="a" onSave={onSave} delayMs={5000} />);
    fireEvent.change(textarea(), { target: { value: "ab" } });
    fireEvent.blur(textarea());
    await settle();
    expect(onSave).toHaveBeenCalledWith("ab");
    // The pending timer was cleared: no second save.
    act(() => vi.advanceTimersByTime(6000));
    await settle();
    expect(onSave).toHaveBeenCalledTimes(1);
  });

  it("takes a remote change while there are no local edits", () => {
    const { rerender } = render(<Scratchpad remote="first" onSave={vi.fn()} />);
    expect(textarea().value).toBe("first");
    rerender(<Scratchpad remote="from the phone" onSave={vi.fn()} />);
    expect(textarea().value).toBe("from the phone");
    expect(screen.queryByText(/another device changed/i)).toBeNull();
  });

  it("never replaces unsaved edits with a remote change", async () => {
    const onSave = vi.fn(async (_text: string) => {});
    const { rerender } = render(<Scratchpad remote="base" onSave={onSave} delayMs={500} />);
    fireEvent.change(textarea(), { target: { value: "base + mine" } });
    rerender(<Scratchpad remote="base + theirs" onSave={onSave} delayMs={500} />);
    expect(textarea().value).toBe("base + mine");
    expect(screen.getByText(/another device changed the scratchpad/i)).toBeInTheDocument();
    // Saving the local edits wins and clears the notice.
    act(() => vi.advanceTimersByTime(500));
    await settle();
    expect(onSave).toHaveBeenCalledWith("base + mine");
    expect(screen.queryByText(/another device changed/i)).toBeNull();
    // Our own save coming back changes nothing.
    rerender(<Scratchpad remote="base + mine" onSave={onSave} delayMs={500} />);
    expect(textarea().value).toBe("base + mine");
  });

  it("can switch to the other device's version instead", () => {
    const onSave = vi.fn(async (_text: string) => {});
    const { rerender } = render(<Scratchpad remote="base" onSave={onSave} delayMs={500} />);
    fireEvent.change(textarea(), { target: { value: "mine" } });
    rerender(<Scratchpad remote="theirs" onSave={onSave} delayMs={500} />);
    fireEvent.click(screen.getByRole("button", { name: "Use their version" }));
    expect(textarea().value).toBe("theirs");
    act(() => vi.advanceTimersByTime(1000));
    expect(onSave).not.toHaveBeenCalled();
  });

  it("says when a save failed", async () => {
    const onSave = vi.fn(async (_text: string) => {
      throw new Error("down");
    });
    render(<Scratchpad remote="" onSave={onSave} delayMs={100} />);
    fireEvent.change(textarea(), { target: { value: "x" } });
    act(() => vi.advanceTimersByTime(100));
    await settle();
    expect(screen.getByText(/not saved/i)).toBeInTheDocument();
    expect(textarea().value).toBe("x");
  });

  it("waits for the first load before editing, and collapses", () => {
    const { rerender } = render(<Scratchpad remote={null} onSave={vi.fn()} />);
    expect(textarea()).toBeDisabled();
    rerender(<Scratchpad remote="loaded" onSave={vi.fn()} />);
    expect(textarea()).toBeEnabled();
    expect(textarea().value).toBe("loaded");
    const toggle = screen.getByRole("button", { name: "Scratchpad" });
    expect(toggle).toHaveAttribute("aria-expanded", "true");
    fireEvent.click(toggle);
    expect(toggle).toHaveAttribute("aria-expanded", "false");
    expect(textarea()).not.toBeVisible();
  });
});
