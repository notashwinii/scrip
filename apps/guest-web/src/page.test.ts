import { readFileSync, readdirSync } from "node:fs";
import { fileBadgeLabel, formatSize, looksLikeCode } from "@scrip/ui/text";
import { describe, expect, it } from "vitest";
import { base64urlDecode, base64urlEncode, fromHex } from "./bytes.js";
import { CONTENT_SECURITY_POLICY, HEADER_CONTENT_SECURITY_POLICY, PAGES_HEADERS } from "./csp.js";
import { linkHost } from "./describe.js";
import {
  describeRemaining,
  formatCountdown,
  oneLine,
  progressRingState,
  shouldSubmitOnEnter,
  timerTone,
} from "./format.js";
import { FRAMED_NOTICE, frameRefusal, isFramed } from "./frame.js";
import { type KeyValue, RoomMemory, wipeExpired } from "./storage.js";

describe("countdown", () => {
  it("formats the time left", () => {
    expect(formatCountdown(0)).toBe("expired");
    expect(formatCountdown(-5)).toBe("expired");
    expect(formatCountdown(Number.NaN)).toBe("expired");
    expect(formatCountdown(9)).toBe("0:09");
    expect(formatCountdown(59.9)).toBe("0:59");
    expect(formatCountdown(3599)).toBe("59:59");
    expect(formatCountdown(3600)).toBe("1:00:00");
    expect(formatCountdown(86_400)).toBe("24:00:00");
  });

  it("describes it for screen readers", () => {
    expect(describeRemaining(0)).toBe("This room has expired.");
    expect(describeRemaining(30)).toBe("Less than a minute left.");
    expect(describeRemaining(60)).toBe("1 minute left.");
    expect(describeRemaining(3000)).toBe("50 minutes left.");
    expect(describeRemaining(3600)).toBe("1 hour left.");
    expect(describeRemaining(5460)).toBe("1 hour 31 minutes left.");
  });

  it("turns the timer amber under five minutes and red under one", () => {
    expect(timerTone(600)).toBe("neutral");
    expect(timerTone(5 * 60)).toBe("neutral");
    expect(timerTone(5 * 60 - 1)).toBe("warn");
    expect(timerTone(60)).toBe("warn");
    expect(timerTone(59)).toBe("critical");
    expect(timerTone(1)).toBe("critical");
    expect(timerTone(0)).toBe("critical");
    expect(timerTone(Number.NaN)).toBe("neutral");
  });

  it("formats sizes and one-line labels", () => {
    expect(formatSize(0)).toBe("0 B");
    expect(formatSize(1536)).toBe("1.5 KiB");
    expect(formatSize(25 * 1024 * 1024)).toBe("25.0 MiB");
    expect(oneLine("a\n\tb", 10)).toBe("a b");
    expect(oneLine("abcdef", 4)).toBe("abc…");
  });

  it("reserves the monospace face for text that reads as code", () => {
    expect(looksLikeCode("line one\n  indented two")).toBe(true);
    expect(looksLikeCode("fn main() {\n  run();\n}")).toBe(true);
    expect(looksLikeCode("$ cargo test")).toBe(true);
    expect(looksLikeCode("meet me at the station")).toBe(false);
    expect(looksLikeCode("buy milk; lemons")).toBe(false);
  });

  it("extracts display hosts safely without echoing invalid URLs", () => {
    expect(linkHost("https://www.rust-lang.org/learn")).toBe("rust-lang.org");
    expect(linkHost("https://example.com:8443/path")).toBe("example.com");
    expect(linkHost("http:///")).toBe("");
    expect(linkHost("not a url")).toBe("");
  });

  it("submits on Enter for fine pointers only unless Ctrl/Cmd is held", () => {
    const base = {
      key: "Enter",
      shiftKey: false,
      ctrlKey: false,
      metaKey: false,
      isComposing: false,
      keyCode: 13,
    };
    expect(shouldSubmitOnEnter(base, false)).toBe(true);
    expect(shouldSubmitOnEnter({ ...base, shiftKey: true }, false)).toBe(false);
    expect(shouldSubmitOnEnter({ ...base, isComposing: true }, false)).toBe(false);
    expect(shouldSubmitOnEnter({ ...base, keyCode: 229 }, false)).toBe(false);
    expect(shouldSubmitOnEnter(base, true)).toBe(false);
    expect(shouldSubmitOnEnter({ ...base, ctrlKey: true }, true)).toBe(true);
    expect(shouldSubmitOnEnter({ ...base, metaKey: true }, true)).toBe(true);
    expect(shouldSubmitOnEnter({ ...base, key: "a" }, false)).toBe(false);
  });
});

