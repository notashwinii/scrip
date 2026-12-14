/** The Scrip "Quarters" mark: two quarter-discs turned away from each other across a gap. */

const PRIMARY_QUARTER = "M123,123H39A84,84 0 0 1 123,39Z";
const SECONDARY_QUARTER = "M133,133H217A84,84 0 0 1 133,217Z";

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
      viewBox="0 0 256 256"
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

export interface ScripLogoProps {
  readonly className?: string;
  /** Size classes for the mark, e.g. `size-6`. */
  readonly markClassName?: string;
  /** Small trailing label, e.g. `Guest room`. */
  readonly subtitle?: string;
}

/** Horizontal lockup: mark plus the Scrip wordmark, with one accessible name. */
export function ScripLogo({ className = "", markClassName = "size-6", subtitle }: ScripLogoProps) {
  return (
    <span role="img" aria-label="Scrip" className={`inline-flex items-center gap-2 ${className}`}>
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
