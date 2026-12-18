//! Git interchange (M7): committer, importer, protection, merge,
//! reconcile — driven against a *real* clone of the workspace's bare repo.

use vctx_core::ChangeStatus;
use vctx_git::GitEngine;
use vctx_tests::{clone_repo, commit_and_push, repo_file, repo_has, Env};

fn engine(env: &Env, root: &std::path::Path) -> GitEngine {
    GitEngine::new(env.services.clone(), root)
}

#[tokio::test]
async fn enable_backfills_commits_with_author_and_change_id() {
    let env = Env::new().await;
    let tmp = tempfile::tempdir().unwrap();
    let git = engine(&env, tmp.path());

    env.put("notes/one.md", "one\n").await;
    env.put("notes/two.md", "two\n").await;
    let report = git.sync_for(&env.owner).await.unwrap();

    let repo = git.repo_path(env.ws);
    assert!(repo.join("HEAD").exists(), "bare repo created");
    assert!(!report.head.is_empty(), "head reported");
    assert!(repo_has(&repo, "notes/one.md"));
    assert!(repo_has(&repo, "notes/two.md"));

    // one commit per change, authored by the writing principal, Change-Id
    let authors = env
        .git()
        .run(&["-C", &repo.to_string_lossy(), "log", "--format=%an"]);
    assert_eq!(
        authors.lines().filter(|l| *l == "test:owner").count(),
        2,
        "one commit per applied change, principal as author"
    );
    let bodies = env
        .git()
        .run(&["-C", &repo.to_string_lossy(), "log", "--format=%B"]);
    assert_eq!(bodies.matches("Change-Id: ").count(), 2);

    // second pass: nothing to do
    let idle = git.sync_for(&env.owner).await.unwrap();
    assert_eq!(idle.committed_changes, 0);
    assert_eq!(idle.imported_commits, 0);
    assert!(!idle.reconciled);
}

#[tokio::test]
async fn pushed_commits_are_admitted_as_changes() {
    let env = Env::new().await;
    let tmp = tempfile::tempdir().unwrap();
    let git = engine(&env, tmp.path());
    env.put("docs/existing.md", "original\n").await;
    git.sync_for(&env.owner).await.unwrap();

    // human: clone, add + modify, push
    let clone = clone_repo(&git.repo_path(env.ws), tmp.path());
    std::fs::write(clone.join("docs/existing.md"), "edited offline\n").unwrap();
    std::fs::write(clone.join("docs/new.md"), "brand new\n").unwrap();
    commit_and_push(&clone, "human edits");

    let report = git.sync_for(&env.owner).await.unwrap();
    assert_eq!(report.imported_commits, 1);
    assert_eq!(report.admitted, 2);
    assert_eq!(env.cat("docs/existing.md").await, "edited offline\n");
    assert_eq!(env.cat("docs/new.md").await, "brand new\n");

    // imports are ordinary changes by the git principal
    let applied = env
        .services
        .list_changes(&env.owner, Some(ChangeStatus::Applied))
        .await
        .unwrap();
    assert!(applied.iter().any(|c| c.author == "git"));
}

#[tokio::test]
async fn push_into_protected_folder_parks() {
    let env = Env::new().await;
    let tmp = tempfile::tempdir().unwrap();
    let git = engine(&env, tmp.path());
    env.mkdir("guides").await;
    env.put("guides/keep.md", "live version\n").await;
    git.sync_for(&env.owner).await.unwrap();

    let folder = env
        .services
        .get_node_by_path(&env.owner, "guides")
        .await
        .unwrap()
        .id;
    env.services
        .update_node(&env.owner, folder, None, None, Some(true))
        .await
        .unwrap();

    let clone = clone_repo(&git.repo_path(env.ws), tmp.path());
    std::fs::write(clone.join("guides/keep.md"), "pushed over\n").unwrap();
    std::fs::write(clone.join("guides/added.md"), "pushed create\n").unwrap();
    commit_and_push(&clone, "push into protected");

    let report = git.sync_for(&env.owner).await.unwrap();
    assert_eq!(report.parked, 2);
    // live never touched
    assert_eq!(env.cat("guides/keep.md").await, "live version\n");
    assert!(env.cat_or_none("guides/added.md").await.is_none());
    // the repo keeps the pushed content on parked paths (until review),
    // even though the live tree disagrees
    let repo = git.repo_path(env.ws);
    assert_eq!(
        repo_file(&repo, "HEAD", "guides/keep.md").as_deref(),
        Some("pushed over\n")
    );

    // review accepts → live updates; next pass has nothing to rewrite
    for c in env
        .services
        .list_changes(&env.owner, Some(ChangeStatus::AwaitingReviewer))
        .await
        .unwrap()
    {
        env.services.accept_change(&env.owner, c.id).await.unwrap();
    }
    let after = git.sync_for(&env.owner).await.unwrap();
    assert!(
        !after.reconciled,
        "accepted content already matches the repo"
    );
    assert_eq!(env.cat("guides/keep.md").await, "pushed over\n");
    assert_eq!(env.cat("guides/added.md").await, "pushed create\n");
}

