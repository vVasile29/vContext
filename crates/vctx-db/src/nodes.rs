//! The tree. Paths are *always* computed by recursive CTEs, never stored —
//! a rename or move is a single-row update and every view stays consistent.

use sqlx::{Executor, Postgres, Row};
use vctx_core::{Error, Id, Node, NodeKind};

use crate::err::e;

/// Normalized path segments: no leading/trailing slash, no empty parts.
pub fn split_path(path: &str) -> Vec<&str> {
    path.split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .collect()
}

/// Downward CTE computing the path of every live node in a workspace.
/// Queries prepend this and then filter/join on `paths`.
const PATHS_CTE: &str = "WITH RECURSIVE paths AS ( \
    SELECT id, name::text AS path, 1 AS depth FROM node \
      WHERE workspace_id = $1 AND parent_id IS NULL AND deleted_at IS NULL \
    UNION ALL \
    SELECT c.id, p.path || '/' || c.name, p.depth + 1 FROM node c \
      JOIN paths p ON c.parent_id = p.id \
      WHERE c.deleted_at IS NULL AND p.depth < 32 \
)";

const NODE_COLS: &str = "n.id, n.kind, n.name, n.parent_id, n.protected, \
    n.created_at, n.updated_at, n.head_version, n.last_change_id, p.path";

#[derive(sqlx::FromRow)]
struct NodeRow {
    id: Id,
    kind: String,
    name: String,
    parent_id: Option<Id>,
    protected: bool,
    created_at: chrono::DateTime<chrono::Utc>,
    updated_at: chrono::DateTime<chrono::Utc>,
    head_version: i32,
    last_change_id: Option<Id>,
    path: String,
}

impl NodeRow {
    fn into_node(self, ws: Id) -> Node {
        Node {
            id: self.id,
            workspace_id: ws,
            kind: if self.kind == "folder" {
                NodeKind::Folder
            } else {
                NodeKind::File
            },
            name: self.name,
            parent_id: self.parent_id,
            protected: self.protected,
            path: self.path,
            created_at: self.created_at,
            updated_at: self.updated_at,
            version: self.head_version,
            last_change_id: self.last_change_id,
        }
    }
}

pub async fn get_by_id<'e, E>(exec: E, ws: Id, id: Id) -> vctx_core::Result<Node>
where
    E: Executor<'e, Database = Postgres>,
{
    let sql = format!(
        "{PATHS_CTE} SELECT {NODE_COLS} FROM node n JOIN paths p ON p.id = n.id WHERE n.id = $2"
    );
    let row = sqlx::query_as::<_, NodeRow>(&sql)
        .bind(ws)
        .bind(id)
        .fetch_optional(exec)
        .await
        .map_err(e)?;
    row.map(|r| r.into_node(ws)).ok_or_else(|| Error::NotFound {
        what: "file or folder".into(),
    })
}

pub async fn get_by_path<'e, E>(exec: E, ws: Id, path: &str) -> vctx_core::Result<Node>
where
    E: Executor<'e, Database = Postgres>,
{
    let sql = format!(
        "{PATHS_CTE} SELECT {NODE_COLS} FROM node n JOIN paths p ON p.id = n.id WHERE p.path = $2"
    );
    let row = sqlx::query_as::<_, NodeRow>(&sql)
        .bind(ws)
        .bind(path.trim_matches('/'))
        .fetch_optional(exec)
        .await
        .map_err(e)?;
    row.map(|r| r.into_node(ws)).ok_or_else(|| Error::NotFound {
        what: format!("path `{path}`"),
    })
}

// Only browsing uses these ancestors; content and search keep their ACLs.
const NAVIGATION_CTE: &str = ", navigation AS ( \
    SELECT n.parent_id AS id FROM node n JOIN granted g ON g.id = n.id \
      JOIN paths p ON p.id = n.id WHERE n.parent_id IS NOT NULL \
    UNION \
    SELECT n.parent_id FROM node n JOIN navigation a ON a.id = n.id \
      WHERE n.parent_id IS NOT NULL AND n.deleted_at IS NULL \
)";
const BROWSE_PRED: &str = "(n.id IN (SELECT id FROM readable) OR \
    (n.kind = 'folder' AND n.id IN (SELECT id FROM navigation)))";

pub(crate) async fn can_navigate(
    pool: &sqlx::PgPool,
    ws: Id,
    ptype: &str,
    key: Id,
    folder: Id,
) -> vctx_core::Result<bool> {
    let sql = format!(
        "{PATHS_CTE} {} {NAVIGATION_CTE} SELECT EXISTS \
         (SELECT 1 FROM navigation WHERE id = $4)",
        crate::acl::READABLE_CTES,
    );
    sqlx::query_scalar(&sql)
        .bind(ws)
        .bind(ptype)
        .bind(key)
        .bind(folder)
        .fetch_one(pool)
        .await
        .map_err(e)
}

