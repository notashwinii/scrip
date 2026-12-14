import { useEffect, useRef, useState } from "react";
import type { Item, ItemKind } from "../api.js";
import {
  age,
  avatarInitials,
  avatarTone,
  domainInitial,
  expiresIn,
  fileBadgeLabel,
  fileBadgeTone,
  formatSize,
  isoTime,
  looksLikeCode,
} from "../format.js";
import { DeviceGlyph, ScripMark } from "./Logo.js";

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
  /** The empty state's one action: start a clip. */
  readonly onEmptyAction?: (() => void) | undefined;
}

type KindFilter = "all" | ItemKind;

const FILTER_OPTIONS: readonly { readonly kind: KindFilter; readonly label: string }[] = [
  { kind: "all", label: "All" },
  { kind: "text", label: "Text" },
  { kind: "link", label: "Links" },
  { kind: "file", label: "Files" },
];

type FeedRow =
  | { readonly kind: "pinned-header" }
  | { readonly kind: "recent-header" }
  | { readonly kind: "item"; readonly item: Item };

export function Feed({ items, query, nowMs, error, busy, onEmptyAction, ...actions }: FeedProps) {
  const [filter, setFilter] = useState<KindFilter>("all");
  const [pinsOpen, setPinsOpen] = useState(true);
  const prevPinnedIds = useRef<Set<string> | null>(null);

  const searching = query.trim() !== "";
  const presentKinds = new Set(items?.map((item) => item.kind) ?? []);
  const kindsKey = [...presentKinds].sort().join(",");
  const showFilters = items !== null && items.length > 0 && !searching && presentKinds.size > 1;
  const activeFilter =
    showFilters && (filter === "all" || presentKinds.has(filter)) ? filter : "all";

  // Clear stale kind selection whenever filters hide or that kind disappears from the feed.
  useEffect(() => {
    if (!showFilters || (filter !== "all" && !kindsKey.split(",").includes(filter))) {
      setFilter("all");
    }
  }, [showFilters, filter, kindsKey]);

  const pinnedIdsKey = (items ?? [])
    .filter((item) => item.pinned)
    .map((item) => item.id)
    .join(",");

  // Re-open the Pinned section if a clip is pinned while collapsed so it never vanishes.
  useEffect(() => {
    const current = new Set(pinnedIdsKey === "" ? [] : pinnedIdsKey.split(","));
    if (prevPinnedIds.current !== null) {
      for (const id of current) {
        if (!prevPinnedIds.current.has(id)) {
          setPinsOpen(true);
          break;
        }
      }
    }
    prevPinnedIds.current = current;
  }, [pinnedIdsKey]);

  if (items === null) {
    return error === null ? (
      <p className="py-14 text-center text-[13px] text-muted" aria-busy="true">
        Loading…
      </p>
    ) : (
      <p role="alert" className="card px-4 py-5 text-center text-[13px] text-burn">
        The clips could not be loaded: {error}
      </p>
    );
  }
  if (items.length === 0) {
    if (query.trim() !== "") {
      return (
        <p className="py-16 text-center text-[13px] text-muted">No clips match “{query.trim()}”</p>
      );
    }
    return (
      <div className="empty-state">
        <ScripMark className="empty-mark" />
        <p className="m-0 text-[13px] text-muted">No clips yet</p>
        {onEmptyAction !== undefined && (
          <button type="button" className="btn btn-primary" onClick={onEmptyAction}>
            Add a clip
          </button>
        )}
      </div>
    );
  }

  const visible =
    activeFilter === "all" ? items : items.filter((item) => item.kind === activeFilter);
  const pinnedItems = visible.filter((item) => item.pinned);
  const recentItems = visible.filter((item) => !item.pinned);
  const splitSections = pinnedItems.length > 0 && recentItems.length > 0;

  // Build one flat keyed array so moving a card between Pinned and Recent preserves its DOM node,
  // keyboard focus, and expanded text state.
  const rows: FeedRow[] = [];
  if (splitSections) {
    rows.push({ kind: "pinned-header" });
    if (pinsOpen) {
      for (const item of pinnedItems) {
        rows.push({ kind: "item", item });
      }
    }
    rows.push({ kind: "recent-header" });
    for (const item of recentItems) {
      rows.push({ kind: "item", item });
    }
  } else {
    for (const item of visible) {
      rows.push({ kind: "item", item });
    }
  }

  return (
    <>
      {error !== null && (
        <p
          role="alert"
          className="mt-3 mb-1 rounded-xl bg-burn-soft px-3.5 py-2 text-[13px] text-burn"
        >
          Showing last loaded clips. Refresh failed: {error}
        </p>
      )}
      {showFilters && (
        <fieldset
          aria-label="Filter clips by type"
          className={`m-0 inline-flex self-start rounded-full border-0 bg-surface-subtle p-0.5 ${
            error === null ? "mt-3" : ""
          }`}
        >
          {FILTER_OPTIONS.filter((opt) => opt.kind === "all" || presentKinds.has(opt.kind)).map(
            (opt) => {
              const selected = activeFilter === opt.kind;
              return (
                <button
                  key={opt.kind}
                  type="button"
                  aria-pressed={selected}
                  onClick={() => setFilter(opt.kind)}
                  className={`filter-chip ${
                    selected ? "bg-segment-active text-ink shadow-xs" : "text-muted hover:text-ink"
                  }`}
                >
                  {opt.label}
                </button>
              );
            },
          )}
        </fieldset>
      )}
      <ul
        aria-label="Clips"
        className={`flex flex-col ${error === null && !showFilters ? "mt-3" : ""}`}
      >
        {rows.map((row) => {
          if (row.kind === "pinned-header") {
            return (
              <li key="header-pinned" role="presentation" className="pt-0.5 pb-1.5">
                <h3 className="m-0">
                  <button
                    type="button"
                    aria-expanded={pinsOpen}
                    onClick={() => setPinsOpen(!pinsOpen)}
                    className="section-toggle text-[13px] font-semibold tracking-[-0.01em] text-ink transition-colors duration-150 hover:text-muted"
                  >
                    <span>Pinned</span>
                    {!pinsOpen && (
                      <span className="font-normal tabular-nums text-muted">
                        {pinnedItems.length}
                      </span>
                    )}
                    <svg
                      aria-hidden="true"
                      viewBox="0 0 16 16"
                      fill="none"
                      className={`size-3.5 text-faint transition-transform duration-150 ease-[var(--ease-out)] motion-reduce:transition-none ${
                        pinsOpen ? "rotate-90" : ""
                      }`}
                    >
                      <path
                        d="M6 3.75L10.25 8 6 12.25"
                        stroke="currentColor"
                        strokeWidth="1.6"
                        strokeLinecap="round"
                        strokeLinejoin="round"
                      />
                    </svg>
                  </button>
                </h3>
              </li>
            );
          }
          if (row.kind === "recent-header") {
            return (
              <li key="header-recent" role="presentation" className="pt-5 pb-1.5">
                <h3 className="m-0 text-[13px] font-semibold tracking-[-0.01em] text-ink">
                  Recent
                </h3>
              </li>
            );
          }
          return (
            <li key={row.item.id} className="pb-2.5">
              <ItemCard
                item={row.item}
                nowMs={nowMs}
                busy={busy.has(row.item.id)}
                showPinnedBadge={!splitSections}
                {...actions}
              />
            </li>
          );
        })}
      </ul>
    </>
  );
}

