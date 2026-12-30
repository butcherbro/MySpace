//! Storage for the LAN transport (ADR-0011 S3): this device's TLS certificate
//! (`local_meta`), its OS-protected private key (`sync::key_store`: macOS
//! Keychain / Windows DPAPI), and the paired peers (`sync_peers`, migration
//! 0026). All are local-only. Writes go through the writer funnel as
//! [`Mutation::SyncPeers`](crate::domain::mutation::Mutation::SyncPeers);
//! reads use any connection.

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use zeroize::Zeroize;

use crate::app::WorkspacePaths;
use crate::db::migrations::now_millis;
use crate::domain::errors::WorkspaceError;

use super::tls;

/// `local_meta` keys of the transport identity.
///
/// Starting in 0.3.5 (todo 4.3), `TLS_KEY_KEY` is legacy-only: existing
/// installations transparently migrate the PEM value into `paths.key_store()`
/// (macOS Keychain / Windows DPAPI) and scrub `TLS_KEY_KEY` from `local_meta`
/// so neither `workspace.sqlite3` nor new `backups/` snapshots hold plaintext
/// private keys.
pub const TLS_CERT_KEY: &str = "sync_tls_cert_pem";
pub const TLS_KEY_KEY: &str = "sync_tls_key_pem";
/// The `device_id` the certificate was minted for: a database copied to
/// another machine gets a new device id (ADR-0012) and therefore a new
/// certificate, so two machines never share a transport identity.
pub const TLS_DEVICE_KEY: &str = "sync_tls_device_id";

/// This device's TLS identity. `fingerprint` is the lowercase hex SHA-256 of
/// the certificate's DER encoding.
#[derive(Clone)]
pub struct TransportIdentity {
    pub device_id: String,
    pub cert_pem: String,
    pub key_pem: String,
    pub fingerprint: String,
}

impl Drop for TransportIdentity {
    fn drop(&mut self) {
        self.key_pem.zeroize();
    }
}

impl std::fmt::Debug for TransportIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never print the private key.
        f.debug_struct("TransportIdentity")
            .field("device_id", &self.device_id)
            .field("fingerprint", &self.fingerprint)
            .finish_non_exhaustive()
    }
}

/// A row of `sync_peers`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerRecord {
    pub device_id: String,
    pub name: String,
    pub cert_fingerprint: String,
    pub last_address: Option<String>,
    pub paired_at: i64,
    pub last_seen_at: Option<i64>,
    pub last_sync_at: Option<i64>,
    pub last_error: Option<String>,
}

/// A local-only write of the transport ([`apply`]).
#[derive(Debug, Clone)]
pub enum PeerWrite {
    /// Mints the certificate on first use (or after the device id changed).
    EnsureTransportIdentity,
    /// Records a successful pairing. Replaces any row with the same device id
    /// or the same fingerprint, and names the device in `known_devices`.
    Upsert {
        device_id: String,
        name: String,
        fingerprint: String,
        address: Option<String>,
    },
    Remove {
        device_id: String,
    },
    /// The outcome of contacting a peer. `name`/`address` refresh the row
    /// when present; `synced` sets `last_sync_at`; `error` replaces
    /// `last_error` (`None` clears it).
    RecordContact {
        device_id: String,
        name: Option<String>,
        address: Option<String>,
        reached: bool,
        synced: bool,
        error: Option<String>,
    },
}

impl PeerWrite {
    /// The peer a write is about (`""` for this device's identity).
    pub fn device_id(&self) -> &str {
        match self {
            Self::EnsureTransportIdentity => "",
            Self::Upsert { device_id, .. }
            | Self::Remove { device_id }
            | Self::RecordContact { device_id, .. } => device_id,
        }
    }
}

/// What a [`PeerWrite`] returns.
#[derive(Debug, Clone)]
pub enum PeerOutcome {
    Identity(TransportIdentity),
    Unit,
}

