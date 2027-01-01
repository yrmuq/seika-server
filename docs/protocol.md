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
- `GET /api/v1/chats`, `GET /api/v1/chats/discover?q=...`, `POST /api/v1/chats/direct`, `POST /api/v1/chats/group` — List/discover/create direct or group chats (`governance_mode: "owner" | "communist"`, `is_private` defaults to `true`).
- Group creation accepts a fresh UUIDv7 `client_id` per submission. Reuse it only to retry the same group. A repeated request returns the current group if the creator is still a member.
- `POST /api/v1/chats/:id/join` — Join a public group or a private group referenced by `from_message_id` share card.
- `POST /api/v1/chats/actions` — Batch per-member chat preferences (`mute` with `seconds` in `-1 | 0 | 3600 | 28800 | 86400`, `unread`, `open`, `delete`). Direct chats clear and hide history only for the caller; groups are left (or deleted if sole member).
- `GET /api/v1/chats/:id`, `PATCH /api/v1/chats/:id`, `POST /api/v1/chats/:id/avatar` — Inspect or (in `owner` mode) update group metadata.
- `POST /api/v1/chats/:id/members`, `DELETE /api/v1/chats/:id/members/:user_id`, `POST /api/v1/chats/:id/bots`, `DELETE /api/v1/chats/:id/bots/:bot_id` — Direct membership management (only `owner` mode).
- `POST /api/v1/chats/:id/leave` — Leave group. In `owner` mode, creator must pass `action: "transfer"` (`new_owner_id`), `action: "convert_communist"`, or `action: "delete"` (if sole member).
- `GET /api/v1/chats/:id/messages`, `POST /api/v1/chats/:id/messages` — Paginated history and message sending (`body`, `attachments`, `reply`, and validated `shares` group/bot cards).
- Message sends accept `expected_cleared_at` from the chat. Message edits via `PATCH /api/v1/chats/:id/messages/:message_id` accept `expected_edited_at` from the message. Use the exact timestamp or an empty string for a null timestamp. Omit the field for legacy behavior. A conflict returns HTTP 409 with `SEIKA-SRV-2011` for a cleared chat or `SEIKA-SRV-2010` for a changed message. Review the current state before sending again. A previously accepted send with the same receipt is acknowledged first.
- `POST /api/v1/chats/:id/read?through=<message UUID>` advances the reader to a visible message in this chat. Without `through` it uses the newest committed message. The response includes `ok` and the confirmed timestamp `at`. Retain fractional seconds and dismiss notifications only up to this boundary.
- A human direct chat with `peer_deleted: true` retains history. Posting or starting a call returns HTTP 410 (`SEIKA-SRV-2009`). Direct chats with bots remain writable.
- `DELETE /api/v1/chats/:id/messages/:message_id` removes a visible message from server history and broadcasts `message.deleted`. Members can delete their own messages. Bot owners can also delete a bot post in their own direct chat with that bot. This grants no editing rights or group moderation privileges.
- `GET /api/v1/chats/:id/votes`, `POST /api/v1/chats/:id/votes`, `POST /api/v1/votes/:id/options`, `POST /api/v1/votes/:id/cast` — Communist group voting (`add_member`, `remove_member`, `add_bot`, `remove_bot`, `change_name`, `change_avatar`, `change_privacy`).
- `POST /api/v1/chats/:id/call/start`, `POST /api/v1/chats/:id/call/join`, `POST /api/v1/chats/:id/call/leave`, `GET /api/v1/chats/:id/call` — Skype-style group/DM calls with LiveKit token minting and E2EE room key coordination.
- Connection-aware clients pass a fresh `connection` UUID when starting or joining and optionally a `call` UUID to pin an existing call. Confirm after media connects and refresh via `POST /api/v1/chats/:id/call/connected?call=…&connection=…`. Supply the same pair on leave. A second device has 90 seconds to confirm. Cancelling it preserves the first connection.
- `GET /api/v1/bots` (`?q=...&include_public=true`), `POST /api/v1/bots`, `PATCH /api/v1/bots/:id`, `DELETE /api/v1/bots/:id`, `POST /api/v1/bots/:id/avatar`, `POST /api/v1/bots/:id/open`, `POST /api/v1/bots/:id/reroll-token` — User-owned and public bot discovery (`is_private` defaults to `true`), DM opening (including via `from_message_id` share card), and full DM cleanup on bot delete.
- `POST /api/v1/webhooks/bot/:username_or_uuid` — Inbound bot webhook (`Authorization: Bearer <token>`) accepting JSON or `multipart/form-data` with required `title`, optional `client_id` (UUIDv7), `body`, `chat`, `attachments` (UUID[] or file parts), `image_url`, `image_file` (UUID or file part), link `buttons` (`sign`, `url`), `reply`, `priority` (`silent` | `normal` | `high` | `critical`), and `collapse`. Returns `{ id, chat, title, body, attachments, image_url, image_file, buttons, reply, created_at, push_queued, push_sent }`.
- `PUT /api/v1/push/device` — Register client push preference (`websocket` | `ntfy` | `firebase`) and device token/topic.

## Retries and delivery

Send a new UUIDv7 in `client_id` for each distinct bot post. Reuse it for retries to the same bot and chat, in JSON or multipart requests. The server returns the original post, or `{ id, chat, removed: true }` if deleted. Without a key each request creates a post. Human sends also support `client_id`.

`push_queued` indicates that a delivery was scheduled for at least one registered device. It does not confirm delivery. The queue survives restarts, checks the current preview, registration, mute and read state on each attempt and retries transient failures for up to 24 hours for messages or 30 seconds for calls. A delivery can repeat if the provider accepted it but the acknowledgement was lost. Deduplicate by message or call ID.

