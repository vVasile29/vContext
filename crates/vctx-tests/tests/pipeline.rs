//! The change pipeline: tree, versions, protection, merge, review, ACL,
//! search visibility, skills & context.
//!
//! These encode the matrices verified by hand during M1–M5 — in
//! particular the subtree-protection rule (a write *inside* a protected
//! folder parks, whether it creates, replaces or deletes).

use vctx_core::{ChangeStatus, Error, Level, SearchMode};
use vctx_db::services::WriteOutcome;
use vctx_tests::Env;

#[tokio::test]
async fn tree_crud_and_versions() {
    let env = Env::new().await;
    env.mkdir("guides").await;
    env.put("guides/deploy.md", "# Deploy\n\nStep one.\n").await;
    env.put("guides/deploy.md", "# Deploy\n\nStep two.\n").await;

    assert_eq!(env.cat("guides/deploy.md").await, "# Deploy\n\nStep two.\n");
    let node = env
        .services
        .get_node_by_path(&env.owner, "guides/deploy.md")
        .await
        .unwrap();
    assert_eq!(node.version, 2);
    let history = env.services.get_history(&env.owner, node.id).await.unwrap();
    assert_eq!(history.len(), 2, "append-only versions");
}

#[tokio::test]
async fn protection_parks_create_replace_and_delete() {
    let env = Env::new().await;
    env.mkdir("guides").await;
    env.put("guides/runbook.md", "v1\n").await;
    env.services
        .update_node(
            &env.owner,
            {
                env.services
                    .get_node_by_path(&env.owner, "guides")
                    .await
                    .unwrap()
                    .id
            },
            None,
            None,
            Some(true),
        )
        .await
        .unwrap();

    // create inside protected folder → parked, file does not exist yet
    let (_change, node) = env
        .services
        .create_file(&env.owner, "guides/new.md", "x")
        .await
        .unwrap();
    assert!(node.is_none(), "protected create must not materialize");
    assert!(env.cat_or_none("guides/new.md").await.is_none());

    // replace inside protected folder → parked, live untouched (regression:
    // this used to slip through on the file's own flag)
    let outcome = env
        .services
        .put_content(
            &env.owner,
            {
                env.services
                    .get_node_by_path(&env.owner, "guides/runbook.md")
                    .await
                    .unwrap()
                    .id
            },
            "v2\n",
            Some(1),
        )
        .await
        .unwrap();
    assert!(matches!(outcome, WriteOutcome::PendingReview(_)));
    assert_eq!(env.cat("guides/runbook.md").await, "v1\n");

    // delete inside protected folder → refused outright
    let rid = env
        .services
        .get_node_by_path(&env.owner, "guides/runbook.md")
        .await
        .unwrap()
        .id;
    assert!(matches!(
        env.services.delete(&env.owner, rid, false).await,
        Err(Error::Conflict(_))
    ));

    // accepting the parked changes applies them — accept IS the review
    let pending = env
        .services
        .list_changes(&env.owner, Some(ChangeStatus::AwaitingReviewer))
        .await
        .unwrap();
    assert_eq!(pending.len(), 2);
    for c in &pending {
        env.services.accept_change(&env.owner, c.id).await.unwrap();
    }
    assert_eq!(env.cat("guides/runbook.md").await, "v2\n");
    assert_eq!(env.cat("guides/new.md").await, "x");
}

#[tokio::test]
async fn stale_write_merges_and_true_conflict_parks() {
    let env = Env::new().await;
    env.put("doc.md", "alpha\nbeta\ngamma\n").await;
    let id = env
        .services
        .get_node_by_path(&env.owner, "doc.md")
        .await
        .unwrap()
        .id;

    // advance live to v2 (line 3 changes)
    env.services
        .put_content(&env.owner, id, "alpha\nbeta\nGAMMA\n", Some(1))
        .await
        .unwrap();

    // stale write from v1 changing a *different* line → clean three-way merge
    let outcome = env
        .services
        .put_content(&env.owner, id, "ALPHA\nbeta\ngamma\n", Some(1))
        .await
        .unwrap();
    assert!(matches!(outcome, WriteOutcome::Applied { .. }));
    assert_eq!(env.cat("doc.md").await, "ALPHA\nbeta\nGAMMA\n");

    // stale write touching the *same* line → MergeConflict + conflicted park
    let v = env
        .services
        .get_node_by_path(&env.owner, "doc.md")
        .await
        .unwrap()
        .version;
    let err = env
        .services
        .put_content(&env.owner, id, "alpha?\nbeta\nGAMMA\n", Some(v - 1))
        .await;
    assert!(matches!(err, Err(Error::MergeConflict { .. })));
    let conflicted = env
        .services
        .list_changes(&env.owner, Some(ChangeStatus::Conflicted))
        .await
        .unwrap();
    assert_eq!(conflicted.len(), 1);
    // live content survived the conflict untouched
    assert_eq!(env.cat("doc.md").await, "ALPHA\nbeta\nGAMMA\n");
}