fn meta(conn: &Connection, key: &str) -> rusqlite::Result<Option<String>> {
    conn.query_row("SELECT value FROM local_meta WHERE key = ?1", [key], |r| {
        r.get(0)
    })
    .optional()
}

fn set_meta(conn: &Connection, key: &str, value: &str) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO local_meta (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

/// Overwrites any legacy plaintext `sync_tls_key_pem` cell in place and deletes
/// the row so PEM bytes do not linger in `local_meta` or SQLite free-list space.
fn scrub_legacy_key_meta(conn: &Connection) -> rusqlite::Result<()> {
    if let Some(existing) = meta(conn, TLS_KEY_KEY)? {
        let mask = "0".repeat(existing.len());
        conn.execute(
            "UPDATE local_meta SET value = ?2 WHERE key = ?1",
            params![TLS_KEY_KEY, mask],
        )?;
        conn.execute("DELETE FROM local_meta WHERE key = ?1", [TLS_KEY_KEY])?;
    }
    Ok(())
}

fn valid_identity(
    device_id: &str,
    cert_pem: &str,
    key_pem: &str,
) -> Result<Option<TransportIdentity>, WorkspaceError> {
    let fingerprint = tls::fingerprint_of_pem(cert_pem)?;
    let candidate = TransportIdentity {
        device_id: device_id.to_string(),
        cert_pem: cert_pem.to_string(),
        key_pem: key_pem.to_string(),
        fingerprint,
    };
    if tls::server_config(&candidate).is_ok() {
        Ok(Some(candidate))
    } else {
        Ok(None)
    }
}

/// The stored identity, if it exists in `local_meta` + `paths.key_store()` and
/// belongs to the current device id. Transparently migrates any legacy
/// `0.3.1`–`0.3.4` plaintext `sync_tls_key_pem` out of `local_meta` into the OS
/// key store (`paths.key_store()`) when called inside a write transaction.
pub fn load_transport_identity(
    conn: &Connection,
    paths: &WorkspacePaths,
) -> Result<Option<TransportIdentity>, WorkspaceError> {
    let device_id = super::device_id(conn)?;
    let legacy_key = meta(conn, TLS_KEY_KEY)?;
    let (Some(cert_pem), Some(owner)) = (meta(conn, TLS_CERT_KEY)?, meta(conn, TLS_DEVICE_KEY)?)
    else {
        if legacy_key.is_some() {
            scrub_legacy_key_meta(conn)?;
        }
        return Ok(None);
    };
    if owner != device_id {
        // Database copied from another machine (ADR-0012): never keep or adopt
        // the origin machine's legacy private key.
        if legacy_key.is_some() {
            scrub_legacy_key_meta(conn)?;
        }
        return Ok(None);
    }

    if let Some(stored_key) = paths.key_store().load_key(&paths.data_dir, &device_id)? {
        if let Some(identity) = valid_identity(&device_id, &cert_pem, &stored_key)? {
            if legacy_key.is_some() {
                scrub_legacy_key_meta(conn)?;
            }
            return Ok(Some(identity));
        }
    }

    // Legacy 0.3.1–0.3.4 upgrade path (or backup restore with an older cert):
    // migrate the plaintext PEM into the OS store, verify read-back, then scrub
    // `local_meta` so existing paired devices keep their pinned fingerprint.
    if let Some(legacy_pem) = legacy_key {
        if let Some(identity) = valid_identity(&device_id, &cert_pem, &legacy_pem)? {
            paths
                .key_store()
                .store_key(&paths.data_dir, &device_id, &legacy_pem)?;
            let read_back = paths.key_store().load_key(&paths.data_dir, &device_id)?;
            if read_back.as_deref().map(String::as_str) != Some(legacy_pem.as_str()) {
                return Err(WorkspaceError::Database(
                    "sync key store: read-back verification failed during key migration".into(),
                ));
            }
            scrub_legacy_key_meta(conn)?;
            return Ok(Some(identity));
        }
        scrub_legacy_key_meta(conn)?;
    }

    Ok(None)
}

fn ensure_transport_identity(
    conn: &Connection,
    paths: &WorkspacePaths,
) -> Result<TransportIdentity, WorkspaceError> {
    if let Some(identity) = load_transport_identity(conn, paths)? {
        return Ok(identity);
    }
    let device_id = super::device_id(conn)?;
    let (cert_pem, key_pem) = tls::generate_certificate(&device_id)?;
    paths
        .key_store()
        .store_key(&paths.data_dir, &device_id, &key_pem)?;
    set_meta(conn, TLS_CERT_KEY, &cert_pem)?;
    set_meta(conn, TLS_DEVICE_KEY, &device_id)?;
    scrub_legacy_key_meta(conn)?;
    let fingerprint = tls::fingerprint_of_pem(&cert_pem)?;
    Ok(TransportIdentity {
        device_id,
        cert_pem,
        key_pem,
        fingerprint,
    })
}

fn name_known_device(conn: &Connection, device_id: &str, name: &str) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO known_devices (device_id, name, last_seen_at) VALUES (?1, ?2, ?3)
         ON CONFLICT(device_id) DO UPDATE SET name = excluded.name, last_seen_at = excluded.last_seen_at",
        params![device_id, name, now_millis()],
    )?;
    Ok(())
}

