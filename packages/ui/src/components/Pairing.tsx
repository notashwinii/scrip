import { useEffect, useId, useRef, useState } from "react";
import { type PairingCode, type ScripApi, newSessionId, toApiError } from "../api.js";
import { INVITE_TTL_MS, formatInviteCountdown, pairInviteLink } from "../format.js";
import { Dialog } from "./Dialog.js";
import { QrCode } from "./QrCode.js";

type Step =
  | { readonly at: "choose" }
  | { readonly at: "inviting"; readonly ticket: string | null }
  | { readonly at: "join-form"; readonly error: string | null }
  | { readonly at: "joining" }
  | { readonly at: "confirm"; readonly code: PairingCode; readonly role: "invite" | "join" }
  | { readonly at: "waiting" }
  | { readonly at: "finishing" }
  | { readonly at: "done"; readonly message: string }
  | { readonly at: "failed"; readonly message: string };

export interface PairingDialogProps {
  readonly api: ScripApi;
  /** Whether this device already belongs to a mesh (it can then only invite). */
  readonly paired: boolean;
  /**
   * An invite opened from a `scrip://pair/...` link. It pre-fills the join form; the person
   * still presses Join and confirms the six-digit code. A newer link replaces the ticket while
   * the person is still choosing or editing the form, and is ignored once a pairing is under way.
   */
  readonly initialTicket?: string | undefined;
  readonly onClose: () => void;
  /** Called after a device joined or this device joined a mesh. */
  readonly onPaired: () => void;
  readonly onCopy: (text: string, what: string) => void;
}

/**
 * Adding a device. The inviting device shows an invite (text and QR); the joining device pastes
 * it or, on a phone, scans it. Both then show the same six-digit code at the same time, and the
 * person confirms on each that they match. When the app asks in a system dialog (`native`), the
 * window leaves the code to that dialog instead of showing it a second time.
 */
