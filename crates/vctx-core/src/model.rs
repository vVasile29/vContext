use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Stable identifier for nodes, changes, workspaces, generations.
///
/// UUIDv7: time-ordered, so indexes stay hot on insert and ids sort by
/// creation. Ids NEVER change across rename or move — clients may cache
/// them forever; paths may move underneath them.
pub type Id = Uuid;

/// Generate a new stable id.
pub fn new_id() -> Id {
    Uuid::now_v7()
}

/// Who is acting. POC transports are API keys and connector sources; the
/// shape already allows users/groups later without touching call sites.
#[derive(Debug, Clone, Serialize)]
pub struct Principal {
    pub workspace_id: Id,
    /// The credential's stable id — the ACL principal.
    pub key_id: Id,
    /// Display name of the credential (API key name / source name).
    pub actor: String,
    /// Which ACL principal namespace `key_id` lives in.
    pub kind: PrincipalKind,
    /// Workspace group ids this principal belongs to (OIDC users only;
    /// empty for keys and sources). Widens grants in the ACL evaluation.
    #[serde(default)]
    pub groups: Vec<Id>,
}

/// Principal namespaces. Both are addressed by the same ACL table: a
/// connector source gets a baseline + subtree grant exactly like a key,
/// so "connector output obeys protection and ACLs" needs no extra rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PrincipalKind {
    ApiKey,
    Source,
    Git,
    /// A workspace member authenticated via OIDC (Keycloak). ACL grants
    /// may also address `group` principals; a user's effective level is
    /// max(role baseline, own grants, group grants) — computed in SQL.
    User,
}

impl PrincipalKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            PrincipalKind::ApiKey => "api_key",
            PrincipalKind::Source => "source",
            PrincipalKind::Git => "git",
            PrincipalKind::User => "user",
        }
    }
}

/// Access levels, ordered. `none < read < edit < full`.
///
/// Inheritance rule (the reference product parity, by construction): the effective level
/// is the **max** over the principal's workspace baseline and every grant
/// on the node or any ancestor — so grants can only *widen* deeper into
/// the tree, never narrow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    None,
    Read,
    Edit,
    Full,
}

impl Level {
    pub fn as_str(&self) -> &'static str {
        match self {
            Level::None => "none",
            Level::Read => "read",
            Level::Edit => "edit",
            Level::Full => "full",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "none" => Level::None,
            "read" => Level::Read,
            "edit" => Level::Edit,
            "full" => Level::Full,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NodeKind {
    File,
    Folder,
}

impl NodeKind {
    /// The wire/storage spelling, mirroring the serde rename.
    pub fn as_str(&self) -> &'static str {
        match self {
            NodeKind::File => "file",
            NodeKind::Folder => "folder",
        }
    }
}

/// A file or folder in the context repository tree.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Node {
    pub id: Id,
    pub workspace_id: Id,
    pub kind: NodeKind,
    pub name: String,
    pub parent_id: Option<Id>,
    /// Protected nodes only change via an accepted review. Protection is
    /// inherited from parent folders.
    pub protected: bool,
    /// Fully resolved path, e.g. `guides/deploy.md`. A view, not identity.
    pub path: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
    /// Current content version (files only; 0 for folders).
    pub version: i32,
    /// id of the change that produced the current version.
    pub last_change_id: Option<Id>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ChangeStatus {
    /// Waiting for a reviewer (protected target or explicit proposal).
    AwaitingReviewer,
    /// All edits applied; live content updated.
    Applied,
    /// Rejected by a reviewer. Live content untouched.
    Rejected,
    /// At least one edit could not merge; needs an explicit resolution.
    Conflicted,
    /// A partial resolve applied some edits and rejected others.
    PartiallyApplied,
}

impl ChangeStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            ChangeStatus::AwaitingReviewer => "awaitingReviewer",
            ChangeStatus::Applied => "applied",
            ChangeStatus::Rejected => "rejected",
            ChangeStatus::Conflicted => "conflicted",
            ChangeStatus::PartiallyApplied => "partiallyApplied",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "awaitingReviewer" => ChangeStatus::AwaitingReviewer,
            "applied" => ChangeStatus::Applied,
            "rejected" => ChangeStatus::Rejected,
            "conflicted" => ChangeStatus::Conflicted,
            "partiallyApplied" => ChangeStatus::PartiallyApplied,
            _ => return None,
        })
    }
}

