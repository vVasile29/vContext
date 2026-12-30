//! MCP tool parity for M12: agents review changes through the same seam
//! people do. These call the tool methods directly (via `vctx_mcp::params`)
//! — the protocol layer only routes to them, so a green suite here is the
//! same guarantee the REST tests give, on the agent-facing surface:
//! `get_change` exposes edit ids + resolutions, `resolve_change` performs
//! the partial decision, and failures arrive as model-readable error text
//! (not opaque protocol errors).

use vctx_core::{ChangeStatus, EditKind, Id, Level};
use vctx_db::services::EditInput;
use vctx_mcp::{params, ChangeIdParams, RenameParams, ResolveParams, VctxMcp};
use vctx_tests::Env;

fn mcp(env: &Env) -> VctxMcp {
    VctxMcp::new(env.services.clone(), env.owner.clone())
}

#[tokio::test]
async fn rename_preserves_history_and_respects_access() {
    let env = Env::new().await;
    env.put("work/note.md", "first").await;
    env.put("work/note.md", "second").await;
    env.put("work/existing.md", "unmodified").await;
    let services = &env.services;
    let old = services.get_node_by_path(&env.owner, "work/note.md").await.unwrap();
    let history = services.get_history(&env.owner, old.id).await.unwrap();
    assert_eq!(history.len(), 2);
    let work = services.get_node_by_path(&env.owner, "work").await.unwrap();
    let (key_id, _) = services.create_api_key(&env.owner, "scoped-editor").await.unwrap();
    services.grant_access(&env.owner, key_id, None, Level::Read).await.unwrap();
    let editor = vctx_core::Principal { key_id, ..env.owner.clone() };
    let tool = VctxMcp::new(services.clone(), editor);
    let rename = |name: &str| params(RenameParams {
        path_or_id: old.id.to_string(),
        new_name: name.to_owned(),
    });
    assert_eq!(tool.rename_file(rename("renamed.md")).await.unwrap().is_error, Some(true));
    services.grant_access(&env.owner, key_id, Some(work.id), Level::Edit).await.unwrap();
    for rejected in ["existing.md", "../outside.md"] {
        assert_eq!(tool.rename_file(rename(rejected)).await.unwrap().is_error, Some(true));
    }
    assert_ne!(tool.rename_file(rename("renamed.md")).await.unwrap().is_error, Some(true));
    let node = services.get_node_by_path(&env.owner, "work/renamed.md").await.unwrap();
    assert_eq!((node.id, node.version), (old.id, old.version));
    assert_eq!(services.get_history(&env.owner, node.id).await.unwrap(), history);
    services.update_node(&env.owner, work.id, None, None, Some(true)).await.unwrap();
    assert_eq!(tool.rename_file(rename("protected.md")).await.unwrap().is_error, Some(true));
    assert_eq!(env.cat("work/renamed.md").await, "second");
    assert_eq!(env.cat("work/existing.md").await, "unmodified");
}

/// Edit ids in the order `get_change` prints them: lines like
/// `  <uuid>  create  keep-a.md  [pending]`.
fn edit_ids_from(rendered: &str) -> Vec<String> {
    rendered
        .lines()
        .filter_map(|l| {
            let l = l.strip_prefix("  ")?;
            let id = l.split_whitespace().next()?;
            id.parse::<Id>().ok().map(|u| u.to_string())
        })
        .collect()
}

async fn propose_three(env: &Env) -> Id {
    env.services
        .propose_change(
            &env.owner,
            "mcp review please",
            vec![
                EditInput {
                    kind: EditKind::Create,
                    target_path: "keep-a.md".into(),
                    node_id: None,
                    base_version: None,
                    proposed_body: Some("a\n".into()),
                },
                EditInput {
                    kind: EditKind::Create,
                    target_path: "keep-b.md".into(),
                    node_id: None,
                    base_version: None,
                    proposed_body: Some("b\n".into()),
                },
                EditInput {
                    kind: EditKind::Create,
                    target_path: "drop-c.md".into(),
                    node_id: None,
                    base_version: None,
                    proposed_body: Some("c\n".into()),
                },
            ],
        )
        .await
        .unwrap()
        .id
}

