<div align="center">

<img src="assets/logo.webp" alt="Seika" width="96">

# Seika Server

[![License: GPL v3](https://img.shields.io/badge/License-GPLv3-blue.svg)](LICENSE)

</div>

---

> [!NOTE]
> Seika Server is under active development. Back up your PostgreSQL database, `/data/storage` volume, and `.env` secrets before upgrading.

---

Seika Server is a self-hosted Rust (`Axum`) backend, isolated web administration panel, and Docker Compose stack paired with LiveKit SFU for high-FPS screen sharing, high-bitrate Opus voice/video calls, chats, files, and interactive webhook bots. Every database identifier uses UUIDv7 and relative storage keys so migrating to a new domain only requires changing `SEIKA_DOMAIN` in `.env` and restarting the stack.

<table align="center"><tr><td align="center"><img src="assets/screenshot-dark.webp" alt="Dark Theme"><br>Dark Theme</td><td align="center"><img src="assets/screenshot-light.webp" alt="Light Theme"><br>Light Theme</td></tr></table>

---

## Upgrading existing installations

Before recreating PostgreSQL, stop application writes, take a verified logical backup and inspect the running container's mounts. Older stacks mounted the named volume at the child data directory. PostgreSQL 18 can hold the actual cluster in a different, anonymous volume mounted at the parent directory. Set `SEIKA_PG_VOLUME` to the existing parent volume name after verifying it contains `18/docker/PG_VERSION`, or restore the backup into the new volume before starting Seika. Check user and message counts before resuming writes. Keep the original volume until the restore is verified. Never run `down -v` during this change.

Set `SEIKA_ROOT_PASSWORD` for first initialization. Use `/api/v1/ready` to check database availability. `/api/v1/health` reports process health. A password or authenticator reset ends all sessions. Older access tokens require a refresh on upgrade.

Clients may send a unique UUIDv7 in `client_id` for each new message. Keep the same value across retries. The receipt contains IDs only.

Chat uploads that remain unreferenced for seven days are removed. Deleting a chat schedules its files for removal. Private uploads without a chat retain their configured lifetime. Bot responses use `push_queued` to indicate scheduling. `push_sent` is null when delivery is unknown.

## Features

- **High-FPS Calls & Screen Sharing:** LiveKit SFU with AV1, H.265/HEVC, H.264, VP9, high-bitrate stereo Opus, ephemeral LiveKit E2EE call keys, and four screen-share presets (`low`, `medium`, `high`, `original`).
- **Domain-Agnostic Storage:** Zero domain names persisted in PostgreSQL; switching `SEIKA_DOMAIN` preserves users, chats, bots, files, and TOTP secrets.
- **Built-in Security:** Mandatory RFC 6238 TOTP for every user and the `root` administrator, Argon2id password hashing, sliding-window rate limiting, login lockout, audit log, and an isolated admin listener bound locally by default.
- **Server Overview:** View account, chat, bot, invite and call counts alongside server settings. The 7-day and 14-day charts use up to the latest 100 audit records.
- **Three Registration Policies:** Switch `REGISTRATION_MODE` in `.env` between `open`, one-time admin `invite`, or `disabled` (admin-only creation).
- **Direct Chats & Two Group Governance Modes:** Creator-managed (`owner`) groups with active-successor transfer or conversion on exit, and egalitarian (`communist`) groups where member/bot changes require >50% of all members and name/avatar changes run open-proposal plurality votes.
- **Interactive Webhook Bots:** User-owned bots with custom names/avatars, [one token per bot for inbound API requests](docs/protocol.md#bot-tokens), Markdown messages with `[spoiler]` and `[box]`/`[/hide]` tags, top-level `title`, optional images, attachments, and link buttons.
- **Flexible Storage & Push Transports:** Encrypted-at-rest local volume or S3-compatible backend (`STORAGE_BACKEND=local|s3`), configurable `MAX_FILE_SIZE_MB` and `FILE_TTL_DAYS`, live updates via WebSocket, and push delivery via ntfy, UnifiedPush or Firebase.

---

<details>
<summary><h2>Configuration</h2></summary>

| Variable | Purpose |
|---|---|
| `SEIKA_DOMAIN` | Public domain served by Caddy and announced for LiveKit/TOTP labels. |
| `REGISTRATION_MODE` | Registration policy: `open`, `invite`, or `disabled`. |
| `ADMIN_HOST_BIND` | Host IP binding for the isolated admin listener (`127.0.0.1` by default). |
| `ADMIN_PUBLIC_SITE` | Optional Caddy site address (e.g. `admin.example.com`) to expose the admin UI behind `ADMIN_IP_ALLOWLIST`. |
| `STORAGE_BACKEND` | Storage driver: `local` (AES-256-GCM encrypted volume) or `s3`. |
| `MAX_FILE_SIZE_MB` | Maximum upload size in megabytes. |
| `FILE_TTL_DAYS` | Automatic file retention in days (`0` keeps files indefinitely). |
| `VOTE_MIN_MEMBERSHIP_HOURS` | Newcomer wait time before initiating votes in communist groups. |
| `VOTE_DURATION_HOURS` | Duration of communist group votes before plurality/expiry resolution. |
| `OWNER_TRANSFER_ACTIVE_DAYS` | Recent activity window required to receive group ownership on creator exit. |
| `APP_TAG` | Optional published GHCR version tag; leave unset to track stable releases. |

</details>

---

<details>
<summary><h2>Bot Integration (API &amp; n8n)</h2></summary>

### 1. Token Model & Permissions

- Creating a bot (or rotating its credential via `POST /api/v1/bots/{id}/reroll-token` as the bot owner) returns one full `api_token` once, formatted as `token_<64 hex chars>` (70 characters total). Save the entire string including `token_` in a secret/credential store.
- A blank `token_prefix` in the bot profile means no active token exists yet; issue/rotate a token before enabling any integration.
- Authenticate requests with `Authorization: Bearer <api_token>`.
- Rotating the token immediately revokes the previous value.
- Bots are private (`is_private = true`) by default. A bot always has a direct chat with its owner, and can post to any group chat (or another user's bot DM) only if it is already added to that `chat` (otherwise the server returns HTTP `403`).

### 2. Sending Messages (n8n → Seika)

Send an HTTP `POST` request to the bot's inbound webhook endpoint (using either the bot's `username` or UUID):

```http
POST https://<SEIKA_DOMAIN>/api/v1/webhooks/bot/<username_or_uuid>
Authorization: Bearer token_<64_hex_chars>
Content-Type: application/json
```

The same endpoint also accepts `multipart/form-data` so files and poster images can be uploaded in the same request without a separate upload call.

**Request fields:**

| Field | Required | Type | Description |
|---|---|---|---|
| `title` | Yes | string | Message title (`1..256` characters). |
| `body` | No | string | Message text (`0..16000` bytes). Clients render Markdown plus `[spoiler]...[/spoiler]`, `[spoiler="Title"]...[/spoiler]`, `[box]...[/box]` (single-line copyable raw field: newlines become spaces, overflows scroll horizontally with a right-edge fade before the buttons and allow partial selection), and `[box]...[/hide]` (same field masked until revealed); raw HTML is disabled. |
| `chat` | No | UUID | Target chat ID. Omit to post to the owner's direct chat with the bot. |
| `attachments` | No | UUID[] / files | Up to `16` attached files (UUIDs in JSON mode, or repeated `attachments`/`file` file parts in multipart mode). |
| `image_url` | No | string | External `http://` or `https://` poster URL without credentials. Loaded directly by clients (respecting the user's external images setting) and passed through for push previews. |
| `image_file` | No | UUID / file | Poster image from a bot file (UUID in JSON mode, or `image_file` file part in multipart mode). Shown with priority over `image_url` when both are provided. |
| `buttons` | No | array | Up to `16` link buttons below the message (JSON string in multipart mode). |
| `reply` | No | UUID | Existing message ID in the target chat to reply to. |
| `priority` | No | string | Push priority: `"silent"` (no push), `"normal"` (default), `"high"`, or `"critical"` (immediate high-priority notification; bypasses chat mute only when the bot owner enables `critical_push`). |
| `collapse` | No | string | Optional key (up to `64` chars) to collapse repeated notifications for the same topic. |

**Button object schema (`buttons[]`):**

| Field | Required | Type | Description |
|---|---|---|---|
| `sign` | Yes | string | Button text shown to users (`1..64` characters). |
| `url` | Yes | string | `http://` or `https://` URL without credentials opened directly in the user's browser. |

**Example — send a JSON message with a link button:**

```json
{
  "chat": "01950000-0000-7000-8000-000000000001",
  "title": "Deployment finished",
  "body": "Version **1.2.3** is live.\n[spoiler=\"Logs\"]All checks passed.[/spoiler]",
  "priority": "high",
  "collapse": "deploy-prod",
  "buttons": [
    { "sign": "Open release", "url": "https://example.org/releases/1.2.3" }
  ]
}
```

**Example — send with uploaded files (`multipart/form-data`):**

```bash
curl -X POST https://<SEIKA_DOMAIN>/api/v1/webhooks/bot/<username_or_uuid> \
  -H "Authorization: Bearer token_<64_hex_chars>" \
  -F "title=Backup report" \
  -F "body=Archive attached." \
  -F "image_file=@poster.png" \
  -F "attachments=@backup.log"
```

**Response (`200 OK`):** returns `{ "id", "chat", "title", "body", "attachments", "image_url", "image_file", "buttons", "reply", "created_at", "push_queued", "push_sent" }`.

### 3. Quick n8n Setup

Add an **HTTP Request** node pointing to `POST https://<SEIKA_DOMAIN>/api/v1/webhooks/bot/<bot_username>` with **Header Auth** (`Authorization: Bearer token_...`). Use **JSON** for text/link messages or **Form-Data** (`multipart/form-data`) to attach files and poster images in one call, setting `title` and any optional fields above.

</details>

---

## Installation & Usage

### Architecture & Format Support

| Architecture | Status |
|---|---|
| `x86_64` (`linux/amd64`) | ❌ |
| `arm64` (`linux/arm64`) | ❌ |

### Release Scheme

The first stable release is pending. The [Releases page](https://github.com/yrmuq/seika-server/releases) will list published versions. [Latest](https://github.com/yrmuq/seika-server/releases/latest) and the default Compose image will become available with the first stable release. Manual releases use `main`. Eligible dependency and security patches run on Fridays after that release.

### Docker / Self-Hosting

For a **new installation** after the first stable release, copy [.env.example](.env.example) to `deploy/.env` once. Set the domain, strong unique credentials and the storage key before starting the [full stack](deploy/docker-compose.yml). Keep the existing environment file and storage key when upgrading.

```bash
docker compose -f deploy/docker-compose.yml up -d
```

Add `--profile ntfy` before `up` to enable the bundled relay. The application image defaults to `ghcr.io/yrmuq/seika-server:latest`. Set `APP_TAG` to pin an available version.

Before updating an existing stack, follow the database backup and volume checks above. An unpinned update can include a major version.

```bash
docker compose -f deploy/docker-compose.yml pull
docker compose -f deploy/docker-compose.yml up -d
```

| Container Path | Purpose |
|---|---|
| `/data/storage` | AES-256-GCM encrypted user uploads and avatars (when `STORAGE_BACKEND=local`). |
| `/var/lib/postgresql` | PostgreSQL database volume. |
| `/data` (Redis) | Redis append-only state volume. |
| `/data` (Caddy) | Automatic Let's Encrypt TLS certificates and keys. |
| `/config` (Caddy) | Caddy persisted configuration state. |
| `/var/cache/ntfy` | Optional `ntfy` notification cache (when `--profile ntfy` is enabled). |

On first launch, open the isolated admin panel (`http://127.0.0.1:8081` via SSH tunnel or your VPN interface), sign in with `SEIKA_ROOT_USERNAME` / `SEIKA_ROOT_PASSWORD`, and complete mandatory TOTP enrollment.

PostgreSQL major upgrades follow standard `pg_dump` / `pg_restore` procedures on the persistent `/var/lib/postgresql` volume.

---

## License & Attribution

Licensed under [GNU GPLv3](LICENSE).

| Component | Upstream | License | Integration Details |
|---|---|---|---|
| Inter | [rsms/inter](https://github.com/rsms/inter) | [OFL-1.1](admin-ui/OFL.txt) | Local typeface for the administration panel. |
| Lucide | [lucide-icons/lucide](https://github.com/lucide-icons/lucide) | [ISC and MIT](admin-ui/Lucide-LICENSE.txt) | Administration panel icons. |
| LiveKit Server | [livekit/livekit](https://github.com/livekit/livekit) | Apache-2.0 | WebRTC SFU container for voice, video, and high-FPS screen sharing. |
| Axum | [tokio-rs/axum](https://github.com/tokio-rs/axum) | MIT | Async HTTP and WebSocket server framework. |
| SQLx | [launchbadge/sqlx](https://github.com/launchbadge/sqlx) | MIT / Apache-2.0 | Async PostgreSQL driver and migration runner. |
| Caddy | [caddyserver/caddy](https://github.com/caddyserver/caddy) | Apache-2.0 | Reverse proxy with automatic HTTPS and HTTP/3. |
| ntfy | [binwiederhier/ntfy](https://github.com/binwiederhier/ntfy) | Apache-2.0 / GPL-2.0 | Optional self-hosted UnifiedPush notification relay. |
