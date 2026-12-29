use super::{Delivery, Outcome, PushDispatcher};
use sqlx::{PgExecutor, PgPool, Postgres, Transaction};
use std::time::Duration;
use tokio::task::JoinSet;
use uuid::Uuid;

pub async fn queue_message(
    tx: &mut Transaction<'_, Postgres>,
    chat: Uuid,
    message: Uuid,
    priority: &str,
    collapse: Option<&str>,
) -> Result<bool, sqlx::Error> {
    if priority == "silent" {
        return Ok(false);
    }
    if let Some(key) = collapse {
        sqlx::query(
            "DELETE FROM push_queue q USING messages old, messages new
            WHERE q.chat_id=$1 AND q.collapse_key=$2 AND old.id=q.message_id
              AND new.id=$3 AND old.sender_bot_id=new.sender_bot_id",
        )
        .bind(chat)
        .bind(key)
        .bind(message)
        .execute(&mut **tx)
        .await?;
    }
    let queued = sqlx::query(
        "INSERT INTO push_queue(batch_id,device_id,installation_id,chat_id,user_id,
            event,message_id,priority,collapse_key,bypass_mute,next_attempt,expires_at)
         SELECT $1,d.id,d.installation_id,m.chat_id,d.user_id,'message.created',m.id,$4,$5,
            $4='critical' AND COALESCE(b.critical_push,false),
            clock_timestamp()+CASE WHEN $4='critical' THEN interval '0' ELSE interval '1.3 seconds' END,
            clock_timestamp()+interval '24 hours'
         FROM messages m
         JOIN chat_members cm ON cm.chat_id=m.chat_id
         JOIN push_devices d ON d.user_id=cm.user_id
         LEFT JOIN bots b ON b.id=m.sender_bot_id
         WHERE m.chat_id=$2 AND m.id=$3 AND d.transport<>'websocket'
           AND m.sender_user_id IS DISTINCT FROM d.user_id
           AND (cm.muted_until BETWEEN 0 AND EXTRACT(EPOCH FROM clock_timestamp())
                OR ($4='critical' AND b.critical_push))")
        .bind(Uuid::now_v7()).bind(chat).bind(message).bind(priority).bind(collapse)
        .execute(&mut **tx).await?;
    Ok(queued.rows_affected() != 0)
}

pub async fn queue_call(
    tx: &mut Transaction<'_, Postgres>,
    chat: Uuid,
    call: Uuid,
    event: &str,
    actor: Option<Uuid>,
    target: Option<Uuid>,
) -> Result<(), sqlx::Error> {
    // Replace a pending ring when the recipient answers or the caller rings again.
    sqlx::query("DELETE FROM push_queue WHERE call_id=$1 AND ($2::uuid IS NULL OR user_id=$2)")
        .bind(call)
        .bind(target)
        .execute(&mut **tx)
        .await?;
    sqlx::query(
        "INSERT INTO push_queue(batch_id,device_id,installation_id,chat_id,user_id,
            event,call_id,caller_id,expires_at)
         SELECT $1,d.id,d.installation_id,cm.chat_id,d.user_id,$4,$3,$5,
                clock_timestamp()+interval '30 seconds'
         FROM chat_members cm JOIN push_devices d ON d.user_id=cm.user_id
         WHERE cm.chat_id=$2 AND ($6::uuid IS NULL OR d.user_id=$6)
           AND d.transport<>'websocket' AND (d.transport<>'ntfy' OR $4='call.ringing')
           AND ($4<>'call.ringing' OR (d.user_id<>$5 AND
               cm.muted_until BETWEEN 0 AND EXTRACT(EPOCH FROM clock_timestamp()) AND
               NOT EXISTS (SELECT FROM call_participants p
                     WHERE p.call_id=$3 AND p.user_id=d.user_id AND p.left_at IS NULL)))",
    )
    .bind(Uuid::now_v7())
    .bind(chat)
    .bind(call)
    .bind(event)
    .bind(actor)
    .bind(target)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

#[derive(sqlx::FromRow)]
struct Job {
    batch_id: Uuid,
    device_id: Uuid,
    attempts: i32,
}

