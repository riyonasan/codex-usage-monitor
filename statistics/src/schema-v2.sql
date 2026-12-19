-- Only indexes and the derived, reproducible interval cache change here.
-- Old work-in-progress databases have a shorter intervals table.
DROP INDEX IF EXISTS usage_time;
CREATE INDEX usage_time ON usage_events(account,at_ms,charge,role,plan_echo,output,input,cached,model,effort,tier,persistent,conflict);
CREATE INDEX IF NOT EXISTS scan_signatures ON ingestion_state(modified,file_id,file_size,since_ms,format,status);
CREATE INDEX quota_context ON quota_observations(account,at_ms,plan);
UPDATE quota_observations SET plan='prolite' WHERE plan='pro_lite';
DROP TABLE intervals;
-- Materialized only for the last calculation. No stale index survives a correction.
CREATE TABLE intervals(
 end_ms INTEGER PRIMARY KEY,start_ms INTEGER NOT NULL,account BLOB NOT NULL,plan TEXT NOT NULL,reset_ms INTEGER NOT NULL,
 pt REAL NOT NULL,start_step REAL NOT NULL,end_step REAL NOT NULL,log_only INTEGER NOT NULL,
 current INTEGER NOT NULL,valid INTEGER NOT NULL,similar INTEGER NOT NULL,reason TEXT NOT NULL,
 rule INTEGER NOT NULL,include_unknown INTEGER NOT NULL,boundary TEXT NOT NULL
);
PRAGMA user_version=2;
