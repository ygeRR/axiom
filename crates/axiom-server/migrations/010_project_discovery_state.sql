-- Track emails evaluated by Project Discovery that were intentionally left unlinked
-- (non-project emails) so repeated Discovery runs stay idempotent and never re-feed
-- the same isolated emails into the LLM unless the user explicitly opts to re-check them.
CREATE TABLE IF NOT EXISTS project_discovery_evaluated (
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    email_id TEXT NOT NULL REFERENCES emails(id) ON DELETE CASCADE,
    evaluated_at TEXT NOT NULL,
    PRIMARY KEY (user_id, email_id)
);

CREATE INDEX IF NOT EXISTS idx_project_discovery_evaluated_user_time
    ON project_discovery_evaluated(user_id, evaluated_at DESC);
