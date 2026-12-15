use reqwest::Client;
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

#[derive(Clone)]
pub struct PushDispatcher {
    http: Client,
    ntfy_url: Option<String>,
    ntfy_token: Option<String>,
    fcm_server_key: Option<String>,
}

#[derive(sqlx::FromRow)]
struct DeviceRow {
    transport: String,
    endpoint: String,
}

impl PushDispatcher {
    pub fn new(
        ntfy_url: Option<String>,
        ntfy_token: Option<String>,
        fcm_server_key: Option<String>,
    ) -> Self {
        Self {
            http: Client::new(),
            ntfy_url,
            ntfy_token,
            fcm_server_key,
        }
    }

    pub async fn notify_users(
        &self,
        pool: &PgPool,
        user_ids: &[Uuid],
        title: &str,
        body: &str,
        event_type: &str,
        chat_id: Uuid,
    ) {
        if user_ids.is_empty() {
            return;
        }
        let rows: Vec<DeviceRow> = match sqlx::query_as(
            "SELECT transport, endpoint FROM push_devices WHERE user_id = ANY($1)",
        )
        .bind(user_ids)
        .fetch_all(pool)
        .await
        {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(error = %e, "failed to load push devices");
                return;
            }
        };

        for dev in rows {
            match dev.transport.as_str() {
                "ntfy" => self.send_ntfy(&dev.endpoint, title, body, event_type, chat_id).await,
                "firebase" => self.send_fcm(&dev.endpoint, title, body, event_type, chat_id).await,
                _ => {} // websocket delivery is handled directly by WsHub
            }
        }
    }

    async fn send_ntfy(
        &self,
        topic: &str,
        title: &str,
        body: &str,
        event_type: &str,
        chat_id: Uuid,
    ) {
        let Some(base) = &self.ntfy_url else {
            return;
        };
        let url = format!(
            "{}/{}",
            base.trim_end_matches('/'),
            topic.trim_start_matches('/')
        );
        let mut req = self
            .http
            .post(&url)
            .header("Title", title)
            .header("Priority", if event_type == "call.ringing" { "5" } else { "3" })
            .header("Tags", event_type)
            .body(format!("{body} (chat:{chat_id})"));
        if let Some(tok) = &self.ntfy_token {
            req = req.bearer_auth(tok);
        }
        if let Err(e) = req.send().await {
            tracing::warn!(error = %e, "ntfy push delivery failed");
        }
    }

    async fn send_fcm(
        &self,
        token: &str,
        title: &str,
        body: &str,
        event_type: &str,
        chat_id: Uuid,
    ) {
        let Some(key) = &self.fcm_server_key else {
            return;
        };
        let payload = json!({
            "to": token,
            "priority": "high",
            "notification": {
                "title": title,
                "body": body
            },
            "data": {
                "event": event_type,
                "chat_id": chat_id.to_string()
            }
        });
        let res = self
            .http
            .post("https://fcm.googleapis.com/fcm/send")
            .header("Authorization", format!("key={key}"))
            .json(&payload)
            .send()
            .await;
        if let Err(e) = res {
            tracing::warn!(error = %e, "fcm push delivery failed");
        }
    }
}
