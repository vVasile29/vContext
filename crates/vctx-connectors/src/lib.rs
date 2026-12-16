//! Builtin connectors. Registry maps `source.connector` names to
//! implementations; new sources systems are new entries here (or separate
//! `vctx-conn-*` crates contributing to the same registry).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use vctx_core::connect::{Connector, ConnectorError, ConnectorResult};

pub mod fs;
pub mod git;
pub mod web;

/// Name → connector. The server builds one and shares it with the
/// scheduler and the REST sync endpoint.
#[derive(Clone, Default)]
pub struct Registry {
    by_name: Arc<HashMap<&'static str, Arc<dyn Connector>>>,
}

impl Registry {
    /// The builtin set: `fs`, `git`, `web`.
    pub fn builtin() -> Self {
        let mut m: HashMap<&'static str, Arc<dyn Connector>> = HashMap::new();
        m.insert(fs::FsConnector.name(), Arc::new(fs::FsConnector));
        m.insert(git::GitConnector.name(), Arc::new(git::GitConnector));
        m.insert(web::WebConnector.name(), Arc::new(web::WebConnector));
        Self {
            by_name: Arc::new(m),
        }
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Connector>> {
        self.by_name.get(name).cloned()
    }

    pub fn names(&self) -> Vec<&'static str> {
        let mut v: Vec<_> = self.by_name.keys().copied().collect();
        v.sort();
        v
    }
}

/// Only markdown gets imported — the repository is markdown-native, and
/// slurping binaries into passages helps nobody.
pub(crate) fn is_markdown(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("md") | Some("markdown")
    )
}

/// Walk a directory tree collecting markdown files, skipping dot-dirs and
/// `node_modules`/`target`/`vendor` noise. Manual stack: no walkdir dep.
pub(crate) fn collect_markdown(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if p.is_dir() {
                if name.starts_with('.')
                    || matches!(name.as_str(), "node_modules" | "target" | "vendor")
                {
                    continue;
                }
                stack.push(p);
            } else if is_markdown(&p) {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

/// Path relative to root with `/` separators (source-of-truth id shape).
pub(crate) fn rel_id(root: &Path, file: &Path) -> String {
    file.strip_prefix(root)
        .unwrap_or(file)
        .to_string_lossy()
        .replace('\\', "/")
}

pub(crate) fn cfg_str(config: &serde_json::Value, key: &str) -> ConnectorResult<PathBuf> {
    config
        .get(key)
        .and_then(|v| v.as_str())
        .map(PathBuf::from)
        .ok_or_else(|| ConnectorError::Config(format!("`{key}` is required (string)")))
}

pub(crate) fn io_err(err: std::io::Error) -> ConnectorError {
    ConnectorError::Transport(err.to_string())
}
