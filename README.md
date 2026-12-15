# vContext

**An open-source context repository for humans and AI agents.**
Versioned, access-controlled Markdown with hybrid retrieval (keyword +
semantic), change review, and first-class API/CLI interfaces — the
context-repository pattern rebuilt in Rust.

> POC status: M0–M3 walking skeleton is **live and tested end-to-end**
> (tree, versions, change review, protection, merge-on-stale-write,
> hybrid/keyword/regex search, retrieval audit log). See `DESIGN.md` for the
> full architecture spec and milestone plan.

## Why

Companies' institutional knowledge lives in a dozen tools; AI agents need
one authoritative, current, *safe-to-write* place. The reference product commercialized
that shape ("context repository"); vContext is the open-source Rust
implementation: self-hosted, Postgres-backed, Markdown-native, with one
review/protection/audit path for human, agent, and connector writes.

## Quickstart

```bash
docker compose up -d                      # Postgres 17 + pgvector
cargo run -p vctx-server                  # server on :8080
cargo run -p vctx-cli -- init             # one-shot: prints your API key once
export VCTX_KEY=vctx_live_...

vctx mkdir guides
vctx put guides/deploy.md --from deploy.md
vctx search "how to undo a release" --mode hybrid
vctx protect guides                       # changes now require review
vctx changes list
vctx changes accept <id>
```

## What works today (POC)

| Capability | Status |
|---|---|
| Tree (files/folders), stable ids, path = view | ✅ |
| Append-only content versions + history | ✅ |
| Changes: propose / accept / reject, protected folders park writes | ✅ |
| Stale writes three-way merged; conflicts → 409 + marked text + `conflicted` change, live never touched | ✅ |
| Hybrid search (FTS + pgvector, RRF fusion), keyword, vector, regex | ✅ |
| Markdown-aware chunking (heading trails, fences never split) | ✅ |
| Embedding generations — model swap = reindex + pointer flip, vectors never mix | ✅ (schema + lifecycle; POC ships a deterministic hash embedder) |
| Retrieval audit log | ✅ |
| API keys (hashed, one-shot reveal, multi-key) | ✅ |
| MCP interface | 🔜 next — the REST surface is complete; MCP is a thin adapter |
| Workspace ACL inheritance, connectors, git committer | DESIGN.md §4–5, later milestones |

## Architecture (one paragraph)

Four crates: `vctx-core` (pure domain: ids, changes, chunking, merge, the
`Embedder` trait), `vctx-db` (Postgres: tree via recursive CTEs, append-only
versions, change pipeline, FTS + pgvector index, RRF), `vctx-server` (axum
REST), `vctx-cli`. Every mutating write is a **change** with atomic edits;
protection intercepts into review; stale bases merge. Every vector belongs
to an **embedding generation** (`provider/model/dims`); search only ever
queries the active one, so replacing the embedding model is a config value
and a reindex — never a schema fight.

## Development

```bash
cargo test --workspace                    # unit tests, no DB needed
docker run -d --name vctx-pg -p 5433:5432 \
  -e POSTGRES_USER=vctx -e POSTGRES_PASSWORD=vctx \
  -e POSTGRES_DB=vcontext pgvector/pgvector:pg17
VCTX_DB_URL=postgres://vctx:vctx@localhost:5433/vcontext cargo run -p vctx-server
```

## License

Open question before the first public push: **MIT vs AGPL** (see
`DESIGN.md` §12). The manifests currently say `MIT OR Apache-2.0` — treat as
placeholder.
