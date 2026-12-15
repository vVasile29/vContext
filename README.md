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
| **Real semantic search** — fastembed (in-process ONNX) provider: e5/BGE-M3/BGE families via `VCTX_EMBEDDER`, multilingual queries work | ✅ |
| Embedding generations — model swap auto-retires the old generation (no mixed vectors ever); `vctx reindex` rebuilds, ledger keeps provenance | ✅ live-verified: e5-small → bge-small swap + reindex |
| Retrieval audit log | ✅ |
| API keys (hashed, one-shot reveal, multi-key) | ✅ |
| **MCP server** — `rmcp` Streamable HTTP at `/mcp` + stdio bridge (`vctx bridge`); 10 tools: search/read/write/update/propose/changes/accept/reject/ls/whoami | ✅ live-verified incl. protected-park and merge-conflict UX over the protocol |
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

## Connect your AI client (MCP)

The server speaks MCP at `/mcp` (Streamable HTTP, API-key bearer auth).
For desktop clients that only spawn stdio servers, use the bridge:

```json
{
  "mcpServers": {
    "vcontext": {
      "command": "vctx",
      "args": ["bridge"],
      "env": {
        "VCTX_SERVER": "http://localhost:8080",
        "VCTX_KEY": "vctx_live_..."
      }
    }
  }
}
```

Agents get the same guarantees as humans: protected folders park their
writes for review, stale edits merge, true conflicts come back as
model-readable diff3 markers with nothing written.

## Embeddings

`VCTX_EMBEDDER` selects the provider — the *only* config surface:

| Value | What | Dims |
|---|---|---|
| `hash` (default) | deterministic hashed BoW, zero deps, lexical-quality — for tests/CI | 256 |
| `bge-m3` | BAAI/bge-m3, multilingual, 8K context | 1024 |
| `e5-small` / `e5-base` | intfloat multilingual-e5 (query/passage prefixes handled) | 384 / 768 |
| `bge-small` | BAAI/bge-small-en-v1.5 | 384 |

Models run **in-process** via `fastembed` (ONNX Runtime), auto-downloaded
from HuggingFace on first boot — no embedding service to operate.

Changing `VCTX_EMBEDDER` is safe by construction: the server detects the
signature mismatch, retires the old generation, activates a fresh one, and
warns until you run `vctx reindex`. Missing search results during the window
are recoverable; mixed vector spaces are corruption — so mixing is made
impossible at the storage layer (every vector row is bound to its
generation; queries never cross generations).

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
