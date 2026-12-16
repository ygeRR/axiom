use axum::body::Body;
use axum::extract::{Multipart, Path as AxumPath};
use axum::http::{Request, StatusCode};
use axum::routing::post;
use axum::{Json, Router};
use axiom_server::routes::build_app_router;
use axiom_server::services::digest::DigestKind;
use axiom_server::services::notifications::{is_in_quiet_hours_at, EmailNotifyContext};
use axiom_server::services::telegram::{TgCallbackQuery, TgChat, TgMessage, TgUpdate, TgUser};
use axiom_server::state::AppState;
use chrono::{Duration as ChronoDuration, TimeZone, Timelike, Utc};
use rusqlite::params;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;
use tokio::sync::Mutex as AsyncMutex;
use tower::ServiceExt;

static ENV_LOCK: AsyncMutex<()> = AsyncMutex::const_new(());

#[derive(Debug, Default)]
struct RecordedCall {
    kind: String,
    text: String,
    doc_bytes: Vec<u8>,
}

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

#[test]
fn quiet_hours_handles_midnight_wrap_same_day_and_disabled() {
    // 23..07 midnight wrap
    assert!(is_in_quiet_hours_at(23, 7, 23));
    assert!(is_in_quiet_hours_at(23, 7, 0));
    assert!(is_in_quiet_hours_at(23, 7, 6));
    assert!(!is_in_quiet_hours_at(23, 7, 7));
    assert!(!is_in_quiet_hours_at(23, 7, 15));

    // 01..06 same-day
    assert!(is_in_quiet_hours_at(1, 6, 3));
    assert!(!is_in_quiet_hours_at(1, 6, 0));
    assert!(!is_in_quiet_hours_at(1, 6, 6));

    // 08..08 disabled
    assert!(!is_in_quiet_hours_at(8, 8, 8));
}

#[tokio::test]
async fn channels_crud_secret_masking_ssrf_and_no_fcm() {
    let _guard = ENV_LOCK.lock().await;
    unsafe {
        std::env::remove_var("AXIOM_TEST_ALLOW_LOOPBACK_URLS");
    }
    let dir = tempfile::tempdir().unwrap();
    let state = AppState::initialize(dir.path(), None).unwrap();
    let app = build_app_router(state.clone());
    let (tok, uid) = setup_admin(&app).await;

    // 1. FCM / push is rejected
    let fcm_resp = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/channels",
            &tok,
            Some(json!({ "kind": "fcm", "name": "Push", "config": {} })),
        ))
        .await
        .unwrap();
    assert!(!fcm_resp.status().is_success());

    // 2. SSRF blocks loopback & metadata URLs by default (403 SSRF_BLOCKED)
    for bad_url in [
        "http://127.0.0.1:9999/hook",
        "http://169.254.169.254/latest/meta-data",
        "http://10.0.0.5/internal",
    ] {
        let r = app
            .clone()
            .oneshot(auth_req(
                "POST",
                "/api/channels",
                &tok,
                Some(json!({
                    "kind": "discord",
                    "name": "Bad Hook",
                    "config": { "webhookUrl": bad_url }
                })),
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN, "Must block {bad_url}");
    }

    // 3. Create Telegram channel -> secret encrypted & masked in GET
    let create_resp = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/channels",
            &tok,
            Some(json!({
                "kind": "telegram",
                "name": "Ops Bot",
                "config": { "botToken": "123456:SECRET_TOKEN_9876", "authorizedChatIds": [555111] }
            })),
        ))
        .await
        .unwrap();
    assert_eq!(create_resp.status(), StatusCode::CREATED);
    let created: Value = serde_json::from_slice(
        &axum::body::to_bytes(create_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let cid = created["id"].as_str().unwrap().to_string();
    assert_eq!(created["configSummary"]["botTokenPreview"], "••••9876");
    assert!(!created.to_string().contains("SECRET_TOKEN_9876"));

    // Verify encrypted at rest in SQLite
    let raw_enc: String = state
        .db
        .call({
            let cid_c = cid.clone();
            move |conn| {
                conn.query_row(
                    "SELECT config_enc FROM notification_channels WHERE id = ?1",
                    params![cid_c],
                    |r| r.get(0),
                )
                .map_err(Into::into)
            }
        })
        .await
        .unwrap();
    assert!(!raw_enc.contains("SECRET_TOKEN_9876"));

    // Partial update omitting botToken preserves stored token
    let upd_resp = app
        .clone()
        .oneshot(auth_req(
            "PUT",
            &format!("/api/channels/{cid}"),
            &tok,
            Some(json!({
                "name": "Ops Bot Updated",
                "config": { "authorizedChatIds": [555111, 777222] }
            })),
        ))
        .await
        .unwrap();
    assert_eq!(upd_resp.status(), StatusCode::OK);
    let upd_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(upd_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(upd_val["configSummary"]["botTokenPreview"], "••••9876");
    assert_eq!(upd_val["configSummary"]["authorizedChatIds"], json!([555111, 777222]));

    // 3b. Webhook/Discord URL masking must mask both host/IP and secret path
    let slack_resp = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/channels",
            &tok,
            Some(json!({
                "kind": "slack",
                "name": "IP Webhook",
                "config": { "webhookUrl": "https://93.184.216.34/webhooks/secret_token_9876" }
            })),
        ))
        .await
        .unwrap();
    assert_eq!(slack_resp.status(), StatusCode::CREATED);
    let slack_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(slack_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let preview = slack_val["configSummary"]["webhookUrlPreview"]
        .as_str()
        .unwrap();
    assert!(
        preview.starts_with("https://••••/"),
        "Expected host-masked preview, got {preview}"
    );
    assert!(
        !preview.contains("93.184.216.34"),
        "Host/IP leaked in preview: {preview}"
    );
    assert!(
        !preview.contains("secret_token"),
        "Secret path leaked in preview: {preview}"
    );

    // Cross-user isolation check
    let user2 = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/users",
            &tok,
            Some(json!({ "username": "user2", "displayName": "User 2", "role": "member", "password": "Password123!" })),
        ))
        .await
        .unwrap();
    assert_eq!(user2.status(), StatusCode::CREATED);
    let login2 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/login")
                .header("Content-Type", "application/json")
                .body(Body::from(json!({ "username": "user2", "password": "Password123!" }).to_string()))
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
    let tok2 = l2["accessToken"].as_str().unwrap();

    let idor_del = app
        .clone()
        .oneshot(auth_req("DELETE", &format!("/api/channels/{cid}"), tok2, None))
        .await
        .unwrap();
    assert_eq!(idor_del.status(), StatusCode::NOT_FOUND);
    let _ = uid;
}

