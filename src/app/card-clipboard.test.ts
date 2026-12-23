import { describe, expect, it } from "vitest";
import {
  buildPastePlan,
  buildPasteSpecs,
  clearCardClipboard,
  readCardClipboard,
  readCardClipboardConnectors,
  setCardClipboard,
  type CopiedCard,
} from "./card-clipboard";

const asset = {
  id: "asset-shared-1",
  fileName: "cover.png",
  mimeType: "image/png",
  width: 400,
  height: 300,
  sizeBytes: 1234,
  filePath: "asset-shared-1.png",
};

describe("card clipboard buffer", () => {
  it("starts empty", () => {
    clearCardClipboard();
    expect(readCardClipboard()).toBeNull();
  });

  it("setCardClipboard([]) clears the buffer (nothing worth pasting)", () => {
    setCardClipboard([{ kind: "note", dx: 0, dy: 0, width: 1, height: 1, documentJson: {}, plainText: "", colorToken: "default" }]);
    setCardClipboard([]);
    expect(readCardClipboard()).toBeNull();
  });

  it("round-trips whatever was copied", () => {
    const cards: CopiedCard[] = [
      { kind: "note", dx: 0, dy: 0, width: 240, height: 120, documentJson: { a: 1 }, plainText: "hi", colorToken: "yellow" },
    ];
    setCardClipboard(cards);
    expect(readCardClipboard()).toEqual(cards);
  });
});

