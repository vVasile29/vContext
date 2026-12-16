-- Users, groups & roles (DESIGN.md §4.4, M11).
--
-- Identity comes from OIDC (Keycloak): `subject` is the IdP's stable user
-- id. Groups are IdP-managed and synced from the token's groups claim on
-- every login. Membership (user ↔ workspace + role) is managed IN vContext
-- by an owner — pre-provisioned by email or subject; the first login links
-- the identity to the pre-provisioned row.
--
-- Roles set the workspace baseline: owner ⇒ full, admin ⇒ workspace.
-- admin_baseline, member ⇒ workspace.member_baseline. ACL grants still
-- only WIDEN that baseline — the same single rule as for API keys, so the
-- engine that "holds on every request" is unchanged.

CREATE TABLE "user" (
    id         uuid PRIMARY KEY,
    -- IdP subject; NULL while pre-provisioned by email (linked at login).
    subject    text UNIQUE,
    email      text,
    display    text,
    created_at timestamptz NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX user_email_idx ON "user" (lower(email)) WHERE email IS NOT NULL;

CREATE TABLE workspace_user (
    workspace_id uuid NOT NULL REFERENCES workspace(id) ON DELETE CASCADE,
    user_id      uuid NOT NULL REFERENCES "user"(id)    ON DELETE CASCADE,
    role         text NOT NULL CHECK (role IN ('owner', 'admin', 'member')),
    created_at   timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (workspace_id, user_id)
);

-- Workspace-scoped groups, mirrored from the IdP on login.
CREATE TABLE "group" (
    id           uuid PRIMARY KEY,
    workspace_id uuid NOT NULL REFERENCES workspace(id) ON DELETE CASCADE,
    name         text NOT NULL,
    created_at   timestamptz NOT NULL DEFAULT now(),
    UNIQUE (workspace_id, name)
);

CREATE TABLE workspace_user_group (
    group_id uuid NOT NULL REFERENCES "group"(id) ON DELETE CASCADE,
    user_id  uuid NOT NULL REFERENCES "user"(id)  ON DELETE CASCADE,
    PRIMARY KEY (group_id, user_id)
);

-- Per-workspace role baselines (the reference product's "default access" knobs).
ALTER TABLE workspace ADD COLUMN admin_baseline   text NOT NULL DEFAULT 'edit'
    CHECK (admin_baseline   IN ('none', 'read', 'edit', 'full'));
ALTER TABLE workspace ADD COLUMN member_baseline  text NOT NULL DEFAULT 'read'
    CHECK (member_baseline  IN ('none', 'read', 'edit', 'full'));

-- ACL rows may now address users and groups too.
ALTER TABLE acl DROP CONSTRAINT acl_principal_type_check;
ALTER TABLE acl ADD CONSTRAINT acl_principal_type_check
    CHECK (principal_type IN ('api_key', 'source', 'git', 'user', 'group'));
