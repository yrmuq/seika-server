use std::net::IpAddr;
use std::time::Duration;

use chrono::Utc;
use hmac::{Hmac, Mac};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use tokio::net::lookup_host;
use url::Url;

use crate::errors::{ApiError, ApiResult};

type HmacSha256 = Hmac<Sha256>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BotButton {
    pub id: String,
    pub label: String,
    #[serde(default = "default_button_style")]
    pub style: String,
    #[serde(default)]
    pub payload: serde_json::Value,
    #[serde(default)]
    pub confirm: Option<String>,
}

fn default_button_style() -> String {
    "secondary".to_string()
}

#[derive(Debug, Clone, Deserialize)]
pub struct OutboundActionResponse {
    pub update_content: Option<String>,
    pub update_buttons: Option<Vec<BotButton>>,
    pub ephemeral_notice: Option<String>,
}

#[derive(Clone)]
pub struct WebhookClient {
    http: Client,
    allowed_private_hosts: Vec<String>,
}

impl WebhookClient {
    pub fn new(allowed_private_hosts: Vec<String>) -> Self {
        let http = Client::builder()
            .timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("webhook client init");
        Self {
            http,
            allowed_private_hosts,
        }
    }

    pub fn validate_target_url(&self, raw_url: &str) -> ApiResult<Url> {
        let parsed = Url::parse(raw_url.trim())
            .map_err(|_| ApiError::validation("Invalid outbound webhook URL"))?;
        match parsed.scheme() {
            "https" | "http" => {}
            _ => {
                return Err(ApiError::ssrf_blocked(
                    "Outbound webhook URL must use http or https",
                ));
            }
        }
        let host = parsed
            .host_str()
            .ok_or_else(|| ApiError::validation("Outbound webhook URL missing host"))?
            .to_ascii_lowercase();

        if self.is_explicitly_allowed(&host) {
            return Ok(parsed);
        }

        if host == "localhost" || host.ends_with(".local") || host.ends_with(".internal") {
            return Err(ApiError::ssrf_blocked(
                "Private or local webhook host is blocked unless listed in WEBHOOK_ALLOWED_PRIVATE_HOSTS",
            ));
        }

        if let Ok(ip) = host.parse::<IpAddr>() {
            if is_private_ip(ip) {
                return Err(ApiError::ssrf_blocked(
                    "Private IP webhook target is blocked unless listed in WEBHOOK_ALLOWED_PRIVATE_HOSTS",
                ));
            }
        }

        Ok(parsed)
    }

    pub async fn validate_resolved_ips(&self, parsed: &Url) -> ApiResult<()> {
        let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
        if self.is_explicitly_allowed(&host) {
            return Ok(());
        }
        let port = parsed.port_or_known_default().unwrap_or(443);
        let addrs = lookup_host((host.as_str(), port))
            .await
            .map_err(|_| ApiError::webhook_failed("Failed to resolve webhook hostname"))?;
        for addr in addrs {
            if is_private_ip(addr.ip()) {
                return Err(ApiError::ssrf_blocked(
                    "Webhook hostname resolves to a private IP not listed in WEBHOOK_ALLOWED_PRIVATE_HOSTS",
                ));
            }
        }
        Ok(())
    }

    pub fn is_explicitly_allowed(&self, host: &str) -> bool {
        let h = host.to_ascii_lowercase();
        self.allowed_private_hosts.iter().any(|allowed| {
            if allowed == "*" {
                return true;
            }
            if let Some(prefix) = allowed.strip_suffix('*') {
                return h.starts_with(prefix);
            }
            h == *allowed
        })
    }

    pub async fn dispatch(
        &self,
        raw_url: &str,
        signing_secret: &str,
        event: &str,
        payload: &serde_json::Value,
    ) -> ApiResult<Option<OutboundActionResponse>> {
        let parsed = self.validate_target_url(raw_url)?;
        self.validate_resolved_ips(&parsed).await?;

        let body = serde_json::to_string(payload)
            .map_err(|_| ApiError::internal("Failed to serialize webhook payload"))?;
        let timestamp = Utc::now().timestamp().to_string();
        let signature = sign_payload(signing_secret, &timestamp, &body);

        let resp = self
            .http
            .post(parsed)
            .header("Content-Type", "application/json")
            .header("X-Seika-Event", event)
            .header("X-Seika-Timestamp", &timestamp)
            .header("X-Seika-Signature", format!("sha256={signature}"))
            .body(body)
            .send()
            .await
            .map_err(|e| ApiError::webhook_failed(format!("Webhook request failed: {e}")))?;

        if !resp.status().is_success() {
            return Err(ApiError::webhook_failed(format!(
                "Webhook target responded with HTTP {}",
                resp.status()
            )));
        }

        let text = resp.text().await.unwrap_or_default();
        if text.trim().is_empty() {
            return Ok(None);
        }
        Ok(serde_json::from_str::<OutboundActionResponse>(&text).ok())
    }
}

pub fn sign_payload(secret: &str, timestamp: &str, body: &str) -> String {
    let mut mac =
        HmacSha256::new_from_slice(secret.as_bytes()).expect("HMAC accepts any key length");
    mac.update(timestamp.as_bytes());
    mac.update(b".");
    mac.update(body.as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

pub fn is_private_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || (v4.octets()[0] == 100 && (v4.octets()[1] & 0xc0) == 64) // CGNAT 100.64.0.0/10
        }
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || (v6.segments()[0] & 0xfe00) == 0xfc00 // ULA fc00::/7
                || (v6.segments()[0] & 0xffc0) == 0xfe80 // link-local fe80::/10
        }
    }
}
