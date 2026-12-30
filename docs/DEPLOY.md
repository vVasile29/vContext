# Self-hosting vContext (two vaults)

> The hosting target is an open decision — see [PLAN.md](PLAN.md). This
> runbook describes the plain-VPS shape; the NPM/k3s shapes reuse the same
> kit with a different front door.


One VPS runs **everything**: your git host, container registry, CI, TLS, and
**two isolated vaults** — each with its own Postgres, its own keys, its own
domain. No GitHub, no third-party registry: `git push` to your own Gitea
and both vaults update.

```
                         ┌── Caddy (TLS: automatic) ──────────────┐
 internet ───────────────┤ vault.vasile.digital  → vctx-private   ├── pg (private)
   vault.vasile.digital  │ context.tipfela.de    → vctx-tipfela   ├── pg (company)
   git.tipfela.de        │ git.tipfela.de        → gitea          ├── pg (gitea)
                         └── Watchtower (auto-pull) ──▲───────────┘
                                                      │
        git push → Gitea Actions → Gitea registry (:latest + :<sha>)
```

Isolation is physical, not policy: separate containers, separate databases,
separate secrets. A private-vault key cannot even address the company DB.

## 1. Buy & point

* VPS: any 2 vCPU / 4 GB box (Hetzner CPX21-class). Debian/Ubuntu.
* A records → the box: `vault.vasile.digital`, `context.tipfela.de`,
  `git.tipfela.de` (or wherever you want git to live — adjust `Caddyfile`
  and `GITEA_URL` together).

## 2. Server setup

```bash
curl -fsSL https://get.docker.com | sh
git clone <this repo> && cd vContext/deploy
cp .env.edge.example   .env          && chmod 600 .env           # edge + gitea secrets
cp .env.private.example .env.private && chmod 600 .env.private   # set DB password + VCTX_IMAGE
cp .env.tipfela.example .env.tipfela && chmod 600 .env.tipfela

docker compose -f edge.yml  up -d      # TLS proxy + auto-updater
docker compose -f gitea.yml up -d      # git + registry + runner (runner idles, see below)
```

Open `https://git.tipfela.de`:

1. Create the **admin account** at first boot (registration is disabled —
   this is the only chance).
2. Create repo `vcontext` (empty), push: `git remote add gitea
   git.tipfela.de/<you>/vcontext.git && git push gitea master`.
3. **Register the runner**: Admin area → Actions → Runners → *New runner
   registration token* → put it in `.env` as `GITEA_RUNNER_TOKEN` →
   `docker compose -f gitea.yml up -d runner`.
