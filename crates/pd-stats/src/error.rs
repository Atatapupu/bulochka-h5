use thiserror::Error;

#[derive(Debug, Error)]
pub enum StatsError {
    #[error("storage error: {0}")]
    Storage(pd_storage::StorageError),

    #[error("unknown stat id: {0}")]
    UnknownStat(String),

    #[error("parse error: {0}")]
    ParseError(String),

    #[error("expression evaluation error: {0}")]
    ExprError(String),

    #[error("cyclic expression dependency involving '{0}'")]
    CyclicExpression(String),

    #[error("invalid query: {0}")]
    InvalidQuery(String),

    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("stat computation cancelled")]
    Cancelled,
}

impl From<pd_storage::StorageError> for StatsError {
    #[inline]
    fn from(err: pd_storage::StorageError) -> Self {
        match err {
            pd_storage::StorageError::Cancelled => Self::Cancelled,
            other => Self::Storage(other),
        }
    }
}

pub type Result<T> = std::result::Result<T, StatsError>;
