//! vContext MCP server — the agent-facing interface.
//!
//! Exposes the context repository over the Model Context Protocol so any
//! MCP client (Claude, Cursor, Codex, ...) can search, read, and safely
//! write context. Every tool maps 1:1 onto the same `Services` the REST API
//! uses: one domain, two transports, identical change/protection/merge
//! semantics — an agent cannot bypass review any more than a human can.
//!
//! Identity: the HTTP auth middleware (vctx-server) resolves the API key
//! and scopes [`CURRENT_PRINCIPAL`] around each request; the service is
//! stateless (no session pinning), so every request carries its own
//! principal and revocation is immediate.

use rmcp::tool_router;
#[allow(deprecated)]
use rmcp::{
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{CallToolResult, ContentBlock, ServerCapabilities, ServerInfo},
    schemars, tool, tool_handler, ErrorData, ServerHandler,
};
use serde::Deserialize;
use vctx_core::Principal;
use vctx_db::services::{EditInput, Services, WriteOutcome};

// Set by the server's auth middleware around each request. The tool-server
// factory reads it to bind the session's principal to the key that
// authenticated.
tokio::task_local! {
    pub static CURRENT_PRINCIPAL: Principal;
}

/// The MCP-facing view of vContext: services + the acting principal.
#[derive(Clone)]
pub struct VctxMcp {
    services: Services,
    principal: Principal,
    #[allow(dead_code)]
    tool_router: ToolRouter<Self>,
}

/// Model-readable failure: `Ok(error result)` so the LLM sees the message
/// (a protocol-level `Err` is rendered opaquely by most clients).
fn fail(msg: impl Into<String>) -> Result<CallToolResult, ErrorData> {
    Ok(CallToolResult::error(vec![ContentBlock::text(msg.into())]))
}

/// Same idea for tools that return plain text: prefix so the model knows.
fn fail_txt(msg: impl Into<String>) -> Result<String, ErrorData> {
    Ok(format!("error: {}", msg.into()))
}

/// Domain error → model-readable text (stable machine codes included so
/// agents can branch on them).
fn fail_err(err: vctx_core::Error) -> ErrorData {
    // Storage/internal problems are protocol errors; everything else the
    // model should read verbatim is handled at call sites via `fail`.
    ErrorData::internal_error(err.to_string(), None)
}

