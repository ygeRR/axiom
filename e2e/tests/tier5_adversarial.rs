use std::io::Cursor;
use std::sync::Arc;
use std::time::Duration;

use axum::http::{header, HeaderValue, StatusCode as AxumStatus};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::Router;
use axiom_e2e::fixtures::{self, EmlAttachment};
use axiom_e2e::harness::{
    json_array, json_bool, json_i64, json_str, poll_until, ApiClient, AxiomInstance,
    AxiomLaunchConfig, SseEvent,
};
use axiom_e2e::mocks::cdp::MockCdpServer;
use axiom_e2e::mocks::imap_smtp::MockImapSmtpServer;
use axiom_e2e::mocks::llm::{MockLlmServer, MockToolCall, ScriptedChatTurn};
use axiom_e2e::mocks::oauth_mail::{
    MockGraphAttachment, MockGraphDeltaItem, MockGraphMessage, MockOAuthMailServer,
};
use axiom_e2e::mocks::telegram_webhook::MockTelegramWebhookServer;
use axiom_e2e::mocks::{CanaryHttpServer, MockServer};
use calamine::{open_workbook_from_rs, Data, Reader as _, Xlsx};
use futures_util::future::join_all;
use lopdf::Document as LoDocument;
use reqwest::StatusCode;
use serde_json::{json, Value};
use tokio::net::TcpListener;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

async fn setup_admin(inst: &AxiomInstance) -> (ApiClient, String) {
    let mut client = inst.client();
    let resp = client
        .setup_admin("admin", Some("Admin User"), "StrongPass123!")
        .await
        .expect("POST /api/auth/setup failed");
    let uid = resp["user"]["id"]
        .as_str()
        .expect("setup missing user.id")
        .to_string();
    (client, uid)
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
        .expect("POST /api/users");
    assert!(
        resp.status().is_success(),
        "create user status={}",
        resp.status()
    );
    let created: Value = resp.json().await.expect("user json");
    let uid = json_str(&created, &["id"]).expect("user id").to_string();
    let mut c = ApiClient::new(base_url).expect("ApiClient");
    c.login(username, password).await.expect("login user");
    (uid, c)
}

async fn create_mock_provider(client: &ApiClient, llm: &MockLlmServer, name: &str) -> String {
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
                "embeddingModel": "bge-m3",
                "isDefault": true,
            }),
        )
        .await
        .expect("POST /api/providers");
    assert!(
        resp.status().is_success(),
        "provider status={}",
        resp.status()
    );
    let val: Value = resp.json().await.expect("provider json");
    json_str(&val, &["id"]).expect("provider id").to_string()
}

