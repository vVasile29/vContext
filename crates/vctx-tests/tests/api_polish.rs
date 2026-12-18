//! M10 API polish, at the Services seam: keyset pagination over the tree
//! and the change ledger (dense and stable even through ACL filtering),
//! the idempotency-key store behind the middleware, and `files`-target
//! search.

use vctx_core::page::{decode_cursor, ChangeCursor, NodeCursor};
use vctx_core::SearchMode;
use vctx_tests::Env;

/// Walk every page of the tree root and return the concatenated listing.
async fn walk_tree(env: &Env, page_size: i64) -> Vec<String> {
    let mut out = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let after: Option<NodeCursor> = cursor
            .as_deref()
            .map(decode_cursor::<NodeCursor>)
            .transpose()
            .unwrap();
        let page = env
            .services
            .list_children_page(&env.owner, None, after, page_size)
            .await
            .unwrap();
        out.extend(page.items.iter().map(|n| n.name.clone()));
        match (page.has_more, page.next_cursor) {
            (true, Some(c)) => cursor = Some(c),
            (false, None) => break,
            // the invariant: has_more and next_cursor agree, always
            _ => panic!("has_more/next_cursor disagree"),
        }
    }
    out
}

#[tokio::test]
async fn tree_pages_walk_to_the_end_exactly_once() {
    let env = Env::new().await;
    for i in 1..=7 {
        env.put(&format!("doc{i}.md"), &format!("body {i}")).await;
    }
    let all = walk_tree(&env, 3).await;
    // every file exactly once, in (kind, lower(name)) sort order
    let expect: Vec<String> = {
        let mut v: Vec<(String, u32)> = (1..=7).map(|i| (format!("doc{i}.md"), i)).collect();
        // lowercase-name sort: doc1 < doc2 < ... < doc7
        v.sort_by_key(|(n, _)| n.to_lowercase());
        v.into_iter().map(|(n, _)| n).collect()
    };
    assert_eq!(all, expect);

    // exact multiples of the page size must not emit a phantom empty page
    let all = walk_tree(&env, 7).await;
    assert_eq!(all.len(), 7);
}

#[tokio::test]
async fn a_restricted_key_pages_only_what_it_may_see() {
    let env = Env::new().await;
    env.mkdir("guides").await;
    for i in 1..=4 {
        env.put(&format!("guides/open{i}.md"), "x").await;
    }
    for i in 1..=3 {
        env.put(&format!("hidden{i}.md"), "x").await;
    }

    let (kid, _) = env
        .services
        .create_api_key(&env.owner, "paged")
        .await
        .unwrap();
    let agent = vctx_core::Principal {
        workspace_id: env.ws,
        key_id: kid,
        actor: "test:paged".into(),
        kind: vctx_core::PrincipalKind::ApiKey,
        groups: Vec::new(),
    };
    env.services
        .grant_access(&env.owner, kid, None, vctx_core::Level::None)
        .await
        .unwrap();
    let folder = env
        .services
        .get_node_by_path(&env.owner, "guides")
        .await
        .unwrap()
        .id;
    env.services
        .grant_access(&env.owner, kid, Some(folder), vctx_core::Level::Read)
        .await
        .unwrap();

    // ACL filtering happens in SQL, so small pages stay dense: walking
    // with page size 2 sees the one visible child exactly once.
    let mut seen = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let after: Option<NodeCursor> = cursor
            .as_deref()
            .map(decode_cursor::<NodeCursor>)
            .transpose()
            .unwrap();
        let page = env
            .services
            .list_children_page(&agent, Some(folder), after, 2)
            .await
            .unwrap();
        seen.extend(page.items.iter().map(|n| n.name.clone()));
        match (page.has_more, page.next_cursor) {
            (true, Some(c)) => cursor = Some(c),
            (false, None) => break,
            _ => panic!("has_more/next_cursor disagree"),
        }
    }
    let expect: Vec<String> = (1..=4).map(|i| format!("open{i}.md")).collect();
    assert_eq!(seen, expect, "dense keyset pages despite ACL filtering");
}

