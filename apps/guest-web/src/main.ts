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
import { trackFocusMode } from "@scrip/ui/focus";
import {
  age,
  avatarInitials,
  domainInitial,
  fileBadgeLabel,
  formatSize,
  isoTime,
  looksLikeCode,
} from "@scrip/ui/text";
import { brandLockup, scripMark } from "./brand.js";
import { viewForBlob } from "./bytes.js";
import { type GuestCard, MAX_CARD_FILE, MAX_CARD_TEXT, isValidMime, textCard } from "./card.js";
import { CancelledError, type CryptoOps, inlineCrypto, workerCrypto } from "./crypto.js";
import { describeCard, linkHost } from "./describe.js";
import { byId, h } from "./dom.js";
import {
  describeRemaining,
  formatCountdown,
  progressRingState,
  shouldSubmitOnEnter,
  timerTone,
} from "./format.js";
import { frameRefusal } from "./frame.js";
import { deviceGlyph, loadingIcon, lockIcon } from "./icons.js";
import { LinkError, parseLink } from "./link.js";
import { sanitizeFileName } from "./names.js";
import { Room, type RoomItem } from "./room.js";
import { SpoolError, xhrPut } from "./spool.js";
import { browserStorage, wipeExpired } from "./storage.js";

// One ring for keyboard users, none for a clicked text field (see components.css).
trackFocusMode();

const POLL_MS = 5000;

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
  byId("leave").hidden = id !== "room";
}

function dropFragment(): void {
  history.replaceState(null, "", `${location.pathname}${location.search}`);
}

const storage = browserStorage();
wipeExpired(storage, nowSecs());

byId("brand").append(brandLockup("Guest room"));
byId("empty-mark").append(scripMark("empty-mark-svg"));

