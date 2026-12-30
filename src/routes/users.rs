use axum::body::Body;
use axum::extract::{Multipart, Path, Query, State};
use axum::http::header::{CONTENT_DISPOSITION, CONTENT_TYPE};
use axum::http::{HeaderValue, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{Duration, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::auth::{hash_password, verify_password};
use crate::errors::{ApiError, ApiResult};
use crate::routes::auth::{validate_password, validate_username};
use crate::state::{AppState, AuthenticatedUser};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/v1/users/me", get(get_me).patch(update_me))
        .route("/api/v1/users/me/password", post(change_password))
        .route("/api/v1/users/me/avatar", post(upload_my_avatar))
        .route("/api/v1/users", get(list_users))
        .route("/api/v1/users/{id}/avatar", get(get_user_avatar))
        .route("/api/v1/files", post(upload_file))
        .route("/api/v1/files/{id}", get(download_file))
}

#[derive(sqlx::FromRow, Serialize)]
struct UserProfileRow {
    id: Uuid,
    username: String,
    display_name: String,
    gender: Option<String>,
    avatar_key: Option<String>,
    is_root: bool,
    last_seen_at: chrono::DateTime<Utc>,
}

fn serialize_user(u: UserProfileRow, online: bool) -> serde_json::Value {
    serde_json::json!({
        "id": u.id,
        "username": u.username,
        "display_name": u.display_name,
        "avatar_url": u.avatar_key.map(|_| format!("/api/v1/users/{}/avatar", u.id)),
        "is_root": u.is_root,
        "online": online,
        "last_seen_at": u.last_seen_at,
    })
}

async fn get_me(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
) -> ApiResult<Json<serde_json::Value>> {
    let row: UserProfileRow = sqlx::query_as(
        "SELECT id, username, display_name, gender, avatar_key, is_root, last_seen_at
         FROM users WHERE id = $1",
    )
    .bind(auth.id)
    .fetch_one(&state.db)
    .await?;
    let online = state.ws.is_online(row.id);
    let gender = row.gender.clone();
    let mut profile = serialize_user(row, online);
    profile["gender"] = serde_json::json!(gender);
    Ok(Json(profile))
}

#[derive(Deserialize)]
struct UpdateMeRequest {
    display_name: Option<String>,
    username: Option<String>,
    gender: Option<String>,
}

pub(super) fn validate_gender(value: Option<&str>) -> ApiResult<&str> {
    match value {
        Some(gender @ ("male" | "female" | "other")) => Ok(gender),
        _ => Err(ApiError::new(
            axum::http::StatusCode::BAD_REQUEST,
            "SEIKA-SRV-1011",
            "Select male, female or other",
        )),
    }
}

pub(super) fn last_seen_form(gender: &str) -> &'static str {
    match gender {
        "female" => "feminine",
        "other" => "plural",
        _ => "masculine",
    }
}

// Membership is checked on this server; presence snapshots never carry recipient lists.
pub(crate) async fn notify_presence(
    db: &sqlx::PgPool,
    hub: &crate::ws::WsHub,
    users: &[Uuid],
    local_only: bool,
) -> Result<(), sqlx::Error> {
    let rows = sqlx::query_as::<_, (Uuid, Vec<Uuid>, chrono::DateTime<Utc>, String)>(
        "SELECT u.id, array_agg(DISTINCT peer.user_id), u.last_seen_at, u.gender
         FROM users u JOIN chat_members me ON me.user_id=u.id
         JOIN chats c ON c.id=me.chat_id JOIN chat_members peer ON peer.chat_id=c.id
         WHERE u.id=ANY($1) AND c.kind='direct' AND peer.user_id<>u.id GROUP BY u.id",
    )
    .bind(users)
    .fetch_all(db)
    .await?;
    if local_only && rows.len() > 64 {
        // A whole instance coming back should not overflow a busy contact's socket.
        let targets: std::collections::HashSet<_> =
            rows.into_iter().flat_map(|(_, ids, _, _)| ids).collect();
        hub.refresh_local(&targets.into_iter().collect::<Vec<_>>());
        return Ok(());
    }
    for (id, ids, seen, gender) in rows {
        let data = serde_json::json!({
            "user_id": id, "online": hub.is_online(id),
            "last_seen_at": seen, "last_seen_form": last_seen_form(&gender)
        });
        if local_only {
            hub.deliver_local(
                &ids,
                &crate::ws::WsEvent {
                    event_type: "presence.changed".into(),
                    payload: data,
                },
            );
        } else {
            hub.broadcast_to(&ids, "presence.changed", data).await;
        }
    }
    Ok(())
}

