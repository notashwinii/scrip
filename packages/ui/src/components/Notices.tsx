import { useCallback, useEffect, useRef, useState } from "react";

export type NoticeTone = "info" | "error";

export interface Notice {
  readonly id: number;
  readonly text: string;
  readonly tone: NoticeTone;
  /** Fading out; removed from the DOM after the exit transition. */
  readonly leaving?: boolean;
}

const VISIBLE_MS = 3200;
const EXIT_MS = 150;

/** Short-lived messages ("Copied", "Saved to …", errors), announced to screen readers. */
export function useNotices() {
  const [notices, setNotices] = useState<Notice[]>([]);
  const next = useRef(0);
  const timers = useRef(new Set<ReturnType<typeof setTimeout>>());

  useEffect(() => {
    const pending = timers.current;
    return () => {
      for (const timer of pending) {
        clearTimeout(timer);
      }
    };
  }, []);

  const push = useCallback((text: string, tone: NoticeTone = "info") => {
    next.current += 1;
    const id = next.current;
    setNotices((list) => [...list.slice(-2), { id, text, tone }]);
    const visible = setTimeout(
      () => {
        timers.current.delete(visible);
        setNotices((list) => list.map((n) => (n.id === id ? { ...n, leaving: true } : n)));
        const removed = setTimeout(() => {
          timers.current.delete(removed);
          setNotices((list) => list.filter((n) => n.id !== id));
        }, EXIT_MS);
        timers.current.add(removed);
      },
      tone === "error" ? VISIBLE_MS * 2 : VISIBLE_MS,
    );
    timers.current.add(visible);
  }, []);

  return { notices, push };
}

export function NoticeStack({ notices }: { readonly notices: readonly Notice[] }) {
  return (
    <output
      aria-live="polite"
      className="pointer-events-none fixed inset-x-0 bottom-[calc(0.75rem_+_var(--safe-bottom))] z-50 flex flex-col items-center gap-2 px-4"
    >
      {notices.map((n) => (
        <span
          key={n.id}
          data-leaving={n.leaving === true ? "true" : undefined}
          className={`toast block max-w-sm rounded-2xl px-4 py-2 text-[13px] font-medium ${
            n.tone === "error" ? "bg-burn-fill text-white" : "bg-toast-bg text-toast-ink"
          }`}
        >
          {n.text}
        </span>
      ))}
    </output>
  );
}
