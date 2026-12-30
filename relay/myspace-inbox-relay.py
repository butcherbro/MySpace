#!/usr/bin/env python3
"""MySpace Remote Inbox Relay (ADR-0014).

Zero-dependency transit queue for cloud/server agents (Hermes, ChatGPT Actions,
scripts) and Telegram mobile forwarding. Uses only the Python 3.9+ standard
library (sqlite3, http.server, urllib.request, hmac, hashlib) — no Docker, no
pip packages, ~20 MB RSS.

Items and attachment blobs are deleted from disk immediately when a MySpace
desktop client acknowledges receipt (`POST /v1/inbox/ack`). Hard quotas
(`MAX_QUEUE_MB`, `MAX_ITEM_MB`, `RETENTION_DAYS`) guarantee bounded disk use.
"""

from __future__ import annotations

import argparse
import base64
import binascii
import hashlib
import hmac
import json
import mimetypes
import os
import re
import secrets
import signal
import sqlite3
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid
from http import HTTPStatus
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any

URL_RE = re.compile(r"https?://[^\s<>\"']+", re.IGNORECASE)
IMAGE_MIMES = {"image/png", "image/jpeg", "image/jpg", "image/gif", "image/webp"}
CHUNK_BYTES = 64 * 1024


def now_ms() -> int:
    return int(time.time() * 1000)


def sniff_image_mime(head: bytes) -> str | None:
    if head.startswith(b"\x89PNG\r\n\x1a\n"):
        return "image/png"
    if head.startswith(b"\xff\xd8\xff"):
        return "image/jpeg"
    if head.startswith((b"GIF87a", b"GIF89a")):
        return "image/gif"
    if len(head) >= 12 and head[:4] == b"RIFF" and head[8:12] == b"WEBP":
        return "image/webp"
    return None


def clean_filename(name: str | None, fallback: str = "attachment.bin") -> str:
    if not name:
        return fallback
    base = os.path.basename(name.strip().replace("\\", "/"))
    base = re.sub(r"[\x00-\x1f\x7f]+", "", base)
    return (base[:120] or fallback)


def parse_text_into_payloads(text: str) -> list[dict[str, Any]]:
    """Classifies free-form text (e.g. from Telegram) into link or note payloads."""
    stripped = text.strip()
    if not stripped:
        return []
    tokens = stripped.split()
    if tokens and all(URL_RE.fullmatch(tok) for tok in tokens):
        return [{"kind": "link", "url": tok, "title": "", "comment": ""} for tok in tokens]

    urls = URL_RE.findall(stripped)
    if len(urls) == 1:
        url = urls[0].rstrip(".,;)")
        if URL_RE.fullmatch(url):
            remainder = stripped.replace(url, "", 1).strip()
            if len(remainder) <= 1000 and "\n\n" not in remainder:
                return [{"kind": "link", "url": url, "title": "", "comment": remainder}]

    return [{"kind": "note", "text": stripped}]


class QuotaExceededError(Exception):
    pass


class ValidationError(Exception):
    pass


class RelayConfig:
    def __init__(
        self,
        *,
        host: str,
        port: int,
        data_dir: Path,
        write_token: str,
        pull_token: str,
        max_queue_bytes: int,
        max_item_bytes: int,
        retention_ms: int,
        telegram_bot_token: str = "",
        telegram_allowed_users: set[int] | None = None,
        telegram_quiet: bool = False,
        telegram_api_base: str = "https://api.telegram.org",
    ) -> None:
        if len(write_token) < 16 or len(pull_token) < 16:
            raise ValueError("WRITE_TOKEN and PULL_TOKEN must each be at least 16 characters")
        if hmac.compare_digest(write_token, pull_token):
            raise ValueError("WRITE_TOKEN and PULL_TOKEN must be distinct tokens")
        if telegram_bot_token and not telegram_allowed_users:
            raise ValueError(
                "TELEGRAM_ALLOWED_USER_IDS is required when TELEGRAM_BOT_TOKEN is set"
            )
        self.host = host
        self.port = port
        self.data_dir = data_dir
        self.write_token = write_token
        self.pull_token = pull_token
        self.max_queue_bytes = max_queue_bytes
        self.max_item_bytes = max_item_bytes
        self.retention_ms = retention_ms
        self.telegram_bot_token = telegram_bot_token
        self.telegram_allowed_users = telegram_allowed_users or set()
        self.telegram_quiet = telegram_quiet
        self.telegram_api_base = telegram_api_base.rstrip("/")


