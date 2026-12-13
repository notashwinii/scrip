/**
 * The contract between the shared UI and whatever runs it. The desktop app implements it over
 * Tauri commands (talking to the local `scripd`); a mobile build or the browser guest can supply
 * their own. Every string here may come from another device: render it as text, never as markup.
 */

export type ItemKind = "text" | "link" | "file";

export interface LinkInfo {
  /** The URL with tracking parameters removed: what Open and Copy use. */
  readonly url: string;
  /** The URL exactly as it was added. */
  readonly rawUrl: string;
  readonly domain: string;
  readonly title?: string;
}

export interface FileInfo {
  readonly name: string;
  readonly size: number;
  readonly mime?: string;
  /** The bytes are on this device (else saving downloads them first). */
  readonly downloaded: boolean;
}

export interface Item {
  readonly id: string;
  readonly kind: ItemKind;
  readonly createdAtMs: number;
  readonly expiresAtMs: number;
  /** Name of the device that added it. */
  readonly author: string;
  readonly pinned: boolean;
  /** The content has not reached this device yet. */
  readonly pending: boolean;
  readonly text?: string;
  readonly link?: LinkInfo;
  readonly file?: FileInfo;
}

export interface SpoolInfo {
  readonly atMs: number;
  readonly sent: number;
  readonly applied: number;
  readonly error?: string;
}

export interface Status {
  readonly nodeId: string;
  readonly deviceName: string;
  readonly paired: boolean;
  /** Devices in the mesh, this one included. */
  readonly devices: number;
  readonly items: number;
  readonly spoolUrl?: string;
  readonly spoolLast?: SpoolInfo;
}

export interface Device {
  readonly nodeId: string;
  readonly name: string;
  readonly thisDevice: boolean;
}

export interface PeerSync {
  readonly nodeId: string;
  readonly name: string;
  readonly reached: boolean;
  readonly error?: string;
}

export interface SyncReport {
  readonly peers: readonly PeerSync[];
  readonly spool?: SpoolInfo;
}

export interface PairingCode {
  readonly peerId: string;
  readonly peerName: string;
  /** Six digits, e.g. `482-193`. */
  readonly code: string;
}

/** What a running invite or join tells the person. */
export interface PairingHandlers {
  /** The invite to show (as text and QR) until another device uses it. */
  readonly onTicket?: (ticket: string) => void;
  /** Ask the person to compare `code`, then call `answerPairing`. */
  readonly onConfirm: (code: PairingCode) => void;
}

export interface ScripApi {
  /** Makes sure the service answers (the desktop app may start `scripd`), then its status. */
  connect(): Promise<Status>;
  status(): Promise<Status>;
  devices(): Promise<Device[]>;
  /** The feed, newest first, optionally searched. */
  feed(query?: string): Promise<Item[]>;
  /** A lone http(s) URL becomes a link, anything else text. */
  addText(text: string): Promise<Item>;
  /** Lets the person pick files to add; absent where that is not possible. */
  addFiles?(): Promise<Item[]>;
  pin(id: string, pinned: boolean): Promise<void>;
  burn(id: string): Promise<void>;
  pad(): Promise<string>;
  setPad(text: string): Promise<void>;
  sync(): Promise<SyncReport>;
  /** Sets the spool for every device; `null` turns it off. */
  setSpool(url: string | null): Promise<void>;
  /** Asks where to save a file item and saves it; `null` if the person cancelled. */
  saveFile?(id: string): Promise<string | null>;
  copyText(text: string): Promise<void>;
  openLink(url: string): Promise<void>;
  invite(handlers: PairingHandlers): Promise<{ peerName: string }>;
  join(ticket: string, handlers: PairingHandlers): Promise<{ synced: boolean }>;
  answerPairing(approve: boolean): Promise<void>;
  cancelPairing(): Promise<void>;
}

export type ApiErrorKind = "unreachable" | "cancelled" | "failed";

export class ApiError extends Error {
  readonly kind: ApiErrorKind;

  constructor(kind: ApiErrorKind, message: string) {
    super(message);
    this.name = "ApiError";
    this.kind = kind;
  }
}

function isKind(value: unknown): value is ApiErrorKind {
  return value === "unreachable" || value === "cancelled" || value === "failed";
}

/** Normalises whatever an implementation threw (an `{kind, message}` object, an Error, text). */
export function toApiError(error: unknown): ApiError {
  if (error instanceof ApiError) {
    return error;
  }
  if (typeof error === "object" && error !== null) {
    const record = error as Record<string, unknown>;
    const message = typeof record.message === "string" ? record.message : "Something went wrong";
    return new ApiError(isKind(record.kind) ? record.kind : "failed", message);
  }
  if (typeof error === "string" && error.length > 0) {
    return new ApiError("failed", error);
  }
  return new ApiError("failed", "Something went wrong");
}
