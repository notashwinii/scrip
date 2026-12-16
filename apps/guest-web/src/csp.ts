/**
 * The page's Content Security Policy. One policy string feeds both places it is enforced: the
 * `<meta>` tag added to the built page (see `vite.config.ts`) and the `Content-Security-Policy`
 * response header generated into `_headers` for Cloudflare Pages. A meta tag cannot carry
 * `frame-ancestors`, so only that directive is appended for the header.
 *
 * - Scripts, styles and the crypto worker load only from the page's own origin: no inline
 *   script, no `eval`, no third party.
 * - `connect-src` must allow the spool named in each room link, which is not known when the page
 *   is built, so it allows any `https:` origin plus plain-http loopback (local testing). Nothing
 *   secret is ever sent anywhere: the room key never leaves the page, and requests carry only
 *   signatures and ciphertext. Operators who serve the page for one spool can narrow this to
 *   that origin in their HTTP `Content-Security-Policy` header.
 * - Images only from the page and from `blob:` (previews of downloaded pictures).
 * - `frame-ancestors` cannot be set from a meta tag, so the host sends it in the response header
 *   instead; the page also refuses to render inside a frame (see `frame.ts`).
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

/** Directives that only a response header can enforce; browsers ignore them in a `<meta>` tag. */
export const HEADER_ONLY_POLICY = "frame-ancestors 'none'";

/** The policy as a host sends it: the meta policy plus the header-only directives. */
export const HEADER_CONTENT_SECURITY_POLICY = `${CONTENT_SECURITY_POLICY}; ${HEADER_ONLY_POLICY}`;

/**
 * Cloudflare Pages response headers for the whole site, generated from the policy above at build
 * time (`vite.config.ts`) and kept checked in at `public/_headers` so that it is reviewable. A
 * test fails if the two ever differ.
 *
 * `Strict-Transport-Security` is belt and braces: `.dev` is on the HSTS preload list.
 * `Referrer-Policy` matters here beyond the meta tag: room links carry the key after the `#`,
 * which is never sent to a server anyway, but no referrer should leave the page either.
 */
export const PAGES_HEADERS = `/*
  Content-Security-Policy: ${HEADER_CONTENT_SECURITY_POLICY}
  Referrer-Policy: no-referrer
  X-Content-Type-Options: nosniff
  X-Frame-Options: DENY
  Cross-Origin-Opener-Policy: same-origin
  Cross-Origin-Resource-Policy: same-origin
  Permissions-Policy: accelerometer=(), autoplay=(), browsing-topics=(), camera=(), display-capture=(), geolocation=(), gyroscope=(), hid=(), interest-cohort=(), magnetometer=(), microphone=(), midi=(), payment=(), publickey-credentials-get=(), screen-wake-lock=(), serial=(), usb=(), xr-spatial-tracking=()
  Strict-Transport-Security: max-age=63072000; includeSubDomains; preload

/assets/*
  Cache-Control: public, max-age=31536000, immutable

/
  Cache-Control: no-cache

/index.html
  Cache-Control: no-cache

/r/
  Cache-Control: no-cache

/r/index.html
  Cache-Control: no-cache
`;
