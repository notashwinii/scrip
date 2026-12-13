import { act, render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi } from "vitest";
import { ScripApp } from "../App.js";
import type { Item } from "../api.js";
import { age, expiresIn, isoTime } from "../format.js";
import { createMockApi } from "../mock.js";
import { Composer } from "./Composer.js";
import { ErrorBoundary } from "./ErrorBoundary.js";
import { ItemCard } from "./Feed.js";

const NOW = 1_800_000_000_000;

function textItem(createdAtMs: number, expiresAtMs = NOW + 1000): Item {
  return {
    id: "0190a1b2-0000-7000-8000-0000deadbeef",
    kind: "text",
    createdAtMs,
    expiresAtMs,
    author: "phone",
    pinned: true,
    pending: false,
    text: "x",
  };
}

const actions = {
  onCopy: vi.fn(),
  onOpen: vi.fn(),
  onPin: vi.fn(),
  onBurn: vi.fn(),
};

describe("timestamps from other devices", () => {
  it("never throw, whatever the number", () => {
    for (const bad of [Number.MAX_VALUE, -Number.MAX_VALUE, 9.2e18, -9.2e18, Number.NaN]) {
      expect(isoTime(bad)).toBeUndefined();
      expect(() => age(NOW - bad)).not.toThrow();
      expect(() => expiresIn(bad, NOW)).not.toThrow();
    }
    expect(isoTime(0)).toBe("1970-01-01T00:00:00.000Z");
    expect(age(Number.NaN)).toBe("?");
  });

  it("render a card with an impossible creation time", () => {
    render(<ItemCard item={textItem(9.2e18, -9.2e18)} nowMs={NOW} busy={false} {...actions} />);
    expect(screen.getByRole("article")).toBeInTheDocument();
  });
});

describe("ErrorBoundary", () => {
  function Broken(): never {
    throw new Error("render failed: bad <b>data</b>");
  }

  it("replaces a crashed window with a message and a Reload button", async () => {
    const user = userEvent.setup();
    const onReload = vi.fn();
    vi.spyOn(console, "error").mockImplementation(() => {});
    render(
      <ErrorBoundary onReload={onReload}>
        <Broken />
      </ErrorBoundary>,
    );
    const alert = screen.getByRole("alert");
    expect(alert).toHaveTextContent("This window ran into a problem");
    expect(alert).toHaveTextContent("render failed: bad <b>data</b>");
    expect(document.querySelector("b")).toBeNull();
    await user.click(screen.getByRole("button", { name: "Reload" }));
    expect(onReload).toHaveBeenCalled();
  });

  it("renders its children when nothing fails", () => {
    render(
      <ErrorBoundary>
        <p>fine</p>
      </ErrorBoundary>,
    );
    expect(screen.getByText("fine")).toBeInTheDocument();
  });
});

describe("Composer", () => {
  it("keeps text typed while the previous clip was being added", async () => {
    const user = userEvent.setup();
    let finish: (added: boolean) => void = () => {};
    const onAdd = vi.fn(
      () =>
        new Promise<boolean>((resolve) => {
          finish = resolve;
        }),
    );
    render(<Composer onAdd={onAdd} />);
    const box = screen.getByLabelText("New clip");
    await user.type(box, "first{Enter}");
    expect(onAdd).toHaveBeenCalledWith("first");
    await user.type(box, " and more");
    await act(async () => finish(true));
    expect(box).toHaveValue("first and more");
  });

  it("clears the field once the clip is added", async () => {
    const user = userEvent.setup();
    render(<Composer onAdd={async () => true} />);
    const box = screen.getByLabelText("New clip");
    await user.type(box, "note{Enter}");
    expect(box).toHaveValue("");
  });
});

describe("polling", () => {
  it("skips a tick while the previous refresh is still running", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    try {
      const api = createMockApi({ seed: true });
      let release: () => void = () => {};
      let slow = false;
      const status = api.status.bind(api);
      const spy = vi.spyOn(api, "status").mockImplementation(async () => {
        if (slow) {
          await new Promise<void>((resolve) => {
            release = resolve;
          });
        }
        return status();
      });
      render(<ScripApp api={api} pollMs={1000} />);
      await screen.findByRole("list", { name: "Clips" });
      slow = true;
      spy.mockClear();
      await act(async () => {
        vi.advanceTimersByTime(1000);
      });
      expect(spy).toHaveBeenCalledTimes(1);
      // Several more ticks pass while that refresh hangs: none starts another.
      await act(async () => {
        vi.advanceTimersByTime(5000);
      });
      expect(spy).toHaveBeenCalledTimes(1);
      slow = false;
      await act(async () => release());
      await act(async () => {
        vi.advanceTimersByTime(1000);
      });
      expect(spy).toHaveBeenCalledTimes(2);
    } finally {
      vi.useRealTimers();
    }
  });
});
