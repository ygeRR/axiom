use std::io::Cursor;
use std::time::{Duration, Instant};

use axiom_e2e::fixtures::{self, EmlAttachment};
use axiom_e2e::harness::{
    free_port, json_array, json_bool, json_i64, json_str, json_u64, poll_until, ApiClient,
    AxiomInstance, AxiomLaunchConfig, SseEvent,
};
use axiom_e2e::mocks::imap_smtp::MockImapSmtpServer;
use axiom_e2e::mocks::llm::{EmbeddingFault, MockLlmServer};
use axiom_e2e::mocks::CanaryHttpServer;
use futures_util::future::join_all;
use reqwest::StatusCode;
use serde_json::{json, Value};
use unicode_normalization::is_nfc;
use zip::ZipArchive;

// ─────────────────────────────────────────────────────────────────────────────
// Shared Opaque-Box Test Helpers
// ─────────────────────────────────────────────────────────────────────────────

async fn setup_admin(inst: &AxiomInstance) -> (ApiClient, String, String) {
    let mut client = inst.client();
    let resp = client
        .setup_admin("admin", Some("Admin User"), "StrongPass123!")
        .await
        .expect("POST /api/auth/setup failed");
    let user_id = resp["user"]["id"]
        .as_str()
        .expect("setup response missing user.id")
        .to_string();
    let token = client
        .access_token()
        .expect("setup response missing accessToken")
        .to_string();
    (client, user_id, token)
}

async fn create_and_login_user(
    admin: &ApiClient,
    base_url: &str,
    username: &str,
    role: &str,
    password: &str,
) -> (String, ApiClient) {
    let resp = admin
        .post_json(
            "/api/users",
            &json!({
                "username": username,
                "displayName": username,
                "role": role,
                "password": password,
            }),
        )
        .await
        .expect("POST /api/users failed");
    assert!(
        resp.status().is_success(),
        "expected 2xx creating user {username}, got {}: {}",
        resp.status(),
        resp.text().await.unwrap_or_default()
    );
    let created: Value = resp.json().await.expect("parse created user JSON");
    let uid = created["id"]
        .as_str()
        .expect("created user missing id")
        .to_string();

    let mut user_client = ApiClient::new(base_url).expect("new ApiClient");
    user_client
        .login(username, password)
        .await
        .expect("login created user failed");
    (uid, user_client)
}

async fn create_mock_provider(
    client: &ApiClient,
    llm: &MockLlmServer,
    name: &str,
    embedding_model: &str,
) -> String {
    let resp = client
        .post_json(
            "/api/providers",
            &json!({
                "name": name,
                "providerKind": "openai",
                "baseUrl": llm.openai_v1_url(),
                "apiKey": "sk-mock-e2e-key",
                "chatModel": "qwen3:8b",
                "visionModel": "qwen2.5vl:7b",
                "embeddingModel": embedding_model,
                "isDefault": true,
            }),
        )
        .await
        .expect("POST /api/providers failed");
    assert!(
        resp.status().is_success(),
        "POST /api/providers failed with {}: {}",
        resp.status(),
        resp.text().await.unwrap_or_default()
    );
    let body: Value = resp.json().await.expect("provider response JSON");
    json_str(&body, &["id"])
        .or_else(|| body.get("provider").and_then(|p| json_str(p, &["id"])))
        .expect("provider response missing id")
        .to_string()
}

async fn create_mock_imap_account(
    client: &ApiClient,
    mail: &MockImapSmtpServer,
    email_addr: &str,
    llm_provider_id: Option<&str>,
) -> String {
    let mut payload = json!({
        "providerType": "imap",
        "emailAddress": email_addr,
        "displayName": "E2E Mock Account",
        "credentials": {
            "host": mail.host(),
            "port": mail.imap_port(),
            "tls": mail.is_tls(),
            "useTls": mail.is_tls(),
            "imapHost": mail.host(),
            "imapPort": mail.imap_port(),
            "imapTls": mail.is_tls(),
            "username": email_addr,
            "password": "mock-imap-password",
            "smtpHost": mail.host(),
            "smtpPort": mail.smtp_port(),
            "smtpTls": mail.is_tls(),
        },
        "smtpConfig": {
            "host": mail.host(),
            "port": mail.smtp_port(),
            "username": email_addr,
            "password": "mock-imap-password",
            "tls": mail.is_tls(),
            "useTls": mail.is_tls(),
        },
        "selectedFolders": ["INBOX"],
        "isEnabled": true,
    });
    if let Some(pid) = llm_provider_id {
        payload["llmProviderId"] = Value::String(pid.to_string());
    }
    let resp = client
        .post_json("/api/accounts", &payload)
        .await
        .expect("POST /api/accounts failed");
    assert!(
        resp.status().is_success(),
        "POST /api/accounts failed with {}: {}",
        resp.status(),
        resp.text().await.unwrap_or_default()
    );
    let body: Value = resp.json().await.expect("account response JSON");
    json_str(&body, &["id"])
        .or_else(|| body.get("account").and_then(|a| json_str(a, &["id"])))
        .expect("account response missing id")
        .to_string()
}

async fn trigger_account_sync(client: &ApiClient, account_id: &str) {
    let resp = client
        .post_json(&format!("/api/accounts/{account_id}/sync"), &json!({}))
        .await
        .expect("POST /api/accounts/{id}/sync failed");
    assert!(
        resp.status().is_success(),
        "POST /api/accounts/{account_id}/sync failed with {}: {}",
        resp.status(),
        resp.text().await.unwrap_or_default()
    );
}

fn extract_emails_list(val: &Value) -> Vec<Value> {
    if let Some(arr) = val.as_array() {
        return arr.clone();
    }
    if let Some(arr) = json_array(val, &["emails", "items", "data"]) {
        return arr.clone();
    }
    Vec::new()
}

async fn wait_for_email_with_attachments(
    client: &ApiClient,
    min_attachments: usize,
) -> (String, Vec<Value>) {
    poll_until(Duration::from_secs(15), Duration::from_millis(100), || async {
        let (status, list_val) = client.get_json("/api/emails").await?;
        if !status.is_success() {
            return Ok(None);
        }
        for item in extract_emails_list(&list_val) {
            if let Some(eid) = json_str(&item, &["id"]) {
                let (d_status, detail) = client.get_json(&format!("/api/emails/{eid}")).await?;
                if d_status.is_success() {
                    let atts = detail
                        .get("attachments")
                        .and_then(|v| v.as_array())
                        .cloned()
                        .or_else(|| {
                            detail
                                .get("email")
                                .and_then(|e| e.get("attachments"))
                                .and_then(|v| v.as_array())
                                .cloned()
                        })
                        .unwrap_or_default();
                    if atts.len() >= min_attachments {
                        return Ok(Some((eid.to_string(), atts)));
                    }
                }
            }
        }
        Ok(None)
    })
    .await
    .expect("timed out waiting for synced email with attachments")
}

async fn wait_for_first_email_id(client: &ApiClient) -> String {
    poll_until(Duration::from_secs(15), Duration::from_millis(100), || async {
        let (status, list_val) = client.get_json("/api/emails").await?;
        if !status.is_success() {
            return Ok(None);
        }
        if let Some(first) = extract_emails_list(&list_val).into_iter().next() {
            if let Some(id) = json_str(&first, &["id"]) {
                return Ok(Some(id.to_string()));
            }
        }
        Ok(None)
    })
    .await
    .expect("timed out waiting for first synced email")
}

async fn wait_for_attachment_settled(client: &ApiClient, sha256: &str) -> Value {
    poll_until(Duration::from_secs(15), Duration::from_millis(100), || async {
        let (status, val) = client
            .get_json(&format!("/api/attachments/{sha256}"))
            .await?;
        if !status.is_success() {
            return Ok(None);
        }
        let ocr_status = json_str(&val, &["ocrStatus", "ocr_status"]).unwrap_or("");
        if matches!(
            ocr_status,
            "completed" | "processed" | "failed" | "skipped" | "requires_review"
        ) {
            return Ok(Some(val));
        }
        Ok(None)
    })
    .await
    .expect("timed out waiting for attachment OCR status to settle")
}

async fn wait_for_rag_chunks_count(inst: &AxiomInstance, min_rows: i64) {
    poll_until(Duration::from_secs(15), Duration::from_millis(100), || async {
        let conn = inst.open_sqlite_readonly()?;
        let cnt: i64 = conn.query_row("SELECT COUNT(*) FROM rag_chunks", [], |r| r.get(0))?;
        if cnt >= min_rows {
            Ok(Some(()))
        } else {
            Ok(None)
        }
    })
    .await
    .expect("timed out waiting for rag_chunks rows");
}

async fn create_chat_session(client: &ApiClient, title: &str) -> String {
    let resp = client
        .post_json("/api/chat", &json!({ "title": title }))
        .await
        .expect("POST /api/chat failed");
    assert!(
        resp.status().is_success(),
        "POST /api/chat failed with {}: {}",
        resp.status(),
        resp.text().await.unwrap_or_default()
    );
    let body: Value = resp.json().await.expect("chat session JSON");
    json_str(&body, &["id"])
        .or_else(|| body.get("session").and_then(|s| json_str(s, &["id"])))
        .expect("chat session missing id")
        .to_string()
}

// ─────────────────────────────────────────────────────────────────────────────
// Feature #1 Tier 2 (5 Tests)
// ─────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn t2_f01_01_unknown_api_route_returns_json_404() {
    let inst = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let client = inst.client();

    for path in ["/api/does-not-exist", "/api"] {
        let resp = client.get(path).await.expect("GET unknown api path");
        assert_eq!(
            resp.status(),
            StatusCode::NOT_FOUND,
            "expected 404 for {path}"
        );
        let ct = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        assert!(
            ct.contains("application/json"),
            "expected JSON content-type for {path}, got '{ct}'"
        );
        let body_text = resp.text().await.expect("read body");
        assert!(
            !body_text.contains("<html"),
            "unknown API route {path} must never return index.html"
        );
        let val: Value = serde_json::from_str(&body_text).expect("valid JSON 404 body");
        let err_msg = json_str(&val, &["error"]).unwrap_or("");
        assert!(!err_msg.is_empty(), "expected non-empty error field");
    }
}

#[tokio::test]
async fn t2_f01_02_static_path_traversal_blocked() {
    let inst = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let client = inst.client();

    for path in ["/../../etc/passwd", "/..%2f..%2fetc%2fpasswd"] {
        let resp = client.get(path).await.expect("GET traversal path");
        let status = resp.status();
        let body = resp.text().await.expect("read traversal body");
        assert!(
            !body.contains("root:x:0:0"),
            "path traversal {path} leaked /etc/passwd!"
        );
        assert!(
            status == StatusCode::BAD_REQUEST
                || status == StatusCode::NOT_FOUND
                || (status == StatusCode::OK && body.contains("<html")),
            "unexpected response for {path}: status={status}"
        );
    }
}

#[tokio::test]
async fn t2_f01_03_cors_preflight_exposes_content_disposition() {
    let inst = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let client = inst.client();

    let resp = client
        .options_request("/api/version", "http://127.0.0.1:5173", "GET")
        .await
        .expect("OPTIONS /api/version failed");

    let status = resp.status();
    assert!(
        status == StatusCode::OK || status == StatusCode::NO_CONTENT,
        "expected 200 or 204 for CORS preflight, got {status}"
    );
    assert!(
        resp.headers()
            .get("access-control-allow-origin")
            .is_some(),
        "missing Access-Control-Allow-Origin header on preflight"
    );

    let get_resp = client
        .request(reqwest::Method::GET, "/api/version")
        .header("Origin", "http://127.0.0.1:5173")
        .send()
        .await
        .expect("GET /api/version with Origin failed");
    assert_eq!(
        get_resp.status(),
        StatusCode::OK,
        "GET /api/version with Origin must return 200"
    );
    assert!(
        get_resp
            .headers()
            .get("access-control-allow-origin")
            .is_some(),
        "missing Access-Control-Allow-Origin header on GET"
    );
    let expose = get_resp
        .headers()
        .get("access-control-expose-headers")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    assert!(
        expose.contains("content-disposition"),
        "Access-Control-Expose-Headers '{expose}' must expose content-disposition"
    );
}

