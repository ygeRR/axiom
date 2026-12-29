use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axum::Router;
use axiom_server::db::now_iso;
use axiom_server::routes::build_app_router;
use axiom_server::state::AppState;
use axiom_shared::ImportBackupResponseDto;
use rusqlite::params;
use serde_json::{json, Value};
use std::io::{Cursor, Write};
use tower::ServiceExt;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

async fn setup_admin_http(app: &Router, username: &str, password: &str) -> (String, String) {
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/setup")
                .header("Content-Type", "application/json")
                .body(Body::from(
                    json!({
                        "username": username,
                        "displayName": username,
                        "password": password,
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(resp.status().is_success(), "setup failed: {}", resp.status());
    let val: Value = serde_json::from_slice(
        &axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    (
        val["accessToken"].as_str().unwrap().to_string(),
        val["user"]["id"].as_str().unwrap().to_string(),
    )
}

async fn login_http(app: &Router, username: &str, password: &str) -> (StatusCode, Value) {
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/login")
                .header("Content-Type", "application/json")
                .body(Body::from(
                    json!({ "username": username, "password": password }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let val = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, val)
}

async fn send_json(
    app: &Router,
    method: &str,
    uri: &str,
    token: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut b = Request::builder()
        .method(method)
        .uri(uri)
        .header("Authorization", format!("Bearer {token}"));
    if body.is_some() {
        b = b.header("Content-Type", "application/json");
    }
    let req = b
        .body(
            body.map(|v| Body::from(v.to_string()))
                .unwrap_or_else(Body::empty),
        )
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let val = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, val)
}

async fn export_backup_bytes(app: &Router, token: &str, body: Value) -> (StatusCode, Vec<u8>) {
    let req = Request::builder()
        .method("POST")
        .uri("/api/backup/export")
        .header("Authorization", format!("Bearer {token}"))
        .header("Content-Type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    if status == StatusCode::OK {
        let ct = resp
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert_eq!(ct, "application/zip");
    }
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    (status, bytes)
}

fn build_multipart_body(boundary: &str, zip_bytes: &[u8], passphrase: Option<&str>) -> Vec<u8> {
    let mut buf = Vec::new();
    write!(
        buf,
        "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"backup.zip\"\r\nContent-Type: application/zip\r\n\r\n"
    )
    .unwrap();
    buf.extend_from_slice(zip_bytes);
    write!(buf, "\r\n").unwrap();
    if let Some(pw) = passphrase {
        write!(
            buf,
            "--{boundary}\r\nContent-Disposition: form-data; name=\"passphrase\"\r\n\r\n{pw}\r\n"
        )
        .unwrap();
    }
    write!(buf, "--{boundary}--\r\n").unwrap();
    buf
}

async fn import_backup_http(
    app: &Router,
    token: &str,
    zip_bytes: &[u8],
    passphrase: Option<&str>,
) -> (StatusCode, Value) {
    let boundary = "----AxiomBackupTestBoundary987654";
    let body_bytes = build_multipart_body(boundary, zip_bytes, passphrase);
    let req = Request::builder()
        .method("POST")
        .uri("/api/backup/import?skipRestart=true")
        .header("Authorization", format!("Bearer {token}"))
        .header(
            "Content-Type",
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(Body::from(body_bytes))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let val = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, val)
}

#[tokio::test]
async fn workspace_backup_export_import_plain_and_passphrase_roundtrip_across_machines_and_security()
{
    // ── Machine A: Populate projects, emails, encrypted credentials, and CAS attachment blob ──
    let dir_a = tempfile::tempdir().unwrap();
    let state_a = AppState::initialize(dir_a.path(), None).unwrap();
    let app_a = build_app_router(state_a.clone());
    let (admin_tok_a, uid_a) = setup_admin_http(&app_a, "alice_machine_a", "MachineAPass123!").await;

    // Create a member user to verify strict AdminOnly RBAC on backup routes
    let (st_u, _) = send_json(
        &app_a,
        "POST",
        "/api/users",
        &admin_tok_a,
        Some(json!({
            "username": "member_bob",
            "displayName": "Bob",
            "password": "Password123!",
            "role": "member"
        })),
    )
    .await;
    assert_eq!(st_u, StatusCode::CREATED);
    let (_, login_bob) = login_http(&app_a, "member_bob", "Password123!").await;
    let bob_tok = login_bob["accessToken"].as_str().unwrap().to_string();

    let ts = now_iso();
    let secret_imap_json = r#"{"host":"imap.corp.example","password":"SuperSecretImapPassword!"}"#;
    let secret_api_key = "sk-live-secret-provider-key-12345";
    let enc_imap = state_a.crypto.encrypt(secret_imap_json).unwrap();
    let enc_api_key = state_a.crypto.encrypt(secret_api_key).unwrap();

    // Real ingested attachments always carry `.{ext}` (e.g. `.pdf`, `.bin`) via LocalBlobStore::build_storage_key;
    // also keep a legacy extensionless blob to verify both forms roundtrip cleanly (SYN-001).
    let blob_sha = "a1b2c3d4e5f60718293a4b5c6d7e8f90112233445566778899aabbccddeeff00";
    let blob_leaf = format!("{blob_sha}.pdf");
    let blob_bytes = b"%PDF-1.4 Roundtable Signed Budget Attachment Content";
    let blob_disk_dir = dir_a.path().join("storage").join("a1").join("b2");
    std::fs::create_dir_all(&blob_disk_dir).unwrap();
    std::fs::write(blob_disk_dir.join(&blob_leaf), blob_bytes).unwrap();

    let legacy_sha = "f0e1d2c3b4a5968778695a4b3c2d1e0f00112233445566778899aabbccddeeff";
    let legacy_dir = dir_a.path().join("storage").join("f0").join("e1");
    std::fs::create_dir_all(&legacy_dir).unwrap();
    std::fs::write(legacy_dir.join(legacy_sha), b"legacy-no-ext-blob").unwrap();

    state_a
        .db
        .call({
            let uid_a = uid_a.clone();
            let ts = ts.clone();
            let enc_imap = enc_imap.clone();
            let enc_api_key = enc_api_key.clone();
            let blob_leaf_db = blob_leaf.clone();
            move |conn| {
                conn.execute(
                    "INSERT INTO llm_providers (
                        id, user_id, name, provider_kind, base_url, api_key_enc, chat_model,
                        is_default, created_at, updated_at
                     ) VALUES ('prov-1', ?1, 'Cloud LLM', 'openai', 'https://api.openai.com/v1', ?2, 'gpt-4o', 1, ?3, ?3)",
                    params![uid_a, enc_api_key, ts],
                )?;
                conn.execute(
                    "INSERT INTO email_accounts (
                        id, user_id, provider_type, email_address, display_name, credentials_enc,
                        is_enabled, created_at, updated_at
                     ) VALUES ('acc-1', ?1, 'imap', 'alice@undp.example', 'Alice', ?2, 1, ?3, ?3)",
                    params![uid_a, enc_imap, ts],
                )?;
                conn.execute(
                    "INSERT INTO email_threads (
                        id, user_id, account_id, subject, latest_received_at, updated_at
                     ) VALUES ('thr-rt', ?1, 'acc-1', 'Istanbul Roundtable Logistics', ?2, ?2)",
                    params![uid_a, ts],
                )?;
                conn.execute(
                    "INSERT INTO emails (
                        id, user_id, account_id, thread_id, provider_message_id, folder_name,
                        from_address, from_name, to_json, cc_json, subject, snippet, body_plain,
                        ai_summary, classification, analysis_status, is_sent_by_me, is_trashed,
                        received_at, created_at
                     ) VALUES (
                        'eml-rt-1', ?1, 'acc-1', 'thr-rt', 'pmid-rt-1', 'INBOX',
                        'vendor@events.example', 'Event Vendor', '[]', '[]',
                        'Istanbul Roundtable Logistics', 'Signed budget PDF',
                        'Attached is the signed budget for RT1.',
                        'Signed budget attached for RT1.', 'actionable', 'completed', 0, 0, ?2, ?2
                     )",
                    params![uid_a, ts],
                )?;
                conn.execute(
                    "INSERT INTO cas_blobs (
                        sha256, storage_key, byte_size, mime_type, extracted_text, created_at, updated_at
                     ) VALUES (?1, ?2, ?3, 'application/pdf', 'Signed budget $15,000', ?4, ?4)",
                    params![
                        blob_sha,
                        format!("a1/b2/{blob_leaf_db}"),
                        blob_bytes.len() as i64,
                        ts
                    ],
                )?;
                conn.execute(
                    "INSERT INTO email_attachments (
                        id, email_id, user_id, sha256, original_filename, mime_type, byte_size, created_at
                     ) VALUES ('att-rt-1', 'eml-rt-1', ?1, ?2, 'RT1_Signed_Budget.pdf', 'application/pdf', ?3, ?4)",
                    params![uid_a, blob_sha, blob_bytes.len() as i64, ts],
                )?;
                conn.execute(
                    "INSERT INTO projects (
                        id, user_id, name, description, living_brief, status, review_status,
                        confidence, color, created_by, last_activity_at, created_at, updated_at
                     ) VALUES (
                        'proj-rt', ?1, 'Istanbul Roundtable', 'Curated on Machine A',
                        'Reviewed and cleaned project view.', 'active', 'approved',
                        1.0, '#10b981', 'user', ?2, ?2, ?2
                     )",
                    params![uid_a, ts],
                )?;
                conn.execute(
                    "INSERT INTO project_subtasks (
                        id, project_id, user_id, title, kind, status, review_status, priority,
                        living_summary, next_step, confidence, sort_order, created_by,
                        last_activity_at, created_at, updated_at
                     ) VALUES (
                        'sub-rt-1', 'proj-rt', ?1, 'Participant Logistics', 'deliverable', 'active',
                        'approved', 'high', '40 participants confirmed.', 'Send badge list',
                        1.0, 0, 'user', ?2, ?2, ?2
                     )",
                    params![uid_a, ts],
                )?;
                conn.execute(
                    "INSERT INTO project_email_links (
                        id, user_id, project_id, subtask_id, email_id, thread_id,
                        link_source, review_status, confidence, rationale, created_at, updated_at
                     ) VALUES (
                        'lnk-rt-1', ?1, 'proj-rt', 'sub-rt-1', 'eml-rt-1', 'thr-rt',
                        'user', 'approved', 1.0, '', ?2, ?2
                     )",
                    params![uid_a, ts],
                )?;
                Ok(())
            }
        })
        .await
        .unwrap();

    // RBAC check: non-admin cannot export or import
    let (st_bob_exp, _) = export_backup_bytes(&app_a, &bob_tok, json!({})).await;
    assert_eq!(st_bob_exp, StatusCode::FORBIDDEN);
    let (st_bob_imp, _) = import_backup_http(&app_a, &bob_tok, b"PK\x03\x04", None).await;
    assert_eq!(st_bob_imp, StatusCode::FORBIDDEN);

    // Validation: short passphrase rejected on export
    let (st_short, _) = export_backup_bytes(
        &app_a,
        &admin_tok_a,
        json!({
            "includeAttachments": true,
            "encryptWithPassphrase": true,
            "passphrase": "short"
        }),
    )
    .await;
    assert_eq!(st_short, StatusCode::BAD_REQUEST);

    // 1) Export encrypted backup WITH attachments from Machine A
    let passphrase = "Portable-Axiom-Passphrase-2026!";
    let (st_enc, enc_zip_bytes) = export_backup_bytes(
        &app_a,
        &admin_tok_a,
        json!({
            "includeAttachments": true,
            "encryptWithPassphrase": true,
            "passphrase": passphrase
        }),
    )
    .await;
    assert_eq!(st_enc, StatusCode::OK);
    assert!(!enc_zip_bytes.is_empty());

    // Verify encrypted archive contains master.key.enc + storage blob, and NO plain .master.key
    {
        let mut za = ZipArchive::new(Cursor::new(&enc_zip_bytes)).unwrap();
        let names: Vec<String> = (0..za.len())
            .map(|i| za.by_index(i).unwrap().name().to_string())
            .collect();
        assert!(names.contains(&"manifest.json".to_string()));
        assert!(names.contains(&"sqlite.db".to_string()));
        assert!(names.contains(&"master.key.enc".to_string()));
        assert!(
            !names.contains(&".master.key".to_string()),
            "Encrypted backup must NOT include plain .master.key"
        );
        assert!(
            names.contains(&format!("storage/a1/b2/{blob_leaf}")),
            "Expected .pdf CAS blob in archive, got: {names:?}"
        );
        assert!(
            names.contains(&format!("storage/f0/e1/{legacy_sha}")),
            "Expected legacy extensionless CAS blob in archive, got: {names:?}"
        );
    }

    // ── Machine B: Brand-new independent computer with different initial admin & different .master.key ──
    let dir_b = tempfile::tempdir().unwrap();
    let state_b1 = AppState::initialize(dir_b.path(), None).unwrap();
    assert_ne!(
        state_a.crypto.export_master_key_hex().as_str(),
        state_b1.crypto.export_master_key_hex().as_str(),
        "Machine B starts with its own distinct .master.key"
    );
    let app_b1 = build_app_router(state_b1.clone());
    let (temp_admin_tok_b, _) =
        setup_admin_http(&app_b1, "temp_laptop_b_admin", "TempPass123!").await;

    // Missing passphrase on encrypted backup => 400 Bad Request
    let (st_no_pw, err_no_pw) =
        import_backup_http(&app_b1, &temp_admin_tok_b, &enc_zip_bytes, None).await;
    assert_eq!(st_no_pw, StatusCode::BAD_REQUEST, "{err_no_pw:?}");
    assert!(!dir_b.path().join(".pending_restore").exists());

    // Wrong passphrase => 400 Bad Request
    let (st_bad_pw, err_bad_pw) = import_backup_http(
        &app_b1,
        &temp_admin_tok_b,
        &enc_zip_bytes,
        Some("Wrong-Passphrase-999!"),
    )
    .await;
    assert_eq!(st_bad_pw, StatusCode::BAD_REQUEST, "{err_bad_pw:?}");
    assert!(!dir_b.path().join(".pending_restore").exists());

    // Zip-Slip malicious archive => 400 Bad Request
    let malicious_zip = {
        let mut buf = Cursor::new(Vec::new());
        let mut zw = ZipWriter::new(&mut buf);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        zw.start_file("../escaped.txt", opts).unwrap();
        zw.write_all(b"evil").unwrap();
        zw.finish().unwrap();
        buf.into_inner()
    };
    let (st_mal, _) = import_backup_http(&app_b1, &temp_admin_tok_b, &malicious_zip, None).await;
    assert_eq!(st_mal, StatusCode::BAD_REQUEST);

    // Correct passphrase => stages .pending_restore cleanly!
    let (st_ok, ok_val) = import_backup_http(
        &app_b1,
        &temp_admin_tok_b,
        &enc_zip_bytes,
        Some(passphrase),
    )
    .await;
    assert_eq!(st_ok, StatusCode::OK, "import failed: {ok_val:?}");
    let imp_dto: ImportBackupResponseDto = serde_json::from_value(ok_val).unwrap();
    assert!(imp_dto.staged);
    assert_eq!(imp_dto.stats.emails, 1);
    assert_eq!(imp_dto.stats.projects, 1);
    assert_eq!(imp_dto.stats.attachments, 1);
    assert_eq!(imp_dto.stats.storage_blobs, 2);
    assert!(dir_b.path().join(".pending_restore").join("READY.json").is_file());

    // Simulate clean restart on Machine B
    drop(app_b1);
    drop(state_b1);

    let state_b2 = AppState::initialize(dir_b.path(), None).unwrap();
    let app_b2 = build_app_router(state_b2.clone());

    // Verify safety pre-restore backup was saved and .pending_restore was cleaned
    assert!(!dir_b.path().join(".pending_restore").exists());
    let pre_backups: Vec<_> = std::fs::read_dir(dir_b.path().join("backups"))
        .unwrap()
        .flatten()
        .collect();
    assert_eq!(pre_backups.len(), 1, "Expected 1 pre-restore safety backup folder");

    // Verify Machine A's admin logs in on Machine B with her original password
    let (st_login_a, login_a_on_b) =
        login_http(&app_b2, "alice_machine_a", "MachineAPass123!").await;
    assert_eq!(st_login_a, StatusCode::OK, "{login_a_on_b:?}");
    let tok_b2 = login_a_on_b["accessToken"].as_str().unwrap().to_string();

    // Verify Projects, Subtasks, Emails, Encrypted Secrets, and Attachment Blob Download on Machine B!
    let (st_proj, projs_val) = send_json(&app_b2, "GET", "/api/projects", &tok_b2, None).await;
    assert_eq!(st_proj, StatusCode::OK);
    let projs = projs_val.as_array().unwrap();
    assert_eq!(projs.len(), 1);
    assert_eq!(projs[0]["name"], "Istanbul Roundtable");
    assert_eq!(projs[0]["subtaskCount"], 1);
    assert_eq!(projs[0]["emailCount"], 1);

    // Encrypted account & provider secrets decrypt cleanly using restored .master.key
    let loaded_acct = state_b2
        .pipeline
        .load_account_for_user(&uid_a, "acc-1")
        .await
        .expect("Restored .master.key must decrypt email_accounts.credentials_enc");
    assert_eq!(
        loaded_acct.credentials_json["password"],
        "SuperSecretImapPassword!"
    );

    let dl_resp = app_b2
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/emails/eml-rt-1/attachments/att-rt-1/download")
                .header("Authorization", format!("Bearer {tok_b2}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(dl_resp.status(), StatusCode::OK);
    let dl_bytes = axum::body::to_bytes(dl_resp.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(dl_bytes.as_ref(), blob_bytes);

    // 2) Also verify unencrypted export WITHOUT attachments (lightweight DB+Key clone)
    let (st_plain, plain_zip_bytes) = export_backup_bytes(
        &app_b2,
        &tok_b2,
        json!({
            "includeAttachments": false,
            "encryptWithPassphrase": false
        }),
    )
    .await;
    assert_eq!(st_plain, StatusCode::OK);
    {
        let mut za = ZipArchive::new(Cursor::new(&plain_zip_bytes)).unwrap();
        let names: Vec<String> = (0..za.len())
            .map(|i| za.by_index(i).unwrap().name().to_string())
            .collect();
        assert!(names.contains(&".master.key".to_string()));
        assert!(!names.iter().any(|n| n.starts_with("storage/")));
    }

    let dir_c = tempfile::tempdir().unwrap();
    let state_c1 = AppState::initialize(dir_c.path(), None).unwrap();
    let app_c1 = build_app_router(state_c1.clone());
    let (tok_c1, _) = setup_admin_http(&app_c1, "c_temp", "TempPass123!").await;
    let (st_imp_c, _) = import_backup_http(&app_c1, &tok_c1, &plain_zip_bytes, None).await;
    assert_eq!(st_imp_c, StatusCode::OK);
    drop(app_c1);
    drop(state_c1);

    let state_c2 = AppState::initialize(dir_c.path(), None).unwrap();
    let app_c2 = build_app_router(state_c2);
    let (st_login_c, _) = login_http(&app_c2, "alice_machine_a", "MachineAPass123!").await;
    assert_eq!(st_login_c, StatusCode::OK);

    // 3) Crash-recovery / rollback check (SYN-002):
    // Stage a valid restore, force a failure while installing .master.key (by placing a directory
    // at data/.master.key? On Linux, renaming a file over a non-empty directory fails with EISDIR),
    // and assert .pending_restore/sqlite.db + .master.key + READY.json remain intact for retry!
    let dir_r = tempfile::tempdir().unwrap();
    let state_r1 = AppState::initialize(dir_r.path(), None).unwrap();
    let app_r1 = build_app_router(state_r1.clone());
    let (tok_r1, _) = setup_admin_http(&app_r1, "r_temp", "TempPass123!").await;
    let (st_imp_r, _) = import_backup_http(&app_r1, &tok_r1, &plain_zip_bytes, None).await;
    assert_eq!(st_imp_r, StatusCode::OK);
    drop(app_r1);
    drop(state_r1);

    // Simulate a blocking non-empty directory at .master.key so key swap fails after sqlite.db swap
    let orig_key_bytes = std::fs::read(dir_r.path().join(".master.key")).unwrap();
    std::fs::remove_file(dir_r.path().join(".master.key")).unwrap();
    std::fs::create_dir(dir_r.path().join(".master.key")).unwrap();
    std::fs::write(dir_r.path().join(".master.key").join("blocker"), b"x").unwrap();

    let failed_res = axiom_server::services::backup::apply_pending_restore_if_present(dir_r.path());
    assert!(failed_res.is_err(), "Expected restore to fail when .master.key is blocked");
    // Crucial SYN-002 guarantee: staged sqlite.db, .master.key, and READY.json MUST remain intact!
    assert!(dir_r.path().join(".pending_restore").join("sqlite.db").is_file());
    assert!(dir_r.path().join(".pending_restore").join(".master.key").is_file());
    assert!(dir_r.path().join(".pending_restore").join("READY.json").is_file());

    // Remove the blocker, restore original key file, and retry — startup restore succeeds cleanly!
    std::fs::remove_dir_all(dir_r.path().join(".master.key")).unwrap();
    std::fs::write(dir_r.path().join(".master.key"), orig_key_bytes).unwrap();

    let state_r2 = AppState::initialize(dir_r.path(), None).unwrap();
    let app_r2 = build_app_router(state_r2);
    let (st_login_r, _) = login_http(&app_r2, "alice_machine_a", "MachineAPass123!").await;
    assert_eq!(st_login_r, StatusCode::OK);
    assert!(!dir_r.path().join(".pending_restore").exists());
}