class InboxStore:
    """Thread-safe SQLite + blob directory store with immediate purge on ack."""

    def __init__(self, config: RelayConfig) -> None:
        self.config = config
        self.data_dir = config.data_dir
        self.blobs_dir = self.data_dir / "blobs"
        self.data_dir.mkdir(parents=True, exist_ok=True)
        self.blobs_dir.mkdir(parents=True, exist_ok=True)
        self._lock = threading.Lock()
        self._conn = sqlite3.connect(
            str(self.data_dir / "inbox.sqlite3"),
            check_same_thread=False,
            isolation_level=None,
        )
        self._conn.row_factory = sqlite3.Row
        self._init_db()

    def _init_db(self) -> None:
        with self._lock:
            self._conn.executescript(
                """
                PRAGMA journal_mode = WAL;
                PRAGMA synchronous = NORMAL;
                PRAGMA foreign_keys = ON;

                CREATE TABLE IF NOT EXISTS inbox_items (
                    seq INTEGER PRIMARY KEY AUTOINCREMENT,
                    id TEXT NOT NULL UNIQUE,
                    idempotency_key TEXT,
                    source TEXT NOT NULL,
                    board_hint TEXT,
                    placement_hint TEXT,
                    payload_json TEXT NOT NULL,
                    blob_file TEXT,
                    blob_sha256 TEXT,
                    blob_mime TEXT,
                    blob_name TEXT,
                    size_bytes INTEGER NOT NULL DEFAULT 0,
                    created_at INTEGER NOT NULL
                );

                CREATE INDEX IF NOT EXISTS idx_inbox_idempotency
                    ON inbox_items(idempotency_key)
                    WHERE idempotency_key IS NOT NULL;

                CREATE TABLE IF NOT EXISTS relay_meta (
                    key TEXT PRIMARY KEY,
                    value TEXT NOT NULL
                );
                """
            )

    def close(self) -> None:
        with self._lock:
            self._conn.close()

    def _purge_expired_locked(self, cutoff_ms: int) -> None:
        rows = self._conn.execute(
            "SELECT id, blob_file FROM inbox_items WHERE created_at < ?",
            (cutoff_ms,),
        ).fetchall()
        if not rows:
            return
        self._conn.execute("DELETE FROM inbox_items WHERE created_at < ?", (cutoff_ms,))
        for row in rows:
            self._unlink_blob(row["blob_file"])

    def _unlink_blob(self, blob_file: str | None) -> None:
        if not blob_file:
            return
        safe_name = os.path.basename(blob_file)
        if safe_name != blob_file:
            return
        try:
            (self.blobs_dir / safe_name).unlink(missing_ok=True)
        except OSError:
            pass

    def _used_bytes_locked(self) -> int:
        row = self._conn.execute(
            "SELECT COALESCE(SUM(size_bytes), 0) AS total FROM inbox_items"
        ).fetchone()
        return int(row["total"]) if row else 0

    def status(self) -> dict[str, Any]:
        with self._lock:
            self._purge_expired_locked(now_ms() - self.config.retention_ms)
            count_row = self._conn.execute("SELECT COUNT(*) AS c FROM inbox_items").fetchone()
            used = self._used_bytes_locked()
        return {
            "ok": True,
            "pendingCount": int(count_row["c"]) if count_row else 0,
            "usedBytes": used,
            "maxBytes": self.config.max_queue_bytes,
            "telegramEnabled": bool(self.config.telegram_bot_token),
        }

    def get_meta(self, key: str) -> str | None:
        with self._lock:
            row = self._conn.execute(
                "SELECT value FROM relay_meta WHERE key = ?", (key,)
            ).fetchone()
            return str(row["value"]) if row else None

    def set_meta(self, key: str, value: str) -> None:
        with self._lock:
            self._conn.execute(
                """
                INSERT INTO relay_meta(key, value) VALUES (?, ?)
                ON CONFLICT(key) DO UPDATE SET value = excluded.value
                """,
                (key, value),
            )

    def stage_bytes(self, data: bytes) -> tuple[str, str, int]:
        if len(data) > self.config.max_item_bytes:
            raise ValidationError(
                f"attachment exceeds MAX_ITEM_MB ({self.config.max_item_bytes} bytes)"
            )
        sha = hashlib.sha256(data).hexdigest()
        blob_name = f"{uuid.uuid4().hex}.blob"
        fd, tmp_path = tempfile.mkstemp(prefix=".tmp-", dir=str(self.blobs_dir))
        try:
            with os.fdopen(fd, "wb") as f:
                f.write(data)
            os.replace(tmp_path, self.blobs_dir / blob_name)
        except Exception:
            try:
                os.unlink(tmp_path)
            except OSError:
                pass
            raise
        return blob_name, sha, len(data)

    def enqueue_batch(
        self,
        *,
        source: str,
        idempotency_key: str | None,
        board: str | None,
        placement: str | None,
        prepared_items: list[dict[str, Any]],
    ) -> tuple[list[str], bool]:
        """Atomically inserts prepared items; cleans up staged blobs on failure or dedup."""
        if not prepared_items:
            raise ValidationError("no items to enqueue")
        if placement is not None and placement not in ("canvas", "unsorted"):
            raise ValidationError("placement must be 'canvas' or 'unsorted'")

        created = now_ms()
        batch_bytes = sum(int(item["size_bytes"]) for item in prepared_items)
        staged_files = [item.get("blob_file") for item in prepared_items if item.get("blob_file")]

        with self._lock:
            try:
                self._purge_expired_locked(created - self.config.retention_ms)
                if idempotency_key:
                    existing = self._conn.execute(
                        "SELECT id FROM inbox_items WHERE idempotency_key = ? ORDER BY seq ASC",
                        (idempotency_key,),
                    ).fetchall()
                    if existing:
                        for bf in staged_files:
                            self._unlink_blob(bf)
                        return [str(r["id"]) for r in existing], True

                used = self._used_bytes_locked()
                if used + batch_bytes > self.config.max_queue_bytes:
                    raise QuotaExceededError(
                        f"inbox queue full ({used + batch_bytes} > {self.config.max_queue_bytes} bytes)"
                    )

                ids: list[str] = []
                self._conn.execute("BEGIN IMMEDIATE")
                try:
                    for item in prepared_items:
                        item_id = str(uuid.uuid4())
                        self._conn.execute(
                            """
                            INSERT INTO inbox_items (
                                id, idempotency_key, source, board_hint, placement_hint,
                                payload_json, blob_file, blob_sha256, blob_mime, blob_name,
                                size_bytes, created_at
                            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                            """,
                            (
                                item_id,
                                idempotency_key,
                                source[:64] or "api",
                                board,
                                placement,
                                json.dumps(item["payload"], ensure_ascii=False),
                                item.get("blob_file"),
                                item.get("blob_sha256"),
                                item.get("blob_mime"),
                                item.get("blob_name"),
                                int(item["size_bytes"]),
                                created,
                            ),
                        )
                        ids.append(item_id)
                    self._conn.execute("COMMIT")
                except Exception:
                    self._conn.execute("ROLLBACK")
                    raise
                return ids, False
            except Exception:
                for bf in staged_files:
                    self._unlink_blob(bf)
                raise

    def list_pending(self, limit: int = 25) -> dict[str, Any]:
        bounded = max(1, min(100, limit))
        with self._lock:
            self._purge_expired_locked(now_ms() - self.config.retention_ms)
            total_row = self._conn.execute("SELECT COUNT(*) AS c FROM inbox_items").fetchone()
            rows = self._conn.execute(
                """
                SELECT id, source, board_hint, placement_hint, payload_json,
                       blob_file, blob_sha256, blob_mime, blob_name, size_bytes, created_at
                FROM inbox_items
                ORDER BY seq ASC
                LIMIT ?
                """,
                (bounded,),
            ).fetchall()

        items: list[dict[str, Any]] = []
        for row in rows:
            payload = json.loads(row["payload_json"])
            if row["blob_file"]:
                blob_path = self.blobs_dir / os.path.basename(row["blob_file"])
                actual_size = blob_path.stat().st_size if blob_path.is_file() else 0
                payload["blob"] = {
                    "fileName": row["blob_name"] or "attachment.bin",
                    "mimeType": row["blob_mime"] or "application/octet-stream",
                    "sizeBytes": actual_size,
                    "sha256": row["blob_sha256"] or "",
                }
            items.append(
                {
                    "id": row["id"],
                    "source": row["source"],
                    "createdAt": row["created_at"],
                    "board": row["board_hint"],
                    "placement": row["placement_hint"],
                    "payload": payload,
                }
            )
        return {
            "items": items,
            "pendingCount": int(total_row["c"]) if total_row else len(items),
        }

    def resolve_blob(self, item_id: str) -> tuple[Path, str, str] | None:
        with self._lock:
            row = self._conn.execute(
                "SELECT blob_file, blob_mime, blob_sha256 FROM inbox_items WHERE id = ?",
                (item_id,),
            ).fetchone()
        if not row or not row["blob_file"]:
            return None
        path = self.blobs_dir / os.path.basename(row["blob_file"])
        if not path.is_file():
            return None
        return (
            path,
            row["blob_mime"] or "application/octet-stream",
            row["blob_sha256"] or "",
        )

    def ack(self, ids: list[str]) -> dict[str, Any]:
        clean_ids = [str(i) for i in ids if isinstance(i, str) and i]
        acked = 0
        with self._lock:
            if clean_ids:
                placeholders = ",".join("?" for _ in clean_ids)
                rows = self._conn.execute(
                    f"SELECT id, blob_file FROM inbox_items WHERE id IN ({placeholders})",
                    clean_ids,
                ).fetchall()
                if rows:
                    self._conn.execute(
                        f"DELETE FROM inbox_items WHERE id IN ({placeholders})",
                        clean_ids,
                    )
                    acked = len(rows)
                    for row in rows:
                        self._unlink_blob(row["blob_file"])
            rem = self._conn.execute("SELECT COUNT(*) AS c FROM inbox_items").fetchone()
        return {
            "acked": acked,
            "pendingCount": int(rem["c"]) if rem else 0,
        }


