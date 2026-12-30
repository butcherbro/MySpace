//! Domain service for the asset store: importing files into the app's asset
//! directory and recording metadata in SQLite.
//!
//! Files are copied in (never referenced in place) so a workspace card keeps a
//! stable reference to `asset_id` even if the original file moves or is deleted
//! outside the app (ADR / "copy-in" model). SQLite holds only metadata.

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use rusqlite::{params, Connection, OptionalExtension};
use sha2::{Digest, Sha256};

use crate::domain::errors::WorkspaceError;
use crate::domain::models::{AssetDto, CreateFileCardInput, ImportAssetInput};
use crate::repositories::immediate_tx;
use crate::sync::pairing::hex_lower;

use super::super::db;

/// Validates that `id` is a well-formed UUID so it can never be used to build a
/// path that escapes the asset directory (path boundary). Frontend generates
/// UUIDv7, but this backstops any malformed input from the IPC boundary.
/// Принимается только каноническая форма (строчные буквы, с дефисами): иную
/// пир отверг бы (см. [`is_canonical_asset_file`]).
fn validate_uuid(id: &str) -> Result<(), WorkspaceError> {
    if is_canonical_uuid(id) {
        Ok(())
    } else {
        Err(WorkspaceError::ConstraintViolation(format!(
            "invalid asset id: {id}"
        )))
    }
}

fn is_canonical_uuid(id: &str) -> bool {
    uuid::Uuid::parse_str(id).is_ok_and(|u| u.hyphenated().to_string() == id)
}

/// Предел длины хранимого имени в байтах: временное имя передачи
/// (`file-<имя>-<uuid>`) добавляет 38 байт, и с запасом остаётся ниже 255.
pub const MAX_ASSET_FILE_PATH: usize = 160;

/// Истина, когда `file_path` — это `<id>.<хвост>`: канонический UUID самого
/// ассета, точка и непустой хвост по правилам `is_safe_asset_name`, без точки
/// в конце, не длиннее [`MAX_ASSET_FILE_PATH`]. Все локальные записи хранят
/// такой вид (у карточек-файлов 0.3.0 хвост — расширение источника, например
/// `tar-gz` или `пдф`), реплей иного не принимает.
///
/// Файловые системы macOS и Windows не различают регистр, а Windows ещё и
/// отбрасывает точку в конце имени: сравнение строк путей не ловит такой
/// псевдоним чужого файла. Имя, начинающееся со своего id в нижнем регистре
/// и точки, не может совпасть с именем другого ассета ни на одной ФС.
pub fn is_canonical_asset_file(id: &str, file_path: &str) -> bool {
    is_canonical_uuid(id)
        && file_path.len() <= MAX_ASSET_FILE_PATH
        && !file_path.ends_with('.')
        && crate::is_safe_asset_name(file_path)
        && file_path
            .strip_prefix(id)
            .and_then(|rest| rest.strip_prefix('.'))
            .is_some_and(|rest| !rest.is_empty())
}

/// Copies the source file into `asset_dir/<id>.<ext>`, records metadata in the
/// `assets` table, and returns the stored `AssetDto`. Idempotent: an existing
/// asset id returns the existing row without re-copying.
pub fn import_asset(
    conn: &mut Connection,
    asset_dir: &Path,
    input: &ImportAssetInput,
) -> Result<AssetDto, WorkspaceError> {
    // Path boundary: the asset id is used to derive the on-disk filename, so it
    // must be a valid UUID (never a path component like `../`).
    validate_uuid(&input.id)?;

    // Idempotent replay: return the existing metadata with live blob availability.
    if let Some(mut existing) = load_asset(conn, &input.id)? {
        mark_asset_blob(asset_dir, &mut existing);
        return Ok(existing);
    }

    let staged = stage_image_asset(
        asset_dir,
        &input.id,
        &input.file_name,
        &input.mime_type,
        &input.source_path,
    )?;
    if let Err(error) = insert_asset_row(conn, &staged.asset) {
        discard_staged(&staged);
        return Err(error);
    }
    Ok(staged.asset)
}

