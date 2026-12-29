use axum::extract::{Multipart, Path, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{Duration, Utc};
use serde::Deserialize;
use uuid::Uuid;

use crate::errors::{ApiError, ApiResult};
use crate::routes::chats::{chat_member_ids, require_membership};
use crate::routes::users::read_avatar_upload;
use crate::state::{AppState, AuthenticatedUser};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/v1/chats/{id}/votes",
            get(list_votes).post(create_vote),
        )
        .route("/api/v1/votes/{id}/options", post(add_text_option))
        .route("/api/v1/votes/{id}/options/avatar", post(add_avatar_option))
        .route("/api/v1/votes/{id}/cast", post(cast_ballot))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryVoteOutcome {
    Open,
    Passed,
    Rejected,
}

/// Strictly >50% of ALL current group members required to pass.
pub fn evaluate_binary_vote(yes: usize, no: usize, total_members: usize) -> BinaryVoteOutcome {
    if total_members == 0 {
        return BinaryVoteOutcome::Rejected;
    }
    if yes * 2 > total_members {
        return BinaryVoteOutcome::Passed;
    }
    let remaining = total_members.saturating_sub(yes + no);
    if (yes + remaining) * 2 <= total_members {
        return BinaryVoteOutcome::Rejected;
    }
    BinaryVoteOutcome::Open
}

/// Checks whether a member meets the newcomer cooldown to initiate a vote.
pub fn can_initiate_vote(
    is_founder: bool,
    joined_at: chrono::DateTime<Utc>,
    now: chrono::DateTime<Utc>,
    min_membership_hours: i64,
) -> bool {
    if is_founder || min_membership_hours <= 0 {
        return true;
    }
    now - joined_at >= Duration::hours(min_membership_hours)
}

#[derive(sqlx::FromRow)]
struct VoteRow {
    id: Uuid,
    chat_id: Uuid,
    kind: String,
    created_by: Option<Uuid>,
    target_user_id: Option<Uuid>,
    target_bot_id: Option<Uuid>,
    target_private: Option<bool>,
    status: String,
    winning_option_id: Option<Uuid>,
    expires_at: chrono::DateTime<Utc>,
    resolved_at: Option<chrono::DateTime<Utc>>,
    created_at: chrono::DateTime<Utc>,
}

#[derive(sqlx::FromRow)]
struct OptionRow {
    id: Uuid,
    proposed_by: Option<Uuid>,
    label: String,
    value_text: Option<String>,
    value_avatar_key: Option<String>,
    votes: i64,
}

