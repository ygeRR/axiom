CREATE TABLE IF NOT EXISTS email_accounts (
    id TEXT PRIMARY KEY NOT NULL,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    provider_type TEXT NOT NULL CHECK(provider_type IN ('imap', 'microsoft', 'google', 'owa_cdp')),
    email_address TEXT NOT NULL,
    display_name TEXT NOT NULL,
    credentials_enc TEXT NOT NULL,
    smtp_config_enc TEXT,
    selected_folders_json TEXT NOT NULL DEFAULT '["INBOX"]',
    initial_sync_days INTEGER NOT NULL DEFAULT 30,
    poll_interval_secs INTEGER NOT NULL DEFAULT 60,
    two_way_sync INTEGER NOT NULL DEFAULT 0,
    auto_draft_replies INTEGER NOT NULL DEFAULT 0,
    custom_prompt TEXT,
    llm_provider_id TEXT REFERENCES llm_providers(id) ON DELETE SET NULL,
    sync_cursor_json TEXT NOT NULL DEFAULT '{}',
    is_enabled INTEGER NOT NULL DEFAULT 1,
    last_sync_at TEXT,
    last_error TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_email_accounts_user
    ON email_accounts(user_id, is_enabled);

CREATE TABLE IF NOT EXISTS contacts (
    id TEXT PRIMARY KEY NOT NULL,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    account_id TEXT REFERENCES email_accounts(id) ON DELETE SET NULL,
    email_address TEXT NOT NULL,
    display_name TEXT,
    organization TEXT,
    policy TEXT NOT NULL DEFAULT 'normal' CHECK(policy IN ('normal', 'vip', 'summary_only', 'ignored')),
    allow_remote_images INTEGER NOT NULL DEFAULT 0,
    unsubscribe_url TEXT,
    email_count INTEGER NOT NULL DEFAULT 0,
    avg_priority REAL NOT NULL DEFAULT 0.0,
    last_contacted_at TEXT,
    topics_json TEXT NOT NULL DEFAULT '[]',
    notes TEXT NOT NULL DEFAULT '',
    updated_at TEXT NOT NULL,
    UNIQUE(user_id, email_address)
);

CREATE INDEX IF NOT EXISTS idx_contacts_user_policy
    ON contacts(user_id, policy);

CREATE TABLE IF NOT EXISTS filter_rules (
    id TEXT PRIMARY KEY NOT NULL,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    account_id TEXT REFERENCES email_accounts(id) ON DELETE CASCADE,
    priority_order INTEGER NOT NULL DEFAULT 0,
    condition_type TEXT NOT NULL,
    condition_value TEXT NOT NULL,
    action_type TEXT NOT NULL,
    action_value TEXT,
    is_enabled INTEGER NOT NULL DEFAULT 1,
    created_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_filter_rules_user_order
    ON filter_rules(user_id, priority_order ASC);

CREATE TABLE IF NOT EXISTS email_templates (
    id TEXT PRIMARY KEY NOT NULL,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    account_id TEXT REFERENCES email_accounts(id) ON DELETE SET NULL,
    name TEXT NOT NULL,
    subject TEXT NOT NULL,
    body_markdown TEXT NOT NULL,
    shortcut TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_email_templates_user
    ON email_templates(user_id);