async fn update_me(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
    Json(req): Json<UpdateMeRequest>,
) -> ApiResult<Json<serde_json::Value>> {
    let gender = req
        .gender
        .as_deref()
        .map(|value| validate_gender(Some(value)))
        .transpose()?;
    let name = req.display_name.as_deref().map(str::trim);
    if let Some(raw_name) = name {
        let name = raw_name.trim();
        if name.is_empty() || name.chars().count() > 64 {
            return Err(ApiError::validation(
                "display_name must be 1..64 characters",
            ));
        }
    }
    let login = req.username.as_deref().map(validate_username).transpose()?;
    if let Some(username) = login.as_deref() {
        let taken: Option<(Uuid,)> =
            sqlx::query_as("SELECT id FROM users WHERE LOWER(username) = LOWER($1) AND id <> $2")
                .bind(username)
                .bind(auth.id)
                .fetch_optional(&state.db)
                .await?;
        if taken.is_some() {
            return Err(ApiError::validation("Username is already taken"));
        }
    }
    sqlx::query(
        "UPDATE users SET display_name=COALESCE($1,display_name),
        username=COALESCE($2,username),gender=COALESCE($3,gender) WHERE id=$4",
    )
    .bind(name)
    .bind(login)
    .bind(gender)
    .bind(auth.id)
    .execute(&state.db)
    .await?;
    if let Some(value) = gender {
        state
            .ws
            .broadcast_to(
                &[auth.id],
                "profile.updated",
                serde_json::json!({"gender":value}),
            )
            .await;
        let _ = notify_presence(&state.db, &state.ws, &[auth.id], false).await;
    }
    get_me(State(state), AuthenticatedUser(auth)).await
}

#[derive(Deserialize)]
struct ChangePasswordRequest {
    current_password: String,
    new_password: String,
}

async fn change_password(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
    Json(req): Json<ChangePasswordRequest>,
) -> ApiResult<Json<serde_json::Value>> {
    validate_password(&req.new_password)?;
    let mut tx = state.db.begin().await?;
    let (current_hash,): (String,) =
        sqlx::query_as("SELECT password_hash FROM users WHERE id = $1 FOR UPDATE")
            .bind(auth.id)
            .fetch_one(&mut *tx)
            .await?;

    if !verify_password(&req.current_password, &current_hash) {
        return Err(ApiError::bad_credentials("Current password is incorrect"));
    }

    let new_hash = hash_password(&req.new_password)?;
    sqlx::query("UPDATE users SET password_hash = $1 WHERE id = $2")
        .bind(&new_hash)
        .bind(auth.id)
        .execute(&mut *tx)
        .await?;

    super::auth::revoke_sessions(&mut tx, auth.id).await?;
    tx.commit().await?;
    state.ws.disconnect(auth.id);
    Ok(Json(serde_json::json!({ "status": "password_updated" })))
}

