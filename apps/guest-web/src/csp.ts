/**
 * The page's Content Security Policy, added as a `<meta>` tag to the built page (see
 * `vite.config.ts`; the dev server injects styles inline, so it runs without one).
 *
 * - Scripts, styles and the crypto worker load only from the page's own origin: no inline
 *   script, no `eval`, no third party.
 * - `connect-src` must allow the spool named in each room link, which is not known when the page
 *   is built, so it allows any `https:` origin plus plain-http loopback (local testing). Nothing
 *   secret is ever sent anywhere: the room key never leaves the page, and requests carry only
 *   signatures and ciphertext. Operators who serve the page for one spool can narrow this to
 *   that origin in their HTTP `Content-Security-Policy` header.
 * - Images only from the page and from `blob:` (previews of downloaded pictures).
 * - `frame-ancestors` cannot be set from a meta tag; hosts should send
 *   `Content-Security-Policy: frame-ancestors 'none'` (and `Referrer-Policy: no-referrer`).
 */
export const CONTENT_SECURITY_POLICY = [
  "default-src 'none'",
  "script-src 'self'",
  "worker-src 'self'",
  "style-src 'self'",
  "img-src 'self' blob:",
  "connect-src https: http://localhost:* http://127.0.0.1:* http://[::1]:*",
  "manifest-src 'self'",
  "base-uri 'none'",
  "form-action 'none'",
].join("; ");
