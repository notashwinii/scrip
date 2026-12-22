import { ApiError } from "@scrip/ui";
import { beforeEach, describe, expect, it, vi } from "vitest";

const invoke = vi.fn();
/** The camera plugin: the test decides what the scanner sees. */
const barcode = vi.hoisted(() => ({
  scan: vi.fn(),
  cancel: vi.fn(),
  requestPermissions: vi.fn(),
}));

vi.mock("@tauri-apps/plugin-barcode-scanner", () => ({
  Format: { QRCode: "QR_CODE" },
  scan: barcode.scan,
  cancel: barcode.cancel,
  requestPermissions: barcode.requestPermissions,
}));

/** The window's event bus: the test plays the native side by emitting through it. */
const bus = vi.hoisted(() => {
  type Handler = (event: { readonly payload: unknown }) => void;
  const listeners = new Map<string, Set<Handler>>();
  return {
    listeners,
    emit(event: string, payload: unknown): void {
      for (const handler of listeners.get(event) ?? []) {
        handler({ payload });
      }
    },
    clear(): void {
      listeners.clear();
    },
  };
});

/** Stands in for Tauri's per-call channel: the test plays the native side through it. */
class FakeChannel<T> {
  static last: FakeChannel<unknown> | null = null;
  onmessage: (message: T) => void = () => {};
  constructor() {
    FakeChannel.last = this as FakeChannel<unknown>;
  }
}

vi.mock("@tauri-apps/api/core", () => ({
  invoke: (cmd: string, args?: unknown) => invoke(cmd, args),
  Channel: FakeChannel,
}));

vi.mock("@tauri-apps/api/event", () => ({
  listen: async (
    event: string,
    handler: (event: { readonly payload: unknown }) => void,
  ): Promise<() => void> => {
    const handlers = bus.listeners.get(event) ?? new Set<typeof handler>();
    handlers.add(handler);
    bus.listeners.set(event, handlers);
    return () => {
      handlers.delete(handler);
    };
  },
}));

const { INVITE_EVENT, createTauriApi, dispatchPairing, isMobile, takeInvite, watchInvites } =
  await import("./tauriApi.js");

/** A scan nobody closes. */
function scanOptions() {
  return { signal: new AbortController().signal, onOpen: vi.fn() };
}