function start(): void {
  if (location.hash.length <= 1) {
    showOnly("nolink");
    return;
  }
  const list = byId<HTMLUListElement>("items");
  const empty = byId<HTMLDivElement>("empty");
  const uploads = byId<HTMLUListElement>("uploads");
  const ringTpl = document.getElementById("upload-ring-tpl");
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
      pageHostname: window.location.hostname,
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

  function copyButton(
    text: string,
    id: string,
    what: "text" | "link",
    className: "btn-pill" | "btn-action" = "btn-action",
  ): HTMLButtonElement {
    return h("button", {
      text: "Copy",
      className,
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
      className: "btn-action",
      attrs: { type: "button", "data-focus": `preview-${item.id}` },
      onClick: () => {
        previews.set(item.id, URL.createObjectURL(new Blob([viewForBlob(bytes)], { type: mime })));
        lastRender = "";
        render();
      },
    });
  }

  /** The author chip: a neutral monogram for your own items, a device glyph for anyone else. */
  function avatarFor(item: RoomItem): HTMLSpanElement {
    const avatar = h("span", {
      className: "avatar avatar-xs",
      attrs: { "aria-hidden": "true" },
    });
    if (item.mine) {
      avatar.textContent = avatarInitials("You");
    } else {
      avatar.append(deviceGlyph());
    }
    return avatar;
  }

  function timeNode(atMs: number): HTMLTimeElement {
    const node = h("time", { text: age(Date.now() - atMs) });
    const stamp = isoTime(atMs);
    if (stamp !== undefined) node.setAttribute("datetime", stamp);
    return node;
  }

  function footerRow(item: RoomItem, atMs: number, buttons: HTMLElement[]): HTMLDivElement {
    const meta = h("div", { className: "item-meta" }, [avatarFor(item)]);
    if (item.mine) {
      meta.append(h("span", { className: "item-author", text: "You" }));
      meta.append(h("span", { attrs: { "aria-hidden": "true" }, text: "·" }));
    }
    meta.append(timeNode(atMs));
    return h("div", { className: "item-foot" }, [
      meta,
      buttons.length > 0 ? h("div", { className: "card-actions" }, buttons) : null,
    ]);
  }

  function itemNode(item: RoomItem): HTMLLIElement {
    const li = h("li", {});
    if (item.state === "ready" && item.card) {
      const view = describeCard(item.card);
      const createdMs = item.card.createdMs;
      const body = item.card.body;
      if (body.kind === "text") {
        const text = h("pre", { className: "item-text item-text-scroll", text: body.text });
        if (looksLikeCode(body.text)) text.setAttribute("data-code", "true");
        li.append(
          h(
            "article",
            {
              className: "item-card",
              attrs: {
                "aria-label": `Text: ${view.title.length > 60 ? `${view.title.slice(0, 59)}…` : view.title}`,
              },
            },
            [
              h("div", { className: "item-row" }, [
                h("span", {
                  className: "text-tile",
                  text: "T",
                  attrs: { "aria-hidden": "true" },
                }),
                h("div", { className: "item-row-body" }, [text]),
              ]),
              footerRow(item, createdMs, [copyButton(body.text, item.id, "text", "btn-pill")]),
            ],
          ),
        );
        return li;
      }
      if (body.kind === "link") {
        const host = linkHost(body.url);
        const title = host !== "" ? host : view.title;
        const buttons: HTMLElement[] = [];
        if (view.href) {
          buttons.push(
            h("a", {
              className: "btn-pill",
              text: "Open",
              attrs: {
                href: view.href,
                target: "_blank",
                rel: "noopener noreferrer nofollow",
                "data-focus": `open-${item.id}`,
              },
            }),
            copyButton(body.url, item.id, "link"),
          );
        } else {
          buttons.push(copyButton(body.url, item.id, "link", "btn-pill"));
        }
        li.append(
          h(
            "article",
            {
              className: "item-card",
              attrs: { "aria-label": `Link to ${title}` },
            },
            [
              h("div", { className: "item-row" }, [
                h("span", {
                  className: "link-monogram",
                  text: domainInitial(title),
                  attrs: { "aria-hidden": "true" },
                }),
                h("div", { className: "item-row-body" }, [
                  h("p", { className: "item-title", text: title }),
                  h("p", {
                    className: "item-detail item-detail-link",
                    text: body.url,
                    attrs: { title: body.url },
                  }),
                ]),
              ]),
              footerRow(item, createdMs, buttons),
            ],
          ),
        );
        return li;
      }
      if (body.kind === "file") {
        const buttons: HTMLElement[] = [
          h("button", {
            text: "Download",
            className: "btn-pill btn-pill-accent",
            attrs: { type: "button", "data-focus": `dl-${item.id}` },
            onClick: () => download(body.bytes, view.fileName ?? "file"),
          }),
        ];
        const previewUrl = view.preview ? previews.get(item.id) : undefined;
        if (view.preview && !previewUrl) {
          buttons.push(previewAction(item, body.bytes, view.preview));
        }
        const preview = previewUrl
          ? h("img", {
              className: "item-preview",
              attrs: {
                src: previewUrl,
                alt: `Preview of ${view.title}`,
                tabindex: "-1",
                "data-focus": `preview-${item.id}`,
              },
            })
          : null;
        if (preview) {
          preview.addEventListener("error", () => preview.remove(), { once: true });
        }
        li.append(
          h(
            "article",
            {
              className: "item-card",
              attrs: { "aria-label": `File ${view.title}` },
            },
            [
              h("div", { className: "item-row" }, [
                h("span", {
                  className: "file-badge",
                  text: fileBadgeLabel(view.title),
                  attrs: { "aria-hidden": "true" },
                }),
                h("div", { className: "item-row-body" }, [
                  h("p", {
                    className: "item-title",
                    text: view.title,
                    attrs: { title: view.title },
                  }),
                  h("p", { className: "item-detail", text: view.detail }),
                ]),
              ]),
              preview,
              footerRow(item, createdMs, buttons),
            ],
          ),
        );
        return li;
      }
      return li;
    }

    if (item.state === "large" || item.state === "waiting") {
      const buttons = [
        h("button", {
          text: "Load",
          className: "btn-pill btn-pill-accent",
          attrs: { type: "button", "data-focus": `load-${item.id}` },
          onClick: () => {
            room.load(item.id).catch((e: unknown) => say(errorText(e)));
          },
        }),
      ];
      li.append(
        h(
          "article",
          {
            className: "item-card",
            attrs: { "aria-label": "Encrypted item" },
          },
          [
            h("div", { className: "item-row" }, [
              h(
                "span",
                {
                  className: "file-badge",
                  attrs: { role: "img", "aria-label": "Encrypted item" },
                },
                [lockIcon()],
              ),
              h("div", { className: "item-row-body" }, [
                h("p", { className: "item-title", text: "Encrypted item" }),
                h("p", { className: "item-detail", text: formatSize(item.size) }),
              ]),
            ]),
            item.error ? h("p", { className: "error", text: item.error }) : null,
            footerRow(item, item.seenAt, buttons),
          ],
        ),
      );
    } else if (item.state === "loading") {
      li.append(
        h(
          "article",
          {
            className: "item-card",
            attrs: { "aria-label": "Loading item" },
          },
          [
            h("div", { className: "item-row" }, [
              h(
                "span",
                {
                  className: "file-badge",
                  attrs: { role: "img", "aria-label": "Loading item" },
                },
                [loadingIcon()],
              ),
              h("div", { className: "item-row-body" }, [
                h("p", { className: "item-title", text: "Loading item…" }),
                h("p", { className: "item-detail", text: formatSize(item.size) }),
              ]),
            ]),
            // Updated in place by `onProgress`, without re-rendering the list.
            h("progress", {
              attrs: { max: "100", value: "0", "data-item": item.id, "aria-label": "Loading" },
            }),
            footerRow(item, item.seenAt, []),
          ],
        ),
      );
    } else if (item.state === "refused") {
      li.append(
        h(
          "article",
          {
            className: "item-card",
            attrs: { "aria-label": "Item that could not be opened" },
          },
          [
            h("p", { className: "error", text: "This item could not be opened." }),
            footerRow(item, item.seenAt, []),
          ],
        ),
      );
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
      Math.floor(Date.now() / 60_000),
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
    } catch {
      if (!stopped) {
        say("Reconnecting…", { net: true });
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
    timer.dataset.tone = timerTone(left);
  }

  const RING_CIRCUMFERENCE = 2 * Math.PI * 15;
  const INITIAL_DASH_OFFSET = (RING_CIRCUMFERENCE * 0.72).toFixed(2);

  async function send(card: GuestCard, label: string): Promise<void> {
    const cancel = new AbortController();
    let row: HTMLLIElement | null = null;
    try {
      let ring: SVGSVGElement | null = null;
      let arc: SVGCircleElement | null = null;
      if (ringTpl instanceof HTMLTemplateElement) {
        const ringFragment = ringTpl.content.cloneNode(true) as DocumentFragment;
        ring = ringFragment.querySelector<SVGSVGElement>("svg");
        arc = ringFragment.querySelector<SVGCircleElement>(".ring-fill");
        ring?.setAttribute("aria-label", `Sending ${label}`);
      }

      const stage = h("p", { className: "upload-stage", text: "Encrypting…" });
      const sub = h("p", { className: "upload-sub", text: `${label} · Do not close this page` });
      const meta = h("div", { className: "upload-meta" }, [stage, sub]);
      const children: (HTMLElement | SVGElement)[] = [];
      if (ring) children.push(ring);
      children.push(
        meta,
        h("button", {
          text: "Cancel",
          className: "btn-action",
          attrs: { type: "button", "aria-label": `Cancel sending ${label}` },
          onClick: () => cancel.abort(),
        }),
      );
      row = h("li", { className: "upload-card" }, []);
      row.append(...children);
      uploads.append(row);

      await room.send(card, {
        signal: cancel.signal,
        onStage: (s) => {
          ring?.classList.add("indeterminate");
          ring?.removeAttribute("aria-valuenow");
          arc?.setAttribute("stroke-dashoffset", INITIAL_DASH_OFFSET);
          if (s === "proof-of-work") {
            stage.textContent = "Preparing room…";
            sub.textContent = `${label} · May take a moment on slower phones`;
          } else {
            stage.textContent = "Sending…";
            sub.textContent = `${label} · Do not close this page`;
          }
        },
        onProgress: (done, total) => {
          const state = progressRingState(done, total, RING_CIRCUMFERENCE);
          if (!state) return;
          ring?.classList.remove("indeterminate");
          ring?.setAttribute("aria-valuenow", String(state.pct));
          arc?.setAttribute("stroke-dashoffset", state.dashoffset);
          stage.textContent = `Sending… ${state.pct}%`;
        },
      });
      say(`Sent ${label}`, { transient: true });
    } catch (e) {
      if (!stopped) say(`Could not send ${label}: ${errorText(e)}`);
    } finally {
      row?.remove();
      render();
    }
  }

  const textInput = byId<HTMLTextAreaElement>("text");
  const sendBtn = byId<HTMLButtonElement>("send-btn");
  const sendForm = byId<HTMLFormElement>("send-form");
  const syncSendButton = (): void => {
    sendBtn.disabled = textInput.value.trim() === "";
  };
  syncSendButton();
  textInput.addEventListener("input", syncSendButton);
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
    syncSendButton();
    void send(card, card.body.kind === "link" ? "link" : "text");
  });

  async function sendFiles(files: readonly File[]): Promise<void> {
    for (const file of files) {
      if (stopped) return;
      const name = sanitizeFileName(file.name);
      if (file.size > MAX_CARD_FILE) {
        say(`${name} is too large; the limit is 25 MiB.`);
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

// A host without the response headers cannot stop embedding, so refuse to open the room here.
const refusal = frameRefusal(window);
if (refusal === null) {
  start();
} else {
  showOnly("nolink");
  byId("nolink-reason").textContent = refusal;
}
