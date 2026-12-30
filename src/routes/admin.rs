use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::Response;
use axum::http::header::CONTENT_TYPE;
use axum::routing::{delete, get, patch};
use axum::{Json, Router};
use chrono::{Duration, Utc};
use serde::Deserialize;
use uuid::Uuid;

use crate::auth::{generate_random_token, generate_totp_secret, hash_password, sha256_hex};
use crate::db::record_audit;
use crate::errors::{ApiError, ApiResult};
use crate::i18n::load_safe_catalog_file;
use crate::routes::auth::{validate_password, validate_username};
use crate::state::{AppState, RootUser};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/", get(serve_index))
        .route("/app.js", get(serve_js))
        .route("/style.css", get(serve_css))
        .route("/inter.ttf", get(serve_font))
        .route("/seika.png", get(serve_logo))
        .route("/admin/languages/{file}", get(serve_language))
        .route("/admin/api/v1/overview", get(overview))
        .route("/admin/api/v1/users", get(list_users).post(create_user))
        .route(
            "/admin/api/v1/users/{id}",
            patch(update_user).delete(delete_user),
        )
        .route(
            "/admin/api/v1/invites",
            get(list_invites).post(create_invite),
        )
        .route("/admin/api/v1/invites/{id}", delete(delete_invite))
        .route("/admin/api/v1/chats", get(list_chats))
        .route("/admin/api/v1/chats/{id}", delete(delete_chat))
        .route("/admin/api/v1/bots", get(list_bots))
        .route("/admin/api/v1/bots/{id}", delete(delete_bot))
        .route("/admin/api/v1/audit", get(list_audit))
}

