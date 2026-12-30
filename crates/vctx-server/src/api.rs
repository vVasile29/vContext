//! REST handlers. Thin: parse → call [`Services`] → serialize. All domain
//! rules live below this layer.

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde::Serialize;
use serde_json::json;
use std::sync::Arc;
use uuid::Uuid;
use vctx_core::{ChangeStatus, InitRequest, SearchMode};
use vctx_db::services::{EditInput, Services, WriteOutcome};

use crate::auth::Authed;
use crate::dto::*;
use crate::AppState;

// ------------------------------------------------------------------- errors

pub struct ApiError {
    status: StatusCode,
    code: &'static str,
    message: String,
    details: Option<serde_json::Value>,
}

impl ApiError {
    pub(crate) fn unauthorized(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::UNAUTHORIZED,
            code: "unauthorized",
            message: msg.into(),
            details: None,
        }
    }

    pub(crate) fn forbidden(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::FORBIDDEN,
            code: "forbidden",
            message: msg.into(),
            details: None,
        }
    }

    /// General constructor for sibling modules (idempotency middleware).
    pub(crate) fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            details: None,
        }
    }
}

pub type ApiResult<T> = Result<Json<T>, ApiError>;

impl From<vctx_core::Error> for ApiError {
    fn from(e: vctx_core::Error) -> Self {
        use vctx_core::Error as E;
        let status = match &e {
            E::NotFound { .. } => StatusCode::NOT_FOUND,
            E::Conflict(_) => StatusCode::CONFLICT,
            E::Invalid(_) => StatusCode::BAD_REQUEST,
            E::Forbidden(_) => StatusCode::FORBIDDEN,
            E::MergeConflict { .. } => StatusCode::CONFLICT,
            E::Backend(_) | E::Storage(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        let details = match &e {
            E::MergeConflict { path, merged } => Some(json!({ "path": path, "merged": merged })),
            _ => None,
        };
        Self {
            status,
            code: e.code(),
            message: e.to_string(),
            details,
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut body = json!({ "error": { "code": self.code, "message": self.message } });
        if let Some(d) = self.details {
            body["error"]["details"] = d;
        }
        (self.status, Json(body)).into_response()
    }
}

// ------------------------------------------------------------------ helpers

fn services(state: &Arc<AppState>) -> &Services {
    &state.services
}

fn parse_mode(s: Option<&str>) -> Result<SearchMode, ApiError> {
    Ok(match s.unwrap_or("hybrid") {
        "hybrid" => SearchMode::Hybrid,
        "keyword" => SearchMode::Keyword,
        "vector" => SearchMode::Vector,
        "regex" => SearchMode::Regex,
        other => {
            return Err(ApiError {
                status: StatusCode::BAD_REQUEST,
                code: "invalid",
                message: format!("unknown search mode `{other}`"),
                details: None,
            })
        }
    })
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangeJson {
    change: vctx_core::Change,
    #[serde(skip_serializing_if = "Option::is_none")]
    node: Option<vctx_core::Node>,
}

// ----------------------------------------------------------------- handlers

/// POST /v1/admin/init — one-shot bootstrap while no keys exist.
pub async fn init(
    State(state): State<Arc<AppState>>,
    Json(req): Json<InitRequest>,
) -> ApiResult<vctx_core::InitResponse> {
    Ok(Json(services(&state).init_first_workspace(&req).await?))
}

/// GET /v1/tree?path=... — children of a folder (or the root).
#[derive(serde::Deserialize)]
pub struct TreeQuery {
    #[serde(default)]
    pub path: Option<String>,
    /// Opaque keyset cursor from the previous page's `nextCursor`.
    #[serde(default)]
    pub cursor: Option<String>,
    #[serde(default)]
    pub limit: Option<i64>,
}

/// Decode an opaque cursor; anything broken is the client's 400, never ours.
fn bad_cursor() -> ApiError {
    ApiError {
        status: StatusCode::BAD_REQUEST,
        code: "invalid",
        message: "invalid cursor".into(),
        details: None,
    }
}

/// Page size clamped to a server-side bound; defaults favor agents.
fn page_limit(limit: Option<i64>, default: i64, max: i64) -> i64 {
    limit.unwrap_or(default).clamp(1, max)
}

pub async fn tree(
    State(state): State<Arc<AppState>>,
    principal: Authed,
    Query(q): Query<TreeQuery>,
) -> ApiResult<serde_json::Value> {
    let parent = match q
        .path
        .as_deref()
        .filter(|p| !p.trim_matches('/').is_empty())
    {
        Some(p) => Some(services(&state).browse_folder_by_path(&principal, p).await?),
        None => None,
    };
    let after = q
        .cursor
        .as_deref()
        .map(vctx_core::page::decode_cursor::<vctx_core::page::NodeCursor>)
        .transpose()
        .map_err(|_| bad_cursor())?;
    let page = services(&state)
        .list_children_page(
            &principal,
            parent.as_ref().map(|n| n.id),
            after,
            page_limit(q.limit, 100, 500),
        )
        .await?;
    Ok(Json(json!({
        "path": parent.map(|n| n.path).unwrap_or_default(),
        "children": page.items,
        "nextCursor": page.next_cursor,
        "hasMore": page.has_more,
    })))
}

pub async fn create_folder(
    State(state): State<Arc<AppState>>,
    principal: Authed,
    Json(req): Json<CreateFolderReq>,
) -> ApiResult<vctx_core::Node> {
    Ok(Json(
        services(&state)
            .create_folder(&principal, &req.path)
            .await?,
    ))
}

/// GET /v1/resolve?path=... — path → node metadata (no content).
#[derive(serde::Deserialize)]
pub struct ResolveQuery {
    pub path: String,
}

pub async fn resolve(
    State(state): State<Arc<AppState>>,
    principal: Authed,
    Query(q): Query<ResolveQuery>,
) -> ApiResult<vctx_core::Node> {
    Ok(Json(
        services(&state)
            .get_node_by_path(&principal, &q.path)
            .await?,
    ))
}

/// GET /v1/nodes/{id} — metadata by stable id.
pub async fn get_node(
    State(state): State<Arc<AppState>>,
    principal: Authed,
    Path(id): Path<Uuid>,
) -> ApiResult<vctx_core::Node> {
    Ok(Json(services(&state).get_node(&principal, id).await?))
}

/// POST /v1/files — create (never an upsert). 201 when applied, 202 when
/// the change parks for review under a protected folder.
pub async fn create_file(
    State(state): State<Arc<AppState>>,
    principal: Authed,
    Json(req): Json<CreateFileReq>,
) -> Result<(StatusCode, Json<ChangeJson>), ApiError> {
    let (change, node) = services(&state)
        .create_file(&principal, &req.path, &req.content)
        .await?;
    let status = if node.is_some() {
        StatusCode::CREATED
    } else {
        StatusCode::ACCEPTED
    };
    Ok((status, Json(ChangeJson { change, node })))
}

/// GET /v1/files/{id} — metadata + full text.
pub async fn get_file(
    State(state): State<Arc<AppState>>,
    principal: Authed,
    Path(id): Path<Uuid>,
) -> ApiResult<serde_json::Value> {
    let (node, content) = services(&state).get_content(&principal, id).await?;
    Ok(Json(json!({ "node": node, "content": content })))
}

/// PUT /v1/files/{id}/content — replace with optimistic concurrency.
pub async fn put_content(
    State(state): State<Arc<AppState>>,
    principal: Authed,
    Path(id): Path<Uuid>,
    Json(req): Json<PutContentReq>,
) -> ApiResult<WriteOutcome> {
    Ok(Json(
        services(&state)
            .put_content(&principal, id, &req.body, req.base_version)
            .await?,
    ))
}

/// PATCH /v1/files/{id} — exactly one of name/parentId/protected.
pub async fn update_file(
    State(state): State<Arc<AppState>>,
    principal: Authed,
    Path(id): Path<Uuid>,
    Json(req): Json<UpdateFileReq>,
) -> ApiResult<vctx_core::Node> {
    Ok(Json(
        services(&state)
            .update_node(
                &principal,
                id,
                req.name.as_deref(),
                req.parent_id,
                req.protected,
            )
            .await?,
    ))
}

/// DELETE /v1/files/{id}?recursive=
#[derive(serde::Deserialize)]
pub struct DeleteQuery {
    #[serde(default)]
    pub recursive: Option<bool>,
}

pub async fn delete_node(
    State(state): State<Arc<AppState>>,
    principal: Authed,
    Path(id): Path<Uuid>,
    Query(q): Query<DeleteQuery>,
) -> Result<StatusCode, ApiError> {
    services(&state)
        .delete(&principal, id, q.recursive.unwrap_or(false))
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn history(
    State(state): State<Arc<AppState>>,
    principal: Authed,
    Path(id): Path<Uuid>,
) -> ApiResult<serde_json::Value> {
    let versions = services(&state).get_history(&principal, id).await?;
    let items: Vec<_> = versions
        .into_iter()
        .map(|(version, sha, created_at)| json!({ "version": version, "sha256": sha, "createdAt": created_at }))
        .collect();
    Ok(Json(json!({ "versions": items })))
}

#[derive(serde::Deserialize)]
pub struct ListChangesQuery {
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub cursor: Option<String>,
    #[serde(default)]
    pub limit: Option<i64>,
}

pub async fn propose_change(
    State(state): State<Arc<AppState>>,
    principal: Authed,
    Json(req): Json<ProposeChangeReq>,
) -> Result<(StatusCode, Json<vctx_core::Change>), ApiError> {
    let mut edits = Vec::with_capacity(req.edits.len());
    for e in req.edits {
        let kind = match e.kind.as_str() {
            "create" => vctx_core::EditKind::Create,
            "replace" => vctx_core::EditKind::Replace,
            "delete" => vctx_core::EditKind::Delete,
            other => {
                return Err(ApiError {
                    status: StatusCode::BAD_REQUEST,
                    code: "invalid",
                    message: format!("unknown edit kind `{other}`"),
                    details: None,
                })
            }
        };
        edits.push(EditInput {
            kind,
            target_path: e.target_path,
            node_id: e.node_id,
            base_version: e.base_version,
            proposed_body: e.body,
        });
    }
    let change = services(&state)
        .propose_change(&principal, &req.note, edits)
        .await?;
    Ok((StatusCode::ACCEPTED, Json(change)))
}

pub async fn list_changes(
    State(state): State<Arc<AppState>>,
    principal: Authed,
    Query(q): Query<ListChangesQuery>,
) -> ApiResult<serde_json::Value> {
    let status = match q.status.as_deref() {
        Some(s) => Some(ChangeStatus::parse(s).ok_or(ApiError {
            status: StatusCode::BAD_REQUEST,
            code: "invalid",
            message: "unknown change status".into(),
            details: None,
        })?),
        None => None,
    };
    let after = q
        .cursor
        .as_deref()
        .map(vctx_core::page::decode_cursor::<vctx_core::page::ChangeCursor>)
        .transpose()
        .map_err(|_| bad_cursor())?;
    let page = services(&state)
        .list_changes_page(&principal, status, after, page_limit(q.limit, 100, 500))
        .await?;
    Ok(Json(json!({
        "changes": page.items,
        "nextCursor": page.next_cursor,
        "hasMore": page.has_more,
    })))
}

pub async fn get_change(
    State(state): State<Arc<AppState>>,
    principal: Authed,
    Path(id): Path<Uuid>,
) -> ApiResult<serde_json::Value> {
    let (change, edits) = services(&state).get_change(&principal, id).await?;
    Ok(Json(json!({ "change": change, "edits": edits })))
}

pub async fn accept_change(
    State(state): State<Arc<AppState>>,
    principal: Authed,
    Path(id): Path<Uuid>,
) -> ApiResult<vctx_core::Change> {
    Ok(Json(services(&state).accept_change(&principal, id).await?))
}

pub async fn reject_change(
    State(state): State<Arc<AppState>>,
    principal: Authed,
    Path(id): Path<Uuid>,
    Json(req): Json<RejectReq>,
) -> ApiResult<vctx_core::Change> {
    Ok(Json(
        services(&state)
            .reject_change(&principal, id, req.reason.as_deref())
            .await?,
    ))
}

/// Partial review: accept some edits, reject the rest. Same Full gate and
/// apply path as accept/reject; mixed outcomes end `partiallyApplied`.
pub async fn resolve_change(
    State(state): State<Arc<AppState>>,
    principal: Authed,
    Path(id): Path<Uuid>,
    Json(req): Json<ResolveReq>,
) -> ApiResult<vctx_core::Change> {
    Ok(Json(
        services(&state)
            .resolve_change(
                &principal,
                id,
                &req.accept,
                &req.reject,
                req.reason.as_deref(),
            )
            .await?,
    ))
}

/// POST /v1/search
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchResp {
    mode: String,
    target: String,
    query: String,
    results: Vec<serde_json::Value>,
}

pub async fn search(
    State(state): State<Arc<AppState>>,
    principal: Authed,
    Json(req): Json<SearchReq>,
) -> ApiResult<SearchResp> {
    let mode = parse_mode(req.mode.as_deref())?;
    let target = req.target.as_deref().unwrap_or("passages");
    let limit = req.limit.unwrap_or(10).min(50);
    let results = match target {
        "passages" => services(&state)
            .search_opts(
                &principal,
                mode,
                &req.query,
                req.scope.as_deref(),
                limit,
                req.expand,
            )
            .await?
            .into_iter()
            .map(|h| serde_json::to_value(h).unwrap_or(serde_json::Value::Null))
            .collect(),
        "files" => services(&state)
            .search_files_opts(
                &principal,
                mode,
                &req.query,
                req.scope.as_deref(),
                limit,
                req.expand,
            )
            .await?
            .into_iter()
            .map(|h| serde_json::to_value(h).unwrap_or(serde_json::Value::Null))
            .collect(),
        other => {
            return Err(ApiError {
                status: StatusCode::BAD_REQUEST,
                code: "invalid",
                message: "target must be passages|files".into(),
                details: Some(json!({ "target": other })),
            })
        }
    };
    Ok(Json(SearchResp {
        mode: req.mode.unwrap_or_else(|| "hybrid".into()),
        target: target.to_string(),
        query: req.query,
        results,
    }))
}

pub async fn create_key(
    State(state): State<Arc<AppState>>,
    principal: Authed,
    Json(req): Json<CreateKeyReq>,
) -> ApiResult<serde_json::Value> {
    let (id, key) = services(&state)
        .create_api_key(&principal, &req.name)
        .await?;
    Ok(Json(
        json!({ "id": id, "name": req.name, "key": key, "shownOnce": true }),
    ))
}

/// GET /v1/keys — id + name of every key (needed to address grants).
pub async fn list_keys(
    State(state): State<Arc<AppState>>,
    principal: Authed,
) -> ApiResult<serde_json::Value> {
    let rows = vctx_db::keys::list_keys(services(&state).db_pool(), principal.workspace_id).await?;
    let items: Vec<_> = rows
        .into_iter()
        .map(|(id, name, revoked_at)| {
            json!({ "id": id, "name": name, "revokedAt": revoked_at, "current": id == principal.key_id })
        })
        .collect();
    Ok(Json(json!({ "keys": items })))
}

// ---------------------------------------------------------------------- acl

fn parse_level(s: &str) -> Result<vctx_core::Level, ApiError> {
    vctx_core::Level::parse(s).ok_or(ApiError {
        status: StatusCode::BAD_REQUEST,
        code: "invalid",
        message: "level must be none|read|edit|full".into(),
        details: None,
    })
}

/// PUT /v1/acls — grant on a folder subtree, or the workspace baseline when
/// `path` is omitted.
pub async fn grant(
    State(state): State<Arc<AppState>>,
    principal: Authed,
    Json(req): Json<GrantReq>,
) -> ApiResult<serde_json::Value> {
    // `principalType|principalId` address any grantable principal;
    // `keyId` remains the shorthand for api keys.
    let (ptype, pid) =
        resolve_grant_target(req.principal_type.as_deref(), req.principal_id, req.key_id)?;
    let level = parse_level(&req.level)?;
    let node_id = match req
        .path
        .as_deref()
        .filter(|p| !p.trim_matches('/').is_empty())
    {
        Some(p) => Some(services(&state).get_node_by_path(&principal, p).await?.id),
        None => None,
    };
    services(&state)
        .grant_principal(&principal, ptype, pid, node_id, level)
        .await?;
    Ok(Json(json!({
        "principalType": ptype,
        "principalId": pid,
        "path": req.path.unwrap_or_else(|| "(workspace)".into()),
        "level": level.as_str(),
    })))
}

/// Grant target resolution: explicit typed pair, or the legacy `keyId`
/// shorthand meaning `api_key`.
fn resolve_grant_target(
    ptype: Option<&str>,
    pid: Option<Uuid>,
    key_id: Option<Uuid>,
) -> Result<(&'static str, Uuid), ApiError> {
    let bad = |m: &str| ApiError {
        status: StatusCode::BAD_REQUEST,
        code: "invalid",
        message: m.into(),
        details: None,
    };
    match (ptype, pid, key_id) {
        (Some(t), Some(id), _) => match t {
            // Re-match to static literals: the borrowed `t` is not 'static.
            "api_key" => Ok(("api_key", id)),
            "user" => Ok(("user", id)),
            "group" => Ok(("group", id)),
            _ => Err(bad("principalType must be api_key|user|group")),
        },
        (None, None, Some(k)) => Ok(("api_key", k)),
        (None, None, None) => Err(bad("send keyId, or principalType with principalId")),
        _ => Err(bad("principalType and principalId must be sent together")),
    }
}

/// DELETE /v1/acls — remove a direct grant or the baseline row.
pub async fn revoke(
    State(state): State<Arc<AppState>>,
    principal: Authed,
    Json(req): Json<RevokeReq>,
) -> ApiResult<serde_json::Value> {
    let (ptype, pid) =
        resolve_grant_target(req.principal_type.as_deref(), req.principal_id, req.key_id)?;
    let node_id = match req
        .path
        .as_deref()
        .filter(|p| !p.trim_matches('/').is_empty())
    {
        Some(p) => Some(services(&state).get_node_by_path(&principal, p).await?.id),
        None => None,
    };
    let removed = services(&state)
        .revoke_principal(&principal, ptype, pid, node_id)
        .await?;
    Ok(Json(json!({ "removed": removed })))
}

/// GET /v1/acls?keyId=... or ?principalType=user&principalId=...
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccessQuery {
    #[serde(default)]
    pub key_id: Option<Uuid>,
    #[serde(default)]
    pub principal_type: Option<String>,
    #[serde(default)]
    pub principal_id: Option<Uuid>,
}

pub async fn list_access(
    State(state): State<Arc<AppState>>,
    principal: Authed,
    Query(q): Query<AccessQuery>,
) -> ApiResult<serde_json::Value> {
    let (ptype, pid) = resolve_grant_target(q.principal_type.as_deref(), q.principal_id, q.key_id)?;
    let grants = services(&state)
        .list_access_for(&principal, ptype, pid)
        .await?;
    let items: Vec<_> = grants
        .into_iter()
        .map(|(path, level)| json!({ "path": path, "level": level }))
        .collect();
    Ok(Json(json!({ "grants": items })))
}

// ------------------------------------------------------- members & identity

/// GET /v1/me — who this token is: kind, role, mirrored groups.
pub async fn me(
    State(state): State<Arc<AppState>>,
    principal: Authed,
) -> ApiResult<serde_json::Value> {
    let role = services(&state).actor_role(&principal).await?;
    let groups = vctx_db::users::group_names(
        services(&state).db_pool(),
        principal.workspace_id,
        &principal.groups,
    )
    .await?;
    Ok(Json(json!({
        "id": principal.key_id,
        "kind": principal.kind,
        "actor": principal.actor,
        "workspaceId": principal.workspace_id,
        "role": role,
        "groups": groups,
    })))
}

/// GET /v1/members — the workspace roster (owner).
pub async fn list_members(
    State(state): State<Arc<AppState>>,
    principal: Authed,
) -> ApiResult<serde_json::Value> {
    Ok(Json(
        json!({ "members": services(&state).list_members(&principal).await? }),
    ))
}

/// POST /v1/members — pre-provision a member or update their role (owner).
pub async fn add_member(
    State(state): State<Arc<AppState>>,
    principal: Authed,
    Json(req): Json<AddMemberReq>,
) -> ApiResult<serde_json::Value> {
    let user_id = services(&state)
        .add_member(
            &principal,
            req.subject.as_deref(),
            req.email.as_deref(),
            req.display.as_deref(),
            &req.role,
        )
        .await?;
    Ok(Json(json!({ "userId": user_id, "role": req.role })))
}

/// PATCH /v1/members/{id} — change a role (owner; last owner protected).
pub async fn set_member_role(
    State(state): State<Arc<AppState>>,
    principal: Authed,
    Path(id): Path<Uuid>,
    Json(req): Json<SetRoleReq>,
) -> ApiResult<serde_json::Value> {
    let changed = services(&state)
        .set_member_role(&principal, id, &req.role)
        .await?;
    Ok(Json(json!({ "changed": changed, "role": req.role })))
}

/// DELETE /v1/members/{id} — revoke membership and direct grants (owner).
pub async fn remove_member(
    State(state): State<Arc<AppState>>,
    principal: Authed,
    Path(id): Path<Uuid>,
) -> ApiResult<serde_json::Value> {
    let removed = services(&state).remove_member(&principal, id).await?;
    Ok(Json(json!({ "removed": removed })))
}

/// GET /v1/groups — workspace groups mirrored from the IdP (owner).
pub async fn list_groups(
    State(state): State<Arc<AppState>>,
    principal: Authed,
) -> ApiResult<serde_json::Value> {
    Ok(Json(
        json!({ "groups": services(&state).list_groups(&principal).await? }),
    ))
}

#[derive(serde::Deserialize)]
pub struct RegisterGroupReq {
    name: String,
}

/// PUT /v1/groups — register an IdP group without changing its members (owner).
pub async fn register_group(
    State(state): State<Arc<AppState>>,
    principal: Authed,
    Json(req): Json<RegisterGroupReq>,
) -> ApiResult<serde_json::Value> {
    let id = services(&state).register_group(&principal, &req.name).await?;
    Ok(Json(json!({ "id": id, "name": req.name })))
}

/// GET/PUT /v1/workspace — role baselines (owner).
pub async fn get_workspace(
    State(state): State<Arc<AppState>>,
    principal: Authed,
) -> ApiResult<serde_json::Value> {
    let (admin, member) = services(&state).get_baselines(&principal).await?;
    Ok(Json(json!({
        "id": principal.workspace_id,
        "adminBaseline": admin.as_str(),
        "memberBaseline": member.as_str(),
    })))
}

pub async fn update_workspace(
    State(state): State<Arc<AppState>>,
    principal: Authed,
    Json(req): Json<WorkspaceSettingsReq>,
) -> ApiResult<serde_json::Value> {
    let admin = parse_level(&req.admin_baseline)?;
    let member = parse_level(&req.member_baseline)?;
    services(&state)
        .set_baselines(&principal, admin, member)
        .await?;
    Ok(Json(json!({
        "adminBaseline": admin.as_str(),
        "memberBaseline": member.as_str(),
    })))
}

pub async fn reindex(
    State(state): State<Arc<AppState>>,
    principal: Authed,
) -> ApiResult<serde_json::Value> {
    let files = services(&state).reindex(&principal).await?;
    Ok(Json(json!({ "reindexedFiles": files })))
}

// ------------------------------------------------------------------ sources

/// GET /v1/connectors — which connector names `POST /v1/sources` accepts.
pub async fn list_connectors(State(state): State<Arc<AppState>>) -> ApiResult<serde_json::Value> {
    Ok(Json(
        json!({ "connectors": state.engine.registry().names() }),
    ))
}

/// POST /v1/sources — register a continuous-update source. The config is
/// validated by the connector before anything is persisted.
pub async fn create_source(
    State(state): State<Arc<AppState>>,
    principal: Authed,
    Json(req): Json<CreateSourceReq>,
) -> ApiResult<vctx_db::sources::Source> {
    let connector = state
        .engine
        .registry()
        .get(&req.connector)
        .ok_or(ApiError {
            status: StatusCode::BAD_REQUEST,
            code: "invalid",
            message: format!(
                "unknown connector `{}` (available: {})",
                req.connector,
                state.engine.registry().names().join(", ")
            ),
            details: None,
        })?;
    connector.validate(&req.config).map_err(|e| ApiError {
        status: StatusCode::BAD_REQUEST,
        code: "invalid",
        message: e.to_string(),
        details: None,
    })?;
    let src = services(&state)
        .create_source(
            &principal,
            &req.name,
            &req.connector,
            &req.config,
            &req.target_path,
            req.mode.as_deref().unwrap_or("mirror"),
            req.schedule_secs.unwrap_or(300),
        )
        .await?;
    Ok(Json(src))
}

pub async fn list_sources(
    State(state): State<Arc<AppState>>,
    principal: Authed,
) -> ApiResult<Vec<vctx_db::sources::Source>> {
    Ok(Json(services(&state).list_sources(&principal).await?))
}

pub async fn delete_source(
    State(state): State<Arc<AppState>>,
    principal: Authed,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, ApiError> {
    services(&state).delete_source(&principal, id).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// POST /v1/sources/{id}/sync — run now (the run executes as the source's
/// own scoped principal, not as the caller).
pub async fn sync_source(
    State(state): State<Arc<AppState>>,
    principal: Authed,
    Path(id): Path<Uuid>,
) -> ApiResult<serde_json::Value> {
    let src = services(&state).get_source(&principal, id).await?;
    let report = state
        .engine
        .run_source(&src)
        .await
        .map_err(|msg| ApiError {
            status: StatusCode::BAD_GATEWAY,
            code: "sync_failed",
            message: msg,
            details: None,
        })?;
    Ok(Json(serde_json::to_value(report).unwrap_or_default()))
}

/// Git interchange status for this workspace (owner only).
pub async fn git_status(
    State(state): State<Arc<AppState>>,
    principal: Authed,
) -> ApiResult<serde_json::Value> {
    let status = state.git.status_for(&principal).await?;
    Ok(Json(serde_json::to_value(status).unwrap_or_default()))
}

/// Enable (on first call) and run one git pass: admit pushed commits,
/// commit applied changes, reconcile drift. Owner only.
pub async fn git_sync(
    State(state): State<Arc<AppState>>,
    principal: Authed,
) -> ApiResult<serde_json::Value> {
    let report = state.git.sync_for(&principal).await?;
    Ok(Json(serde_json::to_value(report).unwrap_or_default()))
}

// ------------------------------------------------------------------- skills

/// GET /v1/skills — every `/.skills/*.md` with parsed frontmatter.
pub async fn list_skills(
    State(state): State<Arc<AppState>>,
    principal: Authed,
) -> ApiResult<serde_json::Value> {
    let skills = services(&state).list_skills(&principal).await?;
    let items: Vec<_> = skills
        .into_iter()
        .map(|(path, m)| json!({ "path": path, "name": m.name, "description": m.description }))
        .collect();
    Ok(Json(json!({ "skills": items })))
}

pub async fn get_skill(
    State(state): State<Arc<AppState>>,
    principal: Authed,
    Path(name): Path<String>,
) -> ApiResult<serde_json::Value> {
    let content = services(&state).get_skill(&principal, &name).await?;
    Ok(Json(json!({ "name": name, "content": content })))
}

/// POST /v1/skills — publish (create/replace) a skill file.
pub async fn publish_skill(
    State(state): State<Arc<AppState>>,
    principal: Authed,
    Json(req): Json<PublishSkillReq>,
) -> ApiResult<vctx_db::services::WriteOutcome> {
    Ok(Json(
        services(&state)
            .publish_skill(&principal, &req.name, &req.content)
            .await?,
    ))
}

/// GET /v1/context?path=... — the `.context.md` chain for a path.
#[derive(serde::Deserialize)]
pub struct ContextQuery {
    pub path: String,
}

pub async fn folder_context(
    State(state): State<Arc<AppState>>,
    principal: Authed,
    Query(q): Query<ContextQuery>,
) -> ApiResult<serde_json::Value> {
    let context = services(&state).folder_context(&principal, &q.path).await?;
    Ok(Json(json!({ "path": q.path, "context": context })))
}
