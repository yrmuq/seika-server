<div align="center">

<img src="assets/logo.webp" alt="Seika" width="96">

# Seika Server

[![Latest release](https://img.shields.io/github/v/release/yrmuq/seika-server)](https://github.com/yrmuq/seika-server/releases/latest)
[![License: GPL v3 or later](https://img.shields.io/badge/License-GPLv3%2B-blue.svg)](LICENSE)

</div>

---

> [!NOTE]
> Seika is under active development. Before upgrading, [test a restore](docs/recovery.md) with the matching database, uploaded files and storage key. Changing the key makes existing files unreadable.

---

Seika Server lets a group run its own chat, voice calls and screen sharing. The Rust service uses `Axum` for HTTP and WebSocket traffic. A separate listener keeps the administration panel off the public site by default. `LiveKit` routes media between participants.

<table align="center">
  <tr>
    <td align="center"><a href="assets/screenshot-dark.webp"><img src="assets/screenshot-dark.webp" alt="Administration dashboard with activity, recent events and users in the dark theme"></a><br>Dark Theme</td>
    <td align="center"><a href="assets/screenshot-light.webp"><img src="assets/screenshot-light.webp" alt="Administration dashboard with activity, recent events and users in the light theme"></a><br>Light Theme</td>
  </tr>
</table>

The dashboard shows sample accounts and activity.

---

## Features

- Send messages, files and replies in direct chats or groups. Client-generated message IDs let clients retry a send after reconnecting without duplicating it.
- Let a group owner manage membership or let members vote on changes. Public discovery and private sharing are available for groups and bots.
- Join voice and video calls, share a screen at four quality levels and switch devices during a call.
- Send interactive bot messages with images, attachments, spoilers and link buttons. The [bot API guide](docs/protocol.md#bot-tokens) includes JSON, file uploads and an `n8n` example.
- Keep uploads encrypted on a local volume or in an S3-compatible bucket. Use WebSocket updates and optional `ntfy`, `UnifiedPush` or Firebase notifications.
- Manage users, invites, groups and bots from a browser. Review audit events, choose a registration policy and require an authenticator code for every account.

---

<details>
<summary><h2>Configuration</h2></summary>

| Input | Action |
|---|---|
| `SEIKA_DOMAIN` | Set the public host name without a scheme or path. The default call endpoint is `wss://<host>/rtc`. |
| `SEIKA_ROOT_USERNAME`, `SEIKA_ROOT_PASSWORD` | Create the first administrator. The default name is `root`. Changing these values later does not reset an existing account. |
| `REGISTRATION_MODE` | Choose `invite` (default), `open` or `disabled` for administrator-created accounts only. |
| `ADMIN_HOST_BIND` | Bind port `8081` on the host. The default is `127.0.0.1`. |
| `ADMIN_PUBLIC_SITE`, `ADMIN_IP_ALLOWLIST` | Optionally serve the panel through a separate Caddy site. Restrict its clients by IP range before enabling it. |
| `STORAGE_BACKEND` | Choose `local` (default) or `s3`. For S3 set `S3_ENDPOINT`, `S3_BUCKET`, `S3_REGION`, `S3_ACCESS_KEY` and `S3_SECRET_KEY`. |
| `MAX_FILE_SIZE_MB`, `FILE_TTL_DAYS` | Set the maximum upload size and time to keep new uploads. The defaults are `100` MB and `0` days. Zero disables age-based expiry. |
| `VOTE_MIN_MEMBERSHIP_HOURS`, `VOTE_DURATION_HOURS` | Set the wait before a new member may start a vote and the voting period. Both default to `24` hours. |
| `OWNER_TRANSFER_ACTIVE_DAYS` | Require recent activity before a member can take ownership. The default is `2` days. |
| `NTFY_URL`, `UNIFIEDPUSH_BASES`, `FCM_CONFIG_FILE` | Configure optional [mobile notifications](docs/mobile.md). Keep Firebase credentials outside the image. |
| `APP_TAG` | Optionally pin the application image to a published tag. |

The server reclaims unreferenced chat uploads after seven days and schedules files for removal when a chat is deleted. This cleanup also runs when `FILE_TTL_DAYS=0`. Changing storage backends requires moving the existing objects with their original keys.

</details>

---

## Installation & Usage

### Architecture & Format Support

| Architecture | Status |
|---|---|
| `x86_64` (`linux/amd64`) | ✅ |
| `arm64` (`linux/arm64`) | ❌ Unsupported |

[Published container images](https://github.com/yrmuq/seika-server/pkgs/container/seika-server) are tagged by version, commit and `latest`. To match the 1.0.0 source archive, set `APP_TAG=v1.0.0`.

### Release Scheme

Manual releases follow a verified merge from `dev` into `main`. On Fridays, eligible dependency fixes, security fixes or confirmed Ubuntu package upgrades can produce a patch release. Use the [latest stable release](https://github.com/yrmuq/seika-server/releases/latest) for a new installation or [browse all releases](https://github.com/yrmuq/seika-server/releases) for a specific version.

### Docker / Self-Hosting

#### First installation

Use a Linux host with Docker Engine and Docker Compose v2. Point a DNS record at the host. Allow TCP ports `80` and `443` for web traffic and TCP `7881` and UDP `7882` for media. HTTP/3 also uses UDP `443`.

Download the source archive for the chosen release. Keep the [Compose file](deploy/docker-compose.yml), [Caddyfile](deploy/caddy/Caddyfile) and [LiveKit configuration](deploy/livekit/livekit.yaml) together under `deploy/`. The server service uses the published image.

```yaml
image: ghcr.io/yrmuq/seika-server:${APP_TAG:-latest}
```

Create a private `deploy/.env` file for a new stack. Replace every placeholder with a distinct value. Use URL-safe passwords for PostgreSQL and Redis because Compose includes them in connection URLs.

```dotenv
SEIKA_DOMAIN=<public-hostname>
SEIKA_ROOT_PASSWORD=<administrator-password>
SEIKA_JWT_SECRET=<random-secret-at-least-32-characters>
SEIKA_STORAGE_KEY=<64-random-hex-characters>
POSTGRES_PASSWORD=<database-password>
REDIS_PASSWORD=<redis-password>
LIVEKIT_API_KEY=<livekit-key>
LIVEKIT_API_SECRET=<livekit-secret-at-least-32-characters>
# APP_TAG=<published-version-tag>
```

Run these commands from `deploy/`. To include the bundled notification relay, add `--profile ntfy` after `docker compose` for both commands.

```bash
docker compose pull
docker compose up -d
```

Open [the admin panel](http://127.0.0.1:8081) on the host or through an SSH tunnel. Sign in with the first administrator account and enroll an authenticator app. Create an invite and enter the public domain in a Seika client. On that domain, `/api/v1/health` reports the running version and `/api/v1/ready` checks database connectivity. See the [error catalog](docs/errors.md) for diagnostic codes.

#### Persistent data

| Container Path | Purpose |
|---|---|
| `/data/storage` | Encrypted local uploads and avatars. For S3, back up the bucket separately. |
| `/var/lib/postgresql` | PostgreSQL cluster, including the migration history. |
| `/data` in Redis | Append-only Redis state. |
| `/data` in Caddy | Certificates and private keys. |
| `/config` in Caddy | Persisted proxy configuration. |
| `/var/cache/ntfy` | Optional notification cache. |

#### Updating an existing stack

With `APP_TAG` unset, `docker compose pull` followed by `docker compose up -d` follows stable server releases, **including major versions**. To stay on a particular version, set `APP_TAG` to its full published tag. Keep the same Compose project name, credentials, storage key and volume names. Review the release’s deployment files separately. Pulling an image leaves local configuration files and pinned service versions unchanged.

The server applies database migrations on startup. PostgreSQL major upgrades require a separate migration or logical dump and restore. Older stacks may have mounted only a child data directory, leaving PostgreSQL 18 in an anonymous parent volume. Before replacing such a container, pause writes, verify the backup and inspect the existing mounts. Point `SEIKA_PG_VOLUME` at the volume containing `18/docker/PG_VERSION` or restore the backup into the intended volume before starting Seika. Check user and message counts before resuming writes. Keep the original volume until the restore is verified. Avoid `docker compose down -v`, which removes volumes.

---

## License & Attribution

Seika Server is licensed under the [GNU General Public License](LICENSE) (`GPL-3.0-or-later`).

| Component | Upstream | License | Integration Details |
|---|---|---|---|
| Inter | [rsms/inter](https://github.com/rsms/inter) | [`OFL-1.1`](admin-ui/OFL.txt) | Local typeface for the administration panel. |
| Lucide | [lucide-icons/lucide](https://github.com/lucide-icons/lucide) | [`ISC` and `MIT`](admin-ui/Lucide-LICENSE.txt) | Administration panel icons. |
| Axum | [tokio-rs/axum](https://github.com/tokio-rs/axum) | `MIT` | HTTP and WebSocket routing. |
| Tokio | [tokio-rs/tokio](https://github.com/tokio-rs/tokio) | `MIT` | Asynchronous runtime. |
| SQLx | [launchbadge/sqlx](https://github.com/launchbadge/sqlx) | `MIT OR Apache-2.0` | PostgreSQL driver and database migrations. |
| LiveKit Server | [livekit/livekit](https://github.com/livekit/livekit) | `Apache-2.0` | Media service for calls and screen sharing. |
| Caddy | [caddyserver/caddy](https://github.com/caddyserver/caddy) | `Apache-2.0` | HTTPS reverse proxy. |
| ntfy | [binwiederhier/ntfy](https://github.com/binwiederhier/ntfy) | `Apache-2.0 OR GPL-2.0-only` | Optional notification relay. |
