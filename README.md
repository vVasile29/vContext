# vContext

**An open-source context repository for humans and AI agents.**
Versioned, access-controlled Markdown with hybrid retrieval (keyword +
semantic), change review, and first-class API/CLI interfaces — the
context-repository pattern rebuilt in Rust.

> POC status: **all milestones (M0–M11) are live and tested end-to-end** —
> tree, versions, change review, protection, merge-on-stale-write,
> hybrid/keyword/regex search, retrieval audit log, per-key ACLs,
> connectors with background sync, skills & structure files, two-way git
> interchange (clone/edit/push ↔ commits per change), and **people**: OIDC
> users, roles, and IdP-mirrored groups with access controls enforced in the
> core on every request. See `DESIGN.md` for the architecture spec and
> `docs/API.md` for the HTTP contract.

## Why

Companies' institutional knowledge lives in a dozen tools; AI agents need
one authoritative, current, *safe-to-write* place. The commercial world
calls that shape a "context repository"; vContext is the open-source Rust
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
vctx changes show <id>                  # edit ids + per-edit resolution
vctx changes resolve <id> --accept <edit,edit> --reject <edit>

cargo run -p vctx-tui                   # terminal workspace: browse · search · review · people
vctx-tui --check                        # headless: server health + credentials
```

In the TUI's **Review** tab, press Enter to open a change, select an edit, and
press Enter again for its full unified diff. The comparison uses the current
file contents; the header indicates when the proposal was based on an older
version. Use `j`/`k` or Page Up/Page Down to scroll, `h`/`l` to pan long lines,
and Esc to return to the review controls.

The full HTTP contract — every route, payload shape, error code, and ACL
requirement — lives in [`docs/API.md`](docs/API.md).

### Persistent CLI, TUI, and bridge settings

Create `~/.config/vcontext/config.json` (or `vcontext/config.json` under
`$XDG_CONFIG_HOME`) to connect the clients without exporting credentials. The
original single-connection format remains supported:

```json
{
  "server": "https://context.example.com",
  "key_file": "api-key"
}
```

For multiple vaults, use named profiles instead. Each profile has its own
server, API key file, optional workspace, OIDC settings, and saved session:

```json
{
  "default_profile": "tipfela",
  "profiles": {
    "tipfela": {
      "server": "https://context.tipfela.de",
      "key_file": "company-key",
      "oidc": {
        "issuer": "https://login.tipfela.de/realms/prod",
        "client_id": "vcontext"
      }
    },
    "vcontext": {
      "server": "https://context.vasile.digital",
      "key_file": "personal-key",
      "oidc": {
        "issuer": "https://login.vasile.digital/realms/prod",
        "client_id": "vcontext"
      }
    }
  }
}
```

Select a profile explicitly, just like selecting a kubectl context:

```bash
vctx login --profile tipfela
vctx --profile tipfela me
vctx-tui --profile vcontext --check
vctx --profile vcontext bridge
vctx logout --profile vcontext
```

`VCTX_PROFILE` is the environment equivalent of `--profile` for the CLI, TUI,
and stdio bridge. Precedence is explicit flag, then `VCTX_PROFILE`, then
`default_profile`. If profiles are configured without a default, a selection is
required so a command cannot silently use the wrong vault. Profile names may
contain letters, numbers, `.`, `_`, and `-`.

Each named profile stores its personal session and lock at
`sessions/<profile>.json` and `sessions/<profile>.lock`. The legacy
single-connection format continues to use `session.json` and `session.lock`.
When converting an existing setup, move its session to the default profile's
session path rather than copying credentials between vaults.

`key_file` can be absolute or relative to the config directory; store keys
separately and readable only by your user (`chmod 600`). You can also set
`workspace` when credentials need an explicit workspace selection. Flags
override environment variables, which override the file. If you override the
server URL, the profile's saved key, session, and workspace are not used for
the other server; an explicit `--key` still works.

For personal sign-in, the profile's `oidc` block contains your deployment's
issuer and public client ID. The identity provider must enable the OAuth
device grant for that client. Run `vctx login --profile <name>`, open the
printed URL, and sign in using the email invited to the workspace. `vctx me`
shows the linked identity and role. Both clients use and refresh the selected
profile's private session, including the workspace selected at sign-in. Use
`--workspace` to select a different workspace for a command. A personal session
takes priority over `key_file`; an explicit `--key` or `VCTX_KEY` still takes
priority over the session. If a saved session is expired or revoked, run
`vctx login --profile <name>` again or pass an explicit `--key`; the client does
not silently switch identities. `vctx logout --profile <name>` removes only
that profile's local session; configured API key files remain available.

## What works today (POC)

| Capability | Status |
|---|---|
| Tree (files/folders), stable ids, path = view | ✅ |
| Append-only content versions + history | ✅ |
| Changes: propose / accept / reject / **partial resolve** (per-edit `pending|applied|rejected`), protected folders park writes | ✅ |
| Stale writes three-way merged; conflicts → 409 + marked text + `conflicted` change, live never touched | ✅ |
| Hybrid search (FTS + pgvector, RRF fusion), keyword, vector, regex; optional LLM query expansion (opt-in, degrades to literal) | ✅ |
| Markdown-aware chunking (heading trails, fences never split) | ✅ |
| **Real semantic search** — fastembed (in-process ONNX) provider: e5/BGE-M3/BGE families via `VCTX_EMBEDDER`, multilingual queries work | ✅ |
| Embedding generations — model swap auto-retires the old generation (no mixed vectors ever); `vctx reindex` rebuilds, ledger keeps provenance | ✅ live-verified: e5-small → bge-small swap + reindex |
| Retrieval audit log | ✅ |
| API keys (hashed, one-shot reveal, multi-key) | ✅ |
| **ACLs** — per-principal baseline + subtree grants (`none|read|edit|full`); read-or-hide, ACL-filtered list & search in SQL, review/accept/keys need `full` | ✅ live-verified: scoped agent key sees only its subtree, writes refused outside it |
| **Users, groups & roles** — OIDC (Keycloak) login JIT-provisions identities (linked to by-email invites by subject/email), workspace roles `owner\|admin\|member` set the baseline, groups mirrored from the token on every login; grants address `api_key\|user\|group` and widen the same single rule. Leaving an IdP group revokes at next login | ✅ live-verified over HTTP: member read/admin edit/owner full baselines, `member_baseline=none` hides all, group grant widens a subtree then group-resync revokes it, JIT email-link, last-owner guard, forged/`alg:none` tokens rejected — same `Services` seam as keys, no second enforcement path |
| **Connectors** — `Connector` trait + `fs`, `git` and `web` builtin, `source` registry with per-source schedules + background scheduler; imports run as the source's own ACL principal (`none` + `edit` on target), flow through the change pipeline so protection parks them | ✅ live-verified: mtime-cursor fs import, git history-diff with renames/deletes, scheduler picking up a commit unaided, protected-target parking, HTML→markdown crawl with cursor idempotence and clean-crawl-only deletes |
| **Skills & structure files** — `/.skills/*.md` with frontmatter (`vctx skills publish/list/get`), `.context.md` folder instruction chain (`vctx context <path>`), exposed to agents via MCP | ✅ |
| **MCP server** — `rmcp` Streamable HTTP at `/mcp` + stdio bridge (`vctx bridge`); 17 tools: search/read/write/update/propose/changes/get-change/accept/reject/**resolve**/ls/whoami/**members**/**groups**/skills/context | ✅ live-verified incl. protected-park and merge-conflict UX over the protocol, and ACL enforcement identical to REST |
| **Git interchange** — bare repo per workspace: committer (one commit per applied change, principal as author, `Change-Id` trailer, reconcile pass = repo tree always equals live tree) + importer (pushed commits admitted as changes by the `git` principal; renames, three-way merge, conflicted parking; ref CAS vs human pushes) | ✅ live-verified: history backfill on enable, clone→edit→push admitted, protected pushes parked (replace *and* create), divergent edits merged, same-line conflict parked with live intact, force-push history rewrite degraded to safe replay |
| **Agent-grade API contract** — keyset pagination (`cursor`/`hasMore`, ACL-dense because filtering is in SQL), `Idempotency-Key` on every POST (replay-with-stored-response, mismatch/in-flight refusals, 5xx frees the key), `target: "files"` search returning distinct files with full live content | ✅ live-verified: paged 7 files in 3 dense pages, replayed a 201 without a second write, refused same-key-different-body with 409 |
| LLM merge mode for connector sync, remote git URLs | post-POC backlog |
| **Terminal workspace** — `vctx-tui` (ratatui): lazy tree, markdown reader + history, `$EDITOR` roundtrip with optimistic concurrency, search with mode/expand toggles, review queue with per-edit marking → real partial resolve, members/groups | ✅ live-verified over a scripted pty: all ten flows incl. partial resolve landing `partiallyApplied`, 16/16 editor handovers, `--check` |

