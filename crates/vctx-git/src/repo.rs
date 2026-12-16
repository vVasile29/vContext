//! Thin async wrapper over the `git` CLI for one **bare** repository.
//!
//! Only plumbing commands are used (`hash-object`, `update-index`,
//! `write-tree`, `commit-tree`, `update-ref`): the committer builds
//! commits directly from database state without ever checking a tree out
//! into a working directory, so there is no scratch space to corrupt and
//! no lock contention with human clones (which talk to the bare repo over
//! ordinary push/fetch).
//!
//! `update_ref` is compare-and-swap: a human push that lands between our
//! read and our write makes the commit fail loudly instead of silently
//! clobbering the pushed history.

use std::path::{Path, PathBuf};
use std::process::Stdio;

use sha1::{Digest, Sha1};
use tokio::process::Command;
use vctx_core::{Error, Result};

/// The empty tree — diffing "nothing" to a commit against it.
pub const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
/// The branch both sides agree on.
pub const BRANCH: &str = "refs/heads/main";

fn storage(msg: impl Into<String>) -> Error {
    Error::Storage(format!("git: {}", msg.into()))
}

/// Git blob id: `sha1("blob <len>\0" + content)`. Computing it locally
/// lets the reconciler compare database content against `ls-tree` shas
/// without any git round-trips.
pub fn blob_id(content: &[u8]) -> String {
    let mut h = Sha1::new();
    h.update(format!("blob {}\0", content.len()).as_bytes());
    h.update(content);
    hex::encode(h.finalize())
}

/// A file operation for building a commit.
#[derive(Debug, Clone)]
pub enum FileOp {
    Upsert { path: String, body: String },
    Delete { path: String },
}

impl FileOp {
    pub fn path(&self) -> &str {
        match self {
            FileOp::Upsert { path, .. } | FileOp::Delete { path } => path,
        }
    }
}

/// Identity to stamp a commit with.
#[derive(Debug, Clone)]
pub struct Author<'a> {
    pub name: &'a str,
    pub email: &'a str,
    /// Unix seconds.
    pub when: i64,
}

/// One entry of a `diff --name-status -M` between two commits.
#[derive(Debug)]
pub struct DiffEntry {
    /// `A`, `M`, `D`, `R`, `C`, `T` (type change handled as delete+add).
    pub status: char,
    /// Source path for renames/copies.
    pub old: Option<String>,
    /// Target path (absent for deletes after normalization).
    pub path: String,
}

#[derive(Debug, Clone)]
pub struct Repo {
    path: PathBuf,
}

