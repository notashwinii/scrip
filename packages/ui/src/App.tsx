import { useCallback, useEffect, useRef, useState } from "react";
import { type Device, type Item, type ScripApi, type Status, toApiError } from "./api.js";
import { Composer } from "./components/Composer.js";
import { Dialog } from "./components/Dialog.js";
import { Feed, describe } from "./components/Feed.js";
import { NoticeStack, useNotices } from "./components/Notices.js";
import { PairingDialog } from "./components/Pairing.js";
import { Scratchpad } from "./components/Scratchpad.js";
import { SettingsDialog } from "./components/Settings.js";
import { StatusBar } from "./components/StatusBar.js";
import { Walkthrough, walkthroughSeen } from "./components/Walkthrough.js";
import { trackFocusMode } from "./focus.js";
import { sortFeed } from "./format.js";

export interface ScripAppProps {
  readonly api: ScripApi;
  /**
   * How often the window refreshes while it is visible. The service has no push channel to
   * the window yet, so changes from other devices appear within one interval.
   */
  readonly pollMs?: number;
  readonly now?: () => number;
  /**
   * An invite a `scrip://pair/...` deep link opened. It only pre-fills the join form; the person
   * still presses Join and confirms the six-digit code. A device that already belongs to a mesh
   * ignores it: it has nothing to join.
   */
  readonly inviteFromLink?: string | null;
  /** Called once the invite above has been handed on, whether or not it was used. */
  readonly onInviteConsumed?: () => void;
}

type Connection =
  | { readonly state: "connecting" }
  | { readonly state: "down"; readonly message: string }
  | { readonly state: "up" };

