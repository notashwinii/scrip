import { describe, expect, it } from "vitest";
import { ApiError, toApiError } from "./api.js";
import {
  INVITE_TTL_MS,
  age,
  avatarInitials,
  avatarTone,
  domainInitial,
  expiresIn,
  fileBadgeLabel,
  fileBadgeTone,
  formatInviteCountdown,
  formatSize,
  looksLikeCode,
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

describe("fileBadgeTone", () => {
  it("maps known file extensions to semantic badge tones", () => {
    expect(fileBadgeTone("boarding-pass.pdf")).toBe("pdf");
    expect(fileBadgeTone("shot.PNG")).toBe("image");
    expect(fileBadgeTone("backup.tar.gz")).toBe("archive");
    expect(fileBadgeTone("main.rs")).toBe("code");
    expect(fileBadgeTone("Cargo.toml")).toBe("code");
    expect(fileBadgeTone("README")).toBe("neutral");
  });
});

describe("avatarInitials", () => {
  it("extracts one or two uppercase initials, or nothing for the caller's glyph", () => {
    expect(avatarInitials("arch-laptop")).toBe("AL");
    expect(avatarInitials("pixel-8")).toBe("P8");
    expect(avatarInitials("Ashwini's MacBook")).toBe("AM");
    expect(avatarInitials("iPhone")).toBe("IP");
    expect(avatarInitials("x")).toBe("X");
    expect(avatarInitials("  --- ")).toBe("");
    expect(avatarInitials("")).toBe("");
    expect(avatarInitials("手机")).toBe("手机");
    expect(avatarInitials("Émile Zola")).toBe("ÉZ");
  });
});

describe("looksLikeCode", () => {
  it("treats indentation, braces, semicolons and shell prompts as code", () => {
    expect(looksLikeCode("line one\n  indented two")).toBe(true);
    expect(looksLikeCode("fn main() {\n  run();\n}")).toBe(true);
    expect(looksLikeCode("const x = 1;")).toBe(true);
    expect(looksLikeCode("$ cargo test")).toBe(true);
    expect(looksLikeCode("  $ ls")).toBe(true);
  });

  it("recognises shell commands without a prompt", () => {
    expect(
      looksLikeCode(
        "ssh -L 5432:localhost:5432 deploy@10.0.4.12\n# then: psql -h localhost -U app",
      ),
    ).toBe(true);
    expect(looksLikeCode("git status")).toBe(true);
    expect(looksLikeCode("sudo pacman -Syu")).toBe(true);
    expect(looksLikeCode("cd ~/projects/me")).toBe(true);
    expect(looksLikeCode("curl https://example.com")).toBe(true);
  });

  it("keeps ordinary prose in the sans face", () => {
    expect(looksLikeCode("meet me at the station at nine")).toBe(false);
    expect(looksLikeCode("wifi: fridge-5G / the password is on the fridge")).toBe(false);
    expect(looksLikeCode("buy milk; lemons")).toBe(false);
    expect(looksLikeCode("a; b")).toBe(false);
    expect(looksLikeCode("cat food is on the shelf")).toBe(false);
    expect(looksLikeCode("find the keys before you leave")).toBe(false);
    expect(looksLikeCode("make dinner at seven")).toBe(false);
    expect(looksLikeCode("")).toBe(false);
  });
});

describe("INVITE_TTL_MS", () => {
  it("matches the protocol's ten-minute ticket lifetime", () => {
    expect(INVITE_TTL_MS).toBe(10 * 60_000);
  });
});

describe("avatarTone", () => {
  it("hashes seeds deterministically into a curated hue set", () => {
    expect(avatarTone("")).toBe("indigo");
    expect(avatarTone("arch-laptop")).toBe("indigo");
    expect(avatarTone("pixel-8")).toBe("teal");
    expect(avatarTone("workstation")).toBe("amber");
    expect(avatarTone("ipad")).toBe("blue");
    // The same seed always gets the same hue; no random or time-based choice.
    expect(avatarTone("pixel-8")).toBe(avatarTone("pixel-8"));
    const hues = ["indigo", "blue", "teal", "green", "amber", "orange", "pink", "purple"];
    const seen = new Set(
      ["arch-laptop", "pixel-8", "iphone", "workstation", "server", "ipad"].map(avatarTone),
    );
    for (const hue of seen) {
      expect(hues).toContain(hue);
    }
    expect(seen.size).toBeGreaterThan(1);
  });
});

describe("domainInitial", () => {
  it("strips www and extracts the leading alphanumeric monogram", () => {
    expect(domainInitial("rust-lang.org")).toBe("R");
    expect(domainInitial("www.github.com")).toBe("G");
    expect(domainInitial("10.0.4.12")).toBe("1");
    expect(domainInitial("---")).toBe("W");
    expect(domainInitial("")).toBe("W");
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
