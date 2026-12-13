use thiserror::Error;

pub type Result<T> = std::result::Result<T, AppError>;

#[derive(Debug, Error)]
pub enum AppError {
    #[error("{0}")]
    Usage(String),

    #[error("{0}")]
    NotFound(String),

    #[error("{0}")]
    Ambiguous(String),

    #[error("unsupported database schema version {found} (expected <= {expected})")]
    SchemaVersion { found: i64, expected: i64 },

    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),

    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("protobuf decode error: {0}")]
    ProtoDecode(#[from] prost::DecodeError),

    #[error("ingest error: {0}")]
    Ingest(String),

    #[error("budget assertion failed")]
    BudgetViolation,

    #[error("{0}")]
    Other(String),
}

impl AppError {
    /// Process exit code per specification:
    /// - 1: CI budget violation
    /// - 2: Operational / usage / I/O error
    pub fn exit_code(&self) -> u8 {
        match self {
            AppError::BudgetViolation => 1,
            _ => 2,
        }
    }
}
