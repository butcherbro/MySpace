//! Remote Network Inbox (`ADR-0014`): outbound HTTP drainer for the transient
//! VPS queue + Telegram bridge (`relay/myspace-inbox-relay.py`).
//!
//! Security & consistency invariants:
//! - The drain credential (`PULL_TOKEN`) lives exclusively in
//!   [`WorkspacePaths::key_store`] (macOS Keychain / Windows DPAPI) under
//!   [`PULL_TOKEN_KEY_ID`], never in `workspace.sqlite3` or `backups/`.
//! - HTTP redirects are disabled (`Policy::none()`) so `Authorization: Bearer`
//!   is never forwarded to another origin.
//! - Public internet hosts require `https://` unless `allow_insecure_http` is
//!   explicitly enabled; `http://` is allowed by default only on loopback,
//!   Tailscale CGNAT (`100.64.0.0/10`), and RFC 1918 / IPv6 ULA addresses.
//! - Every relay item `id` commits through [`WorkspaceService::create_item_batch`]
//!   under `idempotency_key = "remote-inbox:<id>"` with a deterministic card
//!   UUID, and `POST /v1/inbox/ack` is sent only after durable SQLite commit.

use std::collections::BTreeSet;
use std::io::Read;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reqwest::blocking::Client;
use reqwest::redirect::Policy;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::Notify;
use url::{Host, Url};

use crate::app::{Workspace, WorkspacePaths};
use crate::db::migrations::now_millis;
use crate::domain::asset_service;
use crate::domain::errors::WorkspaceError;
use crate::domain::link_metadata::{enrich_embed_blocking, ReqwestMetadataFetcher};
use crate::domain::models::{BatchItem, CreateItemBatchInput};
use crate::domain::mutation::Mutation;
use crate::services::workspace_service::WorkspaceService;

/// Account identifier in `WorkspacePaths::key_store()` for the Inbox pull token.
pub const PULL_TOKEN_KEY_ID: &str = "remote-inbox-pull-token";

/// Poll interval while Remote Inbox is enabled and configured.
pub const POLL_INTERVAL: Duration = Duration::from_secs(15);

/// Maximum attachment bytes accepted per downloaded relay blob (25 MiB).
pub const MAX_INBOX_BLOB_BYTES: usize = 25 * 1024 * 1024;

/// Default child board title auto-created under Home when no custom board is chosen.
pub const DEFAULT_INBOX_BOARD_TITLE: &str = "Inbox";

const META_ENABLED: &str = "inbox_enabled";
const META_RELAY_URL: &str = "inbox_relay_url";
const META_TARGET_BOARD_ID: &str = "inbox_target_board_id";
const META_PLACEMENT: &str = "inbox_placement";
const META_ALLOW_HTTP: &str = "inbox_allow_insecure_http";
const META_LAST_PULL_AT: &str = "inbox_last_pull_at";
const META_TOTAL_PULLED: &str = "inbox_total_pulled";
const META_LAST_ERROR: &str = "inbox_last_error";

/// Default card placement mode for incoming Remote Inbox items.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum InboxPlacement {
    #[default]
    Canvas,
    Unsorted,
}

impl InboxPlacement {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Canvas => "canvas",
            Self::Unsorted => "unsorted",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, WorkspaceError> {
        match raw.trim() {
            "" | "canvas" => Ok(Self::Canvas),
            "unsorted" => Ok(Self::Unsorted),
            other => Err(WorkspaceError::ConstraintViolation(format!(
                "invalid inbox placement {other:?}: expected 'canvas' or 'unsorted'"
            ))),
        }
    }
}

/// Persisted (non-secret) configuration stored in `local_meta`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredInboxConfig {
    pub enabled: bool,
    pub relay_url: String,
    pub target_board_id: Option<String>,
    pub placement: InboxPlacement,
    pub allow_insecure_http: bool,
    pub last_pull_at: Option<i64>,
    pub total_pulled_count: u64,
    pub last_error: Option<String>,
}

/// User input from `save_inbox_settings`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveInboxSettingsInput {
    pub enabled: bool,
    pub relay_url: String,
    /// `None` preserves the stored token; `Some("")` deletes it; `Some(tok)` replaces it.
    pub pull_token: Option<String>,
    pub target_board_id: Option<String>,
    #[serde(default)]
    pub placement: String,
    #[serde(default)]
    pub allow_insecure_http: bool,
}

/// Input to `test_inbox_connection`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TestInboxConnectionInput {
    pub relay_url: String,
    /// Optional unsaved token typed in the dialog; falls back to the stored token when `None` or empty.
    pub pull_token: Option<String>,
    #[serde(default)]
    pub allow_insecure_http: bool,
}

/// Relay health & queue metrics returned by `GET /v1/inbox/status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RelayStatusDto {
    pub ok: bool,
    pub pending_count: usize,
    pub used_bytes: u64,
    pub max_bytes: u64,
    #[serde(default)]
    pub telegram_enabled: bool,
}

