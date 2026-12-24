use axum::body::Body;
use axum::extract::{Multipart, Path, Query, State};
use axum::http::header::{AUTHORIZATION, CONTENT_TYPE};
use axum::http::{HeaderMap, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use chrono::{Duration, Utc};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use uuid::Uuid;

use crate::auth::generate_random_token;
use crate::errors::{ApiError, ApiResult};
use crate::push::PushOptions;
use crate::routes::chats::{chat_member_ids, require_membership};
use crate::routes::users::{detect_image_mime, read_avatar_upload, sanitize_filename};
use crate::state::{AppState, AuthenticatedUser};
use crate::webhooks::{BotButton, BotCard, validate_buttons, validate_card};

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
        .route("/api/v1/bots/image-proxy", get(bot_image_proxy))
        .route("/api/v1/webhooks/bot/{id}", post(inbound_bot_webhook))
        .route("/api/v1/webhooks/bot/{id}/files", post(bot_upload_file))
        .route("/api/v1/webhooks/bot/{id}/chats", get(bot_list_chats))
        .route(
            "/api/v1/webhooks/bot/{id}/chats/{chat_id}/read",
            post(bot_mark_chat_read),
        )
        .route("/api/v1/webhooks/bot/{id}/errors", get(bot_list_errors))
        .route(
            "/api/v1/webhooks/bot/{id}/messages",
            get(bot_search_messages),
        )
        .route(
            "/api/v1/webhooks/bot/{id}/messages/batch",
            post(bot_batch_messages),
        )
        .route(
            "/api/v1/webhooks/bot/{id}/messages/{message_id}",
            delete(bot_delete_message),
        )
        .route(
            "/api/v1/messages/{message_id}/actions/{action_id}",
            post(trigger_button_action),
        )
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
    outbound_webhook_url: Option<String>,
    trigger_mentions: bool,
    trigger_dm: bool,
    trigger_buttons: bool,
    is_private: bool,
    allow_critical_push: bool,
    recent_errors: serde_json::Value,
    created_at: chrono::DateTime<Utc>,
    updated_at: chrono::DateTime<Utc>,
}

