/**
 * Tracks how focus last arrived, so CSS can keep a clear ring for keyboard users and keep it
 * quiet for a click. A text field matches `:focus-visible` even when it is clicked (it accepts
 * typing), so `:has(:focus-visible)` alone cannot tell the two apart.
 *
 * Sets `data-focus-mode` on the document root: `pointer` after a press, `keyboard` after Tab.
 * Before either, the attribute is absent and rings show, so a page used only from the keyboard
 * never loses them.
 */
export function trackFocusMode(doc: Document = document): () => void {
  const root = doc.documentElement;
  const pointer = (): void => {
    root.dataset.focusMode = "pointer";
  };
  const keyboard = (event: KeyboardEvent): void => {
    if (event.key === "Tab") {
      root.dataset.focusMode = "keyboard";
    }
  };
  doc.addEventListener("pointerdown", pointer, true);
  doc.addEventListener("keydown", keyboard, true);
  return () => {
    doc.removeEventListener("pointerdown", pointer, true);
    doc.removeEventListener("keydown", keyboard, true);
  };
}

/**
 * Quiets the focus ring after focus was moved by code rather than by the person (the first-run
 * tour focuses its Next button so screen readers announce it). The ring comes back on the next
 * Tab, or on a press.
 */
export function suppressFocusRing(doc: Document = document): void {
  doc.documentElement.dataset.focusMode = "script";
}
