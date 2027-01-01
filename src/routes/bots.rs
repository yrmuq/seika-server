use axum::body::Body;
use axum::extract::{Multipart, Path, Request, State};
use axum::http::header::{AUTHORIZATION, CONTENT_TYPE};
use axum::http::{HeaderMap, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{Duration, Utc};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use uuid::Uuid;

use crate::auth::generate_random_token;
use crate::errors::{ApiError, ApiResult};
use crate::routes::users::{detect_image_mime, read_avatar_upload, sanitize_filename};
use crate::state::{AppState, AuthenticatedUser};
use crate::webhooks::{BotButton, validate_buttons, validate_http_url};

const TOKEN_PREFIX: &str = "token_";
const TOKEN_BYTES: usize = 32;

// RFC 2104 normalizes keys longer than 64 bytes to SHA-256(key) for HMAC-SHA256.
const _: () = assert!(TOKEN_PREFIX.len() + 2 * TOKEN_BYTES > 64);

pub(crate) fn issue_bot_token() -> (String, Vec<u8>, String) {
    let token = format!("{TOKEN_PREFIX}{}", generate_random_token(TOKEN_BYTES));
    let hash = Sha256::digest(token.as_bytes()).to_vec();
    let prefix = token[..TOKEN_PREFIX.len() + 5].to_owned();
    (token, hash, prefix)
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/v1/bots", get(list_my_bots).post(create_bot))
        .route(
            "/api/v1/bots/{id}",
            get(get_bot).patch(update_bot).delete(delete_bot),
        )
        .route(
            "/api/v1/bots/{id}/avatar",
            get(get_bot_avatar).post(upload_bot_avatar),
        )
        .route("/api/v1/bots/{id}/open", post(open_bot_chat))
        .route("/api/v1/bots/{id}/reroll-token", post(reroll_token))
        .route("/api/v1/webhooks/bot/{id}", post(inbound_bot_webhook))
}

#[derive(sqlx::FromRow)]
struct BotRow {
    id: Uuid,
    owner_id: Uuid,
    username: String,
    name: String,
    description: String,
    avatar_key: Option<String>,
    token_prefix: String,
    is_private: bool,
    critical_push: bool,
    created_at: chrono::DateTime<Utc>,
    updated_at: chrono::DateTime<Utc>,
}

fn serialize_bot(b: &BotRow, include_token: bool) -> serde_json::Value {
    let mut val = serde_json::json!({
        "id": b.id,
        "owner_id": b.owner_id,
        "username": b.username,
        "name": b.name,
        "description": b.description,
        "avatar_url": b.avatar_key.as_ref().map(|_| format!("/api/v1/bots/{}/avatar", b.id)),
        "webhook_path": format!("/api/v1/webhooks/bot/{}", b.username),
        "is_private": b.is_private,
        "critical_push": b.critical_push,
        "created_at": b.created_at,
        "updated_at": b.updated_at,
    });
    if include_token {
        val["token_prefix"] = serde_json::json!(b.token_prefix);
    }
    val
}

fn validate_bot_username(raw: &str) -> ApiResult<String> {
    let u = raw.trim().to_ascii_lowercase();
    if u.len() < 2 || u.len() > 32 {
        return Err(ApiError::validation(
            "Bot login must be 2..32 ASCII characters (a-z, 0-9, -, _)",
        ));
    }
    if !u
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
    {
        return Err(ApiError::validation(
            "Bot login may only contain Latin letters, digits, '-' and '_'",
        ));
    }
    Ok(u)
}

#[derive(Deserialize, Default)]
struct ListBotsQuery {
    q: Option<String>,
    include_public: Option<bool>,
}

pub(super) async fn has_shared_access(
    db: impl sqlx::PgExecutor<'_>,
    user_id: Uuid,
    kind: &str,
    target_id: Uuid,
    from_message_id: Option<Uuid>,
) -> ApiResult<bool> {
    let needle = serde_json::json!([{"kind": kind, "id": target_id}]);
    let ok: bool = sqlx::query_scalar(
        "SELECT EXISTS (
            SELECT 1 FROM messages m
            JOIN chat_members cm ON cm.chat_id = m.chat_id AND cm.user_id = $1
            WHERE ($2::uuid IS NULL OR m.id = $2)
              AND (cm.cleared_at IS NULL OR m.created_at > cm.cleared_at)
              AND m.shares @> $3::jsonb
        )",
    )
    .bind(user_id)
    .bind(from_message_id)
    .bind(needle)
    .fetch_one(db)
    .await?;
    Ok(ok)
}

async fn list_my_bots(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
    axum::extract::Query(query): axum::extract::Query<ListBotsQuery>,
) -> ApiResult<Json<Vec<serde_json::Value>>> {
    let pattern = format!(
        "%{}%",
        query.q.as_deref().unwrap_or("").trim().to_ascii_lowercase()
    );
    let include_public = query.include_public.unwrap_or(false);
    let rows: Vec<BotRow> = if include_public {
        sqlx::query_as(
            "SELECT id, owner_id, username, name, description, avatar_key, token_prefix,
                    is_private, critical_push, created_at, updated_at
             FROM bots
             WHERE (owner_id = $1 OR is_private = FALSE)
               AND (LOWER(name) LIKE $2 OR LOWER(username) LIKE $2)
             ORDER BY (owner_id = $1) DESC, LOWER(name) ASC
             LIMIT 100",
        )
        .bind(auth.id)
        .bind(&pattern)
        .fetch_all(&state.db)
        .await?
    } else {
        sqlx::query_as(
            "SELECT id, owner_id, username, name, description, avatar_key, token_prefix,
                    is_private, critical_push, created_at, updated_at
             FROM bots
             WHERE owner_id = $1
               AND (LOWER(name) LIKE $2 OR LOWER(username) LIKE $2)
             ORDER BY created_at DESC",
        )
        .bind(auth.id)
        .bind(&pattern)
        .fetch_all(&state.db)
        .await?
    };

    Ok(Json(
        rows.iter()
            .map(|b| serialize_bot(b, b.owner_id == auth.id || auth.is_root))
            .collect(),
    ))
}

