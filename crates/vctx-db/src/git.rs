//! Git interchange state (DESIGN.md §5).
//!
//! Postgres owns the truth; the git repo is the archive + human
//! interchange. This module stores *per-workspace git state* and the two
//! queue queries the committer needs — the git mechanics themselves live
//! in the `vctx-git` crate.
//!
//! The importer acts as a deterministic per-workspace principal (type
//! `git`, uuid v5 of the workspace id) with baseline `edit`: it can write
//! anything unprotected through the ordinary pipeline; protected targets
//! still park its imports for review, exactly like a human push.

use chrono::{DateTime, Utc};
use sqlx::Row;
use uuid::Uuid;
use vctx_core::{Error, Id};

use crate::acl;
use crate::err::e;

/// Namespace for deriving the importer principal id from the workspace id.
const GIT_PRINCIPAL_NS: Uuid = Uuid::from_u128(0x76636f6e746578745f6769745f6e7300); // "vcontext_git_ns\0"

/// The deterministic importer principal for a workspace. Stable across
/// enable/disable cycles, so revocations and audit history stay coherent.
pub fn import_principal_id(ws: Id) -> Id {
    Uuid::new_v5(&GIT_PRINCIPAL_NS, ws.as_bytes())
}

/// One `workspace_git` row.
#[derive(Debug, Clone)]
pub struct GitState {
    pub workspace_id: Id,
    pub repo_path: String,
    pub import_principal: Id,
    /// Last commit sha both sides agreed on.
    pub head: String,
    pub enabled: bool,
    pub last_commit_at: Option<DateTime<Utc>>,
    pub last_import_at: Option<DateTime<Utc>>,
    pub last_status: Option<String>,
}

const COLS: &str = "workspace_id, repo_path, import_principal, head, enabled, \
                    last_commit_at, last_import_at, last_status";

fn row_to_state(r: &sqlx::postgres::PgRow) -> vctx_core::Result<GitState> {
    Ok(GitState {
        workspace_id: r.try_get("workspace_id").map_err(e)?,
        repo_path: r.try_get("repo_path").map_err(e)?,
        import_principal: r.try_get("import_principal").map_err(e)?,
        head: r.try_get("head").map_err(e)?,
        enabled: r.try_get("enabled").map_err(e)?,
        last_commit_at: r.try_get("last_commit_at").map_err(e)?,
        last_import_at: r.try_get("last_import_at").map_err(e)?,
        last_status: r.try_get("last_status").map_err(e)?,
    })
}

/// Enable (or re-enable) git for a workspace: upsert the state row and
/// give the importer principal its baseline `edit`. Owner's decision —
/// callers enforce that before getting here.
pub async fn enable(pool: &sqlx::PgPool, ws: Id, repo_path: &str) -> vctx_core::Result<GitState> {
    let principal = import_principal_id(ws);
    let mut tx = pool.begin().await.map_err(e)?;
    sqlx::query(
        "INSERT INTO workspace_git (workspace_id, repo_path, import_principal) \
         VALUES ($1, $2, $3) \
         ON CONFLICT (workspace_id) DO UPDATE \
           SET repo_path = EXCLUDED.repo_path, enabled = true, updated_at = now()",
    )
    .bind(ws)
    .bind(repo_path)
    .bind(principal)
    .execute(&mut *tx)
    .await
    .map_err(e)?;
    // Least privilege, same shape as connectors: baseline `edit` only —
    // protection still intercepts, and `full` is never handed out.
    acl::grant(&mut tx, ws, "git", principal, None, vctx_core::Level::Edit).await?;
    tx.commit().await.map_err(e)?;
    get(pool, ws)
        .await?
        .ok_or_else(|| Error::Storage("git state row vanished".into()))
}

pub async fn set_enabled(pool: &sqlx::PgPool, ws: Id, enabled: bool) -> vctx_core::Result<()> {
    sqlx::query(
        "UPDATE workspace_git SET enabled = $2, updated_at = now() WHERE workspace_id = $1",
    )
    .bind(ws)
    .bind(enabled)
    .execute(pool)
    .await
    .map_err(e)?;
    Ok(())
}

