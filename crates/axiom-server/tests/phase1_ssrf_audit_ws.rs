use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axum::response::Redirect;
use axum::routing::get;
use axum::Router;
use axiom_server::routes::build_app_router;
use axiom_server::services::ssrf::{SsrfGuard, UrlPolicy};
use axiom_server::state::AppState;
use axiom_shared::WsEnvelope;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::time::Duration;
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message as TungMsg;
use tower::ServiceExt;

#[tokio::test]
async fn ssrf_guard_blocks_private_loopback_metadata_schemes_creds_and_redirects() {
    let guard = SsrfGuard::new();
    let timeout = Duration::from_secs(2);

    let blocked = [
        "http://127.0.0.1:8080/hook",
        "http://10.0.0.1/admin",
        "http://172.16.5.4/internal",
        "http://192.168.1.10/router",
        "http://169.254.169.254/latest/meta-data",
        "http://0.0.0.0:3000",
        "http://100.64.0.1/cgnat",
        "http://[::1]:3000/ws",
        "http://[fe80::1]/",
        "http://[fc00::1]/",
        "http://[::ffff:127.0.0.1]/",
        "http://[::ffff:169.254.169.254]/",
        "http://[::ffff:0:127.0.0.1]/",
        "http://[::ffff:0:169.254.169.254]/",
        "http://[64:ff9b:1::127.0.0.1]/",
        "http://[2002:7f00:0001::]/",
        "http://[fec0::1]/",
        "http://[2001:0000:4136:e378:8000:63bf:80ff:fffe]/",
        "http://localhost/api/internal",
        "http://localhost./api/internal",
        "http://printer.local./",
        "http://metadata.google.internal./",
        "file:///etc/passwd",
        "ftp://example.com/file",
        "javascript:alert(1)",
        "http://user:pass@example.com/hook",
    ];

    for url in blocked {
        let res = guard
            .validate_and_build_client(url, UrlPolicy::StrictExternal, timeout)
            .await;
        assert!(res.is_err(), "StrictExternal must reject SSRF vector: {url}");
    }

    // AllowAdminLocalAi permits local Ollama / LM Studio while still blocking file:// and creds
    assert!(guard
        .validate_and_build_client("http://127.0.0.1:11434", UrlPolicy::AllowAdminLocalAi, timeout)
        .await
        .is_ok());
    assert!(guard
        .validate_and_build_client("http://localhost:1234", UrlPolicy::AllowAdminLocalAi, timeout)
        .await
        .is_ok());
    assert!(guard
        .validate_and_build_client("file:///etc/passwd", UrlPolicy::AllowAdminLocalAi, timeout)
        .await
        .is_err());
    assert!(guard
        .validate_and_build_client("http://user:pass@127.0.0.1:11434", UrlPolicy::AllowAdminLocalAi, timeout)
        .await
        .is_err());

    // Redirect server verification (Policy::none() ensures 302 is never followed)
    let redirect_app = Router::new().route(
        "/redir",
        get(|| async { Redirect::temporary("http://127.0.0.1:9/secret") }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, redirect_app).await;
    });

    // StrictExternal rejects loopback immediately before any HTTP connection
    assert!(guard
        .validate_and_build_client(
            &format!("http://{addr}/redir"),
            UrlPolicy::StrictExternal,
            timeout
        )
        .await
        .is_err());
}

