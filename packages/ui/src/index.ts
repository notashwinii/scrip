export type DropItemKind = "link" | "text" | "code" | "image" | "file";

export interface DropCardSummary {
  readonly id: string;
  readonly kind: DropItemKind;
  readonly title: string;
  readonly pinned: boolean;
  readonly createdAtMs: number;
}

export function sortDropCards(items: readonly DropCardSummary[]): DropCardSummary[] {
  return [...items].sort((a, b) => {
    if (a.pinned !== b.pinned) {
      return a.pinned ? -1 : 1;
    }
    if (b.createdAtMs !== a.createdAtMs) {
      return b.createdAtMs - a.createdAtMs;
    }
    return b.id.localeCompare(a.id);
  });
}