#[tokio::test]
async fn telegram_fail_closed_11_commands_9_callbacks_and_webhooks_digest() {
    let _guard = ENV_LOCK.lock().await;

    let tg_calls: Arc<Mutex<Vec<RecordedCall>>> = Arc::new(Mutex::new(Vec::new()));
    let hook_calls: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));

    let tg_calls_c = tg_calls.clone();
    let tg_calls_doc = tg_calls.clone();
    let tg_calls_cb = tg_calls.clone();
    let hook_calls_c = hook_calls.clone();

    let mock_tg_app = Router::new()
        .route(
            "/bot{token}/sendMessage",
            post(move |AxumPath(_tok): AxumPath<String>, Json(body): Json<Value>| {
                let calls = tg_calls_c.clone();
                async move {
                    calls.lock().unwrap().push(RecordedCall {
                        kind: "sendMessage".to_string(),
                        text: body["text"].as_str().unwrap_or("").to_string(),
                        doc_bytes: Vec::new(),
                    });
                    Json(json!({ "ok": true, "result": { "message_id": 1 } }))
                }
            }),
        )
        .route(
            "/bot{token}/sendDocument",
            post(move |AxumPath(_tok): AxumPath<String>, mut mp: Multipart| {
                let calls = tg_calls_doc.clone();
                async move {
                    let mut doc_bytes = Vec::new();
                    let mut caption = String::new();
                    while let Ok(Some(field)) = mp.next_field().await {
                        if field.name() == Some("document") {
                            doc_bytes = field.bytes().await.unwrap_or_default().to_vec();
                        } else if field.name() == Some("caption") {
                            caption = field.text().await.unwrap_or_default();
                        }
                    }
                    calls.lock().unwrap().push(RecordedCall {
                        kind: "sendDocument".to_string(),
                        text: caption,
                        doc_bytes,
                    });
                    Json(json!({ "ok": true, "result": { "message_id": 2 } }))
                }
            }),
        )
        .route(
            "/bot{token}/answerCallbackQuery",
            post(move |AxumPath(_tok): AxumPath<String>, Json(body): Json<Value>| {
                let calls = tg_calls_cb.clone();
                async move {
                    calls.lock().unwrap().push(RecordedCall {
                        kind: "answerCallbackQuery".to_string(),
                        text: body["text"].as_str().unwrap_or("").to_string(),
                        doc_bytes: Vec::new(),
                    });
                    Json(json!({ "ok": true, "result": true }))
                }
            }),
        );

    let mock_ai_app = Router::new()
        .route(
            "/v1/chat/completions",
            post(|| async {
                Json(json!({
                    "choices": [{
                        "message": { "role": "assistant", "content": "Generated AI reply / summary for Türkçe belge." }
                    }]
                }))
            }),
        )
        .route(
            "/v1/embeddings",
            post(|| async {
                Json(json!({
                    "data": [{ "index": 0, "embedding": [0.5, 0.5, 0.5] }]
                }))
            }),
        )
        .route(
            "/hook",
            post(move |Json(body): Json<Value>| {
                let hc = hook_calls_c.clone();
                async move {
                    hc.lock().unwrap().push(body);
                    StatusCode::OK
                }
            }),
        );

    let tg_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tg_addr = tg_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(tg_listener, mock_tg_app).await;
    });

    let ai_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ai_addr = ai_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(ai_listener, mock_ai_app).await;
    });

    unsafe {
        std::env::set_var("AXIOM_TELEGRAM_API_URL", format!("http://{tg_addr}"));
        std::env::set_var("AXIOM_TEST_ALLOW_LOOPBACK_URLS", "1");
    }

    let dir = tempfile::tempdir().unwrap();
    let state = AppState::initialize(dir.path(), None).unwrap();
    let app = build_app_router(state.clone());
    let (tok, uid) = setup_admin(&app).await;

    // Configure AI provider + Webhook + Telegram channel
    let prov_resp = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/providers",
            &tok,
            Some(json!({
                "name": "MockAI",
                "providerKind": "custom",
                "baseUrl": format!("http://{ai_addr}/v1"),
                "chatModel": "mock-chat",
                "embeddingModel": "mock-emb",
                "isDefault": true
            })),
        ))
        .await
        .unwrap();
    assert_eq!(prov_resp.status(), StatusCode::CREATED);

    let hook_resp = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/channels",
            &tok,
            Some(json!({
                "kind": "webhook",
                "name": "Loopback Hook",
                "config": { "url": format!("http://{ai_addr}/hook"), "method": "POST" }
            })),
        ))
        .await
        .unwrap();
    assert_eq!(hook_resp.status(), StatusCode::CREATED);
    let hook_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(hook_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let url_preview = hook_val["configSummary"]["urlPreview"].as_str().unwrap();
    assert!(
        url_preview.starts_with("http://••••/"),
        "Webhook urlPreview must mask host/IP, got {url_preview}"
    );
    assert!(!url_preview.contains("127.0.0.1"));
    let hook_id = hook_val["id"].as_str().unwrap();

    let test_hook = app
        .clone()
        .oneshot(auth_req(
            "POST",
            &format!("/api/channels/{hook_id}/test"),
            &tok,
            Some(json!({})),
        ))
        .await
        .unwrap();
    assert_eq!(test_hook.status(), StatusCode::OK);
    assert_eq!(hook_calls.lock().unwrap().len(), 1);
    assert_eq!(hook_calls.lock().unwrap()[0]["source"], "axiom");

    // Seed account, email, action, and pinned Telegram chat message
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let uid_c = uid.clone();
    state
        .db
        .call(move |conn| {
            conn.execute(
                "INSERT INTO email_accounts (id, user_id, provider_type, email_address, display_name, credentials_enc, created_at, updated_at)
                 VALUES ('acc-tg', ?1, 'imap', 'tg@example.com', 'TG', 'enc', ?2, ?2)",
                params![uid_c, now],
            )?;
            conn.execute(
                "INSERT INTO email_threads (id, user_id, account_id, subject, snippet, message_count, unread_count, max_priority, latest_received_at, updated_at)
                 VALUES ('thr-tg', ?1, 'acc-tg', 'Acil Fatura', 'Fatura ekte', 1, 1, 'high', ?2, ?2)",
                params![uid_c, now],
            )?;
            conn.execute(
                "INSERT INTO emails (id, user_id, account_id, thread_id, provider_message_id, folder_name, from_address, from_name, to_json, subject, snippet, body_plain, classification, priority, ai_summary, analysis_status, received_at, created_at)
                 VALUES ('eml-tg', ?1, 'acc-tg', 'thr-tg', 'pm-tg', 'INBOX', 'vip@example.com', 'VIP', '[]', 'Acil Fatura', 'Fatura', 'Türkçe fatura metni', 'actionable', 'high', 'Özet', 'completed', ?2, ?2)",
                params![uid_c, now],
            )?;
            conn.execute(
                "INSERT INTO action_items (id, user_id, source_type, source_id, account_id, kind, title, priority, status, created_at, updated_at)
                 VALUES ('act-tg', ?1, 'email', 'eml-tg', 'acc-tg', 'inbound', 'Faturayı öde', 'high', 'todo', ?2, ?2)",
                params![uid_c, now],
            )?;
            conn.execute(
                "INSERT INTO chat_sessions (id, user_id, title, is_pinned, created_at, updated_at)
                 VALUES ('sess-tg', ?1, '[Telegram] #1001', 0, ?2, ?2)",
                params![uid_c, now],
            )?;
            conn.execute(
                "INSERT INTO chat_messages (id, session_id, user_id, role, content, status, is_pinned, created_at)
                 VALUES ('msg-pin', 'sess-tg', ?1, 'assistant', 'Pinned Turkish note: Şirket özeti', 'completed', 1, ?2)",
                params![uid_c, now],
            )?;
            Ok(())
        })
        .await
        .unwrap();

    let mk_msg = |chat_id: i64, text: &str| TgUpdate {
        update_id: 1,
        message: Some(TgMessage {
            message_id: 1,
            from: Some(TgUser {
                id: chat_id,
                username: Some("tester".into()),
                first_name: Some("Tester".into()),
            }),
            chat: TgChat {
                id: chat_id,
                kind: Some("private".into()),
            },
            text: Some(text.to_string()),
        }),
        callback_query: None,
    };

    let mk_cb = |chat_id: i64, data: &str| TgUpdate {
        update_id: 2,
        message: Some(TgMessage {
            message_id: 1,
            from: None,
            chat: TgChat {
                id: chat_id,
                kind: Some("private".into()),
            },
            text: None,
        }),
        callback_query: Some(TgCallbackQuery {
            id: "cb-1".into(),
            from: TgUser {
                id: chat_id,
                username: None,
                first_name: None,
            },
            message: Some(TgMessage {
                message_id: 1,
                from: None,
                chat: TgChat {
                    id: chat_id,
                    kind: Some("private".into()),
                },
                text: None,
            }),
            data: Some(data.to_string()),
        }),
    };

    // 1. FAIL-CLOSED: empty authorizedChatIds rejects both message & callback
    tg_calls.lock().unwrap().clear();
    state
        .telegram
        .process_update(&uid, "tok123", &[], mk_msg(9999, "/status"))
        .await
        .unwrap();
    state
        .telegram
        .process_update(&uid, "tok123", &[], mk_cb(9999, "done:act-tg"))
        .await
        .unwrap();
    {
        let calls = tg_calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert!(calls[0].text.contains("9999"));
        assert!(calls[0].text.contains("Unauthorized"));
        assert!(calls[1].text.contains("Unauthorized"));
    }

    // Non-allowlisted chatId rejected
    tg_calls.lock().unwrap().clear();
    state
        .telegram
        .process_update(&uid, "tok123", &[1001], mk_msg(2002, "/actions"))
        .await
        .unwrap();
    assert!(tg_calls.lock().unwrap()[0].text.contains("2002"));

    // 2a. /digest during active UTC Quiet Hours defers with concise sendMessage and no background_jobs row
    let now_utc_hour = Utc::now().hour() as u8;
    let next_utc_hour = (now_utc_hour + 1) % 24;
    state
        .settings
        .update_user_settings(
            &uid,
            json!({
                "timezoneOffsetMinutes": 0,
                "quietHoursStart": now_utc_hour,
                "quietHoursEnd": next_utc_hour
            }),
        )
        .await
        .unwrap();
    assert!(state.notifications.is_user_in_quiet_hours(&uid).await);
    tg_calls.lock().unwrap().clear();
    state
        .telegram
        .process_update(&uid, "tok123", &[1001], mk_msg(1001, "/digest"))
        .await
        .unwrap();
    {
        let calls = tg_calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].kind, "sendMessage");
        assert!(calls[0].text.contains("Quiet Hours Active"));
    }

    // Disable quiet hours for command suite
    state
        .settings
        .update_user_settings(&uid, json!({ "quietHoursStart": 0, "quietHoursEnd": 0 }))
        .await
        .unwrap();
    assert!(!state.notifications.is_user_in_quiet_hours(&uid).await);

    // 2b. Numeric-prefix isolation: chat_id 100 must NOT match [Telegram] #1001
    tg_calls.lock().unwrap().clear();
    state
        .telegram
        .process_update(&uid, "tok123", &[100], mk_msg(100, "/pinned"))
        .await
        .unwrap();
    {
        let calls = tg_calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert!(
            calls[0].text.contains("No pinned messages"),
            "Chat 100 must not see chat 1001's pinned messages: {}",
            calls[0].text
        );
    }

    // 2c. Allowlisted chatId 1001 runs all 12 commands (including /plan)
    for cmd in [
        "/start",
        "/help",
        "/status",
        "/plan",
        "/digest",
        "/actions",
        "/ask Fatura özeti nedir?",
        "/search Fatura",
        "/pinned",
        "/export pdf",
        r#"/generate "Türkçe Rapor" pdf"#,
        "/newchat",
    ] {
        tg_calls.lock().unwrap().clear();
        state
            .telegram
            .process_update(&uid, "tok123", &[1001], mk_msg(1001, cmd))
            .await
            .unwrap();
        let calls = tg_calls.lock().unwrap();
        assert!(!calls.is_empty(), "Command {cmd} produced no response");
        if cmd == "/pinned" {
            assert!(
                calls[0].text.contains("Pinned Turkish note"),
                "/pinned failed to match [Telegram] # prefix: {}",
                calls[0].text
            );
        }
        if cmd == "/digest" || cmd.starts_with("/export") || cmd.starts_with("/generate") {
            assert_eq!(calls[0].kind, "sendDocument", "{cmd} must send PDF document");
            assert!(calls[0].doc_bytes.starts_with(b"%PDF-"), "{cmd} must attach valid PDF");
        }
    }

    // Verify /digest recorded atomic UTC background_jobs dedup row & second /digest returns dedup notice
    let today_key = Utc::now().format("%Y-%m-%d").to_string();
    let expected_job_id = format!("digest:{uid}:daily:{today_key}");
    let job_status: String = state
        .db
        .call({
            let jid = expected_job_id.clone();
            move |conn| {
                conn.query_row(
                    "SELECT status FROM background_jobs WHERE id = ?1",
                    params![jid],
                    |r| r.get(0),
                )
                .map_err(Into::into)
            }
        })
        .await
        .unwrap();
    assert_eq!(job_status, "completed");

    tg_calls.lock().unwrap().clear();
    state
        .telegram
        .process_update(&uid, "tok123", &[1001], mk_msg(1001, "/digest"))
        .await
        .unwrap();
    {
        let calls = tg_calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].kind, "sendMessage");
        assert!(calls[0].text.contains("already been sent today"));
    }

    // 3. Allowlisted chatId 1001 runs all 9 callbacks
    for cb in [
        "sys_stats",
        "read:eml-tg",
        "archive:eml-tg",
        "draft:eml-tg",
        "reply:eml-tg",
        "ask:eml-tg",
        "snooze:act-tg",
        "done:act-tg",
        "delete:eml-tg",
    ] {
        tg_calls.lock().unwrap().clear();
        state
            .telegram
            .process_update(&uid, "tok123", &[1001], mk_cb(1001, cb))
            .await
            .unwrap();
        assert!(!tg_calls.lock().unwrap().is_empty(), "Callback {cb} produced no response");
    }

    // Verify done:act-tg updated status in DB
    let act_status: String = state
        .db
        .call(|conn| {
            conn.query_row(
                "SELECT status FROM action_items WHERE id = 'act-tg'",
                [],
                |r| r.get(0),
            )
            .map_err(Into::into)
        })
        .await
        .unwrap();
    assert_eq!(act_status, "done");

    // 4. Digest deduplication + Quiet Hours
    let ch_tg = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/channels",
            &tok,
            Some(json!({
                "kind": "telegram",
                "name": "Digest Bot",
                "config": { "botToken": "tok123", "authorizedChatIds": [1001] }
            })),
        ))
        .await
        .unwrap();
    assert_eq!(ch_tg.status(), StatusCode::CREATED);

    state
        .settings
        .update_user_settings(&uid, json!({ "quietHoursStart": 23, "quietHoursEnd": 7 }))
        .await
        .unwrap();

    let tomorrow = (Utc::now() + ChronoDuration::days(1)).date_naive();
    let quiet_dt = Utc.from_utc_datetime(&tomorrow.and_hms_opt(23, 15, 0).unwrap());
    assert!(!state.digest.send_digest_for_user(&uid, DigestKind::Daily, quiet_dt).await.unwrap());

    let active_dt = Utc.from_utc_datetime(&tomorrow.and_hms_opt(10, 0, 0).unwrap());
    assert!(state.digest.send_digest_for_user(&uid, DigestKind::Daily, active_dt).await.unwrap());
    // Same day dedup: second send returns false!
    assert!(!state.digest.send_digest_for_user(&uid, DigestKind::Daily, active_dt).await.unwrap());

    // 5. Urgent email notification dispatch respects Quiet Hours + spam suppression
    let recent_ts = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    state
        .settings
        .update_user_settings(&uid, json!({ "quietHoursStart": 0, "quietHoursEnd": 0 }))
        .await
        .unwrap();
    let sent_vip = state
        .notifications
        .notify_new_email(
            &uid,
            &EmailNotifyContext {
                email_id: "eml-vip".to_string(),
                from_address: "ceo@example.com".to_string(),
                from_name: "CEO".to_string(),
                subject: "Urgent Contract".to_string(),
                received_at: recent_ts.clone(),
                has_attachments: true,
                classification: "actionable".to_string(),
                priority: "high".to_string(),
                summary: "Please sign today.".to_string(),
                action_titles: vec!["Sign".to_string()],
                contact_policy: Some("vip".to_string()),
            },
        )
        .await
        .unwrap();
    assert!(sent_vip >= 1);

    let suppressed_spam = state
        .notifications
        .notify_new_email(
            &uid,
            &EmailNotifyContext {
                email_id: "eml-spam".to_string(),
                from_address: "spam@example.com".to_string(),
                from_name: "Spam".to_string(),
                subject: "Win prize".to_string(),
                received_at: recent_ts,
                has_attachments: false,
                classification: "spam".to_string(),
                priority: "high".to_string(),
                summary: "Spam".to_string(),
                action_titles: vec![],
                contact_policy: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(suppressed_spam, 0);

    std::env::remove_var("AXIOM_TELEGRAM_API_URL");
    std::env::remove_var("AXIOM_TEST_ALLOW_LOOPBACK_URLS");
}

#[tokio::test]
async fn t5_srv_03_digest_delivery_failure_does_not_strand_running_job() {
    let _env_guard = ENV_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let state = AppState::initialize(dir.path(), None).unwrap();
    let app = build_app_router(state.clone());
    let (tok, uid) = setup_admin(&app).await;

    // Seed an enabled Telegram channel pointing to a closed/dead port so delivery fails
    let dead_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_port = dead_listener.local_addr().unwrap().port();
    drop(dead_listener);

    unsafe {
        std::env::set_var("AXIOM_TELEGRAM_API_URL", format!("http://127.0.0.1:{dead_port}"));
        std::env::set_var("AXIOM_TEST_ALLOW_LOOPBACK_URLS", "1");
    }

    let ch_resp = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/channels",
            &tok,
            Some(json!({
                "kind": "telegram",
                "name": "FailingTG",
                "config": { "botToken": "123:FAIL", "authorizedChatIds": [9001] }
            })),
        ))
        .await
        .unwrap();
    assert_eq!(ch_resp.status(), StatusCode::CREATED);

    let now_dt = Utc.with_ymd_and_hms(2026, 12, 10, 12, 0, 0).unwrap();
    let res = state
        .digest
        .send_digest_for_user_detailed(&uid, DigestKind::Daily, now_dt)
        .await;
    assert!(res.is_err(), "digest delivery failure must return Err");

    let job_id = format!("digest:{uid}:daily:2026-12-10");
    let status: String = state
        .db
        .call({
            let jid = job_id.clone();
            move |conn| {
                conn.query_row(
                    "SELECT status FROM background_jobs WHERE id = ?1",
                    params![jid],
                    |r| r.get(0),
                )
                .map_err(Into::into)
            }
        })
        .await
        .unwrap();
    assert_eq!(
        status, "failed",
        "failed digest delivery must mark background_jobs as 'failed', never strand 'running'"
    );

    // Recover Telegram server and confirm retry succeeds!
    let ok_app = Router::new().route(
        "/bot{token}/sendDocument",
        post(|| async { Json(json!({ "ok": true })) }),
    );
    let ok_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ok_addr = ok_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(ok_listener, ok_app).await;
    });
    unsafe {
        std::env::set_var("AXIOM_TELEGRAM_API_URL", format!("http://{ok_addr}"));
    }

    let retry = state
        .digest
        .send_digest_for_user(&uid, DigestKind::Daily, now_dt)
        .await
        .unwrap();
    assert!(retry, "retry after failed digest delivery must succeed");

    let status_after: String = state
        .db
        .call(move |conn| {
            conn.query_row(
                "SELECT status FROM background_jobs WHERE id = ?1",
                params![job_id],
                |r| r.get(0),
            )
            .map_err(Into::into)
        })
        .await
        .unwrap();
    assert_eq!(status_after, "completed");

    std::env::remove_var("AXIOM_TELEGRAM_API_URL");
    std::env::remove_var("AXIOM_TEST_ALLOW_LOOPBACK_URLS");
}

