use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::routing::post;
use axum::Router;
use axiom_server::routes::build_app_router;
use axiom_server::services::email::{EmailAddress, RawEmail, RawEmailAttachment};
use axiom_server::services::pipeline::IngestOutcome;
use axiom_server::state::AppState;
use rusqlite::params;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tower::ServiceExt;

async fn setup_admin_and_token(app: &Router) -> (String, String) {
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
    assert!(resp.status().is_success(), "setup status={}", resp.status());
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

async fn start_mock_smtp() -> (u16, Arc<Mutex<Vec<String>>>) {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let sent_clone = sent.clone();
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let s = sent_clone.clone();
            tokio::spawn(async move {
                let (rd, mut wr) = socket.into_split();
                let mut reader = BufReader::new(rd);
                let _ = wr.write_all(b"220 mock-smtp.local ESMTP\r\n").await;
                let mut line = String::new();
                let mut in_data = false;
                let mut buf = String::new();
                while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                    let trimmed = line.trim_end_matches(['\r', '\n']).to_string();
                    line.clear();
                    if in_data {
                        if trimmed == "." {
                            in_data = false;
                            s.lock().unwrap().push(buf.clone());
                            buf.clear();
                            let _ = wr.write_all(b"250 OK\r\n").await;
                        } else {
                            buf.push_str(&trimmed);
                            buf.push('\n');
                        }
                        continue;
                    }
                    let u = trimmed.to_ascii_uppercase();
                    if u.starts_with("EHLO") {
                        let _ = wr.write_all(b"250-mock\r\n250 AUTH PLAIN\r\n").await;
                    } else if u.starts_with("AUTH") {
                        let _ = wr
                            .write_all(b"235 2.7.0 Authentication successful\r\n")
                            .await;
                    } else if u.starts_with("MAIL FROM") || u.starts_with("RCPT TO") {
                        let _ = wr.write_all(b"250 OK\r\n").await;
                    } else if u == "DATA" {
                        in_data = true;
                        let _ = wr.write_all(b"354 Go ahead\r\n").await;
                    } else if u == "QUIT" {
                        let _ = wr.write_all(b"221 Bye\r\n").await;
                        break;
                    } else {
                        let _ = wr.write_all(b"250 OK\r\n").await;
                    }
                }
            });
        }
    });
    (port, sent)
}