// Record the storage key in the same transaction so a restart cannot strand the old avatar.
pub(super) async fn retire_avatar(db: &mut sqlx::PgConnection, key: &str) -> ApiResult<()> {
    sqlx::query("INSERT INTO files(id,storage_key,filename,content_type,size_bytes,expires_at)
        VALUES($1,$2,'avatar.img','application/octet-stream',0,clock_timestamp()) ON CONFLICT(storage_key) DO NOTHING")
        .bind(Uuid::now_v7()).bind(key).execute(db).await?;
    Ok(())
}

async fn upload_my_avatar(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
    mut multipart: Multipart,
) -> ApiResult<Json<serde_json::Value>> {
    let (data, _ct) = read_avatar_upload(&mut multipart).await?;
    let key = format!("avatars/user-{}-{}.img", auth.id, Uuid::now_v7());
    state.storage.put(&key, &data).await?;

    let mut tx = state.db.begin().await?;
    let old: Option<(Option<String>,)> =
        sqlx::query_as("SELECT avatar_key FROM users WHERE id=$1 FOR UPDATE")
            .bind(auth.id)
            .fetch_optional(&mut *tx)
            .await?;
    if let Some((old,)) = old {
        sqlx::query("UPDATE users SET avatar_key=$1 WHERE id=$2")
            .bind(&key)
            .bind(auth.id)
            .execute(&mut *tx)
            .await?;
        if let Some(old) = old {
            retire_avatar(&mut tx, &old).await?;
        }
        tx.commit().await?;
    } else {
        retire_avatar(&mut tx, &key).await?;
        tx.commit().await?;
        return Err(ApiError::not_found("User not found"));
    }
    Ok(Json(serde_json::json!({
        "avatar_url": format!("/api/v1/users/{}/avatar", auth.id)
    })))
}

async fn get_user_avatar(
    State(state): State<AppState>,
    AuthenticatedUser(_auth): AuthenticatedUser,
    Path(id): Path<Uuid>,
) -> ApiResult<Response<Body>> {
    let row: Option<(Option<String>,)> =
        sqlx::query_as("SELECT avatar_key FROM users WHERE id = $1")
            .bind(id)
            .fetch_optional(&state.db)
            .await?;
    let key = row
        .and_then(|(k,)| k)
        .ok_or_else(|| ApiError::not_found("User avatar not found"))?;
    let bytes = state.storage.get(&key).await?;
    let ct = detect_image_mime(&bytes);
    Response::builder()
        .header(CONTENT_TYPE, ct)
        .body(Body::from(bytes))
        .map_err(|_| ApiError::internal("Failed to build avatar response"))
}

#[derive(Deserialize)]
struct SearchQuery {
    #[serde(default)]
    q: String,
}

async fn list_users(
    State(state): State<AppState>,
    AuthenticatedUser(_auth): AuthenticatedUser,
    Query(query): Query<SearchQuery>,
) -> ApiResult<Json<Vec<serde_json::Value>>> {
    let pattern = format!("%{}%", query.q.trim());
    let rows: Vec<UserProfileRow> = sqlx::query_as(
        "SELECT id, username, display_name, NULL::text AS gender, avatar_key, is_root, last_seen_at
         FROM users
         WHERE is_disabled = FALSE
           AND is_root = FALSE
           AND (username ILIKE $1 OR display_name ILIKE $1)
         ORDER BY username ASC
         LIMIT 100",
    )
    .bind(&pattern)
    .fetch_all(&state.db)
    .await?;

    let list = rows
        .into_iter()
        .map(|u| {
            let online = state.ws.is_online(u.id);
            serialize_user(u, online)
        })
        .collect();
    Ok(Json(list))
}

static UPLOAD_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

pub(super) fn upload_slot() -> ApiResult<tokio::sync::SemaphorePermit<'static>> {
    UPLOAD_SLOTS
        .try_acquire()
        .map_err(|_| ApiError::rate_limited())
}

pub(super) async fn bounded_field(
    mut field: axum::extract::multipart::Field<'_>,
    limit: usize,
) -> ApiResult<Vec<u8>> {
    let mut data = Vec::new();
    while let Some(chunk) = field
        .chunk()
        .await
        .map_err(|_| ApiError::file_rejected("Upload read failed"))?
    {
        if chunk.len() > limit.saturating_sub(data.len()) {
            return Err(ApiError::file_rejected("File exceeds upload limit"));
        }
        data.extend_from_slice(&chunk);
    }
    Ok(data)
}

async fn upload_file(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
    mut multipart: Multipart,
) -> ApiResult<Json<serde_json::Value>> {
    let mut chat_id: Option<Uuid> = None;
    let _slot = upload_slot()?;
    let mut file_bytes: Option<Vec<u8>> = None;
    let mut filename = String::from("upload.bin");
    let mut content_type = String::from("application/octet-stream");

    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|e| ApiError::file_rejected(format!("Multipart error: {e}")))?
    {
        match field.name() {
            Some("chat_id") => {
                let text = field
                    .text()
                    .await
                    .map_err(|_| ApiError::validation("Invalid chat_id"))?;
                if !text.trim().is_empty() {
                    chat_id = Some(
                        Uuid::parse_str(text.trim())
                            .map_err(|_| ApiError::validation("Invalid chat_id UUID"))?,
                    );
                }
            }
            Some("file") => {
                if let Some(name) = field.file_name() {
                    filename = sanitize_filename(name);
                }
                if let Some(ct) = field.content_type() {
                    content_type = ct.to_string();
                } else {
                    content_type = mime_guess::from_path(&filename)
                        .first_or_octet_stream()
                        .to_string();
                }
                if file_bytes.is_some() {
                    return Err(ApiError::validation("Expected one file"));
                }
                file_bytes = Some(bounded_field(field, state.config.max_file_size_bytes()).await?);
            }
            _ => {}
        }
    }

    let bytes = file_bytes.ok_or_else(|| ApiError::validation("Missing 'file' multipart field"))?;

    if let Some(cid) = chat_id {
        let member: Option<(Uuid,)> =
            sqlx::query_as("SELECT user_id FROM chat_members WHERE chat_id = $1 AND user_id = $2")
                .bind(cid)
                .bind(auth.id)
                .fetch_optional(&state.db)
                .await?;
        if member.is_none() {
            return Err(ApiError::forbidden("Not a member of the target chat"));
        }
    }

    let file_id = Uuid::now_v7();
    let storage_key = format!("files/{file_id}");
    let size = bytes.len();
    state.storage.put_owned(&storage_key, bytes).await?;

    let expires_at = if state.config.file_ttl_days > 0 {
        Some(Utc::now() + Duration::days(state.config.file_ttl_days as i64))
    } else {
        None
    };

    let result=sqlx::query(
        "INSERT INTO files (id, uploader_id, chat_id, storage_key, filename, content_type, size_bytes, expires_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
    )
    .bind(file_id)
    .bind(auth.id)
    .bind(chat_id)
    .bind(&storage_key)
    .bind(&filename)
    .bind(&content_type)
    .bind(size as i64)
    .bind(expires_at)
    .execute(&state.db)
    .await;
    if let Err(e) = result {
        let _ = state.storage.delete(&storage_key).await;
        return Err(e.into());
    }

    Ok(Json(serde_json::json!({
        "id": file_id,
        "filename": filename,
        "content_type": content_type,
        "size_bytes": size,
        "url": format!("/api/v1/files/{file_id}"),
        "expires_at": expires_at,
    })))
}

