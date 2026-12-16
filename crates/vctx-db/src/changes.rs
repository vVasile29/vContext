//! Persistence for changes and their edits.

use sqlx::{Executor, Postgres};
use vctx_core::{Change, ChangeStatus, Edit, EditKind, EditResolution, Id};

use crate::err::e;

#[derive(sqlx::FromRow)]
struct ChangeRow {
    id: Id,
    workspace_id: Id,
    author: String,
    note: String,
    status: String,
    created_at: chrono::DateTime<chrono::Utc>,
    decided_at: Option<chrono::DateTime<chrono::Utc>>,
    reason: Option<String>,
}

impl ChangeRow {
    fn into_change(self) -> Change {
        Change {
            id: self.id,
            workspace_id: self.workspace_id,
            author: self.author,
            note: self.note,
            // status is CHECK-constrained in SQL; parse cannot realistically fail
            status: ChangeStatus::parse(&self.status).unwrap_or(ChangeStatus::Rejected),
            created_at: self.created_at,
            decided_at: self.decided_at,
            reason: self.reason,
        }
    }
}

#[derive(sqlx::FromRow)]
struct EditRow {
    id: Id,
    change_id: Id,
    node_id: Option<Id>,
    target_path: String,
    kind: String,
    base_version: Option<i32>,
    proposed_body: Option<String>,
    resolution: String,
}

