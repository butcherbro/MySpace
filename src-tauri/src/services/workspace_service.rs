//! The concrete application service layer.
//!
//! `WorkspaceService` is the single typed boundary above the `Workspace`
//! mutation funnel. Tauri commands and the MCP stdio adapter both call into
//! it, so business rules (entity addressing, idempotency, batch identity)
//! live in one place (ADR-0005). Every method takes `&Workspace` and is
//! blocking (the MCP stdio loop is synchronous): reads go through
//! `Workspace::read_blocking`, writes go through `Workspace::apply_blocking`
//! and the single mutation funnel (ADR-0011), so every write in the process —
//! Tauri commands, the MCP adapter, startup maintenance — is visible to the
//! same journal hook.

use std::io::Read;
use std::path::Path;

use crate::app::Workspace;
use crate::domain::asset_service;
use crate::domain::errors::WorkspaceError;
use crate::domain::image_dimensions::{image_dimensions, HEADER_PROBE_BYTES};
use crate::domain::link_metadata::{MetadataFetcher, ReqwestMetadataFetcher};
use crate::domain::models::{
    AddQuickBoardInput, AssetDto, BoardSnapshot, BoardSummary, CardDto, CreateChildBoardInput,
    CreateFilesystemAliasInput, CreateItemBatchInput, CreateLinkBatchInput, CreateLinkBatchResult,
    Frame, GroupAssignment, MoveCardItem, MoveCardsInput, QuickBoardDto, ReorderQuickBoardsInput,
};
use crate::domain::mutation::Mutation;
use crate::repositories::placement::{self, ArrangeCard, Placer, Rect};
use crate::repositories::workspace_repository;

/// A resolved entity address of the form `myspace://<kind>/<id>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntityAddress {
    Board(String),
    Card(String),
    Asset(String),
}

/// Parses a `myspace://<kind>/<id>` address into its entity parts.
pub fn parse_address(address: &str) -> Result<(String, String), WorkspaceError> {
    let rest = address.strip_prefix("myspace://").ok_or_else(|| {
        WorkspaceError::ConstraintViolation(format!("invalid address: {address}"))
    })?;
    let mut parts = rest.split('/');
    let kind = parts
        .next()
        .ok_or_else(|| WorkspaceError::ConstraintViolation("missing address kind".into()))?
        .to_string();
    let id = parts
        .next()
        .ok_or_else(|| WorkspaceError::ConstraintViolation("missing address id".into()))?
        .to_string();
    if parts.next().is_some() {
        return Err(WorkspaceError::ConstraintViolation(format!(
            "invalid address: {address}"
        )));
    }
    if !["board", "card", "asset"].contains(&kind.as_str()) {
        return Err(WorkspaceError::ConstraintViolation(format!(
            "unknown address kind: {kind}"
        )));
    }
    Ok((kind, id))
}

/// Image formats an agent may import: the ones the board renders and
/// [`image_dimensions`] can size.
fn sniff_image_mime(header: &[u8]) -> Result<&'static str, WorkspaceError> {
    let mime = if header.starts_with(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else if header.starts_with(&[0xFF, 0xD8, 0xFF]) {
        "image/jpeg"
    } else if header.starts_with(b"GIF87a") || header.starts_with(b"GIF89a") {
        "image/gif"
    } else if header.len() >= 12 && &header[0..4] == b"RIFF" && &header[8..12] == b"WEBP" {
        "image/webp"
    } else {
        return Err(WorkspaceError::ConstraintViolation(
            "unsupported image: expected PNG, JPEG, GIF or WebP".into(),
        ));
    };
    Ok(mime)
}

fn read_header(path: &Path) -> Result<Vec<u8>, WorkspaceError> {
    let file = std::fs::File::open(path).map_err(|e| {
        WorkspaceError::ConstraintViolation(format!("cannot read {}: {e}", path.display()))
    })?;
    let mut header = Vec::new();
    file.take(HEADER_PROBE_BYTES as u64)
        .read_to_end(&mut header)
        .map_err(|e| {
            WorkspaceError::ConstraintViolation(format!("cannot read {}: {e}", path.display()))
        })?;
    Ok(header)
}

fn set_dimensions(asset: &mut AssetDto, header: &[u8]) {
    if let Some((width, height)) = image_dimensions(header) {
        asset.width = Some(width.into());
        asset.height = Some(height.into());
    }
}

fn find_by_content(ws: &Workspace, sha256: &str) -> Result<Option<AssetDto>, WorkspaceError> {
    let sha256 = sha256.to_string();
    ws.read_blocking(move |conn| asset_service::find_asset_by_sha256(conn, &sha256))
}

