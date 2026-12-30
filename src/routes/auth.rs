use axum::extract::State;
use axum::routing::post;
use axum::{Json, Router};
use chrono::{Duration, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::auth::{
    build_totp_uri, decode_jwt, generate_random_token, generate_totp_secret, hash_password,
    mint_jwt, render_totp_qr_svg, sha256_hex, verify_password, verify_totp_code,
};
use crate::config::RegistrationMode;
use crate::db::record_audit;
use crate::errors::{ApiError, ApiResult};
use crate::state::AppState;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/v1/auth/register", post(register))
        .route("/api/v1/auth/login", post(login))
        .route("/api/v1/auth/totp/verify", post(verify_totp))
        .route("/api/v1/auth/refresh", post(refresh))
        .route("/api/v1/auth/logout", post(logout))
}

pub fn admin_auth_routes() -> Router<AppState> {
    Router::new()
        .route("/admin/api/v1/auth/login", post(login))
        .route("/admin/api/v1/auth/totp/verify", post(verify_totp))
        .route("/admin/api/v1/auth/refresh", post(refresh))
}

#[derive(Deserialize)]
struct RegisterRequest {
    username: String,
    #[serde(default)]
    display_name: Option<String>,
    gender: Option<String>,
    password: String,
    #[serde(default)]
    invite_code: Option<String>,
}

#[derive(Serialize)]
struct AuthChallengeResponse {
    status: &'static str,
    challenge_token: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    totp_secret: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    totp_uri: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    totp_qr_svg: Option<String>,
}

async fn register(
    State(state): State<AppState>,
    Json(req): Json<RegisterRequest>,
) -> ApiResult<Json<AuthChallengeResponse>> {
    state.guard.check_rate("register:global")?;

    match state.config.registration_mode {
        RegistrationMode::Disabled => return Err(ApiError::registration_disabled()),
        RegistrationMode::Invite | RegistrationMode::Open => {}
    }

    let username = validate_username(&req.username)?;
    validate_password(&req.password)?;
    let gender = crate::routes::users::validate_gender(req.gender.as_deref())?;
    let display_name = req
        .display_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&username)
        .to_string();

    let mut tx = state.db.begin().await?;

    let invite_id: Option<Uuid> = if state.config.registration_mode == RegistrationMode::Invite {
        let code = req
            .invite_code
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ApiError::invite_required("One-time invite code is required"))?;
        let hash = sha256_hex(code);
        let row: Option<(Uuid,)> = sqlx::query_as(
            "SELECT id FROM invites
             WHERE code_hash = $1 AND used_at IS NULL
               AND (expires_at IS NULL OR expires_at > NOW())
             FOR UPDATE",
        )
        .bind(&hash)
        .fetch_optional(&mut *tx)
        .await?;
        Some(
            row.ok_or_else(|| {
                ApiError::invite_required("Invite code is invalid, used, or expired")
            })?
            .0,
        )
    } else {
        None
    };

    let existing: Option<(Uuid,)> =
        sqlx::query_as("SELECT id FROM users WHERE LOWER(username) = LOWER($1)")
            .bind(&username)
            .fetch_optional(&mut *tx)
            .await?;
    if existing.is_some() {
        return Err(ApiError::username_taken());
    }

    let user_id = Uuid::now_v7();
    let password_hash = hash_password(&req.password)?;
    let totp_secret = generate_totp_secret();

    sqlx::query(
        "INSERT INTO users (id, username, display_name, password_hash, is_root, totp_secret, totp_verified, gender)
         VALUES ($1, $2, $3, $4, FALSE, $5, FALSE, $6)",
    )
    .bind(user_id)
    .bind(&username)
    .bind(&display_name)
    .bind(&password_hash)
    .bind(&totp_secret)
    .bind(gender)
    .execute(&mut *tx)
    .await?;

    if let Some(inv_id) = invite_id {
        sqlx::query("UPDATE invites SET used_by = $1, used_at = NOW() WHERE id = $2")
            .bind(user_id)
            .bind(inv_id)
            .execute(&mut *tx)
            .await?;
    }

    let sid = begin_challenge(&mut tx, user_id).await?;
    tx.commit().await?;

    record_audit(
        &state.db,
        Some(user_id),
        "user.register",
        "user",
        &user_id.to_string(),
        serde_json::json!({ "username": username }),
    )
    .await;

    let challenge_token = mint_jwt(
        &state.config.jwt_secret,
        user_id,
        sid,
        false,
        false,
        "challenge",
        600,
    )?;
    let totp_uri = build_totp_uri(&totp_secret, &username, &state.config.domain);
    let totp_qr_svg = render_totp_qr_svg(&totp_uri);

    Ok(Json(AuthChallengeResponse {
        status: "totp_setup_required",
        challenge_token,
        totp_secret: Some(totp_secret),
        totp_uri: Some(totp_uri),
        totp_qr_svg,
    }))
}

