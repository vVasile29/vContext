//! Retrieval: keyword (Postgres FTS), vector (pgvector cosine), regex, and
//! hybrid fusion. All three share one result shape and every engine
//! filters by workspace inside the SQL — post-filtering is never trusted.
//!
//! The KeywordIndex here is plain FTS today; the query shape (ranked
//! passage ids for a term query) is what a `pg_search`/tantivy swap keeps
//! identical.

use std::time::Instant;

use vctx_core::embed::to_pgvector_literal;
use vctx_core::{Error, Id, Principal, SearchHit, SearchMode};

use crate::err::e;
use crate::index::active_generation;
use crate::pool::Db;
use vctx_core::embed::Embedder;
use vctx_core::expand::{sanitize_variant, QueryExpander, MAX_VARIANTS};

/// Reciprocal-rank-fusion constant; 60 is the standard IR choice and the
/// one production search APIs behave well with.
const RRF_K: f64 = 60.0;

pub struct SearchRequest<'a> {
    pub mode: SearchMode,
    pub query: &'a str,
    /// Optional subtree restriction (path prefix), empty = whole workspace.
    pub scope: Option<&'a str>,
    pub limit: usize,
    /// Hybrid-only query expansion override: `None` = on when an expander
    /// is configured, `Some(false)` off, `Some(true)` explicit on.
    pub expand: Option<bool>,
}

pub async fn search(
    db: &Db,
    principal: &Principal,
    req: &SearchRequest<'_>,
    embedder: &dyn Embedder,
    expander: &dyn QueryExpander,
) -> vctx_core::Result<Vec<SearchHit>> {
    let started = Instant::now();
    let fetch_limit = (req.limit * 2).max(20) as i64;

    // A readable workspace baseline permits discovery everywhere. Resolve
    // the actual principal kind so users retain role and group restrictions.
    let read_all = {
        let mut conn = db.pool().acquire().await.map_err(e)?;
        crate::acl::baseline(
            &mut conn,
            principal.workspace_id,
            principal.kind.as_str(),
            principal.key_id,
        )
        .await?
    } >= vctx_core::Level::Read;

    let hits = match req.mode {
        SearchMode::Keyword => keyword(db, principal, req, fetch_limit, read_all).await?,
        SearchMode::Vector => vector(db, principal, req, embedder, fetch_limit, read_all).await?,
        SearchMode::Regex => regex(db, principal, req, read_all).await?,
        SearchMode::Hybrid => {
            let base = hybrid_pass(db, principal, req, embedder, fetch_limit, read_all).await?;
            // Expansion augments the ranking; the original query always
            // contributes, so a bad expansion adds noise but never hides
            // what the original already found.
            if req.expand == Some(false) {
                base
            } else {
                let variants = variants_for(expander, req.query).await;
                if variants.is_empty() {
                    base
                } else {
                    let mut lists = vec![base];
                    for v in &variants {
                        let vreq = SearchRequest {
                            mode: req.mode,
                            query: v,
                            scope: req.scope,
                            limit: req.limit,
                            expand: Some(false), // variants never re-expand
                        };
                        lists.push(
                            hybrid_pass(db, principal, &vreq, embedder, fetch_limit, read_all)
                                .await?,
                        );
                    }
                    fuse_lists(&lists, req.limit)
                }
            }
        }
    };

    crate::search::log(
        db,
        principal,
        req,
        &hits,
        started.elapsed().as_millis() as i32,
    )
    .await;
    Ok(hits)
}

/// Shared join shape: workspace paths CTE + optional scope prefix.
const HITS_SELECT: &str = "WITH RECURSIVE paths AS ( \
    SELECT id, name::text AS path, 1 AS depth FROM node \
      WHERE workspace_id = $1 AND parent_id IS NULL AND deleted_at IS NULL \
    UNION ALL \
    SELECT c.id, p.path || '/' || c.name, p.depth + 1 FROM node c \
      JOIN paths p ON c.parent_id = p.id \
      WHERE c.deleted_at IS NULL AND p.depth < 32 \
  )";

fn scope_clause(scope: Option<&str>) -> String {
    match scope {
        Some(s) => format!(
            "AND (p.path = '{}' OR p.path LIKE '{}/%')",
            s.replace('\'', "''"),
            s.replace('\'', "''")
        ),
        None => String::new(),
    }
}

#[derive(sqlx::FromRow)]
struct HitRow {
    // Carried by the query for symmetry with future dedupe work; hits key
    // on (file, heading, text) instead.
    #[allow(dead_code)]
    passage_id: i64,
    file_id: Id,
    path: String,
    heading_trail: String,
    text: String,
    score: f64,
}

impl HitRow {
    fn into_hit(self) -> SearchHit {
        SearchHit {
            file_id: self.file_id,
            path: self.path,
            heading_trail: self.heading_trail,
            text: self.text,
            score: self.score,
        }
    }
}

