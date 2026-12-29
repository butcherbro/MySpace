// Board visual identity tokens: fallback palette and symbol presets.
// Color tokens match `COLOR_TOKENS` in `src-tauri/src/domain/board_service.rs`
// and `BoardIdentityThumbnail.tsx` so synced peers render identical tiles.

export const BOARD_COLOR_TOKENS = ["terracotta", "moss", "sky", "sand", "ink"] as const;

export type BoardColorToken = (typeof BOARD_COLOR_TOKENS)[number];

export interface BoardColorOption {
  id: BoardColorToken;
  label: string;
  hex: string;
}

export const BOARD_COLOR_OPTIONS: readonly BoardColorOption[] = [
  { id: "terracotta", label: "Terracotta", hex: "#c77b55" },
  { id: "moss", label: "Moss", hex: "#899b71" },
  { id: "sky", label: "Sky", hex: "#72a9c7" },
  { id: "sand", label: "Sand", hex: "#c3a66d" },
  { id: "ink", label: "Slate", hex: "#657482" },
];

export const BOARD_SYMBOL_MAX_CHARS = 8;

export interface BoardSymbolPreset {
  symbol: string;
  label: string;
}

export const BOARD_SYMBOL_PRESETS: readonly BoardSymbolPreset[] = [
  { symbol: "★", label: "Star" },
  { symbol: "◆", label: "Diamond" },
  { symbol: "●", label: "Circle" },
  { symbol: "▲", label: "Triangle" },
  { symbol: "✦", label: "Spark" },
  { symbol: "⚡", label: "Bolt" },
  { symbol: "🚀", label: "Rocket" },
  { symbol: "📁", label: "Folder" },
  { symbol: "📌", label: "Pin" },
  { symbol: "💡", label: "Idea" },
  { symbol: "🎨", label: "Design" },
  { symbol: "📚", label: "Docs" },
];

/** Normalizes a user-entered symbol to at most `BOARD_SYMBOL_MAX_CHARS` code points, or `null` if blank. */
export function normalizeBoardSymbol(raw: string | null | undefined): string | null {
  if (!raw) return null;
  const trimmed = raw.trim();
  if (trimmed.length === 0) return null;
  return Array.from(trimmed).slice(0, BOARD_SYMBOL_MAX_CHARS).join("");
}
