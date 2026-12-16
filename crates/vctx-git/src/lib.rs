//! Git interchange engine (DESIGN.md §5).
//!
//! Two directions, one invariant — **Postgres is the source of truth**:
//!
//! - **Committer**: applied changes not yet in the repo become commits,
//!   one commit per change, `Change-Id` trailer, author copied from the
//!   change's principal. A final reconcile pass guarantees the tree at
//!   head equals the live tree (drift from renames, deletions or merges
//!   becomes one clearly-marked commit).
//! - **Importer**: commits pushed to the bare repo are admitted as
//!   changes through the *ordinary* pipeline as the per-workspace `git`
//!   principal (baseline `edit`) — so protection parks them, ACLs apply,
//!   and stale writes three-way merge exactly like any other writer.
//!   True merge conflicts park as `conflicted` changes; live content is
//!   never touched.
//!
//! Ref moves are compare-and-swap: a human push racing our commit makes
//! us re-import and retry rather than clobber either side.

mod repo;

pub use repo::{Author, DiffEntry, FileOp, Repo, EMPTY_TREE};

use std::path::PathBuf;

use chrono::{DateTime, Utc};
use serde::Serialize;
use vctx_core::merge::three_way;
use vctx_core::{Id, Principal, Result};
use vctx_db::git::GitState;
use vctx_db::services::{Services, WriteOutcome};

/// Per-workspace git engine. Stateless between passes; all coordination
/// lives in the `workspace_git` row and the repo itself.
#[derive(Clone)]
pub struct GitEngine {
    services: Services,
    root: PathBuf,
}

/// What one full pass did.
#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GitPassReport {
    /// External commits admitted (importer).
    pub imported_commits: u32,
    /// Files admitted from those commits.
    pub admitted: u32,
    /// Imports held by protection or parked as conflicted.
    pub parked: u32,
    /// Applied changes committed to the repo.
    pub committed_changes: u32,
    /// Whether the safety reconcile pass wrote an aligning commit.
    pub reconciled: bool,
    /// Head both sides agree on after this pass.
    pub head: String,
    pub errors: Vec<String>,
}

/// `GET /v1/git/status` payload.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GitStatus {
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    /// Actual repo head — differs from `head` when a human pushed since
    /// the last pass.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub external_head: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending_changes: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_commit_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_import_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_status: Option<String>,
    /// Clone address for humans.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub import_principal: Option<Id>,
}

impl GitEngine {
    pub fn new(services: Services, root: impl Into<PathBuf>) -> Self {
        Self {
            services,
            root: root.into(),
        }
    }

    /// Where a workspace's bare repo lives. Deterministic, so enabling is
    /// idempotent across restarts.
    pub fn repo_path(&self, ws: Id) -> PathBuf {
        self.root.join("workspaces").join(format!("{ws}.git"))
    }

    /// Owner-gated status (the repo path is server layout, and the
    /// numbers are governance information).
    pub async fn status_for(&self, p: &Principal) -> Result<GitStatus> {
        self.services.require_full(p, "reading git status").await?;
        let Some(state) = vctx_db::git::get(self.services.db_pool(), p.workspace_id).await? else {
            return Ok(GitStatus {
                enabled: false,
                repo_path: None,
                head: None,
                external_head: None,
                pending_changes: None,
                last_commit_at: None,
                last_import_at: None,
                last_status: None,
                import_principal: None,
            });
        };
        let repo = Repo::new(&state.repo_path);
        let external_head = repo.head().await?;
        let pending = vctx_db::git::pending_count(self.services.db_pool(), p.workspace_id).await?;
        Ok(GitStatus {
            enabled: state.enabled,
            repo_path: Some(state.repo_path.clone()),
            head: Some(state.head.clone()),
            external_head,
            pending_changes: Some(pending),
            last_commit_at: state.last_commit_at,
            last_import_at: state.last_import_at,
            last_status: state.last_status.clone(),
            import_principal: Some(state.import_principal),
        })
    }

    /// Owner-gated enable-and-run: first sync turns git on for the
    /// workspace (creating the repo and the importer principal's grant).
    pub async fn sync_for(&self, p: &Principal) -> Result<GitPassReport> {
        self.services.require_full(p, "running git sync").await?;
        let path = self.repo_path(p.workspace_id);
        let state = vctx_db::git::enable(
            self.services.db_pool(),
            p.workspace_id,
            &path.to_string_lossy(),
        )
        .await?;
        self.sync(&state).await
    }

