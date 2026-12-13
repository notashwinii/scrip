import { useEffect, useId, useRef, useState } from "react";
import { type PairingCode, type ScripApi, toApiError } from "../api.js";
import { Dialog } from "./Dialog.js";
import { QrCode } from "./QrCode.js";

type Step =
  | { readonly at: "choose" }
  | { readonly at: "inviting"; readonly ticket: string | null }
  | { readonly at: "join-form"; readonly error: string | null }
  | { readonly at: "joining" }
  | { readonly at: "confirm"; readonly code: PairingCode; readonly role: "invite" | "join" }
  | { readonly at: "finishing" }
  | { readonly at: "done"; readonly message: string }
  | { readonly at: "failed"; readonly message: string };

export interface PairingDialogProps {
  readonly api: ScripApi;
  /** Whether this device already belongs to a mesh (it can then only invite). */
  readonly paired: boolean;
  readonly onClose: () => void;
  /** Called after a device joined or this device joined a mesh. */
  readonly onPaired: () => void;
  readonly onCopy: (text: string, what: string) => void;
}

/**
 * Adding a device. The inviting device shows an invite (text and QR); the joining device pastes
 * it. Both then show a six-digit code, and the person confirms on each that the codes match.
 */
export function PairingDialog({ api, paired, onClose, onPaired, onCopy }: PairingDialogProps) {
  const [step, setStep] = useState<Step>({ at: "choose" });
  const [ticketInput, setTicketInput] = useState("");
  const running = useRef(false);
  const live = useRef(true);
  const inputId = useId();

  useEffect(() => {
    live.current = true;
    return () => {
      live.current = false;
      if (running.current) {
        running.current = false;
        void api.cancelPairing();
      }
    };
  }, [api]);

  function show(next: Step) {
    if (live.current) {
      setStep(next);
    }
  }

  const handlers = (role: "invite" | "join") => ({
    onTicket: (ticket: string) => show({ at: "inviting", ticket }),
    onConfirm: (code: PairingCode) => show({ at: "confirm", code, role }),
  });

  async function invite() {
    show({ at: "inviting", ticket: null });
    running.current = true;
    try {
      const { peerName } = await api.invite(handlers("invite"));
      show({
        at: "done",
        message: `${peerName || "The other device"} joined. It is syncing your clips now.`,
      });
      onPaired();
    } catch (error) {
      const e = toApiError(error);
      if (e.kind !== "cancelled") {
        show({ at: "failed", message: e.message });
      }
    } finally {
      running.current = false;
    }
  }

  async function join() {
    const ticket = ticketInput.trim();
    if (ticket === "") {
      show({ at: "join-form", error: "Paste the invite from the other device first." });
      return;
    }
    show({ at: "joining" });
    running.current = true;
    try {
      const { synced } = await api.join(ticket, handlers("join"));
      show({
        at: "done",
        message: synced
          ? "This device joined and is up to date."
          : "This device joined. The first sync is still finishing in the background.",
      });
      onPaired();
    } catch (error) {
      const e = toApiError(error);
      if (e.kind !== "cancelled") {
        show({ at: "join-form", error: e.message });
      }
    } finally {
      running.current = false;
    }
  }

  function answer(approve: boolean) {
    show({ at: "finishing" });
    void api.answerPairing(approve);
  }

  function close() {
    if (running.current) {
      running.current = false;
      void api.cancelPairing();
    }
    onClose();
  }

  const title =
    step.at === "confirm"
      ? "Check the code"
      : step.at === "join-form" || step.at === "joining"
        ? "Join another device"
        : "Add a device";

  return (
    <Dialog
      title={title}
      onClose={close}
      role={step.at === "confirm" ? "alertdialog" : "dialog"}
      focusKey={step.at === "inviting" && step.ticket !== null ? "ticket" : step.at}
    >
      {step.at === "choose" && (
        <div className="flex flex-col gap-3">
          <p className="text-muted">
            Show an invite here and open it on the new device, or paste an invite this device
            received.
          </p>
          <button
            type="button"
            className="btn btn-primary justify-center"
            onClick={invite}
            data-autofocus
          >
            Show an invite
          </button>
          {paired ? (
            <p className="text-[12.5px] text-muted">
              This device is already in a mesh, so it can only invite others.
            </p>
          ) : (
            <button
              type="button"
              className="btn justify-center"
              onClick={() => show({ at: "join-form", error: null })}
            >
              Join with an invite
            </button>
          )}
        </div>
      )}

      {step.at === "inviting" && (
        <div className="flex flex-col items-center gap-3">
          {step.ticket === null ? (
            <p className="py-8 text-muted" aria-busy="true">
              Creating an invite…
            </p>
          ) : (
            <>
              <p className="self-start text-muted">
                On the other device, scan this code or paste the invite. It works once, for 10
                minutes, while this window stays open.
              </p>
              <QrCode text={step.ticket} label="Invite as a QR code" />
              <p className="w-full rounded-md bg-paper px-2.5 py-2 font-mono text-[11.5px] break-all select-all">
                {step.ticket}
              </p>
              <div className="flex w-full gap-2">
                <button
                  type="button"
                  className="btn btn-primary"
                  data-autofocus
                  onClick={() => step.ticket !== null && onCopy(step.ticket, "Invite")}
                >
                  Copy invite
                </button>
                <button type="button" className="btn btn-quiet ml-auto" onClick={close}>
                  Cancel
                </button>
              </div>
              <p className="self-start text-[12.5px] text-muted" aria-live="polite">
                Waiting for a device to use it…
              </p>
            </>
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
          <label htmlFor={inputId} className="font-medium">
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
            <p id={`${inputId}-error`} role="alert" className="text-[13px] text-burn">
              {step.error}
            </p>
          )}
          <p className="text-[12.5px] text-muted">
            Only a device with no clips or notes yet can join a mesh.
          </p>
          <div className="flex gap-2">
            <button type="submit" className="btn btn-primary">
              Join
            </button>
            <button type="button" className="btn btn-quiet ml-auto" onClick={close}>
              Cancel
            </button>
          </div>
        </form>
      )}

      {step.at === "joining" && (
        <p className="py-8 text-center text-muted" aria-busy="true">
          Reaching the inviting device…
        </p>
      )}

      {step.at === "confirm" && (
        <div className="flex flex-col gap-3">
          <p>
            {step.role === "join"
              ? "The inviting device will show a code too. Continue only if it shows exactly this one."
              : `${step.code.peerName || "A device"} wants to join. Approve only if it shows exactly this code.`}
          </p>
          <p
            className="py-2 text-center font-mono text-[34px] font-semibold tracking-[0.12em]"
            aria-label={`Code ${step.code.code.split("").join(" ")}`}
          >
            {step.code.code}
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
          <p className="text-[12.5px] text-muted">
            A different code means someone else is using the invite. Choose “They differ” and nobody
            is added.
          </p>
        </div>
      )}

      {step.at === "finishing" && (
        <p className="py-8 text-center text-muted" aria-busy="true">
          Finishing…
        </p>
      )}

      {step.at === "done" && (
        <div className="flex flex-col gap-3">
          <p>{step.message}</p>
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
          <p role="alert" className="text-burn">
            Pairing stopped: {step.message}
          </p>
          <div className="flex gap-2">
            <button type="button" className="btn btn-primary" data-autofocus onClick={invite}>
              Try again
            </button>
            <button type="button" className="btn btn-quiet ml-auto" onClick={onClose}>
              Close
            </button>
          </div>
        </div>
      )}
    </Dialog>
  );
}
