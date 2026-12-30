use chrono::{Duration, Utc};
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use serde::Serialize;

use crate::errors::{ApiError, ApiResult};

#[derive(Debug, Clone, Serialize)]
pub struct ScreenSharePreset {
    pub id: &'static str,
    pub label: &'static str,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: Option<u32>,
    pub max_bitrate_kbps: u32,
    pub codec_preference: &'static [&'static str],
}

pub fn default_screen_presets() -> Vec<ScreenSharePreset> {
    vec![
        ScreenSharePreset {
            id: "low",
            label: "Low (720p @ 30 FPS)",
            width: Some(1280),
            height: Some(720),
            fps: Some(30),
            max_bitrate_kbps: 2_500,
            codec_preference: &["av1", "h264", "vp9"],
        },
        ScreenSharePreset {
            id: "medium",
            label: "Medium (1080p @ 60 FPS)",
            width: Some(1920),
            height: Some(1080),
            fps: Some(60),
            max_bitrate_kbps: 8_000,
            codec_preference: &["av1", "hevc", "h264"],
        },
        ScreenSharePreset {
            id: "high",
            label: "High (1440p @ 60-120 FPS)",
            width: Some(2560),
            height: Some(1440),
            fps: Some(120),
            max_bitrate_kbps: 20_000,
            codec_preference: &["av1", "hevc", "h264"],
        },
        ScreenSharePreset {
            id: "original",
            label: "Original (Native Resolution & FPS)",
            width: None,
            height: None,
            fps: None,
            max_bitrate_kbps: 50_000,
            codec_preference: &["av1", "hevc", "h264"],
        },
    ]
}

#[derive(Serialize)]
struct LiveKitVideoGrant<'a> {
    #[serde(rename = "roomJoin")]
    room_join: bool,
    room: &'a str,
    #[serde(rename = "canPublish")]
    can_publish: bool,
    #[serde(rename = "canSubscribe")]
    can_subscribe: bool,
    #[serde(rename = "canPublishData")]
    can_publish_data: bool,
}

#[derive(Serialize)]
struct LiveKitClaims<'a> {
    iss: &'a str,
    sub: &'a str,
    name: &'a str,
    exp: usize,
    nbf: usize,
    video: LiveKitVideoGrant<'a>,
}

pub fn mint_livekit_token(
    api_key: &str,
    api_secret: &str,
    room_name: &str,
    identity: &str,
    display_name: &str,
) -> ApiResult<String> {
    let now = Utc::now();
    let claims = LiveKitClaims {
        iss: api_key,
        sub: identity,
        name: display_name,
        nbf: now.timestamp() as usize,
        exp: (now + Duration::hours(6)).timestamp() as usize,
        video: LiveKitVideoGrant {
            room_join: true,
            room: room_name,
            can_publish: true,
            can_subscribe: true,
            can_publish_data: true,
        },
    };
    encode(
        &Header::new(Algorithm::HS256),
        &claims,
        &EncodingKey::from_secret(api_secret.as_bytes()),
    )
    .map_err(|_| ApiError::call_error("Failed to sign LiveKit access token"))
}