    /// Scheduler entry: one pass for every enabled workspace.
    pub async fn tick(&self) {
        let states = match vctx_db::git::list_enabled(self.services.db_pool()).await {
            Ok(s) => s,
            Err(err) => {
                tracing::warn!(error = %err, "git pass: could not list enabled workspaces");
                return;
            }
        };
        for state in states {
            match self.sync(&state).await {
                Ok(report) => {
                    if report.imported_commits + report.committed_changes > 0 || report.reconciled {
                        tracing::info!(workspace = %state.workspace_id,
                            committed = report.committed_changes, imported = report.imported_commits,
                            parked = report.parked, reconciled = report.reconciled, "git pass done");
                    }
                }
                Err(err) => {
                    tracing::warn!(workspace = %state.workspace_id, error = %err, "git pass failed")
                }
            }
        }
    }

    /// Full pass: import what humans pushed, commit what the database has,
    /// reconcile any drift. Retries when a push races our ref update.
    pub async fn sync(&self, state: &GitState) -> Result<GitPassReport> {
        let repo = Repo::new(&state.repo_path);
        repo.init().await?;
        let mut report = GitPassReport::default();
        let mut head = state.head.clone();

        let mut raced = true;
        for _attempt in 0..3 {
            self.import_pass(&repo, state, &mut head, &mut report)
                .await?;
            let commit_raced = self
                .commit_pass(&repo, state, &mut head, &mut report)
                .await?;
            let reconcile_raced = self
                .reconcile_pass(&repo, state, &mut head, &mut report)
                .await?;
            raced = commit_raced || reconcile_raced;
            if !raced {
                break;
            }
            // A human pushed while we were moving the ref: re-import and
            // try again so neither side loses work.
            report
                .errors
                .push("external push raced our commit; retrying".into());
        }
        if raced {
            report
                .errors
                .push("gave up after repeated races with external pushes".into());
        }
        report.head = head.clone();
        let status = summarize(&report);
        vctx_db::git::set_head(
            self.services.db_pool(),
            state.workspace_id,
            &head,
            report.committed_changes > 0 || report.reconciled,
            report.imported_commits > 0,
            &status,
        )
        .await?;
        Ok(report)
    }

    fn git_principal(&self, state: &GitState) -> Principal {
        Services::git_principal(state.workspace_id, state.import_principal)
    }

    // ------------------------------------------------------------- importer

    async fn import_pass(
        &self,
        repo: &Repo,
        state: &GitState,
        head: &mut String,
        report: &mut GitPassReport,
    ) -> Result<()> {
        let Some(ext_head) = repo.head().await? else {
            return Ok(());
        };
        if ext_head == *head {
            return Ok(());
        }
        let gp = self.git_principal(state);
        // Paths already parked from an earlier import: do not pile up a
        // second pending/conflicted change for the same path.
        let mut already_parked: std::collections::HashSet<String> =
            vctx_db::git::parked_git_paths(self.services.db_pool(), state.workspace_id)
                .await?
                .into_iter()
                .collect();

        // Unknown or rewritten base → replay everything from scratch
        // (the pipeline is idempotent: writes equal to live content skip).
        let known_base = !head.is_empty() && repo.is_ancestor(head, &ext_head).await?;
        if !known_base && !head.is_empty() {
            report
                .errors
                .push("external history rewritten; replaying from the root".into());
        }
        let commits = repo
            .commits(if known_base { Some(head) } else { None }, &ext_head)
            .await?;

        let mut base = if known_base { Some(head.clone()) } else { None };
        let count = commits.len() as u32;
        for commit in commits {
            let entries = repo.diff_name_status(base.as_deref(), &commit).await?;
            for entry in entries {
                if unsafe_path(&entry.path) || entry.old.as_deref().is_some_and(unsafe_path) {
                    report
                        .errors
                        .push(format!("skipped unsafe path in {commit}"));
                    continue;
                }
                let outcome = match entry.status {
                    'A' | 'M' | 'C' => {
                        self.import_upsert(
                            &gp,
                            repo,
                            &commit,
                            base.as_deref(),
                            &entry.path,
                            &entry.path,
                            &mut already_parked,
                        )
                        .await
                    }
                    'D' => self.import_delete(&gp, &entry.path).await,
                    'R' => {
                        let old = entry.old.clone().unwrap_or_default();
                        match self.apply_move(&gp, &old, &entry.path).await {
                            Ok(()) => {
                                self.import_upsert(
                                    &gp,
                                    repo,
                                    &commit,
                                    base.as_deref(),
                                    &entry.path,
                                    &old,
                                    &mut already_parked,
                                )
                                .await
                            }
                            Err(err) => Err(err),
                        }
                    }
                    _ => Ok(Impact::Skipped),
                };
                match outcome {
                    Ok(Impact::Admitted) => report.admitted += 1,
                    Ok(Impact::Parked) => {
                        report.parked += 1;
                        already_parked.insert(entry.path.clone());
                    }
                    Ok(Impact::Skipped) => {}
                    Err(err) => report
                        .errors
                        .push(format!("{}@{commit}: {err}", entry.path)),
                }
            }
            base = Some(commit);
        }
        report.imported_commits += count;
        *head = ext_head;
        Ok(())
    }

