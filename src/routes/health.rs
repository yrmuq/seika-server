use axum::extract::ws::{Message, WebSocket};
use axum::extract::{Query, State, WebSocketUpgrade};
use axum::response::IntoResponse;
use axum::routing::{get, put};
use axum::{Json, Router};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::auth::decode_jwt;
use crate::errors::{ApiError, ApiResult};
use crate::livekit::default_screen_presets;
use crate::state::{AppState, AuthenticatedUser};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/v1/health", get(health))
        .route("/api/v1/ready", get(ready))
        .route("/api/v1/meta", get(meta))
        .route("/api/v1/ws", get(ws_handler))
        .route(
            "/api/v1/push/device",
            put(register_push_device).delete(remove_push_device),
        )
}

#[derive(Serialize)]
struct HealthResponse {
    status: &'static str,
    version: &'static str,
}

async fn health() -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok",
        version: env!("CARGO_PKG_VERSION"),
    })
}

async fn ready(State(state): State<AppState>) -> axum::http::StatusCode {
    use axum::http::StatusCode;
    match tokio::time::timeout(
        std::time::Duration::from_secs(2),
        sqlx::query("SELECT 1").execute(&state.db),
    )
    .await
    {
        Ok(Ok(_)) => StatusCode::OK,
        _ => StatusCode::SERVICE_UNAVAILABLE,
    }
}

async fn meta(State(state): State<AppState>) -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "protocol_version": 1,
        "version": env!("CARGO_PKG_VERSION"),
        "registration_mode": state.config.registration_mode,
        "max_file_size_mb": state.config.max_file_size_mb,
        "file_ttl_days": state.config.file_ttl_days,
        "push_modes": state.push.modes(),
        "firebase":state.push.public_config(),
        "livekit_url": state.config.livekit_public_url,
        "screen_presets": default_screen_presets(),
        "vote_min_membership_hours": state.config.vote_min_membership_hours,
        "vote_duration_hours": state.config.vote_duration_hours,
        "owner_transfer_active_days": state.config.owner_transfer_active_days,
    }))
}

#[derive(Deserialize)]
struct WsQuery {
    token: String,
}

async fn ws_handler(
    ws: WebSocketUpgrade,
    Query(query): Query<WsQuery>,
    State(state): State<AppState>,
) -> ApiResult<impl IntoResponse> {
    let claims = decode_jwt(&state.config.jwt_secret, &query.token)?;
    if claims.kind != "access" || !claims.totp_verified {
        return Err(ApiError::invalid_token(
            "WebSocket requires verified access token",
        ));
    }
    let user_id = Uuid::parse_str(&claims.sub)
        .map_err(|_| ApiError::invalid_token("Malformed user subject"))?;
    crate::state::check_session(&state, user_id, claims.sid).await?;
    Ok(ws.on_upgrade(move |socket| handle_socket(socket, state, user_id, claims)))
}

async fn handle_socket(
    socket: WebSocket,
    state: AppState,
    user_id: Uuid,
    claims: crate::auth::Claims,
) {
    let was_online = state.ws.is_online(user_id);
    let (conn_id, mut rx) = state.ws.register(user_id);
    if !was_online {
        let _ = super::users::notify_presence(&state.db, &state.ws, &[user_id], true).await;
    }
    let (mut sender, mut receiver) = socket.split();

    use tokio::time::{Duration, interval, timeout};
    let mut recheck = interval(Duration::from_secs(15));
    let expire = tokio::time::sleep(Duration::from_secs(
        (claims.exp as u64).saturating_sub(chrono::Utc::now().timestamp() as u64),
    ));
    tokio::pin!(expire);
    loop {
        let frame = tokio::select! {
            biased;
            _=&mut expire=>break,
            _=recheck.tick()=>{
                if crate::state::check_session(&state,user_id,claims.sid).await.is_err(){break}
                continue
            }
            msg=rx.recv()=>match msg{
                Some(text) if !rx.is_closed()=>Message::Text(text.into()),
                _=>break,
            },
            incoming=receiver.next()=>match incoming{
                Some(Ok(Message::Ping(data)))=>Message::Pong(data),
                Some(Ok(Message::Close(_)))|Some(Err(_))|None=>break,
                _=>continue,
            }
        };
        if !matches!(
            timeout(Duration::from_secs(10), sender.send(frame)).await,
            Ok(Ok(()))
        ) {
            break;
        }
    }
    state.ws.unregister(user_id, conn_id);
    if !state.ws.is_online(user_id) {
        let _ = sqlx::query("UPDATE users SET last_seen_at=NOW() WHERE id=$1")
            .bind(user_id)
            .execute(&state.db)
            .await;
        let _ = super::users::notify_presence(&state.db, &state.ws, &[user_id], true).await;
    }
}

#[derive(Deserialize)]
struct PushDeviceRequest {
    installation_id: Option<Uuid>,
    transport: String,
    endpoint: String,
    #[serde(default)]
    device_label: String,
}

async fn register_push_device(
    State(state): State<AppState>,
    AuthenticatedUser(user): AuthenticatedUser,
    Json(req): Json<PushDeviceRequest>,
) -> ApiResult<Json<serde_json::Value>> {
    let transport = req.transport.trim().to_ascii_lowercase();
    let endpoint = req.endpoint.trim();
    if endpoint.is_empty() || endpoint.len() > 2048 || !state.push.accepts(&transport, endpoint) {
        return Err(ApiError::validation("Invalid or disabled push destination"));
    }
    let mut tx = state.db.begin().await?;
    if let Some(id) = req.installation_id {
        sqlx::query("DELETE FROM push_devices WHERE user_id=$1 AND installation_id=$2")
            .bind(user.id)
            .bind(id)
            .execute(&mut *tx)
            .await?;
    }
    if transport != "websocket" {
        sqlx::query("INSERT INTO push_devices (id,user_id,transport,endpoint,device_label,updated_at,installation_id)
            VALUES($1,$2,$3,$4,$5,NOW(),$6) ON CONFLICT(user_id,transport,endpoint)
            DO UPDATE SET device_label=EXCLUDED.device_label,installation_id=EXCLUDED.installation_id,updated_at=NOW()")
            .bind(Uuid::now_v7()).bind(user.id).bind(transport).bind(endpoint).bind(req.device_label.trim()).bind(req.installation_id)
            .execute(&mut *tx).await?;
    }
    tx.commit().await?;
    Ok(Json(serde_json::json!({"status":"registered"})))
}

#[derive(Deserialize)]
struct Unregister {
    installation_id: Uuid,
}
async fn remove_push_device(
    State(state): State<AppState>,
    AuthenticatedUser(user): AuthenticatedUser,
    Query(q): Query<Unregister>,
) -> ApiResult<Json<serde_json::Value>> {
    sqlx::query("DELETE FROM push_devices WHERE user_id=$1 AND installation_id=$2")
        .bind(user.id)
        .bind(q.installation_id)
        .execute(&state.db)
        .await?;
    Ok(Json(serde_json::json!({"status":"removed"})))
}
