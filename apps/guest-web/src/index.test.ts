import { describe, expect, it } from "vitest";
import { parseGuestFragment } from "./index.js";

describe("parseGuestFragment", () => {
  it("extracts valid 32-byte hex mailbox and 256-bit base64url key from URL hash", () => {
    const mailbox = "a".repeat(64);
    const key = `${"B".repeat(42)}A`;
    expect(parseGuestFragment(`#m=${mailbox}&k=${key}`)).toEqual({
      mailboxId: mailbox,
      keyBase64Url: key,
    });
  });

  it("accepts only canonical 32-byte keys", () => {
    const mailbox = "a".repeat(64);
    expect(parseGuestFragment(`#m=${mailbox}&k=${"B".repeat(44)}`)).toBeNull();
    expect(parseGuestFragment(`#m=${mailbox}&k=${"B".repeat(43)}`)).toBeNull();
    expect(parseGuestFragment(`#m=${mailbox}&k=${"B".repeat(42)}w`)).not.toBeNull();
  });

  it("rejects malformed mailbox ids or short keys", () => {
    expect(parseGuestFragment("#m=short&k=abc")).toBeNull();
    expect(parseGuestFragment("")).toBeNull();
  });
});
