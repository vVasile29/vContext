//! Operations for the transports. This module owns transactions and the
//! two central invariants:
//!
//! 1. **Everything is a change.** Direct writes are changes that
//!    auto-apply unless protection intercepts them; proposals and accepted
//!    reviews run the *same* apply code.
//! 2. **Stale writes merge, conflicts surface.** A write against an old
//!    version is three-way merged; a dirty conflict never touches live
//!    content — the change parks as `conflicted` with marked-up text.

use std::sync::Arc;

use sqlx::Row;
use vctx_core::merge::{three_way, with_path};
use vctx_core::{
    Change, ChangeStatus, Edit, EditKind, Error, Id, InitRequest, InitResponse, Node, NodeKind,
    Principal, SearchHit, SearchMode,
};

use crate::changes;
use crate::index;
use crate::keys;
use crate::nodes;
use crate::pool::Db;
use crate::search::{self, SearchRequest};
use vctx_core::embed::Embedder;

/// Input edit as supplied by clients (paths address targets; ids optional).
#[derive(Debug, Clone)]
pub struct EditInput {
    pub kind: EditKind,
    pub target_path: String,
    pub node_id: Option<Id>,
    pub base_version: Option<i32>,
    pub proposed_body: Option<String>,
}

/// Shared services handle used by REST/MCP transports.
#[derive(Clone)]
pub struct Services {
    db: Db,
    embedder: Arc<dyn Embedder>,
}

impl Services {
    pub fn new(db: Db, embedder: Arc<dyn Embedder>) -> Self {
        Self { db, embedder }
    }

    pub fn embedder(&self) -> &dyn Embedder {
        self.embedder.as_ref()
    }

    /// Pool access for middleware (key lookup). Storage-level use stays in
    /// this crate's modules.
    pub fn db_pool(&self) -> &sqlx::PgPool {
        self.db.pool()
    }

    // ------------------------------------------------------------ bootstrap

    pub async fn init_first_workspace(&self, req: &InitRequest) -> vctx_core::Result<InitResponse> {
        let mut tx = self.db.pool().begin().await.map_err(crate::err::e)?;
        let resp = keys::bootstrap_first(&mut *tx, req).await?;
        tx.commit().await.map_err(crate::err::e)?;
        Ok(resp)
    }

    pub async fn create_api_key(&self, p: &Principal, name: &str) -> vctx_core::Result<String> {
        keys::create_key(self.db.pool(), p.workspace_id, name).await
    }

    // ------------------------------------------------------------------ tree

    pub async fn create_folder(&self, p: &Principal, path: &str) -> vctx_core::Result<Node> {
        let mut tx = self.db.pool().begin().await.map_err(crate::err::e)?;
        let node = nodes::ensure_folder_chain(&mut *tx, p.workspace_id, path).await?;
        tx.commit().await.map_err(crate::err::e)?;
        Ok(node)
    }

    /// Create a file. Unprotected parents auto-apply (change lands as
    /// `applied`); protected parents park it as `awaitingReviewer` and no
    /// node exists yet — the file appears only when the change is accepted.
    pub async fn create_file(
        &self,
        p: &Principal,
        path: &str,
        content: &str,
    ) -> vctx_core::Result<(Change, Option<Node>)> {
        let mut tx = self.db.pool().begin().await.map_err(crate::err::e)?;
        let (change, node) = self.create_file_tx(&mut tx, p, path, content).await?;
        tx.commit().await.map_err(crate::err::e)?;
        Ok((change, node))
    }

