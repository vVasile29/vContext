//! OIDC bearer-token authentication (Keycloak-compatible).
//!
//! The server validates access tokens *locally* against the IdP's JWKS:
//! signature (RS256), expiry, issuer, and — if configured — audience. No
//! session state, matching the stateless API-key design: a revoked user
//! loses access when the token expires or the IdP stops issuing it.
//!
//! Identity → access mapping lives in `vctx_db::users::resolve_login`:
//! the token proves *who*; a `workspace_user` row decides *whether*.
//!
//! Config (env):
//!   VCTX_OIDC_ISSUER         enables OIDC; must match the token `iss`
//!   VCTX_OIDC_JWKS_URL       default: {issuer}/protocol/openid-connect/certs
//!   VCTX_OIDC_CLIENT_ID      when set, must appear in the token `aud`
//!   VCTX_OIDC_GROUPS_CLAIM   claim holding group names (default "groups";
//!                            realm_access.roles is always merged in)

use jsonwebtoken::{decode, decode_header, Algorithm, DecodingKey, Validation};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use tokio::sync::RwLock;

pub struct Oidc {
    issuer: String,
    jwks_url: String,
    client_id: Option<String>,
    groups_claim: String,
    http: reqwest::Client,
    /// kid → (n, e) RSA components, refreshed when an unknown kid shows.
    jwks: RwLock<Option<Jwks>>,
}

#[derive(Deserialize, Clone)]
struct Jwks {
    #[serde(default)]
    keys: Vec<Jwk>,
}

#[derive(Deserialize, Clone)]
struct Jwk {
    #[serde(default)]
    kid: Option<String>,
    #[serde(default)]
    kty: Option<String>,
    #[serde(default)]
    n: Option<String>,
    #[serde(default)]
    e: Option<String>,
}

/// The verified identity extracted from a token.
#[derive(Debug, Clone)]
pub struct Identity {
    pub subject: String,
    pub email: Option<String>,
    pub display: Option<String>,
    pub groups: Vec<String>,
    /// Literal group memberships, excluding realm roles used by folder ACLs.
    pub claimed_groups: Vec<String>,
    /// Roles from the configured audience's resource_access entry only.
    pub client_roles: Vec<String>,
}

#[derive(Deserialize)]
struct Claims {
    sub: String,
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    preferred_username: Option<String>,
    #[serde(default)]
    groups: Option<Vec<String>>,
    #[serde(default)]
    realm_access: Option<RoleClaims>,
    #[serde(default)]
    resource_access: BTreeMap<String, RoleClaims>,
}

#[derive(Deserialize)]
struct RoleClaims {
    #[serde(default)]
    roles: Vec<String>,
}

