//! Free-spot placement for cards created by an agent (MCP `add_items`,
//! `create_board`): new cards flow into rows next to the board's existing
//! cards instead of piling up in one column.

use rusqlite::Connection;

use crate::domain::errors::WorkspaceError;

/// Gap between placed cards.
pub const GAP: f64 = 24.0;
const LEFT: f64 = 40.0;
const TOP: f64 = 40.0;
/// Ширина ряда: не уже обычного экрана ноутбука и не шире двух экранов,
/// чтобы одна далёкая карточка пользователя не растянула ряд на километр.
const MIN_ROW_WIDTH: f64 = 1600.0;
const MAX_ROW_WIDTH: f64 = 2400.0;
/// Default max cards per row inside one block.
pub const GROUP_COLUMNS: usize = 4;
/// Extra space a block keeps to its right and below, so neighbouring blocks
/// read as separate groups rather than one grid.
const BLOCK_GAP: f64 = 72.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// Places cards one by one on the board's skyline: the lowest free spot
/// above which nothing stands, leftmost on ties. Each placed card joins the
/// obstacles, so a batch never overlaps itself or the existing cards.
pub struct Placer {
    cards: Vec<Rect>,
    right: f64,
}

impl Placer {
    pub fn new(cards: Vec<Rect>) -> Self {
        let content_right = cards.iter().map(|c| c.x + c.width).fold(LEFT, f64::max);
        let row = (content_right - LEFT).clamp(MIN_ROW_WIDTH, MAX_ROW_WIDTH);
        Self {
            cards,
            right: LEFT + row,
        }
    }

