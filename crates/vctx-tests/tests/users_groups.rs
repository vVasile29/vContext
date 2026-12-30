//! M11 — users, groups & roles. These drive `Services`/`users` directly:
//! the ACL engine is the single choke point every transport shares, so
//! green here means users get exactly the same guarantees as API keys.

use vctx_core::{Error, Id, Level, Principal, PrincipalKind};
use vctx_tests::Env;

/// A user principal as the server would build it after OIDC login.
fn user_p(env: &Env, user_id: Id, groups: Vec<Id>) -> Principal {
    Principal {
        workspace_id: env.ws,
        key_id: user_id,
        actor: "test:user".into(),
        kind: PrincipalKind::User,
        groups,
    }
}

/// OIDC login as the server performs it: resolve identity + membership,
/// mirror groups, hand back (user id, role, group ids).
async fn login(
    env: &Env,
    subject: &str,
    email: Option<&str>,
    groups: &[&str],
) -> Option<(Id, String, Vec<Id>)> {
    let groups: Vec<String> = groups.iter().map(|g| g.to_string()).collect();
    vctx_db::users::resolve_login(
        env.services.db_pool(),
        Some(env.ws),
        subject,
        email,
        Some("Test User"),
        &groups,
    )
    .await
    .expect("resolve_login")
    .map(|(_ws, user_id, role, gids)| (user_id, role, gids))
}

async fn put_as(env: &Env, p: &Principal, path: &str, body: &str) -> vctx_core::Result<()> {
    match env.services.get_node_by_path(p, path).await {
        Ok(node) => env
            .services
            .put_content(p, node.id, body, Some(node.version))
            .await
            .map(|_| ()),
        Err(_) => env.services.create_file(p, path, body).await.map(|_| ()),
    }
}

#[tokio::test]
async fn login_without_membership_is_denied() {
    let env = Env::new().await;
    // Nobody added them: the token proves *who*, not *whether*.
    assert!(login(&env, "stranger-1", Some("stranger@x.test"), &[])
        .await
        .is_none());
}

#[tokio::test]
async fn group_sign_in_enrolls_by_subject_in_only_the_configured_workspace() {
    let env = Env::new().await;
    let pool = env.services.db_pool();
    let workspace: String = sqlx::query_scalar("SELECT name FROM workspace WHERE id = $1")
        .bind(env.ws)
        .fetch_one(pool)
        .await
        .unwrap();
    let subject = "kc-group-test";
    let groups = ["/vcontext-users".to_owned()];
    let sign_in = |requested| {
        vctx_db::users::resolve_group_login(pool, &workspace, requested, subject, None, &groups)
    };
    assert!(matches!(
        sign_in(Some(vctx_core::new_id())).await,
        Err(Error::Forbidden(_))
    ));
    assert!(login(&env, subject, None, &[]).await.is_none());
    let (ws, user, role, group_ids) = sign_in(None).await.unwrap();
    assert_eq!(ws, env.ws);
    assert_eq!(role, "member");
    assert_eq!(group_ids.len(), 1);
    assert_eq!(sign_in(Some(ws)).await.unwrap().1, user);
}

#[tokio::test]
async fn configured_maintainers_can_read_the_roster_but_not_manage_groups() {
    let env = Env::new().await;
    let path = "/vcontext-users/vault-maintainers";
    let services = env
        .services
        .clone()
        .with_people_reader_group(Some(std::sync::Arc::from(path)));
    services
        .add_member(&env.owner, Some("kc-maintainer"), None, None, "member")
        .await
        .unwrap();
    let (id, _, groups) = login(&env, "kc-maintainer", None, &[path]).await.unwrap();
    let maintainer = user_p(&env, id, groups);
    assert!(services.list_members(&maintainer).await.is_ok());
    assert!(services.list_groups(&maintainer).await.is_ok());
    assert!(matches!(
        services.register_group(&maintainer, "/unauthorized").await,
        Err(Error::Forbidden(_))
    ));
    assert!(matches!(
        services.list_members(&user_p(&env, id, vec![])).await,
        Err(Error::Forbidden(_))
    ));
}