/// Stores already-validated downloaded bytes as a managed asset. Metadata
/// enrichment uses this instead of temporary source files, but the persistence
/// model remains identical to user-imported assets: bytes are copied under the
/// app data dir and SQLite stores only metadata.
pub fn store_asset_bytes(
    conn: &mut Connection,
    asset_dir: &Path,
    file_name: &str,
    mime_type: &str,
    bytes: &[u8],
) -> Result<AssetDto, WorkspaceError> {
    let id = uuid::Uuid::now_v7().to_string();
    let ext = extension_for_mime(mime_type);
    let relative = format!("{id}.{ext}");
    let dest = asset_dir.join(&relative);

    fs::create_dir_all(asset_dir)
        .map_err(|e| WorkspaceError::Database(format!("cannot create asset dir: {e}")))?;
    fs::write(&dest, bytes)
        .map_err(|e| WorkspaceError::Database(format!("cannot store asset bytes: {e}")))?;

    let asset = AssetDto {
        id,
        file_name: file_name.to_string(),
        mime_type: mime_type.to_string(),
        width: None,
        height: None,
        size_bytes: bytes.len() as i64,
        file_path: relative,
        sha256: Some(sha256_hex(bytes)),
        blob_available: Some(true),
    };
    insert_asset_row(conn, &asset)?;
    Ok(asset)
}

/// Writes already-validated bytes into the asset directory as a staged asset
/// (file only, no database access). The caller records the row through
/// `Mutation::InsertAsset` and calls [`discard_staged`] if that fails. This is
/// the split of [`store_asset_bytes`] required by the single-writer model: file
/// I/O before the mutation is queued, the row insert on the writer thread.
pub fn stage_asset_bytes(
    asset_dir: &Path,
    file_name: &str,
    mime_type: &str,
    bytes: &[u8],
) -> Result<StagedAsset, WorkspaceError> {
    let id = uuid::Uuid::now_v7().to_string();
    let ext = extension_for_mime(mime_type);
    let relative = format!("{id}.{ext}");
    let dest = asset_dir.join(&relative);

    fs::create_dir_all(asset_dir)
        .map_err(|e| WorkspaceError::Database(format!("cannot create asset dir: {e}")))?;
    fs::write(&dest, bytes)
        .map_err(|e| WorkspaceError::Database(format!("cannot store asset bytes: {e}")))?;

    Ok(StagedAsset {
        asset: AssetDto {
            id,
            file_name: file_name.to_string(),
            mime_type: mime_type.to_string(),
            width: None,
            height: None,
            size_bytes: bytes.len() as i64,
            file_path: relative,
            sha256: Some(sha256_hex(bytes)),
            blob_available: Some(true),
        },
        file_abs: dest,
    })
}

/// Lowercase hex SHA-256 of an in-memory buffer.
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex_lower(&Sha256::digest(bytes))
}

/// Lowercase hex SHA-256 of a file, streamed in fixed-size chunks so a large
/// file is never read into memory at once.
pub fn sha256_file(path: &Path) -> std::io::Result<String> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; HASH_CHUNK_BYTES];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex_lower(&hasher.finalize()))
}

/// Chunk size for streamed hashing and hashing copies.
const HASH_CHUNK_BYTES: usize = 256 * 1024;

/// Copies `source` to `dest` in one pass, hashing the bytes as they are
/// written. Returns `(bytes_copied, sha256_hex)`.
fn copy_and_hash(source: &Path, dest: &Path) -> std::io::Result<(u64, String)> {
    let mut input = fs::File::open(source)?;
    let mut output = fs::File::create(dest)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; HASH_CHUNK_BYTES];
    let mut total = 0u64;
    loop {
        let read = match input.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        hasher.update(&buffer[..read]);
        output.write_all(&buffer[..read])?;
        total += read as u64;
    }
    output.sync_all()?;
    Ok((total, hex_lower(&hasher.finalize())))
}

