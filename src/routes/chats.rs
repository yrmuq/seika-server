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
    chat_id: Uuid,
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
    chat_id: Uuid,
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

pub async fn require_membership(
    db: impl sqlx::PgExecutor<'_>,
    chat_id: Uuid,
    user_id: Uuid,
) -> ApiResult<()> {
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

async fn lock_chat(db: &mut sqlx::PgConnection, chat: Uuid) -> ApiResult<()> {
    sqlx::query("SELECT id FROM chats WHERE id=$1 FOR UPDATE")
        .bind(chat)
        .fetch_optional(db)
        .await?
        .ok_or_else(|| ApiError::not_found("Chat not found"))?;
    Ok(())
}

pub(super) async fn lock_sendable_chat(db: &mut sqlx::PgConnection, chat: Uuid) -> ApiResult<()> {
    lock_chat(db, chat).await?;
    let missing: bool = sqlx::query_scalar(
        "SELECT kind='direct' AND
         (SELECT COUNT(*) FROM chat_members WHERE chat_id=$1) +
         (SELECT COUNT(*) FROM chat_bots WHERE chat_id=$1) < 2
         FROM chats WHERE id=$1",
    )
    .bind(chat)
    .fetch_one(db)
    .await?;
    if missing {
        return Err(ApiError::new(
            axum::http::StatusCode::GONE,
            "SEIKA-SRV-2009",
            "Account deleted",
        ));
    }
    Ok(())
}

// The caller holds the chat lock. Transaction start time can predate an earlier commit.
pub(super) async fn next_message_time(
    db: &mut sqlx::PgConnection,
    chat: Uuid,
) -> ApiResult<chrono::DateTime<Utc>> {
    Ok(sqlx::query_scalar(
        "UPDATE chats SET updated_at=GREATEST(clock_timestamp(),
        (SELECT created_at + interval '1 microsecond' FROM messages WHERE chat_id=$1
         ORDER BY created_at DESC, id DESC LIMIT 1))
        WHERE id=$1 RETURNING updated_at",
    )
    .bind(chat)
    .fetch_one(db)
    .await?)
}

#[derive(sqlx::FromRow)]
struct LastMessageRow {
    chat_id: Uuid,
    call_history: Option<serde_json::Value>,
    title: Option<String>,
    body: String,
    sender_user_id: Option<Uuid>,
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
    load_chat_details(state, vec![chat], viewer_id)
        .await?
        .pop()
        .ok_or_else(|| ApiError::not_found("Chat not found"))
}