/// Records a staged asset through the writer, removing the file on failure.
fn record_staged(
    ws: &Workspace,
    staged: asset_service::StagedAsset,
) -> Result<AssetDto, WorkspaceError> {
    match ws.apply_blocking(Mutation::InsertAsset(staged.asset.clone())) {
        Ok(_) => Ok(staged.asset),
        Err(error) => {
            asset_service::discard_staged(&staged);
            Err(error)
        }
    }
}

/// The typed application service.
pub struct WorkspaceService;

impl WorkspaceService {
    pub fn create_filesystem_alias(
        ws: &Workspace,
        input: &CreateFilesystemAliasInput,
    ) -> Result<(), WorkspaceError> {
        ws.apply_blocking(Mutation::CreateFilesystemAlias(input.clone()))?
            .into_card()
            .map(|_| ())
    }

    /// Lists all active boards.
    pub fn list_boards(ws: &Workspace) -> Result<Vec<BoardSummary>, WorkspaceError> {
        ws.read_blocking(workspace_repository::list_boards)
    }

    /// Resolves an entity address to a board summary (for `myspace://board/<id>`).
    pub fn resolve_board(ws: &Workspace, address: &str) -> Result<BoardSummary, WorkspaceError> {
        let (kind, id) = parse_address(address)?;
        if kind != "board" {
            return Err(WorkspaceError::ConstraintViolation(format!(
                "expected a board address, got {kind}"
            )));
        }
        ws.read_blocking(|conn| {
            let snapshot = workspace_repository::load_board_snapshot(conn, &id)?;
            Ok(snapshot.board)
        })
    }

    /// Reads the full snapshot (board + breadcrumbs + viewport + cards) for a
    /// board by its `myspace://board/<id>` address or a bare board id.
    pub fn read_board(
        ws: &Workspace,
        board_address_or_id: &str,
    ) -> Result<BoardSnapshot, WorkspaceError> {
        let id = if let Ok((kind, id)) = parse_address(board_address_or_id) {
            if kind != "board" {
                return Err(WorkspaceError::ConstraintViolation(format!(
                    "expected a board address, got {kind}"
                )));
            }
            id
        } else {
            board_address_or_id.to_string()
        };
        ws.read_blocking(|conn| workspace_repository::load_board_snapshot(conn, &id))
    }

    /// Reads a single card by its `myspace://card/<id>` address or a bare card
    /// id. Resolves the card's kind, board, and payload so an agent can follow a
    /// `myspace://card/...` link back to its content (and its `board_id`).
    pub fn read_card(ws: &Workspace, card_address_or_id: &str) -> Result<CardDto, WorkspaceError> {
        let id = if let Ok((kind, id)) = parse_address(card_address_or_id) {
            if kind != "card" {
                return Err(WorkspaceError::ConstraintViolation(format!(
                    "expected a card address, got {kind}"
                )));
            }
            id
        } else {
            card_address_or_id.to_string()
        };
        ws.read_blocking(|conn| workspace_repository::load_card(conn, &id))
    }

    /// Creates a child board under `parent_board_id` with the given title,
    /// generating stable UUIDv7 ids for the board and its primary portal.
    /// Returns the new board id.
    pub fn create_board(
        ws: &Workspace,
        parent_board_id: &str,
        title: &str,
    ) -> Result<String, WorkspaceError> {
        let board_id = uuid::Uuid::now_v7().to_string();
        let portal_card_id = uuid::Uuid::now_v7().to_string();
        let (width, height) = (120.0, 112.0);
        // Место считается до записи: два агента, создающие доски в одну
        // миллисекунду, могут получить одну точку. Это косметика, данные целы.
        let (x, y) = ws.read_blocking(|conn| {
            Ok(Placer::for_board(conn, parent_board_id)?.place(width, height))
        })?;
        ws.apply_blocking(Mutation::CreateChildBoard(CreateChildBoardInput {
            parent_board_id: parent_board_id.to_string(),
            board_id: board_id.clone(),
            portal_card_id,
            frame: Frame {
                x,
                y,
                width,
                height,
            },
            title: title.to_string(),
        }))?
        .into_unit()?;
        Ok(board_id)
    }

