//! M13 — LLM query expansion. A scripted [`QueryExpander`] stands in for
//! the LLM (the wire implementation in `vctx-agent` has its own unit
//! tests, including degradation on an unreachable endpoint). These prove
//! the search-layer contract: expansion can only AUGMENT the ranking —
//! the original query always contributes; toggles and non-hybrid modes
//! are literal; garbage variants are sanitized away; and variant queries
//! carry the exact same ACL principal, so expansion never leaks.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use vctx_core::expand::QueryExpander;
use vctx_core::{Level, Principal, PrincipalKind, SearchHit, SearchMode};
use vctx_tests::Env;

/// Scripted expander: always answers `variants` and counts invocations.
struct Fake {
    variants: Vec<String>,
    calls: AtomicUsize,
}

impl Fake {
    fn new(variants: &[&str]) -> Self {
        Self {
            variants: variants.iter().map(|s| s.to_string()).collect(),
            calls: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl QueryExpander for Fake {
    async fn expand(&self, _query: &str) -> Vec<String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.variants.clone()
    }
}

/// Corpus: two files match the literal query, one only the variant terms.
async fn corpus(env: &Env) {
    env.put("changelog.md", "release notes summary of the week\n")
        .await;
    env.put("team.md", "release notes templates for the team\n")
        .await;
    // Shares no words with the literal query; matches the variant exactly.
    env.put("runbook.md", "helm revert procedure kubernetes rollback\n")
        .await;
}

fn score_of(hits: &[SearchHit], path: &str) -> Option<f64> {
    hits.iter().find(|h| h.path == path).map(|h| h.score)
}

fn ranked(hits: &[SearchHit]) -> Vec<(String, f64)> {
    hits.iter().map(|h| (h.path.clone(), h.score)).collect()
}

#[tokio::test]
async fn expansion_surfaces_a_file_the_literal_query_cannot_rank() {
    let env = Env::new().await;
    // The literal query matches NOTHING on keywords (no shared words with
    // any file) — only vector noise carries anything into the baseline.
    env.put("office.md", "calendar room bookings and wifi codes\n")
        .await;
    env.put("retro.md", "sprint standup summary outcomes follow ups\n")
        .await;
    env.put("runbook.md", "kubernetes rollback procedure helm revert\n")
        .await;

    // Proof the literal query is empty-handed, and the ceiling the
    // baseline could reach for the runbook (vector noise only).
    let literal = env
        .services
        .search(&env.owner, SearchMode::Keyword, "undo a deploy", None, 10)
        .await
        .unwrap();
    assert!(literal.is_empty(), "literal keywords must match nothing");
    let base = env
        .services
        .search(&env.owner, SearchMode::Hybrid, "undo a deploy", None, 10)
        .await
        .unwrap();
    let base_runbook = score_of(&base, "runbook.md").expect("present via vector list");
    assert!(
        base_runbook <= 1.0 / 61.0 + f64::EPSILON,
        "baseline runbook rides vector noise only: {base_runbook}"
    );

    // Same search, expansion on. Contract-level math (not IR luck): every
    // document's expanded score sums the base list AND a variant list, so
    // the runbook's score must at least double its single-list baseline
    // (<= 1/61) — a strict, deterministic rise. Exact top-1 ordering
    // depends on embedder behavior and is deliberately NOT asserted here.
    let expanded = env
        .services
        .clone()
        .with_expander(Arc::new(Fake::new(&["kubernetes rollback helm revert"])))
        .search(&env.owner, SearchMode::Hybrid, "undo a deploy", None, 10)
        .await
        .unwrap();
    let new_runbook = score_of(&expanded, "runbook.md").unwrap();
    assert!(
        new_runbook >= 2.0 / 63.0 - f64::EPSILON,
        "expanded score must carry both list contributions: {new_runbook}"
    );
    assert!(
        new_runbook > base_runbook,
        "expansion must raise the variant's score: {base_runbook} → {new_runbook}"
    );
    // The fusion actually changed the ranking (all scores gained a term)…
    assert_ne!(ranked(&expanded), ranked(&base));
    // …but never replaced the result set: augmentation only.
    let mut base_paths: Vec<_> = base.iter().map(|h| h.path.clone()).collect();
    let mut exp_paths: Vec<_> = expanded.iter().map(|h| h.path.clone()).collect();
    base_paths.sort();
    exp_paths.sort();
    assert_eq!(base_paths, exp_paths);
}

#[tokio::test]
async fn literal_search_is_the_off_path() {
    let env = Env::new().await;
    corpus(&env).await;

    let base = env
        .services
        .search(&env.owner, SearchMode::Hybrid, "release notes", None, 10)
        .await
        .unwrap();

    // Per-request override beats a configured expander.
    let forced_off = env
        .services
        .clone()
        .with_expander(Arc::new(Fake::new(&["kubernetes rollback helm revert"])))
        .search_opts(
            &env.owner,
            SearchMode::Hybrid,
            "release notes",
            None,
            10,
            Some(false),
        )
        .await
        .unwrap();
    assert_eq!(ranked(&forced_off), ranked(&base));

    // Non-hybrid modes never call the expander at all.
    let fake = Arc::new(Fake::new(&["kubernetes rollback helm revert"]));
    let kw = env
        .services
        .clone()
        .with_expander(fake.clone())
        .search(&env.owner, SearchMode::Keyword, "release notes", None, 10)
        .await
        .unwrap();
    let vec = env
        .services
        .clone()
        .with_expander(fake.clone())
        .search(&env.owner, SearchMode::Vector, "release notes", None, 10)
        .await
        .unwrap();
    assert_eq!(
        fake.calls.load(Ordering::SeqCst),
        0,
        "keyword/vector must not expand"
    );
    // Keyword results are exactly the two literal matches.
    assert_eq!(kw.len(), 2);
    assert!(kw.iter().all(|h| h.path != "runbook.md"));
    assert!(!vec.is_empty(), "vector mode still answers");
}

#[tokio::test]
async fn garbage_variants_are_sanitized_away() {
    let env = Env::new().await;
    corpus(&env).await;
    let base = env
        .services
        .search(&env.owner, SearchMode::Hybrid, "release notes", None, 10)
        .await
        .unwrap();

    // Echo of the original, whitespace, and an oversize blob: all dropped,
    // so the ranking must be byte-identical to no expansion at all.
    let junk = "x".repeat(600);
    let poisoned = env
        .services
        .clone()
        .with_expander(Arc::new(Fake::new(&["release notes", "   ", &junk])))
        .search(&env.owner, SearchMode::Hybrid, "release notes", None, 10)
        .await
        .unwrap();
    assert_eq!(ranked(&poisoned), ranked(&base));
}

#[tokio::test]
async fn variants_never_escape_the_acl() {
    let env = Env::new().await;
    env.put("public/changelog.md", "release notes from the open team\n")
        .await;
    env.put(
        "private/runbook.md",
        "helm revert procedure kubernetes rollback\n",
    )
    .await;

    let (kid, _plain) = env
        .services
        .create_api_key(&env.owner, "scoped")
        .await
        .unwrap();
    let scoped = Principal {
        workspace_id: env.ws,
        key_id: kid,
        actor: "test:scoped".into(),
        kind: PrincipalKind::ApiKey,
        groups: Vec::new(),
    };
    let folder = env
        .services
        .get_node_by_path(&env.owner, "public")
        .await
        .unwrap();
    env.services
        .grant_access(&env.owner, kid, Some(folder.id), Level::Read)
        .await
        .unwrap();
    // Baseline none: private/ is invisible; only the granted subtree shows.
    env.services
        .grant_access(&env.owner, kid, None, Level::None)
        .await
        .unwrap();

    // An aggressive variant aimed straight at the hidden file's words.
    let hits = env
        .services
        .clone()
        .with_expander(Arc::new(Fake::new(&[
            "kubernetes rollback helm revert",
            "runbook",
        ])))
        .search_opts(
            &scoped,
            SearchMode::Hybrid,
            "release notes",
            None,
            20,
            Some(true),
        )
        .await
        .unwrap();
    assert!(
        hits.iter().all(|h| h.path.starts_with("public/")),
        "variant queries must carry the same ACL: {:?}",
        hits.iter().map(|h| &h.path).collect::<Vec<_>>()
    );
    assert!(hits.iter().any(|h| h.path == "public/changelog.md"));

    // The owner (full baseline) DOES see the private file via expansion —
    // proof the expansion itself worked and the filter is what excluded it.
    let full = env
        .services
        .clone()
        .with_expander(Arc::new(Fake::new(&["kubernetes rollback helm revert"])))
        .search(&env.owner, SearchMode::Hybrid, "release notes", None, 20)
        .await
        .unwrap();
    assert!(full.iter().any(|h| h.path == "private/runbook.md"));
}