#[derive(Deserialize)]
struct CreateBotRequest {
    #[serde(default)]
    username: String,
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default = "default_true")]
    is_private: bool,
    #[serde(default)]
    critical_push: bool,
}

fn default_true() -> bool {
    true
}

fn default_bot_login(id: Uuid) -> String {
    // UUIDv7 starts with a timestamp. Only use the random suffix for public logins.
    format!("bot_{}", &id.simple().to_string()[20..])
}

async fn create_bot(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
    Json(req): Json<CreateBotRequest>,
) -> ApiResult<Json<serde_json::Value>> {
    let name = req.name.trim();
    if name.is_empty() || name.chars().count() > 64 {
        return Err(ApiError::validation("Bot name must be 1..64 characters"));
    }
    let bot_id = Uuid::now_v7();
    let username = if req.username.trim().is_empty() {
        default_bot_login(bot_id)
    } else {
        validate_bot_username(&req.username)?
    };

    let taken: Option<(Uuid,)> =
        sqlx::query_as("SELECT id FROM bots WHERE LOWER(username) = LOWER($1)")
            .bind(&username)
            .fetch_optional(&state.db)
            .await?;
    if taken.is_some() {
        return Err(ApiError::validation("Bot login is already taken"));
    }

    let (api_token, api_token_hash, token_prefix) = issue_bot_token();
    sqlx::query(
        "INSERT INTO bots (id, owner_id, username, name, description, api_token_hash, token_prefix,
                           is_private, critical_push)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
    )
    .bind(bot_id)
    .bind(auth.id)
    .bind(&username)
    .bind(name)
    .bind(req.description.trim())
    .bind(&api_token_hash)
    .bind(&token_prefix)
    .bind(req.is_private)
    .bind(req.critical_push)
    .execute(&state.db)
    .await?;

    let bot: BotRow = sqlx::query_as(
        "SELECT id, owner_id, username, name, description, avatar_key, token_prefix,
                is_private, critical_push, created_at, updated_at
         FROM bots WHERE id = $1",
    )
    .bind(bot_id)
    .fetch_one(&state.db)
    .await?;

    let dm_chat_id = ensure_user_bot_dm(&state.db, bot.id, auth.id, &bot.name).await?;

    let mut out = serialize_bot(&bot, true);
    out["api_token"] = serde_json::json!(api_token);
    out["dm_chat_id"] = serde_json::json!(dm_chat_id);
    Ok(Json(out))
}

#[derive(Deserialize, Default)]
struct OpenBotRequest {
    from_message_id: Option<Uuid>,
}

async fn open_bot_chat(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
    Path(bot_id): Path<Uuid>,
    body: Option<Json<OpenBotRequest>>,
) -> ApiResult<Json<serde_json::Value>> {
    let row: Option<(Uuid, String, bool)> =
        sqlx::query_as("SELECT owner_id, name, is_private FROM bots WHERE id = $1")
            .bind(bot_id)
            .fetch_optional(&state.db)
            .await?;
    let (owner_id, name, is_private) = row.ok_or_else(|| ApiError::not_found("Bot not found"))?;
    let from_message_id = body.and_then(|Json(req)| req.from_message_id);
    let allowed = owner_id == auth.id
        || !is_private
        || (from_message_id.is_some()
            && has_shared_access(&state.db, auth.id, "bot", bot_id, from_message_id).await?);
    if !allowed {
        return Err(ApiError::forbidden("This bot is private"));
    }
    let chat = ensure_user_bot_dm(&state.db, bot_id, auth.id, &name).await?;
    super::chats::restore_chat(&state, auth.id, chat).await?;
    Ok(Json(serde_json::json!({"id": chat})))
}

async fn ensure_user_bot_dm(
    db: &sqlx::PgPool,
    bot_id: Uuid,
    user_id: Uuid,
    bot_name: &str,
) -> ApiResult<Uuid> {
    let direct_key = format!("bot:{bot_id}:{user_id}");
    let mut tx = db.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,0))")
        .bind(&direct_key)
        .execute(&mut *tx)
        .await?;
    if let Some((chat_id,)) =
        sqlx::query_as::<_, (Uuid,)>("SELECT id FROM chats WHERE direct_key = $1")
            .bind(&direct_key)
            .fetch_optional(&mut *tx)
            .await?
    {
        return Ok(chat_id);
    }

    let chat_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO chats (id, kind, name, governance_mode, direct_key)
         VALUES ($1, 'direct', $2, 'direct', $3)",
    )
    .bind(chat_id)
    .bind(bot_name)
    .bind(&direct_key)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO chat_members (chat_id, user_id, is_founder) VALUES ($1, $2, TRUE) ON CONFLICT DO NOTHING",
    )
    .bind(chat_id)
    .bind(user_id)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO chat_bots (chat_id, bot_id, added_by) VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
    )
    .bind(chat_id)
    .bind(bot_id)
    .bind(user_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(chat_id)
}

async fn get_bot(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
    Path(bot_id): Path<Uuid>,
) -> ApiResult<Json<serde_json::Value>> {
    let bot: BotRow = sqlx::query_as(
        "SELECT id, owner_id, username, name, description, avatar_key, token_prefix,
                is_private, critical_push, created_at, updated_at
         FROM bots WHERE id = $1",
    )
    .bind(bot_id)
    .fetch_optional(&state.db)
    .await?
    .ok_or_else(|| ApiError::not_found("Bot not found"))?;
    Ok(Json(serialize_bot(
        &bot,
        bot.owner_id == auth.id || auth.is_root,
    )))
}

#[derive(Deserialize)]
struct UpdateBotRequest {
    username: Option<String>,
    name: Option<String>,
    description: Option<String>,
    is_private: Option<bool>,
    critical_push: Option<bool>,
}

