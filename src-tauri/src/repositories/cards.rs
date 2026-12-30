//! Card aggregate: card writes and the moves that change the board a card
//! belongs to. Per-kind projections (board load, single-card load) live in the
//! kind handlers (`domain::kinds`, P1.3); `load_cards`/`load_card` iterate the
//! registry.

use rusqlite::{params, Connection, OptionalExtension};

use crate::domain::card_kind::{handler, registry, sql_in_list, CardKind};
use crate::domain::errors::WorkspaceError;
use crate::domain::kinds;
use crate::domain::models::{
    ApplyEmbedMetadataInput, BatchItem, CardDto, CardReceipt, CardsReceipt,
    ConvertNoteToEmbedInput, CreateImageCardInput, CreateItemBatchInput, CreateLinkBatchInput,
    CreateLinkBatchResult, CreateNoteInput, EmbedCardDto, EmbedForMetadata, Frame, GroupAssignment,
    MoveCardToBoardInput, MoveCardsInput, MoveCardsToUnsortedInput, PlaceUnsortedCardInput,
    SetNoteColorInput, TextReceipt, UpdateCardFrameInput, UpdateEmbedDescriptionInput,
    UpdateImageCaptionInput, UpdateNoteInput,
};
use crate::domain::plain_text::{
    document_to_plain_text, lines_to_document, plain_text_to_document,
};

use super::super::db;
use super::immediate_tx;
use super::placement::{Placer, GROUP_COLUMNS};

/// Loads active cards of a board: every registered kind's
/// [`CardKindHandler::load_many`](crate::domain::card_kind::CardKindHandler::load_many),
/// in registry order. `unsorted` selects either the placed canvas cards
/// (false; portals carry child board/card counts) or the Unsorted panel cards
/// (true; portal counts are 0).
pub(super) fn load_cards(
    conn: &Connection,
    board_id: &str,
    unsorted: bool,
) -> Result<Vec<CardDto>, WorkspaceError> {
    let mut out = Vec::new();
    for handler in registry() {
        out.extend(handler.load_many(conn, board_id, unsorted)?);
    }
    Ok(out)
}

/// Loads a single active card by id, regardless of board. Used by the agent
/// surface to resolve `myspace://card/<id>` addresses (ADR-0005).
pub fn load_card(conn: &Connection, card_id: &str) -> Result<CardDto, WorkspaceError> {
    let kind: Option<String> = conn
        .query_row(
            "SELECT kind FROM cards WHERE id = ?1 AND deleted_at IS NULL",
            [card_id],
            |row| row.get(0),
        )
        .optional()?;

    let kind: CardKind = kind
        .ok_or_else(|| WorkspaceError::NotFound(card_id.to_string()))?
        .parse()?;

    handler(kind)
        .load_one(conn, card_id)?
        .ok_or_else(|| WorkspaceError::NotFound(card_id.to_string()))
}

/// Reads a card's stored revision back inside the write transaction, so a
/// receipt reports what SQLite holds rather than a revision computed in Rust.
fn stored_revision(tx: &Connection, id: &str) -> Result<i64, WorkspaceError> {
    Ok(
        tx.query_row("SELECT revision FROM cards WHERE id = ?1", [id], |r| {
            r.get(0)
        })?,
    )
}

/// Reads the stored revision and wraps it in a [`CardReceipt`].
pub(super) fn card_receipt(tx: &Connection, id: &str) -> Result<CardReceipt, WorkspaceError> {
    Ok(CardReceipt {
        id: id.to_string(),
        revision: stored_revision(tx, id)?,
    })
}

/// Rejects a write over a stored document that is corrupt (P1.7) unless the
/// caller acknowledged it: the user must open the damaged card and repair it
/// first, so an autosave can never silently replace unrecoverable content.
/// `select` reads the stored document column for `?1`.
fn guard_corrupt_document(
    tx: &Connection,
    select: &str,
    id: &str,
    acknowledged: bool,
) -> Result<(), WorkspaceError> {
    if acknowledged {
        return Ok(());
    }
    let stored: Option<String> = tx.query_row(select, [id], |r| r.get(0)).optional()?;
    if stored.is_some_and(|text| kinds::is_corrupt_document(&text)) {
        return Err(WorkspaceError::ConstraintViolation(
            "document is corrupt; open it to repair first".into(),
        ));
    }
    Ok(())
}

/// A failed insert must leave no orphaned `cards` row: both inserts share one
/// transaction, so any failure rolls both back.
/// `plain_text` is derived from `document_json` here, never taken from the
/// caller.
pub fn create_note(
    conn: &mut Connection,
    input: &CreateNoteInput,
) -> Result<CardReceipt, WorkspaceError> {
    input.frame.validate()?;
    let now = db::migrations::now_millis();
    let document_json = serde_json::to_string(&input.document_json)
        .map_err(|e| WorkspaceError::Database(e.to_string()))?;
    let plain_text = document_to_plain_text(&input.document_json);

    let tx = immediate_tx(conn)?;
    tx.execute(
        "INSERT INTO cards (id, board_id, kind, x, y, width, height, z_index, revision, created_at, updated_at)
         VALUES (?1, ?2, 'note', ?3, ?4, ?5, ?6, ?7, 1, ?8, ?9)",
        params![
            input.id,
            input.board_id,
            input.frame.x,
            input.frame.y,
            input.frame.width,
            input.frame.height,
            input.z_index,
            now,
            now,
        ],
    )?;
    tx.execute(
        "INSERT INTO note_cards (card_id, document_json, plain_text)
         VALUES (?1, ?2, ?3)",
        params![input.id, document_json, plain_text],
    )?;
    let receipt = card_receipt(&tx, &input.id)?;
    tx.commit()?;

    Ok(receipt)
}

