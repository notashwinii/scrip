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
  /**
   * A device being removed tried to remove another in the same step (it never wins; two devices
   * that removed each other are both out). Shown until dismissed.
   */
  readonly removalConflict?: boolean;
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

/** Settings kept on this device only (a phone shows them in its Settings dialog). */
export interface MobileSettings {
  /** Copy the newest text, link or image from another device when the app opens. */
  readonly autoCopyNewest: boolean;
  /** Add text or an image found on the clipboard as a clip when the app opens. */
  readonly autoAddCopied: boolean;
  /** Which phone this is, so the dialog can word its clipboard hints for it. */
  readonly platform?: "android" | "ios" | "desktop";
}

export interface PairingCode {
  readonly peerId: string;
  readonly peerName: string;
  /** Six digits, e.g. `482-193`. */
  readonly code: string;
  /**
   * The person answers in a system dialog the app shows. The window must not offer its own
   * approve button, and must not repeat the code (the dialog already shows it): only say to
   * compare the dialog with the other device.
   */
  readonly native?: boolean;
}

/** What a running invite or join tells the person. */
export interface PairingHandlers {
  /** The invite to show (as text and QR) until another device uses it. */
  readonly onTicket?: (ticket: string) => void;
  /** Ask the person to compare `code`, then call `answerPairing` (unless `code.native`). */
  readonly onConfirm: (code: PairingCode) => void;
  /** The person approved here; this device is waiting for the other device's answer. */
  readonly onWaiting?: (peerName: string) => void;
  /** The question ended before it was answered; stop showing it. */
  readonly onCancelled?: () => void;
}

/** How the window and a running scan talk to each other. */
export interface ScanOptions {
  /** Closes the scanner when it aborts. */
  readonly signal: AbortSignal;
  /**
   * The camera is about to show behind the window, which must get out of its way (and offer a
   * way to close it). Not called when the person refuses the camera.
   */
  readonly onOpen: () => void;
}

export interface ScripApi {
  /**
   * The service runs inside the app (Android) rather than as `scripd` beside it, so the window
   * must not tell the person to start a daemon.
   */
  readonly embedded?: boolean;
  /**
   * The implementation asks for a remove or leave in a system dialog (the app does this on every
   * platform), so the window must not show its own confirmation.
   */
  readonly nativeConfirm?: boolean;
  /** Makes sure the service answers (the desktop app may start `scripd`), then its status. */
  connect(): Promise<Status>;
  status(): Promise<Status>;
  devices(): Promise<Device[]>;
  /**
   * Removes another device: it stops syncing and the mesh secret rotates. It keeps the clips it
   * already has.
   */
  removeDevice(nodeId: string): Promise<void>;
  /** Dismisses the removal conflict warning (a later conflict shows again). */
  dismissRemovalConflict(): Promise<void>;
  /**
   * Leaves the mesh: another device removes this one, and every clip, file and key here is
   * deleted. The other devices keep the clips they already have.
   */
  leaveMesh(): Promise<void>;
  /** The feed, newest first, optionally searched. */
  feed(query?: string): Promise<Item[]>;
  /** A lone http(s) URL becomes a link, anything else text. */
  addText(text: string): Promise<Item>;
  /** Lets the person pick files to add; absent where that is not possible. */
  /** `photos` opens the system photo picker on phones (desktops have one picker). */
  addFiles?(photos?: boolean): Promise<Item[]>;
  pin(id: string, pinned: boolean): Promise<void>;
  burn(id: string): Promise<void>;
  pad(): Promise<string>;
  /**
   * Replaces the scratchpad with `text`. With `base` (the text the edit started from), it fails
   * with kind `conflict` and changes nothing if another device changed the scratchpad since.
   */
  setPad(text: string, base?: string): Promise<void>;
  sync(): Promise<SyncReport>;
  /** Sets the spool for every device; `null` turns it off. */
  setSpool(url: string | null): Promise<void>;
  /** Settings kept on this device alone; absent where the platform has none. */
  mobileSettings?(): Promise<MobileSettings>;
  /** Turns copy-on-open on or off on this device alone. */
  setAutoCopyNewest?(on: boolean): Promise<void>;
  /** Turns add-what-I-copied-on-open on or off on this device alone. */
  setAutoAddCopied?(on: boolean): Promise<void>;
  /** Asks where to save a file item and saves it; `null` if the person cancelled. */
  saveFile?(id: string): Promise<string | null>;
  /**
   * On a phone: opens the camera to scan an invite QR code, returning the canonical invite, or
   * `null` if the person closed the scanner. Fails when the code is not a Scrip invite, or when
   * the person did not allow the camera.
   */
  scanInvite?(options: ScanOptions): Promise<string | null>;
  copyText(text: string): Promise<void>;
  openLink(url: string): Promise<void>;
  /**
   * Pairing runs as a session the caller names (see {@link newSessionId}); answers and
   * cancellations name it too, so a late click never reaches a newer pairing. A cancel may
   * arrive before the invite or join call itself.
   */
  invite(session: string, handlers: PairingHandlers): Promise<{ peerName: string }>;
  join(ticket: string, session: string, handlers: PairingHandlers): Promise<{ synced: boolean }>;
  answerPairing(session: string, approve: boolean): Promise<void>;
  cancelPairing(session: string): Promise<void>;
}

/** A fresh pairing session id: 32 hex digits. */
export function newSessionId(): string {
  const bytes = new Uint8Array(16);
  crypto.getRandomValues(bytes);
  return Array.from(bytes, (b) => b.toString(16).padStart(2, "0")).join("");
}

export type ApiErrorKind = "unreachable" | "cancelled" | "conflict" | "failed";

export class ApiError extends Error {
  readonly kind: ApiErrorKind;

  constructor(kind: ApiErrorKind, message: string) {
    super(message);
    this.name = "ApiError";
    this.kind = kind;
  }
}

function isKind(value: unknown): value is ApiErrorKind {
  return (
    value === "unreachable" || value === "cancelled" || value === "conflict" || value === "failed"
  );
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
