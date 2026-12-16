# vContext — Architecture Specification

An open-source, self-hosted **context repository** for humans and AI agents:
a versioned, access-controlled store of Markdown files with hybrid (keyword +
semantic) retrieval, change review, continuous source sync, and first-class
MCP / REST / CLI interfaces.

Feature parity target: the reference product.ai (see `the-vendor-docs.example/`), rebuilt
in Rust, open source.

---

## 1. Product shape

- **Self-hosted multi-tenant server.** A workspace is the tenant unit (the reference product
  calls it a workspace; we keep the term). One deployment hosts many
  workspaces, many members, many API keys.
- **Markdown is the content format.** Every file is UTF-8 Markdown.
  Metadata (frontmatter, protection flags, ACLs) is server-side, not baked
  into the files, so files stay portable.
- **Git is the canonical archive.** Each workspace has a real git repository
  holding the accepted state of every file, one commit per accepted change.
  Humans can clone it read-only; agents use MCP/REST.
- **Postgres is the write path.** All live state, indexes, ACLs, queues, and
  logs are in Postgres (with `pgvector` and `pg_search`). Git is written by a
  single committer per workspace.

### Non-goals for v1

- Web UI (CLI + MCP only; the API is complete, a UI can come later).
- Proprietary-style "agent autonomously rewrites context" quality — we ship
  pluggable prompts against user-configured models instead.
- Connectors beyond: filesystem, git repo, website crawler. The connector
  trait is the deliverable; specific SaaS connectors are community-backlog.

---

## 2. Tech stack

| Layer | Choice | Notes |
|---|---|---|
| Language | Rust (edition 2024) | single static binary |
| Async runtime | `tokio` | |
| HTTP | `axum` + `tower` + `tower-http` | REST + MCP-over-HTTP + SSE |
| DB | PostgreSQL 16+ | single database |
| DB access | `sqlx` | compile-time checked queries, migrations |
| Vectors | `pgvector` | HNSW index; `VectorStore` trait so Qdrant stays possible |
| Keyword search | ParadeDB `pg_search` (BM25) | fallback: Postgres FTS + `tantivy` sidecar behind the same trait |
| Regex | `regex` crate | RE2 semantics: linear time, no ReDoS |
| Git | `git2` (libgit2) | one committer task per workspace |
| Diff / merge | `similar`, `diffy` | three-way merge for change reviews |
| MCP | `rmcp` | stdio (local bridge) + streamable HTTP (server) |
| Auth | `argon2`, JWT (`jsonwebtoken`), hashed API keys | |
| LLM calls | `reqwest` behind an `LlmProvider` trait | OpenAI-compatible + Ollama first |
| Embeddings | `Embedder` trait: **`fastembed` in-process** + hash (CI default); `VCTX_EMBEDDER` selects | providers recorded per index with dims — model switch = retire generation + reindex, never mixed vectors |
| Scheduling | `tokio-cron-scheduler` + Postgres-backed job queue | sync jobs, reindex, git drain |
| Tracing | `tracing` + `tracing-subscriber` | retrieval log is a domain table, not just telemetry |
| API docs | `utoipa` → OpenAPI JSON | |
| CLI | `clap` | |
| Ops | Docker Compose: `vcontext` + `paradedb/postgres` + `ollama` | |

---

## 3. Crate layout (Cargo workspace)

```
vcontext/
├── crates/
│   ├── vctx-core/          # domain: ids, tree, files, changes, reviews, ACL rules
│   ├── vctx-db/            # sqlx repositories, migrations, queries
│   ├── vctx-index/         # chunking, BM25 + vector + regex search, fusion
│   ├── vctx-git/           # per-workspace git committer + importer
│   ├── vctx-auth/          # users, roles, API keys, JWT, ACL evaluation
│   ├── vctx-connectors/    # Connector trait + builtin connectors
│   ├── vctx-agent/         # LLM plumbing: query expansion, sync-merge prompts
│   ├── vctx-api/           # axum router: REST endpoints (library crate)
│   ├── vctx-mcp/           # rmcp server: MCP tools (library crate)
│   └── vctx-server/          # bin: the server binary (wires everything)
├── crates/vctx-cli/          # bin: CLI, talks to server over REST
├── migrations/               # sqlx migrations
├── docs/
└── docker-compose.yml
```

