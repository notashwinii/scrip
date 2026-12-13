import { useEffect, useId, useState } from "react";
import { type Device, type ScripApi, type Status, toApiError } from "../api.js";
import { age } from "../format.js";
import { Dialog } from "./Dialog.js";

export interface SettingsDialogProps {
  readonly api: ScripApi;
  readonly status: Status;
  readonly nowMs: number;
  readonly onClose: () => void;
  readonly onChanged: (message: string) => void;
}

/** This device, the mesh's devices, and the mesh-wide spool. */
export function SettingsDialog({ api, status, nowMs, onClose, onChanged }: SettingsDialogProps) {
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
      const error = toApiError(e);
      // Declined in the confirmation: nothing changed, nothing to report.
      if (error.kind !== "cancelled") {
        setError(error.message);
      }
    } finally {
      setBusy(false);
    }
  }

  const last = status.spoolLast;

  return (
    <Dialog title="Settings" onClose={onClose}>
      <section aria-labelledby={`${id}-devices`} className="mb-5">
        <h3 id={`${id}-devices`} className="mb-1.5 text-[13px] font-semibold">
          Devices
        </h3>
        {devices === null && devicesError === null && <p className="text-muted">Loading…</p>}
        {devicesError !== null && (
          <p role="alert" className="text-burn">
            {devicesError}
          </p>
        )}
        {devices !== null && (
          <ul className="flex flex-col gap-1">
            {devices.map((d) => (
              <li key={d.nodeId} className="flex items-baseline gap-2">
                <span className="min-w-0 truncate">{d.name || "Unnamed device"}</span>
                {d.thisDevice && <span className="text-[12px] text-muted">this device</span>}
                <span className="ml-auto font-mono text-[11.5px] text-muted">
                  {d.nodeId.slice(-8)}
                </span>
              </li>
            ))}
          </ul>
        )}
      </section>

      <form
        aria-labelledby={`${id}-spool`}
        onSubmit={(e) => {
          e.preventDefault();
          void apply(url.trim() === "" ? null : url.trim());
        }}
      >
        <h3 id={`${id}-spool`} className="mb-1 text-[13px] font-semibold">
          Spool
        </h3>
        <p className="mb-2 text-[12.5px] text-muted">
          A spool holds encrypted changes for up to 48 hours, so a device that is offline gets them
          later. It applies to every device in the mesh.
        </p>
        <label htmlFor={`${id}-url`} className="sr-only">
          Spool URL
        </label>
        <input
          id={`${id}-url`}
          className="field font-mono text-[12.5px]"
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
          <p className="mt-1.5 text-[12px] text-muted">
            Last round {age(nowMs - last.atMs)} ago: sent {last.sent}, received {last.applied}
            {last.error === undefined ? "" : `. Problem: ${last.error}`}
          </p>
        )}
        <div className="mt-3 flex gap-2">
          <button type="submit" className="btn btn-primary" disabled={busy}>
            Save spool
          </button>
          {status.spoolUrl !== undefined && (
            <button type="button" className="btn" disabled={busy} onClick={() => apply(null)}>
              Turn off
            </button>
          )}
          <button type="button" className="btn btn-quiet ml-auto" onClick={onClose}>
            Close
          </button>
        </div>
      </form>
    </Dialog>
  );
}
