# ADR-0014: Remote Network Inbox (HTTP Queue & Telegram Bridge)

- **Status:** Accepted
- **Date:** 2026-12-30
- **Amends / Extends:** `docs/decisions/0005-provider-agnostic-agent-surface.md`, `docs/decisions/0011-device-sync-readiness.md`

## Context

`ADR-0005` (and its 2026-10-20 amendment) shipped a built-in stdio MCP server (`myspace --mcp`) inside the desktop binary. That covers every local agent running on the same Mac or Windows PC as MySpace (Claude Desktop, Claude Code, Codex, Cursor, Windsurf, VS Code).

Two high-frequency capture paths cannot spawn a local stdio process on the user's computer:

1. **Remote server agents and cloud workflows** — e.g., an autonomous assistant (`Hermes`) running 24/7 on a small Linux VPS, ChatGPT Actions, or server cron/research scripts running while the user's laptop is asleep, offline, or behind home/mobile NAT.
2. **Mobile & cross-device quick capture via Telegram** — forwarding links, notes, screenshots, or documents from a phone or another machine into a private Telegram bot so they land in MySpace the next time the desktop app is online.

Constraints from the user and existing architecture:

- **No heavy server footprint / no mandatory Docker**: the user's VPS has limited free disk space; a multi-hundred-MB Docker image or Node/Rust build toolchain on the VPS is unacceptable. The relay must be a **transient transit buffer**, not a permanent cloud replica of the workspace.
- **No inbound ports on the user's Mac/PC**: desktop MySpace must only make outbound pull requests.
- **Write-only blast radius for cloud credentials**: a token given to a cloud agent or prompt must never grant read or delete access to queued items or existing MySpace boards.
- **Single-writer & LAN sync invariants (`ADR-0011`)**: pulled items must commit through the same `Workspace` writer funnel and `mutation_receipts` idempotency guard so changes journal cleanly to paired LAN devices without schema divergence or duplicates.

## Decision

### 1. Topology: Transient VPS Relay + Outbound Desktop Drainer

Introduce a minimal, self-hosted **Inbox Relay** (`relay/myspace-inbox-relay.py`) and an in-app **Remote Inbox Drainer** (`src-tauri/src/inbox/`):

```text
Hermes / Cloud Agent / curl          Telegram Bot API (phone / forward)
           │                                        │
           │ POST /v1/inbox (WRITE_TOKEN)           │ getUpdates + getFile (outbound)
           ▼                                        ▼
    ┌────────────────────────────────────────────────────────┐
    │   MySpace Inbox Relay (Python 3 stdlib + SQLite, VPS)  │
    │   - Zero third-party packages, no Docker (~30 KB code) │
    │   - Hard disk cap (MAX_QUEUE_MB=100, MAX_ITEM_MB=20)   │
    │   - Immediate row + blob deletion on POST /ack         │
    └───────────────────────────┬────────────────────────────┘
                                │
                                │ GET /v1/inbox, GET /v1/inbox/:id/blob,
                                │ POST /v1/inbox/ack  (PULL_TOKEN)
                                ▼
    ┌────────────────────────────────────────────────────────┐
    │   MySpace Desktop (macOS / Windows)                    │
    │   - PULL_TOKEN stored in OS Keychain / Windows DPAPI   │
    │   - Commits via Workspace writer funnel + Placer       │
    │   - Replicates to paired devices via ADR-0011 LAN sync │
    └────────────────────────────────────────────────────────┘
```

### 2. Capability-Separated Authentication

The relay enforces two distinct bearer tokens (compared in constant time via `hmac.compare_digest`):

