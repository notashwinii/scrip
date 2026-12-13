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
  | { readonly type: "ticket"; readonly ticket: string }
  | ({ readonly type: "confirm" } & PairingCode);

export function dispatchPairing(event: PairingEvent, handlers: PairingHandlers): void {
  if (event.type === "ticket") {
    handlers.onTicket?.(event.ticket);
  } else {
    handlers.onConfirm({ peerId: event.peerId, peerName: event.peerName, code: event.code });
  }
}

async function call<T>(command: string, args?: Record<string, unknown>): Promise<T> {
  try {
    return await invoke<T>(command, args);
  } catch (error) {
    throw toApiError(error);
  }
}

function pairingChannel(handlers: PairingHandlers): Channel<PairingEvent> {
  const events = new Channel<PairingEvent>();
  events.onmessage = (event) => dispatchPairing(event, handlers);
  return events;
}

/** The desktop implementation: every call is a command handled by the app's native side. */
export function createTauriApi(): ScripApi {
  return {
    connect: () => call<Status>("connect"),
    status: () => call<Status>("status"),
    devices: () => call<Device[]>("devices"),
    feed: (query) => call<Item[]>("feed", { query: query ?? null, limit: null }),
    addText: (text) => call<Item>("add_text", { text }),
    addFiles: () => call<Item[]>("add_files"),
    pin: (id, pinned) => call<void>("pin", { id, pinned }),
    burn: (id) => call<void>("burn", { id }),
    pad: () => call<string>("pad"),
    setPad: (text) => call<void>("set_pad", { text }),
    sync: () => call<SyncReport>("sync"),
    setSpool: (url) => call<void>("set_spool", { url }),
    saveFile: (id) => call<string | null>("save_file", { id }),
    copyText: (text) => call<void>("copy_text", { text }),
    openLink: (url) => call<void>("open_link", { url }),
    invite: (handlers) =>
      call<{ peerName: string }>("invite", { events: pairingChannel(handlers) }),
    join: (ticket, handlers) =>
      call<{ synced: boolean }>("join", { ticket, events: pairingChannel(handlers) }),
    answerPairing: async (approve) => {
      await call<boolean>("answer_pairing", { approve });
    },
    cancelPairing: () => call<void>("cancel_pairing"),
  };
}