#[tokio::test]
async fn divergent_edits_three_way_merge() {
    let env = Env::new().await;
    let tmp = tempfile::tempdir().unwrap();
    let git = engine(&env, tmp.path());
    env.put("shared.md", "alpha\nbeta\ngamma\n").await;
    git.sync_for(&env.owner).await.unwrap(); // repo head = base

    // agent edits line 1 in the database …
    let id = env
        .services
        .get_node_by_path(&env.owner, "shared.md")
        .await
        .unwrap()
        .id;
    env.services
        .put_content(&env.owner, id, "ALPHA\nbeta\ngamma\n", Some(1))
        .await
        .unwrap();

    // … human edits line 3 from the same base and pushes
    let clone = clone_repo(&git.repo_path(env.ws), tmp.path());
    std::fs::write(clone.join("shared.md"), "alpha\nbeta\nGAMMA\n").unwrap();
    commit_and_push(&clone, "human bottom line");

    let report = git.sync_for(&env.owner).await.unwrap();
    assert_eq!(report.admitted, 1);
    assert_eq!(report.parked, 0);
    assert_eq!(
        env.cat("shared.md").await,
        "ALPHA\nbeta\nGAMMA\n",
        "both sides survive"
    );
}

#[tokio::test]
async fn same_line_conflict_parks_and_live_wins_until_review() {
    let env = Env::new().await;
    let tmp = tempfile::tempdir().unwrap();
    let git = engine(&env, tmp.path());
    env.put("shared.md", "alpha\n").await;
    git.sync_for(&env.owner).await.unwrap();

    let id = env
        .services
        .get_node_by_path(&env.owner, "shared.md")
        .await
        .unwrap()
        .id;
    env.services
        .put_content(&env.owner, id, "agent version\n", Some(1))
        .await
        .unwrap();

    let clone = clone_repo(&git.repo_path(env.ws), tmp.path());
    std::fs::write(clone.join("shared.md"), "human version\n").unwrap();
    commit_and_push(&clone, "human same-line rewrite");

    let report = git.sync_for(&env.owner).await.unwrap();
    assert_eq!(report.parked, 1);
    assert_eq!(
        env.cat("shared.md").await,
        "agent version\n",
        "live untouched by conflict"
    );
    let conflicted = env
        .services
        .list_changes(&env.owner, Some(ChangeStatus::Conflicted))
        .await
        .unwrap();
    assert_eq!(conflicted.len(), 1);
    assert_eq!(conflicted[0].author, "git");
}

#[tokio::test]
async fn git_rename_moves_the_node_not_the_id() {
    let env = Env::new().await;
    let tmp = tempfile::tempdir().unwrap();
    let git = engine(&env, tmp.path());
    env.put("notes/old-name.md", "stable content\n").await;
    git.sync_for(&env.owner).await.unwrap();
    let before = env
        .services
        .get_node_by_path(&env.owner, "notes/old-name.md")
        .await
        .unwrap();

    let clone = clone_repo(&git.repo_path(env.ws), tmp.path());
    let status = std::process::Command::new("git")
        .arg("-C")
        .arg(&clone)
        .args(["mv", "notes/old-name.md", "notes/new-name.md"])
        .status()
        .unwrap();
    assert!(status.success());
    commit_and_push(&clone, "rename with git mv");

    git.sync_for(&env.owner).await.unwrap();
    assert!(env.cat_or_none("notes/old-name.md").await.is_none());
    assert_eq!(env.cat("notes/new-name.md").await, "stable content\n");
    let after = env
        .services
        .get_node_by_path(&env.owner, "notes/new-name.md")
        .await
        .unwrap();
    assert_eq!(
        after.id, before.id,
        "node identity survives a git-side rename"
    );
}

#[tokio::test]
async fn repository_deletions_reconcile_the_repo() {
    let env = Env::new().await;
    let tmp = tempfile::tempdir().unwrap();
    let git = engine(&env, tmp.path());
    env.put("temp.md", "temporary\n").await;
    git.sync_for(&env.owner).await.unwrap();
    let repo = git.repo_path(env.ws);
    assert!(repo_has(&repo, "temp.md"));

    // deletes are not changes (explicit acts), so the reconcile pass is
    // what removes the file from the repo
    let id = env
        .services
        .get_node_by_path(&env.owner, "temp.md")
        .await
        .unwrap()
        .id;
    env.services.delete(&env.owner, id, false).await.unwrap();
    let report = git.sync_for(&env.owner).await.unwrap();
    assert!(report.reconciled);
    assert!(!repo_has(&repo, "temp.md"));

    // status endpoint shape after everything
    let status = git.status_for(&env.owner).await.unwrap();
    assert!(status.enabled);
    assert_eq!(status.pending_changes, Some(0));
}