def prepare_json_item(store: InboxStore, raw: dict[str, Any]) -> list[dict[str, Any]]:
    if not isinstance(raw, dict):
        raise ValidationError("each item must be an object")

    kind = raw.get("kind")
    if kind is None:
        if "url" in raw or "sourceUrl" in raw:
            kind = "link"
        elif "text" in raw:
            text_val = str(raw.get("text") or "")
            inferred = parse_text_into_payloads(text_val)
            if not inferred:
                raise ValidationError("text must not be empty")
            out = []
            for p in inferred:
                out.extend(prepare_json_item(store, p))
            return out
        else:
            raise ValidationError("missing 'kind' (expected note, link, image, or file)")

    if kind == "note":
        text = str(raw.get("text") or "").strip()
        if not text:
            raise ValidationError("note requires non-empty 'text'")
        encoded = text.encode("utf-8")
        if len(encoded) > store.config.max_item_bytes:
            raise ValidationError("note text exceeds MAX_ITEM_MB")
        return [{"payload": {"kind": "note", "text": text}, "size_bytes": len(encoded)}]

    if kind == "link":
        url = str(raw.get("url") or raw.get("sourceUrl") or "").strip()
        parsed = urllib.parse.urlparse(url)
        if parsed.scheme.lower() not in ("http", "https") or not parsed.netloc:
            raise ValidationError("link requires a valid http(s) 'url'")
        title = str(raw.get("title") or "").strip()
        comment = str(raw.get("comment") or raw.get("description") or "").strip()
        payload = {"kind": "link", "url": url, "title": title, "comment": comment}
        return [{"payload": payload, "size_bytes": len(json.dumps(payload).encode("utf-8"))}]

    if kind in ("image", "file"):
        b64 = raw.get("dataBase64")
        remote_url = str(raw.get("url") or "").strip()
        caption = str(raw.get("caption") or raw.get("comment") or "").strip()
        file_name = clean_filename(
            raw.get("fileName"),
            "image.png" if kind == "image" else "attachment.bin",
        )
        mime_type = str(raw.get("mimeType") or "").strip().lower()

        if b64 is not None:
            try:
                raw_bytes = base64.b64decode(str(b64), validate=True)
            except (binascii.Error, ValueError) as exc:
                raise ValidationError(f"invalid dataBase64: {exc}") from exc
            if not raw_bytes:
                raise ValidationError("attachment bytes must not be empty")
            sniffed = sniff_image_mime(raw_bytes[:32])
            if kind == "image":
                if not sniffed:
                    raise ValidationError("image dataBase64 must be PNG, JPEG, GIF, or WebP")
                mime_type = sniffed
            elif not mime_type:
                mime_type = (
                    sniffed
                    or mimetypes.guess_type(file_name)[0]
                    or "application/octet-stream"
                )
            blob_file, sha, size = store.stage_bytes(raw_bytes)
            return [
                {
                    "payload": {"kind": kind, "caption": caption},
                    "blob_file": blob_file,
                    "blob_sha256": sha,
                    "blob_mime": mime_type,
                    "blob_name": file_name,
                    "size_bytes": size,
                }
            ]

        if kind == "image" and remote_url:
            parsed = urllib.parse.urlparse(remote_url)
            if parsed.scheme.lower() not in ("http", "https") or not parsed.netloc:
                raise ValidationError("image url must be http(s)")
            payload = {"kind": "image", "url": remote_url, "caption": caption}
            return [{"payload": payload, "size_bytes": len(json.dumps(payload).encode("utf-8"))}]

        raise ValidationError(f"{kind} requires 'dataBase64' (or 'url' for public images)")

    raise ValidationError(f"unsupported item kind: {kind!r}")