Dependency direction: `core` ← everything; `api`/`mcp` are thin adapters over
services defined in `core`; nothing imports `api`.

---

## 4. Domain model

### 4.1 Identifiers

- Every file/folder has a **stable `id` (UUIDv7)** that never changes across
  rename or move. Paths are resolved views, not identities — mirrors the reference product:
  clients may cache ids forever; paths may move under them.
- `WorkspaceId`, `UserId`, `ApiKeyId`, `GroupId`, `ChangeId`, `EditId`.

### 4.2 Core tables

```
workspace(id, name, created_at, settings jsonb)
member(id, workspace_id, user_id, role)                -- owner|admin|member
group(id, workspace_id, name);  group_member(group_id, user_id)

node(id, workspace_id, kind file|folder, name,
     parent_id NULL, protected bool, created_at, updated_at,
     deleted_at NULL)                                    -- the tree; path = walk parents
file_content(node_id, version int, body text, sha256)     -- full text per version

change(id, workspace_id, author(principal), status,
       base_note, created_at, decided_at, reason)
  status: proposed → awaiting_reviewer | applied | rejected | conflicted
edit(id, change_id, node_id NULL for new files, target_path,
    base_version, proposed_body, kind create|replace|delete)

acl(id, workspace_id, scope workspace|node, node_id NULL,
    principal_type user|group|api_key|everyone, principal_id,
    level none|read|edit|full)

api_key(id, workspace_id, name, key_hash, mode inherit|manual,
        owner_user_id, expires_at, revoked_at)

retrieval_log(id, workspace_id, principal, query, mode,
              results jsonb, took_ms, created_at)
job(id, kind sync|reindex|git_commit, workspace_id, run_at, status, payload)
source(id, workspace_id, connector, config jsonb, target_node_id,
       schedule, enabled)
skill(id, workspace_id, name, node_id, version, published)
```

### 4.3 Versions and changes

- A **write** never mutates in place: it creates a `change` with one or more
  `edit`s (the reference product parity: one change can touch many files atomically).
- Unprotected + author has edit rights → change is applied immediately
  (auto-review), still recorded.
- **Protected** files/folders (flag inherited from parent folders) → change
  stops in `awaiting_reviewer`.
- Apply = optimistic concurrency: each edit carries `base_version`; on apply,
  if the live version moved, attempt **three-way merge** (`diffy`); clean
  merge applies, conflict moves the change to `conflicted` for explicit
  resolution. `resolve` accepts exactly the chosen subset of edits
  atomically — same contract as the reference product's Resolve API.
- Version history per file = `file_content` rows + git history (both expose
  diffs).

### 4.4 Access control (the reference product's exact semantics)

Levels: `none < read < edit < full`.

Evaluation for principal P on node N:
1. workspace baseline from P's role (owner: full everywhere; admin: full on
   sources, configurable default on content; member: workspace default grant)
2. every ancestor folder's ACL for P / P's groups / everyone
3. N's own ACL
→ **highest level wins. Access can widen deeper in the tree, never narrow.**

- API keys: `mode=inherit` mirrors owner's grants dynamically; `mode=manual`
  holds direct grants, capped at read/edit unless inheriting.
- Existence does not leak: unreadable nodes return not-found, and list
  endpoints filter invisibles **after** paging (cursor pagination is over the
  raw tree; `hasMore` is authoritative, a short page ≠ end — the reference product parity).
- Connectors write as their own principal; their output lands in normal ACL
  scope (documented footgun: restricted source may write to readable folder).

---

## 5. Storage: Postgres ⇄ Git

**Write path (hot):** API/MCP → `change` applied → `node`/`file_content` +
index rows updated in one Postgres transaction → enqueue `git_commit` job.

**Git committer (per workspace, single task):**
- Workspace repo lives at `$DATA/workspaces/<id>.git` (bare) + a working tree.
- Drains applied changes in order → one commit per change, message references
  `Change-Id`, author from principal. File path = resolved node path.