/// ACL SQL pieces per restriction state: extra CTEs, a predicate, and the
/// first free placeholder (restricted principals consume `$2` ptype /
/// `$3` id / `$4` read_all).
fn acl_pieces(read_all: bool) -> (String, String, u8) {
    if read_all {
        (String::new(), String::new(), 2)
    } else {
        (
            crate::acl::READABLE_CTES.to_string(),
            format!("AND {}", crate::acl::READABLE_PRED),
            5,
        )
    }
}

/// Bind the fixed prefix: ws, then ptype+id+read_all for restricted principals.
fn bind_acl<'a>(
    q: sqlx::query::QueryAs<'a, sqlx::Postgres, HitRow, sqlx::postgres::PgArguments>,
    principal: &Principal,
    read_all: bool,
) -> sqlx::query::QueryAs<'a, sqlx::Postgres, HitRow, sqlx::postgres::PgArguments> {
    let q = q.bind(principal.workspace_id);
    if read_all {
        q
    } else {
        q.bind(principal.kind.as_str())
            .bind(principal.key_id)
            .bind(read_all)
    }
}

async fn keyword(
    db: &Db,
    principal: &Principal,
    req: &SearchRequest<'_>,
    limit: i64,
    read_all: bool,
) -> vctx_core::Result<Vec<SearchHit>> {
    let (cte, pred, base) = acl_pieces(read_all);
    let (qp, lp) = (format!("${base}"), format!("${}", base + 1));
    let sql = format!(
        "{HITS_SELECT}{cte} \
         SELECT pa.id AS passage_id, n.id AS file_id, p.path, pa.heading_trail, pa.text, \
                ts_rank(to_tsvector('english', pa.text), plainto_tsquery('english', {qp}))::float8 AS score \
         FROM passage pa \
         JOIN node n ON n.id = pa.node_id \
         JOIN paths p ON p.id = n.id \
         WHERE n.workspace_id = $1 AND n.deleted_at IS NULL \
           AND to_tsvector('english', pa.text) @@ plainto_tsquery('english', {qp}) \
           {pred} \
           {} \
         ORDER BY score DESC LIMIT {lp}",
        scope_clause(req.scope)
    );
    let rows = bind_acl(sqlx::query_as::<_, HitRow>(&sql), principal, read_all)
        .bind(req.query)
        .bind(limit)
        .fetch_all(db.pool())
        .await
        .map_err(e)?;
    Ok(rows.into_iter().map(HitRow::into_hit).collect())
}

async fn vector(
    db: &Db,
    principal: &Principal,
    req: &SearchRequest<'_>,
    embedder: &dyn Embedder,
    limit: i64,
    read_all: bool,
) -> vctx_core::Result<Vec<SearchHit>> {
    let mut conn = db.pool().acquire().await.map_err(e)?;
    let gen = active_generation(&mut conn, principal.workspace_id, embedder).await?;
    drop(conn);
    let qv = embedder.embed_query(req.query)?;
    let literal = to_pgvector_literal(&qv);

    let (cte, pred, base) = acl_pieces(read_all);
    let (gp, vp, lp) = (
        format!("${base}"),
        format!("${}", base + 1),
        format!("${}", base + 2),
    );
    let sql = format!(
        "{HITS_SELECT}{cte} \
         SELECT pa.id AS passage_id, n.id AS file_id, p.path, pa.heading_trail, pa.text, \
                1 - (pe.embedding <=> {vp}::vector) AS score \
         FROM passage_embedding pe \
         JOIN passage pa ON pa.id = pe.passage_id \
         JOIN node n ON n.id = pa.node_id \
         JOIN paths p ON p.id = n.id \
         WHERE pe.generation_id = {gp} AND n.workspace_id = $1 AND n.deleted_at IS NULL \
           {pred} \
           {} \
         ORDER BY pe.embedding <=> {vp}::vector LIMIT {lp}",
        scope_clause(req.scope)
    );
    let rows = bind_acl(sqlx::query_as::<_, HitRow>(&sql), principal, read_all)
        .bind(gen)
        .bind(&literal)
        .bind(limit)
        .fetch_all(db.pool())
        .await
        .map_err(e)?;
    Ok(rows.into_iter().map(HitRow::into_hit).collect())
}

async fn regex(
    db: &Db,
    principal: &Principal,
    req: &SearchRequest<'_>,
    read_all: bool,
) -> vctx_core::Result<Vec<SearchHit>> {
    // Postgres POSIX regex via `~`. ReDoS-safe engine on our side is a
    // non-issue (Rust regex never used here); syntax errors map to 400.
    let (cte, pred, base) = acl_pieces(read_all);
    let (qp, lp) = (format!("${base}"), format!("${}", base + 1));
    let sql = format!(
        "{HITS_SELECT}{cte} \
         SELECT pa.id AS passage_id, n.id AS file_id, p.path, pa.heading_trail, pa.text, \
                1.0::float8 AS score \
         FROM passage pa \
         JOIN node n ON n.id = pa.node_id \
         JOIN paths p ON p.id = n.id \
         WHERE n.workspace_id = $1 AND n.deleted_at IS NULL AND pa.text ~ {qp} \
           {pred} \
           {} \
         ORDER BY n.id, pa.ord LIMIT {lp}",
        scope_clause(req.scope)
    );
    let rows = bind_acl(sqlx::query_as::<_, HitRow>(&sql), principal, read_all)
        .bind(req.query)
        .bind(req.limit.max(1) as i64)
        .fetch_all(db.pool())
        .await
        .map_err(|err| match err {
            sqlx::Error::Database(ref d) if d.code().as_deref() == Some("42601") => {
                Error::Invalid(format!("invalid regex: {}", d.message()))
            }
            other => e(other),
        })?;
    Ok(rows.into_iter().map(HitRow::into_hit).collect())
}