export function PairingDialog({
  api,
  paired,
  initialTicket,
  onClose,
  onPaired,
  onCopy,
}: PairingDialogProps) {
  // An already-paired device cannot join, so the invite starts straight away.
  const [step, setStep] = useState<Step>(() => {
    if (paired) {
      return { at: "inviting", ticket: null };
    }
    if (initialTicket !== undefined && initialTicket.trim() !== "") {
      return { at: "join-form", error: null };
    }
    return { at: "choose" };
  });
  const [ticketInput, setTicketInput] = useState(initialTicket?.trim() ?? "");
  const [scanning, setScanning] = useState(false);
  const [showCode, setShowCode] = useState(false);
  const [expiresAtMs, setExpiresAtMs] = useState<number | null>(null);
  const [nowMs, setNowMs] = useState(Date.now);
  /** The running pairing session, if any. */
  const session = useRef<string | null>(null);
  const live = useRef(true);
  const inputId = useId();

  useEffect(() => {
    live.current = true;
    return () => {
      live.current = false;
      const running = session.current;
      if (running !== null) {
        session.current = null;
        void api.cancelPairing(running);
      }
    };
  }, [api]);

  const showInviteCountdown =
    step.at === "inviting" && step.ticket !== null && expiresAtMs !== null;
  const remainingSecs =
    expiresAtMs === null ? 600 : Math.max(0, Math.ceil((expiresAtMs - nowMs) / 1000));
  const inviteExpired = showInviteCountdown && remainingSecs <= 0;

  useEffect(() => {
    if (!showInviteCountdown || inviteExpired) {
      return;
    }
    const timer = setInterval(() => {
      if (live.current) {
        setNowMs(Date.now());
      }
    }, 1000);
    return () => clearInterval(timer);
  }, [showInviteCountdown, inviteExpired]);

  /**
   * The ticket the form was last filled from. A newer link replaces it only while nothing is
   * running: a pairing already under way is never restarted or redirected by a link.
   */
  const shownTicket = useRef(initialTicket?.trim() ?? "");
  useEffect(() => {
    const next = initialTicket?.trim() ?? "";
    if (next === "" || next === shownTicket.current) {
      return;
    }
    shownTicket.current = next;
    if (step.at === "choose" || step.at === "join-form") {
      setTicketInput(next);
      show({ at: "join-form", error: null });
    }
  }, [initialTicket, step.at]);

  function show(next: Step) {
    if (live.current) {
      setStep(next);
    }
  }

  /** Starts a session; events from any older one are ignored. */
  function start(role: "invite" | "join") {
    const id = newSessionId();
    session.current = id;
    const handlers = {
      onTicket: (ticket: string) => {
        if (session.current === id) {
          if (live.current) {
            const now = Date.now();
            setNowMs(now);
            setExpiresAtMs(now + INVITE_TTL_MS);
          }
          show({ at: "inviting", ticket });
        }
      },
      onConfirm: (code: PairingCode) => {
        if (session.current === id) {
          show({ at: "confirm", code, role });
        }
      },
      onWaiting: () => {
        if (session.current === id && live.current) {
          show({ at: "waiting" });
        }
      },
      onCancelled: () => {
        if (session.current === id && live.current) {
          show({ at: "finishing" });
        }
      },
    };
    return { id, handlers };
  }

  function finish(id: string): boolean {
    if (session.current !== id) {
      return false;
    }
    session.current = null;
    return true;
  }

  async function invite() {
    setShowCode(false);
    setExpiresAtMs(null);
    show({ at: "inviting", ticket: null });
    const { id, handlers } = start("invite");
    try {
      const { peerName } = await api.invite(id, handlers);
      if (!finish(id)) {
        return;
      }
      show({
        at: "done",
        message: `${peerName || "The other device"} joined and is syncing now.`,
      });
      onPaired();
    } catch (error) {
      const e = toApiError(error);
      if (finish(id) && e.kind !== "cancelled") {
        show({ at: "failed", message: e.message });
      }
    }
  }

  async function join() {
    const ticket = ticketInput.trim();
    if (ticket === "") {
      show({ at: "join-form", error: "Paste the invite from the other device first." });
      return;
    }
    show({ at: "joining" });
    const { id, handlers } = start("join");
    try {
      const { synced } = await api.join(ticket, id, handlers);
      if (!finish(id)) {
        return;
      }
      show({
        at: "done",
        message: synced
          ? "This device joined and is up to date."
          : "This device joined. Initial sync is finishing in the background.",
      });
      onPaired();
    } catch (error) {
      const e = toApiError(error);
      if (finish(id) && e.kind !== "cancelled") {
        show({ at: "join-form", error: e.message });
      }
    }
  }

  /**
   * Scans an invite on a phone. The scanner opens only on this tap (never on open), and only an
   * invite fills the form: the native side parses the text with the same parser as a
   * `scrip://pair/...` link, so anything else is shown as an error and leaves the field alone.
   */
  async function scan() {
    const scanInvite = api.scanInvite;
    if (scanInvite === undefined || scanning) {
      return;
    }
    setScanning(true);
    try {
      const scanned = await scanInvite();
      if (live.current && scanned !== null) {
        setTicketInput(scanned.trim());
        show({ at: "join-form", error: null });
      }
    } catch (error) {
      const e = toApiError(error);
      if (live.current) {
        show({ at: "join-form", error: e.message });
      }
    } finally {
      if (live.current) {
        setScanning(false);
      }
    }
  }

  const startInvite = useRef(invite);
  startInvite.current = invite;

  // Pairs that already exist skip the choose step: open straight into a fresh invite. Mount
  // only, so a device that becomes paired from this dialog does not start another invite;
  // StrictMode's simulated remount starts a new session because the cleanup cancels the first.
  const startedPaired = useRef(paired);
  useEffect(() => {
    if (startedPaired.current) {
      void startInvite.current();
    }
  }, []);

  function answer(approve: boolean) {
    const running = session.current;
    if (running === null) {
      return;
    }
    show({ at: "finishing" });
    void api.answerPairing(running, approve);
  }

  function close() {
    const running = session.current;
    if (running !== null) {
      session.current = null;
      void api.cancelPairing(running);
    }
    onClose();
  }

  const cancelButton = (
    <button type="button" className="btn btn-quiet ml-auto -mr-3" onClick={close}>
      Cancel
    </button>
  );

  const title =
    step.at === "confirm"
      ? "Check the code"
      : step.at === "waiting"
        ? "Waiting for the other device"
        : step.at === "join-form" || step.at === "joining"
          ? "Join another device"
          : "Add device";

  return (
    <Dialog
      title={title}
      onClose={close}
      role={step.at === "confirm" ? "alertdialog" : "dialog"}
      focusKey={
        step.at === "inviting" && step.ticket !== null
          ? inviteExpired
            ? "invite-expired"
            : "ticket"
          : step.at
      }
    >
      {step.at === "choose" && (
        <div className="flex flex-col gap-2.5">
          <button type="button" className="btn btn-primary w-full" onClick={invite} data-autofocus>
            Show an invite
          </button>
          <button
            type="button"
            className="btn w-full"
            onClick={() => show({ at: "join-form", error: null })}
          >
            Join with an invite
          </button>
          <div className="flex pt-1">{cancelButton}</div>
        </div>
      )}

      {step.at === "inviting" && (
        <div className="flex flex-col items-center gap-3">
          {step.ticket === null ? (
            <>
              <p className="py-8 text-[13px] text-muted" aria-busy="true">
                Creating an invite…
              </p>
              <div className="flex w-full">{cancelButton}</div>
            </>
          ) : inviteExpired ? (
            <div className="flex w-full flex-col gap-3">
              <p role="alert" className="text-[13px] font-medium text-ink">
                This invite expired.
              </p>
              <p className="text-[13px] text-muted">
                Create a new invite when the other device is ready.
              </p>
              <div className="flex gap-2">
                <button type="button" className="btn btn-primary" data-autofocus onClick={invite}>
                  New invite
                </button>
                {cancelButton}
              </div>
            </div>
          ) : (
            (() => {
              const countdownTone = remainingSecs < 120 ? "text-warn" : "text-muted";
              return (
                <>
                  <p className="w-full text-[13px] text-muted">
                    Scan this QR code on your other device.
                  </p>
                  <div className="rounded-2xl bg-white p-4">
                    <QrCode text={pairInviteLink(step.ticket)} label="Invite as a QR code" />
                  </div>
                  <p className={`text-[12px] tabular-nums ${countdownTone}`} aria-live="off">
                    Expires in {formatInviteCountdown(remainingSecs)} · single use
                  </p>
                  <button
                    type="button"
                    className="btn btn-quiet text-[13px] text-ink underline decoration-line-strong underline-offset-2 hover:decoration-ink"
                    onClick={() => setShowCode(!showCode)}
                  >
                    {showCode ? "Hide invite code" : "View invite code"}
                  </button>
                  {showCode && (
                    <p className="w-full rounded-xl bg-surface-subtle px-3 py-2 font-mono text-[12px] break-all select-all text-ink">
                      {step.ticket}
                    </p>
                  )}
                  <button
                    type="button"
                    className="btn btn-primary w-full"
                    data-autofocus
                    onClick={() => step.ticket !== null && onCopy(step.ticket, "Invite")}
                  >
                    Copy invite
                  </button>
                  <div className="flex w-full pt-0.5">{cancelButton}</div>
                </>
              );
            })()
          )}
        </div>
      )}

      {step.at === "join-form" && (
        <form
          className="flex flex-col gap-3"
          onSubmit={(e) => {
            e.preventDefault();
            void join();
          }}
        >
          <label htmlFor={inputId} className="text-[13px] font-medium text-ink">
            Invite from the other device
          </label>
          <textarea
            id={inputId}
            className="field font-mono text-[12px]"
            rows={3}
            value={ticketInput}
            placeholder="scrip://pair/…"
            spellCheck={false}
            data-autofocus
            aria-invalid={step.error !== null}
            aria-describedby={step.error === null ? undefined : `${inputId}-error`}
            onChange={(e) => setTicketInput(e.target.value)}
          />
          {step.error !== null && (
            <p id={`${inputId}-error`} role="alert" className="text-[13px] text-ink">
              {step.error}
            </p>
          )}
          {api.embedded === true && api.scanInvite !== undefined && (
            <button
              type="button"
              className="btn w-full"
              disabled={scanning}
              onClick={() => void scan()}
            >
              {scanning ? "Opening the camera…" : "Scan QR code"}
            </button>
          )}
          <p className="text-[12px] text-muted">This device must have no clips yet.</p>
          <div className="flex gap-2">
            <button type="submit" className="btn btn-primary">
              Join
            </button>
            <button type="button" className="btn btn-quiet ml-auto -mr-3" onClick={close}>
              Cancel
            </button>
          </div>
        </form>
      )}

      {step.at === "joining" && (
        <div className="flex flex-col gap-3">
          <p className="py-8 text-center text-[13px] text-muted" aria-busy="true">
            Reaching the inviting device…
          </p>
          <div className="flex">{cancelButton}</div>
        </div>
      )}

      {step.at === "waiting" && (
        <div className="flex flex-col gap-3">
          <p className="py-8 text-center text-[13px] text-muted" aria-busy="true">
            Waiting for the other device…
          </p>
          <div className="flex">{cancelButton}</div>
        </div>
      )}

      {step.at === "confirm" &&
        (step.code.native === true ? (
          // The system dialog already shows the code; repeating it here would put it on screen
          // twice and make a mismatch easier to miss.
          <div className="flex flex-col gap-3">
            <p className="text-[13px] text-muted">
              Compare the code in the dialog with your other device.
            </p>
            <div className="flex">{cancelButton}</div>
          </div>
        ) : (
          <div className="flex flex-col gap-3">
            <p className="text-[13px] text-muted">
              {step.role === "join"
                ? "Both devices show a code now. Continue only if the other device shows this exact code."
                : `${step.code.peerName || "A device"} wants to join. Both devices show a code; approve only if it is exactly the same.`}
            </p>
            <p className="rounded-xl bg-surface-subtle py-3 text-center font-mono text-[28px] font-semibold tracking-[0.14em] tabular-nums text-ink">
              <span aria-hidden="true">{step.code.code}</span>
              <span className="sr-only">
                Code{" "}
                {step.code.code
                  .replace(/[^0-9]/g, "")
                  .split("")
                  .join(" ")}
              </span>
            </p>
            <div className="flex flex-wrap gap-2">
              <button
                type="button"
                className="btn btn-primary"
                data-autofocus
                onClick={() => answer(true)}
              >
                {step.role === "join" ? "Codes match" : "Codes match, approve"}
              </button>
              <button type="button" className="btn ml-auto" onClick={() => answer(false)}>
                They differ
              </button>
            </div>
            <p className="text-[12px] text-muted">A mismatch means someone else used the invite.</p>
          </div>
        ))}

      {step.at === "finishing" && (
        <div className="flex flex-col gap-3">
          <p className="py-8 text-center text-[13px] text-muted" aria-busy="true">
            Finishing…
          </p>
          <div className="flex">{cancelButton}</div>
        </div>
      )}

      {step.at === "done" && (
        <div className="flex flex-col gap-3">
          <p className="text-[13px] text-ink">{step.message}</p>
          <button
            type="button"
            className="btn btn-primary self-start"
            data-autofocus
            onClick={onClose}
          >
            Done
          </button>
        </div>
      )}

      {step.at === "failed" && (
        <div className="flex flex-col gap-3">
          <p role="alert" className="text-[13px] text-ink">
            Pairing stopped: {step.message}
          </p>
          <div className="flex gap-2">
            <button type="button" className="btn btn-primary" data-autofocus onClick={invite}>
              Try again
            </button>
            <button type="button" className="btn btn-quiet ml-auto -mr-3" onClick={onClose}>
              Close
            </button>
          </div>
        </div>
      )}
    </Dialog>
  );
}
