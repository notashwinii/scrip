import { render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi } from "vitest";
import type { Item } from "../api.js";
import { Feed, ItemCard } from "./Feed.js";
import { QrCode, qrPath } from "./QrCode.js";

const NOW = 1_800_000_000_000;

function item(overrides: Partial<Item> & Pick<Item, "kind">): Item {
  return {
    id: "0190a1b2-0000-7000-8000-0000deadbeef",
    createdAtMs: NOW - 5 * 60_000,
    expiresAtMs: NOW + 6 * 86_400_000,
    author: "phone",
    pinned: false,
    pending: false,
    ...overrides,
  };
}

function actions() {
  return {
    onCopy: vi.fn(),
    onOpen: vi.fn(),
    onSave: vi.fn(),
    onPin: vi.fn(),
    onBurn: vi.fn(),
  };
}

describe("ItemCard", () => {
  it("shows a link cleaned, with its domain, and opens and copies the cleaned URL", async () => {
    const user = userEvent.setup();
    const a = actions();
    const link = item({
      kind: "link",
      link: {
        url: "https://example.com/post?id=4",
        rawUrl: "https://example.com/post?id=4&utm_source=x",
        domain: "example.com",
      },
    });
    render(<ItemCard item={link} nowMs={NOW} busy={false} {...a} />);
    const card = screen.getByRole("article", { name: "Link to example.com" });
    expect(within(card).getByText("https://example.com/post?id=4")).toBeInTheDocument();
    await user.click(within(card).getByRole("button", { name: "Open" }));
    expect(a.onOpen).toHaveBeenCalledWith("https://example.com/post?id=4");
    await user.click(within(card).getByRole("button", { name: "Copy" }));
    expect(a.onCopy).toHaveBeenCalledWith("https://example.com/post?id=4", "Link");
    await user.click(within(card).getByRole("button", { name: "Copy original" }));
    expect(a.onCopy).toHaveBeenLastCalledWith(
      "https://example.com/post?id=4&utm_source=x",
      "Original link",
    );
  });

  it("offers no 'Copy original' when nothing was cleaned", () => {
    const link = item({
      kind: "link",
      link: { url: "https://a.example/", rawUrl: "https://a.example/", domain: "a.example" },
    });
    render(<ItemCard item={link} nowMs={NOW} busy={false} {...actions()} />);
    expect(screen.queryByRole("button", { name: "Copy original" })).toBeNull();
  });

  it("shows text in a monospace block and copies it exactly", async () => {
    const user = userEvent.setup();
    const a = actions();
    const text = "line one\n  indented two";
    render(<ItemCard item={item({ kind: "text", text })} nowMs={NOW} busy={false} {...a} />);
    const pre = screen.getByText((_, el) => el?.tagName === "PRE" && el.textContent === text);
    expect(pre).toHaveAttribute("data-code", "true");
    await user.click(screen.getByRole("button", { name: "Copy" }));
    expect(a.onCopy).toHaveBeenCalledWith(text, "Text");
  });

  it("folds long text and unfolds it on request", async () => {
    const user = userEvent.setup();
    const text = Array.from({ length: 20 }, (_, i) => `line ${i}`).join("\n");
    render(
      <ItemCard item={item({ kind: "text", text })} nowMs={NOW} busy={false} {...actions()} />,
    );
    const toggle = screen.getByRole("button", { name: "Show all" });
    expect(toggle).toHaveAttribute("aria-expanded", "false");
    await user.click(toggle);
    expect(screen.getByRole("button", { name: "Show less" })).toHaveAttribute(
      "aria-expanded",
      "true",
    );
  });

  it("shows a file's name, size and whether it is here, and saves it", async () => {
    const user = userEvent.setup();
    const a = actions();
    const file = item({
      kind: "file",
      file: { name: "report.pdf", size: 1536, downloaded: false },
    });
    render(<ItemCard item={file} nowMs={NOW} busy={false} {...a} />);
    expect(screen.getByText("report.pdf")).toBeInTheDocument();
    expect(screen.getByText("1.5 KiB · remote")).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "Download" }));
    expect(a.onSave).toHaveBeenCalledWith(file);
  });

  it("hides Save where files cannot be saved", () => {
    const file = item({ kind: "file", file: { name: "a.bin", size: 3, downloaded: true } });
    render(<ItemCard item={file} nowMs={NOW} busy={false} {...actions()} onSave={undefined} />);
    expect(screen.queryByRole("button", { name: /save/i })).toBeNull();
  });

  it("says when content has not arrived and offers nothing to copy", () => {
    render(
      <ItemCard
        item={item({ kind: "text", pending: true })}
        nowMs={NOW}
        busy={false}
        {...actions()}
      />,
    );
    expect(screen.getByText(/waiting for clip from phone/i)).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Copy" })).toBeNull();
  });

  it("pins, unpins and asks to burn", async () => {
    const user = userEvent.setup();
    const a = actions();
    const unpinned = item({ kind: "text", text: "x" });
    const { rerender } = render(<ItemCard item={unpinned} nowMs={NOW} busy={false} {...a} />);
    expect(screen.getByText("expires in 6d")).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "Pin" }));
    expect(a.onPin).toHaveBeenCalledWith(unpinned, true);
    const pinned = { ...unpinned, pinned: true };
    rerender(<ItemCard item={pinned} nowMs={NOW} busy={false} {...a} />);
    // Pinned is marked by the amber section header, not a chip inside each card.
    expect(screen.queryByText("Pinned")).toBeNull();
    await user.click(screen.getByRole("button", { name: "Unpin" }));
    expect(a.onPin).toHaveBeenLastCalledWith(pinned, false);
    await user.click(screen.getByRole("button", { name: "Burn" }));
    expect(a.onBurn).toHaveBeenCalledWith(pinned);
  });

  it("disables pin and burn while either is running", () => {
    render(<ItemCard item={item({ kind: "text", text: "x" })} nowMs={NOW} busy {...actions()} />);
    expect(screen.getByRole("button", { name: "Pin" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "Burn" })).toBeDisabled();
  });

  it("renders hostile strings from other devices as inert text", () => {
    const hostile = '<img src=x onerror="window.__pwned=1"><script>window.__pwned=2</script>';
    const evil = "‮gpj.exe <b>bold</b>";
    render(
      <ul>
        <li>
          <ItemCard
            item={item({ kind: "text", text: hostile, author: "<i>mallory</i>" })}
            nowMs={NOW}
            busy={false}
            {...actions()}
          />
        </li>
        <li>
          <ItemCard
            item={item({
              id: "2",
              kind: "file",
              file: { name: evil, size: 1, downloaded: true },
            })}
            nowMs={NOW}
            busy={false}
            {...actions()}
          />
        </li>
        <li>
          <ItemCard
            item={item({
              id: "3",
              kind: "link",
              link: {
                url: "https://example.com/<svg onload=alert(1)>",
                rawUrl: "https://example.com/<svg onload=alert(1)>",
                domain: "example.com",
                title: "<b>title</b>",
              },
            })}
            nowMs={NOW}
            busy={false}
            {...actions()}
          />
        </li>
      </ul>,
    );
    expect(document.querySelector("img, script, b, i")).toBeNull();
    // A neutral device glyph is the only SVG this card may draw; nothing from content.
    for (const svg of document.querySelectorAll("svg")) {
      expect(svg).not.toHaveAttribute("onload");
      expect(svg.querySelector("script")).toBeNull();
    }
    expect(screen.getByText(hostile)).toBeInTheDocument();
    expect(screen.getByText(evil)).toBeInTheDocument();
    expect(screen.getByText("<b>title</b>")).toBeInTheDocument();
    expect(screen.getByText("<i>mallory</i>")).toBeInTheDocument();
    expect((window as unknown as Record<string, unknown>).__pwned).toBeUndefined();
  });
});

