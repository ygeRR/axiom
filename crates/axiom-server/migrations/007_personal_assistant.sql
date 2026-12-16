ALTER TABLE emails ADD COLUMN notified_at TEXT;

UPDATE emails
SET notified_at = 'migrated'
WHERE analysis_status IN ('completed', 'skipped')
  AND notified_at IS NULL;

CREATE TABLE IF NOT EXISTS daily_plans (
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    plan_date TEXT NOT NULL,
    executive_summary TEXT NOT NULL,
    blocks_json TEXT NOT NULL DEFAULT '[]',
    sent_via_channels INTEGER NOT NULL DEFAULT 0,
    generated_at TEXT NOT NULL,
    PRIMARY KEY (user_id, plan_date)
);