async fn update_bot(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
    Path(bot_id): Path<Uuid>,
    Json(req): Json<UpdateBotRequest>,
) -> ApiResult<Json<serde_json::Value>> {
    let bot: BotRow = sqlx::query_as(
        "SELECT id, owner_id, username, name, description, avatar_key, token_prefix,
                is_private, critical_push, created_at, updated_at
         FROM bots WHERE id = $1",
    )
    .bind(bot_id)
    .fetch_optional(&state.db)
    .await?
    .ok_or_else(|| ApiError::not_found("Bot not found"))?;

    if bot.owner_id != auth.id && !auth.is_root {
        return Err(ApiError::forbidden(
            "Only the bot owner can update this bot",
        ));
    }

    let username = match req.username {
        Some(u) => {
            let valid = validate_bot_username(&u)?;
            let taken: Option<(Uuid,)> = sqlx::query_as(
                "SELECT id FROM bots WHERE LOWER(username) = LOWER($1) AND id <> $2",
            )
            .bind(&valid)
            .bind(bot_id)
            .fetch_optional(&state.db)
            .await?;
            if taken.is_some() {
                return Err(ApiError::validation("Bot login is already taken"));
            }
            valid
        }
        None => bot.username,
    };

    let name = match req.name {
        Some(n) => {
            let t = n.trim().to_string();
            if t.is_empty() || t.chars().count() > 64 {
                return Err(ApiError::validation("Bot name must be 1..64 characters"));
            }
            t
        }
        None => bot.name,
    };
    let description = req.description.unwrap_or(bot.description);

    sqlx::query(
        "UPDATE bots
         SET username = $1, name = $2, description = $3, is_private = $4,
             critical_push = $5, updated_at = NOW()
         WHERE id = $6",
    )
    .bind(&username)
    .bind(&name)
    .bind(description.trim())
    .bind(req.is_private.unwrap_or(bot.is_private))
    .bind(req.critical_push.unwrap_or(bot.critical_push))
    .bind(bot_id)
    .execute(&state.db)
    .await?;

    let direct_prefix = format!("bot:{bot_id}:%");
    let _ = sqlx::query("UPDATE chats SET name = $1, updated_at = NOW() WHERE direct_key LIKE $2")
        .bind(&name)
        .bind(&direct_prefix)
        .execute(&state.db)
        .await;

    get_bot(State(state), AuthenticatedUser(auth), Path(bot_id)).await
}

pub(super) struct RemovedBot {
    affected: Vec<(Uuid, Uuid)>,
}
pub(super) async fn remove_bot(db: &mut sqlx::PgConnection, bot_id: Uuid) -> ApiResult<RemovedBot> {
    let avatar: Option<String> =
        sqlx::query_scalar("SELECT avatar_key FROM bots WHERE id=$1 FOR UPDATE")
            .bind(bot_id)
            .fetch_optional(&mut *db)
            .await?
            .ok_or_else(|| ApiError::not_found("Bot not found"))?;
    let prefix = format!("bot:{bot_id}:%");
    let affected=sqlx::query_as("SELECT c.id,cm.user_id FROM chats c JOIN chat_members cm ON cm.chat_id=c.id WHERE c.direct_key LIKE $1")
        .bind(&prefix).fetch_all(&mut *db).await?;
    let ids: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM chats WHERE direct_key LIKE $1 ORDER BY id")
            .bind(&prefix)
            .fetch_all(&mut *db)
            .await?;
    for id in ids {
        super::chats::delete_locked(db, id).await?;
    }
    if let Some(key) = avatar {
        super::users::retire_avatar(db, &key).await?;
    }
    sqlx::query("DELETE FROM bots WHERE id=$1")
        .bind(bot_id)
        .execute(db)
        .await?;
    Ok(RemovedBot { affected })
}

pub(super) async fn notify_removed(state: &AppState, removed: RemovedBot) {
    for (chat_id, user_id) in removed.affected {
        state
            .ws
            .broadcast_to(
                &[user_id],
                "chat.preferences",
                serde_json::json!({"chat_ids":[chat_id],"action":"delete"}),
            )
            .await;
    }
}

async fn delete_bot(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
    Path(bot_id): Path<Uuid>,
) -> ApiResult<Json<serde_json::Value>> {
    let row: Option<(Uuid, Option<String>)> =
        sqlx::query_as("SELECT owner_id, avatar_key FROM bots WHERE id = $1")
            .bind(bot_id)
            .fetch_optional(&state.db)
            .await?;
    let (owner_id, _) = row.ok_or_else(|| ApiError::not_found("Bot not found"))?;
    if owner_id != auth.id && !auth.is_root {
        return Err(ApiError::forbidden(
            "Only the bot owner can delete this bot",
        ));
    }
    let mut tx = state.db.begin().await?;
    let removed = remove_bot(&mut tx, bot_id).await?;
    tx.commit().await?;
    notify_removed(&state, removed).await;
    Ok(Json(serde_json::json!({ "status": "deleted" })))
}

