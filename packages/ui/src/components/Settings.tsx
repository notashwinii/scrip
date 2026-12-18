import { useEffect, useId, useRef, useState } from "react";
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
  /** Re-opens the short first-run tour. */
  readonly onShowWalkthrough: () => void;
  /** The tour asked for the phone clipboard toggles: scroll to them and focus the first. */
  readonly focusPhone?: boolean | undefined;
}

/** This device, the mesh's devices, and the mesh-wide spool. */
export function SettingsDialog({
  api,
  status,
  nowMs,
  onClose,
  onCopy,
  onChanged,
  onShowWalkthrough,
  focusPhone = false,
}: SettingsDialogProps) {
  const id = useId();
  const phone = useRef<HTMLElement>(null);
  const phoneToggle = useRef<HTMLInputElement>(null);
  const phoneFocused = useRef(false);
  const [url, setUrl] = useState(status.spoolUrl ?? "");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [devices, setDevices] = useState<Device[] | null>(null);
  const [devicesError, setDevicesError] = useState<string | null>(null);
  const [autoCopy, setAutoCopy] = useState<boolean | null>(null);
  const [autoAdd, setAutoAdd] = useState<boolean | null>(null);
  const [platform, setPlatform] = useState<"android" | "ios" | "desktop" | null>(null);
  const [settingsBusy, setSettingsBusy] = useState(false);
  const [settingsError, setSettingsError] = useState<string | null>(null);
  const [confirmRemove, setConfirmRemove] = useState<Device | null>(null);
  const [confirmLeave, setConfirmLeave] = useState(false);
  const [deviceBusy, setDeviceBusy] = useState(false);
  const [deviceError, setDeviceError] = useState<string | null>(null);
  const [conflictDismissed, setConflictDismissed] = useState(false);
  const mobile =
    api.embedded === true &&
    typeof api.mobileSettings === "function" &&
    typeof api.setAutoCopyNewest === "function" &&
    typeof api.setAutoAddCopied === "function";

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

  useEffect(() => {
    if (!mobile) {
      return;
    }
    let live = true;
    api.mobileSettings?.().then(
      (settings) => {
        if (live) {
          setAutoCopy(settings.autoCopyNewest);
          setAutoAdd(settings.autoAddCopied);
          setPlatform(settings.platform ?? null);
        }
      },
      (e: unknown) => live && setSettingsError(toApiError(e).message),
    );
    return () => {
      live = false;
    };
  }, [api, mobile]);

  useEffect(() => {
    if (!mobile || !focusPhone) {
      return;
    }
    const section = phone.current;
    if (section !== null && typeof section.scrollIntoView === "function") {
      section.scrollIntoView({ block: "center" });
    }
  }, [mobile, focusPhone]);

  useEffect(() => {
    if (!mobile || !focusPhone || phoneFocused.current || autoCopy === null) {
      return;
    }
    phoneFocused.current = true;
    phoneToggle.current?.focus({ preventScroll: true });
  }, [mobile, focusPhone, autoCopy]);

  async function setCopyOnOpen(on: boolean) {
    if (api.setAutoCopyNewest === undefined) {
      return;
    }
    setSettingsBusy(true);
    setSettingsError(null);
    try {
      await api.setAutoCopyNewest(on);
      setAutoCopy(on);
    } catch (e) {
      setSettingsError(toApiError(e).message);
    } finally {
      setSettingsBusy(false);
    }
  }

  async function setAddOnOpen(on: boolean) {
    if (api.setAutoAddCopied === undefined) {
      return;
    }
    setSettingsBusy(true);
    setSettingsError(null);
    try {
      await api.setAutoAddCopied(on);
      setAutoAdd(on);
    } catch (e) {
      setSettingsError(toApiError(e).message);
    } finally {
      setSettingsBusy(false);
    }
  }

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

  async function removeDevice(device: Device) {
    setDeviceBusy(true);
    setDeviceError(null);
    try {
      await api.removeDevice(device.nodeId);
      setDevices(await api.devices());
      setConfirmRemove(null);
      onChanged(`${device.name || "The device"} was removed. It keeps the clips it already has.`);
    } catch (e) {
      const err = toApiError(e);
      setConfirmRemove(null);
      // Declined in the native confirmation: nothing changed, nothing to report.
      if (err.kind !== "cancelled") {
        setDeviceError(err.message);
      }
    } finally {
      setDeviceBusy(false);
    }
  }

  async function leaveMesh() {
    setDeviceBusy(true);
    setDeviceError(null);
    try {
      await api.leaveMesh();
      setConfirmLeave(false);
      onChanged("Left the mesh. This device is now unpaired.");
      onClose();
    } catch (e) {
      const err = toApiError(e);
      setConfirmLeave(false);
      if (err.kind !== "cancelled") {
        setDeviceError(err.message);
      }
    } finally {
      setDeviceBusy(false);
    }
  }

  async function dismissConflict() {
    setDeviceError(null);
    try {
      await api.dismissRemovalConflict();
      setConflictDismissed(true);
    } catch (e) {
      setDeviceError(toApiError(e).message);
    }
  }

  /** A remove the native side will confirm itself is sent straight through. */
  function askRemove(device: Device) {
    if (api.nativeConfirm === true) {
      void removeDevice(device);
    } else {
      setConfirmRemove(device);
    }
  }

  function askLeave() {
    if (api.nativeConfirm === true) {
      void leaveMesh();
    } else {
      setConfirmLeave(true);
    }
  }

  const last = status.spoolLast;

  return (
    <>
      <Dialog title="Settings" onClose={onClose}>
        <section aria-labelledby={`${id}-devices`} className="mb-5">
          <h3 id={`${id}-devices`} className="mb-2 text-[13px] font-semibold text-ink">
            Devices
          </h3>
          {devices === null && devicesError === null && (
            <p className="text-[13px] text-muted">Loading…</p>
          )}
          {devicesError !== null && (
            <p role="alert" className="text-[13px] text-ink">
              {devicesError}
            </p>
          )}
          {devices !== null && (
            <ul className="m-0 list-none rounded-xl bg-surface-subtle px-3.5 py-1">
              {devices.map((d) => (
                <li key={d.nodeId} className="flex items-baseline gap-2 py-2 text-[13px]">
                  <span className="min-w-0 truncate text-ink">{d.name || "Unnamed device"}</span>
                  {d.thisDevice && (
                    <span className="shrink-0 text-[12px] text-muted">this device</span>
                  )}
                  <span className="ml-auto flex shrink-0 items-baseline gap-2">
                    {!d.thisDevice && (
                      <button
                        type="button"
                        className="btn-action"
                        disabled={deviceBusy}
                        aria-label={`Remove ${d.name || "device"}`}
                        onClick={() => askRemove(d)}
                      >
                        Remove
                      </button>
                    )}
                    <span className="font-mono text-[12px] tabular-nums text-muted">
                      {d.nodeId.slice(-8)}
                    </span>
                  </span>
                </li>
              ))}
            </ul>
          )}
          {devices?.some((d) => d.thisDevice) === true && status.paired && (
            <div className="mt-3 flex items-center gap-2">
              <button
                type="button"
                className="btn btn-danger"
                disabled={deviceBusy}
                onClick={askLeave}
              >
                Leave this mesh
              </button>
              <span className="text-[12px] text-muted">
                Deletes this device's clips, files and keys.
              </span>
            </div>
          )}
          {deviceError !== null && (
            <p role="alert" className="mt-2 text-[13px] text-ink">
              {deviceError}
            </p>
          )}
          {status.removalConflict === true && !conflictDismissed && (
            <div role="alert" className="mt-2 flex items-baseline gap-2 text-[12px] text-muted">
              <p className="m-0 min-w-0 flex-1">
                A device being removed tried to remove another at the same time. It was ignored, or
                both were removed if they removed each other.
              </p>
              <button
                type="button"
                className="btn-action shrink-0"
                onClick={() => void dismissConflict()}
              >
                Dismiss
              </button>
            </div>
          )}
        </section>

        <section aria-labelledby={`${id}-id`} className="mb-5">
          <h3 id={`${id}-id`} className="mb-2 text-[13px] font-semibold text-ink">
            Device id
          </h3>
          <div className="flex items-center gap-2 rounded-xl bg-surface-subtle px-3.5 py-2">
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

        {mobile && (
          <section ref={phone} aria-labelledby={`${id}-phone`} className="mb-5">
            <h3 id={`${id}-phone`} className="mb-2 text-[13px] font-semibold text-ink">
              On this phone
            </h3>
            <label
              htmlFor={`${id}-auto-copy`}
              className="flex items-center justify-between gap-3 rounded-xl bg-surface-subtle px-3.5 py-2.5 text-[13px] text-ink"
            >
              <span>Copy the newest clip when I open Scrip</span>
              <input
                id={`${id}-auto-copy`}
                ref={phoneToggle}
                type="checkbox"
                className="size-4 shrink-0 accent-[var(--accent)]"
                checked={autoCopy === true}
                disabled={autoCopy === null || settingsBusy}
                onChange={(e) => void setCopyOnOpen(e.target.checked)}
              />
            </label>
            <p className="mt-1.5 text-[12px] text-muted">
              Text, links and images from your other devices. Other files are never copied.
            </p>
            <label
              htmlFor={`${id}-auto-add`}
              className="mt-2 flex items-center justify-between gap-3 rounded-xl bg-surface-subtle px-3.5 py-2.5 text-[13px] text-ink"
            >
              <span>Add what I copied when I open Scrip</span>
              <input
                id={`${id}-auto-add`}
                type="checkbox"
                className="size-4 shrink-0 accent-[var(--accent)]"
                checked={autoAdd === true}
                disabled={autoAdd === null || settingsBusy}
                onChange={(e) => void setAddOnOpen(e.target.checked)}
              />
            </label>
            <p className="mt-1.5 text-[12px] text-muted">
              Phones only let apps read the clipboard while they are open.
              {platform === "ios"
                ? " On iPhone, allow pasting in Settings › Scrip to skip the prompt."
                : ""}
            </p>
            <p className="mt-1.5 text-[12px] text-muted">
              Scrip adds text you copied in any app — including passwords — to your feed, so it
              reaches your other devices.
              {platform === "android" ? " Copies other apps mark as sensitive are skipped." : ""}
            </p>
            {settingsError !== null && (
              <p role="alert" className="mt-1.5 text-[13px] text-ink">
                {settingsError}
              </p>
            )}
          </section>
        )}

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
              <p id={`${id}-error`} role="alert" className="mt-1.5 text-[13px] text-ink">
                {error}
              </p>
            )}
            {last !== undefined && (
              <p className="mt-1.5 text-[12px] tabular-nums text-muted">
                Last round {lastRoundAge(nowMs - last.atMs)} · sent {last.sent}, received{" "}
                {last.applied}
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

        <button type="button" className="btn btn-quiet mt-4 -ml-3" onClick={onShowWalkthrough}>
          Show walkthrough
        </button>
      </Dialog>

      {confirmRemove !== null && (
        <Dialog title="Remove device?" role="alertdialog" onClose={() => setConfirmRemove(null)}>
          <p className="mb-4 text-[14px] break-words text-ink">
            {confirmRemove.name || "This device"} ({confirmRemove.nodeId.slice(-8)}) will stop
            syncing. It keeps the clips it already has.
          </p>
          <div className="flex justify-end gap-2">
            <button
              type="button"
              className="btn btn-danger"
              disabled={deviceBusy}
              onClick={() => void removeDevice(confirmRemove)}
            >
              Remove
            </button>
            <button type="button" className="btn" onClick={() => setConfirmRemove(null)}>
              Cancel
            </button>
          </div>
        </Dialog>
      )}

      {confirmLeave && (
        <Dialog title="Leave this mesh?" role="alertdialog" onClose={() => setConfirmLeave(false)}>
          <p className="mb-4 text-[14px] text-ink">
            This removes this device from the mesh and deletes every clip, file and key on it
            (overwriting the files where the filesystem allows). Your other devices keep the clips
            they already have. This cannot be undone.
          </p>
          <div className="flex justify-end gap-2">
            <button
              type="button"
              className="btn btn-danger"
              disabled={deviceBusy}
              onClick={() => void leaveMesh()}
            >
              Leave this mesh
            </button>
            <button type="button" className="btn" onClick={() => setConfirmLeave(false)}>
              Cancel
            </button>
          </div>
        </Dialog>
      )}
    </>
  );
}

/** "just now", or "5m ago": `age` says "now" for the first minute, which reads badly with "ago". */
export function lastRoundAge(ms: number): string {
  const short = age(ms);
  return short === "now" ? "just now" : `${short} ago`;
}
