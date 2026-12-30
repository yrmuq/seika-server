use std::sync::Arc;

use axum::extract::FromRequestParts;
use axum::http::header::AUTHORIZATION;
use axum::http::request::Parts;
use sqlx::PgPool;
use uuid::Uuid;

use crate::auth::{AuthUser, SecurityGuard, decode_jwt};
use crate::config::Config;
use crate::errors::ApiError;
use crate::push::PushDispatcher;
use crate::storage::Storage;
use crate::ws::WsHub;

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<Config>,
    pub db: PgPool,
    pub storage: Storage,
    pub guard: Arc<SecurityGuard>,
    pub ws: WsHub,
    pub push: PushDispatcher,
}

pub struct AuthenticatedUser(pub AuthUser);
pub struct RootUser(pub AuthUser);

impl FromRequestParts<AppState> for AuthenticatedUser {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let user = extract_bearer_user(parts, state).await?;
        Ok(Self(user))
    }
}

impl FromRequestParts<AppState> for RootUser {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let user = extract_bearer_user(parts, state).await?;
        if !user.is_root {
            return Err(ApiError::root_required());
        }
        Ok(Self(user))
    }
}

async fn extract_bearer_user(parts: &Parts, state: &AppState) -> Result<AuthUser, ApiError> {
    let header = parts
        .headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| ApiError::invalid_token("Missing Authorization header"))?;
    let token = header
        .strip_prefix("Bearer ")
        .ok_or_else(|| ApiError::invalid_token("Expected Bearer token"))?;
    let claims = decode_jwt(&state.config.jwt_secret, token)?;
    if claims.kind != "access" {
        return Err(ApiError::invalid_token("Invalid token type"));
    }
    if !claims.totp_verified {
        return Err(ApiError::totp_required());
    }
    let user_id = Uuid::parse_str(&claims.sub)
        .map_err(|_| ApiError::invalid_token("Malformed user subject"))?;

    let user = check_session(state, user_id, claims.sid).await?;
    let _=sqlx::query("UPDATE users SET last_seen_at=NOW() WHERE id=$1 AND last_seen_at<NOW()-interval '10 seconds'")
        .bind(user_id).execute(&state.db).await;
    Ok(user)
}

pub async fn check_session(
    state: &AppState,
    user_id: Uuid,
    sid: Uuid,
) -> Result<AuthUser, ApiError> {
    let row: Option<(bool, bool, bool)> =
        sqlx::query_as("SELECT is_root, is_disabled, totp_verified FROM users u
            JOIN refresh_sessions s ON s.user_id=u.id AND s.id=$2
            WHERE u.id=$1 AND s.revoked_at IS NULL AND s.expires_at>NOW() AND s.token_hash NOT LIKE 'challenge:%'")
            .bind(user_id).bind(sid)
            .fetch_optional(&state.db)
            .await?;

    let (is_root, is_disabled, totp_verified) =
        row.ok_or_else(|| ApiError::invalid_token("Account or session no longer active"))?;
    if is_disabled {
        return Err(ApiError::account_locked("Account is disabled"));
    }
    if !totp_verified {
        return Err(ApiError::totp_required());
    }

    Ok(AuthUser {
        id: user_id,
        is_root,
    })
}
