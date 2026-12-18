//! `git` connector: markdown docs tracked in a (local) git repository.
//!
//! Cursor = the HEAD commit sha last synced. Between two shas the real
//! `git diff --name-status` drives a precise upsert/delete item set; if the
//! stored cursor is unknown to the repo (history rewrite, first run) the
//! connector degrades to a full sweep of `ls-tree` at HEAD.
//!
//! Local paths only in the POC — remote URLs would mean credentials, which
//! belong to a deployment story, not a storage primitive.

use std::path::Path;
use std::process::Stdio;

use async_trait::async_trait;
use tokio::process::Command;
use vctx_core::connect::{
    Capabilities, Connector, ConnectorError, ConnectorResult, Item, ItemAction,
};

pub struct GitConnector;

async fn git(repo: &Path, args: &[&str]) -> ConnectorResult<Vec<u8>> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(super::io_err)?
        .wait_with_output()
        .await
        .map_err(super::io_err)?;
    if !out.status.success() {
        return Err(ConnectorError::Transport(format!(
            "git {} failed: {}",
            args.first().copied().unwrap_or(""),
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(out.stdout)
}

fn is_doc(path: &str) -> bool {
    let p = Path::new(path);
    super::is_markdown(p)
}

async fn show_head(repo: &Path, path: &str) -> ConnectorResult<String> {
    let bytes = git(repo, &["show", &format!("HEAD:{path}")]).await?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

async fn full_sweep(repo: &Path) -> ConnectorResult<Vec<Item>> {
    let listing = git(repo, &["ls-tree", "-r", "-z", "--name-only", "HEAD"]).await?;
    let mut items = Vec::new();
    for entry in listing.split(|b| *b == 0).filter(|e| !e.is_empty()) {
        let path = String::from_utf8_lossy(entry).into_owned();
        if !is_doc(&path) {
            continue;
        }
        items.push(Item {
            external_id: path.clone(),
            body_markdown: show_head(repo, &path).await?,
            action: ItemAction::Upsert,
        });
    }
    Ok(items)
}

#[async_trait]
impl Connector for GitConnector {
    fn name(&self) -> &'static str {
        "git"
    }

    fn validate(&self, config: &serde_json::Value) -> ConnectorResult<Capabilities> {
        let repo = super::cfg_str(config, "repo")?;
        if !repo.is_dir() {
            return Err(ConnectorError::Config(format!(
                "`{}` is not a directory",
                repo.display()
            )));
        }
        // Blocking call on a validate path is fine: it is a local stat-level
        // spawn behind an admin click, not a hot loop.
        let ok = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["rev-parse", "--git-dir"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !ok {
            return Err(ConnectorError::Config(format!(
                "`{}` is not a git repository",
                repo.display()
            )));
        }
        Ok(Capabilities {
            reports_deletes: true,
            summary: "git history diff since last synced commit".into(),
        })
    }

    async fn poll(
        &self,
        config: &serde_json::Value,
        cursor: &str,
    ) -> ConnectorResult<(Vec<Item>, String)> {
        let repo = super::cfg_str(config, "repo")?;
        let head_bytes = git(&repo, &["rev-parse", "HEAD"]).await?;
        let head = String::from_utf8_lossy(&head_bytes).trim().to_string();
        if head == cursor {
            return Ok((Vec::new(), head));
        }

        // Unknown/expired cursor → full sweep. Otherwise the precise diff.
        let cursor_known = !cursor.is_empty()
            && git(&repo, &["cat-file", "-e", &format!("{cursor}^{{commit}}")])
                .await
                .is_ok();
        if !cursor_known {
            return Ok((full_sweep(&repo).await?, head));
        }

        let raw = git(
            &repo,
            &["diff", "--name-status", "-z", cursor, "HEAD", "--"],
        )
        .await?;
        let mut items = Vec::new();
        let mut parts: Vec<String> = raw
            .split(|b| *b == 0)
            .filter(|e| !e.is_empty())
            .map(|p| String::from_utf8_lossy(p).into_owned())
            .collect();
        let mut idx = 0usize;
        while idx < parts.len() {
            let st = std::mem::take(&mut parts[idx]);
            idx += 1;
            let (old, new) = if st.starts_with('R') || st.starts_with('C') {
                // rename/copy records carry two paths: source then target
                let a = parts.get(idx).cloned();
                let b = parts.get(idx + 1).cloned();
                idx += 2;
                (a, b)
            } else {
                (None, parts.get(idx).cloned())
            };
            idx += if st.starts_with('R') || st.starts_with('C') {
                0
            } else {
                1
            };
            let Some(target) = new else { break };
            if let Some(old) = old.filter(|p| is_doc(p)) {
                items.push(Item {
                    external_id: old,
                    body_markdown: String::new(),
                    action: ItemAction::Delete,
                });
            }
            if st.starts_with('D') {
                if is_doc(&target) {
                    items.push(Item {
                        external_id: target,
                        body_markdown: String::new(),
                        action: ItemAction::Delete,
                    });
                }
            } else if is_doc(&target) {
                items.push(Item {
                    external_id: target.clone(),
                    body_markdown: show_head(&repo, &target).await?,
                    action: ItemAction::Upsert,
                });
            }
        }
        Ok((items, head))
    }
}
