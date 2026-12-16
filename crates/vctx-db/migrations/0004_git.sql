-- Git interchange (DESIGN.md §5, POC scope).
--
-- Postgres stays the source of truth. Each workspace may have a git repo
-- (bare) that mirrors applied changes as commits (one per change, Change-Id
-- trailer, author from the principal) and admits pushed commits back as
-- changes through the ordinary review/protection/merge pipeline.
--
-- The importer acts as a per-workspace principal (type 'git', deterministic
-- id) with baseline `edit`: it may write anything unprotected — protected
-- targets still park its imports for review, exactly like a human push.

-- Per-workspace git state. `head` is the commit sha both sides last agreed
-- on: after a commit+push it is what we pushed; after an import it is the
-- external head we admitted.
CREATE TABLE workspace_git (
    workspace_id uuid PRIMARY KEY REFERENCES workspace(id) ON DELETE CASCADE,
    repo_path    text NOT NULL,
    -- our deterministic importer-principal id (uuid v5 of the workspace)
    import_principal uuid NOT NULL,
    head         text NOT NULL DEFAULT '',
    enabled      boolean NOT NULL DEFAULT true,
    last_commit_at timestamptz,
    last_import_at timestamptz,
    last_status  text,
    updated_at   timestamptz NOT NULL DEFAULT now()
);

-- The committer stamps each change with the git commit that carries it.
-- NULL = applied but not yet in the repo (the committer's queue).
ALTER TABLE "change" ADD COLUMN commit_sha text;

-- The git importer is an ACL principal too.
ALTER TABLE acl DROP CONSTRAINT acl_principal_type_check;
ALTER TABLE acl ADD CONSTRAINT acl_principal_type_check
    CHECK (principal_type IN ('api_key', 'source', 'git'));

-- The committer's queue: applied changes not yet in the repo, in order.
CREATE INDEX change_uncommitted ON "change" (workspace_id, created_at, id)
    WHERE status = 'applied' AND commit_sha IS NULL;
