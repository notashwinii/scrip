import { type DropCardSummary, sortDropCards } from "@scrip/ui";

export function prepareShelfFeed(cards: readonly DropCardSummary[]): DropCardSummary[] {
  return sortDropCards(cards);
}
