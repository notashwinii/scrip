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
import { suppressFocusRing } from "../focus.js";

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

/** What tapping the highlighted control (or the step's primary button) does. */
export type WalkthroughAction = "focus-composer" | "open-pairing" | "open-settings";

export interface WalkthroughStep {
  readonly title: string;
  readonly body: string;
  /** `data-walkthrough` name of the element the card points at. */
  readonly anchor?: string;
  /** The action the highlighted control stands for; tapping it performs it. */
  readonly action?: WalkthroughAction;
}

/**
 * The short first-run tour. The informational steps come first and the "Add a device" step is
 * last, because choosing it closes the tour so the pairing dialog is usable.
 */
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
      action: "focus-composer",
    },
  ];
  steps.push(
    platform === "phone"
      ? {
          title: "Clipboard on open",
          body: "Optional: copy the newest clip, or add what you copied, when Scrip opens. Tap it to change both.",
          anchor: "settings",
          action: "open-settings",
        }
      : {
          title: "Clipboard sync",
          body: "On Linux, `scrip clipboard on` syncs your clipboard both ways.",
        },
  );
  steps.push({
    title: "Add a device",
    body: "Pair a phone or laptop with an invite and a six-digit code.",
    anchor: "add-device",
    action: "open-pairing",
  });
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

export interface WalkthroughPlacement extends WalkthroughPosition {
  /** Where the card sits relative to the target: below it, or flipped above it. */
  readonly side: "above" | "below";
  /** The target's centre, as pixels from the card's left edge. */
  readonly arrow: number;
}

const GAP = 10;
const MARGIN = 12;
/** The spotlight surrounds the target by this much. */
const SPOTLIGHT_PAD = 6;
/** Fallback corner radius for targets with square or unreadable corners. */
const SPOTLIGHT_RADIUS = 12;
const ARROW_INSET = 18;

/**
 * Places the card under `anchor`, above it when there is no room below, and keeps it inside
 * the viewport. Fixed coordinates, so the caller re-places it on scroll and resize.
 */
