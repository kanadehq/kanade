-- Ledger for the dedicated deployment artifact Object Store
-- (`OBJ_deployment_artifacts`, SPEC §2.13). One row per delivered object
-- key, written before any chunk of a copy reaches the broker, so a restart
-- can always find and remove what an interrupted copy or cleanup left behind.
--
-- This is delivery bookkeeping, not authorization: whether an artifact may be
-- delivered is recomputed from `deploy_plans` on every pass, and the Agent
-- re-verifies everything before installing. A wiped database leaves no rows,
-- and the next pass removes every unrecorded object from the store.
CREATE TABLE deployment_artifacts (
    object_key  TEXT PRIMARY KEY CHECK (length(object_key) > 0),
    -- `copying`: chunks may exist under `nuid`; no ObjectInfo is trusted yet.
    -- `ready`: the canonical ObjectInfo names `nuid`.
    -- `deleting`: no approved plan referenced the key when it was marked.
    state       TEXT NOT NULL CHECK (state IN ('copying', 'ready', 'deleting')),
    nuid        TEXT NOT NULL CHECK (length(nuid) = 32),
    size_bytes  INTEGER NOT NULL CHECK (size_bytes > 0),
    updated_at  INTEGER NOT NULL
);
