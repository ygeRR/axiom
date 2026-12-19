use axum::body::Body;
use axum::extract::State as AxumState;
use axum::http::{header, Request, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::IntoResponse;
use axum::routing::post;
use axum::{Json, Router};
use axiom_server::db::now_iso;
use axiom_server::routes::build_app_router;
use axiom_server::services::embeddings::{validate_and_encode_vector, IndexChunkInput};
use axiom_server::state::AppState;
use axiom_shared::ProviderKind;
use rusqlite::params;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tower::ServiceExt;

#[derive(Clone)]
enum MockStep {
    JsonContent(String),
    SseChunks {
        chunks: Vec<(Option<String>, Option<String>)>, // (reasoning, content)
        tool_call: Option<(String, String, Value)>,    // (id, name, args)
        delay_ms: u64,
        wait_gate: Option<Arc<Notify>>,
    },
    SseHoldAfterChunk {
        first_chunk: (Option<String>, Option<String>),
        hold_gate: Arc<Notify>,
    },
    RejectToolsHttp400,
}

#[derive(Clone, Default)]
struct MockLlmState {
    steps: Arc<Mutex<VecDeque<MockStep>>>,
    requests: Arc<Mutex<Vec<Value>>>,
}

async fn mock_chat_completions(
    AxumState(st): AxumState<MockLlmState>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    st.requests.lock().unwrap().push(body.clone());
    let has_tools = body.get("tools").is_some();
    let step = st
        .steps
        .lock()
        .unwrap()
        .pop_front()
        .unwrap_or_else(|| MockStep::JsonContent("Default mock answer.".to_string()));

    match step {
        MockStep::RejectToolsHttp400 => {
            if has_tools {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": "tools parameter is not supported" })),
                )
                    .into_response();
            }
            (
                StatusCode::OK,
                Json(json!({
                    "choices": [{
                        "message": { "role": "assistant", "content": "XML fallback worked." }
                    }]
                })),
            )
                .into_response()
        }
        MockStep::JsonContent(txt) => (
            StatusCode::OK,
            Json(json!({
                "choices": [{
                    "message": { "role": "assistant", "content": txt }
                }]
            })),
        )
            .into_response(),
        MockStep::SseChunks {
            chunks,
            tool_call,
            delay_ms,
            wait_gate,
        } => {
            let (tx, rx) = tokio::sync::mpsc::channel::<Event>(64);
            tokio::spawn(async move {
                if let Some(gate) = wait_gate {
                    gate.notified().await;
                }
                for (reasoning, content) in chunks {
                    if delay_ms > 0 {
                        tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                    }
                    let mut delta = serde_json::Map::new();
                    if let Some(r) = reasoning {
                        delta.insert("reasoning_content".to_string(), json!(r));
                    }
                    if let Some(c) = content {
                        delta.insert("content".to_string(), json!(c));
                    }
                    let data = json!({ "choices": [{ "delta": Value::Object(delta) }] }).to_string();
                    if tx.send(Event::default().data(data)).await.is_err() {
                        return;
                    }
                }
                if let Some((tc_id, tc_name, tc_args)) = tool_call {
                    let d1 = json!({
                        "choices": [{
                            "delta": {
                                "tool_calls": [{
                                    "index": 0,
                                    "id": tc_id,
                                    "type": "function",
                                    "function": { "name": tc_name, "arguments": tc_args.to_string() }
                                }]
                            }
                        }]
                    })
                    .to_string();
                    let _ = tx.send(Event::default().data(d1)).await;
                }
                let _ = tx.send(Event::default().data("[DONE]")).await;
            });

            let stream = futures_util::stream::unfold(rx, |mut r| async move {
                let ev = r.recv().await?;
                Some((Ok::<Event, Infallible>(ev), r))
            });
            Sse::new(stream).keep_alive(KeepAlive::default()).into_response()
        }
        MockStep::SseHoldAfterChunk {
            first_chunk,
            hold_gate,
        } => {
            let (tx, rx) = tokio::sync::mpsc::channel::<Event>(16);
            tokio::spawn(async move {
                let mut delta = serde_json::Map::new();
                if let Some(r) = first_chunk.0 {
                    delta.insert("reasoning_content".to_string(), json!(r));
                }
                if let Some(c) = first_chunk.1 {
                    delta.insert("content".to_string(), json!(c));
                }
                let data = json!({ "choices": [{ "delta": Value::Object(delta) }] }).to_string();
                if tx.send(Event::default().data(data)).await.is_err() {
                    return;
                }
                tokio::select! {
                    _ = hold_gate.notified() => {}
                    _ = tx.closed() => return,
                }
                let _ = tx.send(Event::default().data("[DONE]")).await;
            });
            let stream = futures_util::stream::unfold(rx, |mut r| async move {
                let ev = r.recv().await?;
                Some((Ok::<Event, Infallible>(ev), r))
            });
            Sse::new(stream).keep_alive(KeepAlive::default()).into_response()
        }
    }
}

async fn mock_embeddings(Json(body): Json<Value>) -> Json<Value> {
    let input_count = body
        .get("input")
        .and_then(|v| v.as_array())
        .map(|a| a.len())
        .unwrap_or(1);
    let data: Vec<Value> = (0..input_count)
        .map(|i| {
            json!({
                "object": "embedding",
                "index": i,
                "embedding": [1.0, 0.0, 0.0, 0.0]
            })
        })
        .collect();
    Json(json!({ "object": "list", "data": data }))
}

