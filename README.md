<div align="center">

# Seika Server

[![License: GPL v3](https://img.shields.io/badge/License-GPLv3-blue.svg)](LICENSE)

</div>

---

> [!NOTE]
> Seika Server is under active development. Back up your PostgreSQL database, `/data/storage` volume, and `.env` secrets before upgrading.

---

Seika Server is a self-hosted Rust (`Axum`) backend, isolated web administration panel, and Docker Compose stack paired with LiveKit SFU for high-FPS screen sharing, high-bitrate Opus voice/video calls, chats, files, and interactive webhook bots. Every database identifier uses UUIDv7 and relative storage keys so migrating to a new domain only requires changing `SEIKA_DOMAIN` in `.env` and restarting the stack.

---

## Features

- **High-FPS Calls & Screen Sharing:** LiveKit SFU with AV1, H.265/HEVC, H.264, VP9, high-bitrate stereo Opus, ephemeral LiveKit E2EE call keys, and four screen-share presets (`low`, `medium`, `high`, `original`).
- **Domain-Agnostic Storage:** Zero domain names persisted in PostgreSQL; switching `SEIKA_DOMAIN` preserves users, chats, bots, files, and TOTP secrets.
- **Built-in Security:** Mandatory RFC 6238 TOTP for every user and the `root` administrator, Argon2id password hashing, sliding-window rate limiting, login lockout, audit log, and an isolated admin listener bound locally by default.
- **Three Registration Policies:** Switch `REGISTRATION_MODE` in `.env` between `open`, one-time admin `invite`, or `disabled` (admin-only creation).
- **Direct Chats & Two Group Governance Modes:** Creator-managed (`owner`) groups with active-successor transfer or conversion on exit, and egalitarian (`communist`) groups where member/bot changes require >50% of all members and name/avatar changes run open-proposal plurality votes.
- **Interactive Webhook Bots:** User-owned bots with custom names/avatars, [one token per bot for API calls and webhook signatures](docs/protocol.md#bot-tokens), Markdown messages with interactive action buttons, and SSRF-protected outbound callbacks (with `WEBHOOK_ALLOWED_PRIVATE_HOSTS` for local `n8n`).
- **Flexible Storage & Push Transports:** Encrypted-at-rest local volume or S3-compatible backend (`STORAGE_BACKEND=local|s3`), configurable `MAX_FILE_SIZE_MB` and `FILE_TTL_DAYS`, and three push transports (`websocket`, `ntfy`, `firebase`).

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
| `WEBHOOK_ALLOWED_PRIVATE_HOSTS` | Comma-separated private hostnames or prefixes permitted for outbound bot webhooks (e.g. `n8n,192.168.1.*`). |
| `APP_TAG` | Optional published GHCR version tag; leave unset to track stable releases. |

</details>

---

<details>
<summary><h2>Bot Integration (API &amp; n8n)</h2></summary>

### 1. Token Model & Permissions

- Creating a bot (or rotating its credential via `POST /api/v1/bots/{id}/reroll-token` as the bot owner) returns one full `api_token` once, formatted as `token_<64 hex chars>` (70 characters total). Save the entire string including `token_` in a secret/credential store.
- A blank `token_prefix` in the bot profile means no active token exists yet; issue/rotate a token before enabling any integration.
- The **same single token** is used in both directions:
  - **Sending to Seika:** `Authorization: Bearer <api_token>`
  - **Verifying events from Seika:** HMAC-SHA256 key = full `<api_token>` (without `Bearer `)
- Rotating the token immediately revokes both inbound posting and outbound signature verification for the old value.
- Bots are private (`is_private = true`) by default. A bot always has a direct chat with its owner, and can post to any group chat (or another user's bot DM) only if it is already added to that `chat_id` (otherwise the server returns HTTP `403`).

### 2. Sending & Editing Messages (n8n → Seika)

Send an HTTP `POST` request to the bot's inbound webhook endpoint (using either the bot's `username` or UUID):

```http
POST https://<SEIKA_DOMAIN>/api/v1/webhooks/bot/<username_or_uuid>
Authorization: Bearer token_<64_hex_chars>
Content-Type: application/json
```

**Request JSON fields:**

| Field | Required | Type | Description |
|---|---|---|---|
| `content` | Conditional | string | Message body (`0..16000` characters; required unless `attachment_ids` or `card` is provided). Clients render Markdown, `<details><summary>` collapsible blocks, and safe inert HTML. |
| `chat_id` | No | UUID | Target chat ID. Omit to post to the owner's direct chat with the bot. Pass the incoming event's `chat_id` to reply in the same chat. |
| `channel` | No | string | Optional chat topic/name alias (alias `topic`) used to resolve a target chat when `chat_id` is omitted. |
| `attachment_ids` | No | UUID[] | File IDs (alias `attachments`, max `16`) previously uploaded via `POST /api/v1/webhooks/bot/<id>/files` for the same `chat_id`. |
| `card` | No | object | Structured embed card: `{ title?, subtitle? (alias category), body?, severity?: "info" \| "success" \| "warning" \| "critical", color?: "#RRGGBB", image_url?, image_file_id? (alias file_id), fields?: [{ label, value }], footer? }`. |
| `metadata` | No | object | Optional JSON object (alias `props`, up to `8 KB`) stored on the message and searchable via `GET /api/v1/webhooks/bot/<id>/messages`. |
| `buttons` | No | array | Up to `16` interactive or link buttons attached below the message. |
| `reply_to` | No | UUID | Existing message ID in the target chat to reply to. |
| `external_id` | No | string | Optional bot-scoped idempotency key (up to `128` chars, unique per `(bot, chat_id, external_id)`). |
| `on_conflict` | No | string | Behavior when `external_id` already exists: `"update"` (default, updates message in place) or `"ignore"` (returns existing message with `deduplicated: true`). |
| `update_message_id` | No | UUID | Existing message ID previously sent by this bot in the same `chat_id` to update `content`, `buttons`, `card`, `metadata`, and `attachments` in place. |
| `priority` | No | string | Push priority: `"silent"` (no push), `"normal"` (default), `"high"`, or `"critical"` (high-priority channel; bypasses chat mute only when the bot owner enables `allow_critical_push`). |
| `push_title` / `push_body` / `push_image_url` | No | string | Optional plain-text push notification title/body overrides and image URL preview. |
| `collapse_key` | No | string | Optional key (up to `64` chars) to collapse repeated notifications for the same topic. |
| `ttl_seconds` / `expires_at` | No | int / ISO8601 | Optional expiry (`1..2592000` seconds or future timestamp); expired messages are automatically deleted and broadcast `message.deleted`. |

**Button object schema (`buttons[]`):**

| Field | Required | Type | Description |
|---|---|---|---|
| `id` | Yes | string | Action identifier returned as `action_id` when clicked. |
| `label` | Yes | string | Button text shown to users. |
| `style` | No | string | `"secondary"` (default), `"primary"`, or `"danger"`. |
| `url` | No | string | Optional `http://` or `https://` URL. Link buttons open directly in the user's browser without calling the bot webhook. |
| `row` | No | integer | Optional row index (`0..255`) to group buttons side by side in the same row. |
| `disabled` | No | boolean | Renders the button disabled and rejects clicks. |
| `state` | No | string | Optional visual/lock state: `"done"` (rendered with `✓` and locked) or `"disabled"`. |
| `input_prompt` / `input_placeholder` | No | string | Optional prompt/placeholder that opens a text-input modal before sending `action_click` with `"input"`. |
| `payload` | No | any JSON | Arbitrary JSON echoed back on `action_click`. |
| `confirm` | No | string | Optional confirmation prompt displayed before sending the click. |

**Additional bot webhook endpoints (same `Authorization: Bearer token_...`):**

- `POST /api/v1/webhooks/bot/<username_or_uuid>/files` — Multipart upload (`file` + optional `chat_id`, defaulting to owner DM). Returns `{ "id", "chat_id", "filename", "content_type", "size_bytes", "url", "expires_at" }`.
- `GET /api/v1/webhooks/bot/<username_or_uuid>/chats` — Lists all chats the bot belongs to (`id`, `kind`, `name`, `topic`, `is_owner_dm`).
- `POST /api/v1/webhooks/bot/<username_or_uuid>/chats/<chat_id>/read` — Marks a bot chat read for the bot owner.
- `GET /api/v1/webhooks/bot/<username_or_uuid>/messages` — Searches the bot's messages by `?external_id=...`, `?chat_id=...`, `?meta_key=...&meta_value=...`, `?limit=...`.
- `POST /api/v1/webhooks/bot/<username_or_uuid>/messages/batch` — Sends up to `20` messages in one request (`{ "messages": [...] }`).
- `DELETE /api/v1/webhooks/bot/<username_or_uuid>/messages/<message_id>` — Deletes a message previously sent by this bot.
- `GET /api/v1/webhooks/bot/<username_or_uuid>/errors` — Returns the last 20 outbound webhook delivery errors for diagnostics.
- `GET /api/v1/bots/image-proxy?url=<encoded_url>` — User-authenticated SSRF-safe cached proxy used by clients to load `card.image_url` and `push_image_url` without exposing client IPs.

**Example — send a message with buttons:**

```json
{
  "chat_id": "01950000-0000-7000-8000-000000000001",
  "content": "**Deployment ready**\nChoose an action below.",
  "buttons": [
    {
      "id": "deploy_prod",
      "label": "Deploy",
      "style": "primary",
      "payload": { "env": "prod", "release": "1.2.3" },
      "confirm": "Deploy 1.2.3 to production?"
    },
    {
      "id": "cancel",
      "label": "Cancel",
      "style": "danger"
    }
  ]
}
```

**Example — edit that message in place:**

```json
{
  "chat_id": "01950000-0000-7000-8000-000000000001",
  "update_message_id": "01950000-0000-7000-8000-000000000099",
  "content": "**Deployment finished**",
  "buttons": []
}
```

**Response (`200 OK`):** returns the created or updated message JSON including `"id"`, `"chat_id"`, `"sender_bot_id"`, `"sender_name"`, `"content"`, `"attachments"`, `"buttons"`, `"card"`, `"external_id"`, `"deduplicated"`, `"updated"`, and `"push_sent"`.

### 3. Receiving Events (Seika → n8n)

Set `outbound_webhook_url` in the bot profile and enable the triggers you need:

- `trigger_dm` — fires a `message` event whenever a user messages the bot in a direct chat.
- `trigger_mentions` — fires a `message` event in group chats when a message contains `@<bot_name>` (case-insensitive match against the bot's display `name`).
- `trigger_buttons` — fires an `action_click` event when a user clicks one of the bot's message buttons.

**Delivery rules & SSRF allowlist:**

- For local or private receivers (such as an internal `n8n` container or LAN IP), add the hostname or wildcard prefix to `WEBHOOK_ALLOWED_PRIVATE_HOSTS` in `deploy/.env` (e.g. `WEBHOOK_ALLOWED_PRIVATE_HOSTS=n8n,192.168.1.*`). Otherwise private/loopback/local targets are blocked.
- Seika enforces a **10-second** request timeout and **does not follow HTTP redirects** (`3xx` responses fail delivery). Use the final direct webhook URL.

**Headers sent by Seika:**

| Header | Value |
|---|---|
| `Content-Type` | `application/json` |
| `X-Seika-Event` | `"message"` or `"action_click"` |
| `X-Seika-Timestamp` | Unix timestamp in seconds (ASCII string) |
| `X-Seika-Signature` | `sha256=<lowercase hex HMAC-SHA256>` |

**Signature verification:**

Compute `HMAC-SHA256` with the full `api_token` (including `token_`, without `Bearer `) as the key over the exact UTF-8 string `"<X-Seika-Timestamp>.<raw_request_body>"`, prepend `sha256=`, verify timestamp freshness (e.g. within ±300 seconds), and compare against `X-Seika-Signature` in constant time. Never put the token inside the outbound webhook URL.

**Payload — `message` event:**

```json
{
  "event": "message",
  "bot_id": "01950000-0000-7000-8000-000000000010",
  "chat_id": "01950000-0000-7000-8000-000000000001",
  "message_id": "01950000-0000-7000-8000-000000000042",
  "sender_user_id": "01950000-0000-7000-8000-000000000005",
  "sender_name": "Alice",
  "content": "Status?",
  "is_direct": true,
  "timestamp": "2026-12-24T00:00:00Z"
}
```

Any response body returned to a `message` event is ignored. To reply, call `POST /api/v1/webhooks/bot/<username_or_uuid>` with `"chat_id"` from the event.

**Payload — `action_click` event:**

```json
{
  "event": "action_click",
  "bot_id": "01950000-0000-7000-8000-000000000010",
  "chat_id": "01950000-0000-7000-8000-000000000001",
  "message_id": "01950000-0000-7000-8000-000000000099",
  "action_id": "deploy_prod",
  "label": "Deploy",
  "payload": { "env": "prod", "release": "1.2.3" },
  "user": {
    "id": "01950000-0000-7000-8000-000000000005",
    "username": "alice",
    "display_name": "Alice"
  },
  "timestamp": "2026-12-24T00:00:00Z"
}
```

**Synchronous or async response to `action_click` (optional):**

If the webhook responds with HTTP `200` (or `202 Accepted` for long-running n8n workflows that will update the card later via `external_id` / `update_message_id`) and an optional JSON body, Seika immediately applies any returned fields (`update_content`, `update_buttons`, `update_card`, `ephemeral_notice`). Outbound `message` triggers retry transient network/5xx errors up to 3 times; `action_click` is never retried to avoid duplicate side effects. Failures are recorded in `GET /api/v1/webhooks/bot/<username_or_uuid>/errors`.

```json
{
  "update_content": "Deployed 1.2.3 by Alice",
  "update_buttons": [],
  "ephemeral_notice": "Deployment started"
}
```

### 4. Quick n8n Setup

1. **Incoming trigger (`Webhook` node):** set **HTTP Method** to `POST`. Enable **Raw Body** in options if verifying `X-Seika-Signature`. Use **Respond Immediately** for `message` flows, or **Using 'Respond to Webhook' Node** if returning `update_content` / `update_buttons` / `ephemeral_notice` on `action_click`.
2. **Verify signature (`Code` node, recommended):** check `Math.abs(Date.now() / 1000 - Number(headers['x-seika-timestamp'])) <= 300` and verify `x-seika-signature` matches `sha256=` + `crypto.createHmac('sha256', BOT_TOKEN).update(timestamp + '.' + rawBody).digest('hex')` via `crypto.timingSafeEqual`.
3. **Branch by event (`Switch` / `IF` node):** inspect `{{$json.headers['x-seika-event']}}` (or `{{$json.body.event}}`) for `"message"` vs `"action_click"`.
4. **Reply (`HTTP Request` node):** `POST https://<SEIKA_DOMAIN>/api/v1/webhooks/bot/<bot_username>`, **Authentication** = Generic Credential → Header Auth (`Authorization: Bearer token_...`) or Bearer Auth with the full `token_...`, **Body Content Type** = JSON, setting `"chat_id": "{{ $json.body.chat_id }}"` and `"content"`.

</details>

---

## Installation & Usage

### Architecture & Format Support

| Architecture | Status |
|---|---|
| `x86_64` (`linux/amd64`) | ❌ |
| `arm64` (`linux/arm64`) | ❌ |

### Release Scheme

Manual feature and fix releases are published from `main` via [Releases](https://github.com/yrmuq/seika-server/releases) ([Latest](https://github.com/yrmuq/seika-server/releases/latest)), and eligible dependency/security patches run on the weekly Friday schedule.

### Docker / Self-Hosting

Copy [`.env.example`](.env.example) to `deploy/.env`, fill in strong secrets and `SEIKA_DOMAIN`, and start the stack using [`deploy/docker-compose.yml`](deploy/docker-compose.yml). The core service uses the stable GHCR image with an optional `APP_TAG` pin left unset by default:

```yaml
services:
  seika-server:
    image: ghcr.io/yrmuq/seika-server:${APP_TAG:-latest}
    restart: unless-stopped
    depends_on:
      postgres:
        condition: service_healthy
      redis:
        condition: service_healthy
      livekit:
        condition: service_started
    env_file:
      - .env
    ports:
      - "${ADMIN_HOST_BIND:-127.0.0.1}:8081:8081"
    volumes:
      - seika_storage:/data/storage
```

Run the full stack from [`deploy/docker-compose.yml`](deploy/docker-compose.yml) (add `--profile ntfy` to enable the bundled `ntfy` push relay):

```bash
cp .env.example deploy/.env
docker compose -f deploy/docker-compose.yml up -d
```

To update to the latest stable release (including major versions when `APP_TAG` is unset):

```bash
docker compose -f deploy/docker-compose.yml pull
docker compose -f deploy/docker-compose.yml up -d
```

| Container Path | Purpose |
|---|---|
| `/data/storage` | AES-256-GCM encrypted user uploads and avatars (when `STORAGE_BACKEND=local`). |
| `/var/lib/postgresql/data` | PostgreSQL database volume. |
| `/data` (Redis) | Redis append-only state volume. |
| `/data` (Caddy) | Automatic Let's Encrypt TLS certificates and keys. |
| `/config` (Caddy) | Caddy persisted configuration state. |
| `/var/cache/ntfy` | Optional `ntfy` notification cache (when `--profile ntfy` is enabled). |

On first launch, open the isolated admin panel (`http://127.0.0.1:8081` via SSH tunnel or your VPN interface), sign in with `SEIKA_ROOT_USERNAME` / `SEIKA_ROOT_PASSWORD`, and complete mandatory TOTP enrollment.

PostgreSQL major upgrades follow standard `pg_dump` / `pg_restore` procedures on the persistent `/var/lib/postgresql/data` volume.

---

## License & Attribution

Licensed under [GNU GPLv3](LICENSE).

| Component | Upstream | License | Integration Details |
|---|---|---|---|
| LiveKit Server | [livekit/livekit](https://github.com/livekit/livekit) | Apache-2.0 | WebRTC SFU container for voice, video, and high-FPS screen sharing. |
| Axum | [tokio-rs/axum](https://github.com/tokio-rs/axum) | MIT | Async HTTP and WebSocket server framework. |
| SQLx | [launchbadge/sqlx](https://github.com/launchbadge/sqlx) | MIT / Apache-2.0 | Async PostgreSQL driver and migration runner. |
| Caddy | [caddyserver/caddy](https://github.com/caddyserver/caddy) | Apache-2.0 | Reverse proxy with automatic HTTPS and HTTP/3. |
| ntfy | [binwiederhier/ntfy](https://github.com/binwiederhier/ntfy) | Apache-2.0 / GPL-2.0 | Optional self-hosted UnifiedPush notification relay. |
