/** Максимальная длина подписи на связи (совпадает с `CONNECTOR_LABEL_MAX_CHARS` в Rust). */
export const CONNECTOR_LABEL_MAX_CHARS = 200;

/** Обрезает пробелы по краям; пустую строку превращает в `null`. */
export function normalizeConnectorLabel(raw: string | null | undefined): string | null {
  if (raw === null || raw === undefined) return null;
  const trimmed = raw.trim();
  return trimmed.length === 0 ? null : trimmed;
}
