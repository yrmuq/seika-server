use crate::errors::ApiError;
use axum::extract::{Path, Query, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use rand::RngCore;
use rand::rngs::OsRng;
use uuid::Uuid;

use crate::errors::ApiResult;
use crate::livekit::{default_screen_presets, mint_livekit_token};
use crate::push::queue_call;
use crate::routes::chats::{chat_member_ids, require_membership};
use crate::state::{AppState, AuthenticatedUser};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/v1/chats/{id}/call", get(get_active_call))
        .route("/api/v1/chats/{id}/call/start", post(start_or_join_call))
        .route("/api/v1/chats/{id}/call/join", post(start_or_join_call))
        .route("/api/v1/chats/{id}/call/connected", post(connected))
        .route("/api/v1/chats/{id}/call/ring/{user}", post(ring))
        .route("/api/v1/chats/{id}/call/leave", post(leave_call))
        .route(
            "/api/v1/chats/{id}/call/stop-screen/{user}",
            post(stop_screen),
        )
}

#[derive(sqlx::FromRow)]
struct CallRow {
    id: Uuid,
    room_name: String,
    e2ee_key_b64: String,
    started_by: Option<Uuid>,
    started_at: chrono::DateTime<chrono::Utc>,
}

async fn get_active_call(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
    Path(chat_id): Path<Uuid>,
) -> ApiResult<Json<serde_json::Value>> {
    require_membership(&state.db, chat_id, auth.id).await?;
    let call: Option<CallRow> = sqlx::query_as(
        "SELECT id, room_name, e2ee_key_b64, started_by, started_at
         FROM calls WHERE chat_id = $1 AND active = TRUE LIMIT 1",
    )
    .bind(chat_id)
    .fetch_optional(&state.db)
    .await?;

    let Some(call) = call else {
        return Ok(Json(serde_json::json!({ "active": false })));
    };

    let participants: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT cp.user_id, u.display_name
         FROM call_participants cp
         JOIN users u ON u.id = cp.user_id
         WHERE cp.call_id = $1 AND cp.left_at IS NULL",
    )
    .bind(call.id)
    .fetch_all(&state.db)
    .await?;

    Ok(Json(serde_json::json!({
        "active": true,
        "call_id": call.id,
        "room_name": call.room_name,
        "started_by": call.started_by,
        "started_at": call.started_at,
        "participants": participants.into_iter().map(|(id, name)| serde_json::json!({
            "user_id": id,
            "display_name": name,
        })).collect::<Vec<_>>(),
    })))
}

#[derive(serde::Deserialize, Default)]
struct Connection {
    connection: Option<Uuid>,
    call: Option<Uuid>,
}