async fn serve_static_asset(
    state: &AppState,
    filename: &str,
    content_type: &'static str,
) -> ApiResult<Response<Body>> {
    let path = state.config.admin_ui_dir.join(filename);
    let bytes = tokio::fs::read(&path)
        .await
        .map_err(|_| ApiError::not_found("Admin UI asset not found"))?;
    let body = if filename == "index.html" && env!("CARGO_PKG_VERSION_PRE").starts_with("dev.") {
        let html =
            String::from_utf8(bytes).map_err(|_| ApiError::internal("Admin page must be UTF-8"))?;
        Body::from(
            html.replacen(r#"data-channel="stable""#, r#"data-channel="dev""#, 1)
                .replace("Seika Admin", "Seika Admin dev"),
        )
    } else {
        Body::from(bytes)
    };
    Response::builder()
        .header(CONTENT_TYPE, content_type)
        .body(body)
        .map_err(|_| ApiError::internal("Failed to build static response"))
}

async fn serve_index(State(state): State<AppState>) -> ApiResult<Response<Body>> {
    serve_static_asset(&state, "index.html", "text/html; charset=utf-8").await
}

async fn serve_js(State(state): State<AppState>) -> ApiResult<Response<Body>> {
    serve_static_asset(&state, "app.js", "application/javascript; charset=utf-8").await
}

async fn serve_css(State(state): State<AppState>) -> ApiResult<Response<Body>> {
    serve_static_asset(&state, "style.css", "text/css; charset=utf-8").await
}

async fn serve_font(State(state): State<AppState>) -> ApiResult<Response<Body>> {
    serve_static_asset(&state, "inter.ttf", "font/ttf").await
}

async fn serve_logo(State(state): State<AppState>) -> ApiResult<Response<Body>> {
    serve_static_asset(&state, "seika.png", "image/png").await
}

async fn serve_language(
    State(state): State<AppState>,
    Path(file): Path<String>,
) -> ApiResult<Response<Body>> {
    let text = load_safe_catalog_file(&state.config.languages_dir, &file)
        .ok_or_else(|| ApiError::not_found("Language catalog not found"))?;
    Response::builder()
        .header(CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(Body::from(text))
        .map_err(|_| ApiError::internal("Failed to build language response"))
}

async fn overview(
    State(state): State<AppState>,
    RootUser(_root): RootUser,
) -> ApiResult<Json<serde_json::Value>> {
    let (users_count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM users")
        .fetch_one(&state.db)
        .await?;
    let (chats_count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM chats")
        .fetch_one(&state.db)
        .await?;
    let (bots_count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM bots")
        .fetch_one(&state.db)
        .await?;
    let (active_calls,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM calls WHERE active = TRUE")
        .fetch_one(&state.db)
        .await?;
    let (open_invites,): (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM invites WHERE used_at IS NULL AND (expires_at IS NULL OR expires_at > NOW())",
    )
    .fetch_one(&state.db)
    .await?;

    Ok(Json(serde_json::json!({
        "version": env!("CARGO_PKG_VERSION"),
        "domain": state.config.domain,
        "registration_mode": state.config.registration_mode,
        "max_file_size_mb": state.config.max_file_size_mb,
        "file_ttl_days": state.config.file_ttl_days,
        "push_modes": state.push.modes(),
        "counts": {
            "users": users_count,
            "chats": chats_count,
            "bots": bots_count,
            "active_calls": active_calls,
            "open_invites": open_invites,
        },
    })))
}

#[derive(sqlx::FromRow)]
struct AdminUserRow {
    id: Uuid,
    username: String,
    display_name: String,
    is_root: bool,
    is_disabled: bool,
    totp_verified: bool,
    last_seen_at: chrono::DateTime<Utc>,
    created_at: chrono::DateTime<Utc>,
}

async fn list_users(
    State(state): State<AppState>,
    RootUser(_root): RootUser,
) -> ApiResult<Json<Vec<serde_json::Value>>> {
    let rows: Vec<AdminUserRow> = sqlx::query_as(
        "SELECT id, username, display_name, is_root, is_disabled, totp_verified, last_seen_at, created_at
         FROM users ORDER BY created_at DESC",
    )
    .fetch_all(&state.db)
    .await?;

    Ok(Json(
        rows.into_iter()
            .map(|u| {
                serde_json::json!({
                    "id": u.id,
                    "username": u.username,
                    "display_name": u.display_name,
                    "is_root": u.is_root,
                    "is_disabled": u.is_disabled,
                    "totp_verified": u.totp_verified,
                    "last_seen_at": u.last_seen_at,
                    "created_at": u.created_at,
                })
            })
            .collect(),
    ))
}

#[derive(Deserialize)]
struct AdminCreateUserRequest {
    username: String,
    #[serde(default)]
    display_name: Option<String>,
    gender: Option<String>,
    password: String,
}

async fn create_user(
    State(state): State<AppState>,
    RootUser(root): RootUser,
    Json(req): Json<AdminCreateUserRequest>,
) -> ApiResult<Json<serde_json::Value>> {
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

    let exists: Option<(Uuid,)> =
        sqlx::query_as("SELECT id FROM users WHERE LOWER(username) = LOWER($1)")
            .bind(&username)
            .fetch_optional(&state.db)
            .await?;
    if exists.is_some() {
        return Err(ApiError::username_taken());
    }

    let id = Uuid::now_v7();
    let hash = hash_password(&req.password)?;
    let totp_secret = generate_totp_secret();

    sqlx::query(
        "INSERT INTO users (id, username, display_name, password_hash, is_root, totp_secret, totp_verified, gender)
         VALUES ($1, $2, $3, $4, FALSE, $5, FALSE, $6)",
    )
    .bind(id)
    .bind(&username)
    .bind(&display_name)
    .bind(&hash)
    .bind(&totp_secret)
    .bind(gender)
    .execute(&state.db)
    .await?;

    record_audit(
        &state.db,
        Some(root.id),
        "admin.user.create",
        "user",
        &id.to_string(),
        serde_json::json!({ "username": username }),
    )
    .await;

    Ok(Json(serde_json::json!({
        "id": id,
        "username": username,
        "display_name": display_name,
    })))
}

#[derive(Deserialize)]
struct AdminUpdateUserRequest {
    is_disabled: Option<bool>,
    reset_totp: Option<bool>,
    new_password: Option<String>,
}

async fn update_user(
    State(state): State<AppState>,
    RootUser(root): RootUser,
    Path(user_id): Path<Uuid>,
    Json(req): Json<AdminUpdateUserRequest>,
) -> ApiResult<Json<serde_json::Value>> {
    let mut tx = state.db.begin().await?;
    let revoke =
        req.new_password.is_some() || req.reset_totp == Some(true) || req.is_disabled == Some(true);
    let target: Option<(bool,)> =
        sqlx::query_as("SELECT is_root FROM users WHERE id = $1 FOR UPDATE")
            .bind(user_id)
            .fetch_optional(&mut *tx)
            .await?;
    let (is_root,) = target.ok_or_else(|| ApiError::not_found("User not found"))?;

    if let Some(disabled) = req.is_disabled {
        if is_root && disabled {
            return Err(ApiError::forbidden("Cannot disable the root account"));
        }
        sqlx::query("UPDATE users SET is_disabled = $1 WHERE id = $2")
            .bind(disabled)
            .bind(user_id)
            .execute(&mut *tx)
            .await?;
    }

    if req.reset_totp == Some(true) {
        let secret = generate_totp_secret();
        sqlx::query("UPDATE users SET totp_secret = $1, totp_verified = FALSE WHERE id = $2")
            .bind(&secret)
            .bind(user_id)
            .execute(&mut *tx)
            .await?;
    }

    if let Some(pw) = req.new_password {
        validate_password(&pw)?;
        let hash = hash_password(&pw)?;
        sqlx::query("UPDATE users SET password_hash = $1 WHERE id = $2")
            .bind(&hash)
            .bind(user_id)
            .execute(&mut *tx)
            .await?;
    }

    if revoke {
        super::auth::revoke_sessions(&mut tx, user_id).await?;
    }
    tx.commit().await?;
    if revoke {
        state.ws.disconnect(user_id);
    }
    record_audit(
        &state.db,
        Some(root.id),
        "admin.user.update",
        "user",
        &user_id.to_string(),
        serde_json::json!({
            "is_disabled": req.is_disabled,
            "reset_totp": req.reset_totp,
        }),
    )
    .await;

    Ok(Json(serde_json::json!({ "status": "updated" })))
}

async fn delete_user(
    State(state): State<AppState>,
    RootUser(root): RootUser,
    Path(user_id): Path<Uuid>,
) -> ApiResult<Json<serde_json::Value>> {
    let mut tx = state.db.begin().await?;
    let target: Option<(bool,)> =
        sqlx::query_as("SELECT is_root FROM users WHERE id = $1 FOR NO KEY UPDATE")
            .bind(user_id)
            .fetch_optional(&mut *tx)
            .await?;
    let (is_root,) = target.ok_or_else(|| ApiError::not_found("User not found"))?;
    if is_root {
        return Err(ApiError::forbidden("Cannot delete the root account"));
    }
    if sqlx::query("SELECT id FROM chats WHERE owner_id=$1 AND governance_mode='owner' LIMIT 1")
        .bind(user_id)
        .fetch_optional(&mut *tx)
        .await?
        .is_some()
    {
        return Err(ApiError::invalid_governance(
            "Transfer or delete owned groups before deleting this account",
        ));
    }
    let ids: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM bots WHERE owner_id=$1 ORDER BY id FOR UPDATE")
            .bind(user_id)
            .fetch_all(&mut *tx)
            .await?;
    let chat_ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT c.id FROM chats c WHERE EXISTS (SELECT FROM chat_members m WHERE m.chat_id=c.id AND m.user_id=$1)
           OR EXISTS (SELECT FROM chat_bots b WHERE b.chat_id=c.id AND b.bot_id=ANY($2) AND c.kind='direct')
         ORDER BY c.id FOR UPDATE"
    ).bind(user_id).bind(&ids).fetch_all(&mut *tx).await?;
    sqlx::query("SELECT id FROM users WHERE id=$1 FOR UPDATE")
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    let peers: Vec<Uuid> = sqlx::query_scalar(
        "SELECT DISTINCT user_id FROM chat_members WHERE chat_id=ANY($1) AND user_id<>$2",
    )
    .bind(&chat_ids)
    .bind(user_id)
    .fetch_all(&mut *tx)
    .await?;
    let mut removed = Vec::new();
    for id in ids {
        removed.push(super::bots::remove_bot(&mut tx, id).await?);
    }
    sqlx::query("DELETE FROM audit_logs WHERE action='message.accepted' AND actor_id=$1")
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    let empty_bot_chats:Vec<Uuid>=sqlx::query_scalar(
        "SELECT c.id FROM chats c JOIN chat_members m ON c.id=m.chat_id
         WHERE c.kind='direct' AND c.direct_key LIKE 'bot:%' AND m.user_id=$1
           AND NOT EXISTS (SELECT FROM chat_members peer WHERE peer.chat_id=c.id AND peer.user_id<>$1)"
    ).bind(user_id).fetch_all(&mut *tx).await?;
    for chat in empty_bot_chats {
        super::chats::delete_locked(&mut tx, chat).await?;
    }
    sqlx::query(
        "UPDATE files f SET expires_at=clock_timestamp()
        WHERE uploader_id=$1 AND chat_id IS NULL AND NOT EXISTS
         (SELECT FROM messages m WHERE m.image_file=f.id OR
            m.attachments @> jsonb_build_array(jsonb_build_object('id', f.id)))",
    )
    .bind(user_id)
    .execute(&mut *tx)
    .await?;
    let calls = super::calls::detach_account(&mut tx, user_id).await?;
    let avatar: Option<String> =
        sqlx::query_scalar("DELETE FROM users WHERE id=$1 RETURNING avatar_key")
            .bind(user_id)
            .fetch_one(&mut *tx)
            .await?;
    if let Some(key) = avatar {
        super::users::retire_avatar(&mut tx, &key).await?;
    }
    let updates = super::calls::refresh_detached(&mut tx, calls).await?;
    tx.commit().await?;
    state.ws.disconnect(user_id);
    super::calls::broadcast_detached(&state, updates, user_id).await;
    super::votes::membership_changed(&state, &chat_ids).await;
    state
        .ws
        .broadcast_to(&peers, "sync.required", serde_json::json!({}))
        .await;
    for bot in removed {
        super::bots::notify_removed(&state, bot).await;
    }
    record_audit(
        &state.db,
        Some(root.id),
        "admin.user.delete",
        "user",
        &user_id.to_string(),
        serde_json::json!({}),
    )
    .await;
    Ok(Json(serde_json::json!({ "status": "deleted" })))
}

#[derive(Deserialize)]
struct ListPage {
    before: Option<chrono::DateTime<Utc>>,
    before_id: Option<Uuid>,
    limit: Option<i64>,
    #[serde(default)]
    q: String,
}

impl ListPage {
    fn validate(&self) -> ApiResult<()> {
        if self.before.is_some() != self.before_id.is_some() {
            return Err(ApiError::validation("Use before and before_id together"));
        }
        if self.q.chars().count() > 128 || self.q.contains('\0') {
            return Err(ApiError::validation("Invalid list search query"));
        }
        if self.limit.is_some_and(|n| !(1..=100).contains(&n)) {
            return Err(ApiError::validation("Page limit must be between 1 and 100"));
        }
        Ok(())
    }
}

#[derive(sqlx::FromRow, serde::Serialize)]
struct InviteRow {
    id: Uuid,
    code_preview: String,
    used_by: Option<Uuid>,
    used_at: Option<chrono::DateTime<Utc>>,
    expires_at: Option<chrono::DateTime<Utc>>,
    created_at: chrono::DateTime<Utc>,
}

async fn list_invites(
    State(state): State<AppState>,
    RootUser(_root): RootUser,
    Query(page): Query<ListPage>,
) -> ApiResult<Json<Vec<InviteRow>>> {
    page.validate()?;
    let rows = sqlx::query_as(
        "SELECT id, code_preview, used_by, used_at, expires_at, created_at
         FROM invites WHERE ($1::timestamptz IS NULL OR (created_at,id)<($1,$2))
           AND ($3='' OR strpos(lower(concat_ws(' ',id,code_preview)),lower($3))>0)
         ORDER BY created_at DESC,id DESC LIMIT $4",
    )
    .bind(page.before)
    .bind(page.before_id)
    .bind(page.q.trim())
    .bind(page.limit.unwrap_or(100))
    .fetch_all(&state.db)
    .await?;
    Ok(Json(rows))
}

#[derive(Deserialize, Default)]
struct CreateInviteRequest {
    expires_hours: Option<i64>,
}

async fn create_invite(
    State(state): State<AppState>,
    RootUser(root): RootUser,
    req: Option<Json<CreateInviteRequest>>,
) -> ApiResult<Json<serde_json::Value>> {
    let req = req.map(|Json(v)| v).unwrap_or_default();
    let code = format!("SEIKA-{}", generate_random_token(12).to_ascii_uppercase());
    let hash = sha256_hex(&code);
    let preview = format!("{}…{}", &code[..10], &code[code.len() - 4..]);
    let expires_at = req
        .expires_hours
        .filter(|h| *h > 0)
        .map(|h| Utc::now() + Duration::hours(h));
    let id = Uuid::now_v7();

    sqlx::query(
        "INSERT INTO invites (id, code_hash, code_preview, created_by, expires_at)
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(id)
    .bind(&hash)
    .bind(&preview)
    .bind(root.id)
    .bind(expires_at)
    .execute(&state.db)
    .await?;

    record_audit(
        &state.db,
        Some(root.id),
        "admin.invite.create",
        "invite",
        &id.to_string(),
        serde_json::json!({ "expires_at": expires_at }),
    )
    .await;

    Ok(Json(serde_json::json!({
        "id": id,
        "code": code,
        "code_preview": preview,
        "expires_at": expires_at,
    })))
}

async fn delete_invite(
    State(state): State<AppState>,
    RootUser(root): RootUser,
    Path(invite_id): Path<Uuid>,
) -> ApiResult<Json<serde_json::Value>> {
    sqlx::query("DELETE FROM invites WHERE id = $1")
        .bind(invite_id)
        .execute(&state.db)
        .await?;
    record_audit(
        &state.db,
        Some(root.id),
        "admin.invite.delete",
        "invite",
        &invite_id.to_string(),
        serde_json::json!({}),
    )
    .await;
    Ok(Json(serde_json::json!({ "status": "deleted" })))
}

#[derive(sqlx::FromRow, serde::Serialize)]
struct AdminChatRow {
    id: Uuid,
    kind: String,
    name: Option<String>,
    governance_mode: String,
    member_count: i64,
    created_at: chrono::DateTime<Utc>,
}

async fn list_chats(
    State(state): State<AppState>,
    RootUser(_root): RootUser,
    Query(page): Query<ListPage>,
) -> ApiResult<Json<Vec<AdminChatRow>>> {
    page.validate()?;
    let rows = sqlx::query_as(
        "SELECT c.id,c.kind,c.name,c.governance_mode,c.created_at,
                (SELECT count(*) FROM chat_members cm WHERE cm.chat_id=c.id) AS member_count
         FROM chats c WHERE ($1::timestamptz IS NULL OR (c.created_at,c.id)<($1,$2))
           AND ($3='' OR strpos(lower(concat_ws(' ',c.id,c.name)),lower($3))>0)
         ORDER BY c.created_at DESC,c.id DESC LIMIT $4",
    )
    .bind(page.before)
    .bind(page.before_id)
    .bind(page.q.trim())
    .bind(page.limit.unwrap_or(100))
    .fetch_all(&state.db)
    .await?;
    Ok(Json(rows))
}

async fn delete_chat(
    State(state): State<AppState>,
    RootUser(root): RootUser,
    Path(chat_id): Path<Uuid>,
) -> ApiResult<Json<serde_json::Value>> {
    let mut tx = state.db.begin().await?;
    super::chats::delete_locked(&mut tx, chat_id).await?;
    tx.commit().await?;
    record_audit(
        &state.db,
        Some(root.id),
        "admin.chat.delete",
        "chat",
        &chat_id.to_string(),
        serde_json::json!({}),
    )
    .await;
    Ok(Json(serde_json::json!({ "status": "deleted" })))
}

#[derive(sqlx::FromRow, serde::Serialize)]
struct AdminBotRow {
    id: Uuid,
    name: String,
    owner_id: Uuid,
    username: String,
    created_at: chrono::DateTime<Utc>,
}

async fn list_bots(
    State(state): State<AppState>,
    RootUser(_root): RootUser,
    Query(page): Query<ListPage>,
) -> ApiResult<Json<Vec<AdminBotRow>>> {
    page.validate()?;
    let rows = sqlx::query_as(
        "SELECT id, name, owner_id, username, created_at
         FROM bots WHERE ($1::timestamptz IS NULL OR (created_at,id)<($1,$2))
           AND ($3='' OR strpos(lower(concat_ws(' ',id,name,'@'||username)),lower($3))>0)
         ORDER BY created_at DESC,id DESC LIMIT $4",
    )
    .bind(page.before)
    .bind(page.before_id)
    .bind(page.q.trim())
    .bind(page.limit.unwrap_or(100))
    .fetch_all(&state.db)
    .await?;
    Ok(Json(rows))
}

async fn delete_bot(
    State(state): State<AppState>,
    RootUser(root): RootUser,
    Path(bot_id): Path<Uuid>,
) -> ApiResult<Json<serde_json::Value>> {
    let mut tx = state.db.begin().await?;
    let removed = super::bots::remove_bot(&mut tx, bot_id).await?;
    tx.commit().await?;
    super::bots::notify_removed(&state, removed).await;
    record_audit(
        &state.db,
        Some(root.id),
        "admin.bot.delete",
        "bot",
        &bot_id.to_string(),
        serde_json::json!({}),
    )
    .await;
    Ok(Json(serde_json::json!({ "status": "deleted" })))
}

async fn list_audit(
    State(state): State<AppState>,
    RootUser(_root): RootUser,
) -> ApiResult<Json<Vec<serde_json::Value>>> {
    let rows: Vec<(
        Uuid,
        Option<Uuid>,
        String,
        String,
        String,
        serde_json::Value,
        chrono::DateTime<Utc>,
    )> = sqlx::query_as(
        "SELECT id, actor_id, action, target_type, target_id, details, created_at
         FROM audit_logs WHERE action<>'message.accepted' ORDER BY created_at DESC LIMIT 100",
    )
    .fetch_all(&state.db)
    .await?;

    Ok(Json(
        rows.into_iter()
            .map(
                |(id, actor_id, action, target_type, target_id, details, created_at)| {
                    serde_json::json!({
                        "id": id,
                        "actor_id": actor_id,
                        "action": action,
                        "target_type": target_type,
                        "target_id": target_id,
                        "details": details,
                        "created_at": created_at,
                    })
                },
            )
            .collect(),
    ))
}