/// Returns the asset whose stored file has this SHA-256, if any. Used by every
/// import path to reuse an existing row instead of keeping a second copy of the
/// same bytes. When several legacy rows share a hash, the oldest wins so the
/// answer is stable.
pub fn find_asset_by_sha256(
    conn: &Connection,
    sha256: &str,
) -> Result<Option<AssetDto>, WorkspaceError> {
    conn.query_row(
        "SELECT id, file_name, mime_type, width, height, size_bytes, file_path, sha256
         FROM assets WHERE sha256 = ?1
         ORDER BY created_at, id LIMIT 1",
        [sha256],
        asset_from_row,
    )
    .optional()
    .map_err(WorkspaceError::from)
}

/// Maps `id, file_name, mime_type, width, height, size_bytes, file_path,
/// sha256` (in that order, from column 0) to an [`AssetDto`].
fn asset_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<AssetDto> {
    Ok(AssetDto {
        id: row.get(0)?,
        file_name: row.get(1)?,
        mime_type: row.get(2)?,
        width: row.get(3)?,
        height: row.get(4)?,
        size_bytes: row.get(5)?,
        file_path: row.get(6)?,
        sha256: row.get(7)?,
        blob_available: None,
    })
}

/// Rows hashed per batch by [`hash_existing_assets`].
pub const HASH_BACKFILL_BATCH: usize = 100;

