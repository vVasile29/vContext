# vContext

**An open-source context repository for humans and AI agents.**
Versioned, access-controlled Markdown with hybrid retrieval (keyword +
semantic), change review, and first-class API/CLI interfaces — the
context-repository pattern rebuilt in Rust.

> POC status: **all milestones (M0–M6) are live and tested end-to-end** —
> tree, versions, change review, protection, merge-on-stale-write,
> hybrid/keyword/regex search, retrieval audit log, per-key ACLs,
> connectors with background sync, skills & structure files. See
> `DESIGN.md` for the architecture spec and `docs/API.md` for the
> HTTP contract.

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

The full HTTP contract — every route, payload shape, error code, and ACL
requirement — lives in [`docs/API.md`](docs/API.md).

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
| **ACLs** — per-key baseline + subtree grants (`none|read|edit|full`); read-or-hide, ACL-filtered list & search in SQL, review/accept/keys need `full` | ✅ live-verified: scoped agent key sees only its subtree, writes refused outside it |
| **Connectors** — `Connector` trait + `fs` and `git` builtin, `source` registry with per-source schedules + background scheduler; imports run as the source's own ACL principal (`none` + `edit` on target), flow through the change pipeline so protection parks them | ✅ live-verified: mtime-cursor fs import, git history-diff with renames/deletes, scheduler picking up a commit unaided, protected-target parking |
| **Skills & structure files** — `/.skills/*.md` with frontmatter (`vctx skills publish/list/get`), `.context.md` folder instruction chain (`vctx context <path>`), exposed to agents via MCP | ✅ |
| **MCP server** — `rmcp` Streamable HTTP at `/mcp` + stdio bridge (`vctx bridge`); 13 tools: search/read/write/update/propose/changes/accept/reject/ls/whoami/skills/context | ✅ live-verified incl. protected-park and merge-conflict UX over the protocol, and ACL enforcement identical to REST |
| LLM merge mode for connector sync, remote git URLs, website crawler | post-POC backlog |

## Architecture (one paragraph)

Seven crates: `vctx-core` (pure domain: ids, changes, chunking, merge, the
`Embedder` + `Connector` traits), `vctx-db` (Postgres: tree via recursive
CTEs, append-only versions, change pipeline, ACLs, FTS + pgvector index,
RRF), `vctx-embed` (fastembed ONNX runner behind the trait), `vctx-mcp`
(MCP tools), `vctx-connectors` (builtin `fs` + `git`), `vctx-server` (axum
REST + mounted MCP + sync scheduler), `vctx-cli`. Every mutating write
is a **change** with atomic edits; protection intercepts into review;
stale bases merge. Every vector belongs to an **embedding generation**
(`provider/model/dims`); search only ever queries the active one, so
replacing the embedding model is a config value and a reindex — never a
schema fight.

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

## Access control

Every API key is a principal. Its access is one number everywhere in the
tree, computed as the **max** of:

- a workspace **baseline** row (`none | read | edit | full`), and
- any **grant** on the node or one of its ancestors.

Rules that fall out of this design:

- No ACL rows at all ⇒ `full` — the creating key is the owner, and every
  pre-ACL deployment keeps working.
- Grants **widen** downward; they never narrow an inherited wider access
  (delegate a folder, and everything below it opens the same or more).
- Reads below `read` **hide** the target (404, not 403 — no existence leak);
  writes that lack `edit` answer 403 with the level you have.
- Listing and search apply the filter **inside the SQL** (readable-subtree
  CTE), so restricted keys cannot surface hidden passages even by ranking.
- Review is governance: accepting/rejecting changes, toggling protection,
  creating keys, and reindexing need `full`.

```bash
vctx key list                                  # ids address grants
vctx key grant <keyId> --level none            # workspace baseline
vctx key grant <keyId> --path guides --level read
vctx key grant <keyId> --path guides --level edit
vctx key access <keyId>                        # everything that key can see
vctx key revoke <keyId> --path guides
```

Revocation is immediate — the stateless MCP design means no cached session
outlives a revoke.

## Connectors & continuous updates

A source imports markdown from an external system into a target folder on a
schedule. Imports are ordinary changes: authored by the source, reviewed
under protection, versioned, searchable.

```bash
vctx source add docs-import --connector fs \
  --config '{"root":"/srv/docs"}' --target imports/docs --schedule 300
vctx source add repo-docs --connector git \
  --config '{"repo":"/srv/my-repo"}' --target imports/repo
vctx source sync docs-import      # run now (or let the scheduler run it)
vctx source list                  # last run status per source
```

- **`fs`** — a directory tree; cursor is the highest seen mtime. Removed
  local files deliberately *not* mirrored as deletions: removing repository
  content is an explicit act.
- **`git`** — a local repository; cursor is the synced HEAD. Between shas
  the real `git diff --name-status` drives precise upsert/rename/delete
  items.

A source runs as its own ACL principal, created with `none` workspace
baseline + `edit` on its target folder — least privilege by construction,
enforced by the same ACL rules as API keys. Importing into a protected
folder parks every imported file for review.

## Skills & structure files

```bash
vctx skills publish deploy-checklist --from checklist.md  # → /.skills/*.md
vctx skills list && vctx skills get deploy-checklist
printf 'Guides must link runbooks.' | vctx put guides/.context.md --from -
vctx context guides/deploy.md                             # instruction chain
```

A skill is a markdown file under `/.skills/` with `name` + `description`
frontmatter; MCP exposes `list_skills` / `get_skill` so agents self-serve.
A `.context.md` in any folder carries instructions for everything below
it — `vctx context <path>` (or the MCP `folder_context` tool) returns the
root-to-folder chain. Publishing respects protection like any write.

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
