# Hosting plan — goals, decisions, and what's still open

## Goals

1. **Two vaults, fully isolated**
   - `vault.vasile.digital` — private, personal context.
   - `context.tipfela.de` — the company's context.
   - Separate containers, databases, keys. One vault's key cannot even
     address the other's database.
2. **Self-hosted, no platform lock-in.** Git hosting, container registry,
   and CI run on our own infrastructure (Gitea covers all three). GitHub
   may keep a mirror, nothing depends on it.
3. **Code changes flow automatically.** Merge to `master` → Actions builds
   the image → registry → the vaults update. Private vault rides `:latest`;
   company vault pins to a reviewed sha and is promoted deliberately.
4. **Near-real-time visibility.** Writing through the TUI, the CLI, REST or
   an agent (MCP) is live on the same request — the domain *is* the vault,
   there is no static copy. File-folder sources sync on a schedule
   (`--schedule 15` for near-live).
5. **Identity already solved.** The existing Keycloak
   (`login.vasile.digital`, realm `vcontext`) fronts humans; first login
   provisions a person per vault; realm groups drive group grants. Agents
   get scoped API keys.
6. **Backups from day one**, with a tested restore (Postgres is the source
   of truth).

## Decided

- The application itself is done in shape: one server binary, Postgres
  source of truth, ACL enforcement only in the service layer, every surface
  (REST / CLI / TUI / MCP) speaks the public API.
- The deploy kit lives in this repo and is **verified end-to-end** with a
  locally built image: init → propose change → accept → hybrid search.
  (`Dockerfile`, `docker-compose.prod.yml`, `deploy/`,
  `.gitea/workflows/release.yml`, runbook in `docs/DEPLOY.md`.)
- A person joining = two things: a Keycloak user, and (for their agents)
  one API key per vault.

## Open — where it runs (deliberately undecided)

Any always-on machine that can serve HTTPS works; the vaults don't care
what proxies them. Three viable shapes, decision parked:

| Option | What it means | Cost |
|---|---|---|
| **NPM + docker compose** | The kit as-is; one network-name tweak; NPM proxy hosts per domain. Needs `proxy_buffering off` + long read timeout on the `/mcp` route, and a raised `client_max_body_size` if Gitea sits behind it. | smallest change |
| **k3s** | Rewrite the compose stacks as namespaces + Deployments/StatefulSet + Ingress; Traefik fronts them; Gitea via Helm; GitOps (e.g. Flux) replaces Watchtower. | more YAML to maintain, nicest updates |
| **Small VPS** | The plain path written up in `docs/DEPLOY.md` (fresh box, Caddy edge). | ~€8/mo, clean slate |

Shared requirements either way: reachable on 443, ~2 GB RAM per vault
(+1.5 GB if Gitea self-hosts here), and nightly dumps to a *different
machine than the database*.

## Remaining steps (in order, once the host is picked)

1. Point the A records (`vault`, `context`, `git`) at the chosen host.
2. Deploy Gitea, push this repo to it, register an Actions runner,
   set registry pull credentials.
3. Bring up both vaults; run `admin/init` on each; store the owner keys.
4. Enroll the teammate: Keycloak user → first OIDC login per vault.
5. Nightly backups + one real restore drill.
6. Flip the company vault from `:latest` to a pinned sha.
