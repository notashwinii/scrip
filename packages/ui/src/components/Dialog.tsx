import { type KeyboardEvent, type ReactNode, useId, useLayoutEffect, useRef } from "react";

const FOCUSABLE =
  'button:not([disabled]), [href], input:not([disabled]), textarea:not([disabled]), select:not([disabled]), [tabindex]:not([tabindex="-1"])';

export interface DialogProps {
  readonly title: string;
  readonly onClose: () => void;
  readonly children: ReactNode;
  /** `alertdialog` for questions that need an answer (burn, code check). */
  readonly role?: "dialog" | "alertdialog";
  /** Changing it moves focus again, for dialogs whose content changes step by step. */
  readonly focusKey?: string;
}

/**
 * A modal: focus moves in (to `[data-autofocus]`, else the first control), Tab stays inside,
 * Escape closes, and focus returns where it was.
 */
export function Dialog({ title, onClose, children, role = "dialog", focusKey }: DialogProps) {
  const titleId = useId();
  const panel = useRef<HTMLDivElement>(null);
  const close = useRef(onClose);
  close.current = onClose;

  // Runs before the focus layout effect below, so it records where focus was before the dialog.
  useLayoutEffect(() => {
    const previous = document.activeElement instanceof HTMLElement ? document.activeElement : null;
    return () => previous?.focus();
  }, []);

  // Layout effect: focus moves before the dialog is painted, so nothing can act on the old focus.
  // biome-ignore lint/correctness/useExhaustiveDependencies: focusKey is the trigger.
  useLayoutEffect(() => {
    const root = panel.current;
    const first =
      root?.querySelector<HTMLElement>("[data-autofocus]") ??
      root?.querySelector<HTMLElement>(FOCUSABLE) ??
      root;
    first?.focus();
  }, [focusKey]);

  function onKeyDown(event: KeyboardEvent<HTMLDivElement>) {
    if (event.key === "Escape") {
      event.stopPropagation();
      close.current();
      return;
    }
    if (event.key !== "Tab" || panel.current === null) {
      return;
    }
    const controls = [...panel.current.querySelectorAll<HTMLElement>(FOCUSABLE)];
    const first = controls[0];
    const last = controls[controls.length - 1];
    if (first === undefined || last === undefined) {
      event.preventDefault();
      return;
    }
    if (event.shiftKey && document.activeElement === first) {
      event.preventDefault();
      last.focus();
    } else if (!event.shiftKey && document.activeElement === last) {
      event.preventDefault();
      first.focus();
    }
  }

  return (
    <div className="dialog-backdrop safe-pad fixed inset-0 z-40 flex items-center justify-center backdrop-blur-[2px]">
      <div
        ref={panel}
        role={role}
        aria-modal="true"
        aria-labelledby={titleId}
        tabIndex={-1}
        onKeyDown={onKeyDown}
        className="dialog-panel max-h-[90dvh] w-full max-w-[420px] overflow-y-auto rounded-2xl border border-line bg-surface p-5"
      >
        <h2 id={titleId} className="mb-3.5 text-[15px] font-semibold tracking-[-0.01em] text-ink">
          {title}
        </h2>
        {children}
      </div>
    </div>
  );
}
