import { type FocusEvent, type KeyboardEvent, useEffect, useId, useRef, useState } from "react";
import type { Device, Status } from "../api.js";
import { avatarInitials, avatarTone } from "../format.js";
import { ScripLogo } from "./Logo.js";

export interface StatusBarProps {
  readonly status: Status | null;
  readonly query: string;
  readonly syncing: boolean;
  /** scripd did not answer. */
  readonly offline?: boolean;
  /** The mesh's devices, loaded when the device menu opens. */
  readonly devices?: readonly Device[] | null;
  readonly onQuery: (query: string) => void;
  readonly onSync: () => void;
  readonly onPair: () => void;
  readonly onSettings: () => void;
  readonly onCopy: (text: string, what: string) => void;
  readonly onOpenDevices?: () => void;
}

/** What the avatar's status dot says: peers reached, alone, spool trouble, or no service. */
export type MeshState = "synced" | "solo" | "warning" | "offline" | "connecting";

export function meshState(status: Status | null, offline = false): MeshState {
  if (offline) {
    return "offline";
  }
  if (status === null) {
    return "connecting";
  }
  if (status.spoolLast?.error !== undefined) {
    return "warning";
  }
  return status.paired && status.devices > 1 ? "synced" : "solo";
}

export function meshLabel(status: Status | null, offline = false): string {
  if (offline) {
    return "Not connected";
  }
  if (status === null) {
    return "Connecting…";
  }
  if (!status.paired) {
    return "Only this device";
  }
  const others = status.devices - 1;
  return others === 1 ? "1 other device" : `${others} other devices`;
}

/** Spoken form of the status dot, e.g. `Synced with 1 other device`. */
export function meshStateLabel(state: MeshState, status: Status | null): string {
  switch (state) {
    case "offline":
      return "Not connected";
    case "connecting":
      return "Connecting…";
    case "solo":
      return "Only this device";
    case "warning": {
      const others = status === null ? 0 : Math.max(0, status.devices - 1);
      return others === 1
        ? "Spool warning, 1 other device"
        : `Spool warning, ${others} other devices`;
    }
    case "synced": {
      const others = status === null ? 0 : Math.max(0, status.devices - 1);
      return others === 1 ? "Synced with 1 other device" : `Synced with ${others} other devices`;
    }
  }
}

const MENU_ITEM = "[data-menu-item]:not([disabled])";

