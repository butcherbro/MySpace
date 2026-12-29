// Paste-cards workspace command (todo.md №15): one dispatcher entry for a
// whole pasted group, so Cmd+Z undoes every duplicate at once.

import type {
  BoardPortalDto,
  BoardShortcutDto,
  ConnectorArrowEnds,
  ConnectorDto,
  EmbedCardDto,
  FileCardDto,
  Frame,
  GroupCreatedReceipt,
  LinkMetadataStatus,
  WorkspaceGateway,
} from "../services/workspace-gateway";
import type { WorkspaceCommand } from "./workspace-command";
import type { TrashItem } from "./trash-commands";

export interface PasteNoteSpec {
  kind: "note";
  id: string;
  boardId: string;
  frame: Frame;
  zIndex: number;
  documentJson: unknown;
  plainText: string;
  colorToken: string;
}

export interface PasteImageSpec {
  kind: "image";
  id: string;
  boardId: string;
  frame: Frame;
  zIndex: number;
  /** Copy-in model: the pasted card points at the same asset as the source. */
  assetId: string;
  captionJson: unknown;
  captionPlainText: string;
}

export interface PasteEmbedSpec {
  kind: "embed";
  id: string;
  boardId: string;
  frame: Frame;
  zIndex: number;
  sourceUrl: string;
  displayUrl: string;
  siteName: string | null;
  title: string;
  provider: string | null;
  descriptionJson: unknown;
  descriptionOrigin: "user" | "site" | null;
  previewAssetId: string | null;
  faviconAssetId: string | null;
  previewOrigin: "fetched" | "custom" | null;
  metadataStatus: LinkMetadataStatus;
  metadataError: string | null;
}

export interface PasteFileSpec {
  kind: "file";
  id: string;
  boardId: string;
  frame: Frame;
  zIndex: number;
  assetId: string;
  fileName: string;
  mimeType: string;
  previewText: string;
  previewAssetId: string | null;
}

/**
 * A copied Board Portal (todo.md №16): pasting it runs the same atomic
 * `duplicateBoard` backend call the "Duplicate" context-menu action uses.
 * `id` is the new portal card's id; `newBoardId` is the new board's id — both
 * frontend-generated, matching every other spec's `id` field. `sourceBoardId`
 * is the portal's own target, not the copied portal's id.
 */
export interface PasteBoardSpec {
  kind: "board";
  id: string;
  boardId: string;
  frame: Frame;
  zIndex: number;
  sourceBoardId: string;
  newBoardId: string;
}

/**
 * A copied board shortcut (todo.md №17): pasting it is a plain
 * `createBoardShortcut` call pointing at the same target — no recursion, no
 * new board id, unlike `PasteBoardSpec`.
 */
export interface PasteShortcutSpec {
  kind: "shortcut";
  id: string;
  boardId: string;
  frame: Frame;
  zIndex: number;
  targetBoardId: string;
}

export interface PasteGroupSpec {
  kind: "group";
  id: string;
  boardId: string;
  frame: Frame;
  zIndex: number;
  title: string;
  colorToken: string;
  memberIds: string[];
}

export interface PasteConnectorSpec {
  id: string;
  boardId: string;
  fromCardId: string;
  toCardId: string;
  colorToken: string;
  arrowEnds: ConnectorArrowEnds;
  label?: string | null;
}

export type PasteCardSpec =
  | PasteNoteSpec
  | PasteImageSpec
  | PasteEmbedSpec
  | PasteFileSpec
  | PasteBoardSpec
  | PasteShortcutSpec
  | PasteGroupSpec;

const PASTE_KIND_TO_TRASH_KIND: Record<PasteCardSpec["kind"], TrashItem["kind"]> = {
  note: "note",
  image: "image",
  embed: "embed",
  file: "file",
  board: "board_portal",
  shortcut: "board_shortcut",
  group: "group",
};

/**
 * Creates a group of pasted cards (notes/images/board duplicates/groups and
 * their internal connectors) as one gesture. Notes carry their
 * documentJson/plainText plus a follow-up color write (creation itself has no
 * color field); images reuse the source asset id — several cards can point at
 * one asset, and the backend GC already counts owners by
 * `image_cards.asset_id`, so this never risks deleting a shared asset. A board
 * spec's copy is itself atomic and recursive (ADR-0009); its resulting portal
 * DTO is returned from `execute` so the caller can place it on the canvas with
 * the backend-assigned title/counts, which — unlike a note/image — cannot be
 * predicted client-side.
 *
 * `undo` trashes every created card/board/group in a single batch (one Trash
 * entry, one restore), matching `TrashSelectionCommand`. A board spec
 * contributes `{ id: newBoardId, kind: "board_portal" }`, the same shape
 * `handleDeleteSelection` already sends for a live portal — `trashSelection`
 * resolves a `"board_portal"` item by board id, not portal card id.
 */
