//! vContext Postgres backend.
//!
//! One database, one implementation of every storage seam:
//! - [`nodes`]   — the tree (recursive CTEs; path is always a view)
//! - [`changes`] — changes/edits persistence
//! - [`index`]   — chunk → passage → embedding pipeline
//! - [`search`]  — keyword (FTS) / vector (pgvector) / regex + RRF fusion
//! - [`keys`]    — API keys, one-shot workspace bootstrap
//! - [`acl`]     — per-key access levels over the tree
//! - [`services`]— the operations the transports call; owns transactions
//!
//! Everything speaks in `vctx-core` types. Driver errors are mapped at the
//! boundary ([`err`]) so `sqlx` never leaks upward.

pub mod acl;
pub mod changes;
pub mod err;
pub mod git;
pub mod idempotency;
pub mod index;
pub mod keys;
pub mod nodes;
pub mod pool;
pub mod search;
pub mod services;
pub mod sources;
pub mod users;

pub use pool::Db;

/// Run migrations and seed the default embedding generation.
pub async fn bootstrap(db: &Db) -> vctx_core::Result<()> {
    sqlx::migrate!()
        .run(db.pool())
        .await
        .map_err(|e| vctx_core::Error::Storage(e.to_string()))?;
    tracing::info!("migrations applied");
    Ok(())
}
