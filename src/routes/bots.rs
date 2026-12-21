use axum::body::Body;
use axum::extract::{Multipart, Path, Query, State};
use axum::http::header::{AUTHORIZATION, CONTENT_TYPE};
use axum::http::{HeaderMap, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::Utc;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use uuid::Uuid;

use crate::auth::generate_random_token;
use crate::errors::{ApiError, ApiResult};
use crate::routes::chats::{chat_member_ids, require_membership};
use crate::routes::users::{detect_image_mime, read_avatar_upload};
use crate::state::{AppState, AuthenticatedUser};
use crate::webhooks::BotButton;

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
        "created_at": b.created_at,
        "updated_at": b.updated_at,
    });
    if include_webhook {
        val["outbound_webhook_url"] = serde_json::json!(b.outbound_webhook_url);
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
    let pattern = format!("%{}%", query.q.as_deref().unwrap_or("").trim().to_ascii_lowercase());
    let include_public = query.include_public.unwrap_or(false);
    let rows: Vec<BotRow> = if include_public {
        sqlx::query_as(
            "SELECT id, owner_id, username, name, description, avatar_key, token_prefix, outbound_webhook_url,
                    trigger_mentions, trigger_dm, trigger_buttons, is_private, created_at, updated_at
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
                    trigger_mentions, trigger_dm, trigger_buttons, is_private, created_at, updated_at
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
                           outbound_webhook_url, trigger_mentions, trigger_dm, trigger_buttons, is_private)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)",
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
    .execute(&state.db)
    .await?;

    let bot: BotRow = sqlx::query_as(
        "SELECT id, owner_id, username, name, description, avatar_key, token_prefix, outbound_webhook_url,
                trigger_mentions, trigger_dm, trigger_buttons, is_private, created_at, updated_at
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
                trigger_mentions, trigger_dm, trigger_buttons, is_private, created_at, updated_at
         FROM bots WHERE id = $1",
    )
    .bind(bot_id)
    .fetch_optional(&state.db)
    .await?
    .ok_or_else(|| ApiError::not_found("Bot not found"))?;
    Ok(Json(serialize_bot(&bot, bot.owner_id == auth.id || auth.is_root)))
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
}