#[derive(Deserialize)]
struct LoginRequest {
    username: String,
    password: String,
}

#[derive(sqlx::FromRow)]
struct LoginUserRow {
    id: Uuid,
    username: String,
    password_hash: String,
    is_root: bool,
    is_disabled: bool,
    totp_secret: String,
    totp_verified: bool,
}

async fn begin_challenge(tx: &mut sqlx::PgConnection, user: Uuid) -> ApiResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO refresh_sessions(id,user_id,token_hash,expires_at)
        VALUES($1,$2,'challenge:'||$1::uuid::text,NOW()+interval '10 minutes')",
    )
    .bind(id)
    .bind(user)
    .execute(tx)
    .await?;
    Ok(id)
}

async fn login(
    State(state): State<AppState>,
    Json(req): Json<LoginRequest>,
) -> ApiResult<Json<AuthChallengeResponse>> {
    if req.username.len() > 128 {
        return Err(ApiError::bad_credentials("Invalid username or password"));
    }
    let key = format!("login:{}", req.username.trim().to_ascii_lowercase());
    state.guard.check_rate(&key)?;
    state.guard.check_not_locked(&key)?;

    let user: Option<LoginUserRow> = sqlx::query_as(
        "SELECT id, username, password_hash, is_root, is_disabled, totp_secret, totp_verified
         FROM users WHERE LOWER(username) = LOWER($1)",
    )
    .bind(req.username.trim())
    .fetch_optional(&state.db)
    .await?;

    let Some(user) = user else {
        state.guard.record_failure(&key);
        return Err(ApiError::bad_credentials("Invalid username or password"));
    };

    if user.is_disabled {
        return Err(ApiError::account_locked("Account is disabled"));
    }

    if !verify_password(&req.password, &user.password_hash) {
        state.guard.record_failure(&key);
        return Err(ApiError::bad_credentials("Invalid username or password"));
    }

    state.guard.clear_failures(&key);
    let mut tx = state.db.begin().await?;
    sqlx::query("SELECT id FROM users WHERE id=$1 AND password_hash=$2 AND NOT is_disabled AND totp_secret=$3 FOR SHARE")
        .bind(user.id).bind(&user.password_hash).bind(&user.totp_secret).fetch_optional(&mut *tx).await?
        .ok_or_else(||ApiError::invalid_token("Account changed during login"))?;
    let sid = begin_challenge(&mut tx, user.id).await?;
    tx.commit().await?;
    let challenge_token = mint_jwt(
        &state.config.jwt_secret,
        user.id,
        sid,
        user.is_root,
        false,
        "challenge",
        600,
    )?;

    if !user.totp_verified {
        let uri = build_totp_uri(&user.totp_secret, &user.username, &state.config.domain);
        let qr_svg = render_totp_qr_svg(&uri);
        Ok(Json(AuthChallengeResponse {
            status: "totp_setup_required",
            challenge_token,
            totp_secret: Some(user.totp_secret),
            totp_uri: Some(uri),
            totp_qr_svg: qr_svg,
        }))
    } else {
        Ok(Json(AuthChallengeResponse {
            status: "totp_required",
            challenge_token,
            totp_secret: None,
            totp_uri: None,
            totp_qr_svg: None,
        }))
    }
}

