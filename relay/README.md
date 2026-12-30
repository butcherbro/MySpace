# MySpace Remote Inbox Relay (`ADR-0014`)

Zero-dependency transit queue for sending **notes, links, images, and files** into MySpace from:
- **Server & cloud agents** (`Hermes` on your VPS, ChatGPT Actions, cron/research scripts) while your Mac or Windows PC is asleep or offline;
- **Telegram** (forward any message, link, screenshot, or document from your phone to your private bot).

## Footprint on a Linux VPS

- **No Docker, no `pip`, no Node/Rust build**: single Python 3.9+ stdlib file (`myspace-inbox-relay.py`, ~25 KB) + `systemd` unit.
- **RAM**: ~18–25 MB RSS.
- **Disk**: **~0–5 MB in normal operation**. Every item and attachment blob is **deleted from the VPS immediately** as soon as MySpace Desktop pulls and acknowledges it (`POST /v1/inbox/ack`). Hard caps (`MYSPACE_INBOX_MAX_QUEUE_MB=100`, `MYSPACE_INBOX_MAX_ITEM_MB=20`, `MYSPACE_INBOX_RETENTION_DAYS=14`) guarantee bounded disk usage even if your laptop stays off for weeks.

---

## 1. Deploy on Ubuntu / Debian VPS (2 minutes)

Copy `myspace-inbox-relay.py` and `myspace-inbox.service` to your VPS, then run:

```bash
sudo install -m 0755 myspace-inbox-relay.py /usr/local/bin/myspace-inbox-relay.py
sudo install -m 0644 myspace-inbox.service /etc/systemd/system/myspace-inbox.service

# Generate fresh WRITE_TOKEN and PULL_TOKEN:
python3 /usr/local/bin/myspace-inbox-relay.py --generate-env | sudo tee /etc/myspace-inbox.env >/dev/null
sudo chmod 0600 /etc/myspace-inbox.env
sudo nano /etc/myspace-inbox.env
```

Start the service:

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now myspace-inbox
sudo systemctl status myspace-inbox
```

### Exposing to MySpace Desktop

- **Behind Caddy / Nginx (HTTPS on a domain/subdomain)**: keep `MYSPACE_INBOX_HOST=127.0.0.1` and reverse-proxy `https://inbox.yourdomain.com` → `http://127.0.0.1:8787` (`client_max_body_size 25m;` in Nginx).
- **Over Tailscale / WireGuard VPN**: set `MYSPACE_INBOX_HOST=100.x.y.z` (your VPS Tailscale IP) and use `http://100.x.y.z:8787` directly in MySpace (`http://` is permitted for Tailscale `100.64.0.0/10`, loopback, and private LAN addresses).
- **Same-VPS agents (`Hermes`)**: talk directly to `http://127.0.0.1:8787/v1/inbox` with `MYSPACE_INBOX_WRITE_TOKEN` — zero external latency.

---

## 2. Optional: Enable Telegram Capture

No webhook domain is needed — the relay uses outbound `getUpdates` long-polling:

1. Message `@BotFather` → `/newbot` → copy the bot token.
2. Find your numeric Telegram user ID (e.g. via `@userinfobot`).
3. Uncomment in `/etc/myspace-inbox.env`:
   ```ini
   TELEGRAM_BOT_TOKEN=123456789:ABC...
   TELEGRAM_ALLOWED_USER_IDS=987654321
   ```
4. `sudo systemctl restart myspace-inbox`.

Messages from any user ID not listed in `TELEGRAM_ALLOWED_USER_IDS` are ignored.

---

## 3. Connect MySpace Desktop

1. Open MySpace → top bar **`Inbox`** (or **Trash → `Remote Inbox…`**).
2. Paste your **Relay URL** and **`MYSPACE_INBOX_PULL_TOKEN`** (stored in **macOS Keychain** / **Windows DPAPI**, never in `workspace.sqlite3`).
3. Choose the default target board (**`Inbox`** board by default, or any board) and default placement (**`On canvas`** grid or **`Unsorted`** panel).
4. Click **Test & Save** (or **Pull now**).

---

## 4. Sending Items from Hermes / Cloud Agents / Scripts

Use **`MYSPACE_INBOX_WRITE_TOKEN`** (append-only; cannot read or delete queued items):

### Batch of links & notes (`POST /v1/inbox`)

```bash
curl -fsSL -X POST http://127.0.0.1:8787/v1/inbox \
  -H "Authorization: Bearer $MYSPACE_INBOX_WRITE_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "source": "hermes",
    "idempotencyKey": "research-2026-12-30-a",
    "board": "Inbox",
    "placement": "canvas",
    "items": [
      { "kind": "note", "text": "3 videos found on spatial interfaces:" },
      { "kind": "link", "url": "https://www.youtube.com/watch?v=dQw4w9WgXcQ", "comment": "Intro overview" }
    ]
  }'
```

### Upload an image or file (`POST /v1/inbox/upload`)

```bash
curl -fsSL -X POST "http://127.0.0.1:8787/v1/inbox/upload?kind=image&fileName=diagram.png&caption=Architecture+sketch&source=hermes" \
  -H "Authorization: Bearer $MYSPACE_INBOX_WRITE_TOKEN" \
  --data-binary @diagram.png
```

### ChatGPT Actions

Import `https://<your-relay>/v1/openapi.json` into a Custom GPT Action and set Authentication → Bearer → `MYSPACE_INBOX_WRITE_TOKEN`.
