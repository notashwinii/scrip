import { readFileSync } from "node:fs";
import { describe, expect, it } from "vitest";

/**
 * WCAG 2.x contrast for every text pair the colour system defines.
 *
 * The token file is the source of truth for both apps, so this test reads it directly: both the
 * light `:root` and the dark `:root` inside the colour-scheme media query. Every foreground is
 * checked against every surface it is actually used on, at AA for normal text (4.5:1).
 *
 * The palette is monochrome plus one signal orange. The accent's bright value is an indicator,
 * so it is held to 3:1 against the canvas and fills; white label text on the darker accent fill
 * is held to 4.5:1. A second test rejects any raw colour value in the component CSS, so a hue
 * cannot creep back in outside the tokens.
 */

function luminance(hex: string): number {
  const value = hex.replace("#", "");
  const full =
    value.length === 3
      ? value
          .split("")
          .map((c) => `${c}${c}`)
          .join("")
      : value;
  const channels = [0, 2, 4].map((i) => Number.parseInt(full.slice(i, i + 2), 16) / 255);
  const linear = channels.map((c) => (c <= 0.04045 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4));
  const [r, g, b] = linear as [number, number, number];
  return 0.2126 * r + 0.7152 * g + 0.0722 * b;
}

function contrast(a: string, b: string): number {
  const first = luminance(a);
  const second = luminance(b);
  const high = Math.max(first, second);
  const low = Math.min(first, second);
  return (high + 0.05) / (low + 0.05);
}

function mix(accent: string, amount: number, base: string): string {
  const channels = (hex: string): [number, number, number] => {
    const value = hex.replace("#", "");
    return [0, 2, 4].map((i) => Number.parseInt(value.slice(i, i + 2), 16)) as [
      number,
      number,
      number,
    ];
  };
  const a = channels(accent);
  const b = channels(base);
  const out = a.map((channel, i) => Math.round(channel * amount + (b[i] ?? 0) * (1 - amount)));
  return `#${out.map((channel) => channel.toString(16).padStart(2, "0")).join("")}`;
}

/** Resolve a token value to a hex colour, following `var()` and `color-mix(in srgb, …)`. */
function resolve(value: string, tokens: Map<string, string>, depth = 0): string | undefined {
  if (depth > 8) {
    return undefined;
  }
  const trimmed = value.trim();
  if (/^#[0-9a-fA-F]{3,8}$/.test(trimmed)) {
    return trimmed;
  }
  const reference = /^var\(\s*(--[\w-]+)\s*\)$/.exec(trimmed);
  if (reference?.[1] !== undefined) {
    const next = tokens.get(reference[1]);
    return next === undefined ? undefined : resolve(next, tokens, depth + 1);
  }
  const mixed =
    /^color-mix\(in srgb,\s*var\(\s*(--[\w-]+)\s*\)\s*([\d.]+)%,\s*(#[0-9a-fA-F]{3,8})\s*\)$/i.exec(
      trimmed,
    );
  if (mixed?.[1] !== undefined && mixed[2] !== undefined && mixed[3] !== undefined) {
    const source = tokens.get(mixed[1]);
    const base = resolve(mixed[3], tokens, depth + 1);
    if (source === undefined || base === undefined) {
      return undefined;
    }
    const resolved = resolve(source, tokens, depth + 1);
    if (resolved === undefined) {
      return undefined;
    }
    return mix(resolved, Number(mixed[2]) / 100, base);
  }
  return undefined;
}

function readTokens(): { readonly light: Map<string, string>; readonly dark: Map<string, string> } {
  const css = readFileSync(new URL("../../../packages/ui/src/tokens.css", import.meta.url), "utf8");
  const blocks = [...css.matchAll(/:root\s*\{([^}]*)\}/g)].map((match) => match[1] ?? "");
  const parse = (block: string): Map<string, string> => {
    const map = new Map<string, string>();
    for (const line of block.split("\n")) {
      const match = /^\s*(--[\w-]+):\s*([^;]+);/.exec(line);
      if (match?.[1] !== undefined && match[2] !== undefined) {
        map.set(match[1], match[2].trim());
      }
    }
    return map;
  };
  const [light, dark] = blocks;
  if (light === undefined || dark === undefined) {
    throw new Error("tokens.css must define a light and a dark :root block");
  }
  return { light: parse(light), dark: parse(dark) };
}