    async fn create_file_tx<'c>(
        &self,
        tx: &mut sqlx::Transaction<'c, sqlx::Postgres>,
        p: &Principal,
        path: &str,
        content: &str,
    ) -> vctx_core::Result<(Change, Option<Node>)> {
        let path = path.trim_matches('/');
        let segments = nodes::split_path(path);
        let Some(name) = segments.last().copied() else {
            return Err(Error::Invalid("empty file path".into()));
        };
        let parent_path = segments[..segments.len() - 1].join("/");

        // Collision check on the live tree.
        let parent = if parent_path.is_empty() {
            None
        } else {
            Some(nodes::ensure_folder_chain(&mut **tx, p.workspace_id, &parent_path).await?)
        };
        if sibling_exists(&mut *tx, p.workspace_id, parent.as_ref().map(|n| n.id), name).await? {
            return Err(Error::Conflict(format!("`{path}` already exists")));
        }

        let change_id = vctx_core::new_id();
        let protected_parent = match &parent {
            Some(n) => nodes::is_protected(&mut **tx, n.id).await?,
            None => false,
        };

        let status = if protected_parent {
            ChangeStatus::AwaitingReviewer
        } else {
            ChangeStatus::Applied
        };
        changes::insert(&mut **tx, change_id, p.workspace_id, &p.actor, "", status).await?;
        let edit = changes::insert_edit(
            &mut **tx,
            vctx_core::new_id(),
            change_id,
            None,
            path,
            EditKind::Create,
            None,
            Some(content),
        )
        .await?;

        if status == ChangeStatus::Applied {
            let node_id = apply_edit(&mut *tx, p.workspace_id, self.embedder(), &edit).await?;
            let node = nodes::get_by_id(&mut **tx, p.workspace_id, node_id.expect("create yields id")).await?;
            return Ok((
                changes::get_with_edits(&mut **tx, p.workspace_id, change_id).await?.0,
                Some(node),
            ));
        }
        Ok((
            changes::get_with_edits(&mut **tx, p.workspace_id, change_id).await?.0,
            None,
        ))
    }

    /// Replace file content. `base_version` = client's version; stale bases
    /// merge; conflicts park the change and never touch live content.
    pub async fn put_content(
        &self,
        p: &Principal,
        file_id: Id,
        body: &str,
        base_version: Option<i32>,
    ) -> vctx_core::Result<WriteOutcome> {
        let mut tx = self.db.pool().begin().await.map_err(crate::err::e)?;
        let node = nodes::get_by_id(&mut *tx, p.workspace_id, file_id).await?;
        if node.kind != NodeKind::File {
            return Err(Error::Invalid("target is a folder".into()));
        }

        let change_id = vctx_core::new_id();
        let status = if node.protected { ChangeStatus::AwaitingReviewer } else { ChangeStatus::Applied };
        changes::insert(&mut *tx, change_id, p.workspace_id, &p.actor, "", status).await?;
        let edit = changes::insert_edit(
            &mut *tx,
            vctx_core::new_id(),
            change_id,
            Some(file_id),
            &node.path,
            EditKind::Replace,
            base_version,
            Some(body),
        )
        .await?;

        if status == ChangeStatus::AwaitingReviewer {
            let (change, _) = changes::get_with_edits(&mut *tx, p.workspace_id, change_id).await?;
            tx.commit().await.map_err(crate::err::e)?;
            return Ok(WriteOutcome::PendingReview(change));
        }

        match apply_edit(&mut tx, p.workspace_id, self.embedder(), &edit).await {
            Ok(_) => {
                let (change, _) = changes::get_with_edits(&mut *tx, p.workspace_id, change_id).await?;
                let node = nodes::get_by_id(&mut *tx, p.workspace_id, file_id).await?;
                tx.commit().await.map_err(crate::err::e)?;
                Ok(WriteOutcome::Applied { change, node })
            }
            Err(err @ Error::MergeConflict { .. }) => {
                drop(tx);
                // Live content untouched; the proposal survives as conflicted
                // and the marked-up merge from `err` goes to the client.
                let mut tx = self.db.pool().begin().await.map_err(crate::err::e)?;
                changes::insert(&mut *tx, change_id, p.workspace_id, &p.actor, "", ChangeStatus::Conflicted)
                    .await?;
                changes::insert_edit(
                    &mut *tx,
                    vctx_core::new_id(),
                    change_id,
                    Some(file_id),
                    &node.path,
                    EditKind::Replace,
                    base_version,
                    Some(body),
                )
                .await?;
                tx.commit().await.map_err(crate::err::e)?;
                Err(err)
            }
            Err(other) => Err(other),
        }
    }

    // ---------------------------------------------------------- read / meta

    pub async fn get_node(&self, p: &Principal, id: Id) -> vctx_core::Result<Node> {
        nodes::get_by_id(self.db.pool(), p.workspace_id, id).await
    }

    pub async fn get_node_by_path(&self, p: &Principal, path: &str) -> vctx_core::Result<Node> {
        nodes::get_by_path(self.db.pool(), p.workspace_id, path).await
    }

    pub async fn list_children(&self, p: &Principal, parent: Option<Id>) -> vctx_core::Result<Vec<Node>> {
        nodes::list_children(self.db.pool(), p.workspace_id, parent).await
    }

    pub async fn get_content(&self, p: &Principal, file_id: Id) -> vctx_core::Result<(Node, String)> {
        let node = nodes::get_by_id(self.db.pool(), p.workspace_id, file_id).await?;
        if node.kind != NodeKind::File {
            return Err(Error::Invalid("target is a folder".into()));
        }
        let (_, body) = nodes::get_version(self.db.pool(), file_id, None).await?;
        Ok((node, body))
    }

    pub async fn get_history(
        &self,
        p: &Principal,
        file_id: Id,
    ) -> vctx_core::Result<Vec<(i32, String, chrono::DateTime<chrono::Utc>)>> {
        // verify visibility first
        nodes::get_by_id(self.db.pool(), p.workspace_id, file_id).await?;
        let rows = sqlx::query(
            "SELECT version, sha256, created_at FROM file_content WHERE node_id = $1 ORDER BY version DESC",
        )
        .bind(file_id)
        .fetch_all(self.db.pool())
        .await
        .map_err(crate::err::e)?;
        Ok(rows
            .into_iter()
            .map(|r| {
                (
                    r.try_get::<i32, _>("version").unwrap_or_default(),
                    r.try_get::<String, _>("sha256").unwrap_or_default(),
                    r.try_get::<chrono::DateTime<chrono::Utc>, _>("created_at")
                        .unwrap_or_default(),
                )
            })
            .collect())
    }

    /// Exactly one selector per call (the reference product contract): rename XOR move XOR
    /// protect. Two or zero is rejected, never resolved by precedence.
    pub async fn update_node(
        &self,
        p: &Principal,
        id: Id,
        name: Option<&str>,
        parent_id: Option<Option<Id>>,
        protected: Option<bool>,
    ) -> vctx_core::Result<Node> {
        let chosen = [name.is_some(), parent_id.is_some(), protected.is_some()]
            .iter()
            .filter(|b| **b)
            .count();
        if chosen != 1 {
            return Err(Error::Invalid(
                "send exactly one of name / parentId / protected".into(),
            ));
        }
        let mut tx = self.db.pool().begin().await.map_err(crate::err::e)?;
        nodes::get_by_id(&mut *tx, p.workspace_id, id).await?; // visibility + existence

        if let Some(new_name) = name {
            nodes::rename(&mut *tx, id, new_name).await?;
        } else if let Some(new_parent) = parent_id {
            if let Some(np) = new_parent {
                if nodes::is_within(&mut *tx, id, np).await? {
                    return Err(Error::Invalid("cannot move a folder into itself".into()));
                }
                let parent = nodes::get_by_id(&mut *tx, p.workspace_id, np).await?;
                if parent.kind != NodeKind::Folder {
                    return Err(Error::Invalid("new parent is not a folder".into()));
                }
            }
            nodes::set_parent(&mut *tx, id, new_parent).await?;
        } else if let Some(flag) = protected {
            nodes::set_protected(&mut *tx, id, flag).await?;
        }

        let node = nodes::get_by_id(&mut *tx, p.workspace_id, id).await?;
        tx.commit().await.map_err(crate::err::e)?;
        Ok(node)
    }

    pub async fn delete(&self, p: &Principal, id: Id, recursive: bool) -> vctx_core::Result<()> {
        let mut tx = self.db.pool().begin().await.map_err(crate::err::e)?;
        let node = nodes::get_by_id(&mut *tx, p.workspace_id, id).await?;
        if node.protected {
            return Err(Error::Conflict("file or folder is protected".into()));
        }
        if node.kind == NodeKind::Folder && !recursive && nodes::count_live_children(&mut *tx, id).await? > 0 {
            return Err(Error::Conflict("folder is not empty; send recursive=true".into()));
        }
        if recursive {
            let ids = live_subtree_ids(&mut tx, id).await?;
            nodes::soft_delete(&mut *tx, id, true).await?;
            for nid in ids {
                index::remove_passages(&mut *tx, nid).await?;
            }
        } else {
            nodes::soft_delete(&mut *tx, id, false).await?;
            if node.kind == NodeKind::File {
                index::remove_passages(&mut *tx, id).await?;
            }
        }
        tx.commit().await.map_err(crate::err::e)?;
        Ok(())
    }

    // --------------------------------------------------------------- changes

    pub async fn propose_change(
        &self,
        p: &Principal,
        note: &str,
        edits: Vec<EditInput>,
    ) -> vctx_core::Result<Change> {
        if edits.is_empty() {
            return Err(Error::Invalid("a change needs at least one edit".into()));
        }
        let mut tx = self.db.pool().begin().await.map_err(crate::err::e)?;
        let change_id = vctx_core::new_id();
        changes::insert(&mut *tx, change_id, p.workspace_id, &p.actor, note, ChangeStatus::AwaitingReviewer)
            .await?;
        for e in edits {
            changes::insert_edit(
                &mut *tx,
                vctx_core::new_id(),
                change_id,
                e.node_id,
                &e.target_path,
                e.kind,
                e.base_version,
                e.proposed_body.as_deref(),
            )
            .await?;
        }
        let (change, _) = changes::get_with_edits(&mut *tx, p.workspace_id, change_id).await?;
        tx.commit().await.map_err(crate::err::e)?;
        Ok(change)
    }

    pub async fn list_changes(&self, p: &Principal, status: Option<ChangeStatus>) -> vctx_core::Result<Vec<Change>> {
        changes::list(self.db.pool(), p.workspace_id, status).await
    }

    pub async fn get_change(&self, p: &Principal, id: Id) -> vctx_core::Result<(Change, Vec<Edit>)> {
        let mut conn = self.db.pool().acquire().await.map_err(crate::err::e)?;
        changes::get_with_edits(&mut *conn, p.workspace_id, id).await
    }

    /// Accept: apply every edit atomically. Accepting *is* the review for
    /// protected files. Any conflict rolls the whole change back to
    /// `conflicted`, live files unchanged.
    pub async fn accept_change(&self, p: &Principal, id: Id) -> vctx_core::Result<Change> {
        let mut tx = self.db.pool().begin().await.map_err(crate::err::e)?;
        let (change, edits) = changes::get_with_edits(&mut *tx, p.workspace_id, id).await?;
        match change.status {
            ChangeStatus::AwaitingReviewer | ChangeStatus::Conflicted => {}
            other => {
                return Err(Error::Conflict(format!(
                    "change is already `{}`",
                    other.as_str()
                )))
            }
        }
        for edit in &edits {
            if let Err(err) = apply_edit(&mut tx, p.workspace_id, self.embedder(), edit).await {
                drop(tx);
                let mut tx = self.db.pool().begin().await.map_err(crate::err::e)?;
                if matches!(err, Error::MergeConflict { .. }) {
                    changes::set_status(&mut *tx, id, ChangeStatus::Conflicted, Some("merge conflict")).await?;
                    tx.commit().await.map_err(crate::err::e)?;
                }
                return Err(err);
            }
        }
        changes::set_status(&mut *tx, id, ChangeStatus::Applied, None).await?;
        let (change, _) = changes::get_with_edits(&mut *tx, p.workspace_id, id).await?;
        tx.commit().await.map_err(crate::err::e)?;
        tracing::info!(change = %id, actor = %p.actor, "change accepted");
        Ok(change)
    }

    pub async fn reject_change(&self, p: &Principal, id: Id, reason: Option<&str>) -> vctx_core::Result<Change> {
        let mut tx = self.db.pool().begin().await.map_err(crate::err::e)?;
        let (change, _) = changes::get_with_edits(&mut *tx, p.workspace_id, id).await?;
        match change.status {
            ChangeStatus::AwaitingReviewer | ChangeStatus::Conflicted => {}
            other => {
                return Err(Error::Conflict(format!(
                    "change is already `{}`",
                    other.as_str()
                )))
            }
        }
        changes::set_status(&mut *tx, id, ChangeStatus::Rejected, reason).await?;
        let (change, _) = changes::get_with_edits(&mut *tx, p.workspace_id, id).await?;
        tx.commit().await.map_err(crate::err::e)?;
        Ok(change)
    }

    // ---------------------------------------------------------------- search

    pub async fn search(
        &self,
        p: &Principal,
        mode: SearchMode,
        query: &str,
        scope: Option<&str>,
        limit: usize,
    ) -> vctx_core::Result<Vec<SearchHit>> {
        let req = SearchRequest { mode, query, scope, limit };
        search::search(&self.db, p, &req, self.embedder()).await
    }

    pub async fn reindex(&self, p: &Principal) -> vctx_core::Result<u64> {
        let mut tx = self.db.pool().begin().await.map_err(crate::err::e)?;
        let n = index::reindex_workspace(&mut *tx, p.workspace_id, self.embedder()).await?;
        tx.commit().await.map_err(crate::err::e)?;
        Ok(n)
    }
}

