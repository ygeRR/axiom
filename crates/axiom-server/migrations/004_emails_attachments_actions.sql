CREATE TABLE IF NOT EXISTS email_threads (
    id TEXT PRIMARY KEY NOT NULL,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    account_id TEXT NOT NULL REFERENCES email_accounts(id) ON DELETE CASCADE,
    provider_thread_id TEXT,
    subject TEXT NOT NULL,
    snippet TEXT NOT NULL DEFAULT '',
    participant_summary_json TEXT NOT NULL DEFAULT '[]',
    message_count INTEGER NOT NULL DEFAULT 0,
    unread_count INTEGER NOT NULL DEFAULT 0,
    max_priority TEXT NOT NULL DEFAULT 'low' CHECK(max_priority IN ('low', 'medium', 'high')),
    latest_received_at TEXT NOT NULL,
    is_archived INTEGER NOT NULL DEFAULT 0,
    updated_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_email_threads_user_latest
    ON email_threads(user_id, latest_received_at DESC);
CREATE INDEX IF NOT EXISTS idx_email_threads_account_provider
    ON email_threads(account_id, provider_thread_id);

CREATE TABLE IF NOT EXISTS emails (
    id TEXT PRIMARY KEY NOT NULL,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    account_id TEXT NOT NULL REFERENCES email_accounts(id) ON DELETE CASCADE,
    thread_id TEXT NOT NULL REFERENCES email_threads(id) ON DELETE CASCADE,
    provider_message_id TEXT NOT NULL,
    internet_message_id TEXT,
    in_reply_to TEXT,
    references_json TEXT NOT NULL DEFAULT '[]',
    folder_name TEXT NOT NULL DEFAULT 'INBOX',
    from_address TEXT NOT NULL,
    from_name TEXT NOT NULL DEFAULT '',
    to_json TEXT NOT NULL DEFAULT '[]',
    cc_json TEXT NOT NULL DEFAULT '[]',
    bcc_json TEXT NOT NULL DEFAULT '[]',
    reply_to TEXT,
    list_unsubscribe TEXT,
    subject TEXT NOT NULL DEFAULT '',
    snippet TEXT NOT NULL DEFAULT '',
    body_plain TEXT NOT NULL DEFAULT '',
    body_html_sanitized TEXT,
    has_remote_images INTEGER NOT NULL DEFAULT 0,
    is_read INTEGER NOT NULL DEFAULT 0,
    is_starred INTEGER NOT NULL DEFAULT 0,
    is_archived INTEGER NOT NULL DEFAULT 0,
    is_trashed INTEGER NOT NULL DEFAULT 0,
    is_sent_by_me INTEGER NOT NULL DEFAULT 0,
    received_at TEXT NOT NULL,
    classification TEXT,
    priority TEXT CHECK(priority IS NULL OR priority IN ('low', 'medium', 'high')),
    sentiment TEXT CHECK(sentiment IS NULL OR sentiment IN ('positive', 'neutral', 'negative', 'urgent')),
    ai_summary TEXT,
    ai_analysis_json TEXT,
    draft_reply TEXT,
    analysis_status TEXT NOT NULL DEFAULT 'pending' CHECK(analysis_status IN ('pending', 'processing', 'completed', 'skipped', 'failed')),
    analysis_error TEXT,
    has_attachments INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL,
    UNIQUE(account_id, provider_message_id)
);

CREATE INDEX IF NOT EXISTS idx_emails_user_received
    ON emails(user_id, received_at DESC);
CREATE INDEX IF NOT EXISTS idx_emails_thread
    ON emails(thread_id, received_at ASC);
CREATE INDEX IF NOT EXISTS idx_emails_account_status
    ON emails(account_id, analysis_status);
CREATE INDEX IF NOT EXISTS idx_emails_internet_msg_id
    ON emails(user_id, internet_message_id);

CREATE TABLE IF NOT EXISTS cas_blobs (
    sha256 TEXT PRIMARY KEY NOT NULL,
    storage_key TEXT NOT NULL,
    byte_size INTEGER NOT NULL,
    mime_type TEXT NOT NULL,
    page_count INTEGER,
    ocr_status TEXT NOT NULL DEFAULT 'pending' CHECK(ocr_status IN ('pending', 'processing', 'completed', 'skipped', 'failed')),
    extracted_text TEXT,
    original_text TEXT,
    ocr_text TEXT,
    edited_text TEXT,
    anomaly_category TEXT,
    anomaly_severity TEXT,
    anomaly_reason TEXT,
    rotated_pages_json TEXT NOT NULL DEFAULT '{}',
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS user_cas_overlays (
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    sha256 TEXT NOT NULL REFERENCES cas_blobs(sha256) ON DELETE CASCADE,
    edited_text TEXT,
    anomaly_dismissed INTEGER NOT NULL DEFAULT 0,
    rotated_pages_json TEXT,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (user_id, sha256)
);

CREATE TABLE IF NOT EXISTS email_attachments (
    id TEXT PRIMARY KEY NOT NULL,
    email_id TEXT NOT NULL REFERENCES emails(id) ON DELETE CASCADE,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    sha256 TEXT NOT NULL REFERENCES cas_blobs(sha256),
    provider_attachment_id TEXT,
    original_filename TEXT NOT NULL,
    mime_type TEXT NOT NULL,
    byte_size INTEGER NOT NULL,
    content_id TEXT,
    is_inline INTEGER NOT NULL DEFAULT 0,
    ai_summary TEXT,
    replaces_attachment_id TEXT REFERENCES email_attachments(id) ON DELETE SET NULL,
    superseded_by_id TEXT REFERENCES email_attachments(id) ON DELETE SET NULL,
    created_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_email_attachments_email
    ON email_attachments(email_id);
CREATE INDEX IF NOT EXISTS idx_email_attachments_sha256
    ON email_attachments(sha256);

CREATE TABLE IF NOT EXISTS outbound_queue (
    id TEXT PRIMARY KEY NOT NULL,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    account_id TEXT NOT NULL REFERENCES email_accounts(id) ON DELETE CASCADE,
    mode TEXT NOT NULL CHECK(mode IN ('send', 'reply', 'reply_all', 'forward')),
    in_reply_to_email_id TEXT REFERENCES emails(id) ON DELETE SET NULL,
    to_json TEXT NOT NULL,
    cc_json TEXT NOT NULL DEFAULT '[]',
    bcc_json TEXT NOT NULL DEFAULT '[]',
    subject TEXT NOT NULL,
    body_markdown TEXT NOT NULL,
    body_html TEXT NOT NULL,
    attachments_json TEXT NOT NULL DEFAULT '[]',
    status TEXT NOT NULL CHECK(status IN ('queued_undo', 'sending', 'sent', 'cancelled', 'failed')),
    send_after_at TEXT NOT NULL,
    sent_at TEXT,
    error_message TEXT,
    created_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_outbound_queue_status_send_after
    ON outbound_queue(status, send_after_at);
CREATE INDEX IF NOT EXISTS idx_outbound_queue_user
    ON outbound_queue(user_id, created_at DESC);

CREATE TABLE IF NOT EXISTS action_items (
    id TEXT PRIMARY KEY NOT NULL,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    -- Polymorphic source extensibility (Microsoft Teams deferred; currently 'email')
    source_type TEXT NOT NULL DEFAULT 'email',
    source_id TEXT NOT NULL,
    account_id TEXT REFERENCES email_accounts(id) ON DELETE CASCADE,
    kind TEXT NOT NULL CHECK(kind IN ('inbound', 'commitment', 'follow_up')),
    title TEXT NOT NULL,
    details TEXT,
    assignee TEXT,
    priority TEXT NOT NULL DEFAULT 'medium' CHECK(priority IN ('low', 'medium', 'high')),
    status TEXT NOT NULL DEFAULT 'todo' CHECK(status IN ('todo', 'done', 'snoozed')),
    snooze_until TEXT,
    deadline_at TEXT,
    completed_at TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_action_items_user_status
    ON action_items(user_id, status, kind);
CREATE INDEX IF NOT EXISTS idx_action_items_source
    ON action_items(source_type, source_id);

CREATE TABLE IF NOT EXISTS sla_reminders (
    id TEXT PRIMARY KEY NOT NULL,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    action_item_id TEXT REFERENCES action_items(id) ON DELETE CASCADE,
    email_id TEXT REFERENCES emails(id) ON DELETE CASCADE,
    remind_at TEXT NOT NULL,
    escalated INTEGER NOT NULL DEFAULT 0,
    fired_at TEXT,
    created_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_sla_reminders_pending
    ON sla_reminders(fired_at, remind_at);
