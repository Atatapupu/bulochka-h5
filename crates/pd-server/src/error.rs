use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Serialize;

#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    pub code: &'static str,
    pub message: String,
}

#[derive(Serialize)]
struct ErrorEnvelope<'a> {
    error: ErrorBody<'a>,
}

#[derive(Serialize)]
struct ErrorBody<'a> {
    code: &'a str,
    message: &'a str,
}

impl ApiError {
    pub fn bad_request(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            code: "BAD_REQUEST",
            message: msg.into(),
        }
    }

    pub fn not_found(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            code: "NOT_FOUND",
            message: msg.into(),
        }
    }

    pub fn no_active_db() -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            code: "NO_ACTIVE_DB",
            message: "No active .pddb database selected. Open or create one via POST /api/databases."
                .to_string(),
        }
    }

    pub fn conflict(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::CONFLICT,
            code: "CONFLICT",
            message: msg.into(),
        }
    }

    pub fn cancelled(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::from_u16(499).unwrap_or(StatusCode::CONFLICT),
            code: "CANCELLED",
            message: msg.into(),
        }
    }

    pub fn internal(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            code: "INTERNAL_ERROR",
            message: msg.into(),
        }
    }

    pub fn with_status(status: StatusCode, code: &'static str, msg: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: msg.into(),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = ErrorEnvelope {
            error: ErrorBody {
                code: self.code,
                message: &self.message,
            },
        };
        (self.status, Json(body)).into_response()
    }
}

impl From<pd_storage::StorageError> for ApiError {
    fn from(e: pd_storage::StorageError) -> Self {
        match &e {
            pd_storage::StorageError::NotFound(_) => Self::not_found(e.to_string()),
            pd_storage::StorageError::Busy(_) => Self::conflict(e.to_string()),
            pd_storage::StorageError::Cancelled => Self::cancelled(e.to_string()),
            pd_storage::StorageError::Sqlite(se) => {
                let s = se.to_string();
                if s.contains("UNIQUE constraint failed") {
                    Self::conflict(s)
                } else {
                    Self::internal(s)
                }
            }
            _ => Self::internal(e.to_string()),
        }
    }
}

impl From<pd_stats::StatsError> for ApiError {
    fn from(e: pd_stats::StatsError) -> Self {
        match &e {
            pd_stats::StatsError::Cancelled => Self::cancelled(e.to_string()),
            pd_stats::StatsError::UnknownStat(_)
            | pd_stats::StatsError::ParseError(_)
            | pd_stats::StatsError::InvalidQuery(_)
            | pd_stats::StatsError::CyclicExpression(_) => Self::bad_request(e.to_string()),
            _ => Self::internal(e.to_string()),
        }
    }
}

impl From<pd_h2n::ConfigImportError> for ApiError {
    fn from(e: pd_h2n::ConfigImportError) -> Self {
        match &e {
            pd_h2n::ConfigImportError::InvalidDirectory(_) => Self::bad_request(e.to_string()),
            pd_h2n::ConfigImportError::PopupNotFound(_) => Self::not_found(e.to_string()),
            _ => Self::internal(e.to_string()),
        }
    }
}

impl From<pd_h2n::PopupStudioError> for ApiError {
    fn from(e: pd_h2n::PopupStudioError) -> Self {
        Self::bad_request(e.to_string())
    }
}

impl From<pd_h2n::ExportXlsxError> for ApiError {
    fn from(e: pd_h2n::ExportXlsxError) -> Self {
        Self::internal(e.to_string())
    }
}

impl From<pd_antifraud::AntiFraudError> for ApiError {
    fn from(e: pd_antifraud::AntiFraudError) -> Self {
        match &e {
            pd_antifraud::AntiFraudError::Stats(pd_stats::StatsError::Cancelled)
            | pd_antifraud::AntiFraudError::Storage(pd_storage::StorageError::Cancelled) => {
                Self::cancelled(e.to_string())
            }
            pd_antifraud::AntiFraudError::PlayerNotFound(_) => Self::not_found(e.to_string()),
            pd_antifraud::AntiFraudError::InvalidProfile(_)
            | pd_antifraud::AntiFraudError::InvalidCohortRule(_) => Self::bad_request(e.to_string()),
            _ => Self::internal(e.to_string()),
        }
    }
}

impl From<serde_json::Error> for ApiError {
    fn from(e: serde_json::Error) -> Self {
        Self::bad_request(format!("JSON error: {e}"))
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        Self::internal(e.to_string())
    }
}

pub type ApiResult<T> = std::result::Result<T, ApiError>;
