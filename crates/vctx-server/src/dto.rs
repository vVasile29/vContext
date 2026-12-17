//! Wire-format request bodies. camelCase to match the documented API
//! contract; responses reuse the `vctx-core` model types directly.

use serde::Deserialize;
use serde_json::Value;
use uuid::Uuid;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateFileReq {
    pub path: String,
    #[serde(default)]
    pub content: String,
}

#[derive(Debug, Deserialize)]
pub struct CreateFolderReq {
    pub path: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PutContentReq {
    pub body: String,
    /// The version this write was based on. Stale bases merge; omit to
    /// force-overwrite.
    pub base_version: Option<i32>,
}

/// Exactly one of name / parentId / protected (enforced by the service).
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateFileReq {
    pub name: Option<String>,
    pub parent_id: Option<Option<Uuid>>,
    pub protected: Option<bool>,
}

#[derive(Debug, Deserialize)]
// The documented REST contract (docs/API.md) is camelCase like every other
// payload; the snake_case aliases keep earlier senders working.
#[serde(rename_all = "camelCase")]
pub struct EditReq {
    /// "create" | "replace" | "delete"
    pub kind: String,
    #[serde(alias = "target_path")]
    pub target_path: String,
    #[serde(default, alias = "node_id")]
    pub node_id: Option<Uuid>,
    #[serde(default, alias = "base_version")]
    pub base_version: Option<i32>,
    #[serde(default)]
    pub body: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ProposeChangeReq {
    #[serde(default)]
    pub note: String,
    pub edits: Vec<EditReq>,
}

#[derive(Debug, Deserialize)]
pub struct SearchReq {
    /// "hybrid" (default) | "keyword" | "vector" | "regex"
    #[serde(default)]
    pub mode: Option<String>,
    pub query: String,
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
    /// "passages" (default) | "files" — files returns distinct files with
    /// full live content, ranked by best passage.
    #[serde(default)]
    pub target: Option<String>,
    /// Hybrid-only query expansion (needs an LLM configured server-side).
    /// Omit = server default (on when configured); `false` forces off.
    #[serde(default)]
    pub expand: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub struct RejectReq {
    #[serde(default)]
    pub reason: Option<String>,
}

/// Partial resolution: every pending edit of the change must appear in
/// exactly one of `accept` / `reject`.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolveReq {
    #[serde(default)]
    pub accept: Vec<Uuid>,
    #[serde(default)]
    pub reject: Vec<Uuid>,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct CreateKeyReq {
    pub name: String,
}

/// Grant a level (`none|read|edit|full`) on a folder subtree; omitting the
/// path sets the principal's workspace baseline. Target: `keyId` shorthand
/// for API keys, or `principalType` + `principalId` (`api_key|user|group`).
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GrantReq {
    #[serde(default)]
    pub key_id: Option<Uuid>,
    #[serde(default)]
    pub principal_type: Option<String>,
    #[serde(default)]
    pub principal_id: Option<Uuid>,
    #[serde(default)]
    pub path: Option<String>,
    pub level: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RevokeReq {
    #[serde(default)]
    pub key_id: Option<Uuid>,
    #[serde(default)]
    pub principal_type: Option<String>,
    #[serde(default)]
    pub principal_id: Option<Uuid>,
    #[serde(default)]
    pub path: Option<String>,
}

/// Pre-provision a workspace member: identified by IdP `subject` and/or
/// `email` (email is how invitations work before the user has ever
/// logged in). `role` is owner|admin|member.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AddMemberReq {
    #[serde(default)]
    pub subject: Option<String>,
    #[serde(default)]
    pub email: Option<String>,
    #[serde(default)]
    pub display: Option<String>,
    pub role: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetRoleReq {
    pub role: String,
}

/// Workspace access defaults: the baselines the admin/member roles start
/// from (the "default access" knobs).
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceSettingsReq {
    pub admin_baseline: String,
    pub member_baseline: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateSourceReq {
    pub name: String,
    pub connector: String,
    #[serde(default)]
    pub config: serde_json::Value,
    pub target_path: String,
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub schedule_secs: Option<i32>,
}

#[derive(Debug, Deserialize)]
pub struct PublishSkillReq {
    pub name: String,
    pub content: String,
}

/// Free-form JSON body fallback so accept with empty body works.
#[allow(dead_code)]
pub type EmptyBody = Option<Value>;
