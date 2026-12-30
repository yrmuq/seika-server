use axum::{Json, extract::State};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::errors::{ApiError, ApiResult};
use crate::state::{AppState, AuthenticatedUser};

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Action {
    Mute { seconds: i64 },
    Unread,
    Open,
    Delete,
}

#[derive(Deserialize)]
pub(super) struct Batch {
    chat_ids: Vec<Uuid>,
    #[serde(flatten)]
    action: Action,
}

#[derive(sqlx::FromRow)]
struct Target {
    id: Uuid,
    kind: String,
    owner_id: Option<Uuid>,
    governance_mode: String,
    visible_through: Option<chrono::DateTime<chrono::Utc>>,
}

pub(super) async fn apply(
    State(state): State<AppState>,
    AuthenticatedUser(auth): AuthenticatedUser,
    Json(mut req): Json<Batch>,
) -> ApiResult<Json<Value>> {
    req.chat_ids.sort_unstable();
    req.chat_ids.dedup();
    let mut tx = state.db.begin().await?;
    let (action, left) = apply_locked(&mut tx, auth.id, &req.chat_ids, &req.action).await?;
    tx.commit().await?;
    if !left.is_empty() {
        let changed: Vec<_> = left.iter().map(|(chat, _)| *chat).collect();
        super::votes::membership_changed(&state, &changed).await;
    }
    for (chat, peers) in left {
        state
            .ws
            .broadcast_to(
                &peers,
                "chat.member_left",
                json!({"chat_id":chat,"user_id":auth.id}),
            )
            .await;
    }
    let mut event = json!({"chat_ids":req.chat_ids,"action":action});
    if let Action::Mute { seconds } = req.action {
        event["seconds"] = json!(seconds);
    }
    state
        .ws
        .broadcast_to(&[auth.id], "chat.preferences", event.clone())
        .await;
    Ok(Json(event))
}

async fn apply_locked(
    tx: &mut sqlx::PgConnection,
    user: Uuid,
    ids: &[Uuid],
    action: &Action,
) -> ApiResult<(&'static str, Vec<(Uuid, Vec<Uuid>)>)> {
    if ids.is_empty() {
        return Err(ApiError::validation("Select at least one chat"));
    }
    let rows = sqlx::query_as::<_, Target>(
        "SELECT c.id,c.kind,c.owner_id,c.governance_mode,
            CASE WHEN $3 AND c.kind='direct' THEN
              (SELECT max(created_at) FROM messages WHERE chat_id=c.id) END AS visible_through
         FROM chats c
         JOIN chat_members m ON m.chat_id=c.id AND m.user_id=$1
         WHERE c.id=ANY($2) ORDER BY c.id FOR UPDATE OF c,m",
    )
    .bind(user)
    .bind(ids)
    .bind(matches!(action, Action::Delete))
    .fetch_all(&mut *tx)
    .await?;
    if rows.len() != ids.len() {
        return Err(ApiError::forbidden(
            "Chat membership required for every selected chat",
        ));
    }
    let mut left = Vec::new();
    let action = match *action {
        Action::Mute { seconds } => {
            if !matches!(seconds, -1 | 0 | 3600 | 28800 | 86400) {
                return Err(ApiError::validation("Invalid mute duration"));
            }
            let until = if seconds > 0 {
                chrono::Utc::now().timestamp() + seconds
            } else {
                seconds
            };
            sqlx::query(
                "UPDATE chat_members SET muted_until=$3 WHERE user_id=$1 AND chat_id=ANY($2)",
            )
            .bind(user)
            .bind(ids)
            .bind(until)
            .execute(&mut *tx)
            .await?;
            "mute"
        }
        Action::Unread => {
            sqlx::query(
                "UPDATE chat_members SET manual_unread=TRUE WHERE user_id=$1 AND chat_id=ANY($2)",
            )
            .bind(user)
            .bind(ids)
            .execute(&mut *tx)
            .await?;
            "unread"
        }
        Action::Open => {
            sqlx::query(
                "UPDATE chat_members SET manual_unread=FALSE WHERE user_id=$1 AND chat_id=ANY($2)",
            )
            .bind(user)
            .bind(ids)
            .execute(&mut *tx)
            .await?;
            "open"
        }
        Action::Delete => {
            let active: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT FROM call_participants p JOIN calls c ON p.call_id=c.id
                    WHERE p.user_id=$1 AND c.chat_id=ANY($2) AND c.active AND p.left_at IS NULL)",
            )
            .bind(user)
            .bind(ids)
            .fetch_one(&mut *tx)
            .await?;
            if active {
                return Err(ApiError::call_error(
                    "Leave the active call before deleting this chat",
                ));
            }
            for chat in rows {
                if chat.kind == "direct" {
                    // The statement that locked the chat saw only already committed messages.
                    sqlx::query(
                        "UPDATE chat_members SET manual_unread=FALSE,
                        cleared_at=GREATEST(cleared_at,$3,'epoch'::timestamptz),hidden=TRUE
                        WHERE user_id=$1 AND chat_id=$2",
                    )
                    .bind(user)
                    .bind(chat.id)
                    .bind(chat.visible_through)
                    .execute(&mut *tx)
                    .await?;
                    continue;
                }
                let peers: Vec<Uuid> = sqlx::query_scalar(
                    "SELECT user_id FROM chat_members WHERE chat_id=$1 AND user_id<>$2 FOR UPDATE",
                )
                .bind(chat.id)
                .bind(user)
                .fetch_all(&mut *tx)
                .await?;
                if peers.is_empty() {
                    super::chats::delete_locked(tx, chat.id).await?;
                } else {
                    if chat.governance_mode == "owner" && chat.owner_id == Some(user) {
                        return Err(ApiError::invalid_governance(
                            "Transfer group ownership before leaving",
                        ));
                    }
                    sqlx::query("DELETE FROM chat_members WHERE chat_id=$1 AND user_id=$2")
                        .bind(chat.id)
                        .bind(user)
                        .execute(&mut *tx)
                        .await?;
                    left.push((chat.id, peers));
                }
            }
            "delete"
        }
    };
    Ok((action, left))
}