#[tokio::test]
async fn agent_resolves_partial_change_via_tools() {
    let env = Env::new().await;
    let server = mcp(&env);
    let change = propose_three(&env).await;

    // get_change: reviewable view with ids + pending resolutions.
    let view = server
        .get_change(params(ChangeIdParams {
            id: change.to_string(),
        }))
        .await
        .unwrap();
    assert!(view.contains("[awaitingReviewer]"), "view: {view}");
    assert_eq!(view.matches("[pending]").count(), 3, "view: {view}");
    assert!(view.contains("mcp review please"));
    let ids = edit_ids_from(&view);
    assert_eq!(ids.len(), 3);

    // resolve_change: 2 accepts, 1 reject → partiallyApplied.
    let res = server
        .resolve_change(params(ResolveParams {
            id: change.to_string(),
            accept: vec![ids[0].clone(), ids[1].clone()],
            reject: vec![ids[2].clone()],
            reason: Some("agent call".into()),
        }))
        .await
        .unwrap();
    assert_ne!(res.is_error, Some(true));
    let body = serde_json::to_string(&res).unwrap();
    assert!(body.contains("partiallyApplied"), "result: {body}");

    // The mix is real on disk and visible through the tool again.
    assert_eq!(env.cat("keep-a.md").await, "a\n");
    assert!(env.cat_or_none("drop-c.md").await.is_none());
    let view = server
        .get_change(params(ChangeIdParams {
            id: change.to_string(),
        }))
        .await
        .unwrap();
    assert_eq!(view.matches("[applied]").count(), 2, "view: {view}");
    assert_eq!(view.matches("[rejected]").count(), 1, "view: {view}");
    let (c, _) = env.services.get_change(&env.owner, change).await.unwrap();
    assert_eq!(c.status, ChangeStatus::PartiallyApplied);
}

#[tokio::test]
async fn tool_failures_are_model_readable() {
    let env = Env::new().await;
    let server = mcp(&env);
    let change = propose_three(&env).await;
    let view = server
        .get_change(params(ChangeIdParams {
            id: change.to_string(),
        }))
        .await
        .unwrap();
    let ids = edit_ids_from(&view);

    // Malformed ids never reach the domain: the model reads the fix.
    let res = server
        .resolve_change(params(ResolveParams {
            id: "not-a-uuid".into(),
            accept: vec![],
            reject: vec![],
            reason: None,
        }))
        .await
        .unwrap();
    assert_eq!(res.is_error, Some(true));
    let body = serde_json::to_string(&res).unwrap();
    assert!(body.contains("full change uuid"), "result: {body}");

    // Skipping a pending edit → domain error with its code, as text.
    let res = server
        .resolve_change(params(ResolveParams {
            id: change.to_string(),
            accept: vec![ids[0].clone()],
            reject: vec![],
            reason: None,
        }))
        .await
        .unwrap();
    assert_eq!(res.is_error, Some(true));
    let body = serde_json::to_string(&res).unwrap();
    assert!(body.contains("every pending edit"), "result: {body}");
    assert!(
        body.contains("invalid"),
        "result must carry the code: {body}"
    );

    // Unknown change id → readable not-found, not a panic.
    let txt = server
        .get_change(params(ChangeIdParams {
            id: vctx_core::new_id().to_string(),
        }))
        .await
        .unwrap();
    assert!(txt.starts_with("error:"), "text: {txt}");
    assert!(txt.contains("not_found"), "text: {txt}");

    // Still fully pending for a real reviewer.
    let (c, _) = env.services.get_change(&env.owner, change).await.unwrap();
    assert_eq!(c.status, ChangeStatus::AwaitingReviewer);
}