class RelayHTTPServer(ThreadingHTTPServer):
    daemon_threads = True
    allow_reuse_address = True

    def __init__(self, server_address: tuple[str, int], store: InboxStore) -> None:
        super().__init__(server_address, RelayRequestHandler)
        self.store = store


class RelayRequestHandler(BaseHTTPRequestHandler):
    server: RelayHTTPServer

    def log_message(self, fmt: str, *args: Any) -> None:
        sys.stderr.write(f"[myspace-inbox] {self.address_string()} - {fmt % args}\n")

    def _send_json(self, status: int, body: dict[str, Any]) -> None:
        raw = json.dumps(body, ensure_ascii=False).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json; charset=utf-8")
        self.send_header("Content-Length", str(len(raw)))
        self.send_header("Cache-Control", "no-store")
        self.end_headers()
        self.wfile.write(raw)

    def _bearer_token(self) -> str:
        auth = self.headers.get("Authorization") or ""
        if auth.lower().startswith("bearer "):
            return auth[7:].strip()
        return ""

    def _require_token(self, expected: str) -> bool:
        got = self._bearer_token()
        if not got or not hmac.compare_digest(got, expected):
            self._send_json(HTTPStatus.UNAUTHORIZED, {"error": "unauthorized"})
            return False
        return True

    def _read_bounded_body(self, max_bytes: int) -> bytes | None:
        raw_len = self.headers.get("Content-Length")
        if raw_len is None:
            self._send_json(HTTPStatus.LENGTH_REQUIRED, {"error": "Content-Length required"})
            return None
        try:
            length = int(raw_len)
        except ValueError:
            self._send_json(HTTPStatus.BAD_REQUEST, {"error": "invalid Content-Length"})
            return None
        if length < 0 or length > max_bytes:
            self._send_json(
                HTTPStatus.REQUEST_ENTITY_TOO_LARGE,
                {"error": f"payload exceeds limit ({max_bytes} bytes)"},
            )
            return None
        chunks: list[bytes] = []
        remaining = length
        while remaining > 0:
            chunk = self.rfile.read(min(CHUNK_BYTES, remaining))
            if not chunk:
                break
            chunks.append(chunk)
            remaining -= len(chunk)
        return b"".join(chunks)

    def do_GET(self) -> None:
        parsed = urllib.parse.urlparse(self.path)
        path = parsed.path.rstrip("/") or "/"
        cfg = self.server.store.config

        if path == "/healthz":
            self._send_json(HTTPStatus.OK, {"ok": True})
            return

        if path == "/v1/openapi.json":
            self._send_json(HTTPStatus.OK, openapi_spec())
            return

        if path == "/v1/inbox/status":
            if not self._require_token(cfg.pull_token):
                return
            self._send_json(HTTPStatus.OK, self.server.store.status())
            return

        if path == "/v1/inbox":
            if not self._require_token(cfg.pull_token):
                return
            qs = urllib.parse.parse_qs(parsed.query)
            try:
                limit = int(qs.get("limit", ["25"])[0])
            except ValueError:
                limit = 25
            self._send_json(HTTPStatus.OK, self.server.store.list_pending(limit))
            return

        blob_match = re.fullmatch(r"/v1/inbox/([A-Za-z0-9_-]+)/blob", path)
        if blob_match:
            if not self._require_token(cfg.pull_token):
                return
            resolved = self.server.store.resolve_blob(blob_match.group(1))
            if not resolved:
                self._send_json(HTTPStatus.NOT_FOUND, {"error": "blob not found"})
                return
            blob_path, mime_type, sha256 = resolved
            size = blob_path.stat().st_size
            self.send_response(HTTPStatus.OK)
            self.send_header("Content-Type", mime_type)
            self.send_header("Content-Length", str(size))
            self.send_header("X-Sha256", sha256)
            self.send_header("Cache-Control", "no-store")
            self.end_headers()
            with blob_path.open("rb") as f:
                while True:
                    buf = f.read(CHUNK_BYTES)
                    if not buf:
                        break
                    self.wfile.write(buf)
            return

        self._send_json(HTTPStatus.NOT_FOUND, {"error": "not found"})

    def do_POST(self) -> None:
        parsed = urllib.parse.urlparse(self.path)
        path = parsed.path.rstrip("/") or "/"
        cfg = self.server.store.config

        if path == "/v1/inbox":
            if not self._require_token(cfg.write_token):
                return
            # Base64 overhead is ~4/3; cap JSON request body accordingly.
            max_json = int(cfg.max_item_bytes * 1.45) + 65536
            body = self._read_bounded_body(max_json)
            if body is None:
                return
            try:
                doc = json.loads(body.decode("utf-8"))
            except Exception as exc:
                self._send_json(HTTPStatus.BAD_REQUEST, {"error": f"invalid JSON: {exc}"})
                return
            if not isinstance(doc, dict):
                self._send_json(HTTPStatus.BAD_REQUEST, {"error": "JSON body must be an object"})
                return

            source = str(doc.get("source") or "api").strip() or "api"
            idem = doc.get("idempotencyKey")
            idempotency_key = str(idem).strip() if isinstance(idem, str) and idem.strip() else None
            board = str(doc["board"]).strip() if isinstance(doc.get("board"), str) and doc["board"].strip() else None
            placement = (
                str(doc["placement"]).strip()
                if isinstance(doc.get("placement"), str) and doc["placement"].strip()
                else None
            )

            raw_items = doc.get("items")
            if raw_items is None:
                raw_items = [doc]
            if not isinstance(raw_items, list) or not raw_items or len(raw_items) > 100:
                self._send_json(
                    HTTPStatus.BAD_REQUEST,
                    {"error": "'items' must be a non-empty array of at most 100 items"},
                )
                return

            prepared: list[dict[str, Any]] = []
            try:
                for raw_item in raw_items:
                    prepared.extend(prepare_json_item(self.server.store, raw_item))
                ids, deduped = self.server.store.enqueue_batch(
                    source=source,
                    idempotency_key=idempotency_key,
                    board=board,
                    placement=placement,
                    prepared_items=prepared,
                )
            except ValidationError as exc:
                for p in prepared:
                    self.server.store._unlink_blob(p.get("blob_file"))
                self._send_json(HTTPStatus.BAD_REQUEST, {"error": str(exc)})
                return
            except QuotaExceededError as exc:
                for p in prepared:
                    self.server.store._unlink_blob(p.get("blob_file"))
                self._send_json(HTTPStatus.INSUFFICIENT_STORAGE, {"error": str(exc)})
                return

            self._send_json(
                HTTPStatus.OK if deduped else HTTPStatus.CREATED,
                {"queued": ids, "deduplicated": deduped},
            )
            return

        if path == "/v1/inbox/upload":
            if not self._require_token(cfg.write_token):
                return
            raw_bytes = self._read_bounded_body(cfg.max_item_bytes)
            if raw_bytes is None:
                return
            if not raw_bytes:
                self._send_json(HTTPStatus.BAD_REQUEST, {"error": "empty upload body"})
                return
            qs = urllib.parse.parse_qs(parsed.query)
            first_q = lambda k, default="": qs.get(k, [default])[0].strip()
            sniffed = sniff_image_mime(raw_bytes[:32])
            kind = first_q("kind") or ("image" if sniffed else "file")
            if kind not in ("image", "file"):
                self._send_json(HTTPStatus.BAD_REQUEST, {"error": "kind must be 'image' or 'file'"})
                return
            if kind == "image" and not sniffed:
                self._send_json(
                    HTTPStatus.BAD_REQUEST,
                    {"error": "uploaded image must be PNG, JPEG, GIF, or WebP"},
                )
                return
            file_name = clean_filename(
                first_q("fileName") or None,
                "image.png" if kind == "image" else "attachment.bin",
            )
            mime_type = (
                sniffed
                if kind == "image"
                else (
                    (self.headers.get("Content-Type") or "").split(";")[0].strip().lower()
                    or mimetypes.guess_type(file_name)[0]
                    or "application/octet-stream"
                )
            )
            caption = first_q("caption")
            source = first_q("source", "api") or "api"
            idem = first_q("idempotencyKey") or None
            board = first_q("board") or None
            placement = first_q("placement") or None
            try:
                blob_file, sha, size = self.server.store.stage_bytes(raw_bytes)
                ids, deduped = self.server.store.enqueue_batch(
                    source=source,
                    idempotency_key=idem,
                    board=board,
                    placement=placement,
                    prepared_items=[
                        {
                            "payload": {"kind": kind, "caption": caption},
                            "blob_file": blob_file,
                            "blob_sha256": sha,
                            "blob_mime": mime_type,
                            "blob_name": file_name,
                            "size_bytes": size,
                        }
                    ],
                )
            except ValidationError as exc:
                self._send_json(HTTPStatus.BAD_REQUEST, {"error": str(exc)})
                return
            except QuotaExceededError as exc:
                self._send_json(HTTPStatus.INSUFFICIENT_STORAGE, {"error": str(exc)})
                return
            self._send_json(
                HTTPStatus.OK if deduped else HTTPStatus.CREATED,
                {"queued": ids, "deduplicated": deduped},
            )
            return

        if path == "/v1/inbox/ack":
            if not self._require_token(cfg.pull_token):
                return
            body = self._read_bounded_body(256 * 1024)
            if body is None:
                return
            try:
                doc = json.loads(body.decode("utf-8"))
                ids = doc.get("ids") if isinstance(doc, dict) else None
                if not isinstance(ids, list):
                    raise ValueError("'ids' must be an array")
            except Exception as exc:
                self._send_json(HTTPStatus.BAD_REQUEST, {"error": f"invalid ack body: {exc}"})
                return
            self._send_json(HTTPStatus.OK, self.server.store.ack(ids))
            return

        self._send_json(HTTPStatus.NOT_FOUND, {"error": "not found"})