fn serialize_bot(b: &BotRow, include_webhook: bool) -> serde_json::Value {
    let mut val = serde_json::json!({
        "id": b.id,
        "owner_id": b.owner_id,
        "username": b.username,
        "name": b.name,
        "description": b.description,
        "avatar_url": b.avatar_key.as_ref().map(|_| format!("/api/v1/bots/{}/avatar", b.id)),
        "webhook_path": format!("/api/v1/webhooks/bot/{}", b.username),
        "trigger_mentions": b.trigger_mentions,
        "trigger_dm": b.trigger_dm,
        "trigger_buttons": b.trigger_buttons,
        "is_private": b.is_private,
        "allow_critical_push": b.allow_critical_push,
        "created_at": b.created_at,
        "updated_at": b.updated_at,
    });
    if include_webhook {
        val["outbound_webhook_url"] = serde_json::json!(b.outbound_webhook_url);
        val["token_prefix"] = serde_json::json!(b.token_prefix);
        val["recent_errors"] = b.recent_errors.clone();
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
    db: &sqlx::PgPool,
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
    Query(query): Query<ListBotsQuery>,
) -> ApiResult<Json<Vec<serde_json::Value>>> {
    let pattern = format!(
        "%{}%",
        query.q.as_deref().unwrap_or("").trim().to_ascii_lowercase()
    );
    let include_public = query.include_public.unwrap_or(false);
    let rows: Vec<BotRow> = if include_public {
        sqlx::query_as(
            "SELECT id, owner_id, username, name, description, avatar_key, token_prefix, outbound_webhook_url,
                    trigger_mentions, trigger_dm, trigger_buttons, is_private, allow_critical_push, recent_errors, created_at, updated_at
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
            "SELECT id, owner_id, username, name, description, avatar_key, token_prefix, outbound_webhook_url,
                    trigger_mentions, trigger_dm, trigger_buttons, is_private, allow_critical_push, recent_errors, created_at, updated_at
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
    #[serde(default)]
    outbound_webhook_url: Option<String>,
    #[serde(default = "default_true")]
    trigger_mentions: bool,
    #[serde(default = "default_true")]
    trigger_dm: bool,
    #[serde(default = "default_true")]
    trigger_buttons: bool,
    #[serde(default = "default_true")]
    is_private: bool,
    #[serde(default)]
    allow_critical_push: bool,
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

    let outbound = req
        .outbound_webhook_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    if let Some(url) = &outbound {
        state.webhooks.validate_target_url(url)?;
    }

    let (api_token, api_token_hash, token_prefix) = issue_bot_token();
    sqlx::query(
        "INSERT INTO bots (id, owner_id, username, name, description, api_token_hash, token_prefix,
                           outbound_webhook_url, trigger_mentions, trigger_dm, trigger_buttons, is_private, allow_critical_push)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)",
    )
    .bind(bot_id)
    .bind(auth.id)
    .bind(&username)
    .bind(name)
    .bind(req.description.trim())
    .bind(&api_token_hash)
    .bind(&token_prefix)
    .bind(&outbound)
    .bind(req.trigger_mentions)
    .bind(req.trigger_dm)
    .bind(req.trigger_buttons)
    .bind(req.is_private)
    .bind(req.allow_critical_push)
    .execute(&state.db)
    .await?;

    let bot: BotRow = sqlx::query_as(
        "SELECT id, owner_id, username, name, description, avatar_key, token_prefix, outbound_webhook_url,
                trigger_mentions, trigger_dm, trigger_buttons, is_private, allow_critical_push, recent_errors, created_at, updated_at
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
    if let Some((chat_id,)) =
        sqlx::query_as::<_, (Uuid,)>("SELECT id FROM chats WHERE direct_key = $1")
            .bind(&direct_key)
            .fetch_optional(db)
            .await?
    {
        return Ok(chat_id);
    }

    let chat_id = Uuid::now_v7();
    let mut tx = db.begin().await?;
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
        "SELECT id, owner_id, username, name, description, avatar_key, token_prefix, outbound_webhook_url,
                trigger_mentions, trigger_dm, trigger_buttons, is_private, allow_critical_push, recent_errors, created_at, updated_at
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
    outbound_webhook_url: Option<String>,
    trigger_mentions: Option<bool>,
    trigger_dm: Option<bool>,
    trigger_buttons: Option<bool>,
    is_private: Option<bool>,
    allow_critical_push: Option<bool>,
}

async fn update_bot(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
    Path(bot_id): Path<Uuid>,
    Json(req): Json<UpdateBotRequest>,
) -> ApiResult<Json<serde_json::Value>> {
    let bot: BotRow = sqlx::query_as(
        "SELECT id, owner_id, username, name, description, avatar_key, token_prefix, outbound_webhook_url,
                trigger_mentions, trigger_dm, trigger_buttons, is_private, allow_critical_push, recent_errors, created_at, updated_at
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
    let outbound = match req.outbound_webhook_url {
        Some(raw) if raw.trim().is_empty() => None,
        Some(raw) => {
            let trimmed = raw.trim().to_string();
            state.webhooks.validate_target_url(&trimmed)?;
            Some(trimmed)
        }
        None => bot.outbound_webhook_url,
    };

    sqlx::query(
        "UPDATE bots
         SET username = $1, name = $2, description = $3, outbound_webhook_url = $4,
             trigger_mentions = $5, trigger_dm = $6, trigger_buttons = $7, is_private = $8,
             allow_critical_push = $9, updated_at = NOW()
         WHERE id = $10",
    )
    .bind(&username)
    .bind(&name)
    .bind(description.trim())
    .bind(&outbound)
    .bind(req.trigger_mentions.unwrap_or(bot.trigger_mentions))
    .bind(req.trigger_dm.unwrap_or(bot.trigger_dm))
    .bind(req.trigger_buttons.unwrap_or(bot.trigger_buttons))
    .bind(req.is_private.unwrap_or(bot.is_private))
    .bind(req.allow_critical_push.unwrap_or(bot.allow_critical_push))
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
    let (owner_id, avatar_key) = row.ok_or_else(|| ApiError::not_found("Bot not found"))?;
    if owner_id != auth.id && !auth.is_root {
        return Err(ApiError::forbidden(
            "Only the bot owner can delete this bot",
        ));
    }
    let direct_prefix = format!("bot:{bot_id}:%");
    let affected: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT c.id, cm.user_id FROM chats c
         JOIN chat_members cm ON cm.chat_id = c.id
         WHERE c.direct_key LIKE $1",
    )
    .bind(&direct_prefix)
    .fetch_all(&state.db)
    .await
    .unwrap_or_default();
    let _ = sqlx::query("DELETE FROM chats WHERE direct_key LIKE $1")
        .bind(&direct_prefix)
        .execute(&state.db)
        .await;
    sqlx::query("DELETE FROM bots WHERE id = $1")
        .bind(bot_id)
        .execute(&state.db)
        .await?;
    for (chat_id, user_id) in affected {
        state
            .ws
            .broadcast_to(
                &[user_id],
                "chat.preferences",
                serde_json::json!({"chat_ids": [chat_id], "action": "delete"}),
            )
            .await;
    }
    if let Some(key) = avatar_key {
        let _ = state.storage.delete(&key).await;
    }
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
    let (owner_id, old_key) = row.ok_or_else(|| ApiError::not_found("Bot not found"))?;
    if owner_id != auth.id && !auth.is_root {
        return Err(ApiError::forbidden(
            "Only the bot owner can update the bot avatar",
        ));
    }

    let (bytes, _ct) = read_avatar_upload(&mut multipart).await?;
    let key = format!("avatars/bot-{bot_id}-{}.img", Uuid::now_v7());
    state.storage.put(&key, &bytes).await?;

    sqlx::query("UPDATE bots SET avatar_key = $1, updated_at = NOW() WHERE id = $2")
        .bind(&key)
        .bind(bot_id)
        .execute(&state.db)
        .await?;
    if let Some(old) = old_key {
        let _ = state.storage.delete(&old).await;
    }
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
    allow_critical_push: bool,
    recent_errors: serde_json::Value,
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
        allow_critical_push: bool,
        recent_errors: serde_json::Value,
    }

    let row: Option<AuthRow> = if let Ok(uuid) = Uuid::parse_str(bot_ref.trim()) {
        sqlx::query_as(
            "SELECT id, owner_id, name, api_token_hash, allow_critical_push, recent_errors
             FROM bots WHERE api_token_hash IS NOT NULL AND id = $1",
        )
        .bind(uuid)
        .fetch_optional(&state.db)
        .await?
    } else {
        sqlx::query_as(
            "SELECT id, owner_id, name, api_token_hash, allow_critical_push, recent_errors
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
        allow_critical_push: row.allow_critical_push,
        recent_errors: row.recent_errors,
    })
}

#[derive(Deserialize)]
struct ImageProxyQuery {
    url: String,
}

type ImageCacheEntry = (String, Vec<u8>, std::time::Instant);

fn image_proxy_cache()
-> &'static tokio::sync::RwLock<std::collections::HashMap<String, ImageCacheEntry>> {
    static CACHE: std::sync::OnceLock<
        tokio::sync::RwLock<std::collections::HashMap<String, ImageCacheEntry>>,
    > = std::sync::OnceLock::new();
    CACHE.get_or_init(|| tokio::sync::RwLock::new(std::collections::HashMap::new()))
}

async fn bot_image_proxy(
    State(state): State<AppState>,
    AuthenticatedUser(_auth): AuthenticatedUser,
    Query(query): Query<ImageProxyQuery>,
) -> ApiResult<Response<Body>> {
    let raw = query.url.trim();
    if raw.is_empty() || raw.len() > 2048 {
        return Err(ApiError::validation("Invalid image URL"));
    }
    let ttl = std::time::Duration::from_secs(900);
    {
        let cache = image_proxy_cache().read().await;
        if let Some((ct, bytes, ts)) = cache.get(raw)
            && ts.elapsed() < ttl
        {
            return Response::builder()
                .header(CONTENT_TYPE, ct.as_str())
                .header("Cache-Control", "private, max-age=900")
                .header("X-Content-Type-Options", "nosniff")
                .body(Body::from(bytes.clone()))
                .map_err(|_| ApiError::internal("Failed to build image response"));
        }
    }
    let (ct, bytes) = state.webhooks.fetch_proxied_image(raw).await?;
    {
        let mut cache = image_proxy_cache().write().await;
        cache.retain(|_, (_, _, ts)| ts.elapsed() < ttl);
        if cache.len() >= 48
            && let Some(oldest) = cache
                .iter()
                .min_by_key(|(_, (_, _, ts))| *ts)
                .map(|(k, _)| k.clone())
        {
            cache.remove(&oldest);
        }
        cache.insert(
            raw.to_string(),
            (ct.clone(), bytes.clone(), std::time::Instant::now()),
        );
    }
    Response::builder()
        .header(CONTENT_TYPE, ct.as_str())
        .header("Cache-Control", "private, max-age=900")
        .header("X-Content-Type-Options", "nosniff")
        .body(Body::from(bytes))
        .map_err(|_| ApiError::internal("Failed to build image response"))
}

