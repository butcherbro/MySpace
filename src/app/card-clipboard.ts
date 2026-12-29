// Internal in-memory card clipboard (todo.md №15).
//
// Copy/paste of cards (notes, images) stays inside the app's own process, not
// the system pasteboard: WKWebView's Clipboard API only round-trips the
// well-known types (text/plain, text/html, image/png) — a custom mime type
// like `web application/x-myspace-cards+json` is rejected by
// `navigator.clipboard.write` (ClipboardItem only accepts a browser-approved
// whitelist), so there is no reliable way to stash structured card data on
// the system pasteboard and read it back. A module-level variable is the V1
// answer: it survives across a copy/paste within one window, which is the
// stated scope, and it never touches the system clipboard, so it cannot
// collide with or clobber the existing image-to-system-clipboard copy
// (`copyImageCards`, `gateway.copyImageCards`) or the text/html canvas-paste
// path (`use-canvas-paste.ts`).
//
// The buffer holds *relative* positions (offset from the copied group's
// top-left) so paste can re-place the whole group under the cursor while
// preserving their layout.

import type { AssetDto, ConnectorArrowEnds, Frame, LinkMetadataStatus } from "../services/workspace-gateway";
import type { PasteCardSpec, PasteConnectorSpec } from "../commands/paste-commands";

/**
 * A copied Board Portal (todo.md №16). Unlike a note/image, there is no
 * content to snapshot here — the backend's `duplicateBoard` reads the source
 * board's live content itself (ADR-0009), so the clipboard only needs to
 * remember which board to duplicate and the portal's own on-screen size.
 */
export interface CopiedBoardCard {
  kind: "board";
  sourceId?: string;
  groupSourceId?: string | null;
  dx: number;
  dy: number;
  width: number;
  height: number;
  sourceBoardId: string;
}

export interface CopiedNoteCard {
  kind: "note";
  sourceId?: string;
  groupSourceId?: string | null;
  dx: number;
  dy: number;
  width: number;
  height: number;
  documentJson: unknown;
  plainText: string;
  colorToken: string;
}

export interface CopiedImageCard {
  kind: "image";
  sourceId?: string;
  groupSourceId?: string | null;
  dx: number;
  dy: number;
  width: number;
  height: number;
  /** Copy-in model: the paste reuses this asset id, it never duplicates the file. */
  asset: AssetDto;
  captionJson: unknown;
  captionPlainText: string;
}

export interface CopiedEmbedCard {
  kind: "embed";
  sourceId?: string;
  groupSourceId?: string | null;
  dx: number;
  dy: number;
  width: number;
  height: number;
  sourceUrl: string;
  displayUrl: string;
  siteName: string | null;
  title: string;
  provider: string | null;
  descriptionJson: unknown;
  descriptionOrigin: "user" | "site" | null;
  previewAsset: AssetDto | null;
  faviconAsset: AssetDto | null;
  previewOrigin: "fetched" | "custom" | null;
  metadataStatus: LinkMetadataStatus;
  metadataError: string | null;
}

export interface CopiedFileCard {
  kind: "file";
  sourceId?: string;
  groupSourceId?: string | null;
  dx: number;
  dy: number;
  width: number;
  height: number;
  asset: AssetDto;
  previewText: string;
  previewAsset: AssetDto | null;
}

/**
 * A copied board shortcut (todo.md №17): pasting it creates a new shortcut
 * pointing at the SAME target board — never the source shortcut's own id, and
 * never remapped even if the source's target happens to be part of the
 * current selection (see docs/decisions/0010-board-shortcuts.md).
 */
export interface CopiedShortcutCard {
  kind: "shortcut";
  sourceId?: string;
  groupSourceId?: string | null;
  dx: number;
  dy: number;
  width: number;
  height: number;
  targetBoardId: string;
}

/**
 * A copied canvas group frame (ADR-0013). Its transitive members and nested
 * subgroups are copied alongside it with `groupSourceId` pointing here so paste
 * rebuilds the hierarchy bottom-up with fresh ids.
 */