/** The whole single-screen app, running against any {@link ScripApi}. */
export function ScripApp({
  api,
  pollMs = 2000,
  now = Date.now,
  inviteFromLink = null,
  onInviteConsumed,
}: ScripAppProps) {
  const [connection, setConnection] = useState<Connection>({ state: "connecting" });
  const [status, setStatus] = useState<Status | null>(null);
  const [devices, setDevices] = useState<readonly Device[] | null>(null);
  const [items, setItems] = useState<Item[] | null>(null);
  const [feedError, setFeedError] = useState<string | null>(null);
  const [query, setQuery] = useState("");
  const [pad, setPad] = useState<string | null>(null);
  const [dialog, setDialog] = useState<"pair" | "settings" | null>(null);
  /** Settings opens scrolled to the phone toggles when the tour asks for it. */
  const [settingsPhone, setSettingsPhone] = useState(false);
  const [linkInvite, setLinkInvite] = useState<string | null>(null);
  const [burning, setBurning] = useState<Item | null>(null);
  const [busy, setBusy] = useState<ReadonlySet<string>>(new Set());
  const [syncing, setSyncing] = useState(false);
  const [nowMs, setNowMs] = useState(now);
  const [walkthrough, setWalkthrough] = useState(false);
  const { notices, push } = useNotices();

  // A deep link only opens the join form; nothing runs until the person presses Join and the
  // six-digit code is confirmed (in a system dialog on phones). The device's pairing state is
  // waited for, and a device that is already in a mesh turns the link down rather than opening
  // a dialog over a pairing already under way.
  const handledLink = useRef<string | null>(null);
  /** The first-run tour gets one attempt, once the service is up. */
  const walkthroughTried = useRef(false);
  useEffect(() => {
    if (inviteFromLink === null || inviteFromLink.trim() === "") {
      handledLink.current = null;
      return;
    }
    // Every refresh brings a new status object; one link is acted on once.
    if (status === null || handledLink.current === inviteFromLink) {
      return;
    }
    handledLink.current = inviteFromLink;
    onInviteConsumed?.();
    if (status.paired) {
      push("This device is already in a mesh, so the invite was ignored");
      return;
    }
    setLinkInvite(inviteFromLink);
    setDialog("pair");
  }, [inviteFromLink, status, onInviteConsumed, push]);

  const query$ = useRef(query);
  const feedSeq = useRef(0);
  const composerInput = useRef<HTMLTextAreaElement>(null);
  /** Bumped around every scratchpad save, so a read that raced a save is discarded. */
  const padEpoch = useRef(0);
  const up = connection.state === "up";

  // One ring for keyboard users, none for a clicked text field (see `focus.ts`).
  useEffect(() => trackFocusMode(), []);

  // The first-run tour waits for the service, and never opens over a pairing prompt or an
  // invite that just arrived from a link.
  useEffect(() => {
    if (!up || status === null || walkthroughTried.current) {
      return;
    }
    walkthroughTried.current = true;
    if (dialog !== null || inviteFromLink !== null || walkthroughSeen()) {
      return;
    }
    setWalkthrough(true);
  }, [up, status, dialog, inviteFromLink]);

  const lost = useCallback((error: unknown): boolean => {
    const e = toApiError(error);
    if (e.kind === "unreachable") {
      setConnection({ state: "down", message: e.message });
      return true;
    }
    return false;
  }, []);

  const fail = useCallback(
    (error: unknown, what: string) => {
      const e = toApiError(error);
      if (!lost(e) && e.kind !== "cancelled") {
        push(`${what}: ${e.message}`, "error");
      }
    },
    [lost, push],
  );

  const openDevices = useCallback(() => {
    api.devices().then(setDevices, lost);
  }, [api, lost]);

  const loadFeed = useCallback(async () => {
    feedSeq.current += 1;
    const seq = feedSeq.current;
    const q = query$.current.trim();
    try {
      const list = await api.feed(q === "" ? undefined : q);
      if (seq === feedSeq.current) {
        setItems(sortFeed(list));
        setFeedError(null);
      }
    } catch (error) {
      if (seq === feedSeq.current && !lost(error)) {
        setFeedError(toApiError(error).message);
      }
    }
  }, [api, lost]);

  /** A refresh is running; ticks that come meanwhile are skipped, never queued. */
  const refreshing = useRef(false);

  const refresh = useCallback(async () => {
    if (refreshing.current) {
      return;
    }
    refreshing.current = true;
    const epoch = padEpoch.current;
    try {
      await Promise.all([
        api.status().then(setStatus, lost),
        loadFeed(),
        api.pad().then((text) => {
          if (epoch === padEpoch.current) {
            setPad(text);
          }
        }, lost),
      ]);
    } finally {
      refreshing.current = false;
    }
  }, [api, loadFeed, lost]);

  const connect = useCallback(async () => {
    setConnection({ state: "connecting" });
    try {
      setStatus(await api.connect());
      setConnection({ state: "up" });
    } catch (error) {
      setConnection({ state: "down", message: toApiError(error).message });
    }
  }, [api]);

  useEffect(() => {
    void connect();
  }, [connect]);

  // Load at once when connected, then keep fresh while the window is visible.
  useEffect(() => {
    if (!up) {
      return;
    }
    void refresh();
    const tick = () => {
      if (document.visibilityState === "visible") {
        setNowMs(now());
        void refresh();
      }
    };
    const timer = setInterval(tick, pollMs);
    document.addEventListener("visibilitychange", tick);
    return () => {
      clearInterval(timer);
      document.removeEventListener("visibilitychange", tick);
    };
  }, [up, pollMs, refresh, now]);

  // Searching: wait for a pause in typing; the initial load on connect runs in `refresh`.
  useEffect(() => {
    const prev = query$.current;
    query$.current = query;
    if (!up || query === prev) {
      return;
    }
    const timer = setTimeout(() => void loadFeed(), 150);
    return () => clearTimeout(timer);
  }, [query, up, loadFeed]);

  function mark(id: string, on: boolean) {
    setBusy((set) => {
      const next = new Set(set);
      if (on) {
        next.add(id);
      } else {
        next.delete(id);
      }
      return next;
    });
  }

  async function add(text: string): Promise<boolean> {
    try {
      await api.addText(text);
      void loadFeed();
      return true;
    } catch (error) {
      fail(error, "Not added");
      return false;
    }
  }

  async function addFiles(photos: boolean) {
    if (api.addFiles === undefined) {
      return;
    }
    try {
      const added = await api.addFiles(photos);
      if (added.length > 0) {
        push(added.length === 1 ? "File added" : `${added.length} files added`);
        void loadFeed();
      }
    } catch (error) {
      fail(error, "Not added");
    }
  }

  async function copy(text: string, what: string) {
    try {
      await api.copyText(text);
      push(`${what} copied`);
    } catch (error) {
      fail(error, "Not copied");
    }
  }

  async function open(url: string) {
    try {
      await api.openLink(url);
    } catch (error) {
      fail(error, "Not opened");
    }
  }

  async function save(item: Item) {
    if (api.saveFile === undefined) {
      return;
    }
    mark(item.id, true);
    try {
      const path = await api.saveFile(item.id);
      if (path !== null) {
        push(`Saved to ${path}`);
        void loadFeed();
      }
    } catch (error) {
      fail(error, "Not saved");
    } finally {
      mark(item.id, false);
    }
  }

  async function pin(item: Item, pinned: boolean) {
    mark(item.id, true);
    try {
      await api.pin(item.id, pinned);
      await loadFeed();
    } catch (error) {
      fail(error, pinned ? "Not pinned" : "Not unpinned");
    } finally {
      mark(item.id, false);
    }
  }

  async function burn(item: Item) {
    setBurning(null);
    mark(item.id, true);
    try {
      await api.burn(item.id);
      setItems((list) => list?.filter((i) => i.id !== item.id) ?? null);
      push("Burned on every device");
      void loadFeed();
    } catch (error) {
      fail(error, "Not burned");
    } finally {
      mark(item.id, false);
    }
  }

  const savePad = useCallback(
    async (text: string, base: string) => {
      padEpoch.current += 1;
      try {
        await api.setPad(text, base);
      } catch (error) {
        lost(error);
        throw error;
      } finally {
        padEpoch.current += 1;
      }
    },
    [api, lost],
  );

  async function sync() {
    setSyncing(true);
    try {
      const report = await api.sync();
      const reached = report.peers.filter((p) => p.reached).length;
      const total = report.peers.length;
      push(total === 0 ? "No other devices yet" : `Reached ${reached} of ${total} devices`);
      void refresh();
    } catch (error) {
      fail(error, "Sync failed");
    } finally {
      setSyncing(false);
    }
  }

  return (
    <div className="min-h-full">
      <StatusBar
        status={up ? status : null}
        query={query}
        syncing={syncing}
        offline={connection.state === "down"}
        devices={devices}
        onQuery={setQuery}
        onSync={() => void sync()}
        onPair={() => setDialog("pair")}
        onSettings={() => {
          setSettingsPhone(false);
          setDialog("settings");
        }}
        onOpenDevices={openDevices}
      />
      <main className="mx-auto flex max-w-[640px] flex-col gap-3 px-4 pt-4 pb-16">
        {connection.state === "connecting" && (
          <div className="flex flex-col items-center gap-4 py-16" aria-busy="true">
            <p className="m-0 text-[13px] text-muted">
              {api.embedded === true ? "Starting Scrip…" : "Connecting to scripd…"}
            </p>
          </div>
        )}
        {connection.state === "down" && (
          <Unreachable
            message={connection.message}
            embedded={api.embedded === true}
            onRetry={() => void connect()}
          />
        )}
        {up && (
          <>
            <Composer
              inputRef={composerInput}
              onAdd={add}
              onAddFiles={api.addFiles === undefined ? undefined : addFiles}
              offerPhotos={api.embedded === true}
            />
            <Scratchpad remote={pad} onSave={savePad} />
            <Feed
              items={items}
              query={query}
              nowMs={nowMs}
              error={feedError}
              busy={busy}
              onEmptyAction={() => composerInput.current?.focus()}
              onCopy={(text, what) => void copy(text, what)}
              onOpen={(url) => void open(url)}
              onSave={api.saveFile === undefined ? undefined : (item) => void save(item)}
              onPin={(item, pinned) => void pin(item, pinned)}
              onBurn={setBurning}
            />
          </>
        )}
      </main>

      {burning !== null && (
        <Dialog title="Burn this clip?" role="alertdialog" onClose={() => setBurning(null)}>
          <p className="mb-1 text-[15px] font-medium break-words text-ink">{describe(burning)}</p>
          <p className="mb-4 text-[13px] text-muted">Removed from every device permanently.</p>
          <div className="flex gap-2">
            <button type="button" className="btn btn-danger" onClick={() => void burn(burning)}>
              Burn
            </button>
            <button
              type="button"
              className="btn ml-auto"
              data-autofocus
              onClick={() => setBurning(null)}
            >
              Keep it
            </button>
          </div>
        </Dialog>
      )}

      {dialog === "pair" && status !== null && (
        <PairingDialog
          api={api}
          paired={status.paired}
          initialTicket={linkInvite ?? undefined}
          onClose={() => {
            setDialog(null);
            setLinkInvite(null);
          }}
          onPaired={() => void refresh()}
          onCopy={(text, what) => void copy(text, what)}
        />
      )}

      {dialog === "settings" && status !== null && (
        <SettingsDialog
          api={api}
          status={status}
          nowMs={nowMs}
          focusPhone={settingsPhone}
          onClose={() => {
            setDialog(null);
            setSettingsPhone(false);
          }}
          onCopy={(text, what) => void copy(text, what)}
          onChanged={(message) => {
            push(message);
            void refresh();
          }}
          onShowWalkthrough={() => {
            setDialog(null);
            setSettingsPhone(false);
            setWalkthrough(true);
          }}
        />
      )}

      {walkthrough && (
        <Walkthrough
          platform={api.embedded === true ? "phone" : "desktop"}
          onClose={() => setWalkthrough(false)}
          onFocusComposer={() => composerInput.current?.focus()}
          onOpenPairing={() => setDialog("pair")}
          onOpenSettings={() => {
            setSettingsPhone(true);
            setDialog("settings");
          }}
        />
      )}

      <NoticeStack notices={notices} />
    </div>
  );
}

