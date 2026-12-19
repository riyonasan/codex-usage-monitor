-- Times in UTC milliseconds. IDs are local, domain-separated HMACs.
CREATE TABLE metadata(id INTEGER PRIMARY KEY CHECK(id=1), device BLOB NOT NULL, os TEXT NOT NULL, app TEXT NOT NULL);
CREATE TABLE ingestion_state(
 file_id BLOB PRIMARY KEY, generation INTEGER NOT NULL, compressed INTEGER NOT NULL,
 file_size INTEGER NOT NULL, modified INTEGER NOT NULL, guard BLOB NOT NULL,
 offset INTEGER NOT NULL, checkpoint BLOB, format INTEGER NOT NULL, since_ms INTEGER NOT NULL,
 last_ms INTEGER NOT NULL, errors INTEGER NOT NULL, status TEXT NOT NULL
) WITHOUT ROWID;
CREATE TABLE sessions(
 thread BLOB PRIMARY KEY, at_ms INTEGER NOT NULL, creator BLOB NOT NULL, scoped INTEGER NOT NULL,
 root BLOB, parent BLOB, fork BLOB, history_base BLOB, role TEXT NOT NULL,
 source TEXT, originator TEXT, cli TEXT, created_auth TEXT
) WITHOUT ROWID;
CREATE TABLE contexts(
 thread BLOB NOT NULL, turn BLOB, at_ms INTEGER NOT NULL, settings TEXT NOT NULL,
 UNIQUE(thread,at_ms,settings)
);
CREATE TABLE modern_threads(thread BLOB PRIMARY KEY, at_ms INTEGER NOT NULL) WITHOUT ROWID;
CREATE TABLE usage_events(
 account BLOB NOT NULL, response BLOB NOT NULL, at_ms INTEGER NOT NULL, thread BLOB NOT NULL, turn BLOB,
 input INTEGER, cached INTEGER, cache_write INTEGER, output INTEGER NOT NULL, reasoning INTEGER, total INTEGER,
 cumulative INTEGER, continuity TEXT NOT NULL, role TEXT NOT NULL, auth TEXT NOT NULL, charge TEXT NOT NULL,
 forwarded INTEGER NOT NULL DEFAULT 0, plan_echo INTEGER NOT NULL DEFAULT 0, conflict INTEGER NOT NULL DEFAULT 0, rule INTEGER NOT NULL,
 model TEXT, effort TEXT, tier TEXT, persistent INTEGER, runtime_cli TEXT,
 model_source TEXT, effort_source TEXT, tier_source TEXT, mode_source TEXT, cli_source TEXT,
 PRIMARY KEY(account,response)
) WITHOUT ROWID;
CREATE INDEX usage_time ON usage_events(account,at_ms);
CREATE INDEX usage_response ON usage_events(response);
CREATE TABLE legacy_usage(thread BLOB NOT NULL, at_ms INTEGER NOT NULL, output INTEGER NOT NULL, input INTEGER,
 PRIMARY KEY(thread,at_ms)) WITHOUT ROWID;
CREATE VIEW legacy_only AS SELECT l.* FROM legacy_usage l
 WHERE NOT EXISTS(SELECT 1 FROM modern_threads m WHERE m.thread=l.thread);
CREATE TABLE timings(
 thread BLOB NOT NULL, turn BLOB, item BLOB, at_ms INTEGER NOT NULL, kind TEXT NOT NULL,
 start_ms INTEGER, end_ms INTEGER, duration_ms INTEGER, ttft_ms INTEGER, quality TEXT NOT NULL
);
CREATE UNIQUE INDEX timing_key ON timings(thread,ifnull(turn,X''),ifnull(item,X''),at_ms,kind);
CREATE TABLE quota_observations(
 account BLOB NOT NULL, minutes INTEGER NOT NULL, at_ms INTEGER NOT NULL, source TEXT NOT NULL,
 plan TEXT, used REAL NOT NULL, reset_ms INTEGER, step REAL NOT NULL, conflict INTEGER NOT NULL DEFAULT 0,
 PRIMARY KEY(account,minutes,at_ms,source)
) WITHOUT ROWID;
CREATE INDEX live_time ON quota_observations(at_ms) WHERE source='live';
CREATE TABLE gaps(
 start_ms INTEGER NOT NULL, end_ms INTEGER NOT NULL, account BLOB NOT NULL, reason TEXT NOT NULL, count INTEGER NOT NULL,
 PRIMARY KEY(start_ms,end_ms,account,reason)
) WITHOUT ROWID;
CREATE TABLE exclusions(start_ms INTEGER NOT NULL, end_ms INTEGER NOT NULL, PRIMARY KEY(start_ms,end_ms)) WITHOUT ROWID;
-- Domain-separated HMACs for deleted responses and review echoes. No time or account column.
CREATE TABLE suppressed(token BLOB PRIMARY KEY) WITHOUT ROWID;
-- Materialized only for the last calculation. No stale index survives a correction.
CREATE TABLE intervals(
 end_ms INTEGER PRIMARY KEY,start_ms INTEGER NOT NULL,account BLOB NOT NULL,plan TEXT NOT NULL,reset_ms INTEGER NOT NULL,
 pt REAL NOT NULL,start_step REAL NOT NULL,end_step REAL NOT NULL,log_only INTEGER NOT NULL,
 current INTEGER NOT NULL,valid INTEGER NOT NULL,similar INTEGER NOT NULL,reason TEXT NOT NULL,
 rule INTEGER NOT NULL,include_unknown INTEGER NOT NULL
);
PRAGMA user_version=1;
