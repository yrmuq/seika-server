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
        .route("/api/v1/chats/discover", get(discover_groups))
        .route("/api/v1/chats/actions", post(super::chat_actions::apply))
        .route("/api/v1/chats/direct", post(create_or_get_direct))
        .route("/api/v1/chats/group", post(create_group))
        .route("/api/v1/chats/{id}", get(get_chat).patch(update_group))
        .route("/api/v1/chats/{id}/join", post(join_group))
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
        .route(
            "/api/v1/chats/{id}/messages/{message}",
            delete(delete_message).patch(edit_message),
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
    is_private: bool,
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
    gender: String,
    muted_until: i64,
    manual_unread: bool,
    cleared_at: Option<chrono::DateTime<Utc>>,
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
    has_shares: bool,
}

async fn load_chat_detail(
    state: &AppState,
    chat: ChatRow,
    viewer_id: Option<Uuid>,
) -> ApiResult<serde_json::Value> {
    let members: Vec<MemberRow> = sqlx::query_as(
        "SELECT cm.user_id, u.username, u.display_name, u.avatar_key, cm.is_founder, cm.joined_at,cm.last_read_at, u.last_seen_at, u.gender, cm.muted_until, cm.manual_unread, cm.cleared_at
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

    let viewer = members.iter().find(|m| Some(m.user_id) == viewer_id);
    let cleared_at = viewer.and_then(|m| m.cleared_at);
    let last_msg: Option<LastMessageRow> = sqlx::query_as(
        "SELECT content, call_history, sender_bot_id, created_at,
                (jsonb_array_length(attachments) > 0) AS has_attachments,
                (jsonb_array_length(shares) > 0) AS has_shares
         FROM messages
         WHERE chat_id = $1 AND ($2::timestamptz IS NULL OR created_at > $2)
         ORDER BY id DESC
         LIMIT 1",
    )
    .bind(chat.id)
    .bind(cleared_at)
    .fetch_optional(&state.db)
    .await?;

    let unread_count: i64 = if let Some(uid) = viewer_id {
        let row: Option<(i64,)> = sqlx::query_as(
            "SELECT COUNT(*)::BIGINT
             FROM messages m
             JOIN chat_members cm ON cm.chat_id = m.chat_id AND cm.user_id = $2
             WHERE m.chat_id = $1
               AND m.call_history IS NULL AND m.created_at > cm.last_read_at
               AND (cm.cleared_at IS NULL OR m.created_at > cm.cleared_at)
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
        } else if m.has_shares {
            "[Card]".to_string()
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
        "is_private": chat.is_private,
        "active_call_id": active_call.map(|(id,)| id),
        "is_bot_dm": is_bot_dm,
        "unread_count": unread_count,
        "manual_unread": viewer.is_some_and(|m| m.manual_unread),
        "muted_until": viewer.map_or(0, |m| m.muted_until),
        "cleared_at": cleared_at,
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
            "last_seen_form": (chat.kind=="direct" && !is_bot_dm).then(|| super::users::last_seen_form(&m.gender)),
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
        "SELECT c.id, c.kind, c.name, c.avatar_key, c.governance_mode, c.owner_id, c.is_private, c.created_at, c.updated_at
         FROM chats c
         JOIN chat_members cm ON cm.chat_id = c.id
         WHERE cm.user_id = $1
           AND (NOT cm.hidden OR EXISTS (SELECT FROM messages m WHERE m.chat_id=c.id AND m.created_at>cm.cleared_at))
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

#[derive(Deserialize, Default)]
struct DiscoverGroupsQuery {
    q: Option<String>,
}

#[derive(sqlx::FromRow)]
struct DiscoverGroupRow {
    id: Uuid,
    name: Option<String>,
    avatar_key: Option<String>,
    governance_mode: String,
    owner_id: Option<Uuid>,
    is_private: bool,
    member_count: i64,
    is_member: bool,
}

async fn discover_groups(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
    Query(query): Query<DiscoverGroupsQuery>,
) -> ApiResult<Json<Vec<serde_json::Value>>> {
    let pattern = format!(
        "%{}%",
        query.q.as_deref().unwrap_or("").trim().to_ascii_lowercase()
    );
    let rows: Vec<DiscoverGroupRow> = sqlx::query_as(
        "SELECT c.id, c.name, c.avatar_key, c.governance_mode, c.owner_id, c.is_private,
                (SELECT COUNT(*)::BIGINT FROM chat_members m WHERE m.chat_id = c.id) AS member_count,
                EXISTS(SELECT 1 FROM chat_members m WHERE m.chat_id = c.id AND m.user_id = $1) AS is_member
         FROM chats c
         WHERE c.kind = 'group'
           AND (c.is_private = FALSE OR EXISTS(SELECT 1 FROM chat_members m WHERE m.chat_id = c.id AND m.user_id = $1))
           AND LOWER(COALESCE(c.name, '')) LIKE $2
         ORDER BY is_member DESC, LOWER(COALESCE(c.name, '')) ASC
         LIMIT 100",
    )
    .bind(auth.id)
    .bind(&pattern)
    .fetch_all(&state.db)
    .await?;

    Ok(Json(
        rows.into_iter()
            .map(|g| {
                serde_json::json!({
                    "id": g.id,
                    "name": g.name,
                    "avatar_url": g.avatar_key.map(|_| format!("/api/v1/chats/{}/avatar", g.id)),
                    "governance_mode": g.governance_mode,
                    "owner_id": g.owner_id,
                    "is_private": g.is_private,
                    "member_count": g.member_count,
                    "is_member": g.is_member,
                })
            })
            .collect(),
    ))
}

#[derive(Deserialize, Default)]
struct JoinGroupRequest {
    from_message_id: Option<Uuid>,
}

async fn join_group(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
    Path(chat_id): Path<Uuid>,
    body: Option<Json<JoinGroupRequest>>,
) -> ApiResult<Json<serde_json::Value>> {
    let chat: ChatRow = sqlx::query_as(
        "SELECT id, kind, name, avatar_key, governance_mode, owner_id, is_private, created_at, updated_at
         FROM chats WHERE id = $1 AND kind = 'group'",
    )
    .bind(chat_id)
    .fetch_optional(&state.db)
    .await?
    .ok_or_else(|| ApiError::not_found("Group not found"))?;

    let already: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM chat_members WHERE chat_id = $1 AND user_id = $2)",
    )
    .bind(chat_id)
    .bind(auth.id)
    .fetch_one(&state.db)
    .await?;
    if !already {
        let from_message_id = body.and_then(|Json(req)| req.from_message_id);
        let allowed = !chat.is_private
            || (from_message_id.is_some()
                && super::bots::has_shared_access(
                    &state.db,
                    auth.id,
                    "group",
                    chat_id,
                    from_message_id,
                )
                .await?);
        if !allowed {
            return Err(ApiError::forbidden("This group is private"));
        }
        sqlx::query(
            "INSERT INTO chat_members (chat_id, user_id, is_founder)
             VALUES ($1, $2, FALSE) ON CONFLICT DO NOTHING",
        )
        .bind(chat_id)
        .bind(auth.id)
        .execute(&state.db)
        .await?;
        let members = chat_member_ids(&state.db, chat_id).await?;
        state
            .ws
            .broadcast_to(
                &members,
                "chat.member_joined",
                serde_json::json!({"chat_id": chat_id, "user_id": auth.id}),
            )
            .await;
    }
    Ok(Json(load_chat_detail(&state, chat, Some(auth.id)).await?))
}

#[derive(Deserialize)]
struct CreateDirectRequest {
    peer_user_id: Uuid,
}

pub(super) async fn restore_chat(state: &AppState, user: Uuid, chat: Uuid) -> ApiResult<()> {
    let changed = sqlx::query(
        "UPDATE chat_members SET hidden=FALSE, manual_unread=FALSE
        WHERE chat_id=$1 AND user_id=$2 AND (hidden OR manual_unread)",
    )
    .bind(chat)
    .bind(user)
    .execute(&state.db)
    .await?;
    if changed.rows_affected() > 0 {
        state
            .ws
            .broadcast_to(
                &[user],
                "chat.preferences",
                serde_json::json!({"action":"open","chat_ids":[chat]}),
            )
            .await;
    }
    Ok(())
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
        "SELECT id, kind, name, avatar_key, governance_mode, owner_id, is_private, created_at, updated_at
         FROM chats WHERE direct_key = $1",
    )
    .bind(&direct_key)
    .fetch_optional(&state.db)
    .await?
    {
        restore_chat(&state, auth.id, existing.id).await?;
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
        "SELECT id, kind, name, avatar_key, governance_mode, owner_id, is_private, created_at, updated_at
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

fn default_true() -> bool {
    true
}

#[derive(Deserialize)]
struct CreateGroupRequest {
    name: String,
    governance_mode: String, // "owner" | "communist"
    #[serde(default)]
    member_ids: Vec<Uuid>,
    #[serde(default)]
    bot_ids: Vec<Uuid>,
    #[serde(default = "default_true")]
    is_private: bool,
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
        "INSERT INTO chats (id, kind, name, governance_mode, owner_id, is_private)
         VALUES ($1, 'group', $2, $3, $4, $5)",
    )
    .bind(chat_id)
    .bind(name)
    .bind(&gov)
    .bind(owner_id)
    .bind(req.is_private)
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
        let valid: Option<(Uuid, bool)> =
            sqlx::query_as("SELECT owner_id, is_private FROM bots WHERE id = $1")
                .bind(bid)
                .fetch_optional(&mut *tx)
                .await?;
        let allowed = match valid {
            Some((owner, is_priv)) if owner == auth.id || !is_priv => true,
            Some(_) => super::bots::has_shared_access(&state.db, auth.id, "bot", bid, None).await?,
            None => false,
        };
        if allowed {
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
        "SELECT id, kind, name, avatar_key, governance_mode, owner_id, is_private, created_at, updated_at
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
        "SELECT id, kind, name, avatar_key, governance_mode, owner_id, is_private, created_at, updated_at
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
    name: Option<String>,
    is_private: Option<bool>,
}

async fn update_group(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
    Path(chat_id): Path<Uuid>,
    Json(req): Json<UpdateGroupRequest>,
) -> ApiResult<Json<serde_json::Value>> {
    require_owner_mode_and_owner(&state.db, chat_id, auth.id).await?;
    let current: ChatRow = sqlx::query_as(
        "SELECT id, kind, name, avatar_key, governance_mode, owner_id, is_private, created_at, updated_at
         FROM chats WHERE id = $1",
    )
    .bind(chat_id)
    .fetch_one(&state.db)
    .await?;
    let name = match req.name {
        Some(raw) => {
            let trimmed = raw.trim().to_owned();
            if trimmed.is_empty() || trimmed.len() > 80 {
                return Err(ApiError::validation("Group name must be 1..80 characters"));
            }
            trimmed
        }
        None => current.name.unwrap_or_default(),
    };
    let is_private = req.is_private.unwrap_or(current.is_private);
    sqlx::query("UPDATE chats SET name = $1, is_private = $2, updated_at = NOW() WHERE id = $3")
        .bind(&name)
        .bind(is_private)
        .bind(chat_id)
        .execute(&state.db)
        .await?;

    let chat: ChatRow = sqlx::query_as(
        "SELECT id, kind, name, avatar_key, governance_mode, owner_id, is_private, created_at, updated_at
         FROM chats WHERE id = $1",
    )
    .bind(chat_id)
    .fetch_one(&state.db)
    .await?;
    let detail = load_chat_detail(&state, chat, Some(auth.id)).await?;
    let members = chat_member_ids(&state.db, chat_id).await?;
    state
        .ws
        .broadcast_to(
            &members,
            "chat.updated",
            serde_json::json!({"chat_id":chat_id}),
        )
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
    let row: Option<(Option<String>, String, bool)> =
        sqlx::query_as("SELECT avatar_key, kind, is_private FROM chats WHERE id = $1")
            .bind(chat_id)
            .fetch_optional(&state.db)
            .await?;
    let (key, kind, is_private) =
        row.ok_or_else(|| ApiError::not_found("Group avatar not found"))?;
    let is_member: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM chat_members WHERE chat_id = $1 AND user_id = $2)",
    )
    .bind(chat_id)
    .bind(auth.id)
    .fetch_one(&state.db)
    .await?;
    if !is_member
        && !(kind == "group"
            && (!is_private
                || super::bots::has_shared_access(&state.db, auth.id, "group", chat_id, None)
                    .await?))
    {
        return Err(ApiError::forbidden("You are not a member of this chat"));
    }
    let key = key.ok_or_else(|| ApiError::not_found("Group avatar not found"))?;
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
    let bot_row: Option<(Uuid, bool)> =
        sqlx::query_as("SELECT owner_id, is_private FROM bots WHERE id = $1")
            .bind(req.bot_id)
            .fetch_optional(&state.db)
            .await?;
    let (owner_id, is_private) = bot_row.ok_or_else(|| ApiError::not_found("Bot not found"))?;
    if owner_id != auth.id
        && is_private
        && !super::bots::has_shared_access(&state.db, auth.id, "bot", req.bot_id, None).await?
    {
        return Err(ApiError::forbidden("This bot is private"));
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

#[derive(sqlx::FromRow, serde::Serialize)]
struct MessageRow {
    edited_at: Option<chrono::DateTime<Utc>>,
    reply_to: Option<Uuid>,
    quote: Option<serde_json::Value>,
    call_history: Option<serde_json::Value>,
    id: Uuid,
    chat_id: Uuid,
    sender_user_id: Option<Uuid>,
    sender_bot_id: Option<Uuid>,
    sender_name: Option<String>,
    content: String,
    attachments: serde_json::Value,
    buttons: serde_json::Value,
    card: Option<serde_json::Value>,
    metadata: serde_json::Value,
    expires_at: Option<chrono::DateTime<Utc>>,
    shares: serde_json::Value,
    created_at: chrono::DateTime<Utc>,
    updated_at: chrono::DateTime<Utc>,
}

async fn list_messages(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
    Path(chat_id): Path<Uuid>,
    Query(query): Query<MessageQuery>,
) -> ApiResult<Json<Vec<MessageRow>>> {
    require_membership(&state.db, chat_id, auth.id).await?;
    let limit = query.limit.clamp(1, 200);

    let rows: Vec<MessageRow> = sqlx::query_as(include_str!("messages.sql"))
        .bind(chat_id)
        .bind(query.before)
        .bind(None::<Uuid>)
        .bind(limit)
        .bind(auth.id)
        .fetch_all(&state.db)
        .await?;
    Ok(Json(rows.into_iter().rev().collect()))
}

#[derive(Deserialize, Clone)]
struct ShareRef {
    kind: String,
    id: Uuid,
}

#[derive(Deserialize)]
struct MessageBody {
    #[serde(default)]
    content: String,
    #[serde(default)]
    attachment_ids: Vec<Uuid>,
    #[serde(default)]
    shares: Vec<ShareRef>,
}
#[derive(Deserialize)]
struct SendMessageRequest {
    #[serde(flatten)]
    body: MessageBody,
    reply_to: Option<Uuid>,
}

async fn message_body(
    db: &mut sqlx::PgConnection,
    chat: Uuid,
    author: Uuid,
    body: MessageBody,
) -> ApiResult<(String, serde_json::Value, serde_json::Value)> {
    let content = body.content.trim().to_owned();
    if content.is_empty() && body.attachment_ids.is_empty() && body.shares.is_empty() {
        return Err(ApiError::validation(
            "Message must include text, an attachment or a shared card",
        ));
    }
    if content.len() > 16_000 {
        return Err(ApiError::validation("Message exceeds 16000 bytes"));
    }
    if body.shares.len() > 10 {
        return Err(ApiError::validation("Too many shared cards in one message"));
    }
    let rows: Vec<serde_json::Value> = sqlx::query_scalar(
        "SELECT jsonb_build_object('id',id,'filename',filename,'content_type',content_type,
         'size_bytes',size_bytes,'url','/api/v1/files/'||id::text)
         FROM files WHERE id=ANY($1) AND uploader_id=$2 AND chat_id=$3
         AND (expires_at IS NULL OR expires_at>NOW())
         ORDER BY array_position($1,id) FOR SHARE",
    )
    .bind(&body.attachment_ids)
    .bind(author)
    .bind(chat)
    .fetch_all(&mut *db)
    .await?;
    if rows.len() != body.attachment_ids.len() {
        return Err(ApiError::validation(
            "Invalid, duplicate or expired attachment",
        ));
    }
    let mut shares = Vec::with_capacity(body.shares.len());
    let mut seen = Vec::with_capacity(body.shares.len());
    for item in body.shares {
        let kind = item.kind.trim().to_ascii_lowercase();
        let key = (kind.clone(), item.id);
        if seen.contains(&key) {
            continue;
        }
        match kind.as_str() {
            "bot" => {
                let row: Option<(Uuid, bool)> =
                    sqlx::query_as("SELECT owner_id, is_private FROM bots WHERE id = $1")
                        .bind(item.id)
                        .fetch_optional(&mut *db)
                        .await?;
                let (owner_id, is_private) =
                    row.ok_or_else(|| ApiError::not_found("Shared bot not found"))?;
                if is_private && owner_id != author {
                    return Err(ApiError::forbidden(
                        "Only the owner can share a private bot",
                    ));
                }
            }
            "group" => {
                let row: Option<(String, Option<Uuid>, bool, bool)> = sqlx::query_as(
                    "SELECT c.governance_mode, c.owner_id, c.is_private,
                            EXISTS(SELECT 1 FROM chat_members m WHERE m.chat_id = c.id AND m.user_id = $2)
                     FROM chats c WHERE c.id = $1 AND c.kind = 'group'",
                )
                .bind(item.id)
                .bind(author)
                .fetch_optional(&mut *db)
                .await?;
                let (gov, owner_id, is_private, is_member) =
                    row.ok_or_else(|| ApiError::not_found("Shared group not found"))?;
                if !is_member {
                    return Err(ApiError::forbidden("Join the group before sharing it"));
                }
                if is_private && gov == "owner" && owner_id != Some(author) {
                    return Err(ApiError::forbidden(
                        "Only the owner can share a private group",
                    ));
                }
            }
            _ => return Err(ApiError::validation("Invalid share kind")),
        }
        seen.push(key);
        shares.push(serde_json::json!({"kind": kind, "id": item.id}));
    }
    Ok((
        content,
        serde_json::Value::Array(rows),
        serde_json::Value::Array(shares),
    ))
}

async fn message_json(
    db: &mut sqlx::PgConnection,
    chat: Uuid,
    id: Uuid,
) -> ApiResult<serde_json::Value> {
    let row: MessageRow = sqlx::query_as(include_str!("messages.sql"))
        .bind(chat)
        .bind(None::<Uuid>)
        .bind(id)
        .bind(1_i64)
        .bind(None::<Uuid>)
        .fetch_one(db)
        .await?;
    Ok(serde_json::json!(row))
}

async fn send_message(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
    Path(chat_id): Path<Uuid>,
    Json(req): Json<SendMessageRequest>,
) -> ApiResult<Json<serde_json::Value>> {
    require_membership(&state.db, chat_id, auth.id).await?;
    let mut tx = state.db.begin().await?;
    let (content, attachments, shares) = message_body(&mut tx, chat_id, auth.id, req.body).await?;
    if let Some(target) = req.reply_to {
        sqlx::query("SELECT id FROM messages WHERE id=$1 AND chat_id=$2 AND call_history IS NULL AND created_at > COALESCE((SELECT cleared_at FROM chat_members WHERE chat_id=$2 AND user_id=$3),'-infinity') FOR KEY SHARE")
            .bind(target).bind(chat_id).bind(auth.id).fetch_optional(&mut *tx).await?
            .ok_or_else(||ApiError::not_found("Original message no longer available"))?;
    }
    let msg_id = Uuid::now_v7();
    sqlx::query("INSERT INTO messages (id,chat_id,sender_user_id,content,attachments,shares,reply_to) VALUES ($1,$2,$3,$4,$5,$6,$7)")
        .bind(msg_id).bind(chat_id).bind(auth.id).bind(&content).bind(attachments).bind(shares).bind(req.reply_to)
        .execute(&mut *tx).await?;
    sqlx::query("UPDATE chats SET updated_at=NOW() WHERE id=$1")
        .bind(chat_id)
        .execute(&mut *tx)
        .await?;
    let payload = message_json(&mut tx, chat_id, msg_id).await?;
    let sender_name = payload["sender_name"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    tx.commit().await?;
    let members = chat_member_ids(&state.db, chat_id).await?;
    super::chat_actions::broadcast_message(&state, &members, "message.created", payload.clone())
        .await?;

    let push_targets: Vec<Uuid> = members.into_iter().filter(|uid| *uid != auth.id).collect();
    if !push_targets.is_empty() {
        let push = state.push.clone();
        let db = state.db.clone();
        let preview: String = content.chars().take(120).collect();
        let sender_title = sender_name.clone();
        tokio::spawn(async move {
            push.notify_users(
                &db,
                &push_targets,
                "message.created",
                chat_id,
                msg_id,
                Some((&sender_title, &preview)),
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

async fn edit_message(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
    Path((chat, id)): Path<(Uuid, Uuid)>,
    Json(body): Json<MessageBody>,
) -> ApiResult<Json<serde_json::Value>> {
    require_membership(&state.db, chat, auth.id).await?;
    let mut tx = state.db.begin().await?;
    let (content, attachments, shares) = message_body(&mut tx, chat, auth.id, body).await?;
    let previous = own_attachments(&mut tx, chat, id, auth.id).await?;
    let changed=sqlx::query("UPDATE messages SET content=$1, attachments=$2, shares=$3, edited_at=clock_timestamp(),updated_at=clock_timestamp()
        WHERE id=$4 AND created_at > clock_timestamp()-interval '3 hours'")
        .bind(content).bind(attachments).bind(shares).bind(id).execute(&mut *tx).await?;
    if changed.rows_affected() == 0 {
        return Err(ApiError::new(
            axum::http::StatusCode::FORBIDDEN,
            "SEIKA-SRV-2008",
            "The three-hour edit window has expired",
        ));
    }
    expire_removed(&mut tx, chat, previous).await?;
    let msg = message_json(&mut tx, chat, id).await?;
    tx.commit().await?;
    let members = chat_member_ids(&state.db, chat).await?;
    super::chat_actions::broadcast_message(&state, &members, "message.updated", msg.clone())
        .await?;
    Ok(Json(msg))
}

async fn own_attachments(
    db: &mut sqlx::PgConnection,
    chat: Uuid,
    id: Uuid,
    author: Uuid,
) -> ApiResult<serde_json::Value> {
    sqlx::query_scalar("SELECT attachments FROM messages WHERE chat_id=$1 AND id=$2 AND sender_user_id=$3 AND call_history IS NULL AND sender_bot_id IS NULL
        AND created_at > COALESCE((SELECT cleared_at FROM chat_members WHERE chat_id=$1 AND user_id=$3),'-infinity')
        FOR UPDATE")
        .bind(chat).bind(id).bind(author).fetch_optional(db).await?
        .ok_or_else(||ApiError::forbidden("Only the author can change this message"))
}

async fn expire_removed(
    db: &mut sqlx::PgConnection,
    chat: Uuid,
    previous: serde_json::Value,
) -> ApiResult<()> {
    if previous.as_array().is_none_or(Vec::is_empty) {
        return Ok(());
    }
    sqlx::query(
        "UPDATE files f SET expires_at=NOW() WHERE f.chat_id=$1
      AND f.id IN (SELECT (a->>'id')::uuid FROM jsonb_array_elements($2) a)
      AND NOT EXISTS (SELECT 1 FROM messages m WHERE m.chat_id=$1
          AND m.attachments @> jsonb_build_array(jsonb_build_object('id', f.id)))",
    )
    .bind(chat)
    .bind(previous)
    .execute(db)
    .await?;
    Ok(())
}

async fn delete_message(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
    Path((chat, id)): Path<(Uuid, Uuid)>,
) -> ApiResult<Json<serde_json::Value>> {
    require_membership(&state.db, chat, auth.id).await?;
    let mut tx = state.db.begin().await?;
    let previous = own_attachments(&mut tx, chat, id, auth.id).await?;
    sqlx::query("DELETE FROM messages WHERE id=$1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    expire_removed(&mut tx, chat, previous).await?;
    tx.commit().await?;
    let members = chat_member_ids(&state.db, chat).await?;
    let payload = serde_json::json!({"id":id,"chat_id":chat});
    state
        .ws
        .broadcast_to(&members, "message.deleted", payload.clone())
        .await;
    Ok(Json(payload))
}