- This is the only writer of the repo ⇒ no lock contention, no push conflicts.

**Import path (human commits via `git push` / clone-edit-pull):**
- A `git_import` job diffs new commits; each external commit is admitted as a
  `change` from a `git:<committer>` principal and flows through the same
  review/protection/merge pipeline. Protection rules therefore also guard
  against direct pushes.
- Rename detection (`git2` similarity) maps external paths back to stable
  node ids.

**Read path:** always Postgres (fast, ACL-filtered). Git is the audit archive
and human interchange, not the serving store.

---

## 6. Retrieval

### 6.1 Indexing pipeline

1. On content apply: file → chunker.
2. **Chunking is Markdown-aware:** split at heading boundaries (h1–h6),
   target ~200–800 tokens, never split a code block or table; each passage
   carries `heading_trail` (e.g. `Deploy → Kubernetes → Rollbacks`) as search
   context.
3. Each passage row: `passage(id, node_id, ord, text, heading_trail,
   tokens, embedding vector(dims))`.
4. Embedder runs async via `reindex` jobs (write stays fast; search briefly
   lags by sub-second — acceptable; embedder failure degrades to
   keyword-only, flagged in health).

### 6.2 Search modes (mirrors the reference product API)

- `hybrid`: BM25 (`pg_search`) + cosine over `pgvector`, fused with **RRF**
  (reciprocal rank fusion, k=60). **Query expansion** (M13): one small
  LLM call rewrites the query into 2–4 variants whose rankings are fused
  with the original's (off for regex, on by default for hybrid when an LLM
  is configured, per-request `expand:false` toggle). Augmentation-only by
  construction: the original query always contributes, variants carry the
  same ACL principal, and every LLM failure mode degrades to literal
  search. *(per-key toggle remains open)*
- `keyword`: BM25 only.
- `vector`: embeddings only.
- `regex`: RE2 pattern over passage text, no expansion, no relevance rank.
- Every mode returns either **passages** (matched snippets) or **distinct
  files with full live text** — mode parameter, same shape as the reference product.
- ACL filter is applied inside the SQL (vector + BM25 queries carry the
  readable-node predicate), never post-hoc in Rust.
- Every search/read writes a `retrieval_log` row (principal, query, result
  ids, latency).

### 6.3 Pluggable embeddings (hot-swappable, decided late)

The concrete model is a deployment/config choice, not a compile-time
commitment — but the replaceability machinery is built into the schema from
day one:

```sql
embedding_generation(id, workspace_id, provider, model, dims,
                     query_instruction, normalize bool,
                     status building|active|retired, created_at)
passage_embedding(generation_id, passage_id, embedding vector(dims),
                  PRIMARY KEY (generation_id, passage_id))
```

- Vectors from different models must never share an index space, so every
  vector belongs to a **generation**; search only hits the `active`
  generation.
- **Implemented refinement:** `passage_embedding.embedding` is a width-free
  pgvector `vector` column, so any model (any dims) writes to the same
  table; swap = retire active → activate matching generation → reindex.
  HNSW indexes are added per deployment once model + corpus width are
  known (POC runs exact-scan). A production upgrade path builds the new
  generation to completion *before* flipping (two-phase); the ledger already
  supports it.
- **Model swap protocol:** create generation → background `reindex` job
  re-embeds all passages → atomic flip of `active` → old generation
  `retired`, dropped after a grace period. No downtime, no mixed-vectors
  window, failure mid-way leaves the old generation serving.
- Trait distinguishes document vs query embedding (instruction-aware models
  like Qwen3-Embedding and e5-prefix models prefix queries only):

```rust
trait Embedder: Send + Sync {
    fn embed_documents(&self, texts: &[String]) -> impl Future<Output = Result<Vec<DenseVec>>>;
    fn embed_query(&self, text: &str) -> impl Future<Output = Result<DenseVec>>;
    fn info(&self) -> EmbedderInfo; // provider, model, dims, normalize
}
```

