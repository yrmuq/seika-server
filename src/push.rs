use crate::routes::bots::plain_push_preview;
use chrono::Utc;
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use reqwest::{Client, redirect::Policy};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::sync::Mutex;
use uuid::Uuid;

mod queue;
pub use queue::{queue_call, queue_message};

#[derive(Deserialize)]
struct Firebase {
    project_id: String,
    client_email: String,
    private_key: String,
    app_id: String,
    api_key: String,
    sender_id: String,
    #[serde(default)]
    dev_app_id: Option<String>,
    #[serde(skip)]
    token: Mutex<Option<(i64, String)>>,
}
impl Firebase {
    async fn access_token(&self, http: &Client) -> Option<String> {
        let mut token = self.token.lock().await;
        let now = Utc::now().timestamp();
        if let Some((until, t)) = token.as_ref()
            && *until > now + 90
        {
            return Some(t.clone());
        }
        const AUTH: &str = "https://oauth2.googleapis.com/token";
        let assertion=jsonwebtoken::encode(&Header::new(Algorithm::RS256),&json!({
            "iss":self.client_email,"scope":"https://www.googleapis.com/auth/firebase.messaging","aud":AUTH,"iat":now,"exp":now+3600
        }),&EncodingKey::from_rsa_pem(self.private_key.as_bytes()).ok()?).ok()?;
        let data = http
            .post(AUTH)
            .form(&[
                ("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"),
                ("assertion", &assertion),
            ])
            .send()
            .await
            .ok()?
            .error_for_status()
            .ok()?
            .json::<Value>()
            .await
            .ok()?;
        let value = data["access_token"].as_str()?.to_owned();
        *token = Some((now + data["expires_in"].as_i64()?, value.clone()));
        Some(value)
    }
    fn public(&self) -> Value {
        json!({"app_id":self.app_id,"dev_app_id":self.dev_app_id,"api_key":self.api_key,"sender_id":self.sender_id,"project_id":self.project_id})
    }
}

#[derive(Clone)]
pub struct PushDispatcher {
    http: Client,
    ntfy_url: Option<String>,
    ntfy_token: Option<String>,
    firebase: Option<Arc<Firebase>>,
    distributors: Vec<url::Url>,
}

#[derive(sqlx::FromRow)]
struct Delivery {
    transport: String,
    endpoint: String,
    installation: Uuid,
    event: String,
    chat_id: Uuid,
    item_id: Uuid,
    created_at: Option<chrono::DateTime<Utc>>,
    priority: String,
    collapse_key: Option<String>,
    bypass_mute: bool,
    ttl: i32,
    sender: String,
    bot: bool,
    title: Option<String>,
    body: Option<String>,
    image_url: Option<String>,
}

#[derive(Debug, PartialEq)]
enum Outcome {
    Done,
    Retry(i32),
}

impl Delivery {
    fn preview(&self) -> (String, String) {
        if self.event == "call.ringing" {
            return (
                "Incoming Seika Call".into(),
                format!("{} is calling", self.sender),
            );
        }
        let title = self.title.as_deref().unwrap_or_default();
        let body = plain_push_preview(self.body.as_deref().unwrap_or_default(), title);
        let heading = if self.bot && !title.is_empty() {
            format!("{}: {}", self.sender, plain_push_preview(title, ""))
        } else {
            self.sender.clone()
        };
        (heading, body)
    }

    fn data(&self) -> Value {
        let mut data =
            json!({"event":self.event,"chat_id":self.chat_id,"installation":self.installation});
        data[if self.event == "message.created" {
            "message_id"
        } else {
            "call_id"
        }] = json!(self.item_id);
        if let Some(at) = self.created_at {
            data["created_at"] = json!(at);
        }
        if self.priority != "normal" {
            data["priority"] = json!(self.priority);
        }
        if self.bot {
            let (title, body) = self.preview();
            data["title"] = json!(title);
            data["body"] = json!(body);
            if let Some(img) = &self.image_url {
                data["image_url"] = json!(img);
            }
        }
        if self.bypass_mute {
            data["bypass_mute"] = json!("true");
        }
        if let Some(k) = &self.collapse_key {
            data["collapse"] = json!(k);
        }
        data
    }
}

