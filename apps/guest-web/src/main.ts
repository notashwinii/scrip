/**
 * The guest page. It reads the room key from the URL fragment (never sent to any server), shows
 * the room's items with a live countdown, polls for new ones every few seconds while visible, and
 * sends text and files back, all sealed in the browser.
 *
 * The fragment stays in the address bar so a reload or a re-shared link keeps working. "Leave
 * this room" (and expiry) drops it from the current page, but the browser's history (and any
 * history sync) still holds the link until the person clears it; the page says so.
 */

import "./styles.css";
import { viewForBlob } from "./bytes.js";
import { type GuestCard, MAX_CARD_FILE, MAX_CARD_TEXT, isValidMime, textCard } from "./card.js";
import { CancelledError, type CryptoOps, inlineCrypto, workerCrypto } from "./crypto.js";
import { describeCard } from "./describe.js";
import { byId, h } from "./dom.js";
import { describeRemaining, formatCountdown, formatSize } from "./format.js";
import { LinkError, parseLink } from "./link.js";
import { sanitizeFileName } from "./names.js";
import { Room, type RoomItem } from "./room.js";
import { SpoolError, type UploadStage, xhrPut } from "./spool.js";
import { browserStorage, wipeExpired } from "./storage.js";

const POLL_MS = 5000;
/** How the page states the size cap (25 MiB minus a little room for the item's header). */
const CAP_TEXT = "just under 25 MiB";

function nowSecs(): number {
  return Math.floor(Date.now() / 1000);
}

function errorText(e: unknown): string {
  if (e instanceof SpoolError || e instanceof LinkError || e instanceof CancelledError) {
    return e.message;
  }
  return e instanceof Error ? e.message : "Something went wrong.";
}

function makeCrypto(): CryptoOps {
  if (typeof Worker === "undefined") return inlineCrypto;
  return workerCrypto(
    () => new Worker(new URL("./crypto.worker.ts", import.meta.url), { type: "module" }),
  );
}

const status = byId<HTMLParagraphElement>("status");
function say(text: string): void {
  status.textContent = text;
}

type Panel = "room" | "nolink" | "expired" | "closed";
function showOnly(id: Panel): void {
  for (const panel of ["room", "nolink", "expired", "closed"]) {
    byId(panel).hidden = panel !== id;
  }
}

function dropFragment(): void {
  history.replaceState(null, "", `${location.pathname}${location.search}`);
}

const storage = browserStorage();
wipeExpired(storage, nowSecs());