/// Direct children of `parent` (nil parent = workspace root), folders first.
/// Principals with a none baseline only see children inside their granted
/// subtrees and the folders leading to them (`read_all` skips the filter).
pub async fn list_children<'e, E>(
    exec: E,
    ws: Id,
    ptype: &str,
    key: Id,
    read_all: bool,
    parent: Option<Id>,
) -> vctx_core::Result<Vec<Node>>
where
    E: Executor<'e, Database = Postgres>,
{
    let sql = if read_all {
        format!(
            "{PATHS_CTE} SELECT {NODE_COLS} FROM node n JOIN paths p ON p.id = n.id \
            WHERE n.parent_id IS NOT DISTINCT FROM $2 ORDER BY n.kind, lower(n.name)"
        )
    } else {
        format!(
            "{PATHS_CTE} {} {NAVIGATION_CTE} SELECT {NODE_COLS} FROM node n JOIN paths p ON p.id = n.id \
            WHERE n.parent_id IS NOT DISTINCT FROM $4 AND {BROWSE_PRED} ORDER BY n.kind, lower(n.name)",
            crate::acl::READABLE_CTES,
        )
    };
    let mut q = sqlx::query_as::<_, NodeRow>(&sql).bind(ws);
    if !read_all {
        q = q.bind(ptype).bind(key);
    }
    let rows = q.bind(parent).fetch_all(exec).await.map_err(e)?;
    Ok(rows.into_iter().map(|r| r.into_node(ws)).collect())
}

/// Keyset-paginated children. Sort is `(kind, lower(name), id)`; `after`
/// resumes strictly past that position. Fetch `limit + 1` rows and hand
/// them to [`vctx_core::page::page_from_probe`] to learn `has_more`.
#[allow(clippy::too_many_arguments)]
pub async fn list_children_page<'e, E>(
    exec: E,
    ws: Id,
    ptype: &str,
    key: Id,
    read_all: bool,
    parent: Option<Id>,
    after: Option<&vctx_core::page::NodeCursor>,
    limit: i64,
) -> vctx_core::Result<Vec<Node>>
where
    E: Executor<'e, Database = Postgres>,
{
    // Placeholder layout (positions shift once `after` appends):
    //   read_all:  $1 ws $2 parent [$3..$5 after] $6/$N limit
    //   !read_all: $1 ws $2 ptype $3 key $4 parent [$5..$7 after] $8/$N limit
    let base = if read_all {
        format!(
            "{PATHS_CTE} SELECT {NODE_COLS} FROM node n JOIN paths p ON p.id = n.id \
             WHERE n.parent_id IS NOT DISTINCT FROM $2"
        )
    } else {
        format!(
            "{PATHS_CTE} {} {NAVIGATION_CTE} SELECT {NODE_COLS} FROM node n JOIN paths p ON p.id = n.id \
             WHERE n.parent_id IS NOT DISTINCT FROM $4 AND {BROWSE_PRED}",
            crate::acl::READABLE_CTES,
        )
    };
    let key_at = if read_all { 3 } else { 5 };
    let sql = format!(
        "{base}{} ORDER BY n.kind, lower(n.name), n.id LIMIT ${}",
        after
            .map(|_| format!(
                " AND (n.kind, lower(n.name), n.id) > (${key_at}, ${}, ${})",
                key_at + 1,
                key_at + 2
            ))
            .unwrap_or_default(),
        key_at + if after.is_some() { 3 } else { 0 },
    );
    let mut q = sqlx::query_as::<_, NodeRow>(&sql).bind(ws);
    if !read_all {
        q = q.bind(ptype).bind(key);
    }
    q = q.bind(parent);
    if let Some(c) = after {
        q = q.bind(c.kind.clone()).bind(c.name.clone()).bind(c.id);
    }
    let rows = q.bind(limit).fetch_all(exec).await.map_err(e)?;
    Ok(rows.into_iter().map(|r| r.into_node(ws)).collect())
}

/// True if the node itself, or any live ancestor, is protected.
pub async fn is_protected<'e, E>(exec: E, id: Id) -> vctx_core::Result<bool>
where
    E: Executor<'e, Database = Postgres>,
{
    let sql = "WITH RECURSIVE up AS ( \
        SELECT id, protected, parent_id, 1 AS d FROM node WHERE id = $1 AND deleted_at IS NULL \
        UNION ALL \
        SELECT n.id, n.protected, n.parent_id, u.d + 1 FROM node n JOIN up u ON n.id = u.parent_id \
        WHERE u.d < 32) SELECT bool_or(protected) AS p FROM up";
    let row = sqlx::query(sql).bind(id).fetch_one(exec).await.map_err(e)?;
    Ok(row
        .try_get::<Option<bool>, _>("p")
        .map_err(e)?
        .unwrap_or(false))
}

