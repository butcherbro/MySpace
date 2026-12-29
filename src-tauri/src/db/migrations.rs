//! Versioned SQLite migrations.
//!
//! Each migration is embedded from `src-tauri/migrations/*.sql` and applied in
//! order inside a transaction. Applied versions are tracked in the
//! `schema_migrations` table so re-runs are idempotent.

use rusqlite::{ffi, Connection, Result, Transaction};

/// Builds a `rusqlite::Error` that carries `message`, for schema-guard
/// conditions that are not really SQLite errors but must flow through the
/// same `Result` type. `ModuleError` would fit better but requires the
/// `vtab` feature, which this crate does not enable, so a generic
/// `SqliteFailure` carries the message instead.
fn schema_error(message: String) -> rusqlite::Error {
    rusqlite::Error::SqliteFailure(ffi::Error::new(ffi::SQLITE_ERROR), Some(message))
}

/// A Rust step of a migration, run right after its SQL inside the same
/// transaction (see [`Migration::after`]).
pub type MigrationStep = fn(&Transaction) -> Result<()>;

/// One migration: a version number and the SQL to apply.
pub struct Migration {
    pub version: i64,
    pub name: &'static str,
    pub sql: &'static str,
    /// Work pure SQL cannot express (minting a UUIDv7, reading this machine's
    /// host name), run after `sql` in the SAME transaction, before the version
    /// is recorded. `None` for every migration up to 0023.
    pub after: Option<MigrationStep>,
}

/// The ordered list of migrations. Keep this list append-only.
pub const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        name: "workspace",
        sql: include_str!("../../migrations/0001_workspace.sql"),
        after: None,
    },
    Migration {
        version: 2,
        name: "assets",
        sql: include_str!("../../migrations/0002_assets.sql"),
        after: None,
    },
    Migration {
        version: 3,
        name: "embed_links",
        sql: include_str!("../../migrations/0003_embed_links.sql"),
        after: None,
    },
    Migration {
        version: 4,
        name: "top_left_board_origin",
        sql: include_str!("../../migrations/0004_top_left_board_origin.sql"),
        after: None,
    },
    Migration {
        version: 5,
        name: "mutation_idempotency",
        sql: include_str!("../../migrations/0005_mutation_idempotency.sql"),
        after: None,
    },
    Migration {
        version: 6,
        name: "mutation_receipts_card_ids",
        sql: include_str!("../../migrations/0006_mutation_receipts_card_ids.sql"),
        after: None,
    },
    Migration {
        version: 7,
        name: "quick_boards",
        sql: include_str!("../../migrations/0007_quick_boards.sql"),
        after: None,
    },
    Migration {
        version: 8,
        name: "embed_description_origin",
        sql: include_str!("../../migrations/0008_embed_description_origin.sql"),
        after: None,
    },
    Migration {
        version: 9,
        name: "board_cover",
        sql: include_str!("../../migrations/0009_board_cover.sql"),
        after: None,
    },
    Migration {
        version: 10,
        name: "unsorted_cards",
        sql: include_str!("../../migrations/0010_unsorted_cards.sql"),
        after: None,
    },
    Migration {
        version: 11,
        name: "note_color",
        sql: include_str!("../../migrations/0011_note_color.sql"),
        after: None,
    },
    Migration {
        version: 12,
        name: "filesystem_aliases",
        sql: include_str!("../../migrations/0012_filesystem_aliases.sql"),
        after: None,
    },
    Migration {
        version: 13,
        name: "file_cards",
        sql: include_str!("../../migrations/0013_file_cards.sql"),
        after: None,
    },
    Migration {
        version: 14,
        name: "file_card_source_path",
        sql: include_str!("../../migrations/0014_file_card_source_path.sql"),
        after: None,
    },
    Migration {
        version: 15,
        name: "file_card_preview_asset",
        sql: include_str!("../../migrations/0015_file_card_preview_asset.sql"),
        after: None,
    },
    Migration {
        version: 16,
        name: "favicon_cache",
        sql: include_str!("../../migrations/0016_favicon_cache.sql"),
        after: None,
    },
    Migration {
        version: 17,
        name: "operation_receipts",
        sql: include_str!("../../migrations/0017_operation_receipts.sql"),
        after: None,
    },
    Migration {
        version: 18,
        name: "board_shortcuts",
        sql: include_str!("../../migrations/0018_board_shortcuts.sql"),
        after: None,
    },
    Migration {
        version: 19,
        name: "indexes",
        sql: include_str!("../../migrations/0019_indexes.sql"),
        after: None,
    },
    Migration {
        version: 20,
        name: "asset_sha256",
        sql: include_str!("../../migrations/0020_asset_sha256.sql"),
        after: None,
    },
    Migration {
        version: 21,
        name: "cards_drop_kind_check",
        sql: include_str!("../../migrations/0021_cards_drop_kind_check.sql"),
        after: None,
    },
    Migration {
        version: 22,
        name: "search_index",
        sql: include_str!("../../migrations/0022_search_index.sql"),
        after: None,
    },
    Migration {
        version: 23,
        name: "board_change_seq",
        sql: include_str!("../../migrations/0023_board_change_seq.sql"),
        after: None,
    },
    Migration {
        version: 24,
        name: "device_scoped_locators",
        sql: include_str!("../../migrations/0024_device_scoped_locators.sql"),
        after: Some(crate::repositories::devices::migrate_0024),
    },
    Migration {
        version: 25,
        name: "change_journal",
        sql: include_str!("../../migrations/0025_change_journal.sql"),
        after: None,
    },
    Migration {
        version: 26,
        name: "sync_peers",
        sql: include_str!("../../migrations/0026_sync_peers.sql"),
        after: None,
    },
    Migration {
        version: 27,
        name: "connectors",
        sql: include_str!("../../migrations/0027_connectors.sql"),
        after: Some(requeue_connector_changes),
    },
    Migration {
        version: 28,
        name: "group_cards",
        sql: include_str!("../../migrations/0028_group_cards.sql"),
        after: Some(requeue_group_card_changes),
    },
    Migration {
        version: 29,
        name: "card_group",
        sql: include_str!("../../migrations/0029_card_group.sql"),
        after: None,
    },
    Migration {
        version: 30,
        name: "pending_changes_reason",
        sql: include_str!("../../migrations/0030_pending_changes_reason.sql"),
        after: None,
    },
    Migration {
        version: 31,
        name: "search_group_cards",
        sql: include_str!("../../migrations/0031_search_group_cards.sql"),
        after: None,
    },
];