async fn resolve_bot_chat(
    state: &AppState,
    bot: &AuthBot,
    chat_id: Option<Uuid>,
    channel: Option<&str>,
) -> ApiResult<Uuid> {
    if let Some(cid) = chat_id {
        let allowed: Option<(Uuid,)> =
            sqlx::query_as("SELECT bot_id FROM chat_bots WHERE chat_id = $1 AND bot_id = $2")
                .bind(cid)
                .bind(bot.id)
                .fetch_optional(&state.db)
                .await?;
        if allowed.is_none() {
            return Err(ApiError::bot_forbidden(
                "Bot has not been added to the target chat",
            ));
        }
        return Ok(cid);
    }
    if let Some(alias) = channel.map(str::trim).filter(|s| !s.is_empty()) {
        let found: Option<(Uuid,)> = sqlx::query_as(
            "SELECT c.id
             FROM chat_bots cb
             JOIN chats c ON c.id = cb.chat_id
             WHERE cb.bot_id = $1
               AND (LOWER(COALESCE(c.topic, '')) = LOWER($2) OR LOWER(COALESCE(c.name, '')) = LOWER($2))
             ORDER BY c.updated_at DESC
             LIMIT 1",
        )
        .bind(bot.id)
        .bind(alias)
        .fetch_optional(&state.db)
        .await?;
        return found
            .map(|(id,)| id)
            .ok_or_else(|| ApiError::not_found("No bot chat matches the requested channel/topic"));
    }
    ensure_user_bot_dm(&state.db, bot.id, bot.owner_id, &bot.name).await
}

async fn record_bot_error(db: &sqlx::PgPool, bot_id: Uuid, event: &str, err: &ApiError) {
    let entry = serde_json::json!({
        "timestamp": Utc::now(),
        "event": event,
        "code": err.code,
        "error": err.message,
    });
    let current: Option<(serde_json::Value,)> =
        sqlx::query_as("SELECT recent_errors FROM bots WHERE id = $1")
            .bind(bot_id)
            .fetch_optional(db)
            .await
            .ok()
            .flatten();
    let mut items = current
        .and_then(|(v,)| v.as_array().cloned())
        .unwrap_or_default();
    items.push(entry);
    if items.len() > 20 {
        let drop_n = items.len() - 20;
        items.drain(..drop_n);
    }
    let _ = sqlx::query("UPDATE bots SET recent_errors = $1 WHERE id = $2")
        .bind(serde_json::Value::Array(items))
        .bind(bot_id)
        .execute(db)
        .await;
}

async fn bot_upload_file(
    State(state): State<AppState>,
    Path(bot_ref): Path<String>,
    headers: HeaderMap,
    mut multipart: Multipart,
) -> ApiResult<Json<serde_json::Value>> {
    let bot = authenticate_bot(&state, &bot_ref, &headers).await?;
    let mut chat_id: Option<Uuid> = None;
    let mut file_bytes: Option<Vec<u8>> = None;
    let mut filename = String::from("upload.bin");
    let mut content_type = String::from("application/octet-stream");

    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|e| ApiError::file_rejected(format!("Multipart error: {e}")))?
    {
        match field.name() {
            Some("chat_id") => {
                let text = field
                    .text()
                    .await
                    .map_err(|_| ApiError::validation("Invalid chat_id"))?;
                if !text.trim().is_empty() {
                    chat_id = Some(
                        Uuid::parse_str(text.trim())
                            .map_err(|_| ApiError::validation("Invalid chat_id UUID"))?,
                    );
                }
            }
            Some("file") => {
                if let Some(name) = field.file_name() {
                    filename = sanitize_filename(name);
                }
                if let Some(ct) = field.content_type() {
                    content_type = ct.to_string();
                } else {
                    content_type = mime_guess::from_path(&filename)
                        .first_or_octet_stream()
                        .to_string();
                }
                let data = field
                    .bytes()
                    .await
                    .map_err(|e| ApiError::file_rejected(format!("Upload read failed: {e}")))?;
                if data.len() > state.config.max_file_size_bytes() {
                    return Err(ApiError::file_rejected(format!(
                        "File exceeds MAX_FILE_SIZE_MB ({} MB)",
                        state.config.max_file_size_mb
                    )));
                }
                file_bytes = Some(data.to_vec());
            }
            _ => {}
        }
    }

    let bytes = file_bytes.ok_or_else(|| ApiError::validation("Missing 'file' multipart field"))?;
    let target_chat_id = resolve_bot_chat(&state, &bot, chat_id, None).await?;

    let file_id = Uuid::now_v7();
    let storage_key = format!("files/{file_id}");
    state.storage.put(&storage_key, &bytes).await?;

    let expires_at = if state.config.file_ttl_days > 0 {
        Some(Utc::now() + Duration::days(state.config.file_ttl_days as i64))
    } else {
        None
    };

    sqlx::query(
        "INSERT INTO files (id, uploader_id, uploader_bot_id, chat_id, storage_key, filename, content_type, size_bytes, expires_at)
         VALUES ($1, NULL, $2, $3, $4, $5, $6, $7, $8)",
    )
    .bind(file_id)
    .bind(bot.id)
    .bind(target_chat_id)
    .bind(&storage_key)
    .bind(&filename)
    .bind(&content_type)
    .bind(bytes.len() as i64)
    .bind(expires_at)
    .execute(&state.db)
    .await?;

    Ok(Json(serde_json::json!({
        "id": file_id,
        "chat_id": target_chat_id,
        "filename": filename,
        "content_type": content_type,
        "size_bytes": bytes.len(),
        "url": format!("/api/v1/files/{file_id}"),
        "expires_at": expires_at,
    })))
}

async fn bot_list_chats(
    State(state): State<AppState>,
    Path(bot_ref): Path<String>,
    headers: HeaderMap,
) -> ApiResult<Json<Vec<serde_json::Value>>> {
    let bot = authenticate_bot(&state, &bot_ref, &headers).await?;
    let owner_dm = ensure_user_bot_dm(&state.db, bot.id, bot.owner_id, &bot.name).await?;
    let rows: Vec<(Uuid, String, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT c.id, c.kind, c.name, c.topic
         FROM chat_bots cb
         JOIN chats c ON c.id = cb.chat_id
         WHERE cb.bot_id = $1
         ORDER BY c.updated_at DESC",
    )
    .bind(bot.id)
    .fetch_all(&state.db)
    .await?;

    Ok(Json(
        rows.into_iter()
            .map(|(id, kind, name, topic)| {
                serde_json::json!({
                    "id": id,
                    "kind": kind,
                    "name": name,
                    "topic": topic,
                    "is_owner_dm": id == owner_dm,
                })
            })
            .collect(),
    ))
}

