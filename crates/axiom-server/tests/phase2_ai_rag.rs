use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use axiom_server::db::now_iso;
use axiom_server::routes::build_app_router;
use axiom_server::services::ai::AiService;
use axiom_server::services::ai_queue::{AiQueueService, QueueTaskError, TaskUserContext};
use axiom_server::services::embeddings::{
    chunk_text_nfc, sanitize_fts5_query, validate_and_encode_vector, HybridSearchRequest,
    IndexChunkInput,
};
use axiom_server::state::AppState;
use axiom_shared::{ProviderKind, QueueLane, TaskPriority};
use rusqlite::params;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::Barrier;
use tower::ServiceExt;

async fn setup_app_and_users() -> (tempfile::TempDir, AppState, axum::Router, String, String, String) {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = AppState::initialize(dir.path(), None).expect("init AppState");
    let app = build_app_router(state.clone());

    let setup_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/setup")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "username": "admin",
                        "displayName": "Admin",
                        "password": "AdminPassword123!"
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(setup_resp.status(), StatusCode::OK);
    let setup_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(setup_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let admin_tok = setup_val["accessToken"].as_str().unwrap().to_string();

    for (uname, role) in [("member2", "member"), ("viewer1", "viewer")] {
        let r = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/users")
                    .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&json!({
                            "username": uname,
                            "password": "UserPassword123!",
                            "role": role
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::CREATED);
    }

    let login = |u: &str| {
        let app_c = app.clone();
        let u_s = u.to_string();
        async move {
            let resp = app_c
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/api/auth/login")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(
                            serde_json::to_vec(&json!({
                                "username": u_s,
                                "password": "UserPassword123!"
                            }))
                            .unwrap(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let v: Value = serde_json::from_slice(
                &axum::body::to_bytes(resp.into_body(), usize::MAX)
                    .await
                    .unwrap(),
            )
            .unwrap();
            v["accessToken"].as_str().unwrap().to_string()
        }
    };

    let member2_tok = login("member2").await;
    let viewer_tok = login("viewer1").await;
    (dir, state, app, admin_tok, member2_tok, viewer_tok)
}

#[tokio::test]
async fn ai_queue_preemption_fifo_lanes_cancellation_and_user_isolation() {
    let queue = AiQueueService::new(None);
    assert_eq!(queue.get_status().generation_concurrency, 2);
    // Test single-slot priority preemption & FIFO ordering deterministically with concurrency = 1
    queue.set_concurrency(QueueLane::Generation, 1);
    let execution_order = Arc::new(Mutex::new(Vec::<String>::new()));

    // Occupy Generation lane with an active task
    let gate = Arc::new(tokio::sync::Notify::new());
    let gate_clone = gate.clone();
    let started = Arc::new(Barrier::new(2));
    let started_clone = started.clone();

    let q0 = queue.clone();
    let ord0 = execution_order.clone();
    let h0 = tokio::spawn(async move {
        q0.run_task(
            QueueLane::Generation,
            TaskPriority::Normal,
            "hold",
            "Blocking active task",
            None,
            None,
            move |_tok| async move {
                started_clone.wait().await;
                gate_clone.notified().await;
                ord0.lock().unwrap().push("T0".to_string());
                Ok::<_, String>(())
            },
        )
        .await
    });

    started.wait().await;

    // Enqueue Background, Normal, and High tasks while T0 is active
    let spawn_queued = |name: &'static str, prio: TaskPriority| {
        let q = queue.clone();
        let ord = execution_order.clone();
        tokio::spawn(async move {
            q.run_task(
                QueueLane::Generation,
                prio,
                "test",
                name,
                None,
                None,
                move |_tok| async move {
                    ord.lock().unwrap().push(name.to_string());
                    Ok::<_, String>(())
                },
            )
            .await
        })
    };

    let h_bg1 = spawn_queued("BG1", TaskPriority::Background);
    tokio::time::sleep(Duration::from_millis(10)).await;
    let h_norm = spawn_queued("NORM1", TaskPriority::Normal);
    tokio::time::sleep(Duration::from_millis(10)).await;
    let h_high1 = spawn_queued("HIGH1", TaskPriority::High);
    tokio::time::sleep(Duration::from_millis(10)).await;
    let h_high2 = spawn_queued("HIGH2", TaskPriority::High);
    tokio::time::sleep(Duration::from_millis(15)).await;

    // While Generation lane is blocked, Embedding & OcrVision lanes must execute immediately!
    let emb_res = queue
        .run_task(
            QueueLane::Embedding,
            TaskPriority::Normal,
            "emb",
            "Independent embedding",
            None,
            Some(1000),
            |_| async { Ok::<_, String>(42) },
        )
        .await
        .unwrap();
    assert_eq!(emb_res, 42);

    let vis_res = queue
        .run_task(
            QueueLane::OcrVision,
            TaskPriority::Normal,
            "vis",
            "Independent vision",
            None,
            Some(1000),
            |_| async { Ok::<_, String>(99) },
        )
        .await
        .unwrap();
    assert_eq!(vis_res, 99);

    // Release blocker and verify strict priority + FIFO order: T0 -> HIGH1 -> HIGH2 -> NORM1 -> BG1
    gate.notify_one();
    h0.await.unwrap().unwrap();
    h_high1.await.unwrap().unwrap();
    h_high2.await.unwrap().unwrap();
    h_norm.await.unwrap().unwrap();
    h_bg1.await.unwrap().unwrap();

    let order = execution_order.lock().unwrap().clone();
    assert_eq!(order, vec!["T0", "HIGH1", "HIGH2", "NORM1", "BG1"]);

    // Cancellation & API route user isolation
    let (_dir, state, app, admin_tok, member2_tok, _viewer_tok) = setup_app_and_users().await;
    let (admin_uid, member2_uid): (String, String) = state
        .db
        .call(|conn| {
            let a: String =
                conn.query_row("SELECT id FROM users WHERE username = 'admin'", [], |r| r.get(0))?;
            let m: String = conn.query_row(
                "SELECT id FROM users WHERE username = 'member2'",
                [],
                |r| r.get(0),
            )?;
            Ok((a, m))
        })
        .await
        .unwrap();

    let hold_started = Arc::new(Barrier::new(2));
    let hs2 = hold_started.clone();
    let q_api = state.ai_queue.clone();
    let admin_task_handle = tokio::spawn(async move {
        q_api
            .run_task(
                QueueLane::Generation,
                TaskPriority::Normal,
                "chat",
                "Admin long generation",
                Some(TaskUserContext {
                    user_id: Some(admin_uid),
                    username: "admin".to_string(),
                }),
                None,
                move |cancel_tok| async move {
                    hs2.wait().await;
                    cancel_tok.cancelled().await;
                    Err::<(), String>("cancelled".to_string())
                },
            )
            .await
    });
    hold_started.wait().await;

    // Member2 sees 0 active tasks (scoped!), Admin sees 1 active task
    let m2_q = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/ai/queue")
                .header(header::AUTHORIZATION, format!("Bearer {member2_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let m2_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(m2_q.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(m2_val["totalActive"], 0);

    let adm_q = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/ai/queue")
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let adm_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(adm_q.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(adm_val["totalActive"], 1);
    let task_id = adm_val["activeGenerations"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();

    // Member2 cannot cancel Admin's task (403)
    let m2_cancel = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/ai/queue/{task_id}/cancel"))
                .header(header::AUTHORIZATION, format!("Bearer {member2_tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(m2_cancel.status(), StatusCode::FORBIDDEN);

    // Admin cancels own task (200)
    let _ = member2_uid;
    let adm_cancel = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/ai/queue/{task_id}/cancel"))
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"reason":"User aborted"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(adm_cancel.status(), StatusCode::OK);

    let task_res = admin_task_handle.await.unwrap();
    assert!(matches!(task_res, Err(QueueTaskError::Cancelled(_))));
}

async fn start_mock_ai_server() -> String {
    let mock_router = Router::new()
        .route(
            "/api/tags",
            get(|| async {
                Json(json!({
                    "models": [
                        { "name": "qwen2.5:14b", "capabilities": ["completion"], "details": { "context_length": 32768 } },
                        { "name": "bge-m3", "capabilities": ["embedding"] },
                        { "name": "qwen2.5vl:7b", "capabilities": ["vision"] }
                    ]
                }))
            }),
        )
        .route(
            "/api/v0/models",
            get(|| async {
                Json(json!({
                    "data": [
                        { "id": "local-lms-chat", "type": "llm", "state": "loaded", "loaded_context_length": 16384 },
                        { "id": "local-lms-emb", "type": "embeddings", "state": "not-loaded" }
                    ]
                }))
            }),
        )
        .route(
            "/v1/chat/completions",
            post(|| async {
                Json(json!({
                    "choices": [{
                        "message": { "role": "assistant", "content": "OK" }
                    }]
                }))
            }),
        )
        .route(
            "/api/pull",
            post(|| async {
                let ndjson = concat!(
                    "{\"status\":\"pulling manifest\"}\n",
                    "{\"status\":\"downloading\",\"digest\":\"sha256:aaa\",\"total\":1000,\"completed\":500}\n",
                    "{\"status\":\"downloading\",\"digest\":\"sha256:bbb\",\"total\":1000,\"completed\":500}\n",
                    "{\"status\":\"downloading\",\"digest\":\"sha256:aaa\",\"total\":1000,\"completed\":1000}\n",
                    "{\"status\":\"downloading\",\"digest\":\"sha256:bbb\",\"total\":1000,\"completed\":1000}\n",
                    "{\"status\":\"success\"}\n"
                );
                (
                    [(header::CONTENT_TYPE, "application/x-ndjson")],
                    ndjson,
                )
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, mock_router).await.unwrap();
    });
    format!("http://127.0.0.1:{}", addr.port())
}

#[tokio::test]
async fn providers_crud_encryption_discovery_pull_and_prompts_endpoints() {
    let (_dir, state, app, admin_tok, member2_tok, viewer_tok) = setup_app_and_users().await;
    let mock_url = start_mock_ai_server().await;

    // 1. SSRF blocks file:// and embedded credentials
    let bad_scheme = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/providers")
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "name": "Bad",
                        "providerKind": "custom",
                        "baseUrl": "file:///etc/passwd",
                        "chatModel": "m"
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_scheme.status(), StatusCode::FORBIDDEN);

    let bad_creds = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/providers")
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "name": "BadCreds",
                        "providerKind": "ollama",
                        "baseUrl": "http://user:secret@127.0.0.1:11434",
                        "chatModel": "m"
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_creds.status(), StatusCode::FORBIDDEN);

    // 2. Viewer rejected
    let viewer_create = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/providers")
                .header(header::AUTHORIZATION, format!("Bearer {viewer_tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "name": "V",
                        "providerKind": "ollama",
                        "baseUrl": mock_url,
                        "chatModel": "qwen2.5:14b"
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(viewer_create.status(), StatusCode::FORBIDDEN);

    // 3. Create provider with API key -> encrypted at rest + masked in DTO
    let create_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/providers")
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "name": "Mock Ollama",
                        "providerKind": "ollama",
                        "baseUrl": mock_url,
                        "apiKey": "sk-super-secret-9876",
                        "chatModel": "qwen2.5:14b",
                        "visionModel": "qwen2.5vl:7b",
                        "embeddingModel": "bge-m3",
                        "isDefault": true
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(create_resp.status(), StatusCode::CREATED);
    let created: Value = serde_json::from_slice(
        &axum::body::to_bytes(create_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let prov_id = created["id"].as_str().unwrap().to_string();
    assert_eq!(created["hasApiKey"], true);
    assert_eq!(created["apiKeyPreview"], "••••9876");
    assert!(created.get("apiKey").is_none());

    // Check raw DB encryption
    let pid_q = prov_id.clone();
    let raw_enc: String = state
        .db
        .call(move |conn| {
            conn.query_row(
                "SELECT api_key_enc FROM llm_providers WHERE id = ?1",
                params![pid_q],
                |r| r.get(0),
            )
            .map_err(Into::into)
        })
        .await
        .unwrap();
    assert!(!raw_enc.contains("sk-super-secret-9876"));
    assert_eq!(state.crypto.decrypt(&raw_enc).unwrap(), "sk-super-secret-9876");

    // 4. User isolation: member2 sees empty list and 404 on admin provider
    let m2_list = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/providers")
                .header(header::AUTHORIZATION, format!("Bearer {member2_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let m2_arr: Value = serde_json::from_slice(
        &axum::body::to_bytes(m2_list.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(m2_arr.as_array().unwrap().len(), 0);

    // 5. Discover models (Ollama + LM Studio) + Health + Test + Presets
    let disc_ollama = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/providers/discover-models")
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "baseUrl": mock_url,
                        "providerKind": "ollama"
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(disc_ollama.status(), StatusCode::OK);
    let d_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(disc_ollama.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(d_val["llmModels"][0], "qwen2.5:14b");
    assert_eq!(d_val["embeddingModels"][0], "bge-m3");
    assert_eq!(d_val["visionModels"][0], "qwen2.5vl:7b");

    let disc_lms = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/providers/discover-models")
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "baseUrl": mock_url,
                        "providerKind": "lmstudio"
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(disc_lms.status(), StatusCode::OK);
    let lms_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(disc_lms.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(lms_val["models"][0]["id"], "local-lms-chat");
    assert_eq!(lms_val["models"][0]["loaded"], true);

    let health_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/providers/health")
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(health_resp.status(), StatusCode::OK);
    let h_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(health_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(h_val[0]["reachable"], true);

    let test_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/providers/{prov_id}/test"))
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(test_resp.status(), StatusCode::OK);
    let t_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(test_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(t_val["success"], true);
    assert_eq!(t_val["response"], "OK");

    // 6. Ollama SSE pull-model
    let pull_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/providers/pull-model")
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "baseUrl": mock_url,
                        "model": "bge-m3"
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(pull_resp.status(), StatusCode::OK);
    let pull_body = String::from_utf8(
        axum::body::to_bytes(pull_resp.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(pull_body.contains("\"percent\":100"));
    assert!(pull_body.contains("\"status\":\"success\""));

    // 7. Prompts defaults/reset (while GET /api/settings still omits unsaved prompt:*)
    let defs_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/settings/prompts/defaults")
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(defs_resp.status(), StatusCode::OK);
    let defs_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(defs_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(defs_val.get("prompt:rag").is_some());
    assert!(defs_val.get("prompt:sent_analysis").is_some());

    // Clear API key on update
    let upd_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(format!("/api/providers/{prov_id}"))
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"clearApiKey":true}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(upd_resp.status(), StatusCode::OK);
    let upd_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(upd_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(upd_val["hasApiKey"], false);
}

#[tokio::test]
async fn hybrid_rag_turkish_nfc_fts5_cosine_rrf_and_model_coexistence() {
    let (_dir, state, _app, _admin_tok, _m2, _v) = setup_app_and_users().await;

    // Seed two users and accounts in SQLite
    let (u1, u2, acct1, acct2, email1, email2) = state
        .db
        .call(|conn| {
            let u1: String =
                conn.query_row("SELECT id FROM users WHERE username = 'admin'", [], |r| r.get(0))?;
            let u2: String = conn.query_row(
                "SELECT id FROM users WHERE username = 'member2'",
                [],
                |r| r.get(0),
            )?;
            let ts = now_iso();
            let acct1 = "rag_acct_1".to_string();
            let acct2 = "rag_acct_2".to_string();
            conn.execute(
                "INSERT INTO email_accounts (id, user_id, provider_type, email_address, display_name, credentials_enc, created_at, updated_at)
                 VALUES (?1, ?2, 'imap', 'a@ex.com', 'A', 'enc', ?3, ?3)",
                params![acct1, u1, ts],
            )?;
            conn.execute(
                "INSERT INTO email_accounts (id, user_id, provider_type, email_address, display_name, credentials_enc, created_at, updated_at)
                 VALUES (?1, ?2, 'imap', 'b@ex.com', 'B', 'enc', ?3, ?3)",
                params![acct2, u2, ts],
            )?;
            conn.execute(
                "INSERT INTO email_threads (id, user_id, account_id, subject, latest_received_at, updated_at)
                 VALUES ('t1', ?1, ?2, 'İstanbul Sözleşmesi', ?3, ?3)",
                params![u1, acct1, ts],
            )?;
            conn.execute(
                "INSERT INTO email_threads (id, user_id, account_id, subject, latest_received_at, updated_at)
                 VALUES ('t2', ?1, ?2, 'Gizli Bütçe', ?3, ?3)",
                params![u2, acct2, ts],
            )?;
            let e1 = "e1".to_string();
            let e2 = "e2".to_string();
            conn.execute(
                "INSERT INTO emails (id, user_id, account_id, thread_id, provider_message_id, from_address, subject, received_at, created_at)
                 VALUES (?1, ?2, ?3, 't1', 'p1', 'hukuk@ex.com', 'İstanbul Sözleşmesi', ?4, ?4)",
                params![e1, u1, acct1, ts],
            )?;
            conn.execute(
                "INSERT INTO emails (id, user_id, account_id, thread_id, provider_message_id, from_address, subject, received_at, created_at)
                 VALUES (?1, ?2, ?3, 't2', 'p2', 'gizli@ex.com', 'Gizli Bütçe', ?4, ?4)",
                params![e2, u2, acct2, ts],
            )?;
            Ok((u1, u2, acct1, acct2, e1, e2))
        })
        .await
        .unwrap();

    // 1. Unicode-NFC Turkish preservation
    let turkish_text = "Şirketimizin İstanbul şubesi için kırmızı mühürlü fatura ve sözleşme değerlendirmesi.";
    let chunks = chunk_text_nfc(turkish_text, 2000, 200);
    assert_eq!(chunks.len(), 1);
    assert!(chunks[0].text.contains("kırmızı"));
    assert!(chunks[0].text.contains("şubesi"));

    // 2. Reject NaN / Inf / zero-norm vectors
    assert!(validate_and_encode_vector(&[0.0, 0.0, 0.0]).is_err());
    assert!(validate_and_encode_vector(&[1.0, f32::NAN, 0.0]).is_err());

    // 3. Index under model A (4-dim) AND model B (6-dim) -> model-scoped coexistence
    state
        .rag
        .store_precomputed_chunks(
            IndexChunkInput {
                user_id: u1.clone(),
                account_id: acct1.clone(),
                source_type: "email".to_string(),
                source_id: email1.clone(),
                email_id: Some(email1.clone()),
                title: "İstanbul Sözleşmesi".to_string(),
                sender: "hukuk@ex.com".to_string(),
                received_at: now_iso(),
                content_text: turkish_text.to_string(),
            },
            "bge-m3",
            &chunks,
            &[vec![0.9, 0.1, 0.0, 0.0]],
        )
        .await
        .unwrap();

    state
        .rag
        .store_precomputed_chunks(
            IndexChunkInput {
                user_id: u1.clone(),
                account_id: acct1.clone(),
                source_type: "email".to_string(),
                source_id: email1.clone(),
                email_id: Some(email1.clone()),
                title: "İstanbul Sözleşmesi".to_string(),
                sender: "hukuk@ex.com".to_string(),
                received_at: now_iso(),
                content_text: turkish_text.to_string(),
            },
            "text-embedding-3-small",
            &chunks,
            &[vec![0.8, 0.2, 0.1, 0.0, 0.0, 0.0]],
        )
        .await
        .unwrap();

    // Index user2 secret chunk
    let u2_chunks = chunk_text_nfc("Gizli şirket bütçesi ve maaş tablosu.", 2000, 200);
    state
        .rag
        .store_precomputed_chunks(
            IndexChunkInput {
                user_id: u2.clone(),
                account_id: acct2.clone(),
                source_type: "email".to_string(),
                source_id: email2.clone(),
                email_id: Some(email2.clone()),
                title: "Gizli Bütçe".to_string(),
                sender: "gizli@ex.com".to_string(),
                received_at: now_iso(),
                content_text: "Gizli şirket bütçesi ve maaş tablosu.".to_string(),
            },
            "bge-m3",
            &u2_chunks,
            &[vec![1.0, 0.0, 0.0, 0.0]],
        )
        .await
        .unwrap();

    // Verify both models coexist for u1
    let u1_q = u1.clone();
    let model_counts: Vec<(String, i64)> = state
        .db
        .call(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT embedding_model, vector_dim FROM rag_chunks WHERE user_id = ?1 ORDER BY embedding_model",
            )?;
            let rows = stmt.query_map(params![u1_q], |r| Ok((r.get(0)?, r.get(1)?)))?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
        .await
        .unwrap();
    assert_eq!(
        model_counts,
        vec![
            ("bge-m3".to_string(), 4),
            ("text-embedding-3-small".to_string(), 6),
        ]
    );

    // 4. Hybrid RRF search with Turkish query & FTS5 special characters + user isolation
    let hits = state
        .rag
        .hybrid_search_with_vector(
            &u1,
            "İstanbul sözleşme (fatura:2026) OR *",
            "bge-m3",
            &[0.95, 0.05, 0.0, 0.0],
            Some(&acct1),
            None,
            10,
        )
        .await
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].email_id.as_deref(), Some(email1.as_str()));
    assert!(hits[0].vector_score.unwrap() > 0.99);
    assert!(hits[0].fts_rank.is_some());
    assert!(hits[0].rrf_score > 0.0);

    // 5. Dotless Turkish 'ı' folding fallback test ("kirmizi" finds "kırmızı")
    let folded_hits = state
        .rag
        .hybrid_search_with_vector(
            &u1,
            "kirmizi",
            "bge-m3",
            &[0.0, 0.0, 0.0, 1.0],
            None,
            None,
            10,
        )
        .await
        .unwrap();
    assert_eq!(folded_hits.len(), 1);
    assert!(folded_hits[0].content_text.contains("kırmızı"));

    // Verify FTS5 query sanitizer handles punctuation gracefully
    assert!(sanitize_fts5_query("...").is_none());
}

#[tokio::test]
async fn regression_ssrf_scheme_bypass_uppercase_urls_and_truncated_ollama_pull() {
    let (_dir, _state, app, admin_tok, _m2, _v) = setup_app_and_users().await;

    // 1. Uppercase scheme normalization must not mangle into http://HTTP://...
    assert_eq!(
        AiService::normalize_provider_urls(ProviderKind::Ollama, "HTTP://localhost:11434/"),
        (
            "http://localhost:11434".to_string(),
            "http://localhost:11434/v1".to_string()
        )
    );

    // 2. file:// and ftp:// on discover-models and pull-model must return 403 SSRF_BLOCKED
    for bad_url in ["file:///etc/passwd", "ftp://localhost:11434"] {
        let disc = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/providers/discover-models")
                    .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&json!({
                            "baseUrl": bad_url,
                            "providerKind": "custom"
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(disc.status(), StatusCode::FORBIDDEN, "discover-models must block {bad_url}");
        let disc_body: Value = serde_json::from_slice(
            &axum::body::to_bytes(disc.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(disc_body["code"], "SSRF_BLOCKED");

        let pull = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/providers/pull-model")
                    .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&json!({
                            "baseUrl": bad_url,
                            "model": "llama3"
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(pull.status(), StatusCode::FORBIDDEN, "pull-model must block {bad_url}");
        let pull_body: Value = serde_json::from_slice(
            &axum::body::to_bytes(pull.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(pull_body["code"], "SSRF_BLOCKED");
    }

    // 3. Mocked Ollama /api/pull closing EOF at 50% without status:"success" must emit SSE status:"error"
    let trunc_router = Router::new().route(
        "/api/pull",
        post(|| async {
            let ndjson = "{\"status\":\"downloading\",\"digest\":\"sha256:aaa\",\"total\":1000,\"completed\":500}\n";
            ([(header::CONTENT_TYPE, "application/x-ndjson")], ndjson)
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, trunc_router).await.unwrap();
    });
    let trunc_url = format!("http://127.0.0.1:{}", addr.port());

    let trunc_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/providers/pull-model")
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "baseUrl": trunc_url,
                        "model": "qwen2.5:14b"
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(trunc_resp.status(), StatusCode::OK);
    let sse_body = String::from_utf8(
        axum::body::to_bytes(trunc_resp.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(sse_body.contains("\"percent\":50"), "SSE body: {sse_body}");
    assert!(
        sse_body.contains("\"status\":\"error\""),
        "Truncated pull stream must emit SSE error event: {sse_body}"
    );
}

#[test]
fn regression_chunk_text_nfc_unbroken_sentence_zero_duplicate_overlap() {
    let sentence = "ğĞüÜşŞıİöÖçÇ".repeat(25);
    let chunks = chunk_text_nfc(&sentence, 100, 20);
    assert_eq!(chunks.len(), 4);
    assert_eq!(chunks[3].text.chars().count(), 60);
    for c in &chunks {
        assert!(!c.text.contains(' '));
    }
}

#[tokio::test]
async fn t5_srv_01_ai_queue_active_cancel_and_drop_guard_metrics() {
    use axiom_server::services::ai_queue::CancelOutcome;
    use tokio::sync::Notify;

    let ws = axiom_server::services::ws::WsHub::new();
    let q = Arc::new(AiQueueService::new(Some(ws)));
    assert_eq!(q.get_status().generation_concurrency, 2);

    let started = Arc::new(Notify::new());
    let started_c = Arc::clone(&started);
    let q_run = Arc::clone(&q);

    // 1. Spawn a long-running active task owned by user-a
    let h_active = tokio::spawn(async move {
        q_run
            .run_task(
                QueueLane::Generation,
                TaskPriority::Normal,
                "active_task",
                "Active cancel test",
                Some(TaskUserContext {
                    user_id: Some("user-a".to_string()),
                    username: "alice".to_string(),
                }),
                None,
                move |token| {
                    let s = Arc::clone(&started_c);
                    async move {
                        s.notify_one();
                        token.cancelled().await;
                        Err::<(), String>("cancelled".to_string())
                    }
                },
            )
            .await
    });
    started.notified().await;

    let report = q.get_status();
    assert_eq!(report.active_generations.len(), 1);
    let active_id = report.active_generations[0].id.clone();

    // Cross-user cancel must fail closed (Forbidden)
    let cross = q.cancel_task_authorized(&active_id, "user-b", "bob", false, "steal");
    assert_eq!(cross, CancelOutcome::Forbidden);

    // Owner cancel succeeds and triggers Cancelled outcome
    let cancelled = q.cancel_task_authorized(&active_id, "user-a", "alice", false, "stop");
    assert!(matches!(cancelled, CancelOutcome::Cancelled { .. }));
    let active_res = h_active.await.unwrap();
    assert!(matches!(active_res, Err(QueueTaskError::Cancelled(_))));

    // 2. Drop-while-queued test: set concurrency to 1, fill active slot, queue a second future, then abort it.
    q.set_concurrency(QueueLane::Generation, 1);
    let release = Arc::new(Notify::new());
    let release_c = Arc::clone(&release);
    let started2 = Arc::new(Notify::new());
    let started2_c = Arc::clone(&started2);
    let q_hold = Arc::clone(&q);
    let h_hold = tokio::spawn(async move {
        q_hold
            .run_task(
                QueueLane::Generation,
                TaskPriority::Normal,
                "hold",
                "hold",
                Some(TaskUserContext {
                    user_id: Some("user-a".to_string()),
                    username: "alice".to_string(),
                }),
                None,
                move |_| {
                    let r = Arc::clone(&release_c);
                    let s = Arc::clone(&started2_c);
                    async move {
                        s.notify_one();
                        r.notified().await;
                        Ok::<_, String>(())
                    }
                },
            )
            .await
    });
    started2.notified().await;

    let q_drop = Arc::clone(&q);
    let h_drop = tokio::spawn(async move {
        let _ = q_drop
            .run_task(
                QueueLane::Generation,
                TaskPriority::Normal,
                "drop_me",
                "drop_me",
                Some(TaskUserContext {
                    user_id: Some("user-a".to_string()),
                    username: "alice".to_string(),
                }),
                None,
                |_| async { Ok::<_, String>(()) },
            )
            .await;
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    h_drop.abort();
    let _ = h_drop.await;

    release.notify_one();
    let _ = h_hold.await;

    let after = q.get_status();
    assert_eq!(after.total_active, 0);
    assert_eq!(after.total_queued, 0);
    assert_eq!(after.metrics.total_processed, 1);
    assert_eq!(after.metrics.total_cancelled, 2);
}

#[tokio::test]
async fn t5_srv_04_attachment_text_edit_rechunks_and_reembeds_user_rag() {
    let (_dir, state, app, admin_tok, _m2, _v) = setup_app_and_users().await;

    // Mock OpenAI embeddings returning distinct vectors depending on input content
    let emb_router = Router::new().route(
        "/v1/embeddings",
        post(|Json(body): Json<Value>| async move {
            let inputs: Vec<String> = match &body["input"] {
                Value::Array(arr) => arr
                    .iter()
                    .filter_map(|v| v.as_str().map(ToString::to_string))
                    .collect(),
                Value::String(s) => vec![s.clone()],
                _ => vec![],
            };
            let data: Vec<Value> = inputs
                .iter()
                .enumerate()
                .map(|(i, text)| {
                    let vec = if text.contains("UPDATED_EMBED_KEY") {
                        vec![0.0f32, 1.0, 0.0, 0.0]
                    } else {
                        vec![1.0f32, 0.0, 0.0, 0.0]
                    };
                    json!({ "object": "embedding", "index": i, "embedding": vec })
                })
                .collect();
            Json(json!({ "object": "list", "data": data, "model": "mock-emb" }))
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, emb_router).await.unwrap();
    });

    // Create default provider
    let prov_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/providers")
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "name": "EditEmbProv",
                        "providerKind": "openai",
                        "baseUrl": format!("http://127.0.0.1:{}/v1", addr.port()),
                        "chatModel": "m-chat",
                        "embeddingModel": "mock-emb",
                        "isDefault": true,
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(prov_resp.status(), StatusCode::CREATED);
    let prov_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(prov_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let prov_id = prov_val["id"].as_str().unwrap().to_string();

    // Seed account, thread, email, CAS blob, attachment, and multi-chunk initial RAG rows
    let blob = state.storage.put_bytes(b"initial pdf", "pdf").await.unwrap();
    let sha = blob.sha256.clone();
    let uid: String = state
        .db
        .call({
            let sha_c = sha.clone();
            let pid_c = prov_id.clone();
            move |conn| {
                let uid: String =
                    conn.query_row("SELECT id FROM users WHERE username = 'admin'", [], |r| r.get(0))?;
                let ts = now_iso();
                conn.execute(
                    "INSERT INTO email_accounts (id, user_id, provider_type, email_address, display_name, credentials_enc, llm_provider_id, created_at, updated_at)
                     VALUES ('acc-g4', ?1, 'imap', 'a@ex.com', 'A', 'enc', ?2, ?3, ?3)",
                    params![uid, pid_c, ts],
                )?;
                conn.execute(
                    "INSERT INTO email_threads (id, user_id, account_id, subject, latest_received_at, updated_at)
                     VALUES ('th-g4', ?1, 'acc-g4', 'Contract', ?2, ?2)",
                    params![uid, ts],
                )?;
                conn.execute(
                    "INSERT INTO emails (id, user_id, account_id, thread_id, provider_message_id, from_address, subject, body_plain, analysis_status, received_at, created_at)
                     VALUES ('em-g4', ?1, 'acc-g4', 'th-g4', 'pm-g4', 's@ex.com', 'Contract', 'Body', 'completed', ?2, ?2)",
                    params![uid, ts],
                )?;
                conn.execute(
                    "INSERT INTO cas_blobs (sha256, storage_key, byte_size, mime_type, ocr_status, extracted_text, created_at, updated_at)
                     VALUES (?1, ?2, ?3, 'application/pdf', 'completed', 'OLD_TEXT_ONLY', ?4, ?4)",
                    params![sha_c, blob.storage_key, blob.byte_size as i64, ts],
                )?;
                conn.execute(
                    "INSERT INTO email_attachments (id, email_id, user_id, sha256, original_filename, mime_type, byte_size, created_at)
                     VALUES ('ea-g4', 'em-g4', ?1, ?2, 'doc.pdf', 'application/pdf', ?3, ?4)",
                    params![uid, sha_c, blob.byte_size as i64, ts],
                )?;
                Ok(uid)
            }
        })
        .await
        .unwrap();

    // Seed old RAG chunk with [1, 0, 0, 0]
    let old_vec = vec![1.0f32, 0.0, 0.0, 0.0];
    state
        .rag
        .store_precomputed_chunks(
            IndexChunkInput {
                user_id: uid.clone(),
                account_id: "acc-g4".to_string(),
                source_type: "attachment".to_string(),
                source_id: sha.clone(),
                email_id: Some("em-g4".to_string()),
                title: "Contract [doc.pdf]".to_string(),
                sender: "s@ex.com".to_string(),
                received_at: now_iso(),
                content_text: "OLD_TEXT_ONLY".to_string(),
            },
            "mock-emb",
            &[axiom_server::services::embeddings::TextChunk {
                chunk_index: 0,
                text: "OLD_TEXT_ONLY".to_string(),
            }],
            &[old_vec],
        )
        .await
        .unwrap();

    // Edit attachment text with a multi-chunk payload containing UPDATED_EMBED_KEY
    let new_long_text = format!("UPDATED_EMBED_KEY {}", "token ".repeat(500));
    let put_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(format!("/api/attachments/{sha}/text"))
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({ "editedText": new_long_text })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(put_resp.status(), StatusCode::OK);

    // Verify chunks were re-chunked (>1 chunk) and vector_f32_le was updated to [0, 1, 0, 0]
    let rows: Vec<(i64, String, Vec<u8>)> = state
        .db
        .call({
            let uid_c = uid.clone();
            let sha_c = sha.clone();
            move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT chunk_index, content_text, vector_f32_le
                     FROM rag_chunks
                     WHERE user_id = ?1 AND source_type = 'attachment' AND source_id = ?2
                     ORDER BY chunk_index ASC",
                )?;
                let mapped = stmt.query_map(params![uid_c, sha_c], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })?;
                let mut out = Vec::new();
                for r in mapped {
                    out.push(r?);
                }
                Ok(out)
            }
        })
        .await
        .unwrap();

    assert!(rows.len() >= 2, "expected multi-chunk re-embedding, got {}", rows.len());
    assert!(rows[0].1.contains("UPDATED_EMBED_KEY"));
    let expected_blob = validate_and_encode_vector(&[0.0, 1.0, 0.0, 0.0]).unwrap().0;
    assert_eq!(rows[0].2, expected_blob, "chunk 0 vector must be freshly re-embedded");
}

fn build_minimal_digital_pdf_for_rag(text: &str) -> Vec<u8> {
    use lopdf::content::{Content, Operation};
    use lopdf::{dictionary, Document, Object, Stream};

    let mut doc = Document::with_version("1.5");
    let pages_id = doc.new_object_id();
    let font_id = doc.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type1",
        "BaseFont" => "Helvetica",
    });
    let resources_id = doc.add_object(dictionary! {
        "Font" => dictionary! {
            "F1" => font_id,
        }
    });
    let content = Content {
        operations: vec![
            Operation::new("BT", vec![]),
            Operation::new("Tf", vec!["F1".into(), 12.into()]),
            Operation::new("Td", vec![50.into(), 720.into()]),
            Operation::new("Tj", vec![Object::string_literal(text)]),
            Operation::new("ET", vec![]),
        ],
    };
    let content_id = doc.add_object(Stream::new(dictionary! {}, content.encode().unwrap()));
    let page_id = doc.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "Contents" => content_id,
        "Resources" => resources_id,
        "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
    });
    doc.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => vec![page_id.into()],
            "Count" => 1_i64,
        }),
    );
    let catalog_id = doc.add_object(dictionary! {
        "Type" => "Catalog",
        "Pages" => pages_id,
    });
    doc.trailer.set("Root", catalog_id);
    let mut out = Vec::new();
    doc.save_to(&mut out).unwrap();
    out
}

fn build_minimal_image_pdf_for_rag() -> Vec<u8> {
    use lopdf::content::{Content, Operation};
    use lopdf::{dictionary, Document, Object, Stream};

    let mut doc = Document::with_version("1.5");
    let pages_id = doc.new_object_id();
    let width: usize = 120;
    let height: usize = 60;
    let mut rgb = vec![255u8; width * height * 3];
    for y in 0..height {
        for x in 0..width {
            if (10..50).contains(&y) && (12..108).contains(&x) && (y % 8 < 3 || x % 14 < 3) {
                let idx = (y * width + x) * 3;
                rgb[idx] = 10;
                rgb[idx + 1] = 10;
                rgb[idx + 2] = 10;
            }
        }
    }
    let img_id = doc.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => width as i64,
            "Height" => height as i64,
            "ColorSpace" => "DeviceRGB",
            "BitsPerComponent" => 8,
        },
        rgb,
    ));
    let content = Content {
        operations: vec![
            Operation::new("q", vec![]),
            Operation::new(
                "cm",
                vec![120.into(), 0.into(), 0.into(), 60.into(), 72.into(), 650.into()],
            ),
            Operation::new("Do", vec!["Im1".into()]),
            Operation::new("Q", vec![]),
        ],
    };
    let content_id = doc.add_object(Stream::new(dictionary! {}, content.encode().unwrap()));
    let page_id = doc.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
        "Resources" => dictionary! {},
        "Contents" => content_id,
    });
    doc.add_xobject(page_id, b"Im1", img_id).unwrap();
    doc.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => vec![page_id.into()],
            "Count" => 1_i64,
        }),
    );
    let catalog_id = doc.add_object(dictionary! {
        "Type" => "Catalog",
        "Pages" => pages_id,
    });
    doc.trailer.set("Root", catalog_id);
    let mut out = Vec::new();
    doc.save_to(&mut out).unwrap();
    out
}

#[tokio::test]
async fn t5_srv_08_attachment_rotate_reindexes_new_sha_and_clears_superseded_rag() {
    let (_dir, state, app, admin_tok, _m2, _v) = setup_app_and_users().await;

    // Mock embeddings + Vision OCR returning distinct text & vectors after rotation
    let ai_router = Router::new()
        .route(
            "/v1/embeddings",
            post(|Json(body): Json<Value>| async move {
                let inputs: Vec<String> = match &body["input"] {
                    Value::Array(arr) => arr
                        .iter()
                        .filter_map(|v| v.as_str().map(ToString::to_string))
                        .collect(),
                    Value::String(s) => vec![s.clone()],
                    _ => vec![],
                };
                let data: Vec<Value> = inputs
                    .iter()
                    .enumerate()
                    .map(|(i, text)| {
                        let vec = if text.contains("CLEAN_ROTATED_RAG_TOKEN") {
                            vec![0.0f32, 1.0, 0.0, 0.0]
                        } else {
                            vec![1.0f32, 0.0, 0.0, 0.0]
                        };
                        json!({ "object": "embedding", "index": i, "embedding": vec })
                    })
                    .collect();
                Json(json!({ "object": "list", "data": data, "model": "mock-emb" }))
            }),
        )
        .route(
            "/v1/chat/completions",
            post(|| async {
                Json(json!({
                    "choices": [{
                        "message": { "role": "assistant", "content": "CLEAN_ROTATED_RAG_TOKEN" }
                    }]
                }))
            }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, ai_router).await.unwrap();
    });

    let prov_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/providers")
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "name": "RotEmbProv",
                        "providerKind": "openai",
                        "baseUrl": format!("http://127.0.0.1:{}/v1", addr.port()),
                        "chatModel": "m-chat",
                        "embeddingModel": "mock-emb",
                        "visionModel": "m-vis",
                        "isDefault": true,
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(prov_resp.status(), StatusCode::CREATED);
    let prov_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(prov_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let prov_id = prov_val["id"].as_str().unwrap().to_string();

    // Case 1: Digital PDF rotated with reOcr=false removes old_sha and indexes new_sha
    let pdf_bytes = build_minimal_digital_pdf_for_rag("OLD_PRE_ROTATE_TOKEN");
    let blob = state.storage.put_bytes(&pdf_bytes, "pdf").await.unwrap();
    let old_sha = blob.sha256.clone();

    // Case 2: Scanned image PDF rotated with reOcr=true replaces garbled old_sha with Vision OCR text
    let scanned_bytes = build_minimal_image_pdf_for_rag();
    let scanned_blob = state.storage.put_bytes(&scanned_bytes, "pdf").await.unwrap();
    let scanned_old_sha = scanned_blob.sha256.clone();

    let uid: String = state
        .db
        .call({
            let sha_c = old_sha.clone();
            let s_sha_c = scanned_old_sha.clone();
            let pid_c = prov_id.clone();
            let bkey = blob.storage_key.clone();
            let bsize = blob.byte_size as i64;
            let sbkey = scanned_blob.storage_key.clone();
            let sbsize = scanned_blob.byte_size as i64;
            move |conn| {
                let uid: String =
                    conn.query_row("SELECT id FROM users WHERE username = 'admin'", [], |r| r.get(0))?;
                let ts = now_iso();
                conn.execute(
                    "INSERT INTO email_accounts (id, user_id, provider_type, email_address, display_name, credentials_enc, llm_provider_id, created_at, updated_at)
                     VALUES ('acc-rot-rag', ?1, 'imap', 'a@ex.com', 'A', 'enc', ?2, ?3, ?3)",
                    params![uid, pid_c, ts],
                )?;
                conn.execute(
                    "INSERT INTO email_threads (id, user_id, account_id, subject, latest_received_at, updated_at)
                     VALUES ('th-rot-rag', ?1, 'acc-rot-rag', 'Invoice', ?2, ?2)",
                    params![uid, ts],
                )?;
                conn.execute(
                    "INSERT INTO emails (id, user_id, account_id, thread_id, provider_message_id, from_address, subject, body_plain, analysis_status, received_at, created_at)
                     VALUES ('em-rot-rag', ?1, 'acc-rot-rag', 'th-rot-rag', 'pm-rot-rag', 's@ex.com', 'Invoice', 'Body', 'completed', ?2, ?2)",
                    params![uid, ts],
                )?;
                conn.execute(
                    "INSERT INTO cas_blobs (sha256, storage_key, byte_size, mime_type, ocr_status, extracted_text, created_at, updated_at)
                     VALUES (?1, ?2, ?3, 'application/pdf', 'completed', 'OLD_PRE_ROTATE_TOKEN', ?4, ?4)",
                    params![sha_c, bkey, bsize, ts],
                )?;
                conn.execute(
                    "INSERT INTO email_attachments (id, email_id, user_id, sha256, original_filename, mime_type, byte_size, created_at)
                     VALUES ('ea-rot-rag', 'em-rot-rag', ?1, ?2, 'inv.pdf', 'application/pdf', ?3, ?4)",
                    params![uid, sha_c, bsize, ts],
                )?;
                conn.execute(
                    "INSERT INTO cas_blobs (sha256, storage_key, byte_size, mime_type, ocr_status, extracted_text, created_at, updated_at)
                     VALUES (?1, ?2, ?3, 'application/pdf', 'completed', 'GARBLED_PRE_ROTATE', ?4, ?4)",
                    params![s_sha_c, sbkey, sbsize, ts],
                )?;
                conn.execute(
                    "INSERT INTO email_attachments (id, email_id, user_id, sha256, original_filename, mime_type, byte_size, created_at)
                     VALUES ('ea-rot-scan', 'em-rot-rag', ?1, ?2, 'scan.pdf', 'application/pdf', ?3, ?4)",
                    params![uid, s_sha_c, sbsize, ts],
                )?;
                Ok(uid)
            }
        })
        .await
        .unwrap();

    for (src_sha, label, text) in [
        (&old_sha, "Invoice [inv.pdf]", "OLD_PRE_ROTATE_TOKEN"),
        (&scanned_old_sha, "Invoice [scan.pdf]", "GARBLED_PRE_ROTATE"),
    ] {
        state
            .rag
            .store_precomputed_chunks(
                IndexChunkInput {
                    user_id: uid.clone(),
                    account_id: "acc-rot-rag".to_string(),
                    source_type: "attachment".to_string(),
                    source_id: src_sha.clone(),
                    email_id: Some("em-rot-rag".to_string()),
                    title: label.to_string(),
                    sender: "s@ex.com".to_string(),
                    received_at: now_iso(),
                    content_text: text.to_string(),
                },
                "mock-emb",
                &[axiom_server::services::embeddings::TextChunk {
                    chunk_index: 0,
                    text: text.to_string(),
                }],
                &[vec![1.0f32, 0.0, 0.0, 0.0]],
            )
            .await
            .unwrap();
    }

    // Rotate digital PDF with reOcr: false
    let rot_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/attachments/{old_sha}/rotate"))
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"rotations":{"1":90},"reOcr":false}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(rot_resp.status(), StatusCode::OK);
    let rot_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(rot_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let new_sha = rot_val["newSha256"].as_str().unwrap().to_string();
    assert_ne!(new_sha, old_sha);

    // Rotate scanned PDF with reOcr: true
    let rot_scan_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/attachments/{scanned_old_sha}/rotate"))
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"rotations":{"1":180},"reOcr":true}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(rot_scan_resp.status(), StatusCode::OK);
    let rot_scan_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(rot_scan_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let scanned_new_sha = rot_scan_val["newSha256"].as_str().unwrap().to_string();
    assert_ne!(scanned_new_sha, scanned_old_sha);

    let rows: Vec<(String, String, Vec<u8>)> = state
        .db
        .call({
            let uid_c = uid.clone();
            move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT source_id, content_text, vector_f32_le
                     FROM rag_chunks
                     WHERE user_id = ?1 AND source_type = 'attachment'",
                )?;
                let mapped = stmt.query_map(params![uid_c], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })?;
                Ok(mapped.collect::<Result<Vec<_>, _>>()?)
            }
        })
        .await
        .unwrap();

    let chunk_sources: Vec<&str> = rows.iter().map(|(s, _, _)| s.as_str()).collect();
    assert!(
        !chunk_sources.contains(&old_sha.as_str()),
        "superseded old_sha must be removed from rag_chunks: {chunk_sources:?}"
    );
    assert!(
        chunk_sources.contains(&new_sha.as_str()),
        "active new_sha must be indexed in rag_chunks: {chunk_sources:?}"
    );
    assert!(
        !chunk_sources.contains(&scanned_old_sha.as_str()),
        "superseded scanned_old_sha must be removed from rag_chunks: {chunk_sources:?}"
    );
    let scanned_row = rows
        .iter()
        .find(|(s, _, _)| s == &scanned_new_sha)
        .expect("scanned_new_sha must be indexed in rag_chunks");
    assert!(
        scanned_row.1.contains("CLEAN_ROTATED_RAG_TOKEN"),
        "scanned_new_sha chunk must contain re-OCR text, got: {:?}",
        scanned_row.1
    );
    let expected_rotated_vec = validate_and_encode_vector(&[0.0, 1.0, 0.0, 0.0]).unwrap().0;
    assert_eq!(
        scanned_row.2, expected_rotated_vec,
        "scanned_new_sha chunk must be re-embedded from rotated OCR text"
    );
}

#[tokio::test]
async fn t5_srv_10_shared_attachment_rag_survives_bulk_delete_and_contact_purge() {
    let (_dir, state, app, admin_tok, _m2, _v) = setup_app_and_users().await;

    // Mock embedding endpoint for atomic RAG reindex deduplication check
    let emb_app = Router::new().route(
        "/v1/embeddings",
        post(|Json(body): Json<Value>| async move {
            let inputs = body["input"].as_array().cloned().unwrap_or_default();
            let data: Vec<Value> = inputs
                .iter()
                .enumerate()
                .map(|(i, _)| json!({ "index": i, "embedding": [1.0, 0.0, 0.0, 0.0] }))
                .collect();
            Json(json!({ "data": data }))
        }),
    );
    let emb_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let emb_addr = emb_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(emb_listener, emb_app).await;
    });

    let prov_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/providers")
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "name": "DedupEmb",
                        "providerKind": "openai",
                        "baseUrl": format!("http://{emb_addr}/v1"),
                        "apiKey": "k",
                        "chatModel": "c",
                        "embeddingModel": "bge-m3",
                        "isDefault": true
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(prov_resp.status(), StatusCode::CREATED);

    let shared_sha = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let uid: String = state
        .db
        .call(move |conn| {
            let uid: String =
                conn.query_row("SELECT id FROM users WHERE username = 'admin'", [], |r| r.get(0))?;
            let ts = now_iso();
            conn.execute(
                "INSERT INTO email_accounts (id, user_id, provider_type, email_address, display_name, credentials_enc, created_at, updated_at)
                 VALUES ('acc-s1', ?1, 'imap', 's1@ex.com', 'S1', 'enc', ?2, ?2),
                        ('acc-s2', ?1, 'imap', 's2@ex.com', 'S2', 'enc', ?2, ?2)",
                params![uid, ts],
            )?;
            conn.execute(
                "INSERT INTO email_threads (id, user_id, account_id, subject, latest_received_at, updated_at)
                 VALUES ('ts1', ?1, 'acc-s1', 'Subj 1', '2026-12-01T01:00:00Z', ?2),
                        ('ts2', ?1, 'acc-s1', 'Subj 2', '2026-12-01T02:00:00Z', ?2),
                        ('ts3', ?1, 'acc-s2', 'Subj 3', '2026-12-01T03:00:00Z', ?2)",
                params![uid, ts],
            )?;
            conn.execute(
                "INSERT INTO emails (id, user_id, account_id, thread_id, provider_message_id, from_address, subject, body_plain, analysis_status, received_at, created_at)
                 VALUES ('es1', ?1, 'acc-s1', 'ts1', 'p1', 'alice@ex.com', 'Subj 1', 'Body one', 'completed', '2026-12-01T01:00:00Z', ?2),
                        ('es2', ?1, 'acc-s1', 'ts2', 'p2', 'alice@ex.com', 'Subj 2', 'Body two', 'completed', '2026-12-01T02:00:00Z', ?2),
                        ('es3', ?1, 'acc-s2', 'ts3', 'p3', 'bob@ex.com', 'Subj 3', 'Body three', 'completed', '2026-12-01T03:00:00Z', ?2)",
                params![uid, ts],
            )?;
            conn.execute(
                "INSERT INTO contacts (id, user_id, account_id, email_address, display_name, updated_at)
                 VALUES ('c-alice', ?1, 'acc-s1', 'alice@ex.com', 'Alice', ?2)",
                params![uid, ts],
            )?;
            conn.execute(
                "INSERT INTO cas_blobs (sha256, storage_key, byte_size, mime_type, ocr_status, extracted_text, created_at, updated_at)
                 VALUES (?1, 'bb/bb/shared.pdf', 100, 'application/pdf', 'completed', 'Shared PDF text ZETA99', ?2, ?2)",
                params![shared_sha, ts],
            )?;
            conn.execute(
                "INSERT INTO email_attachments (id, email_id, user_id, sha256, original_filename, mime_type, byte_size, created_at)
                 VALUES ('ea1', 'es1', ?1, ?2, 'doc1.pdf', 'application/pdf', 100, ?3),
                        ('ea2', 'es2', ?1, ?2, 'doc2.pdf', 'application/pdf', 100, ?3),
                        ('ea3', 'es3', ?1, ?2, 'doc3.pdf', 'application/pdf', 100, ?3)",
                params![uid, shared_sha, ts],
            )?;
            Ok(uid)
        })
        .await
        .unwrap();

    // 1. Atomic RAG reindex must deduplicate the 3 shared attachment rows into 1 chunk (linked to latest es3)
    let (_emails, _del, _ins) = state.rag.reindex_user_rag_atomic(&uid, None).await.unwrap();
    let (att_cnt, owner_eid): (i64, String) = state
        .db
        .call({
            let uid_c = uid.clone();
            move |conn| {
                let cnt: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM rag_chunks WHERE user_id = ?1 AND source_type = 'attachment' AND source_id = ?2",
                    params![uid_c, shared_sha],
                    |r| r.get(0),
                )?;
                let eid: String = conn.query_row(
                    "SELECT email_id FROM rag_chunks WHERE user_id = ?1 AND source_type = 'attachment' AND source_id = ?2 LIMIT 1",
                    params![uid_c, shared_sha],
                    |r| r.get(0),
                )?;
                Ok((cnt, eid))
            }
        })
        .await
        .unwrap();
    assert_eq!(att_cnt, 1, "reindex_user_rag_atomic must deduplicate attachment chunks");
    assert_eq!(owner_eid, "es3");

    // 2. Bulk delete es3 (the current owner) -> must re-link to es2!
    let bulk_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PATCH")
                .uri("/api/emails/bulk")
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "ids": ["es3"], "action": "delete" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bulk_resp.status(), StatusCode::OK);

    let owner_after_bulk: String = state
        .db
        .call({
            let uid_c = uid.clone();
            move |conn| {
                conn.query_row(
                    "SELECT email_id FROM rag_chunks WHERE user_id = ?1 AND source_type = 'attachment' AND source_id = ?2 LIMIT 1",
                    params![uid_c, shared_sha],
                    |r| r.get(0),
                )
                .map_err(Into::into)
            }
        })
        .await
        .unwrap();
    assert_eq!(owner_after_bulk, "es2");

    // 3. Re-add es3 and purge alice@ex.com (which owns es1 and es2) -> must re-link to surviving bob@ex.com (es3)!
    state
        .db
        .call({
            let uid_c = uid.clone();
            move |conn| {
                let ts = now_iso();
                conn.execute(
                    "INSERT INTO email_threads (id, user_id, account_id, subject, latest_received_at, updated_at)
                     VALUES ('ts3b', ?1, 'acc-s2', 'Subj 3b', '2026-12-01T03:00:00Z', ?2)",
                    params![uid_c, ts],
                )?;
                conn.execute(
                    "INSERT INTO emails (id, user_id, account_id, thread_id, provider_message_id, from_address, subject, body_plain, analysis_status, received_at, created_at)
                     VALUES ('es3b', ?1, 'acc-s2', 'ts3b', 'p3b', 'bob@ex.com', 'Subj 3b', 'Body three b', 'completed', '2026-12-01T03:00:00Z', ?2)",
                    params![uid_c, ts],
                )?;
                conn.execute(
                    "INSERT INTO email_attachments (id, email_id, user_id, sha256, original_filename, mime_type, byte_size, created_at)
                     VALUES ('ea3b', 'es3b', ?1, ?2, 'doc3b.pdf', 'application/pdf', 100, ?3)",
                    params![uid_c, shared_sha, ts],
                )?;
                Ok(())
            }
        })
        .await
        .unwrap();

    let purge_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/api/contacts/c-alice/purge")
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(purge_resp.status(), StatusCode::OK);

    let owner_after_purge: String = state
        .db
        .call(move |conn| {
            conn.query_row(
                "SELECT email_id FROM rag_chunks WHERE user_id = ?1 AND source_type = 'attachment' AND source_id = ?2 LIMIT 1",
                params![uid, shared_sha],
                |r| r.get(0),
            )
            .map_err(Into::into)
        })
        .await
        .unwrap();
    assert_eq!(owner_after_purge, "es3b");
}

#[tokio::test]
async fn t5_srv_12_selective_rotate_relinks_old_sha_rag_to_surviving_account() {
    let (_dir, state, app, admin_tok, _m2, _v) = setup_app_and_users().await;

    let ai_router = Router::new()
        .route(
            "/v1/embeddings",
            post(|Json(body): Json<Value>| async move {
                let inputs: Vec<String> = match &body["input"] {
                    Value::Array(arr) => arr
                        .iter()
                        .filter_map(|v| v.as_str().map(ToString::to_string))
                        .collect(),
                    Value::String(s) => vec![s.clone()],
                    _ => vec![],
                };
                let data: Vec<Value> = inputs
                    .iter()
                    .enumerate()
                    .map(|(i, _)| json!({ "object": "embedding", "index": i, "embedding": [1.0f32, 0.0, 0.0, 0.0] }))
                    .collect();
                Json(json!({ "object": "list", "data": data, "model": "bge-m3" }))
            }),
        )
        .route(
            "/v1/chat/completions",
            post(|| async {
                Json(json!({
                    "choices": [{
                        "message": { "role": "assistant", "content": "OK" }
                    }]
                }))
            }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, ai_router).await;
    });

    let prov_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/providers")
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "name": "SelRotProv",
                        "providerKind": "openai",
                        "baseUrl": format!("http://127.0.0.1:{}/v1", addr.port()),
                        "chatModel": "c",
                        "embeddingModel": "bge-m3",
                        "isDefault": true,
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(prov_resp.status(), StatusCode::CREATED);
    let prov_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(prov_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let prov_id = prov_val["id"].as_str().unwrap().to_string();

    let pdf_bytes = build_minimal_digital_pdf_for_rag("SharedSecretRotateProbeToken");
    let blob = state.storage.put_bytes(&pdf_bytes, "pdf").await.unwrap();
    let old_sha = blob.sha256.clone();

    let uid: String = state
        .db
        .call({
            let sha_c = old_sha.clone();
            let pid_c = prov_id.clone();
            let bkey = blob.storage_key.clone();
            let bsize = blob.byte_size as i64;
            move |conn| {
                let uid: String =
                    conn.query_row("SELECT id FROM users WHERE username = 'admin'", [], |r| r.get(0))?;
                let ts = now_iso();
                conn.execute(
                    "INSERT INTO email_accounts (id, user_id, provider_type, email_address, display_name, credentials_enc, llm_provider_id, created_at, updated_at)
                     VALUES ('acc-rot-a', ?1, 'imap', 'a@example.com', 'Acct A', 'enc', ?2, ?3, ?3),
                            ('acc-rot-b', ?1, 'imap', 'b@example.com', 'Acct B', 'enc', ?2, ?3, ?3)",
                    params![uid, pid_c, ts],
                )?;
                conn.execute(
                    "INSERT INTO email_threads (id, user_id, account_id, subject, latest_received_at, updated_at)
                     VALUES ('th-rot-a', ?1, 'acc-rot-a', 'Subj A', '2026-12-01T00:00:00Z', ?2),
                            ('th-rot-b', ?1, 'acc-rot-b', 'Subj B', '2026-12-02T00:00:00Z', ?2)",
                    params![uid, ts],
                )?;
                conn.execute(
                    "INSERT INTO emails (id, user_id, account_id, thread_id, provider_message_id, from_address, subject, body_plain, analysis_status, received_at, created_at)
                     VALUES ('em-rot-a', ?1, 'acc-rot-a', 'th-rot-a', 'pm-a', 'a@example.com', 'Subj A', 'Body A', 'completed', '2026-12-01T00:00:00Z', ?2),
                            ('em-rot-b', ?1, 'acc-rot-b', 'th-rot-b', 'pm-b', 'b@example.com', 'Subj B', 'Body B', 'completed', '2026-12-02T00:00:00Z', ?2)",
                    params![uid, ts],
                )?;
                conn.execute(
                    "INSERT INTO cas_blobs (sha256, storage_key, byte_size, mime_type, ocr_status, extracted_text, created_at, updated_at)
                     VALUES (?1, ?2, ?3, 'application/pdf', 'completed', 'SharedSecretRotateProbeToken', ?4, ?4)",
                    params![sha_c, bkey, bsize, ts],
                )?;
                conn.execute(
                    "INSERT INTO email_attachments (id, email_id, user_id, sha256, original_filename, mime_type, byte_size, created_at)
                     VALUES ('att-rot-a', 'em-rot-a', ?1, ?2, 'shared.pdf', 'application/pdf', ?3, ?4),
                            ('att-rot-b', 'em-rot-b', ?1, ?2, 'shared.pdf', 'application/pdf', ?3, ?4)",
                    params![uid, sha_c, bsize, ts],
                )?;
                Ok(uid)
            }
        })
        .await
        .unwrap();

    // Initial atomic reindex links old_sha once to newer em-rot-b / acc-rot-b
    let (_emails, _del, _ins) = state.rag.reindex_user_rag_atomic(&uid, None).await.unwrap();

    // Rotate ONLY att-rot-b on em-rot-b (leaving att-rot-a on em-rot-a active with old_sha)
    let rot_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/attachments/{old_sha}/rotate"))
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "rotations": { "1": 90 }, "emailAttachmentId": "att-rot-b" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(rot_resp.status(), StatusCode::OK);
    let rot_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(rot_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let new_sha = rot_val["newSha256"].as_str().unwrap().to_string();
    assert_ne!(new_sha, old_sha);

    // Surviving old_sha chunks must be relinked to em-rot-a / acc-rot-a, NOT left on em-rot-b / acc-rot-b
    let acct_a_hits = state
        .rag
        .hybrid_search(HybridSearchRequest {
            user_id: uid.clone(),
            account_id: Some("acc-rot-a".to_string()),
            email_id: None,
            project_id: None,
            embedding_model_override: None,
            query: "SharedSecretRotateProbeToken".to_string(),
            limit: 10,
        })
        .await
        .unwrap();
    let att_a_hit = acct_a_hits
        .iter()
        .find(|h| h.source_type == "attachment" && h.source_id == old_sha)
        .unwrap_or_else(|| {
            panic!("surviving acc-rot-a must retain old_sha attachment hit, got: {acct_a_hits:?}")
        });
    assert_eq!(att_a_hit.email_id.as_deref(), Some("em-rot-a"));
    assert_eq!(att_a_hit.title, "Subj A [shared.pdf]");

    let acct_b_hits = state
        .rag
        .hybrid_search(HybridSearchRequest {
            user_id: uid.clone(),
            account_id: Some("acc-rot-b".to_string()),
            email_id: None,
            project_id: None,
            embedding_model_override: None,
            query: "SharedSecretRotateProbeToken".to_string(),
            limit: 10,
        })
        .await
        .unwrap();
    assert!(
        !acct_b_hits
            .iter()
            .any(|h| h.source_type == "attachment" && h.source_id == old_sha),
        "rotated acc-rot-b must NOT retain phantom old_sha chunks, got: {acct_b_hits:?}"
    );
    assert!(
        acct_b_hits
            .iter()
            .any(|h| h.source_type == "attachment" && h.source_id == new_sha && h.email_id.as_deref() == Some("em-rot-b")),
        "rotated acc-rot-b should have new_sha chunk on em-rot-b, got: {acct_b_hits:?}"
    );
}

#[tokio::test]
async fn unreachable_pinned_provider_fails_over_fast_to_default_lmstudio_with_cold_model_load() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let (_dir, state, _app, _admin_tok, _m2, _v) = setup_app_and_users().await;

    // Closed port for unreachable pinned override provider
    let closed_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let closed_port = closed_listener.local_addr().unwrap().port();
    drop(closed_listener);

    // Mock LM Studio server bound ONLY to IPv4 127.0.0.1 (while provider URL uses `localhost`)
    let loaded_models = Arc::new(Mutex::new(Vec::<String>::new()));
    let is_loaded = Arc::new(AtomicBool::new(false));

    let loaded_models_load = loaded_models.clone();
    let is_loaded_load = is_loaded.clone();
    let is_loaded_chat = is_loaded.clone();

    let mock_lms = Router::new()
        .route(
            "/v1/chat/completions",
            post(move |Json(_body): Json<Value>| {
                let loaded_flag = is_loaded_chat.clone();
                async move {
                    if !loaded_flag.load(Ordering::SeqCst) {
                        (
                            StatusCode::BAD_REQUEST,
                            Json(json!({
                                "error": {
                                    "message": "No model loaded. Please load google/gemma-4-e4b first.",
                                    "code": "model_not_found"
                                }
                            })),
                        )
                    } else {
                        (
                            StatusCode::OK,
                            Json(json!({
                                "choices": [{
                                    "message": {
                                        "role": "assistant",
                                        "content": "{\"classification\":\"actionable\",\"priority\":\"high\",\"sentiment\":\"neutral\",\"summary\":\"Loaded via JIT fallback\",\"actionItems\":[]}"
                                    }
                                }]
                            })),
                        )
                    }
                }
            }),
        )
        .route(
            "/api/v1/models/load",
            post(move |Json(body): Json<Value>| {
                let models_rec = loaded_models_load.clone();
                let loaded_flag = is_loaded_load.clone();
                async move {
                    let model_id = body["model"].as_str().unwrap_or_default().to_string();
                    models_rec.lock().unwrap().push(model_id);
                    loaded_flag.store(true, Ordering::SeqCst);
                    (StatusCode::OK, Json(json!({ "status": "loaded" })))
                }
            }),
        )
        .route(
            "/v1/embeddings",
            post(|Json(body): Json<Value>| async move {
                let count = body["input"].as_array().map(|a| a.len()).unwrap_or(1);
                let data: Vec<Value> = (0..count)
                    .map(|idx| {
                        json!({
                            "index": idx,
                            "embedding": [0.5, 0.5, 0.5, 0.5]
                        })
                    })
                    .collect();
                (StatusCode::OK, Json(json!({ "data": data })))
            }),
        );

    let lms_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let lms_port = lms_listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(lms_listener, mock_lms).await;
    });

    let cred_enc = state.crypto.encrypt("{}").unwrap();
    let email_id = "em-failover-lms-1".to_string();
    let email_id_q = email_id.clone();

    state
        .db
        .call(move |conn| {
            let uid: String =
                conn.query_row("SELECT id FROM users WHERE username = 'admin'", [], |r| r.get(0))?;
            let ts = now_iso();

            // 1. Pinned unreachable override provider (`max_retries = 2`, `timeout_secs = 120`)
            conn.execute(
                "INSERT INTO llm_providers (
                    id, user_id, name, provider_kind, base_url, chat_model, embedding_model,
                    is_default, temperature, timeout_secs, max_retries, created_at, updated_at
                 ) VALUES (
                    'prov_pinned_dead', ?1, 'Stale Server LMS', 'lmstudio', ?2,
                    'qwen3.5_v4@q8_0_trained', 'text-embedding-bge-m3',
                    0, 0.2, 120, 2, ?3, ?3
                 )",
                params![uid, format!("http://127.0.0.1:{closed_port}/v1"), ts],
            )?;

            // 2. Working local default provider using `localhost` URL
            conn.execute(
                "INSERT INTO llm_providers (
                    id, user_id, name, provider_kind, base_url, chat_model, embedding_model,
                    is_default, temperature, timeout_secs, max_retries, created_at, updated_at
                 ) VALUES (
                    'prov_local_default', ?1, 'Local LMS', 'lmstudio', ?2,
                    'google/gemma-4-e4b', 'text-embedding-bge-m3',
                    1, 0.2, 120, 2, ?3, ?3
                 )",
                params![uid, format!("http://localhost:{lms_port}/v1"), ts],
            )?;

            // 3. Mailbox pinned to `prov_pinned_dead`
            conn.execute(
                "INSERT INTO email_accounts (
                    id, user_id, provider_type, email_address, display_name,
                    credentials_enc, llm_provider_id, created_at, updated_at
                 ) VALUES (
                    'acct_failover_1', ?1, 'imap', 'user@example.org', 'Test User',
                    ?2, 'prov_pinned_dead', ?3, ?3
                 )",
                params![uid, cred_enc, ts],
            )?;

            conn.execute(
                "INSERT INTO email_threads (
                    id, user_id, account_id, subject, latest_received_at, updated_at
                 ) VALUES (
                    'thr_failover_1', ?1, 'acct_failover_1', 'Q4 Budget Proposal', ?2, ?2
                 )",
                params![uid, ts],
            )?;

            conn.execute(
                "INSERT INTO emails (
                    id, user_id, account_id, thread_id, provider_message_id,
                    from_address, subject, body_plain, analysis_status, received_at, created_at
                 ) VALUES (
                    ?1, ?2, 'acct_failover_1', 'thr_failover_1', 'msg_failover_1',
                    'finance@example.org', 'Q4 Budget Proposal',
                    'Please review and approve the Q4 budget proposal before Friday.',
                    'pending', ?3, ?3
                 )",
                params![email_id_q, uid, ts],
            )?;

            Ok(())
        })
        .await
        .unwrap();

    let started = std::time::Instant::now();
    state
        .pipeline
        .analyze_email(&email_id)
        .await
        .expect("analyze_email must fail over from dead pinned provider to default LM Studio and cold-load model");
    let elapsed = started.elapsed();

    assert!(
        elapsed < Duration::from_secs(5),
        "Failover + cold-load should complete in < 5s without retrying dead endpoint for 120s, took {elapsed:?}"
    );
    assert_eq!(
        *loaded_models.lock().unwrap(),
        vec!["google/gemma-4-e4b".to_string()],
        "LM Studio /api/v1/models/load should be called once for cold unloaded model"
    );

    let email_id_check = email_id.clone();
    let (status, summary, chunk_count): (String, Option<String>, i64) = state
        .db
        .call(move |conn| {
            let (st, sum): (String, Option<String>) = conn.query_row(
                "SELECT analysis_status, ai_summary FROM emails WHERE id = ?1",
                params![email_id_check],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let chunks: i64 = conn.query_row(
                "SELECT COUNT(*) FROM rag_chunks WHERE source_id = ?1",
                params![email_id_check],
                |r| r.get(0),
            )?;
            Ok((st, sum, chunks))
        })
        .await
        .unwrap();

    assert_eq!(status, "completed");
    assert_eq!(summary.as_deref(), Some("Loaded via JIT fallback"));
    assert!(
        chunk_count >= 1,
        "Embeddings should also fail over from dead pinned provider to default LM Studio"
    );
}

