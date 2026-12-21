//! Access-control evaluation (DESIGN.md §4.4) — the single choke point
//! every transport funnels through, so the rules hold on every request.
//!
//! Rules, exactly:
//! - API keys/sources/git with NO workspace-scope row ⇒ owner baseline
//!   (`full`). Users NEVER get that default: their baseline comes from
//!   their workspace ROLE (owner ⇒ full; admin ⇒ workspace.admin_baseline;
//!   member ⇒ workspace.member_baseline), optionally widened by an explicit
//!   baseline ACL row for themselves or their groups.
//! - Node grants widen from their node downward. The effective level is
//!   the MAX over baseline + grants for the principal AND its groups, on
//!   self or any ancestor — deeper grants widen, never narrow.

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

/// The principal's workspace baseline.
///
/// * Users: max(role baseline, explicit baseline rows for the user or
///   its groups). No membership row at all ⇒ `None` — deny by default.
/// * Everyone else (keys/sources/git): the workspace-scope ACL row, or
///   `Full` when absent (owner default, backward compatible).
pub async fn baseline(
    conn: &mut PgConnection,
    ws: Id,
    ptype: &str,
    key: Id,
) -> vctx_core::Result<Level> {
    if ptype == "user" {
        // Params: $1 ws, $2 user id. Role-derived + explicit user/group
        // baseline rows, maxed; -1 means "no membership anywhere".
        let row = sqlx::query(
            "SELECT COALESCE(MAX(r), -1) AS r FROM ( \
               SELECT CASE wu.role \
                        WHEN 'owner' THEN 3 \
                        WHEN 'admin' THEN CASE w.admin_baseline \
                          WHEN 'full' THEN 3 WHEN 'edit' THEN 2 WHEN 'read' THEN 1 ELSE 0 END \
                        ELSE CASE w.member_baseline \
                          WHEN 'full' THEN 3 WHEN 'edit' THEN 2 WHEN 'read' THEN 1 ELSE 0 END \
                      END AS r \
               FROM workspace_user wu JOIN workspace w ON w.id = wu.workspace_id \
               WHERE wu.workspace_id = $1 AND wu.user_id = $2 \
               UNION ALL \
               SELECT CASE a.level \
                        WHEN 'full' THEN 3 WHEN 'edit' THEN 2 WHEN 'read' THEN 1 ELSE 0 END AS r \
               FROM acl a \
               WHERE a.workspace_id = $1 AND a.node_id IS NULL AND ( \
                   (a.principal_type = 'user' AND a.principal_id = $2) \
                   OR (a.principal_type = 'group' AND a.principal_id IN ( \
                        SELECT wug.group_id FROM workspace_user_group wug \
                        JOIN \"group\" g ON g.id = wug.group_id \
                        WHERE wug.user_id = $2 AND g.workspace_id = $1))) \
             ) x",
        )
        .bind(ws)
        .bind(key)
        .fetch_one(&mut *conn)
        .await
        .map_err(e)?;
        let r: i32 = row.try_get("r").map_err(e)?;
        return Ok(if r < 0 { Level::None } else { from_rank(r) });
    }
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
         WHERE a.node_id IN (SELECT id FROM up) AND ( \
             (a.principal_type = $2 AND a.principal_id = $3) \
             OR (a.principal_type = 'group' AND a.principal_id IN ( \
                  SELECT wug.group_id FROM workspace_user_group wug \
                  JOIN \"group\" g ON g.id = wug.group_id \
                  WHERE wug.user_id = $3 AND g.workspace_id = $1)))",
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

/// SQL fragment computing the subtree a principal may read (its grants,
/// its groups' grants, and everything below). Prepend after `PATHS_CTE` in
/// list/search queries; pair with [`READABLE_PRED`].
/// CTE params: ws `$1`, principal type `$2`, principal id `$3`.
/// (The group sub-select matches nothing for non-user principals.)
pub const READABLE_CTES: &str = ", granted AS ( \
    SELECT a.node_id AS id FROM acl a \
      WHERE a.workspace_id = $1 AND a.level <> 'none' AND a.node_id IS NOT NULL \
        AND ( (a.principal_type = $2 AND a.principal_id = $3) \
           OR (a.principal_type = 'group' AND a.principal_id IN ( \
                SELECT wug.group_id FROM workspace_user_group wug \
                JOIN \"group\" g ON g.id = wug.group_id \
                WHERE wug.user_id = $3 AND g.workspace_id = $1)) ) \
  ), readable AS ( \
    SELECT id FROM granted \
    UNION \
    SELECT c.id FROM node c JOIN readable r ON c.parent_id = r.id WHERE c.deleted_at IS NULL \
  )";

/// Predicate for `node n`: principals with a baseline of at least Read see
/// everything, others only the readable subtree. Param `$4` is `$read_all`.
pub const READABLE_PRED: &str = "($4::bool OR n.id IN (SELECT id FROM readable))";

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
