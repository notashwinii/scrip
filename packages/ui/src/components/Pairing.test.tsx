import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { StrictMode } from "react";
import { describe, expect, it, vi } from "vitest";
import { ApiError, type PairingHandlers, type ScanOptions, type ScripApi } from "../api.js";
import { createMockApi } from "../mock.js";
import { PairingDialog } from "./Pairing.js";
import { qrPath } from "./QrCode.js";

/** How a test's fake camera behaves: an invite, a cancel, or something else entirely. */
type Scanner = ((options: ScanOptions) => Promise<string | null>) | undefined;

/** An api whose pairing calls the test drives by hand. */
function manualApi(options: { readonly embedded?: boolean; readonly scanInvite?: Scanner } = {}) {
  let handlers: PairingHandlers | null = null;
  let finish: ((value: unknown) => void) | null = null;
  let fail: ((error: unknown) => void) | null = null;
  const api: ScripApi = {
    ...createMockApi(),
    embedded: options.embedded === true,
    ...(options.scanInvite === undefined ? {} : { scanInvite: options.scanInvite }),
    invite: vi.fn((_session: string, h: PairingHandlers) => {
      handlers = h;
      return new Promise<{ peerName: string }>((resolve, reject) => {
        finish = resolve as (value: unknown) => void;
        fail = reject;
      });
    }),
    join: vi.fn((_ticket: string, _session: string, h: PairingHandlers) => {
      handlers = h;
      return new Promise<{ synced: boolean }>((resolve, reject) => {
        finish = resolve as (value: unknown) => void;
        fail = reject;
      });
    }),
    answerPairing: vi.fn(async (_session: string, _approve: boolean) => {}),
    cancelPairing: vi.fn(async (_session: string) => {}),
  };
  return {
    api,
    handlers: () => {
      if (handlers === null) throw new Error("pairing not started");
      return handlers;
    },
    finish: (value: unknown) => finish?.(value),
    fail: (error: unknown) => fail?.(error),
  };
}

function renderDialog(api: ScripApi, paired = false) {
  const props = {
    onClose: vi.fn(),
    onPaired: vi.fn(),
    onCopy: vi.fn(),
  };
  const view = render(<PairingDialog api={api} paired={paired} {...props} />);
  return { ...props, container: view.container };
}