impl Oidc {
    /// Build from environment; `None` when OIDC is not configured.
    pub fn from_env() -> Option<Self> {
        let issuer = std::env::var("VCTX_OIDC_ISSUER")
            .ok()
            .filter(|s| !s.is_empty())?;
        let jwks_url = std::env::var("VCTX_OIDC_JWKS_URL")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                format!(
                    "{}/protocol/openid-connect/certs",
                    issuer.trim_end_matches('/')
                )
            });
        let client_id = std::env::var("VCTX_OIDC_CLIENT_ID")
            .ok()
            .filter(|s| !s.is_empty());
        let groups_claim = std::env::var("VCTX_OIDC_GROUPS_CLAIM")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "groups".into());
        Some(Self {
            issuer,
            jwks_url,
            client_id,
            groups_claim,
            http: reqwest::Client::new(),
            jwks: RwLock::new(None),
        })
    }

    /// For startup logging.
    pub fn issuer_summary(&self) -> &str {
        &self.issuer
    }

    pub fn validates_audience(&self) -> bool {
        self.client_id.is_some()
    }

    /// Validate a bearer token and extract the identity.
    pub async fn authenticate(&self, token: &str) -> Result<Identity, String> {
        let header = decode_header(token).map_err(|e| format!("jwt header: {e}"))?;

        let key = self.decoding_key(header.kid.as_deref()).await?;
        let mut validation = Validation::new(Algorithm::RS256);
        validation.set_issuer(&[&self.issuer]);
        match &self.client_id {
            Some(aud) => validation.set_audience(std::slice::from_ref(aud)),
            // No client id configured: skip the audience check entirely.
            // jsonwebtoken defaults `validate_aud = true` with an EMPTY
            // audience set, which would reject every token that carries an
            // `aud` claim (e.g. Keycloak's default `aud=account`) with
            // `InvalidAudience`. Identity is still bound to this IdP by the
            // issuer + RS256 signature; `azp` records the client.
            None => validation.validate_aud = false,
        }
        let data = decode::<Claims>(token, &key, &validation)
            .map_err(|e| format!("token rejected: {e}"))?;
        let c = data.claims;

        // Groups: the configured claim plus Keycloak realm roles, merged
        // and deduped. Groups only ever WIDEN access through explicit
        // grants, so extra idp-internal roles are inert here.
        let mut groups: BTreeSet<String> = BTreeSet::new();
        let claimed = match self.groups_claim.as_str() {
            "groups" => c.groups.clone().unwrap_or_default(),
            // a dotted custom claim path is not supported; document `groups`
            other => {
                tracing::debug!("groups claim `{other}` requested; only \"groups\" is supported");
                Vec::new()
            }
        };
        groups.extend(claimed.iter().cloned());
        if let Some(ra) = c.realm_access {
            groups.extend(ra.roles);
        }
        let client_roles = self
            .client_id
            .as_ref()
            .and_then(|client| c.resource_access.get(client))
            .map(|access| access.roles.clone())
            .unwrap_or_default();

        Ok(Identity {
            subject: c.sub,
            email: c.email,
            display: c.name.or(c.preferred_username),
            groups: groups.into_iter().collect(),
            claimed_groups: claimed,
            client_roles,
        })
    }

    async fn decoding_key(&self, kid: Option<&str>) -> Result<DecodingKey, String> {
        {
            let cache = self.jwks.read().await;
            if let Some(k) = cache.as_ref().and_then(|j| pick(j, kid)) {
                return Ok(k);
            }
        }
        // (Re)fetch once; unknown kid is the normal rotation trigger.
        let resp = self
            .http
            .get(&self.jwks_url)
            .send()
            .await
            .map_err(|e| format!("jwks fetch: {e}"))?;
        let jwks: Jwks = resp.json().await.map_err(|e| format!("jwks parse: {e}"))?;
        let key = pick(&jwks, kid).ok_or("no usable RSA key in JWKS for this token")?;
        *self.jwks.write().await = Some(jwks);
        Ok(key)
    }
}