export function placeNear(
  anchor: WalkthroughRect,
  card: WalkthroughSize,
  viewport: WalkthroughSize,
): WalkthroughPlacement {
  const roomBelow = viewport.height - (anchor.top + anchor.height) - GAP - MARGIN;
  const below = roomBelow >= card.height;
  const top = below
    ? anchor.top + anchor.height + GAP
    : Math.max(MARGIN, anchor.top - GAP - card.height);
  const preferred = anchor.left + anchor.width / 2 - card.width / 2;
  const rightmost = Math.max(MARGIN, viewport.width - card.width - MARGIN);
  const left = Math.min(Math.max(MARGIN, preferred), rightmost);
  const wanted = anchor.left + anchor.width / 2 - left;
  const arrow = Math.min(
    Math.max(ARROW_INSET, wanted),
    Math.max(ARROW_INSET, card.width - ARROW_INSET),
  );
  return { top, left, side: below ? "below" : "above", arrow };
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

/** The target's corner radius, so the cut-out follows its shape. */
function cornerRadius(target: HTMLElement): number {
  const radius = Number.parseFloat(window.getComputedStyle(target).borderTopLeftRadius);
  return Number.isFinite(radius) && radius > 0 ? radius : SPOTLIGHT_RADIUS;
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

interface Spotlight {
  readonly top: number;
  readonly left: number;
  readonly width: number;
  readonly height: number;
  readonly radius: number;
}

interface Layout {
  readonly placement: WalkthroughPlacement;
  readonly spotlight: Spotlight;
  readonly viewport: WalkthroughSize;
}

/** Follows `prefers-reduced-motion`, so the scrim and card change without sliding. */
function useReducedMotion(): boolean {
  const query = "(prefers-reduced-motion: reduce)";
  const [reduced, setReduced] = useState(
    () => typeof window.matchMedia === "function" && window.matchMedia(query).matches,
  );
  useEffect(() => {
    if (typeof window.matchMedia !== "function") {
      return;
    }
    const media = window.matchMedia(query);
    const update = () => setReduced(media.matches);
    update();
    media.addEventListener("change", update);
    return () => media.removeEventListener("change", update);
  }, []);
  return reduced;
}

export interface WalkthroughProps {
  readonly platform: WalkthroughPlatform;
  /** Called when the tour is done, skipped or dismissed; it is marked seen first. */
  readonly onClose: () => void;
  /** Tapping the highlighted composer puts the cursor in it, then ends the tour. */
  readonly onFocusComposer?: (() => void) | undefined;
  /** Choosing "Add a device" opens the pairing dialog, then ends the tour. */
  readonly onOpenPairing?: (() => void) | undefined;
  /** Tapping the highlighted settings control opens Settings on its phone toggles. */
  readonly onOpenSettings?: (() => void) | undefined;
}

/**
 * A coach-mark tour of the window: the app dims behind a spotlight around the current control,
 * and a small card points at it from above or below. Targets stay tappable; tapping one performs
 * its action and moves the tour on. Escape or Skip dismisses it, and focus moves to the primary
 * button and back to where it was.
 */
export function Walkthrough({
  platform,
  onClose,
  onFocusComposer,
  onOpenPairing,
  onOpenSettings,
}: WalkthroughProps) {
  const titleId = useId();
  const bodyId = useId();
  const steps = useMemo(() => walkthroughSteps(platform), [platform]);
  const [step, setStep] = useState(0);
  const [layout, setLayout] = useState<Layout | null>(null);
  const panel = useRef<HTMLDialogElement>(null);
  const primary = useRef<HTMLButtonElement>(null);
  const restore = useRef<HTMLElement | null>(null);
  const reduced = useReducedMotion();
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

  // Focus lands on the primary button, not the card, so the card never draws a ring. The focus
  // was moved by code, so it stays quiet until the person uses the keyboard.
  useLayoutEffect(() => {
    suppressFocusRing();
    primary.current?.focus({ preventScroll: true });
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

  const measure = useCallback(() => {
    const card = panel.current;
    const anchorName = current?.anchor;
    if (card === null || anchorName === undefined) {
      setLayout(null);
      return;
    }
    const target = findAnchor(anchorName);
    if (target === null) {
      setLayout(null);
      return;
    }
    const rect = target.getBoundingClientRect();
    const viewport = { width: window.innerWidth, height: window.innerHeight };
    const left = Math.max(0, rect.left - SPOTLIGHT_PAD);
    const top = Math.max(0, rect.top - SPOTLIGHT_PAD);
    const right = Math.min(viewport.width, rect.left + rect.width + SPOTLIGHT_PAD);
    const bottom = Math.min(viewport.height, rect.top + rect.height + SPOTLIGHT_PAD);
    setLayout({
      placement: placeNear(rect, { width: card.offsetWidth, height: card.offsetHeight }, viewport),
      spotlight: {
        top,
        left,
        width: Math.max(0, right - left),
        height: Math.max(0, bottom - top),
        radius: cornerRadius(target) + SPOTLIGHT_PAD,
      },
      viewport,
    });
  }, [current]);

  useLayoutEffect(() => {
    measure();
  }, [measure]);

  // The spotlight follows its target through scrolling, resizing and rotation, including the
  // phone keyboard changing the visual viewport.
  useEffect(() => {
    const update = () => measure();
    window.addEventListener("resize", update);
    window.addEventListener("scroll", update, true);
    window.addEventListener("orientationchange", update);
    const visual = window.visualViewport;
    visual?.addEventListener("resize", update);
    visual?.addEventListener("scroll", update);
    const anchorName = current?.anchor;
    const target = anchorName === undefined ? null : findAnchor(anchorName);
    let observer: ResizeObserver | null = null;
    if (target !== null && typeof ResizeObserver === "function") {
      observer = new ResizeObserver(update);
      observer.observe(target);
    }
    return () => {
      window.removeEventListener("resize", update);
      window.removeEventListener("scroll", update, true);
      window.removeEventListener("orientationchange", update);
      visual?.removeEventListener("resize", update);
      visual?.removeEventListener("scroll", update);
      observer?.disconnect();
    };
  }, [measure, current]);

  /** Closes the tour, then lets the selected control do its job after it is gone. */
  const act = useCallback(
    (action: WalkthroughAction | undefined) => {
      close();
      if (action === undefined) {
        return;
      }
      window.setTimeout(() => {
        if (action === "focus-composer") {
          onFocusComposer?.();
        } else if (action === "open-pairing") {
          onOpenPairing?.();
        } else {
          onOpenSettings?.();
        }
      }, 0);
    },
    [close, onFocusComposer, onOpenPairing, onOpenSettings],
  );

  // The spotlight is a hole: clicking the highlighted control performs its action, while the
  // scrim around it swallows clicks.
  useEffect(() => {
    const onClick = (event: MouseEvent) => {
      const active = current;
      const anchorName = active?.anchor;
      if (active === undefined || anchorName === undefined) {
        return;
      }
      const target = findAnchor(anchorName);
      const node = event.target;
      if (target === null || !(node instanceof Node) || !target.contains(node)) {
        return;
      }
      if (active.action === "focus-composer" || active.action === "open-settings") {
        event.preventDefault();
        event.stopPropagation();
        act(active.action);
      } else {
        // Opening the pairing dialog is the control's own click; just retire the tour.
        close();
      }
    };
    document.addEventListener("click", onClick, true);
    return () => document.removeEventListener("click", onClick, true);
  }, [current, act, close]);

  if (current === undefined) {
    return null;
  }

  const centered = layout === null;
  const cardStyle: CSSProperties | undefined =
    layout === null ? undefined : { top: layout.placement.top, left: layout.placement.left };
  const arrowStyle: CSSProperties | undefined =
    layout === null ? undefined : { left: layout.placement.arrow - 6 };

  const label = current.action === "open-pairing" ? "Add a device" : step >= last ? "Done" : "Next";

  const onPrimary = () => {
    if (current.action === "open-pairing") {
      act(current.action);
    } else if (current.action === "focus-composer" && step >= last) {
      act(current.action);
    } else if (step >= last) {
      close();
    } else {
      setStep(step + 1);
    }
  };

  return (
    <div
      className="walkthrough-layer pointer-events-none fixed inset-0 z-30"
      data-walkthrough-layer
      data-motion={reduced ? "reduced" : "full"}
    >
      {layout === null ? (
        <div
          className="walkthrough-scrim walkthrough-scrim-full"
          data-walkthrough-scrim
          aria-hidden="true"
        />
      ) : (
        <>
          <div
            className="walkthrough-scrim"
            data-walkthrough-scrim
            aria-hidden="true"
            style={{ top: 0, left: 0, right: 0, height: layout.spotlight.top }}
          />
          <div
            className="walkthrough-scrim"
            data-walkthrough-scrim
            aria-hidden="true"
            style={{
              top: layout.spotlight.top + layout.spotlight.height,
              left: 0,
              right: 0,
              height: Math.max(
                0,
                layout.viewport.height - (layout.spotlight.top + layout.spotlight.height),
              ),
            }}
          />
          <div
            className="walkthrough-scrim"
            data-walkthrough-scrim
            aria-hidden="true"
            style={{
              top: layout.spotlight.top,
              left: 0,
              width: layout.spotlight.left,
              height: layout.spotlight.height,
            }}
          />
          <div
            className="walkthrough-scrim"
            data-walkthrough-scrim
            aria-hidden="true"
            style={{
              top: layout.spotlight.top,
              left: layout.spotlight.left + layout.spotlight.width,
              width: Math.max(
                0,
                layout.viewport.width - (layout.spotlight.left + layout.spotlight.width),
              ),
              height: layout.spotlight.height,
            }}
          />
          <div
            className="walkthrough-spotlight"
            data-walkthrough-spotlight
            aria-hidden="true"
            style={{
              top: layout.spotlight.top,
              left: layout.spotlight.left,
              width: layout.spotlight.width,
              height: layout.spotlight.height,
              borderRadius: layout.spotlight.radius,
            }}
          />
        </>
      )}

      <div
        className={`pointer-events-none absolute inset-0 ${
          centered ? "safe-pad flex items-center justify-center" : ""
        }`}
      >
        <dialog
          open
          ref={panel}
          aria-labelledby={titleId}
          aria-describedby={bodyId}
          tabIndex={-1}
          style={cardStyle}
          data-walkthrough-card
          className={`walkthrough-card pointer-events-auto m-0 border-0 bg-surface-elevated p-4 text-left ${
            centered ? "relative" : "fixed"
          }`}
        >
          {layout !== null && (
            <span
              className="walkthrough-arrow"
              data-walkthrough-arrow
              data-side={layout.placement.side}
              aria-hidden="true"
              style={arrowStyle}
            />
          )}

          <div className="flex items-start gap-3">
            <div aria-live="polite" className="min-w-0 flex-1">
              <h2
                id={titleId}
                className="m-0 text-[15px] font-semibold tracking-[-0.01em] text-ink"
              >
                {current.title}
              </h2>
              <p
                id={bodyId}
                className="mt-1.5 mb-0 min-h-[4.5rem] text-[13px] leading-[1.5] text-muted"
              >
                <InlineCode text={current.body} />
              </p>
              <p className="sr-only">
                Step {step + 1} of {steps.length}
              </p>
            </div>
            <p
              aria-hidden="true"
              className="m-0 shrink-0 pt-0.5 text-[12px] tabular-nums text-muted"
            >
              {step + 1} of {steps.length}
            </p>
          </div>

          <div className="mt-3.5 flex items-center gap-2">
            <button type="button" className="btn btn-quiet -ml-3" onClick={close}>
              Skip
            </button>
            <div className="ml-auto flex items-center gap-2">
              <div data-walkthrough-back>
                {step > 0 ? (
                  <button type="button" className="btn" onClick={() => setStep(step - 1)}>
                    Back
                  </button>
                ) : (
                  <span aria-hidden="true" className="btn invisible">
                    Back
                  </span>
                )}
              </div>
              <button type="button" ref={primary} className="btn btn-primary" onClick={onPrimary}>
                {label}
              </button>
            </div>
          </div>
        </dialog>
      </div>
    </div>
  );
}