/// Executes one write in the funnel's transaction.
pub fn apply(
    conn: &Connection,
    paths: &WorkspacePaths,
    write: &PeerWrite,
) -> Result<PeerOutcome, WorkspaceError> {
    match write {
        PeerWrite::EnsureTransportIdentity => {
            ensure_transport_identity(conn, paths).map(PeerOutcome::Identity)
        }
        PeerWrite::Upsert {
            device_id,
            name,
            fingerprint,
            address,
        } => {
            if *device_id == super::device_id(conn)? {
                return Err(WorkspaceError::ConstraintViolation(
                    "a device cannot pair with itself".into(),
                ));
            }
            conn.execute(
                "DELETE FROM sync_peers WHERE device_id = ?1 OR cert_fingerprint = ?2",
                params![device_id, fingerprint],
            )?;
            let now = now_millis();
            conn.execute(
                "INSERT INTO sync_peers
                    (device_id, name, cert_fingerprint, last_address, paired_at, last_seen_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
                params![device_id, name, fingerprint, address, now],
            )?;
            name_known_device(conn, device_id, name)?;
            Ok(PeerOutcome::Unit)
        }
        PeerWrite::Remove { device_id } => {
            conn.execute("DELETE FROM sync_peers WHERE device_id = ?1", [device_id])?;
            Ok(PeerOutcome::Unit)
        }
        PeerWrite::RecordContact {
            device_id,
            name,
            address,
            reached,
            synced,
            error,
        } => {
            let now = now_millis();
            conn.execute(
                "UPDATE sync_peers SET
                    name = COALESCE(?2, name),
                    last_address = COALESCE(?3, last_address),
                    last_seen_at = CASE WHEN ?4 THEN ?6 ELSE last_seen_at END,
                    last_sync_at = CASE WHEN ?5 THEN ?6 ELSE last_sync_at END,
                    last_error = ?7
                 WHERE device_id = ?1",
                params![device_id, name, address, reached, synced, now, error],
            )?;
            if let Some(name) = name {
                name_known_device(conn, device_id, name)?;
            }
            Ok(PeerOutcome::Unit)
        }
    }
}

fn peer_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<PeerRecord> {
    Ok(PeerRecord {
        device_id: r.get(0)?,
        name: r.get(1)?,
        cert_fingerprint: r.get(2)?,
        last_address: r.get(3)?,
        paired_at: r.get(4)?,
        last_seen_at: r.get(5)?,
        last_sync_at: r.get(6)?,
        last_error: r.get(7)?,
    })
}

const PEER_COLUMNS: &str = "device_id, name, cert_fingerprint, last_address, paired_at,
     last_seen_at, last_sync_at, last_error";

/// Every paired peer, by name.
pub fn list_peers(conn: &Connection) -> Result<Vec<PeerRecord>, WorkspaceError> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {PEER_COLUMNS} FROM sync_peers ORDER BY name COLLATE NOCASE, device_id"
    ))?;
    let rows = stmt.query_map([], peer_from_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The paired peer whose device id AND pinned fingerprint match, if any:
/// the server's authorization check.
pub fn find_authorized(
    conn: &Connection,
    device_id: &str,
    fingerprint: &str,
) -> Result<Option<PeerRecord>, WorkspaceError> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT {PEER_COLUMNS} FROM sync_peers
                 WHERE device_id = ?1 AND cert_fingerprint = ?2"
            ),
            params![device_id, fingerprint],
            peer_from_row,
        )
        .optional()?)
}

