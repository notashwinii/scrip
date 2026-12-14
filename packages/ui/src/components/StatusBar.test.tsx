import { render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi } from "vitest";
import type { Device, Status } from "../api.js";
import { StatusBar, meshState, meshStateLabel } from "./StatusBar.js";

function status(overrides: Partial<Status> = {}): Status {
  return {
    nodeId: "a1b2c3d4e5f60718",
    deviceName: "arch-laptop",
    paired: false,
    devices: 1,
    items: 0,
    ...overrides,
  };
}

function devices(): Device[] {
  return [
    { nodeId: "a1b2c3d4e5f60718", name: "arch-laptop", thisDevice: true },
    { nodeId: "ffeeddccbbaa9988", name: "pixel-8", thisDevice: false },
  ];
}

function handlers() {
  return {
    onQuery: vi.fn(),
    onSync: vi.fn(),
    onPair: vi.fn(),
    onSettings: vi.fn(),
    onCopy: vi.fn(),
    onOpenDevices: vi.fn(),
  };
}

function avatarButton() {
  return screen.getByRole("button", { name: /^Device menu:/ });
}

describe("meshState", () => {
  it("maps peers, solo, spool trouble and a missing service to dot states", () => {
    expect(meshState(null)).toBe("connecting");
    expect(meshState(null, true)).toBe("offline");
    expect(meshState(status())).toBe("solo");
    expect(meshState(status({ paired: true, devices: 2 }))).toBe("synced");
    expect(
      meshState(
        status({
          paired: true,
          devices: 2,
          spoolLast: { atMs: 1, sent: 0, applied: 0, error: "timeout" },
        }),
      ),
    ).toBe("warning");
    expect(meshStateLabel("synced", status({ paired: true, devices: 2 }))).toBe(
      "Synced with 1 other device",
    );
    expect(meshStateLabel("solo", status())).toBe("Only this device");
  });
});

