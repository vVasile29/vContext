//! M12 — partial change resolution.
//!
//! A reviewer can accept some edits of a multi-edit change and reject
//! others. These encode the guarantees that make that safe: the accepted
//! edits run the same apply/merge path as a full accept (a conflict rolls
//! the *whole* resolve back), every pending edit must be decided exactly
//! once, the final status reflects the mix, and per-edit resolutions stay
//! visible on the change.

use vctx_core::{ChangeStatus, EditKind, EditResolution, Error, Id, Level};
use vctx_db::services::EditInput;
use vctx_tests::Env;

fn create(path: &str, body: &str) -> EditInput {
    EditInput {
        kind: EditKind::Create,
        target_path: path.into(),
        node_id: None,
        base_version: None,
        proposed_body: Some(body.into()),
    }
}

fn replace(path: &str, node_id: Id, base: i32, body: &str) -> EditInput {
    EditInput {
        kind: EditKind::Replace,
        target_path: path.into(),
        node_id: Some(node_id),
        base_version: Some(base),
        proposed_body: Some(body.into()),
    }
}

/// Edit ids of a change, in display order.
async fn edit_ids(env: &Env, change: Id) -> Vec<Id> {
    let (_c, edits) = env.services.get_change(&env.owner, change).await.unwrap();
    edits.into_iter().map(|e| e.id).collect()
}

/// Resolutions keyed by edit id, in display order.
async fn resolutions(env: &Env, change: Id) -> Vec<EditResolution> {
    let (_c, edits) = env.services.get_change(&env.owner, change).await.unwrap();
    edits.into_iter().map(|e| e.resolution).collect()
}

#[tokio::test]
async fn mixed_resolve_applies_accepts_skips_rejects() {
    let env = Env::new().await;
    let change = env
        .services
        .propose_change(
            &env.owner,
            "three proposals",
            vec![
                create("keep-a.md", "a\n"),
                create("keep-b.md", "b\n"),
                create("drop-c.md", "c\n"),
            ],
        )
        .await
        .unwrap();
    assert_eq!(change.status, ChangeStatus::AwaitingReviewer);
    assert_eq!(
        resolutions(&env, change.id).await,
        vec![
            EditResolution::Pending,
            EditResolution::Pending,
            EditResolution::Pending
        ]
    );
    // Nothing is live before a decision.
    assert!(env.cat_or_none("keep-a.md").await.is_none());

    let ids = edit_ids(&env, change.id).await;
    let done = env
        .services
        .resolve_change(
            &env.owner,
            change.id,
            &[ids[0], ids[1]],
            &[ids[2]],
            Some("mixed on purpose"),
        )
        .await
        .unwrap();
    assert_eq!(done.status, ChangeStatus::PartiallyApplied);
    assert_eq!(done.reason.as_deref(), Some("mixed on purpose"));
    assert!(done.decided_at.is_some());

    // Accepted edits landed; the rejected one never touched the tree.
    assert_eq!(env.cat("keep-a.md").await, "a\n");
    assert_eq!(env.cat("keep-b.md").await, "b\n");
    assert!(env.cat_or_none("drop-c.md").await.is_none());

    // Per-edit outcomes stay visible on the settled change.
    assert_eq!(
        resolutions(&env, change.id).await,
        vec![
            EditResolution::Applied,
            EditResolution::Applied,
            EditResolution::Rejected
        ]
    );

    // …and the new status is listable/filterable.
    let mixed = env
        .services
        .list_changes(&env.owner, Some(ChangeStatus::PartiallyApplied))
        .await
        .unwrap();
    assert_eq!(mixed.len(), 1);
    assert_eq!(mixed[0].id, change.id);
}