async fn load_chat_details(
    state: &AppState,
    chats: Vec<ChatRow>,
    viewer_id: Option<Uuid>,
) -> ApiResult<Vec<serde_json::Value>> {
    use std::collections::HashMap;
    if chats.is_empty() {
        return Ok(vec![]);
    }
    let ids: Vec<Uuid> = chats.iter().map(|row| row.id).collect();
    let mut members_by_chat: HashMap<Uuid, Vec<MemberRow>> = HashMap::new();
    let mut bots_by_chat: HashMap<Uuid, Vec<ChatBotRow>> = HashMap::new();
    let members: Vec<MemberRow> = sqlx::query_as(
        "SELECT cm.chat_id, cm.user_id, u.username, u.display_name, u.avatar_key, cm.is_founder, cm.joined_at,cm.last_read_at, u.last_seen_at, u.gender, cm.muted_until, cm.manual_unread, cm.cleared_at
         FROM chat_members cm JOIN users u ON u.id = cm.user_id
         WHERE cm.chat_id = ANY($1) ORDER BY cm.joined_at ASC"
    ).bind(&ids).fetch_all(&state.db).await?;
    for m in members {
        members_by_chat.entry(m.chat_id).or_default().push(m);
    }
    let bots: Vec<ChatBotRow> = sqlx::query_as(
        "SELECT cb.chat_id, cb.bot_id, b.username, b.name, b.avatar_key, b.owner_id
         FROM chat_bots cb JOIN bots b ON b.id=cb.bot_id
         WHERE cb.chat_id=ANY($1) ORDER BY cb.added_at ASC",
    )
    .bind(&ids)
    .fetch_all(&state.db)
    .await?;
    for b in bots {
        bots_by_chat.entry(b.chat_id).or_default().push(b);
    }
    let calls: HashMap<Uuid, Uuid> =
        sqlx::query_as("SELECT chat_id,id FROM calls WHERE chat_id=ANY($1) AND active")
            .bind(&ids)
            .fetch_all(&state.db)
            .await?
            .into_iter()
            .collect();
    let latest:Vec<LastMessageRow> = sqlx::query_as(
        "SELECT m.chat_id,m.title,m.body,m.call_history,m.sender_user_id,m.sender_bot_id,m.created_at,
         jsonb_array_length(m.attachments)>0 AS has_attachments, jsonb_array_length(m.shares)>0 AS has_shares
         FROM unnest($1::uuid[]) AS c(id)
         LEFT JOIN chat_members viewer ON viewer.chat_id=c.id AND viewer.user_id=$2
         CROSS JOIN LATERAL (SELECT * FROM messages WHERE chat_id=c.id
         AND (viewer.cleared_at IS NULL OR created_at>viewer.cleared_at)
         ORDER BY created_at DESC, id DESC LIMIT 1) m"
    ).bind(&ids).bind(viewer_id).fetch_all(&state.db).await?;
    let latest: HashMap<_, _> = latest.into_iter().map(|m| (m.chat_id, m)).collect();
    let unread: HashMap<Uuid, i64> = sqlx::query_as(
        "SELECT cm.chat_id, unread.total FROM chat_members cm
         CROSS JOIN LATERAL (
           SELECT count(*) AS total FROM messages m
           WHERE m.chat_id=cm.chat_id AND m.call_history IS NULL
             AND m.created_at>GREATEST(cm.last_read_at,cm.cleared_at)
             AND m.sender_user_id IS DISTINCT FROM $2
         ) unread WHERE cm.user_id=$2 AND cm.chat_id=ANY($1)",
    )
    .bind(&ids)
    .bind(viewer_id)
    .fetch_all(&state.db)
    .await?
    .into_iter()
    .collect();
    let mut out = Vec::with_capacity(chats.len());
    for chat in chats {
        let members = members_by_chat.remove(&chat.id).unwrap_or_default();
        let bots = bots_by_chat.remove(&chat.id).unwrap_or_default();
        let viewer = members.iter().find(|m| Some(m.user_id) == viewer_id);
        if viewer_id.is_some() && viewer.is_none() {
            continue;
        }
        let cleared_at = viewer.and_then(|m| m.cleared_at);
        let last_msg = latest.get(&chat.id);
        let unread_count = unread.get(&chat.id).copied().unwrap_or_default();
        let is_bot_dm = chat.kind == "direct" && !bots.is_empty() && members.len() <= 1;
        let peer_deleted = chat.kind == "direct" && !is_bot_dm && members.len() < 2;
        let last_message_preview = last_msg.as_ref().map(|m| {
            let title_trimmed = m.title.as_deref().map(str::trim).unwrap_or_default();
            let body_trimmed = m.body.trim();
            if !title_trimmed.is_empty() {
                super::bots::plain_push_preview(title_trimmed, "")
                    .chars()
                    .take(80)
                    .collect::<String>()
            } else if !body_trimmed.is_empty() {
                super::bots::plain_push_preview(body_trimmed, "")
                    .chars()
                    .take(80)
                    .collect::<String>()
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

        out.push(serde_json::json!({
        "id": chat.id,
        "kind": chat.kind,
        "peer_deleted": peer_deleted,
        "name": if peer_deleted { Some("Deleted account".to_owned()) } else { chat.name },
        "avatar_url": chat.avatar_key.map(|_| format!("/api/v1/chats/{}/avatar", chat.id)),
        "governance_mode": chat.governance_mode,
        "owner_id": chat.owner_id,
        "is_private": chat.is_private,
        "active_call_id": calls.get(&chat.id),
        "is_bot_dm": is_bot_dm,
        "unread_count": unread_count,
        "manual_unread": viewer.is_some_and(|m| m.manual_unread),
        "muted_until": viewer.map_or(0, |m| m.muted_until),
        "cleared_at": cleared_at,
        "last_message_preview": last_message_preview,
        "last_call_history":last_msg.as_ref().and_then(|m|m.call_history.as_ref()),
        "last_message_at": last_message_at,
        "last_message_from_bot": last_message_from_bot,
        "last_message_is_mine": viewer_id.is_some_and(|id| last_msg.as_ref()
            .is_some_and(|m| m.sender_user_id == Some(id) && m.call_history.is_none())),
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
    }));
    }
    Ok(out)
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

    let out = load_chat_details(&state, rows, Some(auth.id)).await?;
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
    let mut tx = state.db.begin().await?;
    lock_chat(&mut tx, chat_id).await?;
    let chat: ChatRow = sqlx::query_as(
        "SELECT id, kind, name, avatar_key, governance_mode, owner_id, is_private, created_at, updated_at
         FROM chats WHERE id = $1 AND kind = 'group'",
    )
    .bind(chat_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| ApiError::not_found("Group not found"))?;

    let already: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM chat_members WHERE chat_id = $1 AND user_id = $2)",
    )
    .bind(chat_id)
    .bind(auth.id)
    .fetch_one(&mut *tx)
    .await?;
    if !already {
        let from_message_id = body.and_then(|Json(req)| req.from_message_id);
        let allowed = !chat.is_private
            || (from_message_id.is_some()
                && super::bots::has_shared_access(
                    &mut *tx,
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
            "INSERT INTO chat_members (chat_id, user_id, is_founder,joined_at,last_read_at)
             VALUES ($1, $2, FALSE,statement_timestamp(),statement_timestamp()) ON CONFLICT DO NOTHING",
        )
        .bind(chat_id)
        .bind(auth.id)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    if !already {
        if chat.governance_mode == "communist" {
            super::votes::membership_changed(&state, &[chat_id]).await;
        }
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

    let mut tx = state.db.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,0))")
        .bind(&direct_key)
        .execute(&mut *tx)
        .await?;
    if let Some(existing) = sqlx::query_as::<_, ChatRow>(
        "SELECT id, kind, name, avatar_key, governance_mode, owner_id, is_private, created_at, updated_at
         FROM chats WHERE direct_key = $1",
    )
    .bind(&direct_key)
    .fetch_optional(&mut *tx)
    .await?
    {
        tx.commit().await?;
        restore_chat(&state, auth.id, existing.id).await?;
        return Ok(Json(
            load_chat_detail(&state, existing, Some(auth.id)).await?,
        ));
    }

    let chat_id = Uuid::now_v7();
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
    client_id: Option<Uuid>,
    name: String,
    governance_mode: String, // "owner" | "communist"
    #[serde(default)]
    member_ids: Vec<Uuid>,
    #[serde(default)]
    bot_ids: Vec<Uuid>,
    #[serde(default = "default_true")]
    is_private: bool,
}

async fn reserve_group(
    db: &mut sqlx::PgConnection,
    client: Uuid,
    author: Uuid,
    group: Uuid,
) -> ApiResult<Option<Uuid>> {
    if client.get_version_num() != 7 {
        return Err(ApiError::validation("client_id must be UUIDv7"));
    }
    let inserted = sqlx::query(
        "INSERT INTO audit_logs(id,actor_id,action,target_type,target_id,details)
         VALUES($1,$2,'group.created','chat',$3,'{}') ON CONFLICT(id) DO NOTHING",
    )
    .bind(client)
    .bind(author)
    .bind(group.to_string())
    .execute(&mut *db)
    .await?;
    if inserted.rows_affected() == 1 {
        return Ok(None);
    }
    let previous: Uuid = sqlx::query_scalar(
        "SELECT target_id::uuid FROM audit_logs WHERE id=$1 AND actor_id=$2 AND action='group.created'",
    )
    .bind(client)
    .bind(author)
    .fetch_optional(db)
    .await?
    .ok_or_else(|| ApiError::validation("client_id already in use"))?;
    Ok(Some(previous))
}

async fn create_group(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
    Json(req): Json<CreateGroupRequest>,
) -> ApiResult<Json<serde_json::Value>> {
    let name = req.name.trim();
    if name.is_empty() || name.chars().count() > 80 {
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
    if let Some(client) = req.client_id
        && let Some(previous) = reserve_group(&mut tx, client, auth.id, chat_id).await?
    {
        tx.rollback().await?;
        return get_chat(State(state), AuthenticatedUser(auth), Path(previous)).await;
    }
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
    let mut tx = state.db.begin().await?;
    // Capture only visible messages, even when another send is waiting to commit.
    let boundary: Option<chrono::DateTime<Utc>> = sqlx::query_scalar(
        "SELECT created_at FROM messages WHERE chat_id=$1 AND ($2::uuid IS NULL OR id=$2)
         ORDER BY created_at DESC,id DESC LIMIT 1",
    )
    .bind(chat_id)
    .bind(query.through)
    .fetch_optional(&mut *tx)
    .await?;
    let previous: chrono::DateTime<Utc> = sqlx::query_scalar(
        "SELECT last_read_at FROM chat_members WHERE chat_id=$1 AND user_id=$2 FOR UPDATE",
    )
    .bind(chat_id)
    .bind(auth.id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| ApiError::forbidden("Chat membership required"))?;
    let at = previous.max(boundary.unwrap_or(previous));
    if at > previous {
        sqlx::query("UPDATE chat_members SET last_read_at=$3 WHERE chat_id=$1 AND user_id=$2")
            .bind(chat_id)
            .bind(auth.id)
            .bind(at)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    if at > previous {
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
    Ok(Json(serde_json::json!({"ok":true,"at":at})))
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
            if trimmed.is_empty() || trimmed.chars().count() > 80 {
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

    let mut tx = state.db.begin().await?;
    let (kind, gov, owner_id): (String, String, Option<Uuid>) =
        sqlx::query_as("SELECT kind,governance_mode,owner_id FROM chats WHERE id=$1 FOR UPDATE")
            .bind(chat_id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| ApiError::not_found("Chat not found"))?;
    if kind != "group" {
        return Err(ApiError::invalid_governance("Cannot leave a direct chat"));
    }
    let members: Vec<Uuid> =
        sqlx::query_scalar("SELECT user_id FROM chat_members WHERE chat_id=$1")
            .bind(chat_id)
            .fetch_all(&mut *tx)
            .await?;
    if !members.contains(&auth.id) {
        return Err(ApiError::forbidden("Membership ended"));
    }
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
            delete_locked(&mut tx, chat_id).await?;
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
        delete_locked(&mut tx, chat_id).await?;
    }
    tx.commit().await?;
    if gov == "communist" && remaining.0 > 0 {
        super::votes::membership_changed(&state, &[chat_id]).await;
    }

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
    id: Option<Uuid>,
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
    reply: Option<Uuid>,
    quote: Option<serde_json::Value>,
    call_history: Option<serde_json::Value>,
    id: Uuid,
    chat_id: Uuid,
    sender_user_id: Option<Uuid>,
    sender_bot_id: Option<Uuid>,
    sender_name: Option<String>,
    #[serde(skip)]
    critical_push: bool,
    #[sqlx(skip)]
    #[serde(flatten)]
    bot_notice: Option<crate::ws::BotNotice>,
    title: Option<String>,
    body: String,
    attachments: serde_json::Value,
    image_url: Option<String>,
    image_file: Option<Uuid>,
    buttons: serde_json::Value,
    shares: serde_json::Value,
    created_at: chrono::DateTime<Utc>,
    updated_at: chrono::DateTime<Utc>,
}

impl MessageRow {
    fn redact_quote(mut self) -> Self {
        if let Some(q) = self.quote.as_mut()
            && let Some(text) = q["text"].as_str()
        {
            q["text"] = serde_json::Value::String(super::bots::quote_preview(text));
        }
        self
    }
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
        .bind(query.id)
        .bind(limit)
        .bind(auth.id)
        .fetch_all(&state.db)
        .await?;
    Ok(Json(
        rows.into_iter()
            .rev()
            .map(|mut row| {
                if let Some(bot) = row.sender_bot_id {
                    row.bot_notice = state.ws.bot_notice(row.id, bot, row.critical_push);
                }
                row.redact_quote()
            })
            .collect(),
    ))
}

#[derive(Deserialize, Clone)]
struct ShareRef {
    kind: String,
    id: Uuid,
}

#[derive(Deserialize)]
struct MessageBody {
    expected_edited_at: Option<String>,
    #[serde(default)]
    body: String,
    #[serde(default)]
    attachments: Vec<Uuid>,
    #[serde(default)]
    shares: Vec<ShareRef>,
}
#[derive(Deserialize)]
struct SendMessageRequest {
    expected_cleared_at: Option<String>,
    client_id: Option<Uuid>,
    #[serde(flatten)]
    message: MessageBody,
    reply: Option<Uuid>,
}

// Older clients omit the precondition. An empty value explicitly expects no previous change.
fn check_version(
    expected: Option<&str>,
    current: Option<chrono::DateTime<Utc>>,
    code: &'static str,
    reason: &'static str,
) -> ApiResult<()> {
    let Some(value) = expected else { return Ok(()) };
    let expected = if value.is_empty() {
        None
    } else {
        Some(
            value
                .parse::<chrono::DateTime<Utc>>()
                .map_err(|_| ApiError::validation("Invalid message version"))?,
        )
    };
    if current != expected {
        return Err(ApiError::new(
            axum::http::StatusCode::CONFLICT,
            code,
            reason,
        ));
    }
    Ok(())
}

async fn message_body(
    db: &mut sqlx::PgConnection,
    chat: Uuid,
    author: Uuid,
    msg: MessageBody,
) -> ApiResult<(String, serde_json::Value, serde_json::Value)> {
    let body = msg.body.trim().to_owned();
    if body.is_empty() && msg.attachments.is_empty() && msg.shares.is_empty() {
        return Err(ApiError::validation(
            "Message must include text, an attachment or a shared card",
        ));
    }
    if body.len() > 16_000 {
        return Err(ApiError::validation("Message exceeds 16000 bytes"));
    }
    if msg.shares.len() > 10 {
        return Err(ApiError::validation("Too many shared cards in one message"));
    }
    lock_files(db, chat, &msg.attachments).await?;
    let rows: Vec<serde_json::Value> = sqlx::query_scalar(
        "SELECT jsonb_build_object('id',id,'filename',filename,'content_type',content_type,
         'size_bytes',size_bytes,'url','/api/v1/files/'||id::text)
         FROM files WHERE id=ANY($1) AND uploader_id=$2 AND chat_id=$3
         AND (expires_at IS NULL OR expires_at>clock_timestamp())
         ORDER BY array_position($1,id)",
    )
    .bind(&msg.attachments)
    .bind(author)
    .bind(chat)
    .fetch_all(&mut *db)
    .await?;
    if rows.len() != msg.attachments.len() {
        return Err(ApiError::validation(
            "Invalid, duplicate or expired attachment",
        ));
    }
    let mut shares = Vec::with_capacity(msg.shares.len());
    let mut seen = Vec::with_capacity(msg.shares.len());
    for item in msg.shares {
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
        body,
        serde_json::Value::Array(rows),
        serde_json::Value::Array(shares),
    ))
}

pub(super) async fn message_json(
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
    Ok(serde_json::json!(row.redact_quote()))
}

// Reserve the receipt and message in the same transaction. Retries never publish twice.
async fn reserve_send(
    db: &mut sqlx::PgConnection,
    client: Uuid,
    author: Uuid,
    chat: Uuid,
    message: Uuid,
) -> ApiResult<Option<Uuid>> {
    if client.get_version_num() != 7 {
        return Err(ApiError::validation("client_id must be UUIDv7"));
    }
    let created = sqlx::query(
        "INSERT INTO audit_logs(id,actor_id,action,target_type,target_id,details)
        VALUES($1,$2,'message.accepted','chat',$3,jsonb_build_object('message_id',$4::uuid))
        ON CONFLICT(id) DO NOTHING",
    )
    .bind(client)
    .bind(author)
    .bind(chat.to_string())
    .bind(message)
    .execute(&mut *db)
    .await?;
    if created.rows_affected() == 1 {
        return Ok(None);
    }
    let existing: Uuid = sqlx::query_scalar(
        "SELECT (details->>'message_id')::uuid FROM audit_logs
        WHERE id=$1 AND actor_id=$2 AND action='message.accepted' AND target_id=$3",
    )
    .bind(client)
    .bind(author)
    .bind(chat.to_string())
    .fetch_optional(db)
    .await?
    .ok_or_else(|| ApiError::validation("client_id already in use"))?;
    Ok(Some(existing))
}

async fn send_message(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
    Path(chat_id): Path<Uuid>,
    Json(req): Json<SendMessageRequest>,
) -> ApiResult<Json<serde_json::Value>> {
    require_membership(&state.db, chat_id, auth.id).await?;
    let mut tx = state.db.begin().await?;
    lock_sendable_chat(&mut tx, chat_id).await?;
    require_membership(&mut *tx, chat_id, auth.id).await?;
    let msg_id = Uuid::now_v7();
    if let Some(key) = req.client_id
        && let Some(id) = reserve_send(&mut tx, key, auth.id, chat_id, msg_id).await?
    {
        let row: Option<MessageRow> = sqlx::query_as(include_str!("messages.sql"))
            .bind(chat_id)
            .bind(None::<Uuid>)
            .bind(id)
            .bind(1_i64)
            .bind(auth.id)
            .fetch_optional(&mut *tx)
            .await?;
        return Ok(Json(match row {
            Some(m) => serde_json::json!(m.redact_quote()),
            None => serde_json::json!({"id":id,"chat_id":chat_id,"removed":true}),
        }));
    }
    if let Some(expected) = req.expected_cleared_at.as_deref() {
        let cleared = sqlx::query_scalar(
            "SELECT cleared_at FROM chat_members WHERE chat_id=$1 AND user_id=$2 FOR UPDATE",
        )
        .bind(chat_id)
        .bind(auth.id)
        .fetch_one(&mut *tx)
        .await?;
        check_version(
            Some(expected),
            cleared,
            "SEIKA-SRV-2011",
            "Chat was cleared before sending",
        )?;
    }
    let (body, attachments, shares) = message_body(&mut tx, chat_id, auth.id, req.message).await?;
    if let Some(target) = req.reply {
        sqlx::query("SELECT id FROM messages WHERE id=$1 AND chat_id=$2 AND call_history IS NULL AND created_at > COALESCE((SELECT cleared_at FROM chat_members WHERE chat_id=$2 AND user_id=$3),'-infinity') FOR KEY SHARE")
            .bind(target).bind(chat_id).bind(auth.id).fetch_optional(&mut *tx).await?
            .ok_or_else(||ApiError::not_found("Original message no longer available"))?;
    }
    let created = next_message_time(&mut tx, chat_id).await?;
    sqlx::query("INSERT INTO messages (id,chat_id,sender_user_id,body,attachments,shares,reply,created_at,updated_at)
        VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$8)")
        .bind(msg_id).bind(chat_id).bind(auth.id).bind(&body).bind(attachments).bind(shares).bind(req.reply).bind(created)
        .execute(&mut *tx).await?;
    let payload = message_json(&mut tx, chat_id, msg_id).await?;
    crate::push::queue_message(&mut tx, chat_id, msg_id, "normal", None).await?;
    let members: Vec<Uuid> =
        sqlx::query_scalar("SELECT user_id FROM chat_members WHERE chat_id=$1")
            .bind(chat_id)
            .fetch_all(&mut *tx)
            .await?;
    tx.commit().await?;
    if let Err(e) =
        super::chat_actions::broadcast_message(&state, &members, "message.created", payload.clone())
            .await
    {
        tracing::warn!(id=%msg_id,code=e.code,"Message stored but live update deferred");
    }

    Ok(Json(payload))
}

async fn edit_message(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
    Path((chat, id)): Path<(Uuid, Uuid)>,
    Json(msg): Json<MessageBody>,
) -> ApiResult<Json<serde_json::Value>> {
    require_membership(&state.db, chat, auth.id).await?;
    let mut tx = state.db.begin().await?;
    lock_chat(&mut tx, chat).await?;
    require_membership(&mut *tx, chat, auth.id).await?;
    let (previous, edited_at) = own_attachments(&mut tx, chat, id, auth.id).await?;
    check_version(
        msg.expected_edited_at.as_deref(),
        edited_at,
        "SEIKA-SRV-2010",
        "Message changed since editing began",
    )?;
    let (body, attachments, shares) = message_body(&mut tx, chat, auth.id, msg).await?;
    let changed=sqlx::query("UPDATE messages SET body=$1, attachments=$2, shares=$3,
        edited_at=GREATEST(clock_timestamp(),edited_at+interval '1 microsecond'),updated_at=clock_timestamp()
        WHERE id=$4 AND created_at > clock_timestamp()-interval '3 hours'")
        .bind(body).bind(attachments).bind(shares).bind(id).execute(&mut *tx).await?;
    if changed.rows_affected() == 0 {
        return Err(ApiError::new(
            axum::http::StatusCode::FORBIDDEN,
            "SEIKA-SRV-2008",
            "The three-hour edit window has expired",
        ));
    }
    expire_removed(&mut tx, chat, previous, None).await?;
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
) -> ApiResult<(serde_json::Value, Option<chrono::DateTime<Utc>>)> {
    sqlx::query_as("SELECT attachments, edited_at FROM messages WHERE chat_id=$1 AND id=$2 AND sender_user_id=$3 AND call_history IS NULL AND sender_bot_id IS NULL
        AND created_at > COALESCE((SELECT cleared_at FROM chat_members WHERE chat_id=$1 AND user_id=$3),'-infinity')
        FOR UPDATE")
        .bind(chat).bind(id).bind(author).fetch_optional(db).await?
        .ok_or_else(||ApiError::forbidden("Only the author can change this message"))
}

pub(super) async fn lock_files(
    db: &mut sqlx::PgConnection,
    chat: Uuid,
    ids: &[Uuid],
) -> ApiResult<()> {
    if !ids.is_empty() {
        sqlx::query("SELECT id FROM files WHERE chat_id=$1 AND id=ANY($2) ORDER BY id FOR UPDATE")
            .bind(chat)
            .bind(ids)
            .execute(db)
            .await?;
    }
    Ok(())
}

async fn expire_removed(
    db: &mut sqlx::PgConnection,
    chat: Uuid,
    previous: serde_json::Value,
    image: Option<Uuid>,
) -> ApiResult<()> {
    if image.is_none() && previous.as_array().is_none_or(Vec::is_empty) {
        return Ok(());
    }
    let mut ids: Vec<Uuid> = previous
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|a| a["id"].as_str()?.parse().ok())
        .collect();
    ids.extend(image);
    lock_files(db, chat, &ids).await?;
    sqlx::query(
        "UPDATE files f SET expires_at=NOW() WHERE f.chat_id=$1 AND f.id=ANY($2)
          AND NOT EXISTS (SELECT FROM messages m WHERE m.chat_id=$1
           AND (m.image_file=f.id OR m.attachments @> jsonb_build_array(jsonb_build_object('id', f.id))))",
    )
    .bind(chat)
    .bind(ids)
    .execute(db)
    .await?;
    Ok(())
}

async fn remove_message(
    db: &mut sqlx::PgConnection,
    chat: Uuid,
    id: Uuid,
    user: Uuid,
) -> ApiResult<()> {
    let (attachments, image) = sqlx::query_as(
        "DELETE FROM messages m USING chat_members viewer
         WHERE m.chat_id=$1 AND m.id=$2 AND m.call_history IS NULL
           AND viewer.chat_id=m.chat_id AND viewer.user_id=$3
           AND m.created_at > COALESCE(viewer.cleared_at, '-infinity')
           AND (
             (m.sender_user_id=$3 AND m.sender_bot_id IS NULL)
             OR (m.sender_user_id IS NULL AND EXISTS (
               SELECT 1 FROM chat_bots cb
               JOIN bots b ON b.id=cb.bot_id
               JOIN chats c ON c.id=cb.chat_id
               WHERE cb.chat_id=m.chat_id AND cb.bot_id=m.sender_bot_id
                 AND b.owner_id=$3 AND c.kind='direct'
                 AND c.direct_key='bot:' || b.id::text || ':' || b.owner_id::text
             ))
           )
         RETURNING m.attachments, m.image_file",
    )
    .bind(chat)
    .bind(id)
    .bind(user)
    .fetch_optional(&mut *db)
    .await?
    .ok_or_else(|| ApiError::forbidden("You cannot delete this message"))?;
    expire_removed(db, chat, attachments, image).await
}

async fn delete_message(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
    Path((chat, id)): Path<(Uuid, Uuid)>,
) -> ApiResult<Json<serde_json::Value>> {
    require_membership(&state.db, chat, auth.id).await?;
    let mut tx = state.db.begin().await?;
    lock_chat(&mut tx, chat).await?;
    remove_message(&mut tx, chat, id, auth.id).await?;
    tx.commit().await?;
    let members = chat_member_ids(&state.db, chat).await?;
    let payload = serde_json::json!({"id":id,"chat_id":chat});
    state
        .ws
        .broadcast_to(&members, "message.deleted", payload.clone())
        .await;
    Ok(Json(payload))
}

pub(super) async fn delete_locked(db: &mut sqlx::PgConnection, chat: Uuid) -> ApiResult<()> {
    sqlx::query("SELECT id FROM chats WHERE id=$1 FOR UPDATE")
        .bind(chat)
        .execute(&mut *db)
        .await?;
    sqlx::query("DELETE FROM audit_logs WHERE action='message.accepted' AND target_type='chat' AND target_id=$1")
        .bind(chat.to_string()).execute(&mut *db).await?;
    sqlx::query("UPDATE files SET expires_at=NOW() WHERE chat_id=$1")
        .bind(chat)
        .execute(&mut *db)
        .await?;
    sqlx::query("DELETE FROM chats WHERE id=$1")
        .bind(chat)
        .execute(db)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mobile_preconditions_distinguish_omission_from_empty_and_compare_instants() {
        let now = "2026-02-01T10:00:00.345678Z"
            .parse::<chrono::DateTime<Utc>>()
            .unwrap();
        let test =
            |expected, current| check_version(expected, current, "SEIKA-SRV-2010", "changed");
        assert!(test(None, Some(now)).is_ok());
        assert!(test(Some(""), None).is_ok());
        assert!(test(Some("2026-02-01T11:00:00.345678+01:00"), Some(now)).is_ok());
        for v in ["", "2026-02-01T10:00:00.345677Z"] {
            assert_eq!(
                test(Some(v), Some(now)).unwrap_err().status,
                axum::http::StatusCode::CONFLICT
            );
        }
        assert!(test(Some("invalid"), Some(now)).is_err());
        let request: SendMessageRequest =
            serde_json::from_str(r#"{"body":"ok","expected_cleared_at":""}"#).unwrap();
        assert_eq!(request.expected_cleared_at.as_deref(), Some(""));
        assert_eq!(request.message.body, "ok");
    }

    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL database in DATABASE_URL"]
    async fn bot_owner_removes_only_visible_posts_in_their_own_dm() -> Result<(), sqlx::Error> {
        let db = sqlx::PgPool::connect(&std::env::var("DATABASE_URL").unwrap()).await?;
        sqlx::migrate!("./migrations").run(&db).await?;
        let mut tx = db.begin().await?;
        let (owner, subscriber, bot) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
        for user in [owner, subscriber] {
            sqlx::query(
                "INSERT INTO users(id,username,display_name,password_hash,totp_secret,gender)
                         VALUES ($1,$2,'test','','','other')",
            )
            .bind(user)
            .bind(user.to_string())
            .execute(&mut *tx)
            .await?;
        }
        sqlx::query("INSERT INTO bots(id,owner_id,username,name) VALUES ($1,$2,$3,'Weather')")
            .bind(bot)
            .bind(owner)
            .bind(bot.to_string())
            .execute(&mut *tx)
            .await?;
        let (dm, other, group) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
        let (post, private_post, group_post) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
        for (chat, user, id) in [
            (dm, owner, post),
            (other, subscriber, private_post),
            (group, owner, group_post),
        ] {
            let (kind, mode, key) = if chat == group {
                ("group", "owner", None)
            } else {
                ("direct", "direct", Some(format!("bot:{bot}:{user}")))
            };
            sqlx::query(
                "INSERT INTO chats(id,kind,governance_mode,direct_key) VALUES($1,$2,$3,$4)",
            )
            .bind(chat)
            .bind(kind)
            .bind(mode)
            .bind(key)
            .execute(&mut *tx)
            .await?;
            sqlx::query("INSERT INTO chat_members(chat_id,user_id) VALUES($1,$2)")
                .bind(chat)
                .bind(user)
                .execute(&mut *tx)
                .await?;
            sqlx::query("INSERT INTO chat_bots(chat_id,bot_id) VALUES($1,$2)")
                .bind(chat)
                .bind(bot)
                .execute(&mut *tx)
                .await?;
            sqlx::query(
                "INSERT INTO messages(id,chat_id,sender_bot_id,title) VALUES($1,$2,$3,'Forecast')",
            )
            .bind(id)
            .bind(chat)
            .bind(bot)
            .execute(&mut *tx)
            .await?;
        }
        for (chat, id, user) in [
            (other, private_post, subscriber),
            (other, private_post, owner),
            (group, group_post, owner),
            (dm, private_post, owner),
            (dm, post, subscriber),
        ] {
            assert_eq!(
                remove_message(&mut tx, chat, id, user)
                    .await
                    .unwrap_err()
                    .status,
                axum::http::StatusCode::FORBIDDEN
            );
        }
        assert!(own_attachments(&mut tx, dm, post, owner).await.is_err());
        sqlx::query("UPDATE chat_members SET cleared_at=now() WHERE chat_id=$1")
            .bind(dm)
            .execute(&mut *tx)
            .await?;
        assert!(remove_message(&mut tx, dm, post, owner).await.is_err());
        sqlx::query("UPDATE chat_members SET cleared_at=NULL WHERE chat_id=$1")
            .bind(dm)
            .execute(&mut *tx)
            .await?;

        let (image, shared, reply) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
        for file in [image, shared] {
            sqlx::query("INSERT INTO files(id,chat_id,uploader_bot_id,storage_key,filename,content_type,size_bytes)
                         VALUES($1,$2,$3,$4,'map.png','image/png',1)")
                .bind(file).bind(dm).bind(bot).bind(file.to_string()).execute(&mut *tx).await?;
        }
        sqlx::query("UPDATE messages SET image_file=$2, attachments=$3 WHERE id=$1")
            .bind(post)
            .bind(image)
            .bind(serde_json::json!([{"id": shared}]))
            .execute(&mut *tx)
            .await?;
        sqlx::query("INSERT INTO messages(id,chat_id,sender_bot_id,reply,image_file) VALUES($1,$2,$3,$4,$5)")
            .bind(reply).bind(dm).bind(bot).bind(post).bind(shared).execute(&mut *tx).await?;
        remove_message(&mut tx, dm, post, owner).await.unwrap();
        let remaining: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM messages WHERE chat_id=$1")
            .bind(dm)
            .fetch_all(&mut *tx)
            .await?;
        assert_eq!(remaining, [reply]);
        let expired: Vec<Uuid> =
            sqlx::query_scalar("SELECT id FROM files WHERE chat_id=$1 AND expires_at <= now()")
                .bind(dm)
                .fetch_all(&mut *tx)
                .await?;
        assert_eq!(expired, [image]);
        tx.rollback().await
    }

    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL database in DATABASE_URL"]
    async fn cleanup_rechecks_after_waiting_for_a_reused_file() -> ApiResult<()> {
        let db = sqlx::PgPool::connect(&std::env::var("DATABASE_URL").unwrap()).await?;
        sqlx::migrate!("./migrations").run(&db).await.unwrap();
        let (chat, file, message) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
        let mut setup = db.begin().await?;
        sqlx::query("INSERT INTO chats(id,kind,governance_mode) VALUES($1,'group','communist')")
            .bind(chat)
            .execute(&mut *setup)
            .await?;
        sqlx::query(
            "INSERT INTO files(id,chat_id,storage_key,filename,content_type,size_bytes)
            VALUES($1,$2,$3,'pic.png','image/png',4)",
        )
        .bind(file)
        .bind(chat)
        .bind(file.to_string())
        .execute(&mut *setup)
        .await?;
        setup.commit().await?;

        let mut send = db.begin().await?;
        let mut cleanup = db.begin().await?;
        lock_files(&mut send, chat, &[file]).await?;
        let attachments = serde_json::json!([{"id":file}]);
        sqlx::query("INSERT INTO messages(id,chat_id,attachments) VALUES($1,$2,$3)")
            .bind(message)
            .bind(chat)
            .bind(&attachments)
            .execute(&mut *send)
            .await?;
        let release = async {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            send.commit().await
        };
        let (expired, committed) = tokio::join!(
            expire_removed(&mut cleanup, chat, attachments, None),
            release
        );
        committed?;
        expired?;
        let available: bool =
            sqlx::query_scalar("SELECT expires_at IS NULL FROM files WHERE id=$1")
                .bind(file)
                .fetch_one(&mut *cleanup)
                .await?;
        sqlx::query("DELETE FROM chats WHERE id=$1")
            .bind(chat)
            .execute(&mut *cleanup)
            .await?;
        sqlx::query("DELETE FROM files WHERE id=$1")
            .bind(file)
            .execute(&mut *cleanup)
            .await?;
        cleanup.commit().await?;
        assert!(available);
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL database in DATABASE_URL"]
    async fn repeated_send_has_one_receipt() {
        let db = sqlx::PgPool::connect(&std::env::var("DATABASE_URL").unwrap())
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&db).await.unwrap();
        let mut tx = db.begin().await.unwrap();
        let user = Uuid::now_v7();
        sqlx::query("INSERT INTO users(id,username,display_name,password_hash,totp_secret,gender) VALUES($1,$2,'test','','','other')")
            .bind(user).bind(user.to_string()).execute(&mut *tx).await.unwrap();
        let key = Uuid::now_v7();
        let chat = Uuid::now_v7();
        let message = Uuid::now_v7();
        let create = Uuid::now_v7();
        assert_eq!(
            reserve_group(&mut tx, create, user, chat).await.unwrap(),
            None
        );
        assert_eq!(
            reserve_group(&mut tx, create, user, Uuid::now_v7())
                .await
                .unwrap(),
            Some(chat)
        );
        assert!(
            reserve_send(&mut tx, create, user, chat, message)
                .await
                .is_err()
        );
        assert_eq!(
            reserve_send(&mut tx, key, user, chat, message)
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            reserve_send(&mut tx, key, user, chat, Uuid::now_v7())
                .await
                .unwrap(),
            Some(message)
        );
        assert!(
            reserve_send(&mut tx, key, user, Uuid::now_v7(), message)
                .await
                .is_err()
        );
    }
}