#[derive(Deserialize)]
struct TotpVerifyRequest {
    challenge_token: String,
    code: String,
}

#[derive(Serialize)]
struct AuthTokenResponse {
    access_token: String,
    refresh_token: String,
    expires_in: i64,
    user: serde_json::Value,
}

#[derive(sqlx::FromRow)]
struct TotpUserRow {
    id: Uuid,
    username: String,
    display_name: String,
    gender: String,
    avatar_key: Option<String>,
    is_root: bool,
    is_disabled: bool,
    totp_secret: String,
    totp_verified: bool,
}

async fn verify_totp(
    State(state): State<AppState>,
    Json(req): Json<TotpVerifyRequest>,
) -> ApiResult<Json<AuthTokenResponse>> {
    let claims = decode_jwt(&state.config.jwt_secret, &req.challenge_token)?;
    if claims.kind != "challenge" {
        return Err(ApiError::invalid_token("Expected TOTP challenge token"));
    }
    let user_id = Uuid::parse_str(&claims.sub)
        .map_err(|_| ApiError::invalid_token("Malformed challenge subject"))?;

    let lock_key = format!("totp:{user_id}");
    state.guard.check_not_locked(&lock_key)?;

    let mut tx = state.db.begin().await?;
    let user: TotpUserRow = sqlx::query_as(
        "SELECT id, username, display_name, gender, avatar_key, is_root, is_disabled, totp_secret, totp_verified
         FROM users WHERE id = $1 FOR UPDATE",
    )
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| ApiError::invalid_token("Account no longer exists"))?;

    if user.is_disabled {
        return Err(ApiError::account_locked("Account is disabled"));
    }

    if !verify_totp_code(&user.totp_secret, &req.code) {
        state.guard.record_failure(&lock_key);
        return Err(ApiError::invalid_totp());
    }
    state.guard.clear_failures(&lock_key);

    if !user.totp_verified {
        sqlx::query("UPDATE users SET totp_verified = TRUE, last_seen_at = NOW() WHERE id = $1")
            .bind(user.id)
            .execute(&mut *tx)
            .await?;
    } else {
        sqlx::query("UPDATE users SET last_seen_at = NOW() WHERE id = $1")
            .bind(user.id)
            .execute(&mut *tx)
            .await?;
    }

    let access_ttl = 3600;
    let access_token = mint_jwt(
        &state.config.jwt_secret,
        user.id,
        claims.sid,
        user.is_root,
        true,
        "access",
        access_ttl,
    )?;
    let refresh_token = generate_random_token(32);
    let refresh_hash = sha256_hex(&refresh_token);

    sqlx::query(
        "UPDATE refresh_sessions SET token_hash=$3,expires_at=$4
        WHERE id=$1 AND user_id=$2 AND revoked_at IS NULL AND expires_at>clock_timestamp()
        AND token_hash='challenge:'||id::text RETURNING id",
    )
    .bind(claims.sid)
    .bind(user.id)
    .bind(&refresh_hash)
    .bind(Utc::now() + Duration::days(30))
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| ApiError::invalid_token("Challenge expired or used"))?;
    tx.commit().await?;

    Ok(Json(AuthTokenResponse {
        access_token,
        refresh_token,
        expires_in: access_ttl,
        user: serde_json::json!({
            "id": user.id,
            "username": user.username,
            "display_name": user.display_name,
            "gender": user.gender,
            "avatar_url": user.avatar_key.map(|_| format!("/api/v1/users/{}/avatar", user.id)),
            "is_root": user.is_root,
        }),
    }))
}

#[derive(Deserialize)]
struct RefreshRequest {
    refresh_token: String,
}

