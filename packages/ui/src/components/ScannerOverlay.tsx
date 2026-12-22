import { useLayoutEffect, useRef } from "react";
import { createPortal } from "react-dom";

/**
 * What shows while the camera runs behind the window: a frame to aim with and a way out. The
 * rest of the window is hidden and see-through for as long as this is mounted (see
 * `data-scanning` in `components.css`).
 */
export function ScannerOverlay({ onCancel }: { readonly onCancel: () => void }) {
  const cancel = useRef<HTMLButtonElement>(null);

  useLayoutEffect(() => {
    const page = document.documentElement;
    page.dataset.scanning = "true";
    // Taking focus also puts away the keyboard, which would cover the camera.
    cancel.current?.focus();
    return () => {
      delete page.dataset.scanning;
    };
  }, []);

  return createPortal(
    <div className="scanner-overlay safe-pad fixed inset-0 z-50 flex flex-col items-center justify-center gap-8">
      <svg className="scanner-frame" viewBox="0 0 100 100" aria-hidden="true">
        <rect
          x="1"
          y="1"
          width="98"
          height="98"
          rx="9"
          fill="none"
          stroke="#fff"
          strokeWidth="1.5"
        />
      </svg>
      <button ref={cancel} type="button" className="btn scanner-cancel" onClick={onCancel}>
        Cancel
      </button>
    </div>,
    document.body,
  );
}
