# Wiring Keycloak (OIDC login for people)

API keys authenticate **agents**. People sign in with your identity provider.
vContext validates Keycloak access tokens *locally* against the realm's JWKS
— no sessions, no callbacks to store — then maps the identity to a workspace
membership. The token proves **who**; a `workspace_user` row decides
**whether**. If OIDC is not configured the server still runs, keys only.

This guide targets `https://login.vasile.digital`. Adapt the realm/client
names to taste.

## 1. Create a client

In the Keycloak admin console (your realm, e.g. `vcontext`):

1. **Clients → Create client**
   - Client ID: `vcontext`
   - Client authentication: **On** (confidential) *or* Off (public) — both
     work for bearer validation; vContext only ever *verifies* tokens.
   - Enable: **Direct access grants** (so `curl`/password and the resource-
     owner flow can mint a token for testing).
2. **Advanced → Valid redirect URIs / Web origins**: add your vContext web
   app / CLI callback if you use the browser login flow. For pure bearer
   validation this is not required by vContext itself.

No signing-key changes are needed — vContext reads the realm JWKS.

## 2. Put users into groups (optional, but this is the point)

Create **Groups** in the realm (e.g. `eng`, `staff`, `leadership`). Assign
people. These names become vContext **group principals** you can grant folder
access to (`vctx groups` lists what has been mirrored). A user's groups are
re-read from their token on every login, so IdP membership is the source of
truth.

## 3. Get the group names into the token

By default a Keycloak token does **not** carry group memberships. Add a
mapper so vContext can see them:

- **Client `vcontext` → Client scopes → `vcontext-dedicated` → Add mapping →
  By configuration → Group Membership**
  - Token claim name: `groups`
  - Full group path: **Off** (so the claim is `["eng","staff"]`, not
    `["/eng","/staff"]`)

vContext reads the `groups` claim **and** `realm_access.roles`, merges and
dedupes them into the principal's groups. Groups only ever *widen* access
through explicit grants, so extra IdP-internal roles are inert.

> To use a different claim name, set `VCTX_OIDC_GROUPS_CLAIM`. Only the
> literal `groups` claim (and `realm_access.roles`) are read; the value is
> `groups` unless you have installed your own claim via a custom mapper named
> something else and want that merged too — usually leave it.

## 4. Tell vContext about the realm (env)

| Env | Example | Notes |
|---|---|---|
| `VCTX_OIDC_ISSUER` | `https://login.vasile.digital/realms/vcontext` | **Enables OIDC.** Must exactly match the token `iss`. |
| `VCTX_OIDC_JWKS_URL` | *(default `{issuer}/protocol/openid-connect/certs`)* | Override only if your certs path differs. |
| `VCTX_OIDC_CLIENT_ID` | `vcontext` | If set, must appear in the token `aud`; omit to skip audience checks. |
| `VCTX_OIDC_GROUPS_CLAIM` | `groups` | Claim holding group names (default `groups`). |

Validation is RS256 against the JWKS (cached; refetched on an unknown `kid`,
so key rotation is automatic), plus `iss` and expiry. jsonwebtoken allows a
60-second clock-skew leeway, so keep NTP on.

> **Audience gotcha (Keycloak).** A Keycloak access token's `aud` claim
> defaults to `"account"`, **not** your client id — the client id shows up as
> `azp`. So **leave `VCTX_OIDC_CLIENT_ID` unset** for a normal Keycloak realm:
> identity is still bound to your IdP by `iss` + the RS256 signature, and the
> audience check is skipped. Only set `VCTX_OIDC_CLIENT_ID` if you have added
> an **audience mapper** that puts that value into `aud` (Client scopes →
> `audience` → add a mapped claim for the client), otherwise every token is
> rejected with `InvalidAudience`.

```bash
export VCTX_DB_URL=postgres://vctx:vctx@localhost:5433/vcontext
export VCTX_OIDC_ISSUER=https://login.vasile.digital/realms/vcontext
# Leave VCTX_OIDC_CLIENT_ID unset unless you mapped `aud` (see note above).
# VCTX_OIDC_JWKS_URL defaults to the realm certs endpoint
vctx-server
# log line: "OIDC enabled — user tokens accepted  issuer=…"
```

## 5. Mint a token (verification, or headless clients)

