CREATE TABLE llm_providers_new (
    id TEXT PRIMARY KEY NOT NULL,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    provider_kind TEXT NOT NULL CHECK(provider_kind IN ('ollama', 'lmstudio', 'openai', 'groq', 'together', 'custom', 'agy_cli')),
    base_url TEXT NOT NULL,
    api_key_enc TEXT,
    chat_model TEXT NOT NULL,
    vision_model TEXT,
    embedding_model TEXT,
    thinking_effort TEXT,
    is_default INTEGER NOT NULL DEFAULT 0,
    temperature REAL NOT NULL DEFAULT 0.2,
    timeout_secs INTEGER NOT NULL DEFAULT 120,
    max_retries INTEGER NOT NULL DEFAULT 2,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

INSERT INTO llm_providers_new (
    id, user_id, name, provider_kind, base_url, api_key_enc,
    chat_model, vision_model, embedding_model, thinking_effort,
    is_default, temperature, timeout_secs, max_retries, created_at, updated_at
)
SELECT
    id, user_id, name, provider_kind, base_url, api_key_enc,
    chat_model, vision_model, embedding_model, NULL,
    is_default, temperature, timeout_secs, max_retries, created_at, updated_at
FROM llm_providers;

DROP TABLE llm_providers;
ALTER TABLE llm_providers_new RENAME TO llm_providers;

CREATE INDEX IF NOT EXISTS idx_llm_providers_user
    ON llm_providers(user_id, is_default DESC);
