//! Index pipeline: file → chunks → passages → embeddings, plus the
//! embedding-generation lifecycle (see DESIGN.md §6.3).
//!
//! Vectors never mix: everything written here targets the workspace's
//! *active* generation, and the active generation always matches the
//! configured embedder's `provider/model/dims` (created on first use).
//!
//! These functions run on `&mut PgConnection` (inside an open write
//! transaction) so passage and content updates commit atomically together.

use sqlx::PgConnection;
use sqlx::Row;
use vctx_core::chunk::chunk_markdown;
use vctx_core::embed::{check_dims, to_pgvector_literal, Embedder};
use vctx_core::{Error, Id};

use crate::err::e;

/// Return the generation id matching the *current embedder's signature*,
/// creating it if needed.
///
/// Swap semantics (POC-grade of the DESIGN §6.3 protocol): if the active
/// generation was produced by a different provider/model/width, it is
/// retired and the new one activated **before any write** — mixed vector
/// spaces are impossible. The index is then stale (missing old files) until
/// `vctx reindex` sweeps the corpus into the new generation: missing
/// results are recoverable, mixed vectors are corruption. A production
/// upgrade builds the new generation fully *before* flipping; the schema
/// already supports both.
pub async fn active_generation(
    conn: &mut PgConnection,
    ws: Id,
    embedder: &dyn Embedder,
) -> vctx_core::Result<Id> {
    let info = embedder.info();
    let existing: Option<(Id, String, String, i32)> = sqlx::query(
        "SELECT id, provider, model, dims FROM embedding_generation WHERE workspace_id = $1 AND status = 'active'",
    )
    .bind(ws)
    .fetch_optional(&mut *conn)
    .await
    .map_err(e)?
    .map(|r| {
        (
            r.try_get::<Id, _>("id").unwrap_or_default(),
            r.try_get::<String, _>("provider").unwrap_or_default(),
            r.try_get::<String, _>("model").unwrap_or_default(),
            r.try_get::<i32, _>("dims").unwrap_or(0),
        )
    });

    if let Some((id, provider, model, dims)) = existing {
        if provider == info.provider && model == info.model && dims as usize == info.dims {
            return Ok(id);
        }
        // Embedder changed: retire old, activate new, scream about reindex.
        let fresh = create_generation(&mut *conn, ws, &info).await?;
        activate_generation(&mut *conn, ws, fresh).await?;
        tracing::warn!(
            old = %format!("{provider}/{model}/{dims}"),
            new = %format!("{}/{}/{}", info.provider, info.model, info.dims),
            "embedder changed: generation swapped — run `vctx reindex` to rebuild search"
        );
        return Ok(fresh);
    }

    let fresh = create_generation(&mut *conn, ws, &info).await?;
    activate_generation(&mut *conn, ws, fresh).await?;
    Ok(fresh)
}

/// Create a generation in `building` state. Activation retires whatever was
/// active — the one-active partial-unique index guarantees exactly one.
async fn create_generation(
    conn: &mut PgConnection,
    ws: Id,
    info: &vctx_core::embed::EmbedderInfo,
) -> vctx_core::Result<Id> {
    let id = vctx_core::new_id();
    sqlx::query(
        "INSERT INTO embedding_generation (id, workspace_id, provider, model, dims, status) \
         VALUES ($1, $2, $3, $4, $5, 'building')",
    )
    .bind(id)
    .bind(ws)
    .bind(&info.provider)
    .bind(&info.model)
    .bind(info.dims as i32)
    .execute(&mut *conn)
    .await
    .map_err(e)?;
    tracing::info!(generation = %id, provider = info.provider, model = info.model, dims = info.dims, "created embedding generation");
    Ok(id)
}