#[tokio::test]
async fn owner_can_register_a_group_before_first_sign_in() {
    let env = Env::new().await;
    let path = "/vcontext-users/engineering/editors";
    let id = env.services.register_group(&env.owner, path).await.unwrap();
    assert_eq!(env.services.register_group(&env.owner, path).await.unwrap(), id);
    assert!(matches!(
        env.services.register_group(&env.owner, "engineering/editors").await,
        Err(Error::Invalid(_))
    ));
    let groups = env.services.list_groups(&env.owner).await.unwrap();
    assert!(groups.iter().any(|g| g.id == id && g.members.is_empty()));
    env.services
        .add_member(&env.owner, Some("kc-editor"), None, None, "member")
        .await
        .unwrap();
    let (member, _, claims) = login(&env, "kc-editor", None, &[path]).await.unwrap();
    assert_eq!(claims, vec![id]);
    assert!(matches!(
        env.services.register_group(&user_p(&env, member, claims), path).await,
        Err(Error::Forbidden(_))
    ));
}

#[tokio::test]
async fn jit_login_links_preprovisioned_email_row() {
    let env = Env::new().await;
    // Owner invites by email before Dana ever logs in.
    let invited = env
        .services
        .add_member(
            &env.owner,
            None,
            Some("dana@x.test"),
            Some("Dana"),
            "member",
        )
        .await
        .unwrap();
    // First login arrives with an IdP subject: it must adopt the same row.
    let (user_id, role, _) = login(&env, "kc-dana-1", Some("dana@x.test"), &[])
        .await
        .expect("membership");
    assert_eq!(user_id, invited, "email link, not a duplicate row");
    assert_eq!(role, "member");
    // A second login is idempotent and keeps the row.
    let again = login(&env, "kc-dana-1", Some("dana@x.test"), &[])
        .await
        .expect("still a member");
    assert_eq!(again.0, user_id);
    // Roster shows the linked identity.
    let roster = env.services.list_members(&env.owner).await.unwrap();
    assert_eq!(roster.len(), 1);
    assert_eq!(roster[0].subject.as_deref(), Some("kc-dana-1"));
}

#[tokio::test]
async fn role_baselines_read_edit_full() {
    let env = Env::new().await;
    env.mkdir("guides").await;
    env.put("guides/open.md", "hi\n").await;

    // member ⇒ default member_baseline (read): reads ok, writes refused.
    let dana = env
        .services
        .add_member(&env.owner, Some("s-dana"), None, None, "member")
        .await
        .unwrap();
    let dana = user_p(&env, dana, vec![]);
    assert_eq!(
        env.services
            .get_node_by_path(&dana, "guides/open.md")
            .await
            .unwrap()
            .name,
        "open.md"
    );
    assert!(matches!(
        put_as(&env, &dana, "guides/new.md", "nope").await,
        Err(Error::Forbidden(_))
    ));

    // admin ⇒ default admin_baseline (edit): writes ok, governance no.
    let alex = env
        .services
        .add_member(&env.owner, Some("s-alex"), None, None, "admin")
        .await
        .unwrap();
    let alex = user_p(&env, alex, vec![]);
    put_as(&env, &alex, "guides/admin-note.md", "written\n")
        .await
        .expect("admin can edit");
    assert!(matches!(
        env.services.list_members(&alex).await,
        Err(Error::Forbidden(_))
    ));

    // owner role ⇒ full: governance included.
    let root = env
        .services
        .add_member(&env.owner, Some("s-root"), None, None, "owner")
        .await
        .unwrap();
    let root_p = user_p(&env, root, vec![]);
    assert_eq!(
        env.services.actor_role(&root_p).await.unwrap().as_deref(),
        Some("owner")
    );
    env.services
        .list_members(&root_p)
        .await
        .expect("owner sees roster");
    // ...and the same write path works.
    put_as(&env, &root_p, "root-note.md", "ok\n").await.unwrap();
}

