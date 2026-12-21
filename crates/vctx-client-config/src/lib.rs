use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use std::io::ErrorKind;
use std::path::PathBuf;

const DEFAULT_SERVER: &str = "http://localhost:8080";

#[derive(Default, Deserialize)]
struct ConfigFile {
    server: Option<String>,
    key_file: Option<PathBuf>,
    workspace: Option<String>,
}

pub struct Connection {
    pub server: String,
    pub key: Option<String>,
    pub workspace: Option<String>,
}

impl Connection {
    /// Flags and environment values parsed by the client take priority.
    pub fn load(
        server: Option<String>,
        key: Option<String>,
        workspace: Option<String>,
    ) -> Result<Self> {
        let Some(config_dir) = config_dir() else {
            return Ok(Self {
                server: server.unwrap_or_else(|| DEFAULT_SERVER.to_owned()),
                key,
                workspace,
            });
        };
        let config_path = config_dir.join("config.json");
        let config = match std::fs::read_to_string(&config_path) {
            Ok(text) => serde_json::from_str::<ConfigFile>(&text)
                .with_context(|| format!("invalid vContext config at {}", config_path.display()))?,
            Err(error) if error.kind() == ErrorKind::NotFound => ConfigFile::default(),
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("cannot read vContext config at {}", config_path.display())
                })
            }
        };

        let configured_server = config.server.as_deref().unwrap_or(DEFAULT_SERVER);
        let server = server.unwrap_or_else(|| configured_server.to_owned());
        // A saved credential and workspace belong to the configured endpoint.
        // In particular, --server must never forward the saved key elsewhere.
        let same_server = server.trim_end_matches('/') == configured_server.trim_end_matches('/');
        let key = match (key, config.key_file) {
            (None, Some(path)) if same_server => {
                let path = config_dir.join(path);
                let text = std::fs::read_to_string(&path)
                    .with_context(|| format!("cannot read vContext key file {}", path.display()))?;
                let key = text.trim();
                ensure!(
                    !key.is_empty(),
                    "vContext key file {} is empty",
                    path.display()
                );
                Some(key.to_owned())
            }
            (key, _) => key,
        };
        let workspace = workspace.or(config.workspace.filter(|_| same_server));

        Ok(Self {
            server,
            key,
            workspace,
        })
    }
}

fn config_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .map(|path| path.join("vcontext"))
}