## How the code is organized

> **What is a crate?** Rust's package unit — a self-contained bundle of
> code with a name and a manifest, like an npm package or a Python
> distribution, except built into the language's tooling. A crate is
> either a *library* other code links against or a *binary* you can run.
> vContext is a **workspace**: one repository holding several crates that
> depend on each other, so they share one lockfile, build together, and
> can never drift versions.

The reason to split at all: every crate is **one reason to change**, and
dependencies only ever point downward. Replacing the embedding model
touches one crate; speaking a second protocol touches one crate; the
domain rules can be tested with no server, no database, no network.

### The map

```
        your terminal              someone's AI client
        ┌──────────┐         ┌──────────────────────────┐
        │ vctx-cli │         │ Claude, Cursor, any MCP… │
        │ vctx-tui │         └───────────┬──────────────┘
        └────┬─────┘                     │
             │ REST (HTTP+JSON)          │ MCP (HTTP, or stdio via `vctx bridge`)
        ┌────▼───────────────────────────▼────┐
        │             vctx-server             │   the assembler + heartbeat
        │   auth · REST · /mcp · scheduler    │
        └──┬────────┬─────────┬─────────┬─────┘
           │        │         │         │
     ┌─────▼───┐ ┌──▼──────┐ ┌▼────────┐ ┌▼─────────┐
     │ vctx-db │ │vctx-mcp │ │ vctx-   │ │ vctx-git │
     │         │ │         │ │connec-  │ │          │
     │         │ │         │ │tors     │ │          │
     └────┬────┘ └─────────┘ └───┬─────┘ └────┬─────┘
          │              ┌─────▼─────┐        │
          │ SQL          │ vctx-embed│        │ git plumbing
          ▼              └─────┬─────┘        ▼
     ┌──────────┐              ▼         ┌──────────────┐
     │PostgreSQL│        ONNX model      │ bare .git    │
     │ pgvector │        (in-process)    │ repo on disk │
     └──────────┘                        └──────────────┘

     every crate above depends on vctx-core — drawn once, everywhere:

     ┌────────────────────────────────────────────────────────┐
     │ vctx-core: shared types (Node, Change, Principal…),    │
     │ the merge algorithm, chunking, and the Embedder +      │
     │ Connector contracts. Pure data + rules, zero I/O.      │
     └────────────────────────────────────────────────────────┘
```