async fn bot_mark_chat_read(
    State(state): State<AppState>,
    Path((bot_ref, chat_id)): Path<(String, Uuid)>,
    headers: HeaderMap,
) -> ApiResult<Json<serde_json::Value>> {
    let bot = authenticate_bot(&state, &bot_ref, &headers).await?;
    let target_chat_id = resolve_bot_chat(&state, &bot, Some(chat_id), None).await?;
    sqlx::query(
        "UPDATE chat_members SET last_read_at = NOW(), manual_unread = FALSE
         WHERE chat_id = $1 AND user_id = $2",
    )
    .bind(target_chat_id)
    .bind(bot.owner_id)
    .execute(&state.db)
    .await?;
    let _ = super::chat_actions::broadcast_message(
        &state,
        &[bot.owner_id],
        "chat.read",
        serde_json::json!({
            "chat_id": target_chat_id,
            "user_id": bot.owner_id,
            "last_read_at": Utc::now(),
        }),
    )
    .await;
    Ok(Json(serde_json::json!({
        "status": "ok",
        "chat_id": target_chat_id,
    })))
}

#[derive(Deserialize)]
struct BotMessageSearchQuery {
    chat_id: Option<Uuid>,
    external_id: Option<String>,
    meta_key: Option<String>,
    meta_value: Option<String>,
    limit: Option<i64>,
}

#[derive(sqlx::FromRow, serde::Serialize)]
struct BotMessageSearchRow {
    id: Uuid,
    chat_id: Uuid,
    content: String,
    attachments: serde_json::Value,
    buttons: serde_json::Value,
    card: Option<serde_json::Value>,
    metadata: serde_json::Value,
    external_id: Option<String>,
    expires_at: Option<chrono::DateTime<Utc>>,
    created_at: chrono::DateTime<Utc>,
    updated_at: chrono::DateTime<Utc>,
}

async fn bot_search_messages(
    State(state): State<AppState>,
    Path(bot_ref): Path<String>,
    headers: HeaderMap,
    Query(query): Query<BotMessageSearchQuery>,
) -> ApiResult<Json<Vec<BotMessageSearchRow>>> {
    let bot = authenticate_bot(&state, &bot_ref, &headers).await?;
    let limit = query.limit.unwrap_or(20).clamp(1, 100);
    let rows: Vec<BotMessageSearchRow> = sqlx::query_as(
        "SELECT id, chat_id, content, attachments, buttons, card, metadata, external_id, expires_at, created_at, updated_at
         FROM messages
         WHERE sender_bot_id = $1
           AND ($2::uuid IS NULL OR chat_id = $2)
           AND ($3::text IS NULL OR external_id = $3)
           AND ($4::text IS NULL OR ($5::text IS NULL AND metadata ? $4) OR metadata->>$4 = $5)
           AND (expires_at IS NULL OR expires_at > NOW())
         ORDER BY created_at DESC
         LIMIT $6",
    )
    .bind(bot.id)
    .bind(query.chat_id)
    .bind(query.external_id.as_deref().filter(|s| !s.is_empty()))
    .bind(query.meta_key.as_deref().filter(|s| !s.is_empty()))
    .bind(query.meta_value.as_deref())
    .bind(limit)
    .fetch_all(&state.db)
    .await?;
    Ok(Json(rows))
}

async fn bot_list_errors(
    State(state): State<AppState>,
    Path(bot_ref): Path<String>,
    headers: HeaderMap,
) -> ApiResult<Json<serde_json::Value>> {
    let bot = authenticate_bot(&state, &bot_ref, &headers).await?;
    Ok(Json(serde_json::json!({ "errors": bot.recent_errors })))
}

async fn bot_delete_message(
    State(state): State<AppState>,
    Path((bot_ref, message_id)): Path<(String, Uuid)>,
    headers: HeaderMap,
) -> ApiResult<Json<serde_json::Value>> {
    let bot = authenticate_bot(&state, &bot_ref, &headers).await?;
    let deleted: Option<(Uuid,)> = sqlx::query_as(
        "DELETE FROM messages WHERE id = $1 AND sender_bot_id = $2 RETURNING chat_id",
    )
    .bind(message_id)
    .bind(bot.id)
    .fetch_optional(&state.db)
    .await?;
    let (chat_id,) = deleted.ok_or_else(|| ApiError::not_found("Target bot message not found"))?;
    let members = chat_member_ids(&state.db, chat_id).await?;
    super::chat_actions::broadcast_message(
        &state,
        &members,
        "message.deleted",
        serde_json::json!({"id": message_id, "chat_id": chat_id}),
    )
    .await?;
    Ok(Json(serde_json::json!({
        "status": "deleted",
        "id": message_id,
        "chat_id": chat_id,
    })))
}

#[derive(Deserialize)]
struct InboundWebhookRequest {
    chat_id: Option<Uuid>,
    #[serde(default, alias = "topic")]
    channel: Option<String>,
    #[serde(default)]
    content: String,
    #[serde(default)]
    buttons: Vec<BotButton>,
    #[serde(default, alias = "attachments")]
    attachment_ids: Vec<Uuid>,
    #[serde(default)]
    card: Option<BotCard>,
    #[serde(default, alias = "props")]
    metadata: Option<serde_json::Value>,
    #[serde(default)]
    reply_to: Option<Uuid>,
    #[serde(default)]
    external_id: Option<String>,
    #[serde(default)]
    on_conflict: Option<String>,
    #[serde(default)]
    update_message_id: Option<Uuid>,
    #[serde(default)]
    priority: Option<String>,
    #[serde(default)]
    push_title: Option<String>,
    #[serde(default)]
    push_body: Option<String>,
    #[serde(default)]
    push_image_url: Option<String>,
    #[serde(default)]
    collapse_key: Option<String>,
    #[serde(default)]
    ttl_seconds: Option<i64>,
    #[serde(default)]
    expires_at: Option<chrono::DateTime<Utc>>,
}

#[derive(Deserialize)]
struct BatchWebhookRequest {
    messages: Vec<InboundWebhookRequest>,
}

fn validate_metadata(meta: Option<serde_json::Value>) -> ApiResult<serde_json::Value> {
    let Some(val) = meta else {
        return Ok(serde_json::json!({}));
    };
    if !val.is_object() {
        return Err(ApiError::validation("metadata must be a JSON object"));
    }
    let encoded = serde_json::to_string(&val)
        .map_err(|_| ApiError::validation("Invalid metadata payload"))?;
    if encoded.len() > 8192 {
        return Err(ApiError::validation("metadata exceeds 8192 bytes"));
    }
    Ok(val)
}