```bash
TOKEN=$(curl -s -X POST \
  https://login.vasile.digital/realms/vcontext/protocol/openid-connect/token \
  -d grant_type=password \
  -d client_id=vcontext \
  -d client_secret=<secret-if-confidential> \
  -d username=dana -d password=… \
  | python3 -c 'import json,sys; print(json.load(sys.stdin)["access_token"])')

curl -s http://localhost:8080/v1/me -H "Authorization: Bearer $TOKEN"
```

The first login of a person who has never been added returns **403** —
*"`dana@…` is not a member of this workspace; ask an owner to add them"*.

## 6. Add them to a workspace (once, as the owner key)

Invite by email; the subject links automatically on that first login:

```bash
export VCTX_KEY=vctx_live_…              # the owner API key
vctx members add --email dana@vasile.digital --role member
vctx members list                         # dana appears once she logs in

# coarse switch
vctx members role <userId> admin

# fine switch — grant a group a folder subtree
vctx groups                               # eng mirrored from Keycloak?
# PUT /v1/acls {principalType:"group", principalId:<eng id>, path:"proj", level:"edit"}

# workspace-wide defaults for each role
vctx workspace set --admin edit --member read
```

## Trust model, in one breath

- OIDC verifies identity; membership (`workspace_user`) authorizes the
  workspace; role sets the baseline; ACL grants (to the user or their groups)
  only widen it — the **same** evaluator API keys go through, so the rules
  hold on every request regardless of transport.
- A revoked user loses access when their token expires or the IdP stops
  issuing it; removing their membership (or their IdP group) bites at their
  **next** authenticated request. Nothing is cached across requests.

## This deployment (login.vasile.digital)

Provisioned in realm **`vcontext`** (created via the admin API):

- **client** `vcontext` — confidential, **direct access grants** on. Secret
  is held out-of-band (rotate/reveal in the console → Credentials).
- **client mapper** `groups` (`oidc-group-membership-mapper`, `full.path`
  **off**, access-token claim) → tokens carry `"groups": ["eng", …]`.
- **groups** `eng`, `staff`.
- **test user** `dana@vasile.example` (password is throwaway — reset or
  delete it in the console).

Server env for this realm:

```bash
export VCTX_OIDC_ISSUER=https://login.vasile.digital/realms/vcontext
# VCTX_OIDC_CLIENT_ID intentionally unset — Keycloak's `aud` is "account".
```

Notes learned the hard way here:

- **Audience:** Keycloak sets `aud=account` / `azp=vcontext`, so the audience
  check is left off (see the gotcha above) — `iss` + signature still pin it to
  this realm.
- **Realm roles appear as groups:** vContext merges the `groups` claim **and**
  `realm_access.roles`, so a token's group list also shows `default-roles-
  vcontext`, `offline_access`, `uma_authorization`. That's harmless: groups
  only ever **widen** access through explicit grants, and you grant the
  meaningful groups (`eng`, `staff`), never the IdP-internal ones.
- Emails in this deployment use the **`@vasile.example`** domain, so invite
  with `vctx members add --email someone@vasile.example --role member`.
## Optional: IdP-managed workspace enrollment

Leave these variables unset to keep the invitation-based login above. To
automatically enroll users as `member` in an existing workspace, set
`VCTX_OIDC_GROUP_WORKSPACE` to its name and configure one or both of:

- `VCTX_OIDC_REQUIRED_GROUP`: an exact full path from the `groups` claim.
- `VCTX_OIDC_ALLOWED_CLIENT_ROLE`: a role in
  `resource_access[VCTX_OIDC_CLIENT_ID].roles`, not a realm role.

Either configured grant is sufficient. This mode requires both
`VCTX_OIDC_ISSUER` and `VCTX_OIDC_CLIENT_ID` for token verification. It
matches folder ACLs against the literal full group paths in the token.
An owner can register these paths via `PUT /v1/groups` before a user's
first sign-in, then assign folder grants separately. Registration does not
assign membership or access. Create the folders and ACLs for each vault;
no directory layout is built in.

Optionally set `VCTX_PEOPLE_READER_GROUP` to an exact full group path to let
members of that group view the workspace roster. This does not grant the
ability to change ACLs, membership, or keys.