#[tokio::test]
async fn resolve_all_one_way_matches_plain_accept_and_reject() {
    let env = Env::new().await;

    // All accepted → plain `applied`, not `partiallyApplied`.
    let c1 = env
        .services
        .propose_change(
            &env.owner,
            "both good",
            vec![create("x.md", "x\n"), create("y.md", "y\n")],
        )
        .await
        .unwrap();
    let ids = edit_ids(&env, c1.id).await;
    let d1 = env
        .services
        .resolve_change(&env.owner, c1.id, &ids, &[], None)
        .await
        .unwrap();
    assert_eq!(d1.status, ChangeStatus::Applied);
    assert_eq!(env.cat("x.md").await, "x\n");
    assert_eq!(env.cat("y.md").await, "y\n");

    // All rejected → plain `rejected`, nothing lands.
    let c2 = env
        .services
        .propose_change(
            &env.owner,
            "both bad",
            vec![create("p.md", "p\n"), create("q.md", "q\n")],
        )
        .await
        .unwrap();
    let ids = edit_ids(&env, c2.id).await;
    let d2 = env
        .services
        .resolve_change(&env.owner, c2.id, &[], &ids, Some("nope"))
        .await
        .unwrap();
    assert_eq!(d2.status, ChangeStatus::Rejected);
    assert!(env.cat_or_none("p.md").await.is_none());
    assert!(env.cat_or_none("q.md").await.is_none());
}

#[tokio::test]
async fn plain_accept_and_reject_settle_edit_resolutions() {
    let env = Env::new().await;

    // accept_change keeps resolution state coherent: every edit applied.
    let c1 = env
        .services
        .propose_change(
            &env.owner,
            "accept me",
            vec![create("a.md", "a"), create("b.md", "b")],
        )
        .await
        .unwrap();
    env.services.accept_change(&env.owner, c1.id).await.unwrap();
    assert_eq!(
        resolutions(&env, c1.id).await,
        vec![EditResolution::Applied, EditResolution::Applied]
    );

    // reject_change marks every edit rejected.
    let c2 = env
        .services
        .propose_change(&env.owner, "reject me", vec![create("c.md", "c")])
        .await
        .unwrap();
    env.services
        .reject_change(&env.owner, c2.id, Some("no thanks"))
        .await
        .unwrap();
    assert_eq!(
        resolutions(&env, c2.id).await,
        vec![EditResolution::Rejected]
    );
}

#[tokio::test]
async fn resolve_must_decide_every_pending_edit_exactly_once() {
    let env = Env::new().await;
    let change = env
        .services
        .propose_change(
            &env.owner,
            "decide all",
            vec![create("one.md", "1\n"), create("two.md", "2\n")],
        )
        .await
        .unwrap();
    let ids = edit_ids(&env, change.id).await;

    // One edit left undecided → rejected up front, nothing applies.
    let err = env
        .services
        .resolve_change(&env.owner, change.id, &[ids[0]], &[], None)
        .await;
    assert!(
        matches!(&err, Err(Error::Invalid(m)) if m.contains("every pending edit")),
        "expected an invalid-decision error, got {err:?}"
    );

    // Unknown edit id → invalid.
    let stranger = vctx_core::new_id();
    let err = env
        .services
        .resolve_change(&env.owner, change.id, &[ids[0], stranger], &[], None)
        .await;
    assert!(
        matches!(&err, Err(Error::Invalid(m)) if m.contains("not part of this change")),
        "expected an unknown-edit error, got {err:?}"
    );

    // The same edit on both sides → decided twice.
    let err = env
        .services
        .resolve_change(&env.owner, change.id, &[ids[0], ids[1]], &[ids[0]], None)
        .await;
    assert!(
        matches!(&err, Err(Error::Invalid(m)) if m.contains("twice")),
        "expected a double-decision error, got {err:?}"
    );

    // Empty decision → invalid.
    let err = env
        .services
        .resolve_change(&env.owner, change.id, &[], &[], None)
        .await;
    assert!(matches!(err, Err(Error::Invalid(_))));

    // All attempts failed: the change is still awaiting review, untouched.
    let (c, _) = env
        .services
        .get_change(&env.owner, change.id)
        .await
        .unwrap();
    assert_eq!(c.status, ChangeStatus::AwaitingReviewer);
    assert!(env.cat_or_none("one.md").await.is_none());
    assert!(env.cat_or_none("two.md").await.is_none());

    // A settled change cannot be resolved again.
    env.services
        .resolve_change(&env.owner, change.id, &ids, &[], None)
        .await
        .unwrap();
    let err = env
        .services
        .resolve_change(&env.owner, change.id, &ids, &[], None)
        .await;
    assert!(
        matches!(&err, Err(Error::Conflict(m)) if m.contains("applied")),
        "settled change must refuse a second resolve, got {err:?}"
    );
}