#[derive(sqlx::FromRow)]
struct FileRow {
    uploader_id: Option<Uuid>,
    chat_id: Option<Uuid>,
    storage_key: String,
    filename: String,
    content_type: String,
}

async fn download_file(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
    Path(file_id): Path<Uuid>,
) -> ApiResult<Response<Body>> {
    let row: FileRow = sqlx::query_as(
        "SELECT uploader_id, chat_id, storage_key, filename, content_type
         FROM files WHERE id = $1 AND (expires_at IS NULL OR expires_at > NOW())",
    )
    .bind(file_id)
    .fetch_optional(&state.db)
    .await?
    .ok_or_else(|| ApiError::not_found("File not found or expired"))?;

    if let Some(cid) = row.chat_id {
        let member: Option<(Uuid,)> =
            sqlx::query_as("SELECT user_id FROM chat_members WHERE chat_id = $1 AND user_id = $2")
                .bind(cid)
                .bind(auth.id)
                .fetch_optional(&state.db)
                .await?;
        if member.is_none() && !auth.is_root {
            return Err(ApiError::forbidden("Not allowed to access this chat file"));
        }
    } else if row.uploader_id != Some(auth.id) && !auth.is_root {
        return Err(ApiError::forbidden("Not allowed to access this file"));
    }

    let bytes = state.storage.get(&row.storage_key).await?;
    let disp = format!(
        "attachment; filename=\"{}\"",
        sanitize_filename(&row.filename)
    );
    Response::builder()
        .header(
            CONTENT_TYPE,
            HeaderValue::from_str(&row.content_type)
                .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream")),
        )
        .header(
            CONTENT_DISPOSITION,
            HeaderValue::from_str(&disp).unwrap_or_else(|_| HeaderValue::from_static("attachment")),
        )
        .body(Body::from(bytes))
        .map_err(|_| ApiError::internal("Failed to build file response"))
}

pub async fn read_avatar_upload(multipart: &mut Multipart) -> ApiResult<(Vec<u8>, &'static str)> {
    const MAX_AVATAR_BYTES: usize = 5 * 1024 * 1024;
    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|e| ApiError::file_rejected(format!("Avatar upload error: {e}")))?
    {
        if field.name() == Some("avatar") || field.name() == Some("file") {
            let data = bounded_field(field, MAX_AVATAR_BYTES).await?;
            if data.is_empty() || data.len() > MAX_AVATAR_BYTES {
                return Err(ApiError::file_rejected("Avatar must be 1 byte..5 MB"));
            }
            let mime = detect_image_mime(&data);
            if mime == "application/octet-stream" {
                return Err(ApiError::file_rejected(
                    "Avatar must be a PNG, JPEG, WebP, or GIF image",
                ));
            }
            return Ok((data, mime));
        }
    }
    Err(ApiError::validation("Missing 'avatar' multipart field"))
}

pub fn detect_image_mime(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        "image/jpeg"
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        "image/webp"
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        "image/gif"
    } else {
        "application/octet-stream"
    }
}

pub(super) fn sanitize_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .filter(|c| !matches!(c, '/' | '\\' | '"' | '\r' | '\n' | '\0'))
        .take(160)
        .collect();
    if cleaned.is_empty() {
        "file.bin".to_string()
    } else {
        cleaned
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn registration_requires_an_explicit_supported_gender() {
        for value in [None, Some(""), Some("unknown")] {
            assert_eq!(validate_gender(value).unwrap_err().code, "SEIKA-SRV-1011");
        }
        for value in ["male", "female", "other"] {
            assert_eq!(validate_gender(Some(value)).unwrap(), value);
        }
    }
}