    /// Rearranges canvas cards of `board_id`: each group becomes one block of
    /// rows (see [`placement::arrange_board`]), applied as one `MoveCards`
    /// gesture. Canvas Groups (`kind = 'group'`) move together with their
    /// transitive members; individual members pulled out of an unlisted group
    /// detach from it. Returns how many cards moved.
    pub fn arrange_cards(
        ws: &Workspace,
        board_id: &str,
        groups: &[Vec<String>],
        columns: usize,
    ) -> Result<usize, WorkspaceError> {
        let board_id_owned = board_id.to_string();
        let rows: Vec<(ArrangeCard, i64)> = ws.read_blocking(move |conn| {
            let board_live: i64 = conn.query_row(
                "SELECT COUNT(*) FROM boards WHERE id = ?1 AND deleted_at IS NULL",
                [board_id_owned.as_str()],
                |r| r.get(0),
            )?;
            if board_live == 0 {
                return Err(WorkspaceError::NotFound(board_id_owned));
            }
            let mut stmt = conn.prepare(
                "SELECT id, kind, group_id, revision, x, y, width, height FROM cards
                 WHERE board_id = ?1 AND deleted_at IS NULL AND unsorted = 0",
            )?;
            let rows = stmt
                .query_map([board_id_owned.as_str()], |r| {
                    let kind: String = r.get(1)?;
                    Ok((
                        ArrangeCard {
                            id: r.get(0)?,
                            is_group: kind == "group",
                            group_id: r.get(2)?,
                            rect: Rect {
                                x: r.get(4)?,
                                y: r.get(5)?,
                                width: r.get(6)?,
                                height: r.get(7)?,
                            },
                        },
                        r.get(3)?,
                    ))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })?;
        let revisions: std::collections::HashMap<&str, i64> =
            rows.iter().map(|(c, rev)| (c.id.as_str(), *rev)).collect();
        let board_cards: Vec<ArrangeCard> = rows.iter().map(|(c, _)| c.clone()).collect();
        let moved = placement::arrange_board(&board_cards, groups, columns)
            .map_err(WorkspaceError::ConstraintViolation)?;
        // Ревизии прочитаны до записи: если пользователь двигал карточку в
        // эту секунду, MoveCards откажет целиком, и его правка не затрётся.
        let items: Vec<MoveCardItem> = moved
            .into_iter()
            .map(|m| MoveCardItem {
                expected_revision: revisions.get(m.id.as_str()).copied().unwrap_or(0),
                id: m.id,
                frame: Frame {
                    x: m.rect.x,
                    y: m.rect.y,
                    width: m.rect.width,
                    height: m.rect.height,
                },
                group: if m.detach_group {
                    Some(GroupAssignment { group_id: None })
                } else {
                    None
                },
            })
            .collect();
        let count = items.len();
        if count > 0 {
            ws.apply_blocking(Mutation::MoveCards(MoveCardsInput { cards: items }))?
                .into_cards_receipt()?;
        }
        Ok(count)
    }

    /// Creates a batch of Link Cards (idempotent, durable batch) in a board.
    pub fn create_link_batch(
        ws: &Workspace,
        input: &CreateLinkBatchInput,
    ) -> Result<CreateLinkBatchResult, WorkspaceError> {
        ws.apply_blocking(Mutation::CreateLinkBatch(input.clone()))?
            .into_link_batch()
    }

    /// Creates a mixed batch of cards (links, notes, images) in one durable,
    /// idempotent operation. Image items must reference stored assets (see
    /// [`Self::import_image_bytes`] / [`Self::import_image_file`]).
    pub fn create_item_batch(
        ws: &Workspace,
        input: &CreateItemBatchInput,
    ) -> Result<CreateLinkBatchResult, WorkspaceError> {
        ws.apply_blocking(Mutation::CreateItemBatch(input.clone()))?
            .into_link_batch()
    }

    /// The recorded result of a batch created under `idempotency_key`, if any.
    pub fn find_batch(
        ws: &Workspace,
        idempotency_key: &str,
    ) -> Result<Option<CreateLinkBatchResult>, WorkspaceError> {
        let key = idempotency_key.to_string();
        ws.read_blocking(move |conn| workspace_repository::find_batch_receipt(conn, &key))
    }

    /// Stores image bytes as a managed asset and returns it. The format is
    /// sniffed from the bytes (PNG, JPEG, GIF, WebP), never trusted from a name
    /// or header. Content-addressed: the same bytes return the existing asset.
    pub fn import_image_bytes(
        ws: &Workspace,
        file_name: &str,
        bytes: &[u8],
    ) -> Result<AssetDto, WorkspaceError> {
        let mime_type = sniff_image_mime(bytes)?;
        if let Some(existing) = find_by_content(ws, &asset_service::sha256_hex(bytes))? {
            return Ok(existing);
        }
        let mut staged = asset_service::stage_asset_bytes(
            &ws.paths().assets_dir(),
            file_name,
            mime_type,
            bytes,
        )?;
        set_dimensions(&mut staged.asset, bytes);
        record_staged(ws, staged)
    }

    /// Copies an image file into the asset store (streamed, never held in
    /// memory) and returns the asset. Same sniffing and dedup as
    /// [`Self::import_image_bytes`].
    pub fn import_image_file(ws: &Workspace, path: &Path) -> Result<AssetDto, WorkspaceError> {
        let header = read_header(path)?;
        let mime_type = sniff_image_mime(&header)?;
        let file_name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "image".to_string());
        let source = path.to_string_lossy();
        let mut staged = asset_service::stage_image_asset(
            &ws.paths().assets_dir(),
            &uuid::Uuid::now_v7().to_string(),
            &file_name,
            mime_type,
            &source,
        )?;
        if let Some(sha256) = staged.asset.sha256.clone() {
            match find_by_content(ws, &sha256) {
                Ok(Some(existing)) => {
                    asset_service::discard_staged(&staged);
                    return Ok(existing);
                }
                Ok(None) => {}
                Err(error) => {
                    asset_service::discard_staged(&staged);
                    return Err(error);
                }
            }
        }
        set_dimensions(&mut staged.asset, &header);
        record_staged(ws, staged)
    }

    /// Downloads an image from a public http(s) URL (the link-preview fetcher:
    /// private addresses blocked, size-capped) and stores it as an asset.
    pub fn import_image_url(ws: &Workspace, url: &str) -> Result<AssetDto, WorkspaceError> {
        let fetcher = ReqwestMetadataFetcher::new()?;
        let response = fetcher
            .fetch_image(url)
            .map_err(|e| WorkspaceError::ConstraintViolation(format!("cannot fetch {url}: {e}")))?;
        let file_name = url::Url::parse(&response.final_url)
            .ok()
            .and_then(|u| {
                u.path_segments()
                    .and_then(|mut s| s.next_back().map(str::to_string))
            })
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| "image".to_string());
        Self::import_image_bytes(ws, &file_name, &response.bytes)
    }