/// Full UI projection of the Remote Inbox service (never includes `pull_token`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InboxState {
    pub enabled: bool,
    pub relay_url: String,
    pub has_token: bool,
    pub target_board_id: Option<String>,
    pub placement: String,
    pub allow_insecure_http: bool,
    pub pulling: bool,
    pub last_pull_at: Option<i64>,
    pub last_pulled_count: usize,
    pub total_pulled_count: u64,
    pub pending_on_relay: Option<usize>,
    pub relay_telegram_enabled: Option<bool>,
    pub relay_used_bytes: Option<u64>,
    pub relay_max_bytes: Option<u64>,
    pub last_error: Option<String>,
}

/// Result of an explicit or scheduled drain pass.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InboxPullReport {
    pub pulled_count: usize,
    pub pending_count: usize,
    pub touched_boards: Vec<String>,
    pub state: InboxState,
}

/// Local-only writes executed through `Mutation::RemoteInbox`.
#[derive(Debug, Clone)]
pub enum InboxWrite {
    SaveSettings {
        enabled: bool,
        relay_url: String,
        /// `None` = keep existing token, `Some("")` = delete, `Some(secret)` = store.
        pull_token: Option<String>,
        target_board_id: Option<String>,
        placement: InboxPlacement,
        allow_insecure_http: bool,
    },
    RecordPass {
        pulled_at: Option<i64>,
        pulled_delta: u64,
        error: Option<String>,
    },
}

/// Event sink for UI notifications (mirrors `sync::lan::SyncEvents`).
pub trait InboxEvents: Send + Sync {
    /// Emits `inbox-state`.
    fn state(&self, state: &InboxState);
    /// Emits `sync-applied` with board IDs whose cards changed.
    fn applied(&self, boards: &[String]);
}

/// No-op event sink for unit & integration tests.
pub struct NoInboxEvents;

impl InboxEvents for NoInboxEvents {
    fn state(&self, _: &InboxState) {}
    fn applied(&self, _: &[String]) {}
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

fn clear_meta(conn: &Connection, key: &str) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM local_meta WHERE key = ?1", [key])?;
    Ok(())
}

/// Reads persisted Remote Inbox settings from `local_meta`.
pub fn load_stored_config(conn: &Connection) -> Result<StoredInboxConfig, WorkspaceError> {
    let enabled = meta(conn, META_ENABLED)?.as_deref() == Some("1");
    let relay_url = meta(conn, META_RELAY_URL)?.unwrap_or_default();
    let target_board_id = meta(conn, META_TARGET_BOARD_ID)?.filter(|s| !s.trim().is_empty());
    let placement = meta(conn, META_PLACEMENT)?
        .as_deref()
        .and_then(|s| InboxPlacement::parse(s).ok())
        .unwrap_or(InboxPlacement::Canvas);
    let allow_insecure_http = meta(conn, META_ALLOW_HTTP)?.as_deref() == Some("1");
    let last_pull_at = meta(conn, META_LAST_PULL_AT)?.and_then(|s| s.parse::<i64>().ok());
    let total_pulled_count = meta(conn, META_TOTAL_PULLED)?
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    let last_error = meta(conn, META_LAST_ERROR)?.filter(|s| !s.is_empty());
    Ok(StoredInboxConfig {
        enabled,
        relay_url,
        target_board_id,
        placement,
        allow_insecure_http,
        last_pull_at,
        total_pulled_count,
        last_error,
    })
}

/// Applies one local-only [`InboxWrite`] inside the writer funnel's transaction.
pub fn apply_write(
    conn: &Connection,
    paths: &WorkspacePaths,
    write: &InboxWrite,
) -> Result<(), WorkspaceError> {
    match write {
        InboxWrite::SaveSettings {
            enabled,
            relay_url,
            pull_token,
            target_board_id,
            placement,
            allow_insecure_http,
        } => {
            if let Some(tok) = pull_token {
                let trimmed = tok.trim();
                if trimmed.is_empty() {
                    paths
                        .key_store()
                        .delete_key(&paths.data_dir, PULL_TOKEN_KEY_ID)?;
                } else {
                    paths
                        .key_store()
                        .store_key(&paths.data_dir, PULL_TOKEN_KEY_ID, trimmed)?;
                }
            }
            set_meta(conn, META_ENABLED, if *enabled { "1" } else { "0" })?;
            set_meta(conn, META_RELAY_URL, relay_url)?;
            match target_board_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(board_id) => set_meta(conn, META_TARGET_BOARD_ID, board_id)?,
                None => clear_meta(conn, META_TARGET_BOARD_ID)?,
            }
            set_meta(conn, META_PLACEMENT, placement.as_str())?;
            set_meta(
                conn,
                META_ALLOW_HTTP,
                if *allow_insecure_http { "1" } else { "0" },
            )?;
            // Clear stale error on explicit settings save.
            clear_meta(conn, META_LAST_ERROR)?;
            Ok(())
        }
        InboxWrite::RecordPass {
            pulled_at,
            pulled_delta,
            error,
        } => {
            if let Some(ts) = pulled_at {
                set_meta(conn, META_LAST_PULL_AT, &ts.to_string())?;
            }
            if *pulled_delta > 0 {
                let prev = meta(conn, META_TOTAL_PULLED)?
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(0);
                set_meta(
                    conn,
                    META_TOTAL_PULLED,
                    &prev.saturating_add(*pulled_delta).to_string(),
                )?;
            }
            match error {
                Some(err) if !err.is_empty() => set_meta(conn, META_LAST_ERROR, err)?,
                _ => clear_meta(conn, META_LAST_ERROR)?,
            }
            Ok(())
        }
    }
}

