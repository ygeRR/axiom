-- Versioned migration for per-user CAS editorial overlays (moved from ad-hoc startup DDL; SYN-004).
-- Idempotent with IF NOT EXISTS so pre-existing databases migrate cleanly without data loss.
CREATE TABLE IF NOT EXISTS user_cas_overlays (
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    sha256 TEXT NOT NULL REFERENCES cas_blobs(sha256) ON DELETE CASCADE,
    edited_text TEXT,
    anomaly_dismissed INTEGER NOT NULL DEFAULT 0,
    rotated_pages_json TEXT,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (user_id, sha256)
);