/// Make `id` the workspace's active generation; retire the previous one.
async fn activate_generation(conn: &mut PgConnection, ws: Id, id: Id) -> vctx_core::Result<()> {
    sqlx::query("UPDATE embedding_generation SET status = 'retired' WHERE workspace_id = $1 AND status = 'active'")
        .bind(ws)
        .execute(&mut *conn)
        .await
        .map_err(e)?;
    sqlx::query("UPDATE embedding_generation SET status = 'active' WHERE id = $2")
        .bind(ws)
        .bind(id)
        .execute(&mut *conn)
        .await
        .map_err(e)?;
    Ok(())
}

/// Rebuild the index for one file from its current body. Cheap enough to
/// run inside the write transaction with the POC embedder; a slow remote
/// embedder moves this behind the job queue without touching callers.
pub async fn sync_file(
    conn: &mut PgConnection,
    ws: Id,
    node_id: Id,
    body: &str,
    embedder: &dyn Embedder,
) -> vctx_core::Result<()> {
    let gen = active_generation(&mut *conn, ws, embedder).await?;
    remove_passages(&mut *conn, node_id).await?;

    let chunks = chunk_markdown(body);
    if chunks.is_empty() {
        return Ok(());
    }

    let mut passage_ids: Vec<i64> = Vec::with_capacity(chunks.len());
    for (ord, chunk) in chunks.iter().enumerate() {
        let row = sqlx::query(
            "INSERT INTO passage (node_id, ord, text, heading_trail) VALUES ($1, $2, $3, $4) RETURNING id",
        )
        .bind(node_id)
        .bind(ord as i32)
        .bind(&chunk.text)
        .bind(&chunk.heading_trail)
        .fetch_one(&mut *conn)
        .await
        .map_err(e)?;
        passage_ids.push(row.try_get::<i64, _>("id").map_err(e)?);
    }

    let vectors = embedder.embed_documents(&chunks.iter().map(|c| c.text.clone()).collect::<Vec<_>>())?;
    if vectors.len() != passage_ids.len() {
        return Err(Error::Backend("embedder returned wrong count".into()));
    }
    let dims = embedder.info().dims;

    for (pid, vec) in passage_ids.iter().zip(vectors) {
        check_dims(&vec, dims)?;
        sqlx::query(
            "INSERT INTO passage_embedding (generation_id, passage_id, embedding) VALUES ($1, $2, $3::vector)",
        )
        .bind(gen)
        .bind(pid)
        .bind(to_pgvector_literal(&vec))
        .execute(&mut *conn)
        .await
        .map_err(e)?;
    }
    Ok(())
}

/// Drop a deleted file's passages (and, via FK cascade, its vectors).
pub async fn remove_passages(
    conn: &mut PgConnection,
    node_id: Id,
) -> vctx_core::Result<()> {
    sqlx::query("DELETE FROM passage WHERE node_id = $1")
        .bind(node_id)
        .execute(&mut *conn)
        .await
        .map_err(e)?;
    Ok(())
}

/// Full re-index of every live file (used after importing content or
/// swapping embedders into the same-dims generation).
pub async fn reindex_workspace(
    conn: &mut PgConnection,
    ws: Id,
    embedder: &dyn Embedder,
) -> vctx_core::Result<u64> {
    let gen = active_generation(&mut *conn, ws, embedder).await?;
    // Deleting passages cascades the old vectors away via FK.
    sqlx::query("DELETE FROM passage WHERE node_id IN (SELECT id FROM node WHERE workspace_id = $1)")
        .bind(ws)
        .execute(&mut *conn)
        .await
        .map_err(e)?;
    tracing::info!(generation = %gen, "cleared workspace index");

    let files: Vec<(Id, String)> = sqlx::query_as(
        "SELECT n.id, fc.body FROM node n \
         JOIN file_content fc ON fc.node_id = n.id AND fc.version = n.head_version \
         WHERE n.workspace_id = $1 AND n.kind = 'file' AND n.deleted_at IS NULL",
    )
    .bind(ws)
    .fetch_all(&mut *conn)
    .await
    .map_err(e)?;

    let mut count = 0u64;
    for (node_id, body) in &files {
        sync_file(&mut *conn, ws, *node_id, body, embedder).await?;
        count += 1;
    }
    Ok(count)
}
