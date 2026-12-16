# vContext HTTP API

Base URL: `http://<host>:<port>` — JSON everywhere, camelCase on the wire.

**Auth.** Every `/v1` route except `POST /v1/admin/init` requires
`Authorization: Bearer vctx_live_...`. Keys map to a principal whose access
is evaluated per node (`none | read | edit | full`; grants widen downward;
no ACL rows = owner). Reads you lack are **hidden** (404); writes you lack
are **forbidden** (403).

**Errors.**

```json
{ "error": { "code": "merge_conflict", "message": "...", "details": { } } }
```

| HTTP | code | meaning |
|---|---|---|
| 401 | `unauthorized` | missing/invalid/revoked key |
| 403 | `forbidden` | authenticated, but the ACL forbids it |
| 404 | `not_found` | absent **or hidden from you** |
| 409 | `conflict` | path collision, protected target, wrong change state |
| 409 | `merge_conflict` | stale write collides; `details.merged` carries diff3 markers, nothing was written |
| 409 | `request_in_progress` | an `Idempotency-Key` is still being executed by the original request |
| 409 | `idempotency_mismatch` | the same `Idempotency-Key` was reused with a different request |
| 400 | `invalid` | malformed request, unknown search target, bad cursor |
| 502 | `sync_failed` | connector transport failure during a manual sync |
| 500 | `storage` / `backend_failure` | server-side failure |

**Pagination.** List endpoints (`GET /v1/tree`, `GET /v1/changes`) are
keyset-paginated, never offset: send `limit` (tree default 100/max 500,
changes default 100/max 500) and follow `nextCursor` until `hasMore` is
false. A short page does **not** mean the end — but because ACL filtering
happens in the database, pages are dense: you always receive up to `limit`
items *you can see*, never a page that only looks empty. Cursors are opaque;
treating them as anything else yields 400 `invalid`.

```json
{ "children": [ … ], "nextCursor": "eyJraW5kIjoi…", "hasMore": true }
```

**Idempotent retries.** Any POST may carry `Idempotency-Key: <8–200 chars>`.
The first request executes and its response is stored for 24h; a retry with
the same key *and identical method+path+body* replays that stored response
verbatim plus `Idempotency-Replayed: true` — nothing executes twice. Same
key with a different body is 409 `idempotency_mismatch`; a key whose request
is still running answers 409 `request_in_progress` so concurrent retries
back off; 5xx responses are not recorded, so genuine retries re-execute.

Core objects: **Node** (`id, workspaceId, kind: file|folder, name, parentId,
protected, path, version, createdAt, updatedAt, lastChangeId`), **Change**
(`id, status: awaitingReviewer|applied|rejected|conflicted, author, note,
reason?, createdAt`), **Edit** (`id, changeId, nodeId?, targetPath, kind:
create|replace|delete, baseVersion?, proposedBody?`), **SearchHit**
(`fileId, path, headingTrail, text, score`), **FileHit**
(`fileId, path, content, score` — full live text, `target: "files"` only).

## Health & bootstrap

| | |
|---|---|
| `GET /healthz` | liveness, no auth |
| `POST /v1/admin/init` | `{workspace, keyName}` → `{workspaceId, keyName, plaintextKey}`. One-shot; closed once any key exists. |

## Tree & files

| | |
|---|---|
| `GET /v1/tree?path=&cursor=&limit=` | children of folder (empty = root), ACL-filtered, paginated (`nextCursor`/`hasMore`) |
| `GET /v1/resolve?path=` | path → Node |
| `GET /v1/nodes/{id}` | Node by stable id |
| `POST /v1/folders` | `{path}` → Node (parents created as needed; needs `edit`) |
| `POST /v1/files` | `{path, content}` → **201** `{change, node}` applied, or **202** `{change, node: null}` parked under protection. Never overwrites. |
| `GET /v1/files/{id}` | `{node, content}` |
| `PUT /v1/files/{id}/content` | `{body, baseVersion?}` → `{outcome: "applied", change, node}` or `{outcome: "pendingReview", change}`. Stale `baseVersion` three-way merges; colliding edits → 409 `merge_conflict`, live untouched. Omit `baseVersion` to force. |
| `PATCH /v1/files/{id}` | exactly one of `{name}` / `{parentId}` (null = root) / `{protected}`. `protected` needs `full`. |
| `DELETE /v1/files/{id}?recursive=` | **204**; refuses protected, and non-empty folders unless `recursive=true` |
| `GET /v1/files/{id}/history` | `{versions: [{version, sha256, createdAt}]}` |

## Changes (review)