    /// Admit one file version as the git principal. `path` is where it
    /// lives now, `base_path` where it lived at the merge base (renames).
    #[allow(clippy::too_many_arguments)]
    async fn import_upsert(
        &self,
        gp: &Principal,
        repo: &Repo,
        commit: &str,
        base_ref: Option<&str>,
        path: &str,
        base_path: &str,
        already_parked: &mut std::collections::HashSet<String>,
    ) -> Result<Impact> {
        // A git-parked change already awaits review on this path: it is
        // the authoritative proposal until a human decides.
        if already_parked.contains(path) {
            return Ok(Impact::Skipped);
        }
        let Some(bytes) = repo.show(commit, path).await? else {
            return Ok(Impact::Skipped);
        };
        let Ok(body) = String::from_utf8(bytes) else {
            tracing::debug!(path, "git import: skipping binary file");
            return Ok(Impact::Skipped);
        };
        match self.services.get_node_by_path(gp, path).await {
            Ok(node) => {
                let (_, live) = self.services.get_content(gp, node.id).await?;
                if live == body {
                    return Ok(Impact::Skipped);
                }
                // Three-way against the state the push was based on:
                // base → (live, theirs). Clean merges apply; true
                // conflicts park and never touch live content.
                let base_body = match base_ref {
                    Some(b) => repo
                        .show(b, base_path)
                        .await?
                        .map(|b| String::from_utf8_lossy(&b).into_owned())
                        .unwrap_or_default(),
                    None => String::new(),
                };
                let wanted = if live == base_body {
                    body
                } else {
                    match three_way(&base_body, &live, &body) {
                        Ok(merged) => merged,
                        Err(_) => {
                            let note = format!("git import of `{path}` from {commit}");
                            self.services
                                .park_import_conflict(
                                    gp,
                                    &note,
                                    node.id,
                                    path,
                                    Some(node.version),
                                    &body,
                                )
                                .await?;
                            return Ok(Impact::Parked);
                        }
                    }
                };
                if wanted == live {
                    return Ok(Impact::Skipped);
                }
                match self
                    .services
                    .put_content(gp, node.id, &wanted, Some(node.version))
                    .await?
                {
                    WriteOutcome::Applied { .. } => Ok(Impact::Admitted),
                    WriteOutcome::PendingReview(_) => Ok(Impact::Parked),
                }
            }
            Err(vctx_core::Error::NotFound { .. }) => {
                let (_change, node) = self.services.create_file(gp, path, &body).await?;
                Ok(if node.is_some() {
                    Impact::Admitted
                } else {
                    Impact::Parked
                })
            }
            Err(err) => Err(err),
        }
    }

    async fn import_delete(&self, gp: &Principal, path: &str) -> Result<Impact> {
        match self.services.get_node_by_path(gp, path).await {
            Ok(node) => {
                // Protected targets refuse with Conflict; the reconcile
                // pass puts the file back in the repo until a human acts.
                self.services.delete(gp, node.id, false).await?;
                Ok(Impact::Admitted)
            }
            Err(vctx_core::Error::NotFound { .. }) => Ok(Impact::Skipped),
            Err(err) => Err(err),
        }
    }