/// A CLI-friendly target: stable id or repository path.
#[allow(dead_code)]
fn looks_like_id(s: &str) -> bool {
    uuid::Uuid::parse_str(s).is_ok()
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SearchParams {
    /// Natural-language or keyword query.
    pub query: String,
    /// "hybrid" (default) | "keyword" | "vector" | "regex".
    #[serde(default)]
    pub mode: Option<String>,
    /// Optional folder path to restrict the search to (e.g. "guides").
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
    /// Hybrid-only expansion override; false forces the literal query.
    #[serde(default)]
    pub expand: Option<bool>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct TargetParams {
    /// File id or repository path.
    pub path_or_id: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct RenameParams {
    /// Existing file ID or repository path. Prefer the ID from read_file.
    pub path_or_id: String,
    /// New filename, including its extension, without any directory.
    pub new_name: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ListParams {
    /// Folder path; omit for the workspace root.
    #[serde(default)]
    pub path: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct WriteParams {
    /// Repository path for the new file, e.g. "guides/deploy.md".
    pub path: String,
    /// Full markdown content.
    pub content: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct UpdateParams {
    /// File id or repository path.
    pub path_or_id: String,
    /// Full replacement content (this replaces the whole file).
    pub content: String,
    /// Version your copy came from (from read_file). Stale bases are
    /// three-way merged; dirty conflicts refuse the write.
    #[serde(default)]
    pub base_version: Option<i32>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ProposeEdit {
    /// "create" | "replace" | "delete".
    pub kind: String,
    /// Repository path of the target file.
    pub target_path: String,
    /// Stable id (required for replace/delete if path is ambiguous).
    #[serde(default)]
    pub node_id: Option<String>,
    #[serde(default)]
    pub base_version: Option<i32>,
    /// New content (for create/replace).
    #[serde(default)]
    pub body: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ProposeParams {
    /// Why this change exists — reviewers and future readers see this.
    pub note: String,
    pub edits: Vec<ProposeEdit>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ChangeIdParams {
    pub id: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct RejectParams {
    pub id: String,
    /// Required explanation recorded with the rejection.
    pub reason: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ResolveParams {
    pub id: String,
    /// Full edit uuids to accept (from get_change).
    pub accept: Vec<String>,
    /// Full edit uuids to reject (from get_change).
    pub reject: Vec<String>,
    /// Reviewer note recorded with the decision.
    #[serde(default)]
    pub reason: Option<String>,
}

/// Wraps tool parameters. Public so integration tests can drive tool
/// methods directly — no protocol round-trip needed to verify behavior.
pub fn params<T>(value: T) -> Parameters<T> {
    Parameters(value)
}

#[tool_router]
impl VctxMcp {
    pub fn new(services: Services, principal: Principal) -> Self {
        Self {
            services,
            principal,
            tool_router: Self::tool_router(),
        }
    }

    async fn resolve(&self, target: &str) -> vctx_core::Result<vctx_core::Node> {
        if let Ok(id) = uuid::Uuid::parse_str(target) {
            self.services.get_node(&self.principal, id).await
        } else {
            self.services
                .get_node_by_path(&self.principal, target)
                .await
        }
    }

    #[tool(
        description = "Who you are acting as: credential kind and name, workspace id, workspace \
                       role (people only) and mirrored IdP groups. Check this before governance \
                       calls — membership listing needs owner.",
        annotations(read_only_hint = true)
    )]
    pub async fn whoami(&self) -> Result<String, ErrorData> {
        let role = self
            .services
            .actor_role(&self.principal)
            .await
            .map_err(fail_err)?;
        let groups = vctx_db::users::group_names(
            self.services.db_pool(),
            self.principal.workspace_id,
            &self.principal.groups,
        )
        .await
        .map_err(fail_err)?;
        let mut out = format!(
            "workspace {} as {} '{}'",
            self.principal.workspace_id,
            self.principal.kind.as_str(),
            self.principal.actor
        );
        if let Some(r) = role {
            out.push_str(&format!("  role: {r}"));
        }
        if !groups.is_empty() {
            out.push_str(&format!("  groups: {}", groups.join(", ")));
        }
        Ok(out)
    }

    #[tool(
        description = "List files and folders at a path (omit for root). Shows kinds and versions.",
        annotations(read_only_hint = true)
    )]
    async fn list_directory(
        &self,
        Parameters(ListParams { path }): Parameters<ListParams>,
    ) -> Result<String, ErrorData> {
        let parent = match path.as_deref().filter(|p| !p.trim_matches('/').is_empty()) {
            Some(p) => match self.services.browse_folder_by_path(&self.principal, p).await {
                Ok(n) => Some(n),
                Err(e) => return fail_txt(format!("not found: {p} ({}) ", e.code())),
            },
            None => None,
        };
        match self
            .services
            .list_children(&self.principal, parent.as_ref().map(|n| n.id))
            .await
        {
            Ok(children) => {
                let mut out = String::new();
                for c in children {
                    let kind = match c.kind {
                        vctx_core::NodeKind::Folder => "dir ",
                        vctx_core::NodeKind::File => "file",
                    };
                    let prot = if c.protected { " [protected]" } else { "" };
                    out.push_str(&format!("{kind}  {}{prot}  (id {})\n", c.path, c.id));
                }
                if out.is_empty() {
                    out.push_str("(empty)\n");
                }
                Ok(out)
            }
            Err(e) => Err(fail_err(e)),
        }
    }

    #[tool(
        description = "Read a file's full markdown plus its id and version. Pass the version back as base_version when updating.",
        annotations(read_only_hint = true)
    )]
    async fn read_file(
        &self,
        Parameters(TargetParams { path_or_id }): Parameters<TargetParams>,
    ) -> Result<String, ErrorData> {
        let node = match self.resolve(&path_or_id).await {
            Ok(n) => n,
            Err(e) => return fail_txt(format!("{} ({})", e, e.code())),
        };
        match self.services.get_content(&self.principal, node.id).await {
            Ok((node, body)) => Ok(format!(
                "# file: {}\n# id: {}  version: {}\n\n{}",
                node.path, node.id, node.version, body
            )),
            Err(e) => Err(fail_err(e)),
        }
    }

    #[tool(
        description = "Create a new file. Never overwrites: an existing path is refused (use update_file instead). Protected folders park the write for review.",
        annotations(destructive_hint = false)
    )]
    async fn write_file(
        &self,
        Parameters(WriteParams { path, content }): Parameters<WriteParams>,
    ) -> Result<CallToolResult, ErrorData> {
        match self.services.create_file(&self.principal, &path, &content).await {
            Ok((change, Some(node))) => Ok(CallToolResult::success(vec![ContentBlock::text(
                format!("created {} v1 (change {})", node.path, change.id),
            )])),
            Ok((change, None)) => Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                "target folder is protected — change {} is awaiting review; the file does not exist yet",
                change.id
            ))])),
            Err(e) => fail(format!("{} ({})", e, e.code())),
        }
    }

    #[tool(
        description = "Replace a file's full content. Send base_version from read_file: stale bases are merged against live edits automatically; true conflicts return the marked-up merge and change NOTHING.",
        annotations(destructive_hint = true)
    )]
    async fn update_file(
        &self,
        Parameters(UpdateParams {
            path_or_id,
            content,
            base_version,
        }): Parameters<UpdateParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let node = match self.resolve(&path_or_id).await {
            Ok(n) => n,
            Err(e) => return fail(format!("{} ({})", e, e.code())),
        };
        match self
            .services
            .put_content(&self.principal, node.id, &content, base_version)
            .await
        {
            Ok(WriteOutcome::Applied { change, node }) => Ok(CallToolResult::success(
                vec![ContentBlock::text(format!(
                    "applied v{} of {} (change {})",
                    node.version, node.path, change.id
                ))],
            )),
            Ok(WriteOutcome::PendingReview(change)) => Ok(CallToolResult::success(
                vec![ContentBlock::text(format!(
                    "file is protected — change {} is awaiting review",
                    change.id
                ))],
            )),
            Err(vctx_core::Error::MergeConflict { path, merged }) => Ok(CallToolResult::error(
                vec![ContentBlock::text(format!(
                    "MERGE CONFLICT in {path}: live content changed and your edit collides. Nothing was written. \
                     Re-read the file, resolve the conflict in your copy against these markers, then retry:\n{merged}"
                ))],
            )),
            Err(e) => fail(format!("{} ({})", e, e.code())),
        }
    }

    #[tool(
        description = "Rename an unprotected file in its current folder. Pass a filename, not a path. Requires edit access, never overwrites, and preserves the file ID and history. Protected files and folders cannot be renamed with this tool.",
        annotations(destructive_hint = true)
    )]
    pub async fn rename_file(
        &self,
        Parameters(RenameParams { path_or_id, new_name }): Parameters<RenameParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let node = match self.resolve(&path_or_id).await {
            Ok(node) => node,
            Err(e) => return fail(format!("{} ({})", e, e.code())),
        };
        match self.services.rename_file(&self.principal, node.id, &new_name).await {
            Ok(node) => Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                "renamed to {} (id {}, version {})",
                node.path, node.id, node.version
            ))])),
            Err(e) => fail(format!("{} ({})", e, e.code())),
        }
    }

    #[tool(
        description = "Search the repository by meaning + keywords. Returns passages with file paths and heading context. This is the primary way to find context.",
        annotations(read_only_hint = true)
    )]
    async fn search_context(
        &self,
        Parameters(SearchParams {
            query,
            mode,
            scope,
            limit,
            expand,
        }): Parameters<SearchParams>,
    ) -> Result<String, ErrorData> {
        let mode = match mode.as_deref().unwrap_or("hybrid") {
            "keyword" => vctx_core::SearchMode::Keyword,
            "vector" => vctx_core::SearchMode::Vector,
            "regex" => vctx_core::SearchMode::Regex,
            _ => vctx_core::SearchMode::Hybrid,
        };
        match self
            .services
            .search_opts(
                &self.principal,
                mode,
                &query,
                scope.as_deref(),
                limit.unwrap_or(10).min(50),
                expand,
            )
            .await
        {
            Ok(hits) => {
                if hits.is_empty() {
                    return Ok("(no results)".into());
                }
                let mut out = String::new();
                for (i, h) in hits.iter().enumerate() {
                    let snip: String = h.text.chars().take(400).collect();
                    out.push_str(&format!(
                        "{}. {} § {}\n{}\n\n",
                        i + 1,
                        h.path,
                        h.heading_trail,
                        snip.trim()
                    ));
                }
                Ok(out)
            }
            Err(e) => Err(fail_err(e)),
        }
    }

    #[tool(
        description = "Propose a multi-file change for human review instead of writing directly. Preferred for risky or broad edits."
    )]
    async fn propose_change(
        &self,
        Parameters(ProposeParams { note, edits }): Parameters<ProposeParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let mut inputs = Vec::new();
        for e in edits {
            let kind = match e.kind.as_str() {
                "create" => vctx_core::EditKind::Create,
                "replace" => vctx_core::EditKind::Replace,
                "delete" => vctx_core::EditKind::Delete,
                other => {
                    return fail(format!(
                        "unknown edit kind `{other}` (use create|replace|delete)"
                    ))
                }
            };
            let node_id = match e.node_id.as_deref().map(uuid::Uuid::parse_str) {
                Some(Ok(id)) => Some(id),
                Some(Err(_)) => return fail(format!("node_id is not a uuid: {:?}", e.node_id)),
                None => None,
            };
            inputs.push(EditInput {
                kind,
                target_path: e.target_path,
                node_id,
                base_version: e.base_version,
                proposed_body: e.body,
            });
        }
        match self
            .services
            .propose_change(&self.principal, &note, inputs)
            .await
        {
            Ok(c) => Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                "change {} proposed, awaiting review",
                c.id
            ))])),
            Err(e) => fail(format!("{} ({})", e, e.code())),
        }
    }

    #[tool(
        description = "List recent changes (statuses: awaitingReviewer | applied | rejected | conflicted | partiallyApplied).",
        annotations(read_only_hint = true)
    )]
    async fn list_changes(
        &self,
        Parameters(p): Parameters<ChangeFilter>,
    ) -> Result<String, ErrorData> {
        let status = match p.status.as_deref() {
            Some(s) => match vctx_core::ChangeStatus::parse(s) {
                Some(s) => Some(s),
                None => return fail_txt(
                    "status must be awaitingReviewer|applied|rejected|conflicted|partiallyApplied",
                ),
            },
            None => None,
        };
        match self.services.list_changes(&self.principal, status).await {
            Ok(cs) => {
                if cs.is_empty() {
                    return Ok("(no changes)".into());
                }
                let mut out = String::new();
                for c in cs {
                    out.push_str(&format!(
                        "{}  {:17} {}  {}\n",
                        c.id,
                        c.status.as_str(),
                        c.author,
                        c.note
                    ));
                }
                Ok(out)
            }
            Err(e) => Err(fail_err(e)),
        }
    }

    #[tool(
        description = "Accept a change under review (applies all its edits atomically). Requires reviewer intent."
    )]
    async fn accept_change(
        &self,
        Parameters(ChangeIdParams { id }): Parameters<ChangeIdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let Ok(uuid) = uuid::Uuid::parse_str(&id) else {
            return fail("id must be a full change uuid");
        };
        match self.services.accept_change(&self.principal, uuid).await {
            Ok(c) => Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                "change {} → {}",
                c.id,
                c.status.as_str()
            ))])),
            Err(e) => fail(format!("{} ({})", e, e.code())),
        }
    }

    #[tool(description = "Reject a change under review, with a reason that is recorded.")]
    async fn reject_change(
        &self,
        Parameters(RejectParams { id, reason }): Parameters<RejectParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let Ok(uuid) = uuid::Uuid::parse_str(&id) else {
            return fail("id must be a full change uuid");
        };
        match self
            .services
            .reject_change(&self.principal, uuid, Some(&reason))
            .await
        {
            Ok(c) => Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                "change {} → {}",
                c.id,
                c.status.as_str()
            ))])),
            Err(e) => fail(format!("{} ({})", e, e.code())),
        }
    }

    #[tool(
        description = "Show one change with its edits: each edit line is `id  kind  path  [resolution]` \
                       plus the proposed content. Read this before resolve_change to get edit ids.",
        annotations(read_only_hint = true)
    )]
    pub async fn get_change(
        &self,
        Parameters(ChangeIdParams { id }): Parameters<ChangeIdParams>,
    ) -> Result<String, ErrorData> {
        let Ok(uuid) = uuid::Uuid::parse_str(&id) else {
            return fail_txt("id must be a full change uuid");
        };
        match self.services.get_change(&self.principal, uuid).await {
            Ok((c, edits)) => {
                let mut out = format!(
                    "change {}  [{}]  by {}\nnote: {}\n",
                    c.id,
                    c.status.as_str(),
                    c.author,
                    if c.note.is_empty() { "(none)" } else { &c.note },
                );
                if let Some(r) = &c.reason {
                    out.push_str(&format!("reason: {r}\n"));
                }
                out.push_str("edits:\n");
                for e in edits {
                    out.push_str(&format!(
                        "  {}  {:7} {}  [{}]\n",
                        e.id,
                        e.kind.as_str(),
                        e.target_path,
                        e.resolution.as_str()
                    ));
                    match &e.proposed_body {
                        Some(b) => out.push_str(&format!("    ```\n{}\n    ```\n", b.trim_end())),
                        None => out.push_str("    (deletes the file)\n"),
                    }
                }
                Ok(out)
            }
            Err(e) => fail_txt(format!("{} ({})", e, e.code())),
        }
    }

    #[tool(
        description = "Partially resolve a pending change: accept some edits, reject the rest. \
                       Every PENDING edit must appear in exactly one of accept/reject (edit ids \
                       from get_change). Accepted edits apply atomically like accept_change — a \
                       merge conflict rolls the whole resolve back and parks the change as \
                       conflicted. Needs full access on every target."
    )]
    pub async fn resolve_change(
        &self,
        Parameters(ResolveParams {
            id,
            accept,
            reject,
            reason,
        }): Parameters<ResolveParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let parse = |s: &str| uuid::Uuid::parse_str(s).ok();
        let Some(uuid) = parse(&id) else {
            return fail("id must be a full change uuid");
        };
        let accept: Option<Vec<uuid::Uuid>> = accept.iter().map(|s| parse(s)).collect();
        let reject: Option<Vec<uuid::Uuid>> = reject.iter().map(|s| parse(s)).collect();
        let (Some(accept), Some(reject)) = (accept, reject) else {
            return fail("accept/reject must be full edit uuids from get_change");
        };
        match self
            .services
            .resolve_change(&self.principal, uuid, &accept, &reject, reason.as_deref())
            .await
        {
            Ok(c) => Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                "change {} → {}",
                c.id,
                c.status.as_str()
            ))])),
            Err(e) => fail(format!("{} ({})", e, e.code())),
        }
    }

    #[tool(
        description = "Workspace member roster (owner-only): one line per person — user id, role, \
                       email/display, and whether an OIDC login has linked them yet.",
        annotations(read_only_hint = true)
    )]
    pub async fn list_members(&self) -> Result<String, ErrorData> {
        match self.services.list_members(&self.principal).await {
            Ok(ms) => {
                if ms.is_empty() {
                    return Ok("(no member users)".into());
                }
                let mut out = String::new();
                for m in ms {
                    out.push_str(&format!(
                        "{}  {:6}  {}  [{}]\n",
                        m.user_id,
                        m.role,
                        m.email.as_deref().or(m.display.as_deref()).unwrap_or("?"),
                        if m.subject.is_some() {
                            "linked"
                        } else {
                            "invited"
                        },
                    ));
                }
                Ok(out)
            }
            Err(e) => fail_txt(format!("{} ({})", e, e.code())),
        }
    }

    #[tool(
        description = "Workspace groups mirrored from IdP logins (owner-only): id, name, current \
                       member count. Groups are what ACL grants can address.",
        annotations(read_only_hint = true)
    )]
    pub async fn list_groups(&self) -> Result<String, ErrorData> {
        match self.services.list_groups(&self.principal).await {
            Ok(gs) => {
                if gs.is_empty() {
                    return Ok(
                        "(no groups yet — they appear as people with IdP groups log in)".into(),
                    );
                }
                let mut out = String::new();
                for g in gs {
                    out.push_str(&format!(
                        "{}  {}  ({} member{})\n",
                        g.id,
                        g.name,
                        g.members.len(),
                        if g.members.len() == 1 { "" } else { "s" }
                    ));
                }
                Ok(out)
            }
            Err(e) => fail_txt(format!("{} ({})", e, e.code())),
        }
    }
    #[tool(
        description = "List published skills (instruction packs under /.skills/) with names and descriptions. Check these before starting recurring workflows.",
        annotations(read_only_hint = true)
    )]
    async fn list_skills(&self) -> Result<String, ErrorData> {
        match self.services.list_skills(&self.principal).await {
            Ok(skills) => {
                if skills.is_empty() {
                    return Ok("(no skills published)".into());
                }
                let mut out = String::new();
                for (path, m) in skills {
                    out.push_str(&format!("{} — {}  ({})\n", m.name, m.description, path));
                }
                Ok(out)
            }
            Err(e) => Err(fail_err(e)),
        }
    }

    #[tool(
        description = "Read a published skill's full instructions by name (omit the .md).",
        annotations(read_only_hint = true)
    )]
    async fn get_skill(
        &self,
        Parameters(SkillParams { name }): Parameters<SkillParams>,
    ) -> Result<String, ErrorData> {
        match self.services.get_skill(&self.principal, &name).await {
            Ok(content) => Ok(content),
            Err(e) => fail_txt(format!("{} ({})", e, e.code())),
        }
    }

    #[tool(
        description = "Folder instruction chain (.context.md files from the root down to the target) — read before writing into a path so folder conventions are respected.",
        annotations(read_only_hint = true)
    )]
    async fn folder_context(
        &self,
        Parameters(ContextParams { path }): Parameters<ContextParams>,
    ) -> Result<String, ErrorData> {
        match self.services.folder_context(&self.principal, &path).await {
            Ok(ctx) if ctx.trim().is_empty() => {
                Ok("(no .context.md guidance for this path)".into())
            }
            Ok(ctx) => Ok(ctx),
            Err(e) => Err(fail_err(e)),
        }
    }
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SkillParams {
    /// Skill name, with or without the .md suffix.
    pub name: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ContextParams {
    /// Repository path you are about to read or write, e.g. "guides/deploy.md".
    pub path: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ChangeFilter {
    /// One of: awaitingReviewer | applied | rejected | conflicted.
    #[serde(default)]
    pub status: Option<String>,
}

#[tool_handler(
    name = "vcontext",
    version = "0.1.0",
    instructions = "vContext is a versioned context repository of markdown files. \
        Use search_context to find context before writing. Read files with read_file and \
        pass the reported version as base_version when updating so concurrent edits merge \
        safely. Prefer propose_change for multi-file or risky edits. Protected files and \
        folders route all writes through human review — that is intentional."
)]
impl ServerHandler for VctxMcp {
    #[allow(deprecated)]
    fn get_info(&self) -> ServerInfo {
        let mut info = ServerInfo::default();
        info.instructions = Some(
            "vContext: a versioned context repository of markdown for humans and agents. \
             search_context is the primary discovery tool. read_file returns id + version; \
             echo the version as base_version on update_file so concurrent edits merge. \
             Protected targets park writes for human review."
                .into(),
        );
        info.capabilities = ServerCapabilities::builder().enable_tools().build();
        info.server_info.name = "vcontext".into();
        info.server_info.version = env!("CARGO_PKG_VERSION").into();
        info
    }
}
