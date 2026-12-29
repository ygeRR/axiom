use axiom_server::db::{now_iso, DbPool};
use axiom_server::services::settings::SettingsService;
use rusqlite::{params, OptionalExtension};

#[test]
fn test_migrations_001_to_005_idempotency_and_pragmas() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("sqlite.db");

    let pool = DbPool::new(&db_path).expect("initial DbPool::new");
    let conn = pool.connect().expect("connect");

    let journal_mode: String = conn
        .query_row("PRAGMA journal_mode;", [], |r| r.get(0))
        .expect("journal_mode");
    assert_eq!(journal_mode.to_ascii_lowercase(), "wal");

    let foreign_keys: i64 = conn
        .query_row("PRAGMA foreign_keys;", [], |r| r.get(0))
        .expect("foreign_keys");
    assert_eq!(foreign_keys, 1);

    let synchronous: i64 = conn
        .query_row("PRAGMA synchronous;", [], |r| r.get(0))
        .expect("synchronous");
    assert_eq!(synchronous, 1); // NORMAL = 1

    let mut stmt = conn
        .prepare("SELECT version, name FROM schema_migrations ORDER BY version ASC")
        .expect("prepare migrations");
    let rows: Vec<(i64, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(
        rows,
        vec![
            (1, "001_core_identity".to_string()),
            (2, "002_providers_and_channels".to_string()),
            (3, "003_accounts_and_crm".to_string()),
            (4, "004_emails_attachments_actions".to_string()),
            (5, "005_rag_and_chat".to_string()),
            (6, "006_agy_cli_and_thinking_effort".to_string()),
            (7, "007_personal_assistant".to_string()),
            (8, "008_calendar_events".to_string()),
            (9, "009_projects_and_skills".to_string()),
            (10, "010_project_discovery_state".to_string()),
            (11, "011_user_cas_overlays".to_string()),
        ]
    );

    // Seed a user row and re-run migrations twice to verify idempotency
    let ts = now_iso();
    conn.execute(
        "INSERT INTO users (id, username, display_name, role, password_hash, settings_json, created_at, updated_at)
         VALUES ('u1', 'alice', 'Alice', 'admin', 'hash', '{}', ?1, ?1)",
        params![ts],
    )
    .expect("seed user");
    drop(stmt);
    drop(conn);

    let pool2 = DbPool::new(&db_path).expect("second DbPool::new");
    pool2.run_migrations().expect("third run_migrations");

    let conn2 = pool2.connect().expect("connect2");
    let mig_count: i64 = conn2
        .query_row("SELECT COUNT(*) FROM schema_migrations", [], |r| r.get(0))
        .unwrap();
    assert_eq!(mig_count, 11);

    let username: String = conn2
        .query_row("SELECT username FROM users WHERE id = 'u1'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(username, "alice");
}

#[test]
fn test_fk_cascade_delete_integrity_full_graph() {
    let dir = tempfile::tempdir().expect("tempdir");
    let pool = DbPool::new(dir.path().join("sqlite.db")).expect("DbPool::new");
    let conn = pool.connect().expect("connect");
    let ts = now_iso();

    // Verify FK rejects nonexistent user_id
    let fk_err = conn.execute(
        "INSERT INTO email_accounts (id, user_id, provider_type, email_address, display_name, credentials_enc, created_at, updated_at)
         VALUES ('acc_bad', 'nonexistent', 'imap', 'bad@example.com', 'Bad', 'enc', ?1, ?1)",
        params![ts],
    );
    assert!(fk_err.is_err(), "FK constraint must reject nonexistent user_id");

    // Seed shared CAS blob
    conn.execute(
        "INSERT INTO cas_blobs (sha256, storage_key, byte_size, mime_type, created_at, updated_at)
         VALUES ('deadbeef', 'de/ad/deadbeef.pdf', 123, 'application/pdf', ?1, ?1)",
        params![ts],
    )
    .unwrap();

    // Seed full dependent graph for User A and User B
    for suffix in ["a", "b"] {
        let uid = format!("user_{suffix}");
        let uname = format!("user_{suffix}");
        let prov_id = format!("prov_{suffix}");
        let chan_id = format!("chan_{suffix}");
        let acc_id = format!("acc_{suffix}");
        let contact_id = format!("contact_{suffix}");
        let rule_id = format!("rule_{suffix}");
        let tpl_id = format!("tpl_{suffix}");
        let thread_id = format!("thread_{suffix}");
        let email_id = format!("email_{suffix}");
        let att_id_1 = format!("att1_{suffix}");
        let att_id_2 = format!("att2_{suffix}");
        let out_id = format!("out_{suffix}");
        let act_id = format!("act_{suffix}");
        let sla_id = format!("sla_{suffix}");
        let chunk_id = format!("chunk_{suffix}");
        let chat_id = format!("chat_{suffix}");
        let msg_id = format!("msg_{suffix}");
        let job_id = format!("job_{suffix}");
        let sess_id = format!("sess_{suffix}");
        let audit_id = format!("audit_{suffix}");

        conn.execute(
            "INSERT INTO users (id, username, display_name, role, password_hash, created_at, updated_at)
             VALUES (?1, ?2, ?2, 'member', 'hash', ?3, ?3)",
            params![uid, uname, ts],
        ).unwrap();

        conn.execute(
            "INSERT INTO user_sessions (id, user_id, refresh_token_hash, expires_at, last_used_at, created_at)
             VALUES (?1, ?2, ?1, '2099-01-01T00:00:00Z', ?3, ?3)",
            params![sess_id, uid, ts],
        ).unwrap();

        conn.execute(
            "INSERT INTO user_settings (user_id, key, value_json, updated_at)
             VALUES (?1, 'theme', '\"dark\"', ?2)",
            params![uid, ts],
        ).unwrap();

        conn.execute(
            "INSERT INTO audit_logs (id, user_id, action, entity_type, entity_id, details_json, created_at)
             VALUES (?1, ?2, 'TEST', 'user', ?2, '{}', ?3)",
            params![audit_id, uid, ts],
        ).unwrap();

        conn.execute(
            "INSERT INTO llm_providers (id, user_id, name, provider_kind, base_url, chat_model, created_at, updated_at)
             VALUES (?1, ?2, 'Ollama', 'ollama', 'http://127.0.0.1:11434', 'qwen2.5:14b', ?3, ?3)",
            params![prov_id, uid, ts],
        ).unwrap();

        conn.execute(
            "INSERT INTO notification_channels (id, user_id, kind, name, config_enc, created_at)
             VALUES (?1, ?2, 'telegram', 'Ops', 'enc', ?3)",
            params![chan_id, uid, ts],
        ).unwrap();

        conn.execute(
            "INSERT INTO email_accounts (id, user_id, provider_type, email_address, display_name, credentials_enc, llm_provider_id, created_at, updated_at)
             VALUES (?1, ?2, 'imap', ?3, 'Work', 'enc', ?4, ?5, ?5)",
            params![acc_id, uid, format!("{suffix}@example.com"), prov_id, ts],
        ).unwrap();

        conn.execute(
            "INSERT INTO contacts (id, user_id, account_id, email_address, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![contact_id, uid, acc_id, format!("peer_{suffix}@example.com"), ts],
        ).unwrap();

        conn.execute(
            "INSERT INTO filter_rules (id, user_id, account_id, condition_type, condition_value, action_type, created_at)
             VALUES (?1, ?2, ?3, 'from_contains', 'newsletter', 'archive', ?4)",
            params![rule_id, uid, acc_id, ts],
        ).unwrap();

        conn.execute(
            "INSERT INTO email_templates (id, user_id, account_id, name, subject, body_markdown, created_at, updated_at)
             VALUES (?1, ?2, ?3, 'Ack', 'Re:', 'Thanks', ?4, ?4)",
            params![tpl_id, uid, acc_id, ts],
        ).unwrap();

        conn.execute(
            "INSERT INTO email_threads (id, user_id, account_id, subject, latest_received_at, updated_at)
             VALUES (?1, ?2, ?3, 'Invoice', ?4, ?4)",
            params![thread_id, uid, acc_id, ts],
        ).unwrap();

        conn.execute(
            "INSERT INTO emails (id, user_id, account_id, thread_id, provider_message_id, from_address, subject, received_at, created_at)
             VALUES (?1, ?2, ?3, ?4, ?1, 'sender@example.com', 'Invoice', ?5, ?5)",
            params![email_id, uid, acc_id, thread_id, ts],
        ).unwrap();

        conn.execute(
            "INSERT INTO email_attachments (id, email_id, user_id, sha256, original_filename, mime_type, byte_size, created_at)
             VALUES (?1, ?2, ?3, 'deadbeef', 'doc.pdf', 'application/pdf', 123, ?4)",
            params![att_id_1, email_id, uid, ts],
        ).unwrap();

        conn.execute(
            "INSERT INTO email_attachments (id, email_id, user_id, sha256, original_filename, mime_type, byte_size, replaces_attachment_id, created_at)
             VALUES (?1, ?2, ?3, 'deadbeef', 'doc_v2.pdf', 'application/pdf', 123, ?4, ?5)",
            params![att_id_2, email_id, uid, att_id_1, ts],
        ).unwrap();

        conn.execute(
            "INSERT INTO outbound_queue (id, user_id, account_id, mode, in_reply_to_email_id, to_json, subject, body_markdown, body_html, status, send_after_at, created_at)
             VALUES (?1, ?2, ?3, 'reply', ?4, '[\"a@b.com\"]', 'Re:', 'Hi', '<p>Hi</p>', 'queued_undo', ?5, ?5)",
            params![out_id, uid, acc_id, email_id, ts],
        ).unwrap();

        conn.execute(
            "INSERT INTO action_items (id, user_id, source_type, source_id, account_id, kind, title, created_at, updated_at)
             VALUES (?1, ?2, 'email', ?3, ?4, 'inbound', 'Pay invoice', ?5, ?5)",
            params![act_id, uid, email_id, acc_id, ts],
        ).unwrap();

        conn.execute(
            "INSERT INTO sla_reminders (id, user_id, action_item_id, email_id, remind_at, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
            params![sla_id, uid, act_id, email_id, ts],
        ).unwrap();

        conn.execute(
            "INSERT INTO rag_chunks (id, user_id, account_id, source_type, source_id, email_id, chunk_index, title, sender, received_at, content_text, embedding_model, vector_dim, vector_f32_le, norm, created_at)
             VALUES (?1, ?2, ?3, 'email', ?4, ?4, 0, 'Invoice', 'sender@example.com', ?5, ?6, 'bge-m3', 4, X'0000803F000000000000000000000000', 1.0, ?5)",
            params![chunk_id, uid, acc_id, email_id, ts, format!("UniqueToken_{suffix} invoice content")],
        ).unwrap();

        conn.execute(
            "INSERT INTO chat_sessions (id, user_id, title, account_scope_id, created_at, updated_at)
             VALUES (?1, ?2, 'Session', ?3, ?4, ?4)",
            params![chat_id, uid, acc_id, ts],
        ).unwrap();

        conn.execute(
            "INSERT INTO chat_messages (id, session_id, user_id, role, content, created_at)
             VALUES (?1, ?2, ?3, 'user', 'Hello', ?4)",
            params![msg_id, chat_id, uid, ts],
        ).unwrap();

        conn.execute(
            "INSERT INTO background_jobs (id, user_id, job_type, payload_json, status, run_after_at, created_at, updated_at)
             VALUES (?1, ?2, 'sync', '{}', 'queued', ?3, ?3, ?3)",
            params![job_id, uid, ts],
        ).unwrap();

        conn.execute(
            "INSERT INTO daily_plans (user_id, plan_date, executive_summary, blocks_json, sent_via_channels, generated_at)
             VALUES (?1, '2026-12-07', 'Summary', '[]', 0, ?2)",
            params![uid, ts],
        ).unwrap();

        conn.execute(
            "INSERT INTO calendar_events (id, user_id, account_id, email_id, ics_uid, title, start_at, status, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 'Team Sync', ?6, 'confirmed', ?6, ?6)",
            params![format!("cal_{suffix}"), uid, acc_id, email_id, format!("ics_{suffix}@example.com"), ts],
        ).unwrap();

        conn.execute(
            "INSERT INTO project_discovery_evaluated (user_id, email_id, evaluated_at)
             VALUES (?1, ?2, ?3)",
            params![uid, email_id, ts],
        ).unwrap();
    }

    // Test 1: Delete User A's email_account
    conn.execute("DELETE FROM email_accounts WHERE id = 'acc_a'", []).unwrap();

    for table in [
        "email_threads",
        "emails",
        "email_attachments",
        "outbound_queue",
        "action_items",
        "sla_reminders",
        "rag_chunks",
        "filter_rules",
        "calendar_events",
        "project_discovery_evaluated",
    ] {
        let cnt: i64 = conn
            .query_row(
                &format!("SELECT COUNT(*) FROM {table} WHERE user_id = 'user_a'"),
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(cnt, 0, "Expected 0 rows for user_a in {table} after account delete");
    }

    let fts_a: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM rag_chunks_fts WHERE rag_chunks_fts MATCH 'UniqueToken_a'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(fts_a, 0, "FTS5 trigger must remove user_a chunks on cascade");

    // SET NULL tables preserved for user_a
    let contact_acc: Option<String> = conn
        .query_row("SELECT account_id FROM contacts WHERE id = 'contact_a'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(contact_acc, None);
    let tpl_acc: Option<String> = conn
        .query_row("SELECT account_id FROM email_templates WHERE id = 'tpl_a'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(tpl_acc, None);
    let chat_acc: Option<String> = conn
        .query_row("SELECT account_scope_id FROM chat_sessions WHERE id = 'chat_a'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(chat_acc, None);

    // Test 2: Delete User A
    conn.execute("DELETE FROM users WHERE id = 'user_a'", []).unwrap();

    for table in [
        "user_sessions",
        "user_settings",
        "llm_providers",
        "notification_channels",
        "email_accounts",
        "contacts",
        "filter_rules",
        "email_templates",
        "email_threads",
        "emails",
        "email_attachments",
        "outbound_queue",
        "action_items",
        "sla_reminders",
        "rag_chunks",
        "chat_sessions",
        "chat_messages",
        "background_jobs",
        "daily_plans",
        "calendar_events",
        "project_discovery_evaluated",
    ] {
        let cnt: i64 = conn
            .query_row(
                &format!("SELECT COUNT(*) FROM {table} WHERE user_id = 'user_a'"),
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(cnt, 0, "Expected 0 rows for user_a in {table} after user delete");
    }

    // audit_logs row preserved with user_id = NULL
    let audit_uid: Option<Option<String>> = conn
        .query_row(
            "SELECT user_id FROM audit_logs WHERE id = 'audit_a'",
            [],
            |r| r.get(0),
        )
        .optional()
        .unwrap();
    assert_eq!(audit_uid, Some(None));

    // Shared cas_blobs preserved
    let blob_cnt: i64 = conn
        .query_row("SELECT COUNT(*) FROM cas_blobs WHERE sha256 = 'deadbeef'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(blob_cnt, 1);

    // User B completely untouched
    let b_emails: i64 = conn
        .query_row("SELECT COUNT(*) FROM emails WHERE user_id = 'user_b'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(b_emails, 1);
    let fts_b: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM rag_chunks_fts WHERE rag_chunks_fts MATCH 'UniqueToken_b'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(fts_b, 1);
}

#[test]
fn test_fts5_turkish_diacritic_triggers_and_polymorphic_extensibility() {
    let dir = tempfile::tempdir().expect("tempdir");
    let pool = DbPool::new(dir.path().join("sqlite.db")).expect("DbPool::new");
    let conn = pool.connect().expect("connect");
    let ts = now_iso();

    conn.execute(
        "INSERT INTO users (id, username, display_name, role, password_hash, created_at, updated_at)
         VALUES ('u1', 'turk', 'Türk', 'admin', 'hash', ?1, ?1)",
        params![ts],
    ).unwrap();
    conn.execute(
        "INSERT INTO email_accounts (id, user_id, provider_type, email_address, display_name, credentials_enc, created_at, updated_at)
         VALUES ('acc1', 'u1', 'imap', 't@example.com', 'T', 'enc', ?1, ?1)",
        params![ts],
    ).unwrap();
    conn.execute(
        "INSERT INTO email_threads (id, user_id, account_id, subject, latest_received_at, updated_at)
         VALUES ('th1', 'u1', 'acc1', 'S', ?1, ?1)",
        params![ts],
    ).unwrap();
    conn.execute(
        "INSERT INTO emails (id, user_id, account_id, thread_id, provider_message_id, from_address, subject, received_at, created_at)
         VALUES ('em1', 'u1', 'acc1', 'th1', 'pm1', 'a@b.com', 'S', ?1, ?1)",
        params![ts],
    ).unwrap();

    conn.execute(
        "INSERT INTO rag_chunks (id, user_id, account_id, source_type, source_id, email_id, chunk_index, title, sender, received_at, content_text, embedding_model, vector_dim, vector_f32_le, norm, created_at)
         VALUES ('c1', 'u1', 'acc1', 'email', 'em1', 'em1', 0, 'Başlık', 'a@b.com', ?1, 'İstanbul Şubesi Ödeme', 'bge-m3', 4, X'0000803F000000000000000000000000', 1.0, ?1)",
        params![ts],
    ).unwrap();

    let hit_istanbul: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM rag_chunks_fts WHERE rag_chunks_fts MATCH 'istanbul'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(hit_istanbul, 1);

    // Update triggers FTS update
    conn.execute(
        "UPDATE rag_chunks SET content_text = 'Ankara Merkez Fatura' WHERE id = 'c1'",
        [],
    )
    .unwrap();
    let old_hit: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM rag_chunks_fts WHERE rag_chunks_fts MATCH 'istanbul'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(old_hit, 0);
    let new_hit: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM rag_chunks_fts WHERE rag_chunks_fts MATCH 'ankara'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(new_hit, 1);

    // Delete triggers FTS cleanup
    conn.execute("DELETE FROM rag_chunks WHERE id = 'c1'", []).unwrap();
    let after_del: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM rag_chunks_fts WHERE rag_chunks_fts MATCH 'ankara'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(after_del, 0);

    // Polymorphic source_type without email account
    conn.execute(
        "INSERT INTO action_items (id, user_id, source_type, source_id, account_id, kind, title, created_at, updated_at)
         VALUES ('poly1', 'u1', 'future_channel', 'ext_1', NULL, 'inbound', 'Follow up', ?1, ?1)",
        params![ts],
    )
    .unwrap();
    let poly_src: String = conn
        .query_row(
            "SELECT source_type FROM action_items WHERE id = 'poly1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(poly_src, "future_channel");
}

#[test]
fn test_migration_009_projects_tables_constraints_and_cascades() {
    let dir = tempfile::tempdir().expect("tempdir");
    let pool = DbPool::new(dir.path().join("sqlite.db")).expect("DbPool::new");
    let conn = pool.connect().expect("connect");
    let ts = now_iso();

    // Verify all 7 new tables exist
    for table in [
        "projects",
        "project_subtasks",
        "project_email_links",
        "project_stakeholders",
        "project_memory_facts",
        "project_skills",
        "project_proposals",
    ] {
        let exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
                params![table],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(exists, 1, "Table {table} must exist after migration 009");
    }

    // Verify chat_sessions.project_scope_id exists
    let has_project_scope_id: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM pragma_table_info('chat_sessions') WHERE name = 'project_scope_id'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        has_project_scope_id, 1,
        "chat_sessions.project_scope_id column must exist"
    );

    // Seed prerequisite user, account, threads, emails
    conn.execute(
        "INSERT INTO users (id, username, display_name, role, password_hash, created_at, updated_at)
         VALUES ('u1', 'alice', 'Alice', 'admin', 'hash', ?1, ?1)",
        params![ts],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO email_accounts (id, user_id, provider_type, email_address, display_name, credentials_enc, created_at, updated_at)
         VALUES ('acc1', 'u1', 'imap', 'alice@example.com', 'Alice', 'enc', ?1, ?1)",
        params![ts],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO email_threads (id, user_id, account_id, subject, latest_received_at, updated_at)
         VALUES ('th1', 'u1', 'acc1', 'Criterion RT1', ?1, ?1)",
        params![ts],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO emails (id, user_id, account_id, thread_id, provider_message_id, from_address, subject, received_at, created_at)
         VALUES ('em1', 'u1', 'acc1', 'th1', 'pm1', 'vendor@agency.com', 'Criterion RT1', ?1, ?1)",
        params![ts],
    )
    .unwrap();

    // Seed valid Project A + Project B (B verifies isolation during A delete)
    for pid in ["proj_a", "proj_b"] {
        conn.execute(
            "INSERT INTO projects (id, user_id, name, last_activity_at, created_at, updated_at)
             VALUES (?1, 'u1', ?1, ?2, ?2, ?2)",
            params![pid, ts],
        )
        .unwrap();
    }

    // Seed valid rows across all dependent tables for proj_a
    conn.execute(
        "INSERT INTO project_subtasks (id, project_id, user_id, title, kind, status, review_status, priority, created_by, last_activity_at, created_at, updated_at)
         VALUES ('sub_a', 'proj_a', 'u1', 'Deliverable 1', 'deliverable', 'active', 'approved', 'high', 'user', ?1, ?1, ?1)",
        params![ts],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO project_email_links (id, user_id, project_id, subtask_id, email_id, thread_id, link_source, review_status, confidence, created_at, updated_at)
         VALUES ('link_a', 'u1', 'proj_a', 'sub_a', 'em1', 'th1', 'ai_auto', 'needs_review', 0.91, ?1, ?1)",
        params![ts],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO project_stakeholders (id, user_id, project_id, email_address, display_name, role_label, reference_thread_id, source, review_status, confidence, last_seen_at, created_at, updated_at)
         VALUES ('st_a', 'u1', 'proj_a', 'vendor@agency.com', 'Vendor', 'Event Service Provider', 'th1', 'ai', 'needs_review', 0.88, ?1, ?1, ?1)",
        params![ts],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO project_memory_facts (id, user_id, project_id, subtask_id, fact_type, pattern_summary, created_from, created_at, updated_at)
         VALUES ('mem_a', 'u1', 'proj_a', 'sub_a', 'routing_positive', 'Vendor belongs to proj_a', 'review_approve', ?1, ?1)",
        params![ts],
    )
    .unwrap();
    // Global memory fact (project_id IS NULL) should survive project delete
    conn.execute(
        "INSERT INTO project_memory_facts (id, user_id, project_id, subtask_id, fact_type, pattern_summary, created_from, created_at, updated_at)
         VALUES ('mem_global', 'u1', NULL, NULL, 'user_preference', 'Prefer concise summaries', 'user_manual', ?1, ?1)",
        params![ts],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO project_skills (id, user_id, project_id, name, trigger_criteria, action_type, action_instructions, status, review_status, created_by, created_at, updated_at)
         VALUES ('skill_a', 'u1', 'proj_a', 'RT1 Notify', 'Participant changes', 'draft_email', 'Draft vendor update', 'active', 'approved', 'user', ?1, ?1)",
        params![ts],
    )
    .unwrap();
    // Global skill (project_id IS NULL) should survive project delete
    conn.execute(
        "INSERT INTO project_skills (id, user_id, project_id, name, trigger_criteria, action_type, action_instructions, created_at, updated_at)
         VALUES ('skill_global', 'u1', NULL, 'Global Escalate', 'Urgent VIP request', 'flag_review', 'Flag for review', ?1, ?1)",
        params![ts],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO project_proposals (id, user_id, project_id, subtask_id, skill_id, trigger_email_id, proposal_type, title, created_at, updated_at)
         VALUES ('prop_a', 'u1', 'proj_a', 'sub_a', 'skill_a', 'em1', 'draft_email', 'Notify Event Service Provider', ?1, ?1)",
        params![ts],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO chat_sessions (id, user_id, title, project_scope_id, created_at, updated_at)
         VALUES ('chat_proj_a', 'u1', 'Project Chat', 'proj_a', ?1, ?1)",
        params![ts],
    )
    .unwrap();

    // Verify CHECK constraints reject invalid values
    assert!(
        conn.execute(
            "INSERT INTO projects (id, user_id, name, status, last_activity_at, created_at, updated_at)
             VALUES ('bad_p_status', 'u1', 'Bad', 'bogus', ?1, ?1, ?1)",
            params![ts],
        )
        .is_err(),
        "projects.status CHECK must reject 'bogus'"
    );
    assert!(
        conn.execute(
            "INSERT INTO projects (id, user_id, name, review_status, last_activity_at, created_at, updated_at)
             VALUES ('bad_p_rev', 'u1', 'Bad', 'rejected', ?1, ?1, ?1)",
            params![ts],
        )
        .is_err(),
        "projects.review_status CHECK must reject 'rejected'"
    );
    assert!(
        conn.execute(
            "INSERT INTO project_subtasks (id, project_id, user_id, title, kind, last_activity_at, created_at, updated_at)
             VALUES ('bad_sub_kind', 'proj_a', 'u1', 'Bad', 'milestone', ?1, ?1, ?1)",
            params![ts],
        )
        .is_err(),
        "project_subtasks.kind CHECK must reject 'milestone'"
    );
    assert!(
        conn.execute(
            "INSERT INTO project_subtasks (id, project_id, user_id, title, status, last_activity_at, created_at, updated_at)
             VALUES ('bad_sub_status', 'proj_a', 'u1', 'Bad', 'bogus', ?1, ?1, ?1)",
            params![ts],
        )
        .is_err(),
        "project_subtasks.status CHECK must reject 'bogus'"
    );
    assert!(
        conn.execute(
            "INSERT INTO project_email_links (id, user_id, project_id, email_id, thread_id, link_source, review_status, created_at, updated_at)
             VALUES ('bad_link_rev', 'u1', 'proj_b', 'em1', 'th1', 'user', 'bogus', ?1, ?1)",
            params![ts],
        )
        .is_err(),
        "project_email_links.review_status CHECK must reject 'bogus'"
    );
    assert!(
        conn.execute(
            "INSERT INTO project_memory_facts (id, user_id, project_id, fact_type, pattern_summary, created_from, created_at, updated_at)
             VALUES ('bad_fact_type', 'u1', 'proj_a', 'bogus_fact', 'x', 'user_manual', ?1, ?1)",
            params![ts],
        )
        .is_err(),
        "project_memory_facts.fact_type CHECK must reject 'bogus_fact'"
    );
    assert!(
        conn.execute(
            "INSERT INTO project_skills (id, user_id, project_id, name, trigger_criteria, action_type, action_instructions, created_at, updated_at)
             VALUES ('bad_skill_act', 'u1', 'proj_a', 'Bad', 'x', 'send_now', 'x', ?1, ?1)",
            params![ts],
        )
        .is_err(),
        "project_skills.action_type CHECK must reject 'send_now'"
    );
    assert!(
        conn.execute(
            "INSERT INTO project_email_links (id, user_id, project_id, email_id, thread_id, link_source, review_status, created_at, updated_at)
             VALUES ('bad_link_src', 'u1', 'proj_b', 'em1', 'th1', 'manual', 'needs_review', ?1, ?1)",
            params![ts],
        )
        .is_err(),
        "project_email_links.link_source CHECK must reject 'manual'"
    );
    assert!(
        conn.execute(
            "INSERT INTO project_memory_facts (id, user_id, project_id, fact_type, pattern_summary, created_from, created_at, updated_at)
             VALUES ('bad_mem_from', 'u1', 'proj_a', 'decision', 'x', 'auto_magic', ?1, ?1)",
            params![ts],
        )
        .is_err(),
        "project_memory_facts.created_from CHECK must reject 'auto_magic'"
    );
    assert!(
        conn.execute(
            "INSERT INTO project_subtasks (id, project_id, user_id, title, priority, last_activity_at, created_at, updated_at)
             VALUES ('bad_sub_prio', 'proj_a', 'u1', 'Bad', 'urgent', ?1, ?1, ?1)",
            params![ts],
        )
        .is_err(),
        "project_subtasks.priority CHECK must reject 'urgent'"
    );
    assert!(
        conn.execute(
            "INSERT INTO project_proposals (id, user_id, project_id, proposal_type, title, created_at, updated_at)
             VALUES ('bad_prop_type', 'u1', 'proj_a', 'auto_send', 'Bad', ?1, ?1)",
            params![ts],
        )
        .is_err(),
        "project_proposals.proposal_type CHECK must reject 'auto_send'"
    );
    assert!(
        conn.execute(
            "INSERT INTO project_proposals (id, user_id, project_id, proposal_type, title, status, created_at, updated_at)
             VALUES ('bad_prop_status', 'u1', 'proj_a', 'alert', 'Bad', 'pending', ?1, ?1)",
            params![ts],
        )
        .is_err(),
        "project_proposals.status CHECK must reject 'pending'"
    );

    // Verify ON DELETE SET NULL for optional subtask_id foreign keys
    conn.execute(
        "INSERT INTO project_subtasks (id, project_id, user_id, title, last_activity_at, created_at, updated_at)
         VALUES ('sub_set_null', 'proj_b', 'u1', 'Temp sub', ?1, ?1, ?1)",
        params![ts],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO project_email_links (id, user_id, project_id, subtask_id, email_id, thread_id, link_source, created_at, updated_at)
         VALUES ('link_b', 'u1', 'proj_b', 'sub_set_null', 'em1', 'th1', 'user', ?1, ?1)",
        params![ts],
    )
    .unwrap();
    conn.execute("DELETE FROM project_subtasks WHERE id = 'sub_set_null'", [])
        .unwrap();
    let link_b_subtask: Option<String> = conn
        .query_row(
            "SELECT subtask_id FROM project_email_links WHERE id = 'link_b'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        link_b_subtask, None,
        "Deleting subtask must SET NULL on project_email_links.subtask_id"
    );

    // Verify UNIQUE constraints
    assert!(
        conn.execute(
            "INSERT INTO project_email_links (id, user_id, project_id, email_id, thread_id, link_source, created_at, updated_at)
             VALUES ('dup_link', 'u1', 'proj_a', 'em1', 'th1', 'user', ?1, ?1)",
            params![ts],
        )
        .is_err(),
        "UNIQUE(user_id, project_id, email_id) on project_email_links must reject duplicates"
    );
    assert!(
        conn.execute(
            "INSERT INTO project_stakeholders (id, user_id, project_id, email_address, last_seen_at, created_at, updated_at)
             VALUES ('dup_st', 'u1', 'proj_a', 'vendor@agency.com', ?1, ?1, ?1)",
            params![ts],
        )
        .is_err(),
        "UNIQUE(user_id, project_id, email_address) on project_stakeholders must reject duplicates"
    );

    // Deleting proj_a cascades to all project-scoped tables and sets chat_sessions.project_scope_id = NULL
    conn.execute("DELETE FROM projects WHERE id = 'proj_a'", [])
        .unwrap();

    for table in [
        "project_subtasks",
        "project_email_links",
        "project_stakeholders",
        "project_proposals",
    ] {
        let cnt: i64 = conn
            .query_row(
                &format!("SELECT COUNT(*) FROM {table} WHERE project_id = 'proj_a'"),
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(cnt, 0, "Deleting project must cascade to {table}");
    }
    let mem_a_cnt: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM project_memory_facts WHERE id = 'mem_a'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(mem_a_cnt, 0, "Deleting project must cascade to project_memory_facts");
    let skill_a_cnt: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM project_skills WHERE id = 'skill_a'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(skill_a_cnt, 0, "Deleting project must cascade to project_skills");

    // Global memory/skill (project_id IS NULL) and proj_b preserved
    let global_mem_cnt: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM project_memory_facts WHERE id = 'mem_global'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(global_mem_cnt, 1);
    let global_skill_cnt: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM project_skills WHERE id = 'skill_global'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(global_skill_cnt, 1);

    let proj_b_cnt: i64 = conn
        .query_row("SELECT COUNT(*) FROM projects WHERE id = 'proj_b'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(proj_b_cnt, 1);

    let chat_scope: Option<String> = conn
        .query_row(
            "SELECT project_scope_id FROM chat_sessions WHERE id = 'chat_proj_a'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        chat_scope, None,
        "Deleting project must SET NULL on chat_sessions.project_scope_id"
    );

    // Deleting user cascades to global skills, global memory facts, and remaining projects
    conn.execute("DELETE FROM users WHERE id = 'u1'", []).unwrap();
    for table in ["projects", "project_memory_facts", "project_skills"] {
        let cnt: i64 = conn
            .query_row(
                &format!("SELECT COUNT(*) FROM {table} WHERE user_id = 'u1'"),
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(cnt, 0, "Deleting user must cascade to {table}");
    }
}

#[tokio::test]
async fn test_settings_service_projects_opt_in_flags() {
    let dir = tempfile::tempdir().expect("tempdir");
    let pool = DbPool::new(dir.path().join("sqlite.db")).expect("DbPool::new");
    let ts = now_iso();
    {
        let conn = pool.connect().expect("connect");
        conn.execute(
            "INSERT INTO users (id, username, display_name, role, password_hash, created_at, updated_at)
             VALUES ('u_set', 'bob', 'Bob', 'admin', 'hash', ?1, ?1)",
            params![ts],
        )
        .unwrap();
    }

    let svc = SettingsService::new(pool);
    assert!(!svc.get_enable_projects_auto_learn("u_set").await.unwrap());
    assert!(!svc.get_group_my_day_by_project("u_set").await.unwrap());

    let dto_default = svc.get_user_settings_dto("u_set").await.unwrap();
    assert!(!dto_default.enable_projects_auto_learn);
    assert!(!dto_default.group_my_day_by_project);

    // Reject non-boolean inputs
    assert!(
        svc.update_user_settings("u_set", serde_json::json!({ "enableProjectsAutoLearn": "yes" }))
            .await
            .is_err()
    );
    assert!(
        svc.update_user_settings("u_set", serde_json::json!({ "groupMyDayByProject": 1 }))
            .await
            .is_err()
    );

    // Accept camelCase and snake_case booleans
    svc.update_user_settings(
        "u_set",
        serde_json::json!({
            "enableProjectsAutoLearn": true,
            "group_my_day_by_project": true
        }),
    )
    .await
    .unwrap();

    assert!(svc.get_enable_projects_auto_learn("u_set").await.unwrap());
    assert!(svc.get_group_my_day_by_project("u_set").await.unwrap());
    let dto_updated = svc.get_user_settings_dto("u_set").await.unwrap();
    assert!(dto_updated.enable_projects_auto_learn);
    assert!(dto_updated.group_my_day_by_project);
}