/// Rust step of migration 0027: queues every `connector` journal row this
/// database already holds into `pending_changes`, so the next replay applies
/// it.
///
/// Старая сборка, получив строки `connector`, сохраняет их в `changes`,
/// двигает курсор и отвергает их (неизвестный вид сущности). После
/// обновления пир их уже не пришлёт, поэтому они ставятся в очередь
/// повторов той же вставкой, что и `sync::journal::park`; повторный запуск
/// не создаёт дублей (конфликт по `(origin_device_id, hlc)`).
pub fn requeue_connector_changes(tx: &Transaction) -> Result<()> {
    tx.execute(
        "INSERT INTO pending_changes
            (origin_device_id, hlc, entity_kind, entity_id, op, payload_json, received_at, attempts)
         SELECT origin_device_id, hlc, entity_kind, entity_id, op, payload_json, received_at, 1
         FROM changes WHERE entity_kind = 'connector'
         ON CONFLICT(origin_device_id, hlc) DO UPDATE SET attempts = attempts + 1",
        [],
    )?;
    Ok(())
}

/// Rust step of migration 0028: queues every `card` journal row of a card
/// that is a `group` into `pending_changes`, so the next replay applies it.
///
/// Та же причина, что у [`requeue_connector_changes`]: старая сборка не знает
/// вид `group`, отвергает строку и двигает курсор, так что пир её больше не
/// пришлёт. Группа узнаётся по любой строке с `state.kind = 'group'`, а в
/// очередь идут ВСЕ строки этого id: у тумбстоуна (`purge`) нет `state`, и
/// без него опустошённая группа воскресла бы после реплея `group.create`.
/// `json_valid` под `CASE` — чтобы одна битая строка журнала не уронила
/// миграцию (`json_extract` на невалидном JSON — ошибка).
pub fn requeue_group_card_changes(tx: &Transaction) -> Result<()> {
    tx.execute(
        "INSERT INTO pending_changes
            (origin_device_id, hlc, entity_kind, entity_id, op, payload_json, received_at, attempts)
         SELECT origin_device_id, hlc, entity_kind, entity_id, op, payload_json, received_at, 1
         FROM changes
         WHERE entity_kind = 'card'
           AND entity_id IN (
               SELECT entity_id FROM changes
               WHERE entity_kind = 'card'
                 AND CASE WHEN json_valid(payload_json)
                          THEN json_extract(payload_json, '$.state.kind') END = 'group'
           )
         ON CONFLICT(origin_device_id, hlc) DO UPDATE SET attempts = attempts + 1",
        [],
    )?;
    Ok(())
}

/// The result of comparing the database's applied migrations against what
/// this build of the application knows about, without mutating anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchemaStatus {
    /// The database has every migration this build knows about applied, and
    /// nothing newer.
    UpToDate,
    /// The database is missing `count` migrations that this build would
    /// apply.
    Pending(usize),
    /// The database has applied a migration version newer than anything this
    /// build knows about. This build must not touch the database.
    Newer { db: i64, app: i64 },
}