/// Background backfill for rows created before migration 0020: hashes every
/// asset whose `sha256` is NULL, in batches of [`HASH_BACKFILL_BATCH`]. Files
/// are hashed outside any transaction; each batch's UPDATEs then commit in one
/// short IMMEDIATE transaction, so another process's writer is never locked
/// out for the duration of the hashing. Unreadable or missing files (and unsafe
/// names) are skipped and stay NULL. Returns the number of rows hashed.
pub fn hash_existing_assets(
    conn: &mut Connection,
    asset_dir: &Path,
) -> Result<i64, WorkspaceError> {
    let mut hashed = 0i64;
    // Keyset cursor: skipped rows stay NULL, so "WHERE sha256 IS NULL" alone
    // would return them again forever.
    let mut after = String::new();
    loop {
        let batch: Vec<(String, String)> = {
            let mut stmt = conn.prepare(
                "SELECT id, file_path FROM assets
                 WHERE sha256 IS NULL AND id > ?1
                 ORDER BY id LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![after, HASH_BACKFILL_BATCH as i64], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        let Some((last_id, _)) = batch.last() else {
            break;
        };
        after = last_id.clone();

        let hashes: Vec<(String, String)> = batch
            .iter()
            .filter(|(_, file_path)| crate::is_safe_asset_name(file_path))
            .filter_map(|(id, file_path)| {
                sha256_file(&asset_dir.join(file_path))
                    .ok()
                    .map(|sha| (id.clone(), sha))
            })
            .collect();
        if !hashes.is_empty() {
            let tx = immediate_tx(conn)?;
            for (id, sha) in &hashes {
                hashed += tx.execute(
                    "UPDATE assets SET sha256 = ?1 WHERE id = ?2 AND sha256 IS NULL",
                    params![sha, id],
                )? as i64;
            }
            tx.commit()?;
        }
        if batch.len() < HASH_BACKFILL_BATCH {
            break;
        }
    }
    Ok(hashed)
}

/// Loads an asset's metadata by id, if it exists.
pub fn load_asset(conn: &Connection, id: &str) -> Result<Option<AssetDto>, WorkspaceError> {
    let mut stmt = conn.prepare(
        "SELECT id, file_name, mime_type, width, height, size_bytes, file_path, sha256
         FROM assets WHERE id = ?1",
    )?;
    let mut rows = stmt.query_map([id], asset_from_row)?;

    match rows.next() {
        Some(row) => row.map(Some).map_err(WorkspaceError::from),
        None => Ok(None),
    }
}

/// Returns the absolute path to an asset file within `asset_dir`.
pub fn asset_abs_path(asset_dir: &Path, file_path: &str) -> PathBuf {
    asset_dir.join(file_path)
}

fn extension_for_mime(mime_type: &str) -> &'static str {
    match mime_type {
        "image/jpeg" | "image/jpg" => "jpg",
        "image/png" => "png",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/x-icon" | "image/vnd.microsoft.icon" => "ico",
        "image/svg+xml" => "svg",
        "image/heic" => "heic",
        _ => "bin",
    }
}

/// Asset owners that are not card kinds: a board's cover image.
const NON_CARD_ASSET_REFS: &[(&str, &str)] = &[("boards", "cover_asset_id")];

/// SQL predicate (over alias `a` for `assets`) that is true when no durable
/// owner references the asset: every registered card kind's
/// `CardKindHandler::asset_refs` (image, embed preview + favicon, file +
/// thumbnail today) plus [`NON_CARD_ASSET_REFS`]. Shared by the GC scan and
/// its in-transaction re-check. Table/column names are compile-time constants.
fn orphan_predicate() -> String {
    crate::domain::card_kind::registry()
        .iter()
        .flat_map(|handler| handler.asset_refs().iter())
        .chain(NON_CARD_ASSET_REFS.iter())
        .map(|(table, column)| {
            format!("NOT EXISTS (SELECT 1 FROM {table} r WHERE r.{column} = a.id)")
        })
        .collect::<Vec<_>>()
        .join("\n       AND ")
}

/// Mark-and-sweep collection of orphaned managed assets. An asset is orphaned
/// only when no durable owner references it (see [`orphan_predicate`]: each
/// card kind declares the asset columns it owns, plus `boards.cover_asset_id`).
/// `favicon_cache` is an
/// acceleration index, not an owner: a cache-only asset may be collected, but its
/// cache row is removed transactionally first. The metadata row is deleted inside
/// a transaction before the physical file, so an unknown durable foreign key
/// blocks collection before any bytes are removed. A missing physical file counts
/// as success so an interrupted sweep converges on the next run.
/// Returns the number of assets collected.
pub fn collect_orphaned_assets(
    conn: &mut Connection,
    asset_dir: &Path,
) -> Result<i64, WorkspaceError> {
    let predicate = orphan_predicate();
    let orphans: Vec<(String, String)> = {
        let mut stmt = conn.prepare(&format!(
            "SELECT a.id, a.file_path FROM assets a WHERE {predicate}"
        ))?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        rows.collect::<Result<Vec<_>, _>>()?
    };

    let mut collected: i64 = 0;
    for (id, file_path) in orphans {
        if !crate::is_safe_asset_name(&file_path) {
            return Err(WorkspaceError::ConstraintViolation(format!(
                "unsafe asset filename: {file_path}"
            )));
        }
        // Delete the cache index and the metadata row transactionally FIRST, so a
        // surviving durable FK blocks before any physical file is removed. Then
        // remove the file; NotFound is success (converged cleanup).
        //
        // The scan above ran outside any transaction, so another writer process
        // may have referenced this asset since. Re-check inside the IMMEDIATE
        // transaction and skip the asset if it is no longer an orphan.
        let tx = immediate_tx(conn)?;
        let still_orphan: i64 = tx.query_row(
            &format!("SELECT COUNT(*) FROM assets a WHERE a.id = ?1 AND {predicate}"),
            params![id],
            |r| r.get(0),
        )?;
        if still_orphan == 0 {
            continue;
        }
        tx.execute("DELETE FROM favicon_cache WHERE asset_id = ?1", params![id])?;
        tx.execute("DELETE FROM assets WHERE id = ?1", params![id])?;
        tx.commit()?;

        let abs = asset_dir.join(&file_path);
        match fs::remove_file(&abs) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(WorkspaceError::Database(format!(
                    "cannot delete asset: {e}"
                )))
            }
        }
        collected += 1;
    }
    Ok(collected)
}

