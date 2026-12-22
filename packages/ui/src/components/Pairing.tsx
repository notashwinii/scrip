import { useEffect, useId, useRef, useState } from "react";
import { type PairingCode, type ScripApi, newSessionId, toApiError } from "../api.js";
import { INVITE_TTL_MS, formatInviteCountdown, pairInviteLink } from "../format.js";
import { Dialog } from "./Dialog.js";
import { QrCode } from "./QrCode.js";
import { ScannerOverlay } from "./ScannerOverlay.js";

/** Which half of the two-way choice is showing: this device's invite, or joining another. */
type Segment = "show" | "join";

/** On a phone, joining starts at the camera; the form is the fallback or the scan result. */
type JoinMode = "scan" | "form";

type Step =
  | { readonly at: "inviting"; readonly ticket: string | null }
  | { readonly at: "join"; readonly error: string | null }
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
 * Adding a device as a two-way choice, like a sync screen: "Show QR" shows this device's invite
 * (text and QR); the other segment joins another device, scanning on a phone and pasting a code
 * elsewhere. Both then show the same six-digit code at the same time, and the person confirms on
 * each that they match. When the app asks in a system dialog (`native`), the window leaves the
 * code to that dialog instead of showing it a second time.
 *
 * Switching segments cancels whatever was running, so an abandoned invite or join never answers
 * for the new choice.
 */
