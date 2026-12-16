/**
 * The landing page at the site root: a small live demo of a clip moving from a laptop to a
 * phone. Nothing here talks to a server.
 *
 * Guest room links used to open at the site root, so a link whose fragment carries a room key is
 * forwarded to the room page. The fragment stays in the browser: it is never sent to a server.
 */
import "./landing.css";
import { type Clip, ROOM_PAGE, classify, roomRedirect } from "./demo.js";

const forward = roomRedirect(window.location.hash);
if (forward !== null) {
  window.location.replace(`${ROOM_PAGE}${forward}`);
} else {
  document.addEventListener("DOMContentLoaded", startDemo, { once: true });
}

const SVG_NS = "http://www.w3.org/2000/svg";
const MAX_ROWS = 5;

/** Icon paths on a 16×16 grid, drawn as strokes. */
const ICONS: Record<"text" | "link" | "code", readonly string[]> = {
  text: ["M3 4.5h10M3 8h10M3 11.5h6"],
  link: [
    "M6.5 9.5l3-3",
    "M7.2 4.6l1-1a2.6 2.6 0 013.7 3.7l-1 1",
    "M8.8 11.4l-1 1a2.6 2.6 0 01-3.7-3.7l1-1",
  ],
  code: ["M5.5 4.5L2 8l3.5 3.5M10.5 4.5L14 8l-3.5 3.5"],
};

const SEED: readonly (Clip & { when: string })[] = [
  { kind: "text", text: "the wifi password is on the fridge", when: "2m" },
  { kind: "link", text: "https://github.com/notifications", meta: "github.com", when: "18m" },
  { kind: "text", text: "Flat 4B, buzzer says Okafor", when: "1h" },
];

const SCRIPT: readonly Clip[] = [
  { kind: "link", text: "https://www.opentable.com/r/dinner-friday", meta: "opentable.com" },
  { kind: "code", text: "git push origin main" },
  { kind: "file", text: "boarding-pass.pdf", meta: "PDF · 412 KB" },
  { kind: "text", text: "Call the dentist before 5" },
  { kind: "code", text: "ssh pi@raspberrypi.local" },
  { kind: "file", text: "IMG_2041.HEIC", meta: "Image · 3.1 MB" },
];

function icon(kind: "text" | "link" | "code"): SVGSVGElement {
  const svg = document.createElementNS(SVG_NS, "svg");
  svg.setAttribute("viewBox", "0 0 16 16");
  svg.setAttribute("fill", "none");
  svg.setAttribute("stroke", "currentColor");
  svg.setAttribute("stroke-width", "1.6");
  svg.setAttribute("stroke-linecap", "round");
  svg.setAttribute("stroke-linejoin", "round");
  svg.setAttribute("aria-hidden", "true");
  for (const d of ICONS[kind]) {
    const path = document.createElementNS(SVG_NS, "path");
    path.setAttribute("d", d);
    svg.append(path);
  }
  return svg;
}

function row(clip: Clip, when: string): HTMLLIElement {
  const li = document.createElement("li");
  li.className = "row";
  const tile = document.createElement("span");
  tile.className = "tile";
  if (clip.kind === "file") {
    tile.textContent = (clip.text.split(".").pop() ?? "").slice(0, 4).toUpperCase();
  } else {
    tile.append(icon(clip.kind));
  }
  const body = document.createElement("span");
  body.className = "body";
  const text = document.createElement("span");
  text.className = clip.kind === "code" ? "text code" : "text";
  text.textContent = clip.text;
  body.append(text);
  if (clip.meta !== undefined) {
    const meta = document.createElement("span");
    meta.className = "meta";
    meta.textContent = clip.meta;
    body.append(meta);
  }
  const age = document.createElement("span");
  age.className = "when";
  age.textContent = when;
  li.append(tile, body, age);
  return li;
}