pub(super) async fn ring_targets(
    db: impl sqlx::PgExecutor<'_>,
    chat: Uuid,
    targets: &[Uuid],
) -> ApiResult<Vec<Uuid>> {
    Ok(sqlx::query_scalar(
        "SELECT user_id FROM chat_members WHERE chat_id=$1 AND user_id=ANY($2)
        AND muted_until BETWEEN 0 AND EXTRACT(EPOCH FROM NOW())",
    )
    .bind(chat)
    .bind(targets)
    .fetch_all(db)
    .await?)
}

// A reply or a later edit must not bring back history a recipient has cleared.
pub(super) async fn broadcast_message(
    state: &AppState,
    members: &[Uuid],
    event: &str,
    mut payload: Value,
) -> ApiResult<()> {
    let id: Uuid = serde_json::from_value(payload["id"].clone())
        .map_err(|_| ApiError::validation("Missing message ID"))?;
    let restricted: Vec<(Uuid, bool)> = sqlx::query_as(
        "SELECT cm.user_id, m.created_at <= cm.cleared_at
         FROM messages m JOIN chat_members cm ON cm.chat_id=m.chat_id
         LEFT JOIN messages q ON q.id=m.reply AND q.chat_id=m.chat_id
         WHERE m.id=$1 AND cm.cleared_at IS NOT NULL AND cm.user_id=ANY($2)
           AND (m.created_at <= cm.cleared_at OR q.created_at <= cm.cleared_at)",
    )
    .bind(id)
    .bind(members)
    .fetch_all(&state.db)
    .await?;
    if restricted.is_empty() {
        state.ws.broadcast_to(members, event, payload).await;
    } else {
        let normal: Vec<_> = members
            .iter()
            .copied()
            .filter(|id| !restricted.iter().any(|(u, _)| u == id))
            .collect();
        state.ws.broadcast_to(&normal, event, payload.clone()).await;
        let redacted: Vec<_> = restricted
            .into_iter()
            .filter_map(|(id, hide)| (!hide).then_some(id))
            .collect();
        if !redacted.is_empty() {
            payload["quote"] = Value::Null;
            payload["reply"] = Value::Null;
            state.ws.broadcast_to(&redacted, event, payload).await;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn chat_action_wire_format() {
        let parse = |v| serde_json::from_value::<Batch>(v);
        let id = Uuid::nil();
        let batch = parse(json!({"chat_ids":[id],"action":"mute","seconds":-1})).unwrap();
        assert!(matches!(batch.action, Action::Mute { seconds: -1 }));
        for action in ["unread", "open", "delete"] {
            assert!(parse(json!({"chat_ids":[id],"action":action})).is_ok());
        }
        assert!(parse(json!({"chat_ids":[id],"action":"mute"})).is_err());
    }

    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL database in DATABASE_URL"]
    async fn private_actions_preserve_peer_history_and_receipts() {
        let pool = sqlx::PgPool::connect(&std::env::var("DATABASE_URL").unwrap())
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let mut tx = pool.begin().await.unwrap();
        let chat = Uuid::now_v7();
        let a = Uuid::now_v7();
        let b = Uuid::now_v7();
        sqlx::query("INSERT INTO chats(id,kind,governance_mode) VALUES ($1,'direct','direct')")
            .bind(chat)
            .execute(&mut *tx)
            .await
            .unwrap();
        for user in [a, b] {
            sqlx::query("INSERT INTO users(id,username,display_name,password_hash,totp_secret,gender) VALUES ($1,$2,'test','','','other')")
              .bind(user).bind(user.to_string()).execute(&mut *tx).await.unwrap();
            sqlx::query("INSERT INTO chat_members(chat_id,user_id,last_read_at) VALUES ($1,$2,to_timestamp(1))")
              .bind(chat).bind(user).execute(&mut *tx).await.unwrap();
        }
        let old = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO messages(id, chat_id, sender_user_id, body) VALUES($1,$2,$3,'old')",
        )
        .bind(old)
        .bind(chat)
        .bind(b)
        .execute(&mut *tx)
        .await
        .unwrap();
        assert!(
            apply_locked(&mut tx, a, &[chat, Uuid::now_v7()], &Action::Delete)
                .await
                .is_err()
        );
        apply_locked(&mut tx, a, &[chat], &Action::Mute { seconds: -1 })
            .await
            .unwrap();
        assert_eq!(
            ring_targets(&mut *tx, chat, &[a, b]).await.unwrap(),
            vec![b]
        );
        apply_locked(&mut tx, a, &[chat], &Action::Unread)
            .await
            .unwrap();
        let marked:bool=sqlx::query_scalar("SELECT manual_unread AND last_read_at=to_timestamp(1) AND NOT hidden FROM chat_members WHERE user_id=$1 AND chat_id=$2").bind(a).bind(chat).fetch_one(&mut *tx).await.unwrap();
        assert!(marked);
        apply_locked(&mut tx, a, &[chat], &Action::Delete)
            .await
            .unwrap();
        sqlx::query("INSERT INTO messages(id,chat_id,sender_user_id,body,reply,created_at) VALUES($1,$2,$3,'new',$4,clock_timestamp()+interval '1 second')")
            .bind(Uuid::now_v7()).bind(chat).bind(b).bind(old).execute(&mut *tx).await.unwrap();
        use sqlx::Row;
        for (viewer, expected) in [(a, 1), (b, 2)] {
            let rows = sqlx::query(include_str!("messages.sql"))
                .bind(chat)
                .bind(None::<Uuid>)
                .bind(None::<Uuid>)
                .bind(100_i64)
                .bind(viewer)
                .fetch_all(&mut *tx)
                .await
                .unwrap();
            assert_eq!(rows.len(), expected);
            assert_eq!(
                rows[0].get::<Option<Value>, _>("quote").is_some(),
                viewer == b
            );
        }
        tx.rollback().await.unwrap();
    }
}
