# Seika Server Protocol v1

All identifiers are UUIDv7 strings. No domain names are persisted in database records; clients construct full asset URLs relative to their configured server origin.

## Core REST Endpoints (`/api/v1`)

- `GET /api/v1/health` — Liveness probe (`status`, `version`).
- `GET /api/v1/meta` — Public server capabilities (`protocol_version: 1`, `registration_mode`, `max_file_size_mb`, `file_ttl_days`, `push_modes`, `screen_presets`, `livekit_url`, `vote_min_membership_hours`, `vote_duration_hours`, `owner_transfer_active_days`).
- `POST /api/v1/auth/register` — Register user (`username`, `display_name`, `password`, required `gender` (`male`, `female`, `other`), optional `invite_code`). Returns `challenge_token` and `totp_uri` / `totp_secret` for mandatory TOTP setup.
- `POST /api/v1/auth/login` — Authenticate with password. Returns `challenge_token` (`totp_setup_required` or `totp_required`).
- `POST /api/v1/auth/totp/verify` — Complete TOTP enrollment or login challenge; returns `access_token`, `refresh_token`, and user profile.
- `POST /api/v1/auth/refresh` — Rotate refresh token and issue new access token.
- `POST /api/v1/auth/logout` — Revoke current refresh session.
- `GET /api/v1/users/me`, `PATCH /api/v1/users/me`, `POST /api/v1/users/me/password`, `POST /api/v1/users/me/avatar` — Self profile management. The owner can read or change `gender`. Direct chats supply `last_seen_form` (masculine, feminine or plural) for localized presence. Search and group members do not expose gender.
- `GET /api/v1/users` — Search/list active users.
- `GET /api/v1/users/:id/avatar`, `GET /api/v1/files/:id` — Authenticated relative media download.
- `POST /api/v1/files` — Multipart encrypted file upload (enforces `MAX_FILE_SIZE_MB` and `FILE_TTL_DAYS`).
- `GET /api/v1/chats`, `POST /api/v1/chats/direct`, `POST /api/v1/chats/group` — List/create direct or group chats (`governance_mode: "owner" | "communist"`).
- `GET /api/v1/chats/:id`, `PATCH /api/v1/chats/:id`, `POST /api/v1/chats/:id/avatar` — Inspect or (in `owner` mode) update group metadata.
- `POST /api/v1/chats/:id/members`, `DELETE /api/v1/chats/:id/members/:user_id`, `POST /api/v1/chats/:id/bots`, `DELETE /api/v1/chats/:id/bots/:bot_id` — Direct membership management (only `owner` mode).
- `POST /api/v1/chats/:id/leave` — Leave group. In `owner` mode, creator must pass `action: "transfer"` (`new_owner_id`), `action: "convert_communist"`, or `action: "delete"` (if sole member).
- `GET /api/v1/chats/:id/messages`, `POST /api/v1/chats/:id/messages` — Paginated history and message sending (text + attachments).
- `GET /api/v1/chats/:id/votes`, `POST /api/v1/chats/:id/votes`, `POST /api/v1/votes/:id/options`, `POST /api/v1/votes/:id/cast` — Communist group voting (`add_member`, `remove_member`, `add_bot`, `remove_bot`, `change_name`, `change_avatar`).
- `POST /api/v1/chats/:id/call/start`, `POST /api/v1/chats/:id/call/join`, `POST /api/v1/chats/:id/call/leave`, `GET /api/v1/chats/:id/call` — Skype-style group/DM calls with LiveKit token minting and E2EE room key coordination.
- `GET /api/v1/bots`, `POST /api/v1/bots`, `PATCH /api/v1/bots/:id`, `DELETE /api/v1/bots/:id`, `POST /api/v1/bots/:id/avatar`, `POST /api/v1/bots/:id/reroll-token`, `POST /api/v1/bots/:id/reroll-secret` — User-owned bot management.
- `POST /api/v1/webhooks/bot/:bot_id` — Inbound bot webhook (`Authorization: Bearer <token>`) supporting Markdown, interactive `buttons`, and `update_message_id`.
- `POST /api/v1/messages/:id/actions/:action_id` — Trigger interactive bot button -> signed HMAC-SHA256 outbound webhook (`X-Seika-Signature`, `X-Seika-Timestamp`, `X-Seika-Event: action_click`).
- `PUT /api/v1/push/device` — Register client push preference (`websocket` | `ntfy` | `firebase`) and device token/topic.

## WebSocket (`/api/v1/ws?token=<access_token>`)

Server pushes JSON frames `{ "type": "...", "payload": { ... } }`:
- `message.created`, `message.updated`
- `chat.created`, `chat.updated`, `chat.member_joined`, `chat.member_left`
- `vote.created`, `vote.updated`, `vote.resolved`
- `call.ringing`, `call.participant_joined`, `call.participant_left`, `call.ended`
- `presence.updated`

## Isolated Admin Listener (`/admin/api/v1/*`)

Bound to `ADMIN_BIND_ADDR` only by default; requires `root` JWT with verified TOTP:
- `GET /admin/api/v1/overview`
- `GET/POST/PATCH/DELETE /admin/api/v1/users` (creation requires the same gender selection as registration)
- `GET/POST/DELETE /admin/api/v1/invites`
- `GET/DELETE /admin/api/v1/chats`, `GET/DELETE /admin/api/v1/bots`
- `GET /admin/api/v1/audit`
- `GET /admin/languages/:file` — Serves `English.ini` / `Russian.ini`.

Direct contacts receive `presence.changed` with `user_id`, `online`, `last_seen_at` and `last_seen_form`. The owner’s sessions receive `profile.updated` with the selected gender.
