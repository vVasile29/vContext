use anyhow::{anyhow, ensure, Context, Result};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

mod login;
use login::{Login, OidcConfig};

const DEFAULT_SERVER: &str = "http://localhost:8080";
const LEGACY_SESSION_FILE: &str = "session.json";

/// Connection settings for one vContext vault.
///
/// Named profiles use `sessions/<profile>.json` for their personal sign-in.
/// Keeping that path derived from the validated profile name prevents two
/// profiles from accidentally sharing a session file.
#[derive(Clone, Default, Deserialize)]
struct ProfileConfig {
    server: Option<String>,
    key_file: Option<PathBuf>,
    workspace: Option<String>,
    oidc: Option<OidcConfig>,
}

#[derive(Default, Deserialize)]
struct ConfigFile {
    // The original single-connection fields remain valid when `profiles` is
    // absent. This keeps existing installations working without a migration.
    server: Option<String>,
    key_file: Option<PathBuf>,
    workspace: Option<String>,
    oidc: Option<OidcConfig>,
    #[serde(default)]
    profiles: BTreeMap<String, ProfileConfig>,
    default_profile: Option<String>,
}

impl ConfigFile {
    fn legacy_profile(&self) -> ProfileConfig {
        ProfileConfig {
            server: self.server.clone(),
            key_file: self.key_file.clone(),
            workspace: self.workspace.clone(),
            oidc: self.oidc.clone(),
        }
    }
}

struct SelectedConfig {
    name: Option<String>,
    config: ProfileConfig,
}

#[derive(Clone)]
pub struct Connection {
    pub server: String,
    profile: Option<String>,
    workspace: Option<String>,
    configured_workspace: Option<String>,
    key: Option<String>,
    login: Option<Login>,
}

impl Connection {
    /// Load the default profile, or the legacy single connection when no
    /// profiles are configured.
    pub fn load(
        server: Option<String>,
        key: Option<String>,
        workspace: Option<String>,
    ) -> Result<Self> {
        Self::load_with_profile(server, key, workspace, None)
    }

    /// Load a named profile, or the default/legacy connection when `profile`
    /// is `None`. Explicit flags and environment values take priority.
    ///
    /// Saved credentials and the configured workspace belong to the configured
    /// endpoint. In particular, `--server` must never forward a profile's key
    /// or session to a different server.
    pub fn load_with_profile(
        server: Option<String>,
        key: Option<String>,
        workspace: Option<String>,
        profile: Option<String>,
    ) -> Result<Self> {
        let (dir, config) = read_config()?;
        let SelectedConfig { name, config } = select_profile(&config, profile.as_deref())?;
        let ProfileConfig {
            server: configured_server,
            key_file: configured_key_file,
            workspace: configured_workspace,
            oidc: configured_oidc,
        } = config;
        let configured_server = configured_server.as_deref().unwrap_or(DEFAULT_SERVER);
        let server = server.unwrap_or_else(|| configured_server.to_owned());
        let same_server = server.trim_end_matches('/') == configured_server.trim_end_matches('/');

        let session_path = dir
            .as_ref()
            .map(|dir| profile_session_path(dir, name.as_deref()));
        let login = if same_server && key.is_none() {
            match (configured_oidc, session_path) {
                (Some(oidc), Some(path)) if path.try_exists()? => {
                    Some(Login::new(path, &server, oidc)?)
                }
                _ => None,
            }
        } else {
            None
        };

        let key = match (key, configured_key_file, dir) {
            (None, Some(path), Some(dir)) if same_server && login.is_none() => {
                let path = resolve_from_dir(&dir, path);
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
            profile: name,
            workspace,
            configured_workspace: configured_workspace.filter(|_| same_server),
            key,
            login,
        })
    }

