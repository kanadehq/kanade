-- Durable authorization and outbox, not a projection of JetStream.
CREATE TABLE deploy_dispatches (
    plan_id TEXT PRIMARY KEY REFERENCES deploy_plans(plan_id),
    exec_id TEXT NOT NULL UNIQUE,
    approval_revision INTEGER NOT NULL,
    signer TEXT NOT NULL,
    initiated_by TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    deadline INTEGER NOT NULL,
    revoked_at INTEGER,
    kill_sent_at INTEGER
);

CREATE TABLE deploy_dispatch_targets (
    plan_id TEXT NOT NULL REFERENCES deploy_dispatches(plan_id),
    pc_id TEXT NOT NULL,
    request_id TEXT NOT NULL UNIQUE,
    subject TEXT NOT NULL,
    body BLOB NOT NULL,
    headers TEXT NOT NULL,
    result_key BLOB NOT NULL CHECK (length(result_key) = 32),
    published_at INTEGER,
    attempted_at INTEGER,
    delivery_ended TEXT CHECK (delivery_ended IN ('delivery_unconfirmed', 'revoked')),
    accepted_at INTEGER,
    terminal_at INTEGER,
    terminal_result_id TEXT,
    terminal_status TEXT,
    terminal_code TEXT,
    terminal_binary_sha256 TEXT,
    PRIMARY KEY (plan_id, pc_id)
);

CREATE INDEX deploy_dispatch_outbox ON deploy_dispatch_targets (plan_id, pc_id)
    WHERE published_at IS NULL AND delivery_ended IS NULL;

-- Latest authenticated report, including withdrawals. Its time is also the
-- replay boundary, so keep it across projector rebuilds.
CREATE TABLE deploy_capability_reports (
    pc_id TEXT PRIMARY KEY,
    report_at INTEGER NOT NULL,
    seen_at INTEGER NOT NULL,
    public_key BLOB NOT NULL,
    heartbeat TEXT NOT NULL
);
