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

## Installation & Usage

### Architecture & Format Support

| Architecture | Status |
|---|---|
| `x86_64` (`linux/amd64`) | Unverified |
| `arm64` (`linux/arm64`) | ❌ |

### Release Scheme

Manual feature and fix releases are published from `main` via [Releases](https://github.com/yrmuq/seika-server/releases) ([Latest](https://github.com/yrmuq/seika-server/releases/latest)), and eligible dependency/security patches run on the weekly Friday schedule.

### Docker / Self-Hosting

Copy `.env.example` to `.env`, populate strong secrets and `SEIKA_DOMAIN`, and start the stack from `deploy/`:

```yaml
services:
  seika-server:
    image: ghcr.io/yrmuq/seika-server:${APP_TAG:-latest}
```

Use the full [`deploy/docker-compose.yml`](deploy/docker-compose.yml) (add `--profile ntfy` to enable the bundled `ntfy` push relay):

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
| `/var/lib/postgresql/data` | PostgreSQL 18 database volume. |
| `/data` (Redis) | Redis 8 append-only state volume. |
| `/data` (Caddy) | Automatic Let's Encrypt TLS certificates and keys. |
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
