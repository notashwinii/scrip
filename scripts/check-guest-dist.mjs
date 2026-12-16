#!/usr/bin/env node
// Deployment gate for the guest page: the built directory must carry the generated headers, a
// CSP meta tag, and no inline script, style or event handler (the policy allows none of them).
import { readFileSync, readdirSync, statSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const root = fileURLToPath(new URL("..", import.meta.url));
const dist = join(root, "apps", "guest-web", "dist");
const problems = [];

const read = (path) => {
  try {
    return readFileSync(path, "utf8");
  } catch {
    problems.push(`missing ${path.slice(root.length)}`);
    return null;
  }
};

const headers = read(join(dist, "_headers"));
if (headers !== null) {
  for (const required of [
    "Content-Security-Policy:",
    "frame-ancestors 'none'",
    "Referrer-Policy: no-referrer",
    "X-Content-Type-Options: nosniff",
    "X-Frame-Options: DENY",
    "Strict-Transport-Security: max-age=63072000; includeSubDomains; preload",
    "/assets/*",
    "Cache-Control: public, max-age=31536000, immutable",
  ]) {
    if (!headers.includes(required)) problems.push(`_headers is missing ${required}`);
  }
}

const htmlFiles = [];
const walk = (dir) => {
  for (const name of readdirSync(dir)) {
    const path = join(dir, name);
    if (statSync(path).isDirectory()) walk(path);
    else if (name.endsWith(".html")) htmlFiles.push(path);
  }
};
try {
  walk(dist);
} catch {
  problems.push("missing apps/guest-web/dist");
}
if (htmlFiles.length === 0) problems.push("the build produced no HTML");

for (const path of htmlFiles) {
  const html = readFileSync(path, "utf8");
  const name = path.slice(root.length + 1);
  if (/<style\b/i.test(html)) problems.push(`${name} has an inline <style>`);
  if (/\sstyle\s*=/i.test(html)) problems.push(`${name} has a style attribute`);
  if (/\son[a-z]+\s*=/i.test(html)) problems.push(`${name} has an inline event handler`);
  for (const tag of html.match(/<script\b[^>]*>/gi) ?? []) {
    if (!/\bsrc\s*=/.test(tag)) problems.push(`${name} has an inline <script>`);
  }
  for (const tag of html.match(/<(?:script|link)\b[^>]*>/gi) ?? []) {
    if (/\b(?:src|href)\s*=\s*["']https?:/i.test(tag)) {
      problems.push(`${name} loads a third-party resource: ${tag}`);
    }
  }
  const meta = html.match(
    /<meta\s+http-equiv="Content-Security-Policy"\s+content="([^"]+)"\s*\/?>/i,
  );
  if (meta === null) {
    problems.push(`${name} has no Content-Security-Policy meta tag`);
  } else {
    const policy = meta[1] ?? "";
    if (!policy.includes("default-src 'none'") || !policy.includes("script-src 'self'")) {
      problems.push(`${name} has a weak Content-Security-Policy meta tag`);
    }
    if (headers !== null) {
      const sent = headers.match(/^\s*Content-Security-Policy:\s*(.+)$/m)?.[1]?.trim();
      if (sent !== `${policy}; frame-ancestors 'none'`) {
        problems.push("the header policy is not the meta policy plus frame-ancestors");
      }
    }
  }
}

if (problems.length > 0) {
  console.error("guest page dist check failed:");
  for (const problem of problems) console.error(`  - ${problem}`);
  process.exit(1);
}
console.log(`guest page dist check passed (${htmlFiles.length} HTML file(s))`);