### Each crate as a black box

| Crate | Runnable? | Black-box role | Why it exists on its own |
|---|---|---|---|
| `vctx-core` | no | The **dictionary and rulebook**. Defines what a node, a change, an ACL level *is*; the three-way merge; how documents chunk for indexing; the `Embedder` and `Connector` traits (interfaces everyone else implements or consumes). | If the vocabulary lived anywhere else, every other crate would have to agree with an implementation instead of a definition. Pure functions = the safety-critical rules (merge, protection gating types) are testable in microseconds with no database. |
| `vctx-db` | no | The **vault**. Everything stored: the tree (paths are computed views, renames are one-row updates), append-only content versions, the change pipeline (propose → park → accept/reject/merge), ACL evaluation, keyword + vector search in SQL, and the `Services` object every transport calls. | Postgres can be swapped wholesale without touching a single HTTP or MCP handler — and the *only* place permission checks run is `Services`, so no transport can accidentally skip them. |
| `vctx-embed` | no | The **brain**. Turns text into vectors using real ML models (fastembed/ONNX, downloaded on first use). Implements the `Embedder` trait from core. | Embedding models churn faster than anything else in the stack. Isolating it means a model swap is one env var (`VCTX_EMBEDDER`) plus a reindex — the storage layer enforces the rest via embedding generations. |
| `vctx-mcp` | no | The **agent-facing script**. Defines the MCP tools an AI client sees (search, read, write, propose, accept…) and maps them onto `Services` calls. | MCP is a protocol that evolves on its own schedule; the REST side shouldn't care. Agents and humans must hit the exact same enforcement, so this crate holds *no* logic — translation only. |
| `vctx-connectors` | no | The **importers**. Pluggable readers of external systems — `fs` (a directory), `git` (a repo's history diff) and `web` (an HTML→markdown crawler) — behind the `Connector` trait, each with a cursor for incremental runs. | Adding “Notion”, “Confluence”, “Slack export” means one new struct implementing `poll()`. The sync engine, ACLs and change pipeline never change: connector output is just “items to upsert/delete”. |
| `vctx-git` | no | The **archive and the human front door**. Maintains a bare git repo per workspace: applied database changes become commits (one per change, author + `Change-Id` trailer); commits humans push are admitted back as changes through the ordinary review pipeline. | Git is a whole subsystem (plumbing commands, tree building, rename detection, ref compare-and-swap). Keeping it behind a `sync()` call means the storage layer never shells out and humans can clone/push without ever seeing the database. |
| `vctx-server` | **yes** (`vcontext`) | The **assembler**. Builds the object graph (DB pool, embedder, engines), serves REST, mounts MCP at `/mcp`, and runs the scheduler heartbeat that fires due syncs and git passes. | This is the composition root: the one crate allowed to know every other crate's name. Deployments that want only some parts still get clean seams. |
| `vctx-cli` | **yes** (`vctx`) | The **human hands**. `init`, `ls/cat/put`, `search`, `changes`, `key grant`, `source`, `git sync`, plus `bridge` (lets stdio-only AI clients talk to the server). | It deliberately speaks *only* the public REST API — no privileged back door. Whatever the CLI can do, any integration can do; if the CLI can do it, the API is honest. |
| `vctx-tui` | **yes** (`vctx-tui`) | The **human eyes**. A ratatui terminal workspace over the same public REST API: browse/search/review/people screens, `$EDITOR` roundtrip, `--check` for headless verification. | A UI must earn its own crate by holding no authority: state transitions (`on_key`/`apply`) are pure and unit-tested, I/O lives only in the event loop, and every permission decision stays the server's — exactly the CLI's honesty rule, rendered full-screen. |

### Following one write through the crates

`vctx put guides/deploy.md --from draft.md` into a **protected** folder:

1. **vctx-cli** reads the file, sends `POST /v1/files` with the bearer key.
2. **vctx-server** authenticates the key into a `Principal` (a
   `vctx-core` type) and routes to a handler that calls `Services`.
3. **vctx-db** `Services` checks the ACL, sees the target folder is
   protected, and records a `change` with one edit — status
   `awaitingReviewer`. Nothing is written to the tree.
4. A reviewer runs `vctx changes accept <id>`; **vctx-db** applies the
   edit (consulting **vctx-core**'s three-way merge if the base went
   stale), appends a content version, and re-chunks the file — asking
   **vctx-embed** for fresh vectors before storing them.
5. The **vctx-server** scheduler tick asks **vctx-git** to pass over the
   workspace; the applied change becomes a commit in the bare repo, so
   `git clone && git log` now shows the same event with the same author.

And the reverse: a human `git push` to that bare repo → next pass,
**vctx-git** admits each commit as a change from its per-workspace `git`
principal (baseline `edit`) — so pushed content into a protected folder
parks for review exactly like an agent's write would.

### The two rules that keep it honest

- **One seam, one implementation.** There is exactly one `Services`
  (permission checks), one `Embedder` consumption point (generations),
  one place changes are applied. Flexibility comes from the trait
  boundaries, not from parallel code paths.
- **Every writer is equal.** Keys, sources, the git importer, and the
  CLI all travel the same change pipeline with the same ACL and
  protection semantics — there is no admin path around the rules
  (owner-level *gates*, like enabling git, are still explicit checks
  in `Services`).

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

To use a named profile instead of inline credentials, set
`"args": ["--profile", "vcontext", "bridge"]` or set `VCTX_PROFILE=vcontext`.
The bridge uses the same profile-specific session and key selection as the CLI.

Agents get the same guarantees as humans: protected folders park their
writes for review, stale edits merge, true conflicts come back as
model-readable diff3 markers with nothing written.

## Access control

Access is decided in **one place** — the `Services` seam that every request
(REST, MCP, CLI, connector, git) passes through — so the rules hold on every
request, every time. There is no transport-local check to forget.

A principal is an **API key**, a **user**, or a **group**. Its level
(`none | read | edit | full`) is the **max** of:

- a workspace **baseline**, and
- any **grant** on the node or one of its ancestors (for the principal *or
  any group it belongs to*).

**Baselines differ by kind, on purpose:**

- A key or connector with no baseline row gets `full` — the creating key is
  the owner, and every pre-ACL deployment keeps working.
- A **user never gets that default**. Their baseline comes from their
  workspace **role**: `owner` ⇒ `full`; `admin` ⇒ the workspace's
  `admin_baseline` (default `edit`); `member` ⇒ `member_baseline`
  (default `read`). No membership row ⇒ no access at all.

Rules that fall out of this single design:

- Grants **widen** downward; they never narrow an inherited wider access
  (delegate a folder, and everything below it opens the same or more). A
  group grant widens for every member; leaving the group removes it.
- Reads below `read` **hide** the target (404, not 403 — no existence leak);
  writes that lack `edit` answer 403 with the level you have.
- Listing and search apply the filter **inside the SQL** (readable-subtree
  CTE), so restricted principals cannot surface hidden passages even by
  ranking.
- Review is governance: accepting/rejecting changes, toggling protection,
  managing keys/members, changing workspace settings, and reindexing need
  `full`.

### People: users, roles & groups

Identity comes from **OIDC** — a Keycloak (or any IdP) token. The server
verifies it locally against the IdP's JWKS (signature, `iss`, expiry,
optional `aud`); the token proves *who*, a `workspace_user` row decides
*whether*. Setup for `login.vasile.digital` is documented in
[`docs/keycloak.md`](docs/keycloak.md).