/// Stable, content-free summary of a GC failure for startup logging. The full
/// `WorkspaceError` message can embed user content (asset filenames, source
/// paths, database text), so it must never be formatted into a log line.
pub fn gc_failure_summary(err: &WorkspaceError) -> &'static str {
    match err {
        WorkspaceError::ConstraintViolation(_) => "unsafe asset filename",
        WorkspaceError::Database(_) => "database failure",
        WorkspaceError::NotFound(_) => "not found",
        WorkspaceError::StaleRevision { .. } => "stale revision",
        WorkspaceError::RootBoardProtected => "root board protected",
        WorkspaceError::Sync(_) => "sync failure",
    }
}

/// A managed file written into the asset directory whose metadata row has not
/// been inserted yet. Keeping the file separate from the row is what allows slow
/// I/O (copy, Quick Look) to run outside the database lock, and lets a failed
/// commit remove exactly the files that commit created.
pub struct StagedAsset {
    pub asset: AssetDto,
    /// Absolute path of the file created for this asset.
    pub file_abs: PathBuf,
}

/// Removes the file created by a staging step. Used to unwind a failed commit;
/// it never touches the original source file.
pub fn discard_staged(staged: &StagedAsset) {
    let _ = fs::remove_file(&staged.file_abs);
}

/// Validates `id`, confirms `source_path` is a readable file, and copies it to
/// `asset_dir/<id>.<extension>`. No database access: the caller decides when the
/// lock is taken.
fn stage_copy(
    asset_dir: &Path,
    id: &str,
    extension: &str,
    file_name: &str,
    mime_type: &str,
    source_path: &str,
    not_a_file: &str,
) -> Result<StagedAsset, WorkspaceError> {
    validate_uuid(id)?;

    let source = Path::new(source_path);
    let meta = fs::metadata(source)
        .map_err(|e| WorkspaceError::ConstraintViolation(format!("cannot read source: {e}")))?;
    if !meta.is_file() {
        return Err(WorkspaceError::ConstraintViolation(not_a_file.into()));
    }

    let relative = format!("{id}.{extension}");
    let dest = asset_dir.join(&relative);
    fs::create_dir_all(asset_dir)
        .map_err(|e| WorkspaceError::Database(format!("cannot create asset dir: {e}")))?;
    // One streamed pass copies and hashes, so a large file is never held in
    // memory and never read twice.
    let (copied, sha256) = match copy_and_hash(source, &dest) {
        Ok(result) => result,
        Err(e) => {
            let _ = fs::remove_file(&dest);
            return Err(WorkspaceError::Database(format!("cannot copy asset: {e}")));
        }
    };

    Ok(StagedAsset {
        file_abs: dest,
        asset: AssetDto {
            id: id.to_string(),
            file_name: file_name.to_string(),
            mime_type: mime_type.to_string(),
            width: None,
            height: None,
            size_bytes: copied as i64,
            file_path: relative,
            sha256: Some(sha256),
            blob_available: Some(true),
        },
    })
}

/// Stages an image asset. The extension comes from the mime type so it stays
/// stable across filesystems; unknown types fall back to `.bin`.
pub fn stage_image_asset(
    asset_dir: &Path,
    id: &str,
    file_name: &str,
    mime_type: &str,
    source_path: &str,
) -> Result<StagedAsset, WorkspaceError> {
    stage_copy(
        asset_dir,
        id,
        extension_for_mime(mime_type),
        file_name,
        mime_type,
        source_path,
        "asset source is not a file",
    )
}

/// Stages a text-like File Card asset, keeping the source file's own extension.
pub fn stage_file_card_asset(
    asset_dir: &Path,
    id: &str,
    file_name: &str,
    mime_type: &str,
    source_path: &str,
) -> Result<StagedAsset, WorkspaceError> {
    // Расширение источника в нижнем ASCII-регистре, как в 0.3.0; если с ним
    // имя не прошло бы проверку пира (слишком длинное, недопустимые знаки),
    // файл хранится как `.bin`.
    let extension = Path::new(file_name)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .filter(|e| is_canonical_asset_file(id, &format!("{id}.{e}")))
        .unwrap_or_else(|| "bin".to_string());
    stage_copy(
        asset_dir,
        id,
        &extension,
        file_name,
        mime_type,
        source_path,
        "file card target must be an existing file",
    )
}