function start(): void {
  if (location.hash.length <= 1) {
    showOnly("nolink");
    return;
  }
  const list = byId<HTMLUListElement>("items");
  const empty = byId<HTMLParagraphElement>("empty");
  const uploads = byId<HTMLUListElement>("uploads");
  const timer = byId<HTMLSpanElement>("timer");
  const timerText = byId<HTMLSpanElement>("timer-text");
  const timers: ReturnType<typeof setInterval>[] = [];
  /** Picture previews, created once per item on request and revoked when it goes. */
  const previews = new Map<string, string>();
  let stopped = false;
  let lastRender = "";
  let refreshing = false;

  let room: Room;
  try {
    room = new Room(parseLink(location.hash), {
      crypto: makeCrypto(),
      storage,
      put: xhrPut,
      onChange: () => render(),
      onProgress: (id, fraction) => {
        const bar = list.querySelector<HTMLProgressElement>(
          `progress[data-item="${CSS.escape(id)}"]`,
        );
        if (bar) bar.value = Math.round(fraction * 100);
      },
    });
  } catch (e) {
    showOnly("nolink");
    byId("nolink-reason").textContent = `This link does not work: ${errorText(e)}`;
    return;
  }
  showOnly("room");
  byId("spool").textContent = room.spool.audience;

  function stop(): void {
    stopped = true;
    for (const t of timers.splice(0)) clearInterval(t);
    for (const url of previews.values()) URL.revokeObjectURL(url);
    previews.clear();
  }

  function leave(panel: Panel, reason?: string): void {
    stop();
    room.leave();
    dropFragment();
    showOnly(panel);
    if (reason) byId("nolink-reason").textContent = reason;
  }

  function actions(children: HTMLElement[]): HTMLDivElement {
    return h("div", { className: "actions" }, children);
  }

  function copyButton(text: string, label: string, id: string): HTMLButtonElement {
    return h("button", {
      text: label,
      attrs: { type: "button", "data-focus": `copy-${label}-${id}` },
      onClick: () => {
        navigator.clipboard.writeText(text).then(
          () => say("Copied."),
          () => say("Copying is not allowed here; select the text instead."),
        );
      },
    });
  }

  function download(bytes: Uint8Array, name: string): void {
    // Always as an opaque download, whatever type the sender claimed: never opened in the page.
    const url = URL.createObjectURL(
      new Blob([viewForBlob(bytes)], { type: "application/octet-stream" }),
    );
    const a = h("a", { attrs: { href: url, download: sanitizeFileName(name) } });
    document.body.append(a);
    a.click();
    a.remove();
    setTimeout(() => URL.revokeObjectURL(url), 60_000);
  }

  function previewNode(
    item: RoomItem,
    bytes: Uint8Array,
    mime: string,
    title: string,
  ): HTMLElement {
    const url = previews.get(item.id);
    if (url) {
      const img = h("img", {
        className: "preview",
        attrs: { src: url, alt: `Preview of ${title}` },
      });
      img.addEventListener("error", () => img.remove(), { once: true });
      return img;
    }
    // Pictures are decoded only on request, so a hostile file cannot exhaust memory unasked.
    return h("button", {
      text: "Show preview",
      className: "secondary",
      attrs: { type: "button", "data-focus": `preview-${item.id}` },
      onClick: () => {
        previews.set(item.id, URL.createObjectURL(new Blob([viewForBlob(bytes)], { type: mime })));
        lastRender = "";
        render();
      },
    });
  }

  function itemNode(item: RoomItem): HTMLLIElement {
    const li = h("li", { className: `item${item.mine ? " mine" : ""}` });
    const who = item.mine ? "You" : "Someone with the link";
    if (item.state === "ready" && item.card) {
      const view = describeCard(item.card);
      const when = new Date(item.card.createdMs).toLocaleTimeString([], {
        hour: "2-digit",
        minute: "2-digit",
      });
      li.append(
        h("p", { className: "meta" }, [
          h("span", { className: `badge ${view.kind.toLowerCase()}`, text: view.kind }),
          h("span", { text: ` ${who} · ${when}` }),
        ]),
      );
      const body = item.card.body;
      if (body.kind === "text") {
        li.append(h("pre", { className: "text", text: body.text }));
        li.append(actions([copyButton(body.text, "Copy text", item.id)]));
      } else if (body.kind === "link") {
        li.append(h("p", { className: "link", text: body.url }));
        const buttons: HTMLElement[] = [copyButton(body.url, "Copy link", item.id)];
        if (view.href) {
          buttons.unshift(
            h("a", {
              className: "button",
              text: "Open",
              attrs: {
                href: view.href,
                target: "_blank",
                rel: "noopener noreferrer nofollow",
                "data-focus": `open-${item.id}`,
              },
            }),
          );
        }
        li.append(actions(buttons));
      } else if (body.kind === "file") {
        li.append(h("p", { className: "file-name", text: view.title }));
        li.append(h("p", { className: "detail", text: view.detail }));
        const buttons: HTMLElement[] = [
          h("button", {
            text: "Download",
            attrs: { type: "button", "data-focus": `dl-${item.id}` },
            onClick: () => download(body.bytes, view.fileName ?? "file"),
          }),
        ];
        if (view.preview) buttons.push(previewNode(item, body.bytes, view.preview, view.title));
        li.append(actions(buttons));
      }
      return li;
    }
    li.append(h("p", { className: "meta" }, [h("span", { text: who })]));
    if (item.state === "large" || item.state === "waiting") {
      li.append(h("p", { text: `Encrypted item, ${formatSize(item.size)}` }));
      if (item.error) li.append(h("p", { className: "error", text: item.error }));
      li.append(
        actions([
          h("button", {
            text: "Load",
            attrs: { type: "button", "data-focus": `load-${item.id}` },
            onClick: () => {
              room.load(item.id).catch((e: unknown) => say(errorText(e)));
            },
          }),
        ]),
      );
    } else if (item.state === "loading") {
      li.append(h("p", { text: `Loading ${formatSize(item.size)}…` }));
      // Updated in place by `onProgress`, without re-rendering the list.
      li.append(
        h("progress", {
          attrs: { max: "100", value: "0", "data-item": item.id, "aria-label": "Loading" },
        }),
      );
    } else if (item.state === "refused") {
      li.append(h("p", { className: "error", text: "This item could not be opened." }));
    }
    return li;
  }

  function render(): void {
    if (stopped) return;
    if (room.isClosed()) {
      leave("closed");
      return;
    }
    const items = room.list();
    for (const [id, url] of [...previews]) {
      const item = items.find((i) => i.id === id);
      if (!item || item.state !== "ready") {
        URL.revokeObjectURL(url);
        previews.delete(id);
      }
    }
    const signature = JSON.stringify([
      items.map((i) => [i.id, i.state, i.error, i.mine]),
      [...previews.keys()],
    ]);
    if (signature === lastRender) return;
    lastRender = signature;
    const focused = document.activeElement?.getAttribute("data-focus") ?? null;
    list.replaceChildren(...items.map(itemNode));
    empty.hidden = items.length > 0;
    if (focused) {
      const again = list.querySelector<HTMLElement>(`[data-focus="${CSS.escape(focused)}"]`);
      again?.focus();
    }
  }

  async function refresh(): Promise<void> {
    if (stopped || refreshing || document.hidden) return;
    refreshing = true;
    try {
      await room.refresh();
      if (status.dataset.kind === "net") {
        say("");
        delete status.dataset.kind;
      }
    } catch (e) {
      if (!stopped) {
        say(`${errorText(e)} Retrying…`);
        status.dataset.kind = "net";
      }
    } finally {
      refreshing = false;
      render();
    }
  }

  function updateTimer(): void {
    const left = room.secondsLeft();
    if (left <= 0) {
      leave("expired");
      return;
    }
    timer.textContent = formatCountdown(left);
    timerText.textContent = describeRemaining(left);
    timer.classList.toggle("soon", left < 5 * 60);
  }

  const STAGES: Record<UploadStage, string> = {
    "proof-of-work": "Preparing the room (a one-time check that can take a minute on slow phones)…",
    uploading: "Sending…",
  };

  async function send(card: GuestCard, label: string): Promise<void> {
    const cancel = new AbortController();
    const stage = h("span", { className: "stage", text: "Encrypting…" });
    const bar = h("progress", {
      attrs: { max: "100", value: "0", "aria-label": `Sending ${label}` },
    });
    const row = h("li", {}, [
      h("span", { text: label }),
      stage,
      bar,
      h("button", {
        text: "Cancel",
        className: "secondary",
        attrs: { type: "button" },
        onClick: () => cancel.abort(),
      }),
    ]);
    uploads.append(row);
    try {
      await room.send(card, {
        signal: cancel.signal,
        onStage: (s) => {
          stage.textContent = STAGES[s];
        },
        onProgress: (done, total) => {
          bar.value = total > 0 ? Math.round((done / total) * 100) : 0;
        },
      });
      say(`Sent ${label}.`);
    } catch (e) {
      if (!stopped) say(`Could not send ${label}: ${errorText(e)}`);
    } finally {
      row.remove();
      render();
    }
  }

  const textInput = byId<HTMLTextAreaElement>("text");
  byId<HTMLFormElement>("send-form").addEventListener("submit", (event) => {
    event.preventDefault();
    const value = textInput.value;
    if (value.trim() === "") {
      say("Type something to send first.");
      textInput.focus();
      return;
    }
    const createdMs = Date.now();
    const bytes = new TextEncoder().encode(value);
    let card: GuestCard;
    try {
      card =
        bytes.length > MAX_CARD_TEXT
          ? { createdMs, body: { kind: "file", name: "text.txt", mime: "text/plain", bytes } }
          : textCard(value, createdMs);
    } catch (e) {
      say(errorText(e));
      return;
    }
    textInput.value = "";
    void send(card, card.body.kind === "link" ? "link" : "text");
  });

  async function sendFiles(files: readonly File[]): Promise<void> {
    for (const file of files) {
      if (stopped) return;
      const name = sanitizeFileName(file.name);
      if (file.size > MAX_CARD_FILE) {
        say(`${name} is too large: one item holds ${CAP_TEXT} (${MAX_CARD_FILE} bytes).`);
        continue;
      }
      const bytes = new Uint8Array(await file.arrayBuffer());
      const mime = isValidMime(file.type) ? file.type : "";
      await send({ createdMs: Date.now(), body: { kind: "file", name, mime, bytes } }, name);
    }
  }

  const fileInput = byId<HTMLInputElement>("files");
  fileInput.addEventListener("change", () => {
    const files = fileInput.files ? Array.from(fileInput.files) : [];
    fileInput.value = "";
    void sendFiles(files);
  });
  const dropZone = byId("send");
  dropZone.addEventListener("dragover", (event) => {
    event.preventDefault();
    dropZone.classList.add("dragging");
  });
  dropZone.addEventListener("dragleave", () => dropZone.classList.remove("dragging"));
  dropZone.addEventListener("drop", (event) => {
    event.preventDefault();
    dropZone.classList.remove("dragging");
    if (event.dataTransfer?.files) void sendFiles(Array.from(event.dataTransfer.files));
  });

  byId("leave").addEventListener("click", () => {
    leave(
      "nolink",
      "You left the room on this page. Your browser's history may still hold its link (and with " +
        "it the key): clear it to remove the room from this device. The room itself stays on " +
        "the spool until it expires.",
    );
  });

  document.addEventListener("visibilitychange", () => {
    if (!document.hidden) void refresh();
  });
  window.addEventListener("hashchange", () => location.reload());

  updateTimer();
  if (stopped) return;
  timers.push(
    setInterval(updateTimer, 1000),
    setInterval(() => void refresh(), POLL_MS),
  );
  void refresh();
}

start();
