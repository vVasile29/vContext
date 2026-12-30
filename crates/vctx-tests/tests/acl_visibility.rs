//! Workspace read/edit baselines must allow discovery, not just direct reads.
//! A none baseline must still filter listings and every search mode by grants.

use vctx_core::page::{decode_cursor, NodeCursor};
use vctx_core::{Error, Id, Level, Principal, PrincipalKind, SearchMode};
use vctx_tests::Env;

const ALL_ROOTS: &[&str] = &["guides", "root.md"];
const GUIDE_FILES: &[&str] = &["guides/a.md", "guides/b.md"];
const ALL_FILES: &[&str] = &["guides/a.md", "guides/b.md", "root.md"];

async fn fixture() -> Env {
    let env = Env::new().await;
    for path in ALL_FILES {
        env.put(path, "zebra migration guide\n").await;
    }
    env
}

async fn assert_listing(env: &Env, p: &Principal, parent: Option<Id>, expected: &[&str]) {
    let nodes = env.services.list_children(p, parent).await.unwrap();
    let mut paths: Vec<&str> = nodes.iter().map(|n| n.path.as_str()).collect();
    paths.sort_unstable();
    assert_eq!(paths, expected, "unpaginated listing for {}", p.actor);

    // Size one exercises cursor continuation and exact-multiple termination.
    let mut after: Option<NodeCursor> = None;
    let mut paged = Vec::new();
    loop {
        let page = env
            .services
            .list_children_page(p, parent, after, 1)
            .await
            .unwrap();
        paged.extend(page.items.into_iter().map(|n| n.path));
        assert!(
            paged.len() <= expected.len(),
            "unexpected or repeated nodes"
        );
        match (page.has_more, page.next_cursor) {
            (true, Some(cursor)) => after = Some(decode_cursor(&cursor).unwrap()),
            (false, None) => break,
            _ => panic!("has_more/next_cursor disagree"),
        }
    }
    paged.sort_unstable();
    assert_eq!(paged, expected, "paginated listing for {}", p.actor);
}

async fn assert_discovery(env: &Env, p: &Principal, roots: &[&str], files: &[&str]) {
    assert_listing(env, p, None, roots).await;
    if roots.contains(&"guides") {
        let guides = env.services.get_node_by_path(p, "guides").await.unwrap();
        assert_listing(env, p, Some(guides.id), GUIDE_FILES).await;
    }
    assert_search(env, p, files).await;
}

async fn assert_search(env: &Env, p: &Principal, expected: &[&str]) {
    for mode in [
        SearchMode::Keyword,
        SearchMode::Vector,
        SearchMode::Regex,
        SearchMode::Hybrid,
    ] {
        let hits = env
            .services
            .search(p, mode, "zebra", None, 10)
            .await
            .unwrap();
        let mut paths: Vec<&str> = hits.iter().map(|h| h.path.as_str()).collect();
        paths.sort_unstable();
        assert_eq!(paths, expected, "{mode:?} search for {}", p.actor);
    }
}

#[tokio::test]
async fn nested_group_grant_exposes_navigation_but_not_siblings_or_parent_files() {
    let env = Env::new().await;
    for path in [
        "company/index.md",
        "departments/index.md",
        "departments/engineering/note.md",
        "departments/hr/secret.md",
    ] {
        env.put(path, "zebra migration guide\n").await;
    }
    let services = &env.services;
    services.set_baselines(&env.owner, Level::Edit, Level::None).await.unwrap();
    let group = "/vault-users/engineering/editors";
    services.add_member(&env.owner, Some("editor"), None, None, "member").await.unwrap();
    let (_, key_id, _, groups) =
        vctx_db::users::resolve_login(services.db_pool(), Some(env.ws), "editor", None, None, &[group.into()])
            .await.unwrap().unwrap();
    for (path, level) in [("company", Level::Read), ("departments/engineering", Level::Edit)] {
        let node = services.get_node_by_path(&env.owner, path).await.unwrap();
        services.grant_principal(&env.owner, "group", groups[0], Some(node.id), level).await.unwrap();
    }
    let editor = Principal { workspace_id: env.ws, key_id, actor: "editor".into(), kind: PrincipalKind::User, groups };
    assert_listing(&env, &editor, None, &["company", "departments"]).await;
    let parent = services.browse_folder_by_path(&editor, "departments").await.unwrap();
    assert_listing(&env, &editor, Some(parent.id), &["departments/engineering"]).await;
    for path in ["departments", "departments/index.md", "departments/hr/secret.md"] {
        assert!(matches!(services.get_node_by_path(&editor, path).await, Err(Error::NotFound { .. })));
    }
    assert!(matches!(services.browse_folder_by_path(&editor, "departments/hr").await, Err(Error::NotFound { .. })));
    assert_search(&env, &editor, &["company/index.md", "departments/engineering/note.md"]).await;
    assert!(services.create_file(&editor, "departments/engineering/allowed.md", "allowed").await.is_ok());
    assert!(services.create_file(&editor, "departments/forbidden.md", "forbidden").await.is_err());
}

