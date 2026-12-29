//! Mixed-selection move (ADR-0007). This module starts with the replay guard the
//! command and its receipt share; the atomic transaction lands here next.

use crate::domain::errors::WorkspaceError;
use crate::domain::models::{MoveSelectionToBoardInput, MoveSelectionToBoardReceipt};
use crate::repositories::{connectors, immediate_tx};
use std::collections::{HashMap, HashSet};

/// Canonical fingerprint of a mixed-selection request.
///
/// A replay of the same idempotency key must return the original receipt, while a
/// replay that reuses the key with a *different* payload must be rejected. The
/// fingerprint is the canonical JSON of the request rather than a hash: it needs
/// no hash dependency, and a stored hash is only useful if it is reproducible in
/// a later build, which `DefaultHasher` does not promise.
pub fn request_fingerprint(input: &MoveSelectionToBoardInput) -> Result<String, WorkspaceError> {
    // A struct serialises in declaration order, so the string is canonical.
    serde_json::to_string(input)
        .map_err(|error| WorkspaceError::Database(format!("cannot fingerprint request: {error}")))
}

/// The largest selection one atomic move accepts. A bounded payload keeps the
/// single write transaction predictable.
pub const MAX_SELECTION_ITEMS: usize = 500;

/// Rejects a request that must never open a write transaction: nothing selected,
/// more items than the bound, or a duplicated id (including the same id offered
/// as both a leaf and a board, which is nonsense input).
///
/// These checks need no database, so a malformed request is refused before the
/// transaction is even started. Kind-based checks — such as a Board Portal card
/// passed as a leaf — need the database and therefore belong to the transaction.
pub fn validate_selection_shape(input: &MoveSelectionToBoardInput) -> Result<(), WorkspaceError> {
    if input.cards.is_empty() && input.boards.is_empty() {
        return Err(WorkspaceError::ConstraintViolation(
            "the selection is empty; nothing to move".into(),
        ));
    }

    let total = input.cards.len() + input.boards.len();
    if total > MAX_SELECTION_ITEMS {
        return Err(WorkspaceError::ConstraintViolation(format!(
            "selection of {total} items exceeds the limit of {MAX_SELECTION_ITEMS}"
        )));
    }

    let mut seen = HashSet::with_capacity(total);
    for card in &input.cards {
        if !seen.insert(card.id.as_str()) {
            return Err(WorkspaceError::ConstraintViolation(format!(
                "duplicate selection id: {}",
                card.id
            )));
        }
    }
    for board in &input.boards {
        if !seen.insert(board.board_id.as_str()) {
            return Err(WorkspaceError::ConstraintViolation(format!(
                "duplicate selection id: {}",
                board.board_id
            )));
        }
    }

    if let Some(anchor) = input.group_anchor {
        if !anchor.x.is_finite() || !anchor.y.is_finite() {
            return Err(WorkspaceError::ConstraintViolation(
                "group anchor position must be finite".into(),
            ));
        }
    }

    Ok(())
}

/// The `operation_kind` every receipt of this operation is stored under.
pub const MOVE_SELECTION_OPERATION_KIND: &str = "move_selection_to_board";

/// Serialises a receipt for storage in `operation_receipts.receipt_json`.
pub fn encode_receipt(receipt: &MoveSelectionToBoardReceipt) -> Result<String, WorkspaceError> {
    serde_json::to_string(receipt)
        .map_err(|error| WorkspaceError::Database(format!("cannot encode receipt: {error}")))
}

/// Decodes a stored receipt. The replay path returns it unchanged, so the caller
/// must be able to hand the frontend exactly what the original call produced.
pub fn decode_receipt(json: &str) -> Result<MoveSelectionToBoardReceipt, WorkspaceError> {
    serde_json::from_str(json)
        .map_err(|error| WorkspaceError::Database(format!("cannot decode stored receipt: {error}")))
}

/// The pre-move state of one selected leaf or group-block card: everything the
/// receipt must record and every expectation the transaction must check.
pub struct SelectedCardState {
    pub id: String,
    pub kind: String,
    pub board_id: String,
    pub unsorted: bool,
    pub frame: crate::domain::models::Frame,
    pub revision: i64,
    pub stored_group_id: Option<String>,
    pub effective_group_id: Option<String>,
}