    /// Git has no folder moves: a rename record moves one file. Map it
    /// onto the ordinary rename/move operations (node ids stay stable).
    async fn apply_move(&self, gp: &Principal, old: &str, new: &str) -> Result<()> {
        let node = match self.services.get_node_by_path(gp, old).await {
            Ok(n) => n,
            // Never imported (e.g. created before git was enabled under a
            // different path): the upsert that follows creates it.
            Err(vctx_core::Error::NotFound { .. }) => return Ok(()),
            Err(err) => return Err(err),
        };
        let segs: Vec<&str> = new.split('/').collect();
        let name = segs[segs.len() - 1];
        let parent_path = segs[..segs.len() - 1].join("/");
        let current_parent = dirname(&node.path);
        if parent_path != current_parent {
            let parent_id = if parent_path.is_empty() {
                None
            } else {
                self.services.create_folder(gp, &parent_path).await?;
                Some(self.services.get_node_by_path(gp, &parent_path).await?.id)
            };
            self.services
                .update_node(gp, node.id, None, Some(parent_id), None)
                .await?;
        }
        if node.name != name {
            self.services
                .update_node(gp, node.id, Some(name), None, None)
                .await?;
        }
        Ok(())
    }

    // ------------------------------------------------------------ committer

    async fn commit_pass(
        &self,
        repo: &Repo,
        state: &GitState,
        head: &mut String,
        report: &mut GitPassReport,
    ) -> Result<bool> {
        let pending =
            vctx_db::git::pending_changes(self.services.db_pool(), state.workspace_id).await?;
        if pending.is_empty() {
            return Ok(false);
        }
        let mut cur = head.clone();
        for change in pending {
            let mut ops = Vec::new();
            for ed in &change.edits {
                match ed.kind.as_str() {
                    "delete" => ops.push(FileOp::Delete {
                        path: ed.path.clone(),
                    }),
                    _ if ed.live => ops.push(FileOp::Upsert {
                        path: ed.path.clone(),
                        body: ed.body.clone().unwrap_or_default(),
                    }),
                    // created/replaced and then deleted again: the delete
                    // (this or a later change) owns the path; reconcile
                    // sweeps anything left over.
                    _ => {}
                }
            }
            let base: Option<&str> = if cur.is_empty() { None } else { Some(&cur) };
            if ops.is_empty() {
                vctx_db::git::mark_committed(self.services.db_pool(), &[change.id], &cur).await?;
                continue;
            }
            let author_name = change.author.clone();
            let email = author_email(&change.author);
            let msg = commit_message(
                &change.note,
                &change.edits[0].kind,
                &change.edits[0].path,
                change.id,
            );
            let built = repo
                .commit_tree(
                    base,
                    &ops,
                    &msg,
                    &Author {
                        name: &author_name,
                        email: &email,
                        when: change.created_at.timestamp(),
                    },
                )
                .await?;
            match built {
                None => {
                    // No net content change (typical for commits that the
                    // importer itself admitted): stamp and move on.
                    vctx_db::git::mark_committed(self.services.db_pool(), &[change.id], &cur)
                        .await?;
                }
                Some(sha) => {
                    if !repo.update_ref(&sha, base).await? {
                        // Ref moved under us (human push). These changes
                        // are still uncommitted — the retry re-imports
                        // first and rebuilds on top.
                        return Ok(true);
                    }
                    vctx_db::git::mark_committed(self.services.db_pool(), &[change.id], &sha)
                        .await?;
                    report.committed_changes += 1;
                    cur = sha;
                }
            }
        }
        *head = cur;
        Ok(false)
    }

    /// The §5 safety net: whatever happened, the tree at head must equal
    /// the live tree — except paths a git import left parked for review,
    /// which keep the pushed content until a human decides.
    /// Returns `true` when a push raced the ref update.
    async fn reconcile_pass(
        &self,
        repo: &Repo,
        state: &GitState,
        head: &mut String,
        report: &mut GitPassReport,
    ) -> Result<bool> {
        let live = vctx_db::git::live_files(self.services.db_pool(), state.workspace_id).await?;
        let parked =
            vctx_db::git::parked_git_paths(self.services.db_pool(), state.workspace_id).await?;
        let cur = if head.is_empty() {
            None
        } else {
            Some(head.clone())
        };
        let tree = match &cur {
            Some(c) => repo.tree(c).await?,
            None => Default::default(),
        };
        let mut ops = Vec::new();
        let mut live_paths = std::collections::BTreeSet::new();
        for f in &live {
            live_paths.insert(f.path.as_str());
            if parked.iter().any(|p| p == &f.path) {
                continue;
            }
            match tree.get(&f.path) {
                Some(sha) if *sha == repo::blob_id(f.body.as_bytes()) => {}
                _ => ops.push(FileOp::Upsert {
                    path: f.path.clone(),
                    body: f.body.clone(),
                }),
            }
        }
        for path in tree.keys() {
            if !live_paths.contains(path.as_str()) && !parked.iter().any(|p| p == path) {
                ops.push(FileOp::Delete { path: path.clone() });
            }
        }
        if ops.is_empty() {
            return Ok(false);
        }
        let now = Utc::now().timestamp();
        let built = repo
            .commit_tree(
                cur.as_deref(),
                &ops,
                "reconcile: align repository with live content\n\nX-VContext-Reconcile: true",
                &Author {
                    name: "vcontext",
                    email: "reconcile@vcontext.local",
                    when: now,
                },
            )
            .await?;
        match built {
            None => Ok(false),
            Some(sha) => {
                if !repo.update_ref(&sha, cur.as_deref()).await? {
                    return Ok(true);
                }
                report.reconciled = true;
                *head = sha;
                Ok(false)
            }
        }
    }
}