#[tokio::test]
async fn api_key_read_and_edit_baselines_allow_workspace_discovery() {
    let env = fixture().await;
    let (key_id, _) = env
        .services
        .create_api_key(&env.owner, "baseline-agent")
        .await
        .unwrap();
    let agent = Principal {
        workspace_id: env.ws,
        key_id,
        actor: "baseline-agent".into(),
        kind: PrincipalKind::ApiKey,
        groups: Vec::new(),
    };

    for level in [Level::Read, Level::Edit, Level::Full] {
        env.services
            .grant_access(&env.owner, key_id, None, level)
            .await
            .unwrap();
        assert_discovery(&env, &agent, ALL_ROOTS, ALL_FILES).await;

        if level != Level::Full {
            assert!(matches!(
                env.services.create_api_key(&agent, "not-an-owner").await,
                Err(Error::Forbidden(_))
            ));
        }
        if level == Level::Read {
            assert!(matches!(
                env.services.create_file(&agent, "denied.md", "no").await,
                Err(Error::Forbidden(_))
            ));
        }
    }
}

#[tokio::test]
async fn user_role_baselines_allow_workspace_discovery() {
    let env = fixture().await;
    for role in ["member", "admin", "owner"] {
        let user_id = env
            .services
            .add_member(&env.owner, Some(role), None, None, role)
            .await
            .unwrap();
        let user = Principal {
            workspace_id: env.ws,
            key_id: user_id,
            actor: role.into(),
            kind: PrincipalKind::User,
            groups: Vec::new(),
        };
        assert_discovery(&env, &user, ALL_ROOTS, ALL_FILES).await;
        if role != "owner" {
            assert!(matches!(
                env.services.create_api_key(&user, "not-an-owner").await,
                Err(Error::Forbidden(_))
            ));
        }
    }
}

#[tokio::test]
async fn none_baseline_keys_only_discover_granted_subtrees() {
    let env = fixture().await;
    let (key_id, _) = env
        .services
        .create_api_key(&env.owner, "scoped-agent")
        .await
        .unwrap();
    let agent = Principal {
        workspace_id: env.ws,
        key_id,
        actor: "scoped-agent".into(),
        kind: PrincipalKind::ApiKey,
        groups: Vec::new(),
    };
    env.services
        .grant_access(&env.owner, key_id, None, Level::None)
        .await
        .unwrap();
    assert_discovery(&env, &agent, &[], &[]).await;

    let guides = env
        .services
        .get_node_by_path(&env.owner, "guides")
        .await
        .unwrap();
    env.services
        .grant_access(&env.owner, key_id, Some(guides.id), Level::Read)
        .await
        .unwrap();
    assert_discovery(&env, &agent, &["guides"], GUIDE_FILES).await;
}

#[tokio::test]
async fn user_search_respects_none_baselines_and_user_and_group_grants() {
    let env = fixture().await;
    env.services
        .set_baselines(&env.owner, Level::None, Level::None)
        .await
        .unwrap();
    env.services
        .add_member(&env.owner, Some("scoped-user"), None, None, "member")
        .await
        .unwrap();
    let (_, user_id, _, groups) = vctx_db::users::resolve_login(
        env.services.db_pool(),
        Some(env.ws),
        "scoped-user",
        None,
        None,
        &["engineering".into()],
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(groups.len(), 1);
    let user = Principal {
        workspace_id: env.ws,
        key_id: user_id,
        actor: "scoped-user".into(),
        kind: PrincipalKind::User,
        groups: groups.clone(),
    };
    // Test search first: treating this user as an API key defaults to full.
    assert_search(&env, &user, &[]).await;
    assert_discovery(&env, &user, &[], &[]).await;

    let guides = env
        .services
        .get_node_by_path(&env.owner, "guides")
        .await
        .unwrap();
    for (ptype, id) in [("user", user_id), ("group", groups[0])] {
        env.services
            .grant_principal(&env.owner, ptype, id, Some(guides.id), Level::Read)
            .await
            .unwrap();
        assert_discovery(&env, &user, &["guides"], GUIDE_FILES).await;
        env.services
            .revoke_principal(&env.owner, ptype, id, Some(guides.id))
            .await
            .unwrap();
        assert_discovery(&env, &user, &[], &[]).await;

        // Explicit user/group workspace baselines also allow all discovery.
        env.services
            .grant_principal(&env.owner, ptype, id, None, Level::Read)
            .await
            .unwrap();
        assert_discovery(&env, &user, ALL_ROOTS, ALL_FILES).await;
        env.services
            .revoke_principal(&env.owner, ptype, id, None)
            .await
            .unwrap();
        assert_discovery(&env, &user, &[], &[]).await;
    }
}