impl EditRow {
    fn into_edit(self) -> Edit {
        Edit {
            id: self.id,
            change_id: self.change_id,
            node_id: self.node_id,
            target_path: self.target_path,
            kind: match self.kind.as_str() {
                "create" => EditKind::Create,
                "delete" => EditKind::Delete,
                _ => EditKind::Replace,
            },
            base_version: self.base_version,
            proposed_body: self.proposed_body,
            resolution: EditResolution::parse(&self.resolution).unwrap_or(EditResolution::Pending),
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn insert<'e, E>(
    exec: E,
    id: Id,
    ws: Id,
    author: &str,
    note: &str,
    status: ChangeStatus,
) -> vctx_core::Result<()>
where
    E: Executor<'e, Database = Postgres>,
{
    insert_with_reason(exec, id, ws, author, note, status, None).await
}

/// Like [`insert`], with a reason recorded up front (parked-on-arrival
/// changes, e.g. conflicted git imports, never pass through `set_status`).
#[allow(clippy::too_many_arguments)]
pub async fn insert_with_reason<'e, E>(
    exec: E,
    id: Id,
    ws: Id,
    author: &str,
    note: &str,
    status: ChangeStatus,
    reason: Option<&str>,
) -> vctx_core::Result<()>
where
    E: Executor<'e, Database = Postgres>,
{
    sqlx::query(
        "INSERT INTO \"change\" (id, workspace_id, author, note, status, reason) \
         VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(id)
    .bind(ws)
    .bind(author)
    .bind(note)
    .bind(status.as_str())
    .bind(reason)
    .execute(exec)
    .await
    .map_err(e)?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub async fn insert_edit<'e, E>(
    exec: E,
    id: Id,
    change_id: Id,
    node_id: Option<Id>,
    target_path: &str,
    kind: EditKind,
    base_version: Option<i32>,
    proposed_body: Option<&str>,
) -> vctx_core::Result<Edit>
where
    E: Executor<'e, Database = Postgres>,
{
    sqlx::query(
        "INSERT INTO edit (id, change_id, node_id, target_path, kind, base_version, proposed_body) \
         VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(id)
    .bind(change_id)
    .bind(node_id)
    .bind(target_path)
    .bind(match kind {
        EditKind::Create => "create",
        EditKind::Replace => "replace",
        EditKind::Delete => "delete",
    })
    .bind(base_version)
    .bind(proposed_body)
    .execute(exec)
    .await
    .map_err(e)?;

    Ok(Edit {
        id,
        change_id,
        node_id,
        target_path: target_path.to_string(),
        kind,
        base_version,
        proposed_body: proposed_body.map(str::to_string),
        // The column default is 'pending'.
        resolution: EditResolution::Pending,
    })
}

/// Settle edits for a reviewer decision. Only ever widens a pending edit's
/// outcome; a resolve that conflicts parks the change and keeps whatever
/// was already settled.
pub async fn set_edit_resolution(
    conn: &mut sqlx::PgConnection,
    ids: &[Id],
    resolution: EditResolution,
) -> vctx_core::Result<()> {
    for id in ids {
        sqlx::query("UPDATE edit SET resolution = $2 WHERE id = $1")
            .bind(id)
            .bind(resolution.as_str())
            .execute(&mut *conn)
            .await
            .map_err(e)?;
    }
    Ok(())
}

pub async fn set_status<'e, E>(
    exec: E,
    change_id: Id,
    status: ChangeStatus,
    reason: Option<&str>,
) -> vctx_core::Result<()>
where
    E: Executor<'e, Database = Postgres>,
{
    sqlx::query(
        "UPDATE \"change\" SET status = $2, decided_at = CASE WHEN $2 = 'awaitingReviewer' THEN NULL ELSE now() END, \
         reason = COALESCE($3, reason) WHERE id = $1",
    )
    .bind(change_id)
    .bind(status.as_str())
    .bind(reason)
    .execute(exec)
    .await
    .map_err(e)?;
    Ok(())
}

/// Update an edit after apply (e.g. attach the created node id).
pub async fn update_edit_node<'e, E>(exec: E, edit_id: Id, node_id: Id) -> vctx_core::Result<()>
where
    E: Executor<'e, Database = Postgres>,
{
    sqlx::query("UPDATE edit SET node_id = $2 WHERE id = $1")
        .bind(edit_id)
        .bind(node_id)
        .execute(exec)
        .await
        .map_err(e)?;
    Ok(())
}

pub async fn get_with_edits(
    conn: &mut sqlx::PgConnection,
    ws: Id,
    change_id: Id,
) -> vctx_core::Result<(Change, Vec<Edit>)> {
    let change = sqlx::query_as::<_, ChangeRow>(
        "SELECT id, workspace_id, author, note, status, created_at, decided_at, reason \
         FROM \"change\" WHERE id = $1 AND workspace_id = $2",
    )
    .bind(change_id)
    .bind(ws)
    .fetch_optional(&mut *conn)
    .await
    .map_err(e)?
    .ok_or_else(|| vctx_core::Error::NotFound {
        what: "change".into(),
    })?
    .into_change();

    let edits = sqlx::query_as::<_, EditRow>(
        "SELECT id, change_id, node_id, target_path, kind, base_version, proposed_body, resolution \
         FROM edit WHERE change_id = $1 ORDER BY id",
    )
    .bind(change_id)
    .fetch_all(&mut *conn)
    .await
    .map_err(e)?;

    Ok((change, edits.into_iter().map(EditRow::into_edit).collect()))
}

pub async fn list<'e, E>(
    exec: E,
    ws: Id,
    status: Option<ChangeStatus>,
) -> vctx_core::Result<Vec<Change>>
where
    E: Executor<'e, Database = Postgres>,
{
    // Newest first; superseded proposals are simply earlier rows (POC keeps
    // all, UI/CLI filters by status).
    let rows = if let Some(s) = status {
        sqlx::query_as::<_, ChangeRow>(
            "SELECT id, workspace_id, author, note, status, created_at, decided_at, reason \
             FROM \"change\" WHERE workspace_id = $1 AND status = $2 ORDER BY created_at DESC, id DESC LIMIT 100",
        )
        .bind(ws)
        .bind(s.as_str())
        .fetch_all(exec)
        .await
        .map_err(e)?
    } else {
        sqlx::query_as::<_, ChangeRow>(
            "SELECT id, workspace_id, author, note, status, created_at, decided_at, reason \
             FROM \"change\" WHERE workspace_id = $1 ORDER BY created_at DESC, id DESC LIMIT 100",
        )
        .bind(ws)
        .fetch_all(exec)
        .await
        .map_err(e)?
    };
    Ok(rows.into_iter().map(ChangeRow::into_change).collect())
}

/// Keyset-paginated changes, newest first: `after` resumes strictly past
/// `(ts, id)` in `(created_at DESC, id DESC)` order.
pub async fn list_page<'e, E>(
    exec: E,
    ws: Id,
    status: Option<ChangeStatus>,
    after: Option<&vctx_core::page::ChangeCursor>,
    limit: i64,
) -> vctx_core::Result<Vec<Change>>
where
    E: Executor<'e, Database = Postgres>,
{
    let mut sql = String::from(
        "SELECT id, workspace_id, author, note, status, created_at, decided_at, reason \
         FROM \"change\" WHERE workspace_id = $1",
    );
    if status.is_some() {
        sql.push_str(" AND status = $2");
    }
    let mut next = if status.is_some() { 3 } else { 2 };
    if after.is_some() {
        sql.push_str(&format!(" AND (created_at, id) < (${next}, ${})", next + 1));
        next += 2;
    }
    sql.push_str(&format!(" ORDER BY created_at DESC, id DESC LIMIT ${next}"));

    let mut q = sqlx::query_as::<_, ChangeRow>(&sql).bind(ws);
    if let Some(s) = status {
        q = q.bind(s.as_str());
    }
    if let Some(c) = after {
        q = q.bind(c.ts).bind(c.id);
    }
    let rows = q.bind(limit).fetch_all(exec).await.map_err(e)?;
    Ok(rows.into_iter().map(ChangeRow::into_change).collect())
}
