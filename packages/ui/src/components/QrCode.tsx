import { generate } from "lean-qr";
import { useMemo } from "react";

/** The dark modules of `text`'s QR code as one SVG path, or `null` if it does not fit a code. */
export function qrPath(text: string): { size: number; d: string } | null {
  try {
    const code = generate(text);
    let d = "";
    for (let y = 0; y < code.size; y += 1) {
      for (let x = 0; x < code.size; x += 1) {
        if (code.get(x, y)) {
          d += `M${x} ${y}h1v1h-1z`;
        }
      }
    }
    return { size: code.size, d };
  } catch {
    return null;
  }
}

/** A QR code drawn as an SVG path (no markup strings, no images, nothing remote). */
export function QrCode({ text, label }: { readonly text: string; readonly label: string }) {
  const qr = useMemo(() => qrPath(text), [text]);
  if (qr === null) {
    return null;
  }
  const quiet = 3;
  const box = qr.size + quiet * 2;
  return (
    <svg
      role="img"
      aria-label={label}
      viewBox={`${-quiet} ${-quiet} ${box} ${box}`}
      shapeRendering="crispEdges"
      className="h-auto w-full max-w-[220px] rounded-lg bg-white"
    >
      <path d={qr.d} fill="#000000" />
    </svg>
  );
}
