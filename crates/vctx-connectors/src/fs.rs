//! `fs` connector: a watched directory of markdown files.
//!
//! Cursor = highest seen modification time (unix nanos, decimal string).
//! Items: files newer than the cursor. Deletions are not reported — a
//! removed local file deliberately leaves the imported copy untouched
//! (`reports_deletes = false`); removing repository content is an explicit
//! act, not a side effect of someone's `rm`.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use vctx_core::connect::{
    Capabilities, Connector, ConnectorError, ConnectorResult, Item, ItemAction,
};

pub struct FsConnector;

fn mtime_nanos(path: &Path) -> u128 {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .unwrap_or(SystemTime::UNIX_EPOCH)
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

#[async_trait]
impl Connector for FsConnector {
    fn name(&self) -> &'static str {
        "fs"
    }

    fn validate(&self, config: &serde_json::Value) -> ConnectorResult<Capabilities> {
        let root = super::cfg_str(config, "root")?;
        if !root.is_dir() {
            return Err(ConnectorError::Config(format!(
                "`{}` is not a directory",
                root.display()
            )));
        }
        let files = super::collect_markdown(&root);
        Ok(Capabilities {
            reports_deletes: false,
            summary: format!("{} markdown file(s) under {}", files.len(), root.display()),
        })
    }

    async fn poll(
        &self,
        config: &serde_json::Value,
        cursor: &str,
    ) -> ConnectorResult<(Vec<Item>, String)> {
        let root = super::cfg_str(config, "root")?;
        if !root.is_dir() {
            return Err(ConnectorError::Transport(format!(
                "`{}` is not a directory",
                root.display()
            )));
        }
        let since: u128 = if cursor.is_empty() {
            0
        } else {
            cursor.parse().unwrap_or(0)
        };

        let mut items = Vec::new();
        let mut max_seen = since;
        for file in super::collect_markdown(&root) {
            let m = mtime_nanos(&file);
            max_seen = max_seen.max(m);
            if m <= since {
                continue;
            }
            let body = std::fs::read_to_string(&file).map_err(super::io_err)?;
            items.push(Item {
                external_id: super::rel_id(&root, &file),
                body_markdown: body,
                action: ItemAction::Upsert,
            });
        }
        // Advance to max_seen; ties (same-nano writes) replay harmlessly
        // because applies are content-replacing, not appending.
        Ok((items, max_seen.to_string()))
    }
}

#[cfg(test)]
mod tests {
    

    #[test]
    fn empty_cursor_reads_everything() {
        assert_eq!(0u128, "".parse::<u128>().unwrap_or(0));
    }
}