async fn upload_bot_avatar(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
    Path(bot_id): Path<Uuid>,
    mut multipart: Multipart,
) -> ApiResult<Json<serde_json::Value>> {
    let row: Option<(Uuid, Option<String>)> =
        sqlx::query_as("SELECT owner_id, avatar_key FROM bots WHERE id = $1")
            .bind(bot_id)
            .fetch_optional(&state.db)
            .await?;
    let (owner_id, _) = row.ok_or_else(|| ApiError::not_found("Bot not found"))?;
    if owner_id != auth.id && !auth.is_root {
        return Err(ApiError::forbidden(
            "Only the bot owner can update the bot avatar",
        ));
    }

    let (bytes, _ct) = read_avatar_upload(&mut multipart).await?;
    let key = format!("avatars/bot-{bot_id}-{}.img", Uuid::now_v7());
    state.storage.put(&key, &bytes).await?;

    let mut tx = state.db.begin().await?;
    let old: Option<(Option<String>,)> =
        sqlx::query_as("SELECT avatar_key FROM bots WHERE id=$1 FOR UPDATE")
            .bind(bot_id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some((old,)) = old else {
        super::users::retire_avatar(&mut tx, &key).await?;
        tx.commit().await?;
        return Err(ApiError::not_found("Bot not found"));
    };
    sqlx::query("UPDATE bots SET avatar_key=$1,updated_at=clock_timestamp() WHERE id=$2")
        .bind(&key)
        .bind(bot_id)
        .execute(&mut *tx)
        .await?;
    if let Some(old) = old {
        super::users::retire_avatar(&mut tx, &old).await?;
    }
    tx.commit().await?;
    Ok(Json(serde_json::json!({
        "avatar_url": format!("/api/v1/bots/{bot_id}/avatar")
    })))
}

async fn get_bot_avatar(
    State(state): State<AppState>,
    AuthenticatedUser(_auth): AuthenticatedUser,
    Path(bot_id): Path<Uuid>,
) -> ApiResult<Response<Body>> {
    let row: Option<(Option<String>,)> =
        sqlx::query_as("SELECT avatar_key FROM bots WHERE id = $1")
            .bind(bot_id)
            .fetch_optional(&state.db)
            .await?;
    let key = row
        .and_then(|(k,)| k)
        .ok_or_else(|| ApiError::not_found("Bot avatar not found"))?;
    let bytes = state.storage.get(&key).await?;
    Response::builder()
        .header(CONTENT_TYPE, detect_image_mime(&bytes))
        .body(Body::from(bytes))
        .map_err(|_| ApiError::internal("Failed to build avatar response"))
}

async fn reroll_token(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
    Path(bot_id): Path<Uuid>,
) -> ApiResult<Json<serde_json::Value>> {
    let row: Option<(Uuid,)> = sqlx::query_as("SELECT owner_id FROM bots WHERE id = $1")
        .bind(bot_id)
        .fetch_optional(&state.db)
        .await?;
    let (owner_id,) = row.ok_or_else(|| ApiError::not_found("Bot not found"))?;
    if owner_id != auth.id && !auth.is_root {
        return Err(ApiError::forbidden(
            "Only the bot owner can reroll the token",
        ));
    }

    let (api_token, api_token_hash, token_prefix) = issue_bot_token();
    sqlx::query(
        "UPDATE bots SET api_token_hash = $1, token_prefix = $2, updated_at = NOW() WHERE id = $3",
    )
    .bind(&api_token_hash)
    .bind(&token_prefix)
    .bind(bot_id)
    .execute(&state.db)
    .await?;

    Ok(Json(serde_json::json!({
        "bot_id": bot_id,
        "api_token": api_token,
        "token_prefix": token_prefix,
    })))
}

struct AuthBot {
    id: Uuid,
    owner_id: Uuid,
    name: String,
}

async fn authenticate_bot(
    state: &AppState,
    bot_ref: &str,
    headers: &HeaderMap,
) -> ApiResult<AuthBot> {
    state.guard.check_rate(&format!("webhook:{bot_ref}"))?;

    let token = headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .filter(|v| v.starts_with(TOKEN_PREFIX) && v.len() == TOKEN_PREFIX.len() + TOKEN_BYTES * 2)
        .ok_or_else(ApiError::invalid_bot_token)?;

    #[derive(sqlx::FromRow)]
    struct AuthRow {
        id: Uuid,
        owner_id: Uuid,
        name: String,
        api_token_hash: Vec<u8>,
    }

    let row: Option<AuthRow> = if let Ok(uuid) = Uuid::parse_str(bot_ref.trim()) {
        sqlx::query_as(
            "SELECT id, owner_id, name, api_token_hash
             FROM bots WHERE api_token_hash IS NOT NULL AND id = $1",
        )
        .bind(uuid)
        .fetch_optional(&state.db)
        .await?
    } else {
        sqlx::query_as(
            "SELECT id, owner_id, name, api_token_hash
             FROM bots WHERE api_token_hash IS NOT NULL AND LOWER(username) = LOWER($1)",
        )
        .bind(bot_ref.trim())
        .fetch_optional(&state.db)
        .await?
    };
    let row = row.ok_or_else(ApiError::invalid_bot_token)?;
    let provided_hash = Sha256::digest(token.as_bytes());
    if !bool::from(provided_hash[..].ct_eq(&row.api_token_hash)) {
        return Err(ApiError::invalid_bot_token());
    }
    Ok(AuthBot {
        id: row.id,
        owner_id: row.owner_id,
        name: row.name,
    })
}

async fn resolve_bot_chat(
    state: &AppState,
    bot: &AuthBot,
    chat: Option<Uuid>,
    owner_only: bool,
) -> ApiResult<Uuid> {
    if let Some(cid) = chat {
        let owner_dm: Option<bool> = sqlx::query_scalar(
            "SELECT c.kind='direct' AND c.direct_key IS NOT DISTINCT FROM $3
                FROM chat_bots cb JOIN chats c ON c.id=cb.chat_id
                WHERE cb.chat_id=$1 AND cb.bot_id=$2",
        )
        .bind(cid)
        .bind(bot.id)
        .bind(format!("bot:{}:{}", bot.id, bot.owner_id))
        .fetch_optional(&state.db)
        .await?;
        if owner_dm.is_none() {
            return Err(ApiError::bot_forbidden(
                "Bot has not been added to the target chat",
            ));
        }
        if owner_only && owner_dm != Some(true) {
            return Err(ApiError::bot_forbidden(
                "Local file buttons are restricted to the bot owner's direct chat",
            ));
        }
        return Ok(cid);
    }
    ensure_user_bot_dm(&state.db, bot.id, bot.owner_id, &bot.name).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InboundWebhookRequest {
    client_id: Option<Uuid>,
    title: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    chat: Option<Uuid>,
    #[serde(default)]
    attachments: Vec<Uuid>,
    #[serde(default)]
    image_url: Option<String>,
    #[serde(default)]
    image_file: Option<Uuid>,
    #[serde(default)]
    buttons: Vec<BotButton>,
    #[serde(default)]
    reply: Option<Uuid>,
    #[serde(default)]
    priority: Option<String>,
    #[serde(default)]
    collapse: Option<String>,
}

struct PendingUpload {
    filename: String,
    content_type: String,
    bytes: Vec<u8>,
}

fn match_spoiler_open(src: &str, start: usize) -> Option<(Option<String>, usize)> {
    let rest = src.get(start..)?;
    if rest.len() < "[spoiler]".len() || !rest.as_bytes()[..8].eq_ignore_ascii_case(b"[spoiler") {
        return None;
    }
    let after = &rest[8..];
    if after.starts_with(']') {
        return Some((None, start + 9));
    }
    if let Some(titled) = after.strip_prefix("=\"") {
        let end = titled.find("\"]")?;
        let raw_title = &titled[..end];
        if raw_title.contains('\n') {
            return None;
        }
        let clean = raw_title.trim();
        let title = (!clean.is_empty()).then(|| clean.to_owned());
        return Some((title, start + 8 + 2 + end + 2));
    }
    None
}

fn find_spoiler_close(src: &str, from: usize) -> Option<usize> {
    let bytes = src.as_bytes();
    let close = b"[/spoiler]";
    let mut i = from;
    let mut in_fence = false;
    let mut in_inline = false;
    while i < bytes.len() {
        if !in_inline && bytes[i..].starts_with(b"```") {
            in_fence = !in_fence;
            i += 3;
            continue;
        }
        if !in_fence && bytes[i] == b'`' {
            in_inline = !in_inline;
            i += 1;
            continue;
        }
        if !in_fence
            && !in_inline
            && i + close.len() <= bytes.len()
            && bytes[i..i + close.len()].eq_ignore_ascii_case(close)
        {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn find_box_close(src: &str, from: usize) -> Option<(usize, usize, bool)> {
    let bytes = src.as_bytes();
    let close_box = b"[/box]";
    let close_hide = b"[/hide]";
    let mut i = from;
    while i < bytes.len() {
        if bytes[i] == b'[' {
            if i + close_box.len() <= bytes.len()
                && bytes[i..i + close_box.len()].eq_ignore_ascii_case(close_box)
            {
                return Some((i, i + close_box.len(), false));
            }
            if i + close_hide.len() <= bytes.len()
                && bytes[i..i + close_hide.len()].eq_ignore_ascii_case(close_hide)
            {
                return Some((i, i + close_hide.len(), true));
            }
        }
        i += 1;
    }
    None
}

pub(super) fn quote_preview(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    plain_push_preview(text, "").chars().take(240).collect()
}

pub(crate) fn plain_push_preview(body: &str, title: &str) -> String {
    let raw = if !body.trim().is_empty() {
        body
    } else if !title.trim().is_empty() {
        title
    } else {
        "Attachment"
    };
    let bytes = raw.as_bytes();
    let box_open = b"[box]";
    let mut out = String::with_capacity(raw.len());
    let mut last = 0;
    let mut i = 0;
    let mut in_fence = false;
    let mut in_inline = false;
    while i < bytes.len() {
        if !in_inline && bytes[i..].starts_with(b"```") {
            in_fence = !in_fence;
            i += 3;
            continue;
        }
        if !in_fence && bytes[i] == b'`' {
            in_inline = !in_inline;
            i += 1;
            continue;
        }
        if !in_fence && !in_inline && bytes[i] == b'[' {
            if i + box_open.len() <= bytes.len()
                && bytes[i..i + box_open.len()].eq_ignore_ascii_case(box_open)
                && let Some((close_at, next_i, hidden)) = find_box_close(raw, i + box_open.len())
            {
                out.push_str(&raw[last..i].replace(['*', '`', '_'], ""));
                if hidden {
                    out.push_str("Hidden");
                } else {
                    let flat = raw[i + box_open.len()..close_at]
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ");
                    out.push_str(&flat);
                }
                i = next_i;
                last = i;
                continue;
            }
            if let Some((label, body_start)) = match_spoiler_open(raw, i)
                && let Some(close_at) = find_spoiler_close(raw, body_start)
            {
                out.push_str(&raw[last..i].replace(['*', '`', '_'], ""));
                out.push_str(label.as_deref().unwrap_or("Spoiler"));
                i = close_at + "[/spoiler]".len();
                last = i;
                continue;
            }
        }
        i += 1;
    }
    if last < raw.len() {
        out.push_str(&raw[last..].replace(['*', '`', '_'], ""));
    }
    let normalized = out.replace("\r\n", "\n").replace('\r', "\n");
    let mut lines: Vec<String> = Vec::new();
    let mut prev_blank = true;
    for raw_line in normalized.split('\n') {
        let line = raw_line.split_whitespace().collect::<Vec<_>>().join(" ");
        if line.is_empty() {
            if !prev_blank {
                lines.push(String::new());
                prev_blank = true;
            }
        } else {
            lines.push(line);
            prev_blank = false;
        }
    }
    while lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    lines.join("\n").chars().take(500).collect()
}

async fn store_bot_file(
    state: &AppState,
    bot_id: Uuid,
    chat_id: Uuid,
    upload: PendingUpload,
) -> ApiResult<Uuid> {
    let file_id = Uuid::now_v7();
    let storage_key = format!("files/{file_id}");
    let size = upload.bytes.len();
    state.storage.put_owned(&storage_key, upload.bytes).await?;

    let expires_at = if state.config.file_ttl_days > 0 {
        Some(Utc::now() + Duration::days(state.config.file_ttl_days as i64))
    } else {
        None
    };

    let result=sqlx::query(
        "INSERT INTO files (id, uploader_id, uploader_bot_id, chat_id, storage_key, filename, content_type, size_bytes, expires_at)
         VALUES ($1, NULL, $2, $3, $4, $5, $6, $7, $8)",
    )
    .bind(file_id)
    .bind(bot_id)
    .bind(chat_id)
    .bind(&storage_key)
    .bind(&upload.filename)
    .bind(&upload.content_type)
    .bind(size as i64)
    .bind(expires_at)
    .execute(&state.db)
    .await;
    if let Err(e) = result {
        let _ = state.storage.delete(&storage_key).await;
        return Err(e.into());
    }

    Ok(file_id)
}

async fn load_bot_attachments(
    db: &mut sqlx::PgConnection,
    bot_id: Uuid,
    chat_id: Uuid,
    ids: &[Uuid],
) -> ApiResult<Vec<serde_json::Value>> {
    if ids.is_empty() {
        return Ok(vec![]);
    }
    let rows: Vec<serde_json::Value> = sqlx::query_scalar(
        "SELECT jsonb_build_object('id',id,'filename',filename,'content_type',content_type,
         'size_bytes',size_bytes,'url','/api/v1/files/'||id::text)
         FROM files
         WHERE id = ANY($1) AND uploader_bot_id = $2 AND chat_id = $3
           AND (expires_at IS NULL OR expires_at > clock_timestamp())
         ORDER BY array_position($1, id)",
    )
    .bind(ids)
    .bind(bot_id)
    .bind(chat_id)
    .fetch_all(db)
    .await?;
    if rows.len() != ids.len() {
        return Err(ApiError::validation(
            "Invalid, duplicate, expired or unauthorized bot attachment",
        ));
    }
    Ok(rows)
}

async fn verify_bot_image_file(
    db: &mut sqlx::PgConnection,
    bot_id: Uuid,
    chat_id: Uuid,
    file_id: Uuid,
) -> ApiResult<()> {
    let ok: Option<(Uuid,)> = sqlx::query_as(
        "SELECT id FROM files
         WHERE id = $1 AND uploader_bot_id = $2 AND chat_id = $3
           AND (expires_at IS NULL OR expires_at > clock_timestamp())",
    )
    .bind(file_id)
    .bind(bot_id)
    .bind(chat_id)
    .fetch_optional(db)
    .await?;
    if ok.is_none() {
        return Err(ApiError::validation(
            "Invalid, expired or unauthorized image_file",
        ));
    }
    Ok(())
}

async fn parse_multipart_webhook(
    state: &AppState,
    mut multipart: Multipart,
) -> ApiResult<(
    InboundWebhookRequest,
    Vec<PendingUpload>,
    Option<PendingUpload>,
)> {
    let mut client_id = None;
    let mut title: Option<String> = None;
    let mut body: Option<String> = None;
    let mut chat: Option<Uuid> = None;
    let mut reply: Option<Uuid> = None;
    let mut priority: Option<String> = None;
    let mut collapse: Option<String> = None;
    let mut image_url: Option<String> = None;
    let mut image_file: Option<Uuid> = None;
    let mut image_upload: Option<PendingUpload> = None;
    let mut buttons: Vec<BotButton> = Vec::new();
    let mut attachment_ids: Vec<Uuid> = Vec::new();
    let mut attachment_uploads: Vec<PendingUpload> = Vec::new();

    let max_bytes = state.config.max_file_size_bytes();

    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|e| ApiError::file_rejected(format!("Multipart error: {e}")))?
    {
        let name = field.name().unwrap_or_default().to_owned();
        match name.as_str() {
            "client_id" => {
                let text = field
                    .text()
                    .await
                    .map_err(|_| ApiError::validation("Invalid client_id field"))?;
                client_id = Some(
                    Uuid::parse_str(text.trim())
                        .map_err(|_| ApiError::validation("Invalid client_id UUID"))?,
                );
            }
            "title" => {
                title = Some(
                    field
                        .text()
                        .await
                        .map_err(|_| ApiError::validation("Invalid title field"))?,
                );
            }
            "body" => {
                body = Some(
                    field
                        .text()
                        .await
                        .map_err(|_| ApiError::validation("Invalid body field"))?,
                );
            }
            "chat" => {
                let text = field
                    .text()
                    .await
                    .map_err(|_| ApiError::validation("Invalid chat field"))?;
                if !text.trim().is_empty() {
                    chat = Some(
                        Uuid::parse_str(text.trim())
                            .map_err(|_| ApiError::validation("Invalid chat UUID"))?,
                    );
                }
            }
            "reply" => {
                let text = field
                    .text()
                    .await
                    .map_err(|_| ApiError::validation("Invalid reply field"))?;
                if !text.trim().is_empty() {
                    reply = Some(
                        Uuid::parse_str(text.trim())
                            .map_err(|_| ApiError::validation("Invalid reply UUID"))?,
                    );
                }
            }
            "priority" => {
                let text = field
                    .text()
                    .await
                    .map_err(|_| ApiError::validation("Invalid priority field"))?;
                if !text.trim().is_empty() {
                    priority = Some(text);
                }
            }
            "collapse" => {
                let text = field
                    .text()
                    .await
                    .map_err(|_| ApiError::validation("Invalid collapse field"))?;
                if !text.trim().is_empty() {
                    collapse = Some(text);
                }
            }
            "image_url" => {
                let text = field
                    .text()
                    .await
                    .map_err(|_| ApiError::validation("Invalid image_url field"))?;
                if !text.trim().is_empty() {
                    image_url = Some(text);
                }
            }
            "buttons" => {
                let text = field
                    .text()
                    .await
                    .map_err(|_| ApiError::validation("Invalid buttons field"))?;
                if !text.trim().is_empty() {
                    buttons = serde_json::from_str(text.trim())
                        .map_err(|e| ApiError::validation(format!("Invalid buttons JSON: {e}")))?;
                }
            }
            "image_file" => {
                if field.file_name().is_some() {
                    let filename = sanitize_filename(field.file_name().unwrap_or("image.bin"));
                    let content_type = field.content_type().map(str::to_owned);
                    let data = super::users::bounded_field(field, max_bytes).await?;
                    let ct = content_type.unwrap_or_else(|| {
                        mime_guess::from_path(&filename)
                            .first_or_octet_stream()
                            .to_string()
                    });
                    image_upload = Some(PendingUpload {
                        filename,
                        content_type: ct,
                        bytes: data,
                    });
                } else {
                    let text = field
                        .text()
                        .await
                        .map_err(|_| ApiError::validation("Invalid image_file field"))?;
                    if !text.trim().is_empty() {
                        image_file = Some(
                            Uuid::parse_str(text.trim())
                                .map_err(|_| ApiError::validation("Invalid image_file UUID"))?,
                        );
                    }
                }
            }
            "attachments" | "file" => {
                if field.file_name().is_some() {
                    let filename = sanitize_filename(field.file_name().unwrap_or("upload.bin"));
                    let content_type = field.content_type().map(str::to_owned);
                    let data = super::users::bounded_field(field, max_bytes).await?;
                    let ct = content_type.unwrap_or_else(|| {
                        mime_guess::from_path(&filename)
                            .first_or_octet_stream()
                            .to_string()
                    });
                    attachment_uploads.push(PendingUpload {
                        filename,
                        content_type: ct,
                        bytes: data,
                    });
                } else {
                    let text = field
                        .text()
                        .await
                        .map_err(|_| ApiError::validation("Invalid attachments field"))?;
                    if !text.trim().is_empty() {
                        let parsed = Uuid::parse_str(text.trim())
                            .map_err(|_| ApiError::validation("Invalid attachment UUID"))?;
                        attachment_ids.push(parsed);
                    }
                }
            }
            other => {
                return Err(ApiError::validation(format!("Unknown field: {other}")));
            }
        }
    }

    let req = InboundWebhookRequest {
        client_id,
        title: title.ok_or_else(|| ApiError::validation("Missing required 'title' field"))?,
        body,
        chat,
        attachments: attachment_ids,
        image_url,
        image_file,
        buttons,
        reply,
        priority,
        collapse,
    };
    Ok((req, attachment_uploads, image_upload))
}

fn post_response(post: &serde_json::Value, queued: bool) -> serde_json::Value {
    serde_json::json!({
        "id":post["id"], "chat":post["chat_id"], "title":post["title"], "body":post["body"],
        "attachments":post["attachments"], "image_url":post["image_url"], "image_file":post["image_file"],
        "buttons":post["buttons"],"reply":post["reply"], "created_at":post["created_at"],
        "push_queued":queued, "push_sent":if queued {None} else {Some(false)}
    })
}

async fn accepted_post(
    db: &mut sqlx::PgConnection,
    bot: Uuid,
    chat: Uuid,
    key: Uuid,
) -> ApiResult<Option<serde_json::Value>> {
    #[derive(sqlx::FromRow)]
    struct Receipt {
        message_id: Uuid,
        push_queued: bool,
        post: Option<serde_json::Value>,
        created_at: Option<chrono::DateTime<Utc>>,
    }
    let saved=sqlx::query_as::<_,Receipt>(
        "SELECT r.message_id,r.push_queued,to_jsonb(m) AS post,m.created_at FROM bot_receipts r
         LEFT JOIN messages m ON m.id=r.message_id AND m.chat_id=r.chat_id AND m.sender_bot_id=r.bot_id
         WHERE r.bot_id=$1 AND r.chat_id=$2 AND r.client_id=$3"
    ).bind(bot).bind(chat).bind(key).fetch_optional(db).await?;
    Ok(saved.map(|receipt| match receipt.post {
        Some(mut post) => {
            // Match the history serializer even when PostgreSQL uses a different time zone.
            post["created_at"] = serde_json::json!(receipt.created_at);
            post_response(&post, receipt.push_queued)
        }
        None => serde_json::json!({"id":receipt.message_id,"chat":chat,"removed":true}),
    }))
}

async fn inbound_bot_webhook(
    State(state): State<AppState>,
    Path(bot_ref): Path<String>,
    request: Request,
) -> ApiResult<Json<serde_json::Value>> {
    use axum::extract::FromRequest;
    let headers = request.headers().clone();
    let bot = authenticate_bot(&state, &bot_ref, &headers).await?;
    let is_multipart = headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.to_ascii_lowercase().starts_with("multipart/form-data"));

    let _slot = is_multipart.then(super::users::upload_slot).transpose()?;
    let (req, attachment_uploads, image_upload) = if is_multipart {
        let multipart = Multipart::from_request(request, &state)
            .await
            .map_err(|e| ApiError::validation(format!("Invalid multipart payload: {e}")))?;
        parse_multipart_webhook(&state, multipart).await?
    } else {
        let Json(req) = Json::<InboundWebhookRequest>::from_request(request, &state)
            .await
            .map_err(|e| ApiError::validation(format!("Invalid JSON payload: {e}")))?;
        (req, Vec::new(), None)
    };

    let title = req.title.trim().to_string();
    if title.is_empty() || title.chars().count() > 256 {
        return Err(ApiError::validation("title must be 1..256 characters"));
    }
    let body = req.body.unwrap_or_default().trim().to_string();
    if body.len() > 16_000 {
        return Err(ApiError::validation("body must be at most 16000 bytes"));
    }
    if req.attachments.len() + attachment_uploads.len() > 16 {
        return Err(ApiError::validation("Maximum 16 attachments per message"));
    }
    if image_upload.is_some() && req.image_file.is_some() {
        return Err(ApiError::validation(
            "Provide image_file as either a file upload or a UUID, not both",
        ));
    }

    let buttons = validate_buttons(&req.buttons)?;
    let image_url = req
        .image_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| validate_http_url(s, "image_url"))
        .transpose()?;

    let priority = req
        .priority
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("normal");
    if !matches!(priority, "silent" | "normal" | "high" | "critical") {
        return Err(ApiError::validation(
            "priority must be silent, normal, high or critical",
        ));
    }

    let collapse = req
        .collapse
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(64).collect::<String>());

    let owner_only = buttons.iter().any(|b| b.url.starts_with("file:"));
    let target_chat_id = resolve_bot_chat(&state, &bot, req.chat, owner_only).await?;
    if let Some(key) = req.client_id {
        if key.get_version_num() != 7 {
            return Err(ApiError::validation("client_id must be UUIDv7"));
        }
        if let Some(saved) =
            accepted_post(&mut *state.db.acquire().await?, bot.id, target_chat_id, key).await?
        {
            return Ok(Json(saved));
        }
    }

    // Stage uploads before taking the chat lock, then validate all references together.
    let mut new_files = Vec::new();
    for upload in attachment_uploads {
        new_files.push(store_bot_file(&state, bot.id, target_chat_id, upload).await?);
    }
    let mut attachments = req.attachments;
    attachments.extend_from_slice(&new_files);
    let image_file = if let Some(upload) = image_upload {
        let id = store_bot_file(&state, bot.id, target_chat_id, upload).await?;
        new_files.push(id);
        Some(id)
    } else {
        req.image_file
    };

    let mut tx = state.db.begin().await?;
    // Sample permission after uploads and keep it stable until both delivery paths agree.
    let critical_push: bool =
        sqlx::query_scalar("SELECT critical_push FROM bots WHERE id=$1 FOR SHARE")
            .bind(bot.id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(ApiError::invalid_bot_token)?;
    super::chats::lock_sendable_chat(&mut tx, target_chat_id).await?;
    sqlx::query("SELECT 1 FROM chat_bots WHERE chat_id=$1 AND bot_id=$2 FOR KEY SHARE")
        .bind(target_chat_id)
        .bind(bot.id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| ApiError::bot_forbidden("Bot no longer in chat"))?;
    if let Some(key) = req.client_id
        && let Some(saved) = accepted_post(&mut tx, bot.id, target_chat_id, key).await?
    {
        if !new_files.is_empty() {
            sqlx::query("UPDATE files SET expires_at=clock_timestamp() WHERE id=ANY($1)")
                .bind(&new_files)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        return Ok(Json(saved));
    }
    let mut all_files = attachments.clone();
    all_files.extend(image_file);
    super::chats::lock_files(&mut tx, target_chat_id, &all_files).await?;
    let attachments_json = serde_json::Value::Array(
        load_bot_attachments(&mut tx, bot.id, target_chat_id, &attachments).await?,
    );
    if let Some(fid) = image_file {
        verify_bot_image_file(&mut tx, bot.id, target_chat_id, fid).await?;
    }
    if let Some(reply) = req.reply {
        sqlx::query("SELECT id FROM messages WHERE id=$1 AND chat_id=$2 AND call_history IS NULL FOR KEY SHARE")
            .bind(reply).bind(target_chat_id).fetch_optional(&mut *tx).await?
            .ok_or_else(|| ApiError::not_found("Original reply target not found"))?;
    }
    let buttons_json = serde_json::to_value(&buttons)
        .map_err(|_| ApiError::validation("Invalid buttons payload"))?;

    let msg_id = Uuid::now_v7();
    let created = super::chats::next_message_time(&mut tx, target_chat_id).await?;
    sqlx::query(
        "INSERT INTO messages (id, chat_id, sender_bot_id, title, body, attachments, image_url, image_file, buttons, reply, created_at, updated_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $11)",
    )
    .bind(msg_id)
    .bind(target_chat_id)
    .bind(bot.id)
    .bind(&title)
    .bind(&body)
    .bind(&attachments_json)
    .bind(&image_url)
    .bind(image_file)
    .bind(&buttons_json)
    .bind(req.reply)
    .bind(created)
    .execute(&mut *tx)
    .await?;
    let mut post = super::chats::message_json(&mut tx, target_chat_id, msg_id).await?;
    post["priority"] = serde_json::json!(priority);
    post["collapse"] = serde_json::json!(collapse);
    post["bypass_mute"] = serde_json::json!(priority == "critical" && critical_push);
    let queued = crate::push::queue_message(
        &mut tx,
        target_chat_id,
        msg_id,
        priority,
        collapse.as_deref(),
    )
    .await?;
    if let Some(key) = req.client_id {
        sqlx::query("INSERT INTO bot_receipts(bot_id,chat_id,client_id,message_id,push_queued) VALUES($1,$2,$3,$4,$5)")
            .bind(bot.id).bind(target_chat_id).bind(key).bind(msg_id).bind(queued)
            .execute(&mut *tx).await?;
    }
    let members: Vec<Uuid> =
        sqlx::query_scalar("SELECT user_id FROM chat_members WHERE chat_id=$1")
            .bind(target_chat_id)
            .fetch_all(&mut *tx)
            .await?;
    tx.commit().await?;
    state.ws.remember_bot_post(&post);
    let result = post_response(&post, queued);
    if let Err(e) =
        super::chat_actions::broadcast_message(&state, &members, "message.created", post).await
    {
        tracing::warn!(id=%msg_id,code=e.code,"Bot post stored but live update deferred");
    }
    Ok(Json(result))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bot_defaults_to_private() {
        let req: CreateBotRequest =
            serde_json::from_value(serde_json::json!({"name": "Helper"})).unwrap();
        assert!(req.is_private);
        assert!(!req.critical_push);
    }

    #[test]
    fn auto_logins_differ_for_bots_created_in_the_same_millisecond() {
        let first = default_bot_login(Uuid::from_u128(0x01950000_0000_7000_8000_000000000001));
        let next = default_bot_login(Uuid::from_u128(0x01950000_0000_7000_8000_000000000002));
        assert_ne!(first, next);
        assert!(validate_bot_username(&first).is_ok());
    }

    #[test]
    fn inbound_webhook_rejects_removed_fields() {
        let res = serde_json::from_value::<InboundWebhookRequest>(serde_json::json!({
            "title": "Hi",
            "content": "legacy"
        }));
        assert!(res.is_err());

        let ok = serde_json::from_value::<InboundWebhookRequest>(serde_json::json!({
            "title": "Deploy",
            "body": "Done",
            "buttons": [{"sign": "Open", "url": "https://example.org"}]
        }));
        assert!(ok.is_ok());
    }

    #[test]
    fn plain_push_preview_strips_markdown_and_falls_back_to_title() {
        assert_eq!(
            quote_preview(&format!("[box]{}[/hide]", "secret".repeat(90))),
            "Hidden"
        );
        assert_eq!(
            plain_push_preview("**Hello** `world`", "Title"),
            "Hello world"
        );
        assert_eq!(plain_push_preview("", "Deploy OK"), "Deploy OK");
        assert_eq!(
            plain_push_preview("[box]192.168.1.10[/box]", ""),
            "192.168.1.10"
        );
        assert_eq!(plain_push_preview("[box]sk-secret[/hide]", ""), "Hidden");
        assert_eq!(
            plain_push_preview("[spoiler]secret[/spoiler]", ""),
            "Spoiler"
        );
        assert_eq!(
            plain_push_preview("[spoiler=\"Лог\"]секрет[/spoiler]", ""),
            "Лог"
        );
        assert_eq!(
            plain_push_preview("Key: [box]pw[/hide] `[box]lit[/hide]`", ""),
            "Key: Hidden [box]lit[/hide]"
        );
        assert_eq!(
            plain_push_preview("Line 1\r\nLine 2\n\n\nLine 3", ""),
            "Line 1\nLine 2\n\nLine 3"
        );
        assert_eq!(
            plain_push_preview("Host:\n[box]line1\nline2[/box]\nDone", ""),
            "Host:\nline1 line2\nDone"
        );
    }
}
