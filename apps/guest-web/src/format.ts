/** Text formatting that is specific to the guest page. */

/** How urgent the room timer is: neutral, amber under five minutes, red under one. */
export type TimerTone = "neutral" | "warn" | "critical";

export function timerTone(secondsLeft: number): TimerTone {
  if (!Number.isFinite(secondsLeft)) return "neutral";
  if (secondsLeft < 60) return "critical";
  if (secondsLeft < 5 * 60) return "warn";
  return "neutral";
}

/** Time left as `H:MM:SS` or `M:SS`; `expired` at or below zero. */
export function formatCountdown(secondsLeft: number): string {
  if (!Number.isFinite(secondsLeft) || secondsLeft <= 0) return "expired";
  const total = Math.floor(secondsLeft);
  const h = Math.floor(total / 3600);
  const m = Math.floor((total % 3600) / 60);
  const s = total % 60;
  const ss = String(s).padStart(2, "0");
  return h > 0 ? `${h}:${String(m).padStart(2, "0")}:${ss}` : `${m}:${ss}`;
}

/** Spoken form of the time left, for screen readers: "52 minutes left". */
export function describeRemaining(secondsLeft: number): string {
  if (secondsLeft <= 0) return "This room has expired.";
  if (secondsLeft < 60) return "Less than a minute left.";
  const minutes = Math.ceil(secondsLeft / 60);
  if (minutes < 60) return `${minutes} minute${minutes === 1 ? "" : "s"} left.`;
  const hours = Math.floor(minutes / 60);
  const rest = minutes % 60;
  const h = `${hours} hour${hours === 1 ? "" : "s"}`;
  return rest === 0 ? `${h} left.` : `${h} ${rest} minute${rest === 1 ? "" : "s"} left.`;
}

/** One line of untrusted text for a label: controls and bidi/format characters removed. */
export function oneLine(text: string, max: number): string {
  const clean = Array.from(text)
    .map((c) => {
      const cp = c.codePointAt(0) ?? 0;
      if (cp <= 0x1f || (cp >= 0x7f && cp <= 0x9f)) return " ";
      if ((cp >= 0x200b && cp <= 0x200f) || (cp >= 0x202a && cp <= 0x202e)) return "";
      if ((cp >= 0x2060 && cp <= 0x206f) || cp === 0xfeff) return "";
      return c;
    })
    .join("")
    .replace(/\s+/g, " ")
    .trim();
  const chars = Array.from(clean);
  return chars.length > max ? `${chars.slice(0, max - 1).join("")}…` : clean;
}

export interface EnterKeyEvent {
  readonly key: string;
  readonly shiftKey: boolean;
  readonly ctrlKey: boolean;
  readonly metaKey: boolean;
  readonly isComposing: boolean;
  readonly keyCode: number;
}

/** Enter sends on desktop (Shift+Enter inserts a newline); phones require Send or Ctrl/Cmd+Enter. */
export function shouldSubmitOnEnter(event: EnterKeyEvent, coarse: boolean): boolean {
  if (event.key !== "Enter" || event.isComposing || event.keyCode === 229) {
    return false;
  }
  return (!coarse && !event.shiftKey) || event.ctrlKey || event.metaKey;
}

/** Clamped 0..100 percentage and SVG stroke-dashoffset for the circular progress ring. */
export function progressRingState(
  done: number,
  total: number,
  circumference: number,
): { readonly pct: number; readonly dashoffset: string } | null {
  if (
    !Number.isFinite(done) ||
    !Number.isFinite(total) ||
    !Number.isFinite(circumference) ||
    total <= 0
  ) {
    return null;
  }
  const pct = Math.min(100, Math.max(0, Math.round((done / total) * 100)));
  return {
    pct,
    dashoffset: (circumference * (1 - pct / 100)).toFixed(2),
  };
}
