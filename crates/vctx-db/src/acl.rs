//! Access-control evaluation (DESIGN.md §4.4, POC: api-key principals).
//!
//! Rules, exactly:
//! - No workspace-scope row  ⇒ owner baseline (`full`) everywhere.
//! - A workspace-scope row sets the baseline (`none|read|edit|full`).
//! - Node grants widen from their node downward; the effective level is
//!   the MAX over baseline + grants on self or any ancestor, so deeper
//!   grants can widen but can never narrow an inherited wider access.

use sqlx::PgConnection;
use sqlx::Row;
use vctx_core::{Error, Id, Level};

use crate::err::e;

fn rank(l: Level) -> i32 {
    match l {
        Level::None => 0,
        Level::Read => 1,
        Level::Edit => 2,
        Level::Full => 3,
    }
}

fn from_rank(r: i32) -> Level {
    match r {
        0 => Level::None,
        1 => Level::Read,
        2 => Level::Edit,
        _ => Level::Full,
    }
}

/// The principal's workspace baseline. Absent ⇒ Full (owner default).
pub async fn baseline(
    conn: &mut PgConnection,
    ws: Id,
    ptype: &str,
    key: Id,
) -> vctx_core::Result<Level> {
    let row = sqlx::query(
        "SELECT level FROM acl WHERE workspace_id = $1 AND node_id IS NULL \
         AND principal_type = $3 AND principal_id = $2",
    )
    .bind(ws)
    .bind(key)
    .bind(ptype)
    .fetch_optional(&mut *conn)
    .await
    .map_err(e)?;
    Ok(match row {
        Some(r) => {
            let s: String = r.try_get("level").map_err(e)?;
            Level::parse(&s).unwrap_or(Level::None)
        }
        None => Level::Full,
    })
}

/// Effective level on a node: max(baseline, grants on self or ancestors).
pub async fn effective(
    conn: &mut PgConnection,
    ws: Id,
    ptype: &str,
    key: Id,
    node_id: Id,
) -> vctx_core::Result<Level> {
    let base = baseline(&mut *conn, ws, ptype, key).await?;
    if base == Level::Full {
        return Ok(Level::Full);
    }
    let row = sqlx::query(
        "WITH RECURSIVE up AS ( \
           SELECT id, parent_id, 1 AS d FROM node WHERE id = $4 AND deleted_at IS NULL \
           UNION ALL \
           SELECT n.id, n.parent_id, u.d + 1 FROM node n JOIN up u ON n.id = u.parent_id WHERE u.d < 32 \
         ) \
         SELECT COALESCE(max(CASE a.level WHEN 'full' THEN 3 WHEN 'edit' THEN 2 WHEN 'read' THEN 1 ELSE 0 END), -1) AS r \
         FROM acl a \
         WHERE a.principal_type = $2 AND a.principal_id = $3 AND a.node_id IN (SELECT id FROM up)",
    )
    .bind(ws)
    .bind(ptype)
    .bind(key)
    .bind(node_id)
    .fetch_one(&mut *conn)
    .await
    .map_err(e)?;
    let grant_rank: i32 = row.try_get("r").map_err(e)?;
    Ok(from_rank(grant_rank.max(rank(base))))
}

/// Upsert a grant (`node_id = None` sets the workspace baseline).
pub async fn grant(
    conn: &mut PgConnection,
    ws: Id,
    ptype: &str,
    key: Id,
    node_id: Option<Id>,
    level: Level,
) -> vctx_core::Result<()> {
    sqlx::query(
        "INSERT INTO acl (id, workspace_id, node_id, principal_type, principal_id, level) \
         VALUES ($1, $2, $3, $6, $4, $5) \
         ON CONFLICT (principal_type, principal_id, coalesce(node_id, '00000000-0000-0000-0000-000000000000'::uuid)) \
         DO UPDATE SET level = EXCLUDED.level",
    )
    .bind(vctx_core::new_id())
    .bind(ws)
    .bind(node_id)
    .bind(key)
    .bind(level.as_str())
    .bind(ptype)
    .execute(&mut *conn)
    .await
    .map_err(e)?;
    Ok(())
}

/// Remove a direct grant (baseline or a node's own row).
pub async fn revoke(
    conn: &mut PgConnection,
    ptype: &str,
    key: Id,
    node_id: Option<Id>,
) -> vctx_core::Result<bool> {
    let res = sqlx::query(
        "DELETE FROM acl WHERE principal_type = $3 AND principal_id = $1 \
         AND node_id IS NOT DISTINCT FROM $2",
    )
    .bind(key)
    .bind(node_id)
    .bind(ptype)
    .execute(&mut *conn)
    .await
    .map_err(e)?;
    Ok(res.rows_affected() > 0)
}

