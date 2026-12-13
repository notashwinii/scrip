import type {
  Device,
  Item,
  PairingCode,
  PairingHandlers,
  ScripApi,
  Status,
  SyncReport,
} from "@scrip/ui";
import { toApiError } from "@scrip/ui";
import { Channel, invoke } from "@tauri-apps/api/core";

/** What the native side sends while pairing (`PairingEvent` in src-tauri/src/view.rs). */
export type PairingEvent =
  | { readonly type: "started"; readonly session: string }
  | { readonly type: "ticket"; readonly ticket: string }
  | ({ readonly type: "confirm"; readonly native: boolean } & PairingCode);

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
  } else {
    handlers.onConfirm({
      peerId: event.peerId,
      peerName: event.peerName,
      code: event.code,
      native: event.native,
    });
  }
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

/** Whether the window is the Android app, where the service runs inside the app. */
export function isAndroid(userAgent: string): boolean {
  return /\bAndroid\b/.test(userAgent);
}

/**
 * The app's implementation: every call is a command handled by the app's native side, which
 * talks to `scripd` on the desktop and runs the service itself on Android (`embedded`). The
 * commands are the same on both.
 */
export function createTauriApi(options: { readonly embedded?: boolean } = {}): ScripApi {
  return {
    embedded: options.embedded === true,
    connect: () => call<Status>("connect"),
    status: () => call<Status>("status"),
    devices: () => call<Device[]>("devices"),
    feed: (query) => call<Item[]>("feed", { query: query ?? null, limit: null }),
    addText: (text) => call<Item>("add_text", { text }),
    addFiles: () => call<Item[]>("add_files"),
    pin: (id, pinned) => call<void>("pin", { id, pinned }),
    burn: (id) => call<void>("burn", { id }),
    pad: () => call<string>("pad"),
    setPad: (text, base) => call<void>("set_pad", { text, base: base ?? null }),
    sync: () => call<SyncReport>("sync"),
    setSpool: (url) => call<void>("set_spool", { url }),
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
  };
}