/// Relative file names of the asset rows carrying `sha256`, for serving and
/// for placing a fetched blob.
pub fn asset_files_for_hash(
    conn: &Connection,
    sha256: &str,
) -> Result<Vec<String>, WorkspaceError> {
    let mut stmt =
        conn.prepare("SELECT DISTINCT file_path FROM assets WHERE sha256 = ?1 ORDER BY file_path")?;
    let rows = stmt.query_map([sha256], |r| r.get(0))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Boards whose rendering shows an asset with one of `hashes` (image, embed
/// and file cards, board covers on the board itself and its parent's
/// portal): the boards to reload once fetched blobs landed.
pub fn boards_showing_hashes(
    conn: &Connection,
    hashes: &[String],
) -> Result<Vec<String>, WorkspaceError> {
    if hashes.is_empty() {
        return Ok(Vec::new());
    }
    let marks = vec!["?"; hashes.len()].join(", ");
    let sql = format!(
        "WITH a(id) AS (SELECT id FROM assets WHERE sha256 IN ({marks}))
         SELECT board_id FROM cards WHERE id IN (
             SELECT card_id FROM image_cards WHERE asset_id IN a
             UNION SELECT card_id FROM embed_cards
                 WHERE asset_id IN a OR favicon_asset_id IN a
             UNION SELECT card_id FROM file_cards
                 WHERE asset_id IN a OR preview_asset_id IN a)
         UNION SELECT id FROM boards WHERE cover_asset_id IN a
         UNION SELECT parent_board_id FROM boards
             WHERE cover_asset_id IN a AND parent_board_id IS NOT NULL"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(hashes.iter()), |r| r.get(0))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;

    use zeroize::Zeroizing;

    use super::*;
    use crate::db::{bootstrap, open_in_memory};
    use crate::sync::key_store::{DeviceKeyStore, MemoryKeyStore};

    #[derive(Debug)]
    struct FailingKeyStore;

    impl DeviceKeyStore for FailingKeyStore {
        fn load_key(
            &self,
            _data_dir: &Path,
            _device_id: &str,
        ) -> Result<Option<Zeroizing<String>>, WorkspaceError> {
            Err(WorkspaceError::Database("keychain is locked".into()))
        }

        fn store_key(
            &self,
            _data_dir: &Path,
            _device_id: &str,
            _key_pem: &str,
        ) -> Result<(), WorkspaceError> {
            Err(WorkspaceError::Database("keychain is locked".into()))
        }

        fn delete_key(&self, _data_dir: &Path, _device_id: &str) -> Result<(), WorkspaceError> {
            Err(WorkspaceError::Database("keychain is locked".into()))
        }
    }

    fn setup_db() -> Connection {
        let mut conn = open_in_memory().unwrap();
        bootstrap::bootstrap(&mut conn).unwrap();
        crate::repositories::devices::ensure_device_identity(&conn, None).unwrap();
        conn
    }

    #[test]
    fn fresh_identity_keeps_private_key_out_of_sqlite_local_meta() {
        let conn = setup_db();
        let store = Arc::new(MemoryKeyStore::new());
        let paths = WorkspacePaths::with_key_store("/tmp/myspace-fresh", store.clone());

        let first = ensure_transport_identity(&conn, &paths).unwrap();
        assert_eq!(meta(&conn, TLS_KEY_KEY).unwrap(), None);
        assert_eq!(
            meta(&conn, TLS_CERT_KEY).unwrap().as_deref(),
            Some(first.cert_pem.as_str())
        );
        assert_eq!(
            store
                .load_key(&paths.data_dir, &first.device_id)
                .unwrap()
                .unwrap()
                .as_str(),
            first.key_pem
        );

        // A subsequent start (or backup restore whose DB lacks TLS_KEY_KEY)
        // reloads the exact same identity from the OS key store.
        let second = ensure_transport_identity(&conn, &paths).unwrap();
        assert_eq!(first.fingerprint, second.fingerprint);
        assert_eq!(first.device_id, second.device_id);
    }

    #[test]
    fn migrates_legacy_local_meta_private_key_into_key_store_and_scrubs_sqlite() {
        let conn = setup_db();
        let device_id = crate::sync::device_id(&conn).unwrap();
        let (cert_pem, key_pem) = tls::generate_certificate(&device_id).unwrap();
        let expected_fingerprint = tls::fingerprint_of_pem(&cert_pem).unwrap();

        // Seed a pre-0.3.5 database where the private key sat in `local_meta`.
        set_meta(&conn, TLS_CERT_KEY, &cert_pem).unwrap();
        set_meta(&conn, TLS_KEY_KEY, &key_pem).unwrap();
        set_meta(&conn, TLS_DEVICE_KEY, &device_id).unwrap();

        let store = Arc::new(MemoryKeyStore::new());
        let paths = WorkspacePaths::with_key_store("/tmp/myspace-migrate", store.clone());

        let migrated = ensure_transport_identity(&conn, &paths).unwrap();
        assert_eq!(migrated.fingerprint, expected_fingerprint);
        assert_eq!(migrated.cert_pem, cert_pem);
        assert_eq!(migrated.key_pem, key_pem);
        assert_eq!(
            meta(&conn, TLS_KEY_KEY).unwrap(),
            None,
            "legacy plaintext key must be removed from SQLite local_meta"
        );
        assert_eq!(
            store
                .load_key(&paths.data_dir, &device_id)
                .unwrap()
                .unwrap()
                .as_str(),
            key_pem
        );
    }

    #[test]
    fn locked_key_store_surfaces_error_without_wiping_legacy_key_or_cert() {
        let conn = setup_db();
        let device_id = crate::sync::device_id(&conn).unwrap();
        let (cert_pem, key_pem) = tls::generate_certificate(&device_id).unwrap();
        set_meta(&conn, TLS_CERT_KEY, &cert_pem).unwrap();
        set_meta(&conn, TLS_KEY_KEY, &key_pem).unwrap();
        set_meta(&conn, TLS_DEVICE_KEY, &device_id).unwrap();

        let locked_paths =
            WorkspacePaths::with_key_store("/tmp/myspace-locked", Arc::new(FailingKeyStore));
        assert!(ensure_transport_identity(&conn, &locked_paths).is_err());

        // Neither the certificate nor the unmigrated legacy key was lost.
        assert_eq!(
            meta(&conn, TLS_CERT_KEY).unwrap().as_deref(),
            Some(cert_pem.as_str())
        );
        assert_eq!(
            meta(&conn, TLS_KEY_KEY).unwrap().as_deref(),
            Some(key_pem.as_str())
        );
    }

    #[test]
    fn missing_key_in_os_store_mints_a_fresh_matching_identity() {
        let conn = setup_db();
        let store = Arc::new(MemoryKeyStore::new());
        let paths = WorkspacePaths::with_key_store("/tmp/myspace-wiped", store.clone());

        let original = ensure_transport_identity(&conn, &paths).unwrap();
        // Simulate the user deleting the entry in macOS Keychain Access.
        store.remove(&paths.data_dir, &original.device_id);

        let rotated = ensure_transport_identity(&conn, &paths).unwrap();
        assert_ne!(rotated.fingerprint, original.fingerprint);
        assert!(tls::server_config(&rotated).is_ok());
    }
}