class TelegramPoller(threading.Thread):
    """Outbound Telegram Bot API long-poller (no public webhook/SSL needed)."""

    def __init__(self, store: InboxStore, stop_event: threading.Event) -> None:
        super().__init__(name="telegram-poller", daemon=True)
        self.store = store
        self.cfg = store.config
        self.stop_event = stop_event

    def _tg_call(self, method: str, payload: dict[str, Any], timeout: int = 35) -> Any:
        url = f"{self.cfg.telegram_api_base}/bot{self.cfg.telegram_bot_token}/{method}"
        data = json.dumps(payload).encode("utf-8")
        req = urllib.request.Request(
            url,
            data=data,
            headers={"Content-Type": "application/json"},
            method="POST",
        )
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            parsed = json.loads(resp.read().decode("utf-8"))
        if not parsed.get("ok"):
            raise RuntimeError(f"Telegram {method} failed: {parsed}")
        return parsed.get("result")

    def _tg_download_file(self, file_id: str) -> tuple[bytes, str]:
        info = self._tg_call("getFile", {"file_id": file_id}, timeout=20)
        file_path = info.get("file_path")
        if not file_path:
            raise RuntimeError("Telegram getFile returned no file_path")
        file_size = int(info.get("file_size") or 0)
        if file_size > self.cfg.max_item_bytes:
            raise ValidationError(f"Telegram file exceeds MAX_ITEM_MB ({file_size} bytes)")
        dl_url = f"{self.cfg.telegram_api_base}/file/bot{self.cfg.telegram_bot_token}/{file_path}"
        with urllib.request.urlopen(dl_url, timeout=60) as resp:
            buf = resp.read(self.cfg.max_item_bytes + 1)
        if len(buf) > self.cfg.max_item_bytes:
            raise ValidationError("Telegram file exceeds MAX_ITEM_MB")
        return buf, os.path.basename(file_path)

    def _reply(self, chat_id: int, text: str) -> None:
        try:
            self._tg_call(
                "sendMessage",
                {"chat_id": chat_id, "text": text, "disable_web_page_preview": True},
                timeout=15,
            )
        except Exception as exc:
            sys.stderr.write(f"[myspace-inbox] Telegram sendMessage error: {exc}\n")

    def process_update(self, update: dict[str, Any]) -> None:
        update_id = int(update["update_id"])
        msg = update.get("message") or update.get("edited_message")
        if not isinstance(msg, dict):
            return
        sender = msg.get("from") or {}
        user_id = sender.get("id")
        chat = msg.get("chat") or {}
        chat_id = chat.get("id")
        if not isinstance(user_id, int) or user_id not in self.cfg.telegram_allowed_users:
            sys.stderr.write(
                f"[myspace-inbox] Ignoring Telegram message from unauthorized user_id={user_id}\n"
            )
            return

        text = str(msg.get("text") or "").strip()
        caption = str(msg.get("caption") or "").strip()

        if text in ("/start", "/status"):
            st = self.store.status()
            used_mb = st["usedBytes"] / (1024 * 1024)
            max_mb = st["maxBytes"] / (1024 * 1024)
            if isinstance(chat_id, int):
                self._reply(
                    chat_id,
                    f"MySpace Inbox Relay active.\nQueued: {st['pendingCount']} item(s) "
                    f"({used_mb:.1f} / {max_mb:.0f} MB).",
                )
            return

        prepared: list[dict[str, Any]] = []
        try:
            photos = msg.get("photo")
            doc = msg.get("document")
            if isinstance(photos, list) and photos:
                best = photos[-1]
                raw_bytes, tg_name = self._tg_download_file(str(best["file_id"]))
                mime = sniff_image_mime(raw_bytes[:32]) or "image/jpeg"
                blob_file, sha, size = self.store.stage_bytes(raw_bytes)
                prepared.append(
                    {
                        "payload": {"kind": "image", "caption": caption},
                        "blob_file": blob_file,
                        "blob_sha256": sha,
                        "blob_mime": mime,
                        "blob_name": clean_filename(tg_name, "telegram-photo.jpg"),
                        "size_bytes": size,
                    }
                )
            elif isinstance(doc, dict) and doc.get("file_id"):
                raw_bytes, tg_name = self._tg_download_file(str(doc["file_id"]))
                orig_name = clean_filename(doc.get("file_name") or tg_name, "document.bin")
                sniffed = sniff_image_mime(raw_bytes[:32])
                if sniffed:
                    blob_file, sha, size = self.store.stage_bytes(raw_bytes)
                    prepared.append(
                        {
                            "payload": {"kind": "image", "caption": caption},
                            "blob_file": blob_file,
                            "blob_sha256": sha,
                            "blob_mime": sniffed,
                            "blob_name": orig_name,
                            "size_bytes": size,
                        }
                    )
                else:
                    mime = (
                        str(doc.get("mime_type") or "").strip().lower()
                        or mimetypes.guess_type(orig_name)[0]
                        or "application/octet-stream"
                    )
                    blob_file, sha, size = self.store.stage_bytes(raw_bytes)
                    prepared.append(
                        {
                            "payload": {"kind": "file", "caption": caption},
                            "blob_file": blob_file,
                            "blob_sha256": sha,
                            "blob_mime": mime,
                            "blob_name": orig_name,
                            "size_bytes": size,
                        }
                    )
                    if caption:
                        for p in parse_text_into_payloads(caption):
                            prepared.extend(prepare_json_item(self.store, p))
            elif text:
                for p in parse_text_into_payloads(text):
                    prepared.extend(prepare_json_item(self.store, p))

            if not prepared:
                return

            ids, _ = self.store.enqueue_batch(
                source="telegram",
                idempotency_key=f"tg-update-{update_id}",
                board=None,
                placement=None,
                prepared_items=prepared,
            )
            if isinstance(chat_id, int) and not self.cfg.telegram_quiet:
                self._reply(chat_id, f"Saved to MySpace Inbox ({len(ids)}).")
        except (ValidationError, QuotaExceededError) as exc:
            for p in prepared:
                self.store._unlink_blob(p.get("blob_file"))
            if isinstance(chat_id, int):
                self._reply(chat_id, f"Could not queue in MySpace Inbox: {exc}")

    def run(self) -> None:
        offset_str = self.store.get_meta("telegram_offset")
        offset = int(offset_str) if offset_str and offset_str.isdigit() else 0
        sys.stderr.write("[myspace-inbox] Telegram long-polling active\n")
        backoff = 2.0
        while not self.stop_event.is_set():
            try:
                updates = self._tg_call(
                    "getUpdates",
                    {
                        "offset": offset,
                        "timeout": 25,
                        "allowed_updates": ["message"],
                    },
                    timeout=35,
                )
                backoff = 2.0
                if isinstance(updates, list):
                    for upd in updates:
                        if not isinstance(upd, dict) or "update_id" not in upd:
                            continue
                        self.process_update(upd)
                        offset = int(upd["update_id"]) + 1
                        self.store.set_meta("telegram_offset", str(offset))
            except Exception as exc:
                if self.stop_event.is_set():
                    break
                sys.stderr.write(f"[myspace-inbox] Telegram poll error: {exc}\n")
                self.stop_event.wait(backoff)
                backoff = min(60.0, backoff * 1.8)


