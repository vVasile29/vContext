//! Boundary between sqlx errors and domain errors.

use sqlx::Error as Sq;
use vctx_core::Error;

/// Map a driver error onto a domain error. Unique violations become
/// `Conflict` (path taken, duplicate name); everything else is opaque
/// `Storage` so internals don't leak to clients.
pub fn e(error: Sq) -> Error {
    if let Sq::Database(db) = &error {
        if db.code().as_deref() == Some("23505") {
            return Error::Conflict("an item with the same name already exists here".into());
        }
        if db.code().as_deref() == Some("23503") {
            return Error::Conflict("referenced item does not exist".into());
        }
    }
    tracing::warn!(%error, "storage error");
    Error::Storage("internal storage failure".into())
}