/// The pre-move state of one selected board together with its unique portal.
pub struct SelectedBoardState {
    pub board_id: String,
    pub parent_board_id: Option<String>,
    pub board_revision: i64,
    pub portal_card_id: String,
    pub portal_frame: crate::domain::models::Frame,
    pub portal_revision: i64,
    pub portal_stored_group_id: Option<String>,
    pub portal_effective_group_id: Option<String>,
}

/// Everything an atomic mixed-selection move reads before it changes anything.
pub struct SelectionPreState {
    pub cards: Vec<SelectedCardState>,
    pub boards: Vec<SelectedBoardState>,
}

/// Rejects a selection that contains the destination board itself. Silently
/// dropping it would hide part of the selection from the user, so the whole
/// operation is refused and nothing is moved (ADR-0007).
pub fn validate_destination_not_selected(
    target_board_id: &str,
    state: &SelectionPreState,
) -> Result<(), WorkspaceError> {
    if state
        .boards
        .iter()
        .any(|board| board.board_id == target_board_id)
    {
        return Err(WorkspaceError::ConstraintViolation(
            "The selection contains the destination board. Nothing was moved.".into(),
        ));
    }
    Ok(())
}

/// Checks every expectation against the state read inside the transaction. Any
/// mismatch rejects the whole move before the first write, so a partially
/// applied selection is impossible.
pub fn validate_expectations(
    input: &MoveSelectionToBoardInput,
    state: &SelectionPreState,
) -> Result<(), WorkspaceError> {
    for expectation in &input.cards {
        let actual = state
            .cards
            .iter()
            .find(|card| card.id == expectation.id)
            .ok_or_else(|| WorkspaceError::NotFound(expectation.id.clone()))?;
        if actual.revision != expectation.expected_revision {
            return Err(WorkspaceError::StaleRevision {
                expected: expectation.expected_revision,
                actual: actual.revision,
            });
        }
    }

    for expectation in &input.boards {
        let actual = state
            .boards
            .iter()
            .find(|board| board.board_id == expectation.board_id)
            .ok_or_else(|| WorkspaceError::NotFound(expectation.board_id.clone()))?;
        if actual.board_revision != expectation.expected_board_revision {
            return Err(WorkspaceError::StaleRevision {
                expected: expectation.expected_board_revision,
                actual: actual.board_revision,
            });
        }
        if actual.portal_revision != expectation.expected_portal_revision {
            return Err(WorkspaceError::StaleRevision {
                expected: expectation.expected_portal_revision,
                actual: actual.portal_revision,
            });
        }
    }

    Ok(())
}

#[derive(Debug, Clone, Copy)]
struct BoundingBox {
    min_x: f64,
    min_y: f64,
    max_x: f64,
    max_y: f64,
}

impl BoundingBox {
    fn from_frame(frame: &crate::domain::models::Frame) -> Self {
        Self {
            min_x: frame.x,
            min_y: frame.y,
            max_x: frame.x + frame.width,
            max_y: frame.y + frame.height,
        }
    }

    fn include(&mut self, frame: &crate::domain::models::Frame) {
        self.min_x = self.min_x.min(frame.x);
        self.min_y = self.min_y.min(frame.y);
        self.max_x = self.max_x.max(frame.x + frame.width);
        self.max_y = self.max_y.max(frame.y + frame.height);
    }

    fn height(&self) -> f64 {
        self.max_y - self.min_y
    }
}

/// Walks up `parent_in_move` to the root moving group of a block. Cycles in
/// synced data terminate deterministically at the smallest id on the cycle so
/// every card in that cycle lands in the same block.
fn root_moving_group<'a>(start: &'a str, parent_in_move: &HashMap<&'a str, &'a str>) -> &'a str {
    let mut current = start;
    let mut visited = Vec::new();
    while let Some(&parent) = parent_in_move.get(current) {
        if let Some(pos) = visited.iter().position(|&id| id == current) {
            return visited[pos..].iter().copied().min().unwrap_or(current);
        }
        visited.push(current);
        current = parent;
    }
    current
}