async fn load_vote_detail(state: &AppState, vote: VoteRow) -> ApiResult<serde_json::Value> {
    let options: Vec<OptionRow> = sqlx::query_as(
        "SELECT o.id, o.proposed_by, o.label, o.value_text, o.value_avatar_key,
                COUNT(b.user_id) AS votes
         FROM group_vote_options o
         JOIN group_votes v ON v.id=o.vote_id
         LEFT JOIN group_vote_ballots b ON b.option_id = o.id
            AND (v.status<>'open' OR EXISTS(SELECT FROM chat_members cm WHERE cm.chat_id=v.chat_id AND cm.user_id=b.user_id AND cm.joined_at<=b.cast_at))
         WHERE o.vote_id = $1
         GROUP BY o.id
         ORDER BY o.created_at ASC",
    )
    .bind(vote.id)
    .fetch_all(&state.db)
    .await?;

    let (yes_count, no_count): (i64, i64) = sqlx::query_as(
        "SELECT
            COALESCE(SUM(CASE WHEN approve = TRUE THEN 1 ELSE 0 END), 0),
            COALESCE(SUM(CASE WHEN approve = FALSE THEN 1 ELSE 0 END), 0)
         FROM group_vote_ballots b JOIN group_votes v ON v.id=b.vote_id
         WHERE b.vote_id=$1 AND (v.status<>'open' OR EXISTS(SELECT FROM chat_members cm
            WHERE cm.chat_id=v.chat_id AND cm.user_id=b.user_id AND cm.joined_at<=b.cast_at))",
    )
    .bind(vote.id)
    .fetch_one(&state.db)
    .await?;

    let (total_members,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM chat_members WHERE chat_id = $1")
            .bind(vote.chat_id)
            .fetch_one(&state.db)
            .await?;

    Ok(serde_json::json!({
        "id": vote.id,
        "chat_id": vote.chat_id,
        "kind": vote.kind,
        "created_by": vote.created_by,
        "target_user_id": vote.target_user_id,
        "target_bot_id": vote.target_bot_id,
        "target_private": vote.target_private,
        "status": vote.status,
        "winning_option_id": vote.winning_option_id,
        "yes_votes": yes_count,
        "no_votes": no_count,
        "total_members": total_members,
        "required_yes": (total_members / 2) + 1,
        "expires_at": vote.expires_at,
        "resolved_at": vote.resolved_at,
        "created_at": vote.created_at,
        "options": options.into_iter().map(|o| serde_json::json!({
            "id": o.id,
            "proposed_by": o.proposed_by,
            "label": o.label,
            "value_text": o.value_text,
            "has_avatar": o.value_avatar_key.is_some(),
            "votes": o.votes,
        })).collect::<Vec<_>>(),
    }))
}

async fn list_votes(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
    Path(chat_id): Path<Uuid>,
) -> ApiResult<Json<Vec<serde_json::Value>>> {
    require_membership(&state.db, chat_id, auth.id).await?;
    let rows: Vec<VoteRow> = sqlx::query_as(
        "SELECT id, chat_id, kind, created_by, target_user_id, target_bot_id, target_private, status,
                winning_option_id, expires_at, resolved_at, created_at
         FROM group_votes
         WHERE chat_id = $1
         ORDER BY created_at DESC
         LIMIT 50",
    )
    .bind(chat_id)
    .fetch_all(&state.db)
    .await?;

    let mut out = Vec::with_capacity(rows.len());
    for v in rows {
        out.push(load_vote_detail(&state, v).await?);
    }
    Ok(Json(out))
}

#[derive(Deserialize)]
struct CreateVoteRequest {
    kind: String, // add_member | remove_member | add_bot | remove_bot | change_name | change_avatar | change_privacy
    target_user_id: Option<Uuid>,
    target_bot_id: Option<Uuid>,
    target_private: Option<bool>,
    initial_name: Option<String>,
}

async fn create_vote(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
    Path(chat_id): Path<Uuid>,
    Json(req): Json<CreateVoteRequest>,
) -> ApiResult<Json<serde_json::Value>> {
    let kind = req.kind.trim().to_ascii_lowercase();
    if !matches!(
        kind.as_str(),
        "add_member"
            | "remove_member"
            | "add_bot"
            | "remove_bot"
            | "change_name"
            | "change_avatar"
            | "change_privacy"
    ) {
        return Err(ApiError::vote_invalid("Unsupported vote kind"));
    }

    match kind.as_str() {
        "add_member" | "remove_member" => {
            if req.target_user_id.is_none() {
                return Err(ApiError::vote_invalid("target_user_id is required"));
            }
        }
        "add_bot" | "remove_bot" => {
            if req.target_bot_id.is_none() {
                return Err(ApiError::vote_invalid("target_bot_id is required"));
            }
        }
        "change_privacy" => {
            if req.target_private.is_none() {
                return Err(ApiError::vote_invalid("target_private is required"));
            }
        }
        "change_name" => {
            let name = req.initial_name.as_deref().map(str::trim).unwrap_or("");
            if name.is_empty() || name.chars().count() > 80 {
                return Err(ApiError::vote_invalid(
                    "initial_name (1..80 chars) is required for change_name vote",
                ));
            }
        }
        _ => {}
    }

    let vote_id = Uuid::now_v7();
    let expires_at = Utc::now() + Duration::hours(state.config.vote_duration_hours.max(1));

    let mut tx = state.db.begin().await?;
    let chat_row: Option<(String, String)> =
        sqlx::query_as("SELECT kind, governance_mode FROM chats WHERE id = $1 FOR UPDATE")
            .bind(chat_id)
            .fetch_optional(&mut *tx)
            .await?;
    let (chat_kind, gov) = chat_row.ok_or_else(|| ApiError::not_found("Group not found"))?;
    if chat_kind != "group" || gov != "communist" {
        return Err(ApiError::invalid_governance(
            "Votes are only available in communist-mode groups",
        ));
    }

    let member_row: Option<(bool, chrono::DateTime<Utc>)> = sqlx::query_as(
        "SELECT is_founder, joined_at FROM chat_members WHERE chat_id = $1 AND user_id = $2",
    )
    .bind(chat_id)
    .bind(auth.id)
    .fetch_optional(&mut *tx)
    .await?;
    let (is_founder, joined_at) =
        member_row.ok_or_else(|| ApiError::forbidden("Not a member of this group"))?;

    if !can_initiate_vote(
        is_founder,
        joined_at,
        Utc::now(),
        state.config.vote_min_membership_hours,
    ) {
        return Err(ApiError::vote_cooldown(
            state.config.vote_min_membership_hours,
        ));
    }

    sqlx::query(
        "INSERT INTO group_votes (id, chat_id, kind, created_by, target_user_id, target_bot_id, target_private, expires_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
    )
    .bind(vote_id)
    .bind(chat_id)
    .bind(&kind)
    .bind(auth.id)
    .bind(req.target_user_id)
    .bind(req.target_bot_id)
    .bind(req.target_private)
    .bind(expires_at)
    .execute(&mut *tx)
    .await?;

    if kind == "change_name" {
        let initial = req.initial_name.as_deref().unwrap().trim();
        let opt_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO group_vote_options (id, vote_id, proposed_by, label, value_text)
             VALUES ($1, $2, $3, $4, $4)",
        )
        .bind(opt_id)
        .bind(vote_id)
        .bind(auth.id)
        .bind(initial)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO group_vote_ballots (vote_id, user_id, option_id, cast_at) VALUES ($1, $2, $3, clock_timestamp())",
        )
        .bind(vote_id)
        .bind(auth.id)
        .bind(opt_id)
        .execute(&mut *tx)
        .await?;
    } else if matches!(
        kind.as_str(),
        "add_member" | "remove_member" | "add_bot" | "remove_bot" | "change_privacy"
    ) {
        // Initiator automatically casts a yes vote
        sqlx::query(
            "INSERT INTO group_vote_ballots (vote_id, user_id, approve, cast_at) VALUES ($1, $2, TRUE, clock_timestamp())",
        )
        .bind(vote_id)
        .bind(auth.id)
        .execute(&mut *tx)
        .await?;
    }

    tx.commit().await?;

    // Check immediate resolution (e.g., 1-member edge case or fast majority)
    if matches!(
        kind.as_str(),
        "add_member" | "remove_member" | "add_bot" | "remove_bot" | "change_privacy"
    ) {
        resolve_after_ballot(&state, chat_id, vote_id, &kind).await?;
    }

    let vote: VoteRow = sqlx::query_as(
        "SELECT id, chat_id, kind, created_by, target_user_id, target_bot_id, target_private, status,
                winning_option_id, expires_at, resolved_at, created_at
         FROM group_votes WHERE id = $1",
    )
    .bind(vote_id)
    .fetch_one(&state.db)
    .await?;
    let detail = load_vote_detail(&state, vote).await?;
    let members = chat_member_ids(&state.db, chat_id).await?;
    state
        .ws
        .broadcast_to(&members, "vote.created", detail.clone())
        .await;
    Ok(Json(detail))
}