async fn lock_chat(tx: &mut sqlx::Transaction<'_, sqlx::Postgres>, chat: Uuid) -> ApiResult<()> {
    sqlx::query("SELECT id FROM chats WHERE id=$1 FOR UPDATE")
        .bind(chat)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

async fn update_history(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    call: Uuid,
) -> ApiResult<serde_json::Value> {
    Ok(sqlx::query_scalar(include_str!("history.sql"))
        .bind(call)
        .fetch_one(&mut **tx)
        .await?)
}

// The chat lock serializes invitations, media confirmations, departures and timeouts.
async fn invite_connection(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    call: Uuid,
    user: Uuid,
    connection: Option<Uuid>,
) -> ApiResult<bool> {
    let current: Option<Option<Uuid>> = sqlx::query_scalar(
        "SELECT connection_id FROM call_participants WHERE call_id=$1 AND user_id=$2 AND left_at IS NULL",
    )
    .bind(call).bind(user).fetch_optional(&mut **tx).await?;
    if current == Some(connection) {
        return Ok(false);
    }
    if let Some(id) = connection {
        if sqlx::query("SELECT id FROM call_connections WHERE id=$1")
            .bind(id)
            .fetch_optional(&mut **tx)
            .await?
            .is_some()
        {
            return Err(ApiError::call_ended("Connection already used"));
        }
    } else if current.is_some() {
        return Err(ApiError::call_ended("This call requires a connection ID"));
    }
    if current.is_some() {
        sqlx::query(
            "UPDATE call_participants SET pending_connection_id=$3,
            pending_until=clock_timestamp()+interval '90 seconds' WHERE call_id=$1 AND user_id=$2",
        )
        .bind(call)
        .bind(user)
        .bind(connection)
        .execute(&mut **tx)
        .await?;
        return Ok(false);
    }
    sqlx::query(
        "INSERT INTO call_participants (call_id, user_id, joined_at, connection_id, last_ping)
         VALUES ($1,$2,clock_timestamp(),$3,clock_timestamp())
         ON CONFLICT (call_id, user_id) DO UPDATE SET joined_at=excluded.joined_at,
           left_at=NULL, connection_id=excluded.connection_id, last_ping=excluded.last_ping,
           pending_connection_id=NULL, pending_until=NULL",
    )
    .bind(call)
    .bind(user)
    .bind(connection)
    .execute(&mut **tx)
    .await?;
    if connection.is_none() {
        sqlx::query("INSERT INTO call_connections(id,call_id,user_id) VALUES ($1,$2,$3)")
            .bind(Uuid::now_v7())
            .bind(call)
            .bind(user)
            .execute(&mut **tx)
            .await?;
    }
    Ok(true)
}

async fn confirm_connection(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    chat: Uuid,
    user: Uuid,
    q: Connection,
) -> ApiResult<(Uuid, bool)> {
    let (call, already_connected): (Uuid, bool) = sqlx::query_as(
        "UPDATE call_participants p SET last_ping=clock_timestamp(), connection_id=$3,
           pending_connection_id=CASE WHEN p.connection_id=$3 THEN p.pending_connection_id END,
           pending_until=CASE WHEN p.connection_id=$3 THEN p.pending_until END
         FROM calls c
         WHERE c.id=p.call_id AND c.active AND c.chat_id=$1 AND p.user_id=$2 AND p.left_at IS NULL
           AND ($4::uuid IS NULL OR c.id=$4)
           AND (p.connection_id=$3 OR (p.pending_connection_id=$3 AND p.pending_until>clock_timestamp()))
         RETURNING c.id, EXISTS(SELECT FROM call_connections x
            WHERE x.id=$3 AND x.call_id=c.id AND x.user_id=$2 AND x.disconnected_at IS NULL)",
    )
    .bind(chat).bind(user).bind(q.connection).bind(q.call)
    .fetch_optional(&mut **tx).await?
    .ok_or_else(||ApiError::call_ended("Connection no longer active"))?;
    if !already_connected {
        // Both boundaries use one database timestamp so a handover neither adds nor loses talk time.
        let boundary: chrono::DateTime<chrono::Utc> =
            sqlx::query_scalar("SELECT clock_timestamp()")
                .fetch_one(&mut **tx)
                .await?;
        sqlx::query(
            "UPDATE call_connections SET disconnected_at=$3
            WHERE call_id=$1 AND user_id=$2 AND disconnected_at IS NULL",
        )
        .bind(call)
        .bind(user)
        .bind(boundary)
        .execute(&mut **tx)
        .await?;
        let inserted = sqlx::query(
            "INSERT INTO call_connections(id,call_id,user_id,connected_at)
            VALUES ($1,$2,$3,$4) ON CONFLICT(id) DO NOTHING",
        )
        .bind(q.connection)
        .bind(call)
        .bind(user)
        .bind(boundary)
        .execute(&mut **tx)
        .await?;
        if inserted.rows_affected() == 0 {
            return Err(ApiError::call_ended("Connection already used"));
        }
    }
    Ok((call, !already_connected))
}

async fn start_or_join_call(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
    Path(chat_id): Path<Uuid>,
    Query(query): Query<Connection>,
) -> ApiResult<Json<serde_json::Value>> {
    require_membership(&state.db, chat_id, auth.id).await?;

    let mut tx = state.db.begin().await?;
    super::chats::lock_sendable_chat(&mut tx, chat_id).await?;
    let display_name: String = sqlx::query_scalar(
        "SELECT u.display_name FROM users u JOIN chat_members m ON m.user_id=u.id
         WHERE m.chat_id=$1 AND u.id=$2 FOR SHARE OF m",
    )
    .bind(chat_id)
    .bind(auth.id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| ApiError::forbidden("Membership ended"))?;
    let existing: Option<CallRow> = sqlx::query_as(
        "SELECT id, room_name, e2ee_key_b64, started_by, started_at
         FROM calls WHERE chat_id = $1 AND active = TRUE LIMIT 1 FOR UPDATE",
    )
    .bind(chat_id)
    .fetch_optional(&mut *tx)
    .await?;

    if query.call.is_some() && existing.as_ref().map(|c| c.id) != query.call {
        return Err(ApiError::call_ended("Call is no longer active"));
    }
    let (call, newly_started) = match existing {
        Some(c) => (c, false),
        None => {
            let call_id = Uuid::now_v7();
            let room_name = format!("seika-call-{call_id}");
            let mut key = [0u8; 32];
            OsRng.fill_bytes(&mut key);
            let e2ee_key_b64 = STANDARD.encode(key);

            let started_at = super::chats::next_message_time(&mut tx, chat_id).await?;
            sqlx::query(
                "INSERT INTO calls (id, chat_id, room_name, e2ee_key_b64, started_by, active, started_at)
                 VALUES ($1, $2, $3, $4, $5, TRUE, $6)",
            )
            .bind(call_id)
            .bind(chat_id)
            .bind(&room_name)
            .bind(&e2ee_key_b64)
            .bind(auth.id)
            .bind(started_at)
            .execute(&mut *tx)
            .await?;

            let created: CallRow = sqlx::query_as(
                "SELECT id, room_name, e2ee_key_b64, started_by, started_at
                 FROM calls WHERE id = $1",
            )
            .bind(call_id)
            .fetch_one(&mut *tx)
            .await?;
            (created, true)
        }
    };

    let arrived = invite_connection(&mut tx, call.id, auth.id, query.connection).await?;
    let lk_token = mint_livekit_token(
        &state.config.livekit_api_key,
        &state.config.livekit_api_secret,
        &call.room_name,
        &auth.id.to_string(),
        &display_name,
    )?;

    if newly_started {
        queue_call(
            &mut tx,
            chat_id,
            call.id,
            "call.ringing",
            Some(auth.id),
            None,
        )
        .await?;
    }
    let message = if arrived {
        Some(update_history(&mut tx, call.id).await?)
    } else {
        None
    };
    tx.commit().await?;
    let members = chat_member_ids(&state.db, chat_id).await?;
    if let Some(message) = message {
        super::chat_actions::broadcast_message(
            &state,
            &members,
            if newly_started {
                "message.created"
            } else {
                "message.updated"
            },
            message,
        )
        .await?;
    }
    if newly_started {
        let others: Vec<Uuid> = members
            .iter()
            .copied()
            .filter(|id| *id != auth.id)
            .collect();
        let others = super::chat_actions::ring_targets(&state.db, chat_id, &others).await?;
        state
            .ws
            .broadcast_to(
                &others,
                "call.ringing",
                serde_json::json!({
                    "call_id": call.id,
                    "chat_id": chat_id,
                    "started_by": auth.id,
                    "caller_name": display_name,
                }),
            )
            .await;
    } else if arrived {
        state
            .ws
            .broadcast_to(
                &members,
                "call.participant_joined",
                serde_json::json!({
                    "call_id": call.id,
                    "chat_id": chat_id,
                    "user_id": auth.id,
                    "display_name": display_name,
                }),
            )
            .await;
    }

    Ok(Json(serde_json::json!({
        "call_id": call.id,
        "chat_id": chat_id,
        "room_name": call.room_name,
        "started_at":call.started_at, "started_by":call.started_by,"livekit_url": state.config.livekit_public_url,
        "livekit_token": lk_token,
        "e2ee_key_b64": call.e2ee_key_b64,
        "screen_presets": default_screen_presets(),
        "audio_config": {
            "codec": "opus",
            "sample_rate_hz": 48000,
            "max_bitrate_kbps": 510,
            "stereo": true,
            "dtx": false,
            "red": true,
        },
    })))
}

async fn connected(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
    Path(chat): Path<Uuid>,
    Query(q): Query<Connection>,
) -> ApiResult<Json<serde_json::Value>> {
    require_membership(&state.db, chat, auth.id).await?;
    let mut tx = state.db.begin().await?;
    lock_chat(&mut tx, chat).await?;
    let (call, joined) = confirm_connection(&mut tx, chat, auth.id, q).await?;
    let message = if joined {
        queue_call(&mut tx, chat, call, "call.answered", None, Some(auth.id)).await?;
        Some(update_history(&mut tx, call).await?)
    } else {
        None
    };
    tx.commit().await?;
    if let Some(message) = message {
        let user = auth.id;
        state
            .ws
            .broadcast_to(
                &[user],
                "call.answered",
                serde_json::json!({"chat_id":chat,"call_id":call}),
            )
            .await;
        let members = chat_member_ids(&state.db, chat).await?;
        super::chat_actions::broadcast_message(&state, &members, "message.updated", message)
            .await?;
    }
    Ok(Json(serde_json::json!({"ok":true})))
}

async fn stop_screen(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
    Path((chat, target)): Path<(Uuid, Uuid)>,
    Query(q): Query<Connection>,
) -> ApiResult<Json<serde_json::Value>> {
    require_membership(&state.db, chat, auth.id).await?;
    let allowed: bool = sqlx::query_scalar(
        "SELECT EXISTS (
        SELECT 1 FROM calls c JOIN chats h ON h.id=c.chat_id
        JOIN call_participants a ON a.call_id=c.id AND a.left_at IS NULL
        JOIN call_participants b ON b.call_id=c.id AND b.left_at IS NULL
        WHERE c.active AND c.id=$1 AND c.chat_id=$2 AND h.kind='direct'
        AND a.user_id=$3 AND b.user_id=$4 AND a.user_id<>b.user_id)",
    )
    .bind(q.call)
    .bind(chat)
    .bind(auth.id)
    .bind(target)
    .fetch_one(&state.db)
    .await?;
    if !allowed {
        return Err(ApiError::forbidden(
            "Both users must be in the same direct call",
        ));
    }
    state
        .ws
        .broadcast_to(
            &[target],
            "call.stop_screen",
            serde_json::json!({
                "chat_id":chat,"call_id":q.call,"requested_by":auth.id
            }),
        )
        .await;
    Ok(Json(serde_json::json!({"ok":true})))
}

