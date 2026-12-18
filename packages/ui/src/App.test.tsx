import { render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi } from "vitest";
import { ScripApp } from "./App.js";
import { ApiError } from "./api.js";
import { markWalkthroughSeen } from "./components/Walkthrough.js";
import { createMockApi } from "./mock.js";

/** Long enough that polling never fires during a test. */
const NO_POLL = 600_000;

async function clips() {
  return within(await screen.findByRole("list", { name: "Clips" }));
}

describe("ScripApp", () => {
  it("connects, then shows the device, the scratchpad and the feed with pins on top", async () => {
    const api = createMockApi({ seed: true });
    render(<ScripApp api={api} pollMs={NO_POLL} />);
    expect(screen.getByText("Connecting to scripd…")).toBeInTheDocument();
    const list = await clips();
    expect(screen.getByRole("heading", { name: "Scrip" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: /Synced with 1 other device/ })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: /^Pinned/ })).toHaveAttribute(
      "aria-expanded",
      "true",
    );
    expect(list.getByText("Recent")).toBeInTheDocument();
    expect(await screen.findByDisplayValue(/groceries/)).toBeInTheDocument();
  });

  it("filters by search through the service", async () => {
    const user = userEvent.setup();
    const api = createMockApi({ seed: true });
    const feed = vi.spyOn(api, "feed");
    render(<ScripApp api={api} pollMs={NO_POLL} />);
    await clips();
    await user.type(screen.getByRole("searchbox", { name: "Search clips" }), "boarding");
    await waitFor(() => expect(feed).toHaveBeenLastCalledWith("boarding"));
    await waitFor(async () => expect((await clips()).getAllByRole("article")).toHaveLength(1));
    expect(screen.getByText("boarding-pass.pdf")).toBeInTheDocument();
    await user.clear(screen.getByRole("searchbox", { name: "Search clips" }));
    await user.type(screen.getByRole("searchbox", { name: "Search clips" }), "nothing like it");
    expect(await screen.findByText("No clips match “nothing like it”")).toBeInTheDocument();
  });

  it("does not refetch the feed after connecting when search has not changed", async () => {
    const api = createMockApi({ seed: true });
    const feed = vi.spyOn(api, "feed");
    render(<ScripApp api={api} pollMs={NO_POLL} />);
    await clips();
    expect(feed).toHaveBeenCalledTimes(1);
    await new Promise((resolve) => setTimeout(resolve, 250));
    expect(feed).toHaveBeenCalledTimes(1);
  });

  it("adds a clip with Enter", async () => {
    const user = userEvent.setup();
    const api = createMockApi();
    render(<ScripApp api={api} pollMs={NO_POLL} />);
    expect(await screen.findByText("No clips yet")).toBeInTheDocument();
    const box = screen.getByLabelText("New clip");
    await user.type(box, "https://example.com/?utm_source=x{Enter}");
    expect(await screen.findByRole("article", { name: "Link to example.com" })).toBeInTheDocument();
    expect(box).toHaveValue("");
  });

  it("burns only after the person confirms", async () => {
    const user = userEvent.setup();
    const api = createMockApi({ seed: true });
    const burn = vi.spyOn(api, "burn");
    render(<ScripApp api={api} pollMs={NO_POLL} />);
    const list = await clips();
    const before = list.getAllByRole("article").length;
    const first = list.getAllByRole("article")[0];
    if (first === undefined) throw new Error("no card");

    await user.click(within(first).getByRole("button", { name: "Burn" }));
    const ask = screen.getByRole("alertdialog", { name: "Burn this clip?" });
    expect(within(ask).getByRole("button", { name: "Keep it" })).toHaveFocus();
    await user.click(within(ask).getByRole("button", { name: "Keep it" }));
    expect(burn).not.toHaveBeenCalled();
    expect(first).toBeInTheDocument();
    expect(within(first).getByRole("button", { name: "Burn" })).toHaveFocus();

    await user.click(within(first).getByRole("button", { name: "Burn" }));
    const again = screen.getByRole("alertdialog", { name: "Burn this clip?" });
    await user.click(within(again).getByRole("button", { name: "Burn" }));
    expect(burn).toHaveBeenCalledTimes(1);
    await waitFor(async () =>
      expect((await clips()).getAllByRole("article")).toHaveLength(before - 1),
    );
    expect(await screen.findByText("Burned on every device")).toBeInTheDocument();
  });

  it("pins through the service and moves the clip to the top", async () => {
    const user = userEvent.setup();
    const api = createMockApi({ seed: true });
    const pin = vi.spyOn(api, "pin");
    render(<ScripApp api={api} pollMs={NO_POLL} />);
    const list = await clips();
    const link = list.getByRole("article", { name: "Link to rust-lang.org" });
    await user.click(within(link).getByRole("button", { name: "Pin" }));
    expect(pin).toHaveBeenCalledWith(expect.any(String), true);
    await waitFor(async () => {
      const first = (await clips()).getAllByRole("article")[0];
      expect(first).toHaveAccessibleName("Link to rust-lang.org");
    });
  });

  it("copies through the api and says so", async () => {
    const user = userEvent.setup();
    const api = createMockApi({ seed: true });
    const copy = vi.spyOn(api, "copyText");
    render(<ScripApp api={api} pollMs={NO_POLL} />);
    const list = await clips();
    const link = list.getByRole("article", { name: "Link to rust-lang.org" });
    await user.click(within(link).getByRole("button", { name: "Copy" }));
    expect(copy).toHaveBeenCalledWith("https://www.rust-lang.org/learn/get-started");
    expect(await screen.findByText("Link copied")).toBeInTheDocument();
  });

  it("shows an actionable error when scripd is unreachable, and retries", async () => {
    const user = userEvent.setup();
    const api = createMockApi({ unreachable: true });
    render(<ScripApp api={api} pollMs={NO_POLL} />);
    const alert = await screen.findByRole("alert");
    expect(alert).toHaveTextContent("Scrip can’t reach scripd");
    expect(alert).toHaveTextContent("is it running?");
    expect(screen.getByRole("button", { name: /Not connected/ })).toBeInTheDocument();
    api.setReachable(true);
    await user.click(screen.getByRole("button", { name: "Try again" }));
    expect(await screen.findByText("No clips yet")).toBeInTheDocument();
  });

  it("never mentions scripd when the service runs inside the app", async () => {
    const user = userEvent.setup();
    const api = { ...createMockApi({ unreachable: true }), embedded: true };
    render(<ScripApp api={api} pollMs={NO_POLL} />);
    expect(screen.getByText("Starting Scrip…")).toBeInTheDocument();
    const alert = await screen.findByRole("alert");
    expect(alert).toHaveTextContent("Scrip couldn’t open your clips");
    expect(alert).not.toHaveTextContent("scripd keeps");
    expect(alert).not.toHaveTextContent("systemctl");
    api.setReachable(true);
    await user.click(screen.getByRole("button", { name: "Try again" }));
    expect(await screen.findByText("No clips yet")).toBeInTheDocument();
  });

  it("drops to the error screen when scripd goes away mid-session", async () => {
    const user = userEvent.setup();
    const api = createMockApi({ seed: true });
    render(<ScripApp api={api} pollMs={NO_POLL} />);
    const list = await clips();
    api.setReachable(false);
    const first = list.getAllByRole("article")[0];
    if (first === undefined) throw new Error("no card");
    await user.click(within(first).getByRole("button", { name: "Unpin" }));
    expect(await screen.findByText("Scrip can’t reach scripd")).toBeInTheDocument();
  });

  it("keeps scratchpad text typed as scripd went away and saves it after reconnecting", async () => {
    const user = userEvent.setup();
    const api = createMockApi({ seed: true });
    const setPad = vi.spyOn(api, "setPad");
    render(<ScripApp api={api} pollMs={NO_POLL} />);
    const pad = await screen.findByDisplayValue(/groceries/);
    api.setReachable(false);
    await user.type(pad, " and bread");
    await user.tab();
    expect(await screen.findByText("Scrip can’t reach scripd")).toBeInTheDocument();
    expect(screen.queryByLabelText(/scratchpad text/i)).toBeNull();

    api.setReachable(true);
    setPad.mockClear();
    await user.click(screen.getByRole("button", { name: "Try again" }));
    const back = await screen.findByLabelText(/scratchpad text/i);
    expect(back).toHaveValue(
      "groceries: oat milk, lemons\nreturn library books before Fri and bread",
    );
    await waitFor(() =>
      expect(setPad).toHaveBeenCalledWith(
        "groceries: oat milk, lemons\nreturn library books before Fri and bread",
        "groceries: oat milk, lemons\nreturn library books before Fri",
      ),
    );
    expect(await api.pad()).toMatch(/and bread$/);
  });

  it("shows a conflict when another device changed the scratchpad first", async () => {
    const user = userEvent.setup();
    const api = createMockApi({ seed: true });
    render(<ScripApp api={api} pollMs={NO_POLL} />);
    const pad = await screen.findByDisplayValue(/groceries/);
    api.remotePad("changed on the phone");
    await user.type(pad, "!");
    await user.tab();
    expect(await screen.findByText(/changed on another device/i)).toBeInTheDocument();
    expect(await api.pad()).toBe("changed on the phone");
    expect(pad).toHaveValue("groceries: oat milk, lemons\nreturn library books before Fri!");
  });

  it("reports a failed action without leaving the feed", async () => {
    const user = userEvent.setup();
    const api = createMockApi({ seed: true });
    vi.spyOn(api, "addText").mockRejectedValue(new ApiError("failed", "inline text too large"));
    render(<ScripApp api={api} pollMs={NO_POLL} />);
    await clips();
    await user.type(screen.getByLabelText("New clip"), "hello{Enter}");
    expect(await screen.findByText("Not added: inline text too large")).toBeInTheDocument();
    expect(screen.getByLabelText("New clip")).toHaveValue("hello");
  });

  it("picks up changes from other devices on the next refresh", async () => {
    const api = createMockApi();
    render(<ScripApp api={api} pollMs={50} />);
    expect(await screen.findByText("No clips yet")).toBeInTheDocument();
    api.arrive({
      id: "0190a1b2-0000-7000-8000-00000000f00d",
      kind: "text",
      createdAtMs: Date.now(),
      expiresAtMs: Date.now() + 86_400_000,
      author: "phone",
      pinned: false,
      pending: false,
      text: "sent from the phone",
    });
    api.remotePad("pad from the phone");
    expect(await screen.findByText("sent from the phone")).toBeInTheDocument();
    expect(await screen.findByDisplayValue("pad from the phone")).toBeInTheDocument();
  });

  it("says nothing when the spool change is declined in the confirmation", async () => {
    const user = userEvent.setup();
    const api = createMockApi({ seed: true });
    vi.spyOn(api, "setSpool").mockRejectedValue(new ApiError("cancelled", "cancelled"));
    render(<ScripApp api={api} pollMs={NO_POLL} />);
    await clips();
    await user.click(screen.getByRole("button", { name: "Settings" }));
    const dialog = screen.getByRole("dialog", { name: "Settings" });
    await user.type(within(dialog).getByLabelText("Spool URL"), "https://spool.example");
    await user.click(within(dialog).getByRole("button", { name: "Save spool" }));
    expect(within(dialog).queryByRole("alert")).toBeNull();
    expect(screen.getByRole("dialog", { name: "Settings" })).toBeInTheDocument();
    expect((await api.status()).spoolUrl).toBeUndefined();
  });

  it("sets the spool in settings and reports invalid URLs", async () => {
    const user = userEvent.setup();
    const api = createMockApi({ seed: true });
    render(<ScripApp api={api} pollMs={NO_POLL} />);
    await clips();
    await user.click(screen.getByRole("button", { name: "Settings" }));
    const dialog = screen.getByRole("dialog", { name: "Settings" });
    expect(await within(dialog).findByText("pixel-8")).toBeInTheDocument();
    const field = within(dialog).getByLabelText("Spool URL");
    await user.type(field, "http://spool.example");
    await user.click(within(dialog).getByRole("button", { name: "Save spool" }));
    expect(await within(dialog).findByRole("alert")).toHaveTextContent("must use https");
    await user.clear(field);
    await user.type(field, "https://spool.example");
    await user.click(within(dialog).getByRole("button", { name: "Save spool" }));
    expect(await screen.findByText("Spool set for every device")).toBeInTheDocument();
    expect((await api.status()).spoolUrl).toBe("https://spool.example");
  });

  it("returns focus to the avatar after a dialog opened from the device menu closes", async () => {
    const user = userEvent.setup();
    const api = createMockApi({ seed: true });
    render(<ScripApp api={api} pollMs={NO_POLL} />);
    await clips();
    const avatar = screen.getByRole("button", { name: /^Device menu:/ });

    await user.click(avatar);
    await user.click(
      within(screen.getByRole("dialog", { name: "Device menu" })).getByRole("button", {
        name: "Settings",
      }),
    );
    const settings = await screen.findByRole("dialog", { name: "Settings" });
    await user.click(within(settings).getByRole("button", { name: "Close" }));
    expect(avatar).toHaveFocus();

    await user.click(avatar);
    await user.click(
      within(screen.getByRole("dialog", { name: "Device menu" })).getByRole("button", {
        name: "Add device",
      }),
    );
    const pairing = await screen.findByRole("dialog", { name: "Add device" });
    await user.click(within(pairing).getByRole("button", { name: "Cancel" }));
    expect(avatar).toHaveFocus();
  });

  it("ignores an invite link on a device that is already paired", async () => {
    const api = createMockApi({ seed: true });
    const consumed = vi.fn();
    render(
      <ScripApp
        api={api}
        pollMs={NO_POLL}
        inviteFromLink="scrip://pair/from-a-link"
        onInviteConsumed={consumed}
      />,
    );
    await clips();
    expect(
      await screen.findByText("This device is already in a mesh, so the invite was ignored"),
    ).toBeInTheDocument();
    expect(consumed).toHaveBeenCalled();
    expect(screen.queryByRole("dialog")).toBeNull();
  });

  it("loads a newer invite into the form without restarting a pairing", async () => {
    const user = userEvent.setup();
    const api = createMockApi();
    const consumed = vi.fn();
    const props = { api, pollMs: NO_POLL, onInviteConsumed: consumed };
    const { rerender } = render(<ScripApp {...props} inviteFromLink="scrip://pair/first" />);
    expect(await screen.findByLabelText("Invite from the other device")).toHaveValue(
      "scrip://pair/first",
    );

    // A newer link while the person is still on the form replaces what it holds.
    rerender(<ScripApp {...props} inviteFromLink="scrip://pair/second" />);
    expect(await screen.findByDisplayValue("scrip://pair/second")).toBeInTheDocument();

    // Once the join has started, a link that arrives is left alone: the dialog is not
    // remounted and the pairing in progress is not cancelled.
    await user.click(screen.getByRole("button", { name: "Join" }));
    expect(await screen.findByText("615-027")).toBeInTheDocument();
    rerender(<ScripApp {...props} inviteFromLink="scrip://pair/third" />);
    expect(await screen.findByRole("button", { name: "Codes match" })).toBeInTheDocument();
    expect(screen.getByText("615-027")).toBeInTheDocument();
    expect(screen.queryByLabelText("Invite from the other device")).toBeNull();
    expect(api.calls.filter((call) => call === "cancelPairing")).toHaveLength(0);
  });

  it("copies the device id from settings", async () => {
    const user = userEvent.setup();
    const api = createMockApi({ seed: true });
    const copy = vi.spyOn(api, "copyText");
    render(<ScripApp api={api} pollMs={NO_POLL} />);
    await clips();
    await user.click(screen.getByRole("button", { name: "Settings" }));
    const settings = await screen.findByRole("dialog", { name: "Settings" });
    await user.click(within(settings).getByRole("button", { name: "Copy device id" }));
    expect(copy).toHaveBeenCalledWith((await api.status()).nodeId);
    expect(await screen.findByText("Device id copied")).toBeInTheDocument();
  });

  it("adds files when the Add files button is activated", async () => {
    const user = userEvent.setup();
    const base = createMockApi();
    const addFiles = vi.fn(async () => [await base.addText("dropped-from-picker")]);
    render(<ScripApp api={{ ...base, addFiles }} pollMs={NO_POLL} />);
    expect(await screen.findByText("No clips yet")).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "Add files" }));
    expect(addFiles).toHaveBeenCalledTimes(1);
    expect(addFiles).toHaveBeenCalledWith(false);
    expect(await screen.findByText("File added")).toBeInTheDocument();
  });

  it("offers Photos and Files on phones, and Escape closes the choice", async () => {
    markWalkthroughSeen();
    const user = userEvent.setup();
    const base = createMockApi();
    const addFiles = vi.fn(async () => [await base.addText("from-photos")]);
    render(<ScripApp api={{ ...base, addFiles, embedded: true }} pollMs={NO_POLL} />);
    expect(await screen.findByText("No clips yet")).toBeInTheDocument();
    const attach = screen.getByRole("button", { name: "Attach" });
    await user.click(attach);
    expect(attach).toHaveAttribute("aria-expanded", "true");
    // The menu that just opened takes focus, so the keyboard lands in it.
    expect(screen.getByRole("menuitem", { name: "Photos" })).toHaveFocus();
    await user.keyboard("{Escape}");
    expect(screen.queryByRole("menu", { name: "Attach" })).toBeNull();
    await user.click(attach);
    await user.click(screen.getByRole("menuitem", { name: "Photos" }));
    expect(addFiles).toHaveBeenLastCalledWith(true);
    expect(screen.queryByRole("menu", { name: "Attach" })).toBeNull();
    await user.click(attach);
    await user.click(screen.getByRole("menuitem", { name: "Files" }));
    expect(addFiles).toHaveBeenLastCalledWith(false);
  });

  it("shows the walkthrough once the app is ready, not while connecting", async () => {
    render(<ScripApp api={createMockApi()} pollMs={NO_POLL} />);
    expect(screen.queryByRole("dialog", { name: "Your clips" })).toBeNull();
    expect(await screen.findByRole("dialog", { name: "Your clips" })).toBeInTheDocument();
  });

  it("does not show the walkthrough once it was seen on this device", async () => {
    markWalkthroughSeen();
    render(<ScripApp api={createMockApi()} pollMs={NO_POLL} />);
    expect(await screen.findByText("No clips yet")).toBeInTheDocument();
    expect(screen.queryByRole("dialog", { name: "Your clips" })).toBeNull();
  });

  it("does not show the walkthrough over a pairing prompt", async () => {
    render(<ScripApp api={createMockApi()} pollMs={NO_POLL} inviteFromLink="scrip://pair/first" />);
    expect(await screen.findByLabelText("Invite from the other device")).toBeInTheDocument();
    expect(screen.queryByRole("dialog", { name: "Your clips" })).toBeNull();
  });

  it("re-opens the walkthrough from Settings", async () => {
    const user = userEvent.setup();
    markWalkthroughSeen();
    render(<ScripApp api={createMockApi({ seed: true })} pollMs={NO_POLL} />);
    await clips();

    await user.click(screen.getByRole("button", { name: "Settings" }));
    const settings = await screen.findByRole("dialog", { name: "Settings" });
    await user.click(within(settings).getByRole("button", { name: "Show walkthrough" }));

    expect(await screen.findByRole("dialog", { name: "Your clips" })).toBeInTheDocument();
    expect(screen.queryByRole("dialog", { name: "Settings" })).toBeNull();
  });

  it("ends the tour and puts the cursor in the composer when its spotlight is tapped", async () => {
    const user = userEvent.setup();
    render(<ScripApp api={createMockApi()} pollMs={NO_POLL} />);
    const tour = await screen.findByRole("dialog", { name: "Your clips" });
    const composer = document.querySelector<HTMLElement>('[data-walkthrough="composer"]');
    if (composer === null) throw new Error("no composer");

    const area = composer.getBoundingClientRect();
    vi.spyOn(composer, "getBoundingClientRect").mockReturnValue({
      ...area,
      top: 80,
      left: 20,
      width: 320,
      height: 56,
      right: 340,
      bottom: 136,
      x: 20,
      y: 80,
      toJSON: () => ({}),
    });

    await user.click(within(tour).getByRole("button", { name: "Next" }));
    expect(await screen.findByRole("dialog", { name: "Add a clip" })).toBeInTheDocument();

    await user.click(composer);
    await waitFor(() => expect(screen.queryByRole("dialog", { name: "Add a clip" })).toBeNull());
    await waitFor(() => expect(screen.getByLabelText("New clip")).toHaveFocus());
  });

  it("opens the pairing dialog from the tour's Add a device step", async () => {
    const user = userEvent.setup();
    markWalkthroughSeen();
    render(<ScripApp api={createMockApi({ seed: true })} pollMs={NO_POLL} />);
    await clips();

    await user.click(screen.getByRole("button", { name: "Settings" }));
    const settings = await screen.findByRole("dialog", { name: "Settings" });
    await user.click(within(settings).getByRole("button", { name: "Show walkthrough" }));
    const tour = await screen.findByRole("dialog", { name: "Your clips" });

    await user.click(within(tour).getByRole("button", { name: "Next" }));
    await user.click(within(tour).getByRole("button", { name: "Next" }));
    await user.click(within(tour).getByRole("button", { name: "Next" }));
    expect(screen.getByRole("dialog", { name: "Add a device" })).toBeInTheDocument();

    await user.click(within(tour).getByRole("button", { name: "Add a device" }));
    expect(await screen.findByRole("dialog", { name: "Add device" })).toBeInTheDocument();
    expect(screen.queryByRole("dialog", { name: "Add a device" })).toBeNull();
  });

  it("opens Settings on the phone clipboard toggles from the tour's spotlight", async () => {
    const user = userEvent.setup();
    render(<ScripApp api={{ ...createMockApi(), embedded: true }} pollMs={NO_POLL} />);
    const tour = await screen.findByRole("dialog", { name: "Your clips" });

    await user.click(within(tour).getByRole("button", { name: "Next" }));
    await user.click(within(tour).getByRole("button", { name: "Next" }));
    expect(screen.getByRole("dialog", { name: "Clipboard on open" })).toBeInTheDocument();

    const target = [
      ...document.querySelectorAll<HTMLElement>('[data-walkthrough="settings"]'),
    ].find((element) => element.querySelector(".device-avatar") !== null);
    if (target === undefined) throw new Error("no settings target");
    const area = target.getBoundingClientRect();
    vi.spyOn(target, "getBoundingClientRect").mockReturnValue({
      ...area,
      top: 8,
      left: 320,
      width: 32,
      height: 32,
      right: 352,
      bottom: 40,
      x: 320,
      y: 8,
      toJSON: () => ({}),
    });

    await user.click(within(target).getByRole("button", { name: /^Device menu:/ }));
    const settings = await screen.findByRole("dialog", { name: "Settings" });
    expect(within(settings).getByRole("heading", { name: "On this phone" })).toBeInTheDocument();
    await waitFor(() =>
      expect(
        within(settings).getByLabelText("Copy the newest clip when I open Scrip"),
      ).toHaveFocus(),
    );
  });
});
