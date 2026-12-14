import { readFileSync } from "node:fs";
import { describe, expect, it } from "vitest";

/**
 * WCAG 2.x contrast for every text pair the colour system defines.
 *
 * The token file is the source of truth for both apps, so this test reads it directly: both the
 * light `:root` and the dark `:root` inside the colour-scheme media query. Every foreground is
 * checked against every surface it is actually used on, at AA for normal text (4.5:1). The accent
 * fill, the focus ring and the semantic dots are UI boundaries, so they are held to 3:1.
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

function readTokens(): { readonly light: Map<string, string>; readonly dark: Map<string, string> } {
  const css = readFileSync(new URL("../../../packages/ui/src/tokens.css", import.meta.url), "utf8");
  const blocks = [...css.matchAll(/:root\s*\{([^}]*)\}/g)].map((match) => match[1] ?? "");
  const parse = (block: string): Map<string, string> => {
    const map = new Map<string, string>();
    for (const line of block.split("\n")) {
      const match = /^\s*(--[\w-]+):\s*(#[0-9a-fA-F]{3,8})\s*;/.exec(line);
      if (match?.[1] !== undefined && match[2] !== undefined) {
        map.set(match[1], match[2]);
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
  ["faint", "canvas"],
  ["faint", "surface"],
  ["faint", "control"],
  ["on-accent", "accent"],
  ["on-accent", "accent-hover"],
  ["on-burn", "burn-fill"],
  ["link", "canvas"],
  ["link", "surface"],
  ["burn", "canvas"],
  ["burn", "surface"],
  ["burn", "surface-elevated"],
  ["ok", "surface"],
  ["warn", "surface"],
  ["pin", "surface"],
  ["tone-link-ink", "tone-link-bg"],
  ["tone-text-ink", "tone-text-bg"],
  ["tone-pdf-ink", "tone-pdf-bg"],
  ["tone-image-ink", "tone-image-bg"],
  ["tone-code-ink", "tone-code-bg"],
  ["tone-archive-ink", "tone-archive-bg"],
  ["tone-neutral-ink", "tone-neutral-bg"],
  ["avatar-indigo-ink", "avatar-indigo-bg"],
  ["avatar-blue-ink", "avatar-blue-bg"],
  ["avatar-teal-ink", "avatar-teal-bg"],
  ["avatar-green-ink", "avatar-green-bg"],
  ["avatar-amber-ink", "avatar-amber-bg"],
  ["avatar-orange-ink", "avatar-orange-bg"],
  ["avatar-pink-ink", "avatar-pink-bg"],
  ["avatar-purple-ink", "avatar-purple-bg"],
  ["avatar-accent-ink", "avatar-accent-bg"],
  ["avatar-graphite-ink", "avatar-graphite-bg"],
];

const UI_PAIRS: readonly (readonly [string, string])[] = [
  ["accent", "canvas"],
  ["accent", "surface"],
  ["accent", "surface-elevated"],
  ["focus", "canvas"],
  ["focus", "surface"],
  ["focus", "surface-elevated"],
  ["ok", "surface"],
  ["warn", "surface"],
  ["burn", "surface"],
];

function check(
  tokens: Map<string, string>,
  pairs: readonly (readonly [string, string])[],
  minimum: number,
  mode: string,
): string[] {
  const failures: string[] = [];
  for (const [foreground, background] of pairs) {
    const fg = tokens.get(`--${foreground}`);
    const bg = tokens.get(`--${background}`);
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

  it("meets AA for every text pair in light mode", () => {
    expect(check(light, TEXT_PAIRS, 4.5, "light")).toEqual([]);
  });

  it("meets AA for every text pair in dark mode", () => {
    expect(check(dark, TEXT_PAIRS, 4.5, "dark")).toEqual([]);
  });

  it("meets 3:1 for the focus ring and semantic glyphs in both modes", () => {
    expect(check(light, UI_PAIRS, 3, "light")).toEqual([]);
    expect(check(dark, UI_PAIRS, 3, "dark")).toEqual([]);
  });

  it("defines the same named tokens in both modes", () => {
    expect([...dark.keys()].sort()).toEqual([...light.keys()].sort());
  });
});
