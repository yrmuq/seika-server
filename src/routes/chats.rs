use axum::body::Body;
use axum::extract::{Multipart, Path, Query, State};
use axum::http::Response;
use axum::http::header::CONTENT_TYPE;
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use chrono::{Duration, Utc};
use serde::Deserialize;
use uuid::Uuid;

use crate::errors::{ApiError, ApiResult};
use crate::routes::users::{detect_image_mime, read_avatar_upload};
use crate::state::{AppState, AuthenticatedUser};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/v1/chats", get(list_chats))
        .route("/api/v1/chats/direct", post(create_or_get_direct))
        .route("/api/v1/chats/group", post(create_group))
        .route("/api/v1/chats/{id}", get(get_chat).patch(update_group))
        .route(
            "/api/v1/chats/{id}/avatar",
            get(get_group_avatar).post(upload_group_avatar),
        )
        .route("/api/v1/chats/{id}/members", post(add_member))
        .route(
            "/api/v1/chats/{id}/members/{user_id}",
            delete(remove_member),
        )
        .route("/api/v1/chats/{id}/bots", post(add_bot))
        .route("/api/v1/chats/{id}/bots/{bot_id}", delete(remove_bot))
        .route("/api/v1/chats/{id}/leave", post(leave_group))
        .route("/api/v1/chats/{id}/typing", post(typing))
        .route("/api/v1/chats/{id}/read", post(mark_chat_read))
        .route(
            "/api/v1/chats/{id}/messages",
            get(list_messages).post(send_message),
        )
}

#[derive(sqlx::FromRow)]
struct ChatRow {
    id: Uuid,
    kind: String,
    name: Option<String>,
    avatar_key: Option<String>,
    governance_mode: String,
    owner_id: Option<Uuid>,
    created_at: chrono::DateTime<Utc>,
    updated_at: chrono::DateTime<Utc>,
}

#[derive(sqlx::FromRow)]
struct MemberRow {
    user_id: Uuid,
    username: String,
    display_name: String,
    avatar_key: Option<String>,
    is_founder: bool,
    joined_at: chrono::DateTime<Utc>,
    last_read_at: chrono::DateTime<Utc>,
    last_seen_at: chrono::DateTime<Utc>,
}

#[derive(sqlx::FromRow)]
struct ChatBotRow {
    bot_id: Uuid,
    username: String,
    name: String,
    avatar_key: Option<String>,
    owner_id: Uuid,
}

pub async fn chat_member_ids(db: &sqlx::PgPool, chat_id: Uuid) -> ApiResult<Vec<Uuid>> {
    let rows: Vec<(Uuid,)> = sqlx::query_as("SELECT user_id FROM chat_members WHERE chat_id = $1")
        .bind(chat_id)
        .fetch_all(db)
        .await?;
    Ok(rows.into_iter().map(|(id,)| id).collect())
}

pub async fn require_membership(db: &sqlx::PgPool, chat_id: Uuid, user_id: Uuid) -> ApiResult<()> {
    let exists: Option<(Uuid,)> =
        sqlx::query_as("SELECT user_id FROM chat_members WHERE chat_id = $1 AND user_id = $2")
            .bind(chat_id)
            .bind(user_id)
            .fetch_optional(db)
            .await?;
    if exists.is_none() {
        return Err(ApiError::forbidden("You are not a member of this chat"));
    }
    Ok(())
}

#[derive(sqlx::FromRow)]
struct LastMessageRow {
    call_history: Option<serde_json::Value>,
    content: String,
    sender_bot_id: Option<Uuid>,
    created_at: chrono::DateTime<Utc>,
    has_attachments: bool,
}

