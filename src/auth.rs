use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use argon2::password_hash::SaltString;
use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier};
use chrono::{Duration as ChronoDuration, Utc};
use dashmap::DashMap;
use data_encoding::BASE32_NOPAD;
use hmac::{Hmac, Mac};
use jsonwebtoken::{DecodingKey, EncodingKey, Header, Validation, decode, encode};
use rand::RngCore;
use rand::rngs::OsRng;
use serde::{Deserialize, Serialize};
use sha1::Sha1;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use uuid::Uuid;

use crate::errors::{ApiError, ApiResult};

type HmacSha1 = Hmac<Sha1>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Claims {
    pub sid: Uuid,
    pub sub: String,
    pub is_root: bool,
    pub totp_verified: bool,
    pub kind: String, // "access" | "challenge"
    pub exp: usize,
    pub iat: usize,
}

#[derive(Debug, Clone)]
pub struct AuthUser {
    pub id: Uuid,
    pub is_root: bool,
}

pub fn hash_password(password: &str) -> ApiResult<String> {
    let salt = SaltString::generate(&mut OsRng);
    Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map(|h| h.to_string())
        .map_err(|_| ApiError::internal("Failed to hash password"))
}

pub fn verify_password(password: &str, hash: &str) -> bool {
    let Ok(parsed) = PasswordHash::new(hash) else {
        return false;
    };
    Argon2::default()
        .verify_password(password.as_bytes(), &parsed)
        .is_ok()
}

pub fn generate_random_token(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    OsRng.fill_bytes(&mut buf);
    hex::encode(buf)
}

pub fn sha256_hex(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    hex::encode(hasher.finalize())
}

pub fn generate_totp_secret() -> String {
    let mut buf = [0u8; 20];
    OsRng.fill_bytes(&mut buf);
    BASE32_NOPAD.encode(&buf)
}

pub fn build_totp_uri(secret: &str, username: &str, issuer: &str) -> String {
    format!(
        "otpauth://totp/{issuer}:{username}?secret={secret}&issuer={issuer}&algorithm=SHA1&digits=6&period=30"
    )
}

pub fn render_totp_qr_svg(uri: &str) -> Option<String> {
    let code = qrcode::QrCode::new(uri.as_bytes()).ok()?;
    let svg = code
        .render::<qrcode::render::svg::Color>()
        .min_dimensions(220, 220)
        .quiet_zone(true)
        .dark_color(qrcode::render::svg::Color("#000000"))
        .light_color(qrcode::render::svg::Color("#ffffff"))
        .build();
    Some(svg)
}

pub fn totp_code_at(secret: &str, unix_secs: u64) -> Option<u32> {
    let key = BASE32_NOPAD
        .decode(secret.trim().to_ascii_uppercase().as_bytes())
        .ok()?;
    let counter = unix_secs / 30;
    let mut mac = HmacSha1::new_from_slice(&key).ok()?;
    mac.update(&counter.to_be_bytes());
    let digest = mac.finalize().into_bytes();
    let offset = (digest[19] & 0x0f) as usize;
    let bin = ((digest[offset] as u32 & 0x7f) << 24)
        | ((digest[offset + 1] as u32) << 16)
        | ((digest[offset + 2] as u32) << 8)
        | (digest[offset + 3] as u32);
    Some(bin % 1_000_000)
}