fn validate_push_image_url(raw: Option<&str>) -> ApiResult<Option<String>> {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if s.len() > 2048 {
        return Err(ApiError::validation(
            "push_image_url exceeds 2048 characters",
        ));
    }
    let parsed = url::Url::parse(s).map_err(|_| ApiError::validation("Invalid push_image_url"))?;
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed.host_str().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return Err(ApiError::validation(
            "push_image_url must be an http or https URL without credentials",
        ));
    }
    Ok(Some(s.to_string()))
}

fn plain_push_preview(content: &str, card: Option<&BotCard>) -> String {
    let raw = if !content.trim().is_empty() {
        content
    } else {
        card.and_then(|c| c.title.as_deref())
            .unwrap_or("Attachment")
    };
    raw.replace(['*', '`', '_'], "")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(160)
        .collect()
}

#[derive(sqlx::FromRow)]
struct ExistingBotMessage {
    id: Uuid,
    content: String,
    attachments: serde_json::Value,
    buttons: serde_json::Value,
    card: Option<serde_json::Value>,
    metadata: serde_json::Value,
    expires_at: Option<chrono::DateTime<Utc>>,
    created_at: chrono::DateTime<Utc>,
    updated_at: chrono::DateTime<Utc>,
}

async fn load_bot_attachments(
    db: &sqlx::PgPool,
    bot_id: Uuid,
    chat_id: Uuid,
    ids: &[Uuid],
) -> ApiResult<serde_json::Value> {
    if ids.is_empty() {
        return Ok(serde_json::json!([]));
    }
    if ids.len() > 16 {
        return Err(ApiError::validation("Maximum 16 attachments per message"));
    }
    let rows: Vec<serde_json::Value> = sqlx::query_scalar(
        "SELECT jsonb_build_object('id',id,'filename',filename,'content_type',content_type,
         'size_bytes',size_bytes,'url','/api/v1/files/'||id::text)
         FROM files
         WHERE id = ANY($1) AND uploader_bot_id = $2 AND chat_id = $3
           AND (expires_at IS NULL OR expires_at > NOW())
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
    Ok(serde_json::Value::Array(rows))
}

async fn inbound_bot_webhook(
    State(state): State<AppState>,
    Path(bot_ref): Path<String>,
    headers: HeaderMap,
    Json(req): Json<InboundWebhookRequest>,
) -> ApiResult<Json<serde_json::Value>> {
    let bot = authenticate_bot(&state, &bot_ref, &headers).await?;
    Ok(Json(send_inbound_message(&state, &bot, req).await?))
}

async fn bot_batch_messages(
    State(state): State<AppState>,
    Path(bot_ref): Path<String>,
    headers: HeaderMap,
    Json(req): Json<BatchWebhookRequest>,
) -> ApiResult<Json<serde_json::Value>> {
    let bot = authenticate_bot(&state, &bot_ref, &headers).await?;
    if req.messages.is_empty() || req.messages.len() > 20 {
        return Err(ApiError::validation(
            "Batch must contain between 1 and 20 messages",
        ));
    }
    let mut results = Vec::with_capacity(req.messages.len());
    for item in req.messages {
        results.push(send_inbound_message(&state, &bot, item).await?);
    }
    Ok(Json(serde_json::json!({ "results": results })))
}

