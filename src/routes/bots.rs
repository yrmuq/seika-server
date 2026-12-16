use axum::body::Body;
use axum::extract::{Multipart, Path, State};
use axum::http::header::{AUTHORIZATION, CONTENT_TYPE};
use axum::http::{HeaderMap, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::Utc;
use serde::Deserialize;
use subtle::ConstantTimeEq;
use uuid::Uuid;

use crate::auth::{generate_random_token, sha256_hex};
use crate::errors::{ApiError, ApiResult};
use crate::routes::chats::{chat_member_ids, require_membership};
use crate::routes::users::{detect_image_mime, read_avatar_upload};
use crate::state::{AppState, AuthenticatedUser};
use crate::webhooks::BotButton;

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
        .route("/api/v1/bots/{id}/reroll-token", post(reroll_token))
        .route("/api/v1/bots/{id}/reroll-secret", post(reroll_secret))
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

async fn list_my_bots(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
) -> ApiResult<Json<Vec<serde_json::Value>>> {
    let rows: Vec<BotRow> = sqlx::query_as(
        "SELECT id, owner_id, username, name, description, avatar_key, token_prefix, outbound_webhook_url,
                trigger_mentions, trigger_dm, trigger_buttons, created_at, updated_at
         FROM bots WHERE owner_id = $1 ORDER BY created_at DESC",
    )
    .bind(auth.id)
    .fetch_all(&state.db)
    .await?;

    Ok(Json(rows.iter().map(|b| serialize_bot(b, true)).collect()))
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
}

fn default_true() -> bool {
    true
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
        format!("bot_{}", &bot_id.simple().to_string()[..8])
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

    let api_token = format!("skb_{}", generate_random_token(32));
    let api_token_hash = sha256_hex(&api_token);
    let token_prefix: String = api_token.chars().take(9).collect();
    let signing_secret = format!("sks_{}", generate_random_token(32));

    sqlx::query(
        "INSERT INTO bots (id, owner_id, username, name, description, api_token_hash, token_prefix, signing_secret,
                           outbound_webhook_url, trigger_mentions, trigger_dm, trigger_buttons)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)",
    )
    .bind(bot_id)
    .bind(auth.id)
    .bind(&username)
    .bind(name)
    .bind(req.description.trim())
    .bind(&api_token_hash)
    .bind(&token_prefix)
    .bind(&signing_secret)
    .bind(&outbound)
    .bind(req.trigger_mentions)
    .bind(req.trigger_dm)
    .bind(req.trigger_buttons)
    .execute(&state.db)
    .await?;

    let bot: BotRow = sqlx::query_as(
        "SELECT id, owner_id, username, name, description, avatar_key, token_prefix, outbound_webhook_url,
                trigger_mentions, trigger_dm, trigger_buttons, created_at, updated_at
         FROM bots WHERE id = $1",
    )
    .bind(bot_id)
    .fetch_one(&state.db)
    .await?;

    let dm_chat_id = ensure_owner_bot_dm(&state.db, bot.id, auth.id, &bot.name).await?;

    let mut out = serialize_bot(&bot, true);
    out["api_token"] = serde_json::json!(api_token);
    out["signing_secret"] = serde_json::json!(signing_secret);
    out["dm_chat_id"] = serde_json::json!(dm_chat_id);
    Ok(Json(out))
}

async fn ensure_owner_bot_dm(
    db: &sqlx::PgPool,
    bot_id: Uuid,
    owner_id: Uuid,
    bot_name: &str,
) -> ApiResult<Uuid> {
    let direct_key = format!("bot:{bot_id}:{owner_id}");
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
    .bind(owner_id)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO chat_bots (chat_id, bot_id, added_by) VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
    )
    .bind(chat_id)
    .bind(bot_id)
    .bind(owner_id)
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
                trigger_mentions, trigger_dm, trigger_buttons, created_at, updated_at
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
}

