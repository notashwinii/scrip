import { useEffect, useId, useState } from "react";
import { type Device, type ScripApi, type Status, toApiError } from "../api.js";
import { age } from "../format.js";
import { Dialog } from "./Dialog.js";

export interface SettingsDialogProps {
  readonly api: ScripApi;
  readonly status: Status;
  readonly nowMs: number;
  readonly onClose: () => void;
  readonly onCopy: (text: string, what: string) => void;
  readonly onChanged: (message: string) => void;
}

/** This device, the mesh's devices, and the mesh-wide spool. */
export function SettingsDialog({
  api,
  status,
  nowMs,
  onClose,
  onCopy,
  onChanged,
}: SettingsDialogProps) {
  const id = useId();
  const [url, setUrl] = useState(status.spoolUrl ?? "");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [devices, setDevices] = useState<Device[] | null>(null);
  const [devicesError, setDevicesError] = useState<string | null>(null);

  useEffect(() => {
    let live = true;
    api.devices().then(
      (list) => live && setDevices(list),
      (e: unknown) => live && setDevicesError(toApiError(e).message),
    );
    return () => {
      live = false;
    };
  }, [api]);

  async function apply(next: string | null) {
    setBusy(true);
    setError(null);
    try {
      await api.setSpool(next);
      onChanged(next === null ? "Spool turned off for every device" : "Spool set for every device");
      onClose();
    } catch (e) {
      const err = toApiError(e);
      // Declined in the confirmation: nothing changed, nothing to report.
      if (err.kind !== "cancelled") {
        setError(err.message);
      }
    } finally {
      setBusy(false);
    }
  }

  const last = status.spoolLast;

  return (
    <Dialog title="Settings" onClose={onClose}>
      <section aria-labelledby={`${id}-devices`} className="mb-5">
        <h3 id={`${id}-devices`} className="mb-2 text-[13px] font-semibold text-ink">
          Devices
        </h3>
        {devices === null && devicesError === null && (
          <p className="text-[13px] text-muted">Loading…</p>
        )}
        {devicesError !== null && (
          <p role="alert" className="text-[13px] text-burn">
            {devicesError}
          </p>
        )}
        {devices !== null && (
          <ul className="divide-y divide-line rounded-xl border border-line bg-surface-subtle/50 px-3.5">
            {devices.map((d) => (
              <li key={d.nodeId} className="flex items-baseline gap-2 py-2 text-[13px]">
                <span className="min-w-0 truncate text-ink">{d.name || "Unnamed device"}</span>
                {d.thisDevice && (
                  <span className="shrink-0 text-[12px] text-muted">this device</span>
                )}
                <span className="ml-auto shrink-0 font-mono text-[12px] tabular-nums text-muted">
                  {d.nodeId.slice(-8)}
                </span>
              </li>
            ))}
          </ul>
        )}
      </section>

      <section aria-labelledby={`${id}-id`} className="mb-5">
        <h3 id={`${id}-id`} className="mb-2 text-[13px] font-semibold text-ink">
          Device id
        </h3>
        <div className="flex items-center gap-2 rounded-xl border border-line bg-surface-subtle/50 px-3.5 py-2">
          <span className="min-w-0 flex-1 truncate font-mono text-[12px] tabular-nums text-muted">
            {status.nodeId}
          </span>
          <button
            type="button"
            className="btn-action shrink-0"
            onClick={() => onCopy(status.nodeId, "Device id")}
            aria-label="Copy device id"
          >
            Copy
          </button>
        </div>
      </section>

      <section aria-labelledby={`${id}-spool`}>
        <h3 id={`${id}-spool`} className="mb-1 text-[13px] font-semibold text-ink">
          Spool
        </h3>
        <form
          onSubmit={(e) => {
            e.preventDefault();
            void apply(url.trim() === "" ? null : url.trim());
          }}
        >
          <label htmlFor={`${id}-url`} className="sr-only">
            Spool URL
          </label>
          <p className="mb-2 text-[12px] text-muted">
            Encrypted 48h relay for offline sync across all devices.
          </p>
          <input
            id={`${id}-url`}
            className="field font-mono text-[12px]"
            type="url"
            inputMode="url"
            placeholder="https://spool.example.com"
            value={url}
            spellCheck={false}
            aria-invalid={error !== null}
            aria-describedby={error === null ? undefined : `${id}-error`}
            onChange={(e) => setUrl(e.target.value)}
          />
          {error !== null && (
            <p id={`${id}-error`} role="alert" className="mt-1.5 text-[13px] text-burn">
              {error}
            </p>
          )}
          {last !== undefined && (
            <p className="mt-1.5 text-[12px] tabular-nums text-muted">
              Last round {age(nowMs - last.atMs)} ago · sent {last.sent}, received {last.applied}
              {last.error === undefined ? "" : ` · ${last.error}`}
            </p>
          )}
          <div className="mt-3.5 flex gap-2">
            <button type="submit" className="btn btn-primary" disabled={busy}>
              Save spool
            </button>
            {status.spoolUrl !== undefined && (
              <button type="button" className="btn" disabled={busy} onClick={() => apply(null)}>
                Turn off
              </button>
            )}
            <button type="button" className="btn btn-quiet ml-auto -mr-3" onClick={onClose}>
              Close
            </button>
          </div>
        </form>
      </section>
    </Dialog>
  );
}