/// Per-edit outcome inside a change. Every edit starts `pending`; accept,
/// reject and partial resolve settle them. A change whose edits are all
/// settled (a partial resolve that conflicted) keeps its decisions — a
/// retry after conflict means proposing fresh changes, not re-deciding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum EditResolution {
    Pending,
    Applied,
    Rejected,
}

impl EditResolution {
    pub fn as_str(&self) -> &'static str {
        match self {
            EditResolution::Pending => "pending",
            EditResolution::Applied => "applied",
            EditResolution::Rejected => "rejected",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "pending" => EditResolution::Pending,
            "applied" => EditResolution::Applied,
            "rejected" => EditResolution::Rejected,
            _ => return None,
        })
    }
}

/// A change: one atomic unit of intent over the repository. Even a single
/// file write is a change, so review, history and audit have one path for
/// humans, agents and connectors alike.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Change {
    pub id: Id,
    pub workspace_id: Id,
    pub author: String,
    pub note: String,
    pub status: ChangeStatus,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub decided_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Reviewer comment (accept note / reject reason).
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EditKind {
    /// Create a new file at `target_path`.
    Create,
    /// Replace the content of an existing file.
    Replace,
    /// Delete a file.
    Delete,
}

impl EditKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            EditKind::Create => "create",
            EditKind::Replace => "replace",
            EditKind::Delete => "delete",
        }
    }
}

/// One proposed touch of one file inside a change.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Edit {
    pub id: Id,
    pub change_id: Id,
    /// Target file. Null for `Create` until the change is applied.
    pub node_id: Option<Id>,
    /// Path used to resolve a `Create` (and for display on the rest).
    pub target_path: String,
    pub kind: EditKind,
    /// Version this edit was written against; stale edits merge against
    /// live content when applied.
    pub base_version: Option<i32>,
    /// New content; null for `Delete`.
    pub proposed_body: Option<String>,
    /// Reviewer outcome for this edit. `pending` until a review settles it.
    pub resolution: EditResolution,
}

/// Which retrieval engine(s) a search uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SearchMode {
    /// BM25-style keyword + vector, fused with reciprocal rank fusion.
    #[default]
    Hybrid,
    Keyword,
    Vector,
    /// RE2 regex over passage text. Never ranked, never expanded.
    Regex,
}

/// One retrieval result. Always a passage plus enough context to cite it.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchHit {
    pub file_id: Id,
    pub path: String,
    /// e.g. `Guides > Deploy > Rollbacks` — tells the reader where in the
    /// document the passage lives.
    pub heading_trail: String,
    pub text: String,
    pub score: f64,
}

/// A distinct file matched by a `files`-target search, carrying its full
/// live content — the passage hits' "give me the documents" counterpart.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileHit {
    pub file_id: Id,
    pub path: String,
    pub content: String,
    /// Best passage score inside this file.
    pub score: f64,
}

/// One chunk produced by the markdown-aware chunker.#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chunk {
    pub text: String,
    pub heading_trail: String,
}

/// Bootstrap request creating the first workspace + API key. Only accepted
/// while the deployment has no keys at all (one-shot init).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitRequest {
    pub workspace: String,
    pub key_name: String,
}

/// Response of [`InitRequest`]: the ONLY time the plaintext key exists.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InitResponse {
    pub workspace_id: Id,
    pub key_name: String,
    pub plaintext_key: String,
}