/// True if `maybe_descendant` is `id` itself or below it. Guards moves into
/// one's own subtree.
pub async fn is_within<'e, E>(exec: E, ancestor: Id, node: Id) -> vctx_core::Result<bool>
where
    E: Executor<'e, Database = Postgres>,
{
    if ancestor == node {
        return Ok(true);
    }
    let sql = "WITH RECURSIVE up AS ( \
        SELECT id, parent_id, 1 AS d FROM node WHERE id = $1 \
        UNION ALL \
        SELECT n.id, n.parent_id, u.d + 1 FROM node n JOIN up u ON n.id = u.parent_id \
        WHERE u.d < 32) SELECT EXISTS (SELECT 1 FROM up WHERE id = $2) AS hit";
    let row = sqlx::query(sql)
        .bind(node)
        .bind(ancestor)
        .fetch_one(exec)
        .await
        .map_err(e)?;
    row.try_get::<bool, _>("hit").map_err(e)
}

pub async fn count_live_children<'e, E>(exec: E, id: Id) -> vctx_core::Result<i64>
where
    E: Executor<'e, Database = Postgres>,
{
    let row =
        sqlx::query("SELECT count(*) AS c FROM node WHERE parent_id = $1 AND deleted_at IS NULL")
            .bind(id)
            .fetch_one(exec)
            .await
            .map_err(e)?;
    row.try_get::<i64, _>("c").map_err(e)
}