#[derive(Deserialize)]
struct AddTextOptionRequest {
    value_text: String,
}

async fn lock_open_vote(db: &mut sqlx::PgConnection, id: Uuid, user: Uuid) -> ApiResult<()> {
    sqlx::query(
        "SELECT id FROM chats WHERE id=(SELECT chat_id FROM group_votes WHERE id=$1) FOR UPDATE",
    )
    .bind(id)
    .execute(&mut *db)
    .await?;
    let expires:Option<chrono::DateTime<Utc>>=sqlx::query_scalar(
        "SELECT v.expires_at FROM group_votes v JOIN chat_members cm ON cm.chat_id=v.chat_id AND cm.user_id=$2
         WHERE v.id=$1 AND v.status='open' FOR UPDATE OF v FOR SHARE OF cm")
        .bind(id).bind(user).fetch_optional(&mut *db).await?;
    if expires.is_none_or(|t| t <= Utc::now()) {
        return Err(ApiError::vote_invalid(
            "Vote is already closed or membership ended",
        ));
    }
    Ok(())
}

async fn add_text_option(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
    Path(vote_id): Path<Uuid>,
    Json(req): Json<AddTextOptionRequest>,
) -> ApiResult<Json<serde_json::Value>> {
    let vote: VoteRow = sqlx::query_as(
        "SELECT id, chat_id, kind, created_by, target_user_id, target_bot_id, target_private, status,
                winning_option_id, expires_at, resolved_at, created_at
         FROM group_votes WHERE id = $1",
    )
    .bind(vote_id)
    .fetch_optional(&state.db)
    .await?
    .ok_or_else(|| ApiError::not_found("Vote not found"))?;

    require_membership(&state.db, vote.chat_id, auth.id).await?;
    if vote.status != "open" || vote.expires_at <= Utc::now() || vote.kind != "change_name" {
        return Err(ApiError::vote_invalid(
            "Options can only be added to an open change_name vote",
        ));
    }

    let text = req.value_text.trim();
    if text.is_empty() || text.chars().count() > 80 {
        return Err(ApiError::vote_invalid(
            "Option name must be 1..80 characters",
        ));
    }

    let opt_id = Uuid::now_v7();
    let mut tx = state.db.begin().await?;
    lock_open_vote(&mut tx, vote_id, auth.id).await?;
    sqlx::query(
        "INSERT INTO group_vote_options (id, vote_id, proposed_by, label, value_text)
         VALUES ($1, $2, $3, $4, $4)",
    )
    .bind(opt_id)
    .bind(vote_id)
    .bind(auth.id)
    .bind(text)
    .execute(&mut *tx)
    .await?;

    // Automatically vote for own submitted option
    sqlx::query(
        "INSERT INTO group_vote_ballots (vote_id, user_id, option_id, cast_at)
         VALUES ($1, $2, $3, clock_timestamp())
         ON CONFLICT (vote_id, user_id) DO UPDATE SET option_id = EXCLUDED.option_id, cast_at = clock_timestamp()",
    )
    .bind(vote_id)
    .bind(auth.id)
    .bind(opt_id)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    let detail = load_vote_detail(&state, vote).await?;
    let members = chat_member_ids(
        &state.db,
        detail["chat_id"]
            .as_str()
            .and_then(|s| Uuid::parse_str(s).ok())
            .unwrap_or_default(),
    )
    .await?;
    state
        .ws
        .broadcast_to(&members, "vote.updated", detail.clone())
        .await;
    Ok(Json(detail))
}

async fn add_avatar_option(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
    Path(vote_id): Path<Uuid>,
    mut multipart: Multipart,
) -> ApiResult<Json<serde_json::Value>> {
    let vote: VoteRow = sqlx::query_as(
        "SELECT id, chat_id, kind, created_by, target_user_id, target_bot_id, target_private, status,
                winning_option_id, expires_at, resolved_at, created_at
         FROM group_votes WHERE id = $1",
    )
    .bind(vote_id)
    .fetch_optional(&state.db)
    .await?
    .ok_or_else(|| ApiError::not_found("Vote not found"))?;

    require_membership(&state.db, vote.chat_id, auth.id).await?;
    if vote.status != "open" || vote.expires_at <= Utc::now() || vote.kind != "change_avatar" {
        return Err(ApiError::vote_invalid(
            "Avatar options can only be uploaded to an open change_avatar vote",
        ));
    }

    let (bytes, _ct) = read_avatar_upload(&mut multipart).await?;
    let opt_id = Uuid::now_v7();
    let key = format!("avatars/vote-{vote_id}-{opt_id}.img");
    state.storage.put(&key, &bytes).await?;

    let mut tx = state.db.begin().await?;
    lock_open_vote(&mut tx, vote_id, auth.id).await?;
    sqlx::query(
        "INSERT INTO group_vote_options (id, vote_id, proposed_by, label, value_avatar_key)
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(opt_id)
    .bind(vote_id)
    .bind(auth.id)
    .bind(format!("Avatar proposal {opt_id}"))
    .bind(&key)
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "INSERT INTO group_vote_ballots (vote_id, user_id, option_id, cast_at)
         VALUES ($1, $2, $3, clock_timestamp())
         ON CONFLICT (vote_id, user_id) DO UPDATE SET option_id = EXCLUDED.option_id, cast_at = clock_timestamp()",
    )
    .bind(vote_id)
    .bind(auth.id)
    .bind(opt_id)
    .execute(&mut *tx)
    .await?;

    let chat_id = vote.chat_id;
    tx.commit().await?;
    let detail = load_vote_detail(&state, vote).await?;
    let members = chat_member_ids(&state.db, chat_id).await?;
    state
        .ws
        .broadcast_to(&members, "vote.updated", detail.clone())
        .await;
    Ok(Json(detail))
}

#[derive(Deserialize)]
struct CastBallotRequest {
    approve: Option<bool>,
    option_id: Option<Uuid>,
}

async fn cast_ballot(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
    Path(vote_id): Path<Uuid>,
    Json(req): Json<CastBallotRequest>,
) -> ApiResult<Json<serde_json::Value>> {
    let vote: VoteRow = sqlx::query_as(
        "SELECT id, chat_id, kind, created_by, target_user_id, target_bot_id, target_private, status,
                winning_option_id, expires_at, resolved_at, created_at
         FROM group_votes WHERE id = $1",
    )
    .bind(vote_id)
    .fetch_optional(&state.db)
    .await?
    .ok_or_else(|| ApiError::not_found("Vote not found"))?;

    require_membership(&state.db, vote.chat_id, auth.id).await?;
    if vote.status != "open" || vote.expires_at <= Utc::now() {
        return Err(ApiError::vote_invalid("Vote is already closed"));
    }

    let mut tx = state.db.begin().await?;
    lock_open_vote(&mut tx, vote_id, auth.id).await?;
    if matches!(vote.kind.as_str(), "change_name" | "change_avatar") {
        let opt_id = req
            .option_id
            .ok_or_else(|| ApiError::vote_invalid("option_id is required"))?;
        let exists: Option<(Uuid,)> =
            sqlx::query_as("SELECT id FROM group_vote_options WHERE id = $1 AND vote_id = $2")
                .bind(opt_id)
                .bind(vote_id)
                .fetch_optional(&mut *tx)
                .await?;
        if exists.is_none() {
            return Err(ApiError::vote_invalid(
                "Option does not belong to this vote",
            ));
        }
        sqlx::query(
            "INSERT INTO group_vote_ballots (vote_id, user_id, option_id, cast_at)
             VALUES ($1, $2, $3, clock_timestamp())
             ON CONFLICT (vote_id, user_id) DO UPDATE SET option_id = EXCLUDED.option_id, cast_at = clock_timestamp()",
        )
        .bind(vote_id)
        .bind(auth.id)
        .bind(opt_id)
        .execute(&mut *tx)
        .await?;
    } else {
        let approve = req
            .approve
            .ok_or_else(|| ApiError::vote_invalid("approve (true/false) is required"))?;
        sqlx::query(
            "INSERT INTO group_vote_ballots (vote_id, user_id, approve, cast_at)
             VALUES ($1, $2, $3, clock_timestamp())
             ON CONFLICT (vote_id, user_id) DO UPDATE SET approve = EXCLUDED.approve, cast_at = clock_timestamp()",
        )
        .bind(vote_id)
        .bind(auth.id)
        .bind(approve)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    if !matches!(vote.kind.as_str(), "change_name" | "change_avatar") {
        resolve_after_ballot(&state, vote.chat_id, vote_id, &vote.kind).await?;
    }

    let updated: VoteRow = sqlx::query_as(
        "SELECT id, chat_id, kind, created_by, target_user_id, target_bot_id, target_private, status,
                winning_option_id, expires_at, resolved_at, created_at
         FROM group_votes WHERE id = $1",
    )
    .bind(vote_id)
    .fetch_one(&state.db)
    .await?;
    let event = if updated.status == "open" {
        "vote.updated"
    } else {
        "vote.resolved"
    };
    let chat_id = updated.chat_id;
    let detail = load_vote_detail(&state, updated).await?;
    let members = chat_member_ids(&state.db, chat_id).await?;
    state.ws.broadcast_to(&members, event, detail.clone()).await;
    Ok(Json(detail))
}

async fn discard_departed_ballots(db: &mut sqlx::PgConnection, vote: &VoteRow) -> ApiResult<()> {
    sqlx::query("DELETE FROM group_vote_ballots b WHERE b.vote_id=$1 AND NOT EXISTS
        (SELECT FROM chat_members cm WHERE cm.chat_id=$2 AND cm.user_id=b.user_id AND cm.joined_at<=b.cast_at)")
        .bind(vote.id).bind(vote.chat_id).execute(db).await?;
    Ok(())
}

async fn resolve_after_ballot(
    state: &AppState,
    chat: Uuid,
    vote: Uuid,
    kind: &str,
) -> ApiResult<()> {
    if try_resolve_binary_vote(state, chat, vote).await?
        && matches!(kind, "add_member" | "remove_member")
    {
        membership_changed(state, &[chat]).await;
    }
    Ok(())
}

async fn try_resolve_binary_vote(state: &AppState, chat: Uuid, vote_id: Uuid) -> ApiResult<bool> {
    let mut tx = state.db.begin().await?;
    let Some((vote, passed)) = resolve_binary_locked(&mut tx, chat, vote_id).await? else {
        return Ok(false);
    };
    tx.commit().await?;
    if passed {
        if vote.kind == "remove_member"
            && let Some(uid) = vote.target_user_id
        {
            state
                .ws
                .broadcast_to(
                    &[uid],
                    "chat.preferences",
                    serde_json::json!({"chat_ids":[chat],"action":"delete"}),
                )
                .await;
        }
        if let Ok(members) = chat_member_ids(&state.db, chat).await {
            state
                .ws
                .broadcast_to(
                    &members,
                    "chat.updated",
                    serde_json::json!({"chat_id":chat}),
                )
                .await;
        }
    }
    Ok(true)
}

// Re-read both membership and ballots under the same locks, including at the deadline.
async fn resolve_binary_locked(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    chat: Uuid,
    vote_id: Uuid,
) -> ApiResult<Option<(VoteRow, bool)>> {
    sqlx::query("SELECT id FROM chats WHERE id=$1 FOR UPDATE")
        .bind(chat)
        .execute(&mut **tx)
        .await?;
    let vote: Option<VoteRow> = sqlx::query_as(
        "SELECT id, chat_id, kind, created_by, target_user_id, target_bot_id, target_private, status,
                winning_option_id, expires_at, resolved_at, created_at
         FROM group_votes WHERE id=$1 AND chat_id=$2 AND status='open'
            AND kind NOT IN ('change_name','change_avatar') FOR UPDATE",
    )
    .bind(vote_id)
    .bind(chat)
    .fetch_optional(&mut **tx)
    .await?;
    let Some(vote) = vote else { return Ok(None) };
    let (total, yes, no, expired): (i64, i64, i64, bool) = sqlx::query_as(
        "SELECT COUNT(*),COUNT(*) FILTER (WHERE b.approve),COUNT(*) FILTER (WHERE NOT b.approve),
                $3::timestamptz<=clock_timestamp()
         FROM chat_members cm LEFT JOIN group_vote_ballots b
           ON b.vote_id=$1 AND b.user_id=cm.user_id AND b.cast_at>=cm.joined_at
         WHERE cm.chat_id=$2",
    )
    .bind(vote_id)
    .bind(chat)
    .bind(vote.expires_at)
    .fetch_one(&mut **tx)
    .await?;
    let status = match evaluate_binary_vote(yes as usize, no as usize, total as usize) {
        BinaryVoteOutcome::Open if !expired => return Ok(None),
        BinaryVoteOutcome::Open => "expired",
        BinaryVoteOutcome::Rejected => "rejected",
        BinaryVoteOutcome::Passed => "passed",
    };
    discard_departed_ballots(tx, &vote).await?;
    if status == "passed" {
        apply_binary_vote_effect(tx, &vote).await?;
    }
    sqlx::query("UPDATE group_votes SET status=$2,resolved_at=clock_timestamp() WHERE id=$1")
        .bind(vote_id)
        .bind(status)
        .execute(&mut **tx)
        .await?;
    Ok(Some((vote, status == "passed")))
}

async fn apply_binary_vote_effect(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    vote: &VoteRow,
) -> ApiResult<()> {
    match vote.kind.as_str() {
        "add_member" => {
            if let Some(uid) = vote.target_user_id {
                sqlx::query(
                    "INSERT INTO chat_members (chat_id, user_id, is_founder,joined_at,last_read_at)
                     VALUES ($1, $2, FALSE,statement_timestamp(),statement_timestamp()) ON CONFLICT DO NOTHING",
                )
                .bind(vote.chat_id)
                .bind(uid)
                .execute(&mut **tx)
                .await?;
            }
        }
        "remove_member" => {
            if let Some(uid) = vote.target_user_id {
                sqlx::query("DELETE FROM chat_members WHERE chat_id = $1 AND user_id = $2")
                    .bind(vote.chat_id)
                    .bind(uid)
                    .execute(&mut **tx)
                    .await?;
            }
        }
        "add_bot" => {
            if let Some(bid) = vote.target_bot_id {
                sqlx::query(
                    "INSERT INTO chat_bots (chat_id, bot_id, added_by)
                     VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
                )
                .bind(vote.chat_id)
                .bind(bid)
                .bind(vote.created_by)
                .execute(&mut **tx)
                .await?;
            }
        }
        "remove_bot" => {
            if let Some(bid) = vote.target_bot_id {
                sqlx::query("DELETE FROM chat_bots WHERE chat_id = $1 AND bot_id = $2")
                    .bind(vote.chat_id)
                    .bind(bid)
                    .execute(&mut **tx)
                    .await?;
            }
        }
        "change_privacy" => {
            if let Some(is_private) = vote.target_private {
                sqlx::query("UPDATE chats SET is_private = $1, updated_at = NOW() WHERE id = $2")
                    .bind(is_private)
                    .bind(vote.chat_id)
                    .execute(&mut **tx)
                    .await?;
            }
        }
        _ => {}
    }
    Ok(())
}

pub(super) async fn membership_changed(state: &AppState, chats: &[Uuid]) {
    if !chats.is_empty() {
        resolve_pending(state, Some(chats)).await;
    }
}

pub async fn finalize_expired_votes(state: &AppState) {
    resolve_pending(state, None).await;
}

async fn resolve_pending(state: &AppState, chats: Option<&[Uuid]>) {
    let mut changed = chats.map(<[Uuid]>::to_vec);
    loop {
        let votes: Vec<VoteRow> = match sqlx::query_as(
            "SELECT id, chat_id, kind, created_by, target_user_id, target_bot_id, target_private, status,
                winning_option_id, expires_at, resolved_at, created_at
             FROM group_votes WHERE status='open' AND
                (($1::uuid[] IS NULL AND expires_at<=NOW()) OR
                 (chat_id=ANY($1) AND kind NOT IN ('change_name','change_avatar')))
             ORDER BY expires_at,id",
        )
        .bind(changed.as_deref())
        .fetch_all(&state.db)
        .await
        {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(code=ApiError::from(e).code, "Vote resolution deferred");
                return;
            }
        };
        let mut next = Vec::new();
        for vote in votes {
            let result = if matches!(vote.kind.as_str(), "change_name" | "change_avatar") {
                finalize_plurality(&state.db, &vote).await
            } else {
                try_resolve_binary_vote(state, vote.chat_id, vote.id).await
            };
            match result {
                Ok(true) => {
                    if matches!(vote.kind.as_str(), "add_member" | "remove_member") {
                        next.push(vote.chat_id);
                    }
                    if let Ok(members) = chat_member_ids(&state.db, vote.chat_id).await {
                        state
                            .ws
                            .broadcast_to(
                                &members,
                                "vote.resolved",
                                serde_json::json!({"vote_id":vote.id,"chat_id":vote.chat_id}),
                            )
                            .await;
                    }
                }
                Err(e) => tracing::warn!(id=%vote.id,code=e.code,"Vote resolution will be retried"),
                Ok(false) => {}
            }
        }
        if next.is_empty() {
            return;
        }
        // A successful removal can itself give another vote a majority.
        changed = Some(next);
    }
}

async fn finalize_plurality(db: &sqlx::PgPool, vote: &VoteRow) -> ApiResult<bool> {
    let mut tx = db.begin().await?;
    sqlx::query("SELECT id FROM chats WHERE id=$1 FOR UPDATE")
        .bind(vote.chat_id)
        .execute(&mut *tx)
        .await?;
    if sqlx::query("SELECT id FROM group_votes WHERE id=$1 AND status='open' AND expires_at<=NOW() FOR UPDATE SKIP LOCKED")
        .bind(vote.id).fetch_optional(&mut *tx).await?.is_none(){return Ok(false)}
    discard_departed_ballots(&mut tx, vote).await?;
    let mut winning = None;
    if matches!(vote.kind.as_str(), "change_name" | "change_avatar") {
        let winner:Option<(Uuid,Option<String>,Option<String>)>=sqlx::query_as(
            "SELECT o.id,o.value_text,o.value_avatar_key FROM group_vote_options o
             JOIN group_vote_ballots b ON b.option_id=o.id AND b.vote_id=o.vote_id
             JOIN chat_members cm ON cm.chat_id=$2 AND cm.user_id=b.user_id AND cm.joined_at<=b.cast_at
             WHERE o.vote_id=$1 GROUP BY o.id ORDER BY COUNT(*) DESC,o.created_at,o.id LIMIT 1")
            .bind(vote.id).bind(vote.chat_id).fetch_optional(&mut *tx).await?;
        if let Some((id, text, avatar)) = winner {
            let (query, value) = if vote.kind == "change_name" {
                (
                    "UPDATE chats SET name=$1,updated_at=NOW() WHERE id=$2 RETURNING id",
                    text,
                )
            } else {
                (
                    "UPDATE chats SET avatar_key=$1,updated_at=NOW() WHERE id=$2 RETURNING id",
                    avatar,
                )
            };
            sqlx::query(query)
                .bind(value.ok_or_else(|| ApiError::vote_invalid("Missing option value"))?)
                .bind(vote.chat_id)
                .fetch_one(&mut *tx)
                .await?;
            winning = Some(id);
        }
    }
    sqlx::query(
        "UPDATE group_votes SET status=$2,winning_option_id=$3,resolved_at=NOW() WHERE id=$1",
    )
    .bind(vote.id)
    .bind(if winning.is_some() {
        "passed"
    } else {
        "expired"
    })
    .bind(winning)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL database in DATABASE_URL"]
    async fn recounts_current_members_on_leave_rejoin_and_expiry() -> ApiResult<()> {
        let pool = sqlx::PgPool::connect(&std::env::var("DATABASE_URL").unwrap()).await?;
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let mut tx = pool.begin().await?;
        let chat = Uuid::now_v7();
        let a = Uuid::now_v7();
        let b = Uuid::now_v7();
        sqlx::query("INSERT INTO chats(id,kind,governance_mode) VALUES ($1,'group','communist')")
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
        let immediate = Uuid::now_v7();
        let deadline = Uuid::now_v7();
        let rejoined = Uuid::now_v7();
        for (vote, user) in [(immediate, a), (deadline, a), (rejoined, b)] {
            sqlx::query(
                "INSERT INTO group_votes(id,chat_id,kind,created_by,target_private,expires_at)
                VALUES($1,$2,'change_privacy',$3,false,now()+interval '1 day')",
            )
            .bind(vote)
            .bind(chat)
            .bind(user)
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "INSERT INTO group_vote_ballots(vote_id,user_id,approve) VALUES($1,$2,true)",
            )
            .bind(vote)
            .bind(user)
            .execute(&mut *tx)
            .await?;
            assert!(resolve_binary_locked(&mut tx, chat, vote).await?.is_none());
        }
        sqlx::query("DELETE FROM chat_members WHERE chat_id=$1 AND user_id=$2")
            .bind(chat)
            .bind(b)
            .execute(&mut *tx)
            .await?;
        assert!(
            resolve_binary_locked(&mut tx, chat, immediate)
                .await?
                .unwrap()
                .1
        );
        assert!(
            resolve_binary_locked(&mut tx, chat, immediate)
                .await?
                .is_none()
        );
        let private: bool = sqlx::query_scalar("SELECT is_private FROM chats WHERE id=$1")
            .bind(chat)
            .fetch_one(&mut *tx)
            .await?;
        assert!(!private);
        sqlx::query("UPDATE group_votes SET expires_at=now()-interval '1 second' WHERE chat_id=$1")
            .bind(chat)
            .execute(&mut *tx)
            .await?;
        assert!(
            resolve_binary_locked(&mut tx, chat, deadline)
                .await?
                .unwrap()
                .1
        );
        sqlx::query(
            "INSERT INTO chat_members(chat_id,user_id,joined_at) VALUES($1,$2,clock_timestamp())",
        )
        .bind(chat)
        .bind(b)
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM users WHERE id=$1")
            .bind(a)
            .execute(&mut *tx)
            .await?;
        assert!(
            !resolve_binary_locked(&mut tx, chat, rejoined)
                .await?
                .unwrap()
                .1
        );
        let status: String = sqlx::query_scalar("SELECT status FROM group_votes WHERE id=$1")
            .bind(rejoined)
            .fetch_one(&mut *tx)
            .await?;
        assert_eq!(status, "expired");
        tx.rollback().await?;
        Ok(())
    }
}
