use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use std::io::ErrorKind;
use std::path::PathBuf;

mod login;
use login::{Login, OidcConfig};

const DEFAULT_SERVER: &str = "http://localhost:8080";

#[derive(Default, Deserialize)]
struct ConfigFile {
    server: Option<String>,
    key_file: Option<PathBuf>,
    workspace: Option<String>,
    oidc: Option<OidcConfig>,
}

#[derive(Clone)]
pub struct Connection {
    pub server: String,
    workspace: Option<String>,
    configured_workspace: Option<String>,
    key: Option<String>,
    login: Option<Login>,
}

impl Connection {
    /// Flags and environment values parsed by the client take priority.
    pub fn load(
        server: Option<String>,
        key: Option<String>,
        workspace: Option<String>,
    ) -> Result<Self> {
        let (dir, config) = read_config()?;

        let configured_server = config.server.as_deref().unwrap_or(DEFAULT_SERVER);
        let server = server.unwrap_or_else(|| configured_server.to_owned());
        // A saved credential and workspace belong to the configured endpoint.
        // In particular, --server must never forward the saved key elsewhere.
        let same_server = server.trim_end_matches('/') == configured_server.trim_end_matches('/');
        let login = if same_server && key.is_none() {
            match (&dir, config.oidc) {
                (Some(dir), Some(oidc)) if dir.join(login::SESSION_FILE).try_exists()? => {
                    Some(Login::new(dir.clone(), &server, oidc)?)
                }
                _ => None,
            }
        } else {
            None
        };
        let key = match (key, config.key_file, dir) {
            (None, Some(path), Some(dir)) if same_server && login.is_none() => {
                let path = dir.join(path);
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
            (key, _, _) => key,
        };
        Ok(Self {
            server,
            key,
            workspace,
            configured_workspace: config.workspace.filter(|_| same_server),
            login,
        })
    }

    pub fn has_credentials(&self) -> bool {
        self.login.is_some() || self.key.as_deref().is_some_and(|key| !key.is_empty())
    }

    pub async fn authorize(
        &self,
        mut request: reqwest::RequestBuilder,
    ) -> Result<reqwest::RequestBuilder> {
        let (token, signed_in_workspace) = match &self.login {
            Some(login) => {
                let session = login.session().await?;
                (Some(session.access_token), session.workspace)
            }
            None => (self.key.clone(), None),
        };
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        if let Some(workspace) = self
            .workspace
            .as_ref()
            .or(signed_in_workspace.as_ref())
            .or(self.configured_workspace.as_ref())
        {
            request = request.header("X-Workspace", workspace);
        }
        Ok(request)
    }

    pub async fn login(server: Option<String>, workspace: Option<String>) -> Result<String> {
        let (dir, config) = read_config()?;
        let dir = dir.context("cannot locate the vContext config directory")?;
        let configured_server = config.server.as_deref().unwrap_or(DEFAULT_SERVER);
        if let Some(server) = server {
            ensure!(
                server.trim_end_matches('/') == configured_server.trim_end_matches('/'),
                "login uses the server in vContext config; update config.json to switch servers"
            );
        }
        let oidc = config.oidc.context(
            "set oidc.issuer and oidc.client_id in vContext config.json before logging in",
        )?;
        Login::new(dir, configured_server, oidc)?
            .sign_in(workspace.or(config.workspace))
            .await
    }

    pub async fn logout() -> Result<()> {
        if let Some(dir) = config_dir() {
            login::sign_out(dir).await?;
        }
        Ok(())
    }
}

fn read_config() -> Result<(Option<PathBuf>, ConfigFile)> {
    let dir = config_dir();
    let Some(path) = dir.as_ref().map(|dir| dir.join("config.json")) else {
        return Ok((None, ConfigFile::default()));
    };
    let config = match std::fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text)
            .with_context(|| format!("invalid vContext config at {}", path.display()))?,
        Err(error) if error.kind() == ErrorKind::NotFound => ConfigFile::default(),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("cannot read vContext config at {}", path.display()))
        }
    };
    Ok((dir, config))
}

fn config_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .map(|path| path.join("vcontext"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn uses_the_signed_in_workspace_until_explicitly_overridden() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let server = "https://context.example.com";
        let oidc = json!({"issuer": "https://login.example.com", "client_id": "vcontext"});
        std::fs::write(
            dir.path().join(login::SESSION_FILE),
            serde_json::to_vec(&json!({
                "server": server,
                "oidc": oidc,
                "access_token": "personal-token",
                "expires_at": u64::MAX,
                "workspace": "signed-in-workspace"
            }))?,
        )?;
        let mut connection = Connection {
            server: server.to_owned(),
            workspace: None,
            configured_workspace: Some("configured-workspace".to_owned()),
            key: None,
            login: Some(Login::new(
                dir.path().to_owned(),
                server,
                serde_json::from_value(oidc)?,
            )?),
        };
        let http = reqwest::Client::new();
        let request = connection.authorize(http.get(server)).await?.build()?;
        assert_eq!(request.headers()["authorization"], "Bearer personal-token");
        assert_eq!(request.headers()["x-workspace"], "signed-in-workspace");

        connection.workspace = Some("explicit-workspace".to_owned());
        let request = connection.authorize(http.get(server)).await?.build()?;
        assert_eq!(request.headers()["x-workspace"], "explicit-workspace");
        Ok(())
    }
}