- **`WRITE_TOKEN` (ingest-only)**: permits `POST /v1/inbox` (JSON batch of notes/links/base64-or-URL attachments) and `POST /v1/inbox/upload` (raw binary attachment upload via headers/query metadata). Cannot list, read, download, or acknowledge queued items.
- **`PULL_TOKEN` (drain-only)**: permits `GET /v1/inbox/status`, `GET /v1/inbox?limit=N`, `GET /v1/inbox/<item_id>/blob`, and `POST /v1/inbox/ack`. Stored on the desktop exclusively in `WorkspacePaths::key_store()` (**macOS Keychain** / **Windows DPAPI** under account `"remote-inbox-pull-token"`), never in `workspace.sqlite3` or `backups/`.

When `TELEGRAM_BOT_TOKEN` is configured on the relay, `TELEGRAM_ALLOWED_USER_IDS` (comma-separated numeric Telegram user IDs) is **mandatory**: messages from any unlisted sender ID are dropped without queuing or downloading files.

### 3. Wire Protocol (`/v1/inbox`)

All responses are UTF-8 JSON (except `GET /v1/inbox/<id>/blob`, which streams raw bytes with `Content-Type` and `X-Sha256`).

1. **Enqueue JSON (`POST /v1/inbox`, `Authorization: Bearer <WRITE_TOKEN>`)**:
   Accepts either a single item shorthand (`{ "kind": "link", "url": "..." }`, `{ "text": "..." }`) or a batch envelope:
   ```json
   {
     "source": "hermes",
     "idempotencyKey": "hermes-run-42",
     "board": "Research",
     "placement": "canvas",
     "items": [
       { "kind": "note", "text": "Key takeaways..." },
       { "kind": "link", "url": "https://example.com", "title": "Example", "comment": "Read section 3" },
       { "kind": "image", "fileName": "chart.png", "mimeType": "image/png", "dataBase64": "..." }
     ]
   }
   ```
   Returns `201 Created` (or `200 OK` on `idempotencyKey` replay) with `{ "queued": [...], "deduplicated": bool }`.

2. **Enqueue Raw Binary (`POST /v1/inbox/upload`, `Authorization: Bearer <WRITE_TOKEN>`)**:
   Streams raw file/image bytes (up to `MAX_ITEM_MB`, default `20 MiB`) with metadata in query parameters (`?kind=image|file&fileName=report.pdf&caption=...&board=...&placement=...&idempotencyKey=...`) so shell scripts and agents (`curl --data-binary @report.pdf`) never have to base64-encode large files in memory.

3. **Lease / List Pending (`GET /v1/inbox?limit=25`, `Authorization: Bearer <PULL_TOKEN>`)**:
   Returns `{ "items": [InboxEnvelope, ...], "pendingCount": N }` in FIFO order (`created_at ASC, id ASC`). Each envelope has:
   - `id`: canonical relay item ID;
   - `source`: `"api"` | `"telegram"` | caller-provided label;
   - `createdAt`: Unix ms;
   - `board`: optional target board hint (`myspace://board/<uuid>`, bare UUID, or board title);
   - `placement`: optional `"canvas"` | `"unsorted"`;
   - `payload`: `{ "kind": "note" | "link" | "image" | "file", ... }` plus `blob: { "sizeBytes": ..., "sha256": "...", "mimeType": "...", "fileName": "..." }` when binary bytes are stored on the relay.

4. **Download Blob (`GET /v1/inbox/<id>/blob`, `Authorization: Bearer <PULL_TOKEN>`)**:
   Streams the attachment bytes. MySpace verifies the SHA-256 hash of downloaded bytes against `blob.sha256` before staging into `assets/`.

5. **Acknowledge & Purge (`POST /v1/inbox/ack`, `Authorization: Bearer <PULL_TOKEN>`)**:
   Body `{ "ids": ["<id>", ...] }`. Immediately deletes the SQLite queue rows and unlinks their blob files on the VPS. Idempotent for already-acked IDs.

6. **Health & Queue Metrics (`GET /v1/inbox/status`, `Authorization: Bearer <PULL_TOKEN>`)**:
   Returns `{ "ok": true, "pendingCount": N, "usedBytes": B, "maxBytes": M, "telegramEnabled": bool }`, used by MySpace's `"Test connection"` / status indicator.