export function PairingDialog({
  api,
  paired,
  initialTicket,
  onClose,
  onPaired,
  onCopy,
}: PairingDialogProps) {
  const inputId = useId();
  const canScan = api.embedded === true && typeof api.scanInvite === "function";
  /** The ticket the form was last filled from. */
  const shownTicket = useRef(initialTicket?.trim() ?? "");
  const fromLink = shownTicket.current !== "" && !paired;

  // An already-paired device cannot join, so the invite starts straight away.
  const [segment, setSegment] = useState<Segment>(() => (fromLink ? "join" : "show"));
  const [step, setStep] = useState<Step>(() => {
    if (fromLink) {
      return { at: "join", error: null };
    }
    return { at: "inviting", ticket: null };
  });
  const [joinMode, setJoinMode] = useState<JoinMode>(() =>
    canScan && shownTicket.current === "" ? "scan" : "form",
  );
  const [ticketInput, setTicketInput] = useState(shownTicket.current);
  const [scanning, setScanning] = useState(false);
  /** The camera is showing behind the window. */
  const [cameraOpen, setCameraOpen] = useState(false);
  const [showCode, setShowCode] = useState(false);
  const [expiresAtMs, setExpiresAtMs] = useState<number | null>(null);
  const [nowMs, setNowMs] = useState(Date.now);
  /** The running pairing session, if any. */
  const session = useRef<string | null>(null);
  /** Closes the running scan, if any. */
  const scanner = useRef<AbortController | null>(null);
  const live = useRef(true);
  /** Scans that finish after the person switched away are dropped. */
  const segmentNow = useRef<Segment>(segment);
  segmentNow.current = segment;

  useEffect(() => {
    live.current = true;
    return () => {
      live.current = false;
      scanner.current?.abort();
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

  // A newer link replaces the form while nothing is being compared: a pairing already under way
  // is never restarted or redirected by a link.
  useEffect(() => {
    const next = initialTicket?.trim() ?? "";
    if (next === "" || next === shownTicket.current || paired) {
      return;
    }
    shownTicket.current = next;
    if (
      step.at === "confirm" ||
      step.at === "waiting" ||
      step.at === "finishing" ||
      step.at === "done"
    ) {
      return;
    }
    cancelRunning();
    setTicketInput(next);
    setSegment("join");
    setJoinMode("form");
    show({ at: "join", error: null });
  }, [initialTicket, step.at, paired]);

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

  /** Stops whatever is running, so switching segments starts from a clean slate. */
  function cancelRunning() {
    scanner.current?.abort();
    const running = session.current;
    if (running !== null) {
      session.current = null;
      void api.cancelPairing(running);
    }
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
      setJoinMode("form");
      show({ at: "join", error: "Paste the invite from the other device first." });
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
        setJoinMode("form");
        show({ at: "join", error: e.message });
      }
    }
  }

  /**
   * Scans an invite on a phone. The scanner opens only when the join segment is chosen (never on
   * open), and only an invite fills the form: the native side parses the text with the same
   * parser as a `scrip://pair/...` link, so anything else is shown as an error and leaves the
   * field alone.
   */
  async function scan() {
    const scanInvite = api.scanInvite;
    if (scanInvite === undefined || scanning) {
      return;
    }
    const closing = new AbortController();
    scanner.current = closing;
    // Android's Back closes the scanner, not the app: it goes back over this history entry.
    const onBack = () => closing.abort();
    let opened = false;
    setScanning(true);
    try {
      const scanned = await scanInvite({
        signal: closing.signal,
        onOpen: () => {
          opened = true;
          window.history.pushState({ scanner: true }, "");
          window.addEventListener("popstate", onBack);
          if (live.current) {
            setCameraOpen(true);
          }
        },
      });
      if (live.current && segmentNow.current === "join" && scanned !== null) {
        setTicketInput(scanned.trim());
        setJoinMode("form");
        show({ at: "join", error: null });
      }
    } catch (error) {
      const e = toApiError(error);
      if (live.current && segmentNow.current === "join") {
        setJoinMode("form");
        show({ at: "join", error: e.message });
      }
    } finally {
      scanner.current = null;
      if (opened) {
        window.removeEventListener("popstate", onBack);
        if ((window.history.state as { scanner?: boolean } | null)?.scanner === true) {
          window.history.back();
        }
      }
      if (live.current) {
        setCameraOpen(false);
        setScanning(false);
      }
    }
  }

  const startInvite = useRef(invite);
  startInvite.current = invite;
  const startShow = useRef(!fromLink);

  // Opening the dialog shows this device's invite straight away; a link opens the join form
  // instead. StrictMode's simulated remount starts a new session because the cleanup cancels the
  // first.
  useEffect(() => {
    if (startShow.current) {
      void startInvite.current();
    }
  }, []);

  /** Switches segments, cancelling anything the other choice had running. */
  function selectSegment(next: Segment) {
    if (next === segment || !live.current) {
      return;
    }
    cancelRunning();
    setSegment(next);
    setShowCode(false);
    setExpiresAtMs(null);
    setNowMs(Date.now());
    if (next === "show") {
      void invite();
      return;
    }
    const needsScan = canScan && ticketInput.trim() === "";
    setJoinMode(needsScan ? "scan" : "form");
    show({ at: "join", error: null });
    if (needsScan) {
      void scan();
    }
  }

  function answer(approve: boolean) {
    const running = session.current;
    if (running === null) {
      return;
    }
    show({ at: "finishing" });
    void api.answerPairing(running, approve);
  }

  function close() {
    cancelRunning();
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
        : "Add device";

  const showSegments =
    !paired &&
    (step.at === "inviting" || step.at === "join" || step.at === "joining" || step.at === "failed");

  const focusKey = `${segment}:${joinMode}:${step.at}:${
    step.at === "inviting"
      ? step.ticket === null
        ? "creating"
        : inviteExpired
          ? "expired"
          : "ticket"
      : ""
  }`;

  const form = (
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
        aria-invalid={step.at === "join" && step.error !== null}
        aria-describedby={
          step.at === "join" && step.error !== null ? `${inputId}-error` : undefined
        }
        onChange={(e) => setTicketInput(e.target.value)}
      />
      {step.at === "join" && step.error !== null && (
        <p id={`${inputId}-error`} role="alert" className="text-[13px] text-ink">
          {step.error}
        </p>
      )}
      {canScan && (
        <button
          type="button"
          className="btn btn-quiet self-start text-[13px] text-ink underline decoration-line-strong underline-offset-2 hover:decoration-ink"
          onClick={() => {
            setJoinMode("scan");
            show({ at: "join", error: null });
            void scan();
          }}
        >
          Scan QR instead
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
  );

  return (
    <Dialog
      title={title}
      onClose={close}
      role={step.at === "confirm" ? "alertdialog" : "dialog"}
      focusKey={focusKey}
    >
      {showSegments && (
        <fieldset aria-label="Pairing method" className="segmented mb-4">
          <button
            type="button"
            className="segment"
            aria-pressed={segment === "show"}
            onClick={() => selectSegment("show")}
          >
            Show QR
          </button>
          <button
            type="button"
            className="segment"
            aria-pressed={segment === "join"}
            onClick={() => selectSegment("join")}
          >
            {canScan ? "Scan QR" : "Enter code"}
          </button>
        </fieldset>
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

      {cameraOpen && <ScannerOverlay onCancel={() => scanner.current?.abort()} />}

      {step.at === "join" &&
        (joinMode === "scan" && canScan ? (
          <div className="flex flex-col gap-3">
            {scanning ? (
              <p className="py-8 text-center text-[13px] text-muted" aria-busy="true">
                Opening the camera…
              </p>
            ) : (
              <button
                type="button"
                className="btn btn-primary w-full"
                data-autofocus
                onClick={() => void scan()}
              >
                Scan QR code
              </button>
            )}
            <button
              type="button"
              className="btn btn-quiet self-start text-[13px] text-ink underline decoration-line-strong underline-offset-2 hover:decoration-ink"
              onClick={() => {
                setJoinMode("form");
                show({ at: "join", error: null });
              }}
            >
              Enter code instead
            </button>
            <p className="text-[12px] text-muted">This device must have no clips yet.</p>
            <div className="flex">{cancelButton}</div>
          </div>
        ) : (
          form
        ))}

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
