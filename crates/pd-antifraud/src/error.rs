use thiserror::Error;

#[derive(Debug, Error)]
pub enum AntiFraudError {
    #[error("storage error: {0}")]
    Storage(#[from] pd_storage::StorageError),

    #[error("stats error: {0}")]
    Stats(#[from] pd_stats::StatsError),

    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("invalid profile: {0}")]
    InvalidProfile(String),

    #[error("invalid cohort rule: {0}")]
    InvalidCohortRule(String),

    #[error("invalid parameter: {0}")]
    InvalidParameter(String),

    #[error("player not found: {0}")]
    PlayerNotFound(String),
}

pub type Result<T> = std::result::Result<T, AntiFraudError>;