### 4. Bounded Disk Usage on the VPS

- **Zero Docker / Zero `pip`**: `relay/myspace-inbox-relay.py` uses only Python 3.9+ standard library modules (`http.server`, `sqlite3`, `urllib.request`, `hmac`, `hashlib`, `base64`, `os`, `threading`). Code size is ~30 KB; RSS is ~20 MB.
- **Immediate deletion on `ack`**: acknowledged items occupy 0 bytes on disk.
- **Hard quota (`MAX_QUEUE_MB`, default `100` MiB; `MAX_ITEM_MB`, default `20` MiB; `RETENTION_DAYS`, default `14` days)**: before accepting a new item, the relay purges uncollected items older than `RETENTION_DAYS` and checks total blob + payload bytes against `MAX_QUEUE_MB`, returning `507 Insufficient Storage` rather than exhausting VPS disk space.

### 5. Desktop Ingestion, Target Board Resolution & Idempotency

- **Local Settings (`local_meta`, unsynced)**:
  - `inbox_enabled`: `"1"` or `"0"` (default `"0"`).
  - `inbox_relay_url`: base URL of the relay. Public internet hosts require `https://`; plain `http://` is permitted only for loopback (`127.0.0.0/8`, `::1`, `localhost`), CGNAT/Tailscale (`100.64.0.0/10`), and RFC 1918 LAN addresses unless explicitly opted in.
  - `inbox_target_board_id`: `""` (default: dedicated `"Inbox"` child board under Home, resolved case-insensitively or auto-created on first incoming item) or a specific active `board_id`.
  - `inbox_placement`: `"canvas"` (default: non-overlapping grid via `Placer::for_board`) or `"unsorted"` (lands in the target board's right-hand `Unsorted` rail).
- **Per-item Board & Placement Override**:
  - If an item carries `board`, MySpace resolves `myspace://board/<id>`, an active `board_id`, or a case-insensitive active board `title`. If that board does not exist or was trashed, MySpace falls back to the configured default target board so incoming data is never dropped.
  - If an item carries `placement` (`"canvas"` | `"unsorted"`), it overrides `inbox_placement` for that item.
- **Idempotency & Multi-Device Safety**:
  - Every relay item `id` commits under `mutation_receipts.idempotency_key = "remote-inbox:<id>"` and uses a deterministic card UUID derived from `SHA-256("myspace-remote-inbox-card:" || id)`.
  - `POST /v1/inbox/ack` is sent **only after** the SQLite write transaction (and any staged asset file) has durably committed.
  - If `ack` fails due to transient network drop, the next poll sees `find_batch_receipt("remote-inbox:<id>") == Some(...)`, skips re-downloading and re-inserting, and immediately re-sends `ack`.
  - If two paired devices ever drain the same relay item before `ack`, deterministic card UUIDs + content-addressed `sha256` assets merge cleanly without duplication under `ADR-0011` LWW replay.
- **Post-Ingest UX**:
  - Emits `sync-applied` with touched board IDs so an open board or `Unsorted` counter refreshes within milliseconds.
  - Spawns non-blocking link metadata enrichment (`ReqwestMetadataFetcher`) for newly ingested `link` cards so titles, OG previews, and favicons are ready even before the user opens the `Inbox` board.

## Consequences

- **Positive**: Cloud agents (`Hermes`, ChatGPT Actions, scripts) and Telegram mobile forwarding work while the user's Mac/PC is powered off, with ~30 KB server footprint, zero Docker bloat, OS Keychain/DPAPI credential protection, and zero SQLite schema migrations (`v31` preserved).
- **Trade-offs**: The relay is intentionally write-blind to workspace state — remote cloud agents can *push* notes, links, images, and files into boards, while full bidirectional board reading remains scoped to local `myspace --mcp` (`ADR-0005`).
