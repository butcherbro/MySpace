// Board-specific workspace commands.

import type {
  BoardShortcutDto,
  CreateBoardShortcutInput,
  CreateChildBoardInput,
  DuplicateBoardInput,
  DuplicateBoardReceipt,
  Frame,
  WorkspaceGateway,
} from "../services/workspace-gateway";
import type { WorkspaceCommand } from "./workspace-command";

/** Creates a child board + portal. `undo` trashes the board (and its portal). */
export class CreateChildBoardCommand implements WorkspaceCommand {
  id: string;
  label = "Create board";
  private trashBatchId: string | null = null;

  constructor(
    id: string,
    private input: CreateChildBoardInput,
  ) {
    this.id = id;
  }

  async execute(gateway: WorkspaceGateway): Promise<void> {
    if (this.trashBatchId) {
      await gateway.restoreTrashBatch(this.trashBatchId);
      this.trashBatchId = null;
      return;
    }
    await gateway.createChildBoard(this.input);
  }

  async undo(gateway: WorkspaceGateway): Promise<void> {
    this.trashBatchId = await gateway.trashBoard(this.input.boardId);
  }
}

/**
 * Duplicates a Board Portal's whole subtree recursively (todo.md №16). `undo`
 * trashes the new subtree via the existing Trash cascade — the same mechanism
 * `CreateChildBoardCommand` reuses above, and it already cascades correctly
 * because `duplicateBoard`'s new board is a completely ordinary board.
 */
export class DuplicateBoardCommand implements WorkspaceCommand<DuplicateBoardReceipt> {
  id: string;
  label = "Duplicate board";
  private trashBatchId: string | null = null;
  private receipt: DuplicateBoardReceipt | null = null;

  constructor(
    id: string,
    private input: DuplicateBoardInput,
  ) {
    this.id = id;
  }

  async execute(gateway: WorkspaceGateway): Promise<DuplicateBoardReceipt> {
    if (this.trashBatchId) {
      await gateway.restoreTrashBatch(this.trashBatchId);
      this.trashBatchId = null;
      if (!this.receipt) {
        throw new Error("duplicate board redo ran before its first execute");
      }
      return this.receipt;
    }
    this.receipt = await gateway.duplicateBoard(this.input);
    return this.receipt;
  }

  async undo(gateway: WorkspaceGateway): Promise<void> {
    if (!this.receipt) {
      throw new Error("duplicate board cannot be undone before it ran");
    }
    this.trashBatchId = await gateway.trashBoard(this.receipt.newBoardId);
  }
}

/**
 * Creates a board shortcut (todo.md №17): "Create shortcut" on a Board Portal
 * or on another shortcut. `undo` trashes just the new shortcut card — the
 * target board is never touched, matching `trash_note`'s leaf-only cascade.
 */
export class CreateBoardShortcutCommand implements WorkspaceCommand<BoardShortcutDto> {
  id: string;
  label = "Create shortcut";
  private trashBatchId: string | null = null;
  private created: BoardShortcutDto | null = null;

  constructor(
    id: string,
    private input: CreateBoardShortcutInput,
  ) {
    this.id = id;
  }

  async execute(gateway: WorkspaceGateway): Promise<BoardShortcutDto> {
    if (this.trashBatchId) {
      await gateway.restoreTrashBatch(this.trashBatchId);
      this.trashBatchId = null;
      if (!this.created) {
        throw new Error("create shortcut redo ran before its first execute");
      }
      return this.created;
    }
    this.created = await gateway.createBoardShortcut(this.input);
    return this.created;
  }

  async undo(gateway: WorkspaceGateway): Promise<void> {
    if (!this.created) {
      throw new Error("create shortcut cannot be undone before it ran");
    }
    this.trashBatchId = await gateway.trashNote(this.input.id);
  }
}

/** Renames a board. `undo` restores the previous title. */
export class RenameBoardCommand implements WorkspaceCommand {
  id: string;
  label = "Rename board";

