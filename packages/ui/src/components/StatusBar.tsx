import { useId } from "react";
import type { Status } from "../api.js";

export interface StatusBarProps {
  readonly status: Status | null;
  readonly query: string;
  readonly syncing: boolean;
  /** scripd did not answer. */
  readonly offline?: boolean;
  readonly onQuery: (query: string) => void;
  readonly onSync: () => void;
  readonly onPair: () => void;
  readonly onSettings: () => void;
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

/** Device name, real-state sync indicator, search, and device actions on one compact bar. */
export function StatusBar({
  status,
  query,
  syncing,
  offline = false,
  onQuery,
  onSync,
  onPair,
  onSettings,
}: StatusBarProps) {
  const searchId = useId();
  const spoolError = status?.spoolLast?.error;
  const others = status === null ? 0 : Math.max(0, status.devices - 1);
  const dotColor = spoolError !== undefined ? "bg-pin" : "bg-ok";

  return (
    <header className="frosted-bar sticky top-[var(--safe-top)] z-30 border-b border-line">
      <div className="mx-auto flex max-w-[640px] flex-wrap items-center gap-x-2 gap-y-2 px-4 py-2.5 sm:flex-nowrap">
        <div className="order-1 flex min-w-0 flex-1 items-center gap-2">
          <h1 className="min-w-0 truncate text-[15px] font-semibold tracking-[-0.02em] text-ink">
            {status?.deviceName || "Scrip"}
          </h1>
          {offline ? (
            <span className="inline-flex shrink-0 items-center gap-1.5 text-[12px] text-muted">
              <span aria-hidden="true" className="size-1.5 rounded-full bg-burn" />
              Not connected
            </span>
          ) : status === null ? (
            <span className="shrink-0 text-[12px] text-muted">Connecting…</span>
          ) : status.paired ? (
            <button
              type="button"
              className="btn-action shrink-0 gap-1.5 rounded-full bg-surface-subtle px-2.5 py-1 tabular-nums hover:text-ink"
              onClick={onSync}
              disabled={syncing}
              aria-label={`${meshLabel(status)}${
                spoolError === undefined ? "" : ", the spool has a problem"
              }. Sync now`}
              title={spoolError === undefined ? "Sync now" : `Spool: ${spoolError}`}
            >
              <span
                aria-hidden="true"
                className={`size-1.5 shrink-0 rounded-full ${dotColor} ${syncing ? "animate-pulse" : ""}`}
              />
              {syncing ? (
                <span>Syncing…</span>
              ) : (
                <>
                  <span className="hidden sm:inline">
                    {others === 1 ? "1 other" : `${others} others`}
                  </span>
                  <span className="sm:hidden" aria-hidden="true">
                    {spoolError === undefined ? others : `${others}!`}
                  </span>
                </>
              )}
            </button>
          ) : (
            <span className="shrink-0 text-[12px] text-muted">{meshLabel(status)}</span>
          )}
        </div>

        <div className="order-3 relative w-full sm:order-2 sm:w-56">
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

        <div className="order-2 -mr-2 flex shrink-0 items-center gap-1 sm:order-3">
          <button
            type="button"
            className="btn btn-quiet btn-icon shrink-0"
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
        </div>
      </div>
    </header>
  );
}
