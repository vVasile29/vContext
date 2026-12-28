use anyhow::{bail, ensure, Context, Result};
use reqwest::{Client, Url};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::time::{sleep_until, Instant};

const DEVICE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";

#[derive(Clone, Deserialize, PartialEq, Serialize)]
pub(super) struct OidcConfig {
    issuer: String,
    client_id: String,
}

#[derive(Clone)]
pub(super) struct Login {
    session_path: PathBuf,
    lock_path: PathBuf,
    server: String,
    oidc: OidcConfig,
}

#[derive(Deserialize)]
struct Discovery {
    issuer: String,
    device_authorization_endpoint: String,
    token_endpoint: String,
}

#[derive(Deserialize)]
struct DeviceCode {
    device_code: String,
    user_code: String,
    verification_uri: String,
    verification_uri_complete: Option<String>,
    expires_in: u64,
    interval: Option<u64>,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: u64,
}

#[derive(Deserialize)]
struct OAuthError {
    error: String,
}

#[derive(Deserialize, Serialize)]
pub(super) struct Session {
    server: String,
    oidc: OidcConfig,
    pub(super) access_token: String,
    refresh_token: Option<String>,
    expires_at: u64,
    pub(super) workspace: Option<String>,
}

impl Login {
    pub(super) fn new(session_path: PathBuf, server: &str, oidc: OidcConfig) -> Result<Self> {
        let server = server.trim_end_matches('/').to_owned();
        secure_url(&server).context("invalid vContext server URL for personal login")?;
        secure_url(&oidc.issuer).context("invalid OIDC issuer URL")?;
        ensure!(!oidc.client_id.trim().is_empty(), "OIDC client_id is empty");
        let lock_path = session_path.with_extension("lock");
        Ok(Self {
            session_path,
            lock_path,
            server,
            oidc,
        })
    }

    pub(super) async fn sign_in(&self, workspace: Option<String>) -> Result<String> {
        self.prepare_session_dir()?;
        let http = http_client()?;
        let discovery = self.discover(&http).await?;
        let device: DeviceCode = http
            .post(secure_url(&discovery.device_authorization_endpoint)?)
            .form(&[
                ("client_id", self.oidc.client_id.as_str()),
                ("scope", "openid"),
            ])
            .send()
            .await
            .context("could not start device sign-in")?
            .error_for_status()
            .context("device sign-in was rejected by the identity provider")?
            .json()
            .await
            .context("invalid device sign-in response")?;

        let verification_uri = secure_url(&device.verification_uri)?;
        let link = device
            .verification_uri_complete
            .as_deref()
            .map(secure_url)
            .transpose()?;
        println!(
            "Open {} to sign in.",
            link.as_ref().unwrap_or(&verification_uri)
        );
        println!("If prompted, enter code: {}", device.user_code);

        let token_endpoint = secure_url(&discovery.token_endpoint)?;
        let deadline = Instant::now() + Duration::from_secs(device.expires_in);
        let mut interval = Duration::from_secs(device.interval.unwrap_or(5).max(1));
        let token = loop {
            let next_poll = Instant::now() + interval;
            ensure!(
                next_poll < deadline,
                "sign-in expired; run `vctx login` again"
            );
            sleep_until(next_poll).await;
            let response = tokio::time::timeout_at(
                deadline,
                token_request(
                    &http,
                    &token_endpoint,
                    &[
                        ("grant_type", DEVICE_GRANT),
                        ("client_id", &self.oidc.client_id),
                        ("device_code", &device.device_code),
                    ],
                ),
            )
            .await
            .context("sign-in expired; run `vctx login` again")??;
            match response {
                Ok(token) => break token,
                Err(error) if error.error == "authorization_pending" => {}
                Err(error) if error.error == "slow_down" => interval += Duration::from_secs(5),
                Err(error) if error.error == "access_denied" => bail!("sign-in was declined"),
                Err(error) if error.error == "expired_token" => {
                    bail!("sign-in expired; run `vctx login` again")
                }
                Err(_) => bail!("the identity provider rejected device sign-in"),
            }
        };
        let mut request = http
            .get(format!("{}/v1/me", self.server))
            .bearer_auth(&token.access_token);
        if let Some(workspace) = workspace {
            request = request.header("X-Workspace", workspace);
        }
        let response = request
            .send()
            .await
            .context("could not verify vContext membership")?;
        let status = response.status();
        let profile: serde_json::Value =
            response.json().await.context("invalid vContext response")?;
        if !status.is_success() {
            let message = profile["error"]["message"]
                .as_str()
                .unwrap_or("vContext did not accept the sign-in");
            bail!("HTTP {status}: {message}");
        }
        ensure!(
            profile["kind"] == "user",
            "vContext did not confirm a personal identity"
        );
        let actor = profile["actor"]
            .as_str()
            .context("missing vContext user name")?;
        let role = profile["role"].as_str().unwrap_or("member");
        let workspace = profile["workspaceId"]
            .as_str()
            .context("missing vContext workspace ID")?;
        let _lock = lock_session(self.lock_path.clone()).await?;
        self.store(token, None, Some(workspace.to_owned()))?;
        Ok(format!("Signed in to {} as {actor} ({role}).", self.server))
    }

