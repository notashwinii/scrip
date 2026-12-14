/** The Scrip "Quarters" mark: two quarter-discs turned away from each other across a gap. */

const PRIMARY_QUARTER = "M123,123H39A84,84 0 0 1 123,39Z";
const SECONDARY_QUARTER = "M133,133H217A84,84 0 0 1 133,217Z";

/**
 * The ink spans 39..217 in the 256 box. Interface marks crop to it so they sit flush with
 * text and the content column; icons and favicons keep the full `0 0 256 256` square.
 */
const UI_VIEW_BOX = "39 39 178 178";

export interface ScripMarkProps {
  readonly className?: string;
  /**
   * Accessible name. Without one the mark is decorative, so it is hidden from screen readers
   * when it sits next to the wordmark.
   */
  readonly title?: string;
}

/** Just the mark. The primary quarter follows the text colour; the second uses the muted token. */
export function ScripMark({ className, title }: ScripMarkProps) {
  return (
    <svg
      viewBox={UI_VIEW_BOX}
      className={className}
      role={title === undefined ? undefined : "img"}
      aria-label={title}
      aria-hidden={title === undefined ? true : undefined}
      focusable="false"
    >
      <path d={PRIMARY_QUARTER} fill="currentColor" />
      <path d={SECONDARY_QUARTER} className="logo-secondary" />
    </svg>
  );
}

/** A neutral device outline, for a name with no usable initials. */
export function DeviceGlyph({ className }: { readonly className?: string }) {
  return (
    <svg aria-hidden="true" viewBox="0 0 16 16" className={className} fill="none" focusable="false">
      <rect
        x="4.75"
        y="2.25"
        width="6.5"
        height="11.5"
        rx="1.75"
        stroke="currentColor"
        strokeWidth="1.2"
      />
      <path d="M7.5 11.5h1" stroke="currentColor" strokeWidth="1.2" strokeLinecap="round" />
    </svg>
  );
}

export interface ScripLogoProps {
  readonly className?: string;
  /** Size classes for the mark, e.g. `size-6`. */
  readonly markClassName?: string;
  /** Small trailing label, e.g. `Guest room`. */
  readonly subtitle?: string;
}

/** Horizontal lockup: mark plus the Scrip wordmark, with one accessible name. */
export function ScripLogo({
  className = "",
  markClassName = "size-[18px]",
  subtitle,
}: ScripLogoProps) {
  return (
    <span role="img" aria-label="Scrip" className={`inline-flex items-center gap-1.5 ${className}`}>
      <ScripMark className={`${markClassName} shrink-0`} />
      <span
        aria-hidden="true"
        className="text-[17px] leading-none font-semibold tracking-[-0.035em] text-ink"
      >
        Scrip
      </span>
      {subtitle !== undefined && (
        <span aria-hidden="true" className="text-[13px] leading-none font-medium text-muted">
          {subtitle}
        </span>
      )}
    </span>
  );
}
