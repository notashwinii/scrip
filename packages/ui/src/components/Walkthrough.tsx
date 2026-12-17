import {
  type CSSProperties,
  type ReactNode,
  useCallback,
  useEffect,
  useId,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from "react";

/** Where this device remembers that the walkthrough was dismissed. */
export const WALKTHROUGH_KEY = "scrip.walkthrough.seen";

/**
 * Whether the walkthrough was dismissed on this device. Storage can be unavailable (private
 * windows, a blocked localStorage): then it simply has not been seen yet.
 */
export function walkthroughSeen(): boolean {
  try {
    return window.localStorage.getItem(WALKTHROUGH_KEY) === "1";
  } catch {
    return false;
  }
}

/** Marks the walkthrough as seen on this device; best effort when storage refuses. */
export function markWalkthroughSeen(): void {
  try {
    window.localStorage.setItem(WALKTHROUGH_KEY, "1");
  } catch {
    // The walkthrough shows again next launch rather than failing the app.
  }
}

export type WalkthroughPlatform = "phone" | "desktop";

export interface WalkthroughStep {
  readonly title: string;
  readonly body: string;
  /** `data-walkthrough` name of the element the card points at, on wide screens. */
  readonly anchor?: string;
}

/** The short first-run tour, with one clipboard step per platform. */
export function walkthroughSteps(platform: WalkthroughPlatform): readonly WalkthroughStep[] {
  const steps: WalkthroughStep[] = [
    {
      title: "Your clips",
      body: "Everything you add shows up on all your paired devices.",
    },
    {
      title: "Add a clip",
      body: "Paste or type here; files and photos work too.",
      anchor: "composer",
    },
    {
      title: "Add a device",
      body: "Pair a phone or laptop with an invite and a six-digit code.",
      anchor: "add-device",
    },
  ];
  if (platform === "phone") {
    steps.push({
      title: "Clipboard on open",
      body: "Optional settings to copy the newest clip, or add what you copied, when you open Scrip. Phones only let apps use the clipboard while they are open.",
      anchor: "settings",
    });
  } else {
    steps.push({
      title: "Clipboard sync",
      body: "On Linux, `scrip clipboard on` syncs your clipboard both ways.",
    });
  }
  return steps;
}

export interface WalkthroughRect {
  readonly top: number;
  readonly left: number;
  readonly width: number;
  readonly height: number;
}

export interface WalkthroughSize {
  readonly width: number;
  readonly height: number;
}

export interface WalkthroughPosition {
  readonly top: number;
  readonly left: number;
}

const GAP = 10;
const MARGIN = 12;

/**
 * Places the card under `anchor`, above it when there is no room below, and keeps it inside
 * the viewport. Fixed coordinates, so the caller re-places it on scroll and resize.
 */
export function placeNear(
  anchor: WalkthroughRect,
  card: WalkthroughSize,
  viewport: WalkthroughSize,
): WalkthroughPosition {
  const roomBelow = viewport.height - (anchor.top + anchor.height) - GAP - MARGIN;
  const top =
    roomBelow >= card.height
      ? anchor.top + anchor.height + GAP
      : Math.max(MARGIN, anchor.top - GAP - card.height);
  const preferred = anchor.left + anchor.width / 2 - card.width / 2;
  const rightmost = Math.max(MARGIN, viewport.width - card.width - MARGIN);
  return { top, left: Math.min(Math.max(MARGIN, preferred), rightmost) };
}

/** The first visible element tagged for this step, if there is one. */
function findAnchor(name: string): HTMLElement | null {
  const nodes = document.querySelectorAll<HTMLElement>(`[data-walkthrough="${name}"]`);
  for (const node of nodes) {
    const rect = node.getBoundingClientRect();
    if (rect.width > 0 && rect.height > 0) {
      return node;
    }
  }
  return null;
}

/** Renders `text` with `backtick` spans as inline code. */
function InlineCode({ text }: { readonly text: string }): ReactNode {
  return text.split("`").map((part, index) =>
    index % 2 === 1 ? (
      // biome-ignore lint/suspicious/noArrayIndexKey: the parts never reorder.
      <code key={index} className="font-mono text-[12px] text-ink">
        {part}
      </code>
    ) : (
      // biome-ignore lint/suspicious/noArrayIndexKey: the parts never reorder.
      <span key={index}>{part}</span>
    ),
  );
}

export interface WalkthroughProps {
  readonly platform: WalkthroughPlatform;
  /** Called when the tour is done, skipped or dismissed; it is marked seen first. */
  readonly onClose: () => void;
}

/**
 * A short tour of the window: a small card near the relevant control on wide screens, or a
 * centered sheet on phones. It never blocks the page, Escape dismisses it, and focus moves
 * into the card and back to where it was.
 */
export function Walkthrough({ platform, onClose }: WalkthroughProps) {
  const titleId = useId();
  const bodyId = useId();
  const steps = useMemo(() => walkthroughSteps(platform), [platform]);
  const [step, setStep] = useState(0);
  const [position, setPosition] = useState<WalkthroughPosition | null>(null);
  const panel = useRef<HTMLDialogElement>(null);
  const restore = useRef<HTMLElement | null>(null);
  const last = steps.length - 1;
  const current = steps[step] ?? steps[0];

  const close = useCallback(() => {
    markWalkthroughSeen();
    onClose();
  }, [onClose]);

  // Where focus came from, so skipping or finishing puts it back.
  useLayoutEffect(() => {
    restore.current = document.activeElement instanceof HTMLElement ? document.activeElement : null;
    return () => restore.current?.focus();
  }, []);

  // Focus moves into the card once, so the dialog is announced. Later steps keep the focus
  // where it is (Next, most often) and the live region announces the new text.
  useLayoutEffect(() => {
    panel.current?.focus();
  }, []);

  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") {
        event.preventDefault();
        close();
      }
    };
    document.addEventListener("keydown", onKeyDown);
    return () => document.removeEventListener("keydown", onKeyDown);
  }, [close]);

  const place = useCallback(() => {
    const card = panel.current;
    const anchorName = current?.anchor;
    const wide = typeof window.matchMedia === "function" ? window.innerWidth >= 640 : true;
    if (card === null || anchorName === undefined || platform === "phone" || !wide) {
      setPosition(null);
      return;
    }
    const target = findAnchor(anchorName);
    if (target === null) {
      setPosition(null);
      return;
    }
    const rect = target.getBoundingClientRect();
    setPosition(
      placeNear(
        rect,
        { width: card.offsetWidth, height: card.offsetHeight },
        { width: window.innerWidth, height: window.innerHeight },
      ),
    );
  }, [current, platform]);

  useLayoutEffect(() => {
    place();
  }, [place]);

  useEffect(() => {
    const update = () => place();
    window.addEventListener("resize", update);
    window.addEventListener("scroll", update, true);
    return () => {
      window.removeEventListener("resize", update);
      window.removeEventListener("scroll", update, true);
    };
  }, [place]);

  if (current === undefined) {
    return null;
  }

  const style: CSSProperties | undefined =
    position === null ? undefined : { top: position.top, left: position.left };

  return (
    <div
      className={`pointer-events-none fixed inset-0 z-30 ${
        position === null ? "flex items-center justify-center p-4" : ""
      }`}
    >
      <dialog
        open
        ref={panel}
        aria-labelledby={titleId}
        aria-describedby={bodyId}
        tabIndex={-1}
        style={style}
        className={`walkthrough-card pointer-events-auto m-0 w-[min(20rem,calc(100vw-2rem))] rounded-[20px] border-0 bg-surface-elevated p-4 text-left ${
          position === null ? "relative" : "fixed"
        }`}
      >
        <div aria-live="polite">
          <h2 id={titleId} className="m-0 text-[15px] font-semibold tracking-[-0.01em] text-ink">
            {current.title}
          </h2>
          <p id={bodyId} className="mt-1.5 mb-0 text-[13px] leading-[1.5] text-muted">
            <InlineCode text={current.body} />
          </p>
          <p className="sr-only">
            Step {step + 1} of {steps.length}
          </p>
        </div>
        <div aria-hidden="true" className="mt-3 flex items-center gap-1.5">
          {steps.map((item, index) => (
            <span
              key={item.title}
              className={`size-1.5 rounded-full ${
                index === step ? "bg-accent" : "bg-[var(--surface-disabled)]"
              }`}
            />
          ))}
        </div>

        <div className="mt-3.5 flex items-center gap-2">
          <button type="button" className="btn btn-quiet -ml-3" onClick={close}>
            Skip
          </button>
          <div className="ml-auto flex items-center gap-2">
            {step > 0 && (
              <button type="button" className="btn" onClick={() => setStep(step - 1)}>
                Back
              </button>
            )}
            <button
              type="button"
              className="btn btn-primary"
              onClick={() => {
                if (step >= last) {
                  close();
                } else {
                  setStep(step + 1);
                }
              }}
            >
              {step >= last ? "Done" : "Next"}
            </button>
          </div>
        </div>
      </dialog>
    </div>
  );
}