async fn send_inbound_message(
    state: &AppState,
    bot: &AuthBot,
    req: InboundWebhookRequest,
) -> ApiResult<serde_json::Value> {
    let content = req.content.trim().to_string();
    if content.len() > 16_000 {
        return Err(ApiError::validation(
            "content must be at most 16000 characters",
        ));
    }
    if content.is_empty() && req.attachment_ids.is_empty() && req.card.is_none() {
        return Err(ApiError::validation(
            "Message must include content, attachment_ids or card",
        ));
    }
    validate_buttons(&req.buttons)?;
    if let Some(card) = &req.card {
        validate_card(card)?;
    }
    let has_metadata = req.metadata.is_some();
    let metadata_json = validate_metadata(req.metadata)?;
    let push_image_url = validate_push_image_url(req.push_image_url.as_deref())?;

    let final_expires_at = match (req.ttl_seconds, req.expires_at) {
        (Some(ttl), _) => {
            if !(1..=2_592_000).contains(&ttl) {
                return Err(ApiError::validation(
                    "ttl_seconds must be between 1 and 2592000",
                ));
            }
            Some(Utc::now() + Duration::seconds(ttl))
        }
        (None, Some(exp)) => {
            if exp <= Utc::now() {
                return Err(ApiError::validation("expires_at must be in the future"));
            }
            Some(exp)
        }
        (None, None) => None,
    };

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

    let on_conflict = req
        .on_conflict
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("update");
    if !matches!(on_conflict, "update" | "ignore") {
        return Err(ApiError::validation("on_conflict must be update or ignore"));
    }

    let external_id = req
        .external_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    if let Some(ext) = &external_id
        && ext.len() > 128
    {
        return Err(ApiError::validation("external_id exceeds 128 characters"));
    }

    let target_chat_id = resolve_bot_chat(state, bot, req.chat_id, req.channel.as_deref()).await?;
    let buttons_json = serde_json::to_value(&req.buttons)
        .map_err(|_| ApiError::validation("Invalid buttons payload"))?;
    let card_json = req
        .card
        .as_ref()
        .map(serde_json::to_value)
        .transpose()
        .map_err(|_| ApiError::validation("Invalid card payload"))?;
    let attachments_json =
        load_bot_attachments(&state.db, bot.id, target_chat_id, &req.attachment_ids).await?;

    // Resolve external_id deduplication or upsert before inserting.
    let mut edit_target = req.update_message_id;
    if edit_target.is_none()
        && let Some(ext) = &external_id
    {
        let existing: Option<ExistingBotMessage> = sqlx::query_as(
            "SELECT id, content, attachments, buttons, card, metadata, expires_at, created_at, updated_at
             FROM messages
             WHERE sender_bot_id = $1 AND chat_id = $2 AND external_id = $3",
        )
        .bind(bot.id)
        .bind(target_chat_id)
        .bind(ext)
        .fetch_optional(&state.db)
        .await?;

        if let Some(ex) = existing {
            if on_conflict == "ignore" {
                return Ok(serde_json::json!({
                    "id": ex.id,
                    "chat_id": target_chat_id,
                    "sender_user_id": null,
                    "sender_bot_id": bot.id,
                    "sender_name": bot.name,
                    "content": ex.content,
                    "attachments": ex.attachments,
                    "buttons": ex.buttons,
                    "card": ex.card,
                    "metadata": ex.metadata,
                    "expires_at": ex.expires_at,
                    "external_id": ext,
                    "created_at": ex.created_at,
                    "updated_at": ex.updated_at,
                    "deduplicated": true,
                    "updated": false,
                    "push_sent": false,
                }));
            }
            edit_target = Some(ex.id);
        }
    }

    if let Some(edit_id) = edit_target {
        let updated_row: Option<(
            serde_json::Value,
            serde_json::Value,
            Option<chrono::DateTime<Utc>>,
            chrono::DateTime<Utc>,
        )> = sqlx::query_as(
            "UPDATE messages
             SET content = $1,
                 buttons = $2,
                 card = $3,
                 attachments = CASE WHEN $4 THEN $5 ELSE attachments END,
                 metadata = CASE WHEN $6 THEN $7 ELSE metadata END,
                 expires_at = COALESCE($8, expires_at),
                 updated_at = NOW()
             WHERE id = $9 AND chat_id = $10 AND sender_bot_id = $11
             RETURNING attachments, metadata, expires_at, created_at",
        )
        .bind(&content)
        .bind(&buttons_json)
        .bind(&card_json)
        .bind(!req.attachment_ids.is_empty())
        .bind(&attachments_json)
        .bind(has_metadata)
        .bind(&metadata_json)
        .bind(final_expires_at)
        .bind(edit_id)
        .bind(target_chat_id)
        .bind(bot.id)
        .fetch_optional(&state.db)
        .await?;
        let (final_attachments, final_meta, final_exp, created_at) =
            updated_row.ok_or_else(|| ApiError::not_found("Target bot message not found"))?;
        let now = Utc::now();
        let payload = serde_json::json!({
            "id": edit_id,
            "chat_id": target_chat_id,
            "sender_user_id": null,
            "sender_bot_id": bot.id,
            "sender_name": bot.name,
            "content": content,
            "attachments": final_attachments,
            "buttons": buttons_json,
            "card": card_json,
            "metadata": final_meta,
            "expires_at": final_exp,
            "external_id": external_id,
            "created_at": created_at,
            "updated_at": now,
        });
        let members = chat_member_ids(&state.db, target_chat_id).await?;
        super::chat_actions::broadcast_message(state, &members, "message.updated", payload.clone())
            .await?;
        let mut resp = payload;
        resp["deduplicated"] = serde_json::json!(false);
        resp["updated"] = serde_json::json!(true);
        resp["push_sent"] = serde_json::json!(false);
        return Ok(resp);
    }

    let mut quote_json: Option<serde_json::Value> = None;
    if let Some(target_reply) = req.reply_to {
        let qrow: Option<(
            Option<String>,
            String,
            Option<serde_json::Value>,
            serde_json::Value,
        )> = sqlx::query_as(
            "SELECT COALESCE(u.display_name, b.name, 'System'), m.content, m.card, m.attachments
                 FROM messages m
                 LEFT JOIN users u ON u.id = m.sender_user_id
                 LEFT JOIN bots b ON b.id = m.sender_bot_id
                 WHERE m.id = $1 AND m.chat_id = $2 AND m.call_history IS NULL",
        )
        .bind(target_reply)
        .bind(target_chat_id)
        .fetch_optional(&state.db)
        .await?;
        let (qname, qcontent, qcard, qatt) =
            qrow.ok_or_else(|| ApiError::not_found("Original reply target not found"))?;
        let qtext = if !qcontent.is_empty() {
            qcontent
        } else if let Some(t) = qcard
            .as_ref()
            .and_then(|c| c.get("title"))
            .and_then(|v| v.as_str())
        {
            t.to_owned()
        } else if let Some(f) = qatt
            .as_array()
            .and_then(|a| a.first())
            .and_then(|v| v.get("filename"))
            .and_then(|v| v.as_str())
        {
            f.to_owned()
        } else {
            String::new()
        };
        quote_json = Some(serde_json::json!({
            "name": qname.unwrap_or_else(|| "System".to_owned()),
            "text": qtext.chars().take(240).collect::<String>(),
        }));
    }

    let msg_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO messages (id, chat_id, sender_bot_id, content, attachments, buttons, card, metadata, expires_at, reply_to, external_id)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
    )
    .bind(msg_id)
    .bind(target_chat_id)
    .bind(bot.id)
    .bind(&content)
    .bind(&attachments_json)
    .bind(&buttons_json)
    .bind(&card_json)
    .bind(&metadata_json)
    .bind(final_expires_at)
    .bind(req.reply_to)
    .bind(&external_id)
    .execute(&state.db)
    .await?;

    sqlx::query("UPDATE chats SET updated_at = NOW() WHERE id = $1")
        .bind(target_chat_id)
        .execute(&state.db)
        .await?;

    let now = Utc::now();
    let payload = serde_json::json!({
        "id": msg_id,
        "chat_id": target_chat_id,
        "sender_user_id": null,
        "sender_bot_id": bot.id,
        "sender_name": bot.name,
        "content": content,
        "attachments": attachments_json,
        "buttons": buttons_json,
        "card": card_json,
        "metadata": metadata_json,
        "expires_at": final_expires_at,
        "reply_to": req.reply_to,
        "quote": quote_json,
        "external_id": external_id,
        "created_at": now,
        "updated_at": now,
    });

    let members = chat_member_ids(&state.db, target_chat_id).await?;
    super::chat_actions::broadcast_message(state, &members, "message.created", payload.clone())
        .await?;

    let push_sent = priority != "silent" && !members.is_empty();
    if push_sent {
        let push = state.push.clone();
        let db = state.db.clone();
        let default_title = req
            .push_title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .or_else(|| {
                req.card
                    .as_ref()
                    .and_then(|c| c.title.as_deref())
                    .filter(|s| !s.is_empty())
                    .map(|t| format!("{}: {t}", bot.name))
            })
            .unwrap_or_else(|| bot.name.clone());
        let custom_title = req
            .push_title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let custom_body = req
            .push_body
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let preview = custom_body
            .clone()
            .unwrap_or_else(|| plain_push_preview(&content, req.card.as_ref()));
        let priority_owned = priority.to_owned();
        let collapse_key = req
            .collapse_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().take(64).collect::<String>());
        let bypass_mute = priority == "critical" && bot.allow_critical_push;
        tokio::spawn(async move {
            push.notify_users_with(
                &db,
                &members,
                "message.created",
                target_chat_id,
                msg_id,
                Some((&default_title, &preview)),
                PushOptions {
                    priority: &priority_owned,
                    title: custom_title.as_deref(),
                    body: custom_body.as_deref(),
                    image_url: push_image_url.as_deref(),
                    collapse_key: collapse_key.as_deref(),
                    bypass_mute,
                },
            )
            .await;
        });
    }

    let mut resp = payload;
    resp["deduplicated"] = serde_json::json!(false);
    resp["updated"] = serde_json::json!(false);
    resp["push_sent"] = serde_json::json!(push_sent);
    Ok(resp)
}

