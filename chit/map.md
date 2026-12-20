# Module Map

- `src/main.rs` — Entrypoint wiring PostgreSQL, Redis, storage, push, public HTTP/WS listener, isolated admin listener, and background workers (vote finalizer, file TTL janitor).
- `src/config.rs` — Environment configuration loader and validator (domain, registration mode, security, storage, push, LiveKit, voting, webhooks).
- `src/errors.rs` — Permanent `SEIKA-SRV-xxxx` error codes and JSON HTTP error responses.
- `src/db.rs` — PostgreSQL pool, embedded SQL migrations, and `root` bootstrap.
- `src/auth.rs` — Argon2id hashing, JWT minting/verification, RFC 6238 TOTP, sliding-window rate limiter, and brute-force lockout.
- `src/storage.rs` — `StorageBackend` trait with AES-256-GCM encrypted local volume and SigV4 S3-compatible backend plus TTL cleanup.
- `src/livekit.rs` — LiveKit JWT access token generator and screen-share quality preset definitions.
- `src/push.rs` — `PushDispatcher` for ntfy, UnifiedPush and FCM HTTP v1. WebSockets use WsHub (FCM).
- `src/webhooks.rs` — SSRF-protected outbound HMAC-SHA256 webhook delivery for bot buttons and message events.
- `src/ws.rs` — Real-time WebSocket hub with optional Redis pub/sub fan-out for multi-instance scaling.
- `src/i18n.rs` — UTF-8 INI catalog loader (`languages/English.ini`, `languages/Russian.ini`) with BOM tolerance and English fallback.
- `src/routes/` — REST v1 handlers (`health`, `auth`, `users`, `chats`, `votes`, `bots`, `calls`, `admin`).
- `admin-ui/` — Standalone zero-bundler admin panel HTML/CSS/JS with live i18n and Light/Dark/System themes.
- `migrations/0001_initial.sql` — Initial domain-agnostic PostgreSQL schema.
- `migrations/0005_call_history.sql` and `src/routes/history.sql` — call connection intervals, per-recipient ring limits, and live and completed call cards accounting for reconnects.
- `deploy/` — Production `docker-compose.yml`, Caddyfile, and LiveKit configuration template.
- `migrations/0006_message_replies.sql` and `src/routes/messages.sql` — reply references, live quote previews and edit timestamps. Retire 0006 after rollout and baseline consolidation.
- `migrations/0007_push_installations.sql` — account-specific installation identity and UnifiedPush transport.
