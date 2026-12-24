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

async fn start_or_join_call(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
    Path(chat_id): Path<Uuid>,
    Query(query): Query<Connection>,
) -> ApiResult<Json<serde_json::Value>> {
    require_membership(&state.db, chat_id, auth.id).await?;

    let (display_name,): (String,) = sqlx::query_as("SELECT display_name FROM users WHERE id = $1")
        .bind(auth.id)
        .fetch_one(&state.db)
        .await?;

    let mut tx = state.db.begin().await?;
    lock_chat(&mut tx, chat_id).await?;
    let existing: Option<CallRow> = sqlx::query_as(
        "SELECT id, room_name, e2ee_key_b64, started_by, started_at
         FROM calls WHERE chat_id = $1 AND active = TRUE LIMIT 1 FOR UPDATE",
    )
    .bind(chat_id)
    .fetch_optional(&mut *tx)
    .await?;

    if query.call.is_some() && existing.as_ref().map(|c| c.id) != query.call {
        return Err(ApiError::call_error("Call is no longer active"));
    }
    let (call, newly_started) = match existing {
        Some(c) => (c, false),
        None => {
            let call_id = Uuid::now_v7();
            let room_name = format!("seika-call-{call_id}");
            let mut key = [0u8; 32];
            OsRng.fill_bytes(&mut key);
            let e2ee_key_b64 = STANDARD.encode(key);

            sqlx::query(
                "INSERT INTO calls (id, chat_id, room_name, e2ee_key_b64, started_by, active)
                 VALUES ($1, $2, $3, $4, $5, TRUE)",
            )
            .bind(call_id)
            .bind(chat_id)
            .bind(&room_name)
            .bind(&e2ee_key_b64)
            .bind(auth.id)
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

    if let Some(expected) = query.call
        && (newly_started || expected != call.id)
    {
        return Err(ApiError::call_error("Call already ended"));
    }
    sqlx::query("UPDATE call_connections SET disconnected_at=clock_timestamp() WHERE call_id=$1 AND user_id=$2 AND disconnected_at IS NULL").bind(call.id).bind(auth.id).execute(&mut *tx).await?;
    sqlx::query(
        "INSERT INTO call_participants (call_id, user_id, joined_at, left_at,connection_id,last_ping)
         VALUES ($1, $2, NOW(), NULL,$3,NOW())
         ON CONFLICT (call_id, user_id) DO UPDATE SET joined_at = NOW(), left_at = NULL,connection_id=$3,last_ping=NOW()",
    )
    .bind(call.id)
    .bind(auth.id).bind(query.connection)
    .execute(&mut *tx)
    .await?;

    let lk_token = mint_livekit_token(
        &state.config.livekit_api_key,
        &state.config.livekit_api_secret,
        &call.room_name,
        &auth.id.to_string(),
        &display_name,
    )?;

    if query.connection.is_none() {
        sqlx::query("INSERT INTO call_connections(id,call_id,user_id) VALUES ($1,$2,$3)")
            .bind(Uuid::now_v7())
            .bind(call.id)
            .bind(auth.id)
            .execute(&mut *tx)
            .await?;
    }
    if newly_started {
        sqlx::query("UPDATE chats SET updated_at=NOW() WHERE id=$1")
            .bind(chat_id)
            .execute(&mut *tx)
            .await?;
    }
    let message = update_history(&mut tx, call.id).await?;
    tx.commit().await?;
    let members = chat_member_ids(&state.db, chat_id).await?;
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

        let push = state.push.clone();
        let db = state.db.clone();
        let caller = display_name.clone();
        tokio::spawn(async move {
            push.notify_users(
                &db,
                &others,
                "call.ringing",
                chat_id,
                call.id,
                Some(("Incoming Seika Call", &format!("{caller} started a call"))),
            )
            .await;
        });
    } else {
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
    let call:Uuid=sqlx::query_scalar("UPDATE call_participants p SET last_ping=clock_timestamp() FROM calls c
        WHERE c.id=p.call_id AND c.active AND c.chat_id=$1 AND p.user_id=$2 AND p.connection_id=$3 AND p.left_at IS NULL RETURNING c.id")
        .bind(chat).bind(auth.id).bind(q.connection).fetch_optional(&mut *tx).await?.ok_or_else(||ApiError::call_error("Connection no longer active"))?;
    let joined=sqlx::query("INSERT INTO call_connections(id,call_id,user_id) VALUES ($1,$2,$3) ON CONFLICT(id) DO NOTHING")
        .bind(q.connection).bind(call).bind(auth.id).execute(&mut *tx).await?;
    let message = if joined.rows_affected() > 0 {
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
        let (push, db) = (state.push.clone(), state.db.clone());
        tokio::spawn(async move {
            push.notify_users(&db, &[user], "call.answered", chat, call, None)
                .await;
        });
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
    tx.commit().await?;
    if super::chat_actions::ring_targets(&state.db, chat, &[target])
        .await?
        .is_empty()
    {
        return Ok(Json(serde_json::json!({"ok":true})));
    }
    state.ws.broadcast_to(&[target],"call.ringing",serde_json::json!({"call_id":q.call,"chat_id":chat,"started_by":auth.id,"caller_name":name,"repeat":true})).await;
    tokio::spawn(async move {
        state
            .push
            .notify_users(
                &state.db,
                &[target],
                "call.ringing",
                chat,
                q.call.unwrap_or_default(),
                Some(("Incoming Seika Call", &format!("{name} is calling"))),
            )
            .await;
    });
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
    let affected=sqlx::query("UPDATE call_participants p SET left_at=CASE WHEN $4 AND $2::uuid IS NOT NULL THEN last_ping ELSE clock_timestamp() END
        WHERE call_id=$1 AND left_at IS NULL AND ($2::uuid IS NULL OR user_id=$2) AND ($3::uuid IS NULL OR connection_id=$3)
        AND (NOT $4 OR CASE WHEN $2 IS NOT NULL THEN last_ping < NOW()-interval '90 seconds'
         ELSE (SELECT count(*) FROM call_participants WHERE call_id=$1 AND left_at IS NULL)<=1
          AND NOT EXISTS (SELECT FROM call_participants WHERE call_id=$1 AND coalesce(left_at,joined_at)>NOW()-interval '30 minutes') END)")
        .bind(call).bind(user).bind(q.connection).bind(expired).execute(&mut *tx).await?;
    if affected.rows_affected() == 0 && user.is_some() {
        return Ok(());
    }
    sqlx::query("UPDATE call_connections x SET disconnected_at=greatest(x.connected_at,p.left_at) FROM call_participants p
        WHERE x.call_id=$1 AND p.call_id=x.call_id AND p.user_id=x.user_id AND p.left_at IS NOT NULL AND x.disconnected_at IS NULL")
        .bind(call).execute(&mut *tx).await?;
    let ended=sqlx::query("UPDATE calls SET active=false,ended_at=coalesce((SELECT max(left_at) FROM call_participants WHERE call_id=$1),NOW())
        WHERE id=$1 AND NOT EXISTS (SELECT FROM call_participants WHERE call_id=$1 AND left_at IS NULL)")
        .bind(call).execute(&mut *tx).await?.rows_affected()>0;
    let message = update_history(&mut tx, call).await?;
    tx.commit().await?;
    let members = chat_member_ids(&state.db, chat).await?;
    let event = serde_json::json!({"call_id":call,"chat_id":chat,"user_id":user});
    super::chat_actions::broadcast_message(&state, &members, "message.updated", message).await?;
    if ended {
        state.ws.broadcast_to(&members, "call.ended", event).await;
        let (push, db) = (state.push.clone(), state.db.clone());
        tokio::spawn(async move {
            push.notify_users(&db, &members, "call.ended", chat, call, None)
                .await;
        });
    } else if user.is_some() {
        state
            .ws
            .broadcast_to(&members, "call.participant_left", event)
            .await;
    }
    Ok(())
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
        tx.rollback().await.unwrap();
    }
}