4. **Registry creds for pulls**: Settings → Applications → *Generate Token*
   (or use the repo's Actions token) → `REGISTRY_USER`/`REGISTRY_TOKEN` in
   `.env` → `docker compose -f edge.yml up -d watchtower`.
5. Check `REGISTRY:` in `.gitea/workflows/release.yml` matches the host.

Then the two vaults:

```bash
docker compose -f ../docker-compose.prod.yml --env-file .env.private up -d
docker compose -f ../docker-compose.prod.yml --env-file .env.tipfela up -d
```

The first model load downloads BGE-small (~130 MB) into each vault volume;
allow a couple of minutes before `/healthz` turns green (`start_period`
in the healthcheck covers it).

## 3. Bootstrap each vault (one-time, while it has no keys)

```bash
curl -s -X POST https://vault.vasile.digital/v1/admin/init \
  -H 'content-type: application/json' -d '{"workspace":"personal","keyName":"owner"}'
```

It prints the owner key **once** — store it in your password manager.
Repeat for `context.tipfela.de` with `"workspace":"tipfela"`. Then:

* **Humans**: point Keycloak (`login.vasile.digital/realms/vcontext`) at
  them. A person's first OIDC login JIT-provisions their identity *in that
  vault only*; `vctx` accepts their token directly. Realm groups ride into
  the vault and drive group grants — add a `tipfela-team` group for the
  company vault and nobody outside it sees anything.
* **Agents**: `vctx key add laptop-cursor` → bearer key for each person's
  MCP clients (see the sandbox `opencode.json` pattern).

## 4. Updates

* `git push gitea master` → `.gitea/workflows/release.yml` builds the image
  and pushes `:latest` + `:<sha>` to the Gitea registry
  (`git.tipfela.de/<owner>/vcontext`). The workflow is plain
  `docker build && docker push` with the auto-injected Actions token —
  nothing reaches out to GitHub.
* **Private vault** tracks `:latest`: Watchtower rolls it within 5 minutes.
* **Company vault** should pin: set `VCTX_TAG=<sha>` in `.env.tipfela` and
  `docker compose ... up -d` when you choose to promote. (Both files ship
  on `latest`; switch the company one the first chance you get.)
* Migrations run automatically at container start, forward-only — so the
  rule is: backup before merging anything with migrations in it, and
  restore drills make that real (§6).
* The `.github/workflows/` remain as long as the GitHub copy exists; they
  are convenience, not load-bearing.

## 5. What "real-time" honestly means

| You changed… | It appears on the domain… |
|---|---|
| via TUI / CLI / REST / `$EDITOR` | instantly — reads hit Postgres; indexing happens inside the apply path, search sees it on the same request round-trip |
| an agent via MCP (`write_file`, `propose_change`) | instantly (propose = queued for review; accept makes it live) |
| files in an `fs` source directory | next scheduler pass — tune per source: `vctx source add … --schedule 15` for near-live; or `vctx source sync <name>` |
| a git repo that has interchange enabled | on the sync heartbeat, or `vctx git sync` on demand |

There is no static copy to re-deploy: **the domain *is* the vault**.
Sharing today = the same URL + scoped keys (people: `vctx-tui`; agents:
`/mcp`; code: git interchange). A read-only web reader (share-a-folder
links) is the known next surface on the backlog — everything it needs is
already ACL-filtered server-side.

## 6. Backups (do this the same day; Postgres is the source of truth)

Nightly, per vault, on the server (`/etc/cron.d/vctx-backup`):

```cron
17 3 * * * root docker exec vctx-private-db  pg_dump -U vctx vcontext | gzip | ssh backup@storage 'cat > /backups/private-$(date +\%F).sql.gz'
37 3 * * * root docker exec vctx-tipfela-db pg_dump -U vctx vcontext | gzip | ssh backup@storage 'cat > /backups/tipfela-$(date +\%F).sql.gz'
47 3 * * * root docker exec vctx-private-db  tar cz -C /var/lib/docker/volumes/gitea_gitea_data/_data . | ssh backup@storage 'cat > /backups/gitea-$(date +\%F).tar.gz'
```

(The gitea line runs on the host instead of `docker exec` if you prefer —
the volume lives on the host filesystem anyway; and gitea's own Postgres
dump goes the same route as the vaults'.)

The `vaultdata` volume (git interchange repos) should be tarred alongside;
the model cache inside it re-downloads, everything else is irreplaceable.
Restore drill (test it once, for real):

```bash
docker compose -f docker-compose.prod.yml --env-file .env.private up -d db
gunzip -c private-2026-12-17.sql.gz | docker compose -f ../docker-compose.prod.yml --env-file .env.private exec -T db psql -U vctx -d vcontext
docker compose -f ../docker-compose.prod.yml --env-file .env.private up -d
```

## 7. Git interchange for your teammate

The bare repos live in each vault's volume (`/data`). Today pushes ride
ssh: `git remote add vctx git@<server>:/var/lib/docker/volumes/<project>_vaultdata/_data/git/<workspace>`
(or document a `git daemon`/`git-http-backend` behind Caddy as the next
polish item — tracked in the backlog).

## 8. Troubleshooting

| Symptom | Cause / fix |
|---|---|
| `healthz` never green in first minutes | model download; watch `docker logs <vault>-vcontext-1` |
| OIDC 401s | `VCTX_OIDC_ISSUER` must match token `iss` exactly; keep `VCTX_OIDC_CLIENT_ID` empty for realm `vcontext` (aud=account) |
| Watchtower `denied` on pull | `REGISTRY_TOKEN` expired / wrong scope (Settings → Applications on Gitea) |
| workflow stuck on "waiting for runner" | runner not registered — set `GITEA_RUNNER_TOKEN` and `up -d runner`; check `docker logs gitea-runner-1` |
| workflow push `denied` | Actions token can't write packages: repo Settings → Actions → enable package write, or use a personal token secret |
| migration checksum error after a restore | you restored an older dump over newer code — restore matching-or-newer, or repair `_sqlx_migrations.checksum` deliberately |
## MCP host allowlist

For remote MCP clients, configure `VCTX_MCP_ALLOWED_HOSTS` in the server
environment with the external HTTP `Host` values forwarded by your proxy
(comma-separated hostnames, with a port if used). Keep it unset for
loopback-only access. This setting does not replace authentication.
