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
    Change, ChangeStatus, Edit, EditKind, EditResolution, Error, FileHit, Id, InitRequest,
    InitResponse, Level, Node, NodeKind, Principal, PrincipalKind, SearchHit, SearchMode,
};

use crate::acl;
use crate::changes;
use crate::index;
use crate::keys;
use crate::nodes;
use crate::pool::Db;
use crate::search::{self, SearchRequest};
use crate::sources;
use crate::users;
use vctx_core::embed::Embedder;
use vctx_core::expand::{NoExpander, QueryExpander};
use vctx_core::skill::{self, SkillMeta};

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
    expander: Arc<dyn QueryExpander>,
    people_reader_group: Option<Arc<str>>,
}

impl Services {
    pub fn new(db: Db, embedder: Arc<dyn Embedder>) -> Self {
        Self {
            db,
            embedder,
            expander: Arc::new(NoExpander),
            people_reader_group: None,
        }
    }

    /// Opt in to LLM query expansion (hybrid search only). Without this —
    /// the default — search is fully offline and deterministic.
    pub fn with_expander(mut self, expander: Arc<dyn QueryExpander>) -> Self {
        self.expander = expander;
        self
    }

    pub fn with_people_reader_group(mut self, group: Option<Arc<str>>) -> Self {
        self.people_reader_group = group;
        self
    }

    pub fn embedder(&self) -> &dyn Embedder {
        self.embedder.as_ref()
    }

    /// Pool access for middleware (key lookup). Storage-level use stays in
    /// this crate's modules.
    pub fn db_pool(&self) -> &sqlx::PgPool {
        self.db.pool()
    }

    // ------------------------------------------------------------------- acl
    //
    // Enforcement lives here, at the single seam every transport passes
    // through — REST, MCP and CLI cannot diverge. Reads that fail the Read
    // level *hide* the target (NotFound, no existence leak); writes that
    // fail a required level say Forbidden.

    /// Workspace baseline for the acting principal (absent row ⇒ Full/owner).
    async fn baseline(&self, p: &Principal) -> vctx_core::Result<Level> {
        let mut conn = self.db.pool().acquire().await.map_err(crate::err::e)?;
        acl::baseline(&mut conn, p.workspace_id, p.kind.as_str(), p.key_id).await
    }

    /// Effective access level of the acting key on a node.
    async fn level(&self, p: &Principal, node_id: Id) -> vctx_core::Result<Level> {
        let mut conn = self.db.pool().acquire().await.map_err(crate::err::e)?;
        acl::effective(
            &mut conn,
            p.workspace_id,
            p.kind.as_str(),
            p.key_id,
            node_id,
        )
        .await
    }

    /// Require `min` on an existing node.
    async fn require(
        &self,
        p: &Principal,
        node_id: Id,
        min: Level,
        path: &str,
    ) -> vctx_core::Result<()> {
        let level = self.level(p, node_id).await?;
        acl::guard(level, path, min)
    }

    /// Require `min` to *create* under `parent_path` (folders may not exist
    /// yet): full/edit baseline passes anywhere; otherwise the deepest
    /// existing ancestor must carry the level, which covers the newly
    /// created chain below it because grants widen downward.
    async fn require_create(
        &self,
        p: &Principal,
        min: Level,
        parent_path: &str,
    ) -> vctx_core::Result<()> {
        let base = self.baseline(p).await?;
        if base >= min {
            return Ok(());
        }
        let shown = if parent_path.is_empty() {
            "/"
        } else {
            parent_path
        };
        let segs = nodes::split_path(parent_path);
        for i in (0..segs.len()).rev() {
            let prefix = segs[..=i].join("/");
            if let Ok(anc) = nodes::get_by_path(self.db.pool(), p.workspace_id, &prefix).await {
                if anc.kind != NodeKind::Folder {
                    break; // a file is in the way; the create fails later anyway
                }
                let level = self.level(p, anc.id).await?;
                return acl::guard(level, &prefix, min);
            }
        }
        acl::guard(base, shown, min)
    }

    /// Admin-grade gate: exact Full baseline (key creation, reindex).
    async fn require_owner(&self, p: &Principal, what: &str) -> vctx_core::Result<()> {
        if self.baseline(p).await? == Level::Full {
            Ok(())
        } else {
            Err(Error::Forbidden(format!(
                "`{}` requires full workspace access",
                what
            )))
        }
    }

    async fn require_people_read(&self, p: &Principal, what: &str) -> vctx_core::Result<()> {
        if p.kind == PrincipalKind::User {
            if let Some(allowed) = &self.people_reader_group {
                let groups = users::group_names(self.db.pool(), p.workspace_id, &p.groups).await?;
                if groups.iter().any(|name| name == allowed.as_ref()) {
                    return Ok(());
                }
            }
        }
        self.require_owner(p, what).await
    }

    // ------------------------------------------------------------ bootstrap

    pub async fn init_first_workspace(&self, req: &InitRequest) -> vctx_core::Result<InitResponse> {
        let mut tx = self.db.pool().begin().await.map_err(crate::err::e)?;
        let resp = keys::bootstrap_first(&mut tx, req).await?;
        tx.commit().await.map_err(crate::err::e)?;
        Ok(resp)
    }

    pub async fn create_api_key(
        &self,
        p: &Principal,
        name: &str,
    ) -> vctx_core::Result<(Id, String)> {
        self.require_owner(p, "creating API keys").await?;
        keys::create_key(self.db.pool(), p.workspace_id, name).await
    }

    // ACL management --------------------------------------------------------

    /// Grant `level` on a node subtree (`node_id = None` sets the workspace
    /// baseline). Requires Full baseline — only owners delegate access.
    pub async fn grant_access(
        &self,
        p: &Principal,
        key_id: Id,
        node_id: Option<Id>,
        level: Level,
    ) -> vctx_core::Result<()> {
        self.grant_principal(p, PrincipalKind::ApiKey.as_str(), key_id, node_id, level)
            .await
    }

