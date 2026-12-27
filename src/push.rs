use chrono::Utc;
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use reqwest::{Client, redirect::Policy};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;
use std::{sync::Arc, time::Duration};
use tokio::sync::Mutex;
use uuid::Uuid;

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

#[derive(Debug, Clone, Default)]
pub struct PushOptions<'a> {
    pub priority: &'a str,
    pub title: Option<&'a str>,
    pub body: Option<&'a str>,
    pub image_url: Option<&'a str>,
    pub collapse: Option<&'a str>,
    pub bypass_mute: bool,
}

#[derive(sqlx::FromRow)]
struct DeviceRow {
    id: Uuid,
    transport: String,
    endpoint: String,
    installation_id: Option<Uuid>,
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

    pub async fn notify_users(
        &self,
        pool: &PgPool,
        users: &[Uuid],
        event: &str,
        chat: Uuid,
        id: Uuid,
        legacy: Option<(&str, &str)>,
    ) {
        self.notify_users_with(pool, users, event, chat, id, legacy, PushOptions::default())
            .await;
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn notify_users_with(
        &self,
        pool: &PgPool,
        users: &[Uuid],
        event: &str,
        chat: Uuid,
        id: Uuid,
        legacy: Option<(&str, &str)>,
        opts: PushOptions<'_>,
    ) {
        if users.is_empty() || opts.priority == "silent" {
            return;
        }
        let message = event == "message.created";
        let critical = opts.priority == "critical";
        let high = critical || opts.priority == "high";
        if message && !critical {
            tokio::time::sleep(Duration::from_millis(1300)).await;
        }
        let devices=sqlx::query_as::<_,DeviceRow>("SELECT d.id,d.transport,d.endpoint,d.installation_id FROM push_devices d
            JOIN chat_members c ON c.user_id=d.user_id AND c.chat_id=$2
            WHERE d.user_id=ANY($1) AND d.transport <> 'websocket'
            AND (NOT $5 OR $6 OR c.muted_until BETWEEN 0 AND EXTRACT(EPOCH FROM NOW()))
            AND (NOT $3 OR EXISTS (SELECT 1 FROM messages m WHERE m.chat_id=c.chat_id AND m.id=$4 AND (c.cleared_at IS NULL OR m.created_at>c.cleared_at) AND (c.last_read_at IS NULL OR c.last_read_at<m.created_at)))")
            .bind(users).bind(chat).bind(message).bind(id).bind(message || event=="call.ringing").bind(opts.bypass_mute).fetch_all(pool).await;
        let Ok(devices) = devices else {
            tracing::warn!("[SEIKA-SRV-6002] Could not query push devices");
            return;
        };
        use futures_util::{StreamExt, stream};
        stream::iter(devices).for_each_concurrent(12,|device|async move{
            if !self.accepts(&device.transport,&device.endpoint){return}
            let mut data=json!({"event":event,"chat_id":chat,"installation":device.installation_id.unwrap_or(device.id)});
            data[if message{"message_id"}else{"call_id"}]=json!(id);
            if !opts.priority.is_empty() && opts.priority != "normal" {
                data["priority"] = json!(opts.priority);
            }
            if let Some(t) = opts.title {
                data["title"] = json!(t);
            }
            if let Some(b) = opts.body {
                data["body"] = json!(b);
            }
            if let Some(img) = opts.image_url {
                data["image_url"] = json!(img);
            }
            if opts.bypass_mute {data["bypass_mute"]=json!("true");}
            if let Some(k) = opts.collapse {
                data["collapse"] = json!(k);
            }
            let priority = if !message || high { "high" } else { "normal" };
            let ttl = if message { "86400" } else { "30" };
            let req=match device.transport.as_str(){
                "ntfy"=>{
                    let Some((default_title,default_body))=legacy else{return};
                    let Some(base)=&self.ntfy_url else{return};
                    let title = opts.title.unwrap_or(default_title);
                    let body = opts.body.unwrap_or(default_body);
                    let ntfy_prio = if !message || critical {
                        "5"
                    } else if high {
                        "4"
                    } else {
                        "3"
                    };
                    let mut r=self.http.post(format!("{}/{}",base.trim_end_matches('/'),device.endpoint))
                        .header("Title",title).header("Priority",ntfy_prio).header("Tags",event).body(format!("{body} (chat:{chat})"));
                    if let Some(img) = opts.image_url {
                        r = r.header("Attach", img);
                    }
                    if let Some(t)=&self.ntfy_token {r=r.bearer_auth(t)}
                    r
                }
                "unifiedpush"=>self.http.post(&device.endpoint).header("TTL",ttl).header("Urgency",priority).header("Content-Type","application/octet-stream").body(data.to_string()),
                "firebase"=>{
                    let Some(f)=&self.firebase else{return};
                    let Some(token)=f.access_token(&self.http).await else {tracing::warn!("[SEIKA-SRV-6003] FCM authorization failed");return};
                    let mut android = json!({"priority":priority,"ttl":format!("{ttl}s")});
                    if let Some(k) = opts.collapse {
                        android["collapse_key"] = json!(k);
                    }
                    self.http.post(format!("https://fcm.googleapis.com/v1/projects/{}/messages:send",f.project_id)).bearer_auth(token)
                        .json(&json!({"message":{"token":device.endpoint,"data":data,"android":android}}))
                }
                _=>return
            };
            let res=req.send().await;
            if let Ok(resp)=res && resp.status().is_success(){return}
            tracing::warn!(transport=%device.transport,"[SEIKA-SRV-6004] Push delivery failed");
        }).await;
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