#[tokio::test]
async fn t2_f01_04_oversized_body_limit_guard() {
    let inst = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let client = inst.client();

    let mut payload = Vec::with_capacity(52 * 1024 * 1024 + 32);
    payload.extend_from_slice(br#"{"username":""#);
    payload.resize(payload.len() + 52 * 1024 * 1024, b'a');
    payload.extend_from_slice(br#"","password":"x"}"#);

    let status = client
        .post_large_json_http11("/api/auth/login", &payload)
        .await
        .expect("POST oversized JSON body must yield an HTTP response status");
    assert_eq!(
        status,
        StatusCode::PAYLOAD_TOO_LARGE,
        "expected 413 Payload Too Large, got {status}"
    );

    let health = client
        .get("/api/health")
        .await
        .expect("GET /api/health after oversized body");
    assert_eq!(health.status(), StatusCode::OK);
}

#[tokio::test]
async fn t2_f01_05_arbitrary_cwd_serves_all_embedded_assets() {
    let isolated_cwd = tempfile::tempdir().expect("tempdir");
    let cfg = AxiomLaunchConfig {
        cwd: Some(isolated_cwd.path().to_path_buf()),
        pass_default_langs_dir: false,
        langs_dir: None,
        ..Default::default()
    };
    let inst = AxiomInstance::spawn(cfg)
        .await
        .expect("spawn with isolated CWD");
    let client = inst.client();

    let r_root = client.get("/").await.expect("GET /");
    assert_eq!(r_root.status(), StatusCode::OK);

    let r_health = client.get("/api/health").await.expect("GET /api/health");
    assert_eq!(r_health.status(), StatusCode::OK);

    let r_en = client
        .get("/api/i18n/packs/en")
        .await
        .expect("GET /api/i18n/packs/en");
    assert_eq!(r_en.status(), StatusCode::OK);
}

// ─────────────────────────────────────────────────────────────────────────────
// Feature #2 Tier 2 (5 Tests)
// ─────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn t2_f02_01_cli_flags_override_env_vars() {
    let wrong_port = free_port().expect("free wrong_port");
    let mut right_port = free_port().expect("free right_port");
    if right_port == wrong_port {
        right_port = free_port().expect("free distinct right_port");
    }

    let wrong_td = tempfile::tempdir().expect("wrong tempdir");
    let right_td = tempfile::tempdir().expect("right tempdir");
    let wrong_dir = wrong_td.path().join("wrong_data");
    let right_dir = right_td.path().join("right_data");

    let cfg = AxiomLaunchConfig::default()
        .with_port(right_port)
        .with_data_dir(&right_dir)
        .with_env("PORT", wrong_port.to_string())
        .with_env("DATA_DIR", wrong_dir.to_string_lossy().into_owned());

    let inst = AxiomInstance::spawn(cfg)
        .await
        .expect("spawn AxiomInstance with CLI overriding env");

    let resp = inst
        .client()
        .get("/api/health")
        .await
        .expect("GET /api/health on right_port");
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(
        right_dir.join("sqlite.db").is_file(),
        "expected sqlite.db in CLI --data-dir"
    );
    assert!(
        !wrong_dir.join("sqlite.db").exists(),
        "env DATA_DIR must not be used when --data-dir flag is passed"
    );
    let wrong_client =
        ApiClient::new(format!("http://127.0.0.1:{wrong_port}")).expect("wrong client");
    assert!(
        wrong_client.get("/api/health").await.is_err(),
        "server must not listen on env PORT when --port flag is passed"
    );
}

#[tokio::test]
async fn t2_f02_02_shutdown_authz_rejects_unauth_and_non_admin() {
    let inst = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let (admin, _, _) = setup_admin(&inst).await;
    let (_, member) =
        create_and_login_user(&admin, inst.base_url(), "m_shut", "member", "MemberPass123!").await;
    let (_, viewer) =
        create_and_login_user(&admin, inst.base_url(), "v_shut", "viewer", "ViewerPass123!").await;

    let unauth = inst.client().without_auth();
    let r_unauth = unauth
        .post_json("/api/system/shutdown", &json!({}))
        .await
        .expect("unauth shutdown");
    assert_eq!(r_unauth.status(), StatusCode::UNAUTHORIZED);

    let r_viewer = viewer
        .post_json("/api/system/shutdown", &json!({}))
        .await
        .expect("viewer shutdown");
    assert_eq!(r_viewer.status(), StatusCode::FORBIDDEN);

    let r_member = member
        .post_json("/api/system/shutdown", &json!({}))
        .await
        .expect("member shutdown");
    assert_eq!(r_member.status(), StatusCode::FORBIDDEN);

    let health = inst.client().get("/api/health").await.expect("GET /api/health");
    assert_eq!(health.status(), StatusCode::OK);
}

#[tokio::test]
async fn t2_f02_03_port_conflict_fails_fast_nonzero() {
    let blocker = std::net::TcpListener::bind("127.0.0.1:0").expect("bind blocker listener");
    let busy_port = blocker.local_addr().expect("local_addr").port();

    let cfg = AxiomLaunchConfig::default().with_port(busy_port);
    let (status, logs) = AxiomInstance::spawn_expect_exit(cfg, Duration::from_secs(5))
        .await
        .expect("spawn_expect_exit on busy port");
    drop(blocker);

    assert!(
        !status.success(),
        "expected non-zero exit on port conflict, got {status}"
    );
    assert!(
        !logs.trim().is_empty(),
        "expected diagnostic error message on stderr/stdout for port conflict"
    );
}

#[tokio::test]
async fn t2_f02_04_idle_keepalive_and_ws_do_not_hang_shutdown() {
    let mut inst = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let (client, _, token) = setup_admin(&inst).await;

    let _ws = client
        .connect_ws_with_ticket()
        .await
        .expect("connect WS before shutdown");
    let _idle_tcp = tokio::net::TcpStream::connect(("127.0.0.1", inst.port()))
        .await
        .expect("open idle TCP socket");

    let start = Instant::now();
    let exit_status = inst
        .shutdown_via_api(&token)
        .await
        .expect("shutdown_via_api");
    let elapsed = start.elapsed();

    assert!(
        exit_status.success(),
        "expected clean exit 0, got {exit_status}"
    );
    assert!(
        elapsed < Duration::from_secs(4),
        "shutdown hung past drain guard: {:?}",
        elapsed
    );
    inst.verify_wal_checkpointed()
        .expect("WAL should be checkpointed on shutdown");
}

#[tokio::test]
async fn t2_f02_05_invalid_cli_port_and_unwritable_data_dir_fail() {
    let cfg_bad_port = AxiomLaunchConfig::default()
        .with_omit_cli_flags(true)
        .with_arg("--port")
        .with_arg("99999");
    let (st_port, logs_port) =
        AxiomInstance::spawn_expect_exit(cfg_bad_port, Duration::from_secs(5))
            .await
            .expect("spawn_expect_exit --port 99999");
    assert!(
        !st_port.success(),
        "expected non-zero exit for --port 99999"
    );
    assert!(
        !logs_port.trim().is_empty(),
        "expected diagnostic error for invalid port"
    );

    let free = free_port().expect("free port");
    let cfg_bad_dir = AxiomLaunchConfig::default()
        .with_omit_cli_flags(true)
        .with_arg("--port")
        .with_arg(free.to_string())
        .with_arg("--data-dir")
        .with_arg("/proc/nonexistent/db");
    let (st_dir, logs_dir) =
        AxiomInstance::spawn_expect_exit(cfg_bad_dir, Duration::from_secs(5))
            .await
            .expect("spawn_expect_exit --data-dir /proc/nonexistent/db");
    assert!(
        !st_dir.success(),
        "expected non-zero exit for unwritable data-dir"
    );
    assert!(
        !logs_dir.trim().is_empty(),
        "expected diagnostic error for unwritable data-dir"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// Feature #3 Tier 2 (5 Tests)
// ─────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn t2_f03_01_fts5_trigger_sync_insert_update_delete() {
    let llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mail = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    let eml = fixtures::eml_multipart(
        "sender@example.com",
        "admin@example.com",
        "FTS Trigger Test Subject",
        "Plain body without token",
        None,
        None,
        &[EmlAttachment {
            filename: "doc.txt",
            content_type: "text/plain",
            bytes: b"AlphaToken111",
            content_id: None,
        }],
    );
    mail.add_inbox_email(eml);

    let inst = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let (client, _, _) = setup_admin(&inst).await;
    let pid = create_mock_provider(&client, &llm, "MockOpenAI", "bge-m3").await;
    let aid = create_mock_imap_account(&client, &mail, "admin@example.com", Some(&pid)).await;
    trigger_account_sync(&client, &aid).await;

    let (email_id, atts) = wait_for_email_with_attachments(&client, 1).await;
    let sha256 = json_str(&atts[0], &["sha256"])
        .expect("attachment sha256")
        .to_string();

    poll_until(Duration::from_secs(15), Duration::from_millis(100), || async {
        let conn = inst.open_sqlite_readonly()?;
        let cnt: i64 = conn.query_row(
            "SELECT COUNT(*) FROM rag_chunks_fts WHERE rag_chunks_fts MATCH 'AlphaToken111'",
            [],
            |r| r.get(0),
        )?;
        Ok((cnt >= 1).then_some(()))
    })
    .await
    .expect("FTS5 insert trigger should index AlphaToken111");

    let put_resp = client
        .put_json(
            &format!("/api/attachments/{sha256}/text"),
            &json!({ "text": "BetaToken222", "reason": "E2E FTS update test" }),
        )
        .await
        .expect("PUT attachment text");
    assert_eq!(put_resp.status(), StatusCode::OK);

    poll_until(Duration::from_secs(15), Duration::from_millis(100), || async {
        let conn = inst.open_sqlite_readonly()?;
        let beta: i64 = conn.query_row(
            "SELECT COUNT(*) FROM rag_chunks_fts WHERE rag_chunks_fts MATCH 'BetaToken222'",
            [],
            |r| r.get(0),
        )?;
        let alpha: i64 = conn.query_row(
            "SELECT COUNT(*) FROM rag_chunks_fts WHERE rag_chunks_fts MATCH 'AlphaToken111'",
            [],
            |r| r.get(0),
        )?;
        Ok((beta >= 1 && alpha == 0).then_some(()))
    })
    .await
    .expect("FTS5 update trigger should replace AlphaToken111 with BetaToken222");

    let del_resp = client
        .delete(&format!("/api/emails/{email_id}"))
        .await
        .expect("DELETE email");
    assert_eq!(del_resp.status(), StatusCode::OK);

    let conn = inst.open_sqlite_readonly().expect("open sqlite ro");
    let beta_after: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM rag_chunks_fts WHERE rag_chunks_fts MATCH 'BetaToken222'",
            [],
            |r| r.get(0),
        )
        .expect("query fts after delete");
    assert_eq!(
        beta_after, 0,
        "FTS5 delete trigger should remove BetaToken222 after email deletion"
    );
}

#[tokio::test]
async fn t2_f03_02_unique_constraints_no_500_on_duplicates() {
    let llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mail = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    mail.add_inbox_email(fixtures::eml_multipart(
        "sender@example.com",
        "admin@example.com",
        "Duplicate Contact Email 1",
        "First message body",
        None,
        None,
        &[],
    ));
    mail.add_inbox_email(fixtures::eml_multipart(
        "sender@example.com",
        "admin@example.com",
        "Duplicate Contact Email 2",
        "Second message body",
        None,
        None,
        &[],
    ));

    let inst = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let (admin, admin_id, _) = setup_admin(&inst).await;

    let first_u = admin
        .post_json(
            "/api/users",
            &json!({
                "username": "dup_user",
                "displayName": "Dup 1",
                "role": "member",
                "password": "StrongPassword123!"
            }),
        )
        .await
        .expect("first POST /api/users");
    assert!(first_u.status().is_success());

    let second_u = admin
        .post_json(
            "/api/users",
            &json!({
                "username": "dup_user",
                "displayName": "Dup 2",
                "role": "member",
                "password": "StrongPassword123!"
            }),
        )
        .await
        .expect("duplicate POST /api/users");
    assert!(
        second_u.status() == StatusCode::BAD_REQUEST || second_u.status() == StatusCode::CONFLICT,
        "duplicate username must return 400 or 409, got {}",
        second_u.status()
    );

    let pid = create_mock_provider(&admin, &llm, "MockLLM", "bge-m3").await;
    let aid = create_mock_imap_account(&admin, &mail, "admin@example.com", Some(&pid)).await;
    trigger_account_sync(&admin, &aid).await;

    poll_until(Duration::from_secs(15), Duration::from_millis(100), || async {
        let conn = inst.open_sqlite_readonly()?;
        let row: Option<(i64, i64)> = conn
            .query_row(
                "SELECT COUNT(*), COALESCE(MAX(email_count), 0)
                 FROM contacts WHERE user_id = ?1 AND lower(email_address) = 'sender@example.com'",
                [&admin_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .ok();
        if let Some((cnt, e_cnt)) = row {
            if cnt == 1 && e_cnt >= 2 {
                return Ok(Some(()));
            }
        }
        Ok(None)
    })
    .await
    .expect("expected single deduplicated contact row with email_count >= 2");
}

#[tokio::test]
async fn t2_f03_03_polymorphic_action_items_source_type_schema() {
    let inst = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let conn = inst.open_sqlite_readonly().expect("open sqlite ro");

    let mut stmt = conn
        .prepare("PRAGMA table_info(action_items)")
        .expect("prepare PRAGMA table_info(action_items)");
    let cols: Vec<(String, i64, Option<String>)> = stmt
        .query_map([], |r| Ok((r.get(1)?, r.get(3)?, r.get(4)?)))
        .expect("query table_info")
        .map(|r| r.expect("row"))
        .collect();

    let source_type = cols
        .iter()
        .find(|(name, _, _)| name == "source_type")
        .expect("action_items.source_type column must exist");
    assert_eq!(source_type.1, 1, "source_type must be NOT NULL");
    assert!(
        source_type
            .2
            .as_deref()
            .unwrap_or("")
            .contains("email"),
        "source_type default must contain 'email', got {:?}",
        source_type.2
    );

    let source_id = cols
        .iter()
        .find(|(name, _, _)| name == "source_id")
        .expect("action_items.source_id column must exist");
    assert_eq!(source_id.1, 1, "source_id must be NOT NULL");
}

#[tokio::test]
async fn t2_f03_04_cross_user_email_and_chat_idor_blocked() {
    let llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mail = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    mail.add_inbox_email(fixtures::eml_multipart(
        "colleague@example.com",
        "user_a@example.com",
        "Confidential User A Email",
        "Secret content for User A only",
        None,
        None,
        &[],
    ));

    let inst = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let (admin, _, _) = setup_admin(&inst).await;
    let (_, user_a) =
        create_and_login_user(&admin, inst.base_url(), "user_a_idor", "member", "PassA1234!").await;
    let (_, user_b) =
        create_and_login_user(&admin, inst.base_url(), "user_b_idor", "member", "PassB1234!").await;

    let pid_a = create_mock_provider(&user_a, &llm, "ProviderA", "bge-m3").await;
    let aid_a = create_mock_imap_account(&user_a, &mail, "user_a@example.com", Some(&pid_a)).await;
    trigger_account_sync(&user_a, &aid_a).await;

    let email_a = wait_for_first_email_id(&user_a).await;
    let session_a = create_chat_session(&user_a, "User A Session").await;

    let r1 = user_b
        .get(&format!("/api/emails/{email_a}"))
        .await
        .expect("GET cross-user email");
    assert!(
        r1.status() == StatusCode::FORBIDDEN || r1.status() == StatusCode::NOT_FOUND,
        "expected 403/404 for cross-user email GET, got {}",
        r1.status()
    );

    let r2 = user_b
        .delete(&format!("/api/emails/{email_a}"))
        .await
        .expect("DELETE cross-user email");
    assert!(
        r2.status() == StatusCode::FORBIDDEN || r2.status() == StatusCode::NOT_FOUND,
        "expected 403/404 for cross-user email DELETE, got {}",
        r2.status()
    );

    let r3 = user_b
        .get(&format!("/api/chat/{session_a}"))
        .await
        .expect("GET cross-user chat");
    assert!(
        r3.status() == StatusCode::FORBIDDEN || r3.status() == StatusCode::NOT_FOUND,
        "expected 403/404 for cross-user chat GET, got {}",
        r3.status()
    );

    let r4 = user_b
        .post_json(
            &format!("/api/chat/{session_a}/message"),
            &json!({ "question": "hijack attempt" }),
        )
        .await
        .expect("POST cross-user chat message");
    assert!(
        r4.status() == StatusCode::FORBIDDEN || r4.status() == StatusCode::NOT_FOUND,
        "expected 403/404 for cross-user chat message POST, got {}",
        r4.status()
    );

    assert_eq!(
        user_a
            .get(&format!("/api/emails/{email_a}"))
            .await
            .expect("User A email intact")
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        user_a
            .get(&format!("/api/chat/{session_a}"))
            .await
            .expect("User A chat intact")
            .status(),
        StatusCode::OK
    );
}

#[tokio::test]
async fn t2_f03_05_concurrent_wal_reads_and_writes_no_sqlite_busy() {
    let inst = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let (client, _, _) = setup_admin(&inst).await;

    let mut futs = Vec::with_capacity(20);
    for i in 0..20 {
        let c = client.clone();
        futs.push(tokio::spawn(async move {
            if i % 2 == 0 {
                let resp = c
                    .put_json(
                        "/api/settings",
                        &json!({ "undoSendSeconds": (i % 10) + 1 }),
                    )
                    .await
                    .expect("concurrent PUT /api/settings");
                resp.status()
            } else {
                let resp = c
                    .get("/api/settings")
                    .await
                    .expect("concurrent GET /api/settings");
                resp.status()
            }
        }));
    }

    let results = join_all(futs).await;
    for res in results {
        let status = res.expect("task panicked");
        assert_eq!(
            status,
            StatusCode::OK,
            "concurrent WAL read/write returned {status} instead of 200 OK"
        );
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Feature #4 Tier 2 (5 Tests)
// ─────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn t2_f04_01_query_token_rejected_by_auth_user() {
    let inst = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let (_, _, jwt) = setup_admin(&inst).await;
    let unauth = ApiClient::new_no_cookies(inst.base_url()).expect("no-cookie client");

    let r1 = unauth
        .get(&format!("/api/settings?token={jwt}"))
        .await
        .expect("GET /api/settings?token=...");
    assert_eq!(r1.status(), StatusCode::UNAUTHORIZED);

    let r2 = unauth
        .get(&format!("/api/users?token={jwt}"))
        .await
        .expect("GET /api/users?token=...");
    assert_eq!(r2.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn t2_f04_02_repeat_setup_and_concurrent_setup_race() {
    let inst = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");

    let mut futs = Vec::with_capacity(10);
    for idx in 0..10 {
        let base = inst.base_url().to_string();
        futs.push(tokio::spawn(async move {
            let c = ApiClient::new_no_cookies(&base).expect("client");
            let resp = c
                .post_json(
                    "/api/auth/setup",
                    &json!({
                        "username": format!("admin_{idx}"),
                        "displayName": "Concurrent Admin",
                        "password": "StrongPassword123!"
                    }),
                )
                .await
                .expect("concurrent POST /api/auth/setup");
            resp.status()
        }));
    }

    let statuses: Vec<StatusCode> = join_all(futs)
        .await
        .into_iter()
        .map(|r| r.expect("task join"))
        .collect();

    let ok_count = statuses.iter().filter(|s| s.is_success()).count();
    assert_eq!(
        ok_count, 1,
        "exactly 1 concurrent setup must succeed, got statuses: {:?}",
        statuses
    );
    for st in statuses.iter().filter(|s| !s.is_success()) {
        assert!(
            *st == StatusCode::CONFLICT
                || *st == StatusCode::BAD_REQUEST
                || *st == StatusCode::FORBIDDEN,
            "unexpected failure status on concurrent setup: {st}"
        );
    }

    let repeat = inst
        .client()
        .without_auth()
        .post_json(
            "/api/auth/setup",
            &json!({
                "username": "second_admin",
                "password": "StrongPassword123!"
            }),
        )
        .await
        .expect("sequential repeat setup");
    assert!(
        repeat.status() == StatusCode::CONFLICT
            || repeat.status() == StatusCode::BAD_REQUEST
            || repeat.status() == StatusCode::FORBIDDEN
    );

    let conn = inst.open_sqlite_readonly().expect("open sqlite ro");
    let user_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM users", [], |r| r.get(0))
        .expect("count users");
    assert_eq!(user_count, 1);
}

#[tokio::test]
async fn t2_f04_03_refresh_replay_and_logout_invalidation() {
    let inst = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let mut client = ApiClient::new(inst.base_url()).expect("cookie-enabled client");
    let setup_val = client
        .setup_admin("admin", Some("Admin"), "StrongPass123!")
        .await
        .expect("setup admin");
    let refresh_1 = setup_val["refreshToken"]
        .as_str()
        .expect("refresh_1")
        .to_string();

    let refreshed_val = client.refresh().await.expect("first refresh");
    let refresh_2 = refreshed_val["refreshToken"]
        .as_str()
        .expect("refresh_2")
        .to_string();
    assert_ne!(refresh_1, refresh_2, "refresh token must rotate");

    let replay_resp = inst
        .client()
        .without_auth()
        .post_json("/api/auth/refresh", &json!({ "refreshToken": refresh_1 }))
        .await
        .expect("replay refresh_1");
    assert_eq!(
        replay_resp.status(),
        StatusCode::UNAUTHORIZED,
        "replaying rotated refresh_1 must return 401"
    );

    let logout_resp = client.logout().await.expect("POST /api/auth/logout");
    assert_eq!(logout_resp.status(), StatusCode::OK);
    let set_cookies: Vec<String> = logout_resp
        .headers()
        .get_all(reqwest::header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok().map(|s| s.to_string()))
        .collect();
    let cleared_auth_cookie = set_cookies.iter().any(|c| {
        let lower = c.to_ascii_lowercase();
        (lower.contains("auth_token=") || lower.contains("axiom_auth_token="))
            && (lower.contains("max-age=0") || lower.contains("=;") || lower.contains("expires=thu, 01 jan 1970"))
    });
    assert!(
        cleared_auth_cookie,
        "logout must clear auth cookie via Max-Age=0 or empty value, got {:?}",
        set_cookies
    );

    let post_logout_refresh = inst
        .client()
        .without_auth()
        .post_json("/api/auth/refresh", &json!({ "refreshToken": refresh_2 }))
        .await
        .expect("refresh after logout");
    assert_eq!(
        post_logout_refresh.status(),
        StatusCode::UNAUTHORIZED,
        "refresh_2 after logout must return 401"
    );
}

#[tokio::test]
async fn t2_f04_04_non_admin_rbac_and_sole_admin_delete_guard() {
    let inst = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let (admin, admin_id, _) = setup_admin(&inst).await;
    let (_, member) =
        create_and_login_user(&admin, inst.base_url(), "member_rbac", "member", "MemberPass123!")
            .await;
    let (_, viewer) =
        create_and_login_user(&admin, inst.base_url(), "viewer_rbac", "viewer", "ViewerPass123!")
            .await;

    for (label, c) in [("member", &member), ("viewer", &viewer)] {
        let r_get = c.get("/api/users").await.expect("GET /api/users");
        assert_eq!(
            r_get.status(),
            StatusCode::FORBIDDEN,
            "{label} GET /api/users must return 403"
        );

        let r_post = c
            .post_json(
                "/api/users",
                &json!({
                    "username": format!("bad_{label}"),
                    "role": "member",
                    "password": "Password123!"
                }),
            )
            .await
            .expect("POST /api/users");
        assert_eq!(
            r_post.status(),
            StatusCode::FORBIDDEN,
            "{label} POST /api/users must return 403"
        );

        let r_del = c
            .delete(&format!("/api/users/{admin_id}"))
            .await
            .expect("DELETE /api/users/{admin_id}");
        assert_eq!(
            r_del.status(),
            StatusCode::FORBIDDEN,
            "{label} DELETE /api/users/admin must return 403"
        );
    }

    let r_self_del = admin
        .delete(&format!("/api/users/{admin_id}"))
        .await
        .expect("admin DELETE sole admin");
    assert!(
        r_self_del.status() == StatusCode::BAD_REQUEST
            || r_self_del.status() == StatusCode::FORBIDDEN,
        "deleting sole admin must return 400 or 403, got {}",
        r_self_del.status()
    );
}

#[tokio::test]
async fn t2_f04_05_signed_media_auth_tampered_and_expired_rejected() {
    let llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mail = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    mail.add_inbox_email(fixtures::eml_multipart(
        "sender@example.com",
        "admin@example.com",
        "Signed Media Auth Test",
        "See attachment",
        None,
        None,
        &[EmlAttachment {
            filename: "secret.txt",
            content_type: "text/plain",
            bytes: b"signed-media-secret-bytes",
            content_id: None,
        }],
    ));

    let inst = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let (client, _, _) = setup_admin(&inst).await;
    let pid = create_mock_provider(&client, &llm, "MockLLM", "bge-m3").await;
    let aid = create_mock_imap_account(&client, &mail, "admin@example.com", Some(&pid)).await;
    trigger_account_sync(&client, &aid).await;

    let (_eid, atts) = wait_for_email_with_attachments(&client, 1).await;
    let sha256 = json_str(&atts[0], &["sha256"])
        .expect("sha256")
        .to_string();

    let (su_status, su_val) = client
        .get_json(&format!("/api/attachments/{sha256}/signed-url"))
        .await
        .expect("GET signed-url");
    assert_eq!(su_status, StatusCode::OK);
    let signed_url = json_str(&su_val, &["url"])
        .expect("signed-url response missing url")
        .to_string();

    let query_str = signed_url
        .split_once('?')
        .map(|(_, q)| q)
        .expect("signed_url must contain query string");
    let params: Vec<(String, String)> = query_str
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();

    let unauth = inst.client().without_auth();

    // (a) Missing params -> 400
    let r_missing = unauth
        .get("/api/attachments/download")
        .await
        .expect("GET /api/attachments/download missing params");
    assert_eq!(r_missing.status(), StatusCode::BAD_REQUEST);

    // (b) Tampered sig
    let tampered_sig_q = params
        .iter()
        .map(|(k, v)| {
            if k == "sig" {
                let mut chars: Vec<char> = v.chars().collect();
                if let Some(last) = chars.last_mut() {
                    *last = if *last == '0' { '1' } else { '0' };
                }
                format!("{k}={}", chars.into_iter().collect::<String>())
            } else {
                format!("{k}={v}")
            }
        })
        .collect::<Vec<_>>()
        .join("&");
    let r_tampered = unauth
        .get(&format!("/api/attachments/download?{tampered_sig_q}"))
        .await
        .expect("GET tampered sig");
    assert!(
        r_tampered.status() == StatusCode::FORBIDDEN
            || r_tampered.status() == StatusCode::UNAUTHORIZED,
        "tampered signature must return 403 or 401, got {}",
        r_tampered.status()
    );

    // (c) Expired exp=1000
    let expired_q = params
        .iter()
        .map(|(k, v)| {
            if k == "exp" || k == "expires" {
                format!("{k}=1000")
            } else {
                format!("{k}={v}")
            }
        })
        .collect::<Vec<_>>()
        .join("&");
    let r_expired = unauth
        .get(&format!("/api/attachments/download?{expired_q}"))
        .await
        .expect("GET expired sig");
    assert!(
        r_expired.status() == StatusCode::FORBIDDEN
            || r_expired.status() == StatusCode::UNAUTHORIZED,
        "expired signature must return 403 or 401, got {}",
        r_expired.status()
    );

    // (d) Modified sha256/key
    let mod_sha_q = params
        .iter()
        .map(|(k, v)| {
            if k == "sha256" || k == "key" {
                format!("{k}={}", "f".repeat(64))
            } else {
                format!("{k}={v}")
            }
        })
        .collect::<Vec<_>>()
        .join("&");
    let r_mod_sha = unauth
        .get(&format!("/api/attachments/download?{mod_sha_q}"))
        .await
        .expect("GET modified sha256");
    assert!(
        r_mod_sha.status() == StatusCode::FORBIDDEN
            || r_mod_sha.status() == StatusCode::UNAUTHORIZED
            || r_mod_sha.status() == StatusCode::NOT_FOUND,
        "modified sha256 must never return 200, got {}",
        r_mod_sha.status()
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// Feature #5 Tier 2 (5 Tests)
// ─────────────────────────────────────────────────────────────────────────────

async fn create_and_test_webhook_ssrf(client: &ApiClient, name: &str, url: &str) {
    let create_resp = client
        .post_json(
            "/api/channels",
            &json!({
                "kind": "webhook",
                "name": name,
                "config": { "url": url }
            }),
        )
        .await
        .expect("POST /api/channels");
    let status = create_resp.status();
    if status == StatusCode::FORBIDDEN
        || status == StatusCode::BAD_REQUEST
        || status == StatusCode::UNPROCESSABLE_ENTITY
    {
        return;
    }
    assert!(
        status.is_success(),
        "unexpected status creating SSRF test channel {url}: {status}"
    );
    let body: Value = create_resp.json().await.expect("channel JSON");
    let cid = json_str(&body, &["id"])
        .or_else(|| body.get("channel").and_then(|c| json_str(c, &["id"])))
        .expect("channel id");
    let test_resp = client
        .post_json(&format!("/api/channels/{cid}/test"), &json!({}))
        .await
        .expect("POST /api/channels/{id}/test");
    let ts = test_resp.status();
    assert!(
        ts == StatusCode::FORBIDDEN
            || ts == StatusCode::BAD_REQUEST
            || ts == StatusCode::UNPROCESSABLE_ENTITY,
        "SSRF target {url} must be blocked with 403/400/422 on test, got {ts}"
    );
}

#[tokio::test]
async fn t2_f05_01_ssrf_blocks_loopback_and_cloud_metadata_webhooks() {
    let canary = CanaryHttpServer::start()
        .await
        .expect("start CanaryHttpServer");
    let inst = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let (client, _, _) = setup_admin(&inst).await;

    let targets = [
        canary.url("/pwn"),
        format!("http://[::1]:{}/pwn", canary.port()),
        "http://169.254.169.254/latest/meta-data/".to_string(),
    ];
    for (idx, target) in targets.iter().enumerate() {
        create_and_test_webhook_ssrf(&client, &format!("ssrf_loopback_{idx}"), target).await;
    }

    assert_eq!(
        canary.request_count(),
        0,
        "CanaryHttpServer must receive 0 requests from SSRF-blocked webhooks"
    );
}

#[tokio::test]
async fn t2_f05_02_ssrf_blocks_rfc1918_and_ipv4_mapped_ipv6() {
    let inst = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let (client, _, _) = setup_admin(&inst).await;

    let targets = [
        "http://10.0.0.1/hook",
        "http://172.16.0.1/hook",
        "http://192.168.1.1/hook",
        "http://[::ffff:127.0.0.1]/hook",
    ];
    for (idx, target) in targets.iter().enumerate() {
        create_and_test_webhook_ssrf(&client, &format!("ssrf_rfc1918_{idx}"), target).await;
    }
}

#[tokio::test]
async fn t2_f05_03_ssrf_blocks_non_http_schemes_and_list_unsubscribe() {
    let canary = CanaryHttpServer::start()
        .await
        .expect("start CanaryHttpServer");
    let llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mail = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    let unsub_url = canary.url("/unsub");
    mail.add_inbox_email(fixtures::eml_multipart(
        "newsletter@example.com",
        "admin@example.com",
        "Newsletter SSRF Unsubscribe Test",
        "Click unsubscribe",
        None,
        Some(&unsub_url),
        &[],
    ));

    let inst = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let (client, _, _) = setup_admin(&inst).await;

    for (idx, bad_scheme) in [
        "file:///etc/passwd",
        "gopher://127.0.0.1:6379/_INFO",
    ]
    .iter()
    .enumerate()
    {
        create_and_test_webhook_ssrf(&client, &format!("ssrf_scheme_{idx}"), bad_scheme).await;
    }

    let pid = create_mock_provider(&client, &llm, "MockLLM", "bge-m3").await;
    let aid = create_mock_imap_account(&client, &mail, "admin@example.com", Some(&pid)).await;
    trigger_account_sync(&client, &aid).await;

    let contact_id = poll_until(Duration::from_secs(15), Duration::from_millis(100), || async {
        let (st, val) = client.get_json("/api/contacts").await?;
        if !st.is_success() {
            return Ok(None);
        }
        let arr = val
            .as_array()
            .cloned()
            .or_else(|| json_array(&val, &["contacts", "items"]).cloned())
            .unwrap_or_default();
        for c in arr {
            if json_str(&c, &["emailAddress", "email_address"])
                .is_some_and(|e| e.eq_ignore_ascii_case("newsletter@example.com"))
            {
                if let Some(id) = json_str(&c, &["id"]) {
                    return Ok(Some(id.to_string()));
                }
            }
        }
        Ok(None)
    })
    .await
    .expect("timed out waiting for newsletter contact");

    let unsub_resp = client
        .post_json(&format!("/api/contacts/{contact_id}/unsubscribe"), &json!({}))
        .await
        .expect("POST /api/contacts/{id}/unsubscribe");
    assert!(
        unsub_resp.status() == StatusCode::FORBIDDEN
            || unsub_resp.status() == StatusCode::BAD_REQUEST
            || unsub_resp.status() == StatusCode::UNPROCESSABLE_ENTITY,
        "List-Unsubscribe SSRF target must return 403/400/422, got {}",
        unsub_resp.status()
    );
    assert_eq!(
        canary.request_count(),
        0,
        "CanaryHttpServer must receive 0 requests from List-Unsubscribe SSRF"
    );
}

#[tokio::test]
async fn t2_f05_04_audit_endpoints_reject_unauth_and_non_admin() {
    let inst = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let (admin, _, _) = setup_admin(&inst).await;
    let (_, member) =
        create_and_login_user(&admin, inst.base_url(), "m_audit", "member", "MemberPass123!")
            .await;
    let (_, viewer) =
        create_and_login_user(&admin, inst.base_url(), "v_audit", "viewer", "ViewerPass123!")
            .await;
    let unauth = inst.client().without_auth();

    for path in ["/api/audit/logs", "/api/audit/storage-integrity"] {
        assert_eq!(
            unauth.get(path).await.expect("unauth audit").status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            viewer.get(path).await.expect("viewer audit").status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            member.get(path).await.expect("member audit").status(),
            StatusCode::FORBIDDEN
        );
    }
}

#[tokio::test]
async fn t2_f05_05_audit_logs_never_leak_plaintext_secrets() {
    let inst = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let (admin, _, _) = setup_admin(&inst).await;

    let api_secret = "sk-plaintext-leak-check";
    let tg_secret = "999:tg-secret-leak-check";

    let p_resp = admin
        .post_json(
            "/api/providers",
            &json!({
                "name": "LeakCheckProvider",
                "providerKind": "openai",
                "baseUrl": "https://api.example.com/v1",
                "apiKey": api_secret,
                "chatModel": "gpt-4o-mini",
            }),
        )
        .await
        .expect("POST /api/providers");
    assert!(p_resp.status().is_success());

    let c_resp = admin
        .post_json(
            "/api/channels",
            &json!({
                "kind": "telegram",
                "name": "LeakCheckTG",
                "config": {
                    "botToken": tg_secret,
                    "authorizedChatIds": ["123456"]
                }
            }),
        )
        .await
        .expect("POST /api/channels");
    assert!(c_resp.status().is_success());

    let resp = admin
        .get("/api/audit/logs?limit=200")
        .await
        .expect("GET /api/audit/logs");
    assert_eq!(resp.status(), StatusCode::OK);
    let body_text = resp.text().await.expect("audit logs body");
    assert!(
        !body_text.contains(api_secret),
        "audit logs HTTP response leaked provider API key!"
    );
    assert!(
        !body_text.contains(tg_secret),
        "audit logs HTTP response leaked Telegram bot token!"
    );

    let conn = inst.open_sqlite_readonly().expect("open sqlite ro");
    let mut stmt = conn
        .prepare("SELECT details_json FROM audit_logs")
        .expect("prepare details_json");
    let rows = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .expect("query details_json");
    for row in rows {
        let details = row.expect("details_json row");
        assert!(!details.contains(api_secret), "SQLite audit_logs leaked apiKey");
        assert!(!details.contains(tg_secret), "SQLite audit_logs leaked botToken");
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Feature #6 Tier 2 (5 Tests)
// ─────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn t2_f06_01_ws_unauthenticated_upgrade_rejected() {
    let inst = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let unauth = inst.client().without_auth();
    let err = unauth
        .connect_ws_raw("/api/ws", vec![])
        .await
        .err()
        .expect("unauthenticated WS upgrade must fail");
    assert!(
        matches!(err.status, Some(401) | Some(403)),
        "expected HTTP 401 or 403 on unauth WS upgrade, got {:?}",
        err
    );
}

#[tokio::test]
async fn t2_f06_02_ws_query_token_jwt_rejected() {
    let inst = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let (_, _, jwt) = setup_admin(&inst).await;
    let unauth = inst.client().without_auth();
    let err = unauth
        .connect_ws_raw(&format!("/api/ws?token={jwt}"), vec![])
        .await
        .err()
        .expect("WS upgrade with ?token=jwt must fail");
    assert!(
        matches!(err.status, Some(401) | Some(403)),
        "expected HTTP 401 or 403 on ?token=jwt WS upgrade, got {:?}",
        err
    );
}

#[tokio::test]
async fn t2_f06_03_ws_stream_ticket_single_use_replay_rejected() {
    let inst = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let (client, _, _) = setup_admin(&inst).await;
    let ticket = client
        .create_stream_ticket()
        .await
        .expect("create stream ticket");

    let unauth = inst.client().without_auth();
    let _ws1 = unauth
        .connect_ws_raw(&format!("/api/ws?ticket={ticket}"), vec![])
        .await
        .expect("first WS connection with fresh ticket must succeed");

    let err = unauth
        .connect_ws_raw(&format!("/api/ws?ticket={ticket}"), vec![])
        .await
        .err()
        .expect("replayed stream ticket on second WS connection must be rejected");
    assert!(
        matches!(err.status, Some(401) | Some(403)),
        "expected HTTP 401 or 403 on replayed ticket, got {:?}",
        err
    );
}

#[tokio::test]
async fn t2_f06_04_ws_invalid_or_tampered_ticket_rejected() {
    let inst = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let (client, _, _) = setup_admin(&inst).await;
    let ticket = client
        .create_stream_ticket()
        .await
        .expect("create stream ticket");

    let mut tampered: Vec<char> = ticket.chars().collect();
    if let Some(last) = tampered.last_mut() {
        *last = if *last == 'a' { 'b' } else { 'a' };
    }
    let tampered_str: String = tampered.into_iter().collect();

    let unauth = inst.client().without_auth();
    for bad in [tampered_str.as_str(), "invalid-bogus-ticket"] {
        let err = unauth
            .connect_ws_raw(&format!("/api/ws?ticket={bad}"), vec![])
            .await
            .err()
            .expect("tampered/bogus ticket must be rejected");
        assert!(
            matches!(err.status, Some(401) | Some(403)),
            "expected HTTP 401 or 403 on bad ticket '{bad}', got {:?}",
            err
        );
    }
}

#[tokio::test]
async fn t2_f06_05_ws_cross_user_event_isolation() {
    let llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mail = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    mail.add_inbox_email(fixtures::eml_multipart(
        "partner@example.com",
        "user_a@example.com",
        "WS Isolation Event Subject",
        "Event payload",
        None,
        None,
        &[],
    ));

    let inst = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let (admin, _, _) = setup_admin(&inst).await;
    let (_, user_a) =
        create_and_login_user(&admin, inst.base_url(), "ws_user_a", "member", "PassA1234!").await;
    let (_, user_b) =
        create_and_login_user(&admin, inst.base_url(), "ws_user_b", "member", "PassB1234!").await;

    let mut ws_a = user_a
        .connect_ws_with_ticket()
        .await
        .expect("User A connect WS");
    let mut ws_b = user_b
        .connect_ws_with_ticket()
        .await
        .expect("User B connect WS");

    let pid_a = create_mock_provider(&user_a, &llm, "ProviderA", "bge-m3").await;
    let aid_a = create_mock_imap_account(&user_a, &mail, "user_a@example.com", Some(&pid_a)).await;
    trigger_account_sync(&user_a, &aid_a).await;

    let ev_a = ws_a
        .next_json_timeout(Duration::from_secs(10))
        .await
        .expect("read ws_a")
        .expect("User A must receive at least 1 WS event");
    assert!(
        json_str(&ev_a, &["event"]).is_some(),
        "User A WS frame missing event field: {ev_a}"
    );

    let mut b_frames = Vec::new();
    while let Some(frame) = ws_b
        .next_json_timeout(Duration::from_secs(1))
        .await
        .expect("read ws_b")
    {
        b_frames.push(frame);
    }
    assert!(
        b_frames.is_empty(),
        "User B WS must receive 0 events for User A activity, got {:?}",
        b_frames
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// Feature #7 Tier 2 (5 Tests)
// ─────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn t2_f07_01_i18n_path_traversal_and_invalid_code_rejected() {
    let inst = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let client = inst.client();

    let invalid_codes = [
        "..%2Fetc%2Fpasswd",
        "bad$code",
        "aaaaaaaaaaaaaaaaaaaaaaaaa",
    ];
    for code in invalid_codes {
        let resp = client
            .get(&format!("/api/i18n/packs/{code}"))
            .await
            .expect("GET invalid i18n pack");
        let st = resp.status();
        let body = resp.text().await.expect("read body");
        assert!(
            st == StatusCode::BAD_REQUEST || st == StatusCode::NOT_FOUND,
            "expected 400 or 404 for invalid code '{code}', got {st}"
        );
        assert!(
            !body.contains("root:x:0:0"),
            "i18n pack endpoint leaked host /etc/passwd!"
        );
    }
}

#[tokio::test]
async fn t2_f07_02_i18n_unknown_valid_code_returns_404() {
    let inst = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let (status, val) = inst
        .client()
        .get_json("/api/i18n/packs/xx_nonexistent")
        .await
        .expect("GET unknown i18n pack");
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(
        json_str(&val, &["error"]).is_some_and(|e| !e.is_empty()),
        "expected JSON error field on 404 pack, got {val}"
    );
}

#[tokio::test]
async fn t2_f07_03_settings_invalid_prompts_and_bounds_rejected() {
    let inst = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let (client, _, _) = setup_admin(&inst).await;

    let valid_prompt = "Return JSON with classification and priority for this email.";
    let ok_put = client
        .put_json("/api/settings", &json!({ "prompt:analysis": valid_prompt }))
        .await
        .expect("PUT valid prompt:analysis");
    assert_eq!(ok_put.status(), StatusCode::OK);

    let invalid_patches = [
        json!({ "prompt:analysis": "   " }),
        json!({ "prompt:analysis": "Summarize only without required fields" }),
        json!({ "undoSendSeconds": 999 }),
        json!({ "quietHoursStart": 25 }),
    ];
    for patch in invalid_patches {
        let resp = client
            .put_json("/api/settings", &patch)
            .await
            .expect("PUT invalid settings");
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "expected 400 Bad Request for patch {patch}, got {}",
            resp.status()
        );
    }

    let (st, current) = client.get_json("/api/settings").await.expect("GET settings");
    assert_eq!(st, StatusCode::OK);
    assert_eq!(current["prompt:analysis"].as_str(), Some(valid_prompt));
    assert_eq!(json_u64(&current, &["undoSendSeconds"]), Some(5));
    assert_eq!(json_u64(&current, &["quietHoursStart"]), Some(23));
}

#[tokio::test]
async fn t2_f07_04_settings_unauthenticated_rejected() {
    let inst = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let unauth = inst.client().without_auth();

    let r_get = unauth
        .get("/api/settings")
        .await
        .expect("unauth GET /api/settings");
    assert_eq!(r_get.status(), StatusCode::UNAUTHORIZED);

    let r_put = unauth
        .put_json("/api/settings", &json!({ "theme": "light" }))
        .await
        .expect("unauth PUT /api/settings");
    assert_eq!(r_put.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn t2_f07_05_settings_per_user_isolation() {
    let inst = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let (admin, _, _) = setup_admin(&inst).await;
    let (_, user_a) =
        create_and_login_user(&admin, inst.base_url(), "set_a", "member", "PassA1234!").await;
    let (_, user_b) =
        create_and_login_user(&admin, inst.base_url(), "set_b", "member", "PassB1234!").await;

    let put_a = user_a
        .put_json(
            "/api/settings",
            &json!({ "theme": "colorful", "undoSendSeconds": 15 }),
        )
        .await
        .expect("User A PUT /api/settings");
    assert_eq!(put_a.status(), StatusCode::OK);

    let (st_b, val_b) = user_b
        .get_json("/api/settings")
        .await
        .expect("User B GET /api/settings");
    assert_eq!(st_b, StatusCode::OK);
    assert_eq!(json_str(&val_b, &["theme"]), Some("dark"));
    assert_eq!(json_u64(&val_b, &["undoSendSeconds"]), Some(5));
}

// ─────────────────────────────────────────────────────────────────────────────
// Feature #8 Tier 2 (5 Tests)
// ─────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn t2_f08_01_zip_slip_filenames_sanitized_in_download_all() {
    let llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mail = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    mail.add_inbox_email(fixtures::eml_multipart(
        "attacker@example.com",
        "admin@example.com",
        "Zip-Slip Attachment Test",
        "Malicious attachment names",
        None,
        None,
        &[
            EmlAttachment {
                filename: "../../../../etc/cron.d/pwn",
                content_type: "text/plain",
                bytes: b"pwn1",
                content_id: None,
            },
            EmlAttachment {
                filename: "..\\..\\Windows\\System32\\evil.dll",
                content_type: "application/octet-stream",
                bytes: b"pwn2",
                content_id: None,
            },
        ],
    ));

    let inst = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let (client, _, _) = setup_admin(&inst).await;
    let pid = create_mock_provider(&client, &llm, "MockLLM", "bge-m3").await;
    let aid = create_mock_imap_account(&client, &mail, "admin@example.com", Some(&pid)).await;
    trigger_account_sync(&client, &aid).await;

    let (email_id, _) = wait_for_email_with_attachments(&client, 2).await;
    let (st, _, zip_bytes) = client
        .get_bytes(&format!("/api/emails/{email_id}/attachments/download-all"))
        .await
        .expect("GET download-all");
    assert_eq!(st, StatusCode::OK);

    let mut archive = ZipArchive::new(Cursor::new(zip_bytes)).expect("parse ZIP archive");
    assert_eq!(archive.len(), 2, "expected 2 sanitized entries in ZIP");
    for i in 0..archive.len() {
        let entry = archive.by_index(i).expect("zip entry");
        let name = entry.name();
        assert!(
            !name.contains(".."),
            "ZIP entry '{name}' contains path traversal '..'"
        );
        assert!(
            !name.starts_with('/') && !name.starts_with('\\'),
            "ZIP entry '{name}' has leading slash"
        );
        assert!(
            !name.contains(':'),
            "ZIP entry '{name}' contains drive colon"
        );
        assert!(
            !name.contains('/') && !name.contains('\\'),
            "ZIP entry '{name}' was not sanitized to basename"
        );
    }
}

#[tokio::test]
async fn t2_f08_02_path_traversal_on_attachment_and_signed_download() {
    let llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mail = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    mail.add_inbox_email(fixtures::eml_multipart(
        "sender@example.com",
        "admin@example.com",
        "Path Traversal Attachment Test",
        "Body",
        None,
        None,
        &[EmlAttachment {
            filename: "safe.txt",
            content_type: "text/plain",
            bytes: b"safe-content",
            content_id: None,
        }],
    ));

    let inst = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let (client, _, _) = setup_admin(&inst).await;
    let pid = create_mock_provider(&client, &llm, "MockLLM", "bge-m3").await;
    let aid = create_mock_imap_account(&client, &mail, "admin@example.com", Some(&pid)).await;
    trigger_account_sync(&client, &aid).await;

    let (email_id, _) = wait_for_email_with_attachments(&client, 1).await;
    let unauth = inst.client().without_auth();

    for signed_path in [
        "/api/attachments/download?sha256=../../.master.key&exp=9999999999&sig=00",
        "/api/attachments/download?key=../../.master.key&exp=9999999999&sig=00",
    ] {
        let resp = unauth
            .get(signed_path)
            .await
            .expect("GET traversal signed download");
        assert!(
            matches!(
                resp.status(),
                StatusCode::BAD_REQUEST | StatusCode::FORBIDDEN | StatusCode::NOT_FOUND
            ),
            "expected 400/403/404 for {signed_path}, got {}",
            resp.status()
        );
    }

    let resp_att = client
        .get(&format!(
            "/api/emails/{email_id}/attachments/..%2F..%2Fsqlite.db/download"
        ))
        .await
        .expect("GET traversal email attachment");
    assert!(
        matches!(
            resp_att.status(),
            StatusCode::BAD_REQUEST | StatusCode::FORBIDDEN | StatusCode::NOT_FOUND
        ),
        "expected 400/403/404 for traversal attachment download, got {}",
        resp_att.status()
    );
    let bytes = resp_att.bytes().await.expect("read body");
    assert!(
        !bytes.starts_with(b"SQLite format 3"),
        "attachment traversal leaked sqlite.db!"
    );
}

#[tokio::test]
async fn t2_f08_03_untrusted_html_svg_never_served_inline() {
    let llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mail = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    mail.add_inbox_email(fixtures::eml_multipart(
        "xss@example.com",
        "admin@example.com",
        "Untrusted SVG and HTML Attachment",
        "Check attachments",
        None,
        None,
        &[
            EmlAttachment {
                filename: "xss.svg",
                content_type: "image/svg+xml",
                bytes: b"<svg xmlns=\"http://www.w3.org/2000/svg\"><script>alert(1)</script></svg>",
                content_id: None,
            },
            EmlAttachment {
                filename: "evil.html",
                content_type: "text/html",
                bytes: b"<html><body><script>alert(2)</script></body></html>",
                content_id: None,
            },
        ],
    ));

    let inst = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let (client, _, _) = setup_admin(&inst).await;
    let pid = create_mock_provider(&client, &llm, "MockLLM", "bge-m3").await;
    let aid = create_mock_imap_account(&client, &mail, "admin@example.com", Some(&pid)).await;
    trigger_account_sync(&client, &aid).await;

    let (email_id, atts) = wait_for_email_with_attachments(&client, 2).await;
    let unauth = inst.client().without_auth();

    for att in atts {
        let att_id = json_str(&att, &["id"]).expect("att id");
        let sha = json_str(&att, &["sha256"]).expect("att sha256");

        let (st1, hdr1, _) = client
            .get_bytes(&format!(
                "/api/emails/{email_id}/attachments/{att_id}/download"
            ))
            .await
            .expect("download email attachment");
        assert_eq!(st1, StatusCode::OK);
        let cd1 = hdr1
            .get(reqwest::header::CONTENT_DISPOSITION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        assert!(
            cd1.starts_with("attachment"),
            "email attachment download Content-Disposition must start with 'attachment', got '{cd1}'"
        );

        let (su_st, su_val) = client
            .get_json(&format!("/api/attachments/{sha}/signed-url"))
            .await
            .expect("GET signed-url");
        assert_eq!(su_st, StatusCode::OK);
        let signed_url = json_str(&su_val, &["url"]).expect("signed url");
        let (st2, hdr2, _) = unauth
            .get_bytes(signed_url)
            .await
            .expect("GET signed-url download");
        assert_eq!(st2, StatusCode::OK);
        let cd2 = hdr2
            .get(reqwest::header::CONTENT_DISPOSITION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        assert!(
            cd2.starts_with("attachment"),
            "signed download Content-Disposition must start with 'attachment', got '{cd2}'"
        );
    }
}

#[tokio::test]
async fn t2_f08_04_cross_user_attachment_and_zip_isolation() {
    let llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mail = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    mail.add_inbox_email(fixtures::eml_multipart(
        "sender@example.com",
        "user_a@example.com",
        "Private Attachment Email",
        "Private body",
        None,
        None,
        &[EmlAttachment {
            filename: "private.txt",
            content_type: "text/plain",
            bytes: b"user-a-private-attachment",
            content_id: None,
        }],
    ));

    let inst = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let (admin, _, _) = setup_admin(&inst).await;
    let (_, user_a) =
        create_and_login_user(&admin, inst.base_url(), "att_a", "member", "PassA1234!").await;
    let (_, user_b) =
        create_and_login_user(&admin, inst.base_url(), "att_b", "member", "PassB1234!").await;

    let pid_a = create_mock_provider(&user_a, &llm, "ProviderA", "bge-m3").await;
    let aid_a = create_mock_imap_account(&user_a, &mail, "user_a@example.com", Some(&pid_a)).await;
    trigger_account_sync(&user_a, &aid_a).await;

    let (email_a, atts_a) = wait_for_email_with_attachments(&user_a, 1).await;
    let att_a = json_str(&atts_a[0], &["id"]).expect("att_a id");
    let sha_a = json_str(&atts_a[0], &["sha256"]).expect("sha_a");

    let r1 = user_b
        .get(&format!(
            "/api/emails/{email_a}/attachments/{att_a}/download"
        ))
        .await
        .expect("cross-user attachment download");
    assert!(r1.status() == StatusCode::FORBIDDEN || r1.status() == StatusCode::NOT_FOUND);

    let r2 = user_b
        .get(&format!("/api/emails/{email_a}/attachments/download-all"))
        .await
        .expect("cross-user download-all");
    assert!(r2.status() == StatusCode::FORBIDDEN || r2.status() == StatusCode::NOT_FOUND);

    let r3 = user_b
        .get(&format!("/api/attachments/{sha_a}/signed-url"))
        .await
        .expect("cross-user signed-url");
    assert!(r3.status() == StatusCode::FORBIDDEN || r3.status() == StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn t2_f08_05_zero_attachments_download_all_returns_404() {
    let llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mail = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    mail.add_inbox_email(fixtures::eml_multipart(
        "sender@example.com",
        "admin@example.com",
        "Zero Attachments Email",
        "Plain text only, no attachments",
        None,
        None,
        &[],
    ));

    let inst = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let (client, _, _) = setup_admin(&inst).await;
    let pid = create_mock_provider(&client, &llm, "MockLLM", "bge-m3").await;
    let aid = create_mock_imap_account(&client, &mail, "admin@example.com", Some(&pid)).await;
    trigger_account_sync(&client, &aid).await;

    let email_id = wait_for_first_email_id(&client).await;
    let (status, val) = client
        .get_json(&format!("/api/emails/{email_id}/attachments/download-all"))
        .await
        .expect("GET download-all with zero attachments");
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(
        json_str(&val, &["error"]).is_some(),
        "expected JSON error body on 404 download-all, got {val}"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// Feature #9 Tier 2 (5 Tests)
// ─────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn t2_f09_01_empty_whitespace_text_edit_rejected() {
    let llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mail = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    mail.add_inbox_email(fixtures::eml_multipart(
        "sender@example.com",
        "admin@example.com",
        "Empty Text Edit Test",
        "Body",
        None,
        None,
        &[EmlAttachment {
            filename: "doc.txt",
            content_type: "text/plain",
            bytes: b"Original text",
            content_id: None,
        }],
    ));

    let inst = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let (client, _, _) = setup_admin(&inst).await;
    let pid = create_mock_provider(&client, &llm, "MockLLM", "bge-m3").await;
    let aid = create_mock_imap_account(&client, &mail, "admin@example.com", Some(&pid)).await;
    trigger_account_sync(&client, &aid).await;

    let (_, atts) = wait_for_email_with_attachments(&client, 1).await;
    let sha256 = json_str(&atts[0], &["sha256"]).expect("sha256");
    wait_for_attachment_settled(&client, sha256).await;

    let put_resp = client
        .put_json(
            &format!("/api/attachments/{sha256}/text"),
            &json!({ "text": "   \n\t  " }),
        )
        .await
        .expect("PUT whitespace text");
    assert_eq!(put_resp.status(), StatusCode::BAD_REQUEST);

    let (st, txt_val) = client
        .get_json(&format!("/api/attachments/{sha256}/text"))
        .await
        .expect("GET attachment text");
    assert_eq!(st, StatusCode::OK);
    let extracted = json_str(&txt_val, &["text", "extractedText", "editedText"]).unwrap_or("");
    assert!(
        extracted.contains("Original text"),
        "existing extracted text should be preserved, got '{extracted}'"
    );
}

#[tokio::test]
async fn t2_f09_02_invalid_rotation_payloads_rejected() {
    let llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mail = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    let pdf_bytes = fixtures::pdf_digital(&["Page One Digital Content", "Page Two Digital Content"]);
    mail.add_inbox_email(fixtures::eml_multipart(
        "sender@example.com",
        "admin@example.com",
        "Invalid Rotation Test",
        "Body",
        None,
        None,
        &[EmlAttachment {
            filename: "two_pages.pdf",
            content_type: "application/pdf",
            bytes: &pdf_bytes,
            content_id: None,
        }],
    ));

    let inst = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let (client, _, _) = setup_admin(&inst).await;
    let pid = create_mock_provider(&client, &llm, "MockLLM", "bge-m3").await;
    let aid = create_mock_imap_account(&client, &mail, "admin@example.com", Some(&pid)).await;
    trigger_account_sync(&client, &aid).await;

    let (_, atts) = wait_for_email_with_attachments(&client, 1).await;
    let sha256 = json_str(&atts[0], &["sha256"]).expect("sha256");
    wait_for_attachment_settled(&client, sha256).await;

    for payload in [
        json!({ "rotations": {} }),
        json!({ "rotations": { "999": 90 } }),
        json!({ "rotations": { "1": 45 } }),
    ] {
        let resp = client
            .post_json(&format!("/api/attachments/{sha256}/rotate"), &payload)
            .await
            .expect("POST invalid rotate");
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "expected 400 for rotation payload {payload}, got {}",
            resp.status()
        );
    }
}

#[tokio::test]
async fn t2_f09_03_pages_pagination_clamping_and_non_pdf_error() {
    let llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mail = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    let pdf_bytes = fixtures::pdf_digital(&["Page One Digital Content", "Page Two Digital Content"]);
    mail.add_inbox_email(fixtures::eml_multipart(
        "sender@example.com",
        "admin@example.com",
        "Pages Clamping Test",
        "Body",
        None,
        None,
        &[
            EmlAttachment {
                filename: "two_pages.pdf",
                content_type: "application/pdf",
                bytes: &pdf_bytes,
                content_id: None,
            },
            EmlAttachment {
                filename: "plain.txt",
                content_type: "text/plain",
                bytes: b"Plain text attachment",
                content_id: None,
            },
        ],
    ));

    let inst = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let (client, _, _) = setup_admin(&inst).await;
    let pid = create_mock_provider(&client, &llm, "MockLLM", "bge-m3").await;
    let aid = create_mock_imap_account(&client, &mail, "admin@example.com", Some(&pid)).await;
    trigger_account_sync(&client, &aid).await;

    let (_, atts) = wait_for_email_with_attachments(&client, 2).await;
    let mut pdf_sha = None;
    let mut txt_sha = None;
    for a in &atts {
        let fname = json_str(a, &["originalFilename", "original_filename", "filename"])
            .unwrap_or("");
        let sha = json_str(a, &["sha256"]).expect("sha256").to_string();
        if fname.ends_with(".pdf") {
            pdf_sha = Some(sha);
        } else {
            txt_sha = Some(sha);
        }
    }
    let pdf_sha = pdf_sha.expect("pdf sha");
    let txt_sha = txt_sha.expect("txt sha");
    wait_for_attachment_settled(&client, &pdf_sha).await;
    wait_for_attachment_settled(&client, &txt_sha).await;

    let (st_pdf, val_pdf) = client
        .get_json(&format!("/api/attachments/{pdf_sha}/pages?start=0&end=999"))
        .await
        .expect("GET clamped PDF pages");
    assert_eq!(st_pdf, StatusCode::OK);
    assert_eq!(json_i64(&val_pdf, &["pageCount", "page_count"]), Some(2));
    let pages = json_array(&val_pdf, &["pages"]).expect("pages array");
    assert_eq!(pages.len(), 2);

    let (st_txt, val_txt) = client
        .get_json(&format!("/api/attachments/{txt_sha}/pages"))
        .await
        .expect("GET non-PDF pages");
    assert!(
        matches!(
            st_txt,
            StatusCode::BAD_REQUEST
                | StatusCode::UNPROCESSABLE_ENTITY
                | StatusCode::INTERNAL_SERVER_ERROR
        ),
        "expected error status for non-PDF /pages, got {st_txt}"
    );
    assert!(
        json_str(&val_txt, &["error"]).is_some(),
        "expected JSON error for non-PDF /pages, got {val_txt}"
    );

    let health = client.get("/api/health").await.expect("GET /api/health");
    assert_eq!(health.status(), StatusCode::OK);
}

#[tokio::test]
async fn t2_f09_04_corrupt_pdf_handled_gracefully() {
    let llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mail = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    let corrupt_pdf = fixtures::pdf_corrupt();
    mail.add_inbox_email(fixtures::eml_multipart(
        "sender@example.com",
        "admin@example.com",
        "Corrupt PDF Handling Test",
        "Body",
        None,
        None,
        &[EmlAttachment {
            filename: "broken.pdf",
            content_type: "application/pdf",
            bytes: &corrupt_pdf,
            content_id: None,
        }],
    ));

    let inst = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let (client, _, _) = setup_admin(&inst).await;
    let pid = create_mock_provider(&client, &llm, "MockLLM", "bge-m3").await;
    let aid = create_mock_imap_account(&client, &mail, "admin@example.com", Some(&pid)).await;
    trigger_account_sync(&client, &aid).await;

    let (_, atts) = wait_for_email_with_attachments(&client, 1).await;
    let sha256 = json_str(&atts[0], &["sha256"]).expect("sha256");
    let meta = wait_for_attachment_settled(&client, sha256).await;
    let ocr_status = json_str(&meta, &["ocrStatus", "ocr_status"]).unwrap_or("");
    assert!(
        matches!(ocr_status, "failed" | "skipped" | "requires_review"),
        "expected graceful failure/skip status for corrupt PDF, got '{ocr_status}'"
    );

    let pages_resp = client
        .get(&format!("/api/attachments/{sha256}/pages"))
        .await
        .expect("GET pages on corrupt PDF should not panic server");
    assert!(
        matches!(
            pages_resp.status(),
            StatusCode::OK | StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY
        ),
        "unexpected /pages status: {}",
        pages_resp.status()
    );

    let health = client.get("/api/health").await.expect("GET /api/health");
    assert_eq!(health.status(), StatusCode::OK);
}

#[tokio::test]
async fn t2_f09_05_cross_user_attachment_ops_isolation() {
    let llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mail = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    let pdf_bytes = fixtures::pdf_digital(&["User A Confidential PDF Page"]);
    mail.add_inbox_email(fixtures::eml_multipart(
        "sender@example.com",
        "user_a@example.com",
        "Attachment Ops Isolation",
        "Body",
        None,
        None,
        &[EmlAttachment {
            filename: "secret.pdf",
            content_type: "application/pdf",
            bytes: &pdf_bytes,
            content_id: None,
        }],
    ));

    let inst = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let (admin, _, _) = setup_admin(&inst).await;
    let (_, user_a) =
        create_and_login_user(&admin, inst.base_url(), "attops_a", "member", "PassA1234!").await;
    let (_, user_b) =
        create_and_login_user(&admin, inst.base_url(), "attops_b", "member", "PassB1234!").await;

    let pid_a = create_mock_provider(&user_a, &llm, "ProviderA", "bge-m3").await;
    let aid_a = create_mock_imap_account(&user_a, &mail, "user_a@example.com", Some(&pid_a)).await;
    trigger_account_sync(&user_a, &aid_a).await;

    let (_, atts) = wait_for_email_with_attachments(&user_a, 1).await;
    let sha_a = json_str(&atts[0], &["sha256"]).expect("sha_a");
    wait_for_attachment_settled(&user_a, sha_a).await;

    let r1 = user_b
        .get(&format!("/api/attachments/{sha_a}"))
        .await
        .expect("cross-user GET attachment meta");
    assert!(r1.status() == StatusCode::FORBIDDEN || r1.status() == StatusCode::NOT_FOUND);

    let r2 = user_b
        .get(&format!("/api/attachments/{sha_a}/text"))
        .await
        .expect("cross-user GET attachment text");
    assert!(r2.status() == StatusCode::FORBIDDEN || r2.status() == StatusCode::NOT_FOUND);

    let r3 = user_b
        .put_json(
            &format!("/api/attachments/{sha_a}/text"),
            &json!({ "text": "tampered" }),
        )
        .await
        .expect("cross-user PUT attachment text");
    assert!(r3.status() == StatusCode::FORBIDDEN || r3.status() == StatusCode::NOT_FOUND);

    let r4 = user_b
        .get(&format!("/api/attachments/{sha_a}/pages"))
        .await
        .expect("cross-user GET attachment pages");
    assert!(r4.status() == StatusCode::FORBIDDEN || r4.status() == StatusCode::NOT_FOUND);

    let r5 = user_b
        .post_json(
            &format!("/api/attachments/{sha_a}/rotate"),
            &json!({ "rotations": { "1": 90 } }),
        )
        .await
        .expect("cross-user POST attachment rotate");
    assert!(r5.status() == StatusCode::FORBIDDEN || r5.status() == StatusCode::NOT_FOUND);
}

// ─────────────────────────────────────────────────────────────────────────────
// Feature #10 Tier 2 (5 Tests)
// ─────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn t2_f10_01_missing_or_invalid_provider_fields_rejected() {
    let inst = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let (client, _, _) = setup_admin(&inst).await;

    let invalid_payloads = [
        json!({
            "providerKind": "openai",
            "baseUrl": "http://127.0.0.1:11434/v1",
            "chatModel": "qwen3:8b"
        }),
        json!({
            "name": "   ",
            "providerKind": "openai",
            "baseUrl": "http://127.0.0.1:11434/v1",
            "chatModel": "qwen3:8b"
        }),
        json!({
            "name": "EmptyChatModel",
            "providerKind": "openai",
            "baseUrl": "http://127.0.0.1:11434/v1",
            "chatModel": ""
        }),
        json!({
            "name": "MissingBaseUrl",
            "providerKind": "custom",
            "chatModel": "qwen3:8b"
        }),
        json!({
            "name": "BadKind",
            "providerKind": "unknown_kind",
            "baseUrl": "http://127.0.0.1:11434/v1",
            "chatModel": "qwen3:8b"
        }),
    ];

    for payload in invalid_payloads {
        let resp = client
            .post_json("/api/providers", &payload)
            .await
            .expect("POST invalid provider");
        assert!(
            resp.status() == StatusCode::BAD_REQUEST
                || resp.status() == StatusCode::UNPROCESSABLE_ENTITY,
            "expected 400 or 422 for invalid provider payload {payload}, got {}",
            resp.status()
        );
    }

    for bad_url in ["://invalid", "ftp://127.0.0.1:11434/v1"] {
        let payload = json!({
            "name": "MalformedBaseUrl",
            "providerKind": "custom",
            "baseUrl": bad_url,
            "chatModel": "qwen3:8b"
        });
        let resp = client
            .post_json("/api/providers", &payload)
            .await
            .expect("POST provider with malformed baseUrl");
        assert!(
            matches!(
                resp.status(),
                StatusCode::BAD_REQUEST
                    | StatusCode::FORBIDDEN
                    | StatusCode::UNPROCESSABLE_ENTITY
            ),
            "expected 400/403/422 for malformed baseUrl {bad_url:?}, got {}",
            resp.status()
        );
    }
}

#[tokio::test]
async fn t2_f10_02_cancel_nonexistent_queue_task_returns_404() {
    let inst = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let (client, _, _) = setup_admin(&inst).await;

    let resp = client
        .post_json(
            "/api/ai/queue/nonexistent-task-id/cancel",
            &json!({ "reason": "test" }),
        )
        .await
        .expect("POST cancel nonexistent task");
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn t2_f10_03_high_priority_preempts_background_tasks() {
    let llm = MockLlmServer::start().await.expect("start MockLlmServer");
    llm.set_chat_delay_ms(700);
    let mail = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");

    for idx in 1..=5 {
        mail.add_inbox_email(fixtures::eml_multipart(
            "sender@example.com",
            "admin@example.com",
            &format!("Background Queue Email {idx}"),
            &format!("Background analysis payload {idx}"),
            None,
            None,
            &[],
        ));
    }

    let inst = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let (client, _, _) = setup_admin(&inst).await;
    let pid = create_mock_provider(&client, &llm, "SlowMockLLM", "bge-m3").await;
    let aid = create_mock_imap_account(&client, &mail, "admin@example.com", Some(&pid)).await;
    let sid = create_chat_session(&client, "Preemption Chat").await;

    trigger_account_sync(&client, &aid).await;

    poll_until(Duration::from_secs(10), Duration::from_millis(50), || async {
        Ok((llm.chat_call_count() >= 1).then_some(()))
    })
    .await
    .expect("MockLlmServer should receive first background analysis request");

    let msg_resp = client
        .post_json(
            &format!("/api/chat/{sid}/message"),
            &json!({ "question": "PREEMPT_HIGH_PRIORITY_PING" }),
        )
        .await
        .expect("POST high-priority chat message");
    assert!(msg_resp.status().is_success());
    let msg_val: Value = msg_resp.json().await.expect("chat message JSON");
    let msg_id =
        json_str(&msg_val, &["assistantMsgId", "messageId", "id"]).expect("assistantMsgId");
    let _sse = client.open_chat_sse_stream(msg_id).await;

    let recorded = poll_until(Duration::from_secs(20), Duration::from_millis(100), || async {
        let reqs = llm.recorded_chat_requests();
        let has_chat = reqs
            .iter()
            .any(|r| r.raw.to_string().contains("PREEMPT_HIGH_PRIORITY_PING"));
        if has_chat && reqs.len() >= 6 {
            Ok(Some(reqs))
        } else {
            Ok(None)
        }
    })
    .await
    .expect("timed out waiting for background + high-priority chat requests");

    let chat_idx = recorded
        .iter()
        .position(|r| r.raw.to_string().contains("PREEMPT_HIGH_PRIORITY_PING"))
        .expect("chat request must be recorded");
    assert!(
        chat_idx < recorded.len() - 1,
        "High-priority chat (idx={chat_idx}) must preempt trailing background tasks (total={})",
        recorded.len()
    );
}

#[tokio::test]
async fn t2_f10_04_pull_model_validation_and_upstream_error() {
    let llm = MockLlmServer::start().await.expect("start MockLlmServer");
    llm.set_pull_http_error(Some((500, "model not found".to_string())));

    let inst = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let (client, _, _) = setup_admin(&inst).await;

    let bad_resp = client
        .post_json(
            "/api/providers/pull-model",
            &json!({ "baseUrl": llm.base_url(), "model": "" }),
        )
        .await
        .expect("POST pull-model with empty model");
    assert!(
        bad_resp.status() == StatusCode::BAD_REQUEST
            || bad_resp.status() == StatusCode::UNPROCESSABLE_ENTITY,
        "expected 400/422 for empty model, got {}",
        bad_resp.status()
    );

    let handle = client
        .post_sse(
            "/api/providers/pull-model",
            &json!({ "baseUrl": llm.base_url(), "model": "bad:model" }),
        )
        .await
        .expect("POST pull-model upstream 500");

    if handle.status().is_success() {
        let events = handle.collect_all().await.expect("collect pull-model SSE");
        let saw_error = events.iter().any(|ev| {
            matches!(ev, SseEvent::Error(_))
                && ev.as_json().is_some_and(|v| {
                    json_str(v, &["status"]) == Some("error")
                        && json_str(v, &["message"]).is_some_and(|m| !m.trim().is_empty())
                })
        });
        assert!(
            saw_error,
            "expected SSE error event with status=='error' and non-empty message on upstream Ollama 500, got {:?}",
            events
        );
    } else {
        let st = handle.status();
        assert!(
            st.is_client_error() || st == StatusCode::BAD_GATEWAY,
            "expected 4xx or 502 Bad Gateway when pull-model rejects upstream error, got {st}"
        );
    }

    let health = client.get("/api/health").await.expect("GET /api/health");
    assert_eq!(health.status(), StatusCode::OK);
}

#[tokio::test]
async fn t2_f10_05_cross_user_provider_isolation() {
    let inst = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let (admin, _, _) = setup_admin(&inst).await;
    let (_, user_a) =
        create_and_login_user(&admin, inst.base_url(), "prov_a", "member", "PassA1234!").await;
    let (_, user_b) =
        create_and_login_user(&admin, inst.base_url(), "prov_b", "member", "PassB1234!").await;

    let llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let pid_a = create_mock_provider(&user_a, &llm, "ProviderA", "bge-m3").await;

    let r_put = user_b
        .put_json(
            &format!("/api/providers/{pid_a}"),
            &json!({ "name": "Hijacked" }),
        )
        .await
        .expect("cross-user PUT provider");
    assert!(r_put.status() == StatusCode::FORBIDDEN || r_put.status() == StatusCode::NOT_FOUND);

    let r_del = user_b
        .delete(&format!("/api/providers/{pid_a}"))
        .await
        .expect("cross-user DELETE provider");
    assert!(r_del.status() == StatusCode::FORBIDDEN || r_del.status() == StatusCode::NOT_FOUND);

    let r_test = user_b
        .post_json(&format!("/api/providers/{pid_a}/test"), &json!({}))
        .await
        .expect("cross-user POST provider test");
    assert!(r_test.status() == StatusCode::FORBIDDEN || r_test.status() == StatusCode::NOT_FOUND);

    let r_models = user_b
        .get(&format!("/api/providers/{pid_a}/models"))
        .await
        .expect("cross-user GET provider models");
    assert!(r_models.status() == StatusCode::FORBIDDEN || r_models.status() == StatusCode::NOT_FOUND);
}

// ─────────────────────────────────────────────────────────────────────────────
// Feature #11 Tier 2 (5 Tests)
// ─────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn t2_f11_01_zero_norm_embedding_rejected_no_poison_row() {
    let llm = MockLlmServer::start().await.expect("start MockLlmServer");
    llm.set_embedding_dim(4);
    llm.set_embedding_fault(EmbeddingFault::InjectZeroNorm);

    let mail = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    mail.add_inbox_email(fixtures::eml_multipart(
        "sender@example.com",
        "admin@example.com",
        "Zero Norm Embedding Test",
        "This email text should fail zero-norm embedding validation cleanly.",
        None,
        None,
        &[],
    ));

    let inst = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let (client, _, _) = setup_admin(&inst).await;
    let pid = create_mock_provider(&client, &llm, "ZeroNormLLM", "bge-m3").await;
    let aid = create_mock_imap_account(&client, &mail, "admin@example.com", Some(&pid)).await;
    trigger_account_sync(&client, &aid).await;

    poll_until(Duration::from_secs(15), Duration::from_millis(100), || async {
        if llm.embedding_call_count() < 1 {
            return Ok(None);
        }
        let (st, q) = client.get_json("/api/ai/queue").await?;
        if st.is_success() && json_bool(&q, &["isBusy", "is_busy"]) == Some(false) {
            return Ok(Some(()));
        }
        Ok(None)
    })
    .await
    .expect("timed out waiting for zero-norm embedding attempt");

    let health = client.get("/api/health").await.expect("GET /api/health");
    assert_eq!(health.status(), StatusCode::OK);

    let conn = inst.open_sqlite_readonly().expect("open sqlite ro");
    let zero_rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM rag_chunks WHERE norm = 0.0",
            [],
            |r| r.get(0),
        )
        .expect("query zero norm rows");
    assert_eq!(zero_rows, 0, "zero-norm vector must never be stored");
    let total_rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM rag_chunks", [], |r| r.get(0))
        .expect("count rag_chunks");
    assert_eq!(total_rows, 0, "failed zero-norm embedding must insert 0 rows");
}

#[tokio::test]
async fn t2_f11_02_nan_inf_empty_embedding_rejected() {
    let llm = MockLlmServer::start().await.expect("start MockLlmServer");
    llm.set_embedding_dim(4);
    llm.set_embedding_fault(EmbeddingFault::InjectNaN);

    let mail = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    mail.add_inbox_email(fixtures::eml_multipart(
        "sender@example.com",
        "admin@example.com",
        "NaN Embedding Test",
        "Email 1 body triggering NaN embedding fault",
        None,
        None,
        &[],
    ));

    let inst = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let (client, _, _) = setup_admin(&inst).await;
    let pid = create_mock_provider(&client, &llm, "FaultyLLM", "bge-m3").await;
    let aid = create_mock_imap_account(&client, &mail, "admin@example.com", Some(&pid)).await;
    trigger_account_sync(&client, &aid).await;

    poll_until(Duration::from_secs(15), Duration::from_millis(100), || async {
        if llm.embedding_call_count() < 1 {
            return Ok(None);
        }
        let (st, q) = client.get_json("/api/ai/queue").await?;
        if st.is_success() && json_bool(&q, &["isBusy", "is_busy"]) == Some(false) {
            return Ok(Some(()));
        }
        Ok(None)
    })
    .await
    .expect("timed out waiting for NaN embedding attempt");

    llm.set_embedding_fault(EmbeddingFault::InjectEmpty);
    mail.add_inbox_email(fixtures::eml_multipart(
        "sender@example.com",
        "admin@example.com",
        "Empty Embedding Test",
        "Email 2 body triggering empty embedding fault",
        None,
        None,
        &[],
    ));
    trigger_account_sync(&client, &aid).await;

    poll_until(Duration::from_secs(15), Duration::from_millis(100), || async {
        if llm.embedding_call_count() < 2 {
            return Ok(None);
        }
        let (st, q) = client.get_json("/api/ai/queue").await?;
        if st.is_success() && json_bool(&q, &["isBusy", "is_busy"]) == Some(false) {
            return Ok(Some(()));
        }
        Ok(None)
    })
    .await
    .expect("timed out waiting for empty embedding attempt");

    let health = client.get("/api/health").await.expect("GET /api/health");
    assert_eq!(health.status(), StatusCode::OK);

    let conn = inst.open_sqlite_readonly().expect("open sqlite ro");
    let total_rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM rag_chunks", [], |r| r.get(0))
        .expect("count rag_chunks");
    assert_eq!(
        total_rows, 0,
        "NaN and empty embeddings must insert 0 rows into rag_chunks"
    );
}

#[tokio::test]
async fn t2_f11_03_multi_user_rag_isolation() {
    let llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mail_a = MockImapSmtpServer::start()
        .await
        .expect("start mail_a");
    let mail_b = MockImapSmtpServer::start()
        .await
        .expect("start mail_b");

    mail_a.add_inbox_email(fixtures::eml_multipart(
        "ceo@example.com",
        "rag_a@example.com",
        "Project Titan Secret 9912",
        "Project Titan Secret 9912 CONFIDENTIAL_CODE_XKCD_7741",
        None,
        None,
        &[],
    ));
    mail_b.add_inbox_email(fixtures::eml_multipart(
        "news@example.com",
        "rag_b@example.com",
        "Public Update",
        "Public Update weekly summary",
        None,
        None,
        &[],
    ));

    let inst = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let (admin, _, _) = setup_admin(&inst).await;
    let (_, user_a) =
        create_and_login_user(&admin, inst.base_url(), "rag_user_a", "member", "PassA1234!").await;
    let (_, user_b) =
        create_and_login_user(&admin, inst.base_url(), "rag_user_b", "member", "PassB1234!").await;

    let pid_a = create_mock_provider(&user_a, &llm, "ProvA", "bge-m3").await;
    let aid_a = create_mock_imap_account(&user_a, &mail_a, "rag_a@example.com", Some(&pid_a)).await;
    trigger_account_sync(&user_a, &aid_a).await;

    let pid_b = create_mock_provider(&user_b, &llm, "ProvB", "bge-m3").await;
    let aid_b = create_mock_imap_account(&user_b, &mail_b, "rag_b@example.com", Some(&pid_b)).await;
    trigger_account_sync(&user_b, &aid_b).await;

    wait_for_rag_chunks_count(&inst, 2).await;
    llm.clear_recorded();

    let sid_b = create_chat_session(&user_b, "User B RAG Isolation").await;
    let msg_resp = user_b
        .post_json(
            &format!("/api/chat/{sid_b}/message"),
            &json!({ "question": "Project Titan Secret 9912" }),
        )
        .await
        .expect("User B POST chat message");
    assert!(msg_resp.status().is_success());
    let msg_val: Value = msg_resp.json().await.expect("msg JSON");
    let msg_id =
        json_str(&msg_val, &["assistantMsgId", "messageId", "id"]).expect("assistantMsgId");
    let events = user_b
        .stream_chat_sse(msg_id)
        .await
        .expect("User B stream chat SSE");
    for ev in &events {
        if let Some(j) = ev.as_json() {
            let s = j.to_string();
            assert!(
                !s.contains("CONFIDENTIAL_CODE_XKCD_7741"),
                "User B SSE leaked User A confidential RAG content: {s}"
            );
        }
    }

    for req in llm.recorded_chat_requests() {
        let s = req.raw.to_string();
        assert!(
            !s.contains("CONFIDENTIAL_CODE_XKCD_7741"),
            "User B LLM prompt leaked User A confidential RAG chunk: {s}"
        );
    }
}

#[tokio::test]
async fn t2_f11_04_nfd_input_normalized_to_nfc_before_storage_and_embedding() {
    let llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mail = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    mail.add_inbox_email(fixtures::eml_multipart(
        "sender@example.com",
        "admin@example.com",
        "NFD Turkish Normalization Test",
        fixtures::TURKISH_NFD_TEXT,
        None,
        None,
        &[],
    ));

    let inst = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let (client, _, _) = setup_admin(&inst).await;
    let pid = create_mock_provider(&client, &llm, "MockLLM", "bge-m3").await;
    let aid = create_mock_imap_account(&client, &mail, "admin@example.com", Some(&pid)).await;
    trigger_account_sync(&client, &aid).await;

    wait_for_rag_chunks_count(&inst, 1).await;

    let conn = inst.open_sqlite_readonly().expect("open sqlite ro");
    let stored: String = conn
        .query_row(
            "SELECT content_text FROM rag_chunks LIMIT 1",
            [],
            |r| r.get(0),
        )
        .expect("read content_text");
    assert!(
        is_nfc(&stored),
        "rag_chunks.content_text must be NFC-normalized, got '{stored}'"
    );
    assert!(
        stored.contains("İstanbul") && stored.contains("üniversite"),
        "expected NFC Turkish words in content_text, got '{stored}'"
    );
    assert!(
        !stored.contains('\u{0307}') && !stored.contains('\u{0308}'),
        "decomposed combining marks must not remain in content_text"
    );

    let emb_reqs = llm.recorded_embedding_requests();
    assert!(!emb_reqs.is_empty(), "expected recorded embedding request");
    let joined_emb: String = emb_reqs
        .iter()
        .map(|v| v.to_string())
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        joined_emb.contains("İstanbul") && joined_emb.contains("üniversite"),
        "embedding payload must contain NFC-normalized Turkish text, got '{joined_emb}'"
    );
}

#[tokio::test]
async fn t2_f11_05_fts5_special_chars_do_not_cause_syntax_500() {
    let llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mail = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    mail.add_inbox_email(fixtures::eml_multipart(
        "sender@example.com",
        "admin@example.com",
        "FTS5 Special Chars Safety",
        "hello unclosed foobar reference document",
        None,
        None,
        &[],
    ));

    let inst = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let (client, _, _) = setup_admin(&inst).await;
    let pid = create_mock_provider(&client, &llm, "MockLLM", "bge-m3").await;
    let aid = create_mock_imap_account(&client, &mail, "admin@example.com", Some(&pid)).await;
    trigger_account_sync(&client, &aid).await;
    wait_for_rag_chunks_count(&inst, 1).await;

    let search_resp = client
        .get("/api/emails?search=hello%20%22unclosed%20foo*bar")
        .await
        .expect("GET /api/emails with special FTS5 chars");
    assert!(
        search_resp.status().is_success(),
        "GET /api/emails?search=... must return 2xx (no FTS5 syntax 500), got {}",
        search_resp.status()
    );

    let sid = create_chat_session(&client, "FTS5 Special Chars Chat").await;
    let msg_resp = client
        .post_json(
            &format!("/api/chat/{sid}/message"),
            &json!({ "question": "hello \"unclosed foo*bar AND OR NOT a:b:c" }),
        )
        .await
        .expect("POST chat message with FTS5 special chars");
    assert!(
        msg_resp.status().is_success(),
        "POST chat message with special FTS5 chars returned {}",
        msg_resp.status()
    );
    let msg_val: Value = msg_resp.json().await.expect("msg JSON");
    let msg_id =
        json_str(&msg_val, &["assistantMsgId", "messageId", "id"]).expect("assistantMsgId");
    let events = client
        .stream_chat_sse(msg_id)
        .await
        .expect("stream chat SSE with FTS5 special chars");
    assert!(
        !events.is_empty(),
        "expected SSE events to complete cleanly without FTS5 500"
    );

    let health = client.get("/api/health").await.expect("GET /api/health");
    assert_eq!(health.status(), StatusCode::OK);
}
