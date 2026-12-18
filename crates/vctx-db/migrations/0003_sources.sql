-- Continuous-update sources (DESIGN.md §8, POC scope: fs + git connectors).
--
-- A source syncs under its OWN principal: principal_type 'source' with
-- principal_id = source.id. Creating a source grants it exactly
-- `none` baseline + `edit` on the target folder — least privilege by
-- construction, and the ordinary ACL machinery does the constraining.

CREATE TABLE source (
    id            uuid PRIMARY KEY,
    workspace_id  uuid NOT NULL REFERENCES workspace(id) ON DELETE CASCADE,
    name          text NOT NULL,
    connector     text NOT NULL,             -- 'fs' | 'git'
    config        jsonb NOT NULL,            -- connector-specific
    target_path   text NOT NULL,             -- folder the import lands in
    mode          text NOT NULL DEFAULT 'mirror'
                  CHECK (mode IN ('mirror', 'llm')),
    schedule_secs int NOT NULL DEFAULT 300 CHECK (schedule_secs >= 30),
    enabled       bool NOT NULL DEFAULT true,
    cursor        text NOT NULL DEFAULT '',  -- opaque per-connector token
    last_run_at   timestamptz,
    last_status   text,
    created_at    timestamptz NOT NULL DEFAULT now(),
    UNIQUE (workspace_id, name)
);

-- ACLs may now bind source principals as well as api keys.
ALTER TABLE acl DROP CONSTRAINT acl_principal_type_check;
ALTER TABLE acl ADD CONSTRAINT acl_principal_type_check
    CHECK (principal_type IN ('api_key', 'source'));
