import { defineConfig } from "vitest/config";
import { CONTENT_SECURITY_POLICY } from "./src/csp.js";

export default defineConfig({
  // Relative asset paths, so the page works from any directory (e.g. https://host/scrip/).
  base: "./",
  build: {
    target: "es2022",
    sourcemap: false,
    modulePreload: { polyfill: false },
  },
  worker: { format: "es" },
  plugins: [
    {
      name: "scrip-csp",
      apply: "build",
      transformIndexHtml: (html) =>
        html.replace(
          '<meta charset="utf-8" />',
          `<meta charset="utf-8" />\n    <meta http-equiv="Content-Security-Policy" content="${CONTENT_SECURITY_POLICY}" />`,
        ),
    },
  ],
  test: {
    include: ["src/**/*.test.ts"],
  },
});
