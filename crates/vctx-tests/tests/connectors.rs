//! Connector sync engine: fs imports flow through the change pipeline,
//! cursors are monotone, removals are deliberately not mirrored, and
//! protection parks imports like any other writer.

use serde_json::json;
use vctx_connectors::Registry;
use vctx_core::ChangeStatus;
use vctx_server::sync::SyncEngine;
use vctx_tests::Env;

fn sync_engine(env: &Env) -> SyncEngine {
    SyncEngine::new(env.services.clone(), Registry::builtin())
}

#[tokio::test]
async fn fs_source_imports_once_and_is_incremental() {
    let env = Env::new().await;
    let src = tempfile::tempdir().unwrap();
    std::fs::write(src.path().join("alpha.md"), "# Alpha\n").unwrap();
    std::fs::write(src.path().join("beta.md"), "# Beta\n").unwrap();

    let source = env
        .services
        .create_source(
            &env.owner,
            "docs",
            "fs",
            &json!({ "root": src.path().display().to_string() }),
            "imports/docs",
            "mirror",
            300,
        )
        .await
        .unwrap();

    let engine = sync_engine(&env);
    let report = engine.run_source(&source).await.unwrap();
    assert_eq!(report.created, 2, "both docs imported: {:?}", report.errors);
    assert_eq!(env.cat("imports/docs/alpha.md").await, "# Alpha\n");
    assert_eq!(env.cat("imports/docs/beta.md").await, "# Beta\n");

    // nothing changed → the cursor makes the next run a no-op
    let source2 = env
        .services
        .get_source(&env.owner, source.id)
        .await
        .unwrap();
    let report = engine.run_source(&source2).await.unwrap();
    assert_eq!(report.polled, 0);
    assert_eq!(report.created + report.updated + report.deleted, 0);
}

#[tokio::test]
async fn removals_in_the_source_are_not_mirrored() {
    let env = Env::new().await;
    let src = tempfile::tempdir().unwrap();
    std::fs::write(src.path().join("keep.md"), "keep\n").unwrap();
    std::fs::write(src.path().join("gone.md"), "gone\n").unwrap();

    let source = env
        .services
        .create_source(
            &env.owner,
            "docs",
            "fs",
            &json!({ "root": src.path().display().to_string() }),
            "imports/docs",
            "mirror",
            300,
        )
        .await
        .unwrap();
    let engine = sync_engine(&env);
    engine.run_source(&source).await.unwrap();

    std::fs::remove_file(src.path().join("gone.md")).unwrap();
    let source2 = env
        .services
        .get_source(&env.owner, source.id)
        .await
        .unwrap();
    engine.run_source(&source2).await.unwrap();

    // documented fs-connector semantics: removing repository content is
    // an explicit act, never a side effect of a sync
    assert!(env.cat_or_none("imports/docs/gone.md").await.is_some());
}

#[tokio::test]
async fn imports_under_protection_park_for_review() {
    let env = Env::new().await;
    let src = tempfile::tempdir().unwrap();
    std::fs::write(src.path().join("later.md"), "queued content\n").unwrap();

    let source = env
        .services
        .create_source(
            &env.owner,
            "docs",
            "fs",
            &json!({ "root": src.path().display().to_string() }),
            "imports/docs",
            "mirror",
            300,
        )
        .await
        .unwrap();

    // protect the target folder *after* registration: the import must park
    let folder = env
        .services
        .get_node_by_path(&env.owner, "imports/docs")
        .await
        .unwrap()
        .id;
    env.services
        .update_node(&env.owner, folder, None, None, Some(true))
        .await
        .unwrap();

    let engine = sync_engine(&env);
    let report = engine.run_source(&source).await.unwrap();
    assert_eq!(report.parked, 1);
    assert!(env.cat_or_none("imports/docs/later.md").await.is_none());

    // the parked import is an ordinary change — accepting applies it
    let pending = env
        .services
        .list_changes(&env.owner, Some(ChangeStatus::AwaitingReviewer))
        .await
        .unwrap();
    assert!(pending.iter().any(|c| c.author == "source:docs"));
    for c in &pending {
        env.services.accept_change(&env.owner, c.id).await.unwrap();
    }
    assert_eq!(env.cat("imports/docs/later.md").await, "queued content\n");
}
