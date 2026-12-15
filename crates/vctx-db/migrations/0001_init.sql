-- vContext initial schema.
-- Design notes (see DESIGN.md):
-- * `node` is the tree. Stable ids; path is a computed view (recursive CTEs
--   in the db crate), never stored, so renames/moves are one-row updates.
-- * content versions are append-only in `file_content`.
-- * every mutation is a `change` carrying one or more `edit`s — one audit
--   path for humans, agents and connectors.
-- * vectors live in `passage_embedding` keyed by `embedding_generation`.
--   Generation swap = build, verify, flip `active`, retire. POC pins dims
--   to the default embedder (256); a model with different dims creates a
--   new generation table via the same pattern (documented limitation).

CREATE EXTENSION IF NOT EXISTS vector;

CREATE TABLE workspace (
    id          uuid PRIMARY KEY,
    name        text NOT NULL UNIQUE,
    created_at  timestamptz NOT NULL DEFAULT now()
);

-- API keys are the POC principal. Stored hashed; plaintext exists once,
-- at creation.
CREATE TABLE api_key (
    id            uuid PRIMARY KEY,
    workspace_id  uuid NOT NULL REFERENCES workspace(id) ON DELETE CASCADE,
    name          text NOT NULL,
    key_hash      text NOT NULL UNIQUE,
    created_at    timestamptz NOT NULL DEFAULT now(),
    revoked_at    timestamptz
);

-- The tree: files and folders. Soft delete keeps ids stable and history
-- addressable.
CREATE TABLE node (
    id           uuid PRIMARY KEY,
    workspace_id uuid NOT NULL REFERENCES workspace(id),
    kind         text NOT NULL CHECK (kind IN ('file', 'folder')),
    name         text NOT NULL CHECK (name <> '' AND name NOT LIKE '%/%'),
    parent_id    uuid REFERENCES node(id),
    protected    boolean NOT NULL DEFAULT false,
    created_at   timestamptz NOT NULL DEFAULT now(),
    updated_at   timestamptz NOT NULL DEFAULT now(),
    deleted_at   timestamptz,
    -- version pointer for files (which file_content row is live)
    head_version integer NOT NULL DEFAULT 0,
    last_change_id uuid
);

-- One live (workspace, parent, name) among non-deleted nodes. NULL parent
-- (root children) folded to the nil uuid so UNIQUE can see it.
CREATE UNIQUE INDEX node_live_name
    ON node (workspace_id, coalesce(parent_id, '00000000-0000-0000-0000-000000000000'::uuid), name)
    WHERE deleted_at IS NULL;

CREATE INDEX node_parent ON node (parent_id) WHERE deleted_at IS NULL;
CREATE INDEX node_workspace ON node (workspace_id) WHERE deleted_at IS NULL;

-- Append-only content versions.
CREATE TABLE file_content (
    node_id    uuid NOT NULL REFERENCES node(id) ON DELETE CASCADE,
    version    integer NOT NULL,
    body       text NOT NULL,
    sha256     text NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (node_id, version)
);

CREATE TABLE "change" (
    id           uuid PRIMARY KEY,
    workspace_id uuid NOT NULL REFERENCES workspace(id),
    author       text NOT NULL,
    note         text NOT NULL DEFAULT '',
    status       text NOT NULL CHECK (status IN
                   ('awaitingReviewer', 'applied', 'rejected', 'conflicted')),
    created_at   timestamptz NOT NULL DEFAULT now(),
    decided_at   timestamptz,
    reason       text
);

CREATE INDEX change_workspace_status ON "change" (workspace_id, status, created_at DESC);

CREATE TABLE edit (
    id            uuid PRIMARY KEY,
    change_id     uuid NOT NULL REFERENCES "change"(id) ON DELETE CASCADE,
    node_id       uuid,
    target_path   text NOT NULL,
    kind          text NOT NULL CHECK (kind IN ('create', 'replace', 'delete')),
    base_version  integer,
    proposed_body text
);

CREATE INDEX edit_change ON edit (change_id);

-- ---------------------------------------------------------------- retrieval

CREATE TABLE passage (
    id            bigserial PRIMARY KEY,
    node_id       uuid NOT NULL REFERENCES node(id) ON DELETE CASCADE,
    ord           integer NOT NULL,
    text          text NOT NULL,
    heading_trail text NOT NULL DEFAULT ''
);

CREATE INDEX passage_node ON passage (node_id);
-- Keyword index: plain Postgres FTS now, pg_search behind the same query
-- shape later (KeywordIndex seam). Expression must match search queries.
CREATE INDEX passage_fts ON passage USING gin (to_tsvector('english', text));

-- Embedding generations: one vector space per (provider, model, dims).
-- Exactly one 'active' per workspace, enforced below.
CREATE TABLE embedding_generation (
    id         uuid PRIMARY KEY,
    workspace_id uuid NOT NULL REFERENCES workspace(id) ON DELETE CASCADE,
    provider   text NOT NULL,
    model      text NOT NULL,
    dims       integer NOT NULL,
    status     text NOT NULL CHECK (status IN ('building', 'active', 'retired')),
    created_at timestamptz NOT NULL DEFAULT now()
);

CREATE UNIQUE INDEX generation_one_active
    ON embedding_generation (workspace_id) WHERE status = 'active';

-- Width-free vector storage: the schema must not couple to any model
-- (that was the whole point of generations). pgvector allows a `vector`
-- column without a dimension; HNSW/IVFFlat need a fixed width, so create a
-- per-generation index migration once the deployment's model and corpus
-- size justify it. POC search is exact-scan.
CREATE TABLE passage_embedding (
    generation_id uuid NOT NULL REFERENCES embedding_generation(id) ON DELETE CASCADE,
    passage_id    bigint NOT NULL REFERENCES passage(id) ON DELETE CASCADE,
    embedding     vector NOT NULL,
    PRIMARY KEY (generation_id, passage_id)
);

-- Auditability: every retrieval leaves a row (who, what, how many, how slow).
CREATE TABLE retrieval_log (
    id           bigserial PRIMARY KEY,
    workspace_id uuid NOT NULL,
    principal    text NOT NULL,
    query        text NOT NULL,
    mode         text NOT NULL,
    result_count integer NOT NULL,
    took_ms      integer NOT NULL,
    created_at   timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX retrieval_log_ws ON retrieval_log (workspace_id, created_at DESC);