describe("PairingDialog", () => {
  it("opens on Show QR with an invite, then the code, and approves on request", async () => {
    const user = userEvent.setup();
    const m = manualApi();
    const props = renderDialog(m.api);
    expect(m.api.invite).toHaveBeenCalledTimes(1);
    expect(screen.getByRole("button", { name: "Show QR" })).toHaveAttribute("aria-pressed", "true");
    expect(screen.getByText("Creating an invite…")).toBeInTheDocument();

    const ticket = "scrip://pair/abc123";
    act(() => {
      m.handlers().onTicket?.(ticket);
    });
    expect(await screen.findByRole("img", { name: "Invite as a QR code" })).toBeInTheDocument();
    expect(screen.queryByText(ticket)).toBeNull();
    const toggle = screen.getByRole("button", { name: "View invite code" });
    await user.click(toggle);
    expect(screen.getByText(ticket)).toBeInTheDocument();
    const hide = screen.getByRole("button", { name: "Hide invite code" });
    await user.click(hide);
    expect(screen.queryByText(ticket)).toBeNull();
    await user.click(screen.getByRole("button", { name: "Copy invite" }));
    expect(props.onCopy).toHaveBeenCalledWith(ticket, "Invite");

    act(() => {
      m.handlers().onConfirm({ peerId: "ab", peerName: "phone", code: "482-193" });
    });
    const dialog = await screen.findByRole("alertdialog", { name: "Check the code" });
    expect(dialog).toHaveTextContent("482-193");
    expect(dialog).toHaveTextContent("phone wants to join");
    const approve = screen.getByRole("button", { name: "Codes match, approve" });
    expect(approve).toHaveFocus();
    await user.click(approve);
    // The answer names the session the invite was started with.
    const session = vi.mocked(m.api.invite).mock.calls[0]?.[0];
    expect(session).toMatch(/^[0-9a-f]{32}$/);
    expect(m.api.answerPairing).toHaveBeenCalledWith(session, true);

    // The device is admitted only once the other person approves too.
    act(() => {
      m.handlers().onWaiting?.("phone");
    });
    expect(await screen.findByText("Waiting for the other device…")).toBeInTheDocument();
    act(() => {
      m.finish({ peerName: "phone" });
    });
    expect(await screen.findByText(/phone joined/)).toBeInTheDocument();
    expect(props.onPaired).toHaveBeenCalled();
  });

  it("encodes a scrip://pair link in the QR even for a bare ticket", async () => {
    const m = manualApi();
    renderDialog(m.api);
    act(() => {
      m.handlers().onTicket?.("abc123");
    });
    const qr = await screen.findByRole("img", { name: "Invite as a QR code" });
    expect(qr.querySelector("path")?.getAttribute("d")).toBe(qrPath("scrip://pair/abc123")?.d);
    // The code kept for copy/paste is still exactly what the service sent.
    await userEvent.click(screen.getByRole("button", { name: "View invite code" }));
    expect(screen.getByText("abc123")).toBeInTheDocument();
  });

  it("stops showing a question the pairing no longer needs", async () => {
    const m = manualApi();
    renderDialog(m.api);
    act(() => {
      m.handlers().onConfirm({ peerId: "ab", peerName: "phone", code: "482-193" });
    });
    expect(await screen.findByText("482-193")).toBeInTheDocument();
    // The joining device declined (or the exchange ended): the question goes away, and the
    // command's result shows what happened.
    act(() => {
      m.handlers().onCancelled?.();
    });
    expect(await screen.findByText("Finishing…")).toBeInTheDocument();
    expect(screen.queryByText("482-193")).toBeNull();
  });

  it("declines when the codes differ and reports that nobody was added", async () => {
    const user = userEvent.setup();
    const m = manualApi();
    renderDialog(m.api);
    act(() => {
      m.handlers().onConfirm({ peerId: "ab", peerName: "phone", code: "111-111" });
    });
    await user.click(await screen.findByRole("button", { name: "They differ" }));
    expect(m.api.answerPairing).toHaveBeenCalledWith(expect.any(String), false);
    act(() => {
      m.fail(new ApiError("failed", "pairing declined on this device"));
    });
    expect(await screen.findByRole("alert")).toHaveTextContent("pairing declined on this device");
  });

  it("cancels a running invite when closed", async () => {
    const user = userEvent.setup();
    const m = manualApi();
    const props = renderDialog(m.api);
    act(() => {
      m.handlers().onTicket?.("scrip://pair/x");
    });
    await screen.findByRole("img", { name: "Invite as a QR code" });
    await user.click(screen.getByRole("button", { name: "Cancel" }));
    const session = vi.mocked(m.api.invite).mock.calls[0]?.[0];
    expect(m.api.cancelPairing).toHaveBeenCalledWith(session);
    expect(props.onClose).toHaveBeenCalled();
  });

  it("closes on Escape, cancelling the pairing", async () => {
    const user = userEvent.setup();
    const m = manualApi();
    const props = renderDialog(m.api);
    await user.keyboard("{Escape}");
    expect(m.api.cancelPairing).toHaveBeenCalled();
    expect(props.onClose).toHaveBeenCalled();
  });

  it("joins with a pasted invite after the code is confirmed", async () => {
    const user = userEvent.setup();
    const m = manualApi();
    const props = renderDialog(m.api);
    await user.click(screen.getByRole("button", { name: "Enter code" }));
    // Switching away from the invite stops it.
    expect(m.api.cancelPairing).toHaveBeenCalled();
    const field = screen.getByLabelText("Invite from the other device");
    expect(field).toHaveFocus();
    await user.click(screen.getByRole("button", { name: "Join" }));
    expect(screen.getByRole("alert")).toHaveTextContent(/paste the invite/i);
    expect(m.api.join).not.toHaveBeenCalled();

    await user.type(field, "  scrip://pair/zzz  ");
    await user.click(screen.getByRole("button", { name: "Join" }));
    expect(m.api.join).toHaveBeenCalledWith(
      "scrip://pair/zzz",
      expect.stringMatching(/^[0-9a-f]{32}$/),
      expect.anything(),
    );
    act(() => {
      m.handlers().onConfirm({ peerId: "cd", peerName: "", code: "615-027" });
    });
    expect(await screen.findByText("615-027")).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "Codes match" }));
    expect(m.api.answerPairing).toHaveBeenCalledWith(expect.any(String), true);
    act(() => {
      m.finish({ synced: false });
    });
    expect(await screen.findByText(/sync is finishing/i)).toBeInTheDocument();
    expect(props.onPaired).toHaveBeenCalled();
  });

  it("opens the scanner as soon as Scan QR is chosen on a phone", async () => {
    const user = userEvent.setup();
    const scanInvite = vi.fn(async () => "scrip://pair/scanned");
    const m = manualApi({ embedded: true, scanInvite });
    renderDialog(m.api);
    expect(scanInvite).not.toHaveBeenCalled();

    await user.click(screen.getByRole("button", { name: "Scan QR" }));
    expect(scanInvite).toHaveBeenCalledTimes(1);
    await waitFor(() =>
      expect(screen.getByLabelText("Invite from the other device")).toHaveValue(
        "scrip://pair/scanned",
      ),
    );
    // A scan only fills the form; the person still presses Join.
    expect(m.api.join).not.toHaveBeenCalled();
  });

  it("says a scanned code is not an invite", async () => {
    const user = userEvent.setup();
    const scanInvite = vi.fn(async () => {
      throw new ApiError("failed", "That QR code is not a Scrip invite.");
    });
    const m = manualApi({ embedded: true, scanInvite });
    renderDialog(m.api);
    await user.click(screen.getByRole("button", { name: "Scan QR" }));
    expect(await screen.findByRole("alert")).toHaveTextContent("not a Scrip invite");
    expect(screen.getByLabelText("Invite from the other device")).toHaveValue("");
  });

  it("stays on the scan choice when the scanner is closed", async () => {
    const user = userEvent.setup();
    const scanInvite = vi.fn(async () => null);
    const m = manualApi({ embedded: true, scanInvite });
    renderDialog(m.api);
    await user.click(screen.getByRole("button", { name: "Scan QR" }));
    await waitFor(() => expect(scanInvite).toHaveBeenCalledTimes(1));
    expect(screen.queryByRole("alert")).toBeNull();
    expect(screen.getByRole("button", { name: "Scan QR code" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Enter code instead" })).toBeInTheDocument();
  });

  it.each(["Cancel", "Back"])("gets out of the way of the camera until %s", async (way) => {
    const user = userEvent.setup();
    const scanInvite = vi.fn(
      ({ signal, onOpen }: ScanOptions) =>
        new Promise<string | null>((resolve) => {
          signal.addEventListener("abort", () => resolve(null));
          onOpen();
        }),
    );
    const m = manualApi({ embedded: true, scanInvite });
    const props = renderDialog(m.api);
    await user.click(screen.getByRole("button", { name: "Scan QR" }));
    await waitFor(() => expect(document.documentElement).toHaveAttribute("data-scanning"));

    if (way === "Back") {
      window.history.back();
    } else {
      const overlay = document.querySelector<HTMLElement>(".scanner-overlay");
      await user.click(within(overlay as HTMLElement).getByRole("button", { name: "Cancel" }));
    }
    // Only the scanner closes; the dialog is back where it was.
    await waitFor(() => expect(document.documentElement).not.toHaveAttribute("data-scanning"));
    expect(props.onClose).not.toHaveBeenCalled();
    expect(await screen.findByRole("button", { name: "Scan QR code" })).toBeInTheDocument();
    await waitFor(() => expect(window.history.state).toBeNull());
  });

  it("switches from scanning to the paste field with Enter code instead", async () => {
    const user = userEvent.setup();
    const scanInvite = vi.fn(async () => null);
    const m = manualApi({ embedded: true, scanInvite });
    renderDialog(m.api);
    await user.click(screen.getByRole("button", { name: "Scan QR" }));
    await waitFor(() => expect(scanInvite).toHaveBeenCalledTimes(1));

    await user.click(screen.getByRole("button", { name: "Enter code instead" }));
    expect(screen.getByLabelText("Invite from the other device")).toHaveFocus();
    expect(screen.queryByRole("button", { name: "Scan QR code" })).toBeNull();
  });

  it("names the join segment Enter code where there is no camera", async () => {
    const user = userEvent.setup();
    // A desktop window (or the browser) provides no scanner.
    const desktop = manualApi({ embedded: false, scanInvite: vi.fn() });
    const view = render(
      <PairingDialog
        api={desktop.api}
        paired={false}
        onClose={vi.fn()}
        onPaired={vi.fn()}
        onCopy={vi.fn()}
      />,
    );
    expect(screen.getByRole("button", { name: "Enter code" })).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Scan QR" })).toBeNull();
    await user.click(screen.getByRole("button", { name: "Enter code" }));
    expect(screen.getByLabelText("Invite from the other device")).toBeInTheDocument();
    expect(desktop.api.scanInvite).not.toHaveBeenCalled();
    view.unmount();

    // A phone build without the plugin also pastes instead of scanning.
    renderDialog(manualApi({ embedded: true }).api);
    expect(screen.getByRole("button", { name: "Enter code" })).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Scan QR" })).toBeNull();
  });

  it("switching segments cancels the running invite before starting the other choice", async () => {
    const user = userEvent.setup();
    const m = manualApi();
    renderDialog(m.api);
    const first = vi.mocked(m.api.invite).mock.calls[0]?.[0];
    act(() => {
      m.handlers().onTicket?.("scrip://pair/first");
    });
    await screen.findByRole("img", { name: "Invite as a QR code" });

    await user.click(screen.getByRole("button", { name: "Enter code" }));
    expect(m.api.cancelPairing).toHaveBeenCalledWith(first);
    expect(m.api.invite).toHaveBeenCalledTimes(1);

    await user.click(screen.getByRole("button", { name: "Show QR" }));
    expect(m.api.invite).toHaveBeenCalledTimes(2);
    expect(screen.getByText("Creating an invite…")).toBeInTheDocument();
  });

  it("switching to Show QR cancels a join under way", async () => {
    const user = userEvent.setup();
    const m = manualApi();
    renderDialog(m.api);
    await user.click(screen.getByRole("button", { name: "Enter code" }));
    await user.type(screen.getByLabelText("Invite from the other device"), "scrip://pair/zzz");
    await user.click(screen.getByRole("button", { name: "Join" }));
    expect(screen.getByText("Reaching the inviting device…")).toBeInTheDocument();
    const joinSession = vi.mocked(m.api.join).mock.calls[0]?.[1];
    expect(joinSession).toMatch(/^[0-9a-f]{32}$/);

    await user.click(screen.getByRole("button", { name: "Show QR" }));
    expect(m.api.cancelPairing).toHaveBeenCalledWith(joinSession);
    expect(await screen.findByText("Creating an invite…")).toBeInTheDocument();
  });

  it("opens a link's invite in the form and still waits for the code", async () => {
    const user = userEvent.setup();
    const m = manualApi();
    render(
      <PairingDialog
        api={m.api}
        paired={false}
        initialTicket="scrip://pair/from-a-link"
        onClose={vi.fn()}
        onPaired={vi.fn()}
        onCopy={vi.fn()}
      />,
    );
    const field = screen.getByLabelText("Invite from the other device");
    expect(field).toHaveValue("scrip://pair/from-a-link");
    // Nothing joined just because the link opened, and no invite was started.
    expect(m.api.join).not.toHaveBeenCalled();
    expect(m.api.invite).not.toHaveBeenCalled();

    await user.click(screen.getByRole("button", { name: "Join" }));
    expect(m.api.join).toHaveBeenCalledWith(
      "scrip://pair/from-a-link",
      expect.stringMatching(/^[0-9a-f]{32}$/),
      expect.anything(),
    );
    // The system dialog answers on the phone; the window never approves for the person, and
    // does not repeat the code the dialog already shows.
    act(() => {
      m.handlers().onConfirm({ peerId: "cd", peerName: "", code: "615-027", native: true });
    });
    expect(
      await screen.findByText("Compare the code in the dialog with your other device."),
    ).toBeInTheDocument();
    expect(screen.queryByText("615-027")).toBeNull();
    expect(screen.queryByText(/answer in the system dialog/i)).toBeNull();
    expect(m.api.answerPairing).not.toHaveBeenCalled();
  });

  it("fills the form from a newer link but never redirects a pairing under way", async () => {
    const user = userEvent.setup();
    const m = manualApi();
    const props = { onClose: vi.fn(), onPaired: vi.fn(), onCopy: vi.fn() };
    const { rerender } = render(<PairingDialog api={m.api} paired={false} {...props} />);
    expect(screen.getByRole("button", { name: "Show QR" })).toBeInTheDocument();

    // A link arrives while the person is choosing: it opens the form with its ticket.
    rerender(
      <PairingDialog api={m.api} paired={false} initialTicket="scrip://pair/one" {...props} />,
    );
    expect(screen.getByLabelText("Invite from the other device")).toHaveValue("scrip://pair/one");

    // A newer link replaces what the form holds.
    rerender(
      <PairingDialog api={m.api} paired={false} initialTicket="scrip://pair/two" {...props} />,
    );
    expect(screen.getByLabelText("Invite from the other device")).toHaveValue("scrip://pair/two");

    await user.click(screen.getByRole("button", { name: "Join" }));
    act(() => {
      m.handlers().onConfirm({ peerId: "ab", peerName: "phone", code: "482-193" });
    });
    expect(await screen.findByText("482-193")).toBeInTheDocument();

    // Once the code is being compared, a link changes nothing and cancels nothing.
    const cancels = vi.mocked(m.api.cancelPairing).mock.calls.length;
    rerender(
      <PairingDialog api={m.api} paired={false} initialTicket="scrip://pair/three" {...props} />,
    );
    expect(screen.getByText("482-193")).toBeInTheDocument();
    expect(screen.queryByLabelText("Invite from the other device")).toBeNull();
    expect(vi.mocked(m.api.cancelPairing).mock.calls.length).toBe(cancels);
  });

  it("shows why a join failed and lets the person try again", async () => {
    const user = userEvent.setup();
    const m = manualApi();
    renderDialog(m.api);
    await user.click(screen.getByRole("button", { name: "Enter code" }));
    await user.type(screen.getByLabelText("Invite from the other device"), "scrip://pair/old");
    await user.click(screen.getByRole("button", { name: "Join" }));
    act(() => {
      m.fail({ kind: "failed", message: "this device has local items or notes" });
    });
    expect(await screen.findByRole("alert")).toHaveTextContent("this device has local items");
    expect(screen.getByLabelText("Invite from the other device")).toHaveValue("scrip://pair/old");
  });

  it("offers Cancel on every waiting step", async () => {
    const user = userEvent.setup();
    const m = manualApi();
    renderDialog(m.api);
    expect(screen.getByText("Creating an invite…")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Cancel" })).toBeInTheDocument();
    act(() => {
      m.handlers().onConfirm({ peerId: "ab", peerName: "phone", code: "111-222" });
    });
    await user.click(await screen.findByRole("button", { name: "Codes match, approve" }));
    expect(screen.getByText("Finishing…")).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "Cancel" }));
    expect(m.api.cancelPairing).toHaveBeenCalled();
  });

  it("leaves the code to the system dialog instead of showing it twice", async () => {
    const m = manualApi();
    renderDialog(m.api);
    act(() => {
      m.handlers().onConfirm({ peerId: "ab", peerName: "phone", code: "333-444", native: true });
    });
    expect(
      await screen.findByText("Compare the code in the dialog with your other device."),
    ).toBeInTheDocument();
    expect(screen.queryByText("333-444")).toBeNull();
    expect(screen.queryByText(/Code 3 3 3/)).toBeNull();
    expect(screen.queryByRole("button", { name: /codes match/i })).toBeNull();
    expect(screen.getByRole("button", { name: "Cancel" })).toBeInTheDocument();
    expect(m.api.answerPairing).not.toHaveBeenCalled();
  });

  it("ignores events and results of a pairing that was abandoned", async () => {
    const user = userEvent.setup();
    const m = manualApi();
    renderDialog(m.api);
    const first = m.handlers();
    // The first invite fails; the person starts again.
    act(() => {
      m.fail(new ApiError("failed", "the invite expired"));
    });
    await user.click(await screen.findByRole("button", { name: "Try again" }));
    expect(m.api.invite).toHaveBeenCalledTimes(2);
    // A late event from the first session changes nothing.
    act(() => {
      first.onConfirm({ peerId: "zz", peerName: "stranger", code: "999-999" });
    });
    expect(screen.queryByText("999-999")).toBeNull();
    expect(screen.getByText("Creating an invite…")).toBeInTheDocument();
  });

  it("starts the invite directly on a device that is already paired", async () => {
    const m = manualApi();
    renderDialog(m.api, true);
    expect(screen.queryByRole("button", { name: "Enter code" })).toBeNull();
    expect(screen.queryByRole("button", { name: "Show QR" })).toBeNull();
    expect(screen.queryByText(/already in a mesh/i)).toBeNull();
    expect(screen.getByText("Creating an invite…")).toBeInTheDocument();
    expect(m.api.invite).toHaveBeenCalledTimes(1);
    act(() => {
      m.handlers().onTicket?.("scrip://pair/direct");
    });
    expect(await screen.findByRole("img", { name: "Invite as a QR code" })).toBeInTheDocument();
  });

  it("does not start another invite when the device becomes paired while open", () => {
    const m = manualApi();
    const props = { onClose: vi.fn(), onPaired: vi.fn(), onCopy: vi.fn() };
    const { rerender } = render(<PairingDialog api={m.api} paired={false} {...props} />);
    expect(m.api.invite).toHaveBeenCalledTimes(1);
    rerender(<PairingDialog api={m.api} paired {...props} />);
    expect(m.api.invite).toHaveBeenCalledTimes(1);
    expect(screen.queryByRole("button", { name: "Show QR" })).toBeNull();
    expect(screen.getByText("Creating an invite…")).toBeInTheDocument();
  });

  it("still starts an invite after StrictMode's simulated remount", async () => {
    const m = manualApi();
    render(
      <StrictMode>
        <PairingDialog api={m.api} paired onClose={vi.fn()} onPaired={vi.fn()} onCopy={vi.fn()} />
      </StrictMode>,
    );
    // The first session is cancelled by the simulated unmount; the second one must run.
    expect(m.api.invite).toHaveBeenCalledTimes(2);
    act(() => {
      m.handlers().onTicket?.("scrip://pair/strict");
    });
    expect(await screen.findByRole("img", { name: "Invite as a QR code" })).toBeInTheDocument();
  });

  it("can be cancelled from the first step, stopping the invite it started", async () => {
    const user = userEvent.setup();
    const m = manualApi();
    const props = renderDialog(m.api);
    await user.click(screen.getByRole("button", { name: "Cancel" }));
    expect(props.onClose).toHaveBeenCalledTimes(1);
    expect(m.api.cancelPairing).toHaveBeenCalled();
    expect(m.api.join).not.toHaveBeenCalled();
  });

  it("runs end to end against the mock", async () => {
    const user = userEvent.setup();
    const api = createMockApi();
    renderDialog(api);
    await user.click(screen.getByRole("button", { name: "Enter code" }));
    await user.type(screen.getByLabelText("Invite from the other device"), "scrip://pair/abc");
    await user.click(screen.getByRole("button", { name: "Join" }));
    await user.click(await screen.findByRole("button", { name: "Codes match" }));
    await waitFor(() => expect(screen.getByText(/joined and is up to date/)).toBeInTheDocument());
    expect((await api.status()).paired).toBe(true);
  });

  it("counts down the invite TTL, highlights under two minutes, expires cleanly, and restarts", () => {
    vi.useFakeTimers();
    const clearSpy = vi.spyOn(globalThis, "clearInterval");
    try {
      const m = manualApi();
      const { unmount } = render(
        <PairingDialog
          api={m.api}
          paired={false}
          onClose={vi.fn()}
          onPaired={vi.fn()}
          onCopy={vi.fn()}
        />,
      );

      act(() => {
        m.handlers().onTicket?.("scrip://pair/timer");
      });

      const initial = screen.getByText("Expires in 10:00 · single use");
      expect(initial).toHaveClass("text-muted");

      act(() => {
        vi.advanceTimersByTime(1000);
      });
      expect(screen.getByText("Expires in 9:59 · single use")).toBeInTheDocument();

      act(() => {
        vi.advanceTimersByTime(8 * 60_000);
      });
      const urgent = screen.getByText("Expires in 1:59 · single use");
      expect(urgent).toHaveClass("text-warn");

      const clearsBeforeExpiry = clearSpy.mock.calls.length;
      act(() => {
        vi.advanceTimersByTime(119_000);
      });
      expect(screen.getByRole("alert")).toHaveTextContent("This invite expired.");
      expect(screen.getByRole("button", { name: "New invite" })).toHaveFocus();
      expect(clearSpy.mock.calls.length).toBeGreaterThan(clearsBeforeExpiry);

      fireEvent.click(screen.getByRole("button", { name: "New invite" }));
      expect(m.api.invite).toHaveBeenCalledTimes(2);
      act(() => {
        m.handlers().onTicket?.("scrip://pair/restarted");
      });
      expect(screen.getByText("Expires in 10:00 · single use")).toBeInTheDocument();

      const clearsBeforeUnmount = clearSpy.mock.calls.length;
      unmount();
      expect(clearSpy.mock.calls.length).toBeGreaterThan(clearsBeforeUnmount);
    } finally {
      clearSpy.mockRestore();
      vi.useRealTimers();
    }
  });
});