pub fn verify_totp_code(secret: &str, code: &str) -> bool {
    let cleaned = code.trim();
    if cleaned.len() != 6 || !cleaned.chars().all(|c| c.is_ascii_digit()) {
        return false;
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    verify_totp_at(secret, cleaned, now)
}

pub fn verify_totp_at(secret: &str, code: &str, unix_secs: u64) -> bool {
    let candidate = code.as_bytes();
    for delta in [-30i64, 0, 30] {
        let ts = (unix_secs as i64 + delta).max(0) as u64;
        if let Some(expected) = totp_code_at(secret, ts) {
            let formatted = format!("{expected:06}");
            if bool::from(formatted.as_bytes().ct_eq(candidate)) {
                return true;
            }
        }
    }
    false
}

pub fn mint_jwt(
    secret: &str,
    user_id: Uuid,
    sid: Uuid,
    is_root: bool,
    totp_verified: bool,
    kind: &str,
    ttl_seconds: i64,
) -> ApiResult<String> {
    let now = Utc::now();
    let exp = (now + ChronoDuration::seconds(ttl_seconds)).timestamp() as usize;
    let claims = Claims {
        sub: user_id.to_string(),
        sid,
        is_root,
        totp_verified,
        kind: kind.to_string(),
        exp,
        iat: now.timestamp() as usize,
    };
    encode(
        &Header::default(),
        &claims,
        &EncodingKey::from_secret(secret.as_bytes()),
    )
    .map_err(|_| ApiError::internal("Failed to mint JWT"))
}

pub fn decode_jwt(secret: &str, token: &str) -> ApiResult<Claims> {
    decode::<Claims>(
        token,
        &DecodingKey::from_secret(secret.as_bytes()),
        &Validation::default(),
    )
    .map(|d| d.claims)
    .map_err(|_| ApiError::invalid_token("Invalid or expired token"))
}

#[derive(Debug)]
pub struct SecurityGuard {
    rate_limit: u32,
    lockout_attempts: u32,
    lockout_duration: Duration,
    requests: DashMap<String, (Instant, u32)>,
    failures: DashMap<String, (u32, Option<Instant>, Instant)>,
}

impl SecurityGuard {
    pub fn new(rate_limit: u32, lockout_attempts: u32, lockout_seconds: u64) -> Self {
        Self {
            rate_limit,
            lockout_attempts,
            lockout_duration: Duration::from_secs(lockout_seconds),
            requests: DashMap::new(),
            failures: DashMap::new(),
        }
    }

    pub fn check_rate(&self, key: &str) -> ApiResult<()> {
        let now = Instant::now();
        if self.requests.len() >= 65536 && !self.requests.contains_key(key) {
            return Err(ApiError::rate_limited());
        }
        let mut entry = self.requests.entry(key.to_string()).or_insert((now, 0));
        if now.duration_since(entry.0) >= Duration::from_secs(60) {
            entry.0 = now;
            entry.1 = 0;
        }
        entry.1 += 1;
        if entry.1 > self.rate_limit {
            return Err(ApiError::rate_limited());
        }
        Ok(())
    }

    pub fn check_not_locked(&self, account_key: &str) -> ApiResult<()> {
        if self.failures.len() >= 65536 && !self.failures.contains_key(account_key) {
            return Err(ApiError::rate_limited());
        }
        if let Some(entry) = self.failures.get(account_key) {
            if let Some(until) = entry.1 {
                if Instant::now() < until {
                    return Err(ApiError::account_locked(
                        "Too many failed authentication attempts; try again later",
                    ));
                }
            }
        }
        Ok(())
    }

    pub fn record_failure(&self, account_key: &str) {
        let mut entry =
            self.failures
                .entry(account_key.to_string())
                .or_insert((0, None, Instant::now()));
        let now = Instant::now();
        if entry.1.is_some_and(|until| now >= until)
            || now.duration_since(entry.2) >= self.lockout_duration
        {
            *entry = (0, None, now);
        }
        entry.2 = now;
        entry.0 += 1;
        if entry.0 >= self.lockout_attempts {
            entry.1 = Some(Instant::now() + self.lockout_duration);
        }
    }

    pub fn prune(&self) {
        let now = Instant::now();
        self.requests
            .retain(|_, (since, _)| now.duration_since(*since) < Duration::from_secs(60));
        self.failures.retain(|_, (_, until, seen)| {
            until.map_or(now.duration_since(*seen) < self.lockout_duration, |t| {
                t > now
            })
        });
    }

    pub fn clear_failures(&self, account_key: &str) {
        self.failures.remove(account_key);
    }
}