/// True when `ip` is loopback, RFC 1918 private, link-local, Tailscale CGNAT
/// (`100.64.0.0/10`), or IPv6 unique-local (`fc00::/7`).
fn is_local_or_vpn_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let oct = v4.octets();
            let cgnat = oct[0] == 100 && (64..=127).contains(&oct[1]);
            v4.is_loopback() || v4.is_private() || v4.is_link_local() || cgnat
        }
        IpAddr::V6(v6) => {
            let ula = (v6.segments()[0] & 0xfe00) == 0xfc00;
            v6.is_loopback() || ula
        }
    }
}

/// Parses and validates a relay base URL according to `ADR-0014` transport rules.
pub fn validate_relay_url(raw: &str, allow_insecure_http: bool) -> Result<Url, WorkspaceError> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err(WorkspaceError::ConstraintViolation(
            "Relay URL must not be empty".into(),
        ));
    }
    let url = Url::parse(trimmed)
        .map_err(|e| WorkspaceError::ConstraintViolation(format!("Invalid Relay URL: {e}")))?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(WorkspaceError::ConstraintViolation(
            "Relay URL must not embed credentials; use the Pull Token field".into(),
        ));
    }
    match url.scheme() {
        "https" => {}
        "http" => {
            let permitted_local = match url.host() {
                Some(Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
                Some(Host::Ipv4(v4)) => is_local_or_vpn_ip(IpAddr::V4(v4)),
                Some(Host::Ipv6(v6)) => is_local_or_vpn_ip(IpAddr::V6(v6)),
                None => false,
            };
            if !permitted_local && !allow_insecure_http {
                return Err(WorkspaceError::ConstraintViolation(
                    "Public internet Relay URLs require https:// (use HTTPS, Tailscale/localhost, or explicitly allow HTTP)".into(),
                ));
            }
        }
        other => {
            return Err(WorkspaceError::ConstraintViolation(format!(
                "Unsupported Relay URL scheme '{other}://': expected https:// or http://"
            )));
        }
    }
    if url.host_str().is_none() {
        return Err(WorkspaceError::ConstraintViolation(
            "Relay URL must include a host".into(),
        ));
    }
    Ok(url)
}

/// Deterministic canonical UUID derived from a relay item id (`ADR-0014` §5).
pub fn deterministic_inbox_uuid(item_id: &str) -> String {
    let digest = Sha256::digest(format!("myspace-remote-inbox-card:{item_id}").as_bytes());
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    // RFC 9562 UUIDv8 (custom deterministic SHA-256) + variant 10xx.
    bytes[6] = (bytes[6] & 0x0f) | 0x80;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    uuid::Uuid::from_bytes(bytes).hyphenated().to_string()
}

fn endpoint(base: &Url, suffix: &str) -> Result<Url, WorkspaceError> {
    let base_str = base.as_str().trim_end_matches('/');
    Url::parse(&format!("{base_str}{suffix}"))
        .map_err(|e| WorkspaceError::ConstraintViolation(format!("Invalid relay endpoint: {e}")))
}