/// Updates a note's content, bumping its revision, guarded by an optimistic
/// `expected_revision`. A stale revision is rejected rather than silently
/// overwriting newer state (Section C invariant 11).
/// The stored `plain_text` is derived from `document_json` and returned in the
/// receipt.
pub fn update_note(
    conn: &mut Connection,
    input: &UpdateNoteInput,
) -> Result<TextReceipt, WorkspaceError> {
    let now = db::migrations::now_millis();
    let document_json = serde_json::to_string(&input.document_json)
        .map_err(|e| WorkspaceError::Database(e.to_string()))?;
    let plain_text = document_to_plain_text(&input.document_json);

    let tx = immediate_tx(conn)?;
    guard_corrupt_document(
        &tx,
        "SELECT document_json FROM note_cards WHERE card_id = ?1",
        &input.id,
        input.acknowledge_corrupt,
    )?;

    let changed = tx.execute(
        "UPDATE cards SET revision = revision + 1, updated_at = ?1
         WHERE id = ?2 AND revision = ?3",
        params![now, input.id, input.expected_revision],
    )?;

    if changed == 0 {
        let exists: i64 = tx.query_row(
            "SELECT COUNT(*) FROM cards WHERE id = ?1",
            [input.id.clone()],
            |r| r.get(0),
        )?;
        if exists == 0 {
            return Err(WorkspaceError::NotFound(input.id.clone()));
        }
        let actual: i64 = tx.query_row(
            "SELECT revision FROM cards WHERE id = ?1",
            [input.id.clone()],
            |r| r.get(0),
        )?;
        return Err(WorkspaceError::StaleRevision {
            expected: input.expected_revision,
            actual,
        });
    }

    tx.execute(
        "UPDATE note_cards SET document_json = ?1, plain_text = ?2 WHERE card_id = ?3",
        params![document_json, plain_text, input.id],
    )?;

    let revision = stored_revision(&tx, &input.id)?;
    tx.commit()?;
    Ok(TextReceipt {
        id: input.id.clone(),
        revision,
        plain_text,
    })
}

/// Sets a note card's background color preset. This is orthogonal to text
/// content: it does NOT bump the card revision (so it never conflicts with a
/// concurrent text autosave) and it never touches `document_json`.
pub fn set_note_color(
    conn: &mut Connection,
    input: &SetNoteColorInput,
) -> Result<(), WorkspaceError> {
    let changed = conn.execute(
        "UPDATE note_cards SET color_token = ?1 WHERE card_id = ?2
         AND EXISTS (SELECT 1 FROM cards WHERE id = ?2 AND kind = 'note' AND deleted_at IS NULL)",
        params![input.color_token, input.id],
    )?;
    if changed == 0 {
        return Err(WorkspaceError::NotFound(input.id.clone()));
    }
    Ok(())
}

/// Updates an image card's caption, bumping its revision with an optimistic
/// `expected_revision` guard (mirrors `update_note`).
pub fn update_image_caption(
    conn: &mut Connection,
    input: &UpdateImageCaptionInput,
) -> Result<TextReceipt, WorkspaceError> {
    let now = db::migrations::now_millis();
    let caption_json = serde_json::to_string(&input.caption_json)
        .map_err(|e| WorkspaceError::Database(e.to_string()))?;
    let caption_plain_text = document_to_plain_text(&input.caption_json);

    let tx = immediate_tx(conn)?;
    guard_corrupt_document(
        &tx,
        "SELECT caption_json FROM image_cards WHERE card_id = ?1",
        &input.id,
        input.acknowledge_corrupt,
    )?;

    let changed = tx.execute(
        "UPDATE cards SET revision = revision + 1, updated_at = ?1
         WHERE id = ?2 AND revision = ?3 AND kind = 'image'",
        params![now, input.id, input.expected_revision],
    )?;

    if changed == 0 {
        let exists: i64 = tx.query_row(
            "SELECT COUNT(*) FROM cards WHERE id = ?1",
            [input.id.clone()],
            |r| r.get(0),
        )?;
        if exists == 0 {
            return Err(WorkspaceError::NotFound(input.id.clone()));
        }
        let actual: i64 = tx.query_row(
            "SELECT revision FROM cards WHERE id = ?1",
            [input.id.clone()],
            |r| r.get(0),
        )?;
        return Err(WorkspaceError::StaleRevision {
            expected: input.expected_revision,
            actual,
        });
    }

    tx.execute(
        "UPDATE image_cards SET caption_json = ?1, caption_plain_text = ?2 WHERE card_id = ?3",
        params![caption_json, caption_plain_text, input.id],
    )?;

    let revision = stored_revision(&tx, &input.id)?;
    tx.commit()?;
    Ok(TextReceipt {
        id: input.id.clone(),
        revision,
        plain_text: caption_plain_text,
    })
}

/// Updates a card's frame (position and size), bumping its revision with an
/// optimistic `expected_revision` guard. Works for both notes and portals.
pub fn update_card_frame(
    conn: &mut Connection,
    input: &UpdateCardFrameInput,
) -> Result<CardReceipt, WorkspaceError> {
    input.frame.validate()?;
    let now = db::migrations::now_millis();

    // One IMMEDIATE transaction so the stale-revision diagnosis reads the same
    // state the guarded UPDATE saw.
    let tx = immediate_tx(conn)?;
    let changed = tx.execute(
        "UPDATE cards
         SET x = ?1, y = ?2, width = ?3, height = ?4, revision = revision + 1, updated_at = ?5
         WHERE id = ?6 AND revision = ?7",
        params![
            input.frame.x,
            input.frame.y,
            input.frame.width,
            input.frame.height,
            now,
            input.id,
            input.expected_revision,
        ],
    )?;

    if changed == 0 {
        let exists: i64 = tx.query_row(
            "SELECT COUNT(*) FROM cards WHERE id = ?1",
            [input.id.clone()],
            |r| r.get(0),
        )?;
        if exists == 0 {
            return Err(WorkspaceError::NotFound(input.id.clone()));
        }
        let actual: i64 = tx.query_row(
            "SELECT revision FROM cards WHERE id = ?1",
            [input.id.clone()],
            |r| r.get(0),
        )?;
        return Err(WorkspaceError::StaleRevision {
            expected: input.expected_revision,
            actual,
        });
    }

    let receipt = card_receipt(&tx, &input.id)?;
    tx.commit()?;
    Ok(receipt)
}

