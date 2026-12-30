# Current State — V1

> **This file is the single source of truth for status.** Detailed evidence lives
> in `docs/testing/v1-stabilization-report.md`; backlog lives in `tasks/todo.md`;
> rules and history live in `tasks/lessons.md` and `docs/decisions/`.
>
> Nothing here is a claim without a run behind it. When status changes, the
> evidence in the report is refreshed in the same commit.

## 2026-12-30 update (`v0.3.6`, read this first)

`v0.3.5` is merged into `main` (`a0ad438`, PR `#71`) and tagged `v0.3.5`. Current release **`0.3.6`** (schema **v31**) lives on branch `feat/remote-network-inbox` in `/Users/bro/Projects/MySpace`, delivering the **Remote Network Inbox (`ADR-0014`)**: a zero-Docker, zero-dependency Python 3 stdlib VPS transit queue + Telegram bot bridge (`relay/`), an outbound desktop drainer (`src-tauri/src/inbox/`) storing its `PULL_TOKEN` in macOS Keychain / Windows DPAPI, and the `Remote Inbox (Cloud & Telegram)` UI inside `ConnectAgentDialog` and `TrashDrawer`. Ready to push, merge via PR into `main`, and tag `v0.3.6`.

Verified gates (`0.3.6`, 2026-12-30):
- `python3 relay/test_relay.py` — **4 tests passed** (capability separation, idempotent batch + raw binary upload + immediate blob unlink on `ack`, `507` disk quota cap, Telegram user allowlist & parser)
- `npm run check` (`typecheck` + `lint` + `vitest`) — **124 files, 1248 tests passed** (0 lint errors/warnings)
- `npm run test:e2e` (Playwright, cached Chromium) — **124 passed, 0 failed**
- `cargo test --offline` — **544 passed, 0 failed, 11 ignored** (including live Python VPS relay ↔ Rust workspace round-trip); `cargo fmt --check` and `cargo clippy --all-targets -- -D warnings` clean
- `tauri build` — `myspace.app` `0.3.6` rebuilt, ad-hoc signed, verified with `codesign --verify --deep --strict`, and installed to `/Applications/myspace.app`

Post-P1 capabilities shipped through `0.3.6`:
- **Remote Network Inbox for cloud agents & Telegram (`0.3.6`, ADR-0014)**: ~30 KB Python 3 stdlib + `systemd` VPS relay (`relay/myspace-inbox-relay.py`) with append-only `WRITE_TOKEN`, drain-only `PULL_TOKEN` (stored in macOS Keychain / Windows DPAPI), outbound Telegram `getUpdates` bridge with sender allowlist, hard `MAX_QUEUE_MB` disk cap + immediate purge on `ack`, deterministic card UUIDs + `mutation_receipts` idempotency, configurable target board (`Inbox` auto-created under Home by default) and placement (`canvas` grid or `unsorted` rail).
- **LAN device sync S1–S3** (ADR-0011): change journal, HLC per-register LWW replay, dominance compaction, forward-compatibility deferral (`pending_changes.reason`), mTLS + mDNS discovery, SPAKE2 8-digit pairing (`0.3.1`), **`Waiting for file…` blob-sync placeholders** (`AssetDto.blobAvailable`, `0.3.4`), and **OS-protected mTLS private keys** (`sync::key_store`: macOS Keychain with `kSecAttrSynchronizable = false` and Windows DPAPI, with automatic migration & in-page scrubbing of legacy `local_meta.sync_tls_key_pem`, `0.3.5`).
- **Instant backup listing (`0.3.5`)**: `list_backups` probes `sqlite_schema` in O(1) and reads `content_bytes` from `manifest.json` instead of running `PRAGMA integrity_check` and `stat` walks across all snapshots when opening `Backups…` (full `integrity_check` + `foreign_key_check` remain enforced on snapshot creation and before restore).
- **Device-scoped filesystem shortcut locators** (ADR-0012, migration `0024`).
- **Built-in MCP server, free-space agent layout & Connect Agent UI** (`myspace --mcp`: `list_boards`, `read_board`, `read_card`, `create_board`, `add_items`, `arrange_cards`, `trash_batch`; ADR-0005 amendment, `docs/agents.md`, `placement.rs` with Canvas Group block support, and top-bar `Agents` / menu `Connect agent…` dialog generating ready-to-copy configs from `std::env::current_exe()`, `0.3.4`).
- **Concurrent-edit & gesture reliability (`0.3.4`)**: interrupted group-drag recovery (`pointercancel`, `blur`, `visibilitychange`, Escape), rescue of notes deleted or moved on another device while typing, and non-text `stale_revision` retry + `Conflict copy` note preservation for image captions and link descriptions.
- **Automatic error reports** (`<data dir>/error-reports/` + `Copy report` action on the banner).
- **Card connectors with editable inline labels** (`0027_connectors.sql`, double-click & context-menu label editor with Undo/Redo) and **Canvas Groups** with stored membership (`0028_group_cards.sql`, `0029_card_group_id.sql`, ADR-0013).
- **Group title search & `Cmd/Ctrl+K`** (`0031_search_group_cards.sql`, FTS5 triggers + backfill, header highlight, layout-independent `Cmd/Ctrl+K` shortcut).
- **Cross-board group move, shortcut drop targets & full card/group copy-paste** (`0.3.3`, ADR-0013): atomic move onto target canvas via `board_portal`, live `board_shortcut`, breadcrumb, or board tab; `Cmd/Ctrl+C` / menu `Copy` + `Cmd/Ctrl+V` for notes, images, link cards (`embed`), file cards (`file`), and nested groups with internal connector remapping.
- **Board color & symbol editing** (`set_board_appearance`, `Color & Icon…` popover on portals and live shortcuts with Undo/Redo, complementing image covers).