async fn claim<'e>(db: impl PgExecutor<'e>, slots: i64) -> Result<Vec<Job>, sqlx::Error> {
    // Short leases allow recovery after a crash without holding connections across HTTP calls.
    sqlx::query_as(
        "WITH due AS MATERIALIZED (
            SELECT batch_id,device_id FROM push_queue
            WHERE next_attempt<=statement_timestamp()
            ORDER BY next_attempt LIMIT $1 FOR UPDATE SKIP LOCKED
         )
         UPDATE push_queue q SET attempts=q.attempts+1, next_attempt=clock_timestamp()+interval '20 seconds'
         FROM due WHERE (q.batch_id,q.device_id)=(due.batch_id,due.device_id)
         RETURNING q.batch_id,q.device_id,q.attempts")
    .bind(slots).fetch_all(db).await
}

impl Job {
    async fn load<'e>(&self, db: impl PgExecutor<'e>) -> Result<Option<Delivery>, sqlx::Error> {
        sqlx::query_as(
            "SELECT d.transport,d.endpoint,coalesce(d.installation_id,d.id) AS installation,
              q.chat_id,q.event,coalesce(q.message_id,q.call_id) AS item_id,
              q.priority,q.collapse_key,q.bypass_mute AND COALESCE(b.critical_push,false) AS bypass_mute,
              greatest(1, floor(extract(epoch FROM q.expires_at-statement_timestamp()))::int) AS ttl,
              coalesce(u.display_name,b.name,'System') AS sender, m.sender_bot_id IS NOT NULL AS bot,
              m.title,m.body,m.image_url,m.created_at
             FROM push_queue q
             JOIN chat_members cm ON cm.chat_id=q.chat_id AND cm.user_id=q.user_id
             JOIN push_devices d ON d.user_id=q.user_id AND d.transport<>'websocket' AND
               (d.installation_id=q.installation_id OR
                (q.installation_id IS NULL AND d.installation_id IS NULL AND d.id=q.device_id))
             LEFT JOIN messages m ON m.id=q.message_id AND m.chat_id=q.chat_id
             LEFT JOIN bots b ON b.id=m.sender_bot_id
             LEFT JOIN users u ON u.id=coalesce(m.sender_user_id,q.caller_id)
             LEFT JOIN calls c ON c.id=q.call_id AND c.chat_id=q.chat_id
             WHERE q.batch_id=$1 AND q.device_id=$2 AND q.attempts=$3
               AND q.expires_at>statement_timestamp()
               AND (q.event IN ('call.answered','call.ended')
                    OR cm.muted_until BETWEEN 0 AND EXTRACT(EPOCH FROM statement_timestamp())
                    OR (q.bypass_mute AND b.critical_push))
               AND CASE q.event
                 WHEN 'message.created' THEN m.created_at>cm.last_read_at
                   AND (cm.cleared_at IS NULL OR m.created_at>cm.cleared_at)
                   AND (u.id IS NOT NULL OR b.id IS NOT NULL)
                 WHEN 'call.ringing' THEN c.active
                   AND EXISTS (SELECT FROM call_participants p
                     WHERE p.call_id=c.id AND p.user_id=q.caller_id AND p.left_at IS NULL)
                   AND NOT EXISTS (SELECT FROM call_participants p
                     WHERE p.call_id=c.id AND p.user_id=q.user_id AND p.left_at IS NULL)
                 WHEN 'call.answered' THEN c.active
                 WHEN 'call.ended' THEN NOT c.active
               END")
            .bind(self.batch_id).bind(self.device_id).bind(self.attempts)
            .fetch_optional(db).await
    }

    async fn finish<'e>(
        &self,
        db: impl PgExecutor<'e>,
        outcome: Outcome,
    ) -> Result<(), sqlx::Error> {
        let query = match outcome {
            Outcome::Done => {
                "DELETE FROM push_queue WHERE batch_id=$1 AND device_id=$2 AND attempts=$3"
            }
            Outcome::Retry(_) => {
                "UPDATE push_queue SET next_attempt=least(expires_at,
                       clock_timestamp()+make_interval(secs=>$4::int))
                     WHERE batch_id=$1 AND device_id=$2 AND attempts=$3"
            }
        };
        let mut query = sqlx::query(query)
            .bind(self.batch_id)
            .bind(self.device_id)
            .bind(self.attempts);
        if let Outcome::Retry(after) = outcome {
            let seconds = (1_i32 << self.attempts.clamp(1, 10)).min(900).max(after);
            query = query.bind(seconds);
        }
        query.execute(db).await?;
        Ok(())
    }

    async fn process(self, push: PushDispatcher, pool: PgPool) {
        let outcome = match self.load(&pool).await {
            Ok(Some(delivery)) => {
                let limit = Duration::from_secs(delivery.ttl.min(17) as u64);
                tokio::time::timeout(limit, push.deliver(&delivery)).await.unwrap_or_else(|_| {
                    tracing::warn!(transport=%delivery.transport, "[SEIKA-SRV-6004] Push delivery timed out");
                    Outcome::Retry(0)
                })
            }
            Ok(None) => Outcome::Done,
            Err(_) => {
                tracing::warn!("[SEIKA-SRV-6002] Could not query push installation");
                Outcome::Retry(0)
            }
        };
        if self.finish(&pool, outcome).await.is_err() {
            tracing::warn!("[SEIKA-SRV-6006] Could not record push result");
        }
    }
}