export interface CopiedGroupCard {
  kind: "group";
  sourceId?: string;
  groupSourceId?: string | null;
  dx: number;
  dy: number;
  width: number;
  height: number;
  title: string;
  colorToken: string;
}

/** A live connector whose endpoints were both included in the copied selection. */
export interface CopiedConnector {
  fromSourceId: string;
  toSourceId: string;
  colorToken: string;
  arrowEnds: ConnectorArrowEnds;
  label?: string | null;
}

export type CopiedCard =
  | CopiedNoteCard
  | CopiedImageCard
  | CopiedEmbedCard
  | CopiedFileCard
  | CopiedBoardCard
  | CopiedShortcutCard
  | CopiedGroupCard;

interface CardClipboardPayload {
  cards: CopiedCard[];
  connectors: CopiedConnector[];
}

let buffer: CardClipboardPayload | null = null;

/** Replaces the buffer. An empty card array clears it (nothing worth pasting). */
export function setCardClipboard(cards: CopiedCard[], connectors: CopiedConnector[] = []): void {
  buffer = cards.length > 0 ? { cards, connectors } : null;
}

export function readCardClipboard(): CopiedCard[] | null {
  return buffer?.cards ?? null;
}

export function readCardClipboardConnectors(): CopiedConnector[] {
  return buffer?.connectors ?? [];
}

/** Test-only: reset module state between specs. */
export function clearCardClipboard(): void {
  buffer = null;
}

/**
 * Builds the full paste plan (card specs ordered leaves-first, groups bottom-up,
 * plus remapped internal connectors).
 */
