use axiom_server::db::{now_iso, DbPool};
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
    assert_eq!(mig_count, 8);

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
