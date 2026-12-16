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

#[tokio::test]
async fn expansion_surfaces_a_file_the_literal_query_cannot_rank() {
    let env = Env::new().await;
    corpus(&env).await;

    // Baseline: hybrid without an expander — the runbook ranks last of
    // the three (only vector noise carries it in).
    let base = env
        .services
        .search(&env.owner, SearchMode::Hybrid, "release notes", None, 10)
        .await
        .unwrap();
    let base_runbook = score_of(&base, "runbook.md").expect("present via vector list");
    assert_ne!(base.first().map(|h| h.path.as_str()), Some("runbook.md"));

    // Same search, expansion on: the variant puts the runbook at the top
    // and strictly raises its score, while the original matches stay in.
    let expanded = env
        .services
        .clone()
        .with_expander(Arc::new(Fake::new(&["kubernetes rollback helm revert"])))
        .search(&env.owner, SearchMode::Hybrid, "release notes", None, 10)
        .await
        .unwrap();
    assert_eq!(
        expanded.first().map(|h| h.path.as_str()),
        Some("runbook.md")
    );
    let new_runbook = score_of(&expanded, "runbook.md").unwrap();
    assert!(
        new_runbook > base_runbook,
        "expansion must raise the variant's score: {base_runbook} → {new_runbook}"
    );
    // Augmentation, not replacement: the literal winners are still there.
    assert!(score_of(&expanded, "changelog.md").is_some());
    assert!(score_of(&expanded, "team.md").is_some());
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
    assert_eq!(
        forced_off
            .iter()
            .map(|h| (h.path.clone(), h.score))
            .collect::<Vec<_>>(),
        base.iter()
            .map(|h| (h.path.clone(), h.score))
            .collect::<Vec<_>>()
    );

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
    assert_eq!(
        poisoned
            .iter()
            .map(|h| (h.path.clone(), h.score))
            .collect::<Vec<_>>(),
        base.iter()
            .map(|h| (h.path.clone(), h.score))
            .collect::<Vec<_>>()
    );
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
