# vContext HTTP API

Base URL: `http://<host>:<port>` — JSON everywhere, camelCase on the wire.

**Auth.** Every `/v1` route except `POST /v1/admin/init` requires
`Authorization: Bearer <token>`, where the token is either an API key
(`vctx_live_...`) or an OIDC access token (a JWT, verified against the
configured IdP's JWKS). Either maps to a principal whose access is evaluated
per node (`none | read | edit | full`; grants widen downward; a key with no
ACL rows = owner, a user's baseline from their workspace **role**). Reads you
lack are **hidden** (404); writes you lack are **forbidden** (403). A user who
belongs to several workspaces selects one with the `X-Workspace: <uuid>`
header; without it a multi-workspace login is refused (403) rather than
guessed.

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
(`id, status: awaitingReviewer|applied|rejected|conflicted|partiallyApplied,
author, note, reason?, createdAt`), **Edit** (`id, changeId, nodeId?,
targetPath, kind: create|replace|delete, baseVersion?, proposedBody?,
resolution: pending|applied|rejected`), **SearchHit**
(`fileId, path, headingTrail, text, score`), **FileHit**
(`fileId, path, content, score` — full live text, `target: "files"` only).

## Health & bootstrap

| | |
|---|---|
| `GET /healthz` | liveness, no auth |
| `POST /v1/admin/init` | `{workspace, keyName}` → `{workspaceId, keyName, plaintextKey}`. One-shot; closed once any key exists. |

Managed deployments can set `VCTX_BOOTSTRAP_ENABLED=false` after private
bootstrap to disable the endpoint. Keep bootstrap off public ingress.
`PUT /v1/groups` is an owner-only administrative endpoint: send
`{"name":"/parent/group"}` to register an exact IdP path without assigning
members or granting access.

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

Tree listings (including MCP `list_directory`) show navigation-only ancestors
of readable nodes. These folders let a reader reach a granted subtree without
granting access to sibling folders or files. Direct reads, search, and writes
still require their normal grants.

## Changes (review)

| | |
|---|---|
| `POST /v1/changes` | `{note, edits: [{kind, targetPath, nodeId?, baseVersion?, body?}]}` → **202** Change (`awaitingReviewer`). Needs `edit` on every target. |
| `GET /v1/changes?status=&cursor=&limit=` | `{changes, nextCursor, hasMore}`, newest first, paginated |
| `GET /v1/changes/{id}` | `{change, edits}` |
| `POST /v1/changes/{id}/accept` | applies all edits atomically; needs `full` on every target; conflicts flip the change to `conflicted` |
| `POST /v1/changes/{id}/reject` | `{reason}` (recorded); needs `full` |
| `POST /v1/changes/{id}/resolve` | `{accept: [editId], reject: [editId], reason?}` — partial review. Every **pending** edit must be decided exactly once; needs `full` on every target (same gate as accept). Accepted edits run the same apply/merge path: a conflict rolls the whole resolve back and flips the change to `conflicted` with no edit settled. Final status: all-accept → `applied`, all-reject → `rejected`, mix → `partiallyApplied`. Edits carry `resolution` on `GET /v1/changes/{id}` |

## Search

`POST /v1/search` — `{mode?: "hybrid"(default)|"keyword"|"vector"|"regex",
query, scope?: folder-path prefix, limit? (≤50), target?:
"passages"(default)|"files", expand?: bool}`, →
`{mode, target, query, results: [SearchHit | FileHit]}`.
`target: "files"` returns **distinct files** ranked by their best passage,
each carrying its full live `content` — the "give me the documents" shape
agents prefer over stitching passages together. `expand` is **hybrid-only**:
when an LLM is configured (`VCTX_LLM_*`) the query is rewritten into 2–4
variants whose rankings are RRF-fused with the original's — augmentation
only, never replacement; `false` forces the literal query, and the flag is
ignored by keyword/vector/regex. ACL-filtered inside the SQL (variants
carry the same principal); every query lands in the retrieval log.

## Keys & ACLs

| | |
|---|---|
| `GET /v1/keys` | `{keys: [{id, name, revokedAt, current}]}` |
| `POST /v1/keys` | `{name}` → `{id, name, key, shownOnce}` — plaintext appears exactly once. Needs owner. |
| `GET /v1/acls?keyId=` | `{grants: [{path, level}]}` (`"(workspace)"` = baseline row). Also accepts `?principalType=user&principalId=` or `?principalType=group&principalId=`. |
| `PUT /v1/acls` | `{keyId, path?, level}` — `keyId` is the api-key shorthand; to address a person or group send `{principalType: "user"\|"group", principalId, path?, level}`. Grant on a folder subtree; omit `path` to set the workspace baseline. Needs owner. |
| `DELETE /v1/acls` | `{keyId, path?}` (or `principalType`/`principalId`) → `{removed}`. Baseline removal restores the principal's default (owner for keys; role for users). |

Levels: `none < read < edit < full`. Effective level = max(baseline,
grants on self or ancestors, **grants on any group you belong to**) — deeper
grants widen, never narrow. Only `api_key`, `user`, `group` are grantable;
connector/git principals are managed through their source.

## People: members, groups & workspace

Governance endpoints (owner role unless noted). A user token authenticates
against the same ACL engine as a key — see [Auth](#vcontext-http-api).

| | |
|---|---|
| `GET /v1/me` | `{id, kind: "api_key"\|"user", actor, workspaceId, role, groups}` — who this token is (any authenticated principal; `role` is null for keys) |
| `GET /v1/members` | `{members: [{userId, subject, email, display, role, createdAt}]}` — owners first. Needs owner. |
| `POST /v1/members` | `{subject?, email?, display?, role}` → `{userId, role}`. Pre-provisions by email (invite before first login) and/or IdP subject; re-posting updates the role. Needs owner. |
| `PATCH /v1/members/{id}` | `{role}` — change role; refuses to demote the last owner user (409). Needs owner. |
| `DELETE /v1/members/{id}` | `{removed}` — revokes membership **and** the user's direct grants; refuses to remove the last owner user. Needs owner. |
| `GET /v1/groups` | `{groups: [{id, name, members: [userId]}]}` — groups mirrored from IdP tokens. Needs owner. |
| `GET /v1/workspace` | `{id, adminBaseline, memberBaseline}` — role baselines. Needs owner. |
| `PUT /v1/workspace` | `{adminBaseline, memberBaseline}` → echoes them. Needs owner. |

On OIDC login the user's identity is JIT-provisioned and linked to any
by-email invite (by subject, then email), and group membership is **replaced**
from the token's groups (plus realm roles) — so removing someone from an IdP
group drops the access those group grants gave, at their next authenticated
request. See `docs/keycloak.md` to wire an IdP.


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
18 tools: `search_context, read_file, write_file, update_file, rename_file,
propose_change, list_changes, get_change, accept_change, reject_change,
resolve_change, list_directory, whoami, list_members, list_groups,
list_skills, get_skill, folder_context`.
Stdio-only clients: `vctx bridge` proxies it over stdin/stdout.

## Admin

`POST /v1/admin/reindex` → `{reindexedFiles}` — rebuild passages + vectors
into the embedder's current generation. Needs owner.
