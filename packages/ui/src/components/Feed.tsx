import { useState } from "react";
import type { Item } from "../api.js";
import { age, expiresIn, formatSize } from "../format.js";

export interface ItemActions {
  readonly onCopy: (text: string, what: string) => void;
  readonly onOpen: (url: string) => void;
  /** Absent where files cannot be saved. */
  readonly onSave?: ((item: Item) => void) | undefined;
  readonly onPin: (item: Item, pinned: boolean) => void;
  readonly onBurn: (item: Item) => void;
}

/** Text longer than this many lines starts folded. */
const FOLD_LINES = 8;
const FOLD_CHARS = 600;

export interface FeedProps extends ItemActions {
  readonly items: readonly Item[] | null;
  readonly query: string;
  readonly nowMs: number;
  readonly error: string | null;
  /** Ids of items being pinned or burned right now. */
  readonly busy: ReadonlySet<string>;
}

export function Feed({ items, query, nowMs, error, busy, ...actions }: FeedProps) {
  if (items === null) {
    return error === null ? (
      <p className="px-1 py-10 text-center text-muted" aria-busy="true">
        Loading clips…
      </p>
    ) : (
      <p role="alert" className="slip px-4 py-6 text-center text-burn">
        The clips could not be loaded: {error}
      </p>
    );
  }
  if (items.length === 0) {
    return query.trim() === "" ? (
      <div className="px-4 py-12 text-center">
        <p className="font-medium">Nothing here yet</p>
        <p className="mt-1 text-muted">
          Paste a link or a note above, or run <code className="font-mono">scrip add</code> on any
          of your devices.
        </p>
      </div>
    ) : (
      <p className="px-4 py-12 text-center text-muted">No clips match “{query.trim()}”.</p>
    );
  }
  return (
    <>
      {error !== null && (
        <p role="alert" className="mb-2 rounded-lg bg-burn-soft px-3 py-2 text-[13px] text-burn">
          Showing the last clips loaded. Refreshing failed: {error}
        </p>
      )}
      <ul aria-label="Clips" className="flex flex-col gap-2.5">
        {items.map((item) => (
          <li key={item.id}>
            <ItemCard item={item} nowMs={nowMs} busy={busy.has(item.id)} {...actions} />
          </li>
        ))}
      </ul>
    </>
  );
}

const KIND_LABEL = { text: "Text", link: "Link", file: "File" } as const;

export interface ItemCardProps extends ItemActions {
  readonly item: Item;
  readonly nowMs: number;
  readonly busy: boolean;
}

export function ItemCard({ item, nowMs, busy, ...actions }: ItemCardProps) {
  const label = describe(item);
  return (
    <article aria-label={label} className="slip slip-enter overflow-hidden">
      <header className="flex items-center gap-2 px-3.5 pt-2.5 text-[12px] text-muted">
        <span className="kind-tag">{KIND_LABEL[item.kind]}</span>
        <span aria-hidden="true">·</span>
        <span className="min-w-0 truncate">
          {item.author === "" ? "" : `${item.author} · `}
          <time dateTime={new Date(item.createdAtMs).toISOString()}>
            {age(nowMs - item.createdAtMs)}
          </time>
        </span>
        <span className="ml-auto shrink-0">
          {item.pinned ? (
            <span className="rounded-full bg-pin-soft px-2 py-0.5 font-medium text-pin">
              Pinned
            </span>
          ) : (
            <span>{expiresIn(item.expiresAtMs, nowMs)}</span>
          )}
        </span>
      </header>
      <div className="px-3.5 pt-1.5 pb-3">
        <Body item={item} />
      </div>
      <div className="slip-stub flex flex-wrap items-center gap-1 px-2.5 py-1.5">
        <PrimaryActions item={item} actions={actions} />
        <span className="ml-auto flex gap-1">
          <button
            type="button"
            className="btn btn-quiet"
            disabled={busy}
            aria-pressed={item.pinned}
            onClick={() => actions.onPin(item, !item.pinned)}
          >
            {item.pinned ? "Unpin" : "Pin"}
          </button>
          <button
            type="button"
            className="btn btn-quiet hover:text-burn"
            disabled={busy}
            onClick={() => actions.onBurn(item)}
          >
            Burn
          </button>
        </span>
      </div>
    </article>
  );
}

