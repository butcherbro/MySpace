//! End-to-end integration tests for Remote Network Inbox (`ADR-0014`).
//!
//! Exercises `RemoteInboxService` against an actual HTTP relay server on
//! `127.0.0.1:0` (both an in-process Rust HTTP relay and, when `python3` is
//! present, the live `relay/myspace-inbox-relay.py` VPS server), verifying:
//! - pull token storage in `WorkspacePaths::key_store()` (never in SQLite `local_meta`);
//! - auto-creation of the `"Inbox"` board under Home and per-item board/Unsorted overrides;
//! - ingestion of notes, links, images (SHA-256 verified), and Markdown file cards;
//! - immediate `POST /v1/inbox/ack` purge and crash-before-ack idempotency (`mutation_receipts`).

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;

use myspace_lib::app::{Workspace, WorkspacePaths};
use myspace_lib::domain::asset_service;
use myspace_lib::domain::models::CardDto;
use myspace_lib::inbox::{
    InboxEvents, InboxState, NoInboxEvents, RemoteInboxConfig, RemoteInboxService,
    SaveInboxSettingsInput, TestInboxConnectionInput, PULL_TOKEN_KEY_ID,
};
use myspace_lib::repositories::workspace_repository;
use myspace_lib::sync::key_store::{DeviceKeyStore, MemoryKeyStore};

/// Minimal valid 1x1 PNG.
const ONE_PX_PNG: &[u8] = &[
    0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, b'I', b'H', b'D', b'R',
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0a, b'I', b'D', b'A', b'T', 0x78, 0x9c, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00, 0x00, 0x00, 0x00, b'I', b'E', b'N', b'D', 0xae,
    0x42, 0x60, 0x82,
];

