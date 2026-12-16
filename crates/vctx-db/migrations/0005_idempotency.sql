-- Idempotent POST retries (docs/API.md). A client may attach
-- `Idempotency-Key: <token>` to any POST; the first request with a given
-- (workspace, key) runs normally and its response is stored here. Identical
-- retries replay the stored response; a same-key different-body collision is
-- refused at the API layer (the fingerprint is checked there).
-- Rows expire after 24h, swept on insert.
CREATE TABLE idempotency_key (
    workspace_id  UUID NOT NULL REFERENCES workspace(id) ON DELETE CASCADE,
    key           TEXT NOT NULL CHECK (key <> ''),
    -- sha256 of "METHOD path\nbody"; a mismatch under the same key is a bug
    -- or an attack, never a retry.
    fingerprint   TEXT NOT NULL,
    -- NULL = still in flight (a concurrent duplicate must not execute).
    status        INTEGER,
    response_body TEXT,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (workspace_id, key)
);

-- Sweep index for the expiry delete.
CREATE INDEX idempotency_key_created_idx ON idempotency_key (created_at);
