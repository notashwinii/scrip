import { writeFileSync } from "node:fs";
import { resolve } from "node:path";
import { defineConfig } from "vitest/config";
import { CONTENT_SECURITY_POLICY, PAGES_HEADERS } from "./src/csp.js";

/** Resolved by Vite before the build; `closeBundle` writes the generated headers there. */
let outDir = resolve("dist");

export default defineConfig({
  // Relative asset paths, so the page works from any directory (e.g. https://host/scrip/).
  base: "./",
  build: {
    target: "es2022",
    sourcemap: false,
    modulePreload: { polyfill: false },
    // The landing page at the root and the guest room page at /r/.
    rollupOptions: {
      input: {
        landing: resolve("index.html"),
        room: resolve("r/index.html"),
      },
    },
  },
  worker: { format: "es" },
  plugins: [
    {
      name: "scrip-csp",
      apply: "build",
      configResolved: (config) => {
        outDir = config.build.outDir;
      },
      transformIndexHtml: (html) =>
        html.replace(
          '<meta charset="utf-8" />',
          `<meta charset="utf-8" />\n    <meta http-equiv="Content-Security-Policy" content="${CONTENT_SECURITY_POLICY}" />`,
        ),
      // `public/_headers` is copied first; rewrite it from the same policy string so the header
      // and the meta tag cannot drift apart.
      closeBundle: () => {
        writeFileSync(resolve(outDir, "_headers"), PAGES_HEADERS);
      },
    },
  ],
  test: {
    include: ["src/**/*.test.ts"],
  },
});
