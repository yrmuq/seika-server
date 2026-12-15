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
        .route("/api/v1/meta", get(meta))
        .route("/api/v1/ws", get(ws_handler))
        .route("/api/v1/push/device", put(register_push_device))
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

async fn meta(State(state): State<AppState>) -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "protocol_version": 1,
        "version": env!("CARGO_PKG_VERSION"),
        "registration_mode": state.config.registration_mode,
        "max_file_size_mb": state.config.max_file_size_mb,
        "file_ttl_days": state.config.file_ttl_days,
        "push_modes": state.config.enabled_push_modes(),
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
        return Err(ApiError::invalid_token("WebSocket requires verified access token"));
    }
    let user_id = Uuid::parse_str(&claims.sub)
        .map_err(|_| ApiError::invalid_token("Malformed user subject"))?;
    Ok(ws.on_upgrade(move |socket| handle_socket(socket, state, user_id)))
}

async fn handle_socket(socket: WebSocket, state: AppState, user_id: Uuid) {
    let (conn_id, mut rx) = state.ws.register(user_id);
    let (mut sender, mut receiver) = socket.split();

    let send_task = tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            if sender.send(Message::Text(msg.into())).await.is_err() {
                break;
            }
        }
    });

    while let Some(Ok(frame)) = receiver.next().await {
        match frame {
            Message::Close(_) => break,
            Message::Ping(_) => {}
            _ => {
                let _ = sqlx::query("UPDATE users SET last_seen_at = NOW() WHERE id = $1")
                    .bind(user_id)
                    .execute(&state.db)
                    .await;
            }
        }
    }

    send_task.abort();
    state.ws.unregister(user_id, conn_id);
}

#[derive(Deserialize)]
struct PushDeviceRequest {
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
    if !matches!(transport.as_str(), "websocket" | "ntfy" | "firebase") {
        return Err(ApiError::validation(
            "transport must be one of: websocket, ntfy, firebase",
        ));
    }
    let endpoint = req.endpoint.trim();
    if endpoint.is_empty() || endpoint.len() > 512 {
        return Err(ApiError::validation("endpoint must be 1..512 characters"));
    }

    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO push_devices (id, user_id, transport, endpoint, device_label, updated_at)
         VALUES ($1, $2, $3, $4, $5, NOW())
         ON CONFLICT (user_id, transport, endpoint)
         DO UPDATE SET device_label = EXCLUDED.device_label, updated_at = NOW()",
    )
    .bind(id)
    .bind(user.id)
    .bind(&transport)
    .bind(endpoint)
    .bind(req.device_label.trim())
    .execute(&state.db)
    .await?;

    Ok(Json(serde_json::json!({ "status": "registered", "transport": transport })))
}
