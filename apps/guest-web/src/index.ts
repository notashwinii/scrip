export interface GuestFragmentParams {
  readonly mailboxId: string;
  readonly keyBase64Url: string;
}

/**
 * Parses `#m=<64-hex-mailbox>&k=<base64url-key>` strictly from a URL hash fragment
 * so room keys are never transmitted in HTTP query strings.
 */
export function parseGuestFragment(hash: string): GuestFragmentParams | null {
  const raw = hash.startsWith("#") ? hash.slice(1) : hash;
  const params = new URLSearchParams(raw);
  const mailboxId = params.get("m");
  const keyBase64Url = params.get("k");
  if (!mailboxId || !/^[0-9a-f]{64}$/i.test(mailboxId)) {
    return null;
  }
  // Exactly 32 bytes of unpadded base64url: 43 characters, the last carrying only 4 bits.
  if (!keyBase64Url || !/^[A-Za-z0-9_-]{42}[AEIMQUYcgkosw048]$/.test(keyBase64Url)) {
    return null;
  }
  return { mailboxId: mailboxId.toLowerCase(), keyBase64Url };
}