- An owner **invites by email** (`vctx members add --email …`); the person's
  first login links the IdP subject to that row — one identity, not a
  duplicate.
- **Groups** are IdP-managed and mirrored from the token on every login.
  Grant access to a group once; membership changes at the IdP take effect
  the next time a request authenticates — no vContext-side roster to prune.
- Roles are the coarse switch (`vctx members role <user> admin`); grants are
  the fine one. The workspace owner key always retains governance.

```bash
vctx me                                        # who this token is: role + groups
vctx members list                              # the roster (owner)
vctx members add --email dana@corp.test --role member
vctx members role <user> admin
vctx groups                                    # mirrored groups + membership
vctx workspace show                            # role baselines
vctx workspace set --admin edit --member read
vctx key grant <keyId> --level none            # a scoped agent key
```

Grants address any principal — keys by default, and users/groups via the
typed `principalType` (`PUT /v1/acls {principalType:"group", …}`).

Revocation is immediate — removing a member (or a group grant, or the person
leaving an IdP group) bites at their next authenticated request; the
stateless design means no cached session outlives it.

## Connectors & continuous updates

A source imports markdown from an external system into a target folder on a
schedule. Imports are ordinary changes: authored by the source, reviewed
under protection, versioned, searchable.

```bash
vctx source add docs-import --connector fs \
  --config '{"root":"/srv/docs"}' --target imports/docs --schedule 300
vctx source add repo-docs --connector git \
  --config '{"repo":"/srv/my-repo"}' --target imports/repo
vctx source add docs-site --connector web \
  --config '{"root":"https://docs.example.com/","include":["/guides"]}' --target imports/site
vctx source sync docs-import      # run now (or let the scheduler run it)
vctx source list                  # last run status per source
```

