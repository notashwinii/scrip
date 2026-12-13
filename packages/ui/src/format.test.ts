import { describe, expect, it } from "vitest";
import { ApiError, toApiError } from "./api.js";
import {
  age,
  expiresIn,
  fileBadgeLabel,
  formatInviteCountdown,
  formatSize,
  sortFeed,
} from "./format.js";

describe("sortFeed", () => {
  it("puts pinned items first, then newest first, ties by id", () => {
    const sorted = sortFeed([
      { id: "01", pinned: false, createdAtMs: 100 },
      { id: "02", pinned: true, createdAtMs: 50 },
      { id: "03", pinned: false, createdAtMs: 200 },
      { id: "04", pinned: false, createdAtMs: 200 },
      { id: "05", pinned: true, createdAtMs: 70 },
    ]);
    expect(sorted.map((c) => c.id)).toEqual(["05", "02", "04", "03", "01"]);
  });

  it("does not change its input", () => {
    const items = [
      { id: "a", pinned: false, createdAtMs: 1 },
      { id: "b", pinned: false, createdAtMs: 2 },
    ];
    sortFeed(items);
    expect(items.map((i) => i.id)).toEqual(["a", "b"]);
  });
});

describe("age", () => {
  it("is compact and never negative", () => {
    expect(age(-5)).toBe("now");
    expect(age(59_999)).toBe("now");
    expect(age(60_000)).toBe("1m");
    expect(age(3_600_000)).toBe("1h");
    expect(age(2 * 86_400_000)).toBe("2d");
  });
});

describe("formatSize", () => {
  it("uses binary units", () => {
    expect(formatSize(0)).toBe("0 B");
    expect(formatSize(1023)).toBe("1023 B");
    expect(formatSize(1536)).toBe("1.5 KiB");
    expect(formatSize(5 * 1024 * 1024)).toBe("5.0 MiB");
    expect(formatSize(1024 ** 3)).toBe("1.0 GiB");
  });
});

describe("expiresIn", () => {
  it("counts down to expiry", () => {
    expect(expiresIn(10 * 86_400_000, 4 * 86_400_000)).toBe("expires in 6d");
    expect(expiresIn(1000, 2000)).toBe("expiring");
  });
});

describe("formatInviteCountdown", () => {
  it("formats minutes and padded seconds and clamps non-positive values", () => {
    expect(formatInviteCountdown(600)).toBe("10:00");
    expect(formatInviteCountdown(119)).toBe("1:59");
    expect(formatInviteCountdown(5.9)).toBe("0:05");
    expect(formatInviteCountdown(0)).toBe("0:00");
    expect(formatInviteCountdown(-5)).toBe("0:00");
    expect(formatInviteCountdown(Number.NaN)).toBe("0:00");
    expect(formatInviteCountdown(Number.POSITIVE_INFINITY)).toBe("0:00");
  });
});

describe("fileBadgeLabel", () => {
  it("extracts up to four alphanumeric uppercase chars or falls back to FILE", () => {
    expect(fileBadgeLabel("report.pdf")).toBe("PDF");
    expect(fileBadgeLabel("photo.jpeg")).toBe("JPEG");
    expect(fileBadgeLabel("archive.tar.gz")).toBe("GZ");
    expect(fileBadgeLabel("Makefile")).toBe("FILE");
    expect(fileBadgeLabel(".hidden")).toBe("FILE");
    expect(fileBadgeLabel("file.abcdef")).toBe("ABCD");
  });
});

describe("toApiError", () => {
  it("keeps the kind the native side reports", () => {
    const e = toApiError({ kind: "unreachable", message: "cannot reach scripd" });
    expect(e).toBeInstanceOf(ApiError);
    expect(e.kind).toBe("unreachable");
    expect(e.message).toBe("cannot reach scripd");
  });

  it("treats anything else as a plain failure", () => {
    expect(toApiError({ kind: "boom", message: "x" }).kind).toBe("failed");
    expect(toApiError("text error").message).toBe("text error");
    expect(toApiError(null).kind).toBe("failed");
    expect(toApiError(new Error("broken")).message).toBe("broken");
    const same = new ApiError("cancelled", "cancelled");
    expect(toApiError(same)).toBe(same);
  });
});