async fn load_chat_detail(
    state: &AppState,
    chat: ChatRow,
    viewer_id: Option<Uuid>,
) -> ApiResult<serde_json::Value> {
    let members: Vec<MemberRow> = sqlx::query_as(
        "SELECT cm.user_id, u.username, u.display_name, u.avatar_key, cm.is_founder, cm.joined_at,cm.last_read_at, u.last_seen_at
         FROM chat_members cm
         JOIN users u ON u.id = cm.user_id
         WHERE cm.chat_id = $1
         ORDER BY cm.joined_at ASC",
    )
    .bind(chat.id)
    .fetch_all(&state.db)
    .await?;

    let bots: Vec<ChatBotRow> = sqlx::query_as(
        "SELECT cb.bot_id, b.username, b.name, b.avatar_key, b.owner_id
         FROM chat_bots cb
         JOIN bots b ON b.id = cb.bot_id
         WHERE cb.chat_id = $1
         ORDER BY cb.added_at ASC",
    )
    .bind(chat.id)
    .fetch_all(&state.db)
    .await?;

    let active_call: Option<(Uuid,)> =
        sqlx::query_as("SELECT id FROM calls WHERE chat_id = $1 AND active = TRUE LIMIT 1")
            .bind(chat.id)
            .fetch_optional(&state.db)
            .await?;

    let last_msg: Option<LastMessageRow> = sqlx::query_as(
        "SELECT content, call_history, sender_bot_id, created_at, (jsonb_array_length(attachments) > 0) AS has_attachments
         FROM messages
         WHERE chat_id = $1
         ORDER BY id DESC
         LIMIT 1",
    )
    .bind(chat.id)
    .fetch_optional(&state.db)
    .await?;

    let unread_count: i64 = if let Some(uid) = viewer_id {
        let row: Option<(i64,)> = sqlx::query_as(
            "SELECT COUNT(*)::BIGINT
             FROM messages m
             JOIN chat_members cm ON cm.chat_id = m.chat_id AND cm.user_id = $2
             WHERE m.chat_id = $1
               AND m.call_history IS NULL AND m.created_at > cm.last_read_at
               AND (m.sender_user_id IS NULL OR m.sender_user_id <> $2)",
        )
        .bind(chat.id)
        .bind(uid)
        .fetch_optional(&state.db)
        .await?;
        row.map(|(c,)| c).unwrap_or(0)
    } else {
        0
    };

    let is_bot_dm = chat.kind == "direct" && !bots.is_empty() && members.len() <= 1;
    let last_message_preview = last_msg.as_ref().map(|m| {
        let trimmed = m.content.trim();
        if !trimmed.is_empty() {
            trimmed.chars().take(80).collect::<String>()
        } else if m.has_attachments {
            "[File]".to_string()
        } else {
            String::new()
        }
    });
    let last_message_at = last_msg
        .as_ref()
        .map(|m| m.created_at)
        .unwrap_or(chat.updated_at);
    let last_message_from_bot = last_msg
        .as_ref()
        .map(|m| m.sender_bot_id.is_some())
        .unwrap_or(false);

    let active_cutoff = Utc::now() - Duration::days(state.config.owner_transfer_active_days);

    Ok(serde_json::json!({
        "id": chat.id,
        "kind": chat.kind,
        "name": chat.name,
        "avatar_url": chat.avatar_key.map(|_| format!("/api/v1/chats/{}/avatar", chat.id)),
        "governance_mode": chat.governance_mode,
        "owner_id": chat.owner_id,
        "active_call_id": active_call.map(|(id,)| id),
        "is_bot_dm": is_bot_dm,
        "unread_count": unread_count,
        "last_message_preview": last_message_preview,
        "last_call_history":last_msg.as_ref().and_then(|m|m.call_history.as_ref()),
        "last_message_at": last_message_at,
        "last_message_from_bot": last_message_from_bot,
        "created_at": chat.created_at,
        "updated_at": chat.updated_at,
        "members": members.into_iter().map(|m| serde_json::json!({
            "user_id": m.user_id,
            "username": m.username,
            "display_name": m.display_name,
            "avatar_url": m.avatar_key.map(|_| format!("/api/v1/users/{}/avatar", m.user_id)),
            "is_founder": m.is_founder,
            "joined_at": m.joined_at,"last_read_at":m.last_read_at,
            "last_seen_at": m.last_seen_at,
            "online": state.ws.is_online(m.user_id),
            "eligible_owner_successor": m.last_seen_at >= active_cutoff,
        })).collect::<Vec<_>>(),
        "bots": bots.into_iter().map(|b| serde_json::json!({
            "bot_id": b.bot_id,
            "username": b.username,
            "name": b.name,
            "owner_id": b.owner_id,
            "avatar_url": b.avatar_key.map(|_| format!("/api/v1/bots/{}/avatar", b.bot_id)),
        })).collect::<Vec<_>>(),
    }))
}

async fn list_chats(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
) -> ApiResult<Json<Vec<serde_json::Value>>> {
    let rows: Vec<ChatRow> = sqlx::query_as(
        "SELECT c.id, c.kind, c.name, c.avatar_key, c.governance_mode, c.owner_id, c.created_at, c.updated_at
         FROM chats c
         JOIN chat_members cm ON cm.chat_id = c.id
         WHERE cm.user_id = $1
           AND NOT (
               c.kind = 'direct'
               AND EXISTS (
                   SELECT 1
                   FROM chat_members cm_root
                   JOIN users u_root ON u_root.id = cm_root.user_id
                   WHERE cm_root.chat_id = c.id AND u_root.is_root = TRUE
               )
           )
         ORDER BY c.updated_at DESC",
    )
    .bind(auth.id)
    .fetch_all(&state.db)
    .await?;

    let mut out = Vec::with_capacity(rows.len());
    for chat in rows {
        out.push(load_chat_detail(&state, chat, Some(auth.id)).await?);
    }
    Ok(Json(out))
}

#[derive(Deserialize)]
struct CreateDirectRequest {
    peer_user_id: Uuid,
}