#[tokio::test]
async fn outbound_queue_undo_send_validation_durability_and_409_conflict() {
    let (smtp_port, smtp_sent) = start_mock_smtp().await;
    let data_dir = tempfile::tempdir().unwrap();
    let state = AppState::initialize(data_dir.path(), None).unwrap();
    let app = build_app_router(state.clone());
    let (token, user_id) = setup_admin_and_token(&app).await;

    let acct_resp = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/accounts",
            &token,
            Some(json!({
                "providerType": "imap",
                "emailAddress": "me@example.com",
                "displayName": "Me",
                "credentials": { "host": "127.0.0.1", "port": 143, "password": "pw", "tls": false },
                "smtpConfig": { "host": "127.0.0.1", "port": smtp_port, "username": "me@example.com", "password": "pw", "tls": false }
            })),
        ))
        .await
        .unwrap();
    let acct_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(acct_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let acct_id = acct_val["id"].as_str().unwrap().to_string();

    // 1. Validation: bad email, empty body, CRLF subject, >5MiB body
    for bad_payload in [
        json!({ "accountId": acct_id, "to": [{ "address": "not-an-email" }], "subject": "Hi", "bodyMarkdown": "Body" }),
        json!({ "accountId": acct_id, "to": [{ "address": "ok@example.com" }], "subject": "Hi", "bodyMarkdown": "   " }),
        json!({ "accountId": acct_id, "to": [{ "address": "ok@example.com" }], "subject": "Hi\r\nBcc: evil@attacker.com", "bodyMarkdown": "Body" }),
        json!({ "accountId": acct_id, "to": [{ "address": "ok@example.com" }], "subject": "Big", "bodyMarkdown": "a".repeat(5 * 1024 * 1024 + 10) }),
    ] {
        let r = app
            .clone()
            .oneshot(auth_req("POST", "/api/compose/send", &token, Some(bad_payload)))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    }

    // 2. Enqueue send with default undoSendSeconds (5s), list pending, cancel -> 0 SMTP messages sent
    let q1 = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/compose/send",
            &token,
            Some(json!({
                "accountId": acct_id,
                "to": [{ "address": "alice@example.com" }],
                "subject": "Cancel Me",
                "bodyMarkdown": "Never deliver this"
            })),
        ))
        .await
        .unwrap();
    assert_eq!(q1.status(), StatusCode::OK);
    let q1_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(q1.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let pid1 = q1_val["pendingId"].as_str().unwrap().to_string();
    assert_eq!(q1_val["status"], "queued_undo");

    let pend = app
        .clone()
        .oneshot(auth_req("GET", "/api/compose/pending", &token, None))
        .await
        .unwrap();
    let pend_arr: Vec<Value> = serde_json::from_slice(
        &axum::body::to_bytes(pend.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(pend_arr.len(), 1);

    let cancel_ok = app
        .clone()
        .oneshot(auth_req(
            "POST",
            &format!("/api/compose/cancel/{pid1}"),
            &token,
            Some(json!({})),
        ))
        .await
        .unwrap();
    assert_eq!(cancel_ok.status(), StatusCode::OK);

    // Second cancel returns 409 Conflict
    let cancel_dup = app
        .clone()
        .oneshot(auth_req(
            "POST",
            &format!("/api/compose/cancel/{pid1}"),
            &token,
            Some(json!({})),
        ))
        .await
        .unwrap();
    assert_eq!(cancel_dup.status(), StatusCode::CONFLICT);
    assert!(smtp_sent.lock().unwrap().is_empty());

    // 3. Set undoSendSeconds = 0, enqueue message, verify durability across fresh AppState restart
    let _ = app
        .clone()
        .oneshot(auth_req(
            "PUT",
            "/api/settings",
            &token,
            Some(json!({ "undoSendSeconds": 0 })),
        ))
        .await
        .unwrap();

    let q2 = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/compose/send",
            &token,
            Some(json!({
                "accountId": acct_id,
                "to": [{ "address": "bob@example.com" }],
                "subject": "Durable Delivery",
                "bodyMarkdown": "Hello **Bob**"
            })),
        ))
        .await
        .unwrap();
    assert_eq!(q2.status(), StatusCode::OK);
    let q2_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(q2.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let pid2 = q2_val["pendingId"].as_str().unwrap().to_string();

    // Simulate restart by creating a new AppState on same data_dir and invoking process_due_once
    drop(app);
    drop(state);
    let restarted_state = AppState::initialize(data_dir.path(), None).unwrap();
    restarted_state.outbound.process_due_once().await;

    let sent_msgs = smtp_sent.lock().unwrap().clone();
    assert_eq!(sent_msgs.len(), 1);
    assert!(sent_msgs[0].contains("Subject: Durable Delivery"));

    // Cancelling after sent -> 409 Conflict
    let restarted_app = build_app_router(restarted_state);
    let cancel_after_sent = restarted_app
        .clone()
        .oneshot(auth_req(
            "POST",
            &format!("/api/compose/cancel/{pid2}"),
            &token,
            Some(json!({})),
        ))
        .await
        .unwrap();
    assert_eq!(cancel_after_sent.status(), StatusCode::CONFLICT);
    let _ = user_id;
}

#[tokio::test]
async fn contacts_turkish_search_ssrf_unsubscribe_atomic_purge_preserving_cas_and_templates() {
    let unsub_hits = Arc::new(AtomicU32::new(0));
    let uh = unsub_hits.clone();
    let mock_unsub = Router::new().route(
        "/unsubscribe",
        post(move || {
            let uh = uh.clone();
            async move {
                uh.fetch_add(1, Ordering::SeqCst);
                StatusCode::OK
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, mock_unsub).await;
    });

    let data_dir = tempfile::tempdir().unwrap();
    let state = AppState::initialize(data_dir.path(), None).unwrap();
    let app = build_app_router(state.clone());
    let (token, user_id) = setup_admin_and_token(&app).await;

    let acct_resp = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/accounts",
            &token,
            Some(json!({
                "providerType": "imap",
                "emailAddress": "me@example.com",
                "credentials": { "host": "127.0.0.1", "port": 143, "password": "pw", "tls": false }
            })),
        ))
        .await
        .unwrap();
    let acct_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(acct_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let acct_id = acct_val["id"].as_str().unwrap().to_string();
    let acct_row = state
        .pipeline
        .load_account_for_user(&user_id, &acct_id)
        .await
        .unwrap();

    // Shared attachment bytes across two different senders
    let shared_bytes = b"Shared PDF or binary payload across senders".to_vec();

    // Contact 1: Çağrı Şahin with loopback List-Unsubscribe + shared attachment
    assert!(matches!(
        state
            .pipeline
            .ingest_raw_email(
                &acct_row,
                RawEmail {
                    provider_message_id: "INBOX:10".to_string(),
                    provider_thread_id: None,
                    internet_message_id: Some("<c1@example.com>".to_string()),
                    in_reply_to: None,
                    references: Vec::new(),
                    folder_name: "INBOX".to_string(),
                    from_address: "cagri@example.com".to_string(),
                    from_name: "Çağrı Şahin".to_string(),
                    to: vec![EmailAddress { name: None, address: "me@example.com".to_string() }],
                    cc: Vec::new(),
                    bcc: Vec::new(),
                    reply_to: None,
                    list_unsubscribe: Some(format!("http://127.0.0.1:{port}/unsubscribe")),
                    list_unsubscribe_post: None,
                    subject: "Newsletter".to_string(),
                    body_plain: "News".to_string(),
                    body_html: None,
                    received_at: "2026-12-01T10:00:00Z".to_string(),
                    is_read: false,
                    is_starred: false,
                    is_sent_by_me: false,
                    headers: BTreeMap::new(),
                    attachments: vec![RawEmailAttachment {
                        provider_attachment_id: Some("a1".to_string()),
                        filename: "shared.txt".to_string(),
                        mime_type: "text/plain".to_string(),
                        content_id: None,
                        is_inline: false,
                        bytes: shared_bytes.clone(),
                    }],
                },
            )
            .await
            .unwrap(),
        IngestOutcome::Queued(_)
    ));

    // Contact 2: other sender with SAME shared attachment
    assert!(matches!(
        state
            .pipeline
            .ingest_raw_email(
                &acct_row,
                RawEmail {
                    provider_message_id: "INBOX:11".to_string(),
                    provider_thread_id: None,
                    internet_message_id: Some("<c2@example.com>".to_string()),
                    in_reply_to: None,
                    references: Vec::new(),
                    folder_name: "INBOX".to_string(),
                    from_address: "other@example.com".to_string(),
                    from_name: "Other Sender".to_string(),
                    to: vec![EmailAddress { name: None, address: "me@example.com".to_string() }],
                    cc: Vec::new(),
                    bcc: Vec::new(),
                    reply_to: None,
                    list_unsubscribe: None,
                    list_unsubscribe_post: None,
                    subject: "Keep Me".to_string(),
                    body_plain: "Important".to_string(),
                    body_html: None,
                    received_at: "2026-12-01T11:00:00Z".to_string(),
                    is_read: false,
                    is_starred: false,
                    is_sent_by_me: false,
                    headers: BTreeMap::new(),
                    attachments: vec![RawEmailAttachment {
                        provider_attachment_id: Some("a2".to_string()),
                        filename: "shared.txt".to_string(),
                        mime_type: "text/plain".to_string(),
                        content_id: None,
                        is_inline: false,
                        bytes: shared_bytes,
                    }],
                },
            )
            .await
            .unwrap(),
        IngestOutcome::Queued(_)
    ));

    // Turkish diacritic-insensitive search: "sahin" matches "Çağrı Şahin"
    let search_resp = app
        .clone()
        .oneshot(auth_req("GET", "/api/contacts?search=sahin", &token, None))
        .await
        .unwrap();
    let search_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(search_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(search_val["total"], 1);
    let cagri_id = search_val["contacts"][0]["id"].as_str().unwrap().to_string();

    // Unsubscribe without AXIOM_TEST_ALLOW_LOOPBACK_URLS -> 403 SSRF_BLOCKED
    std::env::remove_var("AXIOM_TEST_ALLOW_LOOPBACK_URLS");
    let unsub_blocked = app
        .clone()
        .oneshot(auth_req(
            "POST",
            &format!("/api/contacts/{cagri_id}/unsubscribe"),
            &token,
            Some(json!({})),
        ))
        .await
        .unwrap();
    assert_eq!(unsub_blocked.status(), StatusCode::FORBIDDEN);
    assert_eq!(unsub_hits.load(Ordering::SeqCst), 0);

    // Unsubscribe WITH AXIOM_TEST_ALLOW_LOOPBACK_URLS=1 -> 200 OK & policy=ignored
    std::env::set_var("AXIOM_TEST_ALLOW_LOOPBACK_URLS", "1");
    let unsub_ok = app
        .clone()
        .oneshot(auth_req(
            "POST",
            &format!("/api/contacts/{cagri_id}/unsubscribe"),
            &token,
            Some(json!({})),
        ))
        .await
        .unwrap();
    std::env::remove_var("AXIOM_TEST_ALLOW_LOOPBACK_URLS");
    assert_eq!(unsub_ok.status(), StatusCode::OK);
    assert_eq!(unsub_hits.load(Ordering::SeqCst), 1);

    let cagri_after = app
        .clone()
        .oneshot(auth_req("GET", &format!("/api/contacts/{cagri_id}"), &token, None))
        .await
        .unwrap();
    let cagri_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(cagri_after.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(cagri_val["policy"], "ignored");

    // Purge Çağrı -> deletes his email, preserves shared cas_blobs for other@example.com
    let purge_resp = app
        .clone()
        .oneshot(auth_req(
            "DELETE",
            &format!("/api/contacts/{cagri_id}/purge"),
            &token,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(purge_resp.status(), StatusCode::OK);
    let purge_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(purge_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(purge_val["emailsDeleted"], 1);

    let cas_count: i64 = state
        .db
        .call(|conn| {
            conn.query_row("SELECT COUNT(*) FROM cas_blobs", [], |r| r.get(0))
                .map_err(Into::into)
        })
        .await
        .unwrap();
    assert_eq!(cas_count, 1);

    // Templates CRUD
    let t_create = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/templates",
            &token,
            Some(json!({
                "name": "Quick Ack",
                "subject": "Received",
                "bodyMarkdown": "Thanks, received!",
                "shortcut": "/ack"
            })),
        ))
        .await
        .unwrap();
    assert_eq!(t_create.status(), StatusCode::CREATED);
    let t_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(t_create.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let tid = t_val["id"].as_str().unwrap().to_string();

    let t_del = app
        .clone()
        .oneshot(auth_req("DELETE", &format!("/api/templates/{tid}"), &token, None))
        .await
        .unwrap();
    assert_eq!(t_del.status(), StatusCode::OK);
    let _ = params![""];
}

#[tokio::test]
async fn sender_policy_by_email_normalizes_case_updates_detail_and_archives_clutter() {
    let data_dir = tempfile::tempdir().unwrap();
    let state = AppState::initialize(data_dir.path(), None).unwrap();
    let app = build_app_router(state.clone());
    let (token, user_id) = setup_admin_and_token(&app).await;

    let acct_resp = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/accounts",
            &token,
            Some(json!({
                "providerType": "imap",
                "emailAddress": "me@example.com",
                "credentials": { "host": "127.0.0.1", "port": 143, "password": "pw", "tls": false }
            })),
        ))
        .await
        .unwrap();
    let acct_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(acct_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let acct_id = acct_val["id"].as_str().unwrap().to_string();
    let acct_row = state
        .pipeline
        .load_account_for_user(&user_id, &acct_id)
        .await
        .unwrap();

    // Seed two unread emails from promo@shop.example
    let mut email_ids = Vec::new();
    for idx in 1..=2 {
        let outcome = state
            .pipeline
            .ingest_raw_email(
                &acct_row,
                RawEmail {
                    provider_message_id: format!("INBOX:promo-{idx}"),
                    provider_thread_id: None,
                    internet_message_id: Some(format!("<promo-{idx}@shop.example>")),
                    in_reply_to: None,
                    references: Vec::new(),
                    folder_name: "INBOX".to_string(),
                    from_address: "promo@shop.example".to_string(),
                    from_name: "Shop Deals".to_string(),
                    to: vec![EmailAddress {
                        name: None,
                        address: "me@example.com".to_string(),
                    }],
                    cc: Vec::new(),
                    bcc: Vec::new(),
                    reply_to: None,
                    list_unsubscribe: None,
                    list_unsubscribe_post: None,
                    subject: format!("Flash Sale #{idx}"),
                    body_plain: "50% off everything".to_string(),
                    body_html: None,
                    received_at: format!("2026-12-07T0{idx}:00:00Z"),
                    is_read: false,
                    is_starred: false,
                    is_sent_by_me: false,
                    headers: BTreeMap::new(),
                    attachments: Vec::new(),
                },
            )
            .await
            .unwrap();
        match outcome {
            IngestOutcome::Queued(eid) => email_ids.push(eid),
            _ => panic!("expected Queued"),
        }
    }

    // 1. Fresh contact insert path with whitespace + mixed case
    let fresh_resp = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/contacts/policy-by-email",
            &token,
            Some(json!({
                "emailAddress": "  BrandNew@Partner.Example ",
                "displayName": "Partner Org",
                "policy": "vip"
            })),
        ))
        .await
        .unwrap();
    assert_eq!(fresh_resp.status(), StatusCode::OK);
    let fresh_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(fresh_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(fresh_val["emailAddress"], "brandnew@partner.example");
    assert_eq!(fresh_val["policy"], "vip");

    // 2. Existing contact update path with whitespace + mixed case -> VIP
    let vip_resp = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/contacts/policy-by-email",
            &token,
            Some(json!({
                "emailAddress": "  Promo@Shop.Example ",
                "displayName": "Shop",
                "policy": "vip"
            })),
        ))
        .await
        .unwrap();
    assert_eq!(vip_resp.status(), StatusCode::OK);
    let vip_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(vip_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(vip_val["emailAddress"], "promo@shop.example");
    assert_eq!(vip_val["policy"], "vip");

    // GET /api/emails/{id} exposes senderPolicy == "vip"
    let detail_resp = app
        .clone()
        .oneshot(auth_req(
            "GET",
            &format!("/api/emails/{}", email_ids[0]),
            &token,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(detail_resp.status(), StatusCode::OK);
    let detail_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(detail_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(detail_val["senderPolicy"], "vip");

    // 3. Mute sender (policy=ignored, archiveExistingUnread=true) with uppercase email
    let mute_resp = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/contacts/policy-by-email",
            &token,
            Some(json!({
                "emailAddress": "PROMO@shop.example",
                "policy": "ignored",
                "archiveExistingUnread": true
            })),
        ))
        .await
        .unwrap();
    assert_eq!(mute_resp.status(), StatusCode::OK);

    // Exactly 1 contact row exists for promo@shop.example with policy == "ignored"
    let list_resp = app
        .clone()
        .oneshot(auth_req(
            "GET",
            "/api/contacts?search=promo@shop.example",
            &token,
            None,
        ))
        .await
        .unwrap();
    let list_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(list_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(list_val["total"], 1);
    assert_eq!(list_val["contacts"][0]["policy"], "ignored");

    // Both existing unread emails from promo@shop.example are now archived & read
    for eid in &email_ids {
        let d_resp = app
            .clone()
            .oneshot(auth_req("GET", &format!("/api/emails/{eid}"), &token, None))
            .await
            .unwrap();
        let d_val: Value = serde_json::from_slice(
            &axum::body::to_bytes(d_resp.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(d_val["isArchived"], true);
        assert_eq!(d_val["isRead"], true);
        assert_eq!(d_val["senderPolicy"], "ignored");
    }

    // 4. Viewer role gets 403 Forbidden
    let create_viewer = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/users",
            &token,
            Some(json!({
                "username": "viewer1",
                "displayName": "Viewer",
                "password": "ViewerPassword123!",
                "role": "viewer"
            })),
        ))
        .await
        .unwrap();
    assert_eq!(create_viewer.status(), StatusCode::CREATED);

    let login_viewer = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/login")
                .header("Content-Type", "application/json")
                .body(Body::from(
                    json!({
                        "username": "viewer1",
                        "password": "ViewerPassword123!"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let viewer_login_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(login_viewer.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let viewer_tok = viewer_login_val["accessToken"].as_str().unwrap();

    let viewer_attempt = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/contacts/policy-by-email",
            viewer_tok,
            Some(json!({
                "emailAddress": "promo@shop.example",
                "policy": "vip"
            })),
        ))
        .await
        .unwrap();
    assert_eq!(viewer_attempt.status(), StatusCode::FORBIDDEN);
}