/// Highest version number known to this build (0 if `MIGRATIONS` is empty).
pub fn max_app_version() -> i64 {
    MIGRATIONS.iter().map(|m| m.version).max().unwrap_or(0)
}

/// Creates the `schema_migrations` bookkeeping table if it does not yet exist.
fn ensure_migrations_table(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations (
            version INTEGER PRIMARY KEY,
            name TEXT NOT NULL,
            applied_at INTEGER NOT NULL
        );",
    )
}

/// Returns the versions that have already been applied.
fn applied_versions(conn: &Connection) -> Result<Vec<i64>> {
    let mut stmt = conn.prepare("SELECT version FROM schema_migrations ORDER BY version")?;
    let rows = stmt.query_map([], |row| row.get::<_, i64>(0))?;
    rows.collect()
}

/// Applies any pending migrations. Foreign keys are temporarily disabled on
/// the connection (outside any transaction, where the pragma actually takes
/// effect) so no-op table-recreation migrations (e.g. widening a CHECK) can drop
/// and rebuild `cards` without tripping `FOREIGN KEY` from child tables.
///
/// Refuses to run if the database already has a migration version applied
/// that is newer than anything this build knows about: an older build must
/// never mutate a database a newer build has already migrated.
pub fn run_migrations(conn: &mut Connection) -> Result<()> {
    ensure_migrations_table(conn)?;

    let applied = applied_versions(conn)?;
    let app_version = max_app_version();
    if let Some(&db_version) = applied.iter().max() {
        if db_version > app_version {
            return Err(schema_error(format!(
                "database schema version {db_version} is newer than this build supports ({app_version}); update MySpace"
            )));
        }
    }

    for migration in MIGRATIONS {
        if applied.contains(&migration.version) {
            continue;
        }

        // `PRAGMA foreign_keys` is a no-op inside a transaction, so it must be
        // set here, before the migration's own transaction begins.
        conn.execute_batch("PRAGMA foreign_keys = OFF;")?;

        let tx: Transaction = conn.transaction()?;
        tx.execute_batch(migration.sql)?;
        if let Some(step) = migration.after {
            step(&tx)?;
        }
        tx.execute(
            "INSERT INTO schema_migrations (version, name, applied_at) VALUES (?1, ?2, ?3)",
            rusqlite::params![migration.version, migration.name, now_millis(),],
        )?;
        tx.commit()?;

        conn.execute_batch("PRAGMA foreign_keys = ON;")?;

        verify_schema_integrity(conn, migration.version)?;
    }

    Ok(())
}

/// Runs `PRAGMA foreign_key_check` and `PRAGMA quick_check` against `conn`
/// and fails, naming `version`, if either reports a problem. Called after
/// each migration commits (with foreign keys re-enabled) so a broken
/// migration is caught immediately rather than surfacing later as a mystery
/// data-integrity bug.
fn verify_schema_integrity(conn: &Connection, version: i64) -> Result<()> {
    let mut fk_stmt = conn.prepare("PRAGMA foreign_key_check;")?;
    let mut fk_rows = fk_stmt.query([])?;
    if fk_rows.next()?.is_some() {
        return Err(schema_error(format!(
            "migration {version} left dangling foreign keys (PRAGMA foreign_key_check found violations)"
        )));
    }

    let quick_check: String = conn.query_row("PRAGMA quick_check;", [], |row| row.get(0))?;
    if quick_check != "ok" {
        return Err(schema_error(format!(
            "migration {version} failed integrity check: PRAGMA quick_check reported '{quick_check}'"
        )));
    }

    Ok(())
}

/// Reports how the database's applied migrations compare to this build's
/// `MIGRATIONS`, without applying anything or creating the bookkeeping
/// table.
/// [`schema_status`] for a database file, on a throwaway connection that
/// applies no pragmas and runs no migration. Used at startup to decide whether
/// the pre-upgrade backup snapshot must run synchronously.
pub fn schema_status_at(path: &std::path::Path) -> Result<SchemaStatus> {
    let conn = Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    schema_status(&conn)
}

pub fn schema_status(conn: &Connection) -> Result<SchemaStatus> {
    let table_exists: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'schema_migrations')",
        [],
        |row| row.get(0),
    )?;

    let applied = if table_exists {
        applied_versions(conn)?
    } else {
        Vec::new()
    };

    let app_version = max_app_version();
    if let Some(&db_version) = applied.iter().max() {
        if db_version > app_version {
            return Ok(SchemaStatus::Newer {
                db: db_version,
                app: app_version,
            });
        }
    }

    let pending = MIGRATIONS
        .iter()
        .filter(|m| !applied.contains(&m.version))
        .count();

    if pending == 0 {
        Ok(SchemaStatus::UpToDate)
    } else {
        Ok(SchemaStatus::Pending(pending))
    }
}

/// Current UTC unix milliseconds.
pub fn now_millis() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