/// Moves a whole selection onto one board in a single Immediate transaction, or
/// changes nothing at all (ADR-0007).
///
/// The transaction is opened before anything is read, so no write can interleave
/// between validation and update. Every expectation is checked inside it, the
/// receipt is written with the same commit, and a replay of the same idempotency
/// key returns the original receipt instead of re-running the move.
pub fn move_selection_to_board(
    conn: &mut rusqlite::Connection,
    input: &MoveSelectionToBoardInput,
) -> Result<MoveSelectionToBoardReceipt, WorkspaceError> {
    use crate::domain::models::{
        Frame, MoveSelectionToBoardReceipt, MovedBoardReceipt, MovedCardReceipt,
    };
    use crate::repositories::workspace_repository as repo;
    use rusqlite::params;

    validate_selection_shape(input)?;
    let fingerprint = request_fingerprint(input)?;

    let now = crate::db::migrations::now_millis();
    // BEGIN IMMEDIATE before the replay guard: two writers replaying the same
    // key must not both miss the receipt and both apply the move.
    let tx = immediate_tx(conn)?;

    // Replay guard: the same key returns the receipt the first call produced.
    if let Some(stored) =
        repo::find_operation_receipt(&tx, MOVE_SELECTION_OPERATION_KIND, &input.idempotency_key)?
    {
        if stored.request_fingerprint != fingerprint {
            return Err(WorkspaceError::ConstraintViolation(
                "idempotency key reused with a different payload".into(),
            ));
        }
        return decode_receipt(&stored.receipt_json);
    }

    // Read and validate everything before the first write.
    let state = repo::read_selection_pre_state(&tx, input)?;
    validate_expectations(input, &state)?;
    validate_destination_not_selected(&input.target_board_id, &state)?;
    repo::validate_selection_cycle(&tx, &input.target_board_id, &state)?;

    let target_exists: i64 = tx.query_row(
        "SELECT COUNT(*) FROM boards WHERE id = ?1 AND deleted_at IS NULL",
        [input.target_board_id.as_str()],
        |row| row.get(0),
    )?;
    if target_exists == 0 {
        return Err(WorkspaceError::NotFound(input.target_board_id.clone()));
    }

    // Живые группы на холсте задают блоки: они сами и все их переносимые
    // члены (включая вложенные группы и порталы) едут прямо на холст целевой
    // доски (`unsorted = 0`) с общим смещением `(dx, dy)`. Свободные листовые
    // карточки по-прежнему уходят в Unsorted.
    let moved_group_ids: HashSet<&str> = state
        .cards
        .iter()
        .filter(|card| card.kind == "group" && !card.unsorted)
        .map(|card| card.id.as_str())
        .collect();
    let parent_in_move: HashMap<&str, &str> = state
        .cards
        .iter()
        .filter(|card| card.kind == "group" && !card.unsorted)
        .filter_map(|card| {
            let parent = card.effective_group_id.as_deref()?;
            moved_group_ids
                .contains(parent)
                .then_some((card.id.as_str(), parent))
        })
        .collect();

    let mut root_group_order: Vec<&str> = Vec::new();
    let mut root_group_seen: HashSet<&str> = HashSet::new();
    let mut card_root: Vec<Option<&str>> = Vec::with_capacity(state.cards.len());
    for card in &state.cards {
        let root = if card.kind == "group" && !card.unsorted {
            let root = root_moving_group(card.id.as_str(), &parent_in_move);
            if root_group_seen.insert(root) {
                root_group_order.push(root);
            }
            Some(root)
        } else {
            card.effective_group_id
                .as_deref()
                .filter(|g| moved_group_ids.contains(*g))
                .map(|g| root_moving_group(g, &parent_in_move))
        };
        card_root.push(root);
    }
    let board_root: Vec<Option<&str>> = state
        .boards
        .iter()
        .map(|board| {
            board
                .portal_effective_group_id
                .as_deref()
                .filter(|g| moved_group_ids.contains(*g))
                .map(|g| root_moving_group(g, &parent_in_move))
        })
        .collect();

    // Охватывающие рамки корневых групповых блоков по всем карточкам и порталам блока.
    let mut block_bboxes: HashMap<&str, BoundingBox> = HashMap::new();
    for (card, root) in state.cards.iter().zip(card_root.iter().copied()) {
        if let Some(root) = root {
            block_bboxes
                .entry(root)
                .and_modify(|b| b.include(&card.frame))
                .or_insert_with(|| BoundingBox::from_frame(&card.frame));
        }
    }
    for (board, root) in state.boards.iter().zip(board_root.iter().copied()) {
        if let Some(root) = root {
            block_bboxes
                .entry(root)
                .and_modify(|b| b.include(&board.portal_frame))
                .or_insert_with(|| BoundingBox::from_frame(&board.portal_frame));
        }
    }

    let loose_board_indices: Vec<usize> = board_root
        .iter()
        .enumerate()
        .filter_map(|(i, root)| root.is_none().then_some(i))
        .collect();

    // Смещения `(dx, dy)` для блоков и свободные позиции для внешних порталов.
    let mut block_deltas: HashMap<&str, (f64, f64)> = HashMap::new();
    let mut loose_board_slots: HashMap<usize, (f64, f64)> = HashMap::new();

    if let ([root], Some(anchor)) = (root_group_order.as_slice(), input.group_anchor) {
        let bbox = block_bboxes[*root];
        let root_frame = state
            .cards
            .iter()
            .find(|c| c.id == *root)
            .expect("root group card must exist")
            .frame;
        let dx = (anchor.x.max(0.0) - root_frame.x).max(-bbox.min_x);
        let dy = (anchor.y.max(0.0) - root_frame.y).max(-bbox.min_y);
        block_deltas.insert(*root, (dx, dy));

        if !loose_board_indices.is_empty() {
            let existing_bottom: f64 = tx
                .query_row(
                    "SELECT COALESCE(MAX(y + height), 0.0) FROM cards WHERE board_id = ?1 AND deleted_at IS NULL",
                    [input.target_board_id.as_str()],
                    |r| r.get(0),
                )
                .unwrap_or(0.0);
            let base_bottom = existing_bottom.max(bbox.max_y + dy);
            let mut cursor = if base_bottom <= 0.0 {
                40.0
            } else {
                base_bottom + 24.0
            };
            for &idx in &loose_board_indices {
                loose_board_slots.insert(idx, (40.0, cursor));
                cursor += state.boards[idx].portal_frame.height.max(1.0) + 24.0;
            }
        }
    } else if !root_group_order.is_empty() || !loose_board_indices.is_empty() {
        let mut heights: Vec<f64> = root_group_order
            .iter()
            .map(|root| block_bboxes[root].height())
            .collect();
        for &idx in &loose_board_indices {
            heights.push(state.boards[idx].portal_frame.height);
        }
        let slots = crate::domain::board_service::free_position_slots(
            &tx,
            &input.target_board_id,
            &heights,
        );
        for (i, &root) in root_group_order.iter().enumerate() {
            let bbox = block_bboxes[root];
            block_deltas.insert(root, (slots[i].0 - bbox.min_x, slots[i].1 - bbox.min_y));
        }
        for (offset, idx) in loose_board_indices.into_iter().enumerate() {
            loose_board_slots.insert(idx, slots[root_group_order.len() + offset]);
        }
    }

    let mut receipt_cards = Vec::with_capacity(state.cards.len());
    let mut canvas_placed_ids: HashSet<&str> = HashSet::new();
    for (card, root) in state.cards.iter().zip(card_root.iter().copied()) {
        if let Some(root) = root {
            let (dx, dy) = block_deltas[root];
            let dest_frame = Frame {
                x: card.frame.x + dx,
                y: card.frame.y + dy,
                width: card.frame.width,
                height: card.frame.height,
            };
            let dest_group_id = card
                .effective_group_id
                .as_deref()
                .filter(|g| moved_group_ids.contains(*g))
                .map(String::from);
            let changed = tx.execute(
                "UPDATE cards
                 SET board_id = ?1, unsorted = 0, x = ?2, y = ?3, group_id = ?4,
                     revision = revision + 1, updated_at = ?5
                 WHERE id = ?6 AND revision = ?7",
                params![
                    input.target_board_id,
                    dest_frame.x,
                    dest_frame.y,
                    dest_group_id,
                    now,
                    card.id,
                    card.revision
                ],
            )?;
            if changed == 0 {
                return Err(WorkspaceError::StaleRevision {
                    expected: card.revision,
                    actual: card.revision,
                });
            }
            canvas_placed_ids.insert(card.id.as_str());
            receipt_cards.push(MovedCardReceipt {
                id: card.id.clone(),
                previous_board_id: card.board_id.clone(),
                previous_unsorted: card.unsorted,
                previous_frame: card.frame,
                previous_group_id: card.stored_group_id.clone(),
                destination_unsorted: false,
                destination_frame: Some(dest_frame),
                destination_group_id: dest_group_id,
                before_revision: card.revision,
                after_revision: card.revision + 1,
            });
        } else {
            let changed = tx.execute(
                "UPDATE cards SET board_id = ?1, unsorted = 1, revision = revision + 1, updated_at = ?2
                 WHERE id = ?3 AND revision = ?4",
                params![input.target_board_id, now, card.id, card.revision],
            )?;
            if changed == 0 {
                return Err(WorkspaceError::StaleRevision {
                    expected: card.revision,
                    actual: card.revision,
                });
            }
            receipt_cards.push(MovedCardReceipt {
                id: card.id.clone(),
                previous_board_id: card.board_id.clone(),
                previous_unsorted: card.unsorted,
                previous_frame: card.frame,
                previous_group_id: card.stored_group_id.clone(),
                destination_unsorted: true,
                destination_frame: None,
                destination_group_id: card.stored_group_id.clone(),
                before_revision: card.revision,
                after_revision: card.revision + 1,
            });
        }
    }

    let mut receipt_boards = Vec::with_capacity(state.boards.len());
    for (idx, (board, root)) in state
        .boards
        .iter()
        .zip(board_root.iter().copied())
        .enumerate()
    {
        let (dest_x, dest_y, dest_group_id) = if let Some(root) = root {
            let (dx, dy) = block_deltas[root];
            let dest_group_id = board
                .portal_effective_group_id
                .as_deref()
                .filter(|g| moved_group_ids.contains(*g))
                .map(String::from);
            (
                board.portal_frame.x + dx,
                board.portal_frame.y + dy,
                dest_group_id,
            )
        } else {
            let slot = loose_board_slots[&idx];
            (slot.0, slot.1, None)
        };
        let moved = tx.execute(
            "UPDATE boards SET parent_board_id = ?1, revision = revision + 1, updated_at = ?2
             WHERE id = ?3 AND revision = ?4",
            params![
                input.target_board_id,
                now,
                board.board_id,
                board.board_revision
            ],
        )?;
        if moved == 0 {
            return Err(WorkspaceError::StaleRevision {
                expected: board.board_revision,
                actual: board.board_revision,
            });
        }
        let moved_portal = tx.execute(
            "UPDATE cards
             SET board_id = ?1, unsorted = 0, x = ?2, y = ?3, group_id = ?4,
                 revision = revision + 1, updated_at = ?5
             WHERE id = ?6 AND revision = ?7",
            params![
                input.target_board_id,
                dest_x,
                dest_y,
                dest_group_id,
                now,
                board.portal_card_id,
                board.portal_revision
            ],
        )?;
        if moved_portal == 0 {
            return Err(WorkspaceError::StaleRevision {
                expected: board.portal_revision,
                actual: board.portal_revision,
            });
        }
        canvas_placed_ids.insert(board.portal_card_id.as_str());
        receipt_boards.push(MovedBoardReceipt {
            board_id: board.board_id.clone(),
            portal_card_id: board.portal_card_id.clone(),
            previous_parent_board_id: board.parent_board_id.clone().unwrap_or_default(),
            previous_portal_frame: board.portal_frame,
            destination_portal_frame: Frame {
                x: dest_x,
                y: dest_y,
                width: board.portal_frame.width,
                height: board.portal_frame.height,
            },
            previous_portal_group_id: board.portal_stored_group_id.clone(),
            destination_portal_group_id: dest_group_id,
            before_board_revision: board.board_revision,
            after_board_revision: board.board_revision + 1,
            before_portal_revision: board.portal_revision,
            after_portal_revision: board.portal_revision + 1,
        });
    }

    // Стрелки, у которых оба конца переехали на холст целевой доски,
    // переносятся вместе с группой; остальные теряют второй конец и мягко
    // удаляются в той же транзакции.
    let relocated_connectors = connectors::relocate_connectors_between(
        &tx,
        &canvas_placed_ids,
        &input.target_board_id,
        now,
    )?;

    let moved: Vec<&str> = receipt_cards
        .iter()
        .map(|c| c.id.as_str())
        .chain(receipt_boards.iter().map(|b| b.portal_card_id.as_str()))
        .collect();
    connectors::delete_connectors_touching(&tx, &moved)?;

    let receipt = MoveSelectionToBoardReceipt {
        operation_id: uuid::Uuid::now_v7().to_string(),
        target_board_id: input.target_board_id.clone(),
        cards: receipt_cards,
        boards: receipt_boards,
        connectors: relocated_connectors,
    };

    repo::store_operation_receipt(
        &tx,
        &receipt.operation_id,
        MOVE_SELECTION_OPERATION_KIND,
        &input.idempotency_key,
        &fingerprint,
        &encode_receipt(&receipt)?,
        now,
    )?;
    tx.commit()?;

    Ok(receipt)
}