const PULL_TOKEN: &str = "pull-secret-0123456789abcdef";
const WRITE_TOKEN: &str = "write-secret-fedcba9876543210";

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("myspace-inbox-{tag}-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[derive(Default)]
struct RecordingEvents {
    applied: Mutex<Vec<String>>,
}

impl InboxEvents for RecordingEvents {
    fn state(&self, _: &InboxState) {}
    fn applied(&self, boards: &[String]) {
        let mut g = self.applied.lock().unwrap();
        g.extend(boards.iter().cloned());
    }
}

#[derive(Clone)]
struct MockRelayItem {
    envelope: serde_json::Value,
    blob: Option<(String, Vec<u8>)>,
}

struct MockRelayState {
    items: Vec<MockRelayItem>,
    acked_batches: Vec<Vec<String>>,
    fail_ack: bool,
}

async fn start_mock_relay(initial: Vec<MockRelayItem>) -> (String, Arc<Mutex<MockRelayState>>) {
    let state = Arc::new(Mutex::new(MockRelayState {
        items: initial,
        acked_batches: Vec::new(),
        fail_ack: false,
    }));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();
    let shared = state.clone();

    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let st = shared.clone();
            tokio::spawn(async move {
                let svc = service_fn(move |req: Request<hyper::body::Incoming>| {
                    let st = st.clone();
                    async move {
                        let auth = req
                            .headers()
                            .get("authorization")
                            .and_then(|h| h.to_str().ok())
                            .unwrap_or("");
                        if auth != format!("Bearer {PULL_TOKEN}") {
                            return Ok::<_, hyper::Error>(
                                Response::builder()
                                    .status(StatusCode::UNAUTHORIZED)
                                    .body(Full::new(Bytes::from_static(
                                        br#"{"error":"unauthorized"}"#,
                                    )))
                                    .unwrap(),
                            );
                        }
                        let path = req.uri().path().to_string();
                        if req.method() == Method::GET && path == "/v1/inbox/status" {
                            let pending = st.lock().unwrap().items.len();
                            let body = serde_json::to_vec(&serde_json::json!({
                                "ok": true,
                                "pendingCount": pending,
                                "usedBytes": 1024,
                                "maxBytes": 104_857_600,
                                "telegramEnabled": true,
                            }))
                            .unwrap();
                            return Ok(Response::new(Full::new(Bytes::from(body))));
                        }
                        if req.method() == Method::GET && path == "/v1/inbox" {
                            let g = st.lock().unwrap();
                            let items: Vec<serde_json::Value> =
                                g.items.iter().map(|i| i.envelope.clone()).collect();
                            let body = serde_json::to_vec(&serde_json::json!({
                                "items": items,
                                "pendingCount": items.len(),
                            }))
                            .unwrap();
                            return Ok(Response::new(Full::new(Bytes::from(body))));
                        }
                        if req.method() == Method::GET
                            && path.starts_with("/v1/inbox/")
                            && path.ends_with("/blob")
                        {
                            let id = path
                                .trim_start_matches("/v1/inbox/")
                                .trim_end_matches("/blob");
                            let found = {
                                let g = st.lock().unwrap();
                                g.items
                                    .iter()
                                    .find(|i| i.envelope["id"].as_str() == Some(id))
                                    .and_then(|i| i.blob.clone())
                            };
                            return match found {
                                Some((mime, bytes)) => Ok(Response::builder()
                                    .status(StatusCode::OK)
                                    .header("Content-Type", mime)
                                    .body(Full::new(Bytes::from(bytes)))
                                    .unwrap()),
                                None => Ok(Response::builder()
                                    .status(StatusCode::NOT_FOUND)
                                    .body(Full::new(Bytes::from_static(b"{}")))
                                    .unwrap()),
                            };
                        }
                        if req.method() == Method::POST && path == "/v1/inbox/ack" {
                            let raw = req.into_body().collect().await?.to_bytes();
                            let doc: serde_json::Value = serde_json::from_slice(&raw).unwrap();
                            let ids: Vec<String> = doc["ids"]
                                .as_array()
                                .unwrap()
                                .iter()
                                .filter_map(|v| v.as_str().map(str::to_string))
                                .collect();
                            let mut g = st.lock().unwrap();
                            if g.fail_ack {
                                return Ok(Response::builder()
                                    .status(StatusCode::INTERNAL_SERVER_ERROR)
                                    .body(Full::new(Bytes::from_static(
                                        br#"{"error":"simulated ack drop"}"#,
                                    )))
                                    .unwrap());
                            }
                            g.items.retain(|i| {
                                !ids.contains(
                                    &i.envelope["id"].as_str().unwrap_or_default().to_string(),
                                )
                            });
                            let rem = g.items.len();
                            g.acked_batches.push(ids);
                            let body = serde_json::to_vec(&serde_json::json!({
                                "acked": 1,
                                "pendingCount": rem,
                            }))
                            .unwrap();
                            return Ok(Response::new(Full::new(Bytes::from(body))));
                        }
                        Ok(Response::builder()
                            .status(StatusCode::NOT_FOUND)
                            .body(Full::new(Bytes::new()))
                            .unwrap())
                    }
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });

    (format!("http://{addr}"), state)
}

#[tokio::test]
async fn drains_all_card_kinds_keeps_token_in_key_store_and_survives_ack_retry() {
    let dir = temp_dir("drain");
    let key_store = Arc::new(MemoryKeyStore::new());
    let paths = WorkspacePaths::with_key_store(&dir, key_store.clone());
    let ws = Workspace::open(paths.clone()).unwrap();

    let home_id: String = ws
        .read(|c| Ok(c.query_row("SELECT root_board_id FROM workspaces", [], |r| r.get(0))?))
        .await
        .unwrap();

    let png_sha = asset_service::sha256_hex(ONE_PX_PNG);
    let md_bytes = b"# Research Summary\n\nCaptured from VPS.".to_vec();
    let md_sha = asset_service::sha256_hex(&md_bytes);

    let items = vec![
        MockRelayItem {
            envelope: serde_json::json!({
                "id": "item-note-1",
                "source": "hermes",
                "payload": { "kind": "note", "text": "Idea while laptop was off" }
            }),
            blob: None,
        },
        MockRelayItem {
            envelope: serde_json::json!({
                "id": "item-link-1",
                "source": "telegram",
                "payload": {
                    "kind": "link",
                    "url": "https://example.com/article",
                    "title": "Example Article",
                    "comment": "Check section 2"
                }
            }),
            blob: None,
        },
        MockRelayItem {
            envelope: serde_json::json!({
                "id": "item-img-1",
                "source": "telegram",
                "payload": {
                    "kind": "image",
                    "caption": "Phone screenshot",
                    "blob": {
                        "fileName": "shot.png",
                        "mimeType": "image/png",
                        "sizeBytes": ONE_PX_PNG.len(),
                        "sha256": png_sha,
                    }
                }
            }),
            blob: Some(("image/png".into(), ONE_PX_PNG.to_vec())),
        },
        MockRelayItem {
            envelope: serde_json::json!({
                "id": "item-file-1",
                "source": "hermes",
                "payload": {
                    "kind": "file",
                    "blob": {
                        "fileName": "summary.md",
                        "mimeType": "text/markdown",
                        "sizeBytes": md_bytes.len(),
                        "sha256": md_sha,
                    }
                }
            }),
            blob: Some(("text/markdown".into(), md_bytes)),
        },
        MockRelayItem {
            envelope: serde_json::json!({
                "id": "item-home-unsorted",
                "source": "hermes",
                "board": "Home",
                "placement": "unsorted",
                "payload": { "kind": "note", "text": "Triage me in Home Unsorted" }
            }),
            blob: None,
        },
    ];

    let (relay_url, relay_state) = start_mock_relay(items).await;
    // Simulate a transient network failure on the first `ack` after SQLite commit!
    relay_state.lock().unwrap().fail_ack = true;

    let events = Arc::new(RecordingEvents::default());
    let svc = RemoteInboxService::start(
        ws.clone(),
        RemoteInboxConfig {
            run_loop: false,
            enrich_links: false,
            poll_interval: Duration::from_secs(60),
        },
        events.clone(),
    );

    // Test connection works before saving:
    let status = svc
        .test_connection(TestInboxConnectionInput {
            relay_url: relay_url.clone(),
            pull_token: Some(PULL_TOKEN.into()),
            allow_insecure_http: false,
        })
        .await
        .unwrap();
    assert_eq!(status.pending_count, 5);
    assert!(status.telegram_enabled);

    // Save settings (with `enabled: false` first so we control `pull_once` explicitly).
    let saved = svc
        .save_settings(SaveInboxSettingsInput {
            enabled: false,
            relay_url: relay_url.clone(),
            pull_token: Some(PULL_TOKEN.into()),
            target_board_id: None,
            placement: "canvas".into(),
            allow_insecure_http: false,
        })
        .await
        .unwrap();
    assert!(saved.has_token);

    // Verify PULL_TOKEN is in OS key_store and NEVER in SQLite `local_meta`!
    assert_eq!(
        key_store
            .load_key(&paths.data_dir, PULL_TOKEN_KEY_ID)
            .unwrap()
            .unwrap()
            .as_str(),
        PULL_TOKEN
    );
    let leaked_in_sqlite: i64 = ws
        .read(|c| {
            Ok(c.query_row(
                "SELECT COUNT(*) FROM local_meta WHERE value LIKE '%pull-secret%'",
                [],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(leaked_in_sqlite, 0, "pull token must never touch SQLite");

    // Pass 1: all 5 items commit to SQLite, then `ack` fails with HTTP 500.
    let first_attempt = svc.pull_once().await;
    assert!(first_attempt.is_err());

    // Pass 2: `ack` recovers; `mutation_receipts` deduplicates all 5 items so ZERO duplicates
    // are inserted and all 5 are acknowledged and cleared from the relay!
    relay_state.lock().unwrap().fail_ack = false;
    let second_report = svc.pull_once().await.unwrap();
    assert_eq!(second_report.pulled_count, 0, "already committed on pass 1");
    assert_eq!(second_report.pending_count, 0);
    assert!(relay_state.lock().unwrap().items.is_empty());

    // Verify auto-created "Inbox" board under Home holds the 4 canvas cards:
    let boards = ws.read(workspace_repository::list_boards).await.unwrap();
    let inbox_board = boards
        .iter()
        .find(|b| b.title == "Inbox" && b.parent_board_id.as_deref() == Some(home_id.as_str()))
        .expect("Inbox board auto-created under Home");

    let inbox_snap = ws
        .read({
            let id = inbox_board.id.clone();
            move |c| workspace_repository::load_board_snapshot(c, &id)
        })
        .await
        .unwrap();
    assert_eq!(inbox_snap.cards.len(), 4);
    let mut by_kind: HashMap<&str, &CardDto> = HashMap::new();
    for card in &inbox_snap.cards {
        let k = match card {
            CardDto::Note(_) => "note",
            CardDto::Embed(_) => "embed",
            CardDto::Image(_) => "image",
            CardDto::File(_) => "file",
            _ => "other",
        };
        by_kind.insert(k, card);
    }
    assert!(
        matches!(by_kind.get("note"), Some(CardDto::Note(n)) if n.plain_text.contains("Idea while laptop was off"))
    );
    assert!(
        matches!(by_kind.get("embed"), Some(CardDto::Embed(e)) if e.source_url == "https://example.com/article" && e.description_plain_text.contains("Check section 2"))
    );
    assert!(
        matches!(by_kind.get("image"), Some(CardDto::Image(i)) if i.caption_plain_text.contains("Phone screenshot"))
    );
    assert!(
        matches!(by_kind.get("file"), Some(CardDto::File(f)) if f.asset.file_name == "summary.md" && f.preview_text.contains("Research Summary"))
    );

    // And the 5th item with `board: "Home", placement: "unsorted"` landed in Home's Unsorted rail!
    let home_snap = ws
        .read({
            let id = home_id.clone();
            move |c| workspace_repository::load_board_snapshot(c, &id)
        })
        .await
        .unwrap();
    assert_eq!(home_snap.unsorted_cards.len(), 1);
    assert!(matches!(
        &home_snap.unsorted_cards[0],
        CardDto::Note(n) if n.plain_text.contains("Triage me in Home Unsorted")
    ));

    svc.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

struct PythonRelayProcess {
    child: Child,
    data_dir: PathBuf,
}

impl Drop for PythonRelayProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.data_dir);
    }
}

#[tokio::test]
async fn live_python_vps_relay_and_rust_drainer_round_trip_and_purge_blobs() {
    let has_python3 = Command::new("python3")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !has_python3 {
        return;
    }

    // Reserve a free localhost port, release it, and start `relay/myspace-inbox-relay.py`.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let relay_script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("relay")
        .join("myspace-inbox-relay.py");
    let relay_data = temp_dir("py-relay");

    let child = Command::new("python3")
        .arg(&relay_script)
        .env("MYSPACE_INBOX_HOST", "127.0.0.1")
        .env("MYSPACE_INBOX_PORT", port.to_string())
        .env("MYSPACE_INBOX_DATA_DIR", &relay_data)
        .env("MYSPACE_INBOX_WRITE_TOKEN", WRITE_TOKEN)
        .env("MYSPACE_INBOX_PULL_TOKEN", PULL_TOKEN)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _proc_guard = PythonRelayProcess {
        child,
        data_dir: relay_data.clone(),
    };

    let base_url = format!("http://127.0.0.1:{port}");
    // Wait up to 5s for `/healthz` to come up.
    let ready = tokio::task::spawn_blocking({
        let url = format!("{base_url}/healthz");
        move || {
            let client = reqwest::blocking::Client::new();
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                if let Ok(r) = client.get(&url).send() {
                    if r.status().is_success() {
                        return true;
                    }
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            false
        }
    })
    .await
    .unwrap();
    assert!(ready, "python3 relay did not start within 5s");

    // Push a note + link + raw binary PNG image using WRITE_TOKEN (simulating Hermes on VPS).
    tokio::task::spawn_blocking({
        let base = base_url.clone();
        move || {
            let client = reqwest::blocking::Client::new();
            let r1 = client
                .post(format!("{base}/v1/inbox"))
                .bearer_auth(WRITE_TOKEN)
                .header("Content-Type", "application/json")
                .body(
                    serde_json::to_vec(&serde_json::json!({
                        "source": "hermes",
                        "items": [
                            { "kind": "note", "text": "From live Python relay" },
                            { "kind": "link", "url": "https://www.youtube.com/watch?v=dQw4w9WgXcQ" }
                        ]
                    }))
                    .unwrap(),
                )
                .send()
                .unwrap();
            assert_eq!(r1.status().as_u16(), 201);

            let r2 = client
                .post(format!(
                    "{base}/v1/inbox/upload?kind=image&fileName=live.png&caption=Live+PNG"
                ))
                .bearer_auth(WRITE_TOKEN)
                .body(ONE_PX_PNG.to_vec())
                .send()
                .unwrap();
            assert_eq!(r2.status().as_u16(), 201);
        }
    })
    .await
    .unwrap();

    // Confirm blob exists on VPS disk before MySpace pulls:
    let blobs_before = std::fs::read_dir(relay_data.join("blobs")).unwrap().count();
    assert_eq!(blobs_before, 1);

    // Drain into a fresh MySpace workspace:
    let ws_dir = temp_dir("py-ws");
    let ws = Workspace::open(WorkspacePaths::new(&ws_dir)).unwrap();
    let svc = RemoteInboxService::start(
        ws.clone(),
        RemoteInboxConfig {
            run_loop: false,
            enrich_links: false,
            poll_interval: Duration::from_secs(60),
        },
        Arc::new(NoInboxEvents),
    );
    let state = svc
        .save_settings(SaveInboxSettingsInput {
            enabled: true,
            relay_url: base_url,
            pull_token: Some(PULL_TOKEN.into()),
            target_board_id: None,
            placement: "canvas".into(),
            allow_insecure_http: false,
        })
        .await
        .unwrap();
    assert_eq!(state.total_pulled_count, 3);
    assert_eq!(state.pending_on_relay, Some(0));

    // Confirm the VPS relay immediately deleted the blob file after `ack`!
    let blobs_after = std::fs::read_dir(relay_data.join("blobs")).unwrap().count();
    assert_eq!(
        blobs_after, 0,
        "VPS blob must be unlinked immediately on ack"
    );

    svc.stop();
    let _ = std::fs::remove_dir_all(&ws_dir);
}
