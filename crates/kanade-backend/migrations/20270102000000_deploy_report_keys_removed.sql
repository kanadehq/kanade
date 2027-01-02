-- Deployment reports and capability reports are correlated by dispatch target
-- and heartbeat subject; no per-PC report key is stored.
ALTER TABLE deploy_dispatch_targets DROP COLUMN result_key;
ALTER TABLE deploy_capability_reports DROP COLUMN public_key;