/** A short accessible name for the card. */
export function describe(item: Item): string {
  if (item.pending) {
    return `${KIND_LABEL[item.kind]} from ${item.author || "another device"}, not here yet`;
  }
  if (item.link !== undefined) {
    return `Link to ${item.link.domain || item.link.url}`;
  }
  if (item.file !== undefined) {
    return `File ${item.file.name}`;
  }
  const first = (item.text ?? "").trim().split("\n")[0] ?? "";
  return `Text: ${first.length > 60 ? `${first.slice(0, 59)}…` : first}`;
}

function Body({ item }: { readonly item: Item }) {
  if (item.pending) {
    return (
      <p className="text-muted italic">
        Waiting for this clip to arrive from {item.author || "another device"}.
      </p>
    );
  }
  if (item.link !== undefined) {
    const { link } = item;
    return (
      <div className="min-w-0">
        <p className="truncate font-semibold">{link.title ?? link.domain}</p>
        <p className="mt-0.5 font-mono text-[12.5px] break-all text-accent">{link.url}</p>
      </div>
    );
  }
  if (item.file !== undefined) {
    const { file } = item;
    return (
      <div className="flex min-w-0 items-baseline gap-3">
        <p className="min-w-0 flex-1 truncate font-semibold" title={file.name}>
          {file.name}
        </p>
        <p className="shrink-0 font-mono text-[12px] text-muted">
          {formatSize(file.size)} · {file.downloaded ? "on this device" : "not downloaded yet"}
        </p>
      </div>
    );
  }
  return <TextBody text={item.text ?? ""} />;
}

function TextBody({ text }: { readonly text: string }) {
  const long = text.split("\n").length > FOLD_LINES || text.length > FOLD_CHARS;
  const [open, setOpen] = useState(false);
  const folded = long && !open;
  return (
    <div>
      <pre
        className={`font-mono text-[12.5px] leading-[1.55] break-words whitespace-pre-wrap ${
          folded
            ? "max-h-[9.5rem] overflow-hidden [mask-image:linear-gradient(#000_70%,transparent)]"
            : ""
        }`}
      >
        {text}
      </pre>
      {long && (
        <button
          type="button"
          className="mt-1 text-[12px] font-medium text-accent hover:underline"
          aria-expanded={open}
          onClick={() => setOpen(!open)}
        >
          {open ? "Show less" : "Show all"}
        </button>
      )}
    </div>
  );
}

function PrimaryActions({ item, actions }: { readonly item: Item; readonly actions: ItemActions }) {
  if (item.pending) {
    return <span className="px-1.5 text-[12px] text-muted">Nothing to copy yet</span>;
  }
  if (item.link !== undefined) {
    const { link } = item;
    return (
      <>
        <button type="button" className="btn" onClick={() => actions.onOpen(link.url)}>
          Open
        </button>
        <button
          type="button"
          className="btn btn-quiet"
          onClick={() => actions.onCopy(link.url, "Link")}
        >
          Copy
        </button>
        {link.rawUrl !== link.url && (
          <button
            type="button"
            className="btn btn-quiet"
            onClick={() => actions.onCopy(link.rawUrl, "Original link")}
          >
            Copy original
          </button>
        )}
      </>
    );
  }
  if (item.file !== undefined) {
    const { onSave } = actions;
    return onSave === undefined ? null : (
      <button type="button" className="btn" onClick={() => onSave(item)}>
        {item.file.downloaded ? "Save…" : "Download and save…"}
      </button>
    );
  }
  return (
    <button type="button" className="btn" onClick={() => actions.onCopy(item.text ?? "", "Text")}>
      Copy
    </button>
  );
}
