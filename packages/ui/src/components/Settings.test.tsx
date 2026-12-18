import { render, screen, waitFor, within } from "@testing-library/react";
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
  return renderSettingsWith(api);
}

interface SettingsHandlers {
  readonly onClose?: () => void;
  readonly onChanged?: (message: string) => void;
}

function renderSettingsWith(api: ScripApi, handlers: SettingsHandlers = {}) {
  const result = render(
    <SettingsDialog
      api={api}
      status={status}
      nowMs={Date.now()}
      onClose={handlers.onClose ?? vi.fn()}
      onCopy={vi.fn()}
      onChanged={handlers.onChanged ?? vi.fn()}
      onShowWalkthrough={vi.fn()}
    />,
  );
  return { ...result, onClose: handlers.onClose, onChanged: handlers.onChanged };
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

describe("SettingsDialog device removal", () => {
  it("offers Remove for the other devices and Leave for this one", async () => {
    renderSettings(createMockApi({ seed: true }));
    expect(await screen.findByRole("button", { name: "Remove pixel-8" })).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Remove arch-laptop" })).toBeNull();
    expect(screen.getByRole("button", { name: "Leave this mesh" })).toBeInTheDocument();
  });

  it("confirms what a removed device keeps and then removes it", async () => {
    const user = userEvent.setup();
    const onChanged = vi.fn();
    const api = createMockApi({ seed: true });
    renderSettingsWith(api, { onChanged });

    await user.click(await screen.findByRole("button", { name: "Remove pixel-8" }));
    const dialog = screen.getByRole("alertdialog", { name: "Remove device?" });
    expect(
      // Names are shared and editable, so the id ending the person can check is shown too.
      within(dialog).getByText(
        "pixel-8 (b2b2b2b2) will stop syncing. It keeps the clips it already has.",
      ),
    ).toBeInTheDocument();
    await user.click(within(dialog).getByRole("button", { name: "Remove" }));

    await waitFor(() => expect(api.calls).toContain("removeDevice"));
    await waitFor(() => expect(screen.queryByText("pixel-8")).toBeNull());
    expect(onChanged).toHaveBeenCalledWith(
      "pixel-8 was removed. It keeps the clips it already has.",
    );
  });

  it("removes nothing when the confirmation is cancelled", async () => {
    const user = userEvent.setup();
    const api = createMockApi({ seed: true });
    renderSettings(api);
    await user.click(await screen.findByRole("button", { name: "Remove pixel-8" }));
    const dialog = screen.getByRole("alertdialog", { name: "Remove device?" });
    await user.click(within(dialog).getByRole("button", { name: "Cancel" }));
    expect(screen.queryByRole("alertdialog", { name: "Remove device?" })).toBeNull();
    expect(api.calls).not.toContain("removeDevice");
    expect(screen.getByText("pixel-8")).toBeInTheDocument();
  });

  it("lets a native confirmation ask instead of the window", async () => {
    const user = userEvent.setup();
    const api = { ...createMockApi({ seed: true }), nativeConfirm: true };
    renderSettings(api);
    await user.click(await screen.findByRole("button", { name: "Remove pixel-8" }));
    expect(screen.queryByRole("alertdialog", { name: "Remove device?" })).toBeNull();
    await waitFor(() => expect(api.calls).toContain("removeDevice"));
  });

  it("warns that leaving deletes this device's data before leaving", async () => {
    const user = userEvent.setup();
    const onClose = vi.fn();
    const onChanged = vi.fn();
    const api = createMockApi({ seed: true });
    renderSettingsWith(api, { onClose, onChanged });

    await user.click(await screen.findByRole("button", { name: "Leave this mesh" }));
    const dialog = screen.getByRole("alertdialog", { name: "Leave this mesh?" });
    expect(
      within(dialog).getByText(
        "This removes this device from the mesh and deletes every clip, file and key on it (overwriting the files where the filesystem allows). Your other devices keep the clips they already have. This cannot be undone.",
      ),
    ).toBeInTheDocument();
    await user.click(within(dialog).getByRole("button", { name: "Leave this mesh" }));

    await waitFor(() => expect(api.calls).toContain("leaveMesh"));
    expect(onChanged).toHaveBeenCalledWith("Left the mesh. This device is now unpaired.");
    expect(onClose).toHaveBeenCalled();
  });
});

describe("SettingsDialog removal conflicts", () => {
  it("explains a contested removal and can dismiss it", async () => {
    const api = createMockApi();
    render(
      <SettingsDialog
        api={api}
        status={{ ...status, removalConflict: true }}
        nowMs={Date.now()}
        onClose={vi.fn()}
        onCopy={vi.fn()}
        onChanged={vi.fn()}
        onShowWalkthrough={vi.fn()}
      />,
    );
    expect(
      await screen.findByText(
        "A device being removed tried to remove another at the same time. It was ignored, or both were removed if they removed each other.",
      ),
    ).toBeInTheDocument();
    await userEvent.setup().click(screen.getByRole("button", { name: "Dismiss" }));
    await waitFor(() => expect(api.calls).toContain("dismissRemovalConflict"));
    expect(screen.queryByText(/tried to remove another/)).not.toBeInTheDocument();
  });
});
