import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi } from "vitest";
import type { ScripApi, Status } from "../api.js";
import { createMockApi } from "../mock.js";
import { SettingsDialog } from "./Settings.js";

const status: Status = {
  nodeId: "a1".repeat(32),
  deviceName: "phone",
  paired: true,
  devices: 2,
  items: 3,
};

function renderSettings(api: ScripApi) {
  render(
    <SettingsDialog
      api={api}
      status={status}
      nowMs={Date.now()}
      onClose={vi.fn()}
      onCopy={vi.fn()}
      onChanged={vi.fn()}
    />,
  );
}

describe("SettingsDialog", () => {
  it("shows copy-on-open only on a phone", async () => {
    renderSettings({ ...createMockApi(), embedded: false });
    expect(screen.queryByLabelText("Copy the newest clip when I open Scrip")).toBeNull();

    renderSettings({ ...createMockApi(), embedded: true });
    expect(
      await screen.findByLabelText("Copy the newest clip when I open Scrip"),
    ).toBeInTheDocument();
  });

  it("reads the setting from this device and writes a change back", async () => {
    const user = userEvent.setup();
    const setAutoCopyNewest = vi.fn(async (_on: boolean) => {});
    renderSettings({ ...createMockApi(), embedded: true, setAutoCopyNewest });

    const box = await screen.findByLabelText("Copy the newest clip when I open Scrip");
    await waitFor(() => expect(box).not.toBeDisabled());
    expect(box).not.toBeChecked();

    await user.click(box);
    await waitFor(() => expect(setAutoCopyNewest).toHaveBeenCalledWith(true));
    expect(box).toBeChecked();
  });

  it("starts checked when the device already has it on", async () => {
    renderSettings({
      ...createMockApi(),
      embedded: true,
      mobileSettings: async () => ({ autoCopyNewest: true }),
    });
    const box = await screen.findByLabelText("Copy the newest clip when I open Scrip");
    await waitFor(() => expect(box).not.toBeDisabled());
    expect(box).toBeChecked();
  });

  it("reports a failure without lying about the saved value", async () => {
    const user = userEvent.setup();
    const setAutoCopyNewest = vi.fn(async (_on: boolean) => {
      throw new Error("cannot write settings");
    });
    renderSettings({ ...createMockApi(), embedded: true, setAutoCopyNewest });

    const box = await screen.findByLabelText("Copy the newest clip when I open Scrip");
    await waitFor(() => expect(box).not.toBeDisabled());
    await user.click(box);

    expect(await screen.findByRole("alert")).toHaveTextContent("cannot write settings");
    expect(box).not.toBeChecked();
  });
});
