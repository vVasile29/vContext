//! Authentication. A middleware resolves the bearer token — an API key or
//! an OIDC user token — to a [`Principal`] and inserts it into request
//! extensions; handlers extract it via the local [`Authed`] wrapper.
//! Swapping identity providers means changing this file only — handlers
//! never notice, and neither does the ACL engine.

use axum::{
    extract::{FromRequestParts, Request, State},
    http::header,
    middleware::Next,
    response::Response,
};
use std::ops::Deref;
use std::sync::Arc;
use vctx_core::{Principal, PrincipalKind};

use crate::api::ApiError;
use crate::AppState;

/// True when the bearer looks like a JWT (three dot-separated base64
/// segments) rather than an API key.
fn looks_jwt(token: &str) -> bool {
    token.starts_with("eyJ") && token.matches('.').count() == 2
}

fn bearer(req: &Request) -> Result<String, ApiError> {
    req.headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::to_string)
        .ok_or_else(|| ApiError::unauthorized("missing bearer token"))
}

/// The `X-Workspace` header, when present and a valid uuid.
fn requested_workspace(req: &Request) -> Option<uuid::Uuid> {
    req.headers()
        .get("x-workspace")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| uuid::Uuid::parse_str(s).ok())
}

/// Resolve any supported bearer to a Principal. API keys are a table
/// lookup; JWTs go through OIDC validation + membership resolution — an
/// owner must have added the user to the workspace: the token proves
/// *who*, a `workspace_user` row decides *whether*.
///
/// Takes owned header values (not `&Request`): `Request` is not `Sync`,
/// so borrowing it across an await would make the future `!Send`.
async fn resolve(
    state: &AppState,
    token: String,
    workspace: Option<uuid::Uuid>,
) -> Result<Principal, ApiError> {
    if looks_jwt(&token) {
        let Some(oidc) = &state.oidc else {
            return Err(ApiError::unauthorized(
                "JWT presented but OIDC is not configured on this server",
            ));
        };
        let id = oidc
            .authenticate(&token)
            .await
            .map_err(ApiError::unauthorized)?;
        let resolved = vctx_db::users::resolve_login(
            state.services.db_pool(),
            workspace,
            &id.subject,
            id.email.as_deref(),
            id.display.as_deref(),
            &id.groups,
        )
        .await
        .map_err(ApiError::from)?;
        return resolved
            .map(|(ws, user_id, _role, groups)| Principal {
                workspace_id: ws,
                key_id: user_id,
                actor: id
                    .display
                    .clone()
                    .or(id.email.clone())
                    .unwrap_or(id.subject.clone()),
                kind: PrincipalKind::User,
                groups,
            })
            .ok_or_else(|| {
                ApiError::forbidden(format!(
                    "`{}` is not a member of this workspace; ask an owner to add them",
                    id.email.as_deref().unwrap_or(&id.subject)
                ))
            });
    }
    vctx_db::keys::lookup(state.services.db_pool(), &token)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::unauthorized("invalid or revoked key"))
}

pub async fn require_api_key(
    State(state): State<Arc<AppState>>,
    mut req: Request,
    next: Next,
) -> Result<Response, ApiError> {
    let principal = resolve(&state, bearer(&req)?, requested_workspace(&req)).await?;
    req.extensions_mut().insert(principal);
    Ok(next.run(req).await)
}

/// Auth for the MCP endpoint: identical resolution (users included), but
/// the principal is published via the `CURRENT_PRINCIPAL` task-local so
/// the per-request service factory (inside rmcp) can bind it.
pub async fn mcp_auth(
    State(state): State<Arc<AppState>>,
    req: Request,
    next: Next,
) -> Result<Response, ApiError> {
    let principal = resolve(&state, bearer(&req)?, requested_workspace(&req)).await?;
    Ok(vctx_mcp::CURRENT_PRINCIPAL
        .scope(principal, next.run(req))
        .await)
}

/// Local extractor wrapper around the core `Principal` (the orphan rule
/// forbids implementing axum's trait on the foreign type directly).
/// Derefs to `Principal` so handlers read naturally.
#[derive(Clone)]
pub struct Authed(pub Principal);

impl Deref for Authed {
    type Target = Principal;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<S> FromRequestParts<S> for Authed
where
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _state: &S,
    ) -> Result<Self, Self::Rejection> {
        parts
            .extensions
            .get::<Principal>()
            .cloned()
            .map(Authed)
            .ok_or_else(|| ApiError::unauthorized("authentication required"))
    }
}