    /// Grant on any principal namespace (`api_key|user|group`). Governance
    /// is the same owner gate — one rule, every principal kind.
    pub async fn grant_principal(
        &self,
        p: &Principal,
        ptype: &str,
        key_id: Id,
        node_id: Option<Id>,
        level: Level,
    ) -> vctx_core::Result<()> {
        if !matches!(ptype, "api_key" | "user" | "group") {
            return Err(Error::Invalid(
                "grants address api_key|user|group principals".into(),
            ));
        }
        self.require_owner(p, "granting access").await?;
        let mut tx = self.db.pool().begin().await.map_err(crate::err::e)?;
        if let Some(nid) = node_id {
            let node = nodes::get_by_id(&mut *tx, p.workspace_id, nid).await?;
            if node.kind != NodeKind::Folder {
                return Err(Error::Invalid("grants address folders".into()));
            }
        }
        acl::grant(&mut tx, p.workspace_id, ptype, key_id, node_id, level).await?;
        tx.commit().await.map_err(crate::err::e)?;
        tracing::info!(key = %key_id, level = level.as_str(), node = ?node_id, "access granted");
        Ok(())
    }

    /// Remove a direct grant (or the baseline row). The principal reverts
    /// to its default (owner baseline for keys; role baseline for users).
    pub async fn revoke_access(
        &self,
        p: &Principal,
        key_id: Id,
        node_id: Option<Id>,
    ) -> vctx_core::Result<bool> {
        self.revoke_principal(p, PrincipalKind::ApiKey.as_str(), key_id, node_id)
            .await
    }

    pub async fn revoke_principal(
        &self,
        p: &Principal,
        ptype: &str,
        key_id: Id,
        node_id: Option<Id>,
    ) -> vctx_core::Result<bool> {
        self.require_owner(p, "revoking access").await?;
        let mut tx = self.db.pool().begin().await.map_err(crate::err::e)?;
        let removed = acl::revoke(&mut tx, ptype, key_id, node_id).await?;
        tx.commit().await.map_err(crate::err::e)?;
        Ok(removed)
    }

    /// Everything a principal can see: baseline + direct grants with paths.
    pub async fn list_access(
        &self,
        p: &Principal,
        key_id: Id,
    ) -> vctx_core::Result<Vec<(String, String)>> {
        self.list_access_for(p, PrincipalKind::ApiKey.as_str(), key_id)
            .await
    }

    pub async fn list_access_for(
        &self,
        p: &Principal,
        ptype: &str,
        key_id: Id,
    ) -> vctx_core::Result<Vec<(String, String)>> {
        self.require_owner(p, "listing access").await?;
        let mut conn = self.db.pool().acquire().await.map_err(crate::err::e)?;
        acl::list_grants(&mut conn, p.workspace_id, ptype, key_id).await
    }

    // ------------------------------------------------- members, groups, roles

    pub async fn list_members(&self, p: &Principal) -> vctx_core::Result<Vec<users::Member>> {
        self.require_people_read(p, "listing members").await?;
        users::list_members(self.db.pool(), p.workspace_id).await
    }

    /// Pre-provision a member (matched/linked at first OIDC login by
    /// subject, else email) or update the role of an existing one.
    pub async fn add_member(
        &self,
        p: &Principal,
        subject: Option<&str>,
        email: Option<&str>,
        display: Option<&str>,
        role: &str,
    ) -> vctx_core::Result<Id> {
        self.require_owner(p, "managing members").await?;
        users::add_member(
            self.db.pool(),
            p.workspace_id,
            subject,
            email,
            display,
            role,
        )
        .await
    }

    /// Change a role, refusing to strand the workspace without an owner.
    pub async fn set_member_role(
        &self,
        p: &Principal,
        user_id: Id,
        role: &str,
    ) -> vctx_core::Result<bool> {
        self.require_owner(p, "managing members").await?;
        if role != "owner" && self.is_last_owner(p.workspace_id, user_id).await? {
            return Err(Error::Conflict(
                "refusing to demote the last owner user".into(),
            ));
        }
        users::set_role(self.db.pool(), p.workspace_id, user_id, role).await
    }

    pub async fn remove_member(&self, p: &Principal, user_id: Id) -> vctx_core::Result<bool> {
        self.require_owner(p, "managing members").await?;
        if self.is_last_owner(p.workspace_id, user_id).await? {
            return Err(Error::Conflict(
                "refusing to remove the last owner user".into(),
            ));
        }
        users::remove_member(self.db.pool(), p.workspace_id, user_id).await
    }

    async fn is_last_owner(&self, ws: Id, user_id: Id) -> vctx_core::Result<bool> {
        let rows = users::list_members_raw(self.db.pool(), ws).await?;
        let owners: Vec<Id> = rows
            .iter()
            .filter(|m| m.role == "owner")
            .map(|m| m.user_id)
            .collect();
        Ok(owners.len() == 1 && owners[0] == user_id)
    }

    pub async fn list_groups(&self, p: &Principal) -> vctx_core::Result<Vec<users::Group>> {
        self.require_people_read(p, "listing groups").await?;
        users::list_groups(self.db.pool(), p.workspace_id).await
    }

    /// Register the exact IdP path without granting access or enrolling members.
    pub async fn register_group(&self, p: &Principal, name: &str) -> vctx_core::Result<Id> {
        self.require_owner(p, "registering groups").await?;
        if name.len() > 200
            || name.chars().any(char::is_control)
            || !name.strip_prefix('/').is_some_and(|path| {
                path.split('/').all(|segment| {
                    !segment.is_empty()
                        && segment.trim() == segment
                        && !matches!(segment, "." | "..")
                })
            })
        {
            return Err(Error::Invalid("supply an exact, full IdP group path".into()));
        }
        users::ensure_group(self.db.pool(), p.workspace_id, name).await
    }