    /// Stores arbitrary non-image file bytes as a managed asset (deduplicating
    /// by SHA-256) and returns `(asset, inline_preview_text)` for a File Card.
    pub fn import_file_bytes(
        ws: &Workspace,
        file_name: &str,
        mime_type: &str,
        bytes: &[u8],
    ) -> Result<(AssetDto, String), WorkspaceError> {
        let assets_dir = ws.paths().assets_dir();
        let asset = if let Some(existing) = find_by_content(ws, &asset_service::sha256_hex(bytes))?
        {
            existing
        } else {
            let staged = asset_service::stage_file_bytes(&assets_dir, file_name, mime_type, bytes)?;
            record_staged(ws, staged)?
        };
        let lower = file_name.to_ascii_lowercase();
        let preview = if lower.ends_with(".zip") {
            "(zip archive)".to_string()
        } else if matches!(
            lower.rsplit('.').next(),
            Some(
                "doc"
                    | "docx"
                    | "xls"
                    | "xlsx"
                    | "ppt"
                    | "pptx"
                    | "pdf"
                    | "pages"
                    | "numbers"
                    | "key"
                    | "odt"
                    | "ods"
                    | "odp"
            )
        ) {
            "(office document)".to_string()
        } else {
            asset_service::read_text_preview(&assets_dir, &asset, 8 * 1024)
        };
        Ok((asset, preview))
    }

    /// Trashes all cards of an agent batch as one undo unit. Returns the trash
    /// batch id used, or NotFound if the agent batch id is unknown.
    pub fn trash_link_batch(
        ws: &Workspace,
        agent_batch_id: &str,
    ) -> Result<String, WorkspaceError> {
        ws.apply_blocking(Mutation::TrashLinkBatch {
            agent_batch_id: agent_batch_id.to_string(),
        })?
        .into_id()
    }

    /// Lists Quick Boards in persisted order.
    pub fn list_quick_boards(ws: &Workspace) -> Result<Vec<QuickBoardDto>, WorkspaceError> {
        ws.read_blocking(workspace_repository::list_quick_boards)
    }

    /// Adds a Quick Board reference idempotently (non-Home, active Board only).
    pub fn add_quick_board(
        ws: &Workspace,
        input: &AddQuickBoardInput,
    ) -> Result<(), WorkspaceError> {
        ws.apply_blocking(Mutation::AddQuickBoard(input.clone()))?
            .into_unit()
    }

    /// Removes a Quick Board reference.
    pub fn remove_quick_board(ws: &Workspace, board_id: &str) -> Result<(), WorkspaceError> {
        ws.apply_blocking(Mutation::RemoveQuickBoard {
            board_id: board_id.to_string(),
        })?
        .into_unit()
    }

    /// Reorders Quick Board references transactionally.
    pub fn reorder_quick_boards(
        ws: &Workspace,
        input: &ReorderQuickBoardsInput,
    ) -> Result<(), WorkspaceError> {
        ws.apply_blocking(Mutation::ReorderQuickBoards(input.clone()))?
            .into_unit()
    }
}
