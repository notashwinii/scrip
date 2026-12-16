import { describe, expect, it } from "vitest";
import { base64urlEncode } from "./bytes.js";
import { LinkError, buildLink, linkFragment, parseLink, parseSpoolUrl } from "./link.js";

const key = Uint8Array.from({ length: 32 }, (_, i) => i);
const k = base64urlEncode(key);
const link = { key, expiresAt: 1_800_003_600, spool: "https://spool.example.com" };

describe("room links", () => {
  it("keep the key in the fragment only", () => {
    const url = buildLink("https://guest.example/app/?q=1#old", link);
    const [page, fragment] = url.split("#");
    expect(page).toBe("https://guest.example/app/?q=1");
    expect(page).not.toContain(k);
    expect(fragment).toBe(linkFragment(link));
    expect(new URL(url).search).not.toContain(k);
  });

  it("parse a whole link, a fragment, or a hash, ignoring unknown parameters", () => {
    for (const input of [
      buildLink("https://g/", link),
      linkFragment(link),
      `#${linkFragment(link)}&x=1&&`,
    ]) {
      const parsed = parseLink(input);
      expect(parsed.key).toEqual(key);
      expect(parsed.expiresAt).toBe(link.expiresAt);
      expect(parsed.spool).toBe(link.spool);
    }
  });

  it("refuse bad or ambiguous links", () => {
    const s = encodeURIComponent("https://a");
    for (const bad of [
      "",
      `${linkFragment(link)}&k=${k}`,
      `e=1&s=${s}`,
      `k=${k}&s=${s}`,
      `k=${k}&e=1`,
      `k=${k}&e=-1&s=${s}`,
      `k=${k}&e=1x&s=${s}`,
      `k=${k}&e=1&s=ftp%3A%2F%2Fa`,
      `k=${k}&e=1&s=javascript%3Aalert(1)`,
      `k=${k}&e=1&s=https%3A%2F%2Fa%23b`,
      `k=${k}&e=1&s=https%3A%2F%2Fa%20b`,
      `k=${k}&e=1&s=%ZZ`,
      `k=${k}&e=1&s=%FF`,
      `k=short&e=1&s=${s}`,
      `k=${"A".repeat(42)}B&e=1&s=${s}`,
      `k=${k}=&e=1&s=${s}`,
    ]) {
      expect(() => parseLink(bad), bad).toThrow(LinkError);
    }
  });
});

describe("spool URLs", () => {
  it("bind the port into the audience unless it is the scheme default", () => {
    expect(parseSpoolUrl("https://Spool.Example.com:8443/base/")).toEqual({
      base: "https://spool.example.com:8443/base",
      audience: "spool.example.com:8443",
    });
    expect(parseSpoolUrl("https://spool.example.com/base").audience).toBe("spool.example.com");
    expect(parseSpoolUrl("https://spool.example.com:443").audience).toBe("spool.example.com");
    expect(parseSpoolUrl("https://spool.example.com:443/base/").audience).toBe("spool.example.com");
  });

  it("allow plain http to loopback only when the page is also on loopback", () => {
    expect(parseSpoolUrl("http://127.0.0.1:8787", "127.0.0.1").audience).toBe("127.0.0.1:8787");
    expect(parseSpoolUrl("http://localhost:1", "localhost").base).toBe("http://localhost:1");
    expect(parseSpoolUrl("http://[::1]:9", "[::1]").audience).toBe("[::1]:9");
    for (const bad of ["http://127.0.0.1:8787", "http://localhost:1", "http://[::1]:9"]) {
      expect(() => parseSpoolUrl(bad), bad).toThrow(LinkError);
      expect(() => parseSpoolUrl(bad, "guest.example.com"), bad).toThrow(LinkError);
    }
    for (const bad of [
      "http://spool.example.com",
      "ftp://a",
      "https://u:p@a",
      "https://a/?x=1",
      "https://a/#x",
      "nope",
    ]) {
      expect(() => parseSpoolUrl(bad), bad).toThrow(LinkError);
    }
  });
});