    pub async fn get_baselines(&self, p: &Principal) -> vctx_core::Result<(Level, Level)> {
        self.require_owner(p, "reading workspace settings").await?;
        users::baselines(self.db.pool(), p.workspace_id).await
    }

    pub async fn set_baselines(
        &self,
        p: &Principal,
        admin: Level,
        member: Level,
    ) -> vctx_core::Result<()> {
        self.require_owner(p, "changing workspace settings").await?;
        users::set_baselines(self.db.pool(), p.workspace_id, admin, member).await
    }

    /// Role of the acting principal when it is a user (None for keys).
    pub async fn actor_role(&self, p: &Principal) -> vctx_core::Result<Option<String>> {
        if p.kind != PrincipalKind::User {
            return Ok(None);
        }
        users::get_role(self.db.pool(), p.workspace_id, p.key_id).await
    }

    // ------------------------------------------------------------------ tree

    pub async fn create_folder(&self, p: &Principal, path: &str) -> vctx_core::Result<Node> {
        // The chain is created *below* the deepest existing ancestor.
        let segs = nodes::split_path(path);
        let ancestor_path = if segs.len() > 1 {
            segs[..segs.len() - 1].join("/")
        } else {
            String::new()
        };
        self.require_create(p, Level::Edit, &ancestor_path).await?;
        let mut tx = self.db.pool().begin().await.map_err(crate::err::e)?;
        let node = nodes::ensure_folder_chain(&mut tx, p.workspace_id, path).await?;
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

        // Must be allowed to create inside the (possibly to-be-created) parent.
        self.require_create(p, Level::Edit, &parent_path).await?;

        // Collision check on the live tree.
        let parent = if parent_path.is_empty() {
            None
        } else {
            Some(nodes::ensure_folder_chain(tx, p.workspace_id, &parent_path).await?)
        };
        if sibling_exists(
            &mut *tx,
            p.workspace_id,
            parent.as_ref().map(|n| n.id),
            name,
        )
        .await?
        {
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
            let node = nodes::get_by_id(
                &mut **tx,
                p.workspace_id,
                node_id.expect("create yields id"),
            )
            .await?;
            return Ok((
                changes::get_with_edits(tx, p.workspace_id, change_id)
                    .await?
                    .0,
                Some(node),
            ));
        }
        Ok((
            changes::get_with_edits(tx, p.workspace_id, change_id)
                .await?
                .0,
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
        self.require(p, file_id, Level::Edit, &node.path).await?;
        let change_id = vctx_core::new_id();
        // Protection is subtree-wide (`is_protected` walks ancestors): a
        // replace inside a protected folder parks exactly like a create.
        let status = if nodes::is_protected(&mut *tx, file_id).await? {
            ChangeStatus::AwaitingReviewer
        } else {
            ChangeStatus::Applied
        };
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
            let (change, _) = changes::get_with_edits(&mut tx, p.workspace_id, change_id).await?;
            tx.commit().await.map_err(crate::err::e)?;
            return Ok(WriteOutcome::PendingReview(change));
        }

        match apply_edit(&mut tx, p.workspace_id, self.embedder(), &edit).await {
            Ok(_) => {
                let (change, _) =
                    changes::get_with_edits(&mut tx, p.workspace_id, change_id).await?;
                let node = nodes::get_by_id(&mut *tx, p.workspace_id, file_id).await?;
                tx.commit().await.map_err(crate::err::e)?;
                Ok(WriteOutcome::Applied { change, node })
            }
            Err(err @ Error::MergeConflict { .. }) => {
                drop(tx);
                // Live content untouched; the proposal survives as conflicted
                // and the marked-up merge from `err` goes to the client.
                let mut tx = self.db.pool().begin().await.map_err(crate::err::e)?;
                changes::insert(
                    &mut *tx,
                    change_id,
                    p.workspace_id,
                    &p.actor,
                    "",
                    ChangeStatus::Conflicted,
                )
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
        let node = nodes::get_by_id(self.db.pool(), p.workspace_id, id).await?;
        // Too little access and the node simply is not there.
        self.require(p, id, Level::Read, &node.path).await?;
        Ok(node)
    }

    pub async fn get_node_by_path(&self, p: &Principal, path: &str) -> vctx_core::Result<Node> {
        let node = nodes::get_by_path(self.db.pool(), p.workspace_id, path).await?;
        self.require(p, node.id, Level::Read, &node.path).await?;
        Ok(node)
    }

    pub async fn list_children(
        &self,
        p: &Principal,
        parent: Option<Id>,
    ) -> vctx_core::Result<Vec<Node>> {
        if let Some(pid) = parent {
            let folder = nodes::get_by_id(self.db.pool(), p.workspace_id, pid).await?;
            self.require_browse(p, &folder).await?;
        }
        let read_all = self.baseline(p).await? >= Level::Read;
        nodes::list_children(
            self.db.pool(),
            p.workspace_id,
            p.kind.as_str(),
            p.key_id,
            read_all,
            parent,
        )
        .await
    }

    /// One page of a folder listing. `limit` is the caller's page size;
    /// `after` is the keyset position from the previous page's cursor.
    pub async fn list_children_page(
        &self,
        p: &Principal,
        parent: Option<Id>,
        after: Option<vctx_core::page::NodeCursor>,
        limit: i64,
    ) -> vctx_core::Result<vctx_core::page::Page<Node>> {
        if let Some(pid) = parent {
            let folder = nodes::get_by_id(self.db.pool(), p.workspace_id, pid).await?;
            self.require_browse(p, &folder).await?;
        }
        let read_all = self.baseline(p).await? >= Level::Read;
        let rows = nodes::list_children_page(
            self.db.pool(),
            p.workspace_id,
            p.kind.as_str(),
            p.key_id,
            read_all,
            parent,
            after.as_ref(),
            limit + 1,
        )
        .await?;
        Ok(vctx_core::page::page_from_probe(
            rows,
            limit as usize,
            |n| {
                vctx_core::page::encode_cursor(&vctx_core::page::NodeCursor {
                    kind: n.kind.as_str().to_string(),
                    name: n.name.to_lowercase(),
                    id: n.id,
                })
            },
        ))
    }

    /// Resolve a navigation folder without granting access to its contents.
    pub async fn browse_folder_by_path(&self, p: &Principal, path: &str) -> vctx_core::Result<Node> {
        let folder = nodes::get_by_path(self.db.pool(), p.workspace_id, path).await?;
        self.require_browse(p, &folder).await?;
        Ok(folder)
    }

    async fn require_browse(&self, p: &Principal, folder: &Node) -> vctx_core::Result<()> {
        match self.require(p, folder.id, Level::Read, &folder.path).await {
            Err(Error::NotFound { .. }) if folder.kind == NodeKind::Folder => {
                if nodes::can_navigate(
                    self.db.pool(), p.workspace_id, p.kind.as_str(), p.key_id, folder.id,
                )
                .await?
                {
                    Ok(())
                } else {
                    Err(Error::NotFound { what: format!("`{}`", folder.path) })
                }
            }
            result => result,
        }
    }

    pub async fn get_content(
        &self,
        p: &Principal,
        file_id: Id,
    ) -> vctx_core::Result<(Node, String)> {
        let node = self.get_node(p, file_id).await?;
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
        // verify visibility first (hides files the key may not read)
        self.get_node(p, file_id).await?;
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

    /// Rename an unprotected file in place, keeping its ID and content history.
    pub async fn rename_file(
        &self,
        p: &Principal,
        id: Id,
        new_name: &str,
    ) -> vctx_core::Result<Node> {
        if new_name.is_empty()
            || new_name.trim() != new_name
            || matches!(new_name, "." | "..")
            || new_name.contains(['/', '\\'])
            || new_name.chars().any(char::is_control)
        {
            return Err(Error::Invalid("new name must be a single filename".into()));
        }
        let mut tx = self.db.pool().begin().await.map_err(crate::err::e)?;
        let node = nodes::get_by_id(&mut *tx, p.workspace_id, id).await?;
        self.require(p, id, Level::Edit, &node.path).await?;
        if node.kind != NodeKind::File {
            return Err(Error::Invalid("only files can be renamed by this operation".into()));
        }
        if nodes::is_protected(&mut *tx, id).await? {
            return Err(Error::Conflict("file or folder is protected; rename not applied".into()));
        }
        if node.name == new_name {
            return Ok(node);
        }
        nodes::rename(&mut *tx, id, new_name).await?;
        let node = nodes::get_by_id(&mut *tx, p.workspace_id, id).await?;
        tx.commit().await.map_err(crate::err::e)?;
        Ok(node)
    }

    /// Exactly one selector per call: rename XOR move XOR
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
        let node = nodes::get_by_id(&mut *tx, p.workspace_id, id).await?; // visibility + existence

        // Protecting is governance: Full. Renaming/moving: Edit here…
        let min = if protected.is_some() {
            Level::Full
        } else {
            Level::Edit
        };
        self.require(p, id, min, &node.path).await?;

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
                // …and Edit at the destination, or the subtree escapes its grant.
                self.require(p, np, Level::Edit, &parent.path).await?;
            } else {
                // Moving to the workspace root leaves the granted subtree unless
                // the baseline itself allows writing at root.
                self.require_create(p, Level::Edit, "").await?;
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
        self.require(p, id, Level::Edit, &node.path).await?;
        if nodes::is_protected(&mut *tx, id).await? {
            return Err(Error::Conflict("file or folder is protected".into()));
        }
        if node.kind == NodeKind::Folder
            && !recursive
            && nodes::count_live_children(&mut *tx, id).await? > 0
        {
            return Err(Error::Conflict(
                "folder is not empty; send recursive=true".into(),
            ));
        }
        if recursive {
            let ids = live_subtree_ids(&mut tx, id).await?;
            nodes::soft_delete(&mut *tx, id, true).await?;
            for nid in ids {
                index::remove_passages(&mut tx, nid).await?;
            }
        } else {
            nodes::soft_delete(&mut *tx, id, false).await?;
            if node.kind == NodeKind::File {
                index::remove_passages(&mut tx, id).await?;
            }
        }
        tx.commit().await.map_err(crate::err::e)?;
        Ok(())
    }

    // --------------------------------------------------------------- changes

    /// Gate a batch of edits: create needs `min` on the (deepest existing)
    /// parent; replace/delete need `min` on the target itself.
    async fn gate_edits(
        &self,
        p: &Principal,
        edits: &[EditInput],
        min: Level,
    ) -> vctx_core::Result<()> {
        for e in edits {
            match e.kind {
                EditKind::Create => {
                    let segs = nodes::split_path(e.target_path.trim_matches('/'));
                    let parent = if segs.len() > 1 {
                        segs[..segs.len() - 1].join("/")
                    } else {
                        String::new()
                    };
                    self.require_create(p, min, &parent).await?;
                }
                EditKind::Replace | EditKind::Delete => {
                    let node = match e.node_id {
                        Some(id) => nodes::get_by_id(self.db.pool(), p.workspace_id, id).await?,
                        None => {
                            nodes::get_by_path(self.db.pool(), p.workspace_id, &e.target_path)
                                .await?
                        }
                    };
                    self.require(p, node.id, min, &node.path).await?;
                }
            }
        }
        Ok(())
    }

    /// Same gate for stored edits (accept path): create edits carry no node
    /// id yet, so their parent subtree carries the check.
    async fn gate_stored_edits(
        &self,
        p: &Principal,
        edits: &[Edit],
        min: Level,
    ) -> vctx_core::Result<()> {
        let inputs: Vec<EditInput> = edits
            .iter()
            .map(|e| EditInput {
                kind: e.kind,
                target_path: e.target_path.clone(),
                node_id: e.node_id,
                base_version: e.base_version,
                proposed_body: e.proposed_body.clone(),
            })
            .collect();
        self.gate_edits(p, &inputs, min).await
    }

    /// A key with baseline `none` and no grants sees no workspace-level
    /// review history at all.
    async fn require_review_visible(&self, p: &Principal) -> vctx_core::Result<()> {
        if self.baseline(p).await? >= Level::Read {
            return Ok(());
        }
        let mut conn = self.db.pool().acquire().await.map_err(crate::err::e)?;
        if acl::has_grants(&mut conn, p.workspace_id, p.kind.as_str(), p.key_id).await? {
            Ok(())
        } else {
            Err(Error::Forbidden("no access to this workspace".into()))
        }
    }

    pub async fn propose_change(
        &self,
        p: &Principal,
        note: &str,
        edits: Vec<EditInput>,
    ) -> vctx_core::Result<Change> {
        if edits.is_empty() {
            return Err(Error::Invalid("a change needs at least one edit".into()));
        }
        // Proposing is a write: Edit on every target, checked up front.
        self.gate_edits(p, &edits, Level::Edit).await?;
        let mut tx = self.db.pool().begin().await.map_err(crate::err::e)?;
        let change_id = vctx_core::new_id();
        changes::insert(
            &mut *tx,
            change_id,
            p.workspace_id,
            &p.actor,
            note,
            ChangeStatus::AwaitingReviewer,
        )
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
        let (change, _) = changes::get_with_edits(&mut tx, p.workspace_id, change_id).await?;
        tx.commit().await.map_err(crate::err::e)?;
        Ok(change)
    }

    pub async fn list_changes(
        &self,
        p: &Principal,
        status: Option<ChangeStatus>,
    ) -> vctx_core::Result<Vec<Change>> {
        self.require_review_visible(p).await?;
        changes::list(self.db.pool(), p.workspace_id, status).await
    }

    /// One page of the change ledger, newest first.
    pub async fn list_changes_page(
        &self,
        p: &Principal,
        status: Option<ChangeStatus>,
        after: Option<vctx_core::page::ChangeCursor>,
        limit: i64,
    ) -> vctx_core::Result<vctx_core::page::Page<Change>> {
        self.require_review_visible(p).await?;
        let rows = changes::list_page(
            self.db.pool(),
            p.workspace_id,
            status,
            after.as_ref(),
            limit + 1,
        )
        .await?;
        Ok(vctx_core::page::page_from_probe(
            rows,
            limit as usize,
            |c| {
                vctx_core::page::encode_cursor(&vctx_core::page::ChangeCursor {
                    ts: c.created_at,
                    id: c.id,
                })
            },
        ))
    }

    pub async fn get_change(
        &self,
        p: &Principal,
        id: Id,
    ) -> vctx_core::Result<(Change, Vec<Edit>)> {
        self.require_review_visible(p).await?;
        let mut conn = self.db.pool().acquire().await.map_err(crate::err::e)?;
        changes::get_with_edits(&mut conn, p.workspace_id, id).await
    }

    /// Accept: apply every edit atomically. Accepting *is* the review for
    /// protected files. Any conflict rolls the whole change back to
    /// `conflicted`, live files unchanged.
    pub async fn accept_change(&self, p: &Principal, id: Id) -> vctx_core::Result<Change> {
        let mut tx = self.db.pool().begin().await.map_err(crate::err::e)?;
        let (change, edits) = changes::get_with_edits(&mut tx, p.workspace_id, id).await?;
        match change.status {
            ChangeStatus::AwaitingReviewer | ChangeStatus::Conflicted => {}
            other => {
                return Err(Error::Conflict(format!(
                    "change is already `{}`",
                    other.as_str()
                )))
            }
        }
        // Accepting applies content: Full on every target.
        self.gate_stored_edits(p, &edits, Level::Full).await?;
        for edit in &edits {
            if let Err(err) = apply_edit(&mut tx, p.workspace_id, self.embedder(), edit).await {
                drop(tx);
                let mut tx = self.db.pool().begin().await.map_err(crate::err::e)?;
                if matches!(err, Error::MergeConflict { .. }) {
                    changes::set_status(
                        &mut *tx,
                        id,
                        ChangeStatus::Conflicted,
                        Some("merge conflict"),
                    )
                    .await?;
                    tx.commit().await.map_err(crate::err::e)?;
                }
                return Err(err);
            }
        }
        changes::set_status(&mut *tx, id, ChangeStatus::Applied, None).await?;
        let all: Vec<Id> = edits.iter().map(|e| e.id).collect();
        changes::set_edit_resolution(&mut tx, &all, EditResolution::Applied).await?;
        let (change, _) = changes::get_with_edits(&mut tx, p.workspace_id, id).await?;
        tx.commit().await.map_err(crate::err::e)?;
        tracing::info!(change = %id, actor = %p.actor, "change accepted");
        Ok(change)
    }

    pub async fn reject_change(
        &self,
        p: &Principal,
        id: Id,
        reason: Option<&str>,
    ) -> vctx_core::Result<Change> {
        let mut tx = self.db.pool().begin().await.map_err(crate::err::e)?;
        let (change, edits) = changes::get_with_edits(&mut tx, p.workspace_id, id).await?;
        match change.status {
            ChangeStatus::AwaitingReviewer | ChangeStatus::Conflicted => {}
            other => {
                return Err(Error::Conflict(format!(
                    "change is already `{}`",
                    other.as_str()
                )))
            }
        }
        self.gate_stored_edits(p, &edits, Level::Full).await?;
        changes::set_status(&mut *tx, id, ChangeStatus::Rejected, reason).await?;
        let all: Vec<Id> = edits.iter().map(|e| e.id).collect();
        changes::set_edit_resolution(&mut tx, &all, EditResolution::Rejected).await?;
        let (change, _) = changes::get_with_edits(&mut tx, p.workspace_id, id).await?;
        tx.commit().await.map_err(crate::err::e)?;
        Ok(change)
    }

    /// Partially resolve a pending change: accept some edits, reject the
    /// rest. The accepted edits run through the *same* apply path as
    /// `accept_change` — three-way merge, protection, indexing — so partial
    /// review is exactly as safe as full review. Every pending edit must be
    /// decided exactly once. If any accepted edit conflicts, the whole
    /// resolve rolls back and the change parks as `conflicted` (decisions
    /// included), mirroring `accept_change`.
    pub async fn resolve_change(
        &self,
        p: &Principal,
        id: Id,
        accept: &[Id],
        reject: &[Id],
        reason: Option<&str>,
    ) -> vctx_core::Result<Change> {
        let mut tx = self.db.pool().begin().await.map_err(crate::err::e)?;
        let (change, edits) = changes::get_with_edits(&mut tx, p.workspace_id, id).await?;
        match change.status {
            ChangeStatus::AwaitingReviewer | ChangeStatus::Conflicted => {}
            other => {
                return Err(Error::Conflict(format!(
                    "change is already `{}`",
                    other.as_str()
                )))
            }
        }
        // Reviewing content — accepted edits write, so Full on every target,
        // exactly like accept and reject.
        self.gate_stored_edits(p, &edits, Level::Full).await?;

        // Decide every pending edit exactly once; settled edits are immutable.
        let pending: Vec<Id> = edits
            .iter()
            .filter(|e| e.resolution == EditResolution::Pending)
            .map(|e| e.id)
            .collect();
        let mut decided = std::collections::HashSet::new();
        for id in accept.iter().chain(reject.iter()) {
            if !edits.iter().any(|e| e.id == *id) {
                return Err(Error::Invalid(format!(
                    "edit {id} is not part of this change"
                )));
            }
            if !pending.contains(id) {
                return Err(Error::Invalid(format!("edit {id} is already decided")));
            }
            if !decided.insert(*id) {
                return Err(Error::Invalid(format!("edit {id} decided twice")));
            }
        }
        if accept.is_empty() && reject.is_empty() {
            return Err(Error::Invalid(
                "a resolve needs at least one accepted or rejected edit".into(),
            ));
        }
        if pending.iter().any(|id| !decided.contains(id)) {
            return Err(Error::Invalid(
                "every pending edit must be accepted or rejected".into(),
            ));
        }

        for edit in edits.iter().filter(|e| accept.contains(&e.id)) {
            if let Err(err) = apply_edit(&mut tx, p.workspace_id, self.embedder(), edit).await {
                drop(tx);
                let mut tx = self.db.pool().begin().await.map_err(crate::err::e)?;
                if matches!(err, Error::MergeConflict { .. }) {
                    changes::set_status(
                        &mut *tx,
                        id,
                        ChangeStatus::Conflicted,
                        Some("partial resolve: merge conflict"),
                    )
                    .await?;
                    tx.commit().await.map_err(crate::err::e)?;
                }
                return Err(err);
            }
        }
        changes::set_edit_resolution(&mut tx, accept, EditResolution::Applied).await?;
        changes::set_edit_resolution(&mut tx, reject, EditResolution::Rejected).await?;

        let final_status = if reject.is_empty() {
            ChangeStatus::Applied
        } else if accept.is_empty() {
            ChangeStatus::Rejected
        } else {
            ChangeStatus::PartiallyApplied
        };
        changes::set_status(&mut *tx, id, final_status, reason).await?;
        let (change, _) = changes::get_with_edits(&mut tx, p.workspace_id, id).await?;
        tx.commit().await.map_err(crate::err::e)?;
        tracing::info!(
            change = %id, actor = %p.actor, accepted = accept.len(), rejected = reject.len(),
            "change partially resolved"
        );
        Ok(change)
    }

    // --------------------------------------------------------------- sources

    /// Register a continuous-update source. Owner action: the caller's Full
    /// baseline authorizes creating the import folder and granting the
    /// source principal its scoped access (none + edit on the target).
    #[allow(clippy::too_many_arguments)]
    pub async fn create_source(
        &self,
        p: &Principal,
        name: &str,
        connector: &str,
        config: &serde_json::Value,
        target_path: &str,
        mode: &str,
        schedule_secs: i32,
    ) -> vctx_core::Result<sources::Source> {
        self.require_owner(p, "creating sources").await?;
        if mode != "mirror" {
            return Err(Error::Invalid(format!(
                "sync mode `{mode}` is not implemented yet (only `mirror`)"
            )));
        }
        let target = nodes::split_path(target_path.trim_matches('/')).join("/");
        if target.is_empty() {
            return Err(Error::Invalid(
                "targetPath must be a folder inside the workspace".into(),
            ));
        }
        let id = vctx_core::new_id();
        let mut tx = self.db.pool().begin().await.map_err(crate::err::e)?;
        let folder = nodes::ensure_folder_chain(&mut tx, p.workspace_id, &target).await?;
        let src = sources::insert(
            &mut tx,
            id,
            p.workspace_id,
            name,
            connector,
            config,
            &target,
            mode,
            schedule_secs,
            folder.id,
        )
        .await?;
        tx.commit().await.map_err(crate::err::e)?;
        tracing::info!(source = %id, connector, target, "source registered");
        Ok(src)
    }

    pub async fn list_sources(&self, p: &Principal) -> vctx_core::Result<Vec<sources::Source>> {
        self.require_review_visible(p).await?;
        sources::list(self.db.pool(), p.workspace_id).await
    }

    /// Owner-gated fetch used by the manual sync endpoint (a run executes
    /// as the source's own principal, so the *trigger* is the privileged
    /// act).
    pub async fn get_source(&self, p: &Principal, id: Id) -> vctx_core::Result<sources::Source> {
        self.require_owner(p, "running syncs").await?;
        sources::get_by_id(self.db.pool(), p.workspace_id, id).await
    }

    pub async fn delete_source(&self, p: &Principal, id: Id) -> vctx_core::Result<()> {
        self.require_owner(p, "deleting sources").await?;
        let mut tx = self.db.pool().begin().await.map_err(crate::err::e)?;
        sources::delete(&mut tx, p.workspace_id, id).await?;
        tx.commit().await.map_err(crate::err::e)?;
        Ok(())
    }

    /// The principal a sync run acts as. It has exactly: baseline `none` +
    /// `edit` on the target folder — so imports respect the tree, protection
    /// parks them, and nothing else is writable. (Note: list/search
    /// visibility filtering is for api-key principals; sources only ever
    /// write through their target subtree.)
    pub fn source_principal(ws: Id, src: &sources::Source) -> Principal {
        Principal {
            workspace_id: ws,
            key_id: src.id,
            actor: format!("source:{}", src.name),
            kind: PrincipalKind::Source,
            groups: Vec::new(),
        }
    }

    pub async fn record_source_run(
        &self,
        id: Id,
        cursor: &str,
        status: &str,
    ) -> vctx_core::Result<()> {
        sources::record_run(self.db.pool(), id, cursor, status).await
    }

    // ------------------------------------------------------------------ git

    /// The principal the git importer acts as: baseline `edit` (granted at
    /// enable time), so pushed content goes through the same protection
    /// gates as any other writer.
    pub fn git_principal(ws: Id, import_principal: Id) -> Principal {
        Principal {
            workspace_id: ws,
            key_id: import_principal,
            actor: "git".into(),
            kind: PrincipalKind::Git,
            groups: Vec::new(),
        }
    }

    /// Public owner gate for engines the transports delegate to (git sync).
    pub async fn require_full(&self, p: &Principal, what: &str) -> vctx_core::Result<()> {
        self.require_owner(p, what).await
    }

    /// Park a git import that truly conflicts with live content: the
    /// change row exists for a human to review, live files are untouched.
    /// Mirrors what the apply path does for conflicted direct writes.
    pub async fn park_import_conflict(
        &self,
        p: &Principal,
        note: &str,
        node_id: Id,
        target_path: &str,
        base_version: Option<i32>,
        body: &str,
    ) -> vctx_core::Result<Change> {
        let mut tx = self.db.pool().begin().await.map_err(crate::err::e)?;
        let change_id = vctx_core::new_id();
        changes::insert_with_reason(
            &mut *tx,
            change_id,
            p.workspace_id,
            &p.actor,
            note,
            ChangeStatus::Conflicted,
            Some("git import conflicts with live content"),
        )
        .await?;
        changes::insert_edit(
            &mut *tx,
            vctx_core::new_id(),
            change_id,
            Some(node_id),
            target_path,
            EditKind::Replace,
            base_version,
            Some(body),
        )
        .await?;
        let (change, _) = changes::get_with_edits(&mut tx, p.workspace_id, change_id).await?;
        tx.commit().await.map_err(crate::err::e)?;
        tracing::info!(change = %change_id, path = target_path, "git import parked: merge conflict");
        Ok(change)
    }

    // ---------------------------------------------------------------- skills

    /// Every skill file under `/.skills/` with its parsed header.
    pub async fn list_skills(&self, p: &Principal) -> vctx_core::Result<Vec<(String, SkillMeta)>> {
        let folder = match self.get_node_by_path(p, skill::SKILLS_DIR).await {
            Ok(n) => n,
            Err(Error::NotFound { .. }) => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let children = self.list_children(p, Some(folder.id)).await?;
        let mut out = Vec::new();
        for c in children {
            if c.kind != NodeKind::File || !c.name.ends_with(".md") {
                continue;
            }
            let (_, body) = self.get_content(p, c.id).await?;
            let stem = c.name.trim_end_matches(".md");
            out.push((c.path, skill::skill_meta(stem, &body)));
        }
        out.sort_by(|a, b| a.1.name.cmp(&b.1.name));
        Ok(out)
    }

    /// `/.skills/<name>.md` content.
    pub async fn get_skill(&self, p: &Principal, name: &str) -> vctx_core::Result<String> {
        let name = name.trim_end_matches(".md");
        let path = format!("{}/{}.md", skill::SKILLS_DIR, name);
        let (_, body) = self.get_content_by_path(p, &path).await?;
        Ok(body)
    }

    /// Publish (create or replace) a skill file through the ordinary change
    /// pipeline — protection under `/.skills/` parks it like anything else.
    pub async fn publish_skill(
        &self,
        p: &Principal,
        name: &str,
        content: &str,
    ) -> vctx_core::Result<WriteOutcome> {
        let name = name.trim().trim_end_matches(".md");
        if name.is_empty() || name.contains('/') || name.contains(".\\") {
            return Err(Error::Invalid(
                "skill name must be a single path segment".into(),
            ));
        }
        let path = format!("{}/{}.md", skill::SKILLS_DIR, name);
        match self.get_node_by_path(p, &path).await {
            Ok(node) => {
                self.put_content(p, node.id, content, Some(node.version))
                    .await
            }
            Err(Error::NotFound { .. }) => {
                // Ensure the skills folder exists, then create the file.
                self.create_folder(p, skill::SKILLS_DIR).await?;
                let (change, node) = self.create_file(p, &path, content).await?;
                Ok(match node {
                    Some(n) => WriteOutcome::Applied { change, node: n },
                    None => WriteOutcome::PendingReview(change),
                })
            }
            Err(e) => Err(e),
        }
    }

    /// The folder chain's `.context.md` contents, outermost first — the
    /// instruction payload to hand agents before touching `path`.
    pub async fn folder_context(&self, p: &Principal, path: &str) -> vctx_core::Result<String> {
        let mut out = String::new();
        for ctx_path in skill::context_chain(path.trim_matches('/')) {
            if let Ok((_, body)) = self.get_content_by_path(p, &ctx_path).await {
                if !body.trim().is_empty() {
                    out.push_str(&format!("## {ctx_path}\n\n{}\n\n", body.trim()));
                }
            }
        }
        Ok(out)
    }

    /// Convenience: node + content addressed by path.
    pub async fn get_content_by_path(
        &self,
        p: &Principal,
        path: &str,
    ) -> vctx_core::Result<(Node, String)> {
        let node = self.get_node_by_path(p, path).await?;
        self.get_content(p, node.id).await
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
        self.search_opts(p, mode, query, scope, limit, None).await
    }

    /// Search with the expansion override (`None` = on when an expander is
    /// configured; hybrid mode only, never for keyword/vector/regex).
    pub async fn search_opts(
        &self,
        p: &Principal,
        mode: SearchMode,
        query: &str,
        scope: Option<&str>,
        limit: usize,
        expand: Option<bool>,
    ) -> vctx_core::Result<Vec<SearchHit>> {
        let req = SearchRequest {
            mode,
            query,
            scope,
            limit,
            expand,
        };
        search::search(&self.db, p, &req, self.embedder(), self.expander.as_ref()).await
    }

    /// `files`-target search: distinct files ranked by their best passage,
    /// each with full live content. Fetches a deeper passage page first so
    /// `limit` distinct files can win despite same-file repeats.
    pub async fn search_files(
        &self,
        p: &Principal,
        mode: SearchMode,
        query: &str,
        scope: Option<&str>,
        limit: usize,
    ) -> vctx_core::Result<Vec<FileHit>> {
        self.search_files_opts(p, mode, query, scope, limit, None)
            .await
    }

    /// [`search_files`] with the expansion override (see [`search_opts`]).
    #[allow(clippy::too_many_arguments)]
    pub async fn search_files_opts(
        &self,
        p: &Principal,
        mode: SearchMode,
        query: &str,
        scope: Option<&str>,
        limit: usize,
        expand: Option<bool>,
    ) -> vctx_core::Result<Vec<FileHit>> {
        let hits = self
            .search_opts(p, mode, query, scope, (limit * 5).clamp(50, 200), expand)
            .await?;
        let mut order: Vec<Id> = Vec::new();
        let mut best: std::collections::HashMap<Id, f64> = std::collections::HashMap::new();
        for h in hits {
            let e = best.entry(h.file_id).or_insert(h.score);
            if h.score > *e {
                *e = h.score;
            }
            if !order.contains(&h.file_id) {
                order.push(h.file_id);
            }
        }
        let mut out = Vec::new();
        for id in order.into_iter().take(limit) {
            // get_content re-checks visibility; a file cannot become
            // invisible mid-request (same snapshot), so no filter needed.
            let (node, content) = self.get_content(p, id).await?;
            out.push(FileHit {
                file_id: id,
                path: node.path,
                content,
                score: best[&id],
            });
        }
        Ok(out)
    }

    pub async fn reindex(&self, p: &Principal) -> vctx_core::Result<u64> {
        self.require_owner(p, "reindexing").await?;
        let mut tx = self.db.pool().begin().await.map_err(crate::err::e)?;
        let n = index::reindex_workspace(&mut tx, p.workspace_id, self.embedder()).await?;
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
                Some(nodes::ensure_folder_chain(tx, ws, &parent_path).await?)
            };
            if sibling_exists(&mut *tx, ws, parent.as_ref().map(|n| n.id), name).await? {
                return Err(Error::Conflict(format!("`{path}` already exists")));
            }
            let node_id =
                nodes::insert(&mut **tx, ws, NodeKind::File, name, parent.map(|n| n.id)).await?;
            nodes::insert_version(
                tx,
                node_id,
                1,
                edit.proposed_body.as_deref().unwrap_or(""),
                edit.change_id,
            )
            .await?;
            changes::update_edit_node(&mut **tx, edit.id, node_id).await?;
            index::sync_file(
                tx,
                ws,
                node_id,
                edit.proposed_body.as_deref().unwrap_or(""),
                embedder,
            )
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

            nodes::insert_version(tx, file_id, head + 1, &new_body, edit.change_id).await?;
            index::sync_file(tx, ws, file_id, &new_body, embedder).await?;
            Ok(Some(file_id))
        }
        EditKind::Delete => {
            let file_id = edit
                .node_id
                .ok_or_else(|| Error::Invalid("delete edit needs nodeId".into()))?;
            nodes::get_by_id(&mut **tx, ws, file_id).await?;
            nodes::lock_node(&mut **tx, file_id).await?;
            nodes::soft_delete(&mut **tx, file_id, false).await?;
            index::remove_passages(tx, file_id).await?;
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
    row.try_get::<bool, _>("hit").map_err(crate::err::e)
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
    Ok(rows
        .iter()
        .map(|r| r.try_get::<Id, _>("id").unwrap_or_default())
        .collect())
}
