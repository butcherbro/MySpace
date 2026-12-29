import { useCallback, useState, type Dispatch, type SetStateAction } from "react";
import { SetBoardAppearanceCommand } from "../commands/board-commands";
import type { CommandDispatcher } from "../commands/command-dispatcher";
import { errorMessage } from "../services/error-message";
import type { IdGenerator } from "../services/id-generator";
import { pickImageFile } from "../services/asset-picker";
import type {
  AssetDto,
  BoardPortalDto,
  CardDto,
  QuickBoardDto,
  WorkspaceGateway,
} from "../services/workspace-gateway";
import type { BoardViewAction } from "../state/current-board-store";
import type { CardWrites } from "../state/card-writes";

/**
 * Board cover and appearance actions: set cover from clipboard, choose a file,
 * remove cover, or change fallback color & icon. Each updates the local portal
 * and shortcut projection immediately so the tile re-renders without a full reload.
 */

export interface BoardCoverOptions {
  /** The card the context menu is open on; without it there is nothing to cover. */
  contextMenu: { cardId: string; x?: number; y?: number } | null;
  cards: CardDto[];
  gateway: WorkspaceGateway;
  dispatcher: CommandDispatcher;
  idGenerator: IdGenerator;
  dispatch: Dispatch<BoardViewAction>;
  /** Applies every local card change to the refs and the store together. */
  cardWrites: CardWrites;
  setQuickBoards: Dispatch<SetStateAction<QuickBoardDto[]>>;
}

export interface BoardAppearancePopoverState {
  boardId: string;
  x: number;
  y: number;
  title: string;
  colorToken: string;
  symbol: string | null;
  coverAsset: AssetDto | null;
}

export interface BoardCoverController {
  handleSetCoverFromClipboard: () => Promise<void>;
  handleChooseCover: () => Promise<void>;
  handleRemoveCover: (explicitBoardId?: string) => Promise<void>;
  appearancePopover: BoardAppearancePopoverState | null;
  openAppearancePopover: () => void;
  closeAppearancePopover: () => void;
  handleChangeAppearance: (next: { colorToken: string; symbol: string | null }) => Promise<void>;
}

function boardTargetOfCard(card: CardDto | undefined) {
  if (!card) return null;
  if (card.kind === "board_portal") return card.target;
  if (card.kind === "board_shortcut" && card.target !== null) return card.target;
  return null;
}

function resolveAppearancePopover(
  anchor: { boardId: string; x: number; y: number } | null,
  cards: CardDto[],
): BoardAppearancePopoverState | null {
  if (!anchor) return null;
  for (const card of cards) {
    const target = boardTargetOfCard(card);
    if (target && target.id === anchor.boardId) {
      return {
        boardId: target.id,
        x: anchor.x,
        y: anchor.y,
        title: target.title,
        colorToken: target.colorToken,
        symbol: target.symbol,
        coverAsset: target.coverAsset,
      };
    }
  }
  return null;
}

