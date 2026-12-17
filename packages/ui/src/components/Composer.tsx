import { type RefObject, useEffect, useId, useRef, useState } from "react";

export interface ComposerProps {
  readonly onAdd: (text: string) => Promise<boolean>;
  /** Absent where files cannot be picked. `photos` asks for the system photo picker. */
  readonly onAddFiles?: ((photos: boolean) => void) | undefined;
  /** Phones have separate photo and file pickers: the attach button offers both. */
  readonly offerPhotos?: boolean | undefined;
  /** Lets the empty state put the cursor in the box. */
  readonly inputRef?: RefObject<HTMLTextAreaElement | null> | undefined;
}

/** Adds a clip: Enter adds, Shift+Enter starts a new line. */
export function Composer({ onAdd, onAddFiles, offerPhotos, inputRef }: ComposerProps) {
  const id = useId();
  const menuId = useId();
  const [text, setText] = useState("");
  const [busy, setBusy] = useState(false);
  const [choosing, setChoosing] = useState(false);
  const attachRef = useRef<HTMLDivElement>(null);
  const photosRef = useRef<HTMLButtonElement>(null);

  useEffect(() => {
    if (!choosing) {
      return;
    }
    // A menu that just opened takes focus, so the keyboard lands in it (the trigger was focused
    // before).
    photosRef.current?.focus();
    const close = (event: Event) => {
      if (event instanceof KeyboardEvent && event.key !== "Escape") {
        return;
      }
      if (
        event instanceof PointerEvent &&
        event.target instanceof Node &&
        attachRef.current?.contains(event.target)
      ) {
        return;
      }
      setChoosing(false);
    };
    document.addEventListener("keydown", close);
    document.addEventListener("pointerdown", close);
    return () => {
      document.removeEventListener("keydown", close);
      document.removeEventListener("pointerdown", close);
    };
  }, [choosing]);

  function pick(photos: boolean) {
    setChoosing(false);
    onAddFiles?.(photos);
  }

  async function submit() {
    if (text.trim() === "" || busy) {
      return;
    }
    const sent = text;
    setBusy(true);
    const added = await onAdd(sent);
    setBusy(false);
    if (added) {
      // Keep anything typed while the clip was being added.
      setText((now) => (now === sent ? "" : now));
    }
  }

  return (
    <form
      className="composer-surface"
      data-walkthrough="composer"
      onSubmit={(e) => {
        e.preventDefault();
        void submit();
      }}
    >
      <label htmlFor={id} className="sr-only">
        New clip
      </label>
      <textarea
        id={id}
        ref={inputRef}
        rows={1}
        value={text}
        placeholder="Add a clip or link…"
        className="composer-textarea"
        onChange={(e) => setText(e.target.value)}
        onKeyDown={(e) => {
          const coarse =
            typeof window.matchMedia === "function" &&
            window.matchMedia("(pointer: coarse)").matches;
          if (
            e.key === "Enter" &&
            !e.nativeEvent.isComposing &&
            e.nativeEvent.keyCode !== 229 &&
            ((!coarse && !e.shiftKey) || e.ctrlKey || e.metaKey)
          ) {
            e.preventDefault();
            void submit();
          }
        }}
      />
      {onAddFiles !== undefined && (
        <div ref={attachRef} className="relative shrink-0">
          <button
            type="button"
            className="btn btn-quiet btn-icon"
            onClick={() => (offerPhotos === true ? setChoosing((open) => !open) : pick(false))}
            aria-label={offerPhotos === true ? "Attach" : "Add files"}
            title={offerPhotos === true ? "Attach" : "Add files"}
            aria-haspopup={offerPhotos === true ? "menu" : undefined}
            aria-expanded={offerPhotos === true ? choosing : undefined}
            aria-controls={offerPhotos === true && choosing ? menuId : undefined}
          >
            <svg aria-hidden="true" viewBox="0 0 16 16" className="size-4" fill="none">
              <path
                d="M11.75 7.25l-4.6 4.6a2.5 2.5 0 01-3.54-3.54l5.3-5.3a1.625 1.625 0 012.3 2.3l-5.3 5.3a.75.75 0 01-1.06-1.06l4.6-4.6"
                stroke="currentColor"
                strokeWidth="1.4"
                strokeLinecap="round"
                strokeLinejoin="round"
              />
            </svg>
          </button>
          {choosing && (
            <div
              id={menuId}
              role="menu"
              aria-label="Attach"
              className="absolute right-0 bottom-full z-10 mb-2 flex min-w-36 flex-col rounded-xl bg-surface-elevated p-1 shadow-lg"
            >
              <button
                type="button"
                role="menuitem"
                className="btn btn-quiet justify-start"
                ref={photosRef}
                onClick={() => pick(true)}
              >
                Photos
              </button>
              <button
                type="button"
                role="menuitem"
                className="btn btn-quiet justify-start"
                onClick={() => pick(false)}
              >
                Files
              </button>
            </div>
          )}
        </div>
      )}
      <button
        type="submit"
        className="btn btn-send shrink-0"
        disabled={busy || text.trim() === ""}
        aria-label="Add clip"
        title="Add clip"
      >
        <svg aria-hidden="true" viewBox="0 0 16 16" className="size-4" fill="none">
          <path
            d="M8 12.25V3.75M4.5 7.25L8 3.75l3.5 3.5"
            stroke="currentColor"
            strokeWidth="1.8"
            strokeLinecap="round"
            strokeLinejoin="round"
          />
        </svg>
      </button>
    </form>
  );
}
