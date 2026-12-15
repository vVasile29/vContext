//! Continuous-update sources: rows, cursors, and lifecycle. Execution of a
//! sync run lives with the transports (the server's sync engine); this
//! module owns persistence only.
//!
//! A source is also an ACL principal (`principal_type = 'source'`, id = the
//! source id). Creating a source grants it `none` workspace baseline +
//! `edit` on its target folder — least privilege by construction, and the
//! same ACL rules that govern keys constrain connector writes.

use serde::Serialize;
use sqlx::Row;
use vctx_core::{Error, Id};

use crate::acl;
use crate::err::e;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Source {
    pub id: Id,
    pub workspace_id: Id,
    pub name: String,
    pub connector: String,
    pub config: serde_json::Value,
    pub target_path: String,
    pub mode: String,
    pub schedule_secs: i32,
    pub enabled: bool,
    pub cursor: String,
    pub last_run_at: Option<chrono::DateTime<chrono::Utc>>,
    pub last_status: Option<String>,
}

const COLS: &str = "id, workspace_id, name, connector, config, target_path, mode, \
                    schedule_secs, enabled, cursor, last_run_at, last_status";

fn row_to_source(r: &sqlx::postgres::PgRow) -> Source {
    Source {
        id: r.try_get("id").unwrap_or_default(),
        workspace_id: r.try_get("workspace_id").unwrap_or_default(),
        name: r.try_get("name").unwrap_or_default(),
        connector: r.try_get("connector").unwrap_or_default(),
        config: r
            .try_get::<serde_json::Value, _>("config")
            .unwrap_or_else(|_| serde_json::json!({})),
        target_path: r.try_get("target_path").unwrap_or_default(),
        mode: r.try_get("mode").unwrap_or_default(),
        schedule_secs: r.try_get("schedule_secs").unwrap_or_default(),
        enabled: r.try_get("enabled").unwrap_or_default(),
        cursor: r.try_get("cursor").unwrap_or_default(),
        last_run_at: r.try_get("last_run_at").unwrap_or_default(),
        last_status: r.try_get("last_status").unwrap_or_default(),
    }
}

/// Insert a source row. The caller (service layer) has already validated
/// the connector and prepared the target folder; ACL bootstrap happens in
/// the same transaction.
#[allow(clippy::too_many_arguments)]
pub async fn insert(
    conn: &mut sqlx::PgConnection,
    id: Id,
    ws: Id,
    name: &str,
    connector: &str,
    config: &serde_json::Value,
    target_path: &str,
    mode: &str,
    schedule_secs: i32,
    target_node_id: Id,
) -> vctx_core::Result<Source> {
    sqlx::query(
        "INSERT INTO source (id, workspace_id, name, connector, config, target_path, mode, schedule_secs) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
    )
    .bind(id)
    .bind(ws)
    .bind(name)
    .bind(connector)
    .bind(config)
    .bind(target_path)
    .bind(mode)
    .bind(schedule_secs)
    .execute(&mut *conn)
    .await
    .map_err(|err| match err {
        sqlx::Error::Database(ref d)
            if d.code().as_deref() == Some("23505") =>
        {
            Error::Conflict(format!("a source named `{name}` already exists"))
        }
        other => e(other),
    })?;

    // The connector's own principal: baseline none, edit on the target
    // subtree. It can import there and nothing else.
    acl::grant(&mut *conn, ws, "source", id, None, vctx_core::Level::None).await?;
    acl::grant(
        &mut *conn,
        ws,
        "source",
        id,
        Some(target_node_id),
        vctx_core::Level::Edit,
    )
    .await?;

    get_by_id(&mut *conn, ws, id).await
}

pub async fn get_by_id<'e, E>(exec: E, ws: Id, id: Id) -> vctx_core::Result<Source>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    let sql = format!("SELECT {COLS} FROM source WHERE workspace_id = $1 AND id = $2");
    let row = sqlx::query(&sql)
        .bind(ws)
        .bind(id)
        .fetch_optional(exec)
        .await
        .map_err(e)?;
    row.as_ref()
        .map(row_to_source)
        .ok_or_else(|| Error::NotFound {
            what: "source".into(),
        })
}

pub async fn get_by_name<'e, E>(exec: E, ws: Id, name: &str) -> vctx_core::Result<Source>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    let sql = format!("SELECT {COLS} FROM source WHERE workspace_id = $1 AND name = $2");
    let row = sqlx::query(&sql)
        .bind(ws)
        .bind(name)
        .fetch_optional(exec)
        .await
        .map_err(e)?;
    row.as_ref()
        .map(row_to_source)
        .ok_or_else(|| Error::NotFound {
            what: format!("source `{name}`"),
        })
}

pub async fn list<'e, E>(exec: E, ws: Id) -> vctx_core::Result<Vec<Source>>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    let sql = format!("SELECT {COLS} FROM source WHERE workspace_id = $1 ORDER BY name");
    let rows = sqlx::query(&sql)
        .bind(ws)
        .fetch_all(exec)
        .await
        .map_err(e)?;
    Ok(rows.iter().map(row_to_source).collect())
}

/// Sources whose schedule has elapsed — the scheduler's work queue.
pub async fn due<'e, E>(exec: E) -> vctx_core::Result<Vec<Source>>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    let sql = format!(
        "SELECT {COLS} FROM source WHERE enabled \
         AND (last_run_at IS NULL OR last_run_at + make_interval(secs => schedule_secs) <= now()) \
         ORDER BY last_run_at NULLS FIRST LIMIT 16"
    );
    let rows = sqlx::query(&sql).fetch_all(exec).await.map_err(e)?;
    Ok(rows.iter().map(row_to_source).collect())
}

/// Persist the outcome of a sync run. The cursor advances even for partial
/// success — connector cursors are monotone (see `vctx_core::connect`).
pub async fn record_run<'e, E>(exec: E, id: Id, cursor: &str, status: &str) -> vctx_core::Result<()>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    sqlx::query(
        "UPDATE source SET cursor = $2, last_run_at = now(), last_status = $3 WHERE id = $1",
    )
    .bind(id)
    .bind(cursor)
    .bind(status)
    .execute(exec)
    .await
    .map_err(e)?;
    Ok(())
}

/// Delete a source and every ACL row belonging to its principal.
pub async fn delete(conn: &mut sqlx::PgConnection, ws: Id, id: Id) -> vctx_core::Result<()> {
    let res = sqlx::query("DELETE FROM source WHERE workspace_id = $1 AND id = $2")
        .bind(ws)
        .bind(id)
        .execute(&mut *conn)
        .await
        .map_err(e)?;
    if res.rows_affected() == 0 {
        return Err(Error::NotFound {
            what: "source".into(),
        });
    }
    acl::revoke_all(&mut *conn, "source", id).await?;
    Ok(())
}