describe("StatusBar", () => {
  it("shows the Scrip lockup and disables actions while connecting", () => {
    render(<StatusBar status={null} query="" syncing={false} {...handlers()} />);
    expect(screen.getByRole("heading", { name: "Scrip" })).toBeInTheDocument();
    expect(screen.getByRole("img", { name: "Scrip" })).toBeInTheDocument();
    expect(avatarButton()).toBeDisabled();
    expect(screen.getByRole("button", { name: "Add device" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "Settings" })).toBeDisabled();
  });

  it("labels an unreachable service and an unpaired device", () => {
    const { rerender } = render(
      <StatusBar status={null} query="" syncing={false} offline {...handlers()} />,
    );
    expect(avatarButton()).toHaveAttribute("aria-label", "Device menu: Scrip, Not connected");
    expect(avatarButton()).toBeDisabled();

    rerender(<StatusBar status={status()} query="" syncing={false} {...handlers()} />);
    expect(avatarButton()).toHaveAttribute(
      "aria-label",
      "Device menu: arch-laptop, Only this device",
    );
    expect(avatarButton()).toBeEnabled();
  });

  it("shows the right status dot for each mesh state", () => {
    const { rerender } = render(
      <StatusBar status={status()} query="" syncing={false} {...handlers()} />,
    );
    const dot = () => avatarButton().querySelector(".status-dot");
    expect(dot()).toHaveAttribute("data-state", "solo");

    rerender(
      <StatusBar
        status={status({ paired: true, devices: 3 })}
        query=""
        syncing={false}
        {...handlers()}
      />,
    );
    expect(dot()).toHaveAttribute("data-state", "synced");

    rerender(
      <StatusBar
        status={status({
          paired: true,
          devices: 2,
          spoolLast: { atMs: 1, sent: 0, applied: 0, error: "timeout" },
        })}
        query=""
        syncing={false}
        {...handlers()}
      />,
    );
    expect(dot()).toHaveAttribute("data-state", "warning");

    rerender(<StatusBar status={null} query="" syncing={false} offline {...handlers()} />);
    expect(dot()).toHaveAttribute("data-state", "offline");
  });

  it("opens the device menu, loads devices, and copies the device id", async () => {
    const user = userEvent.setup();
    const h = handlers();
    render(
      <StatusBar
        status={status({ paired: true, devices: 2 })}
        query=""
        syncing={false}
        devices={devices()}
        {...h}
      />,
    );
    const trigger = avatarButton();
    await user.click(trigger);
    expect(h.onOpenDevices).toHaveBeenCalledTimes(1);
    const menu = screen.getByRole("dialog", { name: "Device menu" });
    expect(trigger).toHaveAttribute("aria-expanded", "true");
    expect(within(menu).getAllByText("arch-laptop")).toHaveLength(2);
    expect(within(menu).getByText("Synced with 1 other device")).toBeInTheDocument();
    expect(within(menu).getByText("a1b2c3d4")).toBeInTheDocument();
    const list = within(menu).getByRole("list", { name: "Paired devices" });
    expect(within(list).getByText("pixel-8")).toBeInTheDocument();
    expect(within(list).getAllByText("This device")).toHaveLength(1);

    await user.click(within(menu).getByRole("button", { name: "Copy device id" }));
    expect(h.onCopy).toHaveBeenCalledWith("a1b2c3d4e5f60718", "Device id");
  });

  it("moves through menu items with arrow keys, closes on Escape, and restores focus", async () => {
    const user = userEvent.setup();
    const h = handlers();
    render(
      <StatusBar status={status({ paired: true, devices: 2 })} query="" syncing={false} {...h} />,
    );
    const trigger = avatarButton();
    trigger.focus();
    await user.keyboard("{Enter}");
    const menu = screen.getByRole("dialog", { name: "Device menu" });
    const copy = within(menu).getByRole("button", { name: "Copy device id" });
    expect(copy).toHaveFocus();

    await user.keyboard("{ArrowDown}");
    const sync = within(menu).getByRole("button", { name: "Sync now" });
    expect(sync).toHaveFocus();
    await user.keyboard("{ArrowDown}");
    expect(within(menu).getByRole("button", { name: "Add device" })).toHaveFocus();
    await user.keyboard("{End}");
    expect(within(menu).getByRole("button", { name: "Settings" })).toHaveFocus();
    await user.keyboard("{ArrowDown}");
    expect(copy).toHaveFocus();
    await user.keyboard("{ArrowUp}");
    expect(within(menu).getByRole("button", { name: "Settings" })).toHaveFocus();

    await user.keyboard("{Escape}");
    expect(screen.queryByRole("dialog", { name: "Device menu" })).toBeNull();
    expect(trigger).toHaveFocus();
  });

  it("moves through menu items with Tab and runs the chosen actions", async () => {
    const user = userEvent.setup();
    const h = handlers();
    render(
      <StatusBar status={status({ paired: true, devices: 2 })} query="" syncing={false} {...h} />,
    );
    await user.click(avatarButton());
    const menu = screen.getByRole("dialog", { name: "Device menu" });
    expect(within(menu).getByRole("button", { name: "Copy device id" })).toHaveFocus();
    await user.tab();
    expect(within(menu).getByRole("button", { name: "Sync now" })).toHaveFocus();
    await user.click(within(menu).getByRole("button", { name: "Sync now" }));
    expect(h.onSync).toHaveBeenCalledTimes(1);
    expect(screen.queryByRole("dialog", { name: "Device menu" })).toBeNull();

    await user.click(avatarButton());
    await user.click(
      within(screen.getByRole("dialog", { name: "Device menu" })).getByRole("button", {
        name: "Add device",
      }),
    );
    expect(h.onPair).toHaveBeenCalledTimes(1);

    await user.click(avatarButton());
    await user.click(
      within(screen.getByRole("dialog", { name: "Device menu" })).getByRole("button", {
        name: "Settings",
      }),
    );
    expect(h.onSettings).toHaveBeenCalledTimes(1);
  });

  it("closes the menu when clicking outside it", async () => {
    const user = userEvent.setup();
    render(<StatusBar status={status()} query="" syncing={false} {...handlers()} />);
    await user.click(avatarButton());
    expect(screen.getByRole("dialog", { name: "Device menu" })).toBeInTheDocument();
    await user.click(screen.getByRole("heading", { name: "Scrip" }));
    expect(screen.queryByRole("dialog", { name: "Device menu" })).toBeNull();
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
