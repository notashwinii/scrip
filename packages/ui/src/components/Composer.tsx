import { type RefObject, useId, useState } from "react";

export interface ComposerProps {
  readonly onAdd: (text: string) => Promise<boolean>;
  /** Absent where files cannot be picked. */
  readonly onAddFiles?: (() => void) | undefined;
  /** Lets the empty state put the cursor in the box. */
  readonly inputRef?: RefObject<HTMLTextAreaElement | null> | undefined;
}

/** Adds a clip: Enter adds, Shift+Enter starts a new line. */
export function Composer({ onAdd, onAddFiles, inputRef }: ComposerProps) {
  const id = useId();
  const [text, setText] = useState("");
  const [busy, setBusy] = useState(false);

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
      className="composer-surface flex items-end gap-2 px-4 py-3 transition-[border-color,box-shadow] duration-150 focus-within:border-accent focus-within:shadow-[0_0_0_3px_var(--link-soft)] has-[textarea:focus-visible]:outline-2 has-[textarea:focus-visible]:outline-offset-2 has-[textarea:focus-visible]:outline-accent"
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
        className="max-h-40 min-h-8 flex-1 resize-none border-0 bg-transparent py-1 text-[15px] leading-[1.5] text-ink placeholder:text-faint [field-sizing:content] focus:outline-none"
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
        <button
          type="button"
          className="btn btn-quiet btn-icon shrink-0"
          onClick={onAddFiles}
          aria-label="Add files"
          title="Add files"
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