/// Remove every ACL row for a principal (used when a source is deleted).
pub async fn revoke_all(conn: &mut PgConnection, ptype: &str, key: Id) -> vctx_core::Result<u64> {
    let res = sqlx::query("DELETE FROM acl WHERE principal_type = $1 AND principal_id = $2")
        .bind(ptype)
        .bind(key)
        .execute(&mut *conn)
        .await
        .map_err(e)?;
    Ok(res.rows_affected())
}

/// True if the key has any node-scoped grant (the baseline row does not
/// count — a `none` baseline with no grants sees nothing at all).
pub async fn has_grants(
    conn: &mut PgConnection,
    ws: Id,
    ptype: &str,
    key: Id,
) -> vctx_core::Result<bool> {
    let row = sqlx::query(
        "SELECT EXISTS (SELECT 1 FROM acl WHERE workspace_id = $1 AND node_id IS NOT NULL \
         AND principal_type = $3 AND principal_id = $2) AS hit",
    )
    .bind(ws)
    .bind(key)
    .bind(ptype)
    .fetch_one(&mut *conn)
    .await
    .map_err(e)?;
    row.try_get::<bool, _>("hit").map_err(e)
}

/// All grants for a key: (path_or_workspace, level).
pub async fn list_grants(
    conn: &mut PgConnection,
    ws: Id,
    ptype: &str,
    key: Id,
) -> vctx_core::Result<Vec<(String, String)>> {
    let rows = sqlx::query(
        "SELECT a.level, COALESCE(p.path, '(workspace)') AS path FROM acl a \
         LEFT JOIN node n ON n.id = a.node_id \
         LEFT JOIN ( \
           WITH RECURSIVE down AS ( \
             SELECT id, name::text AS path, 1 AS depth FROM node WHERE workspace_id = $1 AND parent_id IS NULL AND deleted_at IS NULL \
             UNION ALL \
             SELECT c.id, d.path || '/' || c.name, d.depth + 1 FROM node c JOIN down d ON c.parent_id = d.id WHERE c.deleted_at IS NULL AND d.depth < 32 \
           ) SELECT id, path FROM down \
         ) p ON p.id = a.node_id \
         WHERE a.workspace_id = $1 AND a.principal_type = $3 AND a.principal_id = $2 \
         ORDER BY path",
    )
    .bind(ws)
    .bind(key)
    .bind(ptype)
    .fetch_all(&mut *conn)
    .await
    .map_err(e)?;
    Ok(rows
        .iter()
        .map(|r| {
            (
                r.try_get::<String, _>("path").unwrap_or_default(),
                r.try_get::<String, _>("level").unwrap_or_default(),
            )
        })
        .collect())
}

/// SQL fragment computing the subtree a key may read (its granted nodes
/// and everything below). Prepend after `PATHS_CTE` in list/search queries;
/// pair with [`READABLE_PRED`]. CTE params: ws `$1`, key `$2`.
pub const READABLE_CTES: &str = ", granted AS ( \
    SELECT node_id AS id FROM acl \
      WHERE workspace_id = $1 AND principal_type = 'api_key' AND principal_id = $2 \
        AND level <> 'none' AND node_id IS NOT NULL \
  ), readable AS ( \
    SELECT id FROM granted \
    UNION \
    SELECT c.id FROM node c JOIN readable r ON c.parent_id = r.id WHERE c.deleted_at IS NULL \
  )";

/// Predicate for `node n`: full-baseline keys see everything, others only
/// the readable subtree. Param `$3` is the `$full` boolean.
pub const READABLE_PRED: &str = "($3::bool OR n.id IN (SELECT id FROM readable))";

/// Guard helper: enforce `min` on a node given the fetched node — missing
/// read access *hides* (not found), insufficient write shows as forbidden.
pub fn guard(level: Level, node_path: &str, min: Level) -> vctx_core::Result<()> {
    if level < Level::Read {
        return Err(Error::NotFound {
            what: format!("`{node_path}`"),
        });
    }
    if level < min {
        return Err(Error::Forbidden(format!(
            "need {} access on `{node_path}` (you have {})",
            min.as_str(),
            level.as_str()
        )));
    }
    Ok(())
}