| | |
|---|---|
| `POST /v1/changes` | `{note, edits: [{kind, targetPath, nodeId?, baseVersion?, body?}]}` → **202** Change (`awaitingReviewer`). Needs `edit` on every target. |
| `GET /v1/changes?status=&cursor=&limit=` | `{changes, nextCursor, hasMore}`, newest first, paginated |
| `GET /v1/changes/{id}` | `{change, edits}` |
| `POST /v1/changes/{id}/accept` | applies all edits atomically; needs `full` on every target; conflicts flip the change to `conflicted` |
| `POST /v1/changes/{id}/reject` | `{reason}` (recorded); needs `full` |

## Search

`POST /v1/search` — `{mode?: "hybrid"(default)|"keyword"|"vector"|"regex",
query, scope?: folder-path prefix, limit? (≤50), target?:
"passages"(default)|"files"}` →
`{mode, target, query, results: [SearchHit | FileHit]}`.
`target: "files"` returns **distinct files** ranked by their best passage,
each carrying its full live `content` — the "give me the documents" shape
agents prefer over stitching passages together. ACL-filtered inside the SQL;
every query lands in the retrieval log.

## Keys & ACLs

| | |
|---|---|
| `GET /v1/keys` | `{keys: [{id, name, revokedAt, current}]}` |
| `POST /v1/keys` | `{name}` → `{id, name, key, shownOnce}` — plaintext appears exactly once. Needs owner. |
| `GET /v1/acls?keyId=` | `{grants: [{path, level}]}` (`"(workspace)"` = baseline row) |
| `PUT /v1/acls` | `{keyId, path?, level}` — grant on folder subtree; omit `path` to set the workspace baseline. Needs owner. |
| `DELETE /v1/acls` | `{keyId, path?}` → `{removed}`. Baseline removal restores owner default. |

Levels: `none < read < edit < full`. Effective level = max(baseline,
grants on self or ancestors) — deeper grants widen, never narrow.

## Sources (continuous updates)

| | |
|---|---|
| `GET /v1/connectors` | `{connectors: ["fs","git","web"]}` |
| `GET /v1/sources` | `[{id, name, connector, config, targetPath, mode, scheduleSecs, enabled, cursor, lastRunAt, lastStatus}]` |
| `POST /v1/sources` | `{name, connector, config, targetPath, mode?="mirror", scheduleSecs?=300}` — config validated by the connector; needs owner. The source gets its own ACL principal: baseline `none` + `edit` on `targetPath`. |
| `DELETE /v1/sources/{id}` | **204**; revokes the source's grants, keeps imported files |
| `POST /v1/sources/{id}/sync` | run now → `{polled, created, updated, deleted, parked, skipped, errors[]}` |

## Git interchange

Postgres stays the source of truth; each workspace may have a bare git
repo that mirrors applied changes as commits (one per change, `Change-Id`
trailer, author from the change's principal) and admits pushed commits
back as changes through the ordinary pipeline — protection parks them,
stale writes three-way merge, true conflicts park as `conflicted`.

| | |
|---|---|
| `GET /v1/git/status` | `{enabled, repoPath, head, externalHead, pendingChanges, lastCommitAt, lastImportAt, lastStatus, importPrincipal}` — needs owner |
| `POST /v1/git/sync` | enable on first call, then one pass (import pushed commits → commit applied changes → reconcile drift) → `{importedCommits, admitted, parked, committedChanges, reconciled, head, errors[]}` — needs owner |

Notes:

- The importer acts as a per-workspace principal (type `git`, deterministic
  id, baseline `edit`): pushed content writes anything unprotected, and
  protected targets answer as review-parked changes.
- While a git import is parked, the repo keeps the pushed content on that
  path; after review the reconcile/commit passes re-align it with the
  live tree.
- The scheduler runs one pass per enabled workspace every 30 s; the
  endpoint forces an immediate pass.
- Humans: `git clone <repoPath>`, edit, `git push`.

## Skills & context

| | |
|---|---|
| `GET /v1/skills` | `{skills: [{path, name, description}]}` from `/.skills/*.md` frontmatter |
| `GET /v1/skills/{name}` | `{name, content}` |
| `POST /v1/skills` | `{name, content}` → WriteOutcome (protection under `/.skills/` parks it) |
| `GET /v1/context?path=` | `{path, context}` — concatenated `.context.md` files from the root down to the file's folder |

## MCP

`POST /mcp` — Streamable HTTP MCP (bearer key), stateless, JSON answers.
13 tools: `search_context, read_file, write_file, update_file,
propose_change, list_changes, accept_change, reject_change,
list_directory, whoami, list_skills, get_skill, folder_context`.
Stdio-only clients: `vctx bridge` proxies it over stdin/stdout.

## Admin

`POST /v1/admin/reindex` → `{reindexedFiles}` — rebuild passages + vectors
into the embedder's current generation. Needs owner.