pub async fn get(pool: &sqlx::PgPool, ws: Id) -> vctx_core::Result<Option<GitState>> {
    let sql = format!("SELECT {COLS} FROM workspace_git WHERE workspace_id = $1");
    let row = sqlx::query(&sql)
        .bind(ws)
        .fetch_optional(pool)
        .await
        .map_err(e)?;
    match row {
        Some(r) => Ok(Some(row_to_state(&r)?)),
        None => Ok(None),
    }
}

/// Workspaces the scheduler must run a git pass for.
pub async fn list_enabled(pool: &sqlx::PgPool) -> vctx_core::Result<Vec<GitState>> {
    let sql = format!("SELECT {COLS} FROM workspace_git WHERE enabled ORDER BY workspace_id");
    let rows = sqlx::query(&sql).fetch_all(pool).await.map_err(e)?;
    rows.iter().map(row_to_state).collect()
}

/// Advance the agreed head after a commit and/or an import, recording a
/// one-line status for `GET /v1/git/status`.
pub async fn set_head(
    pool: &sqlx::PgPool,
    ws: Id,
    head: &str,
    committed: bool,
    imported: bool,
    status: &str,
) -> vctx_core::Result<()> {
    sqlx::query(
        "UPDATE workspace_git SET head = $2, \
           last_commit_at = CASE WHEN $3 THEN now() ELSE last_commit_at END, \
           last_import_at = CASE WHEN $4 THEN now() ELSE last_import_at END, \
           last_status = $5, updated_at = now() \
         WHERE workspace_id = $1",
    )
    .bind(ws)
    .bind(head)
    .bind(committed)
    .bind(imported)
    .bind(status)
    .execute(pool)
    .await
    .map_err(e)?;
    Ok(())
}

// -------------------------------------------------------- committer inputs

/// One edit of an applied-but-uncommitted change, with resolved target.
#[derive(Debug)]
pub struct PendingEdit {
    pub kind: String,
    /// Live path when the node still exists; the recorded path otherwise.
    pub path: String,
    /// Live content when this change is the node's latest; the proposed
    /// body otherwise (audit-true: what the change actually proposed).
    pub body: Option<String>,
    /// False when the node was deleted again by a later change.
    pub live: bool,
}

/// An applied change the committer has not carried into the repo yet.
#[derive(Debug)]
pub struct PendingChange {
    pub id: Id,
    pub author: String,
    pub note: String,
    pub created_at: DateTime<Utc>,
    pub edits: Vec<PendingEdit>,
}

/// Applied changes with `commit_sha IS NULL`, oldest first, edits resolved
/// against the live tree (path after later renames, content when this
/// change is still the node's last word).
pub async fn pending_changes(pool: &sqlx::PgPool, ws: Id) -> vctx_core::Result<Vec<PendingChange>> {
    let rows = sqlx::query(
        "WITH RECURSIVE tree AS ( \
           SELECT id, name AS path FROM node \
            WHERE workspace_id = $1 AND parent_id IS NULL AND deleted_at IS NULL \
           UNION ALL \
           SELECT c.id, t.path || '/' || c.name FROM node c \
             JOIN tree t ON c.parent_id = t.id WHERE c.deleted_at IS NULL \
         ) \
         SELECT c.id AS change_id, c.author, c.note, c.created_at, \
                e.kind, \
                COALESCE(t.path, e.target_path) AS path, \
                CASE WHEN n.deleted_at IS NULL AND n.last_change_id = c.id \
                     THEN fc.body ELSE e.proposed_body END AS body, \
                n.deleted_at IS NULL AS live \
           FROM \"change\" c \
           JOIN edit e ON e.change_id = c.id \
           LEFT JOIN node n ON n.id = e.node_id \
           LEFT JOIN tree t ON t.id = e.node_id \
           LEFT JOIN file_content fc ON fc.node_id = n.id AND fc.version = n.head_version \
          WHERE c.workspace_id = $1 AND c.status = 'applied' AND c.commit_sha IS NULL \
          ORDER BY c.created_at, c.id, e.id",
    )
    .bind(ws)
    .fetch_all(pool)
    .await
    .map_err(e)?;

    let mut out: Vec<PendingChange> = Vec::new();
    for r in rows {
        let id: Id = r.try_get("change_id").map_err(e)?;
        let edit = PendingEdit {
            kind: r.try_get("kind").map_err(e)?,
            path: r.try_get("path").map_err(e)?,
            body: r.try_get("body").map_err(e)?,
            live: r.try_get("live").map_err(e)?,
        };
        match out.last_mut() {
            Some(pc) if pc.id == id => pc.edits.push(edit),
            _ => out.push(PendingChange {
                id,
                author: r.try_get("author").map_err(e)?,
                note: r.try_get("note").map_err(e)?,
                created_at: r.try_get("created_at").map_err(e)?,
                edits: vec![edit],
            }),
        }
    }
    Ok(out)
}