fn pick(jwks: &Jwks, kid: Option<&str>) -> Option<DecodingKey> {
    let candidates: Vec<&Jwk> = match kid {
        Some(k) => jwks
            .keys
            .iter()
            .filter(|j| j.kid.as_deref() == Some(k))
            .collect(),
        None => jwks.keys.iter().collect(),
    };
    for j in candidates {
        if j.kty.as_deref() != Some("RSA") {
            continue;
        }
        if let (Some(n), Some(e)) = (j.n.as_deref(), j.e.as_deref()) {
            if let Ok(k) = DecodingKey::from_rsa_components(n, e) {
                return Some(k);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use jsonwebtoken::{encode, Header};

    // Test-only RSA key (regenerated freely; committed for determinism).
    const TEST_PEM: &str = "-----BEGIN PRIVATE KEY-----
MIIEvwIBADANBgkqhkiG9w0BAQEFAASCBKkwggSlAgEAAoIBAQDGlk3vlYBB9hV5
uszn5+GmrSxm7to+fCw2S6UPdXn51kwLINoczI86w2JLOHAmyrpG0JO/CdL7HBL7
GpXQFVmJ+OH/vKC0wfyBP5huvRP3QNWJilTQPb2vvSOtmuJYquSXCqLCu/ykI9Vf
Ld+nybfR4luDDNbjFxC3mL6qlTThZgb61hT4UPVpBrjGRnUWyib7yk3J5xbLxxnG
lfYuBkNePqLaD6k8rohFOC/m1NApIHiA7pAkXyx3syC4o61/T6m3W8kqrdjb1Ua/
1e55XP7Th0CZbSIAyxHO8uqfVidZ710kCkTcUVlHLwcaSqCmOzD2j3wTvT1S4t7k
n/LGtDlBAgMBAAECggEAGACqRltGT5KwGVDB/AS7sjLrszxK7jMBgAWIG5R6K/+i
HNU5b7Is3LApdQiLC7FErxL+TKCiGt5Tj/ywX2B5PFMz875nmTl6LOAUK0xYubGh
Lbjl0+6mevOMOKtIEOoE65mqPwnMOUWogFLR3dykhm6K243leji7OUmxv/n9VIHT
JNjvJwrbx0N1ccq6NiiD1L+iTnr/PtfPhtQaEfdLDu7NYbiZC2wwVmou6GKl3pxL
gJXTAXZ4Aa5DNkdmGNyw/82QG5YNNqB3hV/Q9keMTwRunL31BOn8O2uGdcLvVgzR
VEW6AMKkT7rsk/2/KTDQUEDpSCRjgqmSYY/Lqf+dXQKBgQDsU9uRkJgyJ/G42ZzU
uxLJe4c6SMLSd2Pty72DHE7QzryntqyRlD57y86xdzfP+4aYqCVAmeNujTFJMefi
0ws/ayJyOszT7pdaCIet36RHK5oUeym1WEDAOnH/qkZrpCNZuQHybT7ORmLHHnPP
5ybGBVaN2OTY9oSJSXyAq7nm3QKBgQDXHjKX5Ub+Fd+DudIUnDtq30laKhMr4Mib
QTjfuHdmd17flAQ0tAY279t8VUWvXcpIh3SPwYF8xiYP1tzfkPUJzdeIGq/xS7fX
DUb0KCvleQ6wrGmVbo2orCThMBwuPv+jK/pgO/DCmC0rjaf3ImDG+216ja/y9HBV
jZ+ve/KLtQKBgQCVW446GiNGF56aT9XhUHXYJpzZRiDyuQfLwub71MkvCGmMqVO5
EfLHdJAl8o2wgWuYUTRx9pAZT1ylwMenv++s3f3AKc9H5dN70EZHqj79x92yMgCz
HpqVoppnlWq6HttEmjtTxp1Z6nwFEgbpj1Ie9kK0lS5UvMAYr/viqiVsdQKBgQCc
ONfxK5a061mZJheE1DjqUiHJEwk9Mk89QM522lYL2eDSaYHsbFifCO3Si3LB+lDu
/0ANLjBFVvlJQ3a//VuWtSAzPX5Ms/pceM3wfkPysEmU0IEU/mZt+iYGS5QLmcC4
1TVNMfqUt0MGgCdc+GBj4TAOcls3C4GQ//rZzB/GiQKBgQDhd5mrxNLGWrV8Jhu7
GPfSjhOUzoDKoVHKhIv1PWBdW9wnxIpHTMqJK+qAE7PBahAhYmV9gBV2NOy8eA2n
bRBjqS0G5M9LHJlPPC+hFtqKgsvARfcGFCNHWQ6umdrCKZqzYqLj3KR/vakvr/rE
u6ENojjF/jD2PLFQacuiCjoR0w==
-----END PRIVATE KEY-----";

    // modulus of TEST_PEM (openssl rsa -noout -modulus), base64url
    const TEST_N: &str = "xpZN75WAQfYVebrM5-fhpq0sZu7aPnwsNkulD3V5-dZMCyDaHMyPOsNiSzhwJsq6RtCTvwnS-xwS-xqV0BVZifjh_7ygtMH8gT-Ybr0T90DViYpU0D29r70jrZriWKrklwqiwrv8pCPVXy3fp8m30eJbgwzW4xcQt5i-qpU04WYG-tYU-FD1aQa4xkZ1Fsom-8pNyecWy8cZxpX2LgZDXj6i2g-pPK6IRTgv5tTQKSB4gO6QJF8sd7MguKOtf0-pt1vJKq3Y29VGv9XueVz-04dAmW0iAMsRzvLqn1YnWe9dJApE3FFZRy8HGkqgpjsw9o98E709UuLe5J_yxrQ5QQ";
    const TEST_E: &str = "AQAB";

    fn oidc() -> Oidc {
        Oidc {
            issuer: "https://login.vasile.digital/realms/vcontext".into(),
            jwks_url: "unused-in-tests".into(),
            client_id: Some("vcontext".into()),
            groups_claim: "groups".into(),
            http: reqwest::Client::new(),
            jwks: RwLock::new(Some(Jwks {
                keys: vec![Jwk {
                    kid: Some("test-key-1".into()),
                    kty: Some("RSA".into()),
                    n: Some(TEST_N.into()),
                    e: Some(TEST_E.into()),
                }],
            })),
        }
    }

    fn token(
        groups: Option<Vec<&str>>,
        roles: Option<Vec<&str>>,
        iss: &str,
        exp_in: i64,
    ) -> String {
        let mut claims = serde_json::json!({
            "sub": "keycloak-user-42",
            "email": "dana@vasile.digital",
            "preferred_username": "dana",
            "iss": iss,
            "aud": "vcontext",
            "exp": std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs() as i64
                + exp_in,
        });
        if let Some(g) = groups {
            claims["groups"] = serde_json::json!(g);
        }
        if let Some(r) = roles {
            claims["realm_access"] = serde_json::json!({ "roles": r });
        }
        let mut header = Header::new(Algorithm::RS256);
        header.kid = Some("test-key-1".into());
        let key = DecodingKey::from_rsa_components(TEST_N, TEST_E).unwrap();
        let _ = key; // signing uses the PEM, not components
        let kp = jsonwebtoken::EncodingKey::from_rsa_pem(TEST_PEM.as_bytes()).unwrap();
        encode(&header, &claims, &kp).unwrap()
    }

    #[tokio::test]
    async fn valid_token_yields_identity_and_merged_groups() {
        let id = oidc()
            .authenticate(&token(
                Some(vec!["/eng", "staff"]),
                Some(vec!["offline_access", "staff"]),
                "https://login.vasile.digital/realms/vcontext",
                300,
            ))
            .await
            .unwrap();
        assert_eq!(id.subject, "keycloak-user-42");
        assert_eq!(id.email.as_deref(), Some("dana@vasile.digital"));
        assert_eq!(id.display.as_deref(), Some("dana"));
        assert_eq!(
            id.groups,
            vec!["/eng", "offline_access", "staff"],
            "merged + deduped + sorted"
        );
    }

    #[tokio::test]
    async fn no_client_id_skips_audience_check() {
        // Keycloak's default `aud` is "account", not the client id. With no
        // VCTX_OIDC_CLIENT_ID configured the audience must not be enforced —
        // otherwise every token is rejected (InvalidAudience). The token here
        // carries aud="account"; it must still validate by issuer + signature.
        let mut o = oidc();
        o.client_id = None;
        let mut claims = serde_json::json!({
            "sub": "keycloak-user-77",
            "email": "dana@vasile.example",
            "preferred_username": "dana",
            "iss": "https://login.vasile.digital/realms/vcontext",
            "aud": "account",
            "exp": std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs() as i64
                + 300,
            "groups": ["eng"],
        });
        let mut header = Header::new(Algorithm::RS256);
        header.kid = Some("test-key-1".into());
        let kp = jsonwebtoken::EncodingKey::from_rsa_pem(TEST_PEM.as_bytes()).unwrap();
        let tok = encode(&header, &claims, &kp).unwrap();

        let id = o.authenticate(&tok).await.unwrap();
        assert_eq!(id.subject, "keycloak-user-77");
        assert_eq!(id.groups, vec!["eng"]);

        // …but a wrong issuer is STILL rejected with the audience check off.
        claims["iss"] = serde_json::json!("https://evil.test/realms/x");
        let bad = encode(&header, &claims, &kp).unwrap();
        assert!(o.authenticate(&bad).await.is_err());
    }

    #[tokio::test]
    async fn wrong_issuer_and_expiry_are_rejected() {
        assert!(oidc()
            .authenticate(&token(None, None, "https://evil.test/realms/x", 300))
            .await
            .is_err());
        assert!(oidc()
            .authenticate(&token(
                None,
                None,
                "https://login.vasile.digital/realms/vcontext",
                -120
            ))
            .await
            .is_err());
    }

    #[tokio::test]
    async fn garbage_is_rejected_not_panicked() {
        assert!(oidc().authenticate("not-a-jwt").await.is_err());
        assert!(oidc()
            .authenticate("eyJhbGciOiJub25lIn0.e30.")
            .await
            .is_err());
    }
}