/// Moves multiple cards atomically (one gesture = one transaction). Every card
/// must match its expected revision, or the whole batch is rejected and rolled
/// back.
pub fn move_cards(
    conn: &mut Connection,
    input: &MoveCardsInput,
) -> Result<CardsReceipt, WorkspaceError> {
    for item in &input.cards {
        item.frame.validate()?;
    }
    let tx = immediate_tx(conn)?;
    let mut cards = Vec::with_capacity(input.cards.len());

    for item in &input.cards {
        // Членство меняется в том же UPDATE, что и рамка: одна ревизия на
        // карточку. Проверка идёт по пунктам по порядку, так что следующий
        // пункт видит group_id, записанный предыдущим, и цикл не собрать
        // и внутри одного пакета. Пропавшую карточку проверка пропускает:
        // её диагностирует UPDATE ниже (NotFound / StaleRevision).
        if let Some(GroupAssignment {
            group_id: Some(group_id),
        }) = &item.group
        {
            let board_id: Option<String> = tx
                .query_row(
                    "SELECT board_id FROM cards WHERE id = ?1",
                    [item.id.as_str()],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(board_id) = board_id {
                super::groups::validate_group_assignment(&tx, &item.id, &board_id, group_id)?;
            }
        }
        let (set_group, group_id) = match &item.group {
            Some(assignment) => (true, assignment.group_id.as_deref()),
            None => (false, None),
        };
        let changed = tx.execute(
            "UPDATE cards
             SET x = ?1, y = ?2, width = ?3, height = ?4, revision = revision + 1, updated_at = ?5,
                 group_id = CASE WHEN ?8 THEN ?9 ELSE group_id END
             WHERE id = ?6 AND revision = ?7",
            params![
                item.frame.x,
                item.frame.y,
                item.frame.width,
                item.frame.height,
                db::migrations::now_millis(),
                item.id,
                item.expected_revision,
                set_group,
                group_id,
            ],
        )?;

        if changed == 0 {
            let exists: i64 = tx.query_row(
                "SELECT COUNT(*) FROM cards WHERE id = ?1",
                [item.id.clone()],
                |r| r.get(0),
            )?;
            if exists == 0 {
                return Err(WorkspaceError::NotFound(item.id.clone()));
            }
            let actual: i64 = tx.query_row(
                "SELECT revision FROM cards WHERE id = ?1",
                [item.id.clone()],
                |r| r.get(0),
            )?;
            return Err(WorkspaceError::StaleRevision {
                expected: item.expected_revision,
                actual,
            });
        }
        cards.push(card_receipt(&tx, &item.id)?);
    }

    tx.commit()?;
    Ok(CardsReceipt { cards })
}

/// Creates an image card referencing an already-imported asset, in one
/// transaction (cards row + image_cards row). A failed detail insert leaves no
/// orphaned `cards` row.
pub fn create_image_card(
    conn: &mut Connection,
    input: &CreateImageCardInput,
) -> Result<(), WorkspaceError> {
    input.frame.validate()?;
    let now = db::migrations::now_millis();
    let caption_json = serde_json::to_string(&input.caption_json)
        .map_err(|e| WorkspaceError::Database(e.to_string()))?;
    let caption_plain_text = document_to_plain_text(&input.caption_json);

    let tx = immediate_tx(conn)?;

    // The referenced asset must exist.
    let asset_exists: i64 = tx.query_row(
        "SELECT COUNT(*) FROM assets WHERE id = ?1",
        [input.asset_id.as_str()],
        |r| r.get(0),
    )?;
    if asset_exists == 0 {
        return Err(WorkspaceError::NotFound(input.asset_id.clone()));
    }

    tx.execute(
        "INSERT INTO cards (id, board_id, kind, x, y, width, height, z_index, revision, created_at, updated_at)
         VALUES (?1, ?2, 'image', ?3, ?4, ?5, ?6, ?7, 1, ?8, ?8)",
        params![
            input.id,
            input.board_id,
            input.frame.x,
            input.frame.y,
            input.frame.width,
            input.frame.height,
            input.z_index,
            now,
        ],
    )?;
    tx.execute(
        "INSERT INTO image_cards (card_id, asset_id, caption_json, caption_plain_text)
         VALUES (?1, ?2, ?3, ?4)",
        params![input.id, input.asset_id, caption_json, caption_plain_text,],
    )?;
    tx.commit()?;

    Ok(())
}

/// Transactionally converts a Note into an Embed (Link) Card. The card identity,
/// frame, and z-index are preserved; `kind` changes from 'note' to 'embed', the
/// `note_cards` row is removed, and an `embed_cards` row is created. The source
/// URL is authoritative; metadata (title/description/preview) are network-free
/// fallback values at this stage and are enriched later.
///
/// Returns the authoritative `EmbedCardDto` so the frontend can atomically swap
/// the rendered card. Optimistic: rejects a stale `expected_revision`.
pub fn convert_note_to_embed(
    conn: &mut Connection,
    input: &ConvertNoteToEmbedInput,
) -> Result<EmbedCardDto, WorkspaceError> {
    let now = db::migrations::now_millis();
    let description_json = serde_json::to_string(&input.description_json)
        .map_err(|e| WorkspaceError::Database(e.to_string()))?;
    let description_plain_text = document_to_plain_text(&input.description_json);

    let tx = immediate_tx(conn)?;

    // Guard: the card must be a live note at the expected revision.
    let kind_and_revision: Option<(String, i64)> = tx
        .query_row(
            "SELECT kind, revision FROM cards WHERE id = ?1 AND deleted_at IS NULL",
            [input.id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;

    match kind_and_revision {
        None => return Err(WorkspaceError::NotFound(input.id.clone())),
        Some((kind, _)) if kind != "note" => {
            return Err(WorkspaceError::ConstraintViolation(format!(
                "card {} is not a note (kind = {})",
                input.id, kind
            )));
        }
        Some((_, revision)) if revision != input.expected_revision => {
            return Err(WorkspaceError::StaleRevision {
                expected: input.expected_revision,
                actual: revision,
            });
        }
        Some(_) => {}
    }

    // Change kind + bump revision.
    tx.execute(
        "UPDATE cards SET kind = 'embed', revision = revision + 1, updated_at = ?1 WHERE id = ?2",
        params![now, input.id],
    )?;

    // Remove note storage.
    tx.execute(
        "DELETE FROM note_cards WHERE card_id = ?1",
        [input.id.as_str()],
    )?;

    // Create embed storage.
    tx.execute(
        "INSERT INTO embed_cards (
            card_id, source_url, display_url, site_name, title, provider,
            description_json, description_plain_text,
            asset_id, favicon_asset_id, preview_origin, metadata_status, metadata_error
         ) VALUES (?1, ?2, ?3, NULL, ?4, NULL, ?5, ?6, NULL, NULL, NULL, 'pending', NULL)",
        params![
            input.id,
            input.source_url,
            input.display_url,
            input.title,
            description_json,
            description_plain_text,
        ],
    )?;

    tx.commit()?;

    load_embed_card(conn, &input.id)
}

/// Loads a single embed card (with its optional asset joins) into a DTO.
pub fn load_embed_card(conn: &Connection, card_id: &str) -> Result<EmbedCardDto, WorkspaceError> {
    kinds::embed::load_embed(conn, card_id)?
        .ok_or_else(|| WorkspaceError::NotFound(card_id.to_string()))
}

/// Creates a new Embed (Link) Card directly from a clipboard snapshot (Cmd+C /
/// Cmd+V), sharing existing preview/favicon assets when they still exist.
pub fn create_embed_card(
    conn: &mut Connection,
    input: &crate::domain::models::CreateEmbedCardInput,
) -> Result<EmbedCardDto, WorkspaceError> {
    input.frame.validate()?;
    let now = db::migrations::now_millis();
    let description_json = serde_json::to_string(&input.description_json)
        .map_err(|e| WorkspaceError::Database(e.to_string()))?;
    let description_plain_text = document_to_plain_text(&input.description_json);
    let metadata_status = match input.metadata_status.as_str() {
        "pending" | "ready" | "failed" => input.metadata_status.as_str(),
        _ => "pending",
    };

    let tx = immediate_tx(conn)?;
    let board_live: i64 = tx.query_row(
        "SELECT COUNT(*) FROM boards WHERE id = ?1 AND deleted_at IS NULL",
        [input.board_id.as_str()],
        |r| r.get(0),
    )?;
    if board_live == 0 {
        return Err(WorkspaceError::NotFound(input.board_id.clone()));
    }

    let asset_if_live = |id: &Option<String>| -> Result<Option<String>, WorkspaceError> {
        let Some(asset_id) = id.as_deref() else {
            return Ok(None);
        };
        let exists: i64 = tx.query_row(
            "SELECT COUNT(*) FROM assets WHERE id = ?1",
            [asset_id],
            |r| r.get(0),
        )?;
        Ok((exists > 0).then(|| asset_id.to_string()))
    };
    let preview_asset_id = asset_if_live(&input.preview_asset_id)?;
    let favicon_asset_id = asset_if_live(&input.favicon_asset_id)?;
    let preview_origin = if preview_asset_id.is_some() {
        input.preview_origin.clone()
    } else {
        None
    };

    tx.execute(
        "INSERT INTO cards (id, board_id, kind, x, y, width, height, z_index, revision, created_at, updated_at)
         VALUES (?1, ?2, 'embed', ?3, ?4, ?5, ?6, ?7, 1, ?8, ?8)",
        params![
            input.id,
            input.board_id,
            input.frame.x,
            input.frame.y,
            input.frame.width,
            input.frame.height,
            input.z_index,
            now,
        ],
    )?;
    tx.execute(
        "INSERT INTO embed_cards (
            card_id, source_url, display_url, site_name, title, provider,
            description_json, description_plain_text, description_origin,
            asset_id, favicon_asset_id, preview_origin, metadata_status, metadata_error
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
        params![
            input.id,
            input.source_url,
            input.display_url,
            input.site_name,
            input.title,
            input.provider,
            description_json,
            description_plain_text,
            input.description_origin,
            preview_asset_id,
            favicon_asset_id,
            preview_origin,
            metadata_status,
            input.metadata_error,
        ],
    )?;
    tx.commit()?;

    load_embed_card(conn, &input.id)
}

/// Creates a new File Card referencing an already-imported managed asset
/// (Cmd+C / Cmd+V copy-in model: the underlying file asset is shared).
pub fn clone_file_card(
    conn: &mut Connection,
    input: &crate::domain::models::CloneFileCardInput,
) -> Result<CardDto, WorkspaceError> {
    input.frame.validate()?;
    let now = db::migrations::now_millis();
    let tx = immediate_tx(conn)?;

    let board_live: i64 = tx.query_row(
        "SELECT COUNT(*) FROM boards WHERE id = ?1 AND deleted_at IS NULL",
        [input.board_id.as_str()],
        |r| r.get(0),
    )?;
    if board_live == 0 {
        return Err(WorkspaceError::NotFound(input.board_id.clone()));
    }

    let asset_exists: i64 = tx.query_row(
        "SELECT COUNT(*) FROM assets WHERE id = ?1",
        [input.asset_id.as_str()],
        |r| r.get(0),
    )?;
    if asset_exists == 0 {
        return Err(WorkspaceError::NotFound(input.asset_id.clone()));
    }

    let preview_asset_id = match input.preview_asset_id.as_deref() {
        Some(pid) => {
            let exists: i64 =
                tx.query_row("SELECT COUNT(*) FROM assets WHERE id = ?1", [pid], |r| {
                    r.get(0)
                })?;
            (exists > 0).then(|| pid.to_string())
        }
        None => None,
    };

    tx.execute(
        "INSERT INTO cards (id, board_id, kind, x, y, width, height, z_index, revision, created_at, updated_at)
         VALUES (?1, ?2, 'file', ?3, ?4, ?5, ?6, ?7, 1, ?8, ?8)",
        params![
            input.id,
            input.board_id,
            input.frame.x,
            input.frame.y,
            input.frame.width,
            input.frame.height,
            input.z_index,
            now,
        ],
    )?;
    tx.execute(
        "INSERT INTO file_cards (card_id, asset_id, mime_type, preview_text, source_path, preview_asset_id)
         VALUES (?1, ?2, ?3, ?4, '', ?5)",
        params![
            input.id,
            input.asset_id,
            input.mime_type,
            input.preview_text,
            preview_asset_id,
        ],
    )?;
    tx.commit()?;

    load_card(conn, &input.id)
}

/// Updates an embed (Link) card's description body, bumping its revision,
/// guarded by an optimistic `expected_revision` (mirrors `update_note`).
pub fn update_embed_description(
    conn: &mut Connection,
    input: &UpdateEmbedDescriptionInput,
) -> Result<TextReceipt, WorkspaceError> {
    let now = db::migrations::now_millis();
    let description_json = serde_json::to_string(&input.description_json)
        .map_err(|e| WorkspaceError::Database(e.to_string()))?;
    let description_plain_text = document_to_plain_text(&input.description_json);

    let tx = immediate_tx(conn)?;
    guard_corrupt_document(
        &tx,
        "SELECT description_json FROM embed_cards WHERE card_id = ?1",
        &input.id,
        input.acknowledge_corrupt,
    )?;

    let changed = tx.execute(
        "UPDATE cards SET revision = revision + 1, updated_at = ?1
         WHERE id = ?2 AND revision = ?3 AND kind = 'embed'",
        params![now, input.id, input.expected_revision],
    )?;

    if changed == 0 {
        let exists: i64 = tx.query_row(
            "SELECT COUNT(*) FROM cards WHERE id = ?1",
            [input.id.clone()],
            |r| r.get(0),
        )?;
        if exists == 0 {
            return Err(WorkspaceError::NotFound(input.id.clone()));
        }
        let actual: i64 = tx.query_row(
            "SELECT revision FROM cards WHERE id = ?1",
            [input.id.clone()],
            |r| r.get(0),
        )?;
        return Err(WorkspaceError::StaleRevision {
            expected: input.expected_revision,
            actual,
        });
    }

    // Editing the description in the UI makes it a user-authored comment.
    tx.execute(
        "UPDATE embed_cards SET description_json = ?1, description_plain_text = ?2, description_origin = 'user' WHERE card_id = ?3",
        params![description_json, description_plain_text, input.id],
    )?;

    let revision = stored_revision(&tx, &input.id)?;
    tx.commit()?;
    Ok(TextReceipt {
        id: input.id.clone(),
        revision,
        plain_text: description_plain_text,
    })
}

/// Reads the embed state link enrichment works from: before the network
/// fetch (on a reader) and again in the write transaction, where the row may
/// have changed meanwhile. `NotFound` if the card is gone or is not a Link.
pub fn load_embed_for_metadata(
    conn: &Connection,
    id: &str,
) -> Result<EmbedForMetadata, WorkspaceError> {
    conn.query_row(
        "SELECT c.id, e.source_url, e.display_url, COALESCE(e.title, ''), e.preview_origin, COALESCE(e.description_plain_text, ''), e.description_origin
         FROM cards c
         JOIN embed_cards e ON e.card_id = c.id
         WHERE c.id = ?1 AND c.kind = 'embed' AND c.deleted_at IS NULL",
        [id],
        |row| {
            Ok(EmbedForMetadata {
                id: row.get(0)?,
                source_url: row.get(1)?,
                display_url: row.get(2)?,
                title: row.get(3)?,
                preview_origin: row.get(4)?,
                description_plain_text: row.get(5)?,
                description_origin: row.get(6)?,
            })
        },
    )
    .optional()?
    .ok_or_else(|| WorkspaceError::NotFound(id.to_string()))
}

/// Writes fetched metadata onto an embed and bumps its revision. `current` is
/// the row as read by [`load_embed_for_metadata`] in the same transaction;
/// the caller has checked that it still holds `input.source_url`. Does not
/// commit and does not reload.
///
/// A custom preview is never overwritten by a network refresh, and the site
/// description only fills an empty description.
pub fn apply_embed_metadata_in_tx(
    tx: &Connection,
    input: &ApplyEmbedMetadataInput,
    current: &EmbedForMetadata,
) -> Result<(), WorkspaceError> {
    let now = db::migrations::now_millis();

    tx.execute(
        "UPDATE cards SET revision = revision + 1, updated_at = ?1 WHERE id = ?2",
        params![now, input.id],
    )?;

    if current.preview_origin.as_deref() == Some("custom") {
        tx.execute(
            "UPDATE embed_cards
             SET display_url = ?1, site_name = ?2, title = ?3, provider = ?4,
                 favicon_asset_id = ?5, metadata_status = ?6, metadata_error = ?7
             WHERE card_id = ?8",
            params![
                input.display_url,
                input.site_name,
                input.title,
                input.provider,
                input.favicon_asset_id,
                input.metadata_status,
                input.metadata_error,
                input.id
            ],
        )?;
    } else {
        let next_preview_origin = input
            .preview_asset_id
            .as_ref()
            .map(|_| "fetched".to_string());
        tx.execute(
            "UPDATE embed_cards
             SET display_url = ?1, site_name = ?2, title = ?3, provider = ?4,
                 asset_id = ?5, favicon_asset_id = ?6, preview_origin = ?7,
                 metadata_status = ?8, metadata_error = ?9
             WHERE card_id = ?10",
            params![
                input.display_url,
                input.site_name,
                input.title,
                input.provider,
                input.preview_asset_id,
                input.favicon_asset_id,
                next_preview_origin,
                input.metadata_status,
                input.metadata_error,
                input.id
            ],
        )?;
    }

    let Some(site_description) = &input.site_description else {
        return Ok(());
    };
    // Решаем по строке на момент записи, а не по снимку до fetch: пользователь
    // мог написать комментарий, пока шёл запрос.
    if current.description_plain_text.trim().is_empty() {
        let document = plain_text_to_document(site_description);
        let description_json = serde_json::to_string(&document)
            .map_err(|e| WorkspaceError::Database(e.to_string()))?;
        let origin = (!site_description.is_empty()).then_some("site");
        tx.execute(
            "UPDATE embed_cards
             SET description_json = ?1, description_plain_text = ?2, description_origin = ?3
             WHERE card_id = ?4",
            params![
                description_json,
                document_to_plain_text(&document),
                origin,
                input.id
            ],
        )?;
    } else {
        // Non-empty text is kept; legacy rows without an origin become user comments.
        tx.execute(
            "UPDATE embed_cards SET description_origin = 'user' WHERE card_id = ?1",
            [input.id.as_str()],
        )?;
    }

    Ok(())
}

/// Moves a leaf card (note/image/embed) to a different board, resetting its
/// position to the target board's origin and bumping its revision with an
/// optimistic `expected_revision` guard. Used to drop a card onto a board portal.
pub fn move_card_to_board(
    conn: &mut Connection,
    input: &MoveCardToBoardInput,
) -> Result<CardReceipt, WorkspaceError> {
    let now = db::migrations::now_millis();

    let tx = immediate_tx(conn)?;

    // The target board must exist and not be trashed.
    let target_exists: i64 = tx.query_row(
        "SELECT COUNT(*) FROM boards WHERE id = ?1 AND deleted_at IS NULL",
        [input.target_board_id.as_str()],
        |r| r.get(0),
    )?;
    if target_exists == 0 {
        return Err(WorkspaceError::NotFound(input.target_board_id.clone()));
    }

    let (dest_x, dest_y) = match &input.frame {
        Some(f) => (f.x, f.y),
        None => (40.0, 40.0),
    };

    let changed = tx.execute(
        &format!(
            "UPDATE cards
             SET board_id = ?1, x = ?2, y = ?3, revision = revision + 1, updated_at = ?4
             WHERE id = ?5 AND revision = ?6 AND kind IN {}",
            sql_in_list(CardKind::LEAF)
        ),
        params![
            input.target_board_id,
            dest_x,
            dest_y,
            now,
            input.id,
            input.expected_revision
        ],
    )?;

    if changed == 0 {
        let exists: i64 = tx.query_row(
            "SELECT COUNT(*) FROM cards WHERE id = ?1",
            [input.id.clone()],
            |r| r.get(0),
        )?;
        if exists == 0 {
            return Err(WorkspaceError::NotFound(input.id.clone()));
        }
        let actual: i64 = tx.query_row(
            "SELECT revision FROM cards WHERE id = ?1",
            [input.id.clone()],
            |r| r.get(0),
        )?;
        return Err(WorkspaceError::StaleRevision {
            expected: input.expected_revision,
            actual,
        });
    }

    super::connectors::delete_connectors_touching(&tx, &[input.id.as_str()])?;
    let receipt = card_receipt(&tx, &input.id)?;
    tx.commit()?;
    Ok(receipt)
}

/// Atomically moves a group of cards into a Board's Unsorted panel. Every card
/// must match its expected revision or the whole batch is rejected and rolled
/// back (one batch = one undo unit). Cards keep their board_id (counts stay
/// correct) but are flagged unsorted so the canvas hides them and the rail shows
/// them as thumbnails.
pub fn move_cards_to_board_unsorted(
    conn: &mut Connection,
    input: &MoveCardsToUnsortedInput,
) -> Result<CardsReceipt, WorkspaceError> {
    let now = db::migrations::now_millis();

    let tx = immediate_tx(conn)?;

    // The target board must exist and not be trashed.
    let target_exists: i64 = tx.query_row(
        "SELECT COUNT(*) FROM boards WHERE id = ?1 AND deleted_at IS NULL",
        [input.target_board_id.as_str()],
        |r| r.get(0),
    )?;
    if target_exists == 0 {
        return Err(WorkspaceError::NotFound(input.target_board_id.clone()));
    }

    // Validate every card revision up front so a stale one rolls back the batch.
    for item in &input.cards {
        let actual: i64 = tx.query_row(
            &format!(
                "SELECT revision FROM cards WHERE id = ?1 AND kind IN {}",
                sql_in_list(CardKind::LEAF)
            ),
            [item.id.as_str()],
            |r| r.get(0),
        )?;
        if actual != item.expected_revision {
            return Err(WorkspaceError::StaleRevision {
                expected: item.expected_revision,
                actual,
            });
        }
    }

    let mut cards = Vec::with_capacity(input.cards.len());
    for item in &input.cards {
        tx.execute(
            &format!(
                "UPDATE cards
                 SET board_id = ?1, unsorted = 1, revision = revision + 1, updated_at = ?2
                 WHERE id = ?3 AND revision = ?4 AND kind IN {}",
                sql_in_list(CardKind::LEAF)
            ),
            params![input.target_board_id, now, item.id, item.expected_revision],
        )?;
        cards.push(card_receipt(&tx, &item.id)?);
    }
    let moved: Vec<&str> = input.cards.iter().map(|c| c.id.as_str()).collect();
    super::connectors::delete_connectors_touching(&tx, &moved)?;

    tx.commit()?;
    Ok(CardsReceipt { cards })
}

/// Places one Unsorted card onto the board at an exact frame (unsorted = 0).
pub fn place_unsorted_card(
    conn: &mut Connection,
    input: &PlaceUnsortedCardInput,
) -> Result<CardReceipt, WorkspaceError> {
    input.frame.validate()?;
    let now = db::migrations::now_millis();

    // One IMMEDIATE transaction so the stale-revision diagnosis reads the same
    // state the guarded UPDATE saw.
    let tx = immediate_tx(conn)?;
    // Карточка из Unsorted кладётся туда, куда её бросили, а не в «спящую»
    // группу (ADR-0013): иначе членство ожило бы, где бы она ни легла.
    let changed = tx.execute(
        &format!(
            "UPDATE cards
             SET unsorted = 0, x = ?1, y = ?2, width = ?3, height = ?4, revision = revision + 1, updated_at = ?5,
                 group_id = NULL
             WHERE id = ?6 AND revision = ?7 AND kind IN {}",
            sql_in_list(CardKind::LEAF)
        ),
        params![
            input.frame.x,
            input.frame.y,
            input.frame.width,
            input.frame.height,
            now,
            input.id,
            input.expected_revision,
        ],
    )?;

    if changed == 0 {
        let exists: i64 = tx.query_row(
            "SELECT COUNT(*) FROM cards WHERE id = ?1",
            [input.id.clone()],
            |r| r.get(0),
        )?;
        if exists == 0 {
            return Err(WorkspaceError::NotFound(input.id.clone()));
        }
        let actual: i64 = tx.query_row(
            "SELECT revision FROM cards WHERE id = ?1",
            [input.id.clone()],
            |r| r.get(0),
        )?;
        return Err(WorkspaceError::StaleRevision {
            expected: input.expected_revision,
            actual,
        });
    }

    let receipt = card_receipt(&tx, &input.id)?;
    tx.commit()?;
    Ok(receipt)
}

/// Creates a batch of Link Cards in one durable operation. A link-only
/// [`create_item_batch`]: same idempotency, placement and undo unit.
pub fn create_link_batch(
    conn: &mut Connection,
    input: &CreateLinkBatchInput,
) -> Result<CreateLinkBatchResult, WorkspaceError> {
    create_item_batch(
        conn,
        &CreateItemBatchInput {
            idempotency_key: input.idempotency_key.clone(),
            board_id: input.board_id.clone(),
            unsorted: false,
            items: input
                .links
                .iter()
                .map(|link| BatchItem::Link {
                    id: link.id.clone(),
                    source_url: link.source_url.clone(),
                    title: link.title.clone(),
                    description: link.description.clone(),
                })
                .collect(),
        },
    )
}

const BATCH_LINK_SIZE: (f64, f64) = (320.0, 240.0);
/// Mirrors `NOTE_DEFAULT_WIDTH` / `NOTE_LONG_TEXT_WIDTH` / `LONG_TEXT_CHARS`
/// in `src/cards/note/note-sizing.ts`, so an agent's note gets the width the
/// user would get by pasting the same text.
const BATCH_NOTE_WIDTH: f64 = 240.0;
const BATCH_NOTE_LONG_WIDTH: f64 = 480.0;
const BATCH_NOTE_LONG_CHARS: usize = 400;
/// `NOTE_AUTO_MAX_HEIGHT`: a longer note scrolls inside the card.
const BATCH_NOTE_MAX_HEIGHT: f64 = 720.0;
const BATCH_IMAGE_WIDTH: f64 = 320.0;
const BATCH_FILE_SIZE: (f64, f64) = (260.0, 140.0);

/// Note frame for `text`: the paste width rule plus a height estimated from the
/// wrapped line count. The card auto-grows on first render if the estimate is
/// short; estimating keeps the next placed card from being covered meanwhile.
fn batch_note_size(text: &str) -> (f64, f64) {
    let width = if text.trim().chars().count() >= BATCH_NOTE_LONG_CHARS {
        BATCH_NOTE_LONG_WIDTH
    } else {
        BATCH_NOTE_WIDTH
    };
    // ~7.5 px per character at the note font, minus the card's padding.
    let chars_per_line = ((width - 24.0) / 7.5).floor().max(1.0) as usize;
    let lines: usize = text
        .split('\n')
        .map(|line| line.chars().count().div_ceil(chars_per_line).max(1))
        .sum();
    let height = (24.0 + lines as f64 * 22.0).clamp(48.0, BATCH_NOTE_MAX_HEIGHT);
    (width, height)
}

/// Image frame from the stored asset's pixel size, keeping its aspect ratio;
/// a square-ish default when the size is unknown (the card letterboxes).
fn batch_image_size(width: Option<i64>, height: Option<i64>) -> (f64, f64) {
    match (width, height) {
        (Some(w), Some(h)) if w > 0 && h > 0 => {
            let scaled = BATCH_IMAGE_WIDTH * h as f64 / w as f64;
            (BATCH_IMAGE_WIDTH, scaled.clamp(48.0, 1600.0))
        }
        _ => (BATCH_IMAGE_WIDTH, 240.0),
    }
}

/// Frame size of a batch item, known before anything is inserted so the
/// whole batch can be laid out as one block.
fn batch_item_size(tx: &Connection, item: &BatchItem) -> Result<(f64, f64), WorkspaceError> {
    Ok(match item {
        BatchItem::Link { .. } => BATCH_LINK_SIZE,
        BatchItem::Note { text, .. } => batch_note_size(text),
        BatchItem::Image { asset_id, .. } => {
            let size: Option<(Option<i64>, Option<i64>)> = tx
                .query_row(
                    "SELECT width, height FROM assets WHERE id = ?1",
                    [asset_id.as_str()],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let Some((asset_width, asset_height)) = size else {
                return Err(WorkspaceError::NotFound(asset_id.clone()));
            };
            batch_image_size(asset_width, asset_height)
        }
        BatchItem::File { asset_id, .. } => {
            let exists: i64 = tx.query_row(
                "SELECT COUNT(*) FROM assets WHERE id = ?1",
                [asset_id.as_str()],
                |r| r.get(0),
            )?;
            if exists == 0 {
                return Err(WorkspaceError::NotFound(asset_id.clone()));
            }
            BATCH_FILE_SIZE
        }
    })
}

/// Inserts the `cards` row every batch item starts with.
#[allow(clippy::too_many_arguments)]
fn insert_batch_card(
    tx: &Connection,
    id: &str,
    board_id: &str,
    kind: &str,
    frame: &Frame,
    z_index: i64,
    unsorted: bool,
    now: i64,
) -> Result<(), WorkspaceError> {
    frame.validate()?;
    tx.execute(
        "INSERT INTO cards (id, board_id, kind, x, y, width, height, z_index, unsorted, revision, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 1, ?10, ?10)",
        params![
            id,
            board_id,
            kind,
            frame.x,
            frame.y,
            frame.width,
            frame.height,
            z_index,
            i64::from(unsorted),
            now,
        ],
    )?;
    Ok(())
}

/// Creates a mixed batch of cards (links, notes, images) in one durable
/// operation. Idempotent under a caller-supplied `idempotency_key`: a replayed
/// key returns the original batch id and card ids instead of creating
/// duplicates. Cards keep the input order in a deterministic downward cascade
/// below the board's existing content, so they never overlap unseen.
pub fn create_item_batch(
    conn: &mut Connection,
    input: &CreateItemBatchInput,
) -> Result<CreateLinkBatchResult, WorkspaceError> {
    let now = db::migrations::now_millis();

    // BEGIN IMMEDIATE before the replay check: two writers replaying the same
    // idempotency key must not both miss the receipt and both insert cards.
    let tx = immediate_tx(conn)?;

    // Idempotent replay: return the recorded result for a seen key.
    if let Some(done) = find_batch_receipt(&tx, &input.idempotency_key)? {
        return Ok(done);
    }

    // The target board must exist and be active.
    let board_exists: i64 = tx.query_row(
        "SELECT COUNT(*) FROM boards WHERE id = ?1 AND deleted_at IS NULL",
        [input.board_id.as_str()],
        |r| r.get(0),
    )?;
    if board_exists == 0 {
        return Err(WorkspaceError::NotFound(input.board_id.clone()));
    }

    let batch_id = uuid::Uuid::now_v7().to_string();
    let mut card_ids = Vec::with_capacity(input.items.len());
    let sizes = input
        .items
        .iter()
        .map(|item| batch_item_size(&tx, item))
        .collect::<Result<Vec<_>, _>>()?;
    let spots = if input.unsorted {
        vec![(0.0, 0.0); sizes.len()]
    } else {
        Placer::for_board(&tx, &input.board_id)?.place_group(&sizes, GROUP_COLUMNS)
    };
    let to_json = |doc: &serde_json::Value| {
        serde_json::to_string(doc).map_err(|e| WorkspaceError::Database(e.to_string()))
    };

    for ((item, &(width, height)), &(x, y)) in input.items.iter().zip(&sizes).zip(&spots) {
        let z_index = card_ids.len() as i64;
        match item {
            BatchItem::Link {
                id,
                source_url,
                title,
                description,
            } => {
                let frame = Frame {
                    x,
                    y,
                    width,
                    height,
                };
                insert_batch_card(
                    &tx,
                    id,
                    &input.board_id,
                    "embed",
                    &frame,
                    z_index,
                    input.unsorted,
                    now,
                )?;
                // A user comment becomes the link's description body (authoritative).
                let description = description.trim();
                let description_doc = if description.is_empty() {
                    serde_json::json!({"type": "doc", "content": []})
                } else {
                    plain_text_to_document(description)
                };
                // Derived, never trusted: the same codec as every other text column.
                let description_plain_text = document_to_plain_text(&description_doc);
                let description_origin = (!description.is_empty()).then_some("user");
                tx.execute(
                    "INSERT INTO embed_cards (card_id, source_url, display_url, title, description_json, description_plain_text, description_origin, metadata_status)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'pending')",
                    params![
                        id,
                        source_url,
                        source_url, // display url, enriched later
                        title,
                        to_json(&description_doc)?,
                        description_plain_text,
                        description_origin
                    ],
                )?;
            }
            BatchItem::Note { id, text } => {
                let frame = Frame {
                    x,
                    y,
                    width,
                    height,
                };
                insert_batch_card(
                    &tx,
                    id,
                    &input.board_id,
                    "note",
                    &frame,
                    z_index,
                    input.unsorted,
                    now,
                )?;
                let document = lines_to_document(text);
                tx.execute(
                    "INSERT INTO note_cards (card_id, document_json, plain_text) VALUES (?1, ?2, ?3)",
                    params![id, to_json(&document)?, document_to_plain_text(&document)],
                )?;
            }
            BatchItem::Image {
                id,
                asset_id,
                caption,
            } => {
                let frame = Frame {
                    x,
                    y,
                    width,
                    height,
                };
                insert_batch_card(
                    &tx,
                    id,
                    &input.board_id,
                    "image",
                    &frame,
                    z_index,
                    input.unsorted,
                    now,
                )?;
                let caption_doc = lines_to_document(caption.trim());
                tx.execute(
                    "INSERT INTO image_cards (card_id, asset_id, caption_json, caption_plain_text)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![
                        id,
                        asset_id,
                        to_json(&caption_doc)?,
                        document_to_plain_text(&caption_doc)
                    ],
                )?;
            }
            BatchItem::File {
                id,
                asset_id,
                file_name,
                mime_type,
                preview_text,
                preview_asset_id,
            } => {
                let frame = Frame {
                    x,
                    y,
                    width,
                    height,
                };
                insert_batch_card(
                    &tx,
                    id,
                    &input.board_id,
                    "file",
                    &frame,
                    z_index,
                    input.unsorted,
                    now,
                )?;
                tx.execute(
                    "INSERT INTO file_cards (card_id, asset_id, mime_type, preview_text, source_path, preview_asset_id)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![
                        id,
                        asset_id,
                        mime_type,
                        preview_text,
                        file_name,
                        preview_asset_id.as_deref()
                    ],
                )?;
            }
        };

        card_ids.push(item.id().to_string());
    }

    let card_ids_json =
        serde_json::to_string(&card_ids).map_err(|e| WorkspaceError::Database(e.to_string()))?;
    tx.execute(
        "INSERT INTO mutation_receipts (idempotency_key, batch_id, card_ids, created_at)
         VALUES (?1, ?2, ?3, ?4)",
        params![input.idempotency_key, batch_id, card_ids_json, now],
    )?;
    tx.commit()?;

    Ok(CreateLinkBatchResult { batch_id, card_ids })
}

/// The result recorded for a batch created under `idempotency_key`, if any.
pub fn find_batch_receipt(
    conn: &Connection,
    idempotency_key: &str,
) -> Result<Option<CreateLinkBatchResult>, WorkspaceError> {
    let row = conn
        .query_row(
            "SELECT batch_id, card_ids FROM mutation_receipts WHERE idempotency_key = ?1",
            [idempotency_key],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        )
        .optional()?;
    Ok(row.map(|(batch_id, card_ids_json)| CreateLinkBatchResult {
        batch_id,
        card_ids: serde_json::from_str(&card_ids_json).unwrap_or_default(),
    }))
}

/// Returns the card ids recorded for an agent batch id, if it exists.
pub fn load_batch_card_ids(
    conn: &Connection,
    agent_batch_id: &str,
) -> Result<Option<Vec<String>>, WorkspaceError> {
    let json: Option<String> = conn
        .query_row(
            "SELECT card_ids FROM mutation_receipts WHERE batch_id = ?1",
            [agent_batch_id],
            |r| r.get(0),
        )
        .optional()?;
    match json {
        Some(j) => Ok(Some(serde_json::from_str(&j).unwrap_or_default())),
        None => Ok(None),
    }
}
