import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi } from "vitest";
import type { ScripApi, Status } from "../api.js";
import { createMockApi } from "../mock.js";
import { SettingsDialog, lastRoundAge } from "./Settings.js";

const status: Status = {
  nodeId: "a1".repeat(32),
  deviceName: "phone",
  paired: true,
  devices: 2,
  items: 3,
};

const copyLabel = "Copy the newest clip when I open Scrip";
const addLabel = "Add what I copied when I open Scrip";

function renderSettings(api: ScripApi) {
  render(
    <SettingsDialog
      api={api}
      status={status}
      nowMs={Date.now()}
      onClose={vi.fn()}
      onCopy={vi.fn()}
      onChanged={vi.fn()}
      onShowWalkthrough={vi.fn()}
    />,
  );
}

describe("SettingsDialog", () => {
  it("shows the clipboard settings only on a phone", async () => {
    renderSettings({ ...createMockApi(), embedded: false });
    expect(screen.queryByLabelText(copyLabel)).toBeNull();
    expect(screen.queryByLabelText(addLabel)).toBeNull();

    renderSettings({ ...createMockApi(), embedded: true });
    expect(await screen.findByLabelText(copyLabel)).toBeInTheDocument();
    expect(await screen.findByLabelText(addLabel)).toBeInTheDocument();
  });

  it("says what the phone's clipboard reads and where the content goes", async () => {
    renderSettings({ ...createMockApi(), embedded: true });
    await screen.findByText(/Copies other apps mark as sensitive are skipped\./);
    expect(
      screen.getByText("Phones only let apps read the clipboard while they are open."),
    ).toBeInTheDocument();
    expect(
      screen.getByText(
        /Scrip adds text you copied in any app — including passwords — to your feed/,
      ),
    ).toBeInTheDocument();
    expect(
      screen.getByText(/Copies other apps mark as sensitive are skipped\./),
    ).toBeInTheDocument();
    // The iPhone's paste prompt has nothing to do with Android.
    expect(screen.queryByText(/allow pasting in Settings/)).toBeNull();
  });

  it("mentions the iPhone paste prompt only on iOS", async () => {
    renderSettings({
      ...createMockApi(),
      embedded: true,
      mobileSettings: async () => ({
        autoCopyNewest: false,
        autoAddCopied: false,
        platform: "ios",
      }),
    });
    await screen.findByText(/allow pasting in Settings › Scrip to skip the prompt\./);
    expect(screen.queryByText(/mark as sensitive/)).toBeNull();
  });

  it("says images are read too, not only text", async () => {
    renderSettings({ ...createMockApi(), embedded: true });
    await screen.findByLabelText(addLabel);
    expect(
      screen.getByText(
        "Text, links and images from your other devices. Other files are never copied.",
      ),
    ).toBeInTheDocument();
    expect(screen.queryByText(/Text only/)).toBeNull();
  });

  it("reads the setting from this device and writes a change back", async () => {
    const user = userEvent.setup();
    const setAutoCopyNewest = vi.fn(async (_on: boolean) => {});
    renderSettings({ ...createMockApi(), embedded: true, setAutoCopyNewest });

    const box = await screen.findByLabelText(copyLabel);
    await waitFor(() => expect(box).not.toBeDisabled());
    expect(box).not.toBeChecked();

    await user.click(box);
    await waitFor(() => expect(setAutoCopyNewest).toHaveBeenCalledWith(true));
    expect(box).toBeChecked();
  });

  it("turns adding what was copied on and off on this device", async () => {
    const user = userEvent.setup();
    const setAutoAddCopied = vi.fn(async (_on: boolean) => {});
    renderSettings({ ...createMockApi(), embedded: true, setAutoAddCopied });

    const box = await screen.findByLabelText(addLabel);
    await waitFor(() => expect(box).not.toBeDisabled());
    expect(box).not.toBeChecked();

    await user.click(box);
    await waitFor(() => expect(setAutoAddCopied).toHaveBeenCalledWith(true));
    expect(box).toBeChecked();

    await user.click(box);
    await waitFor(() => expect(setAutoAddCopied).toHaveBeenCalledWith(false));
    expect(box).not.toBeChecked();
  });

  it("starts checked when the device already has it on", async () => {
    renderSettings({
      ...createMockApi(),
      embedded: true,
      mobileSettings: async () => ({ autoCopyNewest: true, autoAddCopied: true }),
    });
    const copy = await screen.findByLabelText(copyLabel);
    const add = await screen.findByLabelText(addLabel);
    await waitFor(() => expect(copy).not.toBeDisabled());
    await waitFor(() => expect(add).not.toBeDisabled());
    expect(copy).toBeChecked();
    expect(add).toBeChecked();
  });

  it("reports a failure without lying about the saved value", async () => {
    const user = userEvent.setup();
    const setAutoCopyNewest = vi.fn(async (_on: boolean) => {
      throw new Error("cannot write settings");
    });
    renderSettings({ ...createMockApi(), embedded: true, setAutoCopyNewest });

    const box = await screen.findByLabelText(copyLabel);
    await waitFor(() => expect(box).not.toBeDisabled());
    await user.click(box);

    expect(await screen.findByRole("alert")).toHaveTextContent("cannot write settings");
    expect(box).not.toBeChecked();
  });

  it("reports a failure to save the add-on-open setting", async () => {
    const user = userEvent.setup();
    const setAutoAddCopied = vi.fn(async (_on: boolean) => {
      throw new Error("cannot write settings");
    });
    renderSettings({ ...createMockApi(), embedded: true, setAutoAddCopied });

    const box = await screen.findByLabelText(addLabel);
    await waitFor(() => expect(box).not.toBeDisabled());
    await user.click(box);

    expect(await screen.findByRole("alert")).toHaveTextContent("cannot write settings");
    expect(box).not.toBeChecked();
  });

  it("opens focused on the phone clipboard toggles when the tour asks for them", async () => {
    render(
      <SettingsDialog
        api={{ ...createMockApi(), embedded: true }}
        status={status}
        nowMs={Date.now()}
        focusPhone
        onClose={vi.fn()}
        onCopy={vi.fn()}
        onChanged={vi.fn()}
        onShowWalkthrough={vi.fn()}
      />,
    );
    const copy = await screen.findByLabelText(copyLabel);
    await waitFor(() => expect(copy).toHaveFocus());
  });

  it("re-opens the walkthrough from settings", async () => {
    const user = userEvent.setup();
    const onShowWalkthrough = vi.fn();
    render(
      <SettingsDialog
        api={createMockApi()}
        status={status}
        nowMs={Date.now()}
        onClose={vi.fn()}
        onCopy={vi.fn()}
        onChanged={vi.fn()}
        onShowWalkthrough={onShowWalkthrough}
      />,
    );

    await user.click(screen.getByRole("button", { name: "Show walkthrough" }));
    expect(onShowWalkthrough).toHaveBeenCalledTimes(1);
  });
});

describe("lastRoundAge", () => {
  it("says just now for the first minute and adds ago after that", () => {
    expect(lastRoundAge(5_000)).toBe("just now");
    expect(lastRoundAge(5 * 60_000)).toBe("5m ago");
  });
});
