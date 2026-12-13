import { useId, useState } from "react";

export interface ComposerProps {
  readonly onAdd: (text: string) => Promise<boolean>;
  /** Absent where files cannot be picked. */
  readonly onAddFiles?: (() => void) | undefined;
}

/** Adds a clip: Enter adds, Shift+Enter starts a new line. */
export function Composer({ onAdd, onAddFiles }: ComposerProps) {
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
      className="slip flex items-end gap-2 p-2"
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
        rows={1}
        value={text}
        placeholder="Paste a link or type a note"
        className="field max-h-40 min-h-9 flex-1 resize-none border-transparent py-1.5 [field-sizing:content] focus:border-accent"
        onChange={(e) => setText(e.target.value)}
        onKeyDown={(e) => {
          if (e.key === "Enter" && !e.shiftKey && !e.nativeEvent.isComposing) {
            e.preventDefault();
            void submit();
          }
        }}
      />
      {onAddFiles !== undefined && (
        <button type="button" className="btn btn-quiet" onClick={onAddFiles}>
          Add files…
        </button>
      )}
      <button type="submit" className="btn btn-primary" disabled={busy || text.trim() === ""}>
        Add
      </button>
    </form>
  );
}
