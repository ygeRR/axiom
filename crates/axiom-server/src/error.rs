use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use axiom_shared::{error_code, ApiErrorResponse};

#[derive(Debug, thiserror::Error)]
pub enum AppError {
    #[error("{0}")]
    BadRequest(String),
    #[error("{0}")]
    Unauthorized(String),
    #[error("{0}")]
    Forbidden(String),
    #[error("{0}")]
    SsrfBlocked(String),
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    Conflict(String),
    #[error("Setup already completed")]
    SetupAlreadyCompleted,
    #[error("{0}")]
    Internal(String),
    #[error("{0}")]
    BadGateway(String),
    #[error(transparent)]
    Anyhow(#[from] anyhow::Error),
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let (status, code, msg) = match &self {
            AppError::BadRequest(m) => (
                StatusCode::BAD_REQUEST,
                error_code::VALIDATION_ERROR,
                m.clone(),
            ),
            AppError::Unauthorized(m) => {
                (StatusCode::UNAUTHORIZED, error_code::UNAUTHORIZED, m.clone())
            }
            AppError::Forbidden(m) => (StatusCode::FORBIDDEN, error_code::FORBIDDEN, m.clone()),
            AppError::SsrfBlocked(m) => {
                (StatusCode::FORBIDDEN, error_code::SSRF_BLOCKED, m.clone())
            }
            AppError::NotFound(m) => (StatusCode::NOT_FOUND, error_code::NOT_FOUND, m.clone()),
            AppError::Conflict(m) => (StatusCode::CONFLICT, error_code::CONFLICT, m.clone()),
            AppError::SetupAlreadyCompleted => (
                StatusCode::CONFLICT,
                error_code::SETUP_ALREADY_COMPLETED,
                "Setup already completed".to_string(),
            ),
            AppError::Internal(m) => {
                tracing::error!(error = %m, "internal server error");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    error_code::INTERNAL_ERROR,
                    "Internal server error".to_string(),
                )
            }
            AppError::BadGateway(m) => {
                tracing::warn!(error = %m, "upstream gateway error");
                (StatusCode::BAD_GATEWAY, "BAD_GATEWAY", m.clone())
            }
            AppError::Anyhow(e) => {
                tracing::error!(error = %e, "internal server error");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    error_code::INTERNAL_ERROR,
                    "Internal server error".to_string(),
                )
            }
            AppError::Sqlite(e) => {
                tracing::error!(error = %e, "sqlite error");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    error_code::INTERNAL_ERROR,
                    "Database operation failed".to_string(),
                )
            }
        };

        (
            status,
            Json(ApiErrorResponse {
                error: msg,
                code: Some(code.to_string()),
                details: None,
            }),
        )
            .into_response()
    }
}

pub type AppResult<T> = Result<T, AppError>;