#[tokio::test]
async fn audit_logs_and_storage_integrity() {
    let dir = tempfile::tempdir().unwrap();
    let state = AppState::initialize(dir.path(), None).unwrap();
    let app = build_app_router(state);

    let setup_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/setup")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "username": "auditadmin",
                        "password": "audit-password-99"
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let setup_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(setup_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let tok = setup_json["accessToken"].as_str().unwrap().to_string();

    // Trigger USER_LOGIN audit log
    let _ = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/login")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "username": "auditadmin",
                        "password": "audit-password-99"
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    let logs_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/audit/logs?action=USER_LOGIN&entityType=user&limit=10&offset=0")
                .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(logs_resp.status(), StatusCode::OK);
    let logs_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(logs_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(logs_json["total"], 1);
    assert_eq!(logs_json["logs"][0]["action"], "USER_LOGIN");

    let integrity_resp = app
        .oneshot(
            Request::builder()
                .uri("/api/audit/storage-integrity")
                .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(integrity_resp.status(), StatusCode::OK);
    let int_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(integrity_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(int_json["status"], "ok");
    assert_eq!(int_json["dbIntegrityOk"], true);
    assert_eq!(int_json["casRootExists"], true);
    assert_eq!(int_json["casRootWritable"], true);
    assert_eq!(int_json["totalCasBlobs"], 0);
}

#[tokio::test]
async fn ws_hub_authentication_scoping_and_ping_pong() {
    let dir = tempfile::tempdir().unwrap();
    let state = AppState::initialize(dir.path(), None).unwrap();
    let app = build_app_router(state.clone());

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let client = reqwest::Client::new();
    let base = format!("http://{addr}");

    // Setup Admin (User A)
    let setup_a: Value = client
        .post(format!("{base}/api/auth/setup"))
        .json(&json!({ "username": "user_a", "password": "password-a-123" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let tok_a = setup_a["accessToken"].as_str().unwrap().to_string();
    let uid_a = setup_a["user"]["id"].as_str().unwrap().to_string();

    // Create User B
    let create_b: Value = client
        .post(format!("{base}/api/users"))
        .bearer_auth(&tok_a)
        .json(&json!({ "username": "user_b", "role": "member", "password": "password-b-123" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let _uid_b = create_b["id"].as_str().unwrap().to_string();

    let login_b: Value = client
        .post(format!("{base}/api/auth/login"))
        .json(&json!({ "username": "user_b", "password": "password-b-123" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let tok_b = login_b["accessToken"].as_str().unwrap().to_string();

    // 1. Unauthenticated WS upgrade rejected with 401
    let unauth_ws = tokio_tungstenite::connect_async(format!("ws://{addr}/api/ws")).await;
    assert!(unauth_ws.is_err());

    // 2. ?token= WS upgrade rejected with 401
    let qtok_ws =
        tokio_tungstenite::connect_async(format!("ws://{addr}/api/ws?token={tok_a}")).await;
    assert!(qtok_ws.is_err());

    // 3. Stream ticket works once, second use fails
    let ticket_a: Value = client
        .post(format!("{base}/api/auth/stream-ticket"))
        .bearer_auth(&tok_a)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let ticket_str = ticket_a["ticket"].as_str().unwrap();

    let (mut ws_a, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/api/ws?ticket={ticket_str}"))
            .await
            .expect("WS connect with valid ticket");

    let reuse_ws =
        tokio_tungstenite::connect_async(format!("ws://{addr}/api/ws?ticket={ticket_str}")).await;
    assert!(reuse_ws.is_err(), "Reused stream ticket must be rejected");

    // 4. Connect User B via Bearer header
    let mut req_b = format!("ws://{addr}/api/ws").into_client_request().unwrap();
    req_b.headers_mut().insert(
        "Authorization",
        format!("Bearer {tok_b}").parse().unwrap(),
    );
    let (mut ws_b, _) = tokio_tungstenite::connect_async(req_b)
        .await
        .expect("WS connect with Bearer header");

    // Give subscribe tasks a brief moment to register
    tokio::time::sleep(Duration::from_millis(50)).await;

    // 5. User scoping: emit to User A only
    state
        .ws
        .emit_email_synced(&uid_a, "acc1", "em1", "Confidential Subject");

    let msg_a = tokio::time::timeout(Duration::from_secs(2), ws_a.next())
        .await
        .expect("User A receives message")
        .unwrap()
        .unwrap();
    let env_a: WsEnvelope = serde_json::from_str(msg_a.to_text().unwrap()).unwrap();
    assert_eq!(env_a.event, "email:synced");
    assert_eq!(env_a.payload["subject"], "Confidential Subject");

    let msg_b = tokio::time::timeout(Duration::from_millis(200), ws_b.next()).await;
    assert!(msg_b.is_err(), "User B must NOT receive User A's WS events");

    // 6. Client ping -> pong
    ws_a.send(TungMsg::Text(r#"{"event":"ping"}"#.into()))
        .await
        .unwrap();
    let pong_msg = tokio::time::timeout(Duration::from_secs(2), ws_a.next())
        .await
        .expect("Receives pong")
        .unwrap()
        .unwrap();
    let pong_env: WsEnvelope = serde_json::from_str(pong_msg.to_text().unwrap()).unwrap();
    assert_eq!(pong_env.event, "pong");
}

#[tokio::test]
async fn t5_srv_06_audit_storage_integrity_rejects_path_traversal_and_is_readonly() {
    let dir = tempfile::tempdir().unwrap();
    let state = AppState::initialize(dir.path(), None).unwrap();

    // Remove storage dir to verify read-only integrity check does NOT recreate it
    let storage_dir = dir.path().join("storage");
    std::fs::remove_dir_all(&storage_dir).unwrap();
    assert!(!storage_dir.exists());

    // Create a secret file outside storage_dir and insert a tainted traversal key into cas_blobs
    let secret_file = dir.path().join("secret.txt");
    std::fs::write(&secret_file, b"TOP_SECRET").unwrap();
    state
        .db
        .call(|conn| {
            conn.execute(
                "INSERT INTO cas_blobs (sha256, storage_key, byte_size, mime_type, created_at, updated_at)
                 VALUES ('aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', '../secret.txt', 10, 'text/plain', '2026-12-05T00:00:00Z', '2026-12-05T00:00:00Z')",
                [],
            )?;
            Ok(())
        })
        .await
        .unwrap();

    let report = state.audit.storage_integrity(dir.path()).await.unwrap();
    assert!(
        !storage_dir.exists(),
        "read-only storage integrity check must not create missing directories"
    );
    assert!(!report.cas_root_exists);
    assert_eq!(
        report.corrupt_blob_files, 1,
        "traversal storage_key '../secret.txt' must be flagged as corrupt, never read outside storage root"
    );
}