describe("fileBadgeLabel", () => {
  it("formats uppercase extensions and falls back cleanly", () => {
    expect(fileBadgeLabel("report.pdf")).toBe("PDF");
    expect(fileBadgeLabel("photo.jpeg")).toBe("JPEG");
    expect(fileBadgeLabel("archive.tar.gz")).toBe("GZ");
    expect(fileBadgeLabel("Makefile")).toBe("FILE");
    expect(fileBadgeLabel(".hidden")).toBe("FILE");
    expect(fileBadgeLabel("file.abcdef")).toBe("ABCD");
    expect(fileBadgeLabel("notes.txt!")).toBe("TXT");
  });
});

describe("progressRingState", () => {
  it("computes clamped percentages, SVG dashoffsets, and guards invalid inputs", () => {
    expect(progressRingState(0, 100, 100)).toEqual({ pct: 0, dashoffset: "100.00" });
    expect(progressRingState(50, 100, 100)).toEqual({ pct: 50, dashoffset: "50.00" });
    expect(progressRingState(100, 100, 100)).toEqual({ pct: 100, dashoffset: "0.00" });
    expect(progressRingState(-5, 100, 100)).toEqual({ pct: 0, dashoffset: "100.00" });
    expect(progressRingState(150, 100, 100)).toEqual({ pct: 100, dashoffset: "0.00" });
    expect(progressRingState(Number.NaN, 100, 100)).toBeNull();
    expect(progressRingState(10, 0, 100)).toBeNull();
    expect(progressRingState(10, -1, 100)).toBeNull();
    expect(progressRingState(10, 100, Number.NaN)).toBeNull();
  });
});

describe("bytes", () => {
  it("round-trips base64url and refuses garbage", () => {
    const bytes = Uint8Array.from({ length: 33 }, (_, i) => 255 - i);
    expect(base64urlDecode(base64urlEncode(bytes))).toEqual(bytes);
    expect(base64urlDecode("a+b")).toBeNull();
    expect(base64urlDecode("a")).toBeNull();
    expect(() => fromHex("abc")).toThrow();
    expect(() => fromHex("zz")).toThrow();
  });
});

class MapStore implements KeyValue {
  readonly map = new Map<string, string>();
  get length(): number {
    return this.map.size;
  }
  key(i: number): string | null {
    return [...this.map.keys()][i] ?? null;
  }
  getItem(k: string): string | null {
    return this.map.get(k) ?? null;
  }
  setItem(k: string, v: string): void {
    this.map.set(k, v);
  }
  removeItem(k: string): void {
    this.map.delete(k);
  }
}

describe("local memory", () => {
  it("remembers only envelope ids, and wipes rooms once they expire", () => {
    const store = new MapStore();
    const id = "ab".repeat(32);
    const room = new RoomMemory(store, "cd".repeat(32), 1000);
    room.remember(id);
    room.remember("not an id");
    expect(room.mine()).toEqual(new Set([id]));
    const saved = [...store.map.values()].join();
    expect(saved).not.toMatch(/k=|key/i);
    store.setItem("unrelated", "keep");
    store.setItem("scrip-guest:garbage", "{not json");
    expect(wipeExpired(store, 999)).toBe(1);
    expect(room.mine().size).toBe(1);
    expect(wipeExpired(store, 1000)).toBe(1);
    expect(room.mine().size).toBe(0);
    expect(store.getItem("unrelated")).toBe("keep");
    expect(new RoomMemory(null, "x", 1).mine().size).toBe(0);
  });
});