impl PushDispatcher {
    pub fn new(ntfy_url: Option<String>, ntfy_token: Option<String>) -> Self {
        let firebase = std::env::var("FCM_CONFIG_FILE")
            .ok()
            .filter(|v| !v.is_empty())
            .and_then(|path| {
                let f = std::fs::read(path)
                    .ok()
                    .and_then(|b| serde_json::from_slice::<Firebase>(&b).ok())
                    .filter(|f| EncodingKey::from_rsa_pem(f.private_key.as_bytes()).is_ok());
                if f.is_none() {
                    tracing::warn!("[SEIKA-SRV-6001] Invalid Firebase configuration");
                }
                f.map(Arc::new)
            });
        let distributors = std::env::var("UNIFIEDPUSH_BASES")
            .unwrap_or_default()
            .split(',')
            .filter_map(|s| url::Url::parse(s.trim()).ok())
            .filter(|u| u.scheme() == "https" && u.has_host())
            .collect();
        Self {
            http: Client::builder()
                .redirect(Policy::none())
                .timeout(Duration::from_secs(8))
                .build()
                .expect("HTTP client"),
            ntfy_url,
            ntfy_token,
            firebase,
            distributors,
        }
    }
    pub fn public_config(&self) -> Option<Value> {
        self.firebase.as_ref().map(|f| f.public())
    }
    pub fn modes(&self) -> Vec<&'static str> {
        let mut v = vec!["websocket"];
        if self.ntfy_url.is_some() {
            v.push("ntfy")
        }
        if !self.distributors.is_empty() {
            v.push("unifiedpush")
        }
        if self.firebase.is_some() {
            v.push("firebase")
        }
        v
    }
    pub fn accepts(&self, mode: &str, endpoint: &str) -> bool {
        if !self.modes().contains(&mode) {
            return false;
        }
        match mode {
            "ntfy" => {
                endpoint.len() <= 128
                    && endpoint
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
            }
            "unifiedpush" => url::Url::parse(endpoint).ok().is_some_and(|url| {
                url.username().is_empty()
                    && url.password().is_none()
                    && url.fragment().is_none()
                    && self.distributors.iter().any(|base| {
                        base.origin() == url.origin()
                            && url
                                .path()
                                .starts_with(&format!("{}/", base.path().trim_end_matches('/')))
                    })
            }),
            _ => true,
        }
    }

    async fn deliver(&self, item: &Delivery) -> Outcome {
        if !self.accepts(&item.transport, &item.endpoint) {
            return Outcome::Done;
        }
        let message = item.event == "message.created";
        let critical = item.priority == "critical";
        let high = critical || item.priority == "high";
        let priority = if !message || high { "high" } else { "normal" };
        let request = match item.transport.as_str() {
            "ntfy" => {
                let Some(base) = &self.ntfy_url else {
                    return Outcome::Done;
                };
                if !message && item.event != "call.ringing" {
                    return Outcome::Done;
                }
                let (title, body) = item.preview();
                let ntfy_prio = if !message || critical {
                    "5"
                } else if high {
                    "4"
                } else {
                    "3"
                };
                let mut r = self
                    .http
                    .post(format!("{}/{}", base.trim_end_matches('/'), item.endpoint))
                    .header("Title", title.replace(char::is_control, " "))
                    .header("Priority", ntfy_prio)
                    .header("Tags", item.event.as_str())
                    .body(format!("{body} (chat:{})", item.chat_id));
                if let Some(img) = &item.image_url {
                    r = r.header("Attach", img);
                }
                if let Some(t) = &self.ntfy_token {
                    r = r.bearer_auth(t)
                }
                r
            }
            "unifiedpush" => self
                .http
                .post(&item.endpoint)
                .header("TTL", item.ttl.to_string())
                .header("Urgency", priority)
                .header("Content-Type", "application/octet-stream")
                .body(item.data().to_string()),
            "firebase" => {
                let Some(f) = &self.firebase else {
                    return Outcome::Done;
                };
                let Some(token) = f.access_token(&self.http).await else {
                    tracing::warn!("[SEIKA-SRV-6003] FCM authorization failed");
                    return Outcome::Retry(0);
                };
                let mut android = json!({"priority":priority,"ttl":format!("{}s",item.ttl)});
                if let Some(k) = &item.collapse_key {
                    android["collapse_key"] = json!(k);
                }
                self.http.post(format!("https://fcm.googleapis.com/v1/projects/{}/messages:send",f.project_id))
                    .bearer_auth(token)
                    .json(&json!({"message":{"token":item.endpoint,"data":item.data(),"android":android}}))
            }
            _ => return Outcome::Done,
        };
        let response = request.send().await;
        if response.as_ref().is_ok_and(|r| r.status().is_success()) {
            return Outcome::Done;
        }
        tracing::warn!(transport=%item.transport,"[SEIKA-SRV-6004] Push delivery failed");
        match response {
            Ok(r)
                if r.status().is_server_error()
                    || matches!(r.status().as_u16(), 408 | 425 | 429) =>
            {
                let after = r
                    .headers()
                    .get("Retry-After")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.parse::<i32>().ok())
                    .unwrap_or_default();
                Outcome::Retry(after)
            }
            Ok(r) if r.status().as_u16() == 401 && item.transport == "firebase" => {
                if let Some(f) = &self.firebase {
                    *f.token.lock().await = None;
                }
                Outcome::Retry(0)
            }
            Err(e) if !e.is_builder() => Outcome::Retry(0),
            _ => Outcome::Done,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn restrict_push_destinations() {
        let mut p = PushDispatcher::new(Some("https://ntfy.invalid".into()), None);
        p.distributors = vec!["https://push.invalid/up".parse().unwrap()];
        assert!(p.accepts("unifiedpush", "https://push.invalid/up/instance?up=1"));
        for endpoint in [
            "https://push.invalid.evil/up/x",
            "https://push.invalid/updates",
            "http://push.invalid/up/x",
            "https://push.invalid/up/../admin",
        ] {
            assert!(!p.accepts("unifiedpush", endpoint));
        }
        assert!(!p.accepts("ntfy", "../private"));
    }
}