    /// The selected profile name, or `None` for a legacy single connection.
    pub fn profile_name(&self) -> Option<&str> {
        self.profile.as_deref()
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

    /// Log in using the default profile or the original single connection.
    pub async fn login(server: Option<String>, workspace: Option<String>) -> Result<String> {
        Self::login_with_profile(server, workspace, None).await
    }

    /// Log in to a named profile and save its session separately from other
    /// profiles. The profile's server and OIDC settings come from config.json.
    pub async fn login_with_profile(
        server: Option<String>,
        workspace: Option<String>,
        profile: Option<String>,
    ) -> Result<String> {
        let (dir, config) = read_config()?;
        let dir = dir.context("cannot locate the vContext config directory")?;
        let SelectedConfig { name, config } = select_profile(&config, profile.as_deref())?;
        let configured_server = config.server.unwrap_or_else(|| DEFAULT_SERVER.to_owned());
        if let Some(server) = server {
            ensure!(
                server.trim_end_matches('/') == configured_server.trim_end_matches('/'),
                "login uses the server in the selected vContext profile; use --profile or update config.json"
            );
        }
        let oidc = config.oidc.context(
            "set oidc.issuer and oidc.client_id in the selected vContext profile before logging in",
        )?;
        let session_path = profile_session_path(&dir, name.as_deref());
        Login::new(session_path, &configured_server, oidc)?
            .sign_in(workspace.or(config.workspace))
            .await
    }

    /// Remove the saved personal sign-in from the default/legacy connection.
    pub async fn logout() -> Result<()> {
        Self::logout_with_profile(None).await
    }

    /// Remove only the selected profile's saved personal sign-in. Configured
    /// API key files are deliberately left untouched.
    pub async fn logout_with_profile(profile: Option<String>) -> Result<()> {
        let (dir, config) = read_config()?;
        let Some(dir) = dir else {
            return Ok(());
        };
        let SelectedConfig { name, .. } = select_profile(&config, profile.as_deref())?;
        let session_path = profile_session_path(&dir, name.as_deref());
        login::sign_out(session_path).await
    }
}

fn select_profile(config: &ConfigFile, requested: Option<&str>) -> Result<SelectedConfig> {
    let requested = requested
        .map(str::to_owned)
        .or_else(|| config.default_profile.clone());
    if let Some(name) = requested {
        validate_profile_name(&name)?;
        let selected = config.profiles.get(&name).ok_or_else(|| {
            let available = config
                .profiles
                .keys()
                .cloned()
                .collect::<Vec<_>>()
                .join(", ");
            if available.is_empty() {
                anyhow!("vContext profile `{name}` is not configured")
            } else {
                anyhow!("vContext profile `{name}` is not configured; available: {available}")
            }
        })?;
        return Ok(SelectedConfig {
            name: Some(name),
            config: selected.clone(),
        });
    }

    if !config.profiles.is_empty() {
        let available = config
            .profiles
            .keys()
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        return Err(anyhow!(
            "no vContext profile selected; use --profile <name> or set default_profile (available: {available})"
        ));
    }

    Ok(SelectedConfig {
        name: None,
        config: config.legacy_profile(),
    })
}

fn validate_profile_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name != "."
            && name != ".."
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')),
        "invalid vContext profile name `{name}`; use letters, numbers, '.', '_' or '-'"
    );
    Ok(())
}

fn profile_session_path(dir: &Path, profile: Option<&str>) -> PathBuf {
    match profile {
        Some(name) => dir.join("sessions").join(format!("{name}.json")),
        None => dir.join(LEGACY_SESSION_FILE),
    }
}

fn resolve_from_dir(dir: &Path, path: PathBuf) -> PathBuf {
    if path.is_absolute() {
        path
    } else {
        dir.join(path)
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

    #[test]
    fn named_profiles_have_independent_settings_and_sessions() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let config: ConfigFile = serde_json::from_value(json!({
            "default_profile": "tipfela",
            "profiles": {
                "tipfela": {
                    "server": "https://context.tipfela.de",
                    "key_file": "tipfela-key",
                    "oidc": {"issuer": "https://login.tipfela.de/realms/prod", "client_id": "vcontext"}
                },
                "vcontext": {
                    "server": "https://context.vasile.digital",
                    "key_file": "personal-key",
                    "oidc": {"issuer": "https://login.vasile.digital/realms/prod", "client_id": "vcontext"}
                }
            }
        }))?;

        let tipfela = select_profile(&config, Some("tipfela"))?;
        assert_eq!(tipfela.name.as_deref(), Some("tipfela"));
        assert_eq!(
            tipfela.config.server.as_deref(),
            Some("https://context.tipfela.de")
        );
        assert_eq!(
            profile_session_path(dir.path(), tipfela.name.as_deref()),
            dir.path().join("sessions/tipfela.json")
        );

        let personal = select_profile(&config, Some("vcontext"))?;
        assert_eq!(
            personal.config.server.as_deref(),
            Some("https://context.vasile.digital")
        );
        assert_eq!(
            profile_session_path(dir.path(), personal.name.as_deref()),
            dir.path().join("sessions/vcontext.json")
        );

        let default = select_profile(&config, None)?;
        assert_eq!(default.name.as_deref(), Some("tipfela"));
        Ok(())
    }

    #[test]
    fn profiles_require_an_explicit_or_default_selection() -> Result<()> {
        let config: ConfigFile = serde_json::from_value(json!({
            "profiles": {
                "one": {"server": "https://one.example.com"},
                "two": {"server": "https://two.example.com"}
            }
        }))?;
        let error = match select_profile(&config, None) {
            Ok(_) => panic!("a profile selection was required"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("--profile"));
        assert!(select_profile(&config, Some("two")).is_ok());
        Ok(())
    }

    #[test]
    fn legacy_config_keeps_its_original_session_path() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let config: ConfigFile = serde_json::from_value(json!({
            "server": "https://context.example.com",
            "key_file": "api-key"
        }))?;
        let selected = select_profile(&config, None)?;
        assert!(selected.name.is_none());
        assert_eq!(
            profile_session_path(dir.path(), selected.name.as_deref()),
            dir.path().join("session.json")
        );
        Ok(())
    }

    #[test]
    fn profile_names_cannot_escape_the_session_directory() {
        assert!(validate_profile_name("../other").is_err());
        assert!(validate_profile_name("").is_err());
        assert!(validate_profile_name(".").is_err());
        assert!(validate_profile_name("team-a").is_ok());
    }

    #[tokio::test]
    async fn uses_the_signed_in_workspace_until_explicitly_overridden() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let server = "https://context.example.com";
        let oidc = json!({"issuer": "https://login.example.com", "client_id": "vcontext"});
        std::fs::write(
            dir.path().join("session.json"),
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
            profile: None,
            workspace: None,
            configured_workspace: Some("configured-workspace".to_owned()),
            key: None,
            login: Some(Login::new(
                dir.path().join("session.json"),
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
