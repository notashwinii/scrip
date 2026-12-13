import { useCallback, useEffect, useId, useRef, useState } from "react";

export interface ScratchpadProps {
  /** The scratchpad as the service last reported it; `null` until first loaded. */
  readonly remote: string | null;
  readonly onSave: (text: string) => Promise<void>;
  /** Quiet time after typing before saving. */
  readonly delayMs?: number;
}

type SaveState = "idle" | "saving" | "saved" | "error";

/**
 * The shared scratchpad. Edits save after a short pause. A change from another device replaces
 * the text only while there are no unsaved edits here; otherwise the edits stay and the person
 * can switch to the other device's version.
 */
export function Scratchpad({ remote, onSave, delayMs = 600 }: ScratchpadProps) {
  const id = useId();
  const [open, setOpen] = useState(true);
  const [text, setText] = useState(remote ?? "");
  /** What the service holds, as far as this editor knows: the text edits started from. */
  const base = useRef(remote ?? "");
  const current = useRef(text);
  const [incoming, setIncoming] = useState<string | null>(null);
  const [state, setState] = useState<SaveState>("idle");
  const timer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const save = useRef(onSave);
  save.current = onSave;
  const loaded = useRef(remote !== null);

  const update = useCallback((value: string) => {
    current.current = value;
    setText(value);
  }, []);

  // A newer version from the service.
  useEffect(() => {
    if (remote === null) {
      return;
    }
    if (!loaded.current) {
      loaded.current = true;
      base.current = remote;
      update(remote);
      return;
    }
    if (remote === base.current) {
      return;
    }
    if (remote === current.current) {
      // Already showing it (e.g. our own save coming back).
      base.current = remote;
      setIncoming(null);
    } else if (current.current === base.current) {
      base.current = remote;
      update(remote);
      setIncoming(null);
    } else {
      setIncoming(remote);
    }
  }, [remote, update]);

  const flush = useCallback(async () => {
    if (timer.current !== null) {
      clearTimeout(timer.current);
      timer.current = null;
    }
    const value = current.current;
    if (value === base.current) {
      return;
    }
    setState("saving");
    try {
      await save.current(value);
      base.current = value;
      setIncoming(null);
      setState(current.current === value ? "saved" : "saving");
    } catch {
      setState("error");
    }
  }, []);

  useEffect(
    () => () => {
      if (timer.current !== null) {
        clearTimeout(timer.current);
        // Leaving with unsaved edits: save them now.
        void flush();
      }
    },
    [flush],
  );

  function onChange(value: string) {
    update(value);
    setState("idle");
    if (timer.current !== null) {
      clearTimeout(timer.current);
    }
    timer.current = setTimeout(() => {
      timer.current = null;
      void flush();
    }, delayMs);
  }

  function takeTheirs() {
    if (incoming === null) {
      return;
    }
    if (timer.current !== null) {
      clearTimeout(timer.current);
      timer.current = null;
    }
    base.current = incoming;
    update(incoming);
    setIncoming(null);
    setState("idle");
  }

  const stateText =
    state === "saving"
      ? "Saving…"
      : state === "saved"
        ? "Saved"
        : state === "error"
          ? "Not saved. Keep typing to retry."
          : "";

  return (
    <section aria-labelledby={`${id}-title`} className="slip">
      <div className="flex items-center gap-2 px-3.5 py-2">
        <h2 id={`${id}-title`} className="m-0 text-[13px] font-semibold">
          <button
            type="button"
            aria-expanded={open}
            aria-controls={`${id}-body`}
            onClick={() => setOpen(!open)}
            className="flex items-center gap-1.5 rounded"
          >
            <span
              aria-hidden="true"
              className={`inline-block text-muted transition-transform duration-150 motion-reduce:transition-none ${open ? "rotate-90" : ""}`}
            >
              ›
            </span>
            Scratchpad
          </button>
        </h2>
        <span
          className={`ml-auto text-[12px] ${state === "error" ? "text-burn" : "text-muted"}`}
          aria-live="polite"
        >
          {stateText}
        </span>
      </div>
      <div id={`${id}-body`} hidden={!open} className="px-3.5 pb-3">
        {incoming !== null && (
          <div className="mb-2 flex flex-wrap items-center gap-2 rounded-lg bg-accent-soft px-3 py-2 text-[12.5px]">
            <span className="flex-1">
              Another device changed the scratchpad. Your edits will replace it when saved.
            </span>
            <button type="button" className="btn" onClick={takeTheirs}>
              Use their version
            </button>
          </div>
        )}
        <label htmlFor={`${id}-text`} className="sr-only">
          Scratchpad text, shared with your devices
        </label>
        <textarea
          id={`${id}-text`}
          value={text}
          disabled={remote === null && !loaded.current}
          placeholder={remote === null ? "Loading…" : "Notes shared live with your devices"}
          onChange={(e) => onChange(e.target.value)}
          onBlur={() => void flush()}
          rows={5}
          spellCheck={false}
          className="field min-h-[6.5rem] resize-y font-mono text-[12.5px] leading-[1.55]"
        />
      </div>
    </section>
  );
}
