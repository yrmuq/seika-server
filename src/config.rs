use std::env;
use std::net::SocketAddr;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RegistrationMode {
    Open,
    Invite,
    Disabled,
}

impl RegistrationMode {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "open" => Ok(Self::Open),
            "invite" => Ok(Self::Invite),
            "disabled" => Ok(Self::Disabled),
            other => Err(format!(
                "invalid REGISTRATION_MODE '{other}', expected open|invite|disabled"
            )),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StorageMode {
    Local {
        root: PathBuf,
    },
    S3 {
        endpoint: String,
        bucket: String,
        region: String,
        access_key: String,
        secret_key: String,
    },
}

#[derive(Debug, Clone)]
pub struct Config {
    pub public_bind: SocketAddr,
    pub admin_bind: SocketAddr,
    pub domain: String,
    pub database_url: String,
    pub redis_url: Option<String>,
    pub jwt_secret: String,
    pub storage_key: [u8; 32],
    pub storage_mode: StorageMode,
    pub max_file_size_mb: u64,
    pub file_ttl_days: u64,
    pub registration_mode: RegistrationMode,
    pub root_username: String,
    pub root_password: Option<String>,
    pub livekit_api_key: String,
    pub livekit_api_secret: String,
    pub livekit_public_url: String,
    pub vote_min_membership_hours: i64,
    pub vote_duration_hours: i64,
    pub owner_transfer_active_days: i64,
    pub webhook_allowed_private_hosts: Vec<String>,
    pub ntfy_url: Option<String>,
    pub ntfy_token: Option<String>,
    pub fcm_server_key: Option<String>,
    pub languages_dir: PathBuf,
    pub admin_ui_dir: PathBuf,
    pub rate_limit_per_minute: u32,
    pub login_lockout_attempts: u32,
    pub login_lockout_seconds: u64,
}

impl Config {
    pub fn from_env() -> Result<Self, String> {
        let domain = env_or("SEIKA_DOMAIN", "localhost");
        let public_bind: SocketAddr = env_or("PUBLIC_BIND_ADDR", "0.0.0.0:8080")
            .parse()
            .map_err(|e| format!("invalid PUBLIC_BIND_ADDR: {e}"))?;
        let admin_bind: SocketAddr = env_or("ADMIN_BIND_ADDR", "127.0.0.1:8081")
            .parse()
            .map_err(|e| format!("invalid ADMIN_BIND_ADDR: {e}"))?;

        let database_url = env::var("DATABASE_URL")
            .map_err(|_| "DATABASE_URL is required".to_string())?;
        let redis_url = env::var("REDIS_URL").ok().filter(|s| !s.trim().is_empty());

        let jwt_secret = env::var("SEIKA_JWT_SECRET")
            .map_err(|_| "SEIKA_JWT_SECRET is required (min 32 chars)".to_string())?;
        if jwt_secret.len() < 32 {
            return Err("SEIKA_JWT_SECRET must be at least 32 characters".to_string());
        }

        let storage_key_hex = env::var("SEIKA_STORAGE_KEY")
            .map_err(|_| "SEIKA_STORAGE_KEY is required (64 hex chars)".to_string())?;
        let key_bytes = hex::decode(storage_key_hex.trim())
            .map_err(|e| format!("invalid SEIKA_STORAGE_KEY hex: {e}"))?;
        if key_bytes.len() != 32 {
            return Err("SEIKA_STORAGE_KEY must decode to 32 bytes (64 hex chars)".to_string());
        }
        let mut storage_key = [0u8; 32];
        storage_key.copy_from_slice(&key_bytes);

        let storage_backend = env_or("STORAGE_BACKEND", "local").to_ascii_lowercase();
        let storage_mode = match storage_backend.as_str() {
            "local" => StorageMode::Local {
                root: PathBuf::from(env_or("STORAGE_LOCAL_DIR", "/data/storage")),
            },
            "s3" => StorageMode::S3 {
                endpoint: env::var("S3_ENDPOINT")
                    .map_err(|_| "S3_ENDPOINT is required when STORAGE_BACKEND=s3".to_string())?,
                bucket: env::var("S3_BUCKET")
                    .map_err(|_| "S3_BUCKET is required when STORAGE_BACKEND=s3".to_string())?,
                region: env_or("S3_REGION", "us-east-1"),
                access_key: env::var("S3_ACCESS_KEY")
                    .map_err(|_| "S3_ACCESS_KEY is required when STORAGE_BACKEND=s3".to_string())?,
                secret_key: env::var("S3_SECRET_KEY")
                    .map_err(|_| "S3_SECRET_KEY is required when STORAGE_BACKEND=s3".to_string())?,
            },
            other => {
                return Err(format!(
                    "invalid STORAGE_BACKEND '{other}', expected local|s3"
                ));
            }
        };

        let registration_mode = RegistrationMode::parse(&env_or("REGISTRATION_MODE", "invite"))?;
        let max_file_size_mb: u64 = env_parse("MAX_FILE_SIZE_MB", 100)?;
        let file_ttl_days: u64 = env_parse("FILE_TTL_DAYS", 0)?;

        let root_username = env_or("SEIKA_ROOT_USERNAME", "root");
        let root_password = env::var("SEIKA_ROOT_PASSWORD")
            .ok()
            .filter(|s| !s.trim().is_empty());

        let livekit_api_key = env_or("LIVEKIT_API_KEY", "devkey");
        let livekit_api_secret = env::var("LIVEKIT_API_SECRET")
            .map_err(|_| "LIVEKIT_API_SECRET is required".to_string())?;
        let livekit_public_url = env::var("LIVEKIT_PUBLIC_URL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("wss://{domain}/rtc"));

        let vote_min_membership_hours: i64 = env_parse("VOTE_MIN_MEMBERSHIP_HOURS", 24)?;
        let vote_duration_hours: i64 = env_parse("VOTE_DURATION_HOURS", 24)?;
        let owner_transfer_active_days: i64 = env_parse("OWNER_TRANSFER_ACTIVE_DAYS", 2)?;

        let webhook_allowed_private_hosts = env::var("WEBHOOK_ALLOWED_PRIVATE_HOSTS")
            .unwrap_or_default()
            .split(',')
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();

        let ntfy_url = env::var("NTFY_URL").ok().filter(|s| !s.trim().is_empty());
        let ntfy_token = env::var("NTFY_TOKEN").ok().filter(|s| !s.trim().is_empty());
        let fcm_server_key = env::var("FCM_SERVER_KEY")
            .ok()
            .filter(|s| !s.trim().is_empty());

        let languages_dir = PathBuf::from(env_or("LANGUAGES_DIR", "languages"));
        let admin_ui_dir = PathBuf::from(env_or("ADMIN_UI_DIR", "admin-ui"));
        let rate_limit_per_minute: u32 = env_parse("RATE_LIMIT_PER_MINUTE", 180)?;
        let login_lockout_attempts: u32 = env_parse("LOGIN_LOCKOUT_ATTEMPTS", 8)?;
        let login_lockout_seconds: u64 = env_parse("LOGIN_LOCKOUT_SECONDS", 900)?;

        Ok(Self {
            public_bind,
            admin_bind,
            domain,
            database_url,
            redis_url,
            jwt_secret,
            storage_key,
            storage_mode,
            max_file_size_mb,
            file_ttl_days,
            registration_mode,
            root_username,
            root_password,
            livekit_api_key,
            livekit_api_secret,
            livekit_public_url,
            vote_min_membership_hours,
            vote_duration_hours,
            owner_transfer_active_days,
            webhook_allowed_private_hosts,
            ntfy_url,
            ntfy_token,
            fcm_server_key,
            languages_dir,
            admin_ui_dir,
            rate_limit_per_minute,
            login_lockout_attempts,
            login_lockout_seconds,
        })
    }

    pub fn enabled_push_modes(&self) -> Vec<&'static str> {
        let mut modes = vec!["websocket"];
        if self.ntfy_url.is_some() {
            modes.push("ntfy");
        }
        if self.fcm_server_key.is_some() {
            modes.push("firebase");
        }
        modes
    }

    pub fn max_file_size_bytes(&self) -> usize {
        (self.max_file_size_mb as usize).saturating_mul(1024 * 1024)
    }
}

fn env_or(key: &str, default: &str) -> String {
    env::var(key)
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| default.to_string())
}

fn env_parse<T: std::str::FromStr>(key: &str, default: T) -> Result<T, String>
where
    T::Err: std::fmt::Display,
{
    match env::var(key) {
        Ok(val) if !val.trim().is_empty() => val
            .trim()
            .parse::<T>()
            .map_err(|e| format!("invalid {key}='{val}': {e}")),
        _ => Ok(default),
    }
}