impl PushDispatcher {
    pub async fn run(self, pool: PgPool) {
        let mut active = JoinSet::new();
        loop {
            let slots = 12 - active.len();
            match claim(&pool, slots as i64).await {
                Ok(jobs) => {
                    for job in jobs {
                        active.spawn(job.process(self.clone(), pool.clone()));
                    }
                    if active.len() == 12 {
                        active.join_next().await;
                    } else {
                        tokio::time::sleep(Duration::from_millis(250)).await;
                    }
                    while active.try_join_next().is_some() {}
                }
                Err(_) => {
                    tracing::warn!("[SEIKA-SRV-6005] Could not reserve push deliveries");
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, http::StatusCode, routing::post};

    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL database in DATABASE_URL"]
    async fn redelivery_uses_current_message_and_registration() -> Result<(), sqlx::Error> {
        let db = PgPool::connect(&std::env::var("DATABASE_URL").unwrap()).await?;
        sqlx::migrate!("./migrations").run(&db).await?;
        let mut tx = db.begin().await?;
        let [chat, sender, viewer, message, device, installation, call] =
            std::array::from_fn(|_| Uuid::now_v7());
        sqlx::query("INSERT INTO chats(id,kind,governance_mode) VALUES($1,'direct','direct')")
            .bind(chat)
            .execute(&mut *tx)
            .await?;
        for user in [sender, viewer] {
            sqlx::query(
                "INSERT INTO users(id,username,display_name,password_hash,totp_secret,gender)
                    VALUES ($1,$2,'test','','','other')",
            )
            .bind(user)
            .bind(user.to_string())
            .execute(&mut *tx)
            .await?;
            sqlx::query("INSERT INTO chat_members(chat_id,user_id,last_read_at) VALUES($1,$2,to_timestamp(0))")
                 .bind(chat).bind(user).execute(&mut *tx).await?;
        }
        sqlx::query(
            "INSERT INTO push_devices(id,user_id,installation_id,transport,endpoint)
                 VALUES($1,$2,$3,'ntfy','offline')",
        )
        .bind(device)
        .bind(viewer)
        .bind(installation)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO messages(id,chat_id,sender_user_id,body) VALUES($1,$2,$3,'original')",
        )
        .bind(message)
        .bind(chat)
        .bind(sender)
        .execute(&mut *tx)
        .await?;
        assert!(!queue_message(&mut tx, chat, message, "silent", None).await?);
        assert!(queue_message(&mut tx, chat, message, "normal", None).await?);
        async fn due(tx: &mut Transaction<'_, Postgres>, chat: Uuid) -> Result<Job, sqlx::Error> {
            sqlx::query("UPDATE push_queue SET next_attempt=to_timestamp(0) WHERE chat_id=$1")
                .bind(chat)
                .execute(&mut **tx)
                .await?;
            Ok(claim(&mut **tx, 1).await?.pop().unwrap())
        }
        let job = due(&mut tx, chat).await?;
        sqlx::query("UPDATE messages SET body='new [box]secret[/hide]' WHERE id=$1")
            .bind(message)
            .execute(&mut *tx)
            .await?;
        let delivery = job.load(&mut *tx).await?.unwrap();
        assert_eq!(delivery.preview().1, "new Hidden");
        assert_eq!(delivery.data()["installation"], installation.to_string());
        assert!(delivery.data()["created_at"].is_string());
        assert!(delivery.data().get("body").is_none());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let push = PushDispatcher {
            http: reqwest::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(2))
                .build()
                .unwrap(),
            ntfy_url: Some(base),
            ntfy_token: None,
            firebase: None,
            distributors: vec![],
        };
        let app = Router::new()
            .route(
                "/offline",
                post(|| async { (StatusCode::SERVICE_UNAVAILABLE, [("Retry-After", "8")]) }),
            )
            .route(
                "/online",
                post(|body: String| async move {
                    if body.starts_with("corrected (chat:") {
                        StatusCode::OK
                    } else {
                        StatusCode::INTERNAL_SERVER_ERROR
                    }
                }),
            );
        let service = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let outcome = push.deliver(&delivery).await;
        assert_eq!(outcome, Outcome::Retry(8));
        job.finish(&mut *tx, outcome).await?;
        let delayed: bool = sqlx::query_scalar(
            "SELECT next_attempt>clock_timestamp()+interval '5 seconds'
            FROM push_queue WHERE chat_id=$1",
        )
        .bind(chat)
        .fetch_one(&mut *tx)
        .await?;
        assert!(delayed);
        sqlx::query("UPDATE push_devices SET id=$2,endpoint='online' WHERE id=$1")
            .bind(device)
            .bind(Uuid::now_v7())
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE messages SET body='corrected' WHERE id=$1")
            .bind(message)
            .execute(&mut *tx)
            .await?;
        let retry = due(&mut tx, chat).await?;
        job.finish(&mut *tx, Outcome::Done).await?;
        let fresh = retry.load(&mut *tx).await?.unwrap();
        assert_eq!(fresh.endpoint, "online");
        assert_eq!(push.deliver(&fresh).await, Outcome::Done);
        service.abort();
        let _ = service.await;
        sqlx::query("UPDATE chat_members SET muted_until=-1 WHERE chat_id=$1")
            .bind(chat)
            .execute(&mut *tx)
            .await?;
        assert!(retry.load(&mut *tx).await?.is_none());
        sqlx::query(
            "UPDATE chat_members SET muted_until=0,last_read_at=clock_timestamp() WHERE chat_id=$1",
        )
        .bind(chat)
        .execute(&mut *tx)
        .await?;
        assert!(retry.load(&mut *tx).await?.is_none());
        sqlx::query("DELETE FROM messages WHERE id=$1")
            .bind(message)
            .execute(&mut *tx)
            .await?;
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM push_queue WHERE chat_id=$1")
            .bind(chat)
            .fetch_one(&mut *tx)
            .await?;
        assert_eq!(count, 0);

        sqlx::query("INSERT INTO calls(id,chat_id,room_name,e2ee_key_b64,started_by) VALUES($1,$2,$3,'',$4)")
             .bind(call).bind(chat).bind(call.to_string()).bind(sender).execute(&mut *tx).await?;
        sqlx::query("INSERT INTO call_participants(call_id,user_id) VALUES($1,$2)")
            .bind(call)
            .bind(sender)
            .execute(&mut *tx)
            .await?;
        queue_call(&mut tx, chat, call, "call.ringing", Some(sender), None).await?;
        let ringing = due(&mut tx, chat).await?;
        assert!(ringing.load(&mut *tx).await?.is_some());
        sqlx::query("UPDATE calls SET active=false WHERE id=$1")
            .bind(call)
            .execute(&mut *tx)
            .await?;
        assert!(ringing.load(&mut *tx).await?.is_none());
        tx.rollback().await
    }
}
