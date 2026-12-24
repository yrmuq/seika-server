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
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub row: Option<u8>,
    #[serde(default)]
    pub disabled: bool,
}

fn default_button_style() -> String {
    "secondary".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BotCardField {
    pub label: String,
    pub value: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BotCard {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub severity: Option<String>,
    #[serde(default)]
    pub fields: Vec<BotCardField>,
    #[serde(default)]
    pub footer: Option<String>,
}

pub fn validate_buttons(buttons: &[BotButton]) -> ApiResult<()> {
    if buttons.len() > 16 {
        return Err(ApiError::validation(
            "Maximum 16 interactive buttons per message",
        ));
    }
    for btn in buttons {
        if btn.id.trim().is_empty() || btn.id.len() > 128 {
            return Err(ApiError::validation("Button id must be 1..128 characters"));
        }
        if btn.label.trim().is_empty() || btn.label.chars().count() > 64 {
            return Err(ApiError::validation(
                "Button label must be 1..64 characters",
            ));
        }
        if let Some(raw_url) = &btn.url {
            let parsed = Url::parse(raw_url.trim())
                .map_err(|_| ApiError::validation("Invalid button url"))?;
            if !matches!(parsed.scheme(), "http" | "https")
                || parsed.host_str().is_none()
                || !parsed.username().is_empty()
                || parsed.password().is_some()
            {
                return Err(ApiError::validation(
                    "Button url must be an http or https URL without credentials",
                ));
            }
        }
    }
    Ok(())
}

pub fn validate_card(card: &BotCard) -> ApiResult<()> {
    if let Some(t) = &card.title
        && t.chars().count() > 256
    {
        return Err(ApiError::validation("card.title exceeds 256 characters"));
    }
    if let Some(sev) = &card.severity
        && !matches!(sev.as_str(), "info" | "success" | "warning" | "critical")
    {
        return Err(ApiError::validation(
            "card.severity must be info, success, warning or critical",
        ));
    }
    if card.fields.len() > 16 {
        return Err(ApiError::validation("card.fields allows at most 16 items"));
    }
    for f in &card.fields {
        if f.label.trim().is_empty() || f.label.chars().count() > 64 {
            return Err(ApiError::validation(
                "card.fields[].label must be 1..64 characters",
            ));
        }
        if f.value.chars().count() > 512 {
            return Err(ApiError::validation(
                "card.fields[].value exceeds 512 characters",
            ));
        }
    }
    if let Some(footer) = &card.footer
        && footer.chars().count() > 256
    {
        return Err(ApiError::validation("card.footer exceeds 256 characters"));
    }
    Ok(())
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct OutboundActionResponse {
    pub update_content: Option<String>,
    pub update_buttons: Option<Vec<BotButton>>,
    pub update_card: Option<BotCard>,
    pub ephemeral_notice: Option<String>,
    #[serde(skip)]
    pub accepted: bool,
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

        if let Ok(ip) = host.parse::<IpAddr>()
            && is_private_ip(ip)
        {
            return Err(ApiError::ssrf_blocked(
                "Private IP webhook target is blocked unless listed in WEBHOOK_ALLOWED_PRIVATE_HOSTS",
            ));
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
        api_token_hash: &[u8],
        event: &str,
        payload: &serde_json::Value,
    ) -> ApiResult<Option<OutboundActionResponse>> {
        let parsed = self.validate_target_url(raw_url)?;
        self.validate_resolved_ips(&parsed).await?;

        let body = serde_json::to_string(payload)
            .map_err(|_| ApiError::internal("Failed to serialize webhook payload"))?;
        let timestamp = Utc::now().timestamp().to_string();
        let signature = sign_payload(api_token_hash, &timestamp, &body);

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

        let status = resp.status();
        if !status.is_success() {
            return Err(ApiError::webhook_failed(format!(
                "Webhook target responded with HTTP {status}"
            )));
        }

        let accepted = status == reqwest::StatusCode::ACCEPTED;
        let text = resp.text().await.unwrap_or_default();
        if text.trim().is_empty() {
            return Ok(accepted.then_some(OutboundActionResponse {
                accepted: true,
                ..Default::default()
            }));
        }
        match serde_json::from_str::<OutboundActionResponse>(&text) {
            Ok(mut parsed) => {
                parsed.accepted = accepted;
                Ok(Some(parsed))
            }
            Err(_) => Ok(accepted.then_some(OutboundActionResponse {
                accepted: true,
                ..Default::default()
            })),
        }
    }

    /// Retries transient failures for asynchronous `message` triggers only.
    pub async fn dispatch_with_retries(
        &self,
        raw_url: &str,
        api_token_hash: &[u8],
        event: &str,
        payload: &serde_json::Value,
    ) -> ApiResult<Option<OutboundActionResponse>> {
        let delays = [Duration::from_secs(2), Duration::from_secs(5)];
        let mut attempt = 0usize;
        loop {
            match self.dispatch(raw_url, api_token_hash, event, payload).await {
                Ok(res) => return Ok(res),
                Err(err) => {
                    let retryable = err.code == "SEIKA-SRV-5002" && !err.message.contains("HTTP 4");
                    if !retryable || attempt >= delays.len() {
                        return Err(err);
                    }
                    tokio::time::sleep(delays[attempt]).await;
                    attempt += 1;
                }
            }
        }
    }
}

pub fn sign_payload(key: &[u8], timestamp: &str, body: &str) -> String {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts any key length");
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
                || (v4.octets()[0] == 100 && (v4.octets()[1] & 0xc0) == 64)
        }
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || (v6.segments()[0] & 0xfe00) == 0xfc00
                || (v6.segments()[0] & 0xffc0) == 0xfe80
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn button_url_and_card_validation() {
        let ok = BotButton {
            id: "open".into(),
            label: "Open".into(),
            style: "primary".into(),
            payload: serde_json::Value::Null,
            confirm: None,
            url: Some("https://example.org/release".into()),
            row: Some(0),
            disabled: false,
        };
        assert!(validate_buttons(&[ok]).is_ok());

        let bad = BotButton {
            id: "bad".into(),
            label: "Bad".into(),
            style: "secondary".into(),
            payload: serde_json::Value::Null,
            confirm: None,
            url: Some("javascript:alert(1)".into()),
            row: None,
            disabled: false,
        };
        assert!(validate_buttons(&[bad]).is_err());

        let card = BotCard {
            title: Some("Alert".into()),
            severity: Some("critical".into()),
            fields: vec![BotCardField {
                label: "Host".into(),
                value: "vps-1".into(),
            }],
            footer: Some("monitor".into()),
        };
        assert!(validate_card(&card).is_ok());

        let bad_card = BotCard {
            title: None,
            severity: Some("unknown".into()),
            fields: vec![],
            footer: None,
        };
        assert!(validate_card(&bad_card).is_err());
    }
}