async fn spawn_mock_llm() -> (String, MockLlmState) {
    let st = MockLlmState::default();
    let app = Router::new()
        .route("/v1/chat/completions", post(mock_chat_completions))
        .route("/v1/embeddings", post(mock_embeddings))
        .with_state(st.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://127.0.0.1:{}/v1", addr.port()), st)
}

async fn setup_test_env() -> (
    tempfile::TempDir,
    AppState,
    axum::Router,
    String,
    String,
    String,
    String,
    String,
    String,
    MockLlmState,
) {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = AppState::initialize(dir.path(), None).expect("init AppState");
    let app = build_app_router(state.clone());
    let (mock_url, mock_state) = spawn_mock_llm().await;

    // Setup admin (User A)
    let setup_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/setup")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "username": "user_a",
                        "displayName": "User A",
                        "password": "Password123!"
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let a_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(setup_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let tok_a = a_val["accessToken"].as_str().unwrap().to_string();
    let uid_a = a_val["user"]["id"].as_str().unwrap().to_string();

    // Create User B (member) and Viewer (viewer)
    let mut uid_b = String::new();
    for (uname, role) in [("user_b", "member"), ("viewer_u", "viewer")] {
        let r = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/users")
                    .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&json!({
                            "username": uname,
                            "password": "Password123!",
                            "role": role
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::CREATED);
        let v: Value = serde_json::from_slice(
            &axum::body::to_bytes(r.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        if uname == "user_b" {
            uid_b = v["id"].as_str().unwrap().to_string();
        }
    }

    let login = |u: &str| {
        let app_c = app.clone();
        let u_s = u.to_string();
        async move {
            let r = app_c
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/api/auth/login")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(
                            serde_json::to_vec(&json!({
                                "username": u_s,
                                "password": "Password123!"
                            }))
                            .unwrap(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            let v: Value = serde_json::from_slice(
                &axum::body::to_bytes(r.into_body(), usize::MAX)
                    .await
                    .unwrap(),
            )
            .unwrap();
            v["accessToken"].as_str().unwrap().to_string()
        }
    };
    let tok_b = login("user_b").await;
    let tok_viewer = login("viewer_u").await;

    // Configure mock LLM provider for User A
    let prov_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/providers")
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "name": "Mock OpenAI",
                        "providerKind": ProviderKind::Custom,
                        "baseUrl": mock_url,
                        "chatModel": "mock-gpt",
                        "embeddingModel": "mock-embed",
                        "isDefault": true
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(prov_resp.status(), StatusCode::CREATED);

    // Seed accounts A1, A2 (User A) and B1 (User B) + emails, attachments, actions, contacts
    let now = now_iso();
    let vec_blob = validate_and_encode_vector(&[1.0, 0.0, 0.0, 0.0]).unwrap();
    let sha_a1 = "a".repeat(64);
    let sha_a1_db = sha_a1.clone();
    let sha_a2 = "b".repeat(64);

    let uid_a_c = uid_a.clone();
    let uid_b_c = uid_b.clone();
    state
        .db
        .call(move |conn| {
            for (aid, uid, email) in [
                ("acc_a1", &uid_a_c, "a1@example.com"),
                ("acc_a2", &uid_a_c, "a2@example.com"),
                ("acc_b1", &uid_b_c, "b1@example.com"),
            ] {
                conn.execute(
                    "INSERT INTO email_accounts (id, user_id, provider_type, email_address, display_name, credentials_enc, created_at, updated_at)
                     VALUES (?1, ?2, 'imap', ?3, ?3, 'enc', ?4, ?4)",
                    params![aid, uid, email, now],
                )?;
            }

            for (tid, uid, aid, subj) in [
                ("thr_a1", &uid_a_c, "acc_a1", "Türkçe Fatura A1"),
                ("thr_a2", &uid_a_c, "acc_a2", "Secret Account A2"),
                ("thr_b1", &uid_b_c, "acc_b1", "User B Private"),
            ] {
                conn.execute(
                    "INSERT INTO email_threads (id, user_id, account_id, provider_thread_id, subject, snippet, latest_received_at, updated_at)
                     VALUES (?1, ?2, ?3, ?1, ?4, '', ?5, ?5)",
                    params![tid, uid, aid, subj, now],
                )?;
            }

            for (eid, uid, aid, tid, subj, body) in [
                ("email_a1", &uid_a_c, "acc_a1", "thr_a1", "Türkçe Fatura A1", "Fatura tutarı ₺1.500 — Şükrü"),
                ("email_a2", &uid_a_c, "acc_a2", "thr_a2", "Secret Account A2", "Only visible in acc_a2"),
                ("email_b1", &uid_b_c, "acc_b1", "thr_b1", "User B Private", "Only visible to User B"),
            ] {
                conn.execute(
                    "INSERT INTO emails (id, user_id, account_id, thread_id, provider_message_id, from_address, from_name, subject, body_plain, is_read, received_at, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?1, 'client@example.com', 'Müşteri', ?5, ?6, 0, ?7, ?7)",
                    params![eid, uid, aid, tid, subj, body, now],
                )?;
            }

            // CAS blobs & attachments
            for (sha, text) in [
                (&sha_a1_db, "Fatura A1 ek metni — ğüşiöç"),
                (&sha_a2, "Gizli A2 ek metni"),
            ] {
                conn.execute(
                    "INSERT INTO cas_blobs (sha256, storage_key, byte_size, mime_type, ocr_status, extracted_text, created_at, updated_at)
                     VALUES (?1, ?1, 100, 'application/pdf', 'completed', ?2, ?3, ?3)",
                    params![sha, text, now],
                )?;
            }
            conn.execute(
                "INSERT INTO email_attachments (id, email_id, user_id, sha256, original_filename, mime_type, byte_size, created_at)
                 VALUES ('att_a1', 'email_a1', ?1, ?2, 'fatura_a1.pdf', 'application/pdf', 100, ?3)",
                params![uid_a_c, sha_a1_db, now],
            )?;
            conn.execute(
                "INSERT INTO email_attachments (id, email_id, user_id, sha256, original_filename, mime_type, byte_size, created_at)
                 VALUES ('att_a2', 'email_a2', ?1, ?2, 'secret_a2.pdf', 'application/pdf', 100, ?3)",
                params![uid_a_c, sha_a2, now],
            )?;

            // Action items
            conn.execute(
                "INSERT INTO action_items (id, user_id, source_type, source_id, account_id, kind, title, priority, status, created_at, updated_at)
                 VALUES ('act_a1', ?1, 'email', 'email_a1', 'acc_a1', 'inbound', 'Faturayı öde', 'high', 'todo', ?2, ?2)",
                params![uid_a_c, now],
            )?;
            conn.execute(
                "INSERT INTO action_items (id, user_id, source_type, source_id, account_id, kind, title, priority, status, created_at, updated_at)
                 VALUES ('act_a2', ?1, 'email', 'email_a2', 'acc_a2', 'inbound', 'A2 Task', 'medium', 'todo', ?2, ?2)",
                params![uid_a_c, now],
            )?;
            conn.execute(
                "INSERT INTO action_items (id, user_id, source_type, source_id, account_id, kind, title, priority, status, created_at, updated_at)
                 VALUES ('act_b1', ?1, 'email', 'email_b1', 'acc_b1', 'inbound', 'B1 Task', 'medium', 'todo', ?2, ?2)",
                params![uid_b_c, now],
            )?;

            // Contact with legacy object topic to test safe parsing
            conn.execute(
                "INSERT INTO contacts (id, user_id, account_id, email_address, display_name, organization, policy, topics_json, notes, updated_at)
                 VALUES ('cnt_a1', ?1, 'acc_a1', 'client@example.com', 'Müşteri', 'Anadolu', 'vip', '[{\"topic\":\"Fatura\"},\"Sözleşme\"]', 'İlk not', ?2)",
                params![uid_a_c, now],
            )?;

            // RAG chunk for email_a1 & email_a2
            for (cid, aid, eid, title, txt) in [
                ("chk_a1", "acc_a1", "email_a1", "Türkçe Fatura A1", "Fatura tutarı ₺1.500 — Şükrü"),
                ("chk_a2", "acc_a2", "email_a2", "Secret Account A2", "Only visible in acc_a2"),
            ] {
                conn.execute(
                    "INSERT INTO rag_chunks (id, user_id, account_id, source_type, source_id, email_id, chunk_index, title, sender, received_at, content_text, embedding_model, vector_dim, vector_f32_le, norm, created_at)
                     VALUES (?1, ?2, ?3, 'email', ?4, ?4, 0, ?5, 'client@example.com', ?6, ?7, 'mock-embed', 4, ?8, 1.0, ?6)",
                    params![cid, uid_a_c, aid, eid, title, now, txt, vec_blob.0],
                )?;
            }

            Ok(())
        })
        .await
        .unwrap();

    // Also keep IndexChunkInput imported cleanly (compile check)
    let _ = std::mem::size_of::<IndexChunkInput>();

    (
        dir,
        state,
        app,
        uid_a,
        uid_b,
        tok_a,
        tok_b,
        tok_viewer,
        sha_a1,
        mock_state,
    )
}

async fn get_stream_ticket(app: &axum::Router, token: &str) -> String {
    let r = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/stream-ticket")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let v: Value = serde_json::from_slice(
        &axum::body::to_bytes(r.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    v["ticket"].as_str().unwrap().to_string()
}

fn parse_sse_events(raw: &str) -> Vec<Value> {
    raw.lines()
        .filter_map(|l| l.trim().strip_prefix("data:"))
        .filter_map(|d| serde_json::from_str::<Value>(d.trim()).ok())
        .collect()
}

#[tokio::test]
async fn chat_crud_search_branch_truncate_pin_and_auto_title() {
    let (_dir, _state, app, _uid_a, _uid_b, tok_a, tok_b, tok_viewer, _sha_a1, mock_state) =
        setup_test_env().await;

    // Viewer blocked from creating session
    let v_create = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/chat")
                .header(header::AUTHORIZATION, format!("Bearer {tok_viewer}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"title":"Viewer Test"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(v_create.status(), StatusCode::FORBIDDEN);

    // Create session scoped to acc_a1 with default title "New Conversation"
    let c_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/chat")
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"accountScope":"acc_a1"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(c_resp.status(), StatusCode::CREATED);
    let sess: Value = serde_json::from_slice(
        &axum::body::to_bytes(c_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let sid = sess["id"].as_str().unwrap().to_string();
    assert_eq!(sess["title"], "New Conversation");
    assert_eq!(sess["accountScopeId"], "acc_a1");

    // Push mock response for message + auto-title
    {
        let mut q = mock_state.steps.lock().unwrap();
        q.push_back(MockStep::SseChunks {
            chunks: vec![
                (Some("Düşünce adımı...".to_string()), None),
                (None, Some("Şirket faturaları hazır (ğüşiöç).".to_string())),
            ],
            tool_call: None,
            delay_ms: 0,
            wait_gate: None,
        });
        q.push_back(MockStep::JsonContent("Şirket Faturaları Özeti".to_string()));
    }

    // Send message
    let send_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/chat/{sid}/message"))
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"question":"Şirket faturalarını özetle"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(send_resp.status(), StatusCode::ACCEPTED);
    let send_v: Value = serde_json::from_slice(
        &axum::body::to_bytes(send_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let u_mid = send_v["userMsgId"].as_str().unwrap().to_string();
    let a_mid = send_v["assistantMsgId"].as_str().unwrap().to_string();

    // Connect SSE with StreamTicketAuth
    let ticket = get_stream_ticket(&app, &tok_a).await;
    let sse_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/chat/stream/{a_mid}?ticket={ticket}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sse_resp.status(), StatusCode::OK);
    let sse_bytes = axum::body::to_bytes(sse_resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let events = parse_sse_events(&String::from_utf8_lossy(&sse_bytes));
    assert!(events.iter().any(|e| e["type"] == "title_update" && e["title"] == "Şirket Faturaları Özeti"));
    assert!(events.iter().any(|e| e["type"] == "done" && e["thinkingContent"] == "Düşünce adımı..."));

    // Turkish diacritic-insensitive search (/api/chat/search?q=sirket)
    let search_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/chat/search?q=sirket")
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(search_resp.status(), StatusCode::OK);
    let search_v: Value = serde_json::from_slice(
        &axum::body::to_bytes(search_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(search_v.as_array().unwrap().len(), 1);
    assert_eq!(search_v[0]["sessionId"], sid);

    // User B cannot see User A's search results or session
    let search_b = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/chat/search?q=sirket")
                .header(header::AUTHORIZATION, format!("Bearer {tok_b}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let search_b_v: Value = serde_json::from_slice(
        &axum::body::to_bytes(search_b.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(search_b_v.as_array().unwrap().is_empty());

    // Pin message & clear accountScopeId via {"accountScopeId": null}
    let pin_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/chat/{sid}/message/{a_mid}/pin"))
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(pin_resp.status(), StatusCode::OK);
    let pin_v: Value = serde_json::from_slice(
        &axum::body::to_bytes(pin_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(pin_v["success"], true);
    assert_eq!(pin_v["isPinned"], true);
    assert!(pin_v.get("pinned").is_none());

    let upd_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(format!("/api/chat/{sid}"))
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"accountScopeId": null, "isPinned": true}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(upd_resp.status(), StatusCode::OK);
    let upd_v: Value = serde_json::from_slice(
        &axum::body::to_bytes(upd_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(upd_v["accountScopeId"].is_null());
    assert_eq!(upd_v["isPinned"], true);

    // Branch up to user message -> creates new session with 1 message
    let br_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/chat")
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "title": "Branched",
                        "branchFromSessionId": sid,
                        "branchUpToMessageId": u_mid
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(br_resp.status(), StatusCode::CREATED);
    let br_v: Value = serde_json::from_slice(
        &axum::body::to_bytes(br_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(br_v["messageCount"], 1);

    // Truncate original session from index 1 -> removes assistant message
    let trunc_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/chat/{sid}/truncate"))
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"fromIndex": 1}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(trunc_resp.status(), StatusCode::OK);
    let trunc_v: Value = serde_json::from_slice(
        &axum::body::to_bytes(trunc_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(trunc_v["deleted"], 1);
}

#[tokio::test]
async fn sse_ticket_auth_midstream_catchup_stop_and_idor() {
    let (_dir, _state, app, _uid_a, _uid_b, tok_a, tok_b, _tok_viewer, _sha_a1, mock_state) =
        setup_test_env().await;

    // Create two sessions for IDOR tests
    let make_sess = |tok: String| {
        let app_c = app.clone();
        async move {
            let r = app_c
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/api/chat")
                        .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(r#"{"title":"S1"}"#))
                        .unwrap(),
                )
                .await
                .unwrap();
            let v: Value = serde_json::from_slice(
                &axum::body::to_bytes(r.into_body(), usize::MAX)
                    .await
                    .unwrap(),
            )
            .unwrap();
            v["id"].as_str().unwrap().to_string()
        }
    };
    let sid1 = make_sess(tok_a.clone()).await;
    let sid2 = make_sess(tok_a.clone()).await;

    // Gated SSE stream so we can test mid-stream catchup & stop
    let gate = Arc::new(Notify::new());
    mock_state.steps.lock().unwrap().push_back(MockStep::SseChunks {
        chunks: vec![
            (None, Some("Part 1 ".to_string())),
            (None, Some("Part 2".to_string())),
        ],
        tool_call: None,
        delay_ms: 80,
        wait_gate: Some(gate.clone()),
    });

    let send_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/chat/{sid1}/message"))
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"question":"Test stream"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    let send_v: Value = serde_json::from_slice(
        &axum::body::to_bytes(send_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let mid1 = send_v["assistantMsgId"].as_str().unwrap().to_string();

    // ?token= must be rejected with 401
    let tok_q = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/chat/stream/{mid1}?token={tok_a}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(tok_q.status(), StatusCode::UNAUTHORIZED);

    // Cross-session IDOR: calling stop/pin/edit/regenerate with sid2 for mid1 (belongs to sid1) returns 404
    for path in [
        format!("/api/chat/{sid2}/message/{mid1}/stop"),
        format!("/api/chat/{sid2}/message/{mid1}/pin"),
        format!("/api/chat/{sid2}/message/{mid1}/regenerate"),
    ] {
        let r = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(path)
                    .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
    }

    // Cross-user IDOR: User B gets 404 on User A's session
    let b_get = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/chat/{sid1}"))
                .header(header::AUTHORIZATION, format!("Bearer {tok_b}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(b_get.status(), StatusCode::NOT_FOUND);

    // Release gate and connect SSE with single-use ticket
    let ticket = get_stream_ticket(&app, &tok_a).await;
    gate.notify_one();

    let sse_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/chat/stream/{mid1}?ticket={ticket}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sse_resp.status(), StatusCode::OK);
    let body_bytes = axum::body::to_bytes(sse_resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let events = parse_sse_events(&String::from_utf8_lossy(&body_bytes));
    assert!(events.iter().any(|e| e["type"] == "done"));

    // Reusing consumed ticket must fail with 401
    let reuse_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/chat/stream/{mid1}?ticket={ticket}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(reuse_resp.status(), StatusCode::UNAUTHORIZED);

    // Late connect after completion succeeds cleanly with immediate Done
    let ticket2 = get_stream_ticket(&app, &tok_a).await;
    let late_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/chat/stream/{mid1}?ticket={ticket2}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(late_resp.status(), StatusCode::OK);
    let late_bytes = axum::body::to_bytes(late_resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let late_events = parse_sse_events(&String::from_utf8_lossy(&late_bytes));
    assert_eq!(late_events.last().unwrap()["type"], "done");
}

#[tokio::test]
async fn agentic_18_tools_account_scope_isolation_xml_fallback_and_system_cmds() {
    let (_dir, state, app, _uid_a, _uid_b, tok_a, _tok_b, _tok_viewer, sha_a1, mock_state) =
        setup_test_env().await;

    // Create session scoped strictly to acc_a1
    let c_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/chat")
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"title":"Scoped Session","accountScope":"acc_a1"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    let sid = serde_json::from_slice::<Value>(
        &axum::body::to_bytes(c_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();

    // 1. /system commands
    for (cmd, expected) in [
        ("/system appinfo", "Live (AI Enabled)"),
        ("/system aiinfo", "Mock OpenAI"),
        ("/system aiindexinfo", "RAG Indexed Emails"),
        ("What is the indexing status?", "Total Emails"),
    ] {
        let r = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/api/chat/{sid}/message"))
                    .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(serde_json::to_vec(&json!({ "question": cmd })).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let mid = serde_json::from_slice::<Value>(
            &axum::body::to_bytes(r.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap()["assistantMsgId"]
            .as_str()
            .unwrap()
            .to_string();
        let ticket = get_stream_ticket(&app, &tok_a).await;
        let sse = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/chat/stream/{mid}?ticket={ticket}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let bytes = axum::body::to_bytes(sse.into_body(), usize::MAX).await.unwrap();
        let txt = String::from_utf8_lossy(&bytes);
        assert!(txt.contains(expected), "Command '{cmd}' missing '{expected}': {txt}");
    }

    // 2. Test XML fallback on HTTP 400 + <think> preservation + cross-account tool isolation
    {
        let mut q = mock_state.steps.lock().unwrap();
        // Turn 0 with OpenAI tools -> HTTP 400 -> automatic retry without tools
        q.push_back(MockStep::RejectToolsHttp400);
        // Retry Turn 0 in XML mode -> emits <think> and <fetch_email> for OUT-OF-SCOPE email_a2
        q.push_back(MockStep::SseChunks {
            chunks: vec![(
                None,
                Some("<think>Checking A2</think>\n<fetch_email>email_a2</fetch_email>".to_string()),
            )],
            tool_call: None,
            delay_ms: 0,
            wait_gate: None,
        });
        // Turn 1 in XML mode -> emits <get_attachment_text> for IN-SCOPE sha_a1 and <generate_document>
        q.push_back(MockStep::SseChunks {
            chunks: vec![(
                None,
                Some(format!(
                    "<think>Reading attachment</think>\n<get_attachment_text>{sha_a1}</get_attachment_text>"
                )),
            )],
            tool_call: None,
            delay_ms: 0,
            wait_gate: None,
        });
        // Turn 2 -> final answer
        q.push_back(MockStep::SseChunks {
            chunks: vec![(None, Some("Erişim kontrolü doğrulandı.".to_string()))],
            tool_call: None,
            delay_ms: 0,
            wait_gate: None,
        });
    }

    let r = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/chat/{sid}/message"))
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"question":"Check attachment and isolation"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    let mid_xml = serde_json::from_slice::<Value>(
        &axum::body::to_bytes(r.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap()["assistantMsgId"]
        .as_str()
        .unwrap()
        .to_string();

    let ticket = get_stream_ticket(&app, &tok_a).await;
    let sse = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/chat/stream/{mid_xml}?ticket={ticket}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let sse_raw = String::from_utf8_lossy(
        &axum::body::to_bytes(sse.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .to_string();
    let events = parse_sse_events(&sse_raw);

    // Verify fetch_email(email_a2) was blocked by account_scope_id = acc_a1!
    assert!(events.iter().any(|e| {
        e["type"] == "tool_call_result"
            && e["name"] == "fetch_email"
            && e["result"].as_str().unwrap_or("").contains("outside current account scope")
    }), "Out-of-scope email_a2 should be blocked: {sse_raw}");

    // Verify get_attachment_text(sha_a1) succeeded
    assert!(events.iter().any(|e| {
        e["type"] == "tool_call_result"
            && e["name"] == "get_attachment_text"
            && e["result"].as_str().unwrap_or("").contains("Fatura A1 ek metni")
    }));

    // Verify <think> from BOTH iterations was preserved!
    let done_ev = events.iter().find(|e| e["type"] == "done").unwrap();
    let think_str = done_ev["thinkingContent"].as_str().unwrap_or("");
    assert!(think_str.contains("Checking A2"), "Missing turn 0 think: {think_str}");
    assert!(think_str.contains("Reading attachment"), "Missing turn 1 think: {think_str}");

    // 3. Test generate_document (PDF) + set_reminder + draft_reply + contact tools via OpenAI tool_calls
    {
        let mut q = mock_state.steps.lock().unwrap();
        // Iteration 0: set_reminder + create_contact_note + get_contact_info + generate_document
        q.push_back(MockStep::SseChunks {
            chunks: vec![(Some("Executing tools".to_string()), None)],
            tool_call: Some((
                "tc_doc".to_string(),
                "generate_document".to_string(),
                json!({
                    "title": "Türkçe Belge",
                    "content": "# Başlık\n\nÖzet: ğüşiöç",
                    "format": "pdf"
                }),
            )),
            delay_ms: 0,
            wait_gate: None,
        });
        q.push_back(MockStep::SseChunks {
            chunks: vec![],
            tool_call: Some((
                "tc_rem".to_string(),
                "set_reminder".to_string(),
                json!({
                    "actionItemId": "act_a1",
                    "deadline": "2026-12-20"
                }),
            )),
            delay_ms: 0,
            wait_gate: None,
        });
        q.push_back(MockStep::SseChunks {
            chunks: vec![],
            tool_call: Some((
                "tc_note".to_string(),
                "create_contact_note".to_string(),
                json!({
                    "email": "client@example.com",
                    "note": "Önemli takip notu"
                }),
            )),
            delay_ms: 0,
            wait_gate: None,
        });
        q.push_back(MockStep::SseChunks {
            chunks: vec![(None, Some("Belge ve hatırlatıcı oluşturuldu.".to_string()))],
            tool_call: None,
            delay_ms: 0,
            wait_gate: None,
        });
    }

    let r2 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/chat/{sid}/message"))
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"question":"Create PDF doc, reminder, and contact note"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    let mid_tools = serde_json::from_slice::<Value>(
        &axum::body::to_bytes(r2.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap()["assistantMsgId"]
        .as_str()
        .unwrap()
        .to_string();

    let ticket3 = get_stream_ticket(&app, &tok_a).await;
    let sse3 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/chat/stream/{mid_tools}?ticket={ticket3}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let events3 = parse_sse_events(&String::from_utf8_lossy(
        &axum::body::to_bytes(sse3.into_body(), usize::MAX)
            .await
            .unwrap(),
    ));

    // Verify document_ready event & downloadable PDF bytes
    let doc_ev = events3
        .iter()
        .find(|e| e["type"] == "document_ready")
        .expect("missing document_ready");
    let dl_url = doc_ev["downloadUrl"].as_str().expect("downloadUrl");
    assert!(
        dl_url.starts_with("/api/chat/document/"),
        "downloadUrl must include /api prefix: {dl_url}"
    );
    let pdf_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(dl_url)
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(pdf_resp.status(), StatusCode::OK);
    let pdf_bytes = axum::body::to_bytes(pdf_resp.into_body(), usize::MAX)
        .await
        .unwrap();
    assert!(pdf_bytes.starts_with(b"%PDF-"));

    // Verify sla_reminders row linked BOTH action_item_id and email_id
    let (rem_aid, rem_eid): (Option<String>, Option<String>) = state
        .db
        .call(|conn| {
            conn.query_row(
                "SELECT action_item_id, email_id FROM sla_reminders LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(Into::into)
        })
        .await
        .unwrap();
    assert_eq!(rem_aid.as_deref(), Some("act_a1"));
    assert_eq!(rem_eid.as_deref(), Some("email_a1"));
}

#[tokio::test]
async fn remaining_chat_tools_and_edit_regenerate_stop_flow() {
    let (_dir, state, app, _uid_a, _uid_b, tok_a, _tok_b, tok_viewer, _sha_a1, mock_state) =
        setup_test_env().await;

    // Create session scoped to acc_a1
    let c_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/chat")
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"title":"All Tools","accountScope":"acc_a1"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    let sid = serde_json::from_slice::<Value>(
        &axum::body::to_bytes(c_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();

    // Drive a 4-iteration chain covering summarize_unread, search_emails, get_thread, create_action, reschedule_action, complete_action, change_priority, archive_email, flag_spam, draft_reply, generate_report, get_dashboard_stats, get_contact_info via XML calls
    {
        let mut q = mock_state.steps.lock().unwrap();
        q.push_back(MockStep::SseChunks {
            chunks: vec![(
                None,
                Some(
                    "<summarize_unread>{\"limit\":5}</summarize_unread>\n\
                     <search_emails>{\"query\":\"Fatura\",\"limit\":5}</search_emails>\n\
                     <get_thread>{\"email_id\":\"email_a1\"}</get_thread>\n\
                     <get_dashboard_stats>{}</get_dashboard_stats>\n\
                     <generate_report>{\"timeframe_days\":7}</generate_report>\n\
                     <get_contact_info>{\"email\":\"client@example.com\"}</get_contact_info>"
                        .to_string(),
                ),
            )],
            tool_call: None,
            delay_ms: 0,
            wait_gate: None,
        });
        q.push_back(MockStep::SseChunks {
            chunks: vec![(
                None,
                Some(
                    "<change_priority>{\"email_id\":\"email_a1\",\"priority\":\"high\"}</change_priority>\n\
                     <draft_reply>{\"email_id\":\"email_a1\",\"instructions\":\"Thank the client\",\"save_to_provider\":false}</draft_reply>\n\
                     <create_action>{\"task\":\"Follow up invoice\",\"deadline\":\"2026-12-25\",\"email_id\":\"email_a1\"}</create_action>\n\
                     <reschedule_action>{\"action_id\":\"act_a1\",\"new_deadline\":\"2026-12-30\"}</reschedule_action>\n\
                     <complete_action>{\"action_id\":\"act_a1\"}</complete_action>\n\
                     <archive_email>{\"email_id\":\"email_a1\"}</archive_email>"
                        .to_string(),
                ),
            )],
            tool_call: None,
            delay_ms: 0,
            wait_gate: None,
        });
        q.push_back(MockStep::SseChunks {
            chunks: vec![(
                None,
                Some("<flag_spam>{\"email_id\":\"email_a1\"}</flag_spam>".to_string()),
            )],
            tool_call: None,
            delay_ms: 0,
            wait_gate: None,
        });
        q.push_back(MockStep::SseChunks {
            chunks: vec![(None, Some("All 18 tools verified.".to_string()))],
            tool_call: None,
            delay_ms: 0,
            wait_gate: None,
        });
        // Extra mock step for draft_reply internal completion call!
        // Wait: draft_reply calls AiService::chat_completion directly! Let's make sure the queue order accounts for it:
    }
    // Clear and push exact order including draft_reply's internal chat_completion call between turn 1 & turn 2!
    {
        let mut q = mock_state.steps.lock().unwrap();
        q.clear();
        // Turn 0
        q.push_back(MockStep::SseChunks {
            chunks: vec![(
                None,
                Some(
                    "<summarize_unread>{\"limit\":5}</summarize_unread>\n\
                     <search_emails>{\"query\":\"Fatura\",\"limit\":5}</search_emails>\n\
                     <get_thread>{\"email_id\":\"email_a1\"}</get_thread>\n\
                     <get_dashboard_stats>{}</get_dashboard_stats>\n\
                     <generate_report>{\"timeframe_days\":7}</generate_report>\n\
                     <get_contact_info>{\"email\":\"client@example.com\"}</get_contact_info>"
                        .to_string(),
                ),
            )],
            tool_call: None,
            delay_ms: 0,
            wait_gate: None,
        });
        // Turn 1
        q.push_back(MockStep::SseChunks {
            chunks: vec![(
                None,
                Some(
                    "<change_priority>{\"email_id\":\"email_a1\",\"priority\":\"high\"}</change_priority>\n\
                     <draft_reply>{\"email_id\":\"email_a1\",\"instructions\":\"Thank the client\",\"save_to_provider\":false}</draft_reply>\n\
                     <create_action>{\"task\":\"Follow up invoice\",\"deadline\":\"2026-12-25\",\"email_id\":\"email_a1\"}</create_action>\n\
                     <reschedule_action>{\"action_id\":\"act_a1\",\"new_deadline\":\"2026-12-30\"}</reschedule_action>\n\
                     <complete_action>{\"action_id\":\"act_a1\"}</complete_action>\n\
                     <archive_email>{\"email_id\":\"email_a1\"}</archive_email>"
                        .to_string(),
                ),
            )],
            tool_call: None,
            delay_ms: 0,
            wait_gate: None,
        });
        // draft_reply internal LLM call
        q.push_back(MockStep::JsonContent("Sayın Müşteri, faturanız için teşekkür ederiz.".to_string()));
        // Turn 2
        q.push_back(MockStep::SseChunks {
            chunks: vec![(
                None,
                Some("<flag_spam>{\"email_id\":\"email_a1\"}</flag_spam>".to_string()),
            )],
            tool_call: None,
            delay_ms: 0,
            wait_gate: None,
        });
        // Turn 3
        q.push_back(MockStep::SseChunks {
            chunks: vec![(None, Some("All 18 tools verified.".to_string()))],
            tool_call: None,
            delay_ms: 0,
            wait_gate: None,
        });
    }

    let r = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/chat/{sid}/message"))
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"question":"Run full tool suite"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    let r_v: Value = serde_json::from_slice(
        &axum::body::to_bytes(r.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let u_mid = r_v["userMsgId"].as_str().unwrap().to_string();
    let a_mid = r_v["assistantMsgId"].as_str().unwrap().to_string();

    let ticket = get_stream_ticket(&app, &tok_a).await;
    let sse = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/chat/stream/{a_mid}?ticket={ticket}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let sse_raw = String::from_utf8_lossy(
        &axum::body::to_bytes(sse.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .to_string();
    let events = parse_sse_events(&sse_raw);
    assert!(events.iter().any(|e| e["type"] == "done" && e["text"] == "All 18 tools verified."), "SSE: {sse_raw}");

    // Verify DB mutations occurred
    let (draft, classif, is_arch, act_status): (Option<String>, Option<String>, i64, String) = state
        .db
        .call(|conn| {
            let e = conn.query_row(
                "SELECT draft_reply, classification, is_archived FROM emails WHERE id = 'email_a1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            let a_st: String = conn.query_row(
                "SELECT status FROM action_items WHERE id = 'act_a1'",
                [],
                |r| r.get(0),
            )?;
            Ok((e.0, e.1, e.2, a_st))
        })
        .await
        .unwrap();
    assert!(draft.as_deref().unwrap_or("").contains("teşekkür"));
    assert_eq!(classif.as_deref(), Some("spam"));
    assert_eq!(is_arch, 1);
    assert_eq!(act_status, "done");

    // Verify edit & regenerate work end-to-end
    mock_state
        .steps
        .lock()
        .unwrap()
        .push_back(MockStep::JsonContent("Edited answer.".to_string()));
    let edit_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/chat/{sid}/message/{u_mid}/edit"))
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"content":"Edited question"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(edit_resp.status(), StatusCode::ACCEPTED);
    let e_mid = serde_json::from_slice::<Value>(
        &axum::body::to_bytes(edit_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap()["assistantMsgId"]
        .as_str()
        .unwrap()
        .to_string();
    let t_edit = get_stream_ticket(&app, &tok_a).await;
    let sse_edit = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/chat/stream/{e_mid}?ticket={t_edit}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let ev_edit = parse_sse_events(&String::from_utf8_lossy(
        &axum::body::to_bytes(sse_edit.into_body(), usize::MAX)
            .await
            .unwrap(),
    ));
    assert!(ev_edit.iter().any(|e| e["type"] == "done" && e["text"] == "Edited answer."));

    // Viewer gets 403 on edit/regenerate/pin/truncate/delete
    for (method, path) in [
        ("POST", format!("/api/chat/{sid}/message")),
        ("POST", format!("/api/chat/{sid}/message/{e_mid}/regenerate")),
        ("POST", format!("/api/chat/{sid}/message/{e_mid}/pin")),
        ("DELETE", format!("/api/chat/{sid}")),
    ] {
        let vr = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .header(header::AUTHORIZATION, format!("Bearer {tok_viewer}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"question":"hi"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(vr.status(), StatusCode::FORBIDDEN);
    }
}

#[tokio::test]
async fn active_midstream_stop_preserves_partial_text_and_marks_cancelled() {
    use futures_util::StreamExt;

    let (_dir, state, app, _uid_a, _uid_b, tok_a, _tok_b, _tok_viewer, _sha_a1, mock_state) =
        setup_test_env().await;

    let c_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/chat")
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"title":"Stop Midstream"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    let sid = serde_json::from_slice::<Value>(
        &axum::body::to_bytes(c_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();

    let hold_gate = Arc::new(Notify::new());
    mock_state
        .steps
        .lock()
        .unwrap()
        .push_back(MockStep::SseHoldAfterChunk {
            first_chunk: (
                Some("PartialThink ".to_string()),
                Some("PartialBeforeStop ".to_string()),
            ),
            hold_gate: hold_gate.clone(),
        });

    let send_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/chat/{sid}/message"))
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"question":"Stream then stop"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(send_resp.status(), StatusCode::ACCEPTED);
    let mid = serde_json::from_slice::<Value>(
        &axum::body::to_bytes(send_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap()["assistantMsgId"]
        .as_str()
        .unwrap()
        .to_string();

    let ticket = get_stream_ticket(&app, &tok_a).await;
    let sse_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/chat/stream/{mid}?ticket={ticket}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sse_resp.status(), StatusCode::OK);

    let mut body_stream = sse_resp.into_body().into_data_stream();
    let mut raw_sse = String::new();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while let Some(chunk_res) = body_stream.next().await {
            let chunk = chunk_res.expect("sse chunk");
            raw_sse.push_str(&String::from_utf8_lossy(&chunk));
            if raw_sse.contains("PartialBeforeStop") {
                break;
            }
        }
    })
    .await
    .expect("timed out waiting for partial streamed chunk");

    // Issue /stop while SSE stream is actively open and waiting on hold_gate
    let stop_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/chat/{sid}/message/{mid}/stop"))
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(stop_resp.status(), StatusCode::OK);
    let stop_v: Value = serde_json::from_slice(
        &axum::body::to_bytes(stop_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(stop_v["cancelled"], true);

    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while let Some(chunk_res) = body_stream.next().await {
            let chunk = chunk_res.expect("sse tail chunk");
            raw_sse.push_str(&String::from_utf8_lossy(&chunk));
        }
    })
    .await
    .expect("timed out waiting for SSE stream termination after stop");
    hold_gate.notify_one();

    let events = parse_sse_events(&raw_sse);
    assert!(
        !events.iter().any(|e| e["type"] == "error"),
        "Mid-stream stop must NOT emit error event: {raw_sse}"
    );
    let done_ev = events
        .iter()
        .find(|e| e["type"] == "done")
        .unwrap_or_else(|| panic!("Missing done event after stop: {raw_sse}"));
    assert!(
        done_ev["text"]
            .as_str()
            .unwrap_or("")
            .contains("PartialBeforeStop"),
        "Done event must preserve partial text: {done_ev:?}"
    );

    let (status, content, thinking): (String, String, Option<String>) = state
        .db
        .call(move |conn| {
            conn.query_row(
                "SELECT status, content, thinking_content FROM chat_messages WHERE id = ?1",
                params![mid],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .map_err(Into::into)
        })
        .await
        .unwrap();
    assert_eq!(status, "cancelled");
    assert!(
        content.contains("PartialBeforeStop"),
        "DB content must preserve partial text, got: {content:?}"
    );
    assert!(
        thinking.as_deref().unwrap_or("").contains("PartialThink"),
        "DB thinking_content must preserve partial thinking, got: {thinking:?}"
    );
}

#[tokio::test]
async fn xml_fallback_preserves_full_5_turn_budget() {
    let (_dir, _state, app, _uid_a, _uid_b, tok_a, _tok_b, _tok_viewer, _sha_a1, mock_state) =
        setup_test_env().await;

    let c_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/chat")
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"title":"XML 5 Turns"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    let sid = serde_json::from_slice::<Value>(
        &axum::body::to_bytes(c_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();

    {
        let mut q = mock_state.steps.lock().unwrap();
        q.push_back(MockStep::RejectToolsHttp400);
        for _ in 0..4 {
            q.push_back(MockStep::SseChunks {
                chunks: vec![(None, Some("<get_dashboard_stats>{}</get_dashboard_stats>".to_string()))],
                tool_call: None,
                delay_ms: 0,
                wait_gate: None,
            });
        }
        q.push_back(MockStep::SseChunks {
            chunks: vec![(None, Some("Five XML turns completed.".to_string()))],
            tool_call: None,
            delay_ms: 0,
            wait_gate: None,
        });
    }

    let send_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/chat/{sid}/message"))
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"question":"Run 5 XML turns"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    let mid = serde_json::from_slice::<Value>(
        &axum::body::to_bytes(send_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap()["assistantMsgId"]
        .as_str()
        .unwrap()
        .to_string();

    let ticket = get_stream_ticket(&app, &tok_a).await;
    let sse = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/chat/stream/{mid}?ticket={ticket}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let sse_raw = String::from_utf8_lossy(
        &axum::body::to_bytes(sse.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .to_string();
    let events = parse_sse_events(&sse_raw);
    let tc_count = events
        .iter()
        .filter(|e| e["type"] == "tool_call_result")
        .count();
    assert_eq!(tc_count, 4, "Expected 4 XML tool call results + 1 final turn: {sse_raw}");
    assert!(
        events
            .iter()
            .any(|e| e["type"] == "done" && e["text"] == "Five XML turns completed."),
        "5th XML turn final answer missing: {sse_raw}"
    );
}

#[tokio::test]
async fn t5_srv_07_initial_rag_preserves_attachment_citation_when_email_ranks_first() {
    let (_dir, state, app, uid_a, _uid_b, tok_a, _tok_b, _tok_viewer, _sha_a1, mock_state) =
        setup_test_env().await;

    let sha_rank = "c".repeat(64);
    let sha_rank_db = sha_rank.clone();
    state
        .db
        .call(move |conn| {
            let now = now_iso();
            let v_hi = validate_and_encode_vector(&[1.0, 0.0, 0.0, 0.0]).unwrap();
            let v_lo = validate_and_encode_vector(&[0.6, 0.8, 0.0, 0.0]).unwrap();
            conn.execute(
                "INSERT INTO email_threads (id, user_id, account_id, provider_thread_id, subject, snippet, latest_received_at, updated_at)
                 VALUES ('thr_rank', ?1, 'acc_a1', 'thr_rank', 'QuantumZebra99 Budget', '', ?2, ?2)",
                params![uid_a, now],
            )?;
            conn.execute(
                "INSERT INTO emails (id, user_id, account_id, thread_id, provider_message_id, from_address, from_name, subject, body_plain, is_read, received_at, created_at)
                 VALUES ('eml_rank', ?1, 'acc_a1', 'thr_rank', 'eml_rank', 'fin@example.com', 'Finance', 'QuantumZebra99 Budget', 'QuantumZebra99 invoice summary body', 0, ?2, ?2)",
                params![uid_a, now],
            )?;
            conn.execute(
                "INSERT INTO cas_blobs (sha256, storage_key, byte_size, mime_type, ocr_status, extracted_text, created_at, updated_at)
                 VALUES (?1, ?1, 100, 'application/pdf', 'completed', 'QuantumZebra99 line item breakdown', ?2, ?2)",
                params![sha_rank_db, now],
            )?;
            conn.execute(
                "INSERT INTO email_attachments (id, email_id, user_id, sha256, original_filename, mime_type, byte_size, created_at)
                 VALUES ('att_rank', 'eml_rank', ?1, ?2, 'budget_zebra.pdf', 'application/pdf', 100, ?3)",
                params![uid_a, sha_rank_db, now],
            )?;
            conn.execute(
                "INSERT INTO rag_chunks (id, user_id, account_id, source_type, source_id, email_id, chunk_index, title, sender, received_at, content_text, embedding_model, vector_dim, vector_f32_le, norm, created_at)
                 VALUES ('rc_e_hi', ?1, 'acc_a1', 'email', 'eml_rank', 'eml_rank', 0, 'QuantumZebra99 Budget', 'fin@example.com', ?2, 'QuantumZebra99 invoice summary body', 'mock-embed', 4, ?3, 1.0, ?2)",
                params![uid_a, now, v_hi.0],
            )?;
            conn.execute(
                "INSERT INTO rag_chunks (id, user_id, account_id, source_type, source_id, email_id, chunk_index, title, sender, received_at, content_text, embedding_model, vector_dim, vector_f32_le, norm, created_at)
                 VALUES ('rc_a_lo', ?1, 'acc_a1', 'attachment', ?4, 'eml_rank', 0, 'QuantumZebra99 Budget [budget_zebra.pdf]', 'fin@example.com', ?2, 'QuantumZebra99 line item breakdown', 'mock-embed', 4, ?5, 1.0, ?2)",
                params![uid_a, now, v_hi.0, sha_rank_db, v_lo.0],
            )?;
            Ok(())
        })
        .await
        .unwrap();

    mock_state.steps.lock().unwrap().push_back(MockStep::SseChunks {
        chunks: vec![(None, Some("QuantumZebra99 summary ready.".to_string()))],
        tool_call: None,
        delay_ms: 0,
        wait_gate: None,
    });

    let c_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/chat")
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"title":"RAG Citation Merge"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    let sid = serde_json::from_slice::<Value>(
        &axum::body::to_bytes(c_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();

    let send_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/chat/{sid}/message"))
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"question":"QuantumZebra99 invoice summary"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    let mid = serde_json::from_slice::<Value>(
        &axum::body::to_bytes(send_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap()["assistantMsgId"]
        .as_str()
        .unwrap()
        .to_string();

    let ticket = get_stream_ticket(&app, &tok_a).await;
    let sse = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/chat/stream/{mid}?ticket={ticket}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let sse_raw = String::from_utf8_lossy(
        &axum::body::to_bytes(sse.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .to_string();
    let events = parse_sse_events(&sse_raw);
    let cit_ev = events
        .iter()
        .find(|e| e["type"] == "citations")
        .unwrap_or_else(|| panic!("Missing citations event: {sse_raw}"));
    let cits = cit_ev["citations"].as_array().expect("citations array");
    let eml_cit = cits
        .iter()
        .find(|c| c["emailId"] == "eml_rank")
        .unwrap_or_else(|| panic!("Missing citation for eml_rank: {cits:?}"));
    assert_eq!(
        eml_cit["sha256"].as_str(),
        Some(sha_rank.as_str()),
        "Initial RAG dropped attachment sha256 when email ranked first: {eml_cit:?}"
    );
    assert_eq!(
        eml_cit["attachmentId"].as_str(),
        Some(sha_rank.as_str()),
        "Initial RAG dropped attachmentId when email ranked first: {eml_cit:?}"
    );
}

#[tokio::test]
async fn t5_srv_14_chat_agent_excludes_and_rejects_trashed_tombstone_emails() {
    let (_dir, state, app, uid_a, _uid_b, tok_a, _tok_b, _tok_v, _sha_a1, mock_state) =
        setup_test_env().await;

    let now = now_iso();
    let sha_trashed = "d".repeat(64);
    let sha_shared = "e".repeat(64);
    let sha_trashed_q = sha_trashed.clone();
    let sha_shared_q = sha_shared.clone();
    let uid_a_q = uid_a.clone();
    state
        .db
        .call(move |conn| {
            // Add a trashed sibling in thr_a1, a trashed-only attachment, and a shared attachment
            conn.execute(
                "INSERT INTO emails (
                    id, user_id, account_id, thread_id, provider_message_id,
                    from_address, from_name, subject, snippet, body_plain, is_read,
                    is_trashed, received_at, created_at
                 ) VALUES (
                    'email_a1_trashed', ?1, 'acc_a1', 'thr_a1', 'msg_a1_trashed',
                    'eve@example.com', 'Eve', 'Trashed Sibling Subject', 'SECRET_TRASHED_SNIPPET_TOKEN',
                    'SECRET_TRASHED_BODY_TOKEN', 0, 1, ?2, ?2
                 )",
                params![uid_a_q, now],
            )?;
            conn.execute(
                "INSERT INTO cas_blobs (
                    sha256, storage_key, byte_size, mime_type, ocr_status,
                    extracted_text, created_at, updated_at
                 ) VALUES (?1, ?1, 64, 'text/plain', 'completed', 'SECRET_TRASHED_ATT_TOKEN', ?2, ?2)",
                params![sha_trashed_q, now],
            )?;
            conn.execute(
                "INSERT INTO email_attachments (
                    id, email_id, user_id, sha256, original_filename, mime_type, byte_size, created_at
                 ) VALUES ('att_trashed_only', 'email_a1_trashed', ?1, ?2, 'trashed.txt', 'text/plain', 64, ?3)",
                params![uid_a_q, sha_trashed_q, now],
            )?;
            conn.execute(
                "INSERT INTO cas_blobs (
                    sha256, storage_key, byte_size, mime_type, ocr_status,
                    extracted_text, created_at, updated_at
                 ) VALUES (?1, ?1, 64, 'text/plain', 'completed', 'SHARED_LIVE_ATT_TOKEN', ?2, ?2)",
                params![sha_shared_q, now],
            )?;
            conn.execute(
                "INSERT INTO email_attachments (
                    id, email_id, user_id, sha256, original_filename, mime_type, byte_size, created_at
                 ) VALUES
                    ('att_shared_trashed', 'email_a1_trashed', ?1, ?2, 'shared.txt', 'text/plain', 64, ?3),
                    ('att_shared_live', 'email_a1', ?1, ?2, 'shared.txt', 'text/plain', 64, ?3)",
                params![uid_a_q, sha_shared_q, now],
            )?;
            // Pre-existing action item linked to email that later became trashed
            conn.execute(
                "INSERT INTO action_items (
                    id, user_id, source_type, source_id, account_id, kind, title, priority, status, created_at, updated_at
                 ) VALUES ('act_pre_tomb', ?1, 'email', 'email_a1_trashed', 'acc_a1', 'inbound', 'Existing Task', 'medium', 'todo', ?2, ?2)",
                params![uid_a_q, now],
            )?;
            Ok(())
        })
        .await
        .unwrap();

    // Create chat session
    let c_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/chat")
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"title":"Tombstone Guard"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(c_resp.status(), StatusCode::CREATED);
    let sess: Value = serde_json::from_slice(
        &axum::body::to_bytes(c_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let sid = sess["id"].as_str().unwrap().to_string();

    let invoke_tool = |name: &'static str, args: Value| {
        let app = app.clone();
        let tok_a = tok_a.clone();
        let sid = sid.clone();
        let mock_state = mock_state.clone();
        async move {
            let req_start = mock_state.requests.lock().unwrap().len();
            let expects_internal_llm = name == "draft_reply"
                && args.get("emailId").and_then(|v| v.as_str()) != Some("email_a1_trashed");
            {
                let mut q = mock_state.steps.lock().unwrap();
                q.clear();
                q.push_back(MockStep::SseChunks {
                    chunks: vec![],
                    tool_call: Some((format!("tc_{name}"), name.to_string(), args)),
                    delay_ms: 0,
                    wait_gate: None,
                });
                if expects_internal_llm {
                    q.push_back(MockStep::JsonContent("Draft OK".to_string()));
                }
                q.push_back(MockStep::SseChunks {
                    chunks: vec![(None, Some("done".to_string()))],
                    tool_call: None,
                    delay_ms: 0,
                    wait_gate: None,
                });
            }
            let send = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(format!("/api/chat/{sid}/message"))
                        .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(json!({ "question": format!("run {name}") }).to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(send.status(), StatusCode::ACCEPTED);
            let sv: Value = serde_json::from_slice(
                &axum::body::to_bytes(send.into_body(), usize::MAX)
                    .await
                    .unwrap(),
            )
            .unwrap();
            let a_mid = sv["assistantMsgId"].as_str().unwrap().to_string();
            let ticket = get_stream_ticket(&app, &tok_a).await;
            let sse = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(format!("/api/chat/stream/{a_mid}?ticket={ticket}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(sse.status(), StatusCode::OK);
            let _ = axum::body::to_bytes(sse.into_body(), usize::MAX).await.unwrap();

            let reqs = mock_state.requests.lock().unwrap()[req_start..].to_vec();
            let tool_output = reqs
                .iter()
                .flat_map(|r| r["messages"].as_array().into_iter().flatten())
                .filter(|m| m["role"] == "tool")
                .map(|m| m["content"].as_str().unwrap_or("").to_string())
                .next_back()
                .unwrap_or_default();
            (tool_output, reqs)
        }
    };

    // 1. get_thread on thr_a1 must exclude email_a1_trashed; get_thread by trashed emailId must reject
    let (out_thread, _) = invoke_tool("get_thread", json!({ "threadId": "thr_a1" })).await;
    assert!(
        !out_thread.contains("email_a1_trashed"),
        "get_thread leaked trashed id: {out_thread}"
    );
    assert!(
        !out_thread.contains("SECRET_TRASHED_BODY_TOKEN"),
        "get_thread leaked trashed body: {out_thread}"
    );
    assert!(
        out_thread.contains("email_a1"),
        "get_thread must still include live sibling"
    );

    let (out_thread_by_trashed, _) =
        invoke_tool("get_thread", json!({ "emailId": "email_a1_trashed" })).await;
    assert!(
        out_thread_by_trashed.to_ascii_lowercase().contains("not found"),
        "get_thread by trashed email_id must reject: {out_thread_by_trashed}"
    );

    // 2. get_attachment_text on trashed-only attachment must not return extracted text,
    //    while shared attachment with a live email remains accessible.
    let (out_att, _) = invoke_tool("get_attachment_text", json!({ "sha256": sha_trashed })).await;
    assert!(
        !out_att.contains("SECRET_TRASHED_ATT_TOKEN"),
        "get_attachment_text leaked trashed attachment: {out_att}"
    );
    assert!(
        out_att.to_ascii_lowercase().contains("not found"),
        "get_attachment_text on trashed-only sha must reject: {out_att}"
    );

    let (out_shared_att, _) =
        invoke_tool("get_attachment_text", json!({ "sha256": sha_shared })).await;
    assert!(
        out_shared_att.contains("SHARED_LIVE_ATT_TOKEN"),
        "shared attachment with a live email must remain accessible: {out_shared_att}"
    );

    // 3. draft_reply on live sibling email_a1 must NOT leak trashed sibling into LLM thread context
    let (_out_draft_live, reqs_draft) = invoke_tool(
        "draft_reply",
        json!({ "emailId": "email_a1", "instructions": "Reply politely" }),
    )
    .await;
    let prompt_dump = serde_json::to_string(&reqs_draft).unwrap();
    assert!(
        !prompt_dump.contains("SECRET_TRASHED_BODY_TOKEN"),
        "draft_reply leaked trashed sibling context"
    );

    // 4. Direct read/mutate tools on email_a1_trashed must refuse / report not found
    for (tool, args) in [
        ("fetch_email", json!({ "emailId": "email_a1_trashed" })),
        ("draft_reply", json!({ "emailId": "email_a1_trashed", "instructions": "Reply" })),
        ("archive_email", json!({ "emailId": "email_a1_trashed" })),
        ("change_priority", json!({ "emailId": "email_a1_trashed", "priority": "high" })),
        ("flag_spam", json!({ "emailId": "email_a1_trashed", "isSpam": true })),
        ("create_action", json!({ "emailId": "email_a1_trashed", "task": "Do not create" })),
        ("set_reminder", json!({ "emailId": "email_a1_trashed", "deadline": "2026-12-10T00:00:00Z" })),
    ] {
        let (out, _) = invoke_tool(tool, args).await;
        assert!(
            !out.contains("SECRET_TRASHED_BODY_TOKEN"),
            "{tool} leaked trashed body: {out}"
        );
        assert!(
            out.to_ascii_lowercase().contains("not found"),
            "{tool} should reject trashed email as not found, got: {out}"
        );
    }

    // 5. Attachment REST endpoints must return 404 for trashed-only sha256,
    //    and 200 (with trashed email excluded from linkedEmails) for shared sha256.
    for (method, path, body_opt) in [
        ("GET", format!("/api/attachments/{sha_trashed}"), None),
        ("GET", format!("/api/attachments/{sha_trashed}/signed-url"), None),
        ("GET", format!("/api/attachments/{sha_trashed}/text"), None),
        ("PUT", format!("/api/attachments/{sha_trashed}/text"), Some(json!({ "editedText": "Overwrite" }))),
        ("GET", format!("/api/attachments/{sha_trashed}/pages"), None),
        ("POST", format!("/api/attachments/{sha_trashed}/rotate"), Some(json!({ "rotations": { "1": 90 } }))),
    ] {
        let mut builder = Request::builder()
            .method(method)
            .uri(&path)
            .header(header::AUTHORIZATION, format!("Bearer {tok_a}"));
        let body = if let Some(v) = body_opt {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            Body::from(v.to_string())
        } else {
            Body::empty()
        };
        let resp = app.clone().oneshot(builder.body(body).unwrap()).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::NOT_FOUND,
            "{method} {path} must return 404 for trashed-only attachment"
        );
    }

    let shared_text_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/attachments/{sha_shared}/text"))
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(shared_text_resp.status(), StatusCode::OK);

    let shared_meta_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/attachments/{sha_shared}"))
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(shared_meta_resp.status(), StatusCode::OK);
    let shared_meta: Value = serde_json::from_slice(
        &axum::body::to_bytes(shared_meta_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let linked_str = shared_meta["linkedEmails"].to_string();
    assert!(linked_str.contains("email_a1"));
    assert!(
        !linked_str.contains("email_a1_trashed") && !linked_str.contains("Trashed Sibling Subject"),
        "GET /api/attachments/{{sha_shared}} linkedEmails leaked trashed email: {linked_str}"
    );

    // 6. GET /api/emails/email_a1_trashed must return 404, and GET /api/actions must never
    //    create or surface trashed email subject/snippet.
    let trashed_detail = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/emails/email_a1_trashed")
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(trashed_detail.status(), StatusCode::NOT_FOUND);

    let actions_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/actions?status=all")
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(actions_resp.status(), StatusCode::OK);
    let actions_body = String::from_utf8(
        axum::body::to_bytes(actions_resp.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(
        !actions_body.contains("Do not create"),
        "create_action must not have created an action on trashed email: {actions_body}"
    );
    assert!(
        !actions_body.contains("Trashed Sibling Subject")
            && !actions_body.contains("SECRET_TRASHED_SNIPPET_TOKEN"),
        "GET /api/actions leaked trashed email metadata: {actions_body}"
    );
}

#[tokio::test]
async fn chat_runs_final_synthesis_turn_when_xml_tool_budget_exhausted() {
    let (_dir, _state, app, _uid_a, _uid_b, tok_a, _tok_b, _tok_viewer, _sha_a1, mock_state) =
        setup_test_env().await;

    let c_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/chat")
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"title":"Budget Synthesis"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    let sid = serde_json::from_slice::<Value>(
        &axum::body::to_bytes(c_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();

    let max_iters = axiom_server::services::chat_agent::MAX_TOOL_ITERATIONS;
    {
        let mut q = mock_state.steps.lock().unwrap();
        q.push_back(MockStep::RejectToolsHttp400);
        // Emit XML tool calls on every single allowed tool-budget turn
        for _ in 0..max_iters {
            q.push_back(MockStep::SseChunks {
                chunks: vec![(
                    None,
                    Some("<get_dashboard_stats>{}</get_dashboard_stats>".to_string()),
                )],
                tool_call: None,
                delay_ms: 0,
                wait_gate: None,
            });
        }
        // Final synthesis-only turn (must be invoked even after hitting MAX_TOOL_ITERATIONS)
        q.push_back(MockStep::SseChunks {
            chunks: vec![(
                None,
                Some("Acil görevler bulundu: Bütçe onayı ve tedarikçi yanıtı.".to_string()),
            )],
            tool_call: None,
            delay_ms: 0,
            wait_gate: None,
        });
    }

    let send_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/chat/{sid}/message"))
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"question":"Bekleyen acil görevler var mı?"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    let mid = serde_json::from_slice::<Value>(
        &axum::body::to_bytes(send_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap()["assistantMsgId"]
        .as_str()
        .unwrap()
        .to_string();

    let ticket = get_stream_ticket(&app, &tok_a).await;
    let sse = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/chat/stream/{mid}?ticket={ticket}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let sse_raw = String::from_utf8_lossy(
        &axum::body::to_bytes(sse.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .to_string();
    let events = parse_sse_events(&sse_raw);
    let tc_count = events
        .iter()
        .filter(|e| e["type"] == "tool_call_result")
        .count();
    assert_eq!(tc_count, max_iters);
    assert!(
        events.iter().any(|e| {
            e["type"] == "done"
                && e["text"] == "Acil görevler bulundu: Bütçe onayı ve tedarikçi yanıtı."
        }),
        "Expected final synthesis answer after hitting tool budget: {sse_raw}"
    );
    // Verify synthesis request carried no XML tool instructions
    let reqs = mock_state.requests.lock().unwrap();
    let synth_req = reqs
        .iter()
        .find(|r| {
            r["messages"][0]["content"]
                .as_str()
                .is_some_and(|s| s.contains("You have finished gathering tool results"))
        })
        .expect("Expected synthesis-only system prompt");
    assert!(synth_req.get("tools").is_none());
    assert!(
        !synth_req["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("AVAILABLE TOOLS")
    );
}