    pub(super) async fn session(&self) -> Result<Session> {
        let read_session = || -> Result<Session> {
            let session: Session = read_json(&self.session_path)
                .context("cannot read your vContext sign-in; run `vctx login`")?;
            ensure!(
                session.server == self.server && session.oidc == self.oidc,
                "saved sign-in is for different settings; run `vctx login` again"
            );
            Ok(session)
        };
        let session = read_session()?;
        if session.expires_at > now()? + 30 {
            return Ok(session);
        }
        // Wait for other client processes before using a potentially rotating refresh token.
        let _lock = lock_session(self.lock_path.clone()).await?;
        let session = read_session()?;
        if session.expires_at > now()? + 30 {
            return Ok(session);
        }
        let Some(refresh_token) = session.refresh_token else {
            ensure!(
                session.expires_at > now()?,
                "sign-in expired; run `vctx login` again"
            );
            return Ok(session);
        };
        let http = http_client()?;
        let discovery = self.discover(&http).await?;
        let response = token_request(
            &http,
            &secure_url(&discovery.token_endpoint)?,
            &[
                ("grant_type", "refresh_token"),
                ("client_id", &self.oidc.client_id),
                ("refresh_token", &refresh_token),
            ],
        )
        .await?;
        match response {
            Ok(token) => self.store(token, Some(refresh_token), session.workspace),
            Err(error) if error.error == "invalid_grant" => {
                bail!("sign-in expired or was revoked; run `vctx login` again")
            }
            Err(_) => bail!("the identity provider could not refresh your sign-in"),
        }
    }

    async fn discover(&self, http: &Client) -> Result<Discovery> {
        let issuer = self.oidc.issuer.trim_end_matches('/');
        let discovery: Discovery = http
            .get(format!("{issuer}/.well-known/openid-configuration"))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await
            .context("invalid OIDC discovery document")?;
        ensure!(
            discovery.issuer.trim_end_matches('/') == issuer,
            "OIDC issuer mismatch"
        );
        Ok(discovery)
    }

    fn prepare_session_dir(&self) -> Result<()> {
        let dir = session_dir(&self.session_path);
        std::fs::create_dir_all(dir).with_context(|| {
            format!(
                "could not create vContext session directory {}",
                dir.display()
            )
        })
    }

    fn store(
        &self,
        token: TokenResponse,
        previous_refresh_token: Option<String>,
        workspace: Option<String>,
    ) -> Result<Session> {
        let session = Session {
            server: self.server.clone(),
            oidc: self.oidc.clone(),
            access_token: token.access_token,
            refresh_token: token.refresh_token.or(previous_refresh_token),
            expires_at: now()?.saturating_add(token.expires_in),
            workspace,
        };
        self.prepare_session_dir()?;
        // NamedTempFile is private by default and persist replaces the session atomically.
        let dir = session_dir(&self.session_path);
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        serde_json::to_writer(&mut file, &session)?;
        file.as_file().sync_all()?;
        file.persist(&self.session_path)
            .context("could not save the vContext sign-in")?;
        Ok(session)
    }
}

pub(super) async fn sign_out(session_path: PathBuf) -> Result<()> {
    if !session_path.try_exists()? {
        return Ok(());
    }
    let _lock = lock_session(session_path.with_extension("lock")).await?;
    match std::fs::remove_file(&session_path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).context("could not remove the saved vContext sign-in"),
    }
}

fn session_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

async fn lock_session(path: PathBuf) -> Result<File> {
    tokio::task::spawn_blocking(move || {
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)?;
        fs2::FileExt::lock_exclusive(&file)?;
        Ok(file)
    })
    .await?
}

async fn token_request(
    http: &Client,
    endpoint: &Url,
    form: &[(&str, &str)],
) -> Result<Result<TokenResponse, OAuthError>> {
    let response = http.post(endpoint.clone()).form(form).send().await?;
    if response.status().is_success() {
        Ok(Ok(response
            .json()
            .await
            .context("invalid OIDC token response")?))
    } else {
        Ok(Err(response
            .json()
            .await
            .context("OIDC token request failed")?))
    }
}

fn secure_url(raw: &str) -> Result<Url> {
    let url = Url::parse(raw)?;
    let loopback = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    ensure!(
        url.scheme() == "https" || (url.scheme() == "http" && loopback),
        "personal sign-in requires HTTPS (except on loopback)"
    );
    ensure!(
        url.username().is_empty() && url.password().is_none(),
        "URL must not contain credentials"
    );
    Ok(url)
}

fn http_client() -> Result<Client> {
    Ok(Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(20))
        .build()?)
}

fn now() -> Result<u64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())
}

fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T> {
    Ok(serde_json::from_reader(File::open(path)?)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn profile_sessions_have_independent_files_and_locks() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let oidc = OidcConfig {
            issuer: "https://login.example.com".to_owned(),
            client_id: "vcontext".to_owned(),
        };
        let one = Login::new(
            dir.path().join("sessions/one.json"),
            "https://one.example.com",
            oidc.clone(),
        )?;
        let two = Login::new(
            dir.path().join("sessions/two.json"),
            "https://two.example.com",
            oidc,
        )?;
        assert_ne!(one.session_path, two.session_path);
        assert_ne!(one.lock_path, two.lock_path);

        for (login, token, workspace) in [
            (&one, "one-token", "one-workspace"),
            (&two, "two-token", "two-workspace"),
        ] {
            login.store(
                TokenResponse {
                    access_token: token.to_owned(),
                    refresh_token: None,
                    expires_in: 3600,
                },
                None,
                Some(workspace.to_owned()),
            )?;
        }

        let one_session: Session = read_json(&one.session_path)?;
        let two_session: Session = read_json(&two.session_path)?;
        assert_eq!(one_session.access_token, "one-token");
        assert_eq!(two_session.access_token, "two-token");
        assert_eq!(one_session.workspace.as_deref(), Some("one-workspace"));
        assert_eq!(two_session.workspace.as_deref(), Some("two-workspace"));

        sign_out(one.session_path.clone()).await?;
        assert!(!one.session_path.exists());
        assert!(two.session_path.exists());
        Ok(())
    }
}
