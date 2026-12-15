use thiserror::Error;

/// Domain errors. The HTTP layer maps these onto status codes; other
/// transports (CLI, future MCP) map them however they like.
#[derive(Debug, Error)]
pub enum Error {
    /// The addressed object does not exist (or is not visible — existence
    /// never leaks).
    #[error("not found: {what}")]
    NotFound { what: String },

    /// The request would violate a uniqueness / state rule (path taken,
    /// folder not empty, protected node, invalid selector combination).
    #[error("conflict: {0}")]
    Conflict(String),

    /// The request itself is malformed or semantically invalid.
    #[error("invalid: {0}")]
    Invalid(String),

    /// The principal may not perform this operation.
    #[error("forbidden: {0}")]
    Forbidden(String),

    /// A proposed edit could not be merged cleanly against the live
    /// content. Carries the merged text *with conflict markers* so a
    /// reviewer can resolve it.
    #[error("merge conflict on `{path}`")]
    MergeConflict { path: String, merged: String },

    /// Failure inside a pluggable backend (embedder, index, ...).
    #[error("backend failure: {0}")]
    Backend(String),

    /// Storage-layer failure.
    #[error("storage: {0}")]
    Storage(String),
}

impl Error {
    /// Stable machine-readable error code (the reference product-style `file_not_found`).
    pub fn code(&self) -> &'static str {
        match self {
            Error::NotFound { .. } => "not_found",
            Error::Conflict(_) => "conflict",
            Error::Invalid(_) => "invalid",
            Error::Forbidden(_) => "forbidden",
            Error::MergeConflict { .. } => "merge_conflict",
            Error::Backend(_) => "backend_failure",
            Error::Storage(_) => "storage",
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Backend(e.to_string())
    }
}