#[tokio::test]
async fn member_baseline_none_hides_everything() {
    let env = Env::new().await;
    env.put("secret.md", "shh\n").await;
    env.services
        .set_baselines(&env.owner, Level::Edit, Level::None)
        .await
        .unwrap();

    let dana = env
        .services
        .add_member(&env.owner, Some("s-dana"), None, None, "member")
        .await
        .unwrap();
    let dana = user_p(&env, dana, vec![]);
    // Hidden, not forbidden: no existence leak (same rule as keys).
    assert!(matches!(
        env.services.get_node_by_path(&dana, "secret.md").await,
        Err(Error::NotFound { .. })
    ));
    assert!(matches!(
        env.services.list_children(&dana, None).await.as_deref(),
        Ok([]) | Err(_)
    ));

    // Baselines are workspace settings an admin may not touch.
    let alex = env
        .services
        .add_member(&env.owner, Some("s-alex"), None, None, "admin")
        .await
        .unwrap();
    assert!(matches!(
        env.services
            .set_baselines(&user_p(&env, alex, vec![]), Level::Full, Level::Full)
            .await,
        Err(Error::Forbidden(_))
    ));
}

#[tokio::test]
async fn grants_widen_users_and_groups() {
    let env = Env::new().await;
    env.mkdir("proj").await;
    env.put("other.md", "no\n").await;
    let proj = env
        .services
        .get_node_by_path(&env.owner, "proj")
        .await
        .unwrap()
        .id;

    let (dana, _, gids) = {
        env.services
            .add_member(
                &env.owner,
                Some("s-dana"),
                Some("dana@x.test"),
                None,
                "member",
            )
            .await
            .unwrap();
        login(&env, "s-dana", Some("dana@x.test"), &["eng"])
            .await
            .expect("dana is a member")
    };
    assert_eq!(gids.len(), 1, "one group mirrored from the token");
    let eng = gids[0];

    // Direct user grant: edit on /proj widens the read baseline downward.
    env.services
        .grant_principal(&env.owner, "user", dana, Some(proj), Level::Edit)
        .await
        .unwrap();
    let dana_p = user_p(&env, dana, vec![eng]);
    put_as(&env, &dana_p, "proj/plan.md", "edit via user grant\n")
        .await
        .expect("user grant widens");
    assert!(matches!(
        put_as(&env, &dana_p, "other.md", "nope").await,
        Err(Error::Forbidden { .. }) | Err(Error::NotFound { .. })
    ));
    env.services
        .revoke_principal(&env.owner, "user", dana, Some(proj))
        .await
        .unwrap();

    // Group grant: same widening via group membership alone.
    env.services
        .grant_principal(&env.owner, "group", eng, Some(proj), Level::Edit)
        .await
        .unwrap();
    put_as(&env, &dana_p, "proj/via-group.md", "edit via group grant\n")
        .await
        .expect("group grant widens");

    // A non-member of the group sees none of it.
    env.services
        .add_member(
            &env.owner,
            Some("s-osee"),
            Some("osee@x.test"),
            None,
            "member",
        )
        .await
        .unwrap();
    let (osee, _, _) = login(&env, "s-osee", Some("osee@x.test"), &["sales"])
        .await
        .expect("osee is a member");
    let osee_p = user_p(&env, osee, vec![]);
    assert!(matches!(
        put_as(&env, &osee_p, "proj/interloper.md", "x").await,
        Err(Error::Forbidden(_))
    ));

    // Group resync at next login: dropping the group drops the access.
    let (_, _, gids) = login(&env, "s-dana", Some("dana@x.test"), &[])
        .await
        .expect("re-login without eng");
    assert!(gids.is_empty());
    let dana_now = user_p(&env, dana, vec![]);
    assert!(matches!(
        put_as(&env, &dana_now, "proj/more.md", "x").await,
        Err(Error::Forbidden(_))
    ));

    // The group row survives (grants keep it meaningful); membership is gone.
    let groups = env.services.list_groups(&env.owner).await.unwrap();
    let eng_row = groups.iter().find(|g| g.name == "eng").expect("eng row");
    assert!(!eng_row.members.contains(&osee));
    assert!(!eng_row.members.contains(&dana));
}

