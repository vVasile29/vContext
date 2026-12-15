//! API keys + one-shot workspace bootstrap.
//!
//! Keys are `<prefix>_<40 hex>`; only the SHA-256 is stored. The plaintext
//! exists exactly once, in the create response. Lookup is a single indexed
//! hash equality — constant-time by construction of the hash.

use sha2::{Digest, Sha256};
use sqlx::{Executor, Postgres, Row};
use vctx_core::{Error, Id, InitRequest, InitResponse, Principal};

use crate::err::e;

const KEY_PREFIX: &str = "vctx_live";

/// 128+ bits of CSPRNG entropy via UUIDv4 x2 (32 hex chars).
fn generate_plaintext() -> String {
    let a = uuid::Uuid::new_v4();
    let b = uuid::Uuid::new_v4();
    format!(
        "{KEY_PREFIX}_{}{}",
        a.simple(),
        b.simple()
    )
}

fn hash_key(plaintext: &str) -> String {
    hex::encode(Sha256::digest(plaintext.as_bytes()))
}

/// Number of live keys in the deployment; >0 means init is closed.
pub async fn count_keys<'e, E>(exec: E) -> vctx_core::Result<i64>
where
    E: Executor<'e, Database = Postgres>,
{
    let row = sqlx::query("SELECT count(*) AS c FROM api_key WHERE revoked_at IS NULL")
        .fetch_one(exec)
        .await
        .map_err(e)?;
    Ok(row.try_get::<i64, _>("c").map_err(e)?)
}

/// Create the first workspace + key. Accepted only while the deployment has
/// no live keys — after that, key management needs an authenticated admin
/// flow (V2 ACL work). Runs in the caller's transaction.
pub async fn bootstrap_first(
    conn: &mut sqlx::PgConnection,
    req: &InitRequest,
) -> vctx_core::Result<InitResponse> {
    if count_keys(&mut *conn).await? > 0 {
        return Err(Error::Forbidden(
            "workspace already initialized; init is one-shot".into(),
        ));
    }
    let workspace_id = vctx_core::new_id();
    sqlx::query("INSERT INTO workspace (id, name) VALUES ($1, $2)")
        .bind(workspace_id)
        .bind(&req.workspace)
        .execute(&mut *conn)
        .await
        .map_err(e)?;

    let plaintext = generate_plaintext();
    let key_id = vctx_core::new_id();
    sqlx::query("INSERT INTO api_key (id, workspace_id, name, key_hash) VALUES ($1, $2, $3, $4)")
        .bind(key_id)
        .bind(workspace_id)
        .bind(&req.key_name)
        .bind(hash_key(&plaintext))
        .execute(&mut *conn)
        .await
        .map_err(e)?;

    Ok(InitResponse {
        workspace_id,
        key_name: req.key_name.clone(),
        plaintext_key: plaintext,
    })
}

/// Create another key for an existing workspace (authenticated route).
/// Returns (key id, plaintext); the id addresses ACL grants.
pub async fn create_key<'e, E>(exec: E, ws: Id, name: &str) -> vctx_core::Result<(Id, String)>
where
    E: Executor<'e, Database = Postgres>,
{
    let plaintext = generate_plaintext();
    let key_id = vctx_core::new_id();
    sqlx::query("INSERT INTO api_key (id, workspace_id, name, key_hash) VALUES ($1, $2, $3, $4)")
        .bind(key_id)
        .bind(ws)
        .bind(name)
        .bind(hash_key(&plaintext))
        .execute(exec)
        .await
        .map_err(e)?;
    Ok((key_id, plaintext))
}

/// List a workspace's keys (id, name, revoked-at). Plaintext never does.
pub async fn list_keys<'e, E>(
    exec: E,
    ws: Id,
) -> vctx_core::Result<Vec<(Id, String, Option<chrono::DateTime<chrono::Utc>>)>>
where
    E: Executor<'e, Database = Postgres>,
{
    let rows = sqlx::query(
        "SELECT id, name, revoked_at FROM api_key WHERE workspace_id = $1 ORDER BY created_at",
    )
    .bind(ws)
    .fetch_all(exec)
    .await
    .map_err(e)?;
    Ok(rows
        .iter()
        .map(|r| {
            (
                r.try_get::<Id, _>("id").unwrap_or_default(),
                r.try_get::<String, _>("name").unwrap_or_default(),
                r.try_get::<Option<chrono::DateTime<chrono::Utc>>, _>("revoked_at")
                    .unwrap_or_default(),
            )
        })
        .collect())
}

/// Resolve a plaintext key to its principal, if live.
pub async fn lookup<'e, E>(exec: E, plaintext: &str) -> vctx_core::Result<Option<Principal>>
where
    E: Executor<'e, Database = Postgres>,
{
    let row = sqlx::query(
        "SELECT k.id, k.workspace_id, k.name FROM api_key k \
         WHERE k.key_hash = $1 AND k.revoked_at IS NULL",
    )
    .bind(hash_key(plaintext))
    .fetch_optional(exec)
    .await
    .map_err(e)?;

    Ok(row.map(|r| Principal {
        workspace_id: r.try_get::<Id, _>("workspace_id").unwrap_or_default(),
        key_id: r.try_get::<Id, _>("id").unwrap_or_default(),
        actor: r.try_get::<String, _>("name").unwrap_or_default(),
        kind: vctx_core::PrincipalKind::ApiKey,
    }))
}