- Default runner: `fastembed` in-process; default model BGE-M3. Both are
  overridable in `vcontext.toml` per deployment, and per-workspace overrides
  are allowed (each workspace has its own active generation).

### 6.4 Scaling escape hatch

`VectorStore` and `KeywordIndex` traits in `vctx-index`; implementations
`PgVector` / `PgSearch` now, `Qdrant` / `Tantivy` later without touching
domain code.

---

## 7. Interfaces

### 7.1 REST API (axum, `/v1`)

Mirrors the reference product's public API contract (cursor pagination, idempotency keys on
POST, single-selector update rule — exactly one of `name`/`parentId`/
`protected`, else reject):

```
POST   /v1/files                      create (not upsert; conflict on existing)
GET    /v1/files?path=|parent_id=     list (cursor)
GET    /v1/files/{id}                 metadata + full text
PATCH  /v1/files/{id}                 rename | move | protect (exactly one)
DELETE /v1/files/{id}                 refused if protected
PUT    /v1/files/{id}/content         replace; requires baseChangeId; merge or 409
POST   /v1/folders[...]               analogous folder endpoints
GET    /v1/changes?status=            list; POST /v1/changes {edits:[...]} propose
GET    /v1/changes/{id}  /edits
POST   /v1/changes/{id}/accept|reject|resolve
POST   /v1/search        {mode, query|pattern, scope, expand}
GET    /v1/retrieval-logs
GET    /v1/skills  /v1/sources  /v1/acls ...
```

Auth: `Authorization: Bearer <jwt>` for users, `x-api-key` for keys.

### 7.2 MCP server (rmcp)

Mounted at `/mcp` (streamable HTTP) on the same server. Tools:

```
search_context(query, mode, scope?, limit)     # the RAG entrypoint
read_file(path_or_id)                          # full markdown
list_directory(path)                           # tree view
write_file(path, content, base_change_id?)     # becomes a change
propose_change(edits, note)                    # explicit proposal
list_changes(status?)   accept_change(id)   reject_change(id, reason)
search_regex(pattern, scope?)
whoami()                                       # key's effective scope
```

Agent ergonomics: all reads return plain markdown (no JSON-in-JSON); ids and
paths both accepted; permission errors state *which scope* is missing.
A `vctx bridge` CLI command runs MCP-over-stdio proxying to the server with a
local key — this is how Claude Desktop/Cursor users connect.

### 7.3 CLI (clap)

```
vctx login / keys create|rotate|revoke
vctx ls / cat / find <path>
vctx search "query" [--mode hybrid|keyword|vector|regex]
vctx put file.md --file local.md            vctx propose --from-dir ./edits
vctx changes [list|show|accept|reject|resolve]
vctx history <path>                         # git-backed
vctx sources add notion|git|website|fs ...  vctx sync [--now]
vctx skills publish|install
vctx serve            # run the server      vctx bridge  # stdio MCP proxy
```

---

## 8. Continuous updates & connectors

```rust
trait Connector: Send + Sync {
    fn id(&'static str) -> "...";
    async fn validate(&Config) -> Result<Capabilities>;
    /// Items changed since `cursor` (opaque per-connector token).
    async fn poll(&Config, cursor: &Cursor) -> Result<(Vec<Item>, Cursor)>;
}
struct Item { external_id, title, body_markdown, modified_at, action upsert|delete }
```

Sync run: `poll` → for each item, resolve target node → build a proposed
change → **merge step**: an LLM pass (via `LlmProvider`) folds the new source
content into the existing markdown file when the file is human+agent curated
("work every relevant change into your context" — the reference product's continuous
updates), or straight replace for `mirror` mode. Result flows through the
normal change pipeline, so protection/review/ACLs apply unchanged.

Builtin v1 connectors: `fs` (watched directory), `git` (repo docs),
`website` (crawler → markdown). Notion/Slack/Linear/etc. are separate crates
in the same workspace, community-owned (`vctx-conn-*`).

---

## 9. Conversational agent, Slack, skills