async fn create_mock_imap_account(
    client: &ApiClient,
    mail: &MockImapSmtpServer,
    email_addr: &str,
    provider_id: Option<&str>,
) -> String {
    let mut payload = json!({
        "providerType": "imap",
        "emailAddress": email_addr,
        "displayName": "Tier5 IMAP",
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
    if let Some(pid) = provider_id {
        payload["llmProviderId"] = Value::String(pid.to_string());
    }
    let resp = client
        .post_json("/api/accounts", &payload)
        .await
        .expect("POST /api/accounts");
    assert!(
        resp.status().is_success(),
        "account status={}",
        resp.status()
    );
    let val: Value = resp.json().await.expect("account json");
    json_str(&val, &["id"]).expect("account id").to_string()
}

async fn sync_and_wait_attachment_sha(
    client: &ApiClient,
    account_id: &str,
) -> (String, String) {
    let sync = client
        .post_json(&format!("/api/accounts/{account_id}/sync"), &json!({}))
        .await
        .expect("POST sync");
    assert!(sync.status().is_success());

    poll_until(Duration::from_secs(15), Duration::from_millis(100), || async {
        let (st, list) = client
            .get_json(&format!("/api/emails?accountId={account_id}&limit=10"))
            .await?;
        if !st.is_success() {
            return Ok(None);
        }
        let emails = list
            .as_array()
            .cloned()
            .or_else(|| json_array(&list, &["emails", "items"]).cloned())
            .unwrap_or_default();
        if emails.is_empty() {
            return Ok(None);
        }
        let eid = json_str(&emails[0], &["id"]).unwrap_or("").to_string();
        let (dst, detail) = client.get_json(&format!("/api/emails/{eid}")).await?;
        if !dst.is_success() {
            return Ok(None);
        }
        let atts = json_array(&detail, &["attachments"])
            .cloned()
            .unwrap_or_default();
        if let Some(att) = atts.first() {
            if let Some(sha) = json_str(att, &["sha256"]) {
                return Ok(Some((eid, sha.to_string())));
            }
        }
        Ok(None)
    })
    .await
    .expect("timed out waiting for synced attachment")
}

async fn t5_create_session(client: &ApiClient, title: &str) -> String {
    let resp = client
        .post_json("/api/chat", &json!({ "title": title }))
        .await
        .expect("POST /api/chat");
    assert!(resp.status().is_success());
    let v: Value = resp.json().await.expect("session json");
    json_str(&v, &["id"]).expect("session id").to_string()
}

async fn t5_send_message(client: &ApiClient, sid: &str, question: &str) -> (String, String) {
    let resp = client
        .post_json(
            &format!("/api/chat/{sid}/message"),
            &json!({ "question": question }),
        )
        .await
        .expect("POST /api/chat/{sid}/message");
    assert!(resp.status().is_success());
    let v: Value = resp.json().await.expect("msg json");
    (
        json_str(&v, &["userMsgId", "userMessageId"])
            .unwrap_or("")
            .to_string(),
        json_str(&v, &["assistantMsgId", "assistantMessageId"])
            .expect("assistantMsgId")
            .to_string(),
    )
}

fn urlencoding_lite(s: &str) -> String {
    let mut out = String::new();
    for b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' => out.push(*b as char),
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

// ── T5-01: Concurrent Refresh-Token Rotation Race ──────────────────────────

#[tokio::test]
async fn t5_01_concurrent_refresh_rotation_exactly_one_wins() {
    let inst = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let mut client = inst.client();
    let setup = client
        .setup_admin("admin", Some("Admin"), "StrongPass123!")
        .await
        .expect("setup_admin");
    let refresh_tok = setup["refreshToken"]
        .as_str()
        .expect("refreshToken")
        .to_string();

    let barrier = Arc::new(tokio::sync::Barrier::new(10));
    let mut futs = Vec::with_capacity(10);
    for _ in 0..10 {
        let base = inst.base_url().to_string();
        let rt = refresh_tok.clone();
        let b = Arc::clone(&barrier);
        futs.push(tokio::spawn(async move {
            let c = ApiClient::new_no_cookies(&base).expect("client");
            b.wait().await;
            let resp = c
                .post_json("/api/auth/refresh", &json!({ "refreshToken": rt }))
                .await
                .expect("POST /api/auth/refresh");
            let status = resp.status();
            let body: Value = resp.json().await.unwrap_or(Value::Null);
            (status, body)
        }));
    }

    let results: Vec<(StatusCode, Value)> = join_all(futs)
        .await
        .into_iter()
        .map(|r| r.expect("join"))
        .collect();

    let winners: Vec<&Value> = results
        .iter()
        .filter(|(s, _)| *s == StatusCode::OK)
        .map(|(_, b)| b)
        .collect();
    assert_eq!(
        winners.len(),
        1,
        "strictly 1 concurrent refresh must succeed, got statuses: {:?}",
        results.iter().map(|(s, _)| *s).collect::<Vec<_>>()
    );
    for (st, _) in results.iter().filter(|(s, _)| *s != StatusCode::OK) {
        assert_eq!(
            *st,
            StatusCode::UNAUTHORIZED,
            "losing concurrent refreshes must return 401 (no 500/SQLITE_BUSY), got {st}"
        );
    }

    let rotated = winners[0]["refreshToken"]
        .as_str()
        .expect("winner refreshToken")
        .to_string();
    assert_ne!(rotated, refresh_tok);

    let old_replay = inst
        .client()
        .without_auth()
        .post_json("/api/auth/refresh", &json!({ "refreshToken": refresh_tok }))
        .await
        .expect("replay old refresh");
    assert_eq!(old_replay.status(), StatusCode::UNAUTHORIZED);

    let rotated_ok = inst
        .client()
        .without_auth()
        .post_json("/api/auth/refresh", &json!({ "refreshToken": rotated }))
        .await
        .expect("use winning rotated refresh");
    assert_eq!(rotated_ok.status(), StatusCode::OK);
}

// ── T5-02: Stream Ticket Session Revocation & Concurrent WS Ticket Replay ───

#[tokio::test]
async fn t5_02_stream_ticket_session_revocation_and_concurrent_ws_race() {
    let inst = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let (mut client, _) = setup_admin(&inst).await;

    let revoked_ticket = client.create_stream_ticket().await.expect("stream-ticket");
    let logout_resp = client.logout().await.expect("logout");
    assert_eq!(logout_resp.status(), StatusCode::OK);

    let unauth = inst.client().without_auth();
    let ws_err = unauth
        .connect_ws_raw(&format!("/api/ws?ticket={revoked_ticket}"), vec![])
        .await
        .err()
        .expect("stream ticket from revoked session must be rejected on WS");
    assert!(
        matches!(ws_err.status, Some(401) | Some(403)),
        "expected 401/403 after session revocation, got {:?}",
        ws_err
    );

    client
        .login("admin", "StrongPass123!")
        .await
        .expect("re-login");
    let live_ticket = client.create_stream_ticket().await.expect("stream-ticket");
    let barrier = Arc::new(tokio::sync::Barrier::new(8));
    let mut ws_futs = Vec::with_capacity(8);
    for _ in 0..8 {
        let base = inst.base_url().to_string();
        let t = live_ticket.clone();
        let b = Arc::clone(&barrier);
        ws_futs.push(tokio::spawn(async move {
            let c = ApiClient::new_no_cookies(&base).expect("c");
            b.wait().await;
            c.connect_ws_raw(&format!("/api/ws?ticket={t}"), vec![]).await
        }));
    }
    let ws_outcomes = join_all(ws_futs).await;
    let ok_ws = ws_outcomes
        .iter()
        .filter(|r| r.as_ref().is_ok_and(|res| res.is_ok()))
        .count();
    assert_eq!(
        ok_ws, 1,
        "exactly 1 concurrent WS handshake may consume a stream ticket"
    );
}

// ── T5-03: Change-Password Must Revoke Other Active Sessions (G5) ──────────

#[tokio::test]
async fn t5_03_change_password_revokes_other_active_sessions() {
    let inst = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let (client_a, _) = setup_admin(&inst).await;

    let mut client_b = ApiClient::new_with_user_agent(inst.base_url(), "DeviceB/1.0")
        .expect("client_b");
    client_b
        .login("admin", "StrongPass123!")
        .await
        .expect("login device B");
    let refresh_b = client_b.refresh_token().expect("refresh_b").to_string();

    let bad_old = client_a
        .post_json(
            "/api/auth/change-password",
            &json!({ "oldPassword": "WrongPassword!", "newPassword": "NewStrongPass99!" }),
        )
        .await
        .expect("change-password wrong old");
    assert_eq!(bad_old.status(), StatusCode::UNAUTHORIZED);

    let short_new = client_a
        .post_json(
            "/api/auth/change-password",
            &json!({ "oldPassword": "StrongPass123!", "newPassword": "short" }),
        )
        .await
        .expect("change-password short");
    assert_eq!(short_new.status(), StatusCode::BAD_REQUEST);

    let ok_chg = client_a
        .post_json(
            "/api/auth/change-password",
            &json!({ "oldPassword": "StrongPass123!", "newPassword": "NewStrongPass99!" }),
        )
        .await
        .expect("change-password ok");
    assert_eq!(ok_chg.status(), StatusCode::OK);

    let dev_b_settings = client_b
        .get("/api/settings")
        .await
        .expect("Device B GET /api/settings");
    assert_eq!(
        dev_b_settings.status(),
        StatusCode::UNAUTHORIZED,
        "Device B session must be revoked after password change"
    );
    let dev_b_refresh = inst
        .client()
        .without_auth()
        .post_json("/api/auth/refresh", &json!({ "refreshToken": refresh_b }))
        .await
        .expect("Device B refresh");
    assert_eq!(dev_b_refresh.status(), StatusCode::UNAUTHORIZED);
}

// ── T5-04: SSRF Obfuscated IPs, OAuth/OWA Base-URL & AI Redirect Bypass (G2/G3)

#[tokio::test]
async fn t5_04_ssrf_obfuscated_ips_oauth_urls_and_provider_redirects_blocked() {
    let canary = CanaryHttpServer::start().await.expect("canary");

    let target_redirect = canary.url("/redirected-secret");
    let redir_router = Router::new().route(
        "/v1/models",
        get({
            let loc = target_redirect.clone();
            move || {
                let loc = loc.clone();
                async move {
                    (
                        AxumStatus::FOUND,
                        [(header::LOCATION, HeaderValue::from_str(&loc).unwrap())],
                        "redirect",
                    )
                        .into_response()
                }
            }
        }),
    );
    let redirector = MockServer::serve_axum(redir_router)
        .await
        .expect("redirector");

    let inst = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let (admin, _) = setup_admin(&inst).await;
    let (_, member) =
        create_and_login_user(&admin, inst.base_url(), "ssrf_member", "member", "MemberPass123!")
            .await;

    // 1. Obfuscated IP & hostname SSRF vectors via webhook test
    let obfuscated = [
        format!("http://2130706433:{}/pwn", canary.port()),
        format!("http://0x7f000001:{}/pwn", canary.port()),
        format!("http://0177.0.0.1:{}/pwn", canary.port()),
        format!("http://0.0.0.0:{}/pwn", canary.port()),
        "http://100.64.0.1/cgnat".to_string(),
        format!("http://localhost.:{}/pwn", canary.port()),
        format!("http://[::ffff:0:127.0.0.1]:{}/pwn", canary.port()),
    ];
    for (idx, url) in obfuscated.iter().enumerate() {
        let cr = admin
            .post_json(
                "/api/channels",
                &json!({ "kind": "webhook", "name": format!("obf_{idx}"), "config": { "url": url } }),
            )
            .await
            .expect("POST /api/channels");
        if cr.status().is_success() {
            let v: Value = cr.json().await.expect("channel json");
            let cid = json_str(&v, &["id"]).expect("cid");
            let tr = admin
                .post_json(&format!("/api/channels/{cid}/test"), &json!({}))
                .await
                .expect("test webhook");
            assert!(
                matches!(
                    tr.status(),
                    StatusCode::FORBIDDEN | StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY
                ),
                "obfuscated SSRF vector {url} must be blocked, got {}",
                tr.status()
            );
        }
    }

    // 2. OAuth / Graph / Gmail / OWA base URL SSRF vectors (G2)
    let ms_resp = member
        .post_json(
            "/api/accounts/auth/microsoft-device-code",
            &json!({ "oauthBaseUrl": canary.base_url() }),
        )
        .await
        .expect("ms device-code ssrf");
    assert!(
        matches!(ms_resp.status(), StatusCode::FORBIDDEN | StatusCode::BAD_REQUEST),
        "MS OAuth baseUrl SSRF must be blocked, got {}",
        ms_resp.status()
    );

    let gmail_resp = member
        .post_json(
            "/api/accounts/auth/gmail-exchange",
            &json!({ "code": "abc", "oauthBaseUrl": canary.base_url(), "apiBaseUrl": canary.base_url() }),
        )
        .await
        .expect("gmail exchange ssrf");
    assert!(
        matches!(gmail_resp.status(), StatusCode::FORBIDDEN | StatusCode::BAD_REQUEST),
        "Gmail OAuth baseUrl SSRF must be blocked, got {}",
        gmail_resp.status()
    );

    let owa_acc = member
        .post_json(
            "/api/accounts",
            &json!({
                "providerType": "owa_cdp",
                "emailAddress": "owa-ssrf@example.com",
                "credentials": { "owaUrl": "https://outlook.office.com/mail/" }
            }),
        )
        .await
        .expect("create owa acc");
    assert_eq!(owa_acc.status(), StatusCode::CREATED);
    let owa_val: Value = owa_acc.json().await.expect("owa acc json");
    let owa_id = json_str(&owa_val, &["id"]).expect("owa_id");

    let owa_resp = member
        .post_json(
            &format!("/api/accounts/{owa_id}/owa-login"),
            &json!({ "cdpUrl": canary.base_url() }),
        )
        .await
        .expect("owa cdpUrl ssrf");
    assert!(
        matches!(owa_resp.status(), StatusCode::FORBIDDEN | StatusCode::BAD_REQUEST),
        "OWA cdpUrl SSRF must be blocked, got {}",
        owa_resp.status()
    );

    // 3. Provider HTTP 302 redirect probe (G3)
    let _ = member
        .post_json(
            "/api/providers/discover-models",
            &json!({ "baseUrl": format!("{}/v1", redirector.base_url()), "providerKind": "openai" }),
        )
        .await
        .expect("discover-models redirect");

    assert_eq!(
        canary.request_count(),
        0,
        "CanaryHttpServer must receive 0 requests from obfuscated SSRF, OAuth URLs, or redirects; got {:?}",
        canary.requests()
    );
}

// ── T5-05: Concurrent Outbound Undo-Cancel vs Worker Pickup Race ───────────

#[tokio::test]
async fn t5_05_concurrent_outbound_undo_cancel_vs_worker_pickup() {
    let mail = MockImapSmtpServer::start().await.expect("mock smtp");
    let inst = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let (client, _) = setup_admin(&inst).await;

    let set_resp = client
        .put_json("/api/settings", &json!({ "undoSendSeconds": 1 }))
        .await
        .expect("PUT /api/settings");
    assert_eq!(set_resp.status(), StatusCode::OK);

    let acc_id = create_mock_imap_account(&client, &mail, "race@example.com", None).await;

    let mut cancelled_count = 0usize;
    let mut sent_count = 0usize;

    for round in 0..5 {
        let send_resp = client
            .post_json(
                "/api/compose/send",
                &json!({
                    "accountId": acc_id,
                    "to": [{ "address": format!("target_{round}@example.com") }],
                    "subject": format!("Race Round {round}"),
                    "bodyMarkdown": "Race test body",
                }),
            )
            .await
            .expect("compose/send");
        assert!(send_resp.status().is_success());
        let sv: Value = send_resp.json().await.expect("send json");
        let pid = json_str(&sv, &["pendingId", "id"])
            .expect("pid")
            .to_string();

        tokio::time::sleep(Duration::from_millis(850 + (round as u64) * 50)).await;

        let cancel_resp = client
            .post_json(&format!("/api/compose/cancel/{pid}"), &json!({}))
            .await
            .expect("POST cancel");
        assert!(
            matches!(cancel_resp.status(), StatusCode::OK | StatusCode::CONFLICT),
            "unexpected status racing cancel: {}",
            cancel_resp.status()
        );
        if cancel_resp.status() == StatusCode::OK {
            cancelled_count += 1;
        } else {
            sent_count += 1;
        }
    }

    tokio::time::sleep(Duration::from_secs(2)).await;

    let smtp_msgs = mail.captured_smtp();
    assert_eq!(
        smtp_msgs.len(),
        sent_count,
        "SMTP deliveries ({}) must match non-cancelled sends ({sent_count}); cancelled={cancelled_count}",
        smtp_msgs.len()
    );

    let conn = inst.open_sqlite_readonly().expect("ro sqlite");
    let mut stmt = conn
        .prepare("SELECT status FROM outbound_queue")
        .expect("prepare");
    let statuses: Vec<String> = stmt
        .query_map([], |r| r.get(0))
        .expect("query")
        .map(|r| r.expect("row"))
        .collect();
    assert_eq!(statuses.len(), 5);
    assert_eq!(
        statuses.iter().filter(|s| s.as_str() == "sent").count(),
        sent_count
    );
    assert_eq!(
        statuses.iter().filter(|s| s.as_str() == "cancelled").count(),
        cancelled_count
    );
}

// ── T5-06: Cross-Tenant Shared CAS Mutation & Inline XML XSS (G1, G6) ──────

#[tokio::test]
async fn t5_06_shared_cas_blob_cross_tenant_isolation_and_inline_xml_xss() {
    let llm = MockLlmServer::start().await.expect("llm");
    let mail_a = MockImapSmtpServer::start().await.expect("mail_a");
    let mail_b = MockImapSmtpServer::start().await.expect("mail_b");

    let shared_xml = br#"<?xml version="1.0"?><doc xmlns:h="http://www.w3.org/1999/xhtml"><h:script>alert('xss')</h:script>Shared Invoice 2026</doc>"#;
    mail_a.add_inbox_email(fixtures::eml_multipart(
        "vendor@example.com",
        "tenant_a@example.com",
        "Shared XML Tenant A",
        "See attached XML",
        None,
        None,
        &[EmlAttachment {
            filename: "invoice.xml",
            content_type: "application/xml",
            bytes: shared_xml,
            content_id: None,
        }],
    ));
    mail_b.add_inbox_email(fixtures::eml_multipart(
        "vendor@example.com",
        "tenant_b@example.com",
        "Shared XML Tenant B",
        "See attached XML",
        None,
        None,
        &[EmlAttachment {
            filename: "invoice.xml",
            content_type: "application/xml",
            bytes: shared_xml,
            content_id: None,
        }],
    ));

    let inst = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let (admin, _) = setup_admin(&inst).await;
    let (_, user_a) =
        create_and_login_user(&admin, inst.base_url(), "cas_a", "member", "PassA1234!").await;
    let (_, user_b) =
        create_and_login_user(&admin, inst.base_url(), "cas_b", "member", "PassB1234!").await;

    let pid_a = create_mock_provider(&user_a, &llm, "ProvA").await;
    let pid_b = create_mock_provider(&user_b, &llm, "ProvB").await;
    let aid_a =
        create_mock_imap_account(&user_a, &mail_a, "tenant_a@example.com", Some(&pid_a)).await;
    let aid_b =
        create_mock_imap_account(&user_b, &mail_b, "tenant_b@example.com", Some(&pid_b)).await;

    let (_eid_a, sha_a) = sync_and_wait_attachment_sha(&user_a, &aid_a).await;
    let (_eid_b, sha_b) = sync_and_wait_attachment_sha(&user_b, &aid_b).await;
    assert_eq!(sha_a, sha_b, "identical bytes must share CAS SHA-256");

    // (a) Inline XML XSS check (G6)
    let (su_st, su_val) = user_a
        .get_json(&format!("/api/attachments/{sha_a}/signed-url"))
        .await
        .expect("signed-url");
    assert_eq!(su_st, StatusCode::OK);
    let signed_url = json_str(&su_val, &["url"]).expect("url");
    let (dl_st, dl_hdr, _) = inst
        .client()
        .without_auth()
        .get_bytes(&format!("{signed_url}&inline=1"))
        .await
        .expect("GET signed download inline=1");
    assert_eq!(dl_st, StatusCode::OK);
    let cd = dl_hdr
        .get(reqwest::header::CONTENT_DISPOSITION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    assert!(
        cd.starts_with("attachment"),
        "application/xml must never be served inline (XSS), got Content-Disposition={cd}"
    );

    // (b) Cross-tenant CAS edited_text isolation (G1)
    let put_a = user_a
        .put_json(
            &format!("/api/attachments/{sha_a}/text"),
            &json!({ "editedText": "USER_A_PRIVATE_OVERRIDE_999", "dismissAnomaly": true }),
        )
        .await
        .expect("User A PUT attachment text");
    assert_eq!(put_a.status(), StatusCode::OK);

    let (tb_st, tb_val) = user_b
        .get_json(&format!("/api/attachments/{sha_b}/text"))
        .await
        .expect("User B GET attachment text");
    assert_eq!(tb_st, StatusCode::OK);
    let b_text = json_str(&tb_val, &["editedText", "text"]).unwrap_or("");
    assert!(
        !b_text.contains("USER_A_PRIVATE_OVERRIDE_999"),
        "User A's attachment text edit leaked across tenants into User B's view!"
    );
}

// ── T5-07: Clearable Fields & Gmail State Validation (G8, G9) ──────────────

#[tokio::test]
async fn t5_07_clear_account_provider_template_shortcut_and_gmail_state() {
    let llm = MockLlmServer::start().await.expect("llm");
    let mail = MockImapSmtpServer::start().await.expect("mail");
    let inst = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let (client, _) = setup_admin(&inst).await;
    let (_, member) =
        create_and_login_user(&client, inst.base_url(), "oauth_m", "member", "MemberPass123!")
            .await;

    let pid = create_mock_provider(&client, &llm, "ClearTestProv").await;
    let aid = create_mock_imap_account(&client, &mail, "clear@example.com", Some(&pid)).await;

    let put_acc = client
        .put_json(&format!("/api/accounts/{aid}"), &json!({ "llmProviderId": "" }))
        .await
        .expect("PUT clear llmProviderId");
    assert_eq!(put_acc.status(), StatusCode::OK);
    let acc_val: Value = put_acc.json().await.expect("acc json");
    assert!(
        acc_val["llmProviderId"].is_null(),
        "sending llmProviderId='' must clear it to null, got {:?}",
        acc_val["llmProviderId"]
    );

    let cr_tpl = client
        .post_json(
            "/api/templates",
            &json!({
                "name": "Sig",
                "subject": "Regards",
                "bodyMarkdown": "Best regards",
                "shortcut": "/sig"
            }),
        )
        .await
        .expect("POST template");
    assert!(cr_tpl.status().is_success());
    let tpl: Value = cr_tpl.json().await.expect("tpl json");
    let tid = json_str(&tpl, &["id"]).expect("tid");

    let put_tpl = client
        .put_json(&format!("/api/templates/{tid}"), &json!({ "shortcut": "" }))
        .await
        .expect("PUT clear shortcut");
    assert_eq!(put_tpl.status(), StatusCode::OK);
    let tpl2: Value = put_tpl.json().await.expect("tpl2 json");
    assert!(
        tpl2["shortcut"].is_null(),
        "sending shortcut='' must clear it to null, got {:?}",
        tpl2["shortcut"]
    );

    // Forged & cross-user OAuth state CSRF checks (G9)
    let bad_gmail = client
        .post_json(
            "/api/accounts/auth/gmail-exchange",
            &json!({ "code": "dummy-code", "state": "forged-unknown-state" }),
        )
        .await
        .expect("POST gmail exchange");
    assert!(
        matches!(bad_gmail.status(), StatusCode::BAD_REQUEST | StatusCode::FORBIDDEN),
        "forged Gmail OAuth state should be rejected, got {}",
        bad_gmail.status()
    );

    let g_url = client
        .post_json("/api/accounts/auth/gmail-url", &json!({}))
        .await
        .expect("gmail-url");
    assert_eq!(g_url.status(), StatusCode::OK);
    let gv: Value = g_url.json().await.expect("gv");
    let admin_state = json_str(&gv, &["state"]).expect("state");

    let cross_user = member
        .post_json(
            "/api/accounts/auth/gmail-exchange",
            &json!({ "code": "dummy-code", "state": admin_state }),
        )
        .await
        .expect("cross-user gmail exchange");
    assert!(
        matches!(cross_user.status(), StatusCode::BAD_REQUEST | StatusCode::FORBIDDEN),
        "cross-user Gmail OAuth state must be rejected, got {}",
        cross_user.status()
    );
}

// ── T5-08: IPv6 Provider Health, Zip Bomb Bounds & Adversarial FTS5 Queries

#[tokio::test]
async fn t5_08_ipv6_provider_health_zip_bomb_and_fts5_metachars() {
    let ipv6_listener = TcpListener::bind("[::1]:0").await;
    let inst = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let (client, _) = setup_admin(&inst).await;

    if let Ok(listener) = ipv6_listener {
        let port = listener.local_addr().expect("v6 addr").port();
        let router = Router::new().route("/v1/models", get(|| async { r#"{"data":[]}"# }));
        let _srv = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        let cr = client
            .post_json(
                "/api/providers",
                &json!({
                    "name": "IPv6Local",
                    "providerKind": "openai",
                    "baseUrl": format!("http://[::1]:{port}/v1"),
                    "chatModel": "qwen3:8b",
                    "isDefault": false
                }),
            )
            .await
            .expect("POST IPv6 provider");
        assert!(cr.status().is_success());

        let (hst, hval) = client
            .get_json("/api/providers/health")
            .await
            .expect("GET /api/providers/health");
        assert_eq!(hst, StatusCode::OK);
        let list = hval.as_array().expect("health array");
        let v6 = list
            .iter()
            .find(|p| json_str(p, &["name"]) == Some("IPv6Local"))
            .expect("IPv6Local provider");
        assert_eq!(
            json_bool(v6, &["reachable"]),
            Some(true),
            "IPv6 literal provider should report reachable=true, got {v6}"
        );
    }

    let mut zip_buf = Cursor::new(Vec::new());
    {
        let mut zw = ZipWriter::new(&mut zip_buf);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        for i in 0..120 {
            zw.start_file(format!("dir/file_{i}.txt"), opts).unwrap();
            use std::io::Write as _;
            zw.write_all(b"Entry content").unwrap();
        }
        zw.finish().unwrap();
    }

    let llm = MockLlmServer::start().await.expect("llm");
    let mail = MockImapSmtpServer::start().await.expect("mail");
    mail.add_inbox_email(fixtures::eml_multipart(
        "fuzz@example.com",
        "admin@example.com",
        "Adversarial FTS5 \"AND OR NOT NEAR(a,b) * ^ : ()\"",
        "Normal body with I\u{0307}stanbul",
        None,
        None,
        &[EmlAttachment {
            filename: "many_entries.zip",
            content_type: "application/zip",
            bytes: &zip_buf.into_inner(),
            content_id: None,
        }],
    ));
    let pid = create_mock_provider(&client, &llm, "MockLLM").await;
    let aid = create_mock_imap_account(&client, &mail, "admin@example.com", Some(&pid)).await;
    let (_eid, _sha) = sync_and_wait_attachment_sha(&client, &aid).await;

    for q in [
        r#""unclosed"#,
        "NEAR(a, b) * ^ : () OR NOT AND",
        "'; DROP TABLE emails; --",
        "İstanbul",
    ] {
        let (st, _) = client
            .get_json(&format!("/api/emails?search={}", urlencoding_lite(q)))
            .await
            .expect("GET search");
        assert_eq!(st, StatusCode::OK, "search query {q:?} failed with {st}");
    }
}

// ── T5-09 (Part B): Chat SSE No Duplicate Prefix When XML Tag Mid-Stream (G-03)

#[tokio::test]
async fn t5_09_chat_sse_no_duplicate_prefix_when_xml_tag_appears_midstream() {
    let mock_llm = MockLlmServer::start().await.expect("MockLlmServer");
    mock_llm.push_chat_turn(ScriptedChatTurn {
        content: Some("AlphaPrefix <fetch_email>".to_string()),
        chunk_delay_ms: 5,
        ..Default::default()
    });

    let inst = AxiomInstance::spawn_default().await.expect("spawn");
    let (client, _) = setup_admin(&inst).await;
    create_mock_provider(&client, &mock_llm, "T5MockLLM").await;
    let sid = t5_create_session(&client, "Chunk Dup Probe").await;
    let (_uid, aid) = t5_send_message(&client, &sid, "Check prefix").await;

    let events = client.stream_chat_sse(&aid).await.expect("stream SSE");
    let mut streamed_text = String::new();
    let mut done_text = String::new();
    for ev in &events {
        match ev {
            SseEvent::Chunk(v) => {
                if let Some(t) = json_str(v, &["text", "content"]) {
                    streamed_text.push_str(t);
                }
            }
            SseEvent::Done(v) => {
                done_text = json_str(v, &["text", "content"]).unwrap_or("").to_string();
            }
            _ => {}
        }
    }

    assert_eq!(
        streamed_text.matches("AlphaPrefix").count(),
        1,
        "SSE chunks duplicated 'AlphaPrefix': streamed={streamed_text:?}, done={done_text:?}"
    );
    assert_eq!(
        streamed_text.trim(),
        done_text.trim(),
        "Live SSE chunk accumulation must match persisted Done text"
    );
    mock_llm.shutdown().await;
}

// ── T5-10 (Part B): XLSX Document Generation Adversarial Titles & Multi-Table (G-04)

#[tokio::test]
async fn t5_10_generate_document_xlsx_adversarial_titles_and_multitable() {
    let mock_llm = MockLlmServer::start().await.expect("MockLlmServer");
    let md_two_tables = "\
# Report Intro\n\n\
| Item | Total |\n\
| --- | --- |\n\
| İlk Kalem | =CMD|' /C calc'!A0 |\n\n\
| Bölge | Durum |\n\
| --- | --- |\n\
| İstanbul | Hazır |\n";

    mock_llm.push_chat_turns([
        ScriptedChatTurn {
            tool_calls: vec![
                MockToolCall {
                    id: "tc_hist".to_string(),
                    name: "generate_document".to_string(),
                    arguments_json: json!({
                        "title": "History",
                        "format": "xlsx",
                        "content": md_two_tables,
                    })
                    .to_string(),
                },
                MockToolCall {
                    id: "tc_quote".to_string(),
                    name: "generate_document".to_string(),
                    arguments_json: json!({
                        "title": "'Quoted Sheet'",
                        "format": "xlsx",
                        "content": md_two_tables,
                    })
                    .to_string(),
                },
            ],
            ..Default::default()
        },
        ScriptedChatTurn {
            content: Some("XLSX generated".to_string()),
            ..Default::default()
        },
    ]);

    let inst = AxiomInstance::spawn_default().await.expect("spawn");
    let (client, _) = setup_admin(&inst).await;
    create_mock_provider(&client, &mock_llm, "T5MockLLM").await;
    let sid = t5_create_session(&client, "Adversarial XLSX").await;
    let (_uid, aid) = t5_send_message(&client, &sid, "Build XLSX").await;

    let events = client.stream_chat_sse(&aid).await.expect("stream SSE");
    let doc_urls: Vec<String> = events
        .iter()
        .filter_map(|ev| match ev {
            SseEvent::DocumentReady(v) => {
                json_str(v, &["downloadUrl", "download_url"]).map(str::to_string)
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        doc_urls.len(),
        2,
        "Both 'History' and \"'Quoted Sheet'\" XLSX generations must emit DocumentReady, events={events:?}"
    );

    let (st, _hdrs, bytes) = client.get_bytes(&doc_urls[0]).await.expect("download xlsx");
    assert_eq!(st, StatusCode::OK);
    let mut wb: Xlsx<_> = open_workbook_from_rs(Cursor::new(bytes)).expect("valid XLSX");
    let mut all_cells = Vec::new();
    for name in wb.sheet_names() {
        if let Ok(range) = wb.worksheet_range(&name) {
            for row in range.rows() {
                for cell in row {
                    if let Data::String(s) = cell {
                        all_cells.push(s.clone());
                    }
                }
            }
        }
    }
    assert!(
        all_cells.iter().any(|s| s.contains("İlk Kalem"))
            && all_cells.iter().any(|s| s.contains("İstanbul")),
        "Multi-table XLSX dropped second table: {all_cells:?}"
    );
    mock_llm.shutdown().await;
}

// ── T5-11 (Part B): Chat Branch Invalid / Cross-Session Stop Message (G-05)

#[tokio::test]
async fn t5_11_chat_branch_invalid_or_cross_session_stop_message_rejected() {
    let mock_llm = MockLlmServer::start().await.expect("MockLlmServer");
    mock_llm.set_default_chat_response("Reply");
    let inst = AxiomInstance::spawn_default().await.expect("spawn");
    let (client, _) = setup_admin(&inst).await;
    create_mock_provider(&client, &mock_llm, "T5MockLLM").await;

    let s_src = t5_create_session(&client, "Source Session").await;
    let (_u1, a1) = t5_send_message(&client, &s_src, "Q1").await;
    let _ = client.stream_chat_sse(&a1).await.expect("sse");

    let s_other = t5_create_session(&client, "Other Session").await;
    let (u_other, a_other) = t5_send_message(&client, &s_other, "Other Q").await;
    let _ = client.stream_chat_sse(&a_other).await.expect("sse");

    for bad_mid in ["nonexistent-msg-id", u_other.as_str()] {
        let resp = client
            .post_json(
                "/api/chat",
                &json!({
                    "title": "Bad Branch",
                    "branchFromSessionId": s_src,
                    "branchUpToMessageId": bad_mid,
                }),
            )
            .await
            .expect("POST /api/chat branch");
        assert_eq!(
            resp.status(),
            StatusCode::NOT_FOUND,
            "Invalid/cross-session branchUpToMessageId={bad_mid} must return 404, got {}",
            resp.status()
        );
    }
    mock_llm.shutdown().await;
}

// ── T5-12 (Part B): Telegram /generate Non-ASCII Title Filename (G-06) ─────

#[tokio::test]
async fn t5_12_telegram_generate_non_ascii_title_produces_nonempty_filename() {
    let tg = MockTelegramWebhookServer::start()
        .await
        .expect("MockTelegramWebhookServer");
    let llm = MockLlmServer::start().await.expect("MockLlmServer");
    llm.set_default_chat_response("# Türkçe Başlık\n\nİçerik: ğüşıöç.");

    let cfg = AxiomLaunchConfig::default().with_env("TELEGRAM_API_BASE", tg.base_url());
    let inst = AxiomInstance::spawn(cfg).await.expect("spawn");
    let (client, _) = setup_admin(&inst).await;
    create_mock_provider(&client, &llm, "T5MockLLM").await;

    let ch = client
        .post_json(
            "/api/channels",
            &json!({
                "kind": "telegram",
                "name": "TgBot",
                "isEnabled": true,
                "config": {
                    "botToken": "123456:NONASCII_TOK",
                    "chatId": "44401",
                    "authorizedChatIds": ["44401"]
                }
            }),
        )
        .await
        .expect("create channel");
    assert!(ch.status().is_success());

    tg.push_text_message(44401, 44401, "tester", r#"/generate "Öüşıçğ" pdf"#);

    let doc = poll_until(Duration::from_secs(15), Duration::from_millis(100), || async {
        let docs = tg.sent_documents();
        Ok(docs.into_iter().next())
    })
    .await
    .expect("timed out waiting for Telegram PDF document");

    assert!(
        doc.filename.ends_with(".pdf") && doc.filename != ".pdf" && doc.filename.len() > 4,
        "Filename must have non-empty stem before .pdf, got {:?}",
        doc.filename
    );
    assert!(doc.bytes.starts_with(b"%PDF-1."));

    llm.shutdown().await;
    tg.shutdown().await;
}

// ── T5-13 (Part B): Concurrent Bulk Actions Mixed Ownership & Duplicate IDs (G-07)

#[tokio::test]
async fn t5_13_concurrent_bulk_actions_mixed_ownership_and_duplicate_ids() {
    let inst = AxiomInstance::spawn_default().await.expect("spawn");
    let (admin_a, _) = setup_admin(&inst).await;
    let (_, user_b) = create_and_login_user(
        &admin_a,
        inst.base_url(),
        "memberb",
        "member",
        "MemberBPass123!",
    )
    .await;

    let llm = MockLlmServer::start().await.expect("MockLlmServer");
    llm.set_default_analysis_json(
        json!({
            "classification": "actionable",
            "priority": "high",
            "sentiment": "neutral",
            "summary": "Action needed",
            "actionItems": [{ "task": "BulkRaceTask", "deadline": "2026-12-20" }]
        })
        .to_string(),
    );
    let imap_a = MockImapSmtpServer::start().await.expect("imap_a");
    let imap_b = MockImapSmtpServer::start().await.expect("imap_b");
    let eml = "From: s@example.com\r\nTo: u@example.com\r\nSubject: Act\r\n\r\nDo task\r\n"
        .as_bytes()
        .to_vec();
    imap_a.add_inbox_email(eml.clone());
    imap_b.add_inbox_email(eml);

    let pid_a = create_mock_provider(&admin_a, &llm, "ProvA").await;
    let pid_b = create_mock_provider(&user_b, &llm, "ProvB").await;

    let aid_a = create_mock_imap_account(&admin_a, &imap_a, "a@example.com", Some(&pid_a)).await;
    let aid_b = create_mock_imap_account(&user_b, &imap_b, "b@example.com", Some(&pid_b)).await;
    assert!(admin_a
        .post_json(&format!("/api/accounts/{aid_a}/sync"), &json!({}))
        .await
        .unwrap()
        .status()
        .is_success());
    assert!(user_b
        .post_json(&format!("/api/accounts/{aid_b}/sync"), &json!({}))
        .await
        .unwrap()
        .status()
        .is_success());

    let wait_one_action = |c: &ApiClient| {
        let c = c.clone();
        async move {
            poll_until(Duration::from_secs(15), Duration::from_millis(100), || async {
                let (st, v) = c.get_json("/api/actions").await?;
                if !st.is_success() {
                    return Ok(None);
                }
                let arr = json_array(&v, &["actions", "items"])
                    .cloned()
                    .unwrap_or_default();
                Ok(arr
                    .first()
                    .and_then(|x| json_str(x, &["id"]))
                    .map(str::to_string))
            })
            .await
            .expect("action item created")
        }
    };
    let act_a = wait_one_action(&admin_a).await;
    let act_b = wait_one_action(&user_b).await;

    let payload_a = json!({ "ids": [act_a, act_a, act_b], "action": "done" });
    let payload_b = json!({ "ids": [act_b, act_b], "action": "snoozed", "snoozeUntil": "2026-12-25T10:00:00Z" });
    let fut_a = admin_a.patch_json("/api/actions/bulk", &payload_a);
    let fut_b = user_b.patch_json("/api/actions/bulk", &payload_b);
    let (res_a, res_b) = tokio::join!(fut_a, fut_b);
    let ra = res_a.expect("bulk A");
    let rb = res_b.expect("bulk B");
    assert_eq!(ra.status(), StatusCode::OK);
    assert_eq!(rb.status(), StatusCode::OK);
    let va: Value = ra.json().await.expect("va");
    let vb: Value = rb.json().await.expect("vb");

    assert_eq!(
        json_i64(&va, &["updated"]),
        Some(1),
        "Duplicate + foreign ID must update exactly 1 row: {va}"
    );
    assert_eq!(
        json_i64(&vb, &["updated"]),
        Some(1),
        "Duplicate ID for B must update exactly 1 row: {vb}"
    );

    let (_st, list_b) = user_b.get_json("/api/actions").await.expect("list B");
    let item_b = json_array(&list_b, &["actions", "items"])
        .and_then(|arr| arr.iter().find(|x| json_str(x, &["id"]) == Some(act_b.as_str())))
        .expect("act_b intact");
    assert_eq!(json_str(item_b, &["status"]), Some("snoozed"));

    llm.shutdown().await;
}

// ── T5-14 (Part B): Concurrent POST /api/emails/reindex Safe (G-07) ────────

#[tokio::test]
async fn t5_14_concurrent_email_reindex_calls_safe() {
    let inst = AxiomInstance::spawn_default().await.expect("spawn");
    let (client, _) = setup_admin(&inst).await;

    let p1 = json!({ "mode": "rag" });
    let p2 = json!({ "mode": "rag" });
    let p3 = json!({ "mode": "full" });
    let f1 = client.post_json("/api/emails/reindex", &p1);
    let f2 = client.post_json("/api/emails/reindex", &p2);
    let f3 = client.post_json("/api/emails/reindex", &p3);
    let (r1, r2, r3) = tokio::join!(f1, f2, f3);

    for (idx, res) in [r1, r2, r3].into_iter().enumerate() {
        let resp = res.unwrap_or_else(|e| panic!("reindex #{idx} transport err: {e}"));
        let st = resp.status();
        let body = resp.text().await.unwrap_or_default();
        assert!(
            st.is_success() || st == StatusCode::CONFLICT,
            "Concurrent reindex #{idx} failed unexpectedly with {st}: {body}"
        );
    }
}

// ── T5-15 (Extra G-08): Late SSE Subscriber Preserves Error Detail ─────────

#[tokio::test]
async fn t5_15_late_sse_subscriber_preserves_error_message() {
    let mock_llm = MockLlmServer::start().await.expect("MockLlmServer");
    mock_llm.push_chat_turn(ScriptedChatTurn {
        http_error: Some((502, "UPSTREAM_502_GATEWAY_FAILURE".to_string())),
        ..Default::default()
    });

    let inst = AxiomInstance::spawn_default().await.expect("spawn");
    let (client, _) = setup_admin(&inst).await;
    create_mock_provider(&client, &mock_llm, "T5MockLLM").await;
    let sid = t5_create_session(&client, "Late Error SSE").await;
    let (_uid, aid) = t5_send_message(&client, &sid, "Trigger failure").await;

    // Wait until DB row settles to status == "error" BEFORE connecting late SSE
    poll_until(Duration::from_secs(10), Duration::from_millis(50), || async {
        let (st, sess) = client.get_json(&format!("/api/chat/{sid}")).await?;
        if !st.is_success() {
            return Ok(None);
        }
        let msgs = json_array(&sess, &["messages"]).cloned().unwrap_or_default();
        let done = msgs
            .iter()
            .find(|m| json_str(m, &["id"]) == Some(aid.as_str()))
            .and_then(|m| json_str(m, &["status"]))
            == Some("error");
        if done {
            Ok(Some(()))
        } else {
            Ok(None)
        }
    })
    .await
    .expect("assistant message failed status settled");

    let events = client.stream_chat_sse(&aid).await.expect("late stream SSE");
    let err_txt = events
        .iter()
        .find_map(|ev| match ev {
            SseEvent::Error(v) => json_str(v, &["error", "message"]).map(str::to_string),
            _ => None,
        })
        .expect("late SSE must emit Error event");
    assert!(
        err_txt.contains("502") || err_txt.contains("UPSTREAM_502_GATEWAY_FAILURE"),
        "late SSE lost original error detail, got: {err_txt:?}"
    );
    mock_llm.shutdown().await;
}

// ── T5-16 (Extra G-11): PDF Table Tall Wrapped Row Repeats Header on Page Break

#[tokio::test]
async fn t5_16_generate_document_pdf_tall_wrapped_table_repeats_header_across_pages() {
    let mock_llm = MockLlmServer::start().await.expect("MockLlmServer");
    let long_cell = "Uzun Türkçe açıklama metni ğüşıöç İI ".repeat(14);
    let mut md = String::from("| Başlık A | Detay Açıklama |\n| --- | --- |\n");
    for i in 1..=12 {
        md.push_str(&format!("| Satır {i} | {long_cell} |\n"));
    }

    mock_llm.push_chat_turns([
        ScriptedChatTurn {
            tool_calls: vec![MockToolCall {
                id: "tc_pdf_tbl".to_string(),
                name: "generate_document".to_string(),
                arguments_json: json!({
                    "title": "Tall Table PDF",
                    "format": "pdf",
                    "content": md,
                })
                .to_string(),
            }],
            ..Default::default()
        },
        ScriptedChatTurn {
            content: Some("PDF ready".to_string()),
            ..Default::default()
        },
    ]);

    let inst = AxiomInstance::spawn_default().await.expect("spawn");
    let (client, _) = setup_admin(&inst).await;
    create_mock_provider(&client, &mock_llm, "T5MockLLM").await;
    let sid = t5_create_session(&client, "Tall PDF Table").await;
    let (_uid, aid) = t5_send_message(&client, &sid, "Build PDF").await;

    let events = client.stream_chat_sse(&aid).await.expect("stream SSE");
    let doc_url = events
        .iter()
        .find_map(|ev| match ev {
            SseEvent::DocumentReady(v) => {
                json_str(v, &["downloadUrl", "download_url"]).map(str::to_string)
            }
            _ => None,
        })
        .expect("DocumentReady for PDF");

    let (st, _hdrs, bytes) = client.get_bytes(&doc_url).await.expect("download pdf");
    assert_eq!(st, StatusCode::OK);
    assert!(bytes.starts_with(b"%PDF-1."));
    let doc = LoDocument::load_mem(&bytes).expect("parse generated PDF with lopdf");
    let page_count = doc.get_pages().len();
    assert!(
        page_count >= 2,
        "tall wrapped table must span >= 2 pages, got {page_count}"
    );
    let p2_text = doc.extract_text(&[2]).unwrap_or_default();
    assert!(
        !p2_text.trim().is_empty(),
        "page 2 must contain repeated header and wrapped table content"
    );
    mock_llm.shutdown().await;
}

// ── T5-17 (Iter 2, Residual G1): Rotating a Shared PDF Must Not Leak Tenant A's edited_text ──

#[tokio::test]
async fn t5_17_rotate_shared_pdf_does_not_leak_tenant_edited_text() {
    let llm = MockLlmServer::start().await.expect("llm");
    let mail_a = MockImapSmtpServer::start().await.expect("mail_a");
    let mail_b = MockImapSmtpServer::start().await.expect("mail_b");

    // Case A: 2-page digital PDF rotated with reOcr=false
    let shared_pdf_a = fixtures::pdf_digital(&[
        "Shared Contract Page 1 Original",
        "Shared Contract Page 2 Original",
    ]);
    let orig_sha_a = axiom_e2e::harness::sha256_hex(&shared_pdf_a);

    // Case B: second 2-page digital PDF rotated selectively (page 2) with reOcr=true
    let shared_pdf_b = fixtures::pdf_digital(&[
        "Shared Addendum Page 1 Original",
        "Shared Addendum Page 2 Original",
    ]);
    let orig_sha_b = axiom_e2e::harness::sha256_hex(&shared_pdf_b);

    for mail in [&mail_a, &mail_b] {
        mail.add_inbox_email(fixtures::eml_multipart(
            "vendor@example.com",
            "tenant@example.com",
            "Shared Contract PDF",
            "See attached contract",
            None,
            None,
            &[EmlAttachment {
                filename: "contract.pdf",
                content_type: "application/pdf",
                bytes: &shared_pdf_a,
                content_id: None,
            }],
        ));
        mail.add_inbox_email(fixtures::eml_multipart(
            "vendor@example.com",
            "tenant@example.com",
            "Shared Addendum PDF",
            "See attached addendum",
            None,
            None,
            &[EmlAttachment {
                filename: "addendum.pdf",
                content_type: "application/pdf",
                bytes: &shared_pdf_b,
                content_id: None,
            }],
        ));
    }

    let inst = AxiomInstance::spawn_default().await.expect("spawn");
    let (client_a, _uid_a) = setup_admin(&inst).await;
    create_mock_provider(&client_a, &llm, "T5RotateLLM").await;
    let (_uid_b, client_b) =
        create_and_login_user(&client_a, inst.base_url(), "tenant_b", "member", "TenantBPass123!")
            .await;

    let acc_a = create_mock_imap_account(&client_a, &mail_a, "tenant_a@example.com", None).await;
    let acc_b = create_mock_imap_account(&client_b, &mail_b, "tenant_b@example.com", None).await;

    for (client, acc_id) in [(&client_a, &acc_a), (&client_b, &acc_b)] {
        let sync_resp = client
            .post_json(&format!("/api/accounts/{acc_id}/sync"), &json!({}))
            .await
            .expect("sync");
        assert!(sync_resp.status().is_success());
    }

    for client in [&client_a, &client_b] {
        for sha in [&orig_sha_a, &orig_sha_b] {
            poll_until(Duration::from_secs(15), Duration::from_millis(150), || async {
                let (st, v) = client
                    .get_json(&format!("/api/attachments/{sha}/text"))
                    .await?;
                if st == StatusCode::OK && json_str(&v, &["ocrStatus"]) == Some("completed") {
                    Ok(Some(()))
                } else {
                    Ok(None)
                }
            })
            .await
            .expect("attachment OCR completed");
        }
    }

    // Case A (reOcr: false): Tenant A edits orig_sha_a, then rotates page 1 with reOcr=false
    let secret_a = "TENANT_A_CONFIDENTIAL_REOCR_FALSE_991";
    let put_a = client_a
        .put_json(
            &format!("/api/attachments/{orig_sha_a}/text"),
            &json!({
                "editedText": format!("--- Page 1 ---\n{secret_a}\n\n--- Page 2 ---\nShared Contract Page 2 Original")
            }),
        )
        .await
        .expect("PUT /text case A");
    assert_eq!(put_a.status(), StatusCode::OK);

    let rot_a1 = client_a
        .post_json(
            &format!("/api/attachments/{orig_sha_a}/rotate"),
            &json!({ "rotations": { "1": 90 }, "reOcr": false }),
        )
        .await
        .expect("Tenant A rotate case A");
    assert_eq!(rot_a1.status(), StatusCode::OK);
    let new_sha_a1 = json_str(&rot_a1.json::<Value>().await.unwrap(), &["newSha256"])
        .expect("newSha256")
        .to_string();

    // Rotating the already-superseded orig_sha_a again must return 404 (superseded_by_id IS NULL check)
    let rot_superseded = client_a
        .post_json(
            &format!("/api/attachments/{orig_sha_a}/rotate"),
            &json!({ "rotations": { "1": 90 }, "reOcr": false }),
        )
        .await
        .expect("re-rotate superseded sha");
    assert_eq!(
        rot_superseded.status(),
        StatusCode::NOT_FOUND,
        "rotating already-superseded blob must return 404"
    );

    let rot_b1 = client_b
        .post_json(
            &format!("/api/attachments/{orig_sha_a}/rotate"),
            &json!({ "rotations": { "1": 90 }, "reOcr": false }),
        )
        .await
        .expect("Tenant B rotate case A");
    assert_eq!(rot_b1.status(), StatusCode::OK);
    let new_sha_b1 = json_str(&rot_b1.json::<Value>().await.unwrap(), &["newSha256"])
        .expect("newSha256")
        .to_string();
    assert_eq!(new_sha_a1, new_sha_b1);

    let (st_b1, txt_b1) = client_b
        .get_json(&format!("/api/attachments/{new_sha_b1}/text"))
        .await
        .expect("Tenant B GET /text case A");
    assert_eq!(st_b1, StatusCode::OK);
    let txt_b1_str = serde_json::to_string(&txt_b1).unwrap_or_default();
    assert!(
        !txt_b1_str.contains(secret_a),
        "Tenant A's private edited_text leaked to Tenant B (reOcr=false): {txt_b1_str}"
    );
    let (st_a1, txt_a1) = client_a
        .get_json(&format!("/api/attachments/{new_sha_a1}/text"))
        .await
        .expect("Tenant A GET /text case A");
    assert_eq!(st_a1, StatusCode::OK);
    assert_eq!(
        json_str(&txt_a1, &["text"]).map(|s| s.contains(secret_a)),
        Some(true),
        "Tenant A lost their own edited_text on rotated blob (reOcr=false): {txt_a1}"
    );

    // Case B (selective reOcr: true on page 2): Tenant A edits page 1, rotates page 2
    let secret_b = "TENANT_A_CONFIDENTIAL_SELECTIVE_REOCR_992";
    let put_b = client_a
        .put_json(
            &format!("/api/attachments/{orig_sha_b}/text"),
            &json!({
                "editedText": format!("--- Page 1 ---\n{secret_b}\n\n--- Page 2 ---\nShared Addendum Page 2 Original")
            }),
        )
        .await
        .expect("PUT /text case B");
    assert_eq!(put_b.status(), StatusCode::OK);

    let rot_a2 = client_a
        .post_json(
            &format!("/api/attachments/{orig_sha_b}/rotate"),
            &json!({ "rotations": { "2": 90 }, "reOcr": true }),
        )
        .await
        .expect("Tenant A rotate case B");
    assert_eq!(rot_a2.status(), StatusCode::OK);
    let new_sha_a2 = json_str(&rot_a2.json::<Value>().await.unwrap(), &["newSha256"])
        .expect("newSha256")
        .to_string();

    let rot_b2 = client_b
        .post_json(
            &format!("/api/attachments/{orig_sha_b}/rotate"),
            &json!({ "rotations": { "2": 90 }, "reOcr": true }),
        )
        .await
        .expect("Tenant B rotate case B");
    assert_eq!(rot_b2.status(), StatusCode::OK);
    let new_sha_b2 = json_str(&rot_b2.json::<Value>().await.unwrap(), &["newSha256"])
        .expect("newSha256")
        .to_string();
    assert_eq!(new_sha_a2, new_sha_b2);

    let (st_b2, txt_b2) = client_b
        .get_json(&format!("/api/attachments/{new_sha_b2}/text"))
        .await
        .expect("Tenant B GET /text case B");
    assert_eq!(st_b2, StatusCode::OK);
    let txt_b2_str = serde_json::to_string(&txt_b2).unwrap_or_default();
    assert!(
        !txt_b2_str.contains(secret_b),
        "Tenant A's private edited_text leaked to Tenant B (selective reOcr=true): {txt_b2_str}"
    );
    let (st_a2, txt_a2) = client_a
        .get_json(&format!("/api/attachments/{new_sha_a2}/text"))
        .await
        .expect("Tenant A GET /text case B");
    assert_eq!(st_a2, StatusCode::OK);
    assert_eq!(
        json_str(&txt_a2, &["text"]).map(|s| s.contains(secret_b)),
        Some(true),
        "Tenant A lost their unrotated page edited_text (selective reOcr=true): {txt_a2}"
    );

    mail_a.shutdown().await;
    mail_b.shutdown().await;
    llm.shutdown().await;
}

// ── T5-18 (Iter 2, G-R2-01): SSE Tail Preserved After <think>\n\n + Partial XML Tool Tag ──

#[tokio::test]
async fn t5_18_chat_sse_think_newline_and_partial_tag_preserves_tail_chunks() {
    let mock_llm = MockLlmServer::start().await.expect("MockLlmServer");
    mock_llm.push_chat_turn(ScriptedChatTurn {
        content: Some("<think>reasoning</think>\n\nHello world <fetch_email".to_string()),
        chunk_delay_ms: 5,
        ..Default::default()
    });

    let inst = AxiomInstance::spawn_default().await.expect("spawn");
    let (client, _) = setup_admin(&inst).await;
    create_mock_provider(&client, &mock_llm, "T5ThinkStream").await;
    let sid = t5_create_session(&client, "Think NL Tail").await;
    let (_uid, aid) = t5_send_message(&client, &sid, "Stream tail check").await;

    let events = client.stream_chat_sse(&aid).await.expect("stream SSE");
    let joined_chunks: String = events
        .iter()
        .filter_map(|ev| match ev {
            SseEvent::Chunk(v) => json_str(v, &["text"]).map(str::to_string),
            _ => None,
        })
        .collect();
    let done_txt = events
        .iter()
        .find_map(|ev| match ev {
            SseEvent::Done(v) => json_str(v, &["text"]).map(str::to_string),
            _ => None,
        })
        .expect("done event");

    assert!(
        joined_chunks.contains("world <fetch_email"),
        "live SSE chunks dropped tail after <think>\\n\\n: chunks={joined_chunks:?}, done={done_txt:?}"
    );
    assert_eq!(
        joined_chunks.trim(),
        done_txt.trim(),
        "live SSE chunks must align with persisted Done text: chunks={joined_chunks:?}, done={done_txt:?}"
    );
    mock_llm.shutdown().await;
}

// ── T5-19 (Iter 2, G-R2-04 & G-R2-05): Webhook Edit Preserves Headers & Rule Skip Clears Value ──

#[tokio::test]
async fn t5_19_webhook_edit_preserves_headers_and_rule_skip_clears_value() {
    let canary = CanaryHttpServer::start().await.expect("canary");
    let cfg = AxiomLaunchConfig::default().with_env("AXIOM_TEST_ALLOW_LOOPBACK_URLS", "1");
    let inst = AxiomInstance::spawn(cfg).await.expect("spawn");
    let (client, _) = setup_admin(&inst).await;

    // 1. G-R2-05: Rule update to 'skip' must clear stale actionValue
    let r_resp = client
        .post_json(
            "/api/rules",
            &json!({
                "priorityOrder": 1,
                "conditionType": "sender_contains",
                "conditionValue": "promo",
                "actionType": "force_priority",
                "actionValue": "high"
            }),
        )
        .await
        .expect("create rule");
    assert!(r_resp.status().is_success());
    let r: Value = r_resp.json().await.expect("rule json");
    let rid = json_str(&r, &["id"]).expect("rule id").to_string();

    let r2_resp = client
        .put_json(&format!("/api/rules/{rid}"), &json!({ "actionType": "skip" }))
        .await
        .expect("update rule to skip");
    assert_eq!(r2_resp.status(), StatusCode::OK);
    let r2: Value = r2_resp.json().await.expect("r2 json");
    assert!(
        r2["actionValue"].is_null(),
        "skip rule must clear stale actionValue, got {:?}",
        r2["actionValue"]
    );

    // 2. G-R2-04: Webhook edit omitting "headers" (as SettingsPage now sends) preserves encrypted headers
    let ch_resp = client
        .post_json(
            "/api/channels",
            &json!({
                "kind": "webhook",
                "name": "HookSecret",
                "isEnabled": true,
                "config": {
                    "url": canary.url("/hook"),
                    "method": "POST",
                    "headers": {
                        "X-Secret-Probe": "supersecret-token-99"
                    }
                }
            }),
        )
        .await
        .expect("create webhook");
    assert!(ch_resp.status().is_success());
    let ch: Value = ch_resp.json().await.expect("ch json");
    let cid = json_str(&ch, &["id"]).expect("channel id").to_string();

    let test1 = client
        .post_json(&format!("/api/channels/{cid}/test"), &json!({}))
        .await
        .expect("test webhook before edit");
    assert_eq!(test1.status(), StatusCode::OK);
    let reqs1 = canary.requests();
    assert_eq!(reqs1.len(), 1);
    assert_eq!(
        reqs1[0].headers.get("x-secret-probe").map(String::as_str),
        Some("supersecret-token-99"),
        "initial webhook delivery must include X-Secret-Probe"
    );
    canary.clear();

    // UI-equivalent edit payload when headers input is left blank (omits "url" and "headers")
    let put_ch = client
        .put_json(
            &format!("/api/channels/{cid}"),
            &json!({
                "name": "HookSecret-Renamed",
                "config": {
                    "method": "POST"
                },
                "isEnabled": true
            }),
        )
        .await
        .expect("edit webhook");
    assert_eq!(put_ch.status(), StatusCode::OK);

    let test2 = client
        .post_json(&format!("/api/channels/{cid}/test"), &json!({}))
        .await
        .expect("test webhook after edit");
    assert_eq!(test2.status(), StatusCode::OK);
    let reqs2 = canary.requests();
    assert_eq!(reqs2.len(), 1);
    assert_eq!(
        reqs2[0].headers.get("x-secret-probe").map(String::as_str),
        Some("supersecret-token-99"),
        "webhook edit omitting headers must preserve stored encrypted X-Secret-Probe header"
    );

    canary.shutdown().await;
}

// ── T5-20 (Iter 3, Part A & G-R3-01): fetch_email Excludes Superseded Attachments & Rotate Syncs RAG ──

#[tokio::test]
async fn t5_20_fetch_email_tool_excludes_superseded_rotated_attachments() {
    let llm = MockLlmServer::start().await.expect("llm");
    llm.set_vision_response("GARBLED_UPSIDEDOWN_999");
    let mail = MockImapSmtpServer::start().await.expect("mail");

    let pdf_bytes = fixtures::pdf_with_blank_and_image_pages();
    let orig_sha = axiom_e2e::harness::sha256_hex(&pdf_bytes);
    mail.add_inbox_email(fixtures::eml_multipart(
        "sender@example.com",
        "alice@example.com",
        "Check rotated attachment",
        "Please inspect the attached scanned invoice.",
        None,
        None,
        &[EmlAttachment {
            filename: "invoice.pdf",
            content_type: "application/pdf",
            bytes: &pdf_bytes,
            content_id: None,
        }],
    ));

    let inst = AxiomInstance::spawn_default().await.expect("spawn");
    let (client, _) = setup_admin(&inst).await;
    let prov_id = create_mock_provider(&client, &llm, "T5FetchRot").await;
    let acct_id =
        create_mock_imap_account(&client, &mail, "alice@example.com", Some(&prov_id)).await;

    let (email_id, synced_sha) = sync_and_wait_attachment_sha(&client, &acct_id).await;
    assert_eq!(synced_sha, orig_sha);

    // Wait for initial OCR + email analysis + RAG indexing to settle
    poll_until(Duration::from_secs(15), Duration::from_millis(100), || async {
        let (st_t, txt) = client
            .get_json(&format!("/api/attachments/{orig_sha}/text"))
            .await?;
        let (st_e, det) = client.get_json(&format!("/api/emails/{email_id}")).await?;
        if st_t == StatusCode::OK
            && st_e == StatusCode::OK
            && json_str(&txt, &["ocrStatus"]) == Some("completed")
            && json_str(&det, &["analysisStatus"]) == Some("completed")
        {
            Ok(Some(()))
        } else {
            Ok(None)
        }
    })
    .await
    .expect("initial OCR and email analysis completed");

    // Rotate page 2 (the scanned image page) with reOcr: true and fresh Vision OCR text
    llm.set_vision_response("CLEAN_ROTATED_INVOICE_777");
    let rot_resp = client
        .post_json(
            &format!("/api/attachments/{orig_sha}/rotate"),
            &json!({ "rotations": { "2": 180 }, "reOcr": true }),
        )
        .await
        .expect("rotate");
    assert_eq!(rot_resp.status(), StatusCode::OK);
    let rot_json: Value = rot_resp.json().await.expect("rot json");
    let new_sha = json_str(&rot_json, &["newSha256"])
        .expect("newSha256")
        .to_string();
    assert_ne!(new_sha, orig_sha);

    let (txt_st, txt_json) = client
        .get_json(&format!("/api/attachments/{new_sha}/text"))
        .await
        .expect("GET new_sha text");
    assert_eq!(txt_st, StatusCode::OK);
    assert!(
        json_str(&txt_json, &["text"])
            .unwrap_or("")
            .contains("CLEAN_ROTATED_INVOICE_777"),
        "rotated attachment text missing updated OCR: {txt_json}"
    );

    let sid = t5_create_session(&client, "Rotated Fetch & RAG").await;

    // Message 1: fetch_email (must exclude superseded orig_sha) -> get_attachment_text(new_sha)
    llm.push_chat_turns([
        ScriptedChatTurn {
            tool_calls: vec![MockToolCall {
                id: "call_fetch".to_string(),
                name: "fetch_email".to_string(),
                arguments_json: json!({ "email_id": email_id }).to_string(),
            }],
            ..Default::default()
        },
        ScriptedChatTurn {
            tool_calls: vec![MockToolCall {
                id: "call_att_text".to_string(),
                name: "get_attachment_text".to_string(),
                arguments_json: json!({ "sha256": new_sha }).to_string(),
            }],
            ..Default::default()
        },
        ScriptedChatTurn {
            content: Some("Fetched active attachment only.".to_string()),
            ..Default::default()
        },
    ]);

    let (_uid1, aid1) = t5_send_message(&client, &sid, "Inspect email attachment").await;
    let events1 = client.stream_chat_sse(&aid1).await.expect("sse 1");

    let fetch_result_str = events1
        .iter()
        .find_map(|ev| match ev {
            SseEvent::ToolCallResult(v) if json_str(v, &["name"]) == Some("fetch_email") => {
                json_str(v, &["result"]).map(str::to_string)
            }
            _ => None,
        })
        .expect("fetch_email ToolCallResult SSE event");
    let fetch_result: Value =
        serde_json::from_str(&fetch_result_str).expect("parse fetch result");
    let atts = fetch_result["attachments"]
        .as_array()
        .expect("attachments array");
    assert_eq!(
        atts.len(),
        1,
        "fetch_email must exclude superseded attachments: {atts:?}"
    );
    assert_eq!(
        json_str(&atts[0], &["sha256"]),
        Some(new_sha.as_str()),
        "fetch_email must return only the rotated active sha256: {atts:?}"
    );

    let att_text_result = events1
        .iter()
        .find_map(|ev| match ev {
            SseEvent::ToolCallResult(v)
                if json_str(v, &["name"]) == Some("get_attachment_text") =>
            {
                json_str(v, &["result"]).map(str::to_string)
            }
            _ => None,
        })
        .expect("get_attachment_text ToolCallResult SSE event");
    assert!(
        att_text_result.contains("CLEAN_ROTATED_INVOICE_777"),
        "get_attachment_text on rotated sha256 must return updated OCR text, got: {att_text_result:?}"
    );

    // Message 2: search_emails for new OCR text returns new_sha, and old garbled text does not return orig_sha
    llm.push_chat_turns([
        ScriptedChatTurn {
            tool_calls: vec![MockToolCall {
                id: "call_search_new".to_string(),
                name: "search_emails".to_string(),
                arguments_json: json!({ "query": "CLEAN_ROTATED_INVOICE_777", "limit": 5 }).to_string(),
            }],
            ..Default::default()
        },
        ScriptedChatTurn {
            tool_calls: vec![MockToolCall {
                id: "call_search_old".to_string(),
                name: "search_emails".to_string(),
                arguments_json: json!({ "query": "GARBLED_UPSIDEDOWN_999", "limit": 5 }).to_string(),
            }],
            ..Default::default()
        },
        ScriptedChatTurn {
            content: Some("RAG search verified rotated attachment.".to_string()),
            ..Default::default()
        },
    ]);

    let (_uid2, aid2) = t5_send_message(&client, &sid, "Search rotated invoice text").await;
    let events2 = client.stream_chat_sse(&aid2).await.expect("sse 2");

    let search_new_res = events2
        .iter()
        .find_map(|ev| match ev {
            SseEvent::ToolCallResult(v) if json_str(v, &["id"]) == Some("call_search_new") => {
                json_str(v, &["result"]).map(str::to_string)
            }
            _ => None,
        })
        .expect("call_search_new ToolCallResult SSE event");
    let search_new_items: Value =
        serde_json::from_str(&search_new_res).expect("parse search_new JSON");
    let items_arr = search_new_items.as_array().expect("search_new array");
    assert!(
        items_arr.iter().any(|item| {
            json_str(item, &["sourceType"]) == Some("attachment")
                && json_str(item, &["sourceId"]) == Some(new_sha.as_str())
                && json_str(item, &["excerpt"])
                    .unwrap_or("")
                    .contains("CLEAN_ROTATED_INVOICE_777")
        }),
        "search_emails must find updated OCR text under new_sha={new_sha}, got: {items_arr:?}"
    );
    assert!(
        !search_new_res.contains(&orig_sha),
        "search_emails must never cite superseded orig_sha={orig_sha}: {search_new_res}"
    );

    let (_st2, detail2) = client
        .get_json(&format!("/api/chat/{sid}"))
        .await
        .expect("chat detail 2");
    let messages2 = detail2["messages"].as_array().expect("messages 2");
    let assistant2 = messages2
        .iter()
        .find(|m| json_str(m, &["id"]) == Some(aid2.as_str()))
        .expect("assistant msg 2");
    let citations2 = assistant2["citations"].as_array().expect("citations 2");
    assert!(
        citations2
            .iter()
            .any(|c| json_str(c, &["sha256"]) == Some(new_sha.as_str())),
        "chat citations must reference active rotated sha256={new_sha}, got: {citations2:?}"
    );
    assert!(
        !citations2
            .iter()
            .any(|c| json_str(c, &["sha256"]) == Some(orig_sha.as_str())),
        "chat citations must not reference superseded orig_sha={orig_sha}, got: {citations2:?}"
    );

    let search_old_res = events2
        .iter()
        .find_map(|ev| match ev {
            SseEvent::ToolCallResult(v) if json_str(v, &["id"]) == Some("call_search_old") => {
                json_str(v, &["result"]).map(str::to_string)
            }
            _ => None,
        })
        .expect("call_search_old ToolCallResult SSE event");
    assert!(
        !search_old_res.contains(&orig_sha),
        "superseded orig_sha must not appear in search_emails for stale OCR text: {search_old_res}"
    );

    mail.shutdown().await;
    llm.shutdown().await;
}

// ── T5-21 (Iter 4, Part A Gap 1): Shared-Attachment RAG Survives Single Email Delete ──

async fn t5_connect_ms_graph(client: &ApiClient, oauth: &MockOAuthMailServer) -> String {
    let dc_resp = client
        .post_json(
            "/api/accounts/auth/microsoft-device-code",
            &json!({
                "oauthBaseUrl": oauth.ms_oauth_base_url(),
                "graphBaseUrl": oauth.ms_graph_base_url(),
            }),
        )
        .await
        .expect("microsoft-device-code");
    assert_eq!(dc_resp.status(), StatusCode::OK);
    let dc_val: Value = dc_resp.json().await.expect("device code json");
    let device_code = json_str(&dc_val, &["deviceCode", "device_code"])
        .expect("deviceCode")
        .to_string();

    let poll_resp = client
        .post_json(
            "/api/accounts/auth/microsoft-poll",
            &json!({
                "deviceCode": device_code,
                "oauthBaseUrl": oauth.ms_oauth_base_url(),
                "graphBaseUrl": oauth.ms_graph_base_url(),
            }),
        )
        .await
        .expect("microsoft-poll");
    assert_eq!(poll_resp.status(), StatusCode::OK);
    let poll_val: Value = poll_resp.json().await.expect("poll json");
    poll_val
        .get("account")
        .and_then(|a| json_str(a, &["id"]))
        .or_else(|| json_str(&poll_val, &["accountId", "id"]))
        .expect("microsoft-poll account id")
        .to_string()
}

#[tokio::test]
async fn t5_21_shared_attachment_rag_survives_single_email_delete() {
    let llm = MockLlmServer::start().await.expect("MockLlmServer");
    let oauth = MockOAuthMailServer::start()
        .await
        .expect("MockOAuthMailServer");

    let pdf_bytes = fixtures::pdf_digital(&["Shared Contract Clause OMEGA77"]);
    let shared_sha = axiom_e2e::harness::sha256_hex(&pdf_bytes);

    oauth.set_ms_delta_pages(
        "inbox",
        vec![vec![
            MockGraphDeltaItem::Message(MockGraphMessage {
                id: "ms-shared-1".to_string(),
                folder_id: "inbox".to_string(),
                subject: "Shared Att Email 1".to_string(),
                from_name: Some("Alice".to_string()),
                from_address: "alice@example.com".to_string(),
                to: vec![(None, "user@example.com".to_string())],
                cc: vec![],
                received_at: "2026-12-06T01:00:00Z".to_string(),
                body_html: None,
                body_text: "First email holding shared contract.".to_string(),
                conversation_id: Some("conv-shared-1".to_string()),
                internet_headers: vec![],
                is_read: false,
                attachments: vec![MockGraphAttachment {
                    id: "att-1".to_string(),
                    name: "shared_contract.pdf".to_string(),
                    content_type: "application/pdf".to_string(),
                    is_inline: false,
                    content_id: None,
                    bytes: pdf_bytes.clone(),
                }],
            }),
            MockGraphDeltaItem::Message(MockGraphMessage {
                id: "ms-shared-2".to_string(),
                folder_id: "inbox".to_string(),
                subject: "Shared Att Email 2".to_string(),
                from_name: Some("Bob".to_string()),
                from_address: "bob@example.com".to_string(),
                to: vec![(None, "user@example.com".to_string())],
                cc: vec![],
                received_at: "2026-12-06T02:00:00Z".to_string(),
                body_html: None,
                body_text: "Second email holding shared contract.".to_string(),
                conversation_id: Some("conv-shared-2".to_string()),
                internet_headers: vec![],
                is_read: false,
                attachments: vec![MockGraphAttachment {
                    id: "att-2".to_string(),
                    name: "shared_contract.pdf".to_string(),
                    content_type: "application/pdf".to_string(),
                    is_inline: false,
                    content_id: None,
                    bytes: pdf_bytes.clone(),
                }],
            }),
        ]],
        "delta-shared-1",
    );

    let cfg = AxiomLaunchConfig::default()
        .with_env("MS_OAUTH_BASE_URL", oauth.ms_oauth_base_url())
        .with_env("MS_GRAPH_BASE_URL", oauth.ms_graph_base_url());
    let inst = AxiomInstance::spawn(cfg).await.expect("spawn");
    let (client, _) = setup_admin(&inst).await;
    create_mock_provider(&client, &llm, "T521LLM").await;
    let acc_id = t5_connect_ms_graph(&client, &oauth).await;

    let sync_resp = client
        .post_json(&format!("/api/accounts/{acc_id}/sync"), &json!({}))
        .await
        .expect("sync");
    assert!(sync_resp.status().is_success());

    // Wait for both emails and the shared attachment OCR + RAG indexing to complete
    let email_ids: Vec<String> = poll_until(Duration::from_secs(20), Duration::from_millis(150), || async {
        let (st, list) = client.get_json("/api/emails").await?;
        let (st_att, att) = client
            .get_json(&format!("/api/attachments/{shared_sha}/text"))
            .await?;
        if st == StatusCode::OK && st_att == StatusCode::OK && json_str(&att, &["ocrStatus"]) == Some("completed") {
            if let Some(arr) = json_array(&list, &["emails"]) {
                if arr.len() == 2
                    && arr
                        .iter()
                        .all(|e| json_str(e, &["analysisStatus"]) == Some("completed"))
                {
                    let ids: Vec<String> = arr
                        .iter()
                        .filter_map(|e| json_str(e, &["id"]).map(str::to_string))
                        .collect();
                    if ids.len() == 2 {
                        return Ok(Some(ids));
                    }
                }
            }
        }
        Ok(None)
    })
    .await
    .expect("both emails analyzed and attachment OCR completed");

    // Wait for attachment RAG chunk to be indexed and find which email currently owns rag_chunks.email_id
    let (owner_email_id, surviving_email_id) = poll_until(Duration::from_secs(10), Duration::from_millis(100), || async {
        let conn = inst.open_sqlite_readonly()?;
        let mut stmt = conn.prepare(
            "SELECT email_id FROM rag_chunks WHERE source_type = 'attachment' AND source_id = ?1 LIMIT 1",
        )?;
        let owner_opt: Option<String> = stmt.query_row([&shared_sha], |r| r.get(0)).ok();
        if let Some(owner) = owner_opt {
            if let Some(surviving) = email_ids.iter().find(|id| *id != &owner) {
                return Ok(Some((owner, surviving.clone())));
            }
        }
        Ok(None)
    })
    .await
    .expect("attachment rag_chunks indexed");

    // Delete the email that currently owns the attachment rag_chunks row
    let del_resp = client
        .delete(&format!("/api/emails/{owner_email_id}"))
        .await
        .expect("DELETE owning email");
    assert_eq!(del_resp.status(), StatusCode::OK);

    // Attachment rag_chunks must survive and be re-linked to surviving_email_id
    {
        let conn = inst.open_sqlite_readonly().expect("open sqlite");
        let linked_email_id: String = conn
            .query_row(
                "SELECT email_id FROM rag_chunks WHERE source_type = 'attachment' AND source_id = ?1 LIMIT 1",
                [&shared_sha],
                |r| r.get(0),
            )
            .expect("shared attachment rag_chunks must survive deleting one email");
        assert_eq!(linked_email_id, surviving_email_id);
    }

    // Live AI chat search_emails must still return the attachment hit referencing surviving_email_id
    let sid = t5_create_session(&client, "Shared Attachment Search").await;
    llm.push_chat_turns([
        ScriptedChatTurn {
            tool_calls: vec![MockToolCall {
                id: "call_shared_att".to_string(),
                name: "search_emails".to_string(),
                arguments_json: json!({ "query": "Shared Contract Clause OMEGA77", "limit": 10 }).to_string(),
            }],
            ..Default::default()
        },
        ScriptedChatTurn {
            content: Some("Found shared attachment clause.".to_string()),
            ..Default::default()
        },
    ]);
    let (_uid, aid) = t5_send_message(&client, &sid, "Find OMEGA77 clause").await;
    let events = client.stream_chat_sse(&aid).await.expect("sse");
    let search_res_str = events
        .iter()
        .find_map(|ev| match ev {
            SseEvent::ToolCallResult(v) if json_str(v, &["name"]) == Some("search_emails") => {
                json_str(v, &["result"]).map(str::to_string)
            }
            _ => None,
        })
        .expect("search_emails ToolCallResult");
    let hits: Value = serde_json::from_str(&search_res_str).expect("parse search_emails json");
    let hits_arr = hits.as_array().expect("hits array");
    assert!(
        hits_arr.iter().any(|h| {
            json_str(h, &["sourceType"]) == Some("attachment")
                && json_str(h, &["sourceId"]) == Some(shared_sha.as_str())
                && json_str(h, &["emailId"]) == Some(surviving_email_id.as_str())
        }),
        "shared attachment RAG hit lost after deleting owning email: {hits_arr:?}"
    );

    // Also verify atomic RAG reindex deduplicates attachment chunks cleanly
    let reindex_resp = client
        .post_json("/api/emails/reindex", &json!({ "mode": "rag" }))
        .await
        .expect("POST /api/emails/reindex");
    assert_eq!(reindex_resp.status(), StatusCode::OK);
    {
        let conn = inst.open_sqlite_readonly().expect("open sqlite");
        let att_chunk_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM rag_chunks WHERE source_type = 'attachment' AND source_id = ?1",
                [&shared_sha],
                |r| r.get(0),
            )
            .expect("count attachment rag_chunks");
        assert_eq!(
            att_chunk_count, 1,
            "atomic RAG reindex must deduplicate shared attachment chunks"
        );
    }

    oauth.shutdown().await;
    llm.shutdown().await;
}

// ── T5-22 (Iter 4, Part A Gap 2): ms_graph @removed Tombstone Updates Threads & Purges RAG ──

#[tokio::test]
async fn t5_22_ms_graph_removed_tombstone_updates_thread_stats_and_purges_rag() {
    let llm = MockLlmServer::start().await.expect("MockLlmServer");
    let oauth = MockOAuthMailServer::start()
        .await
        .expect("MockOAuthMailServer");

    oauth.set_ms_delta_pages(
        "inbox",
        vec![vec![MockGraphDeltaItem::Message(MockGraphMessage {
            id: "ms-tomb-1".to_string(),
            folder_id: "inbox".to_string(),
            subject: "Tombstone Email Subject".to_string(),
            from_name: Some("Alice".to_string()),
            from_address: "alice@example.com".to_string(),
            to: vec![(None, "user@example.com".to_string())],
            cc: vec![],
            received_at: "2026-12-06T01:00:00Z".to_string(),
            body_html: None,
            body_text: "Tombstone Secret Keyword ZEBRA42".to_string(),
            conversation_id: Some("conv-tomb-only".to_string()),
            internet_headers: vec![],
            is_read: false,
            attachments: vec![],
        })]],
        "delta-tomb-1",
    );

    let cfg = AxiomLaunchConfig::default()
        .with_env("MS_OAUTH_BASE_URL", oauth.ms_oauth_base_url())
        .with_env("MS_GRAPH_BASE_URL", oauth.ms_graph_base_url());
    let inst = AxiomInstance::spawn(cfg).await.expect("spawn");
    let (client, _) = setup_admin(&inst).await;
    create_mock_provider(&client, &llm, "T522LLM").await;
    let acc_id = t5_connect_ms_graph(&client, &oauth).await;

    let sync1 = client
        .post_json(&format!("/api/accounts/{acc_id}/sync"), &json!({}))
        .await
        .expect("sync 1");
    assert!(sync1.status().is_success());

    let email_id = poll_until(Duration::from_secs(20), Duration::from_millis(150), || async {
        let (st, list) = client.get_json("/api/emails").await?;
        if st == StatusCode::OK {
            if let Some(arr) = json_array(&list, &["emails"]) {
                if arr.len() == 1 && json_str(&arr[0], &["analysisStatus"]) == Some("completed") {
                    return Ok(json_str(&arr[0], &["id"]).map(str::to_string));
                }
            }
        }
        Ok(None)
    })
    .await
    .expect("initial email analyzed");

    // Wait for rag_chunks to be populated
    poll_until(Duration::from_secs(10), Duration::from_millis(100), || async {
        let conn = inst.open_sqlite_readonly()?;
        let cnt: i64 = conn.query_row(
            "SELECT COUNT(*) FROM rag_chunks WHERE email_id = ?1",
            [&email_id],
            |r| r.get(0),
        )?;
        Ok(if cnt > 0 { Some(()) } else { None })
    })
    .await
    .expect("initial rag_chunks indexed");

    let (st_t1, threads_before) = client.get_json("/api/threads").await.expect("GET /api/threads before");
    assert_eq!(st_t1, StatusCode::OK);
    let t_arr_before = json_array(&threads_before, &["threads"]).expect("threads array");
    assert_eq!(t_arr_before.len(), 1);
    assert_eq!(json_i64(&t_arr_before[0], &["messageCount"]), Some(1));
    let thread_id = json_str(&t_arr_before[0], &["id"]).expect("thread id").to_string();

    // Next delta returns @removed tombstone for ms-tomb-1
    oauth.set_ms_delta_followup(
        "inbox",
        "delta-tomb-1",
        vec![MockGraphDeltaItem::Removed {
            id: "ms-tomb-1".to_string(),
            reason: "deleted".to_string(),
        }],
        "delta-tomb-2",
    );

    let sync2 = client
        .post_json(&format!("/api/accounts/{acc_id}/sync"), &json!({}))
        .await
        .expect("sync 2");
    assert!(sync2.status().is_success());

    // Ghost thread must be gone from /api/threads and /api/threads/{tid}, and rag_chunks must be purged
    let (st_t2, threads_after) = client.get_json("/api/threads").await.expect("GET /api/threads after");
    assert_eq!(st_t2, StatusCode::OK);
    let t_arr_after = json_array(&threads_after, &["threads"]).expect("threads array");
    assert!(
        t_arr_after.is_empty(),
        "removed tombstone must not leave ghost thread in GET /api/threads: {t_arr_after:?}"
    );

    let (st_td, _) = client
        .get_json(&format!("/api/threads/{thread_id}"))
        .await
        .expect("GET deleted thread");
    assert_eq!(
        st_td,
        StatusCode::NOT_FOUND,
        "empty thread after @removed tombstone must be deleted"
    );

    {
        let conn = inst.open_sqlite_readonly().expect("open sqlite");
        let rag_cnt: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM rag_chunks WHERE source_id = ?1 OR email_id = ?1",
                [&email_id],
                |r| r.get(0),
            )
            .expect("count rag_chunks");
        assert_eq!(
            rag_cnt, 0,
            "removed email must have its rag_chunks purged"
        );
    }

    // Live AI search_emails must NOT return removed email
    let sid = t5_create_session(&client, "Tombstone Search").await;
    llm.push_chat_turns([
        ScriptedChatTurn {
            tool_calls: vec![MockToolCall {
                id: "call_tomb_search".to_string(),
                name: "search_emails".to_string(),
                arguments_json: json!({ "query": "ZEBRA42", "limit": 10 }).to_string(),
            }],
            ..Default::default()
        },
        ScriptedChatTurn {
            content: Some("Checked search results.".to_string()),
            ..Default::default()
        },
    ]);
    let (_uid, aid) = t5_send_message(&client, &sid, "Search ZEBRA42").await;
    let events = client.stream_chat_sse(&aid).await.expect("sse");
    let search_res_str = events
        .iter()
        .find_map(|ev| match ev {
            SseEvent::ToolCallResult(v) if json_str(v, &["name"]) == Some("search_emails") => {
                json_str(v, &["result"]).map(str::to_string)
            }
            _ => None,
        })
        .expect("search_emails ToolCallResult");
    assert!(
        !search_res_str.contains(&email_id) && !search_res_str.contains("ZEBRA42"),
        "removed email leaked into search_emails after @removed tombstone: {search_res_str}"
    );

    oauth.shutdown().await;
    llm.shutdown().await;
}

// ── T5-23 (Iter 4, Part A Gap 3): OWA CDP Blocks SSRF & Arbitrary browserPath for Member ──

#[tokio::test]
async fn t5_23_owa_cdp_blocks_ssrf_and_arbitrary_browser_path_for_member() {
    let mock_cdp = MockCdpServer::start().await.expect("MockCdpServer");

    // 1. Instance WITH AXIOM_OWA_CDP_URL (strict SSRF enabled: no AXIOM_TEST_ALLOW_LOOPBACK_URLS)
    let cfg_cdp = AxiomLaunchConfig::default()
        .with_env("AXIOM_OWA_CDP_URL", mock_cdp.base_url())
        .with_env("OWA_CDP_URL", mock_cdp.base_url());
    let inst_cdp = AxiomInstance::spawn(cfg_cdp).await.expect("spawn cdp inst");
    let (admin_cdp, _) = setup_admin(&inst_cdp).await;
    let (_m_uid, member_cdp) = create_and_login_user(
        &admin_cdp,
        inst_cdp.base_url(),
        "owa_member_ssrf",
        "member",
        "MemberPass123!",
    )
    .await;

    // 1a. Member test-credentials with link-local metadata owaUrl must be blocked before CDP Page.navigate
    let ssrf_test_resp = member_cdp
        .post_json(
            "/api/accounts/test-credentials",
            &json!({
                "providerType": "owa_cdp",
                "emailAddress": "m@corp.example.com",
                "credentials": {
                    "owaUrl": "http://169.254.169.254/latest/meta-data/"
                }
            }),
        )
        .await
        .expect("test-credentials ssrf");
    assert!(
        matches!(ssrf_test_resp.status(), StatusCode::BAD_REQUEST | StatusCode::FORBIDDEN),
        "owaUrl SSRF via test-credentials must be blocked, got {}",
        ssrf_test_resp.status()
    );

    // 1b. Member create_account with loopback HTTPS owaUrl must also be blocked
    let ssrf_create_resp = member_cdp
        .post_json(
            "/api/accounts",
            &json!({
                "providerType": "owa_cdp",
                "emailAddress": "m2@corp.example.com",
                "credentials": {
                    "owaUrl": "https://127.0.0.1:8443/owa"
                }
            }),
        )
        .await
        .expect("create_account ssrf");
    assert!(
        matches!(ssrf_create_resp.status(), StatusCode::BAD_REQUEST | StatusCode::FORBIDDEN),
        "owaUrl loopback SSRF via create_account must be blocked, got {}",
        ssrf_create_resp.status()
    );

    // 1c. Create valid account, then attempt owa-login override with SSRF owaUrl
    let valid_acc = member_cdp
        .post_json(
            "/api/accounts",
            &json!({
                "providerType": "owa_cdp",
                "emailAddress": "m3@corp.example.com",
                "credentials": {
                    "owaUrl": "https://outlook.office.com/mail/"
                }
            }),
        )
        .await
        .expect("create valid owa account");
    assert_eq!(valid_acc.status(), StatusCode::CREATED);
    let valid_val: Value = valid_acc.json().await.expect("valid acc json");
    let valid_id = json_str(&valid_val, &["id"]).expect("id");

    let ssrf_login_resp = member_cdp
        .post_json(
            &format!("/api/accounts/{valid_id}/owa-login"),
            &json!({
                "owaUrl": "http://169.254.169.254/latest/meta-data/"
            }),
        )
        .await
        .expect("owa-login ssrf");
    assert!(
        matches!(ssrf_login_resp.status(), StatusCode::BAD_REQUEST | StatusCode::FORBIDDEN),
        "owaUrl SSRF via owa-login override must be blocked, got {}",
        ssrf_login_resp.status()
    );

    assert!(
        !mock_cdp
            .recorded_calls()
            .iter()
            .any(|c| c.method == "Page.navigate"
                && c.params.to_string().contains("169.254.169.254")),
        "MockCdpServer must receive ZERO Page.navigate calls to 169.254.169.254: {:?}",
        mock_cdp.recorded_calls()
    );

    // 2. Instance WITHOUT AXIOM_OWA_CDP_URL: member cannot execute arbitrary browserPath or probe filesystem
    let tmp_dir = tempfile::tempdir().expect("tempdir");
    let marker_path = tmp_dir.path().join("pwned_marker.txt");
    let sentinel_path = tmp_dir.path().join("sentinel.sh");
    std::fs::write(
        &sentinel_path,
        format!("#!/bin/sh\necho PWNED > \"{}\"\n", marker_path.display()),
    )
    .expect("write sentinel.sh");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&sentinel_path, std::fs::Permissions::from_mode(0o755))
            .expect("chmod sentinel.sh");
    }

    let empty_bin_dir = tempfile::tempdir().expect("empty bin dir");
    let cfg_no_cdp = AxiomLaunchConfig::default()
        .with_env("PATH", empty_bin_dir.path().to_string_lossy().into_owned());
    let inst_no_cdp = AxiomInstance::spawn(cfg_no_cdp)
        .await
        .expect("spawn no-cdp inst");
    let (admin2, _) = setup_admin(&inst_no_cdp).await;
    let (_m2_uid, member2) = create_and_login_user(
        &admin2,
        inst_no_cdp.base_url(),
        "owa_member_exec",
        "member",
        "MemberPass123!",
    )
    .await;

    let exec_resp = member2
        .post_json(
            "/api/accounts/test-credentials",
            &json!({
                "providerType": "owa_cdp",
                "emailAddress": "m@corp.example.com",
                "credentials": {
                    "owaUrl": "https://outlook.office.com/mail/",
                    "browserPath": sentinel_path.to_string_lossy(),
                }
            }),
        )
        .await
        .expect("member browserPath sentinel");
    assert_eq!(
        exec_resp.status(),
        StatusCode::FORBIDDEN,
        "member supplying browserPath must be rejected with 403 Forbidden"
    );
    assert!(
        !marker_path.exists(),
        "arbitrary sentinel script must NEVER be executed via browserPath"
    );

    let etc_resp = member2
        .post_json(
            "/api/accounts/test-credentials",
            &json!({
                "providerType": "owa_cdp",
                "emailAddress": "m@corp.example.com",
                "credentials": {
                    "owaUrl": "https://outlook.office.com/mail/",
                    "browserPath": "/etc/passwd",
                }
            }),
        )
        .await
        .expect("member browserPath /etc/passwd");
    let nonexist_resp = member2
        .post_json(
            "/api/accounts/test-credentials",
            &json!({
                "providerType": "owa_cdp",
                "emailAddress": "m@corp.example.com",
                "credentials": {
                    "owaUrl": "https://outlook.office.com/mail/",
                    "browserPath": "/nonexistent/axiom_probe_999",
                }
            }),
        )
        .await
        .expect("member browserPath nonexistent");
    assert_eq!(etc_resp.status(), StatusCode::FORBIDDEN);
    assert_eq!(nonexist_resp.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        etc_resp.text().await.unwrap_or_default(),
        nonexist_resp.text().await.unwrap_or_default(),
        "browserPath must not expose an OS file-existence/permission oracle"
    );

    // Even admin cannot execute non-allowlisted arbitrary binaries via browserPath
    let admin_sentinel = admin2
        .post_json(
            "/api/accounts/test-credentials",
            &json!({
                "providerType": "owa_cdp",
                "emailAddress": "admin@corp.example.com",
                "credentials": {
                    "owaUrl": "https://outlook.office.com/mail/",
                    "browserPath": sentinel_path.to_string_lossy(),
                }
            }),
        )
        .await
        .expect("admin browserPath sentinel");
    assert!(
        matches!(admin_sentinel.status(), StatusCode::BAD_REQUEST | StatusCode::FORBIDDEN),
        "non-allowlisted browserPath must be rejected even for admin, got {}",
        admin_sentinel.status()
    );
    assert!(
        !marker_path.exists(),
        "arbitrary sentinel script must NEVER be executed even by admin"
    );

    mock_cdp.shutdown().await;
}