/// Stages already-downloaded File Card bytes into `asset_dir`, preserving a
/// canonical lowercase extension from `file_name` (or `.bin` when unsafe/absent)
/// so Markdown, HTML, PDF, and text previews render identically to local files.
pub fn stage_file_bytes(
    asset_dir: &Path,
    file_name: &str,
    mime_type: &str,
    bytes: &[u8],
) -> Result<StagedAsset, WorkspaceError> {
    let id = uuid::Uuid::now_v7().to_string();
    let extension = Path::new(file_name)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .filter(|e| is_canonical_asset_file(&id, &format!("{id}.{e}")))
        .unwrap_or_else(|| "bin".to_string());
    let relative = format!("{id}.{extension}");
    let dest = asset_dir.join(&relative);

    fs::create_dir_all(asset_dir)
        .map_err(|e| WorkspaceError::Database(format!("cannot create asset dir: {e}")))?;
    fs::write(&dest, bytes)
        .map_err(|e| WorkspaceError::Database(format!("cannot store file bytes: {e}")))?;

    Ok(StagedAsset {
        asset: AssetDto {
            id,
            file_name: file_name.to_string(),
            mime_type: mime_type.to_string(),
            width: None,
            height: None,
            size_bytes: bytes.len() as i64,
            file_path: relative,
            sha256: Some(sha256_hex(bytes)),
            blob_available: Some(true),
        },
        file_abs: dest,
    })
}

/// Inserts an asset metadata row. Runs on the caller's connection or transaction,
/// so the caller owns the atomicity boundary.
/// Persists `asset.sha256` (set by every `stage_*` function; `None` leaves the
/// row to the backfill job).
pub fn insert_asset_row(conn: &Connection, asset: &AssetDto) -> Result<(), WorkspaceError> {
    conn.execute(
        "INSERT INTO assets (id, file_path, mime_type, file_name, width, height, size_bytes, created_at, sha256)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            asset.id,
            asset.file_path,
            asset.mime_type,
            asset.file_name,
            asset.width,
            asset.height,
            asset.size_bytes,
            db::migrations::now_millis(),
            asset.sha256
        ],
    )?;
    Ok(())
}

/// Commits a File Card in one short transaction: the staged asset rows and the
/// card rows. On failure the transaction rolls back and only the files this call
/// staged are removed — never a pre-existing asset file and never the source.
pub fn commit_file_card(
    conn: &mut Connection,
    input: &CreateFileCardInput,
    asset: &AssetDto,
    new_asset: Option<&StagedAsset>,
    preview_text: &str,
    thumbnail: Option<&StagedAsset>,
) -> Result<(), WorkspaceError> {
    let outcome = commit_file_card_rows(conn, input, asset, new_asset, preview_text, thumbnail);
    if outcome.is_err() {
        if let Some(new_asset) = new_asset {
            discard_staged(new_asset);
        }
        if let Some(thumbnail) = thumbnail {
            discard_staged(thumbnail);
        }
    }
    outcome
}

fn commit_file_card_rows(
    conn: &mut Connection,
    input: &CreateFileCardInput,
    asset: &AssetDto,
    new_asset: Option<&StagedAsset>,
    preview_text: &str,
    thumbnail: Option<&StagedAsset>,
) -> Result<(), WorkspaceError> {
    let tx = immediate_tx(conn)?;
    if new_asset.is_some() {
        insert_asset_row(&tx, asset)?;
    }
    if let Some(thumbnail) = thumbnail {
        insert_asset_row(&tx, &thumbnail.asset)?;
    }
    crate::repositories::workspace_repository::insert_file_card_rows(
        &tx,
        input,
        &asset.id,
        preview_text,
        thumbnail.map(|t| t.asset.id.as_str()),
    )?;
    tx.commit()?;
    Ok(())
}

