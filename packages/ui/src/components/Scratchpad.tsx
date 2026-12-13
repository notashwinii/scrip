import { useCallback, useEffect, useId, useRef, useState } from "react";
import { toApiError } from "../api.js";

export interface ScratchpadProps {
  /** The scratchpad as the service last reported it; `null` until first loaded. */
  readonly remote: string | null;
  /**
   * Saves `text`, made from `base` (the service's text it started from). Rejects with kind
   * `conflict` when the service no longer holds `base`.
   */
  readonly onSave: (text: string, base: string) => Promise<void>;
  /** Quiet time after typing before saving. */
  readonly delayMs?: number;
  /** Where unsaved edits are kept across unmounts and reloads (session storage by default). */
  readonly draftStore?: DraftStore;
}

export interface Draft {
  readonly text: string;
  readonly base: string;
}

export interface DraftStore {
  load(): Draft | null;
  save(draft: Draft | null): void;
}

const DRAFT_KEY = "scrip.scratchpad.draft";

/** Keeps the draft in `sessionStorage`; does nothing where storage is unavailable. */
export const sessionDraftStore: DraftStore = {
  load() {
    try {
      const raw = window.sessionStorage.getItem(DRAFT_KEY);
      if (raw === null) {
        return null;
      }
      const value: unknown = JSON.parse(raw);
      if (typeof value === "object" && value !== null) {
        const { text, base } = value as Record<string, unknown>;
        if (typeof text === "string" && typeof base === "string") {
          return { text, base };
        }
      }
    } catch {
      // Unavailable or corrupt: start from the service's text.
    }
    return null;
  },
  save(draft) {
    try {
      if (draft === null) {
        window.sessionStorage.removeItem(DRAFT_KEY);
      } else {
        window.sessionStorage.setItem(DRAFT_KEY, JSON.stringify(draft));
      }
    } catch {
      // Best effort only.
    }
  },
};

type SaveState = "idle" | "saving" | "saved" | "error" | "conflict";

/**
 * The shared scratchpad. Edits save after a short pause, one save at a time, each naming the
 * text it started from. A change from another device replaces the text only while there are
 * no unsaved edits here; otherwise (or when the service refuses a save because the text moved
 * on) the edits stay and the person chooses: their version, or keep mine.
 *
 * Unsaved edits are kept in the draft store, so a window that loses scripd (which unmounts
 * this editor) or reloads keeps them and saves them once it is back.
 */
