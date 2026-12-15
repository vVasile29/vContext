-- ACLs (DESIGN.md §4.4, POC scope: api_key principals).
--
-- Semantics (the reference product parity):
--   * A key with NO workspace-scope row has the owner default: full
--     everywhere (backward compatible with every existing key).
--   * A workspace-scope row sets that key's baseline (none|read|edit|full).
--   * Node-scoped grants apply to the node and everything below it and can
--     only WIDEN the baseline — access is never narrowed deeper in the tree.
--   * Effective level = max over (baseline, grants on self or any ancestor).

CREATE TABLE acl (
    id             uuid PRIMARY KEY,
    workspace_id   uuid NOT NULL REFERENCES workspace(id) ON DELETE CASCADE,
    -- NULL node = workspace-scope baseline row
    node_id        uuid REFERENCES node(id) ON DELETE CASCADE,
    principal_type text NOT NULL CHECK (principal_type IN ('api_key')),
    principal_id   uuid NOT NULL,
    level          text NOT NULL CHECK (level IN ('none', 'read', 'edit', 'full')),
    created_at     timestamptz NOT NULL DEFAULT now()
);

-- One grant per (principal, node). node NULL folded for uniqueness.
CREATE UNIQUE INDEX acl_one_grant
    ON acl (principal_type, principal_id, coalesce(node_id, '00000000-0000-0000-0000-000000000000'::uuid));

CREATE INDEX acl_workspace ON acl (workspace_id, principal_type, principal_id);
