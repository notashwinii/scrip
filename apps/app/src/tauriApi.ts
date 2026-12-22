import type {
  Device,
  Item,
  MobileSettings,
  PairingCode,
  PairingHandlers,
  ScanOptions,
  ScripApi,
  Status,
  SyncReport,
} from "@scrip/ui";
import { ApiError, toApiError } from "@scrip/ui";
import { Channel, invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { Format, cancel, requestPermissions, scan } from "@tauri-apps/plugin-barcode-scanner";

/** What the native side sends while pairing (`PairingEvent` in src-tauri/src/view.rs). */
export type PairingEvent =
  | { readonly type: "started"; readonly session: string }
  | { readonly type: "ticket"; readonly ticket: string }
  | ({ readonly type: "confirm"; readonly native: boolean } & PairingCode)
  | { readonly type: "waiting"; readonly peerName: string }
  | { readonly type: "cancelled" };

/**
 * Hands one native pairing event to the window's handlers. Nothing is passed on until the
 * channel has named the expected session.
 */
export function dispatchPairing(
  event: PairingEvent,
  session: string,
  handlers: PairingHandlers,
  state: { started: boolean },
): void {
  if (event.type === "started") {
    state.started = event.session === session;
    return;
  }
  if (!state.started) {
    return;
  }
  if (event.type === "ticket") {
    handlers.onTicket?.(event.ticket);
    return;
  }
  if (event.type === "waiting") {
    handlers.onWaiting?.(event.peerName);
    return;
  }
  if (event.type === "cancelled") {
    handlers.onCancelled?.();
    return;
  }
  handlers.onConfirm({
    peerId: event.peerId,
    peerName: event.peerName,
    code: event.code,
    native: event.native,
  });
}

async function call<T>(command: string, args?: Record<string, unknown>): Promise<T> {
  try {
    return await invoke<T>(command, args);
  } catch (error) {
    throw toApiError(error);
  }
}

function pairingChannel(session: string, handlers: PairingHandlers): Channel<PairingEvent> {
  const events = new Channel<PairingEvent>();
  const state = { started: false };
  events.onmessage = (event) => dispatchPairing(event, session, handlers, state);
  return events;
}

/** Event the native side emits when a `scrip://pair/...` link opens (see `deeplink.rs`). */
export const INVITE_EVENT = "scrip://invite";

/** Whether the window runs on a phone, where the service runs inside the app. */
export function isMobile(userAgent: string): boolean {
  return /\b(Android|iPhone|iPad|iPod)\b/.test(userAgent);
}

/** The invite a cold-start deep link left for the window, if any. */
export async function takeInvite(): Promise<string | null> {
  const ticket = await invoke<string | null>("take_invite");
  return typeof ticket === "string" && ticket.length > 0 ? ticket : null;
}

/** Options for {@link watchInvites}. */
export interface WatchInvitesOptions {
  /** Stops following links as soon as it aborts, even before the listener is ready. */
  readonly signal?: AbortSignal | undefined;
}

/**
 * Follows `scrip://pair/...` links: registers first, then takes the invite a cold start kept,
 * so a link that opened the app arrives exactly once. Every link that opens while the window
 * runs is handed over once too, and the native copy is drained at each one: otherwise the
 * invite would be shown again the next time the app opens.
 *
 * A link only fills the join form; the person still presses Join and confirms the code.
 * Returns the function that stops following; failures to listen (outside the app) leave links
 * unhandled rather than breaking the window.
 */
export async function watchInvites(
  onInvite: (ticket: string) => void,
  options: WatchInvitesOptions = {},
): Promise<() => void> {
  const signal = options.signal;
  const deliver = (ticket: string | null | undefined): void => {
    if (typeof ticket === "string" && ticket !== "") {
      onInvite(ticket);
    }
  };
  const stop = await listen<string>(INVITE_EVENT, (event) => {
    // `take_invite` returns the same ticket the event carries. Discarding it here keeps the
    // next start clean; only the event is delivered, so one link never arrives twice and an
    // older drain cannot resolve after a newer link.
    void takeInvite().catch(() => {});
    deliver(event.payload);
  });
  // A window that went away while `listen` was on its way takes nothing: the cold-start copy
  // stays for the next start instead of being handed to a callback nobody reads.
  if (signal?.aborted === true) {
    stop();
    return stop;
  }
  // The copy a cold start kept, taken once now that the window is listening.
  const pending = await takeInvite().catch(() => null);
  // The window may have gone away while the copy was on its way.
  if (!signal?.aborted) {
    deliver(pending);
  }
  return stop;
}

/**
 * Opens the camera for an invite QR code, asking for it first: the plugin's scanner refuses to
 * start without the permission instead of asking. The camera shows behind the web view
 * (`windowed`), because in front it would cover the window with no way to close it. Closing the
 * scanner is a cancel (`null`); the text then goes through the native invite parser
 * (`check_invite`), so only a Scrip invite is returned and a different code is an error.
 */
async function scanInvite({ signal, onOpen }: ScanOptions): Promise<string | null> {
  let content: string;
  const close = () => void cancel().catch(() => {});
  try {
    if ((await requestPermissions()) !== "granted") {
      throw new ApiError(
        "failed",
        "Allow the camera for Scrip in your phone's settings, or enter the code instead.",
      );
    }
    if (signal.aborted) {
      return null;
    }
    onOpen();
    signal.addEventListener("abort", close, { once: true });
    const scanned = await scan({ formats: [Format.QRCode], windowed: true });
    content = scanned.content;
  } catch (error) {
    // The plugin rejects with "cancelled" when the person closes the scanner.
    if (error === "cancelled" || (error instanceof Error && error.message === "cancelled")) {
      return null;
    }
    throw toApiError(error);
  } finally {
    signal.removeEventListener("abort", close);
  }
  return call<string>("check_invite", { text: content });
}

/**
 * The app's implementation: every call is a command handled by the app's native side, which
 * talks to `scripd` on the desktop and runs the service itself on phones (`embedded`). The
 * commands are the same on both.
 */
export function createTauriApi(options: { readonly embedded?: boolean } = {}): ScripApi {
  const embedded = options.embedded === true;
  return {
    embedded,
    // The native side confirms removing or leaving in a system dialog on every platform (as it
    // does for the spool), so the window never asks a second time.
    nativeConfirm: true,
    connect: () => call<Status>("connect"),
    status: () => call<Status>("status"),
    devices: () => call<Device[]>("devices"),
    removeDevice: (nodeId) => call<void>("remove_device", { nodeId }),
    dismissRemovalConflict: () => call<void>("dismiss_removal_conflict"),
    leaveMesh: () => call<void>("leave_mesh"),
    feed: (query) => call<Item[]>("feed", { query: query ?? null, limit: null }),
    addText: (text) => call<Item>("add_text", { text }),
    addFiles: (photos) => call<Item[]>("add_files", { photos: photos === true }),
    pin: (id, pinned) => call<void>("pin", { id, pinned }),
    burn: (id) => call<void>("burn", { id }),
    pad: () => call<string>("pad"),
    setPad: (text, base) => call<void>("set_pad", { text, base: base ?? null }),
    sync: () => call<SyncReport>("sync"),
    setSpool: (url) => call<void>("set_spool", { url }),
    mobileSettings: () => call<MobileSettings>("mobile_settings"),
    setAutoCopyNewest: (on) => call<void>("set_auto_copy_newest", { on }),
    setAutoAddCopied: (on) => call<void>("set_auto_add_copied", { on }),
    saveFile: (id) => call<string | null>("save_file", { id }),
    copyText: (text) => call<void>("copy_text", { text }),
    openLink: (url) => call<void>("open_link", { url }),
    invite: (session, handlers) =>
      call<{ peerName: string }>("invite", {
        session,
        events: pairingChannel(session, handlers),
      }),
    join: (ticket, session, handlers) =>
      call<{ synced: boolean }>("join", {
        ticket,
        session,
        events: pairingChannel(session, handlers),
      }),
    answerPairing: async (session, approve) => {
      await call<boolean>("answer_pairing", { session, approve });
    },
    cancelPairing: (session) => call<void>("cancel_pairing", { session }),
    // Only a phone has a camera, and only a phone runs the UI's join form with scanning on.
    ...(embedded ? { scanInvite } : {}),
  };
}