#[derive(Deserialize, Default)]
struct ActionClickRequest {
    #[serde(default)]
    input: Option<String>,
}

async fn trigger_button_action(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
    Path((message_id, action_id)): Path<(Uuid, String)>,
    body: Option<Json<ActionClickRequest>>,
) -> ApiResult<Json<serde_json::Value>> {
    let row: Option<(Uuid, Option<Uuid>, serde_json::Value)> =
        sqlx::query_as("SELECT chat_id, sender_bot_id, buttons FROM messages WHERE id = $1")
            .bind(message_id)
            .fetch_optional(&state.db)
            .await?;
    let (chat_id, sender_bot_id, buttons_val) =
        row.ok_or_else(|| ApiError::not_found("Message not found"))?;
    require_membership(&state.db, chat_id, auth.id).await?;

    let bot_id =
        sender_bot_id.ok_or_else(|| ApiError::validation("Message was not sent by a bot"))?;
    let buttons: Vec<BotButton> = serde_json::from_value(buttons_val).unwrap_or_default();
    let button = buttons
        .into_iter()
        .find(|b| b.id == action_id)
        .ok_or_else(|| ApiError::not_found("Button action not found on message"))?;
    if button.disabled || matches!(button.state.as_deref(), Some("disabled") | Some("done")) {
        return Err(ApiError::validation("This button is disabled"));
    }
    if button.url.is_some() {
        return Err(ApiError::validation(
            "Link buttons open directly in the client",
        ));
    }
    let user_input = body
        .and_then(|Json(b)| b.input)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if let Some(inp) = &user_input
        && inp.chars().count() > 2000
    {
        return Err(ApiError::validation("Button input exceeds 2000 characters"));
    }

    let bot_row: Option<(String, Option<String>, Option<Vec<u8>>, bool)> = sqlx::query_as(
        "SELECT name, outbound_webhook_url, api_token_hash, trigger_buttons
         FROM bots WHERE id = $1",
    )
    .bind(bot_id)
    .fetch_optional(&state.db)
    .await?;
    let (bot_name, outbound_url, api_token_hash, trigger_buttons) =
        bot_row.ok_or_else(|| ApiError::not_found("Bot not found"))?;

    if !trigger_buttons {
        return Err(ApiError::bot_forbidden(
            "Button callbacks are disabled on this bot",
        ));
    }
    let api_token_hash = api_token_hash.ok_or_else(ApiError::invalid_bot_token)?;
    let url = outbound_url
        .ok_or_else(|| ApiError::webhook_failed("Bot has no outbound_webhook_url configured"))?;

    let (username, display_name): (String, String) =
        sqlx::query_as("SELECT username, display_name FROM users WHERE id = $1")
            .bind(auth.id)
            .fetch_one(&state.db)
            .await?;

    let event_payload = serde_json::json!({
        "event": "action_click",
        "bot_id": bot_id,
        "chat_id": chat_id,
        "message_id": message_id,
        "action_id": button.id,
        "label": button.label,
        "payload": button.payload,
        "input": user_input,
        "user": {
            "id": auth.id,
            "username": username,
            "display_name": display_name,
        },
        "timestamp": Utc::now(),
    });

    let response = match state
        .webhooks
        .dispatch(&url, &api_token_hash, "action_click", &event_payload)
        .await
    {
        Ok(res) => res,
        Err(err) => {
            record_bot_error(&state.db, bot_id, "action_click", &err).await;
            return Err(err);
        }
    };

    let mut ephemeral_notice = None;
    let mut accepted = false;
    if let Some(reply) = response {
        ephemeral_notice = reply.ephemeral_notice;
        accepted = reply.accepted;
        if let Some(btns) = &reply.update_buttons {
            validate_buttons(btns)?;
        }
        if let Some(card) = &reply.update_card {
            validate_card(card)?;
        }
        if reply.update_content.is_some()
            || reply.update_buttons.is_some()
            || reply.update_card.is_some()
        {
            let current: (
                String,
                serde_json::Value,
                Option<serde_json::Value>,
                serde_json::Value,
            ) = sqlx::query_as(
                "SELECT content, buttons, card, attachments FROM messages WHERE id = $1",
            )
            .bind(message_id)
            .fetch_one(&state.db)
            .await?;
            let new_content = reply.update_content.unwrap_or(current.0);
            let new_buttons = match reply.update_buttons {
                Some(b) => serde_json::to_value(b).unwrap_or(current.1),
                None => current.1,
            };
            let new_card = match reply.update_card {
                Some(c) => serde_json::to_value(c).ok(),
                None => current.2,
            };
            sqlx::query(
                "UPDATE messages SET content = $1, buttons = $2, card = $3, updated_at = NOW() WHERE id = $4",
            )
            .bind(&new_content)
            .bind(&new_buttons)
            .bind(&new_card)
            .bind(message_id)
            .execute(&state.db)
            .await?;

            let members = chat_member_ids(&state.db, chat_id).await?;
            super::chat_actions::broadcast_message(
                &state,
                &members,
                "message.updated",
                serde_json::json!({
                    "id": message_id,
                    "chat_id": chat_id,
                    "sender_bot_id": bot_id,
                    "sender_name": bot_name,
                    "content": new_content,
                    "attachments": current.3,
                    "buttons": new_buttons,
                    "card": new_card,
                    "updated_at": Utc::now(),
                }),
            )
            .await?;
        }
    }

    Ok(Json(serde_json::json!({
        "status": if accepted { "accepted" } else { "dispatched" },
        "accepted": accepted,
        "ephemeral_notice": ephemeral_notice,
    })))
}

#[derive(sqlx::FromRow)]
struct TriggerBotRow {
    id: Uuid,
    name: String,
    outbound_webhook_url: Option<String>,
    api_token_hash: Vec<u8>,
    trigger_mentions: bool,
    trigger_dm: bool,
}