/** Brand, search, add-device, settings and the device menu on one compact bar. */
export function StatusBar({
  status,
  query,
  syncing,
  offline = false,
  devices = null,
  onQuery,
  onSync,
  onPair,
  onSettings,
  onCopy,
  onOpenDevices,
}: StatusBarProps) {
  const searchId = useId();
  const menuId = useId();
  const [open, setOpen] = useState(false);
  const trigger = useRef<HTMLButtonElement>(null);
  const menu = useRef<HTMLDialogElement>(null);
  const state = meshState(status, offline);
  const stateLabel = meshStateLabel(state, status);
  const name = status?.deviceName || "Scrip";
  const tone = avatarTone(name);
  const shortId = status === null ? "" : status.nodeId.slice(0, 8);

  useEffect(() => {
    if (!open) {
      return;
    }
    menu.current?.querySelector<HTMLElement>(MENU_ITEM)?.focus();
    const onPointerDown = (event: PointerEvent) => {
      const target = event.target;
      if (!(target instanceof Node)) {
        return;
      }
      if (menu.current?.contains(target) || trigger.current?.contains(target)) {
        return;
      }
      setOpen(false);
    };
    document.addEventListener("pointerdown", onPointerDown);
    return () => document.removeEventListener("pointerdown", onPointerDown);
  }, [open]);

  function closeMenu(returnFocus: boolean) {
    setOpen(false);
    if (returnFocus) {
      trigger.current?.focus();
    }
  }

  function onMenuKeyDown(event: KeyboardEvent<HTMLDialogElement>) {
    if (event.key === "Escape") {
      event.preventDefault();
      event.stopPropagation();
      closeMenu(true);
      return;
    }
    if (
      event.key !== "ArrowDown" &&
      event.key !== "ArrowUp" &&
      event.key !== "Home" &&
      event.key !== "End"
    ) {
      return;
    }
    const items = [...(menu.current?.querySelectorAll<HTMLElement>(MENU_ITEM) ?? [])];
    if (items.length === 0) {
      return;
    }
    event.preventDefault();
    const current = items.indexOf(document.activeElement as HTMLElement);
    let next = 0;
    if (event.key === "End") {
      next = items.length - 1;
    } else if (event.key === "ArrowDown") {
      next = current < 0 ? 0 : (current + 1) % items.length;
    } else if (event.key === "ArrowUp") {
      next = current <= 0 ? items.length - 1 : current - 1;
    }
    items[next]?.focus();
  }

  function onMenuBlur(event: FocusEvent<HTMLDialogElement>) {
    const next = event.relatedTarget;
    if (next instanceof Node && (menu.current?.contains(next) || trigger.current?.contains(next))) {
      return;
    }
    setOpen(false);
  }

  return (
    <header className="frosted-bar sticky top-[var(--safe-top)] z-30 border-b border-line">
      <div className="mx-auto flex max-w-[640px] flex-wrap items-center gap-x-2 gap-y-2 px-4 py-2.5 sm:flex-nowrap">
        <h1 className="order-1 min-w-0 shrink-0">
          <ScripLogo />
        </h1>

        <div className="order-3 relative w-full sm:order-2 sm:ml-auto sm:w-56">
          <svg
            aria-hidden="true"
            viewBox="0 0 16 16"
            fill="none"
            className="pointer-events-none absolute top-1/2 left-3 size-3.5 -translate-y-1/2 text-faint"
          >
            <circle cx="7" cy="7" r="4.5" stroke="currentColor" strokeWidth="1.4" />
            <path
              d="M10.5 10.5L13.5 13.5"
              stroke="currentColor"
              strokeWidth="1.4"
              strokeLinecap="round"
            />
          </svg>
          <label htmlFor={searchId} className="sr-only">
            Search clips
          </label>
          <input
            id={searchId}
            type="search"
            className="field-search w-full rounded-full border border-transparent bg-surface-subtle py-1.5 pr-3 pl-8 text-[13px] text-ink placeholder:text-faint transition-[background-color,border-color,box-shadow] duration-150 focus:border-accent focus:bg-surface focus:shadow-[0_0_0_3px_var(--link-soft)] focus:outline-none"
            placeholder="Search"
            value={query}
            onChange={(e) => onQuery(e.target.value)}
          />
        </div>

        <div className="order-2 -mr-2 flex shrink-0 items-center gap-0.5 sm:order-3 sm:mr-0">
          <button
            type="button"
            className="btn btn-quiet shrink-0 gap-1.5 px-2 sm:px-2.5"
            onClick={onPair}
            disabled={status === null}
            aria-label="Add device"
            title="Add device"
          >
            <svg aria-hidden="true" viewBox="0 0 16 16" className="size-4" fill="none">
              <path
                d="M8 3.25v9.5M3.25 8h9.5"
                stroke="currentColor"
                strokeWidth="1.6"
                strokeLinecap="round"
              />
            </svg>
            <span className="text-[12.5px]">Add device</span>
          </button>

          <button
            type="button"
            className="btn btn-quiet btn-icon shrink-0"
            onClick={onSettings}
            disabled={status === null}
            aria-label="Settings"
            title="Settings"
          >
            <svg aria-hidden="true" viewBox="0 0 20 20" className="size-4" fill="none">
              <path
                d="M8.6 2.5h2.8l.4 2.1 1.5.9 2-.7 1.4 2.4-1.6 1.4v1.8l1.6 1.4-1.4 2.4-2-.7-1.5.9-.4 2.1H8.6l-.4-2.1-1.5-.9-2 .7-1.4-2.4 1.6-1.4V9.1L3.3 7.7l1.4-2.4 2 .7 1.5-.9z"
                stroke="currentColor"
                strokeWidth="1.45"
                strokeLinejoin="round"
              />
              <circle cx="10" cy="10" r="2.3" stroke="currentColor" strokeWidth="1.45" />
            </svg>
          </button>

          <div className="relative shrink-0">
            <button
              ref={trigger}
              type="button"
              className="device-avatar"
              onClick={() => {
                if (open) {
                  closeMenu(false);
                } else {
                  setOpen(true);
                  onOpenDevices?.();
                }
              }}
              disabled={status === null}
              aria-label={`Device menu: ${name}, ${stateLabel}`}
              aria-haspopup="dialog"
              aria-expanded={open}
              aria-controls={open ? menuId : undefined}
              title="Device menu"
            >
              <span className="avatar" data-tone={tone} aria-hidden="true">
                {avatarInitials(name)}
              </span>
              <span className="status-dot" data-state={state} aria-hidden="true" />
            </button>

            {open && status !== null && (
              <dialog
                ref={menu}
                open
                id={menuId}
                aria-label="Device menu"
                className="popover"
                onKeyDown={onMenuKeyDown}
                onBlur={onMenuBlur}
              >
                <div className="flex items-center gap-3 px-2.5 pt-2 pb-3">
                  <span className="avatar avatar-lg" data-tone={tone} aria-hidden="true">
                    {avatarInitials(name)}
                  </span>
                  <div className="min-w-0">
                    <p className="truncate text-[14px] font-semibold tracking-[-0.01em] text-ink">
                      {name}
                    </p>
                    <p className="text-[12px] text-muted">This device</p>
                  </div>
                </div>

                <div className="mb-1 flex items-center gap-2 px-2.5">
                  <span className="font-mono text-[11.5px] text-muted">{shortId}</span>
                  <button
                    type="button"
                    className="btn-action"
                    data-menu-item
                    onClick={() => onCopy(status.nodeId, "Device id")}
                    aria-label="Copy device id"
                  >
                    Copy
                  </button>
                </div>

                <p className="flex items-center gap-2 px-2.5 py-1.5 text-[12px] text-muted">
                  <span className="status-dot" data-state={state} aria-hidden="true" />
                  {stateLabel}
                </p>

                {devices !== null && devices.length > 0 && (
                  <div className="mt-1 border-t border-line pt-1">
                    <p className="menu-label">Devices</p>
                    <ul aria-label="Paired devices" className="m-0 list-none p-0">
                      {devices.map((device) => (
                        <li
                          key={device.nodeId}
                          className="flex items-center gap-2.5 px-2.5 py-1.5 text-[12.5px] text-ink"
                        >
                          <span
                            className="avatar avatar-xs"
                            data-tone={avatarTone(device.name)}
                            aria-hidden="true"
                          >
                            {avatarInitials(device.name)}
                          </span>
                          <span className="min-w-0 flex-1 truncate">{device.name}</span>
                          {device.thisDevice && (
                            <span className="shrink-0 text-[11px] text-muted">This device</span>
                          )}
                        </li>
                      ))}
                    </ul>
                  </div>
                )}

                <div className="mt-1 border-t border-line pt-1">
                  <button
                    type="button"
                    className="menu-item"
                    data-menu-item
                    onClick={() => {
                      closeMenu(false);
                      onSync();
                    }}
                    disabled={syncing}
                  >
                    <svg aria-hidden="true" viewBox="0 0 16 16" className="size-4" fill="none">
                      <path
                        d="M13 8a5 5 0 1 1-1.46-3.54M13 2.75V6h-3.25"
                        stroke="currentColor"
                        strokeWidth="1.5"
                        strokeLinecap="round"
                        strokeLinejoin="round"
                      />
                    </svg>
                    {syncing ? "Syncing…" : "Sync now"}
                  </button>
                  <button
                    type="button"
                    className="menu-item"
                    data-menu-item
                    onClick={() => {
                      closeMenu(false);
                      onPair();
                    }}
                  >
                    <svg aria-hidden="true" viewBox="0 0 16 16" className="size-4" fill="none">
                      <path
                        d="M8 3.25v9.5M3.25 8h9.5"
                        stroke="currentColor"
                        strokeWidth="1.6"
                        strokeLinecap="round"
                      />
                    </svg>
                    Add device
                  </button>
                  <button
                    type="button"
                    className="menu-item"
                    data-menu-item
                    onClick={() => {
                      closeMenu(false);
                      onSettings();
                    }}
                  >
                    <svg aria-hidden="true" viewBox="0 0 20 20" className="size-4" fill="none">
                      <path
                        d="M8.6 2.5h2.8l.4 2.1 1.5.9 2-.7 1.4 2.4-1.6 1.4v1.8l1.6 1.4-1.4 2.4-2-.7-1.5.9-.4 2.1H8.6l-.4-2.1-1.5-.9-2 .7-1.4-2.4 1.6-1.4V9.1L3.3 7.7l1.4-2.4 2 .7 1.5-.9z"
                        stroke="currentColor"
                        strokeWidth="1.45"
                        strokeLinejoin="round"
                      />
                      <circle cx="10" cy="10" r="2.3" stroke="currentColor" strokeWidth="1.45" />
                    </svg>
                    Settings
                  </button>
                </div>
              </dialog>
            )}
          </div>
        </div>
      </div>
    </header>
  );
}