/// Reverses one mixed-selection move from its receipt: a second Immediate
/// transaction that is itself all-or-nothing.
///
/// The receipt carries the post-move revisions, so an undo against a selection
/// somebody changed afterwards is refused instead of restoring half of it. Undo
/// must not loop over the older single-entity commands, which cannot be atomic
/// together (ADR-0007).
pub fn undo_move_selection(
    conn: &mut rusqlite::Connection,
    receipt: &MoveSelectionToBoardReceipt,
) -> Result<(), WorkspaceError> {
    use rusqlite::params;

    let now = crate::db::migrations::now_millis();
    let tx = immediate_tx(conn)?;

    for card in &receipt.cards {
        let restored = tx.execute(
            "UPDATE cards SET board_id = ?1, unsorted = ?2, x = ?3, y = ?4, group_id = ?5, revision = revision + 1, updated_at = ?6
             WHERE id = ?7 AND revision = ?8",
            params![
                card.previous_board_id,
                if card.previous_unsorted { 1 } else { 0 },
                card.previous_frame.x,
                card.previous_frame.y,
                card.previous_group_id,
                now,
                card.id,
                card.after_revision
            ],
        )?;
        if restored == 0 {
            // Раньше здесь дублировали after_revision в оба поля — тост всегда
            // показывал "actual N, expected N" и не давал понять, что реально
            // разошлось. Читаем настоящую текущую ревизию из БД, как это уже
            // делает update_note.
            let actual: i64 = tx
                .query_row(
                    "SELECT revision FROM cards WHERE id = ?1",
                    [card.id.as_str()],
                    |r| r.get(0),
                )
                .unwrap_or(card.after_revision);
            return Err(WorkspaceError::StaleRevision {
                expected: card.after_revision,
                actual,
            });
        }
    }

    for board in &receipt.boards {
        let restored_board = tx.execute(
            "UPDATE boards SET parent_board_id = ?1, revision = revision + 1, updated_at = ?2
             WHERE id = ?3 AND revision = ?4",
            params![
                board.previous_parent_board_id,
                now,
                board.board_id,
                board.after_board_revision
            ],
        )?;
        if restored_board == 0 {
            let actual: i64 = tx
                .query_row(
                    "SELECT revision FROM boards WHERE id = ?1",
                    [board.board_id.as_str()],
                    |r| r.get(0),
                )
                .unwrap_or(board.after_board_revision);
            return Err(WorkspaceError::StaleRevision {
                expected: board.after_board_revision,
                actual,
            });
        }
        let restored_portal = tx.execute(
            "UPDATE cards SET board_id = ?1, x = ?2, y = ?3, group_id = ?4, revision = revision + 1, updated_at = ?5
             WHERE id = ?6 AND revision = ?7",
            params![
                board.previous_parent_board_id,
                board.previous_portal_frame.x,
                board.previous_portal_frame.y,
                board.previous_portal_group_id,
                now,
                board.portal_card_id,
                board.after_portal_revision
            ],
        )?;
        if restored_portal == 0 {
            let actual: i64 = tx
                .query_row(
                    "SELECT revision FROM cards WHERE id = ?1",
                    [board.portal_card_id.as_str()],
                    |r| r.get(0),
                )
                .unwrap_or(board.after_portal_revision);
            return Err(WorkspaceError::StaleRevision {
                expected: board.after_portal_revision,
                actual,
            });
        }
    }

    for connector in &receipt.connectors {
        tx.execute(
            "UPDATE connectors SET board_id = ?1, updated_at = ?2 WHERE id = ?3 AND deleted_at IS NULL",
            params![connector.previous_board_id, now, connector.id],
        )?;
    }

    let moved: Vec<&str> = receipt
        .cards
        .iter()
        .map(|c| c.id.as_str())
        .chain(receipt.boards.iter().map(|b| b.portal_card_id.as_str()))
        .collect();
    connectors::delete_connectors_touching(&tx, &moved)?;

    tx.commit()?;
    Ok(())
}