function startDemo(): void {
  const demo = document.getElementById("demo");
  const from = document.getElementById("from");
  const to = document.getElementById("to");
  const spark = document.getElementById("spark");
  const form = document.getElementById("composer");
  const input = document.getElementById("clip");
  if (
    demo === null ||
    from === null ||
    to === null ||
    spark === null ||
    !(form instanceof HTMLFormElement) ||
    !(input instanceof HTMLInputElement)
  ) {
    return;
  }
  const reduce = window.matchMedia("(prefers-reduced-motion: reduce)");

  const push = (list: HTMLElement, clip: Clip, fresh: boolean): HTMLLIElement => {
    for (const old of list.querySelectorAll(".when")) {
      if (old.textContent === "now") old.textContent = "1m";
    }
    const li = row(clip, "now");
    if (!reduce.matches) li.classList.add("enter");
    if (fresh) {
      li.classList.add("fresh");
      requestAnimationFrame(() => requestAnimationFrame(() => li.classList.remove("fresh")));
    }
    list.prepend(li);
    while (list.children.length > MAX_ROWS) list.lastElementChild?.remove();
    return li;
  };

  const point = (el: Element): { x: number; y: number } => {
    const d = demo.getBoundingClientRect();
    const r = el.getBoundingClientRect();
    return { x: r.left - d.left + 24, y: r.top - d.top + r.height / 2 };
  };

  let busy = false;
  const send = (clip: Clip): boolean => {
    if (busy) return false;
    busy = true;
    const source = push(from, clip, false);
    const tile = source.querySelector(".tile");
    if (reduce.matches || tile === null) {
      push(to, clip, true);
      busy = false;
      return true;
    }
    const a = point(tile);
    const b = point(to.firstElementChild ?? to);
    const stacked = getComputedStyle(demo).gridTemplateColumns.split(" ").length < 2;
    const mid = stacked
      ? { x: a.x + 40, y: (a.y + b.y) / 2 }
      : { x: (a.x + b.x) / 2, y: Math.min(a.y, b.y) - 36 };
    const flight = spark.animate(
      [
        { transform: `translate(${a.x}px, ${a.y}px) scale(0.4)`, opacity: 0 },
        { transform: `translate(${a.x}px, ${a.y}px) scale(1)`, opacity: 1, offset: 0.12 },
        { transform: `translate(${mid.x}px, ${mid.y}px) scale(1)`, opacity: 1, offset: 0.55 },
        { transform: `translate(${b.x}px, ${b.y}px) scale(0.6)`, opacity: 1, offset: 0.92 },
        { transform: `translate(${b.x}px, ${b.y}px) scale(0.2)`, opacity: 0 },
      ],
      { duration: 820, easing: "cubic-bezier(0.65, 0, 0.35, 1)", delay: 260 },
    );
    const land = (): void => {
      push(to, clip, true);
      busy = false;
    };
    flight.finished.then(land, land);
    return true;
  };

  for (const clip of SEED) {
    from.append(row(clip, clip.when));
    to.append(row(clip, clip.when));
  }

  let step = 0;
  let timer: number | undefined;
  let touched = false;
  const tick = (): void => {
    if (touched || document.hidden) return;
    const next = SCRIPT[step % SCRIPT.length];
    if (next !== undefined && send(next)) step++;
  };
  const stop = (): void => {
    window.clearInterval(timer);
    timer = undefined;
  };

  new IntersectionObserver(
    (entries) => {
      for (const entry of entries) {
        if (entry.isIntersecting && timer === undefined && !touched) {
          window.setTimeout(tick, 600);
          timer = window.setInterval(tick, 3200);
        } else if (!entry.isIntersecting) {
          stop();
        }
      }
    },
    { threshold: 0.35 },
  ).observe(demo);

  input.addEventListener("focus", () => {
    touched = true;
    stop();
  });
  form.addEventListener("submit", (event) => {
    event.preventDefault();
    const clip = classify(input.value);
    if (clip !== null && send(clip)) input.value = "";
  });
}