async fn update_bot(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
    Path(bot_id): Path<Uuid>,
    Json(req): Json<UpdateBotRequest>,
) -> ApiResult<Json<serde_json::Value>> {
    let bot: BotRow = sqlx::query_as(
        "SELECT id, owner_id, username, name, description, avatar_key, token_prefix, outbound_webhook_url,
                trigger_mentions, trigger_dm, trigger_buttons, created_at, updated_at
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
             trigger_mentions = $5, trigger_dm = $6, trigger_buttons = $7, updated_at = NOW()
         WHERE id = $8",
    )
    .bind(&username)
    .bind(&name)
    .bind(description.trim())
    .bind(&outbound)
    .bind(req.trigger_mentions.unwrap_or(bot.trigger_mentions))
    .bind(req.trigger_dm.unwrap_or(bot.trigger_dm))
    .bind(req.trigger_buttons.unwrap_or(bot.trigger_buttons))
    .bind(bot_id)
    .execute(&state.db)
    .await?;

    let direct_key = format!("bot:{bot_id}:{}", bot.owner_id);
    let _ = sqlx::query("UPDATE chats SET name = $1, updated_at = NOW() WHERE direct_key = $2")
        .bind(&name)
        .bind(&direct_key)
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
    let direct_key = format!("bot:{bot_id}:{owner_id}");
    let _ = sqlx::query("DELETE FROM chats WHERE direct_key = $1")
        .bind(&direct_key)
        .execute(&state.db)
        .await;
    sqlx::query("DELETE FROM bots WHERE id = $1")
        .bind(bot_id)
        .execute(&state.db)
        .await?;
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

    let api_token = format!("skb_{}", generate_random_token(32));
    let hash = sha256_hex(&api_token);
    let token_prefix: String = api_token.chars().take(9).collect();
    sqlx::query(
        "UPDATE bots SET api_token_hash = $1, token_prefix = $2, updated_at = NOW() WHERE id = $3",
    )
    .bind(&hash)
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

async fn reroll_secret(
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
            "Only the bot owner can reroll the signing secret",
        ));
    }

    let signing_secret = format!("sks_{}", generate_random_token(32));
    sqlx::query("UPDATE bots SET signing_secret = $1, updated_at = NOW() WHERE id = $2")
        .bind(&signing_secret)
        .bind(bot_id)
        .execute(&state.db)
        .await?;

    Ok(Json(serde_json::json!({
        "bot_id": bot_id,
        "signing_secret": signing_secret,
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
        .ok_or_else(ApiError::invalid_bot_token)?;

    let row: Option<(Uuid, Uuid, String, String)> = if let Ok(uuid) = Uuid::parse_str(bot_ref.trim())
    {
        sqlx::query_as("SELECT id, owner_id, name, api_token_hash FROM bots WHERE id = $1")
            .bind(uuid)
            .fetch_optional(&state.db)
            .await?
    } else {
        sqlx::query_as(
            "SELECT id, owner_id, name, api_token_hash FROM bots WHERE LOWER(username) = LOWER($1)",
        )
        .bind(bot_ref.trim())
        .fetch_optional(&state.db)
        .await?
    };
    let (bot_id, owner_id, bot_name, expected_hash) =
        row.ok_or_else(ApiError::invalid_bot_token)?;
    let provided_hash = sha256_hex(token);
    if !bool::from(provided_hash.as_bytes().ct_eq(expected_hash.as_bytes())) {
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
        None => ensure_owner_bot_dm(&state.db, bot_id, owner_id, &bot_name).await?,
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
        state
            .ws
            .broadcast_to(&members, "message.updated", payload.clone())
            .await;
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
    state
        .ws
        .broadcast_to(&members, "message.created", payload.clone())
        .await;

    let offline: Vec<Uuid> = members
        .into_iter()
        .filter(|uid| !state.ws.is_online(*uid))
        .collect();
    if !offline.is_empty() {
        let push = state.push.clone();
        let db = state.db.clone();
        let preview: String = content.chars().take(120).collect();
        tokio::spawn(async move {
            push.notify_users(
                &db,
                &offline,
                &bot_name,
                &preview,
                "message.created",
                target_chat_id,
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

    let bot_row: Option<(String, Option<String>, String, bool)> = sqlx::query_as(
        "SELECT name, outbound_webhook_url, signing_secret, trigger_buttons
         FROM bots WHERE id = $1",
    )
    .bind(bot_id)
    .fetch_optional(&state.db)
    .await?;
    let (bot_name, outbound_url, signing_secret, trigger_buttons) =
        bot_row.ok_or_else(|| ApiError::not_found("Bot not found"))?;

    if !trigger_buttons {
        return Err(ApiError::bot_forbidden("Button callbacks are disabled on this bot"));
    }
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
        .dispatch(&url, &signing_secret, "action_click", &event_payload)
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
            state
                .ws
                .broadcast_to(
                    &members,
                    "message.updated",
                    serde_json::json!({
                        "id": message_id,
                        "chat_id": chat_id,
                        "sender_bot_id": bot_id,
                        "sender_name": bot_name,
                        "content": new_content,
                        "buttons": new_buttons,
                        "updated_at": Utc::now(),
                    }),
                )
                .await;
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
    signing_secret: String,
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
            "SELECT b.id, b.name, b.outbound_webhook_url, b.signing_secret, b.trigger_mentions, b.trigger_dm
             FROM chat_bots cb
             JOIN bots b ON b.id = cb.bot_id
             WHERE cb.chat_id = $1 AND b.outbound_webhook_url IS NOT NULL",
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
                .dispatch(&url, &bot.signing_secret, "message", &payload)
                .await
            {
                tracing::warn!(bot_id = %bot.id, error = %e.message, "outbound bot message trigger failed");
            }
        }
    });
}
