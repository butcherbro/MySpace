// Internal card registry: maps persisted domain card kinds to renderers.
//
// This is composition, not a plugin SDK (ADR/repo guidance): it has no
// filesystem, Tauri, SQL, or network behavior. It lets `App` render a mixed
// board of notes and board portals through one typed entry point.

import type { ReactNode } from "react";
import type { CardDto } from "../services/workspace-gateway";
import type { NoteEditorCommands } from "../editor/editor-commands";
import type { TextColorId } from "../editor/text-color";
import { BoardPortalCard } from "./board/BoardPortalCard";
import { NoteCard } from "./note/NoteCard";
import { ImageCard } from "./image/ImageCard";
import { EmbedCard } from "./link/EmbedCard";
import { FolderShortcutCard } from "./folder/FolderShortcutCard";
import { FileCard } from "./file/FileCard";
import { BoardShortcutCard } from "./board/BoardShortcutCard";
import { GroupCard } from "./group/GroupCard";
import type { DocumentSave } from "../editor/corrupt-document";
import type { ResizeOptions } from "./resize-options";
// The single card-kind list and per-kind capability registry live in
// ./card-kinds.ts (kept out of this JSX-heavy file so importing the plain
// data doesn't pull in every card component, and so react-refresh's
// components-only-exports rule stays happy here).

export interface CardRenderContext {
  /** Whether the card (a note, or a group being renamed) is currently being edited. */
  editing: boolean;
  /** Exit note editing. */
  onDeactivate: () => void;
  /** Persist note content as an authoritative document. */
  onUpdateNote: DocumentSave;
  /** Finalize note editing and optionally convert the note into a Link Card. */
  onFinalizeNote: DocumentSave;
  /** Persist an image card's caption. */
  onUpdateImageCaption: DocumentSave;
  /** Finalize an image caption edit (blur): closes its undo entry. */
  onFinalizeImageCaption: DocumentSave;
  /** Persist an embed (Link) card's description body. */
  onUpdateEmbedDescription: DocumentSave;
  /** Finalize a Link Card description edit (blur): closes its undo entry. */
  onFinalizeEmbedDescription: DocumentSave;
  /** Retry metadata enrichment for a failed Link Card. */
  onRetryEmbedMetadata: (id: string) => void;
  /** Open a board portal. */
  onOpenBoard: (boardId: string) => void;
  /** Rename a board. */
  onRenameBoard: (boardId: string, title: string) => void;
  /** Request a context menu (right-click) for a card. */
  onContextMenu: (cardId: string, x: number, y: number) => void;
  /** Persist a manual resize (width/height), or an automatic fit (`auto`). */
  onResizeNote: (id: string, width: number, height: number, options?: ResizeOptions) => void;
  /** Persist a manual resize for image cards. */
  onResizeImage: (id: string, width: number, height: number) => void;
  /** Persist a manual resize for embed (Link) cards, or an automatic fit (`auto`). */
  onResizeEmbed: (id: string, width: number, height: number, options?: ResizeOptions) => void;
  /** Persist a manual resize for folder shortcuts. */
  onResizeFilesystemAlias: (id: string, width: number, height: number) => void;
  /** Fetch the bounded live folder preview exactly when a shortcut mounts. */
  onLoadFolderPreview: (id: string) => Promise<import("../services/workspace-gateway").FolderPreviewDto>;
  /** Reveal the resolved bookmark in Finder without exposing its path to JS. */
  onOpenFolderInFinder: (id: string) => void;
  /** Pick a folder on this computer for a shortcut made on another device (ADR-0012). */
  onPointFolderShortcutHere: (id: string) => void;
  /** Open a File Card's stored copy in the default external app. */
  onOpenFileCard: (id: string) => void;
  /** Reveal a File Card's original source in Finder (selected). */
  onRevealFileCard: (id: string) => void;
  /** Persist a manual resize for File Cards. */
  onResizeFileCard: (id: string, width: number, height: number) => void;
  /** Сохранить ручное изменение размера группы. */
  onResizeGroup: (id: string, width: number, height: number) => void;
  /** Войти в переименование группы (то же состояние «правится», что у заметки). */
  onStartRenameGroup: (id: string) => void;
  /** Сохранить новое название группы. */
  onRenameGroup: (id: string, title: string) => void;
  /** The portal currently being hovered during a card drag, if any. */
  highlightedPortalId: string | null;
  /** Transient search phrase to highlight inside cards (UI-only). */
  highlightQuery: string;
  /** Called with the active note's editing command surface (or null). */
  onNoteCommands: (commands: NoteEditorCommands | null) => void;
  /** Called with the active note's bold-active state. */
  onNoteBoldStateChange: (active: boolean) => void;
  /** Called with the active note's italic-active state. */
  onNoteItalicStateChange: (active: boolean) => void;
  /** Called with the active note's strike-active state. */
  onNoteStrikeStateChange: (active: boolean) => void;
  /** Called with the active note's text color. */
  onNoteTextColorChange: (color: TextColorId) => void;
}