#[tokio::test]
async fn conflict_rolls_back_the_whole_resolve_then_recovers() {
    let env = Env::new().await;
    env.put("doc.md", "alpha\nbeta\ngamma\n").await;
    let doc = env
        .services
        .get_node_by_path(&env.owner, "doc.md")
        .await
        .unwrap();

    // One edit will conflict at apply time, one is clean.
    let change = env
        .services
        .propose_change(
            &env.owner,
            "one will conflict",
            vec![
                replace("doc.md", doc.id, 1, "ALPHA?\nbeta\ngamma\n"),
                create("note.md", "review me\n"),
            ],
        )
        .await
        .unwrap();
    let ids = edit_ids(&env, change.id).await;

    // Live content moves under the proposal on the *same* line the edit
    // touches → a true three-way conflict when the resolve applies it.
    env.services
        .put_content(&env.owner, doc.id, "LIVE\nbeta\ngamma\n", Some(1))
        .await
        .unwrap();

    let err = env
        .services
        .resolve_change(&env.owner, change.id, &ids, &[], None)
        .await;
    assert!(
        matches!(err, Err(Error::MergeConflict { .. })),
        "expected a merge conflict, got {err:?}"
    );

    // The whole resolve rolled back: change parked, nothing applied — the
    // clean edit did NOT sneak in — and no edit was settled.
    let (c, _) = env
        .services
        .get_change(&env.owner, change.id)
        .await
        .unwrap();
    assert_eq!(c.status, ChangeStatus::Conflicted);
    assert!(env.cat_or_none("note.md").await.is_none());
    assert_eq!(env.cat("doc.md").await, "LIVE\nbeta\ngamma\n");
    assert_eq!(
        resolutions(&env, change.id).await,
        vec![EditResolution::Pending, EditResolution::Pending]
    );

    // Recovery path: reject the conflicting edit, accept the clean one.
    let (c, edits) = env
        .services
        .get_change(&env.owner, change.id)
        .await
        .unwrap();
    assert_eq!(edits.len(), 2);
    let doc_edit = edits.iter().find(|e| e.target_path == "doc.md").unwrap().id;
    let note_edit = edits
        .iter()
        .find(|e| e.target_path == "note.md")
        .unwrap()
        .id;
    let _ = c;
    let done = env
        .services
        .resolve_change(
            &env.owner,
            change.id,
            &[note_edit],
            &[doc_edit],
            Some("drop the conflicting line edit"),
        )
        .await
        .unwrap();
    assert_eq!(done.status, ChangeStatus::PartiallyApplied);
    assert_eq!(env.cat("note.md").await, "review me\n");
    // The rejected edit leaves the live doc exactly as the external write made it.
    assert_eq!(env.cat("doc.md").await, "LIVE\nbeta\ngamma\n");
}

#[tokio::test]
async fn resolve_needs_full_like_accept_and_reject() {
    let env = Env::new().await;
    let change = env
        .services
        .propose_change(&env.owner, "needs a reviewer", vec![create("f.md", "f\n")])
        .await
        .unwrap();
    let ids = edit_ids(&env, change.id).await;

    // An edit-level key can write but must not review content.
    let (kid, _plain) = env
        .services
        .create_api_key(&env.owner, "writer")
        .await
        .unwrap();
    let writer = vctx_core::Principal {
        workspace_id: env.ws,
        key_id: kid,
        actor: "test:writer".into(),
        kind: vctx_core::PrincipalKind::ApiKey,
        groups: Vec::new(),
    };
    env.services
        .grant_access(&env.owner, kid, None, Level::Edit)
        .await
        .unwrap();

    let err = env
        .services
        .resolve_change(&writer, change.id, &ids, &[], None)
        .await;
    assert!(
        matches!(err, Err(Error::Forbidden(_))),
        "review is a Full action, got {err:?}"
    );
    // Still pending for a real reviewer.
    let (c, _) = env
        .services
        .get_change(&env.owner, change.id)
        .await
        .unwrap();
    assert_eq!(c.status, ChangeStatus::AwaitingReviewer);
    assert!(env.cat_or_none("f.md").await.is_none());
}
