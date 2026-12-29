import { fireEvent, render, screen } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import { BoardAppearancePopover } from "./BoardAppearancePopover";

describe("BoardAppearancePopover", () => {
  it("emits color swatch, preset symbol, Auto reset, and custom symbol changes", () => {
    const onChangeAppearance = vi.fn();
    const onClose = vi.fn();

    const { rerender } = render(
      <BoardAppearancePopover
        x={100}
        y={120}
        title="Roadmap"
        colorToken="terracotta"
        symbol={null}
        coverAsset={null}
        onChangeAppearance={onChangeAppearance}
        onClose={onClose}
      />,
    );

    fireEvent.click(screen.getByTestId("board-color-moss"));
    expect(onChangeAppearance).toHaveBeenLastCalledWith({
      colorToken: "moss",
      symbol: null,
    });

    rerender(
      <BoardAppearancePopover
        x={100}
        y={120}
        title="Roadmap"
        colorToken="moss"
        symbol={null}
        coverAsset={null}
        onChangeAppearance={onChangeAppearance}
        onClose={onClose}
      />,
    );

    fireEvent.click(screen.getByTestId("board-symbol-rocket"));
    expect(onChangeAppearance).toHaveBeenLastCalledWith({
      colorToken: "moss",
      symbol: "🚀",
    });

    rerender(
      <BoardAppearancePopover
        x={100}
        y={120}
        title="Roadmap"
        colorToken="moss"
        symbol="🚀"
        coverAsset={null}
        onChangeAppearance={onChangeAppearance}
        onClose={onClose}
      />,
    );

    const input = screen.getByTestId("board-symbol-input");
    fireEvent.change(input, { target: { value: "  🎯  " } });
    fireEvent.click(screen.getByTestId("board-symbol-apply"));
    expect(onChangeAppearance).toHaveBeenLastCalledWith({
      colorToken: "moss",
      symbol: "🎯",
    });

    fireEvent.click(screen.getByTestId("board-symbol-auto"));
    expect(onChangeAppearance).toHaveBeenLastCalledWith({
      colorToken: "moss",
      symbol: null,
    });

    fireEvent.keyDown(window, { key: "Escape" });
    expect(onClose).toHaveBeenCalled();
  });

  it("offers removing an active image cover when one is set", () => {
    const onRemoveCover = vi.fn();
    render(
      <BoardAppearancePopover
        x={80}
        y={80}
        title="Design"
        colorToken="sky"
        symbol="🎨"
        coverAsset={{
          id: "asset-1",
          fileName: "cover.png",
          mimeType: "image/png",
          width: 200,
          height: 200,
          sizeBytes: 1024,
          filePath: "cover.png",
        }}
        onChangeAppearance={vi.fn()}
        onRemoveCover={onRemoveCover}
        onClose={vi.fn()}
      />,
    );

    fireEvent.click(screen.getByRole("button", { name: "Remove cover" }));
    expect(onRemoveCover).toHaveBeenCalledTimes(1);
  });
});
