use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::routing::post;
use axum::{Json, Router};
use axiom_server::routes::build_app_router;
use axiom_server::services::embeddings::{EmbeddingService, HybridSearchRequest, IndexChunkInput};
use axiom_server::state::AppState;
use axiom_shared::TaskPriority;
use chrono::{Duration as ChronoDuration, SecondsFormat, Utc};
use rusqlite::params;
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tower::ServiceExt;

async fn setup_admin(app: &Router) -> (String, String) {
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/setup")
                .header("Content-Type", "application/json")
                .body(Body::from(
                    json!({
                        "username": "admin",
                        "displayName": "Admin",
                        "password": "Password123!"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(resp.status().is_success());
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

fn auth_req(method: &str, uri: &str, token: &str, body: Option<Value>) -> Request<Body> {
    let mut b = Request::builder()
        .method(method)
        .uri(uri)
        .header("Authorization", format!("Bearer {token}"));
    if body.is_some() {
        b = b.header("Content-Type", "application/json");
    }
    b.body(
        body.map(|v| Body::from(v.to_string()))
            .unwrap_or_else(Body::empty),
    )
    .unwrap()
}

#[tokio::test]
async fn stats_dashboard_user_isolation_and_account_filtering() {
    let dir = tempfile::tempdir().unwrap();
    let state = AppState::initialize(dir.path(), None).unwrap();
    let app = build_app_router(state.clone());
    let (admin_tok, admin_id) = setup_admin(&app).await;

    // Create user 2
    let u2 = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/users",
            &admin_tok,
            Some(json!({ "username": "member2", "displayName": "Member 2", "role": "member", "password": "Password123!" })),
        ))
        .await
        .unwrap();
    assert_eq!(u2.status(), StatusCode::CREATED);
    let login2 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/login")
                .header("Content-Type", "application/json")
                .body(Body::from(json!({ "username": "member2", "password": "Password123!" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let l2: Value = serde_json::from_slice(
        &axum::body::to_bytes(login2.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let m2_tok = l2["accessToken"].as_str().unwrap().to_string();

    let now = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
    let overdue = (Utc::now() - ChronoDuration::hours(4))
        .to_rfc3339_opts(SecondsFormat::Millis, true);

    let uid_a = admin_id.clone();
    state
        .db
        .call(move |conn| {
            conn.execute(
                "INSERT INTO email_accounts (id, user_id, provider_type, email_address, display_name, credentials_enc, created_at, updated_at)
                 VALUES ('acc-1', ?1, 'imap', 'a1@example.com', 'A1', 'enc', ?2, ?2),
                        ('acc-2', ?1, 'imap', 'a2@example.com', 'A2', 'enc', ?2, ?2)",
                params![uid_a, now],
            )?;
            conn.execute(
                "INSERT INTO email_threads (id, user_id, account_id, subject, snippet, message_count, unread_count, max_priority, latest_received_at, updated_at)
                 VALUES ('t1', ?1, 'acc-1', 'S1', 's', 1, 1, 'high', ?2, ?2),
                        ('t2', ?1, 'acc-2', 'S2', 's', 1, 0, 'low', ?2, ?2)",
                params![uid_a, now],
            )?;
            conn.execute(
                "INSERT INTO emails (id, user_id, account_id, thread_id, provider_message_id, folder_name, from_address, from_name, to_json, subject, snippet, body_plain, classification, priority, analysis_status, is_read, draft_reply, received_at, created_at)
                 VALUES ('e1', ?1, 'acc-1', 't1', 'p1', 'INBOX', 'x@ex.com', 'X', '[]', 'S1', 's', 'Body 1', 'actionable', 'high', 'completed', 0, 'Draft', ?2, ?2),
                        ('e2', ?1, 'acc-2', 't2', 'p2', 'INBOX', 'y@ex.com', 'Y', '[]', 'S2', 's', 'Body 2', 'spam', 'low', 'failed', 1, NULL, ?2, ?2)",
                params![uid_a, now],
            )?;
            conn.execute(
                "UPDATE emails SET analysis_error = 'LLM timeout' WHERE id = 'e2'",
                [],
            )?;
            conn.execute(
                "INSERT INTO action_items (id, user_id, source_type, source_id, account_id, kind, title, priority, status, deadline_at, created_at, updated_at)
                 VALUES ('a1', ?1, 'email', 'e1', 'acc-1', 'inbound', 'Task 1', 'high', 'todo', ?2, ?3, ?3)",
                params![uid_a, overdue, now],
            )?;
            Ok(())
        })
        .await
        .unwrap();

    // Admin sees full stats + dailyVolume backfill (14 days)
    let dash_resp = app
        .clone()
        .oneshot(auth_req("GET", "/api/stats/dashboard?days=14", &admin_tok, None))
        .await
        .unwrap();
    assert_eq!(dash_resp.status(), StatusCode::OK);
    let dash: Value = serde_json::from_slice(
        &axum::body::to_bytes(dash_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(dash["totalEmails"], 2);
    assert_eq!(dash["unreadEmails"], 1);
    assert_eq!(dash["actionableEmails"], 1);
    assert_eq!(dash["spamEmails"], 1);
    assert_eq!(dash["failedAnalysis"], 1);
    assert_eq!(dash["pendingActions"], 1);
    assert_eq!(dash["overdueActions"], 1);
    assert_eq!(dash["unindexedCount"], 1);
    assert_eq!(dash["dailyVolume"].as_array().unwrap().len(), 14);
    assert_eq!(dash["failedAnalysisJobs"].as_array().unwrap().len(), 1);

    // Account filter
    let stats_acc1 = app
        .clone()
        .oneshot(auth_req("GET", "/api/stats?accountId=acc-1", &admin_tok, None))
        .await
        .unwrap();
    assert_eq!(stats_acc1.status(), StatusCode::OK);
    let s1: Value = serde_json::from_slice(
        &axum::body::to_bytes(stats_acc1.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(s1["totalEmails"], 1);
    assert_eq!(s1["draftsGenerated"], 1);
    assert_eq!(s1["spamFiltered"], 0);

    // User m2 sees 0 (strict user_id isolation)
    let m2_dash = app
        .clone()
        .oneshot(auth_req("GET", "/api/stats/dashboard", &m2_tok, None))
        .await
        .unwrap();
    assert_eq!(m2_dash.status(), StatusCode::OK);
    let m2_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(m2_dash.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(m2_val["totalEmails"], 0);
    assert_eq!(m2_val["pendingActions"], 0);

    // Seed an older email (30 days ago) with unread=1, spam, low priority, draft_reply, and rag_chunks
    let old_ts = (Utc::now() - ChronoDuration::days(30))
        .to_rfc3339_opts(SecondsFormat::Millis, true);
    let uid_old = admin_id.clone();
    state
        .db
        .call(move |conn| {
            conn.execute(
                "INSERT INTO emails (id, user_id, account_id, thread_id, provider_message_id, folder_name, from_address, from_name, to_json, subject, snippet, body_plain, classification, priority, analysis_status, is_read, draft_reply, received_at, created_at)
                 VALUES ('e-old', ?1, 'acc-1', 't1', 'p-old', 'INBOX', 'old@ex.com', 'Old', '[]', 'Old S', 's', 'Old body', 'spam', 'low', 'completed', 0, 'Old draft', ?2, ?2)",
                params![uid_old, old_ts],
            )?;
            conn.execute(
                "INSERT INTO rag_chunks (id, user_id, account_id, source_type, source_id, email_id, chunk_index, title, sender, received_at, content_text, embedding_model, vector_dim, vector_f32_le, norm, created_at)
                 VALUES ('rc-old', ?1, 'acc-1', 'email', 'e-old', 'e-old', 0, 'Old S', 'old@ex.com', ?2, 'Old body', 'm', 3, X'0000803F0000000000000000', 1.0, ?2)",
                params![uid_old, old_ts],
            )?;
            Ok(())
        })
        .await
        .unwrap();

    // With ?days=7: e-old (30d ago) MUST be excluded from all email metrics, breakdowns, indexedEmails, draftsGenerated, and perAccount counts
    let stats_7d = app
        .clone()
        .oneshot(auth_req("GET", "/api/stats?days=7", &admin_tok, None))
        .await
        .unwrap();
    assert_eq!(stats_7d.status(), StatusCode::OK);
    let s7: Value = serde_json::from_slice(
        &axum::body::to_bytes(stats_7d.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(s7["totalEmails"], 2);
    assert_eq!(s7["unreadEmails"], 1);
    assert_eq!(s7["spamFiltered"], 1);
    assert_eq!(s7["draftsGenerated"], 1);
    assert_eq!(s7["indexedEmails"], 0);
    assert_eq!(s7["classificationBreakdown"]["spam"], 1);
    assert_eq!(s7["priorityBreakdown"]["low"], 1);
    let acc1_7d = s7["perAccount"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == "acc-1")
        .unwrap();
    assert_eq!(acc1_7d["emailCount"], 1);

    // With ?days=45 or without days: e-old IS included
    let dash_45d = app
        .clone()
        .oneshot(auth_req("GET", "/api/stats/dashboard?days=45", &admin_tok, None))
        .await
        .unwrap();
    assert_eq!(dash_45d.status(), StatusCode::OK);
    let d45: Value = serde_json::from_slice(
        &axum::body::to_bytes(dash_45d.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(d45["totalEmails"], 3);
    assert_eq!(d45["unreadEmails"], 2);
    assert_eq!(d45["spamEmails"], 2);
    assert_eq!(d45["indexedEmails"], 1);
    let acc1_45d = d45["perAccount"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == "acc-1")
        .unwrap();
    assert_eq!(acc1_45d["emailCount"], 2);

    let stats_unfiltered = app
        .clone()
        .oneshot(auth_req("GET", "/api/stats", &admin_tok, None))
        .await
        .unwrap();
    assert_eq!(stats_unfiltered.status(), StatusCode::OK);
    let su: Value = serde_json::from_slice(
        &axum::body::to_bytes(stats_unfiltered.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(su["totalEmails"], 3);
    assert_eq!(su["draftsGenerated"], 2);

    // G-09: Trashed email RAG chunks must be excluded even when ?days= is omitted
    let uid_trash = admin_id.clone();
    state
        .db
        .call(move |conn| {
            let now_t = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
            conn.execute(
                "INSERT INTO emails (id, user_id, account_id, thread_id, provider_message_id, folder_name, from_address, from_name, to_json, subject, snippet, body_plain, classification, priority, analysis_status, is_read, is_trashed, received_at, created_at)
                 VALUES ('e-trashed', ?1, 'acc-1', 't1', 'p-trashed', 'INBOX', 'tr@ex.com', 'Tr', '[]', 'Trashed S', 's', 'Trashed body', 'fyi', 'low', 'completed', 1, 1, ?2, ?2)",
                params![uid_trash, now_t],
            )?;
            conn.execute(
                "INSERT INTO rag_chunks (id, user_id, account_id, source_type, source_id, email_id, chunk_index, title, sender, received_at, content_text, embedding_model, vector_dim, vector_f32_le, norm, created_at)
                 VALUES ('rc-trashed', ?1, 'acc-1', 'email', 'e-trashed', 'e-trashed', 0, 'Trashed S', 'tr@ex.com', ?2, 'Trashed body', 'm', 3, X'0000803F0000000000000000', 1.0, ?2)",
                params![uid_trash, now_t],
            )?;
            Ok(())
        })
        .await
        .unwrap();

    let dash_nodays = app
        .clone()
        .oneshot(auth_req("GET", "/api/stats/dashboard", &admin_tok, None))
        .await
        .unwrap();
    assert_eq!(dash_nodays.status(), StatusCode::OK);
    let d_nd: Value = serde_json::from_slice(
        &axum::body::to_bytes(dash_nodays.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        d_nd["indexedEmails"], 1,
        "trashed email must not inflate indexedEmails when ?days= is omitted: {d_nd}"
    );
    assert_eq!(
        d_nd["totalRagChunks"], 1,
        "trashed email chunks must not inflate totalRagChunks when ?days= is omitted: {d_nd}"
    );
}

#[tokio::test]
async fn atomic_rag_reindex_preserves_chunks_on_failure_and_rebuilds_fts_on_success() {
    let dir = tempfile::tempdir().unwrap();
    let state = AppState::initialize(dir.path(), None).unwrap();
    let app = build_app_router(state.clone());
    let (admin_tok, admin_id) = setup_admin(&app).await;

    // Non-admin receives 403 on reindex
    let u2 = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/users",
            &admin_tok,
            Some(json!({ "username": "member2", "displayName": "Member 2", "role": "member", "password": "Password123!" })),
        ))
        .await
        .unwrap();
    assert_eq!(u2.status(), StatusCode::CREATED);
    let login2 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/login")
                .header("Content-Type", "application/json")
                .body(Body::from(json!({ "username": "member2", "password": "Password123!" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let l2: Value = serde_json::from_slice(
        &axum::body::to_bytes(login2.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let m2_tok = l2["accessToken"].as_str().unwrap();

    let forbid = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/emails/reindex",
            m2_tok,
            Some(json!({ "mode": "rag" })),
        ))
        .await
        .unwrap();
    assert_eq!(forbid.status(), StatusCode::FORBIDDEN);

    let now = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
    let uid_c = admin_id.clone();
    state
        .db
        .call(move |conn| {
            conn.execute(
                "INSERT INTO email_accounts (id, user_id, provider_type, email_address, display_name, credentials_enc, created_at, updated_at)
                 VALUES ('acc-r', ?1, 'imap', 'r@example.com', 'R', 'enc', ?2, ?2)",
                params![uid_c, now],
            )?;
            conn.execute(
                "INSERT INTO email_threads (id, user_id, account_id, subject, snippet, message_count, unread_count, max_priority, latest_received_at, updated_at)
                 VALUES ('thr-r', ?1, 'acc-r', 'Şirket Sözleşmesi', 'Özet', 1, 0, 'medium', ?2, ?2)",
                params![uid_c, now],
            )?;
            conn.execute(
                "INSERT INTO emails (id, user_id, account_id, thread_id, provider_message_id, folder_name, from_address, from_name, to_json, subject, snippet, body_plain, analysis_status, received_at, created_at)
                 VALUES ('eml-r', ?1, 'acc-r', 'thr-r', 'pm-r', 'INBOX', 'legal@example.com', 'Hukuk', '[]', 'Şirket Sözleşmesi', 'Özet', 'İstanbul şubesi için güncel sözleşme ve fatura tutarı.', 'completed', ?2, ?2)",
                params![uid_c, now],
            )?;
            Ok(())
        })
        .await
        .unwrap();

    // Seed initial RAG chunk directly
    let emb_svc = EmbeddingService::new(state.db.clone(), state.ai.clone());
    let chunks = axiom_server::services::embeddings::chunk_text_nfc(
        "Eski RAG içeriği korunmalı",
        500,
        50,
    );
    emb_svc
        .store_precomputed_chunks(
            IndexChunkInput {
                user_id: admin_id.clone(),
                account_id: "acc-r".to_string(),
                source_type: "email".to_string(),
                source_id: "eml-r".to_string(),
                email_id: Some("eml-r".to_string()),
                title: "Şirket Sözleşmesi".to_string(),
                sender: "legal@example.com".to_string(),
                received_at: Utc::now().to_rfc3339(),
                content_text: "Eski RAG içeriği korunmalı".to_string(),
            },
            "mock-embed",
            &chunks,
            &[vec![1.0, 0.0, 0.0]],
        )
        .await
        .unwrap();

    // 1. Point provider to dead port -> atomic RAG reindex MUST fail and preserve pre-existing chunks!
    let dead_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_addr = dead_listener.local_addr().unwrap();
    drop(dead_listener);

    let p_bad = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/providers",
            &admin_tok,
            Some(json!({
                "name": "DeadEmb",
                "providerKind": "custom",
                "baseUrl": format!("http://{dead_addr}/v1"),
                "chatModel": "c",
                "embeddingModel": "mock-embed",
                "isDefault": true
            })),
        ))
        .await
        .unwrap();
    assert_eq!(p_bad.status(), StatusCode::CREATED);
    let p_bad_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(p_bad.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let pid = p_bad_val["id"].as_str().unwrap();

    let fail_reindex = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/emails/reindex",
            &admin_tok,
            Some(json!({ "mode": "rag" })),
        ))
        .await
        .unwrap();
    assert!(!fail_reindex.status().is_success());

    let (chunk_count, fts_count): (i64, i64) = state
        .db
        .call(|conn| {
            let c: i64 = conn.query_row("SELECT COUNT(*) FROM rag_chunks", [], |r| r.get(0))?;
            let f: i64 = conn.query_row("SELECT COUNT(*) FROM rag_chunks_fts", [], |r| r.get(0))?;
            Ok((c, f))
        })
        .await
        .unwrap();
    assert_eq!(chunk_count, 1, "Failed reindex must never wipe existing chunks");
    assert_eq!(fts_count, 1, "Failed reindex must never wipe FTS5 index");

    // 2. Point provider to healthy mock /v1/embeddings -> atomic RAG reindex succeeds and preserves Turkish NFC
    let mock_emb_app = Router::new().route(
        "/v1/embeddings",
        post(|Json(body): Json<Value>| async move {
            let inputs = body["input"].as_array().cloned().unwrap_or_default();
            let data: Vec<Value> = inputs
                .iter()
                .enumerate()
                .map(|(i, _)| json!({ "index": i, "embedding": [0.25, 0.75, 0.5] }))
                .collect();
            Json(json!({ "data": data }))
        }),
    );
    let emb_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let emb_addr = emb_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(emb_listener, mock_emb_app).await;
    });

    let p_upd = app
        .clone()
        .oneshot(auth_req(
            "PUT",
            &format!("/api/providers/{pid}"),
            &admin_tok,
            Some(json!({ "baseUrl": format!("http://{emb_addr}/v1") })),
        ))
        .await
        .unwrap();
    assert_eq!(p_upd.status(), StatusCode::OK);

    let ok_reindex = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/emails/reindex",
            &admin_tok,
            Some(json!({ "mode": "rag" })),
        ))
        .await
        .unwrap();
    assert_eq!(ok_reindex.status(), StatusCode::OK);
    let ok_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(ok_reindex.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(ok_val["mode"], "rag");
    assert_eq!(ok_val["reindexedEmails"], 1);
    assert_eq!(ok_val["reindexedChunks"], 1);

    let hits = state
        .rag
        .hybrid_search(HybridSearchRequest {
            user_id: admin_id.clone(),
            query: "İstanbul şubesi sözleşme".to_string(),
            account_id: None,
            email_id: None,
            project_id: None,
            embedding_model_override: None,
            limit: 5,
        })
        .await
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert!(hits[0].content_text.contains("İstanbul şubesi"));

    // 3. requeue-pending pass #2 queues unindexed completed emails
    state
        .db
        .call(|conn| {
            conn.execute("DELETE FROM rag_chunks", [])?;
            Ok(())
        })
        .await
        .unwrap();
    let req_resp = app
        .clone()
        .oneshot(auth_req("POST", "/api/emails/requeue-pending", &admin_tok, None))
        .await
        .unwrap();
    assert_eq!(req_resp.status(), StatusCode::OK);
    let req_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(req_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(req_val["embeddingQueued"], 1);
    let _ = TaskPriority::Normal;
}

#[tokio::test]
async fn storage_integrity_detects_corrupt_missing_unreferenced_and_orphan_blobs() {
    let dir = tempfile::tempdir().unwrap();
    let state = AppState::initialize(dir.path(), None).unwrap();
    let app = build_app_router(state.clone());
    let (admin_tok, admin_id) = setup_admin(&app).await;

    // Seed two CAS blobs: one valid-missing, one corrupt on disk, plus an orphan disk file
    let good_bytes = b"authentic attachment payload";
    let stored = state.storage.put_bytes(good_bytes, "pdf").await.unwrap();
    // Tamper the stored file on disk so byte_size / sha256 mismatches!
    let full_path = dir.path().join("storage").join(&stored.storage_key);
    std::fs::write(&full_path, b"corrupted!").unwrap();

    // Add orphan file
    let orphan_dir = dir.path().join("storage/ff/ee");
    std::fs::create_dir_all(&orphan_dir).unwrap();
    std::fs::write(orphan_dir.join("orphan.bin"), b"orphan").unwrap();

    let now = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
    let sha_c = stored.sha256.clone();
    let key_c = stored.storage_key.clone();
    let sz_c = stored.byte_size as i64;
    let uid_c = admin_id.clone();

    state
        .db
        .call(move |conn| {
            conn.execute(
                "INSERT INTO cas_blobs (sha256, storage_key, byte_size, mime_type, ocr_status, created_at, updated_at)
                 VALUES (?1, ?2, ?3, 'application/pdf', 'completed', ?4, ?4)",
                params![sha_c, key_c, sz_c, now],
            )?;
            conn.execute(
                "INSERT INTO cas_blobs (sha256, storage_key, byte_size, mime_type, ocr_status, created_at, updated_at)
                 VALUES ('deadbeef00', 'de/ad/deadbeef00.bin', 10, 'application/octet-stream', 'pending', ?1, ?1)",
                params![now],
            )?;
            conn.execute(
                "INSERT INTO email_accounts (id, user_id, provider_type, email_address, display_name, credentials_enc, created_at, updated_at)
                 VALUES ('acc-owa', ?1, 'owa_cdp', 'corp@example.com', 'Corp OWA', 'enc', ?2, ?2)",
                params![uid_c, now],
            )?;
            Ok(())
        })
        .await
        .unwrap();

    let resp = app
        .clone()
        .oneshot(auth_req(
            "GET",
            "/api/audit/storage-integrity",
            &admin_tok,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let val: Value = serde_json::from_slice(
        &axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(val["status"], "degraded");
    assert_eq!(val["totalCasBlobs"], 2);
    assert_eq!(val["missingBlobFiles"], 1);
    assert_eq!(val["corruptBlobFiles"], 1);
    assert_eq!(val["unreferencedCasBlobs"], 2);
    assert!(val["orphanDiskFiles"].as_i64().unwrap() >= 1);
    assert_eq!(val["connectors"].as_array().unwrap().len(), 1);
    assert_eq!(val["owaHealth"]["owaAccountsCount"], 1);
}