export function buildPastePlan(
  copied: CopiedCard[],
  connectors: CopiedConnector[],
  cursor: { x: number; y: number },
  boardId: string,
  baseZIndex: number,
  nextId: () => string,
): { specs: PasteCardSpec[]; connectors: PasteConnectorSpec[] } {
  const originX = Math.max(0, cursor.x);
  const originY = Math.max(0, cursor.y);
  const sourceToNewId = new Map<string, string>();
  const entries = copied.map((card, originalIndex) => {
    const id = nextId();
    const newBoardId = card.kind === "board" ? nextId() : undefined;
    if (card.sourceId) sourceToNewId.set(card.sourceId, id);
    return { card, originalIndex, id, newBoardId };
  });

  const copiedGroupIds = new Set<string>();
  for (const entry of entries) {
    if (entry.card.kind === "group" && entry.card.sourceId) {
      copiedGroupIds.add(entry.card.sourceId);
    }
  }

  const membersByGroupSourceId = new Map<string, string[]>();
  for (const entry of entries) {
    const parentSourceId = entry.card.groupSourceId;
    if (parentSourceId && copiedGroupIds.has(parentSourceId)) {
      const members = membersByGroupSourceId.get(parentSourceId) ?? [];
      members.push(entry.id);
      membersByGroupSourceId.set(parentSourceId, members);
    }
  }

  const specs: PasteCardSpec[] = [];
  for (const entry of entries) {
    const c = entry.card;
    if (c.kind === "group") continue;
    const frame: Frame = {
      x: originX + c.dx,
      y: originY + c.dy,
      width: c.width,
      height: c.height,
    };
    const zIndex = baseZIndex + entry.originalIndex;
    if (c.kind === "note") {
      specs.push({
        kind: "note",
        id: entry.id,
        boardId,
        frame,
        zIndex,
        documentJson: c.documentJson,
        plainText: c.plainText,
        colorToken: c.colorToken,
      });
    } else if (c.kind === "image") {
      specs.push({
        kind: "image",
        id: entry.id,
        boardId,
        frame,
        zIndex,
        assetId: c.asset.id,
        captionJson: c.captionJson,
        captionPlainText: c.captionPlainText,
      });
    } else if (c.kind === "embed") {
      specs.push({
        kind: "embed",
        id: entry.id,
        boardId,
        frame,
        zIndex,
        sourceUrl: c.sourceUrl,
        displayUrl: c.displayUrl,
        siteName: c.siteName,
        title: c.title,
        provider: c.provider,
        descriptionJson: c.descriptionJson,
        descriptionOrigin: c.descriptionOrigin,
        previewAssetId: c.previewAsset?.id ?? null,
        faviconAssetId: c.faviconAsset?.id ?? null,
        previewOrigin: c.previewOrigin,
        metadataStatus: c.metadataStatus,
        metadataError: c.metadataError,
      });
    } else if (c.kind === "file") {
      specs.push({
        kind: "file",
        id: entry.id,
        boardId,
        frame,
        zIndex,
        assetId: c.asset.id,
        fileName: c.asset.fileName,
        mimeType: c.asset.mimeType,
        previewText: c.previewText,
        previewAssetId: c.previewAsset?.id ?? null,
      });
    } else if (c.kind === "shortcut") {
      specs.push({
        kind: "shortcut",
        id: entry.id,
        boardId,
        frame,
        zIndex,
        targetBoardId: c.targetBoardId,
      });
    } else {
      specs.push({
        kind: "board",
        id: entry.id,
        boardId,
        frame,
        zIndex,
        sourceBoardId: c.sourceBoardId,
        newBoardId: entry.newBoardId!,
      });
    }
  }

  const groupEntries = entries.filter(
    (entry): entry is typeof entry & { card: CopiedGroupCard } => entry.card.kind === "group",
  );
  const childrenByParentSource = new Map<string, typeof groupEntries>();
  for (const entry of groupEntries) {
    const parent = entry.card.groupSourceId;
    if (parent && copiedGroupIds.has(parent)) {
      const list = childrenByParentSource.get(parent) ?? [];
      list.push(entry);
      childrenByParentSource.set(parent, list);
    }
  }
  const visited = new Set<number>();
  const visiting = new Set<number>();
  const visitGroup = (entry: (typeof groupEntries)[number]) => {
    if (visited.has(entry.originalIndex) || visiting.has(entry.originalIndex)) return;
    visiting.add(entry.originalIndex);
    if (entry.card.sourceId) {
      for (const child of childrenByParentSource.get(entry.card.sourceId) ?? []) {
        visitGroup(child);
      }
    }
    visiting.delete(entry.originalIndex);
    visited.add(entry.originalIndex);
    const c = entry.card;
    specs.push({
      kind: "group",
      id: entry.id,
      boardId,
      frame: {
        x: originX + c.dx,
        y: originY + c.dy,
        width: c.width,
        height: c.height,
      },
      zIndex: 0,
      title: c.title,
      colorToken: c.colorToken,
      memberIds: (c.sourceId ? membersByGroupSourceId.get(c.sourceId) : undefined) ?? [],
    });
  };
  for (const entry of groupEntries) visitGroup(entry);

  const connectorSpecs: PasteConnectorSpec[] = [];
  for (const conn of connectors) {
    const fromCardId = sourceToNewId.get(conn.fromSourceId);
    const toCardId = sourceToNewId.get(conn.toSourceId);
    if (!fromCardId || !toCardId || fromCardId === toCardId) continue;
    connectorSpecs.push({
      id: nextId(),
      boardId,
      fromCardId,
      toCardId,
      colorToken: conn.colorToken,
      arrowEnds: conn.arrowEnds,
      ...(conn.label !== undefined && conn.label !== null ? { label: conn.label } : {}),
    });
  }

  return { specs, connectors: connectorSpecs };
}

/**
 * Places a copied group under `cursor` (board-space), preserving the group's
 * relative layout (each card keeps its `dx`/`dy` offset from the group's
 * original top-left). Pure — the caller supplies fresh ids and the target
 * board, so this is safe to unit-test without any gateway/dispatcher.
 */
export function buildPasteSpecs(
  copied: CopiedCard[],
  cursor: { x: number; y: number },
  boardId: string,
  baseZIndex: number,
  nextId: () => string,
): PasteCardSpec[] {
  return buildPastePlan(copied, [], cursor, boardId, baseZIndex, nextId).specs;
}