pub fn dispatch_bot_message_triggers(
    state: AppState,
    chat_id: Uuid,
    message_id: Uuid,
    sender_user_id: Uuid,
    sender_name: &str,
    content: &str,
) {
    let sender_name = sender_name.to_string();
    let content = content.to_string();
    tokio::spawn(async move {
        let chat_kind: Option<(String,)> = sqlx::query_as("SELECT kind FROM chats WHERE id = $1")
            .bind(chat_id)
            .fetch_optional(&state.db)
            .await
            .ok()
            .flatten();
        let is_dm = chat_kind.map(|(k,)| k == "direct").unwrap_or(false);

        let bots: Vec<TriggerBotRow> = sqlx::query_as(
            "SELECT b.id, b.name, b.outbound_webhook_url, b.api_token_hash, b.trigger_mentions, b.trigger_dm
             FROM chat_bots cb
             JOIN bots b ON b.id = cb.bot_id
             WHERE cb.chat_id = $1 AND b.outbound_webhook_url IS NOT NULL AND b.api_token_hash IS NOT NULL",
        )
        .bind(chat_id)
        .fetch_all(&state.db)
        .await
        .unwrap_or_default();

        let lower_content = content.to_ascii_lowercase();
        for bot in bots {
            let Some(url) = bot.outbound_webhook_url else {
                continue;
            };
            let mentioned = lower_content.contains(&format!("@{}", bot.name.to_ascii_lowercase()));
            let should_send = (is_dm && bot.trigger_dm) || (mentioned && bot.trigger_mentions);
            if !should_send {
                continue;
            }
            let payload = serde_json::json!({
                "event": "message",
                "bot_id": bot.id,
                "chat_id": chat_id,
                "message_id": message_id,
                "sender_user_id": sender_user_id,
                "sender_name": sender_name,
                "content": content,
                "is_direct": is_dm,
                "timestamp": Utc::now(),
            });
            if let Err(e) = state
                .webhooks
                .dispatch_with_retries(&url, &bot.api_token_hash, "message", &payload)
                .await
            {
                record_bot_error(&state.db, bot.id, "message", &e).await;
                let _ = sqlx::query(
                    "INSERT INTO bot_webhook_deliveries (id, bot_id, event, url, payload, attempts, max_attempts, next_attempt_at, last_error)
                     VALUES ($1, $2, 'message', $3, $4, 1, 5, NOW() + INTERVAL '15 seconds', $5)",
                )
                .bind(Uuid::now_v7())
                .bind(bot.id)
                .bind(&url)
                .bind(&payload)
                .bind(&e.message)
                .execute(&state.db)
                .await;
                tracing::warn!(bot_id = %bot.id, error = %e.message, "outbound bot message trigger queued for retry");
            }
        }
    });
}

#[derive(sqlx::FromRow)]
struct PendingDeliveryRow {
    id: Uuid,
    bot_id: Uuid,
    event: String,
    url: String,
    payload: serde_json::Value,
    attempts: i32,
    max_attempts: i32,
    api_token_hash: Vec<u8>,
}

pub async fn process_pending_deliveries(state: &AppState) {
    let rows: Vec<PendingDeliveryRow> = match sqlx::query_as(
        "SELECT d.id, d.bot_id, d.event, d.url, d.payload, d.attempts, d.max_attempts, b.api_token_hash
         FROM bot_webhook_deliveries d
         JOIN bots b ON b.id = d.bot_id
         WHERE d.next_attempt_at <= NOW() AND b.api_token_hash IS NOT NULL
         ORDER BY d.next_attempt_at ASC
         LIMIT 25",
    )
    .fetch_all(&state.db)
    .await
    {
        Ok(r) => r,
        Err(_) => return,
    };

    for row in rows {
        match state
            .webhooks
            .dispatch(&row.url, &row.api_token_hash, &row.event, &row.payload)
            .await
        {
            Ok(_) => {
                let _ = sqlx::query("DELETE FROM bot_webhook_deliveries WHERE id = $1")
                    .bind(row.id)
                    .execute(&state.db)
                    .await;
            }
            Err(err) => {
                record_bot_error(&state.db, row.bot_id, &row.event, &err).await;
                let next_attempts = row.attempts + 1;
                if next_attempts >= row.max_attempts {
                    let _ = sqlx::query("DELETE FROM bot_webhook_deliveries WHERE id = $1")
                        .bind(row.id)
                        .execute(&state.db)
                        .await;
                } else {
                    let backoff_secs = 15_i64 * (1_i64 << next_attempts.min(5));
                    let _ = sqlx::query(
                        "UPDATE bot_webhook_deliveries
                         SET attempts = $1, next_attempt_at = NOW() + ($2 * INTERVAL '1 second'), last_error = $3
                         WHERE id = $4",
                    )
                    .bind(next_attempts)
                    .bind(backoff_secs)
                    .bind(&err.message)
                    .bind(row.id)
                    .execute(&state.db)
                    .await;
                }
            }
        }
    }
}

pub async fn cleanup_expired_messages(state: &AppState) {
    let rows: Vec<(Uuid, Uuid)> = match sqlx::query_as(
        "DELETE FROM messages
         WHERE id IN (
             SELECT id FROM messages WHERE expires_at IS NOT NULL AND expires_at <= NOW() LIMIT 100
         )
         RETURNING id, chat_id",
    )
    .fetch_all(&state.db)
    .await
    {
        Ok(r) => r,
        Err(_) => return,
    };

    for (msg_id, chat_id) in rows {
        if let Ok(members) = chat_member_ids(&state.db, chat_id).await {
            let _ = super::chat_actions::broadcast_message(
                state,
                &members,
                "message.deleted",
                serde_json::json!({"id": msg_id, "chat_id": chat_id}),
            )
            .await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bot_defaults_to_private() {
        let req: CreateBotRequest =
            serde_json::from_value(serde_json::json!({"name": "Helper"})).unwrap();
        assert!(req.is_private);
        assert!(!req.allow_critical_push);
    }

    #[test]
    fn auto_logins_differ_for_bots_created_in_the_same_millisecond() {
        let first = default_bot_login(Uuid::from_u128(0x01950000_0000_7000_8000_000000000001));
        let next = default_bot_login(Uuid::from_u128(0x01950000_0000_7000_8000_000000000002));
        assert_ne!(first, next);
        assert!(validate_bot_username(&first).is_ok());
    }

    #[test]
    fn plain_push_preview_strips_markdown_and_uses_card_title() {
        assert_eq!(plain_push_preview("**Hello** `world`", None), "Hello world");
        let card = BotCard {
            title: Some("Deploy OK".into()),
            severity: Some("success".into()),
            ..Default::default()
        };
        assert_eq!(plain_push_preview("", Some(&card)), "Deploy OK");
    }
}