const KIND_LABEL = { text: "Text", link: "Link", file: "File" } as const;

export interface ItemCardProps extends ItemActions {
  readonly item: Item;
  readonly nowMs: number;
  readonly busy: boolean;
  /** Hidden inside a Pinned section, where the heading already says it. */
  readonly showPinnedBadge?: boolean;
}

export function ItemCard({ item, nowMs, busy, showPinnedBadge = true, ...actions }: ItemCardProps) {
  const label = describe(item);
  const initials = avatarInitials(item.author);

  return (
    <article aria-label={label} className="item-card px-4 pt-4 pb-3">
      <div className="min-w-0">
        <Body item={item} />
      </div>

      <div className="mt-3 flex flex-wrap items-center justify-between gap-x-3 gap-y-1 text-[12px] text-muted">
        <div className="flex min-w-0 items-center gap-1.5 tabular-nums">
          {item.pinned && showPinnedBadge && (
            <span className="shrink-0 rounded-full bg-pin-soft px-2 py-0.5 text-[11px] font-semibold text-pin">
              Pinned
            </span>
          )}
          {item.author !== "" && (
            <>
              <span
                className="avatar avatar-xs"
                data-tone={avatarTone(item.author)}
                aria-hidden="true"
              >
                {initials === "" ? <DeviceGlyph className="size-3" /> : initials}
              </span>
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

        <div className="card-actions flex min-w-0 flex-wrap items-center gap-1">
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
      <div className="flex min-w-0 items-center gap-3">
        <span aria-hidden="true" className="link-monogram">
          {domainInitial(link.domain)}
        </span>
        <div className="min-w-0 flex-1">
          <p className="truncate text-[15px] font-semibold tracking-[-0.015em] text-ink">
            {link.title ?? link.domain}
          </p>
          <p className="mt-0.5 truncate text-[13px] leading-[1.45] text-muted" title={link.url}>
            {link.url}
          </p>
        </div>
      </div>
    );
  }
  if (item.file !== undefined) {
    const { file } = item;
    return (
      <div className="flex min-w-0 items-center gap-3">
        <span aria-hidden="true" className="file-badge" data-tone={fileBadgeTone(file.name)}>
          {fileBadgeLabel(file.name)}
        </span>
        <div className="min-w-0 flex-1">
          <p
            className="truncate text-[15px] font-semibold tracking-[-0.015em] text-ink"
            title={file.name}
          >
            {file.name}
          </p>
          <p className="mt-0.5 text-[12px] tabular-nums text-muted">
            {formatSize(file.size)}
            {file.downloaded ? "" : " · remote"}
          </p>
        </div>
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
        className={`${looksLikeCode(text) ? "font-mono" : "font-sans"} text-[13px] leading-[1.6] tracking-[-0.01em] break-words whitespace-pre-wrap text-ink ${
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
          className="show-all mt-1.5 -my-1 py-1 text-[12px] font-medium text-ink underline decoration-line-strong underline-offset-2 transition-colors duration-150 hover:decoration-ink"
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
        <button type="button" className="btn-pill" onClick={() => actions.onOpen(link.url)}>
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
      <button type="button" className="btn-pill" onClick={() => onSave(item)}>
        {item.file.downloaded ? "Save" : "Download"}
      </button>
    );
  }
  return (
    <button
      type="button"
      className="btn-pill"
      onClick={() => actions.onCopy(item.text ?? "", "Text")}
    >
      Copy
    </button>
  );
}
