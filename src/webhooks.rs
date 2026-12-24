use serde::{Deserialize, Serialize};
use url::Url;

use crate::errors::{ApiError, ApiResult};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BotButton {
    pub sign: String,
    pub url: String,
}

pub fn validate_http_url(raw_url: &str, field: &str) -> ApiResult<String> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() || trimmed.len() > 2048 {
        return Err(ApiError::validation(format!(
            "{field} must be 1..2048 characters"
        )));
    }
    let parsed = Url::parse(trimmed).map_err(|_| ApiError::validation(format!("Invalid {field}")))?;
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed.host_str().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return Err(ApiError::validation(format!(
            "{field} must be an http or https URL without credentials"
        )));
    }
    Ok(trimmed.to_string())
}

pub fn validate_buttons(buttons: &[BotButton]) -> ApiResult<Vec<BotButton>> {
    if buttons.len() > 16 {
        return Err(ApiError::validation("Maximum 16 link buttons per message"));
    }
    let mut out = Vec::with_capacity(buttons.len());
    for btn in buttons {
        let sign = btn.sign.trim();
        if sign.is_empty() || sign.chars().count() > 64 {
            return Err(ApiError::validation(
                "Button sign must be 1..64 characters",
            ));
        }
        let url = validate_http_url(&btn.url, "buttons[].url")?;
        out.push(BotButton {
            sign: sign.to_string(),
            url,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn button_and_url_validation() {
        let ok = BotButton {
            sign: "Open".into(),
            url: "https://example.org/release".into(),
        };
        assert!(validate_buttons(&[ok]).is_ok());

        let bad = BotButton {
            sign: "Bad".into(),
            url: "javascript:alert(1)".into(),
        };
        assert!(validate_buttons(&[bad]).is_err());

        let empty_sign = BotButton {
            sign: "   ".into(),
            url: "https://example.org".into(),
        };
        assert!(validate_buttons(&[empty_sign]).is_err());

        assert!(validate_http_url("http://example.org/pic.png", "image_url").is_ok());
        assert!(validate_http_url("https://user:pass@example.org/pic.png", "image_url").is_err());
    }
}
