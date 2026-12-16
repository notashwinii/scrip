import "@scrip/ui/styles.css";
import { ErrorBoundary, type ScripApi, ScripApp, createMockApi } from "@scrip/ui";
import { StrictMode, useCallback, useEffect, useState } from "react";
import { createRoot } from "react-dom/client";
import { createTauriApi, isMobile, watchInvites } from "./tauriApi.js";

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
  return native ? createTauriApi({ embedded: isMobile(navigator.userAgent) }) : null;
}

/**
 * On a phone, opens the join form when a `scrip://pair/...` link arrives. The link only fills
 * the form: the person still presses Join and confirms the six-digit code before anything joins.
 */
function DeepLinkApp({ api }: { readonly api: ScripApi }) {
  const [invite, setInvite] = useState<string | null>(null);
  const consumed = useCallback(() => setInvite(null), []);

  useEffect(() => {
    const stopped = new AbortController();
    let stop: (() => void) | undefined;
    void watchInvites((ticket) => setInvite(ticket), { signal: stopped.signal }).then(
      (unlisten) => {
        if (stopped.signal.aborted) {
          unlisten();
        } else {
          stop = unlisten;
        }
      },
      () => {
        // Events are unavailable outside the app; the window simply never gets a link.
      },
    );
    return () => {
      // StrictMode mounts twice; the first watch must not take the cold-start invite into a
      // callback whose window is already gone.
      stopped.abort();
      stop?.();
    };
  }, []);

  return <ScripApp api={api} inviteFromLink={invite} onInviteConsumed={consumed} />;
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
          {api.embedded === true ? <DeepLinkApp api={api} /> : <ScripApp api={api} />}
        </ErrorBoundary>
      )}
    </StrictMode>,
  );
}