#[tokio::test]
async fn acl_ladder_hides_reads_and_gates_writes() {
    let env = Env::new().await;
    env.mkdir("guides").await;
    env.put("guides/open.md", "visible\n").await;
    env.put("secret.md", "hidden\n").await;

    let (kid, _plain) = env
        .services
        .create_api_key(&env.owner, "agent")
        .await
        .unwrap();
    let agent = vctx_core::Principal {
        workspace_id: env.ws,
        key_id: kid,
        actor: "test:agent".into(),
        kind: vctx_core::PrincipalKind::ApiKey,
        groups: Vec::new(),
    };

    // baseline none: everything hidden, nothing writable
    env.services
        .grant_access(&env.owner, kid, None, Level::None)
        .await
        .unwrap();
    assert!(matches!(
        env.services.get_node_by_path(&agent, "secret.md").await,
        Err(Error::NotFound { .. })
    ));
    assert!(matches!(
        env.services
            .get_node_by_path(&agent, "guides/open.md")
            .await,
        Err(Error::NotFound { .. })
    ));

    // read on /guides: subtree visible, siblings still hidden
    let folder = env
        .services
        .get_node_by_path(&env.owner, "guides")
        .await
        .unwrap()
        .id;
    env.services
        .grant_access(&env.owner, kid, Some(folder), Level::Read)
        .await
        .unwrap();
    assert!(env
        .services
        .get_node_by_path(&agent, "guides/open.md")
        .await
        .is_ok());
    assert!(matches!(
        env.services.get_node_by_path(&agent, "secret.md").await,
        Err(Error::NotFound { .. })
    ));
    // read is not write — neither replace nor create inside the subtree
    let oid = env
        .services
        .get_node_by_path(&env.owner, "guides/open.md")
        .await
        .unwrap()
        .id;
    assert!(matches!(
        env.services
            .put_content(&agent, oid, "nope\n", Some(1))
            .await,
        Err(Error::Forbidden(_))
    ));
    assert!(matches!(
        env.services.create_file(&agent, "guides/x.md", "no").await,
        Err(Error::Forbidden(_))
    ));

    // edit widens writes inside, still not outside
    env.services
        .grant_access(&env.owner, kid, Some(folder), Level::Edit)
        .await
        .unwrap();
    env.services
        .put_content(&agent, oid, "agent edit\n", Some(1))
        .await
        .unwrap();
    assert_eq!(env.cat("guides/open.md").await, "agent edit\n");
    // root is invisible to a `none` baseline → denied without a leak
    let root_create = env.services.create_file(&agent, "secret2.md", "no").await;
    assert!(
        matches!(root_create, Err(Error::NotFound { .. })),
        "edit inside a grant must not open the workspace root: {root_create:?}"
    );
    // …but edit inside the granted subtree now works
    env.services
        .create_file(&agent, "guides/added.md", "yes")
        .await
        .unwrap();
    assert_eq!(env.cat("guides/added.md").await, "yes");

    // governance needs full: agent cannot accept changes or grant access
    assert!(matches!(
        env.services
            .grant_access(&agent, kid, None, Level::Full)
            .await,
        Err(Error::Forbidden(_))
    ));
}

#[tokio::test]
async fn search_respects_acl_visibility() {
    let env = Env::new().await;
    env.mkdir("public").await;
    env.put("public/visible.md", "zebra migrations run nightly\n")
        .await;
    env.put("private/hidden.md", "zebra census is secret\n")
        .await;
    // (put created private/ as a folder chain automatically? no—create_file
    // ensures chains, so private exists)

    let (kid, _) = env
        .services
        .create_api_key(&env.owner, "nosey")
        .await
        .unwrap();
    let agent = vctx_core::Principal {
        workspace_id: env.ws,
        key_id: kid,
        actor: "test:nosey".into(),
        kind: vctx_core::PrincipalKind::ApiKey,
        groups: Vec::new(),
    };
    env.services
        .grant_access(&env.owner, kid, None, Level::None)
        .await
        .unwrap();
    let root = env
        .services
        .get_node_by_path(&env.owner, "public")
        .await
        .unwrap();
    env.services
        .grant_access(&env.owner, kid, Some(root.id), Level::Read)
        .await
        .unwrap();

    let hits = env
        .services
        .search(&agent, SearchMode::Keyword, "zebra", None, 10)
        .await
        .unwrap();
    let paths: Vec<&str> = hits.iter().map(|h| h.path.as_str()).collect();
    assert!(paths.contains(&"public/visible.md"), "hits: {paths:?}");
    assert!(
        !paths.iter().any(|p| p.contains("hidden")),
        "ACL-filtered search must not surface hidden passages: {paths:?}"
    );

    let owner_hits = env
        .services
        .search(&env.owner, SearchMode::Keyword, "zebra", None, 10)
        .await
        .unwrap();
    assert_eq!(owner_hits.len(), 2, "owner sees everything");
}

#[tokio::test]
async fn skills_and_context_chain() {
    let env = Env::new().await;
    env.services
        .publish_skill(
            &env.owner,
            "deploy",
            "---\nname: deploy\ndescription: ship it\n---\nsteps",
        )
        .await
        .unwrap();
    let skills = env.services.list_skills(&env.owner).await.unwrap();
    assert_eq!(skills.len(), 1);
    assert_eq!(skills[0].1.name, "deploy");
    assert!(env
        .services
        .get_skill(&env.owner, "deploy")
        .await
        .unwrap()
        .contains("steps"));

    // context chain: root .context.md then folder's, root first
    env.put(".context.md", "root rules\n").await;
    env.put("guides/.context.md", "guide rules\n").await;
    env.mkdir("guides").await;
    let ctx = env
        .services
        .folder_context(&env.owner, "guides/any.md")
        .await
        .unwrap();
    let root_at = ctx.find("root rules").unwrap();
    let guides_at = ctx.find("guide rules").unwrap();
    assert!(root_at < guides_at, "root must come first: {ctx}");
}