describe("page hardening", () => {
  it("has a strict content security policy", () => {
    const directives = new Map(
      CONTENT_SECURITY_POLICY.split(";").map((d) => {
        const [name, ...values] = d.trim().split(/\s+/);
        return [name ?? "", values] as const;
      }),
    );
    expect(directives.get("default-src")).toEqual(["'none'"]);
    expect(directives.get("script-src")).toEqual(["'self'"]);
    expect(directives.get("style-src")).toEqual(["'self'"]);
    expect(directives.get("worker-src")).toEqual(["'self'"]);
    expect(directives.get("base-uri")).toEqual(["'none'"]);
    expect(CONTENT_SECURITY_POLICY).not.toMatch(/unsafe-|(^|\s)\*(\s|;|$)|data:/);
    for (const source of directives.get("connect-src") ?? []) {
      expect(
        source === "https:" || /^http:\/\/(localhost|127\.0\.0\.1|\[::1\]):\*$/.test(source),
      ).toBe(true);
    }
  });

  it("renders from the app's shared tokens and component classes", () => {
    const css = readFileSync(new URL("./styles.css", import.meta.url), "utf8");
    expect(css).toContain('@import "@scrip/ui/tokens.css"');
    expect(css).toContain('@import "@scrip/ui/components.css"');
    // No local copies of the tokens: colour, type and radius values live in packages/ui.
    expect(css).not.toMatch(/--(?:canvas|surface|ink|muted|line|accent|focus)\s*:/);
    expect(css).not.toMatch(/--text-\d+\s*:/);
  });

  it("shows one keyboard-only composer ring", () => {
    const read = (path: string): string => readFileSync(new URL(path, import.meta.url), "utf8");
    const shared = read("../../../packages/ui/src/components.css");
    // The ring sits on the surface, and only while focus came from the keyboard.
    expect(shared).toMatch(/html:not\(\[data-focus-mode="pointer"\]\)[^{]*:has\(:focus-visible\)/);
    expect(shared).toMatch(/@supports not selector\(:has\(\*\)\)/);
    // The guest page's unlayered global ring must not outline the inner control too.
    expect(read("./styles.css")).toContain(".composer-surface :focus-visible");
  });

  it("keeps every field at 16px on touch and small screens without disabling zoom", () => {
    const read = (path: string): string => readFileSync(new URL(path, import.meta.url), "utf8");
    // iOS zooms a focused field under 16px, so both the shared components and the landing
    // page raise inputs, textareas and selects on touch and narrow screens.
    for (const css of ["../../../packages/ui/src/components.css", "./landing/landing.css"]) {
      const source = read(css);
      expect(source, css).toMatch(/@media \(pointer: coarse\), \(max-width: 40rem\)/);
      expect(source, css).toMatch(/font-size:\s*max\(16px, 1em\)/);
    }
    // The shared rule must sit outside every cascade layer: a utility class like `text-[12px]`
    // lives in a later layer and would otherwise override it (the invite field did).
    const shared = read("../../../packages/ui/src/components.css").replace(/\/\*[\s\S]*?\*\//g, "");
    const rule = shared.indexOf("max(16px, 1em) !important");
    expect(rule).toBeGreaterThan(-1);
    let depth = 0;
    for (const ch of shared.slice(
      0,
      shared.lastIndexOf("@media (pointer: coarse), (max-width: 40rem)", rule),
    )) {
      if (ch === "{") depth += 1;
      if (ch === "}") depth -= 1;
    }
    expect(depth).toBe(0);
    // Pinch-zoom stays available: no maximum-scale and no user-scalable=no.
    for (const page of ["../r/index.html", "../index.html"]) {
      expect(read(page), page).not.toMatch(/maximum-scale|user-scalable=no/i);
    }
  });

  it("never parses room content as HTML and makes no third-party requests", () => {
    const dir = new URL(".", import.meta.url);
    for (const name of readdirSync(dir)) {
      if (!name.endsWith(".ts") || name.endsWith(".test.ts")) continue;
      const source = readFileSync(new URL(name, dir), "utf8");
      expect(source, name).not.toMatch(
        /innerHTML|outerHTML|insertAdjacentHTML|document\.write|eval\(|new Function/,
      );
      // No hard-coded remote origins: the only server the page talks to is the link's spool.
      expect(source, name).not.toMatch(
        /["'`]https?:\/\/(?!localhost|127\.0\.0\.1|\[::1\])[a-z0-9]/i,
      );
    }
    const html = readFileSync(new URL("../r/index.html", import.meta.url), "utf8");
    expect(html).toContain('name="referrer" content="no-referrer"');
    expect(html).not.toMatch(/<script(?![^>]*src="\/src\/main\.ts")/);
    // The timer is plain tabular text (no box or pill) and Leave is a red text button.
    expect(html).toContain('id="timer" class="countdown-time"');
    expect(html).not.toContain("countdown-pill");
    expect(html).toContain('id="leave" type="button" class="btn btn-quiet leave-button"');
  });

  it("keeps every surface flat: no dividers, no shadows", () => {
    const read = (path: string): string => readFileSync(new URL(path, import.meta.url), "utf8");
    const shared = read("../../../packages/ui/src/components.css");
    const tokens = read("../../../packages/ui/src/tokens.css");
    const guest = read("./styles.css");
    for (const css of [shared, guest]) {
      expect(css).not.toMatch(/box-shadow\s*:/);
      expect(css).not.toMatch(/drop-shadow\s*\(/);
      expect(css).not.toMatch(/border\s*:\s*[1-9]/);
      expect(css).not.toMatch(/border-(?:top|right|bottom|left)\s*:\s*[1-9]/);
    }
    expect(tokens).not.toMatch(/--(?:line|shadow)-/);
  });
});

/** Parses a Cloudflare Pages `_headers` file into a map of path pattern → header → value. */
function headerRules(text: string): Map<string, Map<string, string>> {
  const rules = new Map<string, Map<string, string>>();
  let current: Map<string, string> | null = null;
  for (const line of text.split("\n")) {
    if (line.trim() === "") {
      current = null;
      continue;
    }
    if (!line.startsWith(" ")) {
      current = new Map();
      rules.set(line.trim(), current);
      continue;
    }
    const at = line.indexOf(":");
    if (current !== null && at > 0) {
      current.set(line.slice(0, at).trim(), line.slice(at + 1).trim());
    }
  }
  return rules;
}

describe("hosting", () => {
  it("derives the response-header policy from the meta policy", () => {
    expect(HEADER_CONTENT_SECURITY_POLICY.split("; ")).toEqual([
      ...CONTENT_SECURITY_POLICY.split("; "),
      "frame-ancestors 'none'",
    ]);
    // A meta tag cannot enforce frame-ancestors, so it must not advertise it.
    expect(CONTENT_SECURITY_POLICY).not.toContain("frame-ancestors");
  });

  it("keeps the checked-in Cloudflare headers identical to the generated ones", () => {
    const checkedIn = readFileSync(new URL("../public/_headers", import.meta.url), "utf8");
    expect(checkedIn).toBe(PAGES_HEADERS);
    const rules = headerRules(checkedIn);
    const site = rules.get("/*");
    expect(site?.get("Content-Security-Policy")).toBe(HEADER_CONTENT_SECURITY_POLICY);
    expect(site?.get("Referrer-Policy")).toBe("no-referrer");
    expect(site?.get("X-Content-Type-Options")).toBe("nosniff");
    expect(site?.get("X-Frame-Options")).toBe("DENY");
    expect(site?.get("Cross-Origin-Opener-Policy")).toBe("same-origin");
    expect(site?.get("Cross-Origin-Resource-Policy")).toBe("same-origin");
    expect(site?.get("Strict-Transport-Security")).toBe(
      "max-age=63072000; includeSubDomains; preload",
    );
    const permissions = site?.get("Permissions-Policy") ?? "";
    for (const feature of ["camera", "microphone", "geolocation", "usb", "payment"]) {
      expect(permissions, feature).toContain(`${feature}=()`);
    }
    expect(permissions).toContain("interest-cohort=()");
    expect(permissions).not.toContain("*");
    expect(rules.get("/assets/*")?.get("Cache-Control")).toBe(
      "public, max-age=31536000, immutable",
    );
    expect(rules.get("/")?.get("Cache-Control")).toBe("no-cache");
    expect(rules.get("/index.html")?.get("Cache-Control")).toBe("no-cache");
    expect(rules.get("/r/")?.get("Cache-Control")).toBe("no-cache");
    expect(rules.get("/r/index.html")?.get("Cache-Control")).toBe("no-cache");
  });

  it("refuses to open a room when another page embeds it", () => {
    const inner = {};
    expect(isFramed({ top: inner, self: inner })).toBe(false);
    expect(isFramed({ top: {}, self: inner })).toBe(true);
    expect(frameRefusal({ top: inner, self: inner })).toBeNull();
    expect(frameRefusal({ top: {}, self: inner })).toBe(FRAMED_NOTICE);
    // The guard runs before the room is started, and explains itself in the page.
    const source = readFileSync(new URL("./main.ts", import.meta.url), "utf8");
    const guard = source.indexOf("frameRefusal(window)");
    expect(guard).toBeGreaterThan(0);
    expect(guard).toBeLessThan(source.lastIndexOf("start()"));
    expect(source).toContain('showOnly("nolink")');
    expect(source).toContain('byId("nolink-reason").textContent = refusal');
  });
});
