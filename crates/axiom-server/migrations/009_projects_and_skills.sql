CREATE TABLE IF NOT EXISTS projects (
    id TEXT PRIMARY KEY NOT NULL,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    description TEXT NOT NULL DEFAULT '',
    living_brief TEXT NOT NULL DEFAULT '',
    status TEXT NOT NULL DEFAULT 'active' CHECK(status IN ('suggested', 'active', 'paused', 'completed', 'archived')),
    review_status TEXT NOT NULL DEFAULT 'approved' CHECK(review_status IN ('needs_review', 'approved')),
    confidence REAL NOT NULL DEFAULT 1.0,
    ai_rationale TEXT NOT NULL DEFAULT '',
    color TEXT NOT NULL DEFAULT '#6366f1',
    created_by TEXT NOT NULL DEFAULT 'user' CHECK(created_by IN ('user', 'ai')),
    last_activity_at TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_projects_user_status_activity
    ON projects(user_id, status, last_activity_at DESC);
CREATE INDEX IF NOT EXISTS idx_projects_user_review
    ON projects(user_id, review_status);

CREATE TABLE IF NOT EXISTS project_subtasks (
    id TEXT PRIMARY KEY NOT NULL,
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    title TEXT NOT NULL,
    kind TEXT NOT NULL DEFAULT 'deliverable' CHECK(kind IN ('deliverable', 'workstream')),
    status TEXT NOT NULL DEFAULT 'active' CHECK(status IN ('suggested', 'active', 'waiting', 'done', 'archived')),
    review_status TEXT NOT NULL DEFAULT 'approved' CHECK(review_status IN ('needs_review', 'approved')),
    priority TEXT NOT NULL DEFAULT 'medium' CHECK(priority IN ('low', 'medium', 'high')),
    deadline_at TEXT,
    living_summary TEXT NOT NULL DEFAULT '',
    next_step TEXT NOT NULL DEFAULT '',
    confidence REAL NOT NULL DEFAULT 1.0,
    ai_rationale TEXT NOT NULL DEFAULT '',
    sort_order INTEGER NOT NULL DEFAULT 0,
    created_by TEXT NOT NULL DEFAULT 'user' CHECK(created_by IN ('user', 'ai')),
    last_activity_at TEXT NOT NULL,
    completed_at TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_project_subtasks_proj_status_sort
    ON project_subtasks(project_id, status, sort_order ASC);
CREATE INDEX IF NOT EXISTS idx_project_subtasks_user_review
    ON project_subtasks(user_id, review_status);
CREATE INDEX IF NOT EXISTS idx_project_subtasks_user_status_deadline
    ON project_subtasks(user_id, status, deadline_at);

CREATE TABLE IF NOT EXISTS project_email_links (
    id TEXT PRIMARY KEY NOT NULL,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    subtask_id TEXT REFERENCES project_subtasks(id) ON DELETE SET NULL,
    email_id TEXT NOT NULL REFERENCES emails(id) ON DELETE CASCADE,
    thread_id TEXT NOT NULL REFERENCES email_threads(id) ON DELETE CASCADE,
    link_source TEXT NOT NULL CHECK(link_source IN ('ai_auto', 'ai_bootstrap', 'user')),
    review_status TEXT NOT NULL DEFAULT 'needs_review' CHECK(review_status IN ('needs_review', 'approved', 'rejected')),
    confidence REAL NOT NULL DEFAULT 0.0,
    rationale TEXT NOT NULL DEFAULT '',
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    UNIQUE(user_id, project_id, email_id)
);

CREATE INDEX IF NOT EXISTS idx_project_email_links_proj_sub_rev
    ON project_email_links(user_id, project_id, subtask_id, review_status);
CREATE INDEX IF NOT EXISTS idx_project_email_links_user_email
    ON project_email_links(user_id, email_id);
CREATE INDEX IF NOT EXISTS idx_project_email_links_user_thread
    ON project_email_links(user_id, thread_id);
CREATE INDEX IF NOT EXISTS idx_project_email_links_user_review
    ON project_email_links(user_id, review_status);

CREATE TABLE IF NOT EXISTS project_stakeholders (
    id TEXT PRIMARY KEY NOT NULL,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    email_address TEXT NOT NULL,
    display_name TEXT NOT NULL DEFAULT '',
    organization TEXT NOT NULL DEFAULT '',
    role_label TEXT NOT NULL DEFAULT '',
    notes TEXT NOT NULL DEFAULT '',
    reference_thread_id TEXT REFERENCES email_threads(id) ON DELETE SET NULL,
    source TEXT NOT NULL DEFAULT 'ai' CHECK(source IN ('ai', 'user')),
    review_status TEXT NOT NULL DEFAULT 'needs_review' CHECK(review_status IN ('needs_review', 'approved')),
    confidence REAL NOT NULL DEFAULT 0.0,
    last_seen_at TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    UNIQUE(user_id, project_id, email_address)
);

CREATE INDEX IF NOT EXISTS idx_project_stakeholders_user_proj
    ON project_stakeholders(user_id, project_id);
CREATE INDEX IF NOT EXISTS idx_project_stakeholders_user_email
    ON project_stakeholders(user_id, email_address);

CREATE TABLE IF NOT EXISTS project_memory_facts (
    id TEXT PRIMARY KEY NOT NULL,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    project_id TEXT REFERENCES projects(id) ON DELETE CASCADE,
    subtask_id TEXT REFERENCES project_subtasks(id) ON DELETE SET NULL,
    fact_type TEXT NOT NULL CHECK(fact_type IN ('routing_positive', 'routing_negative', 'terminology', 'decision', 'stakeholder_rule', 'user_preference')),
    pattern_summary TEXT NOT NULL,
    structured_json TEXT NOT NULL DEFAULT '{}',
    weight REAL NOT NULL DEFAULT 1.0,
    created_from TEXT NOT NULL CHECK(created_from IN ('review_approve', 'review_move', 'review_merge', 'review_reject', 'review_rename', 'user_manual', 'chat')),
    is_active INTEGER NOT NULL DEFAULT 1,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_project_memory_facts_user_active_proj
    ON project_memory_facts(user_id, is_active, project_id);
CREATE INDEX IF NOT EXISTS idx_project_memory_facts_user_type
    ON project_memory_facts(user_id, fact_type);

CREATE TABLE IF NOT EXISTS project_skills (
    id TEXT PRIMARY KEY NOT NULL,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    project_id TEXT REFERENCES projects(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    description TEXT NOT NULL DEFAULT '',
    trigger_criteria TEXT NOT NULL,
    action_type TEXT NOT NULL CHECK(action_type IN ('draft_email', 'update_subtask', 'create_subtask', 'flag_review')),
    target_role_hint TEXT,
    action_instructions TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'suggested' CHECK(status IN ('suggested', 'active', 'disabled')),
    review_status TEXT NOT NULL DEFAULT 'needs_review' CHECK(review_status IN ('needs_review', 'approved')),
    min_confidence REAL NOT NULL DEFAULT 0.65,
    times_triggered INTEGER NOT NULL DEFAULT 0,
    times_approved INTEGER NOT NULL DEFAULT 0,
    times_rejected INTEGER NOT NULL DEFAULT 0,
    created_by TEXT NOT NULL DEFAULT 'user' CHECK(created_by IN ('user', 'ai', 'chat')),
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_project_skills_user_proj_status
    ON project_skills(user_id, project_id, status);
CREATE INDEX IF NOT EXISTS idx_project_skills_user_review
    ON project_skills(user_id, review_status);

CREATE TABLE IF NOT EXISTS project_proposals (
    id TEXT PRIMARY KEY NOT NULL,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    subtask_id TEXT REFERENCES project_subtasks(id) ON DELETE SET NULL,
    skill_id TEXT REFERENCES project_skills(id) ON DELETE SET NULL,
    trigger_email_id TEXT REFERENCES emails(id) ON DELETE SET NULL,
    proposal_type TEXT NOT NULL CHECK(proposal_type IN ('subtask_update', 'project_brief_update', 'draft_email', 'skill_update', 'alert')),
    title TEXT NOT NULL,
    rationale TEXT NOT NULL DEFAULT '',
    confidence REAL NOT NULL DEFAULT 0.0,
    payload_json TEXT NOT NULL DEFAULT '{}',
    status TEXT NOT NULL DEFAULT 'needs_review' CHECK(status IN ('needs_review', 'approved', 'executed', 'dismissed')),
    executed_ref TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_project_proposals_user_status_created
    ON project_proposals(user_id, status, created_at DESC);
CREATE INDEX IF NOT EXISTS idx_project_proposals_user_proj_status
    ON project_proposals(user_id, project_id, status);

ALTER TABLE chat_sessions ADD COLUMN project_scope_id TEXT REFERENCES projects(id) ON DELETE SET NULL;

CREATE INDEX IF NOT EXISTS idx_chat_sessions_user_project_scope
    ON chat_sessions(user_id, project_scope_id);
