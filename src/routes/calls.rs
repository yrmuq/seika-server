use axum::extract::{Path, State};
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
        .route("/api/v1/chats/{id}/call/leave", post(leave_call))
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

async fn start_or_join_call(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
    Path(chat_id): Path<Uuid>,
) -> ApiResult<Json<serde_json::Value>> {
    require_membership(&state.db, chat_id, auth.id).await?;

    let (display_name,): (String,) = sqlx::query_as("SELECT display_name FROM users WHERE id = $1")
        .bind(auth.id)
        .fetch_one(&state.db)
        .await?;

    let existing: Option<CallRow> = sqlx::query_as(
        "SELECT id, room_name, e2ee_key_b64, started_by, started_at
         FROM calls WHERE chat_id = $1 AND active = TRUE LIMIT 1",
    )
    .bind(chat_id)
    .fetch_optional(&state.db)
    .await?;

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
            .execute(&state.db)
            .await?;

            let created: CallRow = sqlx::query_as(
                "SELECT id, room_name, e2ee_key_b64, started_by, started_at
                 FROM calls WHERE id = $1",
            )
            .bind(call_id)
            .fetch_one(&state.db)
            .await?;
            (created, true)
        }
    };

    sqlx::query(
        "INSERT INTO call_participants (call_id, user_id, joined_at, left_at)
         VALUES ($1, $2, NOW(), NULL)
         ON CONFLICT (call_id, user_id) DO UPDATE SET joined_at = NOW(), left_at = NULL",
    )
    .bind(call.id)
    .bind(auth.id)
    .execute(&state.db)
    .await?;

    let lk_token = mint_livekit_token(
        &state.config.livekit_api_key,
        &state.config.livekit_api_secret,
        &call.room_name,
        &auth.id.to_string(),
        &display_name,
    )?;

    let members = chat_member_ids(&state.db, chat_id).await?;
    if newly_started {
        let others: Vec<Uuid> = members
            .iter()
            .copied()
            .filter(|id| *id != auth.id)
            .collect();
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
                "Incoming Seika Call",
                &format!("{caller} started a call"),
                "call.ringing",
                chat_id,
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
        "livekit_url": state.config.livekit_public_url,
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

async fn leave_call(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
    Path(chat_id): Path<Uuid>,
) -> ApiResult<Json<serde_json::Value>> {
    require_membership(&state.db, chat_id, auth.id).await?;
    let call: Option<(Uuid,)> =
        sqlx::query_as("SELECT id FROM calls WHERE chat_id = $1 AND active = TRUE LIMIT 1")
            .bind(chat_id)
            .fetch_optional(&state.db)
            .await?;

    let Some((call_id,)) = call else {
        return Ok(Json(serde_json::json!({ "status": "no_active_call" })));
    };

    sqlx::query("UPDATE call_participants SET left_at = NOW() WHERE call_id = $1 AND user_id = $2")
        .bind(call_id)
        .bind(auth.id)
        .execute(&state.db)
        .await?;

    let (active_count,): (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM call_participants WHERE call_id = $1 AND left_at IS NULL",
    )
    .bind(call_id)
    .fetch_one(&state.db)
    .await?;

    let members = chat_member_ids(&state.db, chat_id).await?;
    if active_count == 0 {
        sqlx::query("UPDATE calls SET active = FALSE, ended_at = NOW() WHERE id = $1")
            .bind(call_id)
            .execute(&state.db)
            .await?;
        state
            .ws
            .broadcast_to(
                &members,
                "call.ended",
                serde_json::json!({ "call_id": call_id, "chat_id": chat_id }),
            )
            .await;
    } else {
        state
            .ws
            .broadcast_to(
                &members,
                "call.participant_left",
                serde_json::json!({
                    "call_id": call_id,
                    "chat_id": chat_id,
                    "user_id": auth.id,
                }),
            )
            .await;
    }

    Ok(Json(serde_json::json!({ "status": "left" })))
}

/// Automatically closes active calls where <= 1 participant has remained alone for 30+ minutes.
pub async fn finalize_idle_solo_calls(state: &AppState) {
    let rows: Result<Vec<(Uuid, Uuid)>, _> = sqlx::query_as(
        "SELECT c.id, c.chat_id
         FROM calls c
         WHERE c.active = TRUE
           AND (SELECT COUNT(*) FROM call_participants cp
                WHERE cp.call_id = c.id AND cp.left_at IS NULL) <= 1
           AND GREATEST(
                 c.started_at,
                 COALESCE((SELECT MAX(cp.joined_at) FROM call_participants cp WHERE cp.call_id = c.id), c.started_at),
                 COALESCE((SELECT MAX(cp.left_at) FROM call_participants cp WHERE cp.call_id = c.id), c.started_at)
               ) <= NOW() - INTERVAL '30 minutes'",
    )
    .fetch_all(&state.db)
    .await;

    let Ok(expired) = rows else {
        return;
    };

    for (call_id, chat_id) in expired {
        let _ = sqlx::query(
            "UPDATE call_participants SET left_at = NOW() WHERE call_id = $1 AND left_at IS NULL",
        )
        .bind(call_id)
        .execute(&state.db)
        .await;

        let _ = sqlx::query("UPDATE calls SET active = FALSE, ended_at = NOW() WHERE id = $1")
            .bind(call_id)
            .execute(&state.db)
            .await;

        if let Ok(members) = chat_member_ids(&state.db, chat_id).await {
            state
                .ws
                .broadcast_to(
                    &members,
                    "call.ended",
                    serde_json::json!({ "call_id": call_id, "chat_id": chat_id, "reason": "solo_timeout" }),
                )
                .await;
        }
    }
}