/// Stamp changes with the commit that now carries them.
pub async fn mark_committed(pool: &sqlx::PgPool, ids: &[Id], sha: &str) -> vctx_core::Result<()> {
    if ids.is_empty() {
        return Ok(());
    }
    sqlx::query("UPDATE \"change\" SET commit_sha = $2 WHERE id = ANY($1)")
        .bind(ids)
        .bind(sha)
        .execute(pool)
        .await
        .map_err(e)?;
    Ok(())
}

/// Applied changes still waiting for a commit (for `GET /v1/git/status`).
pub async fn pending_count(pool: &sqlx::PgPool, ws: Id) -> vctx_core::Result<i64> {
    let row = sqlx::query(
        "SELECT count(*) AS n FROM \"change\" \
          WHERE workspace_id = $1 AND status = 'applied' AND commit_sha IS NULL",
    )
    .bind(ws)
    .fetch_one(pool)
    .await
    .map_err(e)?;
    row.try_get("n").map_err(e)
}

/// Paths where a git-pushed import is parked (`awaitingReviewer` or
/// `conflicted`). Until a human decides, the repo keeps the pushed
/// content on these paths — the reconcile pass must not overwrite it.
pub async fn parked_git_paths(pool: &sqlx::PgPool, ws: Id) -> vctx_core::Result<Vec<String>> {
    let rows = sqlx::query(
        "SELECT DISTINCT e.target_path AS path FROM \"change\" c \
           JOIN edit e ON e.change_id = c.id \
          WHERE c.workspace_id = $1 AND c.author = 'git' \
            AND c.status IN ('awaitingReviewer', 'conflicted')",
    )
    .bind(ws)
    .fetch_all(pool)
    .await
    .map_err(e)?;
    rows.iter().map(|r| r.try_get("path").map_err(e)).collect()
}

// ------------------------------------------------------- reconcile inputs

/// A live file with its full path and current body — the tree the repo
/// must always converge to.
#[derive(Debug)]
pub struct LiveFile {
    pub path: String,
    pub body: String,
}

pub async fn live_files(pool: &sqlx::PgPool, ws: Id) -> vctx_core::Result<Vec<LiveFile>> {
    let rows = sqlx::query(
        "WITH RECURSIVE tree AS ( \
           SELECT id, name AS path, kind, head_version FROM node \
            WHERE workspace_id = $1 AND parent_id IS NULL AND deleted_at IS NULL \
           UNION ALL \
           SELECT c.id, t.path || '/' || c.name, c.kind, c.head_version FROM node c \
             JOIN tree t ON c.parent_id = t.id WHERE c.deleted_at IS NULL \
         ) \
         SELECT t.path, fc.body FROM tree t \
           JOIN file_content fc ON fc.node_id = t.id AND fc.version = t.head_version \
          WHERE t.kind = 'file' ORDER BY t.path",
    )
    .bind(ws)
    .fetch_all(pool)
    .await
    .map_err(e)?;
    rows.iter()
        .map(|r| {
            Ok(LiveFile {
                path: r.try_get("path").map_err(e)?,
                body: r.try_get("body").map_err(e)?,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::import_principal_id;

    #[test]
    fn import_principal_is_deterministic_and_workspace_specific() {
        let a = uuid::Uuid::now_v7();
        let b = uuid::Uuid::now_v7();
        assert_eq!(import_principal_id(a), import_principal_id(a));
        assert_ne!(import_principal_id(a), import_principal_id(b));
    }
}