describe("buildPasteSpecs", () => {
  function makeIdGen() {
    let n = 0;
    return () => `new-${++n}`;
  }

  it("places a single card exactly at the cursor", () => {
    const copied: CopiedCard[] = [
      { kind: "note", dx: 0, dy: 0, width: 240, height: 120, documentJson: { a: 1 }, plainText: "hi", colorToken: "default" },
    ];
    const [spec] = buildPasteSpecs(copied, { x: 500, y: 300 }, "board-b", 3, makeIdGen());
    expect(spec).toEqual({
      kind: "note",
      id: "new-1",
      boardId: "board-b",
      frame: { x: 500, y: 300, width: 240, height: 120 },
      zIndex: 3,
      documentJson: { a: 1 },
      plainText: "hi",
      colorToken: "default",
    });
  });

  it("preserves the relative layout of a multi-card copy: the group's top-left lands at the cursor", () => {
    // Two cards copied together: note at (100,100), image at (340,180) — dx/dy
    // recorded relative to the group's top-left (100,100).
    const copied: CopiedCard[] = [
      { kind: "note", dx: 0, dy: 0, width: 240, height: 120, documentJson: {}, plainText: "", colorToken: "default" },
      { kind: "image", dx: 240, dy: 80, width: 200, height: 150, asset, captionJson: {}, captionPlainText: "" },
    ];
    const specs = buildPasteSpecs(copied, { x: 1000, y: 1000 }, "board-a", 0, makeIdGen());
    expect(specs[0].frame).toEqual({ x: 1000, y: 1000, width: 240, height: 120 });
    expect(specs[1].frame).toEqual({ x: 1240, y: 1080, width: 200, height: 150 });
    // Same relative offset between them as the source (240, 80).
    expect(specs[1].frame.x - specs[0].frame.x).toBe(240);
    expect(specs[1].frame.y - specs[0].frame.y).toBe(80);
  });

  it("an image spec reuses the copied card's asset id (copy-in model)", () => {
    const copied: CopiedCard[] = [
      { kind: "image", dx: 0, dy: 0, width: 200, height: 150, asset, captionJson: {}, captionPlainText: "cap" },
    ];
    const [spec] = buildPasteSpecs(copied, { x: 0, y: 0 }, "board-a", 0, makeIdGen());
    expect(spec.kind).toBe("image");
    expect((spec as { assetId: string }).assetId).toBe("asset-shared-1");
  });

  it("a board spec generates a fresh id for BOTH the portal card and the new board", () => {
    const copied: CopiedCard[] = [
      { kind: "board", dx: 0, dy: 0, width: 120, height: 112, sourceBoardId: "template" },
    ];
    const [spec] = buildPasteSpecs(copied, { x: 500, y: 300 }, "board-b", 0, makeIdGen());
    expect(spec).toEqual({
      kind: "board",
      id: "new-1",
      boardId: "board-b",
      frame: { x: 500, y: 300, width: 120, height: 112 },
      zIndex: 0,
      sourceBoardId: "template",
      newBoardId: "new-2",
    });
  });

  it("a shortcut spec reuses one fresh id and points at the SAME target board (todo.md №17)", () => {
    const copied: CopiedCard[] = [
      { kind: "shortcut", dx: 0, dy: 0, width: 120, height: 112, targetBoardId: "board-x" },
    ];
    const [spec] = buildPasteSpecs(copied, { x: 500, y: 300 }, "board-b", 0, makeIdGen());
    expect(spec).toEqual({
      kind: "shortcut",
      id: "new-1",
      boardId: "board-b",
      frame: { x: 500, y: 300, width: 120, height: 112 },
      zIndex: 0,
      targetBoardId: "board-x",
    });
  });

  it("assigns increasing zIndex from the given base, and pastes onto whatever boardId is passed (a different board than the source)", () => {
    const copied: CopiedCard[] = [
      { kind: "note", dx: 0, dy: 0, width: 240, height: 120, documentJson: {}, plainText: "", colorToken: "default" },
      { kind: "image", dx: 10, dy: 10, width: 200, height: 150, asset, captionJson: {}, captionPlainText: "" },
    ];
    const specs = buildPasteSpecs(copied, { x: 0, y: 0 }, "board-other", 5, makeIdGen());
    expect(specs.map((s) => s.zIndex)).toEqual([5, 6]);
    expect(specs.every((s) => s.boardId === "board-other")).toBe(true);
  });

  it("buildPastePlan orders nested groups bottom-up after leaves and remaps internal connectors", () => {
    const copied: CopiedCard[] = [
      { kind: "group", sourceId: "g-outer", groupSourceId: null, dx: 0, dy: 0, width: 500, height: 400, title: "Outer", colorToken: "blue" },
      { kind: "group", sourceId: "g-inner", groupSourceId: "g-outer", dx: 20, dy: 40, width: 300, height: 220, title: "Inner", colorToken: "green" },
      { kind: "note", sourceId: "n-1", groupSourceId: "g-inner", dx: 40, dy: 80, width: 120, height: 80, documentJson: {}, plainText: "one", colorToken: "default" },
      { kind: "note", sourceId: "n-2", groupSourceId: "g-outer", dx: 340, dy: 80, width: 120, height: 80, documentJson: {}, plainText: "two", colorToken: "yellow" },
    ];
    const plan = buildPastePlan(
      copied,
      [
        { fromSourceId: "n-1", toSourceId: "n-2", colorToken: "pink", arrowEnds: "both" },
        { fromSourceId: "n-1", toSourceId: "outside", colorToken: "gray", arrowEnds: "end" },
      ],
      { x: -15, y: 120 },
      "board-dest",
      10,
      makeIdGen(),
    );

    expect(plan.specs.map((s) => s.kind)).toEqual(["note", "note", "group", "group"]);
    const [note1, note2, inner, outer] = plan.specs;
    expect(note1.frame.x).toBe(40);
    expect(note1.frame.y).toBe(200);
    expect(inner).toMatchObject({
      kind: "group",
      boardId: "board-dest",
      zIndex: 0,
      title: "Inner",
      colorToken: "green",
      memberIds: [note1.id],
    });
    expect(outer).toMatchObject({
      kind: "group",
      boardId: "board-dest",
      zIndex: 0,
      title: "Outer",
      colorToken: "blue",
      memberIds: [inner.id, note2.id],
    });
    expect(plan.connectors).toEqual([
      {
        id: "new-5",
        boardId: "board-dest",
        fromCardId: note1.id,
        toCardId: note2.id,
        colorToken: "pink",
        arrowEnds: "both",
      },
    ]);
  });

  it("round-trips copied connectors alongside cards", () => {
    setCardClipboard(
      [{ kind: "note", sourceId: "n1", dx: 0, dy: 0, width: 100, height: 80, documentJson: {}, plainText: "a", colorToken: "default" }],
      [{ fromSourceId: "n1", toSourceId: "n2", colorToken: "blue", arrowEnds: "end" }],
    );
    expect(readCardClipboardConnectors()).toEqual([
      { fromSourceId: "n1", toSourceId: "n2", colorToken: "blue", arrowEnds: "end" },
    ]);
    clearCardClipboard();
    expect(readCardClipboardConnectors()).toEqual([]);
  });
});