- **`fs`** — a directory tree; cursor is the highest seen mtime. Removed
  local files deliberately *not* mirrored as deletions: removing repository
  content is an explicit act.
- **`git`** — a local repository; cursor is the synced HEAD. Between shas
  the real `git diff --name-status` drives precise upsert/rename/delete
  items.
- **`web`** — a breadth-first crawl from `root` that stays same-origin
  (plus optional `allowedHosts`), converts HTML pages to markdown, follows
  `<a href>` links within `maxDepth` (default 2) / `maxPages` (default 100,
  cap 1000) filtered by `include`/`exclude` path prefixes, and maps URLs to
  `.md` node paths (`/docs/setup/` → `docs/setup/index.md`). Optional
  `contentSelector` (CSS) imports just the main column of a busy page.
  Cursor fingerprints each page's rendered markdown, so unchanged sites
  re-crawl as no-ops. Deletions are reported **only after a clean,
  untruncated crawl** — a fetch error or a page cap never removes content.
  Private/loopback IP literals are refused unless `"allowPrivate": true`;
  cross-origin redirects are not followed.

A source runs as its own ACL principal, created with `none` workspace
baseline + `edit` on its target folder — least privilege by construction,
enforced by the same ACL rules as API keys. Importing into a protected
folder parks every imported file for review.

