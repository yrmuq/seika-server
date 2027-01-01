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
    let parsed =
        Url::parse(trimmed).map_err(|_| ApiError::validation(format!("Invalid {field}")))?;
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

/// Decode exactly once. Never resolve a host, normalize traversal or treat a path as a URL.
pub(crate) fn local_button_path(raw: &str) -> Option<String> {
    let path = raw.strip_prefix("file:///")?;
    if raw.len() > 2048 || path.contains(['?', '#', '\\']) {
        return None;
    }
    for (i, _) in path.match_indices('%') {
        let pair = path.get(i + 1..i + 3)?;
        if !pair.bytes().all(|b| b.is_ascii_hexdigit()) || pair.eq_ignore_ascii_case("2f") {
            return None;
        }
    }
    let decoded = percent_encoding::percent_decode_str(path)
        .decode_utf8()
        .ok()?;
    if decoded.split('/').any(|p| matches!(p, "" | "." | ".."))
        || decoded.chars().any(|c| {
            c.is_control() || matches!(c, '\\' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
    {
        return None;
    }
    Some(format!("/{decoded}"))
}

pub fn validate_buttons(buttons: &[BotButton]) -> ApiResult<Vec<BotButton>> {
    if buttons.len() > 16 {
        return Err(ApiError::validation("Maximum 16 link buttons per message"));
    }
    let mut out = Vec::with_capacity(buttons.len());
    for btn in buttons {
        let sign = btn.sign.trim();
        if sign.is_empty() || sign.chars().count() > 64 {
            return Err(ApiError::validation("Button sign must be 1..64 characters"));
        }
        let url = btn.url.trim();
        let url = if url.starts_with("file:") {
            local_button_path(url).ok_or_else(|| {
                ApiError::validation(
                    "buttons[].url must be an absolute local file:/// path (max 2048 bytes)",
                )
            })?;
            url.to_owned()
        } else {
            validate_http_url(url, "buttons[].url")?
        };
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
    fn local_links_are_only_valid_as_strict_button_paths() {
        let raw = "file:///mnt/nas/%D0%AF%20%5B12%5D%20%23%25.mkv";
        assert_eq!(local_button_path(raw).unwrap(), "/mnt/nas/Я [12] #%.mkv");
        let button = |url: &str| BotButton {
            sign: "Watch".into(),
            url: url.into(),
        };
        assert_eq!(validate_buttons(&[button(raw)]).unwrap()[0].url, raw);
        assert!(validate_http_url(raw, "image_url").is_err());
        for bad in [
            "file://host/a",
            "file://user@host/a",
            "file:relative",
            "file:/a",
            "file:////host/a",
            "file:///",
            "file:///a/../b",
            "file:///%2E%2e/b",
            "file:///%2fhost/a",
            "file:///a%5Cb",
            "file:///a%00",
            "file:///a%0A",
            "file:///a?x",
            "file:///a#b",
            "file:///%FF",
            "file:///a%2",
            "file:///a%xy",
        ] {
            assert!(validate_buttons(&[button(bad)]).is_err(), "{bad}");
        }
        assert!(validate_buttons(&[button(&format!("file:///{}", "a".repeat(2041)))]).is_err());
    }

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
