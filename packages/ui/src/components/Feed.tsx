import { useState } from "react";
import type { Item } from "../api.js";
import { age, expiresIn, formatSize, isoTime } from "../format.js";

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
      <p className="py-14 text-center text-[13px] text-muted" aria-busy="true">
        Loading…
      </p>
    ) : (
      <p role="alert" className="card px-4 py-5 text-center text-[13.5px] text-burn">
        The clips could not be loaded: {error}
      </p>
    );
  }
  if (items.length === 0) {
    return query.trim() === "" ? (
      <p className="py-16 text-center text-[13.5px] text-muted">No clips yet</p>
    ) : (
      <p className="py-16 text-center text-[13.5px] text-muted">No clips match “{query.trim()}”</p>
    );
  }
  return (
    <>
      {error !== null && (
        <p role="alert" className="mb-1 rounded-lg bg-burn-soft px-3 py-2 text-[13px] text-burn">
          Showing last loaded clips. Refresh failed: {error}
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
    <article aria-label={label} className="card px-4 pt-3.5 pb-3">
      <div className="min-w-0">
        <Body item={item} />
      </div>

      <div className="mt-2.5 flex flex-wrap items-center justify-between gap-x-3 gap-y-1 text-[12px] text-muted">
        <div className="flex min-w-0 items-center gap-1.5 tabular-nums">
          {item.pinned && (
            <>
              <span className="shrink-0 font-medium text-pin">Pinned</span>
              <span aria-hidden="true">·</span>
            </>
          )}
          {item.author !== "" && (
            <>
              <span className="min-w-0 truncate">{item.author}</span>
              <span aria-hidden="true">·</span>
            </>
          )}
          <time className="shrink-0" dateTime={isoTime(item.createdAtMs)}>
            {age(nowMs - item.createdAtMs)}
          </time>
          {!item.pinned && (
            <>
              <span aria-hidden="true">·</span>
              <span className="shrink-0">{expiresIn(item.expiresAtMs, nowMs)}</span>
            </>
          )}
        </div>

        <div className="card-actions flex min-w-0 flex-wrap items-center gap-0.5">
          <PrimaryActions item={item} actions={actions} />
          <button
            type="button"
            className="btn-action"
            disabled={busy}
            onClick={() => actions.onPin(item, !item.pinned)}
          >
            {item.pinned ? "Unpin" : "Pin"}
          </button>
          <button
            type="button"
            className="btn-action btn-action-danger"
            disabled={busy}
            onClick={() => actions.onBurn(item)}
          >
            Burn
          </button>
        </div>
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
      <p className="text-[13px] text-muted">
        Waiting for clip from {item.author || "another device"}…
      </p>
    );
  }
  if (item.link !== undefined) {
    const { link } = item;
    return (
      <div className="min-w-0">
        <p className="truncate text-[14px] font-medium text-ink">{link.title ?? link.domain}</p>
        <p className="mt-0.5 font-mono text-[12.5px] leading-[1.45] break-all text-link">
          {link.url}
        </p>
      </div>
    );
  }
  if (item.file !== undefined) {
    const { file } = item;
    return (
      <div className="flex min-w-0 items-baseline justify-between gap-3">
        <p className="min-w-0 truncate text-[14px] font-medium text-ink" title={file.name}>
          {file.name}
        </p>
        <p className="shrink-0 font-mono text-[12px] tabular-nums text-muted">
          {formatSize(file.size)}
          {file.downloaded ? "" : " · remote"}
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
        className={`font-mono text-[13px] leading-[1.6] break-words whitespace-pre-wrap text-ink ${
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
          className="mt-1.5 -my-1 py-1 text-[12px] font-medium text-link hover:underline"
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
    return null;
  }
  if (item.link !== undefined) {
    const { link } = item;
    return (
      <>
        <button type="button" className="btn-action" onClick={() => actions.onOpen(link.url)}>
          Open
        </button>
        <button
          type="button"
          className="btn-action"
          onClick={() => actions.onCopy(link.url, "Link")}
        >
          Copy
        </button>
        {link.rawUrl !== link.url && (
          <button
            type="button"
            className="btn-action"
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
      <button type="button" className="btn-action" onClick={() => onSave(item)}>
        {item.file.downloaded ? "Save" : "Download"}
      </button>
    );
  }
  return (
    <button
      type="button"
      className="btn-action"
      onClick={() => actions.onCopy(item.text ?? "", "Text")}
    >
      Copy
    </button>
  );
}
