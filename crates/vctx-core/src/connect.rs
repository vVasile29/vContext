//! The connector seam (DESIGN.md §8). A connector turns an external system
//! into markdown `Item`s relative to a cursor; everything after `poll` —
//! node resolution, change creation, protection, review, ACLs — is the
//! ordinary write path. Connectors never touch storage.
//!
//! IO-free by design: implementations live in `vctx-connectors`, the sync
//! engine that runs them lives beside `Services`.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

/// What a connector can promise, surfaced before a source is created.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Capabilities {
    /// Poll reports `ItemAction::Delete` for removed documents.
    pub reports_deletes: bool,
    /// A human-readable summary of what validate() saw (e.g. file count).
    pub summary: String,
}

/// Whether an item creates/updates or removes its target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ItemAction {
    Upsert,
    Delete,
}

/// One changed document from the external system.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Item {
    /// Path-ish identity inside the source; becomes the file path under the
    /// source's target folder (e.g. `guides/setup.md`).
    pub external_id: String,
    /// Markdown body (`Delete` items carry none).
    #[serde(default)]
    pub body_markdown: String,
    pub action: ItemAction,
}

/// Errors a connector raises about its own config/transport — mapped to
/// `Error::Invalid`/`Error::Backend` by the sync engine's caller.
#[derive(Debug, thiserror::Error)]
pub enum ConnectorError {
    #[error("invalid connector config: {0}")]
    Config(String),
    #[error("connector transport failure: {0}")]
    Transport(String),
}

pub type ConnectorResult<T> = std::result::Result<T, ConnectorError>;

/// A source of markdown. One implementation per external system; the
/// registry in `vctx-connectors` maps `source.connector` names to these.
#[async_trait]
pub trait Connector: Send + Sync {
    /// Stable registry name (`"fs"`, `"git"`, ...).
    fn name(&self) -> &'static str;

    /// Cheap sanity check of a config before a source is persisted.
    fn validate(&self, config: &serde_json::Value) -> ConnectorResult<Capabilities>;

    /// Everything changed since `cursor` (opaque, connector-owned; empty =
    /// from the beginning). Returns the fresh cursor to persist afterwards —
    /// even on partial success the engine stores what `poll` returned, so
    /// cursors must be monotone and idempotent to replay.
    async fn poll(
        &self,
        config: &serde_json::Value,
        cursor: &str,
    ) -> ConnectorResult<(Vec<Item>, String)>;
}
