//! Typed errors. Corrupt data and conflicts always surface; nothing is swallowed.

use std::path::PathBuf;

#[derive(Debug, thiserror::Error)]
pub enum ArcError {
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("io error at {}: {source}", path.display())]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("CAS conflict on {kind}/{id}: expected generation {expected}, found {actual}")]
    Conflict {
        kind: String,
        id: String,
        expected: u64,
        actual: u64,
    },
    #[error("{kind}/{id} not found")]
    NotFound { kind: String, id: String },
    #[error("{kind}/{id} already exists")]
    AlreadyExists { kind: String, id: String },
    #[error("corrupt row in {table} ({id}): {detail}")]
    CorruptRow {
        table: String,
        id: String,
        detail: String,
    },
    #[error("invalid {what}: {detail}")]
    Invalid { what: &'static str, detail: String },
    #[error("database schema version {found} is newer than supported version {supported}")]
    SchemaTooNew { found: u32, supported: u32 },
    #[error("database schema version {found} needs an upgrade to version {supported}")]
    SchemaTooOld { found: u32, supported: u32 },
    #[error(
        "another migration or update of the agent's database is in progress; no engine or database was changed. Run the same command again in a minute"
    )]
    CompatibilityBusy,
    #[error(
        "a v1 daemon holds mutation locks ({}); stop it before importing",
        locks.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(", ")
    )]
    V1LockHeld { locks: Vec<PathBuf> },
    #[error("bundle-meta.json at {} is unusable: {detail}", path.display())]
    BundleMeta { path: PathBuf, detail: String },
    #[error("bundle `state/` is not git-ignored ({detail}); refusing to enable bundle sync")]
    StateNotIgnored { detail: String },
    #[error("idempotency key `{key}` was journaled with a different digest")]
    DigestMismatch { key: String },
}

impl ArcError {
    /// Another process holds SQLite or the installation's compatibility lock.
    pub fn is_busy(&self) -> bool {
        matches!(self, Self::CompatibilityBusy)
            || matches!(
                self,
                Self::Sqlite(rusqlite::Error::SqliteFailure(inner, _))
                    if matches!(
                        inner.code,
                        rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                    )
            )
    }
}

pub type Result<T> = std::result::Result<T, ArcError>;

pub(crate) fn io_err(path: &std::path::Path, source: std::io::Error) -> ArcError {
    ArcError::Io {
        path: path.to_path_buf(),
        source,
    }
}