describe("Feed", () => {
  const empty = { query: "", nowMs: NOW, error: null, busy: new Set<string>() };

  it("shows loading, then an empty state", () => {
    const { rerender } = render(<Feed items={null} {...empty} {...actions()} />);
    expect(screen.getByText("Loading…")).toBeInTheDocument();
    rerender(<Feed items={[]} {...empty} {...actions()} />);
    expect(screen.getByText("No clips yet")).toBeInTheDocument();
  });

  it("offers one action in the empty state", async () => {
    const user = userEvent.setup();
    const onEmptyAction = vi.fn();
    render(<Feed items={[]} {...empty} {...actions()} onEmptyAction={onEmptyAction} />);
    expect(screen.getByText("No clips yet")).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "Add a clip" }));
    expect(onEmptyAction).toHaveBeenCalledTimes(1);
  });

  it("says when a search matches nothing", () => {
    render(<Feed items={[]} {...empty} query=" wifi " {...actions()} />);
    expect(screen.getByText("No clips match “wifi”")).toBeInTheDocument();
  });

  it("reports a failed first load, and keeps old items on a failed refresh", () => {
    const { rerender } = render(<Feed items={null} {...empty} error="disk full" {...actions()} />);
    expect(screen.getByRole("alert")).toHaveTextContent("disk full");
    rerender(
      <Feed
        items={[item({ kind: "text", text: "kept" })]}
        {...empty}
        error="timeout"
        {...actions()}
      />,
    );
    expect(screen.getByRole("alert")).toHaveTextContent("timeout");
    expect(screen.getByText("kept")).toBeInTheDocument();
  });

  it("lists every kind in order", () => {
    const items = [
      item({ id: "1", kind: "text", text: "a note" }),
      item({
        id: "2",
        kind: "link",
        link: { url: "https://x.example/", rawUrl: "https://x.example/", domain: "x.example" },
      }),
      item({ id: "3", kind: "file", file: { name: "f.txt", size: 10, downloaded: true } }),
    ];
    render(<Feed items={items} {...empty} {...actions()} />);
    const list = screen.getByRole("list", { name: "Clips" });
    expect(
      within(list)
        .getAllByRole("article")
        .map((a) => a.getAttribute("aria-label")),
    ).toEqual(["Text: a note", "Link to x.example", "File f.txt"]);
  });

  it("leads every card with a tone tile for its kind", () => {
    const items = [
      item({ id: "t", kind: "text", text: "a memo" }),
      item({
        id: "l",
        kind: "link",
        link: {
          url: "https://rust-lang.org/",
          rawUrl: "https://rust-lang.org/",
          domain: "rust-lang.org",
        },
      }),
      item({ id: "f", kind: "file", file: { name: "report.pdf", size: 10, downloaded: true } }),
    ];
    render(<Feed items={items} {...empty} {...actions()} />);
    const text = screen.getByRole("article", { name: "Text: a memo" });
    expect(within(text).getByText("T")).toHaveClass("text-tile");
    expect(within(text).getByText("T")).toHaveAttribute("data-tone", "text");
    const link = screen.getByRole("article", { name: "Link to rust-lang.org" });
    expect(within(link).getByText("R")).toHaveClass("link-monogram");
    expect(within(link).getByText("R")).toHaveAttribute("data-tone", "link");
    const file = screen.getByRole("article", { name: "File report.pdf" });
    expect(within(file).getByText("PDF")).toHaveAttribute("data-tone", "pdf");
    expect(within(file).getByText("PDF")).toHaveClass("file-badge");
  });

  it("groups pinned items into a collapsible section and splits Recent below", async () => {
    const user = userEvent.setup();
    const items = [
      item({ id: "1", kind: "text", text: "pinned note", pinned: true }),
      item({ id: "2", kind: "text", text: "recent note", pinned: false }),
    ];
    render(<Feed items={items} {...empty} {...actions()} />);
    expect(screen.getByText("Recent")).toBeInTheDocument();
    const toggle = screen.getByRole("button", { name: /Pinned/ });
    expect(toggle).toHaveAttribute("aria-expanded", "true");
    expect(screen.getByText("pinned note")).toBeInTheDocument();
    expect(screen.getByText("recent note")).toBeInTheDocument();

    await user.click(toggle);
    expect(toggle).toHaveAttribute("aria-expanded", "false");
    expect(screen.queryByText("pinned note")).toBeNull();
    expect(screen.getByText("recent note")).toBeInTheDocument();
  });

  it("filters clips by kind when multiple kinds are present", async () => {
    const user = userEvent.setup();
    const items = [
      item({ id: "1", kind: "text", text: "a note" }),
      item({
        id: "2",
        kind: "link",
        link: { url: "https://x.example/", rawUrl: "https://x.example/", domain: "x.example" },
      }),
      item({ id: "3", kind: "file", file: { name: "f.txt", size: 10, downloaded: true } }),
    ];
    render(<Feed items={items} {...empty} {...actions()} />);
    const group = screen.getByRole("group", { name: "Filter clips by type" });
    await user.click(within(group).getByRole("button", { name: "Links" }));
    expect(
      within(screen.getByRole("list", { name: "Clips" }))
        .getAllByRole("article")
        .map((a) => a.getAttribute("aria-label")),
    ).toEqual(["Link to x.example"]);

    await user.click(within(group).getByRole("button", { name: "Files" }));
    expect(
      within(screen.getByRole("list", { name: "Clips" }))
        .getAllByRole("article")
        .map((a) => a.getAttribute("aria-label")),
    ).toEqual(["File f.txt"]);

    await user.click(within(group).getByRole("button", { name: "All" }));
    expect(
      within(screen.getByRole("list", { name: "Clips" })).getAllByRole("article"),
    ).toHaveLength(3);
  });

  it("keeps focus and expanded text state when pinning or unpinning moves a card", async () => {
    const user = userEvent.setup();
    const longText = Array.from({ length: 12 }, (_, i) => `line ${i + 1}`).join("\n");
    const first = item({ id: "move-1", kind: "text", text: longText, pinned: false });
    const anchor = item({ id: "keep-2", kind: "text", text: "already pinned", pinned: true });
    const a = actions();
    const { rerender } = render(<Feed items={[first, anchor]} {...empty} {...a} />);

    await user.click(screen.getByRole("button", { name: "Show all" }));
    expect(screen.getByRole("button", { name: "Show less" })).toBeInTheDocument();

    const pinBtn = screen.getByRole("button", { name: "Pin" });
    pinBtn.focus();
    expect(pinBtn).toHaveFocus();
    await user.click(pinBtn);
    expect(a.onPin).toHaveBeenCalledWith(first, true);

    rerender(<Feed items={[{ ...first, pinned: true }, anchor]} {...empty} {...a} />);
    expect(pinBtn).toHaveFocus();
    expect(pinBtn).toHaveTextContent("Unpin");
    expect(screen.getByRole("button", { name: "Show less" })).toBeInTheDocument();

    rerender(<Feed items={[first, anchor]} {...empty} {...a} />);
    expect(pinBtn).toHaveFocus();
    expect(pinBtn).toHaveTextContent("Pin");
    expect(screen.getByRole("button", { name: "Show less" })).toBeInTheDocument();
  });

  it("re-opens a collapsed Pinned section when a newly pinned item arrives", async () => {
    const user = userEvent.setup();
    const pinnedFirst = item({ id: "p1", kind: "text", text: "first pin", pinned: true });
    const recentItem = item({ id: "r1", kind: "text", text: "later pin", pinned: false });
    const recentStay = item({ id: "r2", kind: "text", text: "still recent", pinned: false });
    const { rerender } = render(
      <Feed items={[pinnedFirst, recentItem, recentStay]} {...empty} {...actions()} />,
    );

    const toggle = screen.getByRole("button", { name: /Pinned/ });
    await user.click(toggle);
    expect(toggle).toHaveAttribute("aria-expanded", "false");
    expect(screen.queryByText("first pin")).toBeNull();

    rerender(
      <Feed
        items={[pinnedFirst, { ...recentItem, pinned: true }, recentStay]}
        {...empty}
        {...actions()}
      />,
    );
    expect(screen.getByRole("button", { name: /Pinned/ })).toHaveAttribute("aria-expanded", "true");
    expect(screen.getByText("later pin")).toBeInTheDocument();
    expect(screen.getByText("first pin")).toBeInTheDocument();
  });

  it("hides kind filters during search or single-kind lists and resets vanished filters", async () => {
    const user = userEvent.setup();
    const textItem = item({ id: "t1", kind: "text", text: "note body" });
    const linkItem = item({
      id: "l1",
      kind: "link",
      link: { url: "https://x.example/", rawUrl: "https://x.example/", domain: "x.example" },
    });
    const fileItem = item({
      id: "f1",
      kind: "file",
      file: { name: "doc.pdf", size: 42, downloaded: true },
    });

    const { rerender } = render(<Feed items={[textItem]} {...empty} {...actions()} />);
    expect(screen.queryByRole("group", { name: "Filter clips by type" })).toBeNull();

    rerender(<Feed items={[textItem, linkItem]} {...empty} query="note" {...actions()} />);
    expect(screen.queryByRole("group", { name: "Filter clips by type" })).toBeNull();

    rerender(<Feed items={[textItem, linkItem]} {...empty} {...actions()} />);
    const group = screen.getByRole("group", { name: "Filter clips by type" });
    await user.click(within(group).getByRole("button", { name: "Links" }));
    expect(screen.queryByText("note body")).toBeNull();

    rerender(<Feed items={[textItem, fileItem]} {...empty} {...actions()} />);
    expect(screen.getByText("note body")).toBeInTheDocument();
    expect(screen.getByText("doc.pdf")).toBeInTheDocument();

    rerender(<Feed items={[textItem, linkItem]} {...empty} {...actions()} />);
    await user.click(
      within(screen.getByRole("group", { name: "Filter clips by type" })).getByRole("button", {
        name: "Links",
      }),
    );
    expect(screen.queryByText("note body")).toBeNull();

    rerender(<Feed items={[textItem, linkItem]} {...empty} query="x" {...actions()} />);
    rerender(<Feed items={[textItem, linkItem]} {...empty} {...actions()} />);
    expect(screen.getByText("note body")).toBeInTheDocument();
    expect(screen.getByText("x.example")).toBeInTheDocument();
  });
});

describe("QrCode", () => {
  it("draws the invite as SVG path modules", () => {
    const qr = qrPath("scrip://pair/abcdef");
    expect(qr).not.toBeNull();
    expect(qr?.size).toBeGreaterThanOrEqual(21);
    expect(qr?.d).toMatch(/^M\d+ \d+h1v1h-1z/);
    render(<QrCode text="scrip://pair/abcdef" label="Invite as a QR code" />);
    expect(screen.getByRole("img", { name: "Invite as a QR code" }).tagName).toBe("svg");
  });

  it("draws nothing for text too long for a code", () => {
    expect(qrPath("x".repeat(10_000))).toBeNull();
  });
});
