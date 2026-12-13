import { describe, expect, it } from "vitest";
import { concat, u64be, utf8 } from "./bytes.js";
import {
  CardError,
  type GuestCard,
  MAX_CARD_FILE,
  MAX_CARD_NAME,
  MAX_CARD_TEXT,
  decodeCard,
  encodeCard,
  isValidLink,
  isValidMime,
  textCard,
} from "./card.js";
import { describeCard, safeHref } from "./describe.js";
import { MAX_ENVELOPE_PAYLOAD } from "./envelope.js";
import { sanitizeFileName } from "./names.js";

/** Builds raw card bytes by hand, including combinations an encoder would never produce. */
function raw(
  kind: number,
  name: Uint8Array,
  mime: Uint8Array,
  body: Uint8Array,
  version = 1,
): Uint8Array {
  const nameLen = new Uint8Array(2);
  new DataView(nameLen.buffer).setUint16(0, name.length, false);
  return concat(
    Uint8Array.of(version, kind),
    u64be(5),
    nameLen,
    name,
    Uint8Array.of(mime.length),
    mime,
    body,
  );
}

const file = (name: string, mime: string, bytes = new Uint8Array(3)): GuestCard => ({
  createdMs: 1,
  body: { kind: "file", name, mime, bytes },
});

describe("card decoding refuses hostile input", () => {
  it("rejects truncation at every length", () => {
    const good = encodeCard(file("a.txt", "text/plain"));
    for (let cut = 0; cut < 20; cut++) {
      expect(() => decodeCard(good.subarray(0, cut))).toThrow(CardError);
    }
  });

  it("rejects unknown versions and kinds, names on texts, bad UTF-8 and lying lengths", () => {
    const empty = new Uint8Array(0);
    expect(() => decodeCard(raw(1, empty, empty, utf8("hi"), 2))).toThrow(/version/);
    expect(() => decodeCard(raw(9, empty, empty, utf8("hi")))).toThrow(/kind/);
    expect(() => decodeCard(raw(1, utf8("x"), empty, utf8("hi")))).toThrow(/name/);
    expect(() => decodeCard(raw(2, empty, utf8("text/plain"), utf8("https://a")))).toThrow(/name/);
    expect(() => decodeCard(raw(1, empty, empty, Uint8Array.of(0xff, 0xfe)))).toThrow(/UTF-8/);
    expect(() => decodeCard(raw(3, Uint8Array.of(0xc3), empty, empty))).toThrow(/UTF-8/);
    const lying = raw(3, utf8("a"), empty, empty);
    lying[10] = 0xff;
    expect(() => decodeCard(lying)).toThrow(/truncated/);
  });

  it("rejects invalid fields", () => {
    const empty = new Uint8Array(0);
    expect(() => decodeCard(raw(1, empty, empty, empty))).toThrow(/empty/);
    expect(() =>
      decodeCard(raw(1, empty, empty, new Uint8Array(MAX_CARD_TEXT + 1).fill(97))),
    ).toThrow();
    for (const link of [
      "javascript:alert(1)",
      "data:text/html,<script>",
      "https://",
      "https://a b",
    ]) {
      expect(() => decodeCard(raw(2, empty, empty, utf8(link)))).toThrow(/link/);
    }
    expect(() => decodeCard(raw(3, empty, empty, empty))).toThrow(/name/);
    expect(() => decodeCard(raw(3, utf8("a"), utf8("text/html; charset=utf-8"), empty))).toThrow(
      /MIME/,
    );
    expect(() => encodeCard(file("n".repeat(MAX_CARD_NAME + 1), ""))).toThrow();
    expect(() => encodeCard(file("a", "", new Uint8Array(MAX_CARD_FILE + 1)))).toThrow(/large/);
  });

  it("keeps HTML in text as text", () => {
    const card = decodeCard(
      raw(1, new Uint8Array(0), new Uint8Array(0), utf8("<img src=x onerror=alert(1)>")),
    );
    expect(card.body).toEqual({ kind: "text", text: "<img src=x onerror=alert(1)>" });
    expect(describeCard(card).title).toBe("<img src=x onerror=alert(1)>");
  });

  it("the largest file card fits one envelope", () => {
    const big = file(
      "n".repeat(MAX_CARD_NAME),
      `a/${"b".repeat(125)}`,
      new Uint8Array(MAX_CARD_FILE),
    );
    expect(encodeCard(big).length).toBeLessThanOrEqual(MAX_ENVELOPE_PAYLOAD);
  });
});

describe("presentation of untrusted cards", () => {
  it("sanitizes names and never trusts claimed types for downloads", () => {
    const view = describeCard(file("..\\evil‮gnp.exe", "image/png"));
    expect(view.fileName).toBe("_evilgnp.exe");
    expect(view.title).toBe("_evilgnp.exe");
    expect(view.preview).toBe("image/png");
    expect(describeCard(file("a.svg", "image/svg+xml")).preview).toBeNull();
    expect(describeCard(file("a.html", "text/html")).preview).toBeNull();
    expect(describeCard(file("CON", "")).fileName).toBe("_CON");
  });

  it("makes only http(s) links clickable", () => {
    expect(safeHref("https://example.com/a?b")).toBe("https://example.com/a?b");
    expect(safeHref("javascript:alert(1)")).toBeNull();
    expect(safeHref("not a url")).toBeNull();
    const view = describeCard({
      createdMs: 0,
      body: { kind: "link", url: "https://example.com/‮x" },
    });
    expect(view.title).not.toContain("‮");
  });

  it("flattens control and bidi characters in titles", () => {
    const view = describeCard({ createdMs: 0, body: { kind: "text", text: "a\u001b[2J\nb‮c" } });
    expect(view.title).toBe("a [2J bc");
  });
});

describe("rules shared with Rust", () => {
  it("validate MIME types and links", () => {
    for (const ok of ["text/plain", "image/svg+xml", "application/vnd.ms-excel", "a/b"]) {
      expect(isValidMime(ok)).toBe(true);
    }
    for (const bad of [
      "",
      "text",
      "/plain",
      "text/",
      "Text/plain",
      "text/plain;x=y",
      "+a/b",
      "a/b/c",
    ]) {
      expect(isValidMime(bad)).toBe(false);
    }
    for (const ok of ["http://a", "HTTPS://example.com/x?y#z"]) expect(isValidLink(ok)).toBe(true);
    for (const bad of [
      "",
      "http://",
      "https:/x",
      "ftp://a",
      "data:text/html,x",
      "https://a\u0000b",
    ]) {
      expect(isValidLink(bad)).toBe(false);
    }
  });

  it("turn lone URLs into links and everything else into text", () => {
    expect(textCard(" https://example.com/x ", 1).body).toEqual({
      kind: "link",
      url: "https://example.com/x",
    });
    expect(textCard("see https://example.com", 1).body.kind).toBe("text");
    expect(() => textCard("   ", 1)).toThrow();
  });

  it("sanitize names idempotently", () => {
    for (const name of ["a/b", "CON.txt", "..", "x​y", "  .a. "]) {
      const once = sanitizeFileName(name);
      expect(sanitizeFileName(once)).toBe(once);
    }
  });
});
