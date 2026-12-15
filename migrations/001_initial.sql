CREATE TABLE IF NOT EXISTS meta (
    key TEXT PRIMARY KEY,
    value INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS jobs (
    id TEXT PRIMARY KEY,
    project TEXT NOT NULL,
    kind TEXT NOT NULL CHECK(kind IN ('update','rollback')),
    source TEXT NOT NULL,
    state TEXT NOT NULL CHECK(state IN ('queued','preparing','pulling','applying','verifying','rolling_back','success','noop','rolled_back','failed','recovery_required')),
    target_id TEXT REFERENCES jobs(id),
    snapshot TEXT,
    after_images TEXT,
    detail TEXT,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS one_active_job_per_project ON jobs(project)
    WHERE state IN ('queued','preparing','pulling','applying','verifying','rolling_back','recovery_required');
CREATE INDEX IF NOT EXISTS jobs_order ON jobs(state,created_at);
CREATE TABLE IF NOT EXISTS current_rollback (
    project TEXT PRIMARY KEY,
    job_id TEXT NOT NULL REFERENCES jobs(id)
);
CREATE TABLE IF NOT EXISTS confirmations (
    token TEXT PRIMARY KEY,
    scope TEXT NOT NULL,
    payload TEXT NOT NULL,
    expires INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS diun_events (
    event_key TEXT PRIMARY KEY,
    project TEXT NOT NULL,
    image TEXT NOT NULL,
    digest TEXT NOT NULL,
    received_at INTEGER NOT NULL,
    due_at INTEGER NOT NULL,
    processed INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS pending_events ON diun_events(processed,due_at);
CREATE TABLE IF NOT EXISTS outbox (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    payload TEXT NOT NULL,
    created_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS cleaned_pins (
    tag TEXT PRIMARY KEY
);
PRAGMA user_version=1;
