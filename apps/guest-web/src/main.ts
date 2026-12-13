/**
 * The guest page. It reads the room key from the URL fragment (never sent to any server), shows
 * the room's items with a live countdown, polls for new ones every few seconds while visible, and
 * sends text and files back, all sealed in the browser. The fragment stays in the address bar so
 * a reload or a re-shared link keeps working; "Forget this room" removes it, and so does expiry.
 */

import "./styles.css";
import { ownedCopy } from "./bytes.js";
import { type GuestCard, MAX_CARD_FILE, MAX_CARD_TEXT, isValidMime, textCard } from "./card.js";
import { type CryptoOps, inlineCrypto, workerCrypto } from "./crypto.js";
import { describeCard } from "./describe.js";
import { byId, h } from "./dom.js";
import { describeRemaining, formatCountdown, formatSize } from "./format.js";
import { LinkError, parseLink } from "./link.js";
import { sanitizeFileName } from "./names.js";
import { Room, type RoomItem } from "./room.js";
import { SpoolError, xhrPut } from "./spool.js";
import { browserStorage, wipeExpired } from "./storage.js";

const POLL_MS = 5000;

function nowSecs(): number {
  return Math.floor(Date.now() / 1000);
}

function errorText(e: unknown): string {
  if (e instanceof SpoolError || e instanceof LinkError) return e.message;
  return e instanceof Error ? e.message : "Something went wrong.";
}

function makeCrypto(): CryptoOps {
  try {
    return workerCrypto(
      new Worker(new URL("./crypto.worker.ts", import.meta.url), { type: "module" }),
    );
  } catch {
    return inlineCrypto;
  }
}

const status = byId<HTMLParagraphElement>("status");
function say(text: string): void {
  status.textContent = text;
}

function showOnly(id: "room" | "nolink" | "expired"): void {
  for (const panel of ["room", "nolink", "expired"]) {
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
  let room: Room;
  try {
    room = new Room(parseLink(location.hash), {
      crypto: makeCrypto(),
      storage,
      put: xhrPut,
      onChange: () => render(),
    });
  } catch (e) {
    showOnly("nolink");
    byId("nolink-reason").textContent = `This link does not work: ${errorText(e)}`;
    return;
  }
  showOnly("room");
  byId("spool").textContent = room.spool.audience;

  const list = byId<HTMLUListElement>("items");
  const empty = byId<HTMLParagraphElement>("empty");
  const uploads = byId<HTMLUListElement>("uploads");
  const timer = byId<HTMLSpanElement>("timer");
  const timerText = byId<HTMLSpanElement>("timer-text");
  let lastRender = "";
  let refreshing = false;
  const timers: ReturnType<typeof setInterval>[] = [];
  // Set once the room is forgotten or expired: nothing may touch it again.
  let stopped = false;
  const stopTimers = () => {
    stopped = true;
    for (const t of timers.splice(0)) clearInterval(t);
  };

  function itemNode(item: RoomItem): HTMLLIElement {
    const li = h("li", { className: `item${item.mine ? " mine" : ""}` });
    const who = item.mine ? "You" : "Shared";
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
      } else {
        li.append(h("p", { className: "file-name", text: view.title }));
        li.append(h("p", { className: "detail", text: view.detail }));
        if (view.preview) {
          const url = URL.createObjectURL(
            new Blob([ownedCopy(body.bytes)], { type: view.preview }),
          );
          const img = h("img", {
            className: "preview",
            attrs: { src: url, alt: `Preview of ${view.title}` },
          });
          img.addEventListener("load", () => URL.revokeObjectURL(url), { once: true });
          img.addEventListener("error", () => {
            URL.revokeObjectURL(url);
            img.remove();
          });
          li.append(img);
        }
        li.append(
          actions([
            h("button", {
              text: "Download",
              attrs: { type: "button", "data-focus": `dl-${item.id}` },
              onClick: () => download(body.bytes, view.fileName ?? "file"),
            }),
          ]),
        );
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
      const pct = Math.round((item.progress ?? 0) * 100);
      li.append(h("p", { text: `Loading ${formatSize(item.size)}…` }));
      li.append(
        h("progress", {
          attrs: { max: "100", value: String(pct), "aria-label": `Loading, ${pct}%` },
        }),
      );
    } else if (item.state === "refused") {
      li.append(h("p", { className: "error", text: "This item could not be opened." }));
    }
    return li;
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
      new Blob([ownedCopy(bytes)], { type: "application/octet-stream" }),
    );
    const a = h("a", { attrs: { href: url, download: sanitizeFileName(name) } });
    document.body.append(a);
    a.click();
    a.remove();
    setTimeout(() => URL.revokeObjectURL(url), 60_000);
  }

  function render(): void {
    const items = room.list();
    const signature = JSON.stringify(
      items.map((i) => [i.id, i.state, i.progress, i.error, i.mine]),
    );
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
      if (status.dataset.kind === "net") say("");
    } catch (e) {
      say(`${errorText(e)} Retrying…`);
      status.dataset.kind = "net";
    } finally {
      refreshing = false;
      render();
    }
  }

  function expire(): void {
    stopTimers();
    room.forget();
    dropFragment();
    showOnly("expired");
  }

  function updateTimer(): void {
    const left = room.secondsLeft();
    if (left <= 0) {
      expire();
      return;
    }
    timer.textContent = formatCountdown(left);
    timerText.textContent = describeRemaining(left);
    timer.classList.toggle("soon", left < 5 * 60);
  }

  async function send(card: GuestCard, label: string): Promise<void> {
    const row = h("li", { text: label });
    const bar = h("progress", {
      attrs: { max: "100", value: "0", "aria-label": `Sending ${label}` },
    });
    row.append(bar);
    uploads.append(row);
    try {
      await room.send(card, (done, total) => {
        bar.value = total > 0 ? Math.round((done / total) * 100) : 0;
      });
      say(`Sent ${label}.`);
    } catch (e) {
      say(`Could not send ${label}: ${errorText(e)}`);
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
    let card: GuestCard;
    try {
      card =
        new TextEncoder().encode(value).length > MAX_CARD_TEXT
          ? {
              createdMs,
              body: {
                kind: "file",
                name: "text.txt",
                mime: "text/plain",
                bytes: new TextEncoder().encode(value),
              },
            }
          : textCard(value, createdMs);
    } catch (e) {
      say(errorText(e));
      return;
    }
    textInput.value = "";
    void send(card, card.body.kind === "link" ? "link" : "text");
  });

  async function sendFiles(files: FileList | readonly File[]): Promise<void> {
    for (const file of Array.from(files)) {
      const name = sanitizeFileName(file.name);
      if (file.size > MAX_CARD_FILE) {
        say(`${name} is larger than ${formatSize(MAX_CARD_FILE)}, the most one item holds.`);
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
    if (event.dataTransfer?.files) void sendFiles(event.dataTransfer.files);
  });

  byId("forget").addEventListener("click", () => {
    stopTimers();
    room.forget();
    dropFragment();
    showOnly("nolink");
    byId("nolink-reason").textContent =
      "This device no longer has the room's link. The room itself stays until it expires.";
  });

  document.addEventListener("visibilitychange", () => {
    if (!document.hidden) void refresh();
  });
  window.addEventListener("hashchange", () => location.reload());

  updateTimer();
  if (room.isExpired()) return;
  timers.push(
    setInterval(updateTimer, 1000),
    setInterval(() => void refresh(), POLL_MS),
  );
  void refresh();
}

start();