Next actions and priority order live in `.continue-here.md` and `tasks/todo.md` → «План дальнейших работ — приоритетный порядок (2026-12-23)».

---

## 2026-09-24 update (history)

The stabilization branch is merged into `main`; the status below the next
heading describes 2026-09-13 and is kept for history. P0 and P1 (P1.1–P1.9) were
completed on `claude/awesome-goodall-4tfsko` with every gate green (cargo fmt /
clippy `-D warnings` / test, vitest 451, e2e 57): single-writer `Workspace`,
content-addressed assets + backup 2.0 with restore, card-kind registry, FTS5
search, receipts + Rust plain-text codec, targeted invalidation,
corrupt-document state + startup recovery, virtualised canvas, CI audits.

## Where V1 stands (2026-09-13 history)

The stabilization plan `docs/plans/2026-09-11-v1-stabilization-and-debt-paydown.md`
is complete through Task 18 plus the SECURITY-HARDENING checkpoint, on branch
`codex/v1-stabilization` (61 commits, clean worktree). **Automated gates are
green** at `4292e3a`:

- `npm run check` — 330 tests, 54 files; lint and typecheck clean
- `npm run test:e2e` — 39 passed, and a test now fails on any unexpected
  browser runtime error
- `npm run build` — ok; main chunk 893 kB (gzip 274 kB)
- `npm audit` — 0 vulnerabilities
- `cargo test` — 173 passed, 0 failed; `cargo clippy --all-targets -D warnings`
  and `cargo fmt --check` clean

**Still open: packaged macOS acceptance** (Task 20) and live Mac+Windows LAN sync
verification on the desk; see `tasks/todo.md`.

## Architecture decisions that are settled

- Tauri 2 + React 19 + TypeScript + Vite, React Flow behind `CanvasAdapter`,
  SQLite via `rusqlite`. The frontend generates ids (UUIDv7); IDs stay an input
  to every `create_*` — except `duplicate_board`'s copied descendants, which the
  backend generates inside its one recursive-copy transaction (ADR-0009).
- `documentJson` is authoritative for note text; plain text is derived.
- Every mutation carries an optimistic `revision` and is rejected when stale.
- SQLite is the authority for durable ownership; `assets/` is a managed
  projection. See `docs/decisions/0001-v1-scope.md` and `0002-dependency-audit.md`.
- Folder shortcuts use plain macOS bookmarks (ADR-0006) — security-scoped
  creation fails outside the App Sandbox, which this app does not use.
- A mixed selection moves as one atomic backend command (ADR-0007). Groups
  move as one unit onto the target board's canvas with internal connectors
  relocated (ADR-0013, revision 2026-12-23).
- Favicon identity is the stored bytes (ADR-0008).
- Search excerpts are Unicode-safe: folded positions map back to original
  characters, never byte offsets across strings.
- Pending drafts are flushed before the window closes (timeout, then a dialog
  offering to close without saving).
- The production CSP is derived from what the app loads; `devCsp` is looser for
  the Vite dev loop. Both live in `src-tauri/tauri.conf.json`.
- `App.tsx` is composition and command orchestration; each controller owns one
  state machine under `src/app/`, `src/canvas/`, `src/navigation/`,
  `src/search/`, `src/state/`.
- `workspace_repository` is a re-export facade over aggregate modules under
  `src-tauri/src/repositories/`.
- Board shortcuts (`board_shortcut` card kind, todo.md №17, ADR-0010): an alias
  that points at a board without owning it — identity (title/color/symbol/cover)
  is read live via a LEFT JOIN on the target board, never copied, and a
  gone/trashed target projects as a broken shortcut (`target: null`) instead of
  failing the read. Trashing a board cascades to every shortcut into its subtree
  under the same batch id; not indexed by search.
- Canvas groups (`group` card kind, ADR-0013): stored membership via nullable
  `cards.group_id` (no FK, dormant while group is away/trashed/unsorted); z-band
  below all other cards; moving/copying a group expands transitive members and
  nested subgroups and keeps/remaps internal connectors.

## What is open

Correctness debt, manual acceptance items, and wishlist are prioritized in
`tasks/todo.md` → «План дальнейших работ — приоритетный порядок (2026-12-23)».