async fn update_bot(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
    Path(bot_id): Path<Uuid>,
    Json(req): Json<UpdateBotRequest>,
) -> ApiResult<Json<serde_json::Value>> {
    let bot: BotRow = sqlx::query_as(
        "SELECT id, owner_id, username, name, description, avatar_key, token_prefix, outbound_webhook_url,
                trigger_mentions, trigger_dm, trigger_buttons, is_private, created_at, updated_at
         FROM bots WHERE id = $1",
    )
    .bind(bot_id)
    .fetch_optional(&state.db)
    .await?
    .ok_or_else(|| ApiError::not_found("Bot not found"))?;

    if bot.owner_id != auth.id && !auth.is_root {
        return Err(ApiError::forbidden("Only the bot owner can update this bot"));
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
             trigger_mentions = $5, trigger_dm = $6, trigger_buttons = $7, is_private = $8, updated_at = NOW()
         WHERE id = $9",
    )
    .bind(&username)
    .bind(&name)
    .bind(description.trim())
    .bind(&outbound)
    .bind(req.trigger_mentions.unwrap_or(bot.trigger_mentions))
    .bind(req.trigger_dm.unwrap_or(bot.trigger_dm))
    .bind(req.trigger_buttons.unwrap_or(bot.trigger_buttons))
    .bind(req.is_private.unwrap_or(bot.is_private))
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
        return Err(ApiError::forbidden("Only the bot owner can delete this bot"));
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
        return Err(ApiError::forbidden("Only the bot owner can reroll the token"));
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

#[derive(Deserialize)]
struct InboundWebhookRequest {
    chat_id: Option<Uuid>,
    content: String,
    #[serde(default)]
    buttons: Vec<BotButton>,
    #[serde(default)]
    update_message_id: Option<Uuid>,
}

async fn inbound_bot_webhook(
    State(state): State<AppState>,
    Path(bot_ref): Path<String>,
    headers: HeaderMap,
    Json(req): Json<InboundWebhookRequest>,
) -> ApiResult<Json<serde_json::Value>> {
    state.guard.check_rate(&format!("webhook:{bot_ref}"))?;

    let token = headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .filter(|v| v.starts_with(TOKEN_PREFIX) && v.len() == TOKEN_PREFIX.len() + TOKEN_BYTES * 2)
        .ok_or_else(ApiError::invalid_bot_token)?;

    let row: Option<(Uuid, Uuid, String, Vec<u8>)> = if let Ok(uuid) = Uuid::parse_str(bot_ref.trim()) {
        sqlx::query_as("SELECT id, owner_id, name, api_token_hash FROM bots WHERE api_token_hash IS NOT NULL AND id = $1")
            .bind(uuid)
            .fetch_optional(&state.db)
            .await?
    } else {
        sqlx::query_as(
            "SELECT id, owner_id, name, api_token_hash FROM bots WHERE api_token_hash IS NOT NULL AND LOWER(username) = LOWER($1)",
        )
        .bind(bot_ref.trim())
        .fetch_optional(&state.db)
        .await?
    };
    let (bot_id, owner_id, bot_name, expected_hash) =
        row.ok_or_else(ApiError::invalid_bot_token)?;
    let provided_hash = Sha256::digest(token.as_bytes());
    if !bool::from(provided_hash[..].ct_eq(&expected_hash)) {
        return Err(ApiError::invalid_bot_token());
    }

    let content = req.content.trim().to_string();
    if content.is_empty() || content.len() > 16_000 {
        return Err(ApiError::validation("content must be 1..16000 characters"));
    }
    if req.buttons.len() > 16 {
        return Err(ApiError::validation("Maximum 16 interactive buttons per message"));
    }
    let buttons_json = serde_json::to_value(&req.buttons)
        .map_err(|_| ApiError::validation("Invalid buttons payload"))?;

    let target_chat_id = match req.chat_id {
        Some(cid) => {
            let allowed: Option<(Uuid,)> = sqlx::query_as(
                "SELECT bot_id FROM chat_bots WHERE chat_id = $1 AND bot_id = $2",
            )
            .bind(cid)
            .bind(bot_id)
            .fetch_optional(&state.db)
            .await?;
            if allowed.is_none() {
                return Err(ApiError::bot_forbidden(
                    "Bot has not been added to the target chat",
                ));
            }
            cid
        }
        None => ensure_user_bot_dm(&state.db, bot_id, owner_id, &bot_name).await?,
    };

    if let Some(edit_id) = req.update_message_id {
        let updated = sqlx::query(
            "UPDATE messages
             SET content = $1, buttons = $2, updated_at = NOW()
             WHERE id = $3 AND chat_id = $4 AND sender_bot_id = $5",
        )
        .bind(&content)
        .bind(&buttons_json)
        .bind(edit_id)
        .bind(target_chat_id)
        .bind(bot_id)
        .execute(&state.db)
        .await?;
        if updated.rows_affected() == 0 {
            return Err(ApiError::not_found("Target bot message not found"));
        }
        let payload = serde_json::json!({
            "id": edit_id,
            "chat_id": target_chat_id,
            "sender_bot_id": bot_id,
            "sender_name": bot_name,
            "content": content,
            "buttons": buttons_json,
            "updated_at": Utc::now(),
        });
        let members = chat_member_ids(&state.db, target_chat_id).await?;
        super::chat_actions::broadcast_message(&state, &members, "message.updated", payload.clone()).await?;
        return Ok(Json(payload));
    }

    let msg_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO messages (id, chat_id, sender_bot_id, content, buttons)
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(msg_id)
    .bind(target_chat_id)
    .bind(bot_id)
    .bind(&content)
    .bind(&buttons_json)
    .execute(&state.db)
    .await?;

    sqlx::query("UPDATE chats SET updated_at = NOW() WHERE id = $1")
        .bind(target_chat_id)
        .execute(&state.db)
        .await?;

    let payload = serde_json::json!({
        "id": msg_id,
        "chat_id": target_chat_id,
        "sender_user_id": null,
        "sender_bot_id": bot_id,
        "sender_name": bot_name,
        "content": content,
        "attachments": [],
        "buttons": buttons_json,
        "created_at": Utc::now(),
        "updated_at": Utc::now(),
    });

    let members = chat_member_ids(&state.db, target_chat_id).await?;
    super::chat_actions::broadcast_message(&state, &members, "message.created", payload.clone()).await?;

    if !members.is_empty() {
        let push = state.push.clone();
        let db = state.db.clone();
        let preview: String = content.chars().take(120).collect();
        tokio::spawn(async move {
            push.notify_users(
                &db,
                &members,
                "message.created",
                target_chat_id,
                msg_id,
                Some((&bot_name, &preview)),
            )
            .await;
        });
    }

    Ok(Json(payload))
}

async fn trigger_button_action(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
    Path((message_id, action_id)): Path<(Uuid, String)>,
) -> ApiResult<Json<serde_json::Value>> {
    let row: Option<(Uuid, Option<Uuid>, serde_json::Value)> =
        sqlx::query_as("SELECT chat_id, sender_bot_id, buttons FROM messages WHERE id = $1")
            .bind(message_id)
            .fetch_optional(&state.db)
            .await?;
    let (chat_id, sender_bot_id, buttons_val) =
        row.ok_or_else(|| ApiError::not_found("Message not found"))?;
    require_membership(&state.db, chat_id, auth.id).await?;

    let bot_id = sender_bot_id
        .ok_or_else(|| ApiError::validation("Message was not sent by a bot"))?;
    let buttons: Vec<BotButton> =
        serde_json::from_value(buttons_val).unwrap_or_default();
    let button = buttons
        .into_iter()
        .find(|b| b.id == action_id)
        .ok_or_else(|| ApiError::not_found("Button action not found on message"))?;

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
        return Err(ApiError::bot_forbidden("Button callbacks are disabled on this bot"));
    }
    let api_token_hash = api_token_hash.ok_or_else(ApiError::invalid_bot_token)?;
    let url = outbound_url.ok_or_else(|| {
        ApiError::webhook_failed("Bot has no outbound_webhook_url configured")
    })?;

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
        "user": {
            "id": auth.id,
            "username": username,
            "display_name": display_name,
        },
        "timestamp": Utc::now(),
    });

    let response = state
        .webhooks
        .dispatch(&url, &api_token_hash, "action_click", &event_payload)
        .await?;

    let mut ephemeral_notice = None;
    if let Some(reply) = response {
        ephemeral_notice = reply.ephemeral_notice;
        if reply.update_content.is_some() || reply.update_buttons.is_some() {
            let current: (String, serde_json::Value) =
                sqlx::query_as("SELECT content, buttons FROM messages WHERE id = $1")
                    .bind(message_id)
                    .fetch_one(&state.db)
                    .await?;
            let new_content = reply.update_content.unwrap_or(current.0);
            let new_buttons = match reply.update_buttons {
                Some(b) => serde_json::to_value(b).unwrap_or(current.1),
                None => current.1,
            };
            sqlx::query(
                "UPDATE messages SET content = $1, buttons = $2, updated_at = NOW() WHERE id = $3",
            )
            .bind(&new_content)
            .bind(&new_buttons)
            .bind(message_id)
            .execute(&state.db)
            .await?;

            let members = chat_member_ids(&state.db, chat_id).await?;
            super::chat_actions::broadcast_message(&state, &members, "message.updated",
                    serde_json::json!({
                        "id": message_id,
                        "chat_id": chat_id,
                        "sender_bot_id": bot_id,
                        "sender_name": bot_name,
                        "content": new_content,
                        "buttons": new_buttons,
                        "updated_at": Utc::now(),
                    }),
                ).await?;
        }
    }

    Ok(Json(serde_json::json!({
        "status": "dispatched",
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
        let chat_kind: Option<(String,)> =
            sqlx::query_as("SELECT kind FROM chats WHERE id = $1")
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
                .dispatch(&url, &bot.api_token_hash, "message", &payload)
                .await
            {
                tracing::warn!(bot_id = %bot.id, error = %e.message, "outbound bot message trigger failed");
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bot_defaults_to_private() {
        let req: CreateBotRequest = serde_json::from_value(serde_json::json!({"name": "Helper"})).unwrap();
        assert!(req.is_private);
    }

    #[test]
    fn auto_logins_differ_for_bots_created_in_the_same_millisecond() {
        let first = default_bot_login(Uuid::from_u128(0x01950000_0000_7000_8000_000000000001));
        let next = default_bot_login(Uuid::from_u128(0x01950000_0000_7000_8000_000000000002));
        assert_ne!(first, next);
        assert!(validate_bot_username(&first).is_ok());
    }
}