/** Renders a persisted card into the canvas. */
export function renderCard(card: CardDto, ctx: CardRenderContext): ReactNode {
  if (card.kind === "note") {
    return (
      <NoteCard
        note={card}
        editing={ctx.editing}
        onDeactivate={ctx.onDeactivate}
        onUpdate={ctx.onUpdateNote}
        onFinalize={ctx.onFinalizeNote}
        onContextMenu={ctx.onContextMenu}
        onResize={ctx.onResizeNote}
        highlightQuery={ctx.highlightQuery}
        onCommandsReady={ctx.onNoteCommands}
        onBoldStateChange={ctx.onNoteBoldStateChange}
        onItalicStateChange={ctx.onNoteItalicStateChange}
        onStrikeStateChange={ctx.onNoteStrikeStateChange}
        onTextColorChange={ctx.onNoteTextColorChange}
      />
    );
  }

  if (card.kind === "image") {
    return (
      <ImageCard
        image={card}
        onUpdate={ctx.onUpdateImageCaption}
        onFinalize={ctx.onFinalizeImageCaption}
        onResize={ctx.onResizeImage}
        onContextMenu={ctx.onContextMenu}
        highlightQuery={ctx.highlightQuery}
      />
    );
  }

  if (card.kind === "embed") {
    return (
      <EmbedCard
        embed={card}
        onUpdate={ctx.onUpdateEmbedDescription}
        onFinalize={ctx.onFinalizeEmbedDescription}
        onResize={ctx.onResizeEmbed}
        onContextMenu={ctx.onContextMenu}
        onRetryMetadata={ctx.onRetryEmbedMetadata}
        highlightQuery={ctx.highlightQuery}
      />
    );
  }

  if (card.kind === "filesystem_alias") {
    return <FolderShortcutCard alias={card} loadPreview={ctx.onLoadFolderPreview} onOpenFinder={ctx.onOpenFolderInFinder} onResize={ctx.onResizeFilesystemAlias} onContextMenu={ctx.onContextMenu} onPointToLocalFolder={ctx.onPointFolderShortcutHere} />;
  }

  if (card.kind === "board_shortcut") {
    return (
      <BoardShortcutCard
        shortcut={card}
        onOpen={ctx.onOpenBoard}
        onContextMenu={ctx.onContextMenu}
        highlighted={card.id === ctx.highlightedPortalId}
      />
    );
  }

  if (card.kind === "file") {
    return (
      <FileCard
        file={card}
        onOpen={ctx.onOpenFileCard}
        onReveal={ctx.onRevealFileCard}
        onResize={ctx.onResizeFileCard}
        onContextMenu={ctx.onContextMenu}
      />
    );
  }

  if (card.kind === "group") {
    return (
      <GroupCard
        group={card}
        renaming={ctx.editing}
        onStartRename={ctx.onStartRenameGroup}
        onRename={ctx.onRenameGroup}
        onDeactivate={ctx.onDeactivate}
        onResize={ctx.onResizeGroup}
        onContextMenu={ctx.onContextMenu}
        highlightQuery={ctx.highlightQuery}
      />
    );
  }

  return (
    <BoardPortalCard
      portal={card}
      onOpen={ctx.onOpenBoard}
      onRename={ctx.onRenameBoard}
      onContextMenu={ctx.onContextMenu}
      highlighted={card.id === ctx.highlightedPortalId}
    />
  );
}