/** Neutral text pairs: graphite foregrounds on every surface, plus the one monochrome tile. */
const TEXT_PAIRS: readonly (readonly [string, string])[] = [
  ["ink", "canvas"],
  ["ink", "surface"],
  ["ink", "surface-subtle"],
  ["ink", "surface-elevated"],
  ["ink", "control"],
  ["muted", "canvas"],
  ["muted", "surface"],
  ["muted", "surface-subtle"],
  ["muted", "surface-elevated"],
  ["muted", "control"],
  ["faint", "canvas"],
  ["faint", "surface"],
  ["faint", "control"],
  ["on-accent", "accent-fill"],
  ["on-accent", "accent-hover"],
  ["on-burn", "burn-fill"],
  ["ok", "canvas"],
  ["ok", "surface"],
  ["warn", "surface"],
  ["burn", "canvas"],
  ["burn", "surface"],
  ["burn", "surface-elevated"],
  ["tone-neutral-ink", "tone-neutral-bg"],
];

/** Indicators: the accent and the semantic dots need 3:1 against the surfaces they sit on. */
const UI_PAIRS: readonly (readonly [string, string])[] = [
  ["accent", "canvas"],
  ["accent", "surface"],
  ["accent", "surface-subtle"],
  ["accent", "surface-elevated"],
  ["accent", "control"],
  ["ok", "surface"],
  ["warn", "surface"],
];

function check(
  tokens: Map<string, string>,
  pairs: readonly (readonly [string, string])[],
  minimum: number,
  mode: string,
): string[] {
  const failures: string[] = [];
  for (const [foreground, background] of pairs) {
    const fg = resolve(tokens.get(`--${foreground}`) ?? "", tokens);
    const bg = resolve(tokens.get(`--${background}`) ?? "", tokens);
    if (fg === undefined || bg === undefined) {
      failures.push(`${mode}: missing --${foreground} or --${background}`);
      continue;
    }
    const ratio = contrast(fg, bg);
    if (ratio < minimum) {
      failures.push(
        `${mode}: ${foreground} on ${background} is ${ratio.toFixed(2)}:1 (needs ${minimum}:1)`,
      );
    }
  }
  return failures;
}

describe("colour contrast", () => {
  const { light, dark } = readTokens();

  it("meets AA for every neutral and semantic text pair in light mode", () => {
    expect(check(light, TEXT_PAIRS, 4.5, "light")).toEqual([]);
  });

  it("meets AA for every neutral and semantic text pair in dark mode", () => {
    expect(check(dark, TEXT_PAIRS, 4.5, "dark")).toEqual([]);
  });

  it("puts white label text above 4.5:1 on the accent button fill in both modes", () => {
    for (const [mode, tokens] of [
      ["light", light],
      ["dark", dark],
    ] as const) {
      const fill = resolve(tokens.get("--accent-fill") ?? "", tokens);
      expect(fill, mode).toBeDefined();
      expect(contrast("#ffffff", fill ?? "#000000"), mode).toBeGreaterThanOrEqual(4.5);
    }
  });

  it("keeps the accent dot and glyph above 3:1 on the canvas and card in both modes", () => {
    expect(check(light, UI_PAIRS, 3, "light")).toEqual([]);
    expect(check(dark, UI_PAIRS, 3, "dark")).toEqual([]);
  });

  it("allows no raw colour outside the token file in the component CSS", () => {
    const css = readFileSync(
      new URL("../../../packages/ui/src/components.css", import.meta.url),
      "utf8",
    );
    expect(css).not.toMatch(/#[0-9a-fA-F]{3,8}\b/);
    expect(css).not.toMatch(/\b(?:rgba?|hsla?|oklch|lab|lch)\(/i);
    // A named colour would bypass a hex check, so no colour-valued declaration may name one.
    const declarations = [
      ...css.matchAll(
        /(?:^|\n)\s*(?:color|background|background-color|fill|stroke|outline|outline-color)\s*:\s*([^;]+);/g,
      ),
    ].map((match) => match[1] ?? "");
    expect(declarations.length).toBeGreaterThan(20);
    for (const value of declarations) {
      expect(value, value).not.toMatch(
        /\b(?:white|black|red|blue|green|orange|amber|indigo|purple|pink|teal|yellow|brown|cyan|magenta|lime|navy|olive|maroon|gold|silver|violet|gray|grey)\b/i,
      );
    }
  });

  it("defines the same named colour tokens in both modes", () => {
    const colourKeys = (tokens: Map<string, string>): string[] =>
      [...tokens.entries()]
        .filter(([, value]) => resolve(value, tokens) !== undefined)
        .map(([name]) => name)
        .sort();
    expect(colourKeys(dark)).toEqual(colourKeys(light));
  });
});