export function Scratchpad({
  remote,
  onSave,
  delayMs = 600,
  draftStore = sessionDraftStore,
}: ScratchpadProps) {
  const id = useId();
  const store = useRef(draftStore);
  const [initial] = useState(() => store.current.load());
  const [open, setOpen] = useState(true);
  const [text, setText] = useState(initial?.text ?? remote ?? "");
  /** The service's text that the edits here start from. */
  const base = useRef(initial?.base ?? remote ?? "");
  /** What is in the editor (read by callbacks without re-rendering). */
  const current = useRef(text);
  /** The newest text the service reported. */
  const latest = useRef(remote);
  const loaded = useRef(remote !== null);
  const [incoming, setIncoming] = useState<string | null>(null);
  const [state, setState] = useState<SaveState>("idle");
  const timer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const inFlight = useRef(false);
  /** A save was asked for while one was running. */
  const again = useRef(false);
  const conflicted = useRef(false);
  const save = useRef(onSave);
  save.current = onSave;
  const live = useRef(true);

  const show = useCallback((next: SaveState) => {
    if (live.current) {
      setState(next);
    }
  }, []);

  const remember = useCallback(() => {
    store.current.save(
      current.current === base.current ? null : { text: current.current, base: base.current },
    );
  }, []);

  const update = useCallback(
    (value: string) => {
      current.current = value;
      if (live.current) {
        setText(value);
      }
      remember();
    },
    [remember],
  );

  const flush = useCallback(async () => {
    if (timer.current !== null) {
      clearTimeout(timer.current);
      timer.current = null;
    }
    if (inFlight.current) {
      again.current = true;
      return;
    }
    if (conflicted.current || !loaded.current) {
      return;
    }
    const value = current.current;
    const from = base.current;
    if (value === from) {
      return;
    }
    inFlight.current = true;
    show("saving");
    try {
      await save.current(value, from);
      base.current = value;
      remember();
      if (live.current) {
        setIncoming(null);
      }
      show("saved");
    } catch (error) {
      if (toApiError(error).kind === "conflict") {
        conflicted.current = true;
        if (live.current && latest.current !== null && latest.current !== value) {
          setIncoming(latest.current);
        }
        show("conflict");
      } else {
        show("error");
      }
    } finally {
      inFlight.current = false;
    }
    // Typing went on while saving: save the newest text too.
    if (again.current) {
      again.current = false;
      if (current.current !== base.current) {
        void flush();
      }
    }
  }, [remember, show]);

  // A newer version from the service.
  useEffect(() => {
    if (remote === null) {
      return;
    }
    latest.current = remote;
    if (!loaded.current) {
      // First load: a kept draft wins and is saved now (the service refuses it as a
      // conflict if the text moved on meanwhile); otherwise show the service's text.
      loaded.current = true;
      if (initial === null) {
        base.current = remote;
        update(remote);
      } else {
        void flush();
      }
      return;
    }
    if (remote === base.current) {
      return;
    }
    if (remote === current.current) {
      // Already showing it (e.g. our own save coming back).
      base.current = remote;
      conflicted.current = false;
      remember();
      setIncoming(null);
      setState("idle");
    } else if (current.current === base.current && !inFlight.current) {
      base.current = remote;
      update(remote);
      setIncoming(null);
    } else {
      setIncoming(remote);
    }
  }, [remote, initial, update, flush, remember]);

  // A draft kept from before an unmount is saved again once mounted with a loaded scratchpad.
  useEffect(() => {
    live.current = true;
    if (loaded.current && current.current !== base.current) {
      void flush();
    }
    return () => {
      live.current = false;
      if (timer.current !== null) {
        clearTimeout(timer.current);
        timer.current = null;
        void flush();
      }
    };
  }, [flush]);

  function onChange(value: string) {
    update(value);
    if (state !== "conflict" && !inFlight.current) {
      setState("idle");
    }
    if (timer.current !== null) {
      clearTimeout(timer.current);
    }
    timer.current = setTimeout(() => {
      timer.current = null;
      void flush();
    }, delayMs);
  }

  function takeTheirs() {
    const theirs = incoming ?? latest.current;
    if (theirs === null) {
      return;
    }
    if (timer.current !== null) {
      clearTimeout(timer.current);
      timer.current = null;
    }
    conflicted.current = false;
    base.current = theirs;
    update(theirs);
    setIncoming(null);
    setState("idle");
  }

  function keepMine() {
    const theirs = incoming ?? latest.current;
    if (theirs === null) {
      return;
    }
    // Save over their version deliberately: it becomes the base.
    conflicted.current = false;
    base.current = theirs;
    remember();
    setIncoming(null);
    void flush();
  }

  const stateText =
    state === "saving"
      ? "Saving…"
      : state === "saved"
        ? "Saved"
        : state === "error"
          ? "Not saved yet. Kept locally."
          : state === "conflict"
            ? "Not saved"
            : "";

  const changedElsewhere = incoming !== null || state === "conflict";

  return (
    <section
      aria-labelledby={`${id}-title`}
      className="overflow-hidden rounded-2xl border border-line bg-surface-grouped transition-[border-color,box-shadow] duration-150 focus-within:border-accent focus-within:shadow-[0_0_0_3px_var(--link-soft)]"
    >
      <div className="flex items-center gap-2 px-4 pt-3 pb-1.5">
        <h2 id={`${id}-title`} className="m-0 text-[13px] font-semibold tracking-[-0.01em]">
          <button
            type="button"
            aria-expanded={open}
            aria-controls={`${id}-body`}
            onClick={() => setOpen(!open)}
            className="section-toggle text-muted transition-colors duration-150 hover:text-ink"
          >
            <svg
              aria-hidden="true"
              viewBox="0 0 16 16"
              fill="none"
              className={`size-3.5 text-faint transition-transform duration-150 ease-[var(--ease-out)] motion-reduce:transition-none ${
                open ? "rotate-90" : ""
              }`}
            >
              <path
                d="M6 3.75L10.25 8 6 12.25"
                stroke="currentColor"
                strokeWidth="1.5"
                strokeLinecap="round"
                strokeLinejoin="round"
              />
            </svg>
            Scratchpad
          </button>
        </h2>
        <span
          className={`ml-auto text-right text-[12px] tabular-nums ${
            state === "error" || state === "conflict" ? "text-burn" : "text-muted"
          }`}
          aria-live="polite"
        >
          {stateText}
        </span>
      </div>
      <div id={`${id}-body`} hidden={!open} className="px-4 pt-0.5 pb-3.5">
        {changedElsewhere && (
          <div className="mb-2.5 flex flex-wrap items-center gap-2 rounded-xl bg-pin-soft px-3 py-2 text-[12.5px] text-ink">
            <span className="flex-1">
              Changed on another device. Your edits are kept until you choose.
            </span>
            <span className="flex gap-1.5">
              <button
                type="button"
                className="btn"
                disabled={incoming === null && latest.current === null}
                onClick={takeTheirs}
              >
                Use theirs
              </button>
              <button type="button" className="btn" onClick={keepMine}>
                Keep mine
              </button>
            </span>
          </div>
        )}
        <label htmlFor={`${id}-text`} className="sr-only">
          Scratchpad text, shared with your devices
        </label>
        <textarea
          id={`${id}-text`}
          value={text}
          disabled={remote === null && !loaded.current && initial === null}
          placeholder={remote === null ? "Loading…" : "Notes…"}
          onChange={(e) => onChange(e.target.value)}
          onBlur={() => void flush()}
          rows={2}
          spellCheck={false}
          className="w-full min-h-[3.25rem] max-h-60 resize-none border-0 bg-transparent p-0 text-[14px] leading-[1.6] text-ink placeholder:text-faint [field-sizing:content] focus:outline-none"
        />
      </div>
    </section>
  );
}
