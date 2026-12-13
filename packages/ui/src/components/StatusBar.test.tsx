import { render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi } from "vitest";
import type { Status } from "../api.js";
import { StatusBar } from "./StatusBar.js";

function status(overrides: Partial<Status> = {}): Status {
  return {
    nodeId: "node-1",
    deviceName: "arch-laptop",
    paired: false,
    devices: 1,
    items: 0,
    ...overrides,
  };
}

function handlers() {
  return {
    onQuery: vi.fn(),
    onSync: vi.fn(),
    onPair: vi.fn(),
    onSettings: vi.fn(),
  };
}

describe("StatusBar", () => {
  it("shows connecting when status is not yet known and disables actions", () => {
    render(<StatusBar status={null} query="" syncing={false} {...handlers()} />);
    expect(screen.getByRole("heading", { name: "Scrip" })).toBeInTheDocument();
    expect(screen.getByText("Connecting…")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Add device" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "Settings" })).toBeDisabled();
  });

  it("shows not connected when scripd is unreachable", () => {
    render(<StatusBar status={null} query="" syncing={false} offline {...handlers()} />);
    expect(screen.getByText("Not connected")).toBeInTheDocument();
    expect(screen.queryByText("Connecting…")).toBeNull();
    expect(screen.getByRole("button", { name: "Add device" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "Settings" })).toBeDisabled();
  });

  it("shows Only this device without a sync button on an unpaired device", () => {
    render(<StatusBar status={status()} query="" syncing={false} {...handlers()} />);
    expect(screen.getByRole("heading", { name: "arch-laptop" })).toBeInTheDocument();
    expect(screen.getByText("Only this device")).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /Sync now/i })).toBeNull();
  });

  it("labels 0, 1, and N paired devices accurately and triggers sync", async () => {
    const user = userEvent.setup();
    const h = handlers();
    const { rerender } = render(
      <StatusBar status={status({ paired: true, devices: 1 })} query="" syncing={false} {...h} />,
    );
    expect(screen.getByRole("button", { name: "0 other devices. Sync now" })).toBeInTheDocument();

    rerender(
      <StatusBar status={status({ paired: true, devices: 2 })} query="" syncing={false} {...h} />,
    );
    const one = screen.getByRole("button", { name: "1 other device. Sync now" });
    await user.click(one);
    expect(h.onSync).toHaveBeenCalledTimes(1);

    rerender(
      <StatusBar status={status({ paired: true, devices: 4 })} query="" syncing={false} {...h} />,
    );
    expect(screen.getByRole("button", { name: "3 other devices. Sync now" })).toBeInTheDocument();
  });

  it("surfaces spool errors and disables the sync button while syncing", () => {
    const { rerender } = render(
      <StatusBar
        status={status({
          paired: true,
          devices: 2,
          spoolLast: { atMs: 1_000, sent: 0, applied: 0, error: "timeout" },
        })}
        query=""
        syncing={false}
        {...handlers()}
      />,
    );
    const btn = screen.getByRole("button", {
      name: "1 other device, the spool has a problem. Sync now",
    });
    expect(btn).toHaveTextContent("1!");

    rerender(
      <StatusBar status={status({ paired: true, devices: 2 })} query="" syncing {...handlers()} />,
    );
    const active = screen.getByRole("button", { name: "1 other device. Sync now" });
    expect(active).toBeDisabled();
    expect(active).toHaveTextContent("Syncing…");
  });

  it("forwards search, pair, and settings actions", async () => {
    const user = userEvent.setup();
    const h = handlers();
    render(<StatusBar status={status()} query="" syncing={false} {...h} />);
    await user.type(screen.getByRole("searchbox", { name: "Search clips" }), "pdf");
    expect(h.onQuery).toHaveBeenCalled();
    await user.click(screen.getByRole("button", { name: "Add device" }));
    expect(h.onPair).toHaveBeenCalledTimes(1);
    await user.click(screen.getByRole("button", { name: "Settings" }));
    expect(h.onSettings).toHaveBeenCalledTimes(1);
  });
});