def openapi_spec() -> dict[str, Any]:
    return {
        "openapi": "3.1.0",
        "info": {"title": "MySpace Remote Inbox Relay", "version": "1.0.0"},
        "components": {
            "securitySchemes": {
                "writeBearer": {"type": "http", "scheme": "bearer"},
            }
        },
        "paths": {
            "/v1/inbox": {
                "post": {
                    "operationId": "enqueueMySpaceInbox",
                    "summary": "Send notes, links, or attachments to the user's MySpace Inbox.",
                    "security": [{"writeBearer": []}],
                    "requestBody": {
                        "required": True,
                        "content": {
                            "application/json": {
                                "schema": {
                                    "type": "object",
                                    "properties": {
                                        "source": {"type": "string"},
                                        "idempotencyKey": {"type": "string"},
                                        "board": {"type": "string"},
                                        "placement": {
                                            "type": "string",
                                            "enum": ["canvas", "unsorted"],
                                        },
                                        "items": {
                                            "type": "array",
                                            "items": {
                                                "type": "object",
                                                "properties": {
                                                    "kind": {
                                                        "type": "string",
                                                        "enum": ["note", "link", "image", "file"],
                                                    },
                                                    "text": {"type": "string"},
                                                    "url": {"type": "string"},
                                                    "title": {"type": "string"},
                                                    "comment": {"type": "string"},
                                                    "caption": {"type": "string"},
                                                    "fileName": {"type": "string"},
                                                    "mimeType": {"type": "string"},
                                                    "dataBase64": {"type": "string"},
                                                },
                                            },
                                        },
                                    },
                                }
                            }
                        },
                    },
                    "responses": {"201": {"description": "Queued"}},
                }
            }
        },
    }


