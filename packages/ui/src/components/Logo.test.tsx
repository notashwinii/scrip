import { render, screen } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import { ScripLogo, ScripMark } from "./Logo.js";

describe("ScripMark", () => {
  it("renders the two quarters with an accessible name when given a title", () => {
    const { container } = render(<ScripMark className="size-8" title="Scrip" />);
    const svg = screen.getByRole("img", { name: "Scrip" });
    // Interface marks crop to the ink; icons and favicons keep the full square.
    expect(svg).toHaveAttribute("viewBox", "39 39 178 178");
    const paths = container.querySelectorAll("path");
    expect(paths).toHaveLength(2);
    expect(paths[0]).toHaveAttribute("fill", "currentColor");
    expect(paths[1]).toHaveAttribute("class", "logo-secondary");
    expect(paths[0]).toHaveAttribute("d", "M123,123H39A84,84 0 0 1 123,39Z");
    expect(paths[1]).toHaveAttribute("d", "M133,133H217A84,84 0 0 1 133,217Z");
  });

  it("is decorative without a title", () => {
    const { container } = render(<ScripMark className="size-8" />);
    const svg = container.querySelector("svg");
    expect(svg).toHaveAttribute("aria-hidden", "true");
    expect(screen.queryByRole("img")).toBeNull();
  });
});

describe("ScripLogo", () => {
  it("renders one accessible name for the mark and wordmark", () => {
    render(<ScripLogo subtitle="Guest room" />);
    const logo = screen.getByRole("img", { name: "Scrip" });
    expect(logo).toHaveTextContent("Scrip");
    expect(logo).toHaveTextContent("Guest room");
  });
});