/// Bounded inline preview for a text-like file: reads at most `limit` bytes from
/// the stored asset and returns them as UTF-8 (lossy), trimmed. The read is
/// bounded by `take`, so the whole file is never allocated. Binary content yields
/// an empty preview without error.
pub fn read_text_preview(asset_dir: &Path, asset: &AssetDto, limit: usize) -> String {
    use std::io::Read;
    let path = asset_abs_path(asset_dir, &asset.file_path);
    let file = match fs::File::open(&path) {
        Ok(file) => file,
        Err(_) => return String::new(),
    };
    let mut buffer = Vec::new();
    if file
        .take((limit as u64).saturating_add(1))
        .read_to_end(&mut buffer)
        .is_err()
    {
        return String::new();
    }
    let preview = String::from_utf8_lossy(&buffer[..buffer.len().min(limit)]).into_owned();
    preview.trim().chars().take(limit).collect()
}

/// `qlmanage` can hang indefinitely (NSRunLoop never returns) when it has no
/// window-server session — headless CI, a detached agent shell, sandboxed
/// tests — or when the QuickLook generator for the source file never replies.
/// `Command::status()` blocks on that forever, so we poll `try_wait()` instead
/// and kill the child once this deadline passes.
#[cfg(target_os = "macos")]
const QLMANAGE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Runs `qlmanage` with the given args, killing it if it does not exit within
/// `QLMANAGE_TIMEOUT`. Returns `true` only on a successful, bounded exit.
#[cfg(target_os = "macos")]
fn run_qlmanage_bounded(args: &[&std::ffi::OsStr]) -> bool {
    let mut child = match std::process::Command::new("qlmanage").args(args).spawn() {
        Ok(child) => child,
        Err(_) => return false,
    };
    let deadline = std::time::Instant::now() + QLMANAGE_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return false;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Err(_) => return false,
        }
    }
}

/// Renders a macOS Quick Look thumbnail (256px PNG) and stores it as a managed
/// file without touching the database. Returns None when the OS tool is
/// unavailable, hangs, or the file has no supported preview (never fails the
/// File Card import).
pub fn stage_thumbnail(
    asset_dir: &Path,
    source_path: &str,
) -> Result<Option<StagedAsset>, WorkspaceError> {
    #[cfg(target_os = "macos")]
    {
        let tmp = std::env::temp_dir().join(format!("myspace-thumb-{}", uuid::Uuid::now_v7()));
        let ok = run_qlmanage_bounded(&[
            std::ffi::OsStr::new("-t"),
            std::ffi::OsStr::new("-s"),
            std::ffi::OsStr::new("256"),
            std::ffi::OsStr::new("-o"),
            tmp.as_os_str(),
            std::ffi::OsStr::new(source_path),
        ]);
        if !ok {
            let _ = std::fs::remove_dir_all(&tmp);
            return Ok(None);
        }
        // qlmanage writes `<filename>.png` next to `-o` (or for some types a dir).
        let file = std::path::Path::new(source_path)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let png = tmp.join(format!("{file}.png"));
        let bytes = match std::fs::read(&png) {
            Ok(b) => b,
            Err(_) => return Ok(None),
        };
        let _ = std::fs::remove_dir_all(&tmp);

        let id = uuid::Uuid::now_v7().to_string();
        let relative = format!("{id}.png");
        fs::create_dir_all(asset_dir)
            .map_err(|e| WorkspaceError::Database(format!("cannot create asset dir: {e}")))?;
        let dest = asset_dir.join(&relative);
        if let Err(e) = fs::write(&dest, &bytes) {
            let _ = fs::remove_file(&dest);
            return Err(WorkspaceError::Database(format!(
                "cannot store thumbnail: {e}"
            )));
        }
        Ok(Some(StagedAsset {
            file_abs: dest,
            asset: AssetDto {
                id,
                file_name: "thumbnail.png".to_string(),
                mime_type: "image/png".to_string(),
                width: Some(256),
                height: Some(256),
                size_bytes: bytes.len() as i64,
                file_path: relative,
                sha256: Some(sha256_hex(&bytes)),
                blob_available: Some(true),
            },
        }))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (asset_dir, source_path);
        Ok(None)
    }
}