export function useBoardCover(options: BoardCoverOptions): BoardCoverController {
  const { contextMenu, cards, gateway, dispatcher, idGenerator, dispatch, cardWrites, setQuickBoards } = options;
  const [appearanceAnchor, setAppearanceAnchor] = useState<{ boardId: string; x: number; y: number } | null>(null);

  const appearancePopover = resolveAppearancePopover(appearanceAnchor, cards);

  const openAppearancePopover = useCallback(() => {
    if (!contextMenu) return;
    const target = boardTargetOfCard(cards.find((c) => c.id === contextMenu.cardId));
    if (!target) return;
    setAppearanceAnchor({ boardId: target.id, x: contextMenu.x ?? 0, y: contextMenu.y ?? 0 });
  }, [contextMenu, cards]);

  const closeAppearancePopover = useCallback(() => {
    setAppearanceAnchor(null);
  }, []);

  const handleChangeAppearance = useCallback(
    async (next: { colorToken: string; symbol: string | null }) => {
      const current = resolveAppearancePopover(appearanceAnchor, cards);
      if (!current) return;
      const { boardId, colorToken: prevColor, symbol: prevSymbol } = current;
      if (next.colorToken === prevColor && next.symbol === prevSymbol) return;
      try {
        await dispatcher.execute(
          new SetBoardAppearanceCommand(
            idGenerator.nextId(),
            boardId,
            { colorToken: next.colorToken, symbol: next.symbol },
            { colorToken: prevColor, symbol: prevSymbol },
          ),
        );
        cardWrites.apply({
          type: "boardAppearanceChanged",
          boardId,
          colorToken: next.colorToken,
          symbol: next.symbol,
        });
        setQuickBoards((boards) =>
          boards.map((quickBoard) =>
            quickBoard.boardId === boardId
              ? { ...quickBoard, colorToken: next.colorToken, symbol: next.symbol }
              : quickBoard,
          ),
        );
      } catch (e) {
        dispatch({ type: "failed", message: errorMessage(e) });
      }
    },
    [appearanceAnchor, cards, dispatcher, idGenerator, cardWrites, setQuickBoards, dispatch],
  );

  const handleSetCoverFromClipboard = useCallback(async () => {
    if (!contextMenu) return;
    const portal = cards.find(
      (c): c is BoardPortalDto => c.kind === "board_portal" && c.id === contextMenu.cardId,
    );
    if (!portal) return;
    try {
      const asset = await gateway.importClipboardImage();
      await gateway.setBoardCover({ boardId: portal.target.id, assetId: asset.id });
      cardWrites.apply({ type: "boardCoverChanged", boardId: portal.target.id, coverAsset: asset });
      setQuickBoards((boards) =>
        boards.map((quickBoard) =>
          quickBoard.boardId === portal.target.id
            ? { ...quickBoard, coverAsset: asset }
            : quickBoard,
        ),
      );
    } catch (e) {
      dispatch({ type: "failed", message: errorMessage(e) });
    }
    // dispatch и setQuickBoards стабильны (useReducer/useState), но вне App
    // линтер этого не видит — указываем явно.
  }, [contextMenu, cards, gateway, dispatch, cardWrites, setQuickBoards]);

  const handleChooseCover = useCallback(async () => {
    if (!contextMenu) return;
    const portal = cards.find(
      (c): c is BoardPortalDto => c.kind === "board_portal" && c.id === contextMenu.cardId,
    );
    if (!portal) return;
    const picked = await pickImageFile();
    if (!picked) return;
    try {
      const asset = await gateway.importAsset({
        id: idGenerator.nextId(),
        sourcePath: picked.path,
        fileName: picked.fileName,
        mimeType: picked.mimeType,
      });
      await gateway.setBoardCover({ boardId: portal.target.id, assetId: asset.id });
      // Не cardReplaced с копией портала из замыкания: за секунды выбора файла
      // портал мог уйти на новую ревизию, и устаревшая копия была бы отброшена.
      cardWrites.apply({ type: "boardCoverChanged", boardId: portal.target.id, coverAsset: asset });
      setQuickBoards((boards) =>
        boards.map((quickBoard) =>
          quickBoard.boardId === portal.target.id
            ? { ...quickBoard, coverAsset: asset }
            : quickBoard,
        ),
      );
    } catch (e) {
      dispatch({ type: "failed", message: errorMessage(e) });
    }
  }, [contextMenu, cards, gateway, idGenerator, dispatch, cardWrites, setQuickBoards]);

  const handleRemoveCover = useCallback(
    async (explicitBoardId?: string) => {
      const targetBoardId =
        explicitBoardId ??
        (contextMenu
          ? boardTargetOfCard(cards.find((c) => c.id === contextMenu.cardId))?.id
          : undefined);
      if (!targetBoardId) return;
      try {
        await gateway.removeBoardCover(targetBoardId);
        cardWrites.apply({ type: "boardCoverChanged", boardId: targetBoardId, coverAsset: null });
        setQuickBoards((boards) =>
          boards.map((quickBoard) =>
            quickBoard.boardId === targetBoardId
              ? { ...quickBoard, coverAsset: null }
              : quickBoard,
          ),
        );
      } catch (e) {
        dispatch({ type: "failed", message: errorMessage(e) });
      }
    },
    [contextMenu, cards, gateway, dispatch, cardWrites, setQuickBoards],
  );

  return {
    handleSetCoverFromClipboard,
    handleChooseCover,
    handleRemoveCover,
    appearancePopover,
    openAppearancePopover,
    closeAppearancePopover,
    handleChangeAppearance,
  };
}