#[tokio::test]
async fn switching_default_provider_cancels_hung_override_resets_queued_to_pending_and_respects_opt_out() {
    let (_dir, state, app, admin_tok, _m2, _v) = setup_app_and_users().await;
    // Pin generation concurrency to 1 for deterministic 1-active + 2-queued cancellation assertions
    state.ai.queue().set_concurrency(QueueLane::Generation, 1);

    // 1. Hung provider server: signals when e1 connects, then holds connection open forever
    let hung_started = Arc::new(tokio::sync::Notify::new());
    let hung_started_route = hung_started.clone();
    let hung_router = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let n = hung_started_route.clone();
            async move {
                n.notify_waiters();
                std::future::pending::<(StatusCode, Json<Value>)>().await
            }
        }),
    );
    let hung_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hung_port = hung_listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(hung_listener, hung_router).await;
    });

    // 2. Fast working local provider server
    let fast_router = Router::new()
        .route(
            "/v1/chat/completions",
            post(|| async move {
                (
                    StatusCode::OK,
                    Json(json!({
                        "choices": [{
                            "message": {
                                "role": "assistant",
                                "content": "{\"classification\":\"actionable\",\"priority\":\"medium\",\"sentiment\":\"neutral\",\"summary\":\"Completed on new default\",\"actionItems\":[]}"
                            }
                        }]
                    })),
                )
            }),
        )
        .route(
            "/v1/embeddings",
            post(|Json(body): Json<Value>| async move {
                let count = body["input"].as_array().map(|a| a.len()).unwrap_or(1);
                let data: Vec<Value> = (0..count)
                    .map(|idx| json!({ "index": idx, "embedding": [0.25, 0.75, 0.5, 0.1] }))
                    .collect();
                (StatusCode::OK, Json(json!({ "data": data })))
            }),
        );
    let fast_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fast_port = fast_listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(fast_listener, fast_router).await;
    });

    let cred_enc = state.crypto.encrypt("{}").unwrap();
    let uid: String = state
        .db
        .call(move |conn| {
            let uid: String =
                conn.query_row("SELECT id FROM users WHERE username = 'admin'", [], |r| r.get(0))?;
            let ts = now_iso();

            conn.execute(
                "INSERT INTO llm_providers (
                    id, user_id, name, provider_kind, base_url, chat_model, embedding_model,
                    is_default, temperature, timeout_secs, max_retries, created_at, updated_at
                 ) VALUES (
                    'prov_hung', ?1, 'Hung Remote LMS', 'lmstudio', ?2,
                    'hung-model', 'bge-m3', 1, 0.2, 120, 2, ?3, ?3
                 )",
                params![uid, format!("http://127.0.0.1:{hung_port}/v1"), ts],
            )?;

            conn.execute(
                "INSERT INTO email_accounts (
                    id, user_id, provider_type, email_address, display_name,
                    credentials_enc, llm_provider_id, created_at, updated_at
                 ) VALUES (
                    'acct_switch_1', ?1, 'imap', 'user@example.org', 'Test User',
                    ?2, 'prov_hung', ?3, ?3
                 )",
                params![uid, cred_enc, ts],
            )?;

            conn.execute(
                "INSERT INTO email_threads (
                    id, user_id, account_id, subject, latest_received_at, updated_at
                 ) VALUES (
                    'thr_switch_1', ?1, 'acct_switch_1', 'Switch Provider Test', ?2, ?2
                 )",
                params![uid, ts],
            )?;

            for eid in ["e_sw_1", "e_sw_2", "e_sw_3"] {
                conn.execute(
                    "INSERT INTO emails (
                        id, user_id, account_id, thread_id, provider_message_id,
                        from_address, subject, body_plain, analysis_status, received_at, created_at
                     ) VALUES (
                        ?1, ?2, 'acct_switch_1', 'thr_switch_1', ?1,
                        'ops@example.org', 'Switch Provider Test',
                        'Review quarterly deployment checklist.', 'pending', ?3, ?3
                     )",
                    params![eid, uid, ts],
                )?;
            }
            Ok(uid)
        })
        .await
        .unwrap();

    // Start e_sw_1 first so it deterministically acquires the single active Generation slot
    let e1_entered = hung_started.notified();
    let pipe1 = state.pipeline.clone();
    tokio::spawn(async move {
        let _ = pipe1.analyze_email("e_sw_1").await;
    });
    tokio::time::timeout(Duration::from_secs(3), e1_entered)
        .await
        .expect("e_sw_1 should reach hung provider");

    // Enqueue e_sw_2 and e_sw_3 behind e_sw_1
    for eid in ["e_sw_2", "e_sw_3"] {
        let pipe = state.pipeline.clone();
        let eid_s = eid.to_string();
        tokio::spawn(async move {
            let _ = pipe.analyze_email(&eid_s).await;
        });
    }

    // Wait until e_sw_2 and e_sw_3 are queued in AiQueueService
    for _ in 0..100 {
        let rep = state.ai.queue().get_status_for_user(Some(&uid), false);
        if rep.active_generations.len() == 1 && rep.queued_generations.len() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let rep_before = state.ai.queue().get_status_for_user(Some(&uid), false);
    assert_eq!(rep_before.active_generations.len(), 1);
    assert_eq!(rep_before.queued_generations.len(), 2);

    // CRITICAL ASSERTION: Only active e_sw_1 is 'processing'; queued e_sw_2 & e_sw_3 must stay 'pending'!
    let statuses_while_queued: Vec<(String, String)> = state
        .db
        .call(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, analysis_status FROM emails WHERE id IN ('e_sw_1', 'e_sw_2', 'e_sw_3') ORDER BY id ASC",
            )?;
            let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
            let mut v = Vec::new();
            for r in rows {
                v.push(r?);
            }
            Ok(v)
        })
        .await
        .unwrap();
    assert_eq!(
        statuses_while_queued,
        vec![
            ("e_sw_1".to_string(), "processing".to_string()),
            ("e_sw_2".to_string(), "pending".to_string()),
            ("e_sw_3".to_string(), "pending".to_string()),
        ],
        "Queued emails waiting for an active AI slot must remain 'pending', not 'processing'"
    );

    // Enqueue an interactive "chat_stream" task for the same user to verify scoped cancellation skips it
    let (chat_release_tx, chat_release_rx) = tokio::sync::oneshot::channel::<()>();
    let queue_for_chat = state.ai.queue().clone();
    let uid_for_chat = uid.clone();
    let chat_handle = tokio::spawn(async move {
        queue_for_chat
            .run_task(
                QueueLane::Generation,
                TaskPriority::High,
                "chat_stream",
                "Interactive user chat stream",
                Some(TaskUserContext {
                    user_id: Some(uid_for_chat),
                    username: "admin".to_string(),
                }),
                None,
                move |_cancel| async move {
                    let _ = chat_release_rx.await;
                    Ok("chat_ok".to_string())
                },
            )
            .await
    });
    for _ in 0..50 {
        let rep = state.ai.queue().get_status_for_user(Some(&uid), false);
        if rep.queued_generations.len() == 3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Create new Default provider (omitting applyToAllMailboxes -> defaults to true)
    let create_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/providers")
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "name": "Fast Local LMS",
                        "providerKind": "lmstudio",
                        "baseUrl": format!("http://127.0.0.1:{fast_port}/v1"),
                        "chatModel": "google/gemma-4-e4b",
                        "embeddingModel": "text-embedding-bge-m3",
                        "isDefault": true
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(create_resp.status(), StatusCode::CREATED);
    let created_dto: Value = serde_json::from_slice(
        &axum::body::to_bytes(create_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let fast_prov_id = created_dto["id"].as_str().unwrap().to_string();

    // Release interactive chat task and verify it was NOT cancelled by background cancel
    let _ = chat_release_tx.send(());
    let chat_res = tokio::time::timeout(Duration::from_secs(3), chat_handle)
        .await
        .expect("chat_stream should finish promptly")
        .unwrap();
    assert_eq!(chat_res.expect("chat_stream must NOT be cancelled"), "chat_ok");

    // Verify acct_switch_1.llm_provider_id was cleared to NULL
    let acct_prov_after_create: Option<String> = state
        .db
        .call(|conn| {
            conn.query_row(
                "SELECT llm_provider_id FROM email_accounts WHERE id = 'acct_switch_1'",
                [],
                |r| r.get(0),
            )
            .map_err(Into::into)
        })
        .await
        .unwrap();
    assert_eq!(
        acct_prov_after_create, None,
        "Creating a new Default provider should auto-clear stale mailbox overrides by default"
    );

    // Wait for e_sw_1, e_sw_2, e_sw_3 to all reach 'completed' on prov_fast_local
    let mut all_completed = false;
    for _ in 0..100 {
        let done_count: i64 = state
            .db
            .call(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM emails
                     WHERE id IN ('e_sw_1', 'e_sw_2', 'e_sw_3')
                       AND analysis_status = 'completed'
                       AND ai_summary = 'Completed on new default'",
                    [],
                    |r| r.get(0),
                )
                .map_err(Into::into)
            })
            .await
            .unwrap();
        if done_count == 3 {
            all_completed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        all_completed,
        "All 3 previously hung/queued emails must automatically complete against the new default provider"
    );

    // 3. Re-pin acct_switch_1, then PUT /api/providers/{id} with applyToAllMailboxes: false -> override preserved!
    let fast_prov_for_pin = fast_prov_id.clone();
    state
        .db
        .call(move |conn| {
            conn.execute(
                "UPDATE email_accounts SET llm_provider_id = ?1 WHERE id = 'acct_switch_1'",
                params![fast_prov_for_pin],
            )?;
            // Also seed an orphaned 'processing' email (not in in_flight_analysis) to test orphan recovery
            let uid_q: String =
                conn.query_row("SELECT id FROM users WHERE username = 'admin'", [], |r| r.get(0))?;
            let ts = now_iso();
            conn.execute(
                "INSERT INTO emails (
                    id, user_id, account_id, thread_id, provider_message_id,
                    from_address, subject, body_plain, analysis_status, received_at, created_at
                 ) VALUES (
                    'e_sw_orphan', ?1, 'acct_switch_1', 'thr_switch_1', 'e_sw_orphan',
                    'ops@example.org', 'Orphaned Processing Email',
                    'Recover orphaned processing row.', 'processing', ?2, ?2
                 )",
                params![uid_q, ts],
            )?;
            Ok(())
        })
        .await
        .unwrap();

    let put_opt_out = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(format!("/api/providers/{fast_prov_id}"))
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "isDefault": true,
                        "applyToAllMailboxes": false
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(put_opt_out.status(), StatusCode::OK);

    let acct_prov_after_opt_out: Option<String> = state
        .db
        .call(|conn| {
            conn.query_row(
                "SELECT llm_provider_id FROM email_accounts WHERE id = 'acct_switch_1'",
                [],
                |r| r.get(0),
            )
            .map_err(Into::into)
        })
        .await
        .unwrap();
    assert_eq!(
        acct_prov_after_opt_out.as_deref(),
        Some(fast_prov_id.as_str()),
        "Explicit applyToAllMailboxes: false must preserve intentional per-mailbox override"
    );

    // 4. POST /api/providers/use-default-everywhere clears overrides and recovers orphaned 'processing' rows
    let use_def_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/providers/use-default-everywhere")
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(use_def_resp.status(), StatusCode::OK);
    let use_def_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(use_def_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(use_def_val["clearedAccounts"], 1);
    assert!(use_def_val["requeuedEmails"].as_u64().unwrap_or(0) >= 1);

    let acct_prov_after_reset: Option<String> = state
        .db
        .call(|conn| {
            conn.query_row(
                "SELECT llm_provider_id FROM email_accounts WHERE id = 'acct_switch_1'",
                [],
                |r| r.get(0),
            )
            .map_err(Into::into)
        })
        .await
        .unwrap();
    assert_eq!(acct_prov_after_reset, None);

    let mut orphan_completed = false;
    for _ in 0..100 {
        let st: String = state
            .db
            .call(|conn| {
                conn.query_row(
                    "SELECT analysis_status FROM emails WHERE id = 'e_sw_orphan'",
                    [],
                    |r| r.get(0),
                )
                .map_err(Into::into)
            })
            .await
            .unwrap();
        if st == "completed" {
            orphan_completed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        orphan_completed,
        "Orphaned 'processing' email must be reset to 'pending' and analyzed to 'completed'"
    );
}

#[tokio::test]
async fn cancelling_inflight_vision_ocr_on_default_switch_preserves_blob_and_reanalyzes_with_new_default() {
    let (_dir, state, app, admin_tok, _m2, _v) = setup_app_and_users().await;

    // Hung provider server (accepts TCP + HTTP request, never responds)
    let ocr_hung_entered = Arc::new(tokio::sync::Notify::new());
    let ocr_hung_route = ocr_hung_entered.clone();
    let hung_router = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let n = ocr_hung_route.clone();
            async move {
                n.notify_waiters();
                std::future::pending::<(StatusCode, Json<Value>)>().await
            }
        }),
    );
    let hung_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hung_port = hung_listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(hung_listener, hung_router).await;
    });

    // Fast replacement default provider handling both Vision OCR (array content) and JSON email analysis
    let fast_router = Router::new()
        .route(
            "/v1/chat/completions",
            post(|Json(body): Json<Value>| async move {
                let is_vision = body["messages"]
                    .as_array()
                    .and_then(|m| m.first())
                    .map(|first| first["content"].is_array())
                    .unwrap_or(false);
                let reply = if is_vision {
                    "VISION_SCANNED_BUDGET_TOKEN"
                } else {
                    "{\"classification\":\"actionable\",\"priority\":\"high\",\"sentiment\":\"neutral\",\"summary\":\"Summary with scanned attachment\",\"actionItems\":[]}"
                };
                (
                    StatusCode::OK,
                    Json(json!({
                        "choices": [{
                            "message": { "role": "assistant", "content": reply }
                        }]
                    })),
                )
            }),
        )
        .route(
            "/v1/embeddings",
            post(|Json(body): Json<Value>| async move {
                let count = body["input"].as_array().map(|a| a.len()).unwrap_or(1);
                let data: Vec<Value> = (0..count)
                    .map(|idx| json!({ "index": idx, "embedding": [0.3, 0.7, 0.2, 0.4] }))
                    .collect();
                (StatusCode::OK, Json(json!({ "data": data })))
            }),
        );
    let fast_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fast_port = fast_listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(fast_listener, fast_router).await;
    });

    let scanned_bytes = build_minimal_image_pdf_for_rag();
    let scanned_blob = state.storage.put_bytes(&scanned_bytes, "pdf").await.unwrap();
    let scanned_sha = scanned_blob.sha256.clone();
    let scanned_key = scanned_blob.storage_key.clone();
    let scanned_size = scanned_blob.byte_size as i64;
    let cred_enc = state.crypto.encrypt("{}").unwrap();

    let sha_db = scanned_sha.clone();
    state
        .db
        .call(move |conn| {
            let uid: String =
                conn.query_row("SELECT id FROM users WHERE username = 'admin'", [], |r| r.get(0))?;
            let ts = now_iso();

            conn.execute(
                "INSERT INTO llm_providers (
                    id, user_id, name, provider_kind, base_url, chat_model, vision_model, embedding_model,
                    is_default, temperature, timeout_secs, max_retries, created_at, updated_at
                 ) VALUES (
                    'prov_hung_ocr', ?1, 'Hung Vision LMS', 'lmstudio', ?2,
                    'hung-chat', 'hung-vision', 'bge-m3', 1, 0.2, 120, 2, ?3, ?3
                 )",
                params![uid, format!("http://127.0.0.1:{hung_port}/v1"), ts],
            )?;

            // Pin mailbox to prov_hung_ocr as well so stale pre-loaded `acct.llm_provider_id` would hit prov_hung_ocr
            conn.execute(
                "INSERT INTO email_accounts (
                    id, user_id, provider_type, email_address, display_name,
                    credentials_enc, llm_provider_id, created_at, updated_at
                 ) VALUES (
                    'acct_ocr_cancel', ?1, 'imap', 'user@example.org', 'Test User',
                    ?2, 'prov_hung_ocr', ?3, ?3
                 )",
                params![uid, cred_enc, ts],
            )?;

            conn.execute(
                "INSERT INTO email_threads (
                    id, user_id, account_id, subject, latest_received_at, updated_at
                 ) VALUES (
                    'thr_ocr_cancel', ?1, 'acct_ocr_cancel', 'Scanned Invoice', ?2, ?2
                 )",
                params![uid, ts],
            )?;

            conn.execute(
                "INSERT INTO emails (
                    id, user_id, account_id, thread_id, provider_message_id,
                    from_address, subject, body_plain, analysis_status, received_at, created_at
                 ) VALUES (
                    'e_ocr_cancel_1', ?1, 'acct_ocr_cancel', 'thr_ocr_cancel', 'pm_ocr_cancel_1',
                    'billing@example.org', 'Scanned Invoice', 'Please see attached scan.',
                    'pending', ?2, ?2
                 )",
                params![uid, ts],
            )?;

            conn.execute(
                "INSERT INTO cas_blobs (
                    sha256, storage_key, byte_size, mime_type, ocr_status, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, 'application/pdf', 'pending', ?4, ?4)",
                params![sha_db, scanned_key, scanned_size, ts],
            )?;

            conn.execute(
                "INSERT INTO email_attachments (
                    id, email_id, user_id, sha256, original_filename, mime_type, byte_size, created_at
                 ) VALUES (
                    'att_ocr_cancel_1', 'e_ocr_cancel_1', ?1, ?2, 'scan.pdf', 'application/pdf', ?3, ?4
                 )",
                params![uid, sha_db, scanned_size, ts],
            )?;
            Ok(())
        })
        .await
        .unwrap();

    // Launch analyze_email and wait until Vision OCR blocks inside prov_hung_ocr
    let entered = ocr_hung_entered.notified();
    let pipe = state.pipeline.clone();
    tokio::spawn(async move {
        let _ = pipe.analyze_email("e_ocr_cancel_1").await;
    });
    tokio::time::timeout(Duration::from_secs(5), entered)
        .await
        .expect("Attachment Vision OCR should reach hung provider");

    // Switch Default provider to prov_fast_ocr while Vision OCR is mid-flight
    let create_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/providers")
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "name": "Fast Vision LMS",
                        "providerKind": "lmstudio",
                        "baseUrl": format!("http://127.0.0.1:{fast_port}/v1"),
                        "chatModel": "gemma-4",
                        "visionModel": "gemma-4",
                        "embeddingModel": "bge-m3",
                        "isDefault": true
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(create_resp.status(), StatusCode::CREATED);

    // Wait up to 4s for both cas_blobs OCR and e_ocr_cancel_1 analysis to complete on prov_fast_ocr
    let mut completed = false;
    for _ in 0..80 {
        let sha_q = scanned_sha.clone();
        let (email_st, email_sum, blob_st, blob_txt): (
            String,
            Option<String>,
            String,
            Option<String>,
        ) = state
            .db
            .call(move |conn| {
                let (est, esum): (String, Option<String>) = conn.query_row(
                    "SELECT analysis_status, ai_summary FROM emails WHERE id = 'e_ocr_cancel_1'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?;
                let (bst, btxt): (String, Option<String>) = conn.query_row(
                    "SELECT ocr_status, extracted_text FROM cas_blobs WHERE sha256 = ?1",
                    params![sha_q],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?;
                Ok((est, esum, bst, btxt))
            })
            .await
            .unwrap();

        if email_st == "completed"
            && email_sum.as_deref() == Some("Summary with scanned attachment")
            && blob_st == "completed"
            && blob_txt
                .as_deref()
                .unwrap_or("")
                .contains("VISION_SCANNED_BUDGET_TOKEN")
        {
            completed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    assert!(
        completed,
        "Cancelled Vision OCR must NOT corrupt cas_blobs to 'failed' or fall through to stale provider; must re-OCR and complete on new default"
    );
}

#[tokio::test]
async fn ai_queue_defaults_to_two_parallel_generations_and_persists_concurrency_across_restart() {
    let (dir, state, app, admin_tok, member_tok, _viewer_tok) = setup_app_and_users().await;

    // 1. Default status report exposes generationConcurrency == 2, embeddingConcurrency == 2, ocrVisionConcurrency == 1
    let status_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/ai/queue")
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(status_resp.status(), StatusCode::OK);
    let status_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(status_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(status_json["generationConcurrency"], 2);
    assert_eq!(status_json["embeddingConcurrency"], 2);
    assert_eq!(status_json["ocrVisionConcurrency"], 1);

    // 2. Spawn 3 Generation tasks simultaneously: 2 must enter active slots in parallel, 1 must wait in queue
    let (g1_started_tx, g1_started_rx) = tokio::sync::oneshot::channel();
    let (g2_started_tx, g2_started_rx) = tokio::sync::oneshot::channel();
    let (g3_started_tx, g3_started_rx) = tokio::sync::oneshot::channel();
    let (release_tx, _) = tokio::sync::broadcast::channel::<()>(4);

    let spawn_gen = |label: &'static str,
                     started_tx: tokio::sync::oneshot::Sender<()>,
                     mut release_rx: tokio::sync::broadcast::Receiver<()>| {
        let q = state.ai_queue.clone();
        tokio::spawn(async move {
            q.run_task(
                QueueLane::Generation,
                TaskPriority::Normal,
                "email_analysis",
                label,
                Some(TaskUserContext {
                    user_id: None,
                    username: "admin".to_string(),
                }),
                None,
                move |_cancel| async move {
                    let _ = started_tx.send(());
                    let _ = release_rx.recv().await;
                    Ok(label)
                },
            )
            .await
        })
    };

    let h1 = spawn_gen("gen_1", g1_started_tx, release_tx.subscribe());
    let h2 = spawn_gen("gen_2", g2_started_tx, release_tx.subscribe());
    let h3 = spawn_gen("gen_3", g3_started_tx, release_tx.subscribe());

    tokio::time::timeout(Duration::from_secs(2), async {
        g1_started_rx.await.unwrap();
        g2_started_rx.await.unwrap();
    })
    .await
    .expect("two generation tasks must run concurrently by default");

    for _ in 0..30 {
        let rep = state.ai_queue.get_status();
        if rep.active_generations.len() == 2 && rep.queued_generations.len() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let rep_mid = state.ai_queue.get_status();
    assert_eq!(rep_mid.active_generations.len(), 2);
    assert_eq!(rep_mid.queued_generations.len(), 1);

    // 3. RBAC check: non-admin member receives 403 FORBIDDEN on POST /api/ai/queue/concurrency
    let member_forbid = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/ai/queue/concurrency")
                .header(header::AUTHORIZATION, format!("Bearer {member_tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({ "lane": "generation", "limit": 4 })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(member_forbid.status(), StatusCode::FORBIDDEN);

    // 4. Admin updates generation -> 4 (and ocr_vision -> 3, embedding -> 99 clamped to 16)
    //    g3 must immediately promote from queued into active slot #3!
    let update_gen = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/ai/queue/concurrency")
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({ "lane": "generation", "limit": 4 })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(update_gen.status(), StatusCode::OK);
    let update_gen_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(update_gen.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(update_gen_json["success"], true);
    assert_eq!(update_gen_json["limit"], 4);
    assert_eq!(update_gen_json["generationConcurrency"], 4);

    tokio::time::timeout(Duration::from_secs(2), g3_started_rx)
        .await
        .expect("increasing generation concurrency to 4 must immediately wake queued task g3")
        .unwrap();
    assert_eq!(state.ai_queue.get_status().active_generations.len(), 3);
    assert_eq!(state.ai_queue.get_status().queued_generations.len(), 0);

    let update_ocr = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/ai/queue/concurrency")
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({ "lane": "ocr_vision", "limit": 3 })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(update_ocr.status(), StatusCode::OK);

    let update_emb = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/ai/queue/concurrency")
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({ "lane": "embedding", "limit": 99 })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(update_emb.status(), StatusCode::OK);
    let update_emb_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(update_emb.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(update_emb_json["limit"], 16);
    assert_eq!(update_emb_json["embeddingConcurrency"], 16);
    assert_eq!(update_emb_json["ocrVisionConcurrency"], 3);

    // Release all 3 active tasks cleanly
    let _ = release_tx.send(());
    assert_eq!(h1.await.unwrap().unwrap(), "gen_1");
    assert_eq!(h2.await.unwrap().unwrap(), "gen_2");
    assert_eq!(h3.await.unwrap().unwrap(), "gen_3");

    // 5. Drop AppState and re-initialize from the same data_dir: persisted limits MUST reload from SQLite
    drop(app);
    drop(state);

    let state_restarted =
        AppState::initialize(dir.path(), None).expect("re-init AppState after restart");
    let restarted_report = state_restarted.ai_queue.get_status();
    assert_eq!(restarted_report.generation_concurrency, 4);
    assert_eq!(restarted_report.embedding_concurrency, 16);
    assert_eq!(restarted_report.ocr_vision_concurrency, 3);
}

#[tokio::test]
async fn local_lmstudio_batch_analysis_with_parallel_4_does_not_thrash_unload_reload_between_models() {
    let (_dir, state, app, admin_tok, _member_tok, _viewer_tok) = setup_app_and_users().await;

    // Configure Generation concurrency = 4, Embedding concurrency = 2, Vision = 1 (exact user setup)
    state.ai_queue.set_concurrency(QueueLane::Generation, 4);
    state.ai_queue.set_concurrency(QueueLane::Embedding, 2);
    state.ai_queue.set_concurrency(QueueLane::OcrVision, 1);

    // Stateful single-GPU LM Studio simulator:
    // - Only ONE model fits in VRAM at a time (`loaded_model`).
    // - Calling `/v1/chat/completions` or `/v1/embeddings` when a DIFFERENT model is loaded (or None)
    //   returns LM Studio's exact `HTTP 400: {"error":"Model is unloaded."}` unless loaded via `/api/v1/models/load`.
    // - Calling `/api/v1/models/load` evicts the previously loaded model; if any request for the old model
    //   is currently in-flight, it gets evicted mid-flight (`evicted_in_flight_count += 1`) and fails with
    //   `HTTP 400: {"error":"Model is unloaded."}`!
    // - Calling `/api/v1/models/load` concurrently for the SAME model increments `duplicate_concurrent_loads`.
    #[derive(Default)]
    struct SingleGpuLmStudioSim {
        loaded_model: Option<String>,
        loading_models: std::collections::HashSet<String>,
        in_flight_by_model: std::collections::HashMap<String, usize>,
        load_sequence: Vec<String>,
        duplicate_concurrent_loads: usize,
        evicted_in_flight: std::collections::HashSet<u64>,
        active_reqs: std::collections::HashMap<u64, String>,
        next_req_id: u64,
    }

    let sim = Arc::new(Mutex::new(SingleGpuLmStudioSim {
        loaded_model: Some("qwen3.5_v4@q8_0".to_string()),
        load_sequence: vec!["qwen3.5_v4@q8_0".to_string()],
        ..Default::default()
    }));

    let sim_load = sim.clone();
    let sim_chat = sim.clone();
    let sim_emb = sim.clone();

    let lms_router = Router::new()
        .route(
            "/api/v1/models/load",
            post(move |Json(body): Json<Value>| {
                let sim = sim_load.clone();
                async move {
                    let model = body["model"].as_str().unwrap_or("").to_string();
                    {
                        let mut g = sim.lock().unwrap();
                        if !g.loading_models.insert(model.clone()) {
                            g.duplicate_concurrent_loads += 1;
                        }
                        // Evict any currently in-flight requests running on a DIFFERENT model
                        let to_evict: Vec<u64> = g
                            .active_reqs
                            .iter()
                            .filter(|(_, m)| m.as_str() != model.as_str())
                            .map(|(&rid, _)| rid)
                            .collect();
                        for rid in to_evict {
                            g.evicted_in_flight.insert(rid);
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                    {
                        let mut g = sim.lock().unwrap();
                        g.loading_models.remove(&model);
                        if g.loaded_model.as_deref() != Some(model.as_str()) {
                            g.loaded_model = Some(model.clone());
                            g.load_sequence.push(model.clone());
                        }
                    }
                    (
                        StatusCode::OK,
                        Json(json!({ "type": "llm", "instance_id": model, "status": "loaded" })),
                    )
                }
            }),
        )
        .route(
            "/v1/chat/completions",
            post(move |Json(body): Json<Value>| {
                let sim = sim_chat.clone();
                async move {
                    let model = body["model"].as_str().unwrap_or("").to_string();
                    let req_id = {
                        let mut g = sim.lock().unwrap();
                        if g.loaded_model.as_deref() != Some(model.as_str()) {
                            return (
                                StatusCode::BAD_REQUEST,
                                Json(json!({ "error": "Model is unloaded." })),
                            );
                        }
                        g.next_req_id += 1;
                        let rid = g.next_req_id;
                        g.active_reqs.insert(rid, model.clone());
                        *g.in_flight_by_model.entry(model.clone()).or_insert(0) += 1;
                        rid
                    };

                    tokio::time::sleep(Duration::from_millis(45)).await;

                    let was_evicted = {
                        let mut g = sim.lock().unwrap();
                        g.active_reqs.remove(&req_id);
                        if let Some(cnt) = g.in_flight_by_model.get_mut(&model) {
                            *cnt = cnt.saturating_sub(1);
                        }
                        g.evicted_in_flight.remove(&req_id)
                            || g.loaded_model.as_deref() != Some(model.as_str())
                    };

                    if was_evicted {
                        return (
                            StatusCode::BAD_REQUEST,
                            Json(json!({ "error": "Model is unloaded." })),
                        );
                    }

                    (
                        StatusCode::OK,
                        Json(json!({
                            "choices": [{
                                "message": {
                                    "role": "assistant",
                                    "content": "{\"classification\":\"informational\",\"priority\":\"medium\",\"sentiment\":\"neutral\",\"summary\":\"Batch analyzed without VRAM thrash\",\"actionItems\":[]}"
                                }
                            }]
                        })),
                    )
                }
            }),
        )
        .route(
            "/v1/embeddings",
            post(move |Json(body): Json<Value>| {
                let sim = sim_emb.clone();
                async move {
                    let model = body["model"].as_str().unwrap_or("").to_string();
                    let count = body["input"].as_array().map(|a| a.len()).unwrap_or(1);

                    // Simulate LM Studio JIT auto-evict on `/v1/embeddings`: if embedding model isn't loaded,
                    // LM Studio unloads the LLM to JIT-load the embedding model (evicting in-flight LLM tasks!)
                    let req_id = {
                        let mut g = sim.lock().unwrap();
                        if g.loaded_model.as_deref() != Some(model.as_str()) {
                            let to_evict: Vec<u64> = g
                                .active_reqs
                                .iter()
                                .filter(|(_, m)| m.as_str() != model.as_str())
                                .map(|(&rid, _)| rid)
                                .collect();
                            for rid in to_evict {
                                g.evicted_in_flight.insert(rid);
                            }
                            g.loaded_model = Some(model.clone());
                            g.load_sequence.push(model.clone());
                        }
                        g.next_req_id += 1;
                        let rid = g.next_req_id;
                        g.active_reqs.insert(rid, model.clone());
                        *g.in_flight_by_model.entry(model.clone()).or_insert(0) += 1;
                        rid
                    };

                    tokio::time::sleep(Duration::from_millis(25)).await;

                    let was_evicted = {
                        let mut g = sim.lock().unwrap();
                        g.active_reqs.remove(&req_id);
                        if let Some(cnt) = g.in_flight_by_model.get_mut(&model) {
                            *cnt = cnt.saturating_sub(1);
                        }
                        g.evicted_in_flight.remove(&req_id)
                            || g.loaded_model.as_deref() != Some(model.as_str())
                    };

                    if was_evicted {
                        return (
                            StatusCode::BAD_REQUEST,
                            Json(json!({ "error": "Model is unloaded." })),
                        );
                    }

                    let data: Vec<Value> = (0..count)
                        .map(|i| json!({ "index": i, "embedding": [0.5, 0.5, 0.5, 0.5] }))
                        .collect();
                    (StatusCode::OK, Json(json!({ "data": data })))
                }
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, lms_router).await;
    });

    // Create default LM Studio provider with distinct chatModel, visionModel, and embeddingModel
    let prov_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/providers")
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "name": "Remote LMS",
                        "providerKind": "lmstudio",
                        "baseUrl": format!("http://127.0.0.1:{port}/v1"),
                        "chatModel": "qwen3.5_v4@q8_0",
                        "visionModel": "gemma-4-e4b-it",
                        "embeddingModel": "nomic-ai/text-embedding-nomic-embed-text-v1.5",
                        "isDefault": true
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(prov_resp.status(), StatusCode::CREATED);

    // Seed 12 pending emails (3 waves of 4) + 4 already-completed unindexed emails (like user's DB)
    let uid: String = state
        .db
        .call(|conn| {
            conn.query_row("SELECT id FROM users WHERE username = 'admin'", [], |r| {
                r.get(0)
            })
            .map_err(Into::into)
        })
        .await
        .unwrap();
    let enc_creds = state.crypto.encrypt("{}").unwrap();
    let uid_seed = uid.clone();
    state
        .db
        .call(move |conn| {
            let now = now_iso();
            conn.execute(
                "INSERT INTO email_accounts (
                    id, user_id, provider_type, email_address, display_name,
                    credentials_enc, selected_folders_json, sync_cursor_json,
                    is_enabled, created_at, updated_at
                 ) VALUES ('acct_vram_1', ?1, 'imap', 'admin@example.com', 'Admin', ?2, '[\"INBOX\"]', '{}', 1, ?3, ?3)",
                params![uid_seed, enc_creds, now],
            )?;
            for idx in 0..16 {
                let tid = format!("thr_vram_{idx}");
                let eid = format!("em_vram_{idx}");
                let status = if idx < 12 { "pending" } else { "completed" };
                conn.execute(
                    "INSERT INTO email_threads (
                        id, user_id, account_id, subject, latest_received_at, updated_at
                     ) VALUES (?1, ?2, 'acct_vram_1', ?3, ?4, ?4)",
                    params![tid, uid_seed, format!("VRAM Batch Subject {idx}"), now],
                )?;
                conn.execute(
                    "INSERT INTO emails (
                        id, user_id, account_id, thread_id, provider_message_id,
                        from_address, subject, body_plain, analysis_status, received_at, created_at
                     ) VALUES (?1, ?2, 'acct_vram_1', ?3, ?4, 'sender@example.com', ?5, ?6, ?7, ?8, ?8)",
                    params![
                        eid,
                        uid_seed,
                        tid,
                        format!("pmid_vram_{idx}"),
                        format!("VRAM Batch Subject {idx}"),
                        format!("Detailed project budget and milestone text for item #{idx} requiring RAG embedding."),
                        status,
                        now
                    ],
                )?;
            }
            Ok(())
        })
        .await
        .unwrap();

    // Trigger requeue-pending (12 pending analyses + 4 unindexed completed embeddings)
    let req_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/emails/requeue-pending")
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(req_resp.status(), StatusCode::OK);

    // Wait up to 8s for all 16 emails to be completed AND all 16 to have RAG chunks
    let mut all_done = false;
    for _ in 0..160 {
        let (completed_cnt, failed_cnt, rag_cnt): (i64, i64, i64) = state
            .db
            .call(|conn| {
                let c: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM emails WHERE account_id = 'acct_vram_1' AND analysis_status = 'completed'",
                    [],
                    |r| r.get(0),
                )?;
                let f: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM emails WHERE account_id = 'acct_vram_1' AND analysis_status = 'failed'",
                    [],
                    |r| r.get(0),
                )?;
                let rc: i64 = conn.query_row(
                    "SELECT COUNT(DISTINCT email_id) FROM rag_chunks WHERE account_id = 'acct_vram_1'",
                    [],
                    |r| r.get(0),
                )?;
                Ok((c, f, rc))
            })
            .await
            .unwrap();
        if failed_cnt > 0 {
            break;
        }
        if completed_cnt == 16 && rag_cnt == 16 {
            all_done = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let (load_seq, dup_loads) = {
        let g = sim.lock().unwrap();
        (g.load_sequence.clone(), g.duplicate_concurrent_loads)
    };
    let errors: Vec<(String, String, Option<String>)> = state
        .db
        .call(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, analysis_status, analysis_error FROM emails WHERE account_id = 'acct_vram_1' AND analysis_status != 'completed'",
            )?;
            let rows = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .await
        .unwrap();

    assert!(
        all_done,
        "All 16 emails must complete analysis and RAG indexing without 'Model is unloaded.' failures; incomplete={errors:?}, load_seq={load_seq:?}"
    );
    assert_eq!(
        dup_loads, 0,
        "Concurrent workers must single-flight /api/v1/models/load instead of stampeding: load_seq={load_seq:?}"
    );
    assert_eq!(
        load_seq,
        vec![
            "qwen3.5_v4@q8_0".to_string(),
            "nomic-ai/text-embedding-nomic-embed-text-v1.5".to_string()
        ],
        "Must drain ALL 12 LLM generation tasks on qwen3.5_v4@q8_0 first and switch to embedding model ONCE at the end (no 4-task unload/reload ping-pong!): got {load_seq:?}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn agy_cli_default_chat_and_separate_lmstudio_embedding_provider_work_together() {
    use rusqlite::OptionalExtension;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicUsize, Ordering};

    // 1. Create an isolated mock `agy` executable script that records invocations and returns valid analysis JSON.
    let bin_dir = tempfile::tempdir().unwrap();
    let agy_bin = bin_dir.path().join("agy");
    let agy_counter_file = bin_dir.path().join("agy_calls.log");
    let script = format!(
        r#"#!/usr/bin/env bash
if [ "${{1:-}}" = "models" ]; then
  echo -e "gemini-4-neon-high\tGemini 4 Neon"
  exit 0
fi
echo "called" >> "{counter}"
cat >/dev/null || true
printf '%s\n' '{{"event":"step_update","step_update":{{"step_type":"agent_response","text_delta":"{{\"summary\":\"Analyzed by AGY CLI\",\"priority\":\"high\",\"classification\":\"action_required\",\"category\":\"work\",\"actionItems\":[],\"draftReply\":\"Thanks, confirmed.\"}}"}}}}'
"#,
        counter = agy_counter_file.display()
    );
    std::fs::write(&agy_bin, script).unwrap();
    std::fs::set_permissions(&agy_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

    // 2. Start a mock local LM Studio server that ONLY serves embeddings and counts any stray chat calls.
    let lms_chat_calls = Arc::new(AtomicUsize::new(0));
    let lms_emb_calls = Arc::new(AtomicUsize::new(0));
    let chat_c = lms_chat_calls.clone();
    let emb_c = lms_emb_calls.clone();

    let mock_lms = Router::new()
        .route(
            "/v1/chat/completions",
            post(move || {
                let c = chat_c.clone();
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({ "error": "Chat must NOT be routed to embedding-only LM Studio" })),
                    )
                }
            }),
        )
        .route(
            "/v1/embeddings",
            post(move |Json(body): Json<Value>| {
                let c = emb_c.clone();
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    let count = body["input"].as_array().map(|a| a.len()).unwrap_or(1);
                    let data: Vec<Value> = (0..count)
                        .map(|idx| json!({ "index": idx, "embedding": [0.5, 0.5, 0.5, 0.5] }))
                        .collect();
                    Json(json!({ "data": data }))
                }
            }),
        )
        .route(
            "/v1/models",
            get(|| async {
                Json(json!({
                    "data": [{ "id": "text-embedding-nomic-embed-text-v1.5" }]
                }))
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let lms_port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, mock_lms).await;
    });
    let lms_url = format!("http://127.0.0.1:{lms_port}/v1");

    let (_dir, state, app, token, _member_tok, _viewer_tok) = setup_app_and_users().await;
    let user_id: String = state
        .db
        .call(|conn| {
            conn.query_row("SELECT id FROM users WHERE username = 'admin'", [], |r| {
                r.get(0)
            })
            .map_err(Into::into)
        })
        .await
        .unwrap();

    let auth_req = |method: &str, uri: &str, tok: &str, body: Option<Value>| {
        let mut b = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {tok}"));
        if let Some(val) = body {
            b = b.header(header::CONTENT_TYPE, "application/json");
            b.body(Body::from(serde_json::to_vec(&val).unwrap()))
                .unwrap()
        } else {
            b.body(Body::empty()).unwrap()
        }
    };

    // 3. Configure ONLY Antigravity CLI (`agy_cli`) as Default AI provider (no embedding provider yet).
    let agy_create = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/providers",
            &token,
            Some(json!({
                "name": "Antigravity CLI",
                "providerKind": "agy_cli",
                "baseUrl": agy_bin.to_string_lossy(),
                "chatModel": "gemini-4-neon-high",
                "isDefault": true
            })),
        ))
        .await
        .unwrap();
    assert_eq!(agy_create.status(), StatusCode::CREATED);
    let agy_dto: Value = serde_json::from_slice(
        &axum::body::to_bytes(agy_create.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let agy_id = agy_dto["id"].as_str().unwrap().to_string();
    assert_eq!(agy_dto["isDefault"], true);

    // Seed an account + email #1 and verify scan/analysis succeeds with ONLY agy_cli (no embedding blocker!).
    let cred_enc = state.crypto.encrypt("{}").unwrap();
    let ts = axiom_server::db::now_iso();
    let uid = user_id.clone();
    state
        .db
        .call(move |conn| {
            conn.execute(
                "INSERT INTO email_accounts (
                    id, user_id, provider_type, email_address, display_name,
                    credentials_enc, created_at, updated_at
                 ) VALUES ('acct_agy_sep', ?1, 'imap', 'user@example.org', 'Test User', ?2, ?3, ?3)",
                params![uid, cred_enc, ts],
            )?;
            conn.execute(
                "INSERT INTO email_threads (id, user_id, account_id, subject, latest_received_at, updated_at)
                 VALUES ('thr_agy_1', ?1, 'acct_agy_sep', 'Budget Review', ?2, ?2)",
                params![uid, ts],
            )?;
            conn.execute(
                "INSERT INTO emails (
                    id, user_id, account_id, thread_id, provider_message_id,
                    from_address, subject, body_plain, analysis_status, received_at, created_at
                 ) VALUES (
                    'em_agy_only', ?1, 'acct_agy_sep', 'thr_agy_1', 'msg_agy_1',
                    'sender@example.org', 'Budget Review', 'Please review the Q4 budget report.',
                    'pending', ?2, ?2
                 )",
                params![uid, ts],
            )?;
            Ok(())
        })
        .await
        .unwrap();

    state
        .pipeline
        .analyze_email("em_agy_only")
        .await
        .expect("agy_cli email analysis MUST succeed even before any embedding provider is configured");

    let (status1, summary1): (String, Option<String>) = state
        .db
        .call(|conn| {
            conn.query_row(
                "SELECT analysis_status, ai_summary FROM emails WHERE id = 'em_agy_only'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(Into::into)
        })
        .await
        .unwrap();
    assert_eq!(status1, "completed");
    assert_eq!(summary1.as_deref(), Some("Analyzed by AGY CLI"));

    // 4. Create an EMBEDDING-ONLY LM Studio provider (empty chatModel!) and assign it as Embedding Provider.
    let bad_default = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/providers",
            &token,
            Some(json!({
                "name": "Bad Default Emb",
                "providerKind": "lmstudio",
                "baseUrl": lms_url,
                "chatModel": "",
                "embeddingModel": "text-embedding-nomic-embed-text-v1.5",
                "isDefault": true
            })),
        ))
        .await
        .unwrap();
    assert_eq!(
        bad_default.status(),
        StatusCode::BAD_REQUEST,
        "Embedding-only provider must NOT be allowed as Default Chat AI provider"
    );

    let lms_create = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/providers",
            &token,
            Some(json!({
                "name": "Local LM Studio Embeddings",
                "providerKind": "lmstudio",
                "baseUrl": lms_url,
                "chatModel": "",
                "embeddingModel": "text-embedding-nomic-embed-text-v1.5",
                "isDefault": false,
                "isEmbeddingDefault": true
            })),
        ))
        .await
        .unwrap();
    assert_eq!(
        lms_create.status(),
        StatusCode::CREATED,
        "Embedding-only LM Studio provider must be accepted when embeddingModel is set"
    );
    let lms_dto: Value = serde_json::from_slice(
        &axum::body::to_bytes(lms_create.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let lms_id = lms_dto["id"].as_str().unwrap().to_string();
    assert_eq!(lms_dto["isDefault"], false);
    assert_eq!(lms_dto["isEmbeddingDefault"], true);

    // 5. Clicking Test on the embedding-only LM Studio provider must test /v1/embeddings (NOT /v1/chat/completions).
    let test_resp = app
        .clone()
        .oneshot(auth_req(
            "POST",
            &format!("/api/providers/{lms_id}/test"),
            &token,
            Some(json!({})),
        ))
        .await
        .unwrap();
    assert_eq!(test_resp.status(), StatusCode::OK);
    let test_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(test_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        test_val["success"], true,
        "Embedding-only provider test must succeed via /v1/embeddings: {test_val}"
    );
    assert_eq!(lms_chat_calls.load(Ordering::SeqCst), 0);
    assert!(lms_emb_calls.load(Ordering::SeqCst) >= 1);

    // 6. Seed email #2, analyze it, and verify AGY handles analysis while LM Studio handles dense RAG embeddings!
    let ts2 = axiom_server::db::now_iso();
    let uid2 = user_id.clone();
    state
        .db
        .call(move |conn| {
            conn.execute(
                "INSERT INTO emails (
                    id, user_id, account_id, thread_id, provider_message_id,
                    from_address, subject, body_plain, analysis_status, received_at, created_at
                 ) VALUES (
                    'em_agy_plus_lms', ?1, 'acct_agy_sep', 'thr_agy_1', 'msg_agy_2',
                    'partner@example.org', 'Contract Renewal', 'Attached is the annual contract renewal schedule.',
                    'pending', ?2, ?2
                 )",
                params![uid2, ts2],
            )?;
            Ok(())
        })
        .await
        .unwrap();

    let emb_before = lms_emb_calls.load(Ordering::SeqCst);
    state
        .pipeline
        .analyze_email("em_agy_plus_lms")
        .await
        .expect("analyze_email must run on agy_cli while embeddings run on LM Studio");

    // Wait briefly for background RAG indexing of em_agy_plus_lms
    let mut dense_model: Option<String> = None;
    for _ in 0..80 {
        let row: Option<(String, i64)> = state
            .db
            .call(|conn| {
                conn.query_row(
                    "SELECT embedding_model, vector_dim FROM rag_chunks WHERE email_id = 'em_agy_plus_lms' LIMIT 1",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .map_err(Into::into)
            })
            .await
            .unwrap();
        if let Some((m, dim)) = row {
            if dim == 4 {
                dense_model = Some(m);
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    assert_eq!(
        dense_model.as_deref(),
        Some("text-embedding-nomic-embed-text-v1.5"),
        "RAG chunk must be indexed with dense vectors from LM Studio embedding provider"
    );
    assert!(
        lms_emb_calls.load(Ordering::SeqCst) > emb_before,
        "LM Studio /v1/embeddings must have been called"
    );
    assert_eq!(
        lms_chat_calls.load(Ordering::SeqCst),
        0,
        "LM Studio /v1/chat/completions must NEVER be called when agy_cli is Default AI"
    );
    let agy_calls = std::fs::read_to_string(&agy_counter_file)
        .unwrap_or_default()
        .lines()
        .count();
    assert!(
        agy_calls >= 2,
        "Expected agy CLI to handle both email analyses, saw {agy_calls} calls"
    );

    // 7. Verify GET /api/providers reports distinct roles cleanly, and deleting LM Studio clears embeddingProviderId.
    let list_resp = app
        .clone()
        .oneshot(auth_req("GET", "/api/providers", &token, None))
        .await
        .unwrap();
    let list_val: Vec<Value> = serde_json::from_slice(
        &axum::body::to_bytes(list_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let agy_entry = list_val.iter().find(|p| p["id"] == agy_id).unwrap();
    let lms_entry = list_val.iter().find(|p| p["id"] == lms_id).unwrap();
    assert_eq!(agy_entry["isDefault"], true);
    assert_eq!(agy_entry["isEmbeddingDefault"], false);
    assert_eq!(lms_entry["isDefault"], false);
    assert_eq!(lms_entry["isEmbeddingDefault"], true);

    let del_resp = app
        .clone()
        .oneshot(auth_req(
            "DELETE",
            &format!("/api/providers/{lms_id}"),
            &token,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(del_resp.status(), StatusCode::OK);

    let settings_after = state
        .settings
        .get_user_settings_json(&user_id)
        .await
        .unwrap();
    assert!(
        settings_after["embeddingProviderId"].is_null(),
        "Deleting the active embedding provider must clear embeddingProviderId: {settings_after}"
    );
}
