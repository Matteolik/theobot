CREATE TABLE diun_inbox (
    event_key TEXT PRIMARY KEY,
    payload TEXT NOT NULL,
    received_at INTEGER NOT NULL,
    next_attempt INTEGER NOT NULL
);
CREATE INDEX diun_inbox_ready ON diun_inbox(next_attempt, received_at);
ALTER TABLE outbox ADD COLUMN next_chunk INTEGER NOT NULL DEFAULT 0 CHECK(next_chunk >= 0);
ALTER TABLE jobs ADD COLUMN batch_id TEXT;
CREATE INDEX jobs_batch ON jobs(batch_id,state);
PRAGMA user_version=2;