def generate_env_template() -> str:
    write_tok = secrets.token_urlsafe(32)
    pull_tok = secrets.token_urlsafe(32)
    return (
        "# MySpace Remote Inbox Relay configuration (/etc/myspace-inbox.env)\n"
        "MYSPACE_INBOX_HOST=127.0.0.1\n"
        "MYSPACE_INBOX_PORT=8787\n"
        "MYSPACE_INBOX_DATA_DIR=/var/lib/myspace-inbox\n"
        "MYSPACE_INBOX_MAX_QUEUE_MB=100\n"
        "MYSPACE_INBOX_MAX_ITEM_MB=20\n"
        "MYSPACE_INBOX_RETENTION_DAYS=14\n\n"
        f"# Give WRITE_TOKEN to Hermes / cloud agents / scripts (append-only):\n"
        f"MYSPACE_INBOX_WRITE_TOKEN={write_tok}\n\n"
        f"# Paste PULL_TOKEN into MySpace Desktop -> Inbox… (stored in Keychain/DPAPI):\n"
        f"MYSPACE_INBOX_PULL_TOKEN={pull_tok}\n\n"
        "# Optional Telegram Bot bridge (outbound long-polling, no webhook needed):\n"
        "# TELEGRAM_BOT_TOKEN=123456:ABC-DEF...\n"
        "# TELEGRAM_ALLOWED_USER_IDS=123456789\n"
        "# TELEGRAM_QUIET=0\n"
    )


