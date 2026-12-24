use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Serialize;

#[derive(Debug, Clone)]
pub struct ApiError {
    pub status: StatusCode,
    pub code: &'static str,
    pub message: String,
}

#[derive(Serialize)]
struct ErrorBody<'a> {
    code: &'a str,
    message: &'a str,
}

impl ApiError {
    pub fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
        }
    }

    pub fn bad_credentials(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "SEIKA-SRV-1001", msg)
    }

    pub fn account_locked(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, "SEIKA-SRV-1002", msg)
    }

    pub fn registration_disabled() -> Self {
        Self::new(
            StatusCode::FORBIDDEN,
            "SEIKA-SRV-1003",
            "Registration is disabled by server policy",
        )
    }

    pub fn invite_required(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, "SEIKA-SRV-1004", msg)
    }

    pub fn username_taken() -> Self {
        Self::new(
            StatusCode::CONFLICT,
            "SEIKA-SRV-1005",
            "Username is already registered",
        )
    }

    pub fn invalid_token(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "SEIKA-SRV-1006", msg)
    }

    pub fn invalid_totp() -> Self {
        Self::new(
            StatusCode::UNAUTHORIZED,
            "SEIKA-SRV-1007",
            "Invalid or expired TOTP verification code",
        )
    }

    pub fn totp_required() -> Self {
        Self::new(
            StatusCode::FORBIDDEN,
            "SEIKA-SRV-1008",
            "TOTP verification is required",
        )
    }

    pub fn root_required() -> Self {
        Self::new(
            StatusCode::FORBIDDEN,
            "SEIKA-SRV-1009",
            "Root administrator privileges required",
        )
    }

    pub fn rate_limited() -> Self {
        Self::new(
            StatusCode::TOO_MANY_REQUESTS,
            "SEIKA-SRV-1010",
            "Rate limit exceeded",
        )
    }

    pub fn not_found(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, "SEIKA-SRV-2001", msg)
    }

    pub fn forbidden(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, "SEIKA-SRV-2002", msg)
    }

    pub fn invalid_governance(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "SEIKA-SRV-2003", msg)
    }

    pub fn inactive_successor(days: i64) -> Self {
        Self::new(
            StatusCode::BAD_REQUEST,
            "SEIKA-SRV-2004",
            format!("Selected successor must have been active within the last {days} days"),
        )
    }

    pub fn vote_cooldown(hours: i64) -> Self {
        Self::new(
            StatusCode::FORBIDDEN,
            "SEIKA-SRV-2005",
            format!(
                "Members must belong to the group for at least {hours} hours before starting a vote"
            ),
        )
    }

    pub fn vote_invalid(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "SEIKA-SRV-2006", msg)
    }

    pub fn communist_requires_vote() -> Self {
        Self::new(
            StatusCode::FORBIDDEN,
            "SEIKA-SRV-2007",
            "Direct edits are disabled in communist groups; initiate a vote instead",
        )
    }

    pub fn file_rejected(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::PAYLOAD_TOO_LARGE, "SEIKA-SRV-3001", msg)
    }

    pub fn storage_error(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "SEIKA-SRV-3002", msg)
    }

    pub fn invalid_bot_token() -> Self {
        Self::new(
            StatusCode::UNAUTHORIZED,
            "SEIKA-SRV-4001",
            "Invalid or revoked bot webhook token",
        )
    }

    pub fn bot_forbidden(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, "SEIKA-SRV-4002", msg)
    }

    pub fn ssrf_blocked(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "SEIKA-SRV-4003", msg)
    }

    pub fn webhook_failed(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_GATEWAY, "SEIKA-SRV-4004", msg)
    }

    pub fn call_error(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "SEIKA-SRV-5001", msg)
    }

    pub fn validation(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "SEIKA-SRV-9001", msg)
    }

    pub fn internal(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "SEIKA-SRV-9002", msg)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        tracing::warn!(code = self.code, status = %self.status, message = %self.message, "api error");
        let body = ErrorBody {
            code: self.code,
            message: &self.message,
        };
        (self.status, Json(body)).into_response()
    }
}

impl From<sqlx::Error> for ApiError {
    fn from(err: sqlx::Error) -> Self {
        tracing::error!(error = %err, "database error");
        Self::internal("Database error")
    }
}

pub type ApiResult<T> = Result<T, ApiError>;
