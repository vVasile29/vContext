//! Idempotency-Key middleware for POSTs (docs/API.md).
//!
//! A client may attach `Idempotency-Key: <token>` to any POST. First sight
//! of (workspace, token) runs the request and stores its response; an
//! identical retry replays that response verbatim with an
//! `Idempotency-Replayed: true` header instead of executing twice. Server
//! failures release the key so a genuine retry can re-execute.
//!
//! Runs INSIDE the auth layer: it is added to the router *before*
//! `require_api_key` is layered, so auth — the outer layer — has already
//! resolved the `Principal` into request extensions. Requests without the
//! header pass through untouched.

use axum::{
    body::Body,
    extract::{Request, State},
    http::StatusCode,
    middleware::Next,
    response::Response,
};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use vctx_core::Principal;

use crate::api::ApiError;
use crate::AppState;

/// Bodies above this cannot be idempotency-recorded anyway (content limits
/// are far below it); the cap just bounds the fingerprint read.
const MAX_BUFFERED: usize = 2 * 1024 * 1024;

pub async fn idempotent(
    State(state): State<Arc<AppState>>,
    req: Request,
    next: Next,
) -> Result<Response, ApiError> {
    let Some(key) = req
        .headers()
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
    else {
        return Ok(next.run(req).await);
    };
    if key.len() < 8 || key.len() > 200 {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid",
            "idempotency-key must be 8..=200 characters",
        ));
    }
    let ws = req
        .extensions()
        .get::<Principal>()
        .ok_or_else(|| ApiError::unauthorized("unauthenticated"))?
        .workspace_id;

    // Buffer the body to fingerprint it, then hand the SAME bytes on.
    let method = req.method().as_str().to_string();
    let path = req.uri().path().to_string();
    let (parts, body) = req.into_parts();
    let bytes = axum::body::to_bytes(body, MAX_BUFFERED)
        .await
        .map_err(|_| {
            ApiError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                "invalid",
                "request body too large to record",
            )
        })?;

    let mut h = Sha256::new();
    h.update(format!("{method} {path}\n"));
    h.update(&bytes);
    let fingerprint = hex::encode(h.finalize());

    let pool = state.services.db_pool();
    match vctx_db::idempotency::begin(pool, ws, &key, &fingerprint).await {
        Ok(vctx_db::idempotency::Begin::Replay { status, body }) => {
            // Builder infallibility: constant header names, valid status.
            let resp = Response::builder()
                .status(status)
                .header("content-type", "application/json")
                .header("idempotency-replayed", "true")
                .body(Body::from(body))
                .unwrap_or_else(|_| {
                    Response::builder()
                        .status(StatusCode::INTERNAL_SERVER_ERROR)
                        .body(Body::empty())
                        .expect("static response")
                });
            return Ok(resp);
        }
        Ok(vctx_db::idempotency::Begin::InFlight) => {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "request_in_progress",
                "a request with this idempotency-key is still running",
            ))
        }
        // Same key, different request: a client bug (or worse), never a retry.
        Err(vctx_core::Error::Conflict(_)) => {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "idempotency_mismatch",
                "idempotency-key already used with a different request",
            ))
        }
        // The store being down must not eat the request: run it un-recorded
        // rather than failing the user's write over lost replay.
        Err(err) => {
            tracing::warn!(error = %err, "idempotency store unavailable; running without replay");
        }
        Ok(vctx_db::idempotency::Begin::Fresh) => {}
    }

    let req = Request::from_parts(parts, Body::from(bytes));
    let resp = next.run(req).await;
    let (parts, body) = resp.into_parts();
    let bytes = axum::body::to_bytes(body, MAX_BUFFERED)
        .await
        .unwrap_or_default();
    if parts.status.is_server_error() {
        // A 5xx is not an outcome; free the key so the retry re-executes.
        let _ = vctx_db::idempotency::release(pool, ws, &key).await;
    } else if let Ok(text) = std::str::from_utf8(&bytes) {
        let _ = vctx_db::idempotency::complete(pool, ws, &key, parts.status.as_u16(), text).await;
    }
    Ok(Response::from_parts(parts, Body::from(bytes)))
}