async fn refresh(
    State(state): State<AppState>,
    Json(req): Json<RefreshRequest>,
) -> ApiResult<Json<AuthTokenResponse>> {
    let hash = sha256_hex(req.refresh_token.trim());
    let mut tx = state.db.begin().await?;

    let row: Option<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT id, user_id FROM refresh_sessions
         WHERE token_hash = $1 AND revoked_at IS NULL AND expires_at > NOW()
         FOR UPDATE",
    )
    .bind(&hash)
    .fetch_optional(&mut *tx)
    .await?;

    let (session_id, user_id) =
        row.ok_or_else(|| ApiError::invalid_token("Refresh token is invalid or expired"))?;

    let user: TotpUserRow = sqlx::query_as(
        "SELECT id, username, display_name, gender, avatar_key, is_root, is_disabled, totp_secret, totp_verified
         FROM users WHERE id = $1",
    )
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| ApiError::invalid_token("Account no longer exists"))?;

    if user.is_disabled {
        return Err(ApiError::account_locked("Account is disabled"));
    }

    if !user.totp_verified {
        return Err(ApiError::totp_required());
    }
    let access_ttl = 3600;
    let access_token = mint_jwt(
        &state.config.jwt_secret,
        user.id,
        session_id,
        user.is_root,
        true,
        "access",
        access_ttl,
    )?;
    let new_refresh = generate_random_token(32);
    let new_hash = sha256_hex(&new_refresh);

    sqlx::query(
        "UPDATE refresh_sessions SET token_hash=$3, expires_at=$4 WHERE id=$1 AND user_id=$2",
    )
    .bind(session_id)
    .bind(user.id)
    .bind(&new_hash)
    .bind(Utc::now() + Duration::days(30))
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;

    Ok(Json(AuthTokenResponse {
        access_token,
        refresh_token: new_refresh,
        expires_in: access_ttl,
        user: serde_json::json!({
            "id": user.id,
            "username": user.username,
            "display_name": user.display_name,
            "gender": user.gender,
            "avatar_url": user.avatar_key.map(|_| format!("/api/v1/users/{}/avatar", user.id)),
            "is_root": user.is_root,
        }),
    }))
}

async fn logout(
    State(state): State<AppState>,
    Json(req): Json<RefreshRequest>,
) -> ApiResult<Json<serde_json::Value>> {
    let hash = sha256_hex(req.refresh_token.trim());
    sqlx::query("UPDATE refresh_sessions SET revoked_at = NOW() WHERE token_hash = $1")
        .bind(&hash)
        .execute(&state.db)
        .await?;
    Ok(Json(serde_json::json!({ "status": "logged_out" })))
}

pub fn validate_username(raw: &str) -> ApiResult<String> {
    let u = raw.trim();
    if u.len() < 3 || u.len() > 32 {
        return Err(ApiError::validation("Username must be 3..32 characters"));
    }
    if !u
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.')
    {
        return Err(ApiError::validation(
            "Username may only contain ASCII letters, digits, '_', '-', '.'",
        ));
    }
    Ok(u.to_string())
}

pub fn validate_password(password: &str) -> ApiResult<()> {
    if password.len() < 10 {
        return Err(ApiError::validation(
            "Password must be at least 10 characters",
        ));
    }
    if password.len() > 256 {
        return Err(ApiError::validation("Password is too long"));
    }
    Ok(())
}

pub(super) async fn revoke_sessions(db: &mut sqlx::PgConnection, user_id: Uuid) -> ApiResult<()> {
    sqlx::query(
        "UPDATE refresh_sessions SET revoked_at=NOW() WHERE user_id=$1 AND revoked_at IS NULL",
    )
    .bind(user_id)
    .execute(&mut *db)
    .await?;
    sqlx::query("DELETE FROM push_devices WHERE user_id=$1")
        .bind(user_id)
        .execute(db)
        .await?;
    Ok(())
}
