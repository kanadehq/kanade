-- Sort shell timestamps as UTC with a fixed-width fractional part. SQLite's
-- date functions round fractional seconds, so normalize only the whole second
-- with strftime and keep the original digits. This also accepts the legacy
-- space-separated UTC default and aligns with whole-second dispatch times.
ALTER TABLE executions ADD COLUMN history_at TEXT GENERATED ALWAYS AS (
    strftime('%Y-%m-%dT%H:%M:%S', substr(initiated_at, 1, 19) ||
        CASE WHEN substr(initiated_at, -6, 1) IN ('+', '-')
             THEN substr(initiated_at, -6) ELSE '' END)
    || '.' || substr(
        CASE WHEN substr(initiated_at, 20, 1) = '.' THEN
            substr(rtrim(initiated_at, 'Zz'), 21,
                CASE WHEN substr(initiated_at, -6, 1) IN ('+', '-')
                     THEN length(initiated_at) - 26 ELSE 9 END)
        ELSE '' END || '000000000', 1, 9)
) VIRTUAL;

CREATE INDEX executions_history ON executions (history_at DESC, exec_id);
CREATE INDEX executions_history_job ON executions (job_id, history_at DESC, exec_id);
CREATE INDEX executions_history_status ON executions (status, history_at DESC, exec_id);
CREATE INDEX executions_history_job_status ON executions (job_id, status, history_at DESC, exec_id);
CREATE INDEX deploy_dispatches_history ON deploy_dispatches (created_at DESC, exec_id);
