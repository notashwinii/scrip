import { act, fireEvent, render, screen } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import { NoticeStack, useNotices } from "./Notices.js";

function Harness() {
  const { notices, push } = useNotices();
  return (
    <>
      <button type="button" onClick={() => push("Copied")}>
        push
      </button>
      <NoticeStack notices={notices} />
    </>
  );
}

describe("NoticeStack", () => {
  it("fades a toast out for 150ms before removing it", () => {
    vi.useFakeTimers();
    try {
      render(<Harness />);
      fireEvent.click(screen.getByRole("button", { name: "push" }));
      expect(screen.getByText("Copied")).toBeInTheDocument();

      act(() => vi.advanceTimersByTime(3200));
      expect(screen.getByText("Copied")).toHaveAttribute("data-leaving", "true");

      act(() => vi.advanceTimersByTime(150));
      expect(screen.queryByText("Copied")).toBeNull();
    } finally {
      vi.useRealTimers();
    }
  });
});