def config_from_env() -> RelayConfig:
    host = os.environ.get("MYSPACE_INBOX_HOST", "127.0.0.1").strip()
    port = int(os.environ.get("MYSPACE_INBOX_PORT", "8787"))
    data_dir = Path(os.environ.get("MYSPACE_INBOX_DATA_DIR", "./inbox-data")).resolve()
    write_token = os.environ.get("MYSPACE_INBOX_WRITE_TOKEN", "").strip()
    pull_token = os.environ.get("MYSPACE_INBOX_PULL_TOKEN", "").strip()
    max_queue_mb = float(os.environ.get("MYSPACE_INBOX_MAX_QUEUE_MB", "100"))
    max_item_mb = float(os.environ.get("MYSPACE_INBOX_MAX_ITEM_MB", "20"))
    retention_days = float(os.environ.get("MYSPACE_INBOX_RETENTION_DAYS", "14"))
    tg_token = os.environ.get("TELEGRAM_BOT_TOKEN", "").strip()
    raw_allowed = os.environ.get("TELEGRAM_ALLOWED_USER_IDS", "").strip()
    allowed_ids = {
        int(part.strip())
        for part in raw_allowed.split(",")
        if part.strip().lstrip("-").isdigit()
    }
    tg_quiet = os.environ.get("TELEGRAM_QUIET", "0").strip() in ("1", "true", "yes")
    tg_api_base = os.environ.get("TELEGRAM_API_BASE", "https://api.telegram.org").strip()
    return RelayConfig(
        host=host,
        port=port,
        data_dir=data_dir,
        write_token=write_token,
        pull_token=pull_token,
        max_queue_bytes=int(max_queue_mb * 1024 * 1024),
        max_item_bytes=int(max_item_mb * 1024 * 1024),
        retention_ms=int(retention_days * 86400 * 1000),
        telegram_bot_token=tg_token,
        telegram_allowed_users=allowed_ids,
        telegram_quiet=tg_quiet,
        telegram_api_base=tg_api_base,
    )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="MySpace Remote Inbox Relay")
    parser.add_argument(
        "--generate-env",
        action="store_true",
        help="Print a fresh /etc/myspace-inbox.env template with random tokens and exit",
    )
    args = parser.parse_args(argv)
    if args.generate_env:
        sys.stdout.write(generate_env_template())
        return 0

    try:
        cfg = config_from_env()
    except ValueError as exc:
        sys.stderr.write(f"Configuration error: {exc}\n")
        sys.stderr.write("Tip: run with --generate-env to create fresh tokens.\n")
        return 2

    store = InboxStore(cfg)
    stop_event = threading.Event()
    server = RelayHTTPServer((cfg.host, cfg.port), store)

    if cfg.telegram_bot_token:
        poller = TelegramPoller(store, stop_event)
        poller.start()

    def handle_signal(_signum: int, _frame: Any) -> None:
        stop_event.set()
        threading.Thread(target=server.shutdown, daemon=True).start()

    signal.signal(signal.SIGINT, handle_signal)
    signal.signal(signal.SIGTERM, handle_signal)

    actual_host, actual_port = server.server_address[:2]
    sys.stderr.write(
        f"[myspace-inbox] Listening on http://{actual_host}:{actual_port} "
        f"(data={cfg.data_dir}, max_queue={cfg.max_queue_bytes // (1024 * 1024)}MB)\n"
    )
    try:
        server.serve_forever()
    finally:
        stop_event.set()
        server.server_close()
        store.close()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