describe("createTauriApi", () => {
  beforeEach(() => {
    invoke.mockReset();
    barcode.scan.mockReset();
    barcode.cancel.mockReset().mockResolvedValue(undefined);
    barcode.requestPermissions.mockReset().mockResolvedValue("granted");
    bus.clear();
  });

  it("maps each call to its command and arguments", async () => {
    invoke.mockResolvedValue(null);
    const api = createTauriApi();
    await api.feed();
    expect(invoke).toHaveBeenLastCalledWith("feed", { query: null, limit: null });
    await api.feed("wifi");
    expect(invoke).toHaveBeenLastCalledWith("feed", { query: "wifi", limit: null });
    await api.addText("hi");
    expect(invoke).toHaveBeenLastCalledWith("add_text", { text: "hi" });
    await api.addFiles?.();
    expect(invoke).toHaveBeenLastCalledWith("add_files", { photos: false });
    await api.addFiles?.(true);
    expect(invoke).toHaveBeenLastCalledWith("add_files", { photos: true });
    await api.pin("abcd", true);
    expect(invoke).toHaveBeenLastCalledWith("pin", { id: "abcd", pinned: true });
    await api.burn("abcd");
    expect(invoke).toHaveBeenLastCalledWith("burn", { id: "abcd" });
    await api.setPad("notes");
    expect(invoke).toHaveBeenLastCalledWith("set_pad", { text: "notes", base: null });
    await api.setPad("notes 2", "notes");
    expect(invoke).toHaveBeenLastCalledWith("set_pad", { text: "notes 2", base: "notes" });
    await api.setSpool(null);
    expect(invoke).toHaveBeenLastCalledWith("set_spool", { url: null });
    await api.mobileSettings?.();
    expect(invoke).toHaveBeenLastCalledWith("mobile_settings", undefined);
    await api.setAutoCopyNewest?.(true);
    expect(invoke).toHaveBeenLastCalledWith("set_auto_copy_newest", { on: true });
    await api.setAutoAddCopied?.(true);
    expect(invoke).toHaveBeenLastCalledWith("set_auto_add_copied", { on: true });
    await api.saveFile?.("abcd");
    expect(invoke).toHaveBeenLastCalledWith("save_file", { id: "abcd" });
    await api.answerPairing("s1", false);
    expect(invoke).toHaveBeenLastCalledWith("answer_pairing", { session: "s1", approve: false });
    await api.cancelPairing("s1");
    expect(invoke).toHaveBeenLastCalledWith("cancel_pairing", { session: "s1" });
  });

  it("says whether the service runs inside the app", () => {
    expect(createTauriApi().embedded).toBe(false);
    expect(createTauriApi({ embedded: true }).embedded).toBe(true);
    expect(
      isMobile(
        "Mozilla/5.0 (Linux; Android 15; Pixel 8 Build/AP3A; wv) AppleWebKit/537.36 Chrome/131.0 Mobile Safari/537.36",
      ),
    ).toBe(true);
    expect(
      isMobile(
        "Mozilla/5.0 (iPhone; CPU iPhone OS 18_1 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Mobile/15E148",
      ),
    ).toBe(true);
    expect(
      isMobile("Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/605.1.15 (KHTML, like Gecko)"),
    ).toBe(false);
    expect(INVITE_EVENT).toBe("scrip://invite");
    // Only the phone build (with the camera plugin registered) offers scanning.
    expect(createTauriApi().scanInvite).toBeUndefined();
    expect(createTauriApi({ embedded: true }).scanInvite).toBeTypeOf("function");
  });

  it("scans an invite and has the native parser accept it", async () => {
    barcode.scan.mockResolvedValue({
      content: "scrip://pair/abc",
      format: "QR_CODE",
      bounds: null,
    });
    invoke.mockResolvedValueOnce("scrip://pair/abc");
    const api = createTauriApi({ embedded: true });
    await expect(api.scanInvite?.(scanOptions())).resolves.toBe("scrip://pair/abc");
    expect(barcode.scan).toHaveBeenCalledWith({ formats: ["QR_CODE"], windowed: true });
    expect(invoke).toHaveBeenLastCalledWith("check_invite", { text: "scrip://pair/abc" });
  });

  it("reports a scan that fails on its own", async () => {
    barcode.scan.mockRejectedValueOnce({ message: "no camera" });
    await expect(createTauriApi({ embedded: true }).scanInvite?.(scanOptions())).rejects.toThrow(
      "no camera",
    );
    expect(invoke).not.toHaveBeenCalled();
  });

  it("asks for the camera before scanning, and says what to do when it is refused", async () => {
    barcode.requestPermissions.mockResolvedValueOnce("denied");
    const options = scanOptions();
    const error = await createTauriApi({ embedded: true })
      .scanInvite?.(options)
      .catch((e: unknown) => e);
    expect(error).toBeInstanceOf(ApiError);
    expect((error as ApiError).message).toMatch(/allow the camera/i);
    expect(options.onOpen).not.toHaveBeenCalled();
    expect(barcode.scan).not.toHaveBeenCalled();
  });

  it("closes the camera when the scan is aborted", async () => {
    const closing = new AbortController();
    barcode.scan.mockImplementationOnce(
      () =>
        new Promise((_resolve, reject) => {
          // Native plugin errors arrive as plain objects.
          barcode.cancel.mockImplementationOnce(async () => reject({ message: "cancelled" }));
        }),
    );
    const options = { signal: closing.signal, onOpen: vi.fn() };
    const scanning = createTauriApi({ embedded: true }).scanInvite?.(options);
    await vi.waitFor(() => expect(barcode.scan).toHaveBeenCalled());
    expect(options.onOpen).toHaveBeenCalledTimes(1);
    closing.abort();
    await expect(scanning).resolves.toBeNull();
    expect(barcode.cancel).toHaveBeenCalledTimes(1);
  });

  it("never opens the camera for a scan closed while the permission was asked", async () => {
    const options = { signal: AbortSignal.abort(), onOpen: vi.fn() };
    await expect(createTauriApi({ embedded: true }).scanInvite?.(options)).resolves.toBeNull();
    expect(options.onOpen).not.toHaveBeenCalled();
    expect(barcode.scan).not.toHaveBeenCalled();
  });

  it("refuses a scanned code that is not a Scrip invite", async () => {
    barcode.scan.mockResolvedValueOnce({
      content: "https://example.com",
      format: "QR_CODE",
      bounds: null,
    });
    invoke.mockRejectedValueOnce({
      kind: "failed",
      message: "That QR code is not a Scrip invite.",
    });
    const error = await createTauriApi({ embedded: true })
      .scanInvite?.(scanOptions())
      .catch((e: unknown) => e);
    expect(error).toBeInstanceOf(ApiError);
    expect((error as ApiError).message).toBe("That QR code is not a Scrip invite.");
    expect(invoke).toHaveBeenLastCalledWith("check_invite", { text: "https://example.com" });
  });

  it("takes the invite a link left for the window", async () => {
    invoke.mockResolvedValueOnce("scrip://pair/from-a-link");
    await expect(takeInvite()).resolves.toBe("scrip://pair/from-a-link");
    expect(invoke).toHaveBeenLastCalledWith("take_invite", undefined);
    invoke.mockResolvedValueOnce(null);
    await expect(takeInvite()).resolves.toBeNull();
    invoke.mockResolvedValueOnce("");
    await expect(takeInvite()).resolves.toBeNull();
  });

  it("hands over the invite that opened a cold start", async () => {
    invoke.mockResolvedValue("scrip://pair/cold-start");
    const seen: string[] = [];
    const stop = await watchInvites((ticket) => {
      seen.push(ticket);
    });
    expect(bus.listeners.has(INVITE_EVENT)).toBe(true);
    await vi.waitFor(() => {
      expect(seen).toEqual(["scrip://pair/cold-start"]);
    });
    stop();
    expect(bus.listeners.get(INVITE_EVENT)?.size).toBe(0);
  });

  it("hands over each warm link once and discards the copy kept for a cold start", async () => {
    // A cold start with no copy waiting.
    invoke.mockResolvedValue(null);
    const seen: string[] = [];
    const stop = await watchInvites((ticket) => {
      seen.push(ticket);
    });
    expect(invoke.mock.calls.filter((call) => call[0] === "take_invite")).toHaveLength(1);

    // The native side keeps every link for a cold start, so `take_invite` now returns the
    // same ticket the event carries. Taking it only discards it: the event alone is
    // delivered, exactly once.
    const pending: Array<(value: unknown) => void> = [];
    invoke.mockImplementation((cmd: string) => {
      if (cmd !== "take_invite") {
        return Promise.resolve(null);
      }
      return new Promise<unknown>((resolve) => {
        pending.push(resolve);
      });
    });
    bus.emit(INVITE_EVENT, "scrip://pair/one");
    await vi.waitFor(() => {
      expect(seen).toEqual(["scrip://pair/one"]);
      expect(pending).toHaveLength(1);
    });
    pending[0]?.("scrip://pair/one");
    await Promise.resolve();
    expect(seen).toEqual(["scrip://pair/one"]);

    // An older drain that resolves after a newer link adds nothing.
    bus.emit(INVITE_EVENT, "scrip://pair/two");
    await vi.waitFor(() => {
      expect(seen).toEqual(["scrip://pair/one", "scrip://pair/two"]);
      expect(pending).toHaveLength(2);
    });
    pending[1]?.("scrip://pair/one");
    await Promise.resolve();
    expect(seen).toEqual(["scrip://pair/one", "scrip://pair/two"]);

    // Anything that is not a ticket is ignored.
    bus.emit(INVITE_EVENT, 42);
    bus.emit(INVITE_EVENT, "");
    bus.emit(INVITE_EVENT, null);
    await Promise.resolve();
    expect(seen).toEqual(["scrip://pair/one", "scrip://pair/two"]);

    stop();
    bus.emit(INVITE_EVENT, "scrip://pair/three");
    await Promise.resolve();
    expect(seen).toEqual(["scrip://pair/one", "scrip://pair/two"]);
  });

  it("takes nothing when the watch is aborted before the listener is ready", async () => {
    invoke.mockResolvedValue("scrip://pair/cold-start");
    const seen: string[] = [];
    const controller = new AbortController();
    const watching = watchInvites(
      (ticket) => {
        seen.push(ticket);
      },
      { signal: controller.signal },
    );
    // StrictMode's simulated unmount happens while `listen` is still on its way.
    controller.abort();
    const stop = await watching;
    expect(seen).toEqual([]);
    expect(invoke).not.toHaveBeenCalled();
    expect(bus.listeners.get(INVITE_EVENT)?.size).toBe(0);
    stop();
  });

  it("turns native errors into ApiErrors with their kind", async () => {
    invoke.mockRejectedValue({ kind: "unreachable", message: "cannot reach scripd" });
    const api = createTauriApi();
    const error = await api.status().catch((e: unknown) => e);
    expect(error).toBeInstanceOf(ApiError);
    expect((error as ApiError).kind).toBe("unreachable");
    invoke.mockRejectedValue("plain text");
    expect(((await api.pad().catch((e: unknown) => e)) as ApiError).kind).toBe("failed");
  });

  it("routes pairing events from the channel to the handlers", async () => {
    let finish: (value: unknown) => void = () => {};
    invoke.mockImplementation(
      () =>
        new Promise((resolve) => {
          finish = resolve;
        }),
    );
    const onTicket = vi.fn();
    const onConfirm = vi.fn();
    const onWaiting = vi.fn();
    const onCancelled = vi.fn();
    const api = createTauriApi();
    const result = api.join("scrip://pair/x", "s1", {
      onTicket,
      onConfirm,
      onWaiting,
      onCancelled,
    });
    expect(invoke).toHaveBeenCalledWith("join", {
      ticket: "scrip://pair/x",
      session: "s1",
      events: FakeChannel.last,
    });
    // Nothing passes before the channel names its session.
    FakeChannel.last?.onmessage({ type: "ticket", ticket: "too early" });
    FakeChannel.last?.onmessage({ type: "started", session: "s1" });
    FakeChannel.last?.onmessage({ type: "ticket", ticket: "scrip://pair/y" });
    FakeChannel.last?.onmessage({
      type: "confirm",
      peerId: "ab",
      peerName: "phone",
      code: "123-456",
      native: true,
    });
    expect(onTicket).toHaveBeenCalledTimes(1);
    expect(onTicket).toHaveBeenCalledWith("scrip://pair/y");
    expect(onConfirm).toHaveBeenCalledWith({
      peerId: "ab",
      peerName: "phone",
      code: "123-456",
      native: true,
    });
    FakeChannel.last?.onmessage({ type: "waiting", peerName: "phone" });
    FakeChannel.last?.onmessage({ type: "cancelled" });
    expect(onWaiting).toHaveBeenCalledWith("phone");
    expect(onCancelled).toHaveBeenCalledTimes(1);
    finish({ synced: true });
    await expect(result).resolves.toEqual({ synced: true });
  });

  it("ignores a ticket when the flow shows none, and another session's events", () => {
    const onConfirm = vi.fn();
    const state = { started: false };
    dispatchPairing({ type: "started", session: "s1" }, "s1", { onConfirm }, state);
    dispatchPairing({ type: "ticket", ticket: "t" }, "s1", { onConfirm }, state);
    expect(onConfirm).not.toHaveBeenCalled();
    const other = { started: false };
    dispatchPairing({ type: "started", session: "s2" }, "s1", { onConfirm }, other);
    dispatchPairing(
      { type: "confirm", peerId: "a", peerName: "b", code: "c", native: false },
      "s1",
      { onConfirm },
      other,
    );
    expect(onConfirm).not.toHaveBeenCalled();
  });
});
