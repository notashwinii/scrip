import { ApiError } from "@scrip/ui";
import { beforeEach, describe, expect, it, vi } from "vitest";

const invoke = vi.fn();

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

const { createTauriApi, dispatchPairing, isAndroid } = await import("./tauriApi.js");

describe("createTauriApi", () => {
  beforeEach(() => {
    invoke.mockReset();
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
      isAndroid(
        "Mozilla/5.0 (Linux; Android 15; Pixel 8 Build/AP3A; wv) AppleWebKit/537.36 Chrome/131.0 Mobile Safari/537.36",
      ),
    ).toBe(true);
    expect(
      isAndroid("Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/605.1.15 (KHTML, like Gecko)"),
    ).toBe(false);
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
    const api = createTauriApi();
    const result = api.join("scrip://pair/x", "s1", { onTicket, onConfirm });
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