enum Impact {
    Admitted,
    Parked,
    Skipped,
}

/// Reject paths that could escape the repository (external input).
fn unsafe_path(path: &str) -> bool {
    path.is_empty() || path.starts_with('/') || path.split('/').any(|s| s == ".." || s.is_empty())
}

fn dirname(path: &str) -> String {
    match path.rfind('/') {
        Some(i) => path[..i].to_string(),
        None => String::new(),
    }
}

/// `api:demo-key` → `api-demo-key@vcontext.local` (git-valid email).
fn author_email(actor: &str) -> String {
    let slug: String = actor
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '.' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let slug = slug.trim_matches(|c| c == '-' || c == '.').to_string();
    let slug = if slug.is_empty() {
        "actor".into()
    } else {
        slug
    };
    format!("{slug}@vcontext.local")
}

fn commit_message(note: &str, kind: &str, path: &str, change_id: Id) -> String {
    let verb = match kind {
        "create" => "add",
        "delete" => "remove",
        _ => "update",
    };
    let note = note.trim();
    let subject = if note.is_empty() {
        format!("{verb} {path}")
    } else {
        note.lines().next().unwrap_or("").trim().to_string()
    };
    format!("{subject}\n\nChange-Id: {change_id}\n")
}

fn summarize(r: &GitPassReport) -> String {
    let mut bits = Vec::new();
    if r.committed_changes > 0 {
        bits.push(format!("{} committed", r.committed_changes));
    }
    if r.imported_commits > 0 {
        bits.push(format!(
            "{} imported ({} files, {} parked)",
            r.imported_commits, r.admitted, r.parked
        ));
    }
    if r.reconciled {
        bits.push("reconciled".into());
    }
    if bits.is_empty() {
        "ok: in sync".into()
    } else if r.errors.is_empty() {
        bits.join(", ")
    } else {
        format!(
            "{}; {} errors (first: {})",
            bits.join(", "),
            r.errors.len(),
            r.errors[0]
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{author_email, commit_message, dirname, unsafe_path, EMPTY_TREE};
    use vctx_core::new_id;

    #[test]
    fn unsafe_paths_are_refused() {
        assert!(unsafe_path(""));
        assert!(unsafe_path("/abs"));
        assert!(unsafe_path("ok/../../escape"));
        assert!(unsafe_path("double//slash"));
        assert!(!unsafe_path("guides/deploy.md"));
        assert!(!unsafe_path(".context.md"));
    }

    #[test]
    fn dirname_of_tree_paths() {
        assert_eq!(dirname("a/b/c.md"), "a/b");
        assert_eq!(dirname("top.md"), "");
    }

    #[test]
    fn author_emails_are_git_valid() {
        assert_eq!(author_email("api:demo-key"), "api-demo-key@vcontext.local");
        assert_eq!(
            author_email("source:git docs!"),
            "source-git-docs@vcontext.local"
        );
        assert_eq!(author_email(":::"), "actor@vcontext.local");
    }

    #[test]
    fn commit_messages_carry_change_id_and_verbs() {
        let id = new_id();
        let msg = commit_message("", "create", "a/b.md", id);
        assert!(msg.starts_with("add a/b.md\n"));
        assert!(msg.contains(&format!("Change-Id: {id}")));
        let noted = commit_message("two lines\nhere", "delete", "x", id);
        assert!(noted.starts_with("two lines\n"));
    }

    #[test]
    fn empty_tree_is_the_known_constant() {
        // git hash-object -t tree /dev/null
        assert_eq!(EMPTY_TREE, "4b825dc642cb6eb9a060e54bf8d69288fbee4904");
    }
}
