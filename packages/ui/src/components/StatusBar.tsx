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

/** Device name, mesh state (click to sync now), search, and the device actions. */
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
  const dot =
    status === null || !status.paired ? "bg-muted" : spoolError !== undefined ? "bg-pin" : "bg-ok";
  const pill = (
    <>
      <span
        aria-hidden="true"
        className={`size-1.5 shrink-0 rounded-full ${dot} ${syncing ? "animate-pulse" : ""}`}
      />
      <span className="truncate">{syncing ? "Syncing…" : meshLabel(status, offline)}</span>
    </>
  );
  const pillClass =
    "inline-flex min-w-0 items-center gap-1.5 rounded-full border border-line bg-slip px-2.5 py-0.5 text-[12px] text-muted";
  return (
    <header className="sticky top-[var(--safe-top)] z-30 border-b border-line bg-paper/92 backdrop-blur-md">
      <div className="mx-auto flex max-w-2xl flex-col gap-2 px-4 pt-3 pb-2.5">
        <div className="flex min-w-0 items-center gap-2.5">
          <h1 className="min-w-0 truncate font-mono text-[13px] font-semibold tracking-tight">
            {status?.deviceName || "Scrip"}
          </h1>
          {status?.paired === true ? (
            <button
              type="button"
              className={`${pillClass} cursor-pointer hover:border-muted hover:text-ink`}
              onClick={onSync}
              disabled={syncing}
              aria-label={`${meshLabel(status)}${
                spoolError === undefined ? "" : ", the spool has a problem"
              }. Sync now`}
              title={spoolError === undefined ? "Sync now" : `Spool: ${spoolError}`}
            >
              {pill}
            </button>
          ) : (
            <span className={pillClass}>{pill}</span>
          )}
        </div>
        <div className="flex items-center gap-1.5">
          <label htmlFor={searchId} className="sr-only">
            Search clips
          </label>
          <input
            id={searchId}
            type="search"
            className="field min-w-0 flex-1 py-1.5"
            placeholder="Search clips"
            value={query}
            onChange={(e) => onQuery(e.target.value)}
          />
          <button
            type="button"
            className="btn btn-quiet px-2"
            onClick={onSettings}
            disabled={status === null}
            aria-label="Settings"
            title="Settings"
          >
            <svg aria-hidden="true" viewBox="0 0 20 20" className="size-4.5" fill="none">
              <path
                d="M8.6 2.5h2.8l.4 2.1 1.5.9 2-.7 1.4 2.4-1.6 1.4v1.8l1.6 1.4-1.4 2.4-2-.7-1.5.9-.4 2.1H8.6l-.4-2.1-1.5-.9-2 .7-1.4-2.4 1.6-1.4V9.1L3.3 7.7l1.4-2.4 2 .7 1.5-.9z"
                stroke="currentColor"
                strokeWidth="1.4"
                strokeLinejoin="round"
              />
              <circle cx="10" cy="10" r="2.3" stroke="currentColor" strokeWidth="1.4" />
            </svg>
          </button>
          <button
            type="button"
            className="btn shrink-0"
            onClick={onPair}
            disabled={status === null}
          >
            + Add device
          </button>
        </div>
      </div>
    </header>
  );
}