/// Stamps `blob_available` on an [`AssetDto`] from whether its file is currently
/// present in `asset_dir`.
pub fn mark_asset_blob(asset_dir: &Path, asset: &mut AssetDto) {
    let available =
        crate::is_safe_asset_name(&asset.file_path) && asset_dir.join(&asset.file_path).is_file();
    asset.blob_available = Some(available);
}

fn mark_opt_asset_blob(asset_dir: &Path, asset: &mut Option<AssetDto>) {
    if let Some(asset) = asset {
        mark_asset_blob(asset_dir, asset);
    }
}

pub fn mark_board_summary_blobs(asset_dir: &Path, board: &mut crate::domain::models::BoardSummary) {
    mark_opt_asset_blob(asset_dir, &mut board.cover_asset);
}

pub fn mark_card_blobs(asset_dir: &Path, card: &mut crate::domain::models::CardDto) {
    use crate::domain::models::CardDto;
    match card {
        CardDto::Image(img) => mark_asset_blob(asset_dir, &mut img.asset),
        CardDto::File(file) => {
            mark_asset_blob(asset_dir, &mut file.asset);
            mark_opt_asset_blob(asset_dir, &mut file.preview_asset);
        }
        CardDto::Embed(embed) => {
            mark_opt_asset_blob(asset_dir, &mut embed.preview_asset);
            mark_opt_asset_blob(asset_dir, &mut embed.favicon_asset);
        }
        CardDto::BoardPortal(portal) => {
            mark_opt_asset_blob(asset_dir, &mut portal.target.cover_asset);
        }
        CardDto::BoardShortcut(shortcut) => {
            if let Some(target) = &mut shortcut.target {
                mark_opt_asset_blob(asset_dir, &mut target.cover_asset);
            }
        }
        CardDto::Note(_) | CardDto::FilesystemAlias(_) | CardDto::Group(_) => {}
    }
}

pub fn mark_snapshot_blobs(asset_dir: &Path, snapshot: &mut crate::domain::models::BoardSnapshot) {
    mark_board_summary_blobs(asset_dir, &mut snapshot.board);
    for card in &mut snapshot.cards {
        mark_card_blobs(asset_dir, card);
    }
    for card in &mut snapshot.unsorted_cards {
        mark_card_blobs(asset_dir, card);
    }
}

pub fn mark_quick_boards_blobs(
    asset_dir: &Path,
    quick_boards: &mut [crate::domain::models::QuickBoardDto],
) {
    for qb in quick_boards {
        mark_opt_asset_blob(asset_dir, &mut qb.cover_asset);
    }
}

pub fn mark_trash_blobs(asset_dir: &Path, summary: &mut crate::domain::models::TrashSummaryDto) {
    for batch in &mut summary.batches {
        for item in &mut batch.items {
            mark_opt_asset_blob(asset_dir, &mut item.thumbnail_asset);
        }
    }
}

#[cfg(test)]
mod blob_availability_tests {
    use super::*;

    #[test]
    fn mark_asset_blob_flips_from_false_to_true_when_file_arrives_on_disk() {
        let dir = std::env::temp_dir().join(format!("myspace-blob-test-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut asset = AssetDto {
            id: "01990000-0000-7000-8000-000000000001".into(),
            file_name: "photo.png".into(),
            mime_type: "image/png".into(),
            width: Some(100),
            height: Some(80),
            size_bytes: 4,
            file_path: "01990000-0000-7000-8000-000000000001.png".into(),
            sha256: None,
            blob_available: None,
        };

        mark_asset_blob(&dir, &mut asset);
        assert_eq!(asset.blob_available, Some(false));

        std::fs::write(dir.join(&asset.file_path), b"data").unwrap();
        mark_asset_blob(&dir, &mut asset);
        assert_eq!(asset.blob_available, Some(true));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