async fn ring(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
    Path((chat, target)): Path<(Uuid, Uuid)>,
    Query(q): Query<Connection>,
) -> ApiResult<Json<serde_json::Value>> {
    require_membership(&state.db, chat, auth.id).await?;
    require_membership(&state.db, chat, target).await?;
    let mut tx = state.db.begin().await?;
    lock_chat(&mut tx, chat).await?;
    let name:Option<String>=sqlx::query_scalar("SELECT u.display_name FROM calls c JOIN call_connections p ON p.call_id=c.id JOIN users u ON u.id=p.user_id
         WHERE c.chat_id=$1 AND c.id=$2 AND c.active AND p.user_id=$3 AND p.disconnected_at IS NULL
         AND NOT EXISTS(SELECT FROM call_participants t WHERE t.call_id=c.id AND t.user_id=$4 AND t.left_at IS NULL)")
         .bind(chat).bind(q.call).bind(auth.id).bind(target).fetch_optional(&mut *tx).await?;
    let name =
        name.ok_or_else(|| ApiError::call_error("Caller must be connected and target absent"))?;
    let sent=sqlx::query("INSERT INTO call_rings(call_id,recipient) VALUES ($1,$2) ON CONFLICT(call_id,recipient)
        DO UPDATE SET last_ring=clock_timestamp() WHERE call_rings.last_ring<=clock_timestamp()-INTERVAL '10 seconds'")
        .bind(q.call).bind(target).execute(&mut *tx).await?;
    if sent.rows_affected() == 0 {
        return Err(ApiError::new(
            axum::http::StatusCode::TOO_MANY_REQUESTS,
            "SEIKA-SRV-5003",
            "Wait ten seconds before ringing again",
        ));
    }
    queue_call(
        &mut tx,
        chat,
        q.call
            .ok_or_else(|| ApiError::call_ended("Call is no longer active"))?,
        "call.ringing",
        Some(auth.id),
        Some(target),
    )
    .await?;
    tx.commit().await?;
    if super::chat_actions::ring_targets(&state.db, chat, &[target])
        .await?
        .is_empty()
    {
        return Ok(Json(serde_json::json!({"ok":true})));
    }
    state.ws.broadcast_to(&[target],"call.ringing",serde_json::json!({"call_id":q.call,"chat_id":chat,"started_by":auth.id,"caller_name":name,"repeat":true})).await;
    Ok(Json(serde_json::json!({"ok":true})))
}

async fn leave_call(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
    Path(chat): Path<Uuid>,
    Query(q): Query<Connection>,
) -> ApiResult<Json<serde_json::Value>> {
    require_membership(&state.db, chat, auth.id).await?;
    depart(&state, chat, Some(auth.id), q, false).await?;
    Ok(Json(serde_json::json!({"status":"left"})))
}

async fn depart(
    state: &AppState,
    chat: Uuid,
    user: Option<Uuid>,
    q: Connection,
    expired: bool,
) -> ApiResult<()> {
    let mut tx = state.db.begin().await?;
    lock_chat(&mut tx, chat).await?;
    let Some(call)=sqlx::query_scalar::<_,Uuid>("SELECT id FROM calls WHERE chat_id=$1 AND active AND ($2::uuid IS NULL OR id=$2) FOR UPDATE")
        .bind(chat).bind(q.call).fetch_optional(&mut *tx).await? else{return Ok(())};
    if let (Some(user), Some(id)) = (user, q.connection)
        && cancel_pending(&mut tx, call, user, id).await?
    {
        tx.commit().await?;
        return Ok(());
    }
    let affected=sqlx::query("UPDATE call_participants p SET left_at=CASE WHEN $4 AND $2::uuid IS NOT NULL THEN last_ping ELSE clock_timestamp() END
        WHERE call_id=$1 AND left_at IS NULL AND ($2::uuid IS NULL OR user_id=$2)
        AND ($2 IS NULL OR connection_id IS NOT DISTINCT FROM $3)
        AND (NOT $4 OR CASE WHEN $2 IS NOT NULL THEN last_ping < NOW()-interval '90 seconds'
         ELSE (SELECT count(*) FROM call_participants WHERE call_id=$1 AND left_at IS NULL)<=1
          AND NOT EXISTS (SELECT FROM call_participants WHERE call_id=$1
            AND (coalesce(left_at,joined_at)>NOW()-interval '30 minutes' OR pending_until>clock_timestamp())) END)")
        .bind(call).bind(user).bind(q.connection).bind(expired).execute(&mut *tx).await?;
    if affected.rows_affected() == 0 && user.is_some() {
        return Ok(());
    }
    close_intervals(&mut tx, call).await?;
    // The old device may leave after media handover but before the new device confirms.
    let pending = sqlx::query("UPDATE call_participants SET left_at=NULL, connection_id=pending_connection_id,
            last_ping=pending_until-interval '90 seconds', pending_connection_id=NULL,pending_until=NULL
        WHERE call_id=$1 AND user_id=$2 AND pending_until>clock_timestamp()")
        .bind(call).bind(user).execute(&mut *tx).await?.rows_affected()>0;
    let ended = settle_call(&mut tx, chat, call).await?;
    let message = update_history(&mut tx, call).await?;
    tx.commit().await?;
    let members = chat_member_ids(&state.db, chat).await?;
    let event = serde_json::json!({"call_id":call,"chat_id":chat,"user_id":user});
    super::chat_actions::broadcast_message(state, &members, "message.updated", message).await?;
    if ended {
        state.ws.broadcast_to(&members, "call.ended", event).await;
    } else if user.is_some() && !pending {
        state
            .ws
            .broadcast_to(&members, "call.participant_left", event)
            .await;
    }
    Ok(())
}

async fn cancel_pending(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    call: Uuid,
    user: Uuid,
    id: Uuid,
) -> ApiResult<bool> {
    Ok(sqlx::query(
        "UPDATE call_participants SET pending_connection_id=NULL,pending_until=NULL
        WHERE call_id=$1 AND user_id=$2 AND pending_connection_id=$3",
    )
    .bind(call)
    .bind(user)
    .bind(id)
    .execute(&mut **tx)
    .await?
    .rows_affected()
        > 0)
}

async fn close_intervals(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    call: Uuid,
) -> ApiResult<()> {
    sqlx::query("UPDATE call_connections x SET disconnected_at=greatest(x.connected_at,p.left_at) FROM call_participants p
        WHERE x.call_id=$1 AND p.call_id=x.call_id AND p.user_id=x.user_id AND p.left_at IS NOT NULL AND x.disconnected_at IS NULL")
        .bind(call).execute(&mut **tx).await?;
    Ok(())
}

async fn settle_call(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    chat: Uuid,
    call: Uuid,
) -> ApiResult<bool> {
    let ended=sqlx::query("UPDATE calls SET active=false,ended_at=coalesce((SELECT max(left_at) FROM call_participants WHERE call_id=$1),clock_timestamp())
        WHERE id=$1 AND active AND NOT EXISTS (SELECT FROM call_participants WHERE call_id=$1 AND left_at IS NULL)")
        .bind(call).execute(&mut **tx).await?.rows_affected()>0;
    if ended {
        queue_call(tx, chat, call, "call.ended", None, None).await?;
    }
    Ok(ended)
}

pub(super) struct DetachedCall {
    chat: Uuid,
    call: Uuid,
    ended: bool,
}

pub(super) async fn detach_account(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    user: Uuid,
) -> ApiResult<Vec<DetachedCall>> {
    let active:Vec<(Uuid,Uuid,bool)>=sqlx::query_as(
        "SELECT c.chat_id,c.id,h.kind='direct'
         FROM calls c JOIN chats h ON h.id=c.chat_id
         WHERE c.active AND (c.started_by=$1
           OR EXISTS (SELECT FROM call_participants p WHERE p.call_id=c.id AND p.user_id=$1 AND p.left_at IS NULL)
           OR (h.kind='direct' AND EXISTS (SELECT FROM chat_members m WHERE m.chat_id=h.id AND m.user_id=$1)))
         ORDER BY c.chat_id FOR UPDATE OF h,c")
         .bind(user).fetch_all(&mut **tx).await?;
    let mut detached = Vec::new();
    for (chat, call, direct) in active {
        sqlx::query("UPDATE call_participants SET left_at=statement_timestamp(), pending_until=NULL, pending_connection_id=NULL
            WHERE call_id=$1 AND left_at IS NULL AND ($3 OR user_id=$2)")
            .bind(call).bind(user).bind(direct).execute(&mut **tx).await?;
        close_intervals(tx, call).await?;
        let ended = settle_call(tx, chat, call).await?;
        detached.push(DetachedCall { chat, call, ended });
    }
    Ok(detached)
}

// Rebuild after the foreign keys have been cleared so the message contains no deleted identity.
pub(super) async fn refresh_detached(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    calls: Vec<DetachedCall>,
) -> ApiResult<Vec<(DetachedCall, serde_json::Value)>> {
    let mut updates = Vec::new();
    for item in calls {
        let message = update_history(tx, item.call).await?;
        updates.push((item, message));
    }
    Ok(updates)
}

pub(super) async fn broadcast_detached(
    state: &AppState,
    updates: Vec<(DetachedCall, serde_json::Value)>,
    user: Uuid,
) {
    for (item, message) in updates {
        if let Ok(members) = chat_member_ids(&state.db, item.chat).await {
            let _ =
                super::chat_actions::broadcast_message(state, &members, "message.updated", message)
                    .await;
            let event = if item.ended {
                "call.ended"
            } else {
                "call.participant_left"
            };
            state
                .ws
                .broadcast_to(
                    &members,
                    event,
                    serde_json::json!({"chat_id":item.chat,"call_id":item.call,"user_id":user}),
                )
                .await;
        }
    }
}

pub async fn finalize_idle_solo_calls(state: &AppState) {
    let stale:Vec<(Uuid,Uuid,Uuid,Uuid)>=sqlx::query_as("SELECT c.chat_id,c.id,p.user_id,p.connection_id FROM calls c JOIN call_participants p ON p.call_id=c.id
        WHERE c.active AND p.left_at IS NULL AND p.connection_id IS NOT NULL AND p.last_ping<NOW()-interval '90 seconds'")
        .fetch_all(&state.db).await.unwrap_or_default();
    for (chat, call, user, connection) in stale {
        let _ = depart(
            state,
            chat,
            Some(user),
            Connection {
                connection: Some(connection),
                call: Some(call),
            },
            true,
        )
        .await;
    }
    let idle:Vec<(Uuid,Uuid)>=sqlx::query_as("SELECT c.chat_id,c.id FROM calls c LEFT JOIN call_participants p ON p.call_id=c.id
        WHERE c.active GROUP BY c.id HAVING count(p.user_id) FILTER (WHERE left_at IS NULL)<=1
        AND coalesce(max(coalesce(p.left_at,p.joined_at)),c.started_at)<=NOW()-interval '30 minutes'")
        .fetch_all(&state.db).await.unwrap_or_default();
    for (chat, call) in idle {
        let _ = depart(
            state,
            chat,
            None,
            Connection {
                call: Some(call),
                connection: None,
            },
            true,
        )
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL database in DATABASE_URL"]
    async fn history_excludes_solo_and_reconnect_gaps() {
        let pool = sqlx::PgPool::connect(&std::env::var("DATABASE_URL").unwrap())
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let mut tx = pool.begin().await.unwrap();
        let chat = Uuid::now_v7();
        let call = Uuid::now_v7();
        let a = Uuid::now_v7();
        let b = Uuid::now_v7();
        for user in [a, b] {
            sqlx::query("INSERT INTO users(id,username,display_name,password_hash,totp_secret,gender) VALUES ($1,$2,'test','','','other')").bind(user).bind(user.to_string()).execute(&mut *tx).await.unwrap();
        }
        sqlx::query("INSERT INTO chats(id,kind,governance_mode) VALUES ($1,'direct','direct')")
            .bind(chat)
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query("INSERT INTO calls(id,chat_id,room_name,e2ee_key_b64,started_by,active,started_at,ended_at) VALUES ($1,$2,$3,'',$4,false,to_timestamp(0),to_timestamp(80))")
         .bind(call).bind(chat).bind(call.to_string()).bind(a).execute(&mut *tx).await.unwrap();
        for (u, start, end) in [(a, 2., 70.), (b, 10., 35.), (b, 45., 80.)] {
            sqlx::query("INSERT INTO call_connections(id,call_id,user_id,connected_at,disconnected_at) VALUES ($1,$2,$3,to_timestamp($4),to_timestamp($5))")
                .bind(Uuid::now_v7()).bind(call).bind(u).bind(start).bind(end).execute(&mut *tx).await.unwrap();
            let result = update_history(&mut tx, call).await.unwrap();
            assert_eq!(result["id"], call.to_string());
            let data = &result["call_history"];
            assert_eq!(data["wait_seconds"], if u == a { 80 } else { 10 });
            assert_eq!(
                data["talk_seconds"],
                if u == a {
                    0
                } else if start == 10. {
                    25
                } else {
                    50
                }
            );
        }
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM messages WHERE chat_id=$1")
            .bind(chat)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        assert_eq!(count, 1);
        sqlx::query("DELETE FROM users WHERE id=$1")
            .bind(b)
            .execute(&mut *tx)
            .await
            .unwrap();
        let data = update_history(&mut tx, call).await.unwrap();
        assert_eq!(data["call_history"]["talk_seconds"], 50);
        assert_eq!(data["call_history"]["answered"], true);
        tx.rollback().await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL database in DATABASE_URL"]
    async fn handover_preserves_the_original_device_until_confirmed() -> ApiResult<()> {
        let pool = sqlx::PgPool::connect(&std::env::var("DATABASE_URL").unwrap()).await?;
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let mut tx = pool.begin().await?;
        let chat = Uuid::now_v7();
        let call = Uuid::now_v7();
        let a = Uuid::now_v7();
        let b = Uuid::now_v7();
        sqlx::query("INSERT INTO chats(id,kind,governance_mode) VALUES ($1,'direct','direct')")
            .bind(chat)
            .execute(&mut *tx)
            .await?;
        for user in [a, b] {
            sqlx::query(
                "INSERT INTO users(id,username,display_name,password_hash,totp_secret,gender)
                VALUES ($1,$2,'test','','','other')",
            )
            .bind(user)
            .bind(user.to_string())
            .execute(&mut *tx)
            .await?;
            sqlx::query("INSERT INTO chat_members(chat_id,user_id) VALUES ($1,$2)")
                .bind(chat)
                .bind(user)
                .execute(&mut *tx)
                .await?;
        }
        sqlx::query(
            "INSERT INTO calls(id,chat_id,room_name,e2ee_key_b64,started_by,started_at)
            VALUES ($1,$2,$3,'',$4,clock_timestamp()-interval '10 seconds')",
        )
        .bind(call)
        .bind(chat)
        .bind(call.to_string())
        .bind(a)
        .execute(&mut *tx)
        .await?;
        let first = Uuid::now_v7();
        let second = Uuid::now_v7();
        let request = |id| Connection {
            call: Some(call),
            connection: Some(id),
        };
        for (user, id) in [(a, first), (b, Uuid::now_v7())] {
            assert!(invite_connection(&mut tx, call, user, Some(id)).await?);
            assert_eq!(
                confirm_connection(&mut tx, chat, user, request(id)).await?,
                (call, true)
            );
        }
        sqlx::query(
            "UPDATE call_connections SET connected_at=clock_timestamp()-interval '5 seconds'
            WHERE call_id=$1",
        )
        .bind(call)
        .execute(&mut *tx)
        .await?;
        assert!(!invite_connection(&mut tx, call, a, Some(second)).await?);
        assert_eq!(
            confirm_connection(&mut tx, chat, a, request(first)).await?,
            (call, false)
        );
        assert!(cancel_pending(&mut tx, call, a, second).await?);
        assert!(
            confirm_connection(&mut tx, chat, a, request(second))
                .await
                .is_err()
        );
        assert_eq!(
            confirm_connection(&mut tx, chat, a, request(first)).await?,
            (call, false)
        );
        assert!(!invite_connection(&mut tx, call, a, Some(second)).await?);
        assert_eq!(
            confirm_connection(&mut tx, chat, a, request(second)).await?,
            (call, true)
        );
        assert!(
            confirm_connection(&mut tx, chat, a, request(first))
                .await
                .is_err()
        );
        assert_eq!(
            confirm_connection(&mut tx, chat, a, request(second)).await?,
            (call, false)
        );
        let continuous: bool = sqlx::query_scalar(
            "SELECT a.disconnected_at=b.connected_at
            FROM call_connections a, call_connections b WHERE a.id=$1 AND b.id=$2",
        )
        .bind(first)
        .bind(second)
        .fetch_one(&mut *tx)
        .await?;
        assert!(continuous);
        let calls = detach_account(&mut tx, a).await?;
        sqlx::query("DELETE FROM users WHERE id=$1")
            .bind(a)
            .execute(&mut *tx)
            .await?;
        let updates = refresh_detached(&mut tx, calls).await?;
        let data = &updates[0].1["call_history"];
        assert_eq!(data["active"], false);
        assert_eq!(data["answered"], true);
        assert!(data["talk_seconds"].as_i64().unwrap() >= 5);
        assert!(data["initiator"].is_null());
        tx.rollback().await?;
        Ok(())
    }
}
