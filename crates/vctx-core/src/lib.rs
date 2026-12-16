//! vContext core domain.
//!
//! Pure logic only: identifiers, domain types, errors, markdown-aware
//! chunking, the [`embed::Embedder`] seam, and three-way merge. This crate
//! performs no IO — storage lives in `vctx-db`, transport in `vctx-server`.

pub mod chunk;
pub mod connect;
pub mod embed;
pub mod error;
pub mod expand;
pub mod ids;
pub mod merge;
pub mod model;
pub mod page;
pub mod skill;

pub use error::Error;
pub use ids::Id;
pub use model::*;

/// Crate result alias.
pub type Result<T> = std::result::Result<T, Error>;
