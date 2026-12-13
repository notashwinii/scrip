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
    expect(pre).toHaveClass("font-mono");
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
    expect(screen.getByText("Pinned")).toBeInTheDocument();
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
    expect(document.querySelector("img, script, b, i, svg")).toBeNull();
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
