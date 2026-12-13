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

const { createTauriApi, dispatchPairing } = await import("./tauriApi.js");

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
    expect(invoke).toHaveBeenLastCalledWith("set_pad", { text: "notes" });
    await api.setSpool(null);
    expect(invoke).toHaveBeenLastCalledWith("set_spool", { url: null });
    await api.saveFile?.("abcd");
    expect(invoke).toHaveBeenLastCalledWith("save_file", { id: "abcd" });
    await api.answerPairing(false);
    expect(invoke).toHaveBeenLastCalledWith("answer_pairing", { approve: false });
    await api.cancelPairing();
    expect(invoke).toHaveBeenLastCalledWith("cancel_pairing", undefined);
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
    const result = api.join("scrip://pair/x", { onTicket, onConfirm });
    expect(invoke).toHaveBeenCalledWith("join", {
      ticket: "scrip://pair/x",
      events: FakeChannel.last,
    });
    FakeChannel.last?.onmessage({ type: "ticket", ticket: "scrip://pair/y" });
    FakeChannel.last?.onmessage({
      type: "confirm",
      peerId: "ab",
      peerName: "phone",
      code: "123-456",
    });
    expect(onTicket).toHaveBeenCalledWith("scrip://pair/y");
    expect(onConfirm).toHaveBeenCalledWith({ peerId: "ab", peerName: "phone", code: "123-456" });
    finish({ synced: true });
    await expect(result).resolves.toEqual({ synced: true });
  });

  it("ignores a ticket when the flow shows none", () => {
    const onConfirm = vi.fn();
    dispatchPairing({ type: "ticket", ticket: "t" }, { onConfirm });
    expect(onConfirm).not.toHaveBeenCalled();
  });
});