#[tokio::test]
async fn last_owner_is_protected_and_removal_clears_grants() {
    let env = Env::new().await;
    env.mkdir("proj").await;
    let proj = env
        .services
        .get_node_by_path(&env.owner, "proj")
        .await
        .unwrap()
        .id;

    let u1 = env
        .services
        .add_member(&env.owner, Some("s-u1"), None, None, "owner")
        .await
        .unwrap();
    let (id, role, _) = login(&env, "s-u1", Some("u1@x.test"), &[])
        .await
        .expect("u1 logs in as owner");
    assert_eq!((id, role.as_str()), (u1, "owner"));

    // Widening grant that must die with the membership.
    env.services
        .grant_principal(&env.owner, "user", u1, Some(proj), Level::Edit)
        .await
        .unwrap();

    // Demoting or removing the LAST owner user is refused (keys still own
    // the workspace, but the human roster must never hit zero owners).
    assert!(matches!(
        env.services.set_member_role(&env.owner, u1, "member").await,
        Err(Error::Conflict(_))
    ));
    assert!(matches!(
        env.services.remove_member(&env.owner, u1).await,
        Err(Error::Conflict(_))
    ));

    // Second owner unblocks the first demotion.
    let u2 = env
        .services
        .add_member(&env.owner, Some("s-u2"), None, None, "owner")
        .await
        .unwrap();
    env.services
        .set_member_role(&env.owner, u1, "member")
        .await
        .unwrap();

    // Removal takes the user's direct grants with it: re-joining must not
    // resurrect the old widening.
    env.services.remove_member(&env.owner, u1).await.unwrap();
    env.services
        .add_member(&env.owner, Some("s-u1"), None, None, "member")
        .await
        .unwrap();
    let u1_p = user_p(&env, u1, vec![]);
    assert!(matches!(
        put_as(&env, &u1_p, "proj/zombie.md", "x").await,
        Err(Error::Forbidden(_))
    ));
    let _ = u2;
}

#[tokio::test]
async fn multi_workspace_login_requires_explicit_workspace() {
    let env = Env::new().await;
    env.services
        .add_member(
            &env.owner,
            Some("s-nomad"),
            Some("nomad@x.test"),
            None,
            "member",
        )
        .await
        .unwrap();
    // A second workspace + membership, inserted directly (the one-shot
    // init path deliberately creates only the first).
    let ws2 = vctx_core::new_id();
    sqlx::query("INSERT INTO workspace (id, name) VALUES ($1, $2)")
        .bind(ws2)
        .bind("ws-second")
        .execute(env.services.db_pool())
        .await
        .unwrap();
    let (nomad, _, _) = login(&env, "s-nomad", Some("nomad@x.test"), &[])
        .await
        .expect("first workspace login");
    sqlx::query(
        "INSERT INTO workspace_user (workspace_id, user_id, role) VALUES ($1, $2, 'member')",
    )
    .bind(ws2)
    .bind(nomad)
    .execute(env.services.db_pool())
    .await
    .unwrap();

    // Ambiguous: refuse rather than guess which workspace to act in.
    let err = vctx_db::users::resolve_login(
        env.services.db_pool(),
        None,
        "s-nomad",
        Some("nomad@x.test"),
        None,
        &[],
    )
    .await;
    assert!(matches!(err, Err(Error::Forbidden(_))));

    // Explicit workspace resolves, and groups are workspace-scoped.
    let ok = vctx_db::users::resolve_login(
        env.services.db_pool(),
        Some(env.ws),
        "s-nomad",
        Some("nomad@x.test"),
        None,
        &["eng".into()],
    )
    .await
    .unwrap()
    .expect("member of ws1");
    assert_eq!(ok.0, env.ws);
    assert_eq!(ok.3.len(), 1);
}