async fn create_or_get_direct(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
    Json(req): Json<CreateDirectRequest>,
) -> ApiResult<Json<serde_json::Value>> {
    if req.peer_user_id == auth.id {
        return Err(ApiError::validation(
            "Cannot create a direct chat with yourself",
        ));
    }
    let peer: Option<(Uuid,)> = sqlx::query_as(
        "SELECT id FROM users WHERE id = $1 AND is_disabled = FALSE AND is_root = FALSE",
    )
    .bind(req.peer_user_id)
    .fetch_optional(&state.db)
    .await?;
    if peer.is_none() {
        return Err(ApiError::not_found("Target user not found"));
    }

    let (a, b) = if auth.id < req.peer_user_id {
        (auth.id, req.peer_user_id)
    } else {
        (req.peer_user_id, auth.id)
    };
    let direct_key = format!("{a}:{b}");

    if let Some(existing) = sqlx::query_as::<_, ChatRow>(
        "SELECT id, kind, name, avatar_key, governance_mode, owner_id, created_at, updated_at
         FROM chats WHERE direct_key = $1",
    )
    .bind(&direct_key)
    .fetch_optional(&state.db)
    .await?
    {
        return Ok(Json(
            load_chat_detail(&state, existing, Some(auth.id)).await?,
        ));
    }

    let chat_id = Uuid::now_v7();
    let mut tx = state.db.begin().await?;
    sqlx::query(
        "INSERT INTO chats (id, kind, governance_mode, direct_key)
         VALUES ($1, 'direct', 'direct', $2)",
    )
    .bind(chat_id)
    .bind(&direct_key)
    .execute(&mut *tx)
    .await?;

    for uid in [auth.id, req.peer_user_id] {
        sqlx::query(
            "INSERT INTO chat_members (chat_id, user_id, is_founder) VALUES ($1, $2, TRUE)",
        )
        .bind(chat_id)
        .bind(uid)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;

    let chat: ChatRow = sqlx::query_as(
        "SELECT id, kind, name, avatar_key, governance_mode, owner_id, created_at, updated_at
         FROM chats WHERE id = $1",
    )
    .bind(chat_id)
    .fetch_one(&state.db)
    .await?;
    let detail = load_chat_detail(&state, chat, Some(auth.id)).await?;
    state
        .ws
        .broadcast_to(&[auth.id, req.peer_user_id], "chat.created", detail.clone())
        .await;
    Ok(Json(detail))
}

#[derive(Deserialize)]
struct CreateGroupRequest {
    name: String,
    governance_mode: String, // "owner" | "communist"
    #[serde(default)]
    member_ids: Vec<Uuid>,
    #[serde(default)]
    bot_ids: Vec<Uuid>,
}

async fn create_group(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
    Json(req): Json<CreateGroupRequest>,
) -> ApiResult<Json<serde_json::Value>> {
    let name = req.name.trim();
    if name.is_empty() || name.len() > 80 {
        return Err(ApiError::validation("Group name must be 1..80 characters"));
    }
    let gov = req.governance_mode.trim().to_ascii_lowercase();
    if gov != "owner" && gov != "communist" {
        return Err(ApiError::validation(
            "governance_mode must be 'owner' or 'communist'",
        ));
    }

    let chat_id = Uuid::now_v7();
    let owner_id = if gov == "owner" { Some(auth.id) } else { None };

    let mut unique_members = vec![auth.id];
    for id in req.member_ids {
        if !unique_members.contains(&id) {
            unique_members.push(id);
        }
    }

    let mut tx = state.db.begin().await?;
    sqlx::query(
        "INSERT INTO chats (id, kind, name, governance_mode, owner_id)
         VALUES ($1, 'group', $2, $3, $4)",
    )
    .bind(chat_id)
    .bind(name)
    .bind(&gov)
    .bind(owner_id)
    .execute(&mut *tx)
    .await?;

    for uid in &unique_members {
        let valid: Option<(Uuid,)> = if *uid == auth.id {
            sqlx::query_as("SELECT id FROM users WHERE id = $1 AND is_disabled = FALSE")
                .bind(uid)
                .fetch_optional(&mut *tx)
                .await?
        } else {
            sqlx::query_as(
                "SELECT id FROM users WHERE id = $1 AND is_disabled = FALSE AND is_root = FALSE",
            )
            .bind(uid)
            .fetch_optional(&mut *tx)
            .await?
        };
        if valid.is_some() {
            sqlx::query(
                "INSERT INTO chat_members (chat_id, user_id, is_founder)
                 VALUES ($1, $2, TRUE) ON CONFLICT DO NOTHING",
            )
            .bind(chat_id)
            .bind(uid)
            .execute(&mut *tx)
            .await?;
        }
    }

    for bid in req.bot_ids {
        let valid: Option<(Uuid,)> = sqlx::query_as("SELECT id FROM bots WHERE id = $1")
            .bind(bid)
            .fetch_optional(&mut *tx)
            .await?;
        if valid.is_some() {
            sqlx::query(
                "INSERT INTO chat_bots (chat_id, bot_id, added_by)
                 VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
            )
            .bind(chat_id)
            .bind(bid)
            .bind(auth.id)
            .execute(&mut *tx)
            .await?;
        }
    }
    tx.commit().await?;

    let chat: ChatRow = sqlx::query_as(
        "SELECT id, kind, name, avatar_key, governance_mode, owner_id, created_at, updated_at
         FROM chats WHERE id = $1",
    )
    .bind(chat_id)
    .fetch_one(&state.db)
    .await?;
    let detail = load_chat_detail(&state, chat, Some(auth.id)).await?;
    let members = chat_member_ids(&state.db, chat_id).await?;
    state
        .ws
        .broadcast_to(&members, "chat.created", detail.clone())
        .await;
    Ok(Json(detail))
}

async fn get_chat(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
    Path(chat_id): Path<Uuid>,
) -> ApiResult<Json<serde_json::Value>> {
    require_membership(&state.db, chat_id, auth.id).await?;
    let chat: ChatRow = sqlx::query_as(
        "SELECT id, kind, name, avatar_key, governance_mode, owner_id, created_at, updated_at
         FROM chats WHERE id = $1",
    )
    .bind(chat_id)
    .fetch_optional(&state.db)
    .await?
    .ok_or_else(|| ApiError::not_found("Chat not found"))?;
    Ok(Json(load_chat_detail(&state, chat, Some(auth.id)).await?))
}

#[derive(Deserialize)]
struct ReadCursor {
    through: Option<Uuid>,
}

async fn mark_chat_read(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
    Path(chat_id): Path<Uuid>,
    Query(query): Query<ReadCursor>,
) -> ApiResult<Json<serde_json::Value>> {
    require_membership(&state.db, chat_id, auth.id).await?;
    let at:Option<chrono::DateTime<Utc>>=sqlx::query_scalar(
      "UPDATE chat_members SET last_read_at=GREATEST(last_read_at,
       CASE WHEN $3::uuid IS NULL THEN NOW() ELSE (SELECT created_at FROM messages WHERE id=$3 AND chat_id=$1) END)
       WHERE chat_id=$1 AND user_id=$2 RETURNING last_read_at")
       .bind(chat_id).bind(auth.id).bind(query.through).fetch_optional(&state.db).await?;
    if let Some(at) = at {
        let members = chat_member_ids(&state.db, chat_id).await?;
        state
            .ws
            .broadcast_to(
                &members,
                "chat.read",
                serde_json::json!({"chat_id":chat_id,"user_id":auth.id,"at":at}),
            )
            .await;
    }
    Ok(Json(serde_json::json!({"ok":true})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Typing {
    action: String,
}

async fn typing(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
    Path(chat_id): Path<Uuid>,
    Json(body): Json<Typing>,
) -> ApiResult<Json<serde_json::Value>> {
    if !matches!(body.action.as_str(), "typing" | "erasing" | "idle") {
        return Err(ApiError::validation("Unknown typing action"));
    }
    require_membership(&state.db, chat_id, auth.id).await?;
    let mut members = chat_member_ids(&state.db, chat_id).await?;
    members.retain(|id| *id != auth.id);
    state
        .ws
        .broadcast_to(
            &members,
            "chat.typing",
            serde_json::json!({"chat_id":chat_id,"user_id":auth.id,"action":body.action}),
        )
        .await;
    Ok(Json(serde_json::json!({"ok":true})))
}

async fn require_owner_mode_and_owner(
    db: &sqlx::PgPool,
    chat_id: Uuid,
    user_id: Uuid,
) -> ApiResult<()> {
    let row: Option<(String, String, Option<Uuid>)> =
        sqlx::query_as("SELECT kind, governance_mode, owner_id FROM chats WHERE id = $1")
            .bind(chat_id)
            .fetch_optional(db)
            .await?;
    let (kind, gov, owner_id) = row.ok_or_else(|| ApiError::not_found("Chat not found"))?;
    if kind != "group" {
        return Err(ApiError::invalid_governance(
            "Action only applies to groups",
        ));
    }
    if gov == "communist" {
        return Err(ApiError::communist_requires_vote());
    }
    if owner_id != Some(user_id) {
        return Err(ApiError::forbidden(
            "Only the group creator can modify this group",
        ));
    }
    Ok(())
}

#[derive(Deserialize)]
struct UpdateGroupRequest {
    name: String,
}

async fn update_group(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
    Path(chat_id): Path<Uuid>,
    Json(req): Json<UpdateGroupRequest>,
) -> ApiResult<Json<serde_json::Value>> {
    require_owner_mode_and_owner(&state.db, chat_id, auth.id).await?;
    let name = req.name.trim();
    if name.is_empty() || name.len() > 80 {
        return Err(ApiError::validation("Group name must be 1..80 characters"));
    }
    sqlx::query("UPDATE chats SET name = $1, updated_at = NOW() WHERE id = $2")
        .bind(name)
        .bind(chat_id)
        .execute(&state.db)
        .await?;

    let chat: ChatRow = sqlx::query_as(
        "SELECT id, kind, name, avatar_key, governance_mode, owner_id, created_at, updated_at
         FROM chats WHERE id = $1",
    )
    .bind(chat_id)
    .fetch_one(&state.db)
    .await?;
    let detail = load_chat_detail(&state, chat, Some(auth.id)).await?;
    let members = chat_member_ids(&state.db, chat_id).await?;
    state
        .ws
        .broadcast_to(&members, "chat.updated", detail.clone())
        .await;
    Ok(Json(detail))
}

async fn upload_group_avatar(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
    Path(chat_id): Path<Uuid>,
    mut multipart: Multipart,
) -> ApiResult<Json<serde_json::Value>> {
    require_owner_mode_and_owner(&state.db, chat_id, auth.id).await?;
    let (data, _ct) = read_avatar_upload(&mut multipart).await?;
    let key = format!("avatars/group-{chat_id}-{}.img", Uuid::now_v7());
    state.storage.put(&key, &data).await?;

    let old: Option<(Option<String>,)> =
        sqlx::query_as("SELECT avatar_key FROM chats WHERE id = $1")
            .bind(chat_id)
            .fetch_optional(&state.db)
            .await?;

    sqlx::query("UPDATE chats SET avatar_key = $1, updated_at = NOW() WHERE id = $2")
        .bind(&key)
        .bind(chat_id)
        .execute(&state.db)
        .await?;

    if let Some((Some(old_key),)) = old {
        let _ = state.storage.delete(&old_key).await;
    }

    let members = chat_member_ids(&state.db, chat_id).await?;
    let payload = serde_json::json!({
        "chat_id": chat_id,
        "avatar_url": format!("/api/v1/chats/{chat_id}/avatar"),
    });
    state
        .ws
        .broadcast_to(&members, "chat.updated", payload.clone())
        .await;
    Ok(Json(payload))
}

async fn get_group_avatar(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
    Path(chat_id): Path<Uuid>,
) -> ApiResult<Response<Body>> {
    require_membership(&state.db, chat_id, auth.id).await?;
    let row: Option<(Option<String>,)> =
        sqlx::query_as("SELECT avatar_key FROM chats WHERE id = $1")
            .bind(chat_id)
            .fetch_optional(&state.db)
            .await?;
    let key = row
        .and_then(|(k,)| k)
        .ok_or_else(|| ApiError::not_found("Group avatar not found"))?;
    let bytes = state.storage.get(&key).await?;
    Response::builder()
        .header(CONTENT_TYPE, detect_image_mime(&bytes))
        .body(Body::from(bytes))
        .map_err(|_| ApiError::internal("Failed to build avatar response"))
}

#[derive(Deserialize)]
struct AddMemberRequest {
    user_id: Uuid,
}

async fn add_member(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
    Path(chat_id): Path<Uuid>,
    Json(req): Json<AddMemberRequest>,
) -> ApiResult<Json<serde_json::Value>> {
    require_owner_mode_and_owner(&state.db, chat_id, auth.id).await?;
    let exists: Option<(Uuid,)> = sqlx::query_as(
        "SELECT id FROM users WHERE id = $1 AND is_disabled = FALSE AND is_root = FALSE",
    )
    .bind(req.user_id)
    .fetch_optional(&state.db)
    .await?;
    if exists.is_none() {
        return Err(ApiError::not_found("User not found"));
    }
    sqlx::query(
        "INSERT INTO chat_members (chat_id, user_id, is_founder)
         VALUES ($1, $2, FALSE) ON CONFLICT DO NOTHING",
    )
    .bind(chat_id)
    .bind(req.user_id)
    .execute(&state.db)
    .await?;

    let members = chat_member_ids(&state.db, chat_id).await?;
    let payload = serde_json::json!({ "chat_id": chat_id, "user_id": req.user_id });
    state
        .ws
        .broadcast_to(&members, "chat.member_joined", payload.clone())
        .await;
    Ok(Json(payload))
}

async fn remove_member(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
    Path((chat_id, target_user_id)): Path<(Uuid, Uuid)>,
) -> ApiResult<Json<serde_json::Value>> {
    require_owner_mode_and_owner(&state.db, chat_id, auth.id).await?;
    if target_user_id == auth.id {
        return Err(ApiError::invalid_governance(
            "Group creator must use /leave to exit the group",
        ));
    }
    let members = chat_member_ids(&state.db, chat_id).await?;
    sqlx::query("DELETE FROM chat_members WHERE chat_id = $1 AND user_id = $2")
        .bind(chat_id)
        .bind(target_user_id)
        .execute(&state.db)
        .await?;

    let payload = serde_json::json!({ "chat_id": chat_id, "user_id": target_user_id });
    state
        .ws
        .broadcast_to(&members, "chat.member_left", payload.clone())
        .await;
    Ok(Json(payload))
}

#[derive(Deserialize)]
struct AddBotRequest {
    bot_id: Uuid,
}

async fn add_bot(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
    Path(chat_id): Path<Uuid>,
    Json(req): Json<AddBotRequest>,
) -> ApiResult<Json<serde_json::Value>> {
    require_owner_mode_and_owner(&state.db, chat_id, auth.id).await?;
    let exists: Option<(Uuid,)> = sqlx::query_as("SELECT id FROM bots WHERE id = $1")
        .bind(req.bot_id)
        .fetch_optional(&state.db)
        .await?;
    if exists.is_none() {
        return Err(ApiError::not_found("Bot not found"));
    }
    sqlx::query(
        "INSERT INTO chat_bots (chat_id, bot_id, added_by)
         VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
    )
    .bind(chat_id)
    .bind(req.bot_id)
    .bind(auth.id)
    .execute(&state.db)
    .await?;

    let members = chat_member_ids(&state.db, chat_id).await?;
    let payload = serde_json::json!({ "chat_id": chat_id, "bot_id": req.bot_id });
    state
        .ws
        .broadcast_to(&members, "chat.updated", payload.clone())
        .await;
    Ok(Json(payload))
}

async fn remove_bot(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
    Path((chat_id, bot_id)): Path<(Uuid, Uuid)>,
) -> ApiResult<Json<serde_json::Value>> {
    require_owner_mode_and_owner(&state.db, chat_id, auth.id).await?;
    sqlx::query("DELETE FROM chat_bots WHERE chat_id = $1 AND bot_id = $2")
        .bind(chat_id)
        .bind(bot_id)
        .execute(&state.db)
        .await?;

    let members = chat_member_ids(&state.db, chat_id).await?;
    let payload = serde_json::json!({ "chat_id": chat_id, "removed_bot_id": bot_id });
    state
        .ws
        .broadcast_to(&members, "chat.updated", payload.clone())
        .await;
    Ok(Json(payload))
}

#[derive(Deserialize, Default)]
pub struct LeaveGroupRequest {
    #[serde(default)]
    pub action: Option<String>, // "transfer" | "convert_communist" | "delete"
    #[serde(default)]
    pub new_owner_id: Option<Uuid>,
}

async fn leave_group(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
    Path(chat_id): Path<Uuid>,
    req: Option<Json<LeaveGroupRequest>>,
) -> ApiResult<Json<serde_json::Value>> {
    let req = req.map(|Json(v)| v).unwrap_or_default();
    require_membership(&state.db, chat_id, auth.id).await?;

    let row: (String, String, Option<Uuid>) =
        sqlx::query_as("SELECT kind, governance_mode, owner_id FROM chats WHERE id = $1")
            .bind(chat_id)
            .fetch_one(&state.db)
            .await?;

    let (kind, gov, owner_id) = row;
    if kind != "group" {
        return Err(ApiError::invalid_governance("Cannot leave a direct chat"));
    }

    let members = chat_member_ids(&state.db, chat_id).await?;
    let mut tx = state.db.begin().await?;

    if gov == "owner" && owner_id == Some(auth.id) {
        let other_members: Vec<Uuid> = members
            .iter()
            .copied()
            .filter(|id| *id != auth.id)
            .collect();
        let action = req
            .action
            .as_deref()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();

        if other_members.is_empty() {
            if action != "delete" && !action.is_empty() {
                return Err(ApiError::invalid_governance(
                    "You are the last member; use action 'delete' to close the group",
                ));
            }
            sqlx::query("DELETE FROM chats WHERE id = $1")
                .bind(chat_id)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            return Ok(Json(serde_json::json!({ "status": "group_deleted" })));
        }

        match action.as_str() {
            "transfer" => {
                let target_id = req.new_owner_id.ok_or_else(|| {
                    ApiError::invalid_governance(
                        "Creator must specify new_owner_id when transferring ownership",
                    )
                })?;
                if !other_members.contains(&target_id) {
                    return Err(ApiError::invalid_governance(
                        "Successor must be an existing member of this group",
                    ));
                }
                let (last_seen,): (chrono::DateTime<Utc>,) =
                    sqlx::query_as("SELECT last_seen_at FROM users WHERE id = $1")
                        .bind(target_id)
                        .fetch_one(&mut *tx)
                        .await?;
                let cutoff = Utc::now() - Duration::days(state.config.owner_transfer_active_days);
                if last_seen < cutoff {
                    return Err(ApiError::inactive_successor(
                        state.config.owner_transfer_active_days,
                    ));
                }
                sqlx::query("UPDATE chats SET owner_id = $1, updated_at = NOW() WHERE id = $2")
                    .bind(target_id)
                    .bind(chat_id)
                    .execute(&mut *tx)
                    .await?;
                sqlx::query("DELETE FROM chat_members WHERE chat_id = $1 AND user_id = $2")
                    .bind(chat_id)
                    .bind(auth.id)
                    .execute(&mut *tx)
                    .await?;
                tx.commit().await?;

                state
                    .ws
                    .broadcast_to(
                        &members,
                        "chat.updated",
                        serde_json::json!({
                            "chat_id": chat_id,
                            "owner_id": target_id,
                            "left_user_id": auth.id,
                        }),
                    )
                    .await;
                return Ok(Json(serde_json::json!({
                    "status": "transferred_and_left",
                    "new_owner_id": target_id,
                })));
            }
            "convert_communist" => {
                sqlx::query(
                    "UPDATE chats SET governance_mode = 'communist', owner_id = NULL, updated_at = NOW() WHERE id = $1",
                )
                .bind(chat_id)
                .execute(&mut *tx)
                .await?;
                sqlx::query("DELETE FROM chat_members WHERE chat_id = $1 AND user_id = $2")
                    .bind(chat_id)
                    .bind(auth.id)
                    .execute(&mut *tx)
                    .await?;
                tx.commit().await?;

                state
                    .ws
                    .broadcast_to(
                        &members,
                        "chat.updated",
                        serde_json::json!({
                            "chat_id": chat_id,
                            "governance_mode": "communist",
                            "owner_id": null,
                            "left_user_id": auth.id,
                        }),
                    )
                    .await;
                return Ok(Json(serde_json::json!({
                    "status": "converted_to_communist_and_left",
                })));
            }
            _ => {
                return Err(ApiError::invalid_governance(
                    "Group creator cannot leave without choosing action 'transfer' (active member) or 'convert_communist'",
                ));
            }
        }
    }

    // Regular member leaving
    sqlx::query("DELETE FROM chat_members WHERE chat_id = $1 AND user_id = $2")
        .bind(chat_id)
        .bind(auth.id)
        .execute(&mut *tx)
        .await?;
    let remaining: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM chat_members WHERE chat_id = $1")
        .bind(chat_id)
        .fetch_one(&mut *tx)
        .await?;
    if remaining.0 == 0 {
        sqlx::query("DELETE FROM chats WHERE id = $1")
            .bind(chat_id)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;

    state
        .ws
        .broadcast_to(
            &members,
            "chat.member_left",
            serde_json::json!({ "chat_id": chat_id, "user_id": auth.id }),
        )
        .await;
    Ok(Json(serde_json::json!({ "status": "left" })))
}

#[derive(Deserialize)]
struct MessageQuery {
    before: Option<Uuid>,
    #[serde(default = "default_limit")]
    limit: i64,
}

fn default_limit() -> i64 {
    50
}

#[derive(sqlx::FromRow)]
struct MessageRow {
    call_history: Option<serde_json::Value>,
    id: Uuid,
    chat_id: Uuid,
    sender_user_id: Option<Uuid>,
    sender_bot_id: Option<Uuid>,
    sender_name: Option<String>,
    content: String,
    attachments: serde_json::Value,
    buttons: serde_json::Value,
    created_at: chrono::DateTime<Utc>,
    updated_at: chrono::DateTime<Utc>,
}

async fn list_messages(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
    Path(chat_id): Path<Uuid>,
    Query(query): Query<MessageQuery>,
) -> ApiResult<Json<Vec<serde_json::Value>>> {
    require_membership(&state.db, chat_id, auth.id).await?;
    let limit = query.limit.clamp(1, 200);

    let rows: Vec<MessageRow> = if let Some(before) = query.before {
        sqlx::query_as(
            "SELECT m.id, m.chat_id, m.sender_user_id, m.sender_bot_id,
                    COALESCE(u.display_name, b.name, 'System') AS sender_name,
                    m.content, m.attachments, m.buttons,m.call_history, m.created_at, m.updated_at
             FROM messages m
             LEFT JOIN users u ON u.id = m.sender_user_id
             LEFT JOIN bots b ON b.id = m.sender_bot_id
             WHERE m.chat_id = $1 AND m.id < $2
             ORDER BY m.id DESC
             LIMIT $3",
        )
        .bind(chat_id)
        .bind(before)
        .bind(limit)
        .fetch_all(&state.db)
        .await?
    } else {
        sqlx::query_as(
            "SELECT m.id, m.chat_id, m.sender_user_id, m.sender_bot_id,
                    COALESCE(u.display_name, b.name, 'System') AS sender_name,
                    m.content, m.attachments, m.buttons,m.call_history, m.created_at, m.updated_at
             FROM messages m
             LEFT JOIN users u ON u.id = m.sender_user_id
             LEFT JOIN bots b ON b.id = m.sender_bot_id
             WHERE m.chat_id = $1
             ORDER BY m.id DESC
             LIMIT $2",
        )
        .bind(chat_id)
        .bind(limit)
        .fetch_all(&state.db)
        .await?
    };

    let list = rows
        .into_iter()
        .rev()
        .map(|m| {
            serde_json::json!({
                "id": m.id,
                "chat_id": m.chat_id,
                "sender_user_id": m.sender_user_id,
                "sender_bot_id": m.sender_bot_id,
                "sender_name": m.sender_name,
                "call_history":m.call_history,"content": m.content,
                "attachments": m.attachments,
                "buttons": m.buttons,
                "created_at": m.created_at,
                "updated_at": m.updated_at,
            })
        })
        .collect();
    Ok(Json(list))
}

#[derive(Deserialize)]
struct SendMessageRequest {
    #[serde(default)]
    content: String,
    #[serde(default)]
    attachment_ids: Vec<Uuid>,
}

async fn send_message(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
    Path(chat_id): Path<Uuid>,
    Json(req): Json<SendMessageRequest>,
) -> ApiResult<Json<serde_json::Value>> {
    require_membership(&state.db, chat_id, auth.id).await?;
    let content = req.content.trim().to_string();
    if content.is_empty() && req.attachment_ids.is_empty() {
        return Err(ApiError::validation(
            "Message must include text or at least one attachment",
        ));
    }
    if content.len() > 16_000 {
        return Err(ApiError::validation("Message exceeds 16000 characters"));
    }

    let mut attachments = Vec::new();
    for fid in &req.attachment_ids {
        let row: Option<(Uuid, String, String, i64)> = sqlx::query_as(
            "SELECT id, filename, content_type, size_bytes FROM files WHERE id = $1",
        )
        .bind(fid)
        .fetch_optional(&state.db)
        .await?;
        if let Some((id, filename, content_type, size_bytes)) = row {
            attachments.push(serde_json::json!({
                "id": id,
                "filename": filename,
                "content_type": content_type,
                "size_bytes": size_bytes,
                "url": format!("/api/v1/files/{id}"),
            }));
        }
    }

    let msg_id = Uuid::now_v7();
    let attachments_json = serde_json::Value::Array(attachments);

    let created_at: chrono::DateTime<Utc> = sqlx::query_scalar(
        "INSERT INTO messages (id, chat_id, sender_user_id, content, attachments)
         VALUES ($1, $2, $3, $4, $5) RETURNING created_at",
    )
    .bind(msg_id)
    .bind(chat_id)
    .bind(auth.id)
    .bind(&content)
    .bind(&attachments_json)
    .fetch_one(&state.db)
    .await?;

    sqlx::query("UPDATE chats SET updated_at = NOW() WHERE id = $1")
        .bind(chat_id)
        .execute(&state.db)
        .await?;
    sqlx::query("UPDATE chat_members SET last_read_at = NOW() WHERE chat_id = $1 AND user_id = $2")
        .bind(chat_id)
        .bind(auth.id)
        .execute(&state.db)
        .await?;

    let (sender_name,): (String,) = sqlx::query_as("SELECT display_name FROM users WHERE id = $1")
        .bind(auth.id)
        .fetch_one(&state.db)
        .await?;

    let payload = serde_json::json!({
        "id": msg_id,
        "chat_id": chat_id,
        "sender_user_id": auth.id,
        "sender_bot_id": null,
        "sender_name": sender_name,
        "content": content,
        "attachments": attachments_json,
        "buttons": [],
        "created_at": created_at,
        "updated_at": created_at,
    });

    let members = chat_member_ids(&state.db, chat_id).await?;
    state
        .ws
        .broadcast_to(&members, "message.created", payload.clone())
        .await;

    let offline_targets: Vec<Uuid> = members
        .into_iter()
        .filter(|uid| *uid != auth.id && !state.ws.is_online(*uid))
        .collect();
    if !offline_targets.is_empty() {
        let push = state.push.clone();
        let db = state.db.clone();
        let preview: String = content.chars().take(120).collect();
        let sender_title = sender_name.clone();
        tokio::spawn(async move {
            push.notify_users(
                &db,
                &offline_targets,
                &sender_title,
                &preview,
                "message.created",
                chat_id,
            )
            .await;
        });
    }

    // Trigger outbound webhooks for bots in this group when mentioned
    crate::routes::bots::dispatch_bot_message_triggers(
        state.clone(),
        chat_id,
        msg_id,
        auth.id,
        &sender_name,
        &content,
    );

    Ok(Json(payload))
}
