//! Idempotency-key store: replay-safe POST retries (docs/API.md).
//!
//! Protocol (driven by the server's middleware, not from here):
//! [`begin`] claims a key. `Fresh` means "you execute"; the row stays NULL
//! until [`complete`] stores the response, so a concurrent duplicate sees
//! `InFlight` and backs off. `Replay` hands back the original response.
//! A fingerprint mismatch under the same key is a client bug (or worse)
//! and surfaces as an error the middleware turns into 409.
//! Rows older than 24h are swept on every `begin` — keys are short-lived
//! by contract, and the sweep keeps the table from growing forever.

use sqlx::PgPool;
use vctx_core::{Error, Id, Result};

#[derive(Debug)]
pub enum Begin {
    /// The key was claimed; run the request and `complete` it.
    Fresh,
    /// A finished request with this key and identical fingerprint exists.
    Replay { status: u16, body: String },
    /// The original request is still running.
    InFlight,
}

/// Claim `key` for `fingerprint`, or hand back the stored outcome.
pub async fn begin(pool: &PgPool, ws: Id, key: &str, fingerprint: &str) -> Result<Begin> {
    // Opportunistic expiry sweep; cheap, and bounded by the PK prefix scan.
    sqlx::query("DELETE FROM idempotency_key WHERE created_at < now() - interval '24 hours'")
        .execute(pool)
        .await
        .map_err(crate::err::e)?;

    let inserted = sqlx::query(
        "INSERT INTO idempotency_key (workspace_id, key, fingerprint) \
                     VALUES ($1, $2, $3) ON CONFLICT (workspace_id, key) DO NOTHING",
    )
    .bind(ws)
    .bind(key)
    .bind(fingerprint)
    .execute(pool)
    .await
    .map_err(crate::err::e)?;
    if inserted.rows_affected() == 1 {
        return Ok(Begin::Fresh);
    }

    let row = sqlx::query_as::<_, (String, Option<i32>, Option<String>)>(
        "SELECT fingerprint, status, response_body FROM idempotency_key \
         WHERE workspace_id = $1 AND key = $2",
    )
    .bind(ws)
    .bind(key)
    .fetch_optional(pool)
    .await
    .map_err(crate::err::e)?;
    // Vanished between insert and select (expiry sweep race): treat as
    // fresh rather than refusing — worst case the request runs once more.
    let Some((fp, status, body)) = row else {
        sqlx::query(
            "INSERT INTO idempotency_key (workspace_id, key, fingerprint) \
                     VALUES ($1, $2, $3) ON CONFLICT (workspace_id, key) DO NOTHING",
        )
        .bind(ws)
        .bind(key)
        .bind(fingerprint)
        .execute(pool)
        .await
        .map_err(crate::err::e)?;
        return Ok(Begin::Fresh);
    };
    if fp != fingerprint {
        return Err(Error::Conflict(
            "idempotency key reused with a different request".into(),
        ));
    }
    match (status, body) {
        (Some(s), Some(b)) => Ok(Begin::Replay {
            status: s as u16,
            body: b,
        }),
        _ => Ok(Begin::InFlight),
    }
}

/// Store the finished response so retries replay it.
pub async fn complete(pool: &PgPool, ws: Id, key: &str, status: u16, body: &str) -> Result<()> {
    sqlx::query(
        "UPDATE idempotency_key SET status = $3, response_body = $4 \
                 WHERE workspace_id = $1 AND key = $2",
    )
    .bind(ws)
    .bind(key)
    .bind(status as i32)
    .bind(body)
    .execute(pool)
    .await
    .map_err(crate::err::e)?;
    Ok(())
}

/// Forget an in-flight key whose request died (5xx/panic) so a retry can
/// actually re-execute instead of seeing `InFlight` forever.
pub async fn release(pool: &PgPool, ws: Id, key: &str) -> Result<()> {
    sqlx::query("DELETE FROM idempotency_key WHERE workspace_id = $1 AND key = $2")
        .bind(ws)
        .bind(key)
        .execute(pool)
        .await
        .map_err(crate::err::e)?;
    Ok(())
}
