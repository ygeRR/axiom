CREATE TABLE IF NOT EXISTS rag_chunks (
    id TEXT PRIMARY KEY NOT NULL,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    account_id TEXT NOT NULL REFERENCES email_accounts(id) ON DELETE CASCADE,
    source_type TEXT NOT NULL CHECK(source_type IN ('email', 'attachment')),
    source_id TEXT NOT NULL,
    email_id TEXT REFERENCES emails(id) ON DELETE CASCADE,
    chunk_index INTEGER NOT NULL,
    title TEXT NOT NULL DEFAULT '',
    sender TEXT NOT NULL DEFAULT '',
    received_at TEXT NOT NULL DEFAULT '',
    content_text TEXT NOT NULL,
    embedding_model TEXT NOT NULL,
    vector_dim INTEGER NOT NULL,
    vector_f32_le BLOB NOT NULL,
    norm REAL NOT NULL,
    created_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_rag_chunks_scope
    ON rag_chunks(user_id, embedding_model, vector_dim);
CREATE INDEX IF NOT EXISTS idx_rag_chunks_email
    ON rag_chunks(email_id);

CREATE VIRTUAL TABLE IF NOT EXISTS rag_chunks_fts USING fts5(
    chunk_id UNINDEXED,
    user_id UNINDEXED,
    title,
    sender,
    content_text,
    tokenize = 'unicode61 remove_diacritics 2'
);

CREATE TRIGGER IF NOT EXISTS trg_rag_chunks_ai
AFTER INSERT ON rag_chunks BEGIN
    INSERT INTO rag_chunks_fts (chunk_id, user_id, title, sender, content_text)
    VALUES (NEW.id, NEW.user_id, NEW.title, NEW.sender, NEW.content_text);
END;

CREATE TRIGGER IF NOT EXISTS trg_rag_chunks_au
AFTER UPDATE OF user_id, title, sender, content_text ON rag_chunks BEGIN
    DELETE FROM rag_chunks_fts WHERE chunk_id = OLD.id;
    INSERT INTO rag_chunks_fts (chunk_id, user_id, title, sender, content_text)
    VALUES (NEW.id, NEW.user_id, NEW.title, NEW.sender, NEW.content_text);
END;

CREATE TRIGGER IF NOT EXISTS trg_rag_chunks_ad
AFTER DELETE ON rag_chunks BEGIN
    DELETE FROM rag_chunks_fts WHERE chunk_id = OLD.id;
END;

CREATE TABLE IF NOT EXISTS chat_sessions (
    id TEXT PRIMARY KEY NOT NULL,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    title TEXT NOT NULL,
    account_scope_id TEXT REFERENCES email_accounts(id) ON DELETE SET NULL,
    is_pinned INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_chat_sessions_user_updated
    ON chat_sessions(user_id, is_pinned DESC, updated_at DESC);

CREATE TABLE IF NOT EXISTS chat_messages (
    id TEXT PRIMARY KEY NOT NULL,
    session_id TEXT NOT NULL REFERENCES chat_sessions(id) ON DELETE CASCADE,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    role TEXT NOT NULL CHECK(role IN ('user', 'assistant', 'tool')),
    content TEXT NOT NULL,
    thinking_content TEXT,
    tool_calls_json TEXT,
    citations_json TEXT,
    status TEXT NOT NULL DEFAULT 'completed' CHECK(status IN ('generating', 'completed', 'cancelled', 'error')),
    is_pinned INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_chat_messages_session_created
    ON chat_messages(session_id, created_at ASC);

CREATE TABLE IF NOT EXISTS background_jobs (
    id TEXT PRIMARY KEY NOT NULL,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    job_type TEXT NOT NULL,
    priority INTEGER NOT NULL DEFAULT 2,
    status TEXT NOT NULL CHECK(status IN ('queued', 'running', 'completed', 'failed')),
    payload_json TEXT NOT NULL,
    attempts INTEGER NOT NULL DEFAULT 0,
    max_attempts INTEGER NOT NULL DEFAULT 3,
    run_after_at TEXT NOT NULL,
    heartbeat_at TEXT,
    error_message TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_background_jobs_status_run_after
    ON background_jobs(status, priority DESC, run_after_at ASC);
