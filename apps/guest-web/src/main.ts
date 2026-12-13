/**
 * The guest page. It reads the room key from the URL fragment (never sent to any server), shows
 * the room's items with a live countdown, polls for new ones every few seconds while visible, and
 * sends text and files back, all sealed in the browser.
 *
 * The fragment stays in the address bar so a reload or a re-shared link keeps working. "Leave"
 * (and expiry) drops it from the current page, but the browser's history (and any history sync)
 * still holds the link until the person clears it.
 */

import "./styles.css";
import { viewForBlob } from "./bytes.js";
import { type GuestCard, MAX_CARD_FILE, MAX_CARD_TEXT, isValidMime, textCard } from "./card.js";
import { CancelledError, type CryptoOps, inlineCrypto, workerCrypto } from "./crypto.js";
import { describeCard, linkHost } from "./describe.js";
import { byId, h } from "./dom.js";
import { describeRemaining, formatCountdown, formatSize, shouldSubmitOnEnter } from "./format.js";
import { LinkError, parseLink } from "./link.js";
import { sanitizeFileName } from "./names.js";
import { Room, type RoomItem } from "./room.js";
import { SpoolError, xhrPut } from "./spool.js";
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
let statusTimer: ReturnType<typeof setTimeout> | null = null;
function say(
  text: string,
  options?: { readonly transient?: boolean; readonly net?: boolean },
): void {
  if (statusTimer !== null) {
    clearTimeout(statusTimer);
    statusTimer = null;
  }
  if (options?.net === true) {
    status.dataset.kind = "net";
  } else {
    delete status.dataset.kind;
  }
  status.textContent = text;
  if (text !== "" && options?.transient === true) {
    statusTimer = setTimeout(() => {
      statusTimer = null;
      status.textContent = "";
    }, 3200);
  }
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
  const ringTpl = byId<HTMLTemplateElement>("upload-ring-tpl");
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
    say("");
  }

  function leave(panel: Panel, reason?: string): void {
    stop();
    room.leave();
    dropFragment();
    showOnly(panel);
    if (reason) byId("nolink-reason").textContent = reason;
  }

  function copyButton(text: string, id: string, what: "text" | "link"): HTMLButtonElement {
    return h("button", {
      text: "Copy",
      className: "inline-action",
      attrs: { type: "button", "aria-label": `Copy ${what}`, "data-focus": `copy-${id}` },
      onClick: () => {
        navigator.clipboard.writeText(text).then(
          () => say("Copied", { transient: true }),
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

  function previewAction(item: RoomItem, bytes: Uint8Array, mime: string): HTMLElement {
    return h("button", {
      text: "Preview",
      className: "inline-action",
      attrs: { type: "button", "data-focus": `preview-${item.id}` },
      onClick: () => {
        previews.set(item.id, URL.createObjectURL(new Blob([viewForBlob(bytes)], { type: mime })));
        lastRender = "";
        render();
      },
    });
  }

  function footerRow(metaText: string, buttons: HTMLElement[]): HTMLDivElement {
    return h("div", { className: "item-foot" }, [
      h("p", { className: "meta", text: metaText }),
      buttons.length > 0 ? h("div", { className: "actions" }, buttons) : null,
    ]);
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
      const metaText = `${who} · ${when}`;
      const body = item.card.body;
      if (body.kind === "text") {
        li.append(h("pre", { className: "text", text: body.text }));
        li.append(footerRow(metaText, [copyButton(body.text, item.id, "text")]));
      } else if (body.kind === "link") {
        const host = linkHost(body.url);
        if (host !== "" && host !== body.url) {
          li.append(h("p", { className: "link-title", text: host }));
        }
        li.append(h("p", { className: "link-url", text: body.url }));
        const buttons: HTMLElement[] = [copyButton(body.url, item.id, "link")];
        if (view.href) {
          buttons.unshift(
            h("a", {
              className: "inline-action",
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
        li.append(footerRow(metaText, buttons));
      } else if (body.kind === "file") {
        li.append(
          h("div", { className: "file-row" }, [
            h("p", { className: "file-name", text: view.title }),
            h("p", { className: "detail", text: view.detail }),
          ]),
        );
        const previewUrl = view.preview ? previews.get(item.id) : undefined;
        if (previewUrl) {
          const img = h("img", {
            className: "preview",
            attrs: {
              src: previewUrl,
              alt: `Preview of ${view.title}`,
              tabindex: "-1",
              "data-focus": `preview-${item.id}`,
            },
          });
          img.addEventListener("error", () => img.remove(), { once: true });
          li.append(img);
        }
        const buttons: HTMLElement[] = [
          h("button", {
            text: "Download",
            className: "inline-action",
            attrs: { type: "button", "data-focus": `dl-${item.id}` },
            onClick: () => download(body.bytes, view.fileName ?? "file"),
          }),
        ];
        if (view.preview && !previewUrl) {
          buttons.push(previewAction(item, body.bytes, view.preview));
        }
        li.append(footerRow(metaText, buttons));
      }
      return li;
    }

    if (item.state === "large" || item.state === "waiting") {
      li.append(
        h("div", { className: "file-row" }, [
          h("p", { className: "file-name", text: "Encrypted item" }),
          h("p", { className: "detail", text: formatSize(item.size) }),
        ]),
      );
      if (item.error) li.append(h("p", { className: "error", text: item.error }));
      li.append(
        footerRow(who, [
          h("button", {
            text: "Load",
            className: "inline-action",
            attrs: { type: "button", "data-focus": `load-${item.id}` },
            onClick: () => {
              room.load(item.id).catch((e: unknown) => say(errorText(e)));
            },
          }),
        ]),
      );
    } else if (item.state === "loading") {
      li.append(
        h("div", { className: "file-row" }, [
          h("p", { className: "file-name", text: "Loading item…" }),
          h("p", { className: "detail", text: formatSize(item.size) }),
        ]),
      );
      // Updated in place by `onProgress`, without re-rendering the list.
      li.append(
        h("progress", {
          attrs: { max: "100", value: "0", "data-item": item.id, "aria-label": "Loading" },
        }),
      );
      li.append(footerRow(who, []));
    } else if (item.state === "refused") {
      li.append(h("p", { className: "error", text: "This item could not be opened." }));
      li.append(footerRow(who, []));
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
      }
    } catch (e) {
      if (!stopped) {
        say(`${errorText(e)} Retrying…`, { net: true });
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

  const RING_CIRCUMFERENCE = 2 * Math.PI * 15;

  async function send(card: GuestCard, label: string): Promise<void> {
    const cancel = new AbortController();
    const ringFragment = ringTpl.content.cloneNode(true) as DocumentFragment;
    const ring = ringFragment.querySelector<SVGSVGElement>("svg");
    const arc = ringFragment.querySelector<SVGCircleElement>(".ring-fill");
    if (!ring || !arc) throw new Error("missing upload ring template");
    ring.setAttribute("aria-label", `Sending ${label}`);

    const stage = h("p", { className: "upload-stage", text: "Encrypting…" });
    const sub = h("p", { className: "upload-sub", text: `${label} · Do not close this page` });
    const meta = h("div", { className: "upload-meta" }, [stage, sub]);
    const row = h("li", { className: "upload-card" }, [
      ring,
      meta,
      h("button", {
        text: "Cancel",
        className: "inline-action",
        attrs: { type: "button" },
        onClick: () => cancel.abort(),
      }),
    ]);
    uploads.append(row);
    try {
      await room.send(card, {
        signal: cancel.signal,
        onStage: (s) => {
          if (s === "proof-of-work") {
            stage.textContent = "Preparing room…";
            sub.textContent = `${label} · May take a moment on slower phones`;
          } else {
            stage.textContent = "Sending…";
            sub.textContent = `${label} · Do not close this page`;
          }
        },
        onProgress: (done, total) => {
          const pct = total > 0 ? Math.min(100, Math.max(0, Math.round((done / total) * 100))) : 0;
          ring.classList.remove("indeterminate");
          ring.setAttribute("aria-valuenow", String(pct));
          arc.setAttribute("stroke-dashoffset", (RING_CIRCUMFERENCE * (1 - pct / 100)).toFixed(2));
          stage.textContent = `Sending… ${pct}%`;
        },
      });
      say(`Sent ${label}`, { transient: true });
    } catch (e) {
      if (!stopped) say(`Could not send ${label}: ${errorText(e)}`);
    } finally {
      row.remove();
      render();
    }
  }

  const textInput = byId<HTMLTextAreaElement>("text");
  const sendForm = byId<HTMLFormElement>("send-form");
  textInput.addEventListener("keydown", (event) => {
    const coarse = typeof matchMedia === "function" && matchMedia("(pointer: coarse)").matches;
    if (shouldSubmitOnEnter(event, coarse)) {
      event.preventDefault();
      sendForm.requestSubmit();
    }
  });
  sendForm.addEventListener("submit", (event) => {
    event.preventDefault();
    const value = textInput.value;
    if (value.trim() === "") {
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
        say(`${name} is too large: max ${CAP_TEXT} (${MAX_CARD_FILE} bytes).`);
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
      "You left the room. Clear your browser history to remove the link from this device.",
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