- **Skills** (the reference product Skills distribution): a skill = markdown file with
  frontmatter (`name`, `description`, trigger hints) under `/.skills/` in the
  repo; `publish` snapshots a version; MCP exposes `list_skills` +
  `get_skill` so agents can self-serve instructions. Near-free to build.
- **Structure files**: a `.context.md` file per folder whose content is
  injected as instructions for anything writing into that folder (merge
  prompts, agent guidance). One lookup rule, same as the reference product's folder
  structure files.
- **Conversational agent / Slack tag**: deferred; they're just consumers of
  MCP + `LlmProvider`. Architecture guarantees nothing blocks them.

---

## 10. Security posture

- API keys stored as SHA-256 hashes; shown once at creation; rotation keeps
  old key valid for a grace window; revoke is instant.
- Rate limiting per principal (tower-http); body size caps; regex input
  compiled with size/length limits (the `regex` crate can't backtracking-
  explode, but we cap pattern complexity anyway).
- SSRF guard on the website connector (private ranges blocked by default).
- Retrieval logs + git history = auditability; admin-only export.
- Multi-tenant isolation: every query carries `workspace_id` (enforced by
  sqlx query convention + a review-checked lint rule, later row-level
  security if desired).

---

## 11. Build order (milestones) — status

**Done (POC + M14): M0 ✅ M1 ✅ M2 ✅ M3 ✅ M4 ✅ M5 ✅ M6 ✅ M7 ✅ M8 ✅ M9 ✅
M10 ✅ M11 ✅ M12 ✅ M13 ✅ M14 ✅** — REST + CLI + MCP server (17 tools) +
stdio bridge + TUI workspace +
per-key
ACLs + connectors (`fs`, `git`, `web`) with scheduler + skills + structure
files + OIDC users/roles/groups + docs/CI. Live-verified matrix in README.
Post-POC backlog (spec'd, not built):
connector LLM-merge mode, remote git URLs,
conversational agent/Slack (§9).

1. **M0 skeleton** — workspace, server boots, migrations, `node` CRUD + tree,
   JWT auth, `ls/cat/put` via REST+CLI. *(walking skeleton)*
2. **M1 versions & changes** — change/edit tables, apply pipeline,
   optimistic-concurrency merge, protection, review CLI, git committer.
3. **M2 retrieval** — chunker, pgvector + pg_search, hybrid/keyword/regex
   search, retrieval logs. → *now it's RAG.*
4. **M3 MCP** — rmcp server + stdio bridge; ACL-filtered search/read/write.
5. **M4 ACL & keys** — full inheritance rules, manual keys, groups.
6. **M5 connectors** — trait, scheduler, fs/git/website, merge prompts;
   skills + structure files.
7. **M6 polish** — OpenAPI export, Docker Compose, docs site, seed demo.

**M6 done (POC scope):** Docker Compose ✅, API contract as `docs/API.md` ✅
(a maintained reference instead of generated OpenAPI — generating would mean
annotating every handler with `utoipa`, deferred), CI with fmt+clippy `-D
warnings` ✅, `.env.example` ✅. Docs site and seed demo remain community
nice-to-haves; README + DESIGN + API.md carry the POC.

Each milestone ends with integration tests against a Postgres (testcontainers)
and a `docker compose` smoke run.

8. **M7 git interchange** — bare repo per workspace; committer (one commit
   per applied change, `Change-Id` trailer, principal as author, reconcile
   pass guaranteeing tree-at-head == live tree) + importer (pushed commits
   admitted as changes through the ordinary pipeline as a per-workspace
   `git` principal with baseline `edit`; rename-aware, three-way merge for
   stale bases, true conflicts park as `conflicted`; ref moves are
   compare-and-swap against human pushes). REST `GET /v1/git/status`,
   `POST /v1/git/sync` + `vctx git status|sync` + scheduler pass.
   *(done — live-verified matrix in README)*
9. **M8 integration harness** — the manual live-verification matrices made
   reproducible: a `vctx-tests` crate with a shared pgvector container and
   one fresh database per test (empty schema, real migrations), driving the
   `Services` seam so a green suite covers REST, MCP and CLI at once, plus
   the git suites against a *real* clone of the workspace bare repo and the
   connector suites against real filesystem sources. Split `vctx-server`
   into a lib (`sync` engine, reusable/testable) + bin so tests can drive
   the engine without the HTTP stack.
   *(done — 41 tests, `-D warnings` clean; the harness immediately caught a
   real bug: `update-index --force-remove` needs a work-tree in a bare repo,
   which a reconciled deletion exercised for the first time)*
10. **M9 web connector** — breadth-first same-origin crawl converting HTML
    to markdown (`htmd`), links extracted with `scraper` and joined with
    the `url` crate (dot-segment normalization is traversal protection for
    free); cursor fingerprints rendered markdown per page so unchanged
    sites re-crawl as no-ops; deletions reported only after a clean,
    untruncated crawl; SSRF posture: private IP literals refused without
    `"allowPrivate"`, cross-origin redirects refused.
    *(done — integration-tested against a live local axum server: import,
    cursor idempotence, update, clean-crawl delete, failure-suppressed
    delete; 48 tests total)*
11. **M10 agent-grade API polish** — closing the contract gap surfaced by
    a page-by-page read of the reference product's API docs: keyset pagination over the
    tree and the change ledger (opaque base64 cursors; ACL filtering lives
    in the SQL so pages are dense for every reader), `Idempotency-Key` on
    all POSTs (middleware inside the auth layer; stored-response replay,
    fingerprint mismatch and in-flight refusals, 5xx releases the key,
    24h expiry), and `target: "files"` search — distinct files ranked by
    best passage with full live content.
    *(done — 56 tests: cursor codec unit tests, integration suite for
    dense-ACL paging, ledger walk, idempotency store, files-target; live
    curl matrix replayed end to end)*
12. **M11 users, groups & roles (OIDC)** — people become first-class
    principals without adding a second enforcement path. `user` (global,
    keyed by the IdP `subject`, JIT-provisioned and linked to a by-email
    invite) + `workspace_user` (role `owner|admin|member`) + workspace-scoped
    `"group"` mirrored from the token's groups on every login. A user's
    baseline comes from their role (`owner`⇒full, `admin`⇒`admin_baseline`,
    `member`⇒`member_baseline`), never the key's "absent⇒full" default;
    effective level is `max(role, own grants, group grants)` computed in the
    **same** SQL the keys use. `auth.rs` gained one `resolve()` shared by REST
    and MCP: keys are a lookup, JWTs go through JWKS validation (RS256, `iss`,
    expiry, optional `aud`, kid-triggered refresh) + membership resolution —
    the token proves *who*, a membership row decides *whether*. REST
    `/v1/me|/members|/groups|/workspace`, typed grant targets
    (`principalType|principalId`), CLI `me|members|groups|workspace`,
    `X-Workspace` for multi-workspace users.
    *(done — OIDC unit tests (merge groups+realm roles, reject
    wrong-issuer/expired/`alg:none`) + 7-case users_groups integration suite
    (membership required, JIT email-link, role baselines, `none` hides all,
    user+group grants widen, group-resync revokes, last-owner guard,
    multi-workspace refusal); full HTTP live matrix with minted RS256 tokens
    over a test JWKS, REST and CLI; `docs/keycloak.md`)*
13. **M12 partial change resolution** — review at edit granularity without a
    second enforcement or apply path. `edit.resolution` (
    `pending|applied|rejected`, migration 0007) + change status
    `partiallyApplied`; `resolve_change` reuses `gate_stored_edits(Full)` and
    `apply_edit` verbatim, so a partial accept is exactly as safe as a full
    one: accepted edits merge three-way, any conflict rolls the **whole**
    resolve back (change → `conflicted`, no edit settled, live untouched),
    and every pending edit must be decided exactly once — settled edits are
    immutable, recovery after a conflict is a new resolve over what is still
    pending. `accept`/`reject` settle resolutions too, so state stays
    coherent across all three decisions. REST `POST /v1/changes/{id}/resolve`,
    CLI `changes resolve --accept/--reject` (prefix-expanded edit ids),
    `changes show` prints ids + resolutions; MCP parity with `get_change`
    (reviewable edit list) + `resolve_change`, plus governance parity —
    `whoami` now shows kind/role/groups and `list_members`/`list_groups`
    expose the rosters (17 tools), all driven directly in tests.
    *(done — 6-case integration suite: mixed outcome, all-accept/all-reject
    collapse to `applied`/`rejected`, plain accept/reject settle resolutions,
    decision-validation matrix, conflict rollback + conflicted-recovery
    resolve, `full` gate; live REST round-trip on a fresh DB)*
14. **M13 LLM query expansion** — recall for hybrid search without making
    the LLM load-bearing. `QueryExpander` trait in core (`NoExpander`
    default: offline + deterministic); `vctx-agent` crate adds
    `LlmExpander` for any OpenAI-compatible chat endpoint, hard-degrading
    on every failure mode (unreachable, timeout, bad JSON, prose) to no
    variants. The search layer always runs the **original** query and
    RRF-fuses variant rankings on top — expansion can only augment, never
    hide what the literal query found; variants are sanitized (echo/blank/
    oversize dropped, case-insensitively deduped, capped at 3) and carry
    the same ACL principal inside the same SQL filters, so a hostile or
    misprompted expander cannot leak. Hybrid-only; keyword/vector/regex
    stay reproducible and never call the expander. Env opt-in
    (`VCTX_LLM_URL|KEY|MODEL`, timeout), per-request `expand:false`
    (REST+MCP+CLI `--no-expand`); per-key toggle remains open.
    *(done — core sanitize units, agent parse/degradation units incl. a
    dead-endpoint test, 4-case integration suite: rank-shaping with a
    scripted expander, off-paths byte-identical to literal, garbage
    sanitized to no-op, ACL containment under an aggressive variant; live:
    server with LLM pointed at a dead endpoint answers hybrid searches
    unexpanded in milliseconds)*
15. **M14 terminal workspace** — see the whole repository work without a
    browser: `vctx-tui`, a ratatui TUI over the **public REST API only**
    (same honesty rule as the CLI: no privileged back door, no second
    enforcement path — every gate is the server's). Four screens on one
    surface: Browse (lazy tree, markdown reader, history, `$EDITOR`
    roundtrip → PUT with optimistic concurrency, `N` new-file → POST),
    Search (mode cycle, `expand` default/on/off, Enter opens the hit),
    Review (status filters, per-edit SPACE marking feeding a real partial
    `resolve`, accept/reject), People (members + groups). Architecture:
    `App::on_key -> Option<Cmd>` + `App::apply(AppEvent)` are pure and
    unit-tested; only `main` talks I/O; the editor suspend handover is
    pause-flag guarded and repaints via same-size resize (never a DSR
    cursor query — those race the handover). `--check` verifies server +
    credentials headlessly.
    *(done — 5 unit tests on tree flatten/markdown/resolve-plan; scripted
    pty suite drives all ten flows live incl. the partial resolve landing
    as `partiallyApplied` server-side, 16/16 editor roundtrips under
    stress, clean quit with terminal restored; `--check` verified)*

Post-POC decision record: an internal tool ("Amber") was evaluated as a
replacement for git here and rejected — it is a value-granular *store*
(axes, freezing, per-cell merges) with no clone/push interchange protocol,
which is precisely what §5 needs; vContext's store is Postgres and git
plays the "adapter, not replacement" role. Freeze/release snapshot
semantics are a good future candidate from that design.

---

## 12. Open questions

- Embedding providers ~~TODO~~ **done**: `fastembed` in-process (BGE-M3,
  multilingual-e5, bge families) as second `Embedder` implementor; model
  swap auto-retires the old generation and demands a reindex — verified
  live (e5-small → bge-small, ledger shows retired/active).
- `pg_search` requires ParadeDB's Postgres image — acceptable for Compose,
  but document plain-Postgres fallback (FTS) for people who refuse images.
- License: MIT vs AGPL (the reference product parity features + open source; AGPL
  protects against SaaS re-wrap; MIT maximizes adoption). Decide before first
  commit.