  constructor(
    id: string,
    private boardId: string,
    private nextTitle: string,
    private prevTitle: string,
  ) {
    this.id = id;
  }

  async execute(gateway: WorkspaceGateway): Promise<void> {
    await gateway.renameBoard(this.boardId, this.nextTitle);
  }

  async undo(gateway: WorkspaceGateway): Promise<void> {
    await gateway.renameBoard(this.boardId, this.prevTitle);
  }
}

/**
 * Moves a Board to a new parent. `undo` reparents it back to the previous
 * parent and frame; both directions use the same `moveBoard` domain command and
 * carry the post-operation revisions so the inverse is revision-correct.
 */
export class MoveBoardCommand implements WorkspaceCommand {
  id: string;
  label = "Move board";

  constructor(
    id: string,
    private boardId: string,
    private prevParentBoardId: string,
    private prevFrame: Frame,
    private nextParentBoardId: string,
    private nextFrame: Frame,
    private boardRevision: number,
    private portalRevision: number,
  ) {
    this.id = id;
  }

  async execute(gateway: WorkspaceGateway): Promise<void> {
    await gateway.moveBoard({
      boardId: this.boardId,
      expectedBoardRevision: this.boardRevision,
      expectedPortalRevision: this.portalRevision,
      targetParentBoardId: this.nextParentBoardId,
      frame: this.nextFrame,
    });
    this.boardRevision += 1;
    this.portalRevision += 1;
  }

  async undo(gateway: WorkspaceGateway): Promise<void> {
    await gateway.moveBoard({
      boardId: this.boardId,
      expectedBoardRevision: this.boardRevision,
      expectedPortalRevision: this.portalRevision,
      targetParentBoardId: this.prevParentBoardId,
      frame: this.prevFrame,
    });
    this.boardRevision += 1;
    this.portalRevision += 1;
  }
}

/**
 * Moves a whole selection — leaf cards and Board Portals together — in one atomic
 * backend call, and reverses it from the receipt that call returned (ADR-0007).
 * The receipt is the undo's input, so neither direction guesses revisions or
 * frames, and a partially applied selection cannot be produced.
 */
export class MoveSelectionCommand
  implements WorkspaceCommand<import("../services/workspace-gateway").MoveSelectionToBoardReceipt>
{
  id: string;
  label = "Move selection";
  private receipt: import("../services/workspace-gateway").MoveSelectionToBoardReceipt | null = null;

  constructor(
    id: string,
    private input: import("../services/workspace-gateway").MoveSelectionToBoardInput,
  ) {
    this.id = id;
  }

  async execute(
    gateway: WorkspaceGateway,
  ): Promise<import("../services/workspace-gateway").MoveSelectionToBoardReceipt> {
    this.receipt = await gateway.moveSelectionToBoard(this.input);
    return this.receipt;
  }

  async undo(gateway: WorkspaceGateway): Promise<void> {
    if (!this.receipt) {
      throw new Error("move selection cannot be undone before it ran");
    }
    await gateway.undoMoveSelection(this.receipt);
  }
}

export interface BoardAppearanceSnapshot {
  colorToken: string;
  symbol: string | null;
}

/** Updates a board's fallback color token and symbol/icon. `undo` restores the previous pair. */
export class SetBoardAppearanceCommand implements WorkspaceCommand {
  id: string;
  label = "Change board appearance";

  constructor(
    id: string,
    private boardId: string,
    private next: BoardAppearanceSnapshot,
    private prev: BoardAppearanceSnapshot,
  ) {
    this.id = id;
  }

  async execute(gateway: WorkspaceGateway): Promise<void> {
    await gateway.setBoardAppearance({
      boardId: this.boardId,
      colorToken: this.next.colorToken,
      symbol: this.next.symbol,
    });
  }

  async undo(gateway: WorkspaceGateway): Promise<void> {
    await gateway.setBoardAppearance({
      boardId: this.boardId,
      colorToken: this.prev.colorToken,
      symbol: this.prev.symbol,
    });
  }
}
