//! API-key authentication. A middleware resolves the bearer token to a
//! [`Principal`] and inserts it into request extensions; handlers extract
//! it via the local [`Authed`] wrapper. Swapping in JWT/user sessions later
//! means changing this file only — handlers never notice.

use axum::{
    extract::{FromRequestParts, Request, State},
    http::header,
    middleware::Next,
    response::Response,
};
use std::ops::Deref;
use std::sync::Arc;
use vctx_core::Principal;

use crate::api::ApiError;
use crate::AppState;

pub async fn require_api_key(
    State(state): State<Arc<AppState>>,
    mut req: Request,
    next: Next,
) -> Result<Response, ApiError> {
    let token = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::to_string);

    let Some(token) = token else {
        return Err(ApiError::unauthorized("missing bearer token"));
    };

    let principal = vctx_db::keys::lookup(state.services.db_pool(), &token)
        .await?
        .ok_or_else(|| ApiError::unauthorized("invalid or revoked key"))?;

    req.extensions_mut().insert(principal);
    Ok(next.run(req).await)
}

/// Auth for the MCP endpoint: same key resolution, but the principal is
/// published via the `CURRENT_PRINCIPAL` task-local so the per-request
/// service factory (inside rmcp) can bind it.
pub async fn mcp_auth(
    State(state): State<Arc<AppState>>,
    req: Request,
    next: Next,
) -> Result<Response, ApiError> {
    let token = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::to_string);
    let Some(token) = token else {
        return Err(ApiError::unauthorized("missing bearer token"));
    };
    let principal = vctx_db::keys::lookup(state.services.db_pool(), &token)
        .await?
        .ok_or_else(|| ApiError::unauthorized("invalid or revoked key"))?;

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
