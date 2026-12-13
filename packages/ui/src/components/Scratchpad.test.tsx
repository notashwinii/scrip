import { act, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { ApiError } from "../api.js";
import { type Draft, type DraftStore, Scratchpad } from "./Scratchpad.js";

function textarea(): HTMLTextAreaElement {
  return screen.getByLabelText(/scratchpad text/i);
}

async function settle() {
  await act(async () => {
    await Promise.resolve();
    await Promise.resolve();
  });
}

/** A draft store held in memory, so tests see exactly what would survive an unmount. */
function memoryStore(start: Draft | null = null): DraftStore & { value: Draft | null } {
  return {
    value: start,
    load() {
      return this.value;
    },
    save(draft) {
      this.value = draft;
    },
  };
}

type Save = (text: string, base: string) => Promise<void>;

describe("Scratchpad", () => {
  beforeEach(() => {
    vi.useFakeTimers();
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it("saves once, after typing pauses, naming the text it started from", async () => {
    const onSave = vi.fn<Save>(async () => {});
    render(<Scratchpad remote="" onSave={onSave} delayMs={500} draftStore={memoryStore()} />);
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
    expect(onSave).toHaveBeenCalledWith("hey", "");
    expect(screen.getByText("Saved")).toBeInTheDocument();
  });

  it("keeps one save in flight and then saves the newest text from the saved one", async () => {
    const pending: Array<() => void> = [];
    const onSave = vi.fn<Save>(
      () =>
        new Promise<void>((resolve) => {
          pending.push(resolve);
        }),
    );
    render(<Scratchpad remote="a" onSave={onSave} delayMs={100} draftStore={memoryStore()} />);
    fireEvent.change(textarea(), { target: { value: "ab" } });
    act(() => vi.advanceTimersByTime(100));
    expect(onSave).toHaveBeenCalledTimes(1);
    // More typing while the first save runs: no second request yet.
    fireEvent.change(textarea(), { target: { value: "abc" } });
    act(() => vi.advanceTimersByTime(100));
    fireEvent.change(textarea(), { target: { value: "abcd" } });
    act(() => vi.advanceTimersByTime(100));
    expect(onSave).toHaveBeenCalledTimes(1);
    expect(screen.getByText("Saving…")).toBeInTheDocument();
    // The first finishes; the newest text follows, based on what was just saved.
    await act(async () => {
      pending[0]?.();
    });
    await settle();
    expect(onSave).toHaveBeenCalledTimes(2);
    expect(onSave).toHaveBeenLastCalledWith("abcd", "ab");
    await act(async () => {
      pending[1]?.();
    });
    await settle();
    expect(screen.getByText("Saved")).toBeInTheDocument();
  });

  it("saves at once when the field loses focus", async () => {
    const onSave = vi.fn<Save>(async () => {});
    render(<Scratchpad remote="a" onSave={onSave} delayMs={5000} draftStore={memoryStore()} />);
    fireEvent.change(textarea(), { target: { value: "ab" } });
    fireEvent.blur(textarea());
    await settle();
    expect(onSave).toHaveBeenCalledWith("ab", "a");
    act(() => vi.advanceTimersByTime(6000));
    await settle();
    expect(onSave).toHaveBeenCalledTimes(1);
  });

  it("takes a remote change while there are no local edits", () => {
    const store = memoryStore();
    const { rerender } = render(<Scratchpad remote="first" onSave={vi.fn()} draftStore={store} />);
    expect(textarea().value).toBe("first");
    rerender(<Scratchpad remote="from the phone" onSave={vi.fn()} draftStore={store} />);
    expect(textarea().value).toBe("from the phone");
    expect(screen.queryByText(/another device changed/i)).toBeNull();
  });

  it("never replaces unsaved edits with a remote change, and lets the person choose", async () => {
    const onSave = vi.fn<Save>(async () => {});
    const store = memoryStore();
    const { rerender } = render(
      <Scratchpad remote="base" onSave={onSave} delayMs={500} draftStore={store} />,
    );
    fireEvent.change(textarea(), { target: { value: "base + mine" } });
    rerender(
      <Scratchpad remote="base + theirs" onSave={onSave} delayMs={500} draftStore={store} />,
    );
    expect(textarea().value).toBe("base + mine");
    expect(screen.getByText(/another device changed the scratchpad/i)).toBeInTheDocument();
    // Keeping mine saves it over their version, deliberately.
    fireEvent.click(screen.getByRole("button", { name: "Keep mine" }));
    await settle();
    expect(onSave).toHaveBeenLastCalledWith("base + mine", "base + theirs");
    expect(screen.queryByText(/another device changed/i)).toBeNull();
  });

  it("shows a refused save as a conflict and does not retry it by itself", async () => {
    const onSave = vi.fn<Save>(async () => {
      throw new ApiError("conflict", "the scratchpad changed on another device");
    });
    const store = memoryStore();
    const { rerender } = render(
      <Scratchpad remote="base" onSave={onSave} delayMs={100} draftStore={store} />,
    );
    fireEvent.change(textarea(), { target: { value: "mine" } });
    act(() => vi.advanceTimersByTime(100));
    await settle();
    expect(screen.getByText("Not saved")).toBeInTheDocument();
    expect(screen.getByText(/another device changed the scratchpad/i)).toBeInTheDocument();
    fireEvent.change(textarea(), { target: { value: "mine!" } });
    act(() => vi.advanceTimersByTime(1000));
    await settle();
    expect(onSave).toHaveBeenCalledTimes(1);
    expect(textarea().value).toBe("mine!");
    // Their text arrives; the person takes it.
    rerender(<Scratchpad remote="theirs" onSave={onSave} delayMs={100} draftStore={store} />);
    fireEvent.click(screen.getByRole("button", { name: "Use their version" }));
    expect(textarea().value).toBe("theirs");
    expect(store.value).toBeNull();
  });

  it("can switch to the other device's version instead", () => {
    const onSave = vi.fn<Save>(async () => {});
    const store = memoryStore();
    const { rerender } = render(
      <Scratchpad remote="base" onSave={onSave} delayMs={500} draftStore={store} />,
    );
    fireEvent.change(textarea(), { target: { value: "mine" } });
    rerender(<Scratchpad remote="theirs" onSave={onSave} delayMs={500} draftStore={store} />);
    fireEvent.click(screen.getByRole("button", { name: "Use their version" }));
    expect(textarea().value).toBe("theirs");
    act(() => vi.advanceTimersByTime(1000));
    expect(onSave).not.toHaveBeenCalled();
  });

  it("keeps a failed save's text and says it will be saved later", async () => {
    const onSave = vi.fn<Save>(async () => {
      throw new ApiError("unreachable", "down");
    });
    const store = memoryStore();
    render(<Scratchpad remote="" onSave={onSave} delayMs={100} draftStore={store} />);
    fireEvent.change(textarea(), { target: { value: "x" } });
    act(() => vi.advanceTimersByTime(100));
    await settle();
    expect(screen.getByText(/not saved yet/i)).toBeInTheDocument();
    expect(textarea().value).toBe("x");
    expect(store.value).toEqual({ text: "x", base: "" });
  });

  it("keeps a draft across an unmount and saves it when mounted again", async () => {
    const store = memoryStore();
    const failing = vi.fn<Save>(async () => {
      throw new ApiError("unreachable", "down");
    });
    const first = render(
      <Scratchpad remote="base" onSave={failing} delayMs={100} draftStore={store} />,
    );
    fireEvent.change(textarea(), { target: { value: "typed while offline" } });
    // scripd goes away and the editor unmounts before the save timer fires.
    first.unmount();
    await settle();
    expect(store.value).toEqual({ text: "typed while offline", base: "base" });

    // Connected again: the editor comes back with the draft and saves it.
    const onSave = vi.fn<Save>(async () => {});
    render(<Scratchpad remote="base" onSave={onSave} delayMs={100} draftStore={store} />);
    expect(textarea().value).toBe("typed while offline");
    await settle();
    expect(onSave).toHaveBeenCalledWith("typed while offline", "base");
    expect(store.value).toBeNull();
  });

  it("waits for the first load before editing, and collapses", () => {
    const store = memoryStore();
    const { rerender } = render(<Scratchpad remote={null} onSave={vi.fn()} draftStore={store} />);
    expect(textarea()).toBeDisabled();
    rerender(<Scratchpad remote="loaded" onSave={vi.fn()} draftStore={store} />);
    expect(textarea()).toBeEnabled();
    expect(textarea().value).toBe("loaded");
    const toggle = screen.getByRole("button", { name: "Scratchpad" });
    expect(toggle).toHaveAttribute("aria-expanded", "true");
    fireEvent.click(toggle);
    expect(toggle).toHaveAttribute("aria-expanded", "false");
    expect(textarea()).not.toBeVisible();
  });
});
