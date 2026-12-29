import {
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
  type CSSProperties,
  type FormEvent,
} from "react";
import type { AssetDto } from "../services/workspace-gateway";
import { BoardIdentityThumbnail } from "./BoardIdentityThumbnail";
import {
  BOARD_COLOR_OPTIONS,
  BOARD_SYMBOL_MAX_CHARS,
  BOARD_SYMBOL_PRESETS,
  normalizeBoardSymbol,
  type BoardColorToken,
} from "./board-appearance";
import "./board-appearance-popover.css";

export interface BoardAppearancePopoverProps {
  x: number;
  y: number;
  title: string;
  colorToken: string;
  symbol: string | null;
  coverAsset: AssetDto | null;
  onChangeAppearance: (next: { colorToken: string; symbol: string | null }) => void;
  onRemoveCover?: () => void;
  onClose: () => void;
}

const EDGE_MARGIN = 8;

export function BoardAppearancePopover({
  x,
  y,
  title,
  colorToken,
  symbol,
  coverAsset,
  onChangeAppearance,
  onRemoveCover,
  onClose,
}: BoardAppearancePopoverProps) {
  const popoverRef = useRef<HTMLDivElement>(null);
  const [position, setPosition] = useState({ left: x, top: y });
  const [prevSymbol, setPrevSymbol] = useState(symbol);
  const [customDraft, setCustomDraft] = useState(symbol ?? "");
  const hasCover = Boolean(coverAsset);

  if (symbol !== prevSymbol) {
    setPrevSymbol(symbol);
    setCustomDraft(symbol ?? "");
  }

  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") {
        event.preventDefault();
        onClose();
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [onClose]);

  useLayoutEffect(() => {
    const el = popoverRef.current;
    if (!el) return;
    const { width, height } = el.getBoundingClientRect();
    setPosition({
      left: Math.max(EDGE_MARGIN, Math.min(x, window.innerWidth - width - EDGE_MARGIN)),
      top: Math.max(EDGE_MARGIN, Math.min(y, window.innerHeight - height - EDGE_MARGIN)),
    });
  }, [x, y, hasCover]);

  const selectColor = (nextColor: BoardColorToken) => {
    if (nextColor === colorToken) return;
    onChangeAppearance({ colorToken: nextColor, symbol });
  };

  const selectSymbol = (nextSymbol: string | null) => {
    setCustomDraft(nextSymbol ?? "");
    if (nextSymbol === symbol) return;
    onChangeAppearance({ colorToken, symbol: nextSymbol });
  };

  const handleCustomSubmit = (event: FormEvent) => {
    event.preventDefault();
    const normalized = normalizeBoardSymbol(customDraft);
    setCustomDraft(normalized ?? "");
    if (normalized === symbol) return;
    onChangeAppearance({ colorToken, symbol: normalized });
  };

  return (
    <>
      <div
        ref={popoverRef}
        className="board-appearance-popover"
        style={position}
        role="dialog"
        aria-label="Board appearance"
        data-testid="board-appearance-popover"
      >
        <div className="board-appearance-popover__header">
          <BoardIdentityThumbnail
            title={title}
            colorToken={colorToken}
            symbol={symbol}
            coverAsset={null}
            size="portal"
            decorative
          />
          <div className="board-appearance-popover__meta">
            <span className="board-appearance-popover__title">{title || "Untitled board"}</span>
            <span className="board-appearance-popover__subtitle">Color &amp; Icon</span>
          </div>
        </div>

        {coverAsset && onRemoveCover && (
          <div className="board-appearance-popover__cover-notice">
            <span>Image cover hides color &amp; icon.</span>
            <button
              type="button"
              className="board-appearance-popover__link-btn"
              onClick={onRemoveCover}
            >
              Remove cover
            </button>
          </div>
        )}

        <div className="board-appearance-popover__section">
          <span className="board-appearance-popover__label">Color</span>
          <div className="board-appearance-popover__swatches" role="radiogroup" aria-label="Board color">
            {BOARD_COLOR_OPTIONS.map((option) => {
              const active = option.id === colorToken;
              return (
                <button
                  key={option.id}
                  type="button"
                  role="radio"
                  aria-checked={active}
                  aria-label={option.label}
                  title={option.label}
                  data-testid={`board-color-${option.id}`}
                  className={
                    active
                      ? "board-appearance-popover__swatch board-appearance-popover__swatch--active"
                      : "board-appearance-popover__swatch"
                  }
                  style={{ "--swatch-color": option.hex } as CSSProperties}
                  onClick={() => selectColor(option.id)}
                />
              );
            })}
          </div>
        </div>

        <div className="board-appearance-popover__section">
          <span className="board-appearance-popover__label">Icon</span>
          <div className="board-appearance-popover__symbols">
            <button
              type="button"
              aria-pressed={symbol === null}
              data-testid="board-symbol-auto"
              className={
                symbol === null
                  ? "board-appearance-popover__symbol-chip board-appearance-popover__symbol-chip--auto board-appearance-popover__symbol-chip--active"
                  : "board-appearance-popover__symbol-chip board-appearance-popover__symbol-chip--auto"
              }
              onClick={() => selectSymbol(null)}
            >
              Auto
            </button>
            {BOARD_SYMBOL_PRESETS.map((preset) => {
              const active = symbol === preset.symbol;
              return (
                <button
                  key={preset.symbol}
                  type="button"
                  aria-label={preset.label}
                  aria-pressed={active}
                  title={preset.label}
                  data-testid={`board-symbol-${preset.label.toLowerCase()}`}
                  className={
                    active
                      ? "board-appearance-popover__symbol-chip board-appearance-popover__symbol-chip--active"
                      : "board-appearance-popover__symbol-chip"
                  }
                  onClick={() => selectSymbol(preset.symbol)}
                >
                  {preset.symbol}
                </button>
              );
            })}
          </div>

          <form className="board-appearance-popover__custom" onSubmit={handleCustomSubmit}>
            <input
              type="text"
              className="board-appearance-popover__input"
              data-testid="board-symbol-input"
              aria-label="Custom symbol or emoji"
              placeholder="Custom emoji / text"
              value={customDraft}
              maxLength={BOARD_SYMBOL_MAX_CHARS * 2}
              onChange={(event) => setCustomDraft(event.target.value)}
              onKeyDown={(event) => {
                if (event.key === "Escape") {
                  event.preventDefault();
                  onClose();
                  return;
                }
                event.stopPropagation();
              }}
            />
            <button
              type="submit"
              className="board-appearance-popover__apply"
              data-testid="board-symbol-apply"
            >
              Apply
            </button>
          </form>
        </div>
      </div>
      <div
        className="board-appearance-popover__backdrop"
        data-testid="board-appearance-backdrop"
        onClick={onClose}
      />
    </>
  );
}