/// Outcome of a content write: applied now, or parked for review.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase", tag = "outcome")]
pub enum WriteOutcome {
    Applied { change: Change, node: Node },
    PendingReview(Change),
}

// -------------------------------------------------------------- apply/edit

/// Apply one edit inside an open transaction. Returns the affected node id.
async fn apply_edit(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    ws: Id,
    embedder: &dyn Embedder,
    edit: &Edit,
) -> vctx_core::Result<Option<Id>> {
    match edit.kind {
        EditKind::Create => {
            let path = edit.target_path.trim_matches('/');
            let segments = nodes::split_path(path);
            let Some(name) = segments.last().copied() else {
                return Err(Error::Invalid("empty file path in edit".into()));
            };
            let parent_path = segments[..segments.len() - 1].join("/");
            let parent = if parent_path.is_empty() {
                None
            } else {
                Some(nodes::ensure_folder_chain(&mut **tx, ws, &parent_path).await?)
            };
            if sibling_exists(&mut *tx, ws, parent.as_ref().map(|n| n.id), name).await? {
                return Err(Error::Conflict(format!("`{path}` already exists")));
            }
            let node_id = nodes::insert(&mut **tx, ws, NodeKind::File, name, parent.map(|n| n.id)).await?;
            nodes::insert_version(&mut **tx, node_id, 1, edit.proposed_body.as_deref().unwrap_or(""), edit.change_id)
                .await?;
            changes::update_edit_node(&mut **tx, edit.id, node_id).await?;
            index::sync_file(&mut **tx, ws, node_id, edit.proposed_body.as_deref().unwrap_or(""), embedder)
                .await?;
            Ok(Some(node_id))
        }
        EditKind::Replace => {
            let file_id = edit
                .node_id
                .ok_or_else(|| Error::Invalid("replace edit needs nodeId".into()))?;
            let node = nodes::get_by_id(&mut **tx, ws, file_id).await?;
            let head = nodes::lock_node(&mut **tx, file_id).await?;
            let proposed = edit.proposed_body.clone().unwrap_or_default();

            let new_body = match edit.base_version {
                Some(b) if b != head => {
                    // Stale base: three-way merge base → (live, proposed).
                    let (_, base_body) = nodes::get_version(&mut **tx, file_id, Some(b)).await?;
                    let (_, live_body) = nodes::get_version(&mut **tx, file_id, Some(head)).await?;
                    three_way(&base_body, &live_body, &proposed)
                        .map_err(|err| with_path(err, &node.path))?
                }
                _ => proposed,
            };

            nodes::insert_version(&mut **tx, file_id, head + 1, &new_body, edit.change_id).await?;
            index::sync_file(&mut **tx, ws, file_id, &new_body, embedder).await?;
            Ok(Some(file_id))
        }
        EditKind::Delete => {
            let file_id = edit
                .node_id
                .ok_or_else(|| Error::Invalid("delete edit needs nodeId".into()))?;
            nodes::get_by_id(&mut **tx, ws, file_id).await?;
            nodes::lock_node(&mut **tx, file_id).await?;
            nodes::soft_delete(&mut **tx, file_id, false).await?;
            index::remove_passages(&mut **tx, file_id).await?;
            Ok(Some(file_id))
        }
    }
}