/// One hybrid pass for a single query string: BM25 + cosine, RRF-fused.
async fn hybrid_pass(
    db: &Db,
    principal: &Principal,
    req: &SearchRequest<'_>,
    embedder: &dyn Embedder,
    fetch_limit: i64,
    read_all: bool,
) -> vctx_core::Result<Vec<SearchHit>> {
    let kw = keyword(db, principal, req, fetch_limit, read_all).await?;
    let vec = vector(db, principal, req, embedder, fetch_limit, read_all).await?;
    Ok(fuse_rrf(&kw, &vec, req.limit))
}

/// Expander output → usable variants: sanitized, deduped (case-insensitive),
/// capped at [`MAX_VARIANTS`]. Any expander weirdness yields no expansion.
async fn variants_for(expander: &dyn QueryExpander, original: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for raw in expander.expand(original).await {
        if let Some(v) = sanitize_variant(&raw, original) {
            if !out.iter().any(|x| x.eq_ignore_ascii_case(&v)) {
                out.push(v);
            }
        }
        if out.len() >= MAX_VARIANTS {
            break;
        }
    }
    out
}

/// Reciprocal rank fusion: `score(d) = Σ_lists 1/(k + rank)`.
fn fuse_rrf(keyword: &[SearchHit], vector: &[SearchHit], limit: usize) -> Vec<SearchHit> {
    fuse_lists(&[keyword.to_vec(), vector.to_vec()], limit)
}

/// Multi-list RRF: original + expanded-query rankings collapse into one.
fn fuse_lists(lists: &[Vec<SearchHit>], limit: usize) -> Vec<SearchHit> {
    use std::collections::HashMap;

    // Key by (file, heading, prefix of text) — passage ids are not carried
    // in SearchHit, and identical passages from both lists must collapse.
    fn key(h: &SearchHit) -> (Id, String, String) {
        (
            h.file_id,
            h.heading_trail.clone(),
            h.text.chars().take(96).collect(),
        )
    }

    let mut fused: HashMap<(Id, String, String), (SearchHit, f64)> = HashMap::new();
    for list in lists {
        for (rank, hit) in list.iter().enumerate() {
            fused
                .entry(key(hit))
                .or_insert_with(|| (hit.clone(), 0.0))
                .1 += 1.0 / (RRF_K + rank as f64 + 1.0);
        }
    }

    let mut scored: Vec<(SearchHit, f64)> = fused.into_values().collect();
    scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    scored
        .into_iter()
        .take(limit)
        .map(|(mut h, score)| {
            h.score = score;
            h
        })
        .collect()
}

async fn log(
    db: &Db,
    principal: &Principal,
    req: &SearchRequest<'_>,
    hits: &[SearchHit],
    took_ms: i32,
) {
    let res = sqlx::query(
        "INSERT INTO retrieval_log (workspace_id, principal, query, mode, result_count, took_ms) \
         VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(principal.workspace_id)
    .bind(&principal.actor)
    .bind(req.query)
    .bind(match req.mode {
        SearchMode::Hybrid => "hybrid",
        SearchMode::Keyword => "keyword",
        SearchMode::Vector => "vector",
        SearchMode::Regex => "regex",
    })
    .bind(hits.len() as i32)
    .bind(took_ms)
    .execute(db.pool())
    .await;
    if let Err(err) = res {
        // Logging must never fail a search, but silence is not an option.
        tracing::warn!(error = %err, "retrieval log write failed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(file: Id, text: &str) -> SearchHit {
        SearchHit {
            file_id: file,
            path: "a.md".into(),
            heading_trail: String::new(),
            text: text.into(),
            score: 0.0,
        }
    }

    #[test]
    fn rrf_promotes_passages_both_lists_agree_on() {
        let a = Id::now_v7();
        let b = Id::now_v7();
        let c = Id::now_v7();
        // Passage "x" ranks top in both lists; "y"/"z" appear in one each.
        let kw = vec![hit(a, "x"), hit(b, "y")];
        let vec = vec![hit(a, "x"), hit(c, "z")];
        let fused = fuse_rrf(&kw, &vec, 10);
        assert_eq!(fused.len(), 3);
        assert_eq!(fused[0].text, "x");
        // Single-list hits fuse to equal scores; order among them is stable
        // enough not to matter — the agreement must win.
        assert!(fused[0].score > fused[1].score);
    }

    #[test]
    fn rrf_respects_limit() {
        let hits: Vec<SearchHit> = (0..30)
            .map(|i| hit(Id::now_v7(), &format!("t{i}")))
            .collect();
        assert_eq!(fuse_rrf(&hits, &[], 5).len(), 5);
    }
}