#[tokio::test]
async fn change_pages_walk_newest_first() {
    let env = Env::new().await;
    env.put("doc.md", "v1\n").await; // change 1 (create)
    for i in 2..=5 {
        let id = env
            .services
            .get_node_by_path(&env.owner, "doc.md")
            .await
            .unwrap()
            .id;
        env.services
            .put_content(&env.owner, id, &format!("v{i}\n"), Some(i - 1))
            .await
            .unwrap();
    }

    let mut seen = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let after: Option<ChangeCursor> = cursor
            .as_deref()
            .map(decode_cursor::<ChangeCursor>)
            .transpose()
            .unwrap();
        let page = env
            .services
            .list_changes_page(&env.owner, None, after, 2)
            .await
            .unwrap();
        seen.extend(page.items.iter().map(|c| c.id));
        match (page.has_more, page.next_cursor) {
            (true, Some(c)) => cursor = Some(c),
            (false, None) => break,
            _ => panic!("has_more/next_cursor disagree"),
        }
    }
    assert_eq!(seen.len(), 5, "five writes, five changes, no dupes/gaps");
    let mut sorted = seen.clone();
    sorted.sort_by(|a, b| b.cmp(a)); // uuidv7 = time order
    assert_eq!(seen, sorted, "newest first across page boundaries");
}

#[tokio::test]
async fn idempotency_store_replays_conflicts_and_tracks_flight() {
    let env = Env::new().await;
    let pool = env.services.db_pool();
    let (fp, fp2) = ("fp-one".to_string(), "fp-two".to_string());

    // first claim executes
    let b = vctx_db::idempotency::begin(pool, env.ws, "key-1", &fp)
        .await
        .unwrap();
    assert!(matches!(b, vctx_db::idempotency::Begin::Fresh));

    // same key, unfinished => in flight (a concurrent duplicate backs off)
    let b = vctx_db::idempotency::begin(pool, env.ws, "key-1", &fp)
        .await
        .unwrap();
    assert!(matches!(b, vctx_db::idempotency::Begin::InFlight));

    // finish it; identical retries replay the stored response
    vctx_db::idempotency::complete(pool, env.ws, "key-1", 201, r#"{"id":"abc"}"#)
        .await
        .unwrap();
    let b = vctx_db::idempotency::begin(pool, env.ws, "key-1", &fp)
        .await
        .unwrap();
    match b {
        vctx_db::idempotency::Begin::Replay { status, body } => {
            assert_eq!(status, 201);
            assert_eq!(body, r#"{"id":"abc"}"#);
        }
        _ => panic!("expected replay"),
    }

    // same key, different request => refused, never replayed, never executed
    let err = vctx_db::idempotency::begin(pool, env.ws, "key-1", &fp2).await;
    assert!(matches!(err, Err(vctx_core::Error::Conflict(_))), "{err:?}");

    // a released in-flight key claims fresh again (5xx retry path)
    vctx_db::idempotency::begin(pool, env.ws, "key-2", &fp)
        .await
        .unwrap();
    vctx_db::idempotency::release(pool, env.ws, "key-2")
        .await
        .unwrap();
    let b = vctx_db::idempotency::begin(pool, env.ws, "key-2", &fp)
        .await
        .unwrap();
    assert!(matches!(b, vctx_db::idempotency::Begin::Fresh));

    // keys are scoped per workspace (composite primary key) and the FK
    // refuses keys for unknown workspaces outright
    let err = vctx_db::idempotency::begin(pool, vctx_core::new_id(), "key-1", &fp2).await;
    assert!(err.is_err(), "workspace scoping is enforced by the FK");
}

#[tokio::test]
async fn search_files_target_returns_distinct_full_files() {
    let env = Env::new().await;
    // same keyword, two files; one file has several matching passages so
    // a naive passage list would repeat it
    let long = format!(
        "# Zebra ops\n\nzebra migrations at dawn\n\n{}\n\nzebra migrations at dusk\n",
        "filler line\n".repeat(60)
    );
    env.put("ops/zebra-a.md", &long).await;
    env.put("ops/zebra-b.md", "zebra census overview\n").await;
    env.put("ops/horse.md", "horse things only\n").await;

    let hits = env
        .services
        .search_files(
            &env.owner,
            SearchMode::Keyword,
            "zebra migrations",
            None,
            10,
        )
        .await
        .unwrap();
    assert_eq!(
        hits.len(),
        1,
        "distinct files: {:?}",
        hits.iter().map(|h| &h.path).collect::<Vec<_>>()
    );
    assert_eq!(hits[0].path, "ops/zebra-a.md");
    assert!(
        hits[0].content.contains("dawn") && hits[0].content.contains("dusk"),
        "files target carries the FULL live content"
    );

    let both = env
        .services
        .search_files(&env.owner, SearchMode::Keyword, "zebra", None, 10)
        .await
        .unwrap();
    assert_eq!(both.len(), 2, "zebra files, horse excluded");
    assert!(both[0].score >= both[1].score, "ranked by best passage");
}