/// Insert a node. Returns its id; caller re-reads via `get_by_id` for path.
pub async fn insert<'e, E>(
    exec: E,
    ws: Id,
    kind: NodeKind,
    name: &str,
    parent: Option<Id>,
) -> vctx_core::Result<Id>
where
    E: Executor<'e, Database = Postgres>,
{
    let id = vctx_core::new_id();
    sqlx::query(
        "INSERT INTO node (id, workspace_id, kind, name, parent_id) VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(id)
    .bind(ws)
    .bind(match kind {
        NodeKind::File => "file",
        NodeKind::Folder => "folder",
    })
    .bind(name)
    .bind(parent)
    .execute(exec)
    .await
    .map_err(e)?;
    Ok(id)
}

/// Walk `path` from the root, creating missing folders. Returns the folder
/// node for the full path (which must end up a folder). Runs inside an open
/// transaction's connection.
pub async fn ensure_folder_chain(
    conn: &mut sqlx::PgConnection,
    ws: Id,
    path: &str,
) -> vctx_core::Result<Node> {
    let mut parent: Option<Id> = None;
    for seg in split_path(path) {
        let existing: Option<NodeRow> = sqlx::query_as(
            "SELECT id, kind, name, parent_id, protected, created_at, updated_at, head_version, \
             last_change_id, name AS path FROM node \
             WHERE workspace_id = $1 AND parent_id IS NOT DISTINCT FROM $2 AND name = $3 AND deleted_at IS NULL",
        )
        .bind(ws)
        .bind(parent)
        .bind(seg)
        .fetch_optional(&mut *conn)
        .await
        .map_err(e)?;
        parent = Some(match existing {
            Some(row) => {
                if row.kind != "folder" {
                    return Err(Error::Conflict(format!(
                        "`{seg}` exists as a file in that folder"
                    )));
                }
                row.id
            }
            None => insert(&mut *conn, ws, NodeKind::Folder, seg, parent).await?,
        });
    }
    let Some(folder) = parent else {
        return Err(Error::Invalid("empty folder path".into()));
    };
    get_by_id(&mut *conn, ws, folder).await
}

pub async fn rename<'e, E>(exec: E, id: Id, new_name: &str) -> vctx_core::Result<()>
where
    E: Executor<'e, Database = Postgres>,
{
    let name = new_name.trim_matches('/');
    if name.is_empty() || name.contains('/') {
        return Err(Error::Invalid(
            "name must be non-empty and contain no `/`".into(),
        ));
    }
    let res = sqlx::query(
        "UPDATE node SET name = $2, updated_at = now() WHERE id = $1 AND deleted_at IS NULL",
    )
    .bind(id)
    .bind(name)
    .execute(exec)
    .await
    .map_err(e)?;
    if res.rows_affected() == 0 {
        return Err(Error::NotFound {
            what: "node".into(),
        });
    }
    Ok(())
}

pub async fn set_parent<'e, E>(exec: E, id: Id, new_parent: Option<Id>) -> vctx_core::Result<()>
where
    E: Executor<'e, Database = Postgres>,
{
    let res = sqlx::query(
        "UPDATE node SET parent_id = $2, updated_at = now() WHERE id = $1 AND deleted_at IS NULL",
    )
    .bind(id)
    .bind(new_parent)
    .execute(exec)
    .await
    .map_err(e)?;
    if res.rows_affected() == 0 {
        return Err(Error::NotFound {
            what: "node".into(),
        });
    }
    Ok(())
}

pub async fn set_protected<'e, E>(exec: E, id: Id, protected: bool) -> vctx_core::Result<()>
where
    E: Executor<'e, Database = Postgres>,
{
    let res = sqlx::query(
        "UPDATE node SET protected = $2, updated_at = now() WHERE id = $1 AND deleted_at IS NULL",
    )
    .bind(id)
    .bind(protected)
    .execute(exec)
    .await
    .map_err(e)?;
    if res.rows_affected() == 0 {
        return Err(Error::NotFound {
            what: "node".into(),
        });
    }
    Ok(())
}

/// Soft-delete a node; with `recursive`, the whole live subtree.
pub async fn soft_delete<'e, E>(exec: E, id: Id, recursive: bool) -> vctx_core::Result<()>
where
    E: Executor<'e, Database = Postgres>,
{
    if recursive {
        sqlx::query(
            "WITH RECURSIVE down AS ( \
               SELECT id FROM node WHERE id = $1 AND deleted_at IS NULL \
               UNION ALL \
               SELECT c.id FROM node c JOIN down d ON c.parent_id = d.id WHERE c.deleted_at IS NULL \
             ) UPDATE node SET deleted_at = now() WHERE id IN (SELECT id FROM down) AND deleted_at IS NULL",
        )
        .bind(id)
        .execute(exec)
        .await
        .map_err(e)?;
    } else {
        let res =
            sqlx::query("UPDATE node SET deleted_at = now() WHERE id = $1 AND deleted_at IS NULL")
                .bind(id)
                .execute(exec)
                .await
                .map_err(e)?;
        if res.rows_affected() == 0 {
            return Err(Error::NotFound {
                what: "node".into(),
            });
        }
    }
    Ok(())
}

// ------------------------------------------------------------- content

/// Lock the node row and return its head version. Every content write goes
/// through this so concurrent applies serialize per file.
pub async fn lock_node<'e, E>(exec: E, node_id: Id) -> vctx_core::Result<i32>
where
    E: Executor<'e, Database = Postgres>,
{
    let row = sqlx::query(
        "SELECT head_version FROM node WHERE id = $1 AND deleted_at IS NULL FOR UPDATE",
    )
    .bind(node_id)
    .fetch_optional(exec)
    .await
    .map_err(e)?;
    let Some(row) = row else {
        return Err(Error::NotFound {
            what: "file".into(),
        });
    };
    row.try_get::<i32, _>("head_version").map_err(e)
}

/// Append a new content version and move the head pointer.
pub async fn insert_version(
    conn: &mut sqlx::PgConnection,
    node_id: Id,
    version: i32,
    body: &str,
    change_id: Id,
) -> vctx_core::Result<()> {
    use sha2::{Digest, Sha256};
    let sha = hex::encode(Sha256::digest(body.as_bytes()));
    sqlx::query(
        "INSERT INTO file_content (node_id, version, body, sha256) VALUES ($1, $2, $3, $4)",
    )
    .bind(node_id)
    .bind(version)
    .bind(body)
    .bind(&sha)
    .execute(&mut *conn)
    .await
    .map_err(e)?;
    sqlx::query(
        "UPDATE node SET head_version = $2, last_change_id = $3, updated_at = now() WHERE id = $1",
    )
    .bind(node_id)
    .bind(version)
    .bind(change_id)
    .execute(&mut *conn)
    .await
    .map_err(e)?;
    Ok(())
}

/// Read a version (None = head). Returns (version, body).
pub async fn get_version<'e, E>(
    exec: E,
    node_id: Id,
    version: Option<i32>,
) -> vctx_core::Result<(i32, String)>
where
    E: Executor<'e, Database = Postgres>,
{
    let row = match version {
        Some(v) => {
            sqlx::query("SELECT version, body FROM file_content WHERE node_id = $1 AND version = $2")
                .bind(node_id)
                .bind(v)
                .fetch_optional(exec)
                .await
        }
        None => {
            sqlx::query("SELECT version, body FROM file_content WHERE node_id = $1 ORDER BY version DESC LIMIT 1")
                .bind(node_id)
                .fetch_optional(exec)
                .await
        }
    }
    .map_err(e)?;
    let Some(row) = row else {
        return Err(Error::NotFound {
            what: "file content".into(),
        });
    };
    Ok((
        row.try_get::<i32, _>("version").map_err(e)?,
        row.try_get::<String, _>("body").map_err(e)?,
    ))
}
