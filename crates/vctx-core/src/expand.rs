//! Query expansion: rewriting a search query into a few complementary
//! variants to improve recall (a hybrid search on "undo a deploy" finds
//! the "Kubernetes rollback runbook" only if some query touches those
//! words).
//!
//! The trait deliberately returns plain variants and knows nothing about
//! fusion: the search layer always runs the ORIGINAL query and merges all
//! rankings, so a bad or hostile expansion can add noise but never removes
//! what the original query already found. Expansion is hybrid-only (the
//! spec excludes `regex`, and `keyword`/`vector` stay exactly reproducible
//! — an agent can debug them). It sits in the request path, so
//! implementations must be short-deadlined and degrade to no variants on
//! any failure — search never depends on the expander being up.

use async_trait::async_trait;

/// Upper bound on variants; the spec's "2–4 queries total" with the
/// original counted as one.
pub const MAX_VARIANTS: usize = 3;

/// Sanitize one expander output line for use as a query: trimmed, non-empty,
/// bounded length, and never equal to the original (a variant duplicating
/// the original only re-weights it in fusion).
pub fn sanitize_variant(raw: &str, original: &str) -> Option<String> {
    let v = raw.trim();
    if v.is_empty() || v.len() > 512 {
        return None;
    }
    if v.eq_ignore_ascii_case(original.trim()) {
        return None;
    }
    Some(v.to_string())
}

#[async_trait]
pub trait QueryExpander: Send + Sync {
    /// Rewrite `query` into up to [`MAX_VARIANTS`] complementary variants.
    /// Must be cheap enough for the search path and must return an empty
    /// list rather than fail loudly — the caller has already run the
    /// original query by the time this is awaited.
    async fn expand(&self, query: &str) -> Vec<String>;
}

/// Default: never expands. Offline, deterministic, zero latency — what a
/// deployment without an LLM configured runs.
pub struct NoExpander;

#[async_trait]
impl QueryExpander for NoExpander {
    async fn expand(&self, _query: &str) -> Vec<String> {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_drops_blank_oversize_and_echo_variants() {
        assert_eq!(
            sanitize_variant("  kubernetes rollback  ", "undo deploy").as_deref(),
            Some("kubernetes rollback")
        );
        assert!(sanitize_variant("   ", "undo deploy").is_none());
        assert!(
            sanitize_variant("Undo Deploy", "undo deploy").is_none(),
            "case-insensitive echo"
        );
        let huge = "x".repeat(513);
        assert!(sanitize_variant(&huge, "undo deploy").is_none());
    }

    #[tokio::test]
    async fn no_expander_is_inert() {
        assert!(NoExpander.expand("anything").await.is_empty());
    }
}
