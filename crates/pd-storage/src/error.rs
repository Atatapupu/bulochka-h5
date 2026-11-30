use std::path::PathBuf;
use thiserror::Error;

/// Error type for all `.pddb` segmented storage and metadata operations.
#[derive(Debug, Error)]
pub enum StorageError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("JSON serialization error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("corrupt storage file {path}: {detail}")]
    Corrupt { path: PathBuf, detail: String },

    #[error("unsupported format version {found} (expected {expected}) in {path}")]
    UnsupportedVersion {
        path: PathBuf,
        found: u32,
        expected: u32,
    },

    #[error("database is opened in read-only mode")]
    ReadOnly,

    #[error("missing segment {0}")]
    MissingSegment(u32),

    #[error("invalid index: {0}")]
    InvalidIndex(String),

    #[error("not found: {0}")]
    NotFound(String),

    #[error("database is busy: {0}")]
    Busy(String),

    #[error("operation cancelled")]
    Cancelled,
}

pub type Result<T> = std::result::Result<T, StorageError>;

impl StorageError {
    /// Convert this typed storage error into an `anyhow::Error` for CLI/FFI boundaries.
    #[inline]
    pub fn into_anyhow(self) -> anyhow::Error {
        anyhow::Error::new(self)
    }
}

/// Write a byte slice atomically via `<filename>.tmp` + sync + rename.
pub(crate) fn atomic_write_file(path: &std::path::Path, data: &[u8]) -> Result<()> {
    use std::io::Write;
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("file");
    let tmp_path = path.with_file_name(format!("{file_name}.tmp"));
    {
        let mut f = std::fs::File::create(&tmp_path)?;
        f.write_all(data)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp_path, path)?;
    Ok(())
}

/// Current UTC timestamp in seconds since Unix epoch.
pub(crate) fn now_unix_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}