fn build_http_client(timeout: Duration) -> Result<Client, WorkspaceError> {
    Client::builder()
        .redirect(Policy::none())
        .timeout(timeout)
        .connect_timeout(Duration::from_secs(10))
        .user_agent(concat!("MySpace-Desktop/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| WorkspaceError::Database(format!("cannot build inbox HTTP client: {e}")))
}

fn read_bounded_response(
    resp: reqwest::blocking::Response,
    limit: usize,
) -> Result<Vec<u8>, WorkspaceError> {
    let mut out = Vec::new();
    resp.take((limit as u64).saturating_add(1))
        .read_to_end(&mut out)
        .map_err(|e| WorkspaceError::Sync(format!("inbox network read error: {e}")))?;
    if out.len() > limit {
        return Err(WorkspaceError::ConstraintViolation(format!(
            "inbox response exceeds {limit} bytes"
        )));
    }
    Ok(out)
}

fn check_http_status(
    status: reqwest::StatusCode,
    body: &[u8],
    action: &str,
) -> Result<(), WorkspaceError> {
    if status.is_success() {
        return Ok(());
    }
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        return Err(WorkspaceError::Sync(
            "Relay rejected Pull Token (401 Unauthorized)".into(),
        ));
    }
    let detail = serde_json::from_slice::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(str::to_string))
        .unwrap_or_else(|| String::from_utf8_lossy(body).trim().to_string());
    let suffix = if detail.is_empty() {
        String::new()
    } else {
        format!(": {detail}")
    };
    Err(WorkspaceError::Sync(format!(
        "Relay {action} failed (HTTP {}){suffix}",
        status.as_u16()
    )))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RelayListResponse {
    items: Vec<RelayEnvelope>,
    #[serde(default)]
    pending_count: usize,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RelayEnvelope {
    id: String,
    #[serde(default)]
    board: Option<String>,
    #[serde(default)]
    placement: Option<String>,
    payload: RelayPayload,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RelayPayload {
    kind: String,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    comment: Option<String>,
    #[serde(default)]
    caption: Option<String>,
    #[serde(default)]
    blob: Option<RelayBlobMeta>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RelayBlobMeta {
    file_name: String,
    mime_type: String,
    size_bytes: usize,
    sha256: String,
}

fn fetch_relay_status_blocking(
    client: &Client,
    base: &Url,
    token: &str,
) -> Result<RelayStatusDto, WorkspaceError> {
    let url = endpoint(base, "/v1/inbox/status")?;
    let resp = client
        .get(url)
        .bearer_auth(token)
        .send()
        .map_err(|e| WorkspaceError::Sync(format!("Cannot reach Inbox Relay: {e}")))?;
    let status = resp.status();
    let bytes = read_bounded_response(resp, 64 * 1024)?;
    check_http_status(status, &bytes, "status")?;
    serde_json::from_slice(&bytes)
        .map_err(|e| WorkspaceError::Sync(format!("Invalid Relay status JSON: {e}")))
}

fn fetch_pending_page_blocking(
    client: &Client,
    base: &Url,
    token: &str,
    limit: usize,
) -> Result<RelayListResponse, WorkspaceError> {
    let url = endpoint(base, &format!("/v1/inbox?limit={limit}"))?;
    let resp = client
        .get(url)
        .bearer_auth(token)
        .send()
        .map_err(|e| WorkspaceError::Sync(format!("Cannot reach Inbox Relay: {e}")))?;
    let status = resp.status();
    let bytes = read_bounded_response(resp, 4 * 1024 * 1024)?;
    check_http_status(status, &bytes, "list")?;
    serde_json::from_slice(&bytes)
        .map_err(|e| WorkspaceError::Sync(format!("Invalid Relay inbox JSON: {e}")))
}

fn download_blob_blocking(
    client: &Client,
    base: &Url,
    token: &str,
    item_id: &str,
    expected: &RelayBlobMeta,
) -> Result<Vec<u8>, WorkspaceError> {
    if !item_id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(WorkspaceError::ConstraintViolation(format!(
            "Unsafe relay item id: {item_id:?}"
        )));
    }
    if expected.size_bytes > MAX_INBOX_BLOB_BYTES {
        return Err(WorkspaceError::ConstraintViolation(format!(
            "Attachment '{}' exceeds 25 MiB limit",
            expected.file_name
        )));
    }
    let url = endpoint(base, &format!("/v1/inbox/{item_id}/blob"))?;
    let resp = client
        .get(url)
        .bearer_auth(token)
        .send()
        .map_err(|e| WorkspaceError::Sync(format!("Failed to download attachment: {e}")))?;
    let status = resp.status();
    let bytes = read_bounded_response(resp, MAX_INBOX_BLOB_BYTES)?;
    check_http_status(status, &bytes, "blob download")?;

    let actual_sha = asset_service::sha256_hex(&bytes);
    if !expected.sha256.is_empty() && !actual_sha.eq_ignore_ascii_case(&expected.sha256) {
        return Err(WorkspaceError::Sync(format!(
            "Attachment SHA-256 mismatch for '{}' (expected {}, got {})",
            expected.file_name, expected.sha256, actual_sha
        )));
    }
    Ok(bytes)
}

fn ack_items_blocking(
    client: &Client,
    base: &Url,
    token: &str,
    ids: &[String],
) -> Result<usize, WorkspaceError> {
    if ids.is_empty() {
        return Ok(0);
    }
    let url = endpoint(base, "/v1/inbox/ack")?;
    let payload = serde_json::to_vec(&serde_json::json!({ "ids": ids }))
        .map_err(|e| WorkspaceError::Database(e.to_string()))?;
    let resp = client
        .post(url)
        .bearer_auth(token)
        .header("Content-Type", "application/json")
        .body(payload)
        .send()
        .map_err(|e| WorkspaceError::Sync(format!("Failed to acknowledge Inbox items: {e}")))?;
    let status = resp.status();
    let bytes = read_bounded_response(resp, 64 * 1024)?;
    check_http_status(status, &bytes, "ack")?;
    let pending = serde_json::from_slice::<serde_json::Value>(&bytes)
        .ok()
        .and_then(|v| v.get("pendingCount").and_then(|n| n.as_u64()))
        .unwrap_or(0) as usize;
    Ok(pending)
}

/// Resolves the target board for an incoming item:
/// 1. Per-item `board` hint (`myspace://board/<id>`, bare UUID, or case-insensitive title).
/// 2. User-configured `default_target_board_id` (if active).
/// 3. Active `"Inbox"` child board under Home (auto-created on demand).
///
/// Returns `(target_board_id, newly_created_under_home_board_id)`.
fn resolve_target_board_blocking(
    ws: &Workspace,
    default_target_id: Option<&str>,
    item_board_hint: Option<&str>,
) -> Result<(String, Option<String>), WorkspaceError> {
    let hint_clean = item_board_hint
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.strip_prefix("myspace://board/").unwrap_or(s).to_string());
    let default_clean = default_target_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let lookup = ws.read_blocking(move |conn| {
        if let Some(hint) = &hint_clean {
            let by_id: Option<String> = conn
                .query_row(
                    "SELECT id FROM boards WHERE id = ?1 AND deleted_at IS NULL",
                    [hint.as_str()],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(found) = by_id {
                return Ok((Some(found), String::new()));
            }
            let by_title: Option<String> = conn
                .query_row(
                    "SELECT id FROM boards WHERE LOWER(title) = LOWER(?1) AND deleted_at IS NULL
                     ORDER BY created_at ASC, id ASC LIMIT 1",
                    [hint.as_str()],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(found) = by_title {
                return Ok((Some(found), String::new()));
            }
        }

        if let Some(def_id) = &default_clean {
            let active: Option<String> = conn
                .query_row(
                    "SELECT id FROM boards WHERE id = ?1 AND deleted_at IS NULL",
                    [def_id.as_str()],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(found) = active {
                return Ok((Some(found), String::new()));
            }
        }

        let home_id: String =
            conn.query_row("SELECT root_board_id FROM workspaces LIMIT 1", [], |r| {
                r.get(0)
            })?;
        let existing_inbox: Option<String> = conn
            .query_row(
                "SELECT id FROM boards
                 WHERE parent_board_id = ?1 AND LOWER(title) = LOWER(?2) AND deleted_at IS NULL
                 ORDER BY created_at ASC, id ASC LIMIT 1",
                params![home_id, DEFAULT_INBOX_BOARD_TITLE],
                |r| r.get(0),
            )
            .optional()?;
        Ok((existing_inbox, home_id))
    })?;

    if let (Some(board_id), _) = lookup {
        return Ok((board_id, None));
    }
    let home_id = lookup.1;
    let created_id = WorkspaceService::create_board(ws, &home_id, DEFAULT_INBOX_BOARD_TITLE)?;
    Ok((created_id, Some(home_id)))
}

#[derive(Default)]
struct LiveRuntimeMetrics {
    pulling: bool,
    last_pulled_count: usize,
    pending_on_relay: Option<usize>,
    relay_telegram_enabled: Option<bool>,
    relay_used_bytes: Option<u64>,
    relay_max_bytes: Option<u64>,
}

/// Configuration for [`RemoteInboxService::start`].
#[derive(Debug, Clone)]
pub struct RemoteInboxConfig {
    /// Start the periodic background polling loop.
    pub run_loop: bool,
    /// Enrich newly pulled `link` cards in the background via `ReqwestMetadataFetcher`.
    pub enrich_links: bool,
    /// Poll interval for the background loop.
    pub poll_interval: Duration,
}

impl Default for RemoteInboxConfig {
    fn default() -> Self {
        Self {
            run_loop: true,
            enrich_links: true,
            poll_interval: POLL_INTERVAL,
        }
    }
}

/// Long-lived Remote Inbox drainer managed by the Tauri app (and integration tests).
pub struct RemoteInboxService {
    ws: Workspace,
    cfg: RemoteInboxConfig,
    events: Arc<dyn InboxEvents>,
    pass_guard: tokio::sync::Mutex<()>,
    live: Mutex<LiveRuntimeMetrics>,
    wake: Notify,
    stopped: AtomicBool,
}

impl RemoteInboxService {
    pub fn start(ws: Workspace, cfg: RemoteInboxConfig, events: Arc<dyn InboxEvents>) -> Arc<Self> {
        let svc = Arc::new(Self {
            ws,
            cfg: cfg.clone(),
            events,
            pass_guard: tokio::sync::Mutex::new(()),
            live: Mutex::new(LiveRuntimeMetrics::default()),
            wake: Notify::new(),
            stopped: AtomicBool::new(false),
        });
        if cfg.run_loop {
            let runner = Arc::downgrade(&svc);
            tokio::spawn(async move {
                // Brief initial delay so startup board rendering comes first.
                tokio::time::sleep(Duration::from_secs(2)).await;
                loop {
                    let Some(active) = runner.upgrade() else {
                        break;
                    };
                    if active.stopped.load(Ordering::Relaxed) {
                        break;
                    }
                    let should_poll = active
                        .state()
                        .await
                        .map(|s| s.enabled && s.has_token && !s.relay_url.is_empty())
                        .unwrap_or(false);
                    if should_poll {
                        let _ = active.pull_once().await;
                    }
                    tokio::select! {
                        _ = active.wake.notified() => {}
                        _ = tokio::time::sleep(active.cfg.poll_interval) => {}
                    }
                }
            });
        }
        svc
    }

    pub fn stop(&self) {
        self.stopped.store(true, Ordering::Relaxed);
        self.wake.notify_waiters();
    }

    /// Reads the current UI state snapshot (never exposing the secret token).
    pub async fn state(&self) -> Result<InboxState, WorkspaceError> {
        let stored = self.ws.read(load_stored_config).await?;
        let paths = self.ws.paths().clone();
        let has_token = paths
            .key_store()
            .load_key(&paths.data_dir, PULL_TOKEN_KEY_ID)?
            .is_some_and(|tok| !tok.trim().is_empty());
        let guard = self
            .live
            .lock()
            .map_err(|_| WorkspaceError::Database("inbox metrics lock poisoned".into()))?;
        Ok(InboxState {
            enabled: stored.enabled,
            relay_url: stored.relay_url,
            has_token,
            target_board_id: stored.target_board_id,
            placement: stored.placement.as_str().to_string(),
            allow_insecure_http: stored.allow_insecure_http,
            pulling: guard.pulling,
            last_pull_at: stored.last_pull_at,
            last_pulled_count: guard.last_pulled_count,
            total_pulled_count: stored.total_pulled_count,
            pending_on_relay: guard.pending_on_relay,
            relay_telegram_enabled: guard.relay_telegram_enabled,
            relay_used_bytes: guard.relay_used_bytes,
            relay_max_bytes: guard.relay_max_bytes,
            last_error: stored.last_error,
        })
    }

    async fn emit_current_state(&self) -> Result<InboxState, WorkspaceError> {
        let st = self.state().await?;
        self.events.state(&st);
        Ok(st)
    }

    /// Validates and persists settings + OS-protected pull token, waking the loop.
    pub async fn save_settings(
        &self,
        input: SaveInboxSettingsInput,
    ) -> Result<InboxState, WorkspaceError> {
        let placement = InboxPlacement::parse(&input.placement)?;
        let cleaned_url = input.relay_url.trim().trim_end_matches('/').to_string();
        if input.enabled || !cleaned_url.is_empty() {
            validate_relay_url(&cleaned_url, input.allow_insecure_http)?;
        }

        // Verify a token will exist if enabling.
        let paths = self.ws.paths().clone();
        let will_have_token = match &input.pull_token {
            Some(tok) => !tok.trim().is_empty(),
            None => paths
                .key_store()
                .load_key(&paths.data_dir, PULL_TOKEN_KEY_ID)?
                .is_some_and(|t| !t.trim().is_empty()),
        };
        if input.enabled && !will_have_token {
            return Err(WorkspaceError::ConstraintViolation(
                "Enter a Pull Token before enabling Remote Inbox".into(),
            ));
        }

        self.ws
            .apply(Mutation::RemoteInbox(InboxWrite::SaveSettings {
                enabled: input.enabled,
                relay_url: cleaned_url,
                pull_token: input.pull_token,
                target_board_id: input.target_board_id,
                placement,
                allow_insecure_http: input.allow_insecure_http,
            }))
            .await?
            .into_unit()?;

        if input.enabled {
            // Run one immediate drain pass so the user gets instant feedback.
            let _ = self.pull_once().await;
        }
        self.wake.notify_one();
        self.emit_current_state().await
    }

    /// Tests connectivity and authentication against `GET /v1/inbox/status`.
    pub async fn test_connection(
        &self,
        input: TestInboxConnectionInput,
    ) -> Result<RelayStatusDto, WorkspaceError> {
        let base = validate_relay_url(&input.relay_url, input.allow_insecure_http)?;
        let paths = self.ws.paths().clone();
        let token = match input
            .pull_token
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(typed) => typed.to_string(),
            None => paths
                .key_store()
                .load_key(&paths.data_dir, PULL_TOKEN_KEY_ID)?
                .map(|z| (*z).clone())
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| {
                    WorkspaceError::ConstraintViolation("Pull Token is required".into())
                })?,
        };

        let status = tokio::task::spawn_blocking(move || {
            let client = build_http_client(Duration::from_secs(15))?;
            fetch_relay_status_blocking(&client, &base, &token)
        })
        .await
        .map_err(|e| WorkspaceError::Database(format!("inbox test task failed: {e}")))??;

        if let Ok(mut guard) = self.live.lock() {
            guard.pending_on_relay = Some(status.pending_count);
            guard.relay_telegram_enabled = Some(status.telegram_enabled);
            guard.relay_used_bytes = Some(status.used_bytes);
            guard.relay_max_bytes = Some(status.max_bytes);
        }
        let _ = self.emit_current_state().await;
        Ok(status)
    }

    /// Executes one immediate drain pass (`pull_inbox_now` command or loop tick).
    pub async fn pull_once(&self) -> Result<InboxPullReport, WorkspaceError> {
        let _guard = self.pass_guard.lock().await;

        let stored = self.ws.read(load_stored_config).await?;
        let base = validate_relay_url(&stored.relay_url, stored.allow_insecure_http)?;
        let paths = self.ws.paths().clone();
        let token = paths
            .key_store()
            .load_key(&paths.data_dir, PULL_TOKEN_KEY_ID)?
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| {
                WorkspaceError::ConstraintViolation("Remote Inbox Pull Token is not set".into())
            })?;

        if let Ok(mut m) = self.live.lock() {
            m.pulling = true;
        }
        let _ = self.emit_current_state().await;

        let ws = self.ws.clone();
        let default_target = stored.target_board_id.clone();
        let default_placement = stored.placement;
        let outcome = tokio::task::spawn_blocking(move || {
            drain_pass_blocking(
                &ws,
                &base,
                &token,
                default_target.as_deref(),
                default_placement,
            )
        })
        .await
        .map_err(|e| WorkspaceError::Database(format!("inbox drain task failed: {e}")))?;

        match outcome {
            Ok(pass) => {
                if let Ok(mut m) = self.live.lock() {
                    m.pulling = false;
                    m.last_pulled_count = pass.pulled_count;
                    m.pending_on_relay = Some(pass.pending_count);
                    if let Some(st) = &pass.relay_status {
                        m.relay_telegram_enabled = Some(st.telegram_enabled);
                        m.relay_used_bytes = Some(st.used_bytes);
                        m.relay_max_bytes = Some(st.max_bytes);
                    }
                }
                let _ = self
                    .ws
                    .apply(Mutation::RemoteInbox(InboxWrite::RecordPass {
                        pulled_at: Some(now_millis()),
                        pulled_delta: pass.pulled_count as u64,
                        error: None,
                    }))
                    .await;

                if !pass.touched_boards.is_empty() {
                    self.events.applied(&pass.touched_boards);
                }

                if self.cfg.enrich_links && !pass.links_to_enrich.is_empty() {
                    let ws_bg = self.ws.clone();
                    let events_bg = self.events.clone();
                    let links = pass.links_to_enrich;
                    tokio::task::spawn_blocking(move || {
                        if let Ok(fetcher) = ReqwestMetadataFetcher::new() {
                            let mut enriched_boards = BTreeSet::new();
                            for (board_id, card_id) in links {
                                if enrich_embed_blocking(&ws_bg, &fetcher, &card_id).is_ok() {
                                    enriched_boards.insert(board_id);
                                }
                            }
                            if !enriched_boards.is_empty() {
                                let list: Vec<String> = enriched_boards.into_iter().collect();
                                events_bg.applied(&list);
                            }
                        }
                    });
                }

                let state = self.emit_current_state().await?;
                Ok(InboxPullReport {
                    pulled_count: pass.pulled_count,
                    pending_count: pass.pending_count,
                    touched_boards: pass.touched_boards,
                    state,
                })
            }
            Err(err) => {
                if let Ok(mut m) = self.live.lock() {
                    m.pulling = false;
                }
                let _ = self
                    .ws
                    .apply(Mutation::RemoteInbox(InboxWrite::RecordPass {
                        pulled_at: None,
                        pulled_delta: 0,
                        error: Some(err.to_string()),
                    }))
                    .await;
                let _ = self.emit_current_state().await;
                Err(err)
            }
        }
    }
}

struct BlockingDrainOutcome {
    pulled_count: usize,
    pending_count: usize,
    touched_boards: Vec<String>,
    links_to_enrich: Vec<(String, String)>,
    relay_status: Option<RelayStatusDto>,
}

const MAX_PAGES_PER_PASS: usize = 10;
const PAGE_LIMIT: usize = 25;

fn drain_pass_blocking(
    ws: &Workspace,
    base: &Url,
    token: &str,
    default_target_board: Option<&str>,
    default_placement: InboxPlacement,
) -> Result<BlockingDrainOutcome, WorkspaceError> {
    let client = build_http_client(Duration::from_secs(45))?;
    let relay_status = fetch_relay_status_blocking(&client, base, token).ok();

    let mut pulled_count = 0usize;
    let mut pending_count = relay_status.as_ref().map(|s| s.pending_count).unwrap_or(0);
    let mut touched_boards = BTreeSet::new();
    let mut links_to_enrich = Vec::new();

    for _ in 0..MAX_PAGES_PER_PASS {
        let page = fetch_pending_page_blocking(&client, base, token, PAGE_LIMIT)?;
        pending_count = page.pending_count;
        if page.items.is_empty() {
            pending_count = 0;
            break;
        }

        let mut ack_ids = Vec::with_capacity(page.items.len());
        let mut first_item_err: Option<WorkspaceError> = None;

        for env in page.items {
            match ingest_single_envelope(
                ws,
                &client,
                base,
                token,
                default_target_board,
                default_placement,
                &env,
            ) {
                Ok(ingested) => {
                    ack_ids.push(env.id);
                    if ingested.newly_created {
                        pulled_count += 1;
                        for b in ingested.boards {
                            touched_boards.insert(b);
                        }
                        if let Some(link) = ingested.link_to_enrich {
                            links_to_enrich.push(link);
                        }
                    }
                }
                Err(err) => {
                    first_item_err = Some(err);
                    break;
                }
            }
        }

        if !ack_ids.is_empty() {
            pending_count = ack_items_blocking(&client, base, token, &ack_ids)?;
        }

        if let Some(err) = first_item_err {
            return Err(err);
        }

        if pending_count == 0 {
            break;
        }
    }

    Ok(BlockingDrainOutcome {
        pulled_count,
        pending_count,
        touched_boards: touched_boards.into_iter().collect(),
        links_to_enrich,
        relay_status,
    })
}

struct IngestedEnvelope {
    newly_created: bool,
    boards: Vec<String>,
    link_to_enrich: Option<(String, String)>,
}

fn ingest_single_envelope(
    ws: &Workspace,
    client: &Client,
    base: &Url,
    token: &str,
    default_target_board: Option<&str>,
    default_placement: InboxPlacement,
    env: &RelayEnvelope,
) -> Result<IngestedEnvelope, WorkspaceError> {
    let idempotency_key = format!("remote-inbox:{}", env.id);
    if WorkspaceService::find_batch(ws, &idempotency_key)?.is_some() {
        return Ok(IngestedEnvelope {
            newly_created: false,
            boards: Vec::new(),
            link_to_enrich: None,
        });
    }

    let placement = match env.placement.as_deref() {
        Some(raw) if !raw.trim().is_empty() => {
            InboxPlacement::parse(raw).unwrap_or(default_placement)
        }
        _ => default_placement,
    };
    let unsorted = placement == InboxPlacement::Unsorted;

    let (board_id, created_under_home) =
        resolve_target_board_blocking(ws, default_target_board, env.board.as_deref())?;
    let card_id = deterministic_inbox_uuid(&env.id);

    let mut link_to_enrich = None;
    let batch_item = match env.payload.kind.as_str() {
        "note" => {
            let text = env
                .payload
                .text
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("(empty note)")
                .to_string();
            BatchItem::Note { id: card_id, text }
        }
        "link" => {
            let source_url = env
                .payload
                .url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    WorkspaceError::ConstraintViolation("Inbox link item lacks URL".into())
                })?;
            let parsed = Url::parse(source_url).map_err(|e| {
                WorkspaceError::ConstraintViolation(format!("Invalid Inbox link URL: {e}"))
            })?;
            if !matches!(parsed.scheme(), "http" | "https") {
                return Err(WorkspaceError::ConstraintViolation(
                    "Inbox link URL must be http(s)".into(),
                ));
            }
            link_to_enrich = Some((board_id.clone(), card_id.clone()));
            BatchItem::Link {
                id: card_id,
                source_url: source_url.to_string(),
                title: env.payload.title.clone().unwrap_or_default(),
                description: env.payload.comment.clone().unwrap_or_default(),
            }
        }
        "image" => {
            let asset = if let Some(blob_meta) = &env.payload.blob {
                let bytes = download_blob_blocking(client, base, token, &env.id, blob_meta)?;
                WorkspaceService::import_image_bytes(ws, &blob_meta.file_name, &bytes)?
            } else if let Some(url) = env.payload.url.as_deref().filter(|s| !s.trim().is_empty()) {
                WorkspaceService::import_image_url(ws, url.trim())?
            } else {
                return Err(WorkspaceError::ConstraintViolation(
                    "Inbox image item has neither blob nor URL".into(),
                ));
            };
            BatchItem::Image {
                id: card_id,
                asset_id: asset.id,
                caption: env.payload.caption.clone().unwrap_or_default(),
            }
        }
        "file" => {
            let blob_meta = env.payload.blob.as_ref().ok_or_else(|| {
                WorkspaceError::ConstraintViolation("Inbox file item lacks blob".into())
            })?;
            let bytes = download_blob_blocking(client, base, token, &env.id, blob_meta)?;
            let (asset, preview_text) = WorkspaceService::import_file_bytes(
                ws,
                &blob_meta.file_name,
                &blob_meta.mime_type,
                &bytes,
            )?;
            BatchItem::File {
                id: card_id,
                asset_id: asset.id,
                file_name: blob_meta.file_name.clone(),
                mime_type: blob_meta.mime_type.clone(),
                preview_text,
                preview_asset_id: None,
            }
        }
        unknown => {
            // Forward-compatibility: preserve unknown future item kinds as a readable note
            // instead of blocking the queue behind a poison pill.
            let fallback = format!(
                "[Inbox item kind '{unknown}']\n{}",
                env.payload
                    .text
                    .as_deref()
                    .or(env.payload.url.as_deref())
                    .or(env.payload.caption.as_deref())
                    .unwrap_or("")
            )
            .trim()
            .to_string();
            BatchItem::Note {
                id: card_id,
                text: fallback,
            }
        }
    };

    WorkspaceService::create_item_batch(
        ws,
        &CreateItemBatchInput {
            idempotency_key,
            board_id: board_id.clone(),
            unsorted,
            items: vec![batch_item],
        },
    )?;

    let mut boards = vec![board_id];
    if let Some(home_id) = created_under_home {
        boards.push(home_id);
    }
    Ok(IngestedEnvelope {
        newly_created: true,
        boards,
        link_to_enrich,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relay_url_requires_https_for_public_hosts_and_allows_local_or_tailscale_http() {
        assert!(validate_relay_url("https://inbox.example.com", false).is_ok());
        assert!(validate_relay_url("http://127.0.0.1:8787", false).is_ok());
        assert!(validate_relay_url("http://localhost:8787/", false).is_ok());
        assert!(validate_relay_url("http://100.101.102.103:8787", false).is_ok());
        assert!(validate_relay_url("http://192.168.1.20:8787", false).is_ok());
        assert!(validate_relay_url("http://inbox.example.com:8787", false).is_err());
        assert!(validate_relay_url("http://inbox.example.com:8787", true).is_ok());
        assert!(validate_relay_url("https://user:pass@inbox.example.com", false).is_err());
        assert!(validate_relay_url("ftp://inbox.example.com", true).is_err());
    }

    #[test]
    fn deterministic_inbox_uuid_is_canonical_and_stable() {
        let a = deterministic_inbox_uuid("item-123");
        let b = deterministic_inbox_uuid("item-123");
        let c = deterministic_inbox_uuid("item-456");
        assert_eq!(a, b);
        assert_ne!(a, c);
        let parsed = uuid::Uuid::parse_str(&a).unwrap();
        assert_eq!(parsed.hyphenated().to_string(), a);
    }
}