Bot `message.created` events include `priority`, `collapse` and `bypass_mute`. Both `GET /api/v1/chats/:id/messages` and its `?id=<message UUID>` lookup return these fields while the server instance remembers the post. Each instance holds up to 4,096 recent bot notification settings in memory for up to 24 hours, including events received through Redis. After restart, eviction or a missed event, a missing bot priority means unknown. Skip local notifications for those posts and for `silent` posts. A `critical` post can bypass mute only when `bypass_mute` is true. History checks that the owner allowed this at publication and still allows it.

## Bot tokens

Creating a bot or calling `POST /api/v1/bots/:id/reroll-token` as its owner returns the full `api_token` once. Save the complete value including `token_` in a credential store.

**Upgrade from the two-key format** — Migration 0009 revokes both previous credentials and preserves bots, chats and messages. Open each existing bot profile and issue a token before enabling the integration. A blank `token_prefix` means the bot cannot accept API requests yet.

### Bot messages

Use the full credential as a Bearer token in the HTTP Request node in `n8n`. Choose `POST` and use the bot's `webhook_path` on your Seika host. Rotation immediately revokes the old token. A bot can post to an existing chat only while it belongs to that chat. Omit `chat` to post to the owner's direct conversation with the bot.

Choose JSON for a text or link notification. For example, a deployment can send the following payload.

```json
{
  "title": "Deployment finished",
  "body": "Version **1.2.3** is live.\n[spoiler=\"Logs\"]All checks passed.[/spoiler]",
  "priority": "high",
  "collapse": "deploy-prod",
  "buttons": [
    { "sign": "Open release", "url": "https://example.org/releases/1.2.3" }
  ]
}
```

| Field | Constraints |
|---|---|
| `title` | Required. Use 1 to 256 characters after trimming. |
| `body` | Up to 16,000 UTF-8 bytes after trimming. |
| `chat`, `reply` | Optional UUIDs of the target chat and a message in that chat. |
| `client_id` | Optional UUIDv7 for [safe retries](#retries-and-delivery). |
| `attachments` | Up to 16 file IDs or uploaded files in total. |
| `image_url`, `image_file` | Supply an HTTP(S) URL or a file. Use either an upload or a UUID for `image_file`. |
| `buttons` | Up to 16 links, each with a `sign` of 1 to 64 characters and a `url`. Use a JSON string for this field in multipart requests. |
| `priority` | `silent`, `normal` (default), `high` or `critical`. Only owner-authorized critical notifications can bypass muting. |
| `collapse` | The server keeps the first 64 characters of the notification grouping key. |

Image and web button URLs must use HTTP or HTTPS, contain no credentials and fit within 2,048 bytes. Clients may block external images.

In the bot owner's direct chat only, a button can also use an absolute `file:///` URL such as `file:///mnt/nas/Film%2012.mkv`. Omit `chat` or specify the owner's bot chat ID. The same 2,048-byte limit applies. Use UTF-8 percent encoding for reserved characters. Hosts, empty or relative path components, encoded separators, control characters, queries and fragments are invalid. The server stores the link without opening the file. Other destinations reject the entire post with HTTP 403. Desktop asks before opening a file for the first time for each bot. Android hides local buttons and keeps web buttons.

Choose Form-Data for uploads. This example sends a poster image and an attachment in the same request.

```bash
curl --fail-with-body "https://${SEIKA_DOMAIN}/api/v1/webhooks/bot/${BOT_USERNAME}" \
  -H "Authorization: Bearer ${BOT_TOKEN}" \
  -F "title=Backup report" \
  -F "image_file=@poster.png" \
  -F "attachments=@backup.log"
```

Clients render Markdown (raw HTML is disabled) plus `[spoiler]...[/spoiler]`, `[spoiler="Title"]...[/spoiler]`, `[box]...[/box]` (single-line copyable raw text field: newlines become spaces, overflows scroll horizontally with a soft right-edge fade before the buttons and allow partial selection), and `[box]...[/hide]` (same field masked until revealed; scrolling and selection activate only when revealed).

## WebSocket (`/api/v1/ws?token=<access_token>`)

Server pushes JSON frames `{ "type": "...", "payload": { ... } }`:
- `message.created`, `message.updated`, `message.deleted` (deleted message `id` and `chat_id`)
- `chat.created`, `chat.updated`, `chat.member_joined`, `chat.member_left`, `chat.preferences`, `chat.typing`, `chat.read` (only when the boundary advances, with `chat_id`, `user_id`, `at`)
- `vote.created`, `vote.updated`, `vote.resolved`
- `call.ringing`, `call.participant_joined`, `call.participant_left`, `call.answered`, `call.stop_screen`, `call.ended`
- `presence.changed`, `profile.updated`
- `sync.required` asks the client to reload the chat list and active history from the server after missed updates or account removal.

## Isolated Admin Listener (`/admin/api/v1/*`)

Bound to `ADMIN_BIND_ADDR` only by default; requires `root` JWT with verified TOTP:
- `GET /admin/api/v1/overview`
- `GET/POST/PATCH/DELETE /admin/api/v1/users` (creation requires the same gender selection as registration)
- `GET/POST/DELETE /admin/api/v1/invites`
- `GET/DELETE /admin/api/v1/chats`, `GET/DELETE /admin/api/v1/bots`
- Chats, bots and invites support `q` for a literal substring search and `limit` from 1 to 100. To fetch the next page, send `before` and `before_id` together using the last row's exact URL-encoded `created_at` and `id`. Results are sorted by both fields descending.
- `GET /admin/api/v1/audit`
- `GET /admin/languages/:file` — Serves `English.ini` / `Russian.ini`.

Direct contacts receive `presence.changed` with `user_id`, `online`, `last_seen_at` and `last_seen_form`. The owner’s sessions receive `profile.updated` with the selected gender.
