// Состав групп (ADR-0013, ревизия 2026-10-28). Состав хранится у членов
// (`groupId`) и меняется только действием над самой карточкой; геометрия нужна
// лишь в момент броска карточки (`groupForDrop`). Двигать или растягивать рамку
// состав не меняет — иначе рамка, проехавшая по чужой заметке, забирала её себе.

import type { CanvasCard, CanvasFrame } from "./canvas-types";

type MembershipCard = Pick<CanvasCard, "id" | "kind" | "groupId">;

/**
 * Вся рамка `card` внутри рамки `group`: все четыре края, включительно, без
 * допуска. Карточка, касающаяся края изнутри, — внутри.
 */
export function isInsideGroup(card: CanvasFrame, group: CanvasFrame): boolean {
  return (
    card.x >= group.x &&
    card.y >= group.y &&
    card.x + card.width <= group.x + group.width &&
    card.y + card.height <= group.y + group.height
  );
}

/**
 * Id карточек, которые едут вместе с группой `groupId`, в порядке `cards`:
 * её члены и (транзитивно) члены вложенных групп. Сама группа — никогда.
 * Неизвестный id или карточка не-группа — пусто.
 */
export function groupMembers(groupId: string, cards: readonly MembershipCard[]): string[] {
  const group = cards.find((c) => c.id === groupId);
  if (!group || group.kind !== "group") return [];
  // visited: хранимые данные могут быть зациклены (синк), обход обязан кончиться.
  const visited = new Set<string>([groupId]);
  const members = new Set<string>();
  const queue = [groupId];
  while (queue.length > 0) {
    const current = queue.shift()!;
    for (const card of cards) {
      if (card.groupId !== current || visited.has(card.id)) continue;
      visited.add(card.id);
      members.add(card.id);
      if (card.kind === "group") queue.push(card.id);
    }
  }
  return cards.filter((c) => members.has(c.id)).map((c) => c.id);
}

/** Группа `groupId` и все группы, вложенные в неё транзитивно. */
export function descendantGroupIds(groupId: string, cards: readonly MembershipCard[]): Set<string> {
  const ids = new Set([groupId]);
  for (const id of groupMembers(groupId, cards)) {
    if (cards.find((c) => c.id === id)?.kind === "group") ids.add(id);
  }
  return ids;
}

/**
 * Группа, в которую попадает карточка, брошенная с рамкой `frame`: самая
 * маленькая по площади рамка-группа (не из `excluded`), целиком содержащая
 * `frame`; при равной площади — первая в порядке `cards`. `null` — ни одной.
 */
export function groupForDrop(
  frame: CanvasFrame,
  cards: readonly CanvasCard[],
  excluded: ReadonlySet<string>,
): string | null {
  let best: CanvasCard | null = null;
  for (const card of cards) {
    if (card.kind !== "group" || excluded.has(card.id) || !isInsideGroup(frame, card.frame)) continue;
    if (best === null || area(card.frame) < area(best.frame)) best = card;
  }
  return best?.id ?? null;
}

/**
 * Исходный набор id, расширенный всеми транзитивными членами любых групп в
 * нём, без дублей и с сохранением порядка.
 */
export function expandMovedCardIds(
  rootIds: readonly string[],
  cards: readonly MembershipCard[],
): string[] {
  const seen = new Set<string>();
  const out: string[] = [];
  const push = (id: string) => {
    if (seen.has(id)) return;
    seen.add(id);
    out.push(id);
  };
  for (const id of rootIds) {
    push(id);
    for (const memberId of groupMembers(id, cards)) push(memberId);
  }
  return out;
}

/**
 * Если набор состоит ровно из одной корневой группы (и любого числа её
 * вложенных подгрупп/членов) без свободных карточек снаружи — возвращает id
 * этой корневой группы; иначе `null`.
 */
export function singleRootGroupId(
  items: readonly { cardId: string; kind: string; groupId?: string | null }[],
): string | null {
  const groups = items.filter((item) => item.kind === "group");
  if (groups.length === 0) return null;
  const groupById = new Map(groups.map((g) => [g.cardId, g]));
  const roots = groups.filter((g) => !g.groupId || !groupById.has(g.groupId));
  if (roots.length !== 1) return null;
  const rootId = roots[0].cardId;
  const reachesRoot = (startGroupId: string): boolean => {
    const visited = new Set<string>();
    let current: string | null | undefined = startGroupId;
    while (current && groupById.has(current) && !visited.has(current)) {
      if (current === rootId) return true;
      visited.add(current);
      current = groupById.get(current)?.groupId;
    }
    return false;
  };
  if (groups.some((g) => g.cardId !== rootId && !reachesRoot(g.cardId))) return null;
  for (const item of items) {
    if (item.kind === "group") continue;
    if (!item.groupId || !reachesRoot(item.groupId)) return null;
  }
  return rootId;
}

function area(frame: CanvasFrame): number {
  return frame.width * frame.height;
}