    /// Active canvas cards of `board_id` as obstacles (Unsorted cards sit in
    /// the side panel, not on the canvas).
    pub fn for_board(conn: &Connection, board_id: &str) -> Result<Self, WorkspaceError> {
        let mut stmt = conn.prepare(
            "SELECT x, y, width, height FROM cards
             WHERE board_id = ?1 AND deleted_at IS NULL AND unsorted = 0",
        )?;
        let cards = stmt
            .query_map([board_id], |r| {
                Ok(Rect {
                    x: r.get(0)?,
                    y: r.get(1)?,
                    width: r.get(2)?,
                    height: r.get(3)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self::new(cards))
    }

    /// Top-left corner for a `width` × `height` card; the card is reserved.
    pub fn place(&mut self, width: f64, height: f64) -> (f64, f64) {
        // Кандидаты по x: левый край, выравнивание по левым краям колонок
        // пользователя и место сразу справа от каждой карточки.
        let mut xs = vec![LEFT];
        for c in &self.cards {
            xs.push(c.x);
            xs.push(c.x + c.width + GAP);
        }
        let mut best: Option<(f64, f64)> = None;
        for x in xs {
            // Слишком широкая карточка всё равно встаёт у левого края.
            if x < LEFT || (x + width > self.right && x > LEFT) {
                continue;
            }
            let y = self.skyline(x, width);
            if best.is_none_or(|(bx, by)| y < by || (y == by && x < bx)) {
                best = Some((x, y));
            }
        }
        let (x, y) = best.unwrap_or((LEFT, self.skyline(LEFT, width)));
        self.cards.push(Rect {
            x,
            y,
            width,
            height,
        });
        (x, y)
    }

    /// Corners for a batch kept together as one block: the cards fill rows of
    /// up to `columns` in the given order, then the whole block takes a free
    /// spot on the board like a single card.
    pub fn place_group(&mut self, sizes: &[(f64, f64)], columns: usize) -> Vec<(f64, f64)> {
        if sizes.is_empty() {
            return Vec::new();
        }
        // Без блока карточки одного батча расползаются по щелям доски,
        // и десять ссылок перестают читаться как одна группа.
        let first_row = &sizes[..sizes.len().min(columns.max(1))];
        let row = first_row.iter().map(|s| s.0).sum::<f64>() + GAP * (first_row.len() - 1) as f64;
        let mut local = Placer {
            cards: Vec::new(),
            right: LEFT + row,
        };
        let spots: Vec<_> = sizes.iter().map(|&(w, h)| local.place(w, h)).collect();
        let block_w = local
            .cards
            .iter()
            .map(|c| c.x + c.width)
            .fold(LEFT, f64::max)
            - LEFT;
        let block_h = local
            .cards
            .iter()
            .map(|c| c.y + c.height)
            .fold(TOP, f64::max)
            - TOP;
        let (bx, by) = self.place(block_w + BLOCK_GAP, block_h + BLOCK_GAP);
        spots
            .into_iter()
            .map(|(x, y)| (bx + x - LEFT, by + y - TOP))
            .collect()
    }

    /// Lowest y at which a card spanning `[x, x + width]` clears, with `GAP`,
    /// every card it shares columns with.
    fn skyline(&self, x: f64, width: f64) -> f64 {
        self.cards
            .iter()
            .filter(|c| c.x < x + width + GAP && x < c.x + c.width + GAP)
            .map(|c| c.y + c.height + GAP)
            .fold(TOP, f64::max)
    }
}

/// One live canvas card considered by [`arrange_board`].
#[derive(Debug, Clone, PartialEq)]
pub struct ArrangeCard {
    pub id: String,
    pub is_group: bool,
    pub group_id: Option<String>,
    pub rect: Rect,
}

/// New position (and optional group-detachment flag) produced by [`arrange_board`].
#[derive(Debug, Clone, PartialEq)]
pub struct ArrangedMove {
    pub id: String,
    pub rect: Rect,
    /// True when the card was pulled out of an enclosing group into its own
    /// arranged slot and must clear `cards.group_id`.
    pub detach_group: bool,
}

/// Group-aware board arrangement:
/// - each listed card id becomes a slot inside its requested block (up to
///   `columns` per row);
/// - listing a Canvas Group (`is_group = true`) moves the group frame and all
///   of its transitive members together as one rigid unit, preserving relative
///   offsets and internal `group_id` links;
/// - listing an individual member card without its enclosing group pulls it out
///   into the arranged block and sets `detach_group = true`;
/// - cards not listed (and not carried by a listed group) stay put as obstacles.
pub fn arrange_board(
    board_cards: &[ArrangeCard],
    groups: &[Vec<String>],
    columns: usize,
) -> Result<Vec<ArrangedMove>, String> {
    use std::collections::{HashMap, HashSet, VecDeque};

    let by_id: HashMap<&str, &ArrangeCard> =
        board_cards.iter().map(|c| (c.id.as_str(), c)).collect();

    let mut named = HashSet::new();
    for id in groups.iter().flatten() {
        if !by_id.contains_key(id.as_str()) {
            return Err(format!("card {id} is not on this board"));
        }
        if !named.insert(id.as_str()) {
            return Err(format!("card {id} is listed twice"));
        }
    }

    // Build parent -> direct members map for live groups on this board.
    let mut children_of: HashMap<&str, Vec<&str>> = HashMap::new();
    for card in board_cards {
        if let Some(pid) = card.group_id.as_deref() {
            if pid != card.id && by_id.get(pid).is_some_and(|p| p.is_group) {
                children_of.entry(pid).or_default().push(card.id.as_str());
            }
        }
    }

    // Expand each listed group into its cycle-safe transitive descendants.
    let mut group_descendants: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut carried: HashSet<&str> = named.clone();
    for &id in &named {
        if !by_id[id].is_group {
            continue;
        }
        let mut seen = HashSet::from([id]);
        let mut queue = VecDeque::from([id]);
        let mut desc = Vec::new();
        while let Some(curr) = queue.pop_front() {
            if let Some(kids) = children_of.get(curr) {
                for &kid in kids {
                    if seen.insert(kid) {
                        if named.contains(kid) {
                            return Err(format!(
                                "card {kid} is inside listed group {id}; list either the group or individual cards"
                            ));
                        }
                        desc.push(kid);
                        carried.insert(kid);
                        if by_id[kid].is_group {
                            queue.push_back(kid);
                        }
                    }
                }
            }
        }
        group_descendants.insert(id, desc);
    }

    let unit_bounds = |id: &str| -> Rect {
        let base = by_id[id].rect;
        let Some(desc) = group_descendants.get(id) else {
            return base;
        };
        let (mut min_x, mut min_y, mut max_r, mut max_b) =
            (base.x, base.y, base.x + base.width, base.y + base.height);
        for &d in desc {
            let r = by_id[d].rect;
            min_x = min_x.min(r.x);
            min_y = min_y.min(r.y);
            max_r = max_r.max(r.x + r.width);
            max_b = max_b.max(r.y + r.height);
        }
        Rect {
            x: min_x,
            y: min_y,
            width: max_r - min_x,
            height: max_b - min_y,
        }
    };

    let rest = board_cards
        .iter()
        .filter(|c| !carried.contains(c.id.as_str()))
        .map(|c| c.rect)
        .collect();
    let mut placer = Placer::new(rest);
    let mut moved = Vec::new();

    for group in groups {
        let bounds: Vec<Rect> = group.iter().map(|id| unit_bounds(id)).collect();
        let sizes: Vec<_> = bounds.iter().map(|r| (r.width, r.height)).collect();
        for ((id, bound), (nx, ny)) in group
            .iter()
            .zip(&bounds)
            .zip(placer.place_group(&sizes, columns))
        {
            let dx = nx - bound.x;
            let dy = ny - bound.y;
            let root = by_id[id.as_str()];
            moved.push(ArrangedMove {
                id: root.id.clone(),
                rect: Rect {
                    x: root.rect.x + dx,
                    y: root.rect.y + dy,
                    ..root.rect
                },
                detach_group: root.group_id.is_some(),
            });
            if let Some(desc) = group_descendants.get(id.as_str()) {
                for &d in desc {
                    let member = by_id[d];
                    moved.push(ArrangedMove {
                        id: member.id.clone(),
                        rect: Rect {
                            x: member.rect.x + dx,
                            y: member.rect.y + dy,
                            ..member.rect
                        },
                        detach_group: false,
                    });
                }
            }
        }
    }
    Ok(moved)
}

/// New frames for an agent's "arrange" request over flat `(id, Rect)` pairs:
/// each group of card ids becomes one block of rows (up to `columns` per row,
/// in the given order); blocks follow each other in free space.
pub fn arrange(
    board_cards: &[(String, Rect)],
    groups: &[Vec<String>],
    columns: usize,
) -> Result<Vec<(String, Rect)>, String> {
    let cards: Vec<ArrangeCard> = board_cards
        .iter()
        .map(|(id, rect)| ArrangeCard {
            id: id.clone(),
            is_group: false,
            group_id: None,
            rect: *rect,
        })
        .collect();
    Ok(arrange_board(&cards, groups, columns)?
        .into_iter()
        .map(|m| (m.id, m.rect))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: f64, y: f64, width: f64, height: f64) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    fn overlaps(a: &Rect, b: &Rect) -> bool {
        a.x < b.x + b.width && b.x < a.x + a.width && a.y < b.y + b.height && b.y < a.y + a.height
    }

    #[test]
    fn an_empty_board_fills_a_row_before_starting_the_next() {
        let mut placer = Placer::new(vec![]);
        let spots: Vec<_> = (0..6).map(|_| placer.place(320.0, 240.0)).collect();
        // Ряд 1600 вмещает 4 карточки по 320 с зазором 24.
        assert_eq!(
            spots,
            vec![
                (40.0, 40.0),
                (384.0, 40.0),
                (728.0, 40.0),
                (1072.0, 40.0),
                (40.0, 304.0),
                (384.0, 304.0),
            ]
        );
    }

    #[test]
    fn a_new_card_goes_next_to_existing_ones_not_below_them() {
        let mut placer = Placer::new(vec![rect(40.0, 40.0, 240.0, 600.0)]);
        assert_eq!(placer.place(120.0, 112.0), (304.0, 40.0));
        // Вторая доска встаёт рядом с первой, а не на неё.
        assert_eq!(placer.place(120.0, 112.0), (448.0, 40.0));
    }

    #[test]
    fn short_columns_fill_first() {
        // Ряд заполнен целиком, вторая колонка самая короткая.
        let mut placer = Placer::new(vec![
            rect(40.0, 40.0, 320.0, 800.0),
            rect(384.0, 40.0, 320.0, 100.0),
            rect(728.0, 40.0, 320.0, 800.0),
            rect(1072.0, 40.0, 320.0, 800.0),
        ]);
        assert_eq!(placer.place(320.0, 200.0), (384.0, 164.0));
    }

    #[test]
    fn a_batch_never_overlaps_itself_or_the_board() {
        let existing = vec![
            rect(40.0, 40.0, 480.0, 300.0),
            rect(900.0, 10.0, 200.0, 900.0),
            rect(-500.0, 0.0, 300.0, 300.0),
        ];
        let mut placer = Placer::new(existing.clone());
        let mut placed = existing;
        for i in 0..30 {
            let (w, h) = [(240.0, 90.0), (320.0, 240.0), (480.0, 400.0)][i % 3];
            let (x, y) = placer.place(w, h);
            let r = rect(x, y, w, h);
            assert!(placed.iter().all(|p| !overlaps(p, &r)), "{r:?}");
            placed.push(r);
        }
    }

    #[test]
    fn a_batch_stays_together_in_rows_of_four() {
        // Справа от первой карточки свободно, но блок из шести ссылок туда
        // не влезает целиком и встаёт под неё, сохраняя ряды по четыре.
        let mut placer = Placer::new(vec![
            rect(40.0, 40.0, 320.0, 200.0),
            rect(1500.0, 40.0, 100.0, 1000.0),
        ]);
        let spots = placer.place_group(&[(320.0, 240.0); 6], GROUP_COLUMNS);
        assert_eq!(
            spots,
            vec![
                (40.0, 264.0),
                (384.0, 264.0),
                (728.0, 264.0),
                (1072.0, 264.0),
                (40.0, 528.0),
                (384.0, 528.0),
            ]
        );
    }

    #[test]
    fn a_card_wider_than_the_row_starts_at_the_left_edge() {
        let mut placer = Placer::new(vec![rect(40.0, 40.0, 100.0, 100.0)]);
        assert_eq!(placer.place(3000.0, 100.0), (40.0, 164.0));
    }

    fn card(id: &str, r: Rect) -> (String, Rect) {
        (id.to_string(), r)
    }

    #[test]
    fn arrange_lays_groups_out_as_separate_blocks() {
        let board = vec![
            card("a", rect(900.0, 900.0, 320.0, 240.0)),
            card("b", rect(40.0, 40.0, 320.0, 240.0)),
            card("c", rect(500.0, 700.0, 240.0, 100.0)),
        ];
        let groups = vec![
            vec!["b".to_string(), "a".to_string()],
            vec!["c".to_string()],
        ];
        let moved = arrange(&board, &groups, 1).unwrap();
        // Колонка из одной карточки в ряд: b над a, следующая группа справа
        // с увеличенным отступом (24 + 72).
        assert_eq!(moved[0], card("b", rect(40.0, 40.0, 320.0, 240.0)));
        assert_eq!(moved[1], card("a", rect(40.0, 304.0, 320.0, 240.0)));
        assert_eq!(moved[2], card("c", rect(456.0, 40.0, 240.0, 100.0)));
    }

    #[test]
    fn arrange_keeps_unnamed_cards_and_routes_around_them() {
        let board = vec![
            card("keep", rect(40.0, 40.0, 1600.0, 300.0)),
            card("x", rect(3000.0, 3000.0, 320.0, 240.0)),
        ];
        let moved = arrange(&board, &[vec!["x".to_string()]], 4).unwrap();
        assert_eq!(moved, vec![card("x", rect(40.0, 364.0, 320.0, 240.0))]);
    }

    #[test]
    fn arrange_rejects_foreign_and_repeated_cards() {
        let board = vec![card("a", rect(0.0, 0.0, 10.0, 10.0))];
        assert!(arrange(&board, &[vec!["zzz".to_string()]], 4)
            .unwrap_err()
            .contains("zzz"));
        assert!(
            arrange(&board, &[vec!["a".to_string()], vec!["a".to_string()]], 4)
                .unwrap_err()
                .contains("twice")
        );
    }

    #[test]
    fn arrange_board_moves_group_with_transitive_members_and_detaches_extracted_member() {
        let cards = vec![
            ArrangeCard {
                id: "g1".into(),
                is_group: true,
                group_id: None,
                rect: rect(800.0, 600.0, 400.0, 300.0),
            },
            ArrangeCard {
                id: "m1".into(),
                is_group: false,
                group_id: Some("g1".into()),
                rect: rect(824.0, 660.0, 200.0, 120.0),
            },
            ArrangeCard {
                id: "g2".into(),
                is_group: true,
                group_id: None,
                rect: rect(40.0, 40.0, 400.0, 300.0),
            },
            ArrangeCard {
                id: "m2".into(),
                is_group: false,
                group_id: Some("g2".into()),
                rect: rect(64.0, 100.0, 200.0, 120.0),
            },
        ];

        // Listing g1 moves g1 + m1 together (preserving offset +24/+60) next to g2;
        // listing m2 without g2 extracts m2 and marks detach_group = true.
        let moved =
            arrange_board(&cards, &[vec!["g1".to_string()], vec!["m2".to_string()]], 4).unwrap();
        assert_eq!(moved.len(), 3);
        let g1 = moved.iter().find(|m| m.id == "g1").unwrap();
        let m1 = moved.iter().find(|m| m.id == "m1").unwrap();
        let m2 = moved.iter().find(|m| m.id == "m2").unwrap();
        assert_eq!(m1.rect.x - g1.rect.x, 24.0);
        assert_eq!(m1.rect.y - g1.rect.y, 60.0);
        assert!(!g1.detach_group);
        assert!(!m1.detach_group);
        assert!(m2.detach_group);

        // Listing both g1 and its member m1 is rejected.
        let err =
            arrange_board(&cards, &[vec!["g1".to_string(), "m1".to_string()]], 4).unwrap_err();
        assert!(err.contains("inside listed group"), "{err}");
    }
}