export interface PasteCardsResult {
  portals: BoardPortalDto[];
  /** Pasted shortcuts (todo.md №17), same reasoning as `portals`: the
   * target board's live identity is backend-assigned, not client-predicted. */
  shortcuts: BoardShortcutDto[];
  /** Pasted Link Cards (`embed`), carrying their authoritative asset projections. */
  embeds?: EmbedCardDto[];
  /** Pasted File Cards (`file`), carrying their authoritative asset projections. */
  files?: FileCardDto[];
  /** Pasted groups (ADR-0013), carrying each member's post-group revision. */
  groups: GroupCreatedReceipt[];
  /** Pasted internal connectors whose endpoints both landed in this batch. */
  connectors: ConnectorDto[];
}

export class PasteCardsCommand implements WorkspaceCommand<PasteCardsResult> {
  id: string;
  label = "Paste";
  private trashBatchId: string | null = null;

  constructor(
    id: string,
    private specs: PasteCardSpec[],
    private connectorSpecs: PasteConnectorSpec[] = [],
  ) {
    this.id = id;
  }

  async execute(gateway: WorkspaceGateway): Promise<PasteCardsResult> {
    if (this.trashBatchId) {
      await gateway.restoreTrashBatch(this.trashBatchId);
      this.trashBatchId = null;
      return { portals: [], shortcuts: [], embeds: [], files: [], groups: [], connectors: [] };
    }
    const portals: BoardPortalDto[] = [];
    const shortcuts: BoardShortcutDto[] = [];
    const embeds: EmbedCardDto[] = [];
    const files: FileCardDto[] = [];
    const groups: GroupCreatedReceipt[] = [];
    const connectors: ConnectorDto[] = [];
    for (const spec of this.specs) {
      if (spec.kind === "note") {
        await gateway.createNote({
          id: spec.id,
          boardId: spec.boardId,
          frame: spec.frame,
          zIndex: spec.zIndex,
          documentJson: spec.documentJson,
        });
        if (spec.colorToken !== "default") {
          await gateway.setNoteColor({ id: spec.id, colorToken: spec.colorToken });
        }
      } else if (spec.kind === "image") {
        await gateway.createImageCard({
          id: spec.id,
          boardId: spec.boardId,
          frame: spec.frame,
          zIndex: spec.zIndex,
          assetId: spec.assetId,
          captionJson: spec.captionJson,
        });
      } else if (spec.kind === "embed") {
        const created = await gateway.createEmbedCard({
          id: spec.id,
          boardId: spec.boardId,
          frame: spec.frame,
          zIndex: spec.zIndex,
          sourceUrl: spec.sourceUrl,
          displayUrl: spec.displayUrl,
          siteName: spec.siteName,
          title: spec.title,
          provider: spec.provider,
          descriptionJson: spec.descriptionJson,
          descriptionOrigin: spec.descriptionOrigin,
          previewAssetId: spec.previewAssetId,
          faviconAssetId: spec.faviconAssetId,
          previewOrigin: spec.previewOrigin,
          metadataStatus: spec.metadataStatus,
          metadataError: spec.metadataError,
        });
        embeds.push(created);
      } else if (spec.kind === "file") {
        const created = await gateway.cloneFileCard({
          id: spec.id,
          boardId: spec.boardId,
          frame: spec.frame,
          zIndex: spec.zIndex,
          assetId: spec.assetId,
          fileName: spec.fileName,
          mimeType: spec.mimeType,
          previewText: spec.previewText,
          previewAssetId: spec.previewAssetId,
        });
        files.push(created);
      } else if (spec.kind === "shortcut") {
        const created = await gateway.createBoardShortcut({
          id: spec.id,
          boardId: spec.boardId,
          frame: spec.frame,
          zIndex: spec.zIndex,
          targetBoardId: spec.targetBoardId,
        });
        shortcuts.push(created);
      } else if (spec.kind === "group") {
        const receipt = await gateway.createGroup({
          id: spec.id,
          boardId: spec.boardId,
          frame: spec.frame,
          zIndex: spec.zIndex,
          title: spec.title,
          colorToken: spec.colorToken,
          memberIds: spec.memberIds,
        });
        groups.push(receipt);
      } else {
        const receipt = await gateway.duplicateBoard({
          sourceBoardId: spec.sourceBoardId,
          targetBoardId: spec.boardId,
          newBoardId: spec.newBoardId,
          newPortalCardId: spec.id,
          frame: spec.frame,
        });
        portals.push(receipt.portal);
      }
    }
    for (const conn of this.connectorSpecs) {
      const created = await gateway.createConnector({
        id: conn.id,
        boardId: conn.boardId,
        fromCardId: conn.fromCardId,
        toCardId: conn.toCardId,
        colorToken: conn.colorToken,
        arrowEnds: conn.arrowEnds,
        ...(conn.label !== undefined ? { label: conn.label } : {}),
      });
      connectors.push(created);
    }
    return { portals, shortcuts, embeds, files, groups, connectors };
  }

  async undo(gateway: WorkspaceGateway): Promise<void> {
    this.trashBatchId = await gateway.trashSelection({
      items: this.specs.map((s) => ({
        id: s.kind === "board" ? s.newBoardId : s.id,
        kind: PASTE_KIND_TO_TRASH_KIND[s.kind],
      })),
    });
  }
}