impl Repo {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    async fn run(&self, args: &[&str], env: &[(&str, String)]) -> Result<Vec<u8>> {
        let mut cmd = Command::new("git");
        cmd.arg("-C")
            .arg(&self.path)
            .args(args)
            .envs(env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let out = cmd
            .spawn()
            .map_err(|err| storage(format!("spawn git: {err}")))?
            .wait_with_output()
            .await
            .map_err(|err| storage(format!("wait git: {err}")))?;
        if !out.status.success() {
            return Err(storage(format!(
                "`git {}` failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        Ok(out.stdout)
    }

    /// Run with `Ok(None)` when the command fails — for probes whose
    /// failure is an expected answer (`rev-parse` on an unborn branch).
    async fn try_run(&self, args: &[&str]) -> Result<Option<Vec<u8>>> {
        match self.run(args, &[]).await {
            Ok(out) => Ok(Some(out)),
            Err(Error::Storage(msg)) if msg.contains("failed:") => Ok(None),
            Err(other) => Err(other),
        }
    }

    /// Run feeding stdin, returning stdout.
    async fn run_with_stdin(
        &self,
        args: &[&str],
        env: &[(&str, String)],
        input: &[u8],
    ) -> Result<Vec<u8>> {
        let mut cmd = Command::new("git");
        cmd.arg("-C")
            .arg(&self.path)
            .args(args)
            .envs(env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd
            .spawn()
            .map_err(|err| storage(format!("spawn git: {err}")))?;
        if let Some(mut stdin) = child.stdin.take() {
            tokio::io::AsyncWriteExt::write_all(&mut stdin, input)
                .await
                .map_err(|err| storage(format!("git stdin: {err}")))?;
            // Dropping stdin closes the pipe and lets git finish.
        }
        let out = child
            .wait_with_output()
            .await
            .map_err(|err| storage(format!("wait git: {err}")))?;
        if !out.status.success() {
            return Err(storage(format!(
                "`git {}` failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        Ok(out.stdout)
    }

    /// Create the bare repo if it does not exist yet, pinned to `main`.
    pub async fn init(&self) -> Result<()> {
        if self.path.join("HEAD").exists() {
            return Ok(());
        }
        tokio::fs::create_dir_all(&self.path)
            .await
            .map_err(|err| storage(format!("create dir: {err}")))?;
        self.run(&["init", "--bare", "."], &[]).await?;
        self.run(&["symbolic-ref", "HEAD", BRANCH], &[]).await?;
        // Deployment hygiene: the daemon must never depend on the host's
        // signing or autocrlf habits.
        self.run(&["config", "commit.gpgsign", "false"], &[])
            .await?;
        self.run(&["config", "receive.denyDeletes", "true"], &[])
            .await?;
        Ok(())
    }

    /// Current branch head, `None` on a repo without commits.
    pub async fn head(&self) -> Result<Option<String>> {
        Ok(self
            .try_run(&["rev-parse", "--verify", "-q", BRANCH])
            .await?
            .map(|b| String::from_utf8_lossy(&b).trim().to_string())
            .filter(|s| !s.is_empty()))
    }

    /// Is `ancestor` contained in the history of `descendant`?
    pub async fn is_ancestor(&self, ancestor: &str, descendant: &str) -> Result<bool> {
        Ok(self
            .try_run(&["merge-base", "--is-ancestor", ancestor, descendant])
            .await?
            .is_some())
    }

    /// Commit shas reachable from `to` (oldest first), excluding those
    /// reachable from `from` when given.
    pub async fn commits(&self, from: Option<&str>, to: &str) -> Result<Vec<String>> {
        let range = match from {
            Some(f) if !f.is_empty() => format!("{f}..{to}"),
            _ => to.to_string(),
        };
        let out = self.run(&["rev-list", "--reverse", &range], &[]).await?;
        Ok(String::from_utf8_lossy(&out)
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| l.trim().to_string())
            .collect())
    }

    /// Rename-aware name-status diff between a commit (or the empty tree)
    /// and another commit.
    pub async fn diff_name_status(&self, from: Option<&str>, to: &str) -> Result<Vec<DiffEntry>> {
        let base = match from {
            Some(f) if !f.is_empty() => f.to_string(),
            _ => EMPTY_TREE.to_string(),
        };
        let raw = self
            .run(&["diff", "-M", "--name-status", "-z", &base, to, "--"], &[])
            .await?;
        let parts: Vec<String> = raw
            .split(|b| *b == 0)
            .filter(|e| !e.is_empty())
            .map(|p| String::from_utf8_lossy(p).into_owned())
            .collect();
        let mut entries = Vec::new();
        let mut i = 0;
        while i < parts.len() {
            let status_raw = &parts[i];
            i += 1;
            let Some(status) = status_raw.chars().next() else {
                continue;
            };
            if status == 'R' || status == 'C' {
                // rename/copy carries two paths: source then target
                let old = parts.get(i).cloned();
                let path = parts.get(i + 1).cloned();
                i += 2;
                if let Some(path) = path {
                    entries.push(DiffEntry { status, old, path });
                }
            } else if status == 'T' {
                // file ↔ symlink/directory: replace content with the
                // plain-file version; nothing smarter is owed here.
                if let Some(path) = parts.get(i).cloned() {
                    entries.push(DiffEntry {
                        status: 'M',
                        old: None,
                        path,
                    });
                }
                i += 1;
            } else if let Some(path) = parts.get(i).cloned() {
                i += 1;
                entries.push(DiffEntry {
                    status,
                    old: None,
                    path,
                });
            }
        }
        Ok(entries)
    }

    /// File content at a commit; `None` when the path does not exist there.
    pub async fn show(&self, commit: &str, path: &str) -> Result<Option<Vec<u8>>> {
        self.try_run(&["show", &format!("{commit}:{path}")]).await
    }

    /// Full tree listing: path → blob sha.
    pub async fn tree(&self, commit: &str) -> Result<std::collections::BTreeMap<String, String>> {
        let raw = self.run(&["ls-tree", "-r", "-z", commit], &[]).await?;
        let mut map = std::collections::BTreeMap::new();
        for entry in raw.split(|b| *b == 0).filter(|e| !e.is_empty()) {
            // "<mode> <type> <sha>\t<path>"
            let line = String::from_utf8_lossy(entry);
            let Some((meta, path)) = line.split_once('\t') else {
                continue;
            };
            let mut meta_parts = meta.split(' ');
            let _mode = meta_parts.next();
            let kind = meta_parts.next();
            let sha = meta_parts.next();
            if kind == Some("blob") {
                if let Some(sha) = sha {
                    map.insert(path.to_string(), sha.to_string());
                }
            }
        }
        Ok(map)
    }

    /// Build a commit on top of `base` (or the root commit) applying the
    /// given file operations. Returns the new sha, or `None` when the
    /// resulting tree equals the base tree (nothing to commit).
    ///
    /// Does *not* move any ref — see `update_ref`.
    pub async fn commit_tree(
        &self,
        base: Option<&str>,
        ops: &[FileOp],
        message: &str,
        author: &Author<'_>,
    ) -> Result<Option<String>> {
        // One throwaway index per build: the bare repo has no worktree and
        // the index file is just a staging area for write-tree. The path
        // must be absolute — git resolves GIT_INDEX_FILE against whatever
        // directory it has internally switched to.
        let root = self
            .path
            .canonicalize()
            .map_err(|err| storage(format!("repo path: {err}")))?;
        let idx_path = root.join(format!("vctx-index-{}.tmp", uuid_nanos()));
        // `update-index --force-remove` insists on a work tree even with a
        // detached index: give it an empty scratch one that is never read
        // from (all content flows through hash-object).
        let wt_path = root.join("vctx-worktree.tmp");
        tokio::fs::create_dir_all(&wt_path)
            .await
            .map_err(|err| storage(format!("scratch worktree: {err}")))?;
        let idx = idx_path.to_string_lossy().into_owned();
        let wt = wt_path.to_string_lossy().into_owned();
        let env = [
            ("GIT_INDEX_FILE", idx.clone()),
            ("GIT_WORK_TREE", wt.clone()),
        ];

        let result = self.commit_build(base, ops, message, author, &env).await;

        let _ = tokio::fs::remove_file(&idx_path).await;
        let _ = tokio::fs::remove_dir_all(&wt_path).await;
        result
    }

    async fn commit_build(
        &self,
        base: Option<&str>,
        ops: &[FileOp],
        message: &str,
        author: &Author<'_>,
        env: &[(&str, String)],
    ) -> Result<Option<String>> {
        if let Some(b) = base.filter(|b| !b.is_empty()) {
            self.run(&["read-tree", b], env).await?;
        }
        for op in ops {
            match op {
                FileOp::Upsert { path, body } => {
                    let sha = self
                        .run_with_stdin(&["hash-object", "-w", "--stdin"], &[], body.as_bytes())
                        .await?;
                    let sha = String::from_utf8_lossy(&sha).trim().to_string();
                    self.run(
                        &[
                            "update-index",
                            "--add",
                            "--cacheinfo",
                            &format!("100644,{sha},{path}"),
                        ],
                        env,
                    )
                    .await?;
                }
                FileOp::Delete { path } => {
                    self.run(&["update-index", "--force-remove", path], env)
                        .await?;
                }
            }
        }
        let tree = String::from_utf8_lossy(&self.run(&["write-tree"], env).await?)
            .trim()
            .to_string();
        let base_tree = match base.filter(|b| !b.is_empty()) {
            Some(b) => String::from_utf8_lossy(
                &self
                    .run(&["rev-parse", &format!("{b}^{{tree}}")], &[])
                    .await?,
            )
            .trim()
            .to_string(),
            None => EMPTY_TREE.to_string(),
        };
        if tree == base_tree {
            return Ok(None); // change had no net effect on the tree
        }
        let mut args = vec!["commit-tree".to_string(), tree.clone()];
        if let Some(b) = base.filter(|b| !b.is_empty()) {
            args.push("-p".into());
            args.push(b.to_string());
        }
        args.push("-m".into());
        args.push(message.to_string());
        let stamp = format!("@{} +0000", author.when);
        let cenv = vec![
            ("GIT_INDEX_FILE", env[0].1.clone()),
            ("GIT_AUTHOR_NAME", author.name.to_string()),
            ("GIT_AUTHOR_EMAIL", author.email.to_string()),
            ("GIT_AUTHOR_DATE", stamp.clone()),
            ("GIT_COMMITTER_NAME", author.name.to_string()),
            ("GIT_COMMITTER_EMAIL", author.email.to_string()),
            ("GIT_COMMITTER_DATE", stamp),
        ];
        let sha = String::from_utf8_lossy(
            &self
                .run(&args.iter().map(String::as_str).collect::<Vec<_>>(), &cenv)
                .await?,
        )
        .trim()
        .to_string();
        Ok(Some(sha))
    }

    /// Point the branch at `new_sha`. With `old` given this is a
    /// compare-and-swap: `false` means someone else moved the ref first
    /// (a human push) and the caller must re-import and retry.
    pub async fn update_ref(&self, new_sha: &str, old: Option<&str>) -> Result<bool> {
        let args: Vec<&str> = match old.filter(|o| !o.is_empty()) {
            Some(o) => vec!["update-ref", BRANCH, new_sha, o],
            None => vec!["update-ref", BRANCH, new_sha],
        };
        Ok(self.try_run(&args).await?.is_some())
    }
}

/// Entropy for temp index names without pulling in `rand`.
fn uuid_nanos() -> u128 {
    vctx_core::new_id().as_u128()
}

#[cfg(test)]
mod tests {
    use super::blob_id;

    #[test]
    fn blob_id_matches_git() {
        // ground truth: printf 'hello\n' | git hash-object --stdin
        assert_eq!(
            blob_id(b"hello\n"),
            "ce013625030ba8dba906f756967f9e9ca394464a"
        );
        // ground truth: printf '' | git hash-object --stdin
        assert_eq!(blob_id(b""), "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391");
    }
}