## Git interchange

Every workspace can carry a bare git repo that mirrors it both ways —
the human interchange and audit archive beside the database:

```bash
vctx git sync                      # first run enables git for the workspace
vctx git status                    # repo path, agreed head, pending changes
git clone <repoPath> && cd <repoPath> && $EDITOR notes.md && git push
vctx git sync                      # or just wait for the 30 s scheduler pass
```

- **Out:** every applied change becomes exactly one commit — author from
  the principal that made it (`api:…`, `source:…`, key name), message from
  the change note, plus a `Change-Id:` trailer tying commit ↔ change row.
- **In:** pushed commits are admitted as changes through the *ordinary*
  pipeline as the workspace's `git` principal (baseline `edit`): renames
  keep node ids, protected targets park for review, concurrent edits
  three-way merge, and true conflicts park as `conflicted` with the live
  tree untouched.
- **Postgres stays the source of truth:** a reconcile pass guarantees the
  tree at head equals the live tree; parked imports keep their pushed
  content in the repo until a reviewer decides. Ref moves are
  compare-and-swap, so a push racing our commit is re-imported, never
  clobbered.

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
cargo test --workspace                    # unit + integration (needs docker)
cargo test --workspace --exclude vctx-tests   # unit tests only, no docker
docker run -d --name vctx-pg -p 5433:5432 \
  -e POSTGRES_USER=vctx -e POSTGRES_PASSWORD=vctx \
  -e POSTGRES_DB=vcontext pgvector/pgvector:pg17
VCTX_DB_URL=postgres://vctx:vctx@localhost:5433/vcontext cargo run -p vctx-server
```

Integration tests (`crates/vctx-tests`) are the encoded live-verification
matrices: one shared pgvector container, one fresh database per test,
real `git` clones of the workspace repo. They drive the `Services` seam
every transport funnels through, so green here means REST, MCP and CLI
all hold the same guarantees.

## License

Open question before the first public push: **MIT vs AGPL** (see
`DESIGN.md` §12). The manifests currently say `MIT OR Apache-2.0` — treat as
placeholder.