async fn sibling_exists(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    ws: Id,
    parent: Option<Id>,
    name: &str,
) -> vctx_core::Result<bool> {
    let row = sqlx::query(
        "SELECT EXISTS (SELECT 1 FROM node WHERE workspace_id = $1 AND parent_id IS NOT DISTINCT FROM $2 \
         AND name = $3 AND deleted_at IS NULL) AS hit",
    )
    .bind(ws)
    .bind(parent)
    .bind(name)
    .fetch_one(&mut **tx)
    .await
    .map_err(crate::err::e)?;
    Ok(row.try_get::<bool, _>("hit").map_err(crate::err::e)?)
}

async fn live_subtree_ids(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: Id,
) -> vctx_core::Result<Vec<Id>> {
    let rows = sqlx::query(
        "WITH RECURSIVE down AS ( \
           SELECT id FROM node WHERE id = $1 AND deleted_at IS NULL \
           UNION ALL \
           SELECT c.id FROM node c JOIN down d ON c.parent_id = d.id WHERE c.deleted_at IS NULL \
         ) SELECT id FROM down",
    )
    .bind(id)
    .fetch_all(&mut **tx)
    .await
    .map_err(crate::err::e)?;
    Ok(rows.iter().map(|r| r.try_get::<Id, _>("id").unwrap_or_default()).collect())
}