function Unreachable({
  message,
  embedded,
  onRetry,
}: { readonly message: string; readonly embedded: boolean; readonly onRetry: () => void }) {
  if (embedded) {
    return (
      <section role="alert" className="card mt-6 p-5">
        <h2 className="mb-2 text-[15px] font-semibold text-ink">Scrip couldn’t open your clips</h2>
        <p className="mb-4 rounded-lg bg-surface-subtle px-3 py-2 font-mono text-[12px] break-words text-ink">
          {message}
        </p>
        <button type="button" className="btn btn-primary" onClick={onRetry} data-autofocus>
          Try again
        </button>
      </section>
    );
  }
  return (
    <section role="alert" className="card mt-6 p-5">
      <h2 className="mb-2 text-[15px] font-semibold text-ink">Scrip can’t reach scripd</h2>
      <p className="mb-3 rounded-lg bg-surface-subtle px-3 py-2 font-mono text-[12px] break-words text-ink">
        {message}
      </p>
      <p className="mb-4 text-[13px] text-muted">
        Start it with <code className="font-mono text-ink">scripd</code> or{" "}
        <code className="font-mono text-ink">systemctl --user enable --now scripd</code>, then try
        again.
      </p>
      <button type="button" className="btn btn-primary" onClick={onRetry} data-autofocus>
        Try again
      </button>
    </section>
  );
}
