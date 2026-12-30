#!/usr/bin/env python3
"""Automated unit & HTTP integration tests for relay/myspace-inbox-relay.py."""

from __future__ import annotations

import base64
import hashlib
import importlib.util
import json
import shutil
import sys
import tempfile
import threading
import unittest
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

RELAY_PATH = Path(__file__).resolve().parent / "myspace-inbox-relay.py"
SPEC = importlib.util.spec_from_file_location("myspace_inbox_relay", RELAY_PATH)
assert SPEC and SPEC.loader
relay = importlib.util.module_from_spec(SPEC)
sys.modules["myspace_inbox_relay"] = relay
SPEC.loader.exec_module(relay)

# Valid 1x1 transparent PNG
ONE_PX_PNG = base64.b64decode(
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNkYAAAAAYAAjCB0C8AAAAASUVORK5CYII="
)

WRITE_TOK = "write-token-0123456789abcdef"
PULL_TOK = "pull-token-fedcba9876543210"


def http_json(
    method: str,
    url: str,
    token: str | None = None,
    body: dict | bytes | None = None,
    content_type: str = "application/json",
) -> tuple[int, dict]:
    headers: dict[str, str] = {}
    if token:
        headers["Authorization"] = f"Bearer {token}"
    raw_data: bytes | None = None
    if isinstance(body, dict):
        raw_data = json.dumps(body).encode("utf-8")
        headers["Content-Type"] = content_type
    elif isinstance(body, bytes):
        raw_data = body
        headers["Content-Type"] = content_type
    req = urllib.request.Request(url, data=raw_data, headers=headers, method=method)
    try:
        with urllib.request.urlopen(req, timeout=10) as resp:
            return resp.status, json.loads(resp.read().decode("utf-8"))
    except urllib.error.HTTPError as err:
        try:
            return err.code, json.loads(err.read().decode("utf-8"))
        finally:
            err.close()


class RelayHttpTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp(prefix="myspace-relay-test-"))
        self.cfg = relay.RelayConfig(
            host="127.0.0.1",
            port=0,
            data_dir=self.tmp,
            write_token=WRITE_TOK,
            pull_token=PULL_TOK,
            max_queue_bytes=4096,
            max_item_bytes=2048,
            retention_ms=86400 * 1000,
        )
        self.store = relay.InboxStore(self.cfg)
        self.httpd = relay.RelayHTTPServer(("127.0.0.1", 0), self.store)
        self.port = self.httpd.server_address[1]
        self.base = f"http://127.0.0.1:{self.port}"
        self.thread = threading.Thread(target=self.httpd.serve_forever, daemon=True)
        self.thread.start()

    def tearDown(self) -> None:
        self.httpd.shutdown()
        self.httpd.server_close()
        self.store.close()
        shutil.rmtree(self.tmp, ignore_errors=True)

    def test_token_capability_separation(self) -> None:
        # WRITE_TOKEN cannot read or ack; PULL_TOKEN cannot enqueue.
        code, _ = http_json("GET", f"{self.base}/v1/inbox", token=WRITE_TOK)
        self.assertEqual(code, 401)
        code, _ = http_json("POST", f"{self.base}/v1/inbox/ack", token=WRITE_TOK, body={"ids": []})
        self.assertEqual(code, 401)
        code, _ = http_json(
            "POST",
            f"{self.base}/v1/inbox",
            token=PULL_TOK,
            body={"kind": "note", "text": "nope"},
        )
        self.assertEqual(code, 401)

    def test_batch_enqueue_dedup_blob_download_and_immediate_ack_cleanup(self) -> None:
        batch = {
            "source": "hermes",
            "idempotencyKey": "batch-1",
            "board": "Research",
            "placement": "unsorted",
            "items": [
                {"kind": "note", "text": "Hello from VPS"},
                {"kind": "link", "url": "https://example.com/a", "comment": "Read me"},
                {
                    "kind": "image",
                    "fileName": "pixel.png",
                    "dataBase64": base64.b64encode(ONE_PX_PNG).decode("ascii"),
                    "caption": "1px",
                },
            ],
        }
        code, res1 = http_json("POST", f"{self.base}/v1/inbox", token=WRITE_TOK, body=batch)
        self.assertEqual(code, 201)
        self.assertFalse(res1["deduplicated"])
        self.assertEqual(len(res1["queued"]), 3)

        # Replay with the same idempotencyKey creates zero duplicates and leaks no staging files.
        code, res2 = http_json("POST", f"{self.base}/v1/inbox", token=WRITE_TOK, body=batch)
        self.assertEqual(code, 200)
        self.assertTrue(res2["deduplicated"])
        self.assertEqual(res2["queued"], res1["queued"])

        # Raw binary file upload endpoint:
        code, up = http_json(
            "POST",
            f"{self.base}/v1/inbox/upload?kind=file&fileName=guide.md&source=hermes",
            token=WRITE_TOK,
            body=b"# Heading\nBody text",
            content_type="text/markdown",
        )
        self.assertEqual(code, 201)
        self.assertEqual(len(list((self.tmp / "blobs").glob("*.blob"))), 2)

        # Pull list:
        code, listed = http_json("GET", f"{self.base}/v1/inbox?limit=10", token=PULL_TOK)
        self.assertEqual(code, 200)
        self.assertEqual(listed["pendingCount"], 4)
        img_item = listed["items"][2]
        self.assertEqual(img_item["board"], "Research")
        self.assertEqual(img_item["placement"], "unsorted")
        self.assertEqual(
            img_item["payload"]["blob"]["sha256"],
            hashlib.sha256(ONE_PX_PNG).hexdigest(),
        )

        # Download image blob and verify bytes + X-Sha256 header:
        req = urllib.request.Request(
            f"{self.base}/v1/inbox/{img_item['id']}/blob",
            headers={"Authorization": f"Bearer {PULL_TOK}"},
        )
        with urllib.request.urlopen(req, timeout=10) as resp:
            raw = resp.read()
            self.assertEqual(raw, ONE_PX_PNG)
            self.assertEqual(resp.headers["X-Sha256"], hashlib.sha256(ONE_PX_PNG).hexdigest())

        # Acknowledge all 4 items -> queue becomes 0 and blob files are deleted immediately!
        all_ids = [it["id"] for it in listed["items"]]
        code, acked = http_json(
            "POST", f"{self.base}/v1/inbox/ack", token=PULL_TOK, body={"ids": all_ids}
        )
        self.assertEqual(code, 200)
        self.assertEqual(acked["acked"], 4)
        self.assertEqual(acked["pendingCount"], 0)
        self.assertEqual(list((self.tmp / "blobs").glob("*.blob")), [])

    def test_hard_queue_quota_returns_507_without_leaking_blobs(self) -> None:
        # max_queue_bytes is 4096, max_item_bytes is 2048: three 1800-byte uploads exceed 4096.
        chunk = b"x" * 1800
        for i in range(2):
            code, _ = http_json(
                "POST",
                f"{self.base}/v1/inbox/upload?kind=file&fileName=f{i}.txt",
                token=WRITE_TOK,
                body=chunk,
                content_type="text/plain",
            )
            self.assertEqual(code, 201)

        code, err = http_json(
            "POST",
            f"{self.base}/v1/inbox/upload?kind=file&fileName=f2.txt",
            token=WRITE_TOK,
            body=chunk,
            content_type="text/plain",
        )
        self.assertEqual(code, 507)
        self.assertIn("queue full", err["error"])
        self.assertEqual(len(list((self.tmp / "blobs").glob("*.blob"))), 2)

    def test_telegram_poller_enforces_user_allowlist_and_parses_messages(self) -> None:
        replies: list[dict] = []

        class FakeTgHandler(BaseHTTPRequestHandler):
            def log_message(self, fmt, *args):
                pass

            def do_POST(self):
                length = int(self.headers.get("Content-Length", "0"))
                payload = json.loads(self.rfile.read(length).decode("utf-8"))
                if self.path.endswith("/sendMessage"):
                    replies.append(payload)
                    out = {"ok": True, "result": {"message_id": 1}}
                elif self.path.endswith("/getFile"):
                    out = {
                        "ok": True,
                        "result": {"file_path": "photos/shot.png", "file_size": len(ONE_PX_PNG)},
                    }
                else:
                    out = {"ok": True, "result": []}
                raw = json.dumps(out).encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

            def do_GET(self):
                self.send_response(200)
                self.send_header("Content-Type", "image/png")
                self.send_header("Content-Length", str(len(ONE_PX_PNG)))
                self.end_headers()
                self.wfile.write(ONE_PX_PNG)

        tg_srv = ThreadingHTTPServer(("127.0.0.1", 0), FakeTgHandler)
        tg_port = tg_srv.server_address[1]
        threading.Thread(target=tg_srv.serve_forever, daemon=True).start()
        try:
            tg_cfg = relay.RelayConfig(
                host="127.0.0.1",
                port=0,
                data_dir=self.tmp / "tg",
                write_token=WRITE_TOK,
                pull_token=PULL_TOK,
                max_queue_bytes=1024 * 1024,
                max_item_bytes=1024 * 1024,
                retention_ms=86400 * 1000,
                telegram_bot_token="123:FAKE",
                telegram_allowed_users={42},
                telegram_api_base=f"http://127.0.0.1:{tg_port}",
            )
            tg_store = relay.InboxStore(tg_cfg)
            poller = relay.TelegramPoller(tg_store, threading.Event())

            # Stranger is ignored:
            poller.process_update(
                {
                    "update_id": 1,
                    "message": {
                        "from": {"id": 999},
                        "chat": {"id": 999},
                        "text": "https://evil.example",
                    },
                }
            )
            self.assertEqual(tg_store.list_pending()["pendingCount"], 0)

            # Allowed user sends URL + comment -> link card with comment:
            poller.process_update(
                {
                    "update_id": 2,
                    "message": {
                        "from": {"id": 42},
                        "chat": {"id": 42},
                        "text": "Check this video https://youtu.be/abc123",
                    },
                }
            )
            # Allowed user sends a photo with caption -> image card:
            poller.process_update(
                {
                    "update_id": 3,
                    "message": {
                        "from": {"id": 42},
                        "chat": {"id": 42},
                        "caption": "Screenshot from phone",
                        "photo": [{"file_id": "small"}, {"file_id": "large"}],
                    },
                }
            )
            pending = tg_store.list_pending()["items"]
            self.assertEqual(len(pending), 2)
            self.assertEqual(pending[0]["payload"]["kind"], "link")
            self.assertEqual(pending[0]["payload"]["url"], "https://youtu.be/abc123")
            self.assertEqual(pending[0]["payload"]["comment"], "Check this video")
            self.assertEqual(pending[1]["payload"]["kind"], "image")
            self.assertEqual(pending[1]["payload"]["caption"], "Screenshot from phone")
            self.assertEqual(len(replies), 2)
            tg_store.close()
        finally:
            tg_srv.shutdown()
            tg_srv.server_close()


if __name__ == "__main__":
    unittest.main()
