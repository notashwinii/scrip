import "@scrip/ui/styles.css";
import { ErrorBoundary, type ScripApi, ScripApp, createMockApi } from "@scrip/ui";
import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import { createTauriApi, isAndroid } from "./tauriApi.js";

/**
 * Inside the app window the native side answers; in a plain browser during development (or
 * with `?mock`), an in-memory mock does: `?empty` starts with no clips, `?down` plays a
 * missing scripd.
 */
function chooseApi(): ScripApi | null {
  const params = new URLSearchParams(window.location.search);
  const native = "__TAURI_INTERNALS__" in window;
  if (import.meta.env.DEV && (!native || params.has("mock"))) {
    return createMockApi({
      seed: !params.has("empty"),
      unreachable: params.has("down"),
      latencyMs: 120,
    });
  }
  return native ? createTauriApi({ embedded: isAndroid(navigator.userAgent) }) : null;
}

const root = document.getElementById("root");
if (root !== null) {
  const api = chooseApi();
  createRoot(root).render(
    <StrictMode>
      {api === null ? (
        <p className="p-6">Open Scrip from its app window; this page needs the app around it.</p>
      ) : (
        <ErrorBoundary>
          <ScripApp api={api} />
        </ErrorBoundary>
      )}
    </StrictMode>,
  );
}