#[tokio::test]
async fn t5_srv_09_channel_test_transport_error_never_leaks_bot_token_or_webhook_url() {
    let _env_guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();

    // Bind and immediately drop listeners to obtain guaranteed-closed loopback ports.
    let closed_tg_port = {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        l.local_addr().unwrap().port()
    };
    let closed_wh_port = {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        l.local_addr().unwrap().port()
    };

    std::env::set_var(
        "AXIOM_TELEGRAM_API_URL",
        format!("http://127.0.0.1:{closed_tg_port}"),
    );
    std::env::set_var("AXIOM_TEST_ALLOW_LOOPBACK_URLS", "1");

    let state = AppState::initialize(tmp.path(), None).unwrap();
    let app = build_app_router(state.clone());
    let (tok, _uid) = setup_admin(&app).await;

    let tg_secret = "987654321:AA_SUPER_SECRET_BOT_TOKEN_XYZ";
    let wh_secret_path = "SECRET_DISCORD_WEBHOOK_TOKEN_ABC";
    let wh_secret_url =
        format!("http://127.0.0.1:{closed_wh_port}/api/webhooks/111222333/{wh_secret_path}");

    // 1. Create Telegram channel and trigger transport failure via /test
    let tg_create = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/channels",
            &tok,
            Some(json!({
                "kind": "telegram",
                "name": "TG Leak Check",
                "config": {
                    "botToken": tg_secret,
                    "authorizedChatIds": [123456]
                }
            })),
        ))
        .await
        .unwrap();
    assert_eq!(tg_create.status(), StatusCode::CREATED);
    let tg_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(tg_create.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let tg_id = tg_val["id"].as_str().unwrap().to_string();

    let tg_test = app
        .clone()
        .oneshot(auth_req(
            "POST",
            &format!("/api/channels/{tg_id}/test"),
            &tok,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(tg_test.status(), StatusCode::OK);
    let tg_test_body = String::from_utf8(
        axum::body::to_bytes(tg_test.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();

    // 2. Create Discord webhook channel and trigger transport failure via /test
    let wh_create = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/channels",
            &tok,
            Some(json!({
                "kind": "discord",
                "name": "Discord Leak Check",
                "config": { "webhookUrl": wh_secret_url }
            })),
        ))
        .await
        .unwrap();
    assert_eq!(wh_create.status(), StatusCode::CREATED);
    let wh_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(wh_create.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let wh_id = wh_val["id"].as_str().unwrap().to_string();

    let wh_test = app
        .clone()
        .oneshot(auth_req(
            "POST",
            &format!("/api/channels/{wh_id}/test"),
            &tok,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(wh_test.status(), StatusCode::OK);
    let wh_test_body = String::from_utf8(
        axum::body::to_bytes(wh_test.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();

    // 3. Inspect GET /api/channels and GET /api/audit/logs
    let list_resp = app
        .clone()
        .oneshot(auth_req("GET", "/api/channels", &tok, None))
        .await
        .unwrap();
    assert_eq!(list_resp.status(), StatusCode::OK);
    let list_body = String::from_utf8(
        axum::body::to_bytes(list_resp.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();

    let audit_resp = app
        .clone()
        .oneshot(auth_req(
            "GET",
            "/api/audit/logs?action=CHANNEL_TESTED",
            &tok,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(audit_resp.status(), StatusCode::OK);
    let audit_body = String::from_utf8(
        axum::body::to_bytes(audit_resp.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();

    std::env::remove_var("AXIOM_TELEGRAM_API_URL");
    std::env::remove_var("AXIOM_TEST_ALLOW_LOOPBACK_URLS");

    for (label, body) in [
        ("POST /channels/{tg}/test", &tg_test_body),
        ("POST /channels/{wh}/test", &wh_test_body),
        ("GET /channels", &list_body),
        ("GET /audit/logs", &audit_body),
    ] {
        assert!(
            !body.contains(tg_secret),
            "Telegram botToken leaked in {label}: {body}"
        );
        assert!(
            !body.contains(wh_secret_path),
            "Webhook secret path leaked in {label}: {body}"
        );
    }
}

#[tokio::test]
async fn t5_srv_15_telegram_callbacks_reject_trashed_tombstone_emails() {
    let _env_guard = ENV_LOCK.lock().await;
    let tg_calls: Arc<Mutex<Vec<RecordedCall>>> = Arc::new(Mutex::new(Vec::new()));
    let tg_calls_msg = tg_calls.clone();
    let tg_calls_cb = tg_calls.clone();

    let mock_tg_app = Router::new()
        .route(
            "/bot{token}/sendMessage",
            post(move |AxumPath(_tok): AxumPath<String>, Json(body): Json<Value>| {
                let calls = tg_calls_msg.clone();
                async move {
                    calls.lock().unwrap().push(RecordedCall {
                        kind: "sendMessage".to_string(),
                        text: body["text"].as_str().unwrap_or("").to_string(),
                        doc_bytes: Vec::new(),
                    });
                    Json(json!({ "ok": true, "result": { "message_id": 1 } }))
                }
            }),
        )
        .route(
            "/bot{token}/answerCallbackQuery",
            post(move |AxumPath(_tok): AxumPath<String>, Json(body): Json<Value>| {
                let calls = tg_calls_cb.clone();
                async move {
                    calls.lock().unwrap().push(RecordedCall {
                        kind: "answerCallbackQuery".to_string(),
                        text: body["text"].as_str().unwrap_or("").to_string(),
                        doc_bytes: Vec::new(),
                    });
                    Json(json!({ "ok": true, "result": true }))
                }
            }),
        );

    let tg_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tg_addr = tg_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(tg_listener, mock_tg_app).await;
    });
    unsafe {
        std::env::set_var("AXIOM_TELEGRAM_API_URL", format!("http://{tg_addr}"));
        std::env::set_var("AXIOM_TEST_ALLOW_LOOPBACK_URLS", "1");
    }

    let dir = tempfile::tempdir().unwrap();
    let state = AppState::initialize(dir.path(), None).unwrap();
    let app = build_app_router(state.clone());
    let (_tok, uid) = setup_admin(&app).await;

    let now = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let uid_c = uid.clone();
    state
        .db
        .call(move |conn| {
            conn.execute(
                "INSERT INTO email_accounts (id, user_id, provider_type, email_address, display_name, credentials_enc, created_at, updated_at)
                 VALUES ('acc-tg-tomb', ?1, 'imap', 'tg@example.com', 'TG', 'enc', ?2, ?2)",
                params![uid_c, now],
            )?;
            conn.execute(
                "INSERT INTO email_threads (id, user_id, account_id, subject, snippet, message_count, unread_count, max_priority, latest_received_at, updated_at)
                 VALUES ('thr-tg-tomb', ?1, 'acc-tg-tomb', 'Trashed Subj', 'Trashed Snip', 0, 0, 'low', ?2, ?2)",
                params![uid_c, now],
            )?;
            conn.execute(
                "INSERT INTO emails (id, user_id, account_id, thread_id, provider_message_id, folder_name, from_address, from_name, to_json, subject, snippet, body_plain, is_read, is_archived, is_trashed, received_at, created_at)
                 VALUES ('eml-tg-trashed', ?1, 'acc-tg-tomb', 'thr-tg-tomb', 'pm-tg-tomb', 'INBOX', 'eve@example.com', 'Eve', '[]', 'SECRET_TG_TRASHED_SUBJ', 'SECRET_TG_TRASHED_SNIP', 'SECRET_TG_TRASHED_BODY', 0, 0, 1, ?2, ?2)",
                params![uid_c, now],
            )?;
            Ok(())
        })
        .await
        .unwrap();

    let mk_cb = |data: &str| TgUpdate {
        update_id: 1,
        message: Some(TgMessage {
            message_id: 1,
            from: None,
            chat: TgChat {
                id: 1001,
                kind: Some("private".into()),
            },
            text: None,
        }),
        callback_query: Some(TgCallbackQuery {
            id: "cb-tomb".into(),
            from: TgUser {
                id: 1001,
                username: None,
                first_name: None,
            },
            message: Some(TgMessage {
                message_id: 1,
                from: None,
                chat: TgChat {
                    id: 1001,
                    kind: Some("private".into()),
                },
                text: None,
            }),
            data: Some(data.to_string()),
        }),
    };

    for cb in [
        "read:eml-tg-trashed",
        "archive:eml-tg-trashed",
        "draft:eml-tg-trashed",
        "reply:eml-tg-trashed",
        "ask:eml-tg-trashed",
        "delete:eml-tg-trashed",
    ] {
        tg_calls.lock().unwrap().clear();
        state
            .telegram
            .process_update(&uid, "tok123", &[1001], mk_cb(cb))
            .await
            .unwrap();
        let calls = tg_calls.lock().unwrap();
        assert_eq!(calls.len(), 1, "Callback {cb} must only answer with not found: {calls:?}",);
        assert_eq!(calls[0].kind, "answerCallbackQuery");
        assert_eq!(calls[0].text, "Email not found", "Callback {cb} must reject trashed email");
    }

    // Verify trashed tombstone row was neither mutated nor deleted
    let (is_read, is_archived, is_trashed): (i64, i64, i64) = state
        .db
        .call(|conn| {
            conn.query_row(
                "SELECT is_read, is_archived, is_trashed FROM emails WHERE id = 'eml-tg-trashed'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .map_err(Into::into)
        })
        .await
        .unwrap();
    assert_eq!((is_read, is_archived, is_trashed), (0, 0, 1));

    unsafe {
        std::env::remove_var("AXIOM_TELEGRAM_API_URL");
        std::env::remove_var("AXIOM_TEST_ALLOW_LOOPBACK_URLS");
    }
}

#[tokio::test]
async fn personal_assistant_my_day_manual_tasks_snooze_wakeup_and_notify_dedup() {
    let _env_guard = ENV_LOCK.lock().await;
    let hook_calls: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let hook_calls_c = hook_calls.clone();

    let mock_server = Router::new()
        .route(
            "/v1/chat/completions",
            post(|| async {
                Json(json!({
                    "choices": [{
                        "message": {
                            "role": "assistant",
                            "content": r#"{"executiveSummary":"Focus on Q4 budget approval and vendor renewal.","topFocus":[{"timeLabel":"09:00 - 10:30","title":"Approve Q4 budget","rationale":"High-priority deadline today.","priority":"high"}]}"#
                        }
                    }]
                }))
            }),
        )
        .route(
            "/hook",
            post(move |Json(body): Json<Value>| {
                let hc = hook_calls_c.clone();
                async move {
                    hc.lock().unwrap().push(body);
                    StatusCode::OK
                }
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, mock_server).await;
    });

    unsafe {
        std::env::set_var("AXIOM_TEST_ALLOW_LOOPBACK_URLS", "1");
    }

    let dir = tempfile::tempdir().unwrap();
    let state = AppState::initialize(dir.path(), None).unwrap();
    let app = build_app_router(state.clone());
    let (tok, uid) = setup_admin(&app).await;

    state
        .settings
        .update_user_settings(
            &uid,
            json!({
                "quietHoursStart": 0,
                "quietHoursEnd": 0,
                "muteMarketingNotifications": true
            }),
        )
        .await
        .unwrap();

    // Configure AI provider & webhook channel
    let prov = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/providers",
            &tok,
            Some(json!({
                "name": "PlannerAI",
                "providerKind": "custom",
                "baseUrl": format!("http://{addr}/v1"),
                "chatModel": "planner-v1",
                "isDefault": true
            })),
        ))
        .await
        .unwrap();
    assert_eq!(prov.status(), StatusCode::CREATED);

    let ch = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/channels",
            &tok,
            Some(json!({
                "kind": "webhook",
                "name": "PA Hook",
                "config": { "url": format!("http://{addr}/hook"), "method": "POST" }
            })),
        ))
        .await
        .unwrap();
    assert_eq!(ch.status(), StatusCode::CREATED);

    // 1. Create manual personal task via POST /api/actions
    let create_act = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/actions",
            &tok,
            Some(json!({
                "title": "Approve Q4 budget",
                "details": "Review spreadsheet before board call",
                "priority": "high"
            })),
        ))
        .await
        .unwrap();
    assert_eq!(create_act.status(), StatusCode::CREATED);
    let created_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(create_act.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(created_val["sourceType"], "manual");
    let act_id = created_val["id"].as_str().unwrap().to_string();

    // 2. Snooze task into the past and verify GET /api/my-day wakes it back to 'todo'
    let past_iso = (Utc::now() - ChronoDuration::minutes(10))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let act_id_c = act_id.clone();
    let uid_c = uid.clone();
    state
        .db
        .call(move |conn| {
            conn.execute(
                "UPDATE action_items SET status = 'snoozed', snooze_until = ?1 WHERE id = ?2",
                params![past_iso, act_id_c],
            )?;
            conn.execute(
                "INSERT INTO email_accounts (id, user_id, provider_type, email_address, display_name, credentials_enc, created_at, updated_at)
                 VALUES ('acc-pa', ?1, 'imap', 'pa@example.com', 'PA', 'enc', ?2, ?2)",
                params![uid_c, past_iso],
            )?;
            conn.execute(
                "INSERT INTO email_threads (id, user_id, account_id, subject, snippet, message_count, unread_count, max_priority, latest_received_at, updated_at)
                 VALUES ('thr-pa', ?1, 'acc-pa', 'Team Update', 'Note', 2, 2, 'medium', ?2, ?2)",
                params![uid_c, past_iso],
            )?;
            conn.execute(
                "INSERT INTO emails (id, user_id, account_id, thread_id, provider_message_id, folder_name, from_address, from_name, to_json, subject, snippet, body_plain, classification, priority, analysis_status, received_at, created_at)
                 VALUES ('eml-med', ?1, 'acc-pa', 'thr-pa', 'pm-med', 'INBOX', 'colleague@example.com', 'Colleague', '[]', 'Team Update', 'Note', 'FYI update', 'informational', 'medium', 'completed', ?2, ?2),
                        ('eml-mkt', ?1, 'acc-pa', 'thr-pa', 'pm-mkt', 'INBOX', 'promo@shop.example', 'Shop', '[]', '50% Sale', 'Sale', 'Promo', 'marketing', 'low', 'completed', ?2, ?2)",
                params![uid_c, past_iso],
            )?;
            Ok(())
        })
        .await
        .unwrap();

    let my_day_resp = app
        .clone()
        .oneshot(auth_req("GET", "/api/my-day", &tok, None))
        .await
        .unwrap();
    assert_eq!(my_day_resp.status(), StatusCode::OK);
    let my_day_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(my_day_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(my_day_val["unreadCount"], 2);
    assert_eq!(my_day_val["focusTodayActions"][0]["id"], act_id);
    assert_eq!(my_day_val["focusTodayActions"][0]["status"], "todo");

    // 3. POST /api/my-day/plan generates AI daily schedule and persists it
    let plan_resp = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/my-day/plan",
            &tok,
            Some(json!({ "forceRegenerate": true, "sendNotification": false })),
        ))
        .await
        .unwrap();
    assert_eq!(plan_resp.status(), StatusCode::OK);
    let plan_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(plan_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(plan_val["executiveSummary"]
        .as_str()
        .unwrap()
        .contains("Q4 budget"));
    assert_eq!(plan_val["topFocus"].as_array().unwrap().len(), 1);

    // 4. Medium informational email notifies once and deduplicates via notified_at; marketing email is muted
    hook_calls.lock().unwrap().clear();
    let ctx_med = EmailNotifyContext {
        email_id: "eml-med".to_string(),
        from_address: "colleague@example.com".to_string(),
        from_name: "Colleague".to_string(),
        subject: "Team Update".to_string(),
        received_at: Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        has_attachments: false,
        classification: "informational".to_string(),
        priority: "medium".to_string(),
        summary: "Weekly sync notes.".to_string(),
        action_titles: vec![],
        contact_policy: None,
    };
    let sent_first = state
        .notifications
        .notify_new_email(&uid, &ctx_med)
        .await
        .unwrap();
    assert_eq!(sent_first, 1, "Medium informational email must send notification");
    let sent_second = state
        .notifications
        .notify_new_email(&uid, &ctx_med)
        .await
        .unwrap();
    assert_eq!(
        sent_second, 0,
        "Second notify_new_email for same email_id must be deduplicated via notified_at"
    );

    let sent_mkt = state
        .notifications
        .notify_new_email(
            &uid,
            &EmailNotifyContext {
                email_id: "eml-mkt".to_string(),
                from_address: "promo@shop.example".to_string(),
                from_name: "Shop".to_string(),
                subject: "50% Sale".to_string(),
                received_at: Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                has_attachments: false,
                classification: "marketing".to_string(),
                priority: "low".to_string(),
                summary: "Sale".to_string(),
                action_titles: vec![],
                contact_policy: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        sent_mkt, 0,
        "Marketing email must be muted when muteMarketingNotifications is true"
    );

    unsafe {
        std::env::remove_var("AXIOM_TEST_ALLOW_LOOPBACK_URLS");
    }
}

#[tokio::test]
async fn evening_telegram_wrapup_skips_empty_or_quiet_hours_and_rolls_tasks_to_tomorrow() {
    let _guard = ENV_LOCK.lock().await;

    let tg_events: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
    let tg_ev_msg = tg_events.clone();
    let tg_ev_cb = tg_events.clone();

    let mock_tg = Router::new()
        .route(
            "/bot{token}/sendMessage",
            post(
                move |AxumPath(_tok): AxumPath<String>, Json(body): Json<Value>| {
                    let ev = tg_ev_msg.clone();
                    async move {
                        ev.lock().unwrap().push(("sendMessage".to_string(), body));
                        Json(json!({ "ok": true }))
                    }
                },
            ),
        )
        .route(
            "/bot{token}/answerCallbackQuery",
            post(
                move |AxumPath(_tok): AxumPath<String>, Json(body): Json<Value>| {
                    let ev = tg_ev_cb.clone();
                    async move {
                        ev.lock()
                            .unwrap()
                            .push(("answerCallbackQuery".to_string(), body));
                        Json(json!({ "ok": true }))
                    }
                },
            ),
        );

    let tg_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tg_addr = tg_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(tg_listener, mock_tg).await;
    });

    unsafe {
        std::env::set_var("AXIOM_TELEGRAM_API_URL", format!("http://{tg_addr}"));
        std::env::set_var("AXIOM_TEST_ALLOW_LOOPBACK_URLS", "1");
    }

    let dir = tempfile::tempdir().unwrap();
    let state = AppState::initialize(dir.path(), None).unwrap();
    let app = build_app_router(state.clone());
    let (tok, uid) = setup_admin(&app).await;

    let ch_resp = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/channels",
            &tok,
            Some(json!({
                "kind": "telegram",
                "name": "WrapUp TG",
                "config": { "botToken": "wrap123", "authorizedChatIds": [1001] }
            })),
        ))
        .await
        .unwrap();
    assert_eq!(ch_resp.status(), StatusCode::CREATED);

    state
        .settings
        .update_user_settings(
            &uid,
            json!({
                "timezoneOffsetMinutes": -300,
                "enableEveningWrapup": true,
                "eveningWrapupHour": 18,
                "quietHoursStart": 23,
                "quietHoursEnd": 7
            }),
        )
        .await
        .unwrap();

    // Seed an undated passive follow_up ("Waiting On Others") — must NOT trigger evening wrap-up
    let init_ts = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let uid_fu = uid.clone();
    state
        .db
        .call(move |conn| {
            conn.execute(
                "INSERT INTO action_items (id, user_id, source_type, source_id, kind, title, priority, status, deadline_at, created_at, updated_at)
                 VALUES ('act-followup', ?1, 'manual', 'act-followup', 'follow_up', 'Waiting on vendor quote', 'medium', 'todo', NULL, ?2, ?2)",
                params![uid_fu, init_ts],
            )?;
            Ok(())
        })
        .await
        .unwrap();

    let today_naive = state
        .digest
        .user_local_clock(&uid, Utc::now())
        .await
        .date_naive();
    let today_str = today_naive.format("%Y-%m-%d").to_string();
    let tomorrow_str = (today_naive + ChronoDuration::days(1))
        .format("%Y-%m-%d")
        .to_string();
    let dt_17_00 = Utc.from_utc_datetime(&today_naive.and_hms_opt(17, 0, 0).unwrap());
    let dt_18_30 = Utc.from_utc_datetime(&today_naive.and_hms_opt(18, 30, 0).unwrap());
    let dt_18_45 = Utc.from_utc_datetime(&today_naive.and_hms_opt(18, 45, 0).unwrap());

    // Case A: 0 open tasks at 18:30 -> skipped without creating background_jobs dedup row
    assert!(
        !state
            .digest
            .send_evening_wrapup_for_user(&uid, dt_18_30)
            .await
            .unwrap()
    );
    assert!(tg_events.lock().unwrap().is_empty());
    let wrap_job_id = format!("wrapup:{uid}:{today_str}");
    let job_cnt_a: i64 = state
        .db
        .call({
            let jid = wrap_job_id.clone();
            move |conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM background_jobs WHERE id = ?1",
                    params![jid],
                    |r| r.get(0),
                )
                .map_err(Into::into)
            }
        })
        .await
        .unwrap();
    assert_eq!(job_cnt_a, 0);

    // Seed 2 open tasks (one due today, one undated)
    let now_ts = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let now_ts_seed = now_ts.clone();
    let uid_seed = uid.clone();
    let td_seed = today_str.clone();
    state
        .db
        .call(move |conn| {
            conn.execute(
                "INSERT INTO action_items (id, user_id, source_type, source_id, kind, title, priority, status, deadline_at, created_at, updated_at)
                 VALUES ('act-w1', ?1, 'manual', 'act-w1', 'commitment', 'Finalize Q4 deck', 'high', 'todo', ?2, ?3, ?3)",
                params![uid_seed, td_seed, now_ts_seed],
            )?;
            conn.execute(
                "INSERT INTO sla_reminders (id, user_id, action_item_id, remind_at, escalated, fired_at, created_at)
                 VALUES ('rem-w1', ?1, 'act-w1', ?2, 0, NULL, ?2)",
                params![uid_seed, now_ts_seed],
            )?;
            conn.execute(
                "INSERT INTO action_items (id, user_id, source_type, source_id, kind, title, priority, status, deadline_at, created_at, updated_at)
                 VALUES ('act-w2', ?1, 'manual', 'act-w2', 'inbound', 'Send contract redlines', 'medium', 'todo', NULL, ?2, ?2)",
                params![uid_seed, now_ts_seed],
            )?;
            Ok(())
        })
        .await
        .unwrap();

    // Before eveningWrapupHour (17:00 < 18:00) -> skipped
    assert!(
        !state
            .digest
            .send_evening_wrapup_for_user(&uid, dt_17_00)
            .await
            .unwrap()
    );

    // Case B: Quiet Hours 18..22 active at 18:30 -> deferred without dedup job
    state
        .settings
        .update_user_settings(&uid, json!({ "quietHoursStart": 18, "quietHoursEnd": 22 }))
        .await
        .unwrap();
    assert!(
        !state
            .digest
            .send_evening_wrapup_for_user(&uid, dt_18_30)
            .await
            .unwrap()
    );
    assert!(tg_events.lock().unwrap().is_empty());

    // Case C: Restore Quiet Hours 23..7 -> sends Evening Wrap-Up with 1-tap inline buttons, deduplicates second call
    state
        .settings
        .update_user_settings(&uid, json!({ "quietHoursStart": 23, "quietHoursEnd": 7 }))
        .await
        .unwrap();
    assert!(
        state
            .digest
            .send_evening_wrapup_for_user(&uid, dt_18_30)
            .await
            .unwrap()
    );
    {
        let evs = tg_events.lock().unwrap();
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].0, "sendMessage");
        let text = evs[0].1["text"].as_str().unwrap_or("");
        assert!(text.contains("Evening Wrap-Up"), "text={text}");
        assert!(text.contains("Finalize Q4 deck"));
        let markup_str = evs[0].1["reply_markup"].to_string();
        assert!(markup_str.contains("done:act-w1"), "markup={markup_str}");
        assert!(
            markup_str.contains("roll_tomorrow:act-w1"),
            "markup={markup_str}"
        );
        assert!(
            markup_str.contains(&format!("roll_all_tomorrow:{today_str}")),
            "markup={markup_str}"
        );
    }

    // Second call on same day -> deduplicated
    assert!(
        !state
            .digest
            .send_evening_wrapup_for_user(&uid, dt_18_45)
            .await
            .unwrap()
    );

    // Case D: Telegram 1-tap roll_tomorrow & roll_all_tomorrow callbacks roll tasks to tomorrow's local date
    let mk_cb = |chat_id: i64, data: &str| TgUpdate {
        update_id: 10,
        message: None,
        callback_query: Some(TgCallbackQuery {
            id: "cb-wrap".into(),
            from: TgUser {
                id: chat_id,
                username: None,
                first_name: None,
            },
            message: Some(TgMessage {
                message_id: 99,
                from: None,
                chat: TgChat {
                    id: chat_id,
                    kind: Some("private".into()),
                },
                text: None,
            }),
            data: Some(data.to_string()),
        }),
    };

    state
        .telegram
        .process_update(&uid, "wrap123", &[1001], mk_cb(1001, "roll_tomorrow:act-w1"))
        .await
        .unwrap();

    let (dl1, st1): (Option<String>, String) = state
        .db
        .call(|conn| {
            conn.query_row(
                "SELECT deadline_at, status FROM action_items WHERE id = 'act-w1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(Into::into)
        })
        .await
        .unwrap();
    assert_eq!(dl1.as_deref(), Some(tomorrow_str.as_str()));
    assert_eq!(st1, "todo");

    state
        .telegram
        .process_update(
            &uid,
            "wrap123",
            &[1001],
            mk_cb(1001, &format!("roll_all_tomorrow:{today_str}")),
        )
        .await
        .unwrap();

    let (dl2, st2): (Option<String>, String) = state
        .db
        .call(|conn| {
            conn.query_row(
                "SELECT deadline_at, status FROM action_items WHERE id = 'act-w2'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(Into::into)
        })
        .await
        .unwrap();
    assert_eq!(dl2.as_deref(), Some(tomorrow_str.as_str()));
    assert_eq!(st2, "todo");

    // Undated passive follow_up must remain untouched (deadline_at IS NULL)
    let fu_dl: Option<String> = state
        .db
        .call(|conn| {
            conn.query_row(
                "SELECT deadline_at FROM action_items WHERE id = 'act-followup'",
                [],
                |r| r.get(0),
            )
            .map_err(Into::into)
        })
        .await
        .unwrap();
    assert!(
        fu_dl.is_none(),
        "Passive undated follow_up must not be given a due-tomorrow deadline: {fu_dl:?}"
    );

    // SLA reminder on act-w1 must be shifted forward past now_ts
    let rem_at: String = state
        .db
        .call(|conn| {
            conn.query_row(
                "SELECT remind_at FROM sla_reminders WHERE id = 'rem-w1'",
                [],
                |r| r.get(0),
            )
            .map_err(Into::into)
        })
        .await
        .unwrap();
    assert!(
        rem_at > now_ts,
        "SLA remind_at must be shifted to tomorrow when task is rolled: rem_at={rem_at}, now_ts={now_ts}"
    );

    // Rolled tasks with YYYY-MM-DD tomorrow deadline in UTC-5 must appear in focusTodayActions, NEVER overdueActions!
    let my_day_resp = app
        .clone()
        .oneshot(auth_req("GET", "/api/my-day", &tok, None))
        .await
        .unwrap();
    let my_day_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(my_day_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        my_day_val["overdueActions"].as_array().unwrap().len(),
        0,
        "Tasks rolled to tomorrow must never appear as Overdue!"
    );
    assert_eq!(my_day_val["focusTodayActions"].as_array().unwrap().len(), 2);

    unsafe {
        std::env::remove_var("AXIOM_TELEGRAM_API_URL");
        std::env::remove_var("AXIOM_TEST_ALLOW_LOOPBACK_URLS");
    }
}
