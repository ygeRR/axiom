CREATE TABLE IF NOT EXISTS llm_providers (
    id TEXT PRIMARY KEY NOT NULL,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    provider_kind TEXT NOT NULL CHECK(provider_kind IN ('ollama', 'lmstudio', 'openai', 'groq', 'together', 'custom')),
    base_url TEXT NOT NULL,
    api_key_enc TEXT,
    chat_model TEXT NOT NULL,
    vision_model TEXT,
    embedding_model TEXT,
    is_default INTEGER NOT NULL DEFAULT 0,
    temperature REAL NOT NULL DEFAULT 0.2,
    timeout_secs INTEGER NOT NULL DEFAULT 120,
    max_retries INTEGER NOT NULL DEFAULT 2,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_llm_providers_user
    ON llm_providers(user_id, is_default DESC);

CREATE TABLE IF NOT EXISTS notification_channels (
    id TEXT PRIMARY KEY NOT NULL,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    -- Polymorphic channel kind; Microsoft Teams deferred (extensible via future migration)
    kind TEXT NOT NULL CHECK(kind IN ('telegram', 'discord', 'slack', 'webhook')),
    name TEXT NOT NULL,
    config_enc TEXT NOT NULL,
    is_enabled INTEGER NOT NULL DEFAULT 1,
    last_tested_at TEXT,
    last_error TEXT,
    created_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_notification_channels_user
    ON notification_channels(user_id, kind);