#[tokio::test]
async fn edit_level_agent_cannot_review() {
    let env = Env::new().await;
    let change = propose_three(&env).await;
    let view = mcp(&env)
        .get_change(params(ChangeIdParams {
            id: change.to_string(),
        }))
        .await
        .unwrap();
    let ids = edit_ids_from(&view);

    let (kid, _plain) = env
        .services
        .create_api_key(&env.owner, "writer-agent")
        .await
        .unwrap();
    let writer = vctx_core::Principal {
        workspace_id: env.ws,
        key_id: kid,
        actor: "test:writer-agent".into(),
        kind: vctx_core::PrincipalKind::ApiKey,
        groups: Vec::new(),
    };
    env.services
        .grant_access(&env.owner, kid, None, Level::Edit)
        .await
        .unwrap();
    let agent = VctxMcp::new(env.services.clone(), writer);

    let res = agent
        .resolve_change(params(ResolveParams {
            id: change.to_string(),
            accept: ids,
            reject: vec![],
            reason: None,
        }))
        .await
        .unwrap();
    assert_eq!(res.is_error, Some(true));
    let body = serde_json::to_string(&res).unwrap();
    assert!(body.contains("forbidden"), "result: {body}");
    // Exactly the same gate as REST: nothing moved.
    let (c, _) = env.services.get_change(&env.owner, change).await.unwrap();
    assert_eq!(c.status, ChangeStatus::AwaitingReviewer);
}

#[tokio::test]
async fn governance_tools_identity_and_rosters() {
    let env = Env::new().await;
    let server = mcp(&env);

    // whoami as an API key: kind + name, no workspace role.
    let me = server.whoami().await.unwrap();
    assert!(me.contains("api_key 'test:owner'"), "me: {me}");
    assert!(!me.contains("role:"), "keys carry no role: {me}");

    // Invite a person; roster shows the invite.
    env.services
        .add_member(
            &env.owner,
            None,
            Some("dana@vasile.example"),
            Some("Dana"),
            "member",
        )
        .await
        .unwrap();
    let roster = server.list_members().await.unwrap();
    assert!(roster.contains("dana@vasile.example"), "roster: {roster}");
    assert!(roster.contains("member"), "roster: {roster}");
    assert!(roster.contains("[invited]"), "roster: {roster}");

    // First OIDC login links the invite and mirrors the eng group.
    let (_ws, dana_id, _role, gids) = vctx_db::users::resolve_login(
        env.services.db_pool(),
        Some(env.ws),
        "kc-dana",
        Some("dana@vasile.example"),
        Some("Dana Ops"),
        &["eng".to_string()],
    )
    .await
    .unwrap()
    .expect("membership exists");
    let roster = server.list_members().await.unwrap();
    assert!(roster.contains("[linked]"), "roster: {roster}");
    let groups = server.list_groups().await.unwrap();
    assert!(groups.contains("eng"), "groups: {groups}");
    assert!(groups.contains("1 member"), "groups: {groups}");

    // whoami as a person: role and mirrored groups surface, like /v1/me.
    let dana = vctx_core::Principal {
        workspace_id: env.ws,
        key_id: dana_id,
        actor: "Dana Ops".into(),
        kind: vctx_core::PrincipalKind::User,
        groups: gids,
    };
    let me = VctxMcp::new(env.services.clone(), dana)
        .whoami()
        .await
        .unwrap();
    assert!(me.contains("user 'Dana Ops'"), "me: {me}");
    assert!(me.contains("role: member"), "me: {me}");
    assert!(me.contains("groups: eng"), "me: {me}");
}

#[tokio::test]
async fn governance_rosters_are_owner_only() {
    let env = Env::new().await;
    let (kid, _plain) = env
        .services
        .create_api_key(&env.owner, "reader-agent")
        .await
        .unwrap();
    let reader = vctx_core::Principal {
        workspace_id: env.ws,
        key_id: kid,
        actor: "test:reader-agent".into(),
        kind: vctx_core::PrincipalKind::ApiKey,
        groups: Vec::new(),
    };
    env.services
        .grant_access(&env.owner, kid, None, Level::Read)
        .await
        .unwrap();
    let agent = VctxMcp::new(env.services.clone(), reader);

    // Same owner gate as REST /v1/members & /v1/groups — as readable text.
    let t = agent.list_members().await.unwrap();
    assert!(
        t.starts_with("error:") && t.contains("forbidden"),
        "text: {t}"
    );
    let t = agent.list_groups().await.unwrap();
    assert!(
        t.starts_with("error:") && t.contains("forbidden"),
        "text: {t}"
    );
}
