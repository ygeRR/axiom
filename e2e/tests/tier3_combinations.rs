use std::io::{Cursor, Read as _};
use std::time::Duration;

use axiom_e2e::fixtures::{
    eml_multipart, eml_multipart_recent, pdf_digital, png_text_card, EmlAttachment,
    DIGITAL_PDF_SAMPLE_PAGE, TURKISH_SAMPLE_TEXT,
};
use axiom_e2e::harness::{
    json_array, json_bool, json_i64, json_str, poll_until, sha256_hex, ApiClient, AxiomInstance,
    AxiomLaunchConfig, SseEvent,
};
use axiom_e2e::mocks::imap_smtp::MockImapSmtpServer;
use axiom_e2e::mocks::llm::{MockLlmServer, MockToolCall, ScriptedChatTurn};
use axiom_e2e::mocks::oauth_mail::{
    MockGmailMessage, MockGraphDeltaItem, MockGraphMessage, MockOAuthMailServer,
};
use axiom_e2e::mocks::telegram_webhook::MockTelegramWebhookServer;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine as _;
use calamine::{open_workbook_from_rs, Data, Reader, Xlsx};
use chrono::{Timelike as _, Utc};
use lopdf::Document as PdfDocument;
use quick_xml::events::Event as XmlEvent;
use quick_xml::Reader as XmlReader;
use reqwest::StatusCode;
use serde_json::{json, Value};
use unicode_normalization::is_nfc;
use zip::ZipArchive;

// ── Shared Helpers ───────────────────────────────────────────────────────────

async fn boot_admin_with_env(envs: &[(&str, String)]) -> (AxiomInstance, ApiClient) {
    let mut cfg = AxiomLaunchConfig::default();
    for (k, v) in envs {
        cfg = cfg.with_env(*k, v.clone());
    }
    let instance = AxiomInstance::spawn(cfg)
        .await
        .expect("spawn AxiomInstance");
    let mut client = instance.client();
    client
        .setup_admin("admin", Some("E2E Admin"), "StrongPass123!")
        .await
        .expect("setup_admin");
    (instance, client)
}

async fn boot_admin_default() -> (AxiomInstance, ApiClient) {
    boot_admin_with_env(&[]).await
}

fn oauth_envs(oauth: &MockOAuthMailServer) -> Vec<(&'static str, String)> {
    vec![
        ("AXIOM_MS_OAUTH_URL", oauth.ms_oauth_base_url()),
        ("MS_OAUTH_BASE_URL", oauth.ms_oauth_base_url()),
        ("AXIOM_MS_GRAPH_URL", oauth.ms_graph_base_url()),
        ("MS_GRAPH_BASE_URL", oauth.ms_graph_base_url()),
        ("AXIOM_GMAIL_OAUTH_URL", oauth.gmail_oauth_base_url()),
        ("GMAIL_OAUTH_BASE_URL", oauth.gmail_oauth_base_url()),
        ("GOOGLE_OAUTH_BASE_URL", oauth.gmail_oauth_base_url()),
        ("AXIOM_GMAIL_API_URL", oauth.gmail_api_base_url()),
        ("GMAIL_API_BASE_URL", oauth.gmail_api_base_url()),
    ]
}

fn telegram_envs(tg: &MockTelegramWebhookServer) -> Vec<(&'static str, String)> {
    vec![
        ("TELEGRAM_API_BASE", tg.base_url()),
        ("AXIOM_TELEGRAM_API_URL", tg.base_url()),
        ("TZ", "UTC".to_string()),
    ]
}

fn extract_id(val: &Value) -> Option<String> {
    json_str(val, &["id"])
        .or_else(|| val.get("provider").and_then(|v| json_str(v, &["id"])))
        .or_else(|| val.get("account").and_then(|v| json_str(v, &["id"])))
        .or_else(|| val.get("rule").and_then(|v| json_str(v, &["id"])))
        .or_else(|| val.get("template").and_then(|v| json_str(v, &["id"])))
        .or_else(|| val.get("channel").and_then(|v| json_str(v, &["id"])))
        .or_else(|| val.get("action").and_then(|v| json_str(v, &["id"])))
        .or_else(|| val.get("contact").and_then(|v| json_str(v, &["id"])))
        .or_else(|| val.get("session").and_then(|v| json_str(v, &["id"])))
        .map(ToOwned::to_owned)
}

async fn create_provider(
    client: &ApiClient,
    mock_llm: &MockLlmServer,
    name: &str,
    is_default: bool,
) -> String {
    let payload = json!({
        "name": name,
        "providerKind": "openai",
        "baseUrl": mock_llm.openai_v1_url(),
        "apiKey": "sk-mock-e2e-key",
        "chatModel": "qwen3:8b",
        "visionModel": "qwen2.5vl:7b",
        "embeddingModel": "bge-m3",
        "isDefault": is_default,
    });
    let resp = client
        .post_json("/api/providers", &payload)
        .await
        .expect("POST /api/providers");
    let status = resp.status();
    let body = resp.text().await.expect("provider body");
    assert!(
        status.is_success(),
        "POST /api/providers failed ({status}): {body}"
    );
    let val: Value = serde_json::from_str(&body).expect("provider json");
    extract_id(&val).expect("provider id")
}

async fn create_imap_account(
    client: &ApiClient,
    mock_imap: &MockImapSmtpServer,
    email: &str,
    provider_id: Option<&str>,
    two_way_sync: bool,
    auto_draft_replies: bool,
) -> String {
    let mut payload = json!({
        "providerType": "imap",
        "emailAddress": email,
        "displayName": "E2E IMAP",
        "credentials": {
            "host": mock_imap.host(),
            "port": mock_imap.imap_port(),
            "username": email,
            "password": "imap-password-123",
            "tls": false,
            "useTls": false,
            "imapHost": mock_imap.host(),
            "imapPort": mock_imap.imap_port(),
            "smtpHost": mock_imap.host(),
            "smtpPort": mock_imap.smtp_port(),
        },
        "smtpConfig": {
            "host": mock_imap.host(),
            "port": mock_imap.smtp_port(),
            "username": email,
            "password": "imap-password-123",
            "tls": false,
            "useTls": false,
        },
        "selectedFolders": ["INBOX"],
        "twoWaySync": two_way_sync,
        "autoDraftReplies": auto_draft_replies,
        "isEnabled": true,
    });
    if let Some(pid) = provider_id {
        payload["llmProviderId"] = Value::String(pid.to_string());
    }
    let resp = client
        .post_json("/api/accounts", &payload)
        .await
        .expect("POST /api/accounts");
    let status = resp.status();
    let body = resp.text().await.expect("account body");
    assert!(
        status.is_success(),
        "POST /api/accounts failed ({status}): {body}"
    );
    let val: Value = serde_json::from_str(&body).expect("account json");
    extract_id(&val).expect("account id")
}

async fn connect_gmail_account(client: &ApiClient, initial_sync_days: Option<u32>) -> String {
    let url_resp = client
        .post_json(
            "/api/accounts/auth/gmail-url",
            &json!({
                "clientId": "mock-gmail-client-id",
                "clientSecret": "mock-gmail-client-secret",
                "redirectUri": "http://127.0.0.1/callback",
            }),
        )
        .await
        .expect("POST /api/accounts/auth/gmail-url");
    let url_status = url_resp.status();
    let url_body = url_resp.text().await.expect("gmail-url body");
    assert!(
        url_status.is_success(),
        "gmail-url failed ({url_status}): {url_body}"
    );
    let url_val: Value = serde_json::from_str(&url_body).expect("gmail-url json");
    let state = json_str(&url_val, &["state"]).map(ToOwned::to_owned);

    let mut ex_payload = json!({
        "code": "mock-gmail-auth-code",
        "clientId": "mock-gmail-client-id",
        "clientSecret": "mock-gmail-client-secret",
        "redirectUri": "http://127.0.0.1/callback",
    });
    if let Some(st) = state {
        ex_payload["state"] = Value::String(st);
    }
    if let Some(days) = initial_sync_days {
        ex_payload["initialSyncDays"] = json!(days);
    }
    let ex_resp = client
        .post_json("/api/accounts/auth/gmail-exchange", &ex_payload)
        .await
        .expect("POST /api/accounts/auth/gmail-exchange");
    let ex_status = ex_resp.status();
    let ex_body = ex_resp.text().await.expect("gmail-exchange body");
    assert!(
        ex_status.is_success(),
        "gmail-exchange failed ({ex_status}): {ex_body}"
    );
    let ex_val: Value = serde_json::from_str(&ex_body).expect("gmail-exchange json");
    extract_id(&ex_val).expect("gmail account id")
}

async fn connect_ms_account(client: &ApiClient) -> String {
    let dc_resp = client
        .post_json(
            "/api/accounts/auth/microsoft-device-code",
            &json!({ "clientId": "mock-ms-client-id", "tenantId": "common" }),
        )
        .await
        .expect("POST /api/accounts/auth/microsoft-device-code");
    let dc_status = dc_resp.status();
    let dc_body = dc_resp.text().await.expect("microsoft-device-code body");
    assert!(
        dc_status.is_success(),
        "microsoft-device-code failed ({dc_status}): {dc_body}"
    );
    let dc_val: Value = serde_json::from_str(&dc_body).expect("device code json");
    let device_code = json_str(&dc_val, &["deviceCode", "device_code"])
        .expect("deviceCode")
        .to_string();

    poll_until(
        Duration::from_secs(10),
        Duration::from_millis(100),
        || async {
            let poll_resp = client
                .post_json(
                    "/api/accounts/auth/microsoft-poll",
                    &json!({ "deviceCode": device_code }),
                )
                .await?;
            let status = poll_resp.status();
            let body = poll_resp.text().await?;
            if !status.is_success() {
                return Err(anyhow::anyhow!("microsoft-poll failed ({status}): {body}"));
            }
            let val: Value = serde_json::from_str(&body)?;
            if json_str(&val, &["status"]) == Some("success") {
                Ok(extract_id(&val))
            } else {
                Ok(None)
            }
        },
    )
    .await
    .expect("microsoft device code poll success")
}

async fn trigger_sync_and_wait_emails(
    client: &ApiClient,
    account_id: &str,
    expected_count: usize,
) -> Vec<Value> {
    let resp = client
        .post_json(&format!("/api/accounts/{account_id}/sync"), &json!({}))
        .await
        .expect("POST /api/accounts/{id}/sync");
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    assert!(
        status.is_success(),
        "POST /api/accounts/{account_id}/sync failed ({status}): {body}"
    );

    poll_until(
        Duration::from_secs(20),
        Duration::from_millis(100),
        || async {
            let (st, val) = client
                .get_json(&format!("/api/emails?accountId={account_id}&limit=100"))
                .await?;
            if !st.is_success() {
                return Ok(None);
            }
            let list = json_array(&val, &["emails"])
                .cloned()
                .or_else(|| val.as_array().cloned())
                .unwrap_or_default();
            if list.len() >= expected_count {
                Ok(Some(list))
            } else {
                Ok(None)
            }
        },
    )
    .await
    .expect("timed out waiting for synced emails")
}

async fn wait_email_analysis_status(
    client: &ApiClient,
    email_id: &str,
    expected_statuses: &[&str],
) -> Value {
    poll_until(
        Duration::from_secs(20),
        Duration::from_millis(100),
        || async {
            let (st, val) = client.get_json(&format!("/api/emails/{email_id}")).await?;
            if st != StatusCode::OK {
                return Ok(None);
            }
            let status_str = json_str(&val, &["analysisStatus", "analysis_status"]).unwrap_or("");
            if expected_statuses.contains(&status_str) {
                Ok(Some(val))
            } else {
                Ok(None)
            }
        },
    )
    .await
    .unwrap_or_else(|e| {
        panic!("email {email_id} did not reach analysisStatus {expected_statuses:?}: {e}")
    })
}

async fn fetch_email_detail(client: &ApiClient, email_id: &str) -> Value {
    let (status, val) = client
        .get_json(&format!("/api/emails/{email_id}"))
        .await
        .expect("GET /api/emails/{id}");
    assert_eq!(status, StatusCode::OK, "email detail failed: {val}");
    val
}

async fn wait_attachment_ocr_done(client: &ApiClient, sha256: &str) -> Value {
    poll_until(
        Duration::from_secs(20),
        Duration::from_millis(100),
        || async {
            let (st, val) = client
                .get_json(&format!("/api/attachments/{sha256}"))
                .await?;
            if st != StatusCode::OK {
                return Ok(None);
            }
            let ocr_status = json_str(&val, &["ocrStatus", "ocr_status"]).unwrap_or("");
            if matches!(ocr_status, "completed" | "processed" | "failed" | "skipped") {
                Ok(Some(val))
            } else {
                Ok(None)
            }
        },
    )
    .await
    .unwrap_or_else(|e| panic!("attachment {sha256} OCR did not finish: {e}"))
}

async fn create_chat_session(
    client: &ApiClient,
    title: &str,
    account_scope_id: Option<&str>,
) -> String {
    let mut payload = json!({ "title": title });
    if let Some(scope) = account_scope_id {
        payload["accountScopeId"] = Value::String(scope.to_string());
    }
    let resp = client
        .post_json("/api/chat", &payload)
        .await
        .expect("POST /api/chat");
    let status = resp.status();
    let body = resp.text().await.expect("chat session body");
    assert!(
        status.is_success(),
        "POST /api/chat failed ({status}): {body}"
    );
    let val: Value = serde_json::from_str(&body).expect("chat session json");
    extract_id(&val).expect("chat session id")
}

async fn send_chat_and_stream(
    client: &ApiClient,
    session_id: &str,
    question: &str,
) -> (String, String, Vec<SseEvent>) {
    let resp = client
        .post_json(
            &format!("/api/chat/{session_id}/message"),
            &json!({ "question": question }),
        )
        .await
        .expect("POST /api/chat/{id}/message");
    let status = resp.status();
    let body = resp.text().await.expect("send message body");
    assert!(
        status.is_success(),
        "POST /api/chat/{session_id}/message failed ({status}): {body}"
    );
    let val: Value = serde_json::from_str(&body).expect("send message json");
    let user_msg_id = json_str(&val, &["userMsgId", "userMessageId"])
        .unwrap_or_default()
        .to_string();
    let assistant_msg_id = json_str(&val, &["assistantMsgId", "messageId", "id"])
        .expect("assistantMsgId")
        .to_string();
    let events = client
        .stream_chat_sse(&assistant_msg_id)
        .await
        .expect("stream_chat_sse");
    (user_msg_id, assistant_msg_id, events)
}

async fn create_telegram_channel(
    client: &ApiClient,
    bot_token: &str,
    authorized_chat_ids: &[&str],
) -> String {
    let chat_id = authorized_chat_ids.first().copied().unwrap_or("1000");
    let resp = client
        .post_json(
            "/api/channels",
            &json!({
                "kind": "telegram",
                "name": "E2E Telegram",
                "isEnabled": true,
                "config": {
                    "botToken": bot_token,
                    "chatId": chat_id,
                    "authorizedChatIds": authorized_chat_ids,
                }
            }),
        )
        .await
        .expect("POST /api/channels");
    let status = resp.status();
    let body = resp.text().await.expect("channel body");
    assert!(
        status.is_success(),
        "POST /api/channels failed ({status}): {body}"
    );
    let val: Value = serde_json::from_str(&body).expect("channel json");
    extract_id(&val).expect("channel id")
}

async fn fetch_actions(client: &ApiClient, query: &str) -> Vec<Value> {
    let path = if query.is_empty() {
        "/api/actions".to_string()
    } else {
        format!("/api/actions?{query}")
    };
    let (status, val) = client.get_json(&path).await.expect("GET /api/actions");
    assert_eq!(status, StatusCode::OK, "GET {path} failed: {val}");
    json_array(&val, &["actions"])
        .cloned()
        .or_else(|| val.as_array().cloned())
        .unwrap_or_default()
}

async fn fetch_contacts(client: &ApiClient, query: &str) -> Vec<Value> {
    let path = if query.is_empty() {
        "/api/contacts".to_string()
    } else {
        format!("/api/contacts?{query}")
    };
    let (status, val) = client.get_json(&path).await.expect("GET /api/contacts");
    assert_eq!(status, StatusCode::OK, "GET {path} failed: {val}");
    json_array(&val, &["contacts"])
        .cloned()
        .or_else(|| val.as_array().cloned())
        .unwrap_or_default()
}

fn compute_quiet_hours_pair() -> ((u8, u8), (u8, u8)) {
    let now_hour = Utc::now().hour() as u8;
    let active = if now_hour < 12 {
        (22u8, (now_hour + 2).min(21))
    } else {
        (now_hour - 1, 1u8)
    };
    let inactive = ((now_hour + 2) % 24, (now_hour + 4) % 24);
    (active, inactive)
}

fn assert_valid_turkish_pdf(bytes: &[u8]) {
    assert!(
        bytes.starts_with(b"%PDF-1."),
        "expected %PDF-1. header, got {:?}",
        &bytes[..bytes.len().min(16)]
    );
    let tail_start = bytes.len().saturating_sub(64);
    let tail = String::from_utf8_lossy(&bytes[tail_start..]);
    assert!(
        tail.contains("%%EOF"),
        "expected %%EOF trailer in PDF tail, got {tail:?}"
    );
    let doc = PdfDocument::load_mem(bytes).expect("lopdf parse exported PDF");
    assert!(
        !doc.get_pages().is_empty(),
        "expected at least 1 page in exported PDF"
    );
    let has_font_meta = doc.objects.values().any(|obj| {
        obj.as_dict()
            .map(|d| d.has(b"FontDescriptor") || d.has(b"ToUnicode"))
            .unwrap_or(false)
    });
    assert!(
        has_font_meta,
        "expected /FontDescriptor or /ToUnicode in UTF-8 Turkish PDF"
    );
}

fn assert_valid_docx_contains(bytes: &[u8], needles: &[&str]) {
    assert!(
        bytes.starts_with(b"PK\x03\x04"),
        "expected ZIP magic header on DOCX"
    );
    let mut archive = ZipArchive::new(Cursor::new(bytes)).expect("open DOCX ZipArchive");
    assert!(
        archive.by_name("[Content_Types].xml").is_ok(),
        "DOCX missing [Content_Types].xml"
    );
    let mut doc_xml = String::new();
    archive
        .by_name("word/document.xml")
        .expect("DOCX missing word/document.xml")
        .read_to_string(&mut doc_xml)
        .expect("read word/document.xml");

    let mut reader = XmlReader::from_str(&doc_xml);
    let mut extracted = String::new();
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(XmlEvent::Text(e)) => {
                extracted.push_str(&e.unescape().expect("unescape DOCX text"));
                extracted.push(' ');
            }
            Ok(XmlEvent::Eof) => break,
            Err(e) => panic!("DOCX XML parse error: {e}"),
            _ => {}
        }
        buf.clear();
    }
    for needle in needles {
        assert!(
            extracted.contains(needle) || doc_xml.contains(needle),
            "expected DOCX text to contain {needle:?}, got: {extracted}"
        );
    }
}

fn extract_attachment_download_url(html: &str) -> Option<String> {
    let marker = "/api/attachments/download";
    let start = html.find(marker)?;
    let rest = &html[start..];
    let end = rest
        .find(|c: char| c == '"' || c == '\'' || c.is_whitespace() || c == '>')
        .unwrap_or(rest.len());
    Some(rest[..end].replace("&amp;", "&"))
}

fn decode_quoted_printable(input: &str) -> Vec<u8> {
    let joined = input.replace("=\r\n", "").replace("=\n", "");
    let bytes = joined.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'='
            && i + 2 < bytes.len()
            && bytes[i + 1].is_ascii_hexdigit()
            && bytes[i + 2].is_ascii_hexdigit()
        {
            if let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex_str, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

fn mime_text_contains(raw_mime: &str, needle: &str) -> bool {
    if raw_mime.contains(needle) {
        return true;
    }
    // Check quoted-printable decoding across full MIME message
    let full_qp = decode_quoted_printable(raw_mime);
    if String::from_utf8_lossy(&full_qp).contains(needle) {
        return true;
    }
    // Check base64-encoded and quoted-printable MIME parts separated by blank lines
    let normalized = raw_mime.replace("\r\n", "\n");
    for block in normalized.split("\n\n") {
        let qp_block: String = block
            .lines()
            .filter(|l| !l.trim_start().starts_with("--"))
            .collect::<Vec<_>>()
            .join("\n");
        let qp_decoded = decode_quoted_printable(&qp_block);
        if String::from_utf8_lossy(&qp_decoded).contains(needle) {
            return true;
        }
        let compact: String = block
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with("--"))
            .collect();
        if compact.len() >= 8 {
            if let Ok(decoded) = BASE64_STANDARD.decode(&compact) {
                if let Ok(text) = String::from_utf8(decoded) {
                    if text.contains(needle) {
                        return true;
                    }
                }
            }
        }
    }
    false
}

fn sse_contains_tool(events: &[SseEvent], tool_name: &str) -> bool {
    events.iter().any(|ev| match ev {
        SseEvent::ToolCallStart(v) | SseEvent::ToolCallResult(v) => {
            v.to_string().contains(tool_name)
        }
        _ => false,
    })
}

fn find_email_by_subject<'a>(emails: &'a [Value], subject_substr: &str) -> &'a Value {
    emails
        .iter()
        .find(|e| {
            json_str(e, &["subject"])
                .map(|s| s.contains(subject_substr))
                .unwrap_or(false)
        })
        .unwrap_or_else(|| {
            panic!("expected email containing subject {subject_substr:?} in {emails:?}")
        })
}

// ── T3-01 .. T3-22 Pairwise Combination Tests ─────────────────────────────────

#[tokio::test]
async fn t3_01_imap_pipeline_rule_override_cas_and_actions() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    mock_llm.set_default_analysis_json(
        json!({
            "classification": "informational",
            "priority": "low",
            "sentiment": "neutral",
            "summary": "Vendor invoice summary",
            "actionItems": [
                { "task": "Review invoice", "deadline": "2026-12-15T10:00:00Z" }
            ],
            "topics": ["invoicing"]
        })
        .to_string(),
    );
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");

    let (instance, client) = boot_admin_default().await;
    let pid = create_provider(&client, &mock_llm, "Primary LLM", true).await;
    let aid = create_imap_account(
        &client,
        &mock_imap,
        "ops@example.com",
        Some(&pid),
        false,
        false,
    )
    .await;

    // Rule 1: has_header X-Urgent-Vendor: true -> force_priority high
    let r1 = client
        .post_json(
            "/api/rules",
            &json!({
                "accountId": aid,
                "priorityOrder": 1,
                "conditionType": "has_header",
                "conditionValue": "X-Urgent-Vendor: true",
                "actionType": "force_priority",
                "actionValue": "high",
                "isEnabled": true
            }),
        )
        .await
        .expect("create rule 1");
    assert!(r1.status().is_success(), "rule 1 failed: {}", r1.status());

    // Rule 2: has_header X-Urgent-Vendor: true -> add_label vendor-urgent
    let r2 = client
        .post_json(
            "/api/rules",
            &json!({
                "accountId": aid,
                "priorityOrder": 2,
                "conditionType": "has_header",
                "conditionValue": "X-Urgent-Vendor: true",
                "actionType": "add_label",
                "actionValue": "vendor-urgent",
                "isEnabled": true
            }),
        )
        .await
        .expect("create rule 2");
    assert!(r2.status().is_success(), "rule 2 failed: {}", r2.status());

    let att_bytes = b"Invoice #9921 due 2026-12-15\nAmount: 4200 TRY";
    let expected_sha = sha256_hex(att_bytes);
    let mut raw = b"X-Urgent-Vendor: true\r\n".to_vec();
    raw.extend_from_slice(&eml_multipart(
        "billing@vendor.com",
        "ops@example.com",
        "Vendor Invoice #9921",
        "Please review attached invoice",
        None,
        None,
        &[EmlAttachment {
            filename: "invoice.txt",
            content_type: "text/plain",
            bytes: att_bytes,
            content_id: None,
        }],
    ));
    mock_imap.add_inbox_email(raw);

    let emails = trigger_sync_and_wait_emails(&client, &aid, 1).await;
    let eid = json_str(&emails[0], &["id"]).expect("email id").to_string();
    let detail = wait_email_analysis_status(&client, &eid, &["completed"]).await;

    assert_eq!(
        json_str(&detail, &["priority"]),
        Some("high"),
        "filter_rule force_priority must override LLM 'low' priority: {detail}"
    );
    let has_vendor_urgent_label = json_array(&detail, &["labels"])
        .map(|arr| arr.iter().any(|v| v.as_str() == Some("vendor-urgent")))
        .unwrap_or(false)
        || detail.to_string().contains("vendor-urgent");
    assert!(
        has_vendor_urgent_label,
        "filter_rule add_label must apply 'vendor-urgent' to email detail: {detail}"
    );
    let attachments = json_array(&detail, &["attachments"]).expect("attachments array");
    assert_eq!(attachments.len(), 1);
    assert_eq!(
        json_str(&attachments[0], &["sha256"]),
        Some(expected_sha.as_str())
    );

    let actions = fetch_actions(&client, "kind=inbound").await;
    assert!(
        actions
            .iter()
            .any(|a| json_str(a, &["title"]) == Some("Review invoice")),
        "expected inbound action 'Review invoice', got {actions:?}"
    );

    let conn = instance.open_sqlite_readonly().expect("open sqlite");
    let storage_key: String = conn
        .query_row(
            "SELECT storage_key FROM cas_blobs WHERE sha256 = ?1",
            [&expected_sha],
            |r| r.get(0),
        )
        .expect("cas_blobs row for attachment");
    assert!(
        instance.data_dir().join("storage").join(&storage_key).exists(),
        "CAS blob missing on disk at {storage_key}"
    );

    mock_imap.shutdown().await;
    mock_llm.shutdown().await;
}

#[tokio::test]
async fn t3_02_ms_graph_two_way_sync_read_and_archive() {
    let mock_oauth = MockOAuthMailServer::start()
        .await
        .expect("start MockOAuthMailServer");
    mock_oauth.set_ms_delta_pages(
        "inbox",
        vec![vec![MockGraphDeltaItem::Message(MockGraphMessage {
            id: "g-msg-1".to_string(),
            folder_id: "inbox".to_string(),
            subject: "Quarterly Board Sync".to_string(),
            from_name: Some("Alice".to_string()),
            from_address: "alice@acme.com".to_string(),
            to: vec![(None, "user@mock.onmicrosoft.com".to_string())],
            cc: vec![],
            received_at: "2026-12-05T10:00:00Z".to_string(),
            body_html: Some("<p>Quarterly update</p>".to_string()),
            body_text: "Quarterly update".to_string(),
            conversation_id: Some("conv-ms-1".to_string()),
            internet_headers: vec![],
            is_read: false,
            attachments: vec![],
        })]],
        "delta-token-1",
    );
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");

    let (_instance, client) = boot_admin_with_env(&oauth_envs(&mock_oauth)).await;
    let _pid = create_provider(&client, &mock_llm, "LLM", true).await;
    let aid = connect_ms_account(&client).await;

    let put_resp = client
        .put_json(&format!("/api/accounts/{aid}"), &json!({ "twoWaySync": true }))
        .await
        .expect("PUT /api/accounts/{id}");
    assert!(
        put_resp.status().is_success(),
        "enable twoWaySync failed: {}",
        put_resp.status()
    );

    let emails = trigger_sync_and_wait_emails(&client, &aid, 1).await;
    let eid = json_str(&emails[0], &["id"]).expect("email id").to_string();
    wait_email_analysis_status(&client, &eid, &["completed"]).await;

    let read_resp = client
        .patch_json(&format!("/api/emails/{eid}/read"), &json!({ "isRead": true }))
        .await
        .expect("PATCH /read");
    assert_eq!(read_resp.status(), StatusCode::OK);

    let arch_resp = client
        .post_json(&format!("/api/emails/{eid}/archive"), &json!({}))
        .await
        .expect("POST /archive");
    assert_eq!(arch_resp.status(), StatusCode::OK);

    let detail = fetch_email_detail(&client, &eid).await;
    assert_eq!(json_bool(&detail, &["isRead"]), Some(true));
    assert_eq!(json_bool(&detail, &["isArchived"]), Some(true));

    let ops = mock_oauth.ms_ops();
    let has_patch_read = ops.iter().any(|op| {
        op.method == "PATCH"
            && op.path.contains("/me/messages/g-msg-1")
            && op.body.get("isRead").and_then(Value::as_bool) == Some(true)
    });
    assert!(
        has_patch_read,
        "expected MS Graph PATCH isRead=true in ops: {ops:?}"
    );
    let has_move_archive = ops.iter().any(|op| {
        op.method == "POST"
            && op.path.contains("/me/messages/g-msg-1/move")
            && op
                .body
                .get("destinationId")
                .and_then(Value::as_str)
                .map(|d| d.to_ascii_lowercase().contains("archive"))
                .unwrap_or(false)
    });
    assert!(
        has_move_archive,
        "expected MS Graph POST /move to archive in ops: {ops:?}"
    );

    mock_llm.shutdown().await;
    mock_oauth.shutdown().await;
}

#[tokio::test]
async fn t3_03_gmail_save_provider_draft_rfc5322_mime() {
    let mock_oauth = MockOAuthMailServer::start()
        .await
        .expect("start MockOAuthMailServer");
    mock_oauth.add_gmail_message(MockGmailMessage {
        id: "gm-draft-1".to_string(),
        thread_id: "gt-draft-1".to_string(),
        label_ids: vec!["INBOX".to_string(), "UNREAD".to_string()],
        internal_date_ms: 1_764_930_000_000,
        from: "counsel@partner.com".to_string(),
        to: "mock.user@gmail.com".to_string(),
        cc: None,
        subject: "Q4 Contract".to_string(),
        internet_message_id: Some("<orig-1@gmail.com>".to_string()),
        in_reply_to: None,
        references: None,
        list_unsubscribe: None,
        list_unsubscribe_post: None,
        body_text: Some("Please review Q4 contract terms.".to_string()),
        body_html: None,
        attachments: vec![],
    });
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");

    let (_instance, client) = boot_admin_with_env(&oauth_envs(&mock_oauth)).await;
    let _pid = create_provider(&client, &mock_llm, "LLM", true).await;
    let aid = connect_gmail_account(&client, Some(30)).await;

    let emails = trigger_sync_and_wait_emails(&client, &aid, 1).await;
    let eid = json_str(&emails[0], &["id"]).expect("email id").to_string();
    wait_email_analysis_status(&client, &eid, &["completed"]).await;

    let draft_resp = client
        .post_json(
            &format!("/api/compose/save-provider-draft/{eid}"),
            &json!({
                "bodyMarkdown": "Draft body for Q4",
                "replyAll": false
            }),
        )
        .await
        .expect("POST /api/compose/save-provider-draft");
    let status = draft_resp.status();
    let body = draft_resp.text().await.expect("draft body");
    assert_eq!(status, StatusCode::OK, "save-provider-draft failed: {body}");
    let val: Value = serde_json::from_str(&body).expect("draft json");
    assert_eq!(json_bool(&val, &["success"]), Some(true));

    let drafts = mock_oauth.gmail_drafts();
    assert_eq!(drafts.len(), 1, "expected 1 Gmail draft recorded");
    assert!(
        drafts[0]
            .decoded_rfc5322
            .contains("In-Reply-To: <orig-1@gmail.com>"),
        "expected In-Reply-To header in RFC5322 draft: {}",
        drafts[0].decoded_rfc5322
    );
    assert!(
        drafts[0]
            .decoded_rfc5322
            .contains("Subject: Re: Q4 Contract"),
        "expected Re: Q4 Contract subject in RFC5322 draft: {}",
        drafts[0].decoded_rfc5322
    );
    assert!(
        mime_text_contains(&drafts[0].decoded_rfc5322, "Draft body for Q4"),
        "expected draft body in RFC5322 draft: {}",
        drafts[0].decoded_rfc5322
    );

    mock_llm.shutdown().await;
    mock_oauth.shutdown().await;
}

#[tokio::test]
async fn t3_04_pipeline_contact_policy_vip_vs_ignored() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    let mock_tg = MockTelegramWebhookServer::start()
        .await
        .expect("start MockTelegramWebhookServer");

    let (_instance, client) = boot_admin_with_env(&telegram_envs(&mock_tg)).await;
    let (_, inactive) = compute_quiet_hours_pair();
    let set_resp = client
        .put_json(
            "/api/settings",
            &json!({ "quietHoursStart": inactive.0, "quietHoursEnd": inactive.1 }),
        )
        .await
        .expect("PUT /api/settings");
    assert!(set_resp.status().is_success());

    let pid = create_provider(&client, &mock_llm, "LLM", true).await;
    let _chan = create_telegram_channel(&client, "123:tok", &["5001"]).await;
    let aid = create_imap_account(
        &client,
        &mock_imap,
        "me@corp.com",
        Some(&pid),
        false,
        false,
    )
    .await;

    // Seed initial emails so contacts exist in CRM
    mock_imap.add_inbox_email(eml_multipart(
        "vip@corp.com",
        "me@corp.com",
        "VIP Seed",
        "Initial VIP message",
        None,
        None,
        &[],
    ));
    mock_imap.add_inbox_email(eml_multipart(
        "noisy@corp.com",
        "me@corp.com",
        "Noisy Seed",
        "Initial noisy message",
        None,
        None,
        &[],
    ));
    let seeded = trigger_sync_and_wait_emails(&client, &aid, 2).await;
    for em in &seeded {
        let eid = json_str(em, &["id"]).expect("eid");
        wait_email_analysis_status(&client, eid, &["completed"]).await;
    }

    let contacts = fetch_contacts(&client, "").await;
    let vip_id = contacts
        .iter()
        .find(|c| json_str(c, &["emailAddress"]) == Some("vip@corp.com"))
        .and_then(|c| json_str(c, &["id"]))
        .expect("vip contact id")
        .to_string();
    let noisy_id = contacts
        .iter()
        .find(|c| json_str(c, &["emailAddress"]) == Some("noisy@corp.com"))
        .and_then(|c| json_str(c, &["id"]))
        .expect("noisy contact id")
        .to_string();

    let p1 = client
        .patch_json(
            &format!("/api/contacts/{vip_id}"),
            &json!({ "policy": "vip", "allowRemoteImages": true }),
        )
        .await
        .expect("patch vip");
    assert!(p1.status().is_success());
    let p2 = client
        .patch_json(
            &format!("/api/contacts/{noisy_id}"),
            &json!({ "policy": "ignored" }),
        )
        .await
        .expect("patch ignored");
    assert!(p2.status().is_success());

    mock_llm.clear_recorded();
    mock_tg.clear_recorded();

    mock_imap.add_inbox_email(eml_multipart(
        "noisy@corp.com",
        "me@corp.com",
        "Noisy Promo Blast",
        "Discount forever",
        None,
        None,
        &[],
    ));
    mock_imap.add_inbox_email(eml_multipart_recent(
        "vip@corp.com",
        "me@corp.com",
        "VIP Urgent Directive",
        "Please handle immediately",
        Some(r#"<p>Urgent <img src="https://cdn.corp.com/logo.png"></p>"#),
        None,
        &[],
    ));

    let all_emails = trigger_sync_and_wait_emails(&client, &aid, 4).await;
    let noisy_email = find_email_by_subject(&all_emails, "Noisy Promo Blast");
    let vip_email = find_email_by_subject(&all_emails, "VIP Urgent Directive");
    let noisy_eid = json_str(noisy_email, &["id"]).expect("noisy eid");
    let vip_eid = json_str(vip_email, &["id"]).expect("vip eid");

    let noisy_detail = wait_email_analysis_status(&client, noisy_eid, &["skipped"]).await;
    assert_eq!(json_str(&noisy_detail, &["analysisStatus"]), Some("skipped"));

    let vip_detail = wait_email_analysis_status(&client, vip_eid, &["completed"]).await;
    assert_eq!(json_str(&vip_detail, &["priority"]), Some("high"));

    let html = json_str(&vip_detail, &["bodyHtmlSanitized", "bodyHtml"]).unwrap_or("");
    assert!(
        html.contains(r#"src="https://cdn.corp.com/logo.png""#),
        "expected VIP remote image to be unblocked: {html}"
    );
    assert!(
        !html.contains("data-blocked-src"),
        "VIP contact with allowRemoteImages=true must not block images: {html}"
    );

    let recorded = mock_llm.recorded_chat_requests();
    assert!(
        !recorded
            .iter()
            .any(|r| r.raw.to_string().contains("Noisy Promo Blast")),
        "ignored contact email must not be sent to LLM"
    );

    let tg_msgs = poll_until(
        Duration::from_secs(10),
        Duration::from_millis(100),
        || async {
            let msgs = mock_tg.sent_messages();
            if !msgs.is_empty() {
                Ok(Some(msgs))
            } else {
                Ok(None)
            }
        },
    )
    .await
    .expect("expected Telegram alert for VIP email");
    assert!(
        tg_msgs
            .iter()
            .any(|m| m.text.contains("VIP Urgent Directive") || m.text.contains("vip@corp.com")),
        "expected VIP alert message in Telegram, got {tg_msgs:?}"
    );

    mock_tg.shutdown().await;
    mock_imap.shutdown().await;
    mock_llm.shutdown().await;
}

#[tokio::test]
async fn t3_05_pipeline_filter_rules_priority_order_short_circuit() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");

    let (_instance, client) = boot_admin_default().await;
    let pid = create_provider(&client, &mock_llm, "LLM", true).await;
    let aid = create_imap_account(
        &client,
        &mock_imap,
        "me@example.com",
        Some(&pid),
        false,
        false,
    )
    .await;

    let r1 = client
        .post_json(
            "/api/rules",
            &json!({
                "accountId": aid,
                "priorityOrder": 1,
                "conditionType": "domain_equals",
                "conditionValue": "promo.com",
                "actionType": "skip",
                "isEnabled": true
            }),
        )
        .await
        .expect("rule 1");
    assert!(r1.status().is_success());

    let r2 = client
        .post_json(
            "/api/rules",
            &json!({
                "accountId": aid,
                "priorityOrder": 2,
                "conditionType": "subject_contains",
                "conditionValue": "Urgent",
                "actionType": "force_priority",
                "actionValue": "high",
                "isEnabled": true
            }),
        )
        .await
        .expect("rule 2");
    assert!(r2.status().is_success());

    mock_imap.add_inbox_email(eml_multipart(
        "a@promo.com",
        "me@example.com",
        "Urgent Sale Today",
        "Massive discount inside",
        None,
        None,
        &[],
    ));

    let emails = trigger_sync_and_wait_emails(&client, &aid, 1).await;
    let eid = json_str(&emails[0], &["id"]).expect("eid");
    let detail = wait_email_analysis_status(&client, eid, &["skipped"]).await;

    assert_eq!(json_str(&detail, &["analysisStatus"]), Some("skipped"));
    assert_eq!(
        mock_llm.chat_call_count(),
        0,
        "skip rule at priorityOrder 1 must short-circuit before priorityOrder 2 and before LLM"
    );

    mock_imap.shutdown().await;
    mock_llm.shutdown().await;
}

#[tokio::test]
async fn t3_06_auto_draft_reply_undo_cancel_and_resend() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    mock_llm.set_default_analysis_json(
        json!({
            "classification": "actionable",
            "priority": "high",
            "sentiment": "neutral",
            "summary": "Client asks about contract timeline",
            "actionItems": []
        })
        .to_string(),
    );
    mock_llm.set_default_chat_response("Thank you for your email. We will confirm today.");
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");

    let (_instance, client) = boot_admin_default().await;
    let set_resp = client
        .put_json(
            "/api/settings",
            &json!({ "defaultTone": "brief", "undoSendSeconds": 4 }),
        )
        .await
        .expect("PUT /api/settings");
    assert!(set_resp.status().is_success());

    let pid = create_provider(&client, &mock_llm, "LLM", true).await;
    let aid = create_imap_account(
        &client,
        &mock_imap,
        "me@example.com",
        Some(&pid),
        false,
        true,
    )
    .await;

    mock_imap.add_inbox_email(eml_multipart(
        "client@example.com",
        "me@example.com",
        "Contract Timeline",
        "When can we finalize the agreement?",
        None,
        None,
        &[],
    ));

    let emails = trigger_sync_and_wait_emails(&client, &aid, 1).await;
    let eid = json_str(&emails[0], &["id"]).expect("eid").to_string();

    let detail = poll_until(
        Duration::from_secs(20),
        Duration::from_millis(100),
        || async {
            let (st, val) = client.get_json(&format!("/api/emails/{eid}")).await?;
            if st != StatusCode::OK {
                return Ok(None);
            }
            let done = json_str(&val, &["analysisStatus"]) == Some("completed");
            let has_draft = json_str(&val, &["draftReply"])
                .map(|d| !d.trim().is_empty())
                .unwrap_or(false);
            if done && has_draft {
                Ok(Some(val))
            } else {
                Ok(None)
            }
        },
    )
    .await
    .expect("expected auto-draft reply on actionable email");
    assert!(
        !json_str(&detail, &["draftReply"])
            .unwrap_or("")
            .trim()
            .is_empty(),
        "draftReply must be populated"
    );

    let reply1 = client
        .post_json(
            &format!("/api/compose/reply/{eid}"),
            &json!({ "bodyMarkdown": "Draft v1" }),
        )
        .await
        .expect("POST /api/compose/reply");
    assert!(reply1.status().is_success());
    let r1_val: Value = reply1.json().await.expect("reply1 json");
    let pending1 = json_str(&r1_val, &["pendingId", "id"])
        .expect("pendingId")
        .to_string();

    let cancel = client
        .post_json(&format!("/api/compose/cancel/{pending1}"), &json!({}))
        .await
        .expect("POST /api/compose/cancel");
    assert_eq!(cancel.status(), StatusCode::OK);
    let cancel_val: Value = cancel.json().await.expect("cancel json");
    assert_eq!(json_str(&cancel_val, &["status"]), Some("cancelled"));

    tokio::time::sleep(Duration::from_millis(4500)).await;
    assert!(
        mock_imap.captured_smtp().is_empty(),
        "cancelled reply must never be sent over SMTP"
    );

    let set2 = client
        .put_json("/api/settings", &json!({ "undoSendSeconds": 1 }))
        .await
        .expect("PUT /api/settings undoSendSeconds=1");
    assert!(set2.status().is_success());

    let reply2 = client
        .post_json(
            &format!("/api/compose/reply/{eid}"),
            &json!({ "bodyMarkdown": "Final reply" }),
        )
        .await
        .expect("POST /api/compose/reply resend");
    assert!(reply2.status().is_success());

    let sent = poll_until(
        Duration::from_secs(10),
        Duration::from_millis(100),
        || async {
            let msgs = mock_imap.captured_smtp();
            if msgs.is_empty() {
                Ok(None)
            } else {
                Ok(Some(msgs))
            }
        },
    )
    .await
    .expect("expected resent reply in SMTP");
    assert_eq!(sent.len(), 1);
    assert!(sent[0].raw_text.contains("Re: Contract Timeline"));
    assert!(mime_text_contains(&sent[0].raw_text, "Final reply"));
    assert!(!mime_text_contains(&sent[0].raw_text, "Draft v1"));

    mock_imap.shutdown().await;
    mock_llm.shutdown().await;
}

#[tokio::test]
async fn t3_07_html_sanitizer_pixel_blocking_cid_and_allow_remote_images() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");

    let (_instance, client) = boot_admin_default().await;
    let pid = create_provider(&client, &mock_llm, "LLM", true).await;
    let aid = create_imap_account(
        &client,
        &mock_imap,
        "me@example.com",
        Some(&pid),
        false,
        false,
    )
    .await;

    let png_bytes = png_text_card(20, 20);
    let html_body = r#"<p>Hi <img src="https://px.co/1.png"> <img src="cid:sig+(1)[2]@ex.com"><script>alert(1)</script></p>"#;
    mock_imap.add_inbox_email(eml_multipart(
        "tracker@ads.com",
        "me@example.com",
        "HTML Pixel and CID Test",
        "Fallback plain body",
        Some(html_body),
        None,
        &[EmlAttachment {
            filename: "sig.png",
            content_type: "image/png",
            bytes: &png_bytes,
            content_id: Some("sig+(1)[2]@ex.com"),
        }],
    ));

    let emails = trigger_sync_and_wait_emails(&client, &aid, 1).await;
    let eid = json_str(&emails[0], &["id"]).expect("eid").to_string();
    let detail = wait_email_analysis_status(&client, &eid, &["completed"]).await;

    let sanitized = json_str(&detail, &["bodyHtmlSanitized"]).expect("bodyHtmlSanitized");
    assert!(
        !sanitized.to_ascii_lowercase().contains("<script"),
        "XSS <script> must be stripped: {sanitized}"
    );
    assert!(
        sanitized.contains(r#"data-blocked-src="https://px.co/1.png""#),
        "remote tracking pixel must be rewritten to data-blocked-src: {sanitized}"
    );
    assert!(
        !sanitized.contains(r#" src="https://px.co/1.png""#),
        "remote tracking pixel must not remain in src= before allowRemoteImages: {sanitized}"
    );

    let cid_download_url = extract_attachment_download_url(sanitized)
        .expect("expected rewritten /api/attachments/download signed URL for cid:");
    let (dl_status, _headers, dl_bytes) = client
        .without_auth()
        .get_bytes(&cid_download_url)
        .await
        .expect("fetch signed cid media URL without auth");
    assert_eq!(
        dl_status,
        StatusCode::OK,
        "SignedMediaAuth fetch failed for {cid_download_url}"
    );
    assert_eq!(dl_bytes, png_bytes, "cid attachment bytes mismatch");

    let contacts = fetch_contacts(&client, "search=tracker@ads.com").await;
    let cid = contacts
        .iter()
        .find(|c| json_str(c, &["emailAddress"]) == Some("tracker@ads.com"))
        .and_then(|c| json_str(c, &["id"]))
        .expect("tracker contact id")
        .to_string();

    let patch_resp = client
        .patch_json(
            &format!("/api/contacts/{cid}"),
            &json!({ "allowRemoteImages": true }),
        )
        .await
        .expect("PATCH contact allowRemoteImages");
    assert!(patch_resp.status().is_success());

    let detail2 = fetch_email_detail(&client, &eid).await;
    assert_eq!(
        json_bool(&detail2, &["allowRemoteImagesForSender"]),
        Some(true)
    );
    let sanitized2 = json_str(&detail2, &["bodyHtmlSanitized"]).expect("bodyHtmlSanitized after");
    assert!(
        sanitized2.contains(r#" src="https://px.co/1.png""#)
            && !sanitized2.contains("data-blocked-src"),
        "expected remote image src unblocked and data-blocked-src removed after allowRemoteImages=true: {sanitized2}"
    );

    mock_imap.shutdown().await;
    mock_llm.shutdown().await;
}

#[tokio::test]
async fn t3_08_turkish_ingestion_hybrid_rag_and_chat_citations() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");

    let (instance, client) = boot_admin_default().await;
    let pid = create_provider(&client, &mock_llm, "LLM", true).await;
    let aid = create_imap_account(
        &client,
        &mock_imap,
        "me@example.com",
        Some(&pid),
        false,
        false,
    )
    .await;

    mock_imap.add_inbox_email(eml_multipart(
        "hukuk@sirket.com.tr",
        "me@example.com",
        "İstanbul Sözleşmesi",
        "İstanbul sözleşmesi yenileme faturası Şirket Ücreti ğüşiöçİĞÜŞÖÇ",
        None,
        None,
        &[],
    ));

    let emails = trigger_sync_and_wait_emails(&client, &aid, 1).await;
    let eid = json_str(&emails[0], &["id"]).expect("eid").to_string();
    wait_email_analysis_status(&client, &eid, &["completed"]).await;

    // Wait for RAG chunk & FTS5 indexing to finish before scripting chat
    let chunk_text: String = poll_until(
        Duration::from_secs(15),
        Duration::from_millis(100),
        || async {
            let conn = instance.open_sqlite_readonly()?;
            let res: Result<String, _> = conn.query_row(
                "SELECT content_text FROM rag_chunks WHERE email_id = ?1 LIMIT 1",
                [&eid],
                |r| r.get(0),
            );
            match res {
                Ok(t) => Ok(Some(t)),
                Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
                Err(e) => Err(e.into()),
            }
        },
    )
    .await
    .expect("expected rag_chunks row for Turkish email");

    assert!(
        is_nfc(&chunk_text),
        "expected Unicode-NFC stored rag_chunks content: {chunk_text:?}"
    );
    let fts_count: i64 = instance
        .open_sqlite_readonly()
        .expect("sqlite")
        .query_row(
            "SELECT COUNT(*) FROM rag_chunks_fts WHERE rag_chunks_fts MATCH 'istanbul'",
            [],
            |r| r.get(0),
        )
        .expect("fts query");
    assert!(
        fts_count >= 1,
        "expected FTS5 diacritic-insensitive match for 'istanbul'"
    );

    mock_llm.clear_recorded();
    mock_llm.set_default_chat_response("İstanbul sözleşmesi yenileme faturası özetlendi.");

    let sid = create_chat_session(&client, "Turkish RAG Citations", None).await;
    let (_uid, _asst_id, events) =
        send_chat_and_stream(&client, &sid, "istanbul yenileme faturası").await;

    let recorded = mock_llm.recorded_chat_requests();
    assert!(
        recorded.iter().any(|r| {
            let prompt_outside_user_query = r.raw.to_string().replace("istanbul yenileme faturası", "");
            prompt_outside_user_query.contains("Şirket Ücreti")
                || prompt_outside_user_query.contains("ğüşiöçİĞÜŞÖÇ")
                || prompt_outside_user_query.contains("İstanbul Sözleşmesi")
        }),
        "expected Turkish RAG email context (tokens absent from user query) injected into LLM chat prompt: {recorded:?}"
    );

    let (sess_status, sess_val) = client
        .get_json(&format!("/api/chat/{sid}"))
        .await
        .expect("GET /api/chat/{sid}");
    assert_eq!(sess_status, StatusCode::OK);
    let has_citation_in_db = json_array(&sess_val, &["messages"])
        .map(|msgs| msgs.iter().any(|m| m.to_string().contains(&eid)))
        .unwrap_or(false);
    let has_citation_in_sse = events.iter().any(|ev| match ev {
        SseEvent::Done(v) => v.to_string().contains(&eid),
        SseEvent::Unknown { data, .. } => data.contains(&eid),
        _ => false,
    });
    assert!(
        has_citation_in_db || has_citation_in_sse,
        "expected clickable citation containing emailId={eid} in chat session or SSE: {sess_val}"
    );

    mock_imap.shutdown().await;
    mock_llm.shutdown().await;
}

#[tokio::test]
async fn t3_09_pdf_ocr_extraction_and_chat_get_attachment_text_tool() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");

    let (_instance, client) = boot_admin_default().await;
    let pid = create_provider(&client, &mock_llm, "LLM", true).await;
    let aid = create_imap_account(
        &client,
        &mock_imap,
        "me@example.com",
        Some(&pid),
        false,
        false,
    )
    .await;

    let pdf_bytes = pdf_digital(&[DIGITAL_PDF_SAMPLE_PAGE]);
    let sha = sha256_hex(&pdf_bytes);
    mock_imap.add_inbox_email(eml_multipart(
        "billing@acme.com",
        "me@example.com",
        "Digital Invoice PDF",
        "See attached PDF invoice.",
        None,
        None,
        &[EmlAttachment {
            filename: "invoice.pdf",
            content_type: "application/pdf",
            bytes: &pdf_bytes,
            content_id: None,
        }],
    ));

    let emails = trigger_sync_and_wait_emails(&client, &aid, 1).await;
    let eid = json_str(&emails[0], &["id"]).expect("eid").to_string();
    wait_email_analysis_status(&client, &eid, &["completed"]).await;
    let att_meta = wait_attachment_ocr_done(&client, &sha).await;
    assert_eq!(
        json_str(&att_meta, &["ocrStatus"]),
        Some("completed"),
        "PDF extraction must complete: {att_meta}"
    );

    // Ingestion completed; now safe to push FIFO chat turns
    mock_llm.clear_recorded();
    mock_llm.push_chat_turns([
        ScriptedChatTurn {
            content: None,
            tool_calls: vec![MockToolCall {
                id: "tc-att-1".to_string(),
                name: "get_attachment_text".to_string(),
                arguments_json: json!({ "sha256": sha }).to_string(),
            }],
            ..Default::default()
        },
        ScriptedChatTurn {
            content: Some("Quote: Axiom Digital Invoice 2026 Approval Summary".to_string()),
            ..Default::default()
        },
    ]);

    let sid = create_chat_session(&client, "PDF Tool Test", None).await;
    let (_uid, _asst_id, events) =
        send_chat_and_stream(&client, &sid, "Quote the attached PDF").await;

    assert!(
        sse_contains_tool(&events, "get_attachment_text"),
        "expected SSE ToolCallStart/ToolCallResult for get_attachment_text: {events:?}"
    );
    assert!(
        events.iter().any(|ev| match ev {
            SseEvent::ToolCallResult(v) => {
                let s = v.to_string();
                s.contains("Axiom Digital Invoice 2026") || s.contains("482910")
            }
            _ => false,
        }),
        "expected SseEvent::ToolCallResult containing extracted PDF text: {events:?}"
    );

    let recorded = mock_llm.recorded_chat_requests();
    assert!(
        recorded.iter().any(|r| {
            r.raw
                .get("messages")
                .and_then(Value::as_array)
                .map(|msgs| {
                    msgs.iter().any(|m| {
                        json_str(m, &["role"]) == Some("tool") && {
                            let s = m.to_string();
                            s.contains("Axiom Digital Invoice 2026") || s.contains("482910")
                        }
                    })
                })
                .unwrap_or(false)
        }),
        "expected a role == 'tool' message containing get_attachment_text PDF output in Turn 2 LLM request: {recorded:?}"
    );
    assert!(
        events.iter().any(|ev| match ev {
            SseEvent::Done(v) | SseEvent::Chunk(v) => {
                v.to_string().contains("Axiom Digital Invoice 2026")
            }
            _ => false,
        }),
        "expected final SSE response to quote the PDF line"
    );

    mock_imap.shutdown().await;
    mock_llm.shutdown().await;
}

#[tokio::test]
async fn t3_10_compose_send_with_turkish_template_and_smtp_delivery() {
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    let (_instance, client) = boot_admin_default().await;

    let set_resp = client
        .put_json("/api/settings", &json!({ "undoSendSeconds": 1 }))
        .await
        .expect("PUT /api/settings");
    assert!(set_resp.status().is_success());

    let aid = create_imap_account(&client, &mock_imap, "me@example.com", None, false, false).await;

    let tmpl_resp = client
        .post_json(
            "/api/templates",
            &json!({
                "name": "Teşekkür",
                "subject": "Teşekkürler {{name}}",
                "bodyMarkdown": "Merhaba, ödemeniz için teşekkür ederiz: ğüşiöçİĞÜŞÖÇ",
                "shortcut": "/tesekkur",
                "accountId": aid,
            }),
        )
        .await
        .expect("POST /api/templates");
    assert_eq!(tmpl_resp.status(), StatusCode::CREATED);

    let (list_st, list_val) = client
        .get_json(&format!("/api/templates?accountId={aid}"))
        .await
        .expect("GET /api/templates");
    assert_eq!(list_st, StatusCode::OK);
    let templates = json_array(&list_val, &["templates"])
        .cloned()
        .or_else(|| list_val.as_array().cloned())
        .expect("templates array");
    let tmpl = templates
        .iter()
        .find(|t| json_str(t, &["shortcut"]) == Some("/tesekkur"))
        .expect("turkish template");
    let tmpl_body = json_str(tmpl, &["bodyMarkdown"])
        .expect("bodyMarkdown")
        .to_string();

    let send_resp = client
        .post_json(
            "/api/compose/send",
            &json!({
                "accountId": aid,
                "to": [{ "address": "client@example.com" }],
                "subject": "Teşekkürler Ayşe",
                "bodyMarkdown": tmpl_body,
            }),
        )
        .await
        .expect("POST /api/compose/send");
    assert!(
        send_resp.status().is_success(),
        "compose send failed: {}",
        send_resp.status()
    );

    let sent = poll_until(
        Duration::from_secs(10),
        Duration::from_millis(100),
        || async {
            let msgs = mock_imap.captured_smtp();
            if msgs.is_empty() {
                Ok(None)
            } else {
                Ok(Some(msgs))
            }
        },
    )
    .await
    .expect("expected Turkish template email over SMTP");
    assert_eq!(sent.len(), 1);
    assert!(
        sent[0]
            .rcpt_to
            .iter()
            .any(|r| r.contains("client@example.com")),
        "expected recipient client@example.com in {:?}",
        sent[0].rcpt_to
    );
    assert!(
        mime_text_contains(&sent[0].raw_text, "ğüşiöçİĞÜŞÖÇ"),
        "expected Turkish UTF-8 template body in SMTP message: {}",
        sent[0].raw_text
    );

    mock_imap.shutdown().await;
}

#[tokio::test]
async fn t3_11_undo_send_cancel_and_send_websocket_events() {
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    let (_instance, client) = boot_admin_default().await;

    let set1 = client
        .put_json("/api/settings", &json!({ "undoSendSeconds": 4 }))
        .await
        .expect("PUT /api/settings");
    assert!(set1.status().is_success());

    let aid = create_imap_account(&client, &mock_imap, "me@example.com", None, false, false).await;
    let mut ws = client
        .connect_ws_with_ticket()
        .await
        .expect("connect /api/ws with stream ticket");

    let send1 = client
        .post_json(
            "/api/compose/send",
            &json!({
                "accountId": aid,
                "to": [{ "address": "cancel@example.com" }],
                "subject": "Cancel Me",
                "bodyMarkdown": "Should be cancelled",
            }),
        )
        .await
        .expect("send 1");
    assert!(send1.status().is_success());
    let s1_val: Value = send1.json().await.expect("send1 json");
    let pending1 = json_str(&s1_val, &["pendingId", "id"])
        .expect("pendingId 1")
        .to_string();

    let cancel = client
        .post_json(&format!("/api/compose/cancel/{pending1}"), &json!({}))
        .await
        .expect("cancel 1");
    assert_eq!(cancel.status(), StatusCode::OK);

    // Wait for WS cancellation broadcast
    let mut saw_cancel_ws = false;
    let deadline_cancel = tokio::time::Instant::now() + Duration::from_secs(6);
    while tokio::time::Instant::now() < deadline_cancel {
        if let Ok(Some(msg)) = ws.next_json_timeout(Duration::from_millis(500)).await {
            let ev = json_str(&msg, &["event"]).unwrap_or("");
            let payload_str = msg.get("payload").map(Value::to_string).unwrap_or_default();
            if (ev == "outbound:updated" || ev == "email:cancelled")
                && payload_str.contains("cancelled")
            {
                saw_cancel_ws = true;
                break;
            }
        }
    }
    assert!(saw_cancel_ws, "expected WS cancellation event for pending1");

    let set2 = client
        .put_json("/api/settings", &json!({ "undoSendSeconds": 1 }))
        .await
        .expect("PUT /api/settings undoSendSeconds=1");
    assert!(set2.status().is_success());

    let send2 = client
        .post_json(
            "/api/compose/send",
            &json!({
                "accountId": aid,
                "to": [{ "address": "deliver@example.com" }],
                "subject": "Send Me",
                "bodyMarkdown": "Deliver over SMTP",
            }),
        )
        .await
        .expect("send 2");
    assert!(send2.status().is_success());

    let mut saw_sent_ws = false;
    let deadline_sent = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < deadline_sent {
        if let Ok(Some(msg)) = ws.next_json_timeout(Duration::from_millis(500)).await {
            let ev = json_str(&msg, &["event"]).unwrap_or("");
            let payload_str = msg.get("payload").map(Value::to_string).unwrap_or_default();
            if (ev == "outbound:updated" && payload_str.contains("sent")) || ev == "email:sent" {
                saw_sent_ws = true;
                break;
            }
        }
    }
    assert!(saw_sent_ws, "expected WS sent event for second email");

    let sent = poll_until(
        Duration::from_secs(6),
        Duration::from_millis(100),
        || async {
            let msgs = mock_imap.captured_smtp();
            if msgs.is_empty() {
                Ok(None)
            } else {
                Ok(Some(msgs))
            }
        },
    )
    .await
    .expect("expected second email in SMTP");
    assert_eq!(sent.len(), 1);
    assert!(sent[0].raw_text.contains("Send Me"));
    assert!(!sent[0].raw_text.contains("Cancel Me"));

    ws.close().await.expect("close ws");
    mock_imap.shutdown().await;
}

#[tokio::test]
async fn t3_12_chat_tools_create_reschedule_sla_and_complete_action() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    mock_llm.set_default_analysis_json(
        json!({
            "classification": "actionable",
            "priority": "medium",
            "sentiment": "neutral",
            "summary": "Task seed email",
            "actionItems": [
                { "task": "Existing Task", "deadline": "2026-12-10T10:00:00Z" }
            ]
        })
        .to_string(),
    );
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");

    let (instance, client) = boot_admin_default().await;
    let pid = create_provider(&client, &mock_llm, "LLM", true).await;
    let aid = create_imap_account(
        &client,
        &mock_imap,
        "me@example.com",
        Some(&pid),
        false,
        false,
    )
    .await;

    mock_imap.add_inbox_email(eml_multipart(
        "pm@example.com",
        "me@example.com",
        "Initial Action Seed",
        "Please complete the existing task.",
        None,
        None,
        &[],
    ));
    let emails = trigger_sync_and_wait_emails(&client, &aid, 1).await;
    let eid = json_str(&emails[0], &["id"]).expect("eid").to_string();
    wait_email_analysis_status(&client, &eid, &["completed"]).await;

    // Pre-seed action_1 via ingestion and read its real UUID BEFORE scripting static turns
    let seeded_actions = fetch_actions(&client, "").await;
    let action_1_id = seeded_actions
        .iter()
        .find(|a| json_str(a, &["title"]) == Some("Existing Task"))
        .and_then(|a| json_str(a, &["id"]))
        .expect("pre-seeded Existing Task action id")
        .to_string();

    mock_llm.push_chat_turns([
        ScriptedChatTurn {
            content: None,
            tool_calls: vec![MockToolCall {
                id: "tc-1".to_string(),
                name: "create_action".to_string(),
                arguments_json: json!({
                    "task": "New Follow-up",
                    "deadline": "2026-12-18T10:00:00Z",
                    "email_id": eid,
                })
                .to_string(),
            }],
            ..Default::default()
        },
        ScriptedChatTurn {
            content: None,
            tool_calls: vec![MockToolCall {
                id: "tc-2".to_string(),
                name: "reschedule_action".to_string(),
                arguments_json: json!({
                    "action_id": action_1_id,
                    "new_deadline": "2026-12-20T12:00:00Z",
                })
                .to_string(),
            }],
            ..Default::default()
        },
        ScriptedChatTurn {
            content: None,
            tool_calls: vec![MockToolCall {
                id: "tc-3".to_string(),
                name: "set_reminder".to_string(),
                arguments_json: json!({
                    "action_item_id": action_1_id,
                    "deadline": "2026-12-19T12:00:00Z",
                })
                .to_string(),
            }],
            ..Default::default()
        },
        ScriptedChatTurn {
            content: None,
            tool_calls: vec![MockToolCall {
                id: "tc-4".to_string(),
                name: "complete_action".to_string(),
                arguments_json: json!({
                    "action_id": action_1_id,
                })
                .to_string(),
            }],
            ..Default::default()
        },
        ScriptedChatTurn {
            content: Some("All 4 action tool operations completed.".to_string()),
            ..Default::default()
        },
    ]);

    let sid = create_chat_session(&client, "Action Tools Chain", None).await;
    let (_uid, _asst_id, events) = send_chat_and_stream(
        &client,
        &sid,
        "Create New Follow-up, reschedule Existing Task, set reminder, and complete it.",
    )
    .await;

    for tool in [
        "create_action",
        "reschedule_action",
        "set_reminder",
        "complete_action",
    ] {
        assert!(
            sse_contains_tool(&events, tool),
            "expected SSE event for tool {tool}: {events:?}"
        );
    }

    let final_actions = fetch_actions(&client, "").await;
    let new_action = final_actions
        .iter()
        .find(|a| json_str(a, &["title"]) == Some("New Follow-up"))
        .expect("created New Follow-up action");
    assert_eq!(json_str(new_action, &["status"]), Some("todo"));

    let existing_action = final_actions
        .iter()
        .find(|a| json_str(a, &["id"]) == Some(action_1_id.as_str()))
        .expect("existing action after tools");
    assert_eq!(json_str(existing_action, &["status"]), Some("done"));
    assert!(
        json_str(existing_action, &["deadlineAt"])
            .map(|d| d.contains("2026-12-20"))
            .unwrap_or(false),
        "expected rescheduled deadlineAt containing 2026-12-20: {existing_action}"
    );

    let sla_count: i64 = instance
        .open_sqlite_readonly()
        .expect("sqlite")
        .query_row(
            "SELECT COUNT(*) FROM sla_reminders WHERE action_item_id = ?1",
            [&action_1_id],
            |r| r.get(0),
        )
        .expect("query sla_reminders");
    assert!(
        sla_count >= 1,
        "expected sla_reminders row created by set_reminder tool"
    );

    mock_imap.shutdown().await;
    mock_llm.shutdown().await;
}

#[tokio::test]
async fn t3_13_chat_generate_document_docx_and_turkish_pdf_export() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let (_instance, client) = boot_admin_default().await;
    let _pid = create_provider(&client, &mock_llm, "LLM", true).await;

    mock_llm.push_chat_turns([
        ScriptedChatTurn {
            content: None,
            tool_calls: vec![MockToolCall {
                id: "tc-doc-1".to_string(),
                name: "generate_document".to_string(),
                arguments_json: json!({
                    "title": "Türkçe Özet",
                    "content": "# Rapor\nİstanbul Şubesi — ğüşiöçİĞÜŞÖÇ",
                    "format": "docx",
                })
                .to_string(),
            }],
            ..Default::default()
        },
        ScriptedChatTurn {
            content: Some("Document ready: Türkçe Özet — İstanbul Şubesi ğüşiöçİĞÜŞÖÇ".to_string()),
            ..Default::default()
        },
    ]);

    let sid = create_chat_session(&client, "Türkçe Dışa Aktarım", None).await;
    let (_uid, _asst_id, events) =
        send_chat_and_stream(&client, &sid, "Generate Turkish DOCX").await;

    let doc_ready = events
        .iter()
        .find_map(|ev| match ev {
            SseEvent::DocumentReady(v) => Some(v.clone()),
            _ => None,
        })
        .expect("expected SseEvent::DocumentReady from generate_document tool");
    assert_eq!(json_str(&doc_ready, &["format"]), Some("docx"));
    assert_eq!(json_str(&doc_ready, &["title"]), Some("Türkçe Özet"));

    let dl_url = json_str(&doc_ready, &["downloadUrl", "url", "download_url"])
        .expect("expected downloadUrl/url/download_url in DocumentReady");
    let (st, _hdrs, bytes) = client
        .get_bytes(dl_url)
        .await
        .expect("download generated DOCX");
    assert_eq!(st, StatusCode::OK, "download generated DOCX from {dl_url}");
    assert_valid_docx_contains(&bytes, &["İstanbul Şubesi", "ğüşiöçİĞÜŞÖÇ"]);

    let (docx_st, _docx_hdrs, docx_bytes) = client
        .get_bytes(&format!("/api/chat/{sid}/export/docx"))
        .await
        .expect("GET /api/chat/{sid}/export/docx");
    assert_eq!(docx_st, StatusCode::OK);
    assert_valid_docx_contains(&docx_bytes, &["Türkçe", "İstanbul Şubesi"]);

    let (pdf_st, pdf_hdrs, pdf_bytes) = client
        .get_bytes(&format!("/api/chat/{sid}/export/pdf"))
        .await
        .expect("GET /api/chat/{sid}/export/pdf");
    assert_eq!(pdf_st, StatusCode::OK);
    let ct = pdf_hdrs
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        ct.contains("application/pdf"),
        "expected application/pdf Content-Type, got {ct}"
    );
    assert_valid_turkish_pdf(&pdf_bytes);

    mock_llm.shutdown().await;
}

#[tokio::test]
async fn t3_14_chat_account_scope_isolation_across_imap_and_gmail() {
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    let mock_oauth = MockOAuthMailServer::start()
        .await
        .expect("start MockOAuthMailServer");
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");

    mock_imap.add_inbox_email(eml_multipart(
        "alpha@imap.org",
        "imap.user@example.com",
        "IMAP Alpha Secret",
        "Alpha body token ALPHA_991",
        None,
        None,
        &[],
    ));
    mock_oauth.add_gmail_message(MockGmailMessage {
        id: "gm-beta-1".to_string(),
        thread_id: "gt-beta-1".to_string(),
        label_ids: vec!["INBOX".to_string(), "UNREAD".to_string()],
        internal_date_ms: 1_764_930_000_000,
        from: "beta@gmail.com".to_string(),
        to: "mock.user@gmail.com".to_string(),
        cc: None,
        subject: "Gmail Beta Secret".to_string(),
        internet_message_id: Some("<beta-1@gmail.com>".to_string()),
        in_reply_to: None,
        references: None,
        list_unsubscribe: None,
        list_unsubscribe_post: None,
        body_text: Some("Confidential Gmail Beta payload BETA_772".to_string()),
        body_html: None,
        attachments: vec![],
    });

    let (_instance, client) = boot_admin_with_env(&oauth_envs(&mock_oauth)).await;
    let pid = create_provider(&client, &mock_llm, "LLM", true).await;
    let acc_imap = create_imap_account(
        &client,
        &mock_imap,
        "imap.user@example.com",
        Some(&pid),
        false,
        false,
    )
    .await;
    let acc_gmail = connect_gmail_account(&client, Some(30)).await;

    let imap_emails = trigger_sync_and_wait_emails(&client, &acc_imap, 1).await;
    let e1_id = json_str(&imap_emails[0], &["id"]).expect("e1 id").to_string();
    wait_email_analysis_status(&client, &e1_id, &["completed"]).await;

    let gmail_emails = trigger_sync_and_wait_emails(&client, &acc_gmail, 1).await;
    let e2_id = json_str(&gmail_emails[0], &["id"]).expect("e2 id").to_string();
    wait_email_analysis_status(&client, &e2_id, &["completed"]).await;

    // Both accounts synced & analyzed; now script chat turns
    mock_llm.clear_recorded();
    mock_llm.push_chat_turns([
        ScriptedChatTurn {
            content: None,
            tool_calls: vec![MockToolCall {
                id: "tc-scope-1".to_string(),
                name: "summarize_unread".to_string(),
                arguments_json: json!({ "limit": 10 }).to_string(),
            }],
            ..Default::default()
        },
        ScriptedChatTurn {
            content: None,
            tool_calls: vec![MockToolCall {
                id: "tc-scope-2".to_string(),
                name: "search_emails".to_string(),
                arguments_json: json!({ "query": "Gmail Beta Secret", "limit": 10 }).to_string(),
            }],
            ..Default::default()
        },
        ScriptedChatTurn {
            content: None,
            tool_calls: vec![MockToolCall {
                id: "tc-scope-3".to_string(),
                name: "fetch_email".to_string(),
                arguments_json: json!({ "email_id": e2_id }).to_string(),
            }],
            ..Default::default()
        },
        ScriptedChatTurn {
            content: Some("Scoped strictly to IMAP Alpha.".to_string()),
            ..Default::default()
        },
    ]);

    let sid = create_chat_session(&client, "Scoped IMAP", Some(&acc_imap)).await;
    let (_uid, _asst_id, events) =
        send_chat_and_stream(&client, &sid, "Inspect unread and search beta").await;

    let recorded = mock_llm.recorded_chat_requests();
    let all_llm_text: String = recorded
        .iter()
        .map(|r| r.raw.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        all_llm_text.contains("IMAP Alpha Secret"),
        "expected IMAP Alpha Secret visible in scoped tool result"
    );
    assert!(
        !all_llm_text.contains("BETA_772"),
        "Gmail Beta body must NOT leak into IMAP-scoped chat tool results"
    );
    assert!(
        !events
            .iter()
            .any(|e| format!("{e:?}").contains("BETA_772")),
        "SSE stream must NOT leak Gmail Beta body"
    );

    mock_llm.shutdown().await;
    mock_oauth.shutdown().await;
    mock_imap.shutdown().await;
}

#[tokio::test]
async fn t3_15_telegram_bot_chat_commands_web_session_and_turkish_pdf() {
    let mock_tg = MockTelegramWebhookServer::start()
        .await
        .expect("start MockTelegramWebhookServer");
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");

    let (_instance, client) = boot_admin_with_env(&telegram_envs(&mock_tg)).await;
    let (_, inactive) = compute_quiet_hours_pair();
    let set_resp = client
        .put_json(
            "/api/settings",
            &json!({ "quietHoursStart": inactive.0, "quietHoursEnd": inactive.1 }),
        )
        .await
        .expect("PUT /api/settings");
    assert!(set_resp.status().is_success());

    let pid = create_provider(&client, &mock_llm, "LLM", true).await;
    let aid = create_imap_account(
        &client,
        &mock_imap,
        "me@example.com",
        Some(&pid),
        false,
        false,
    )
    .await;

    mock_imap.add_inbox_email(eml_multipart(
        "muhasebe@sirket.com.tr",
        "me@example.com",
        "İstanbul Faturası",
        "İstanbul faturası tutarı 1500 TL ğüşiöçİĞÜŞÖÇ",
        None,
        None,
        &[],
    ));
    let emails = trigger_sync_and_wait_emails(&client, &aid, 1).await;
    let eid = json_str(&emails[0], &["id"]).expect("eid");
    wait_email_analysis_status(&client, eid, &["completed"]).await;

    mock_llm.set_default_chat_response("İstanbul faturası 1500 TL olarak kaydedilmiştir.");
    let _chan = create_telegram_channel(&client, "123:tok", &["7001"]).await;

    mock_tg.push_text_message(7001, 7001, "ali", "/newchat");
    poll_until(
        Duration::from_secs(10),
        Duration::from_millis(100),
        || async {
            let msgs = mock_tg.sent_messages();
            if !msgs.is_empty() {
                Ok(Some(msgs))
            } else {
                Ok(None)
            }
        },
    )
    .await
    .expect("expected reply to /newchat");

    let count_before_ask = mock_tg.sent_messages().len();
    let edited_before_ask = mock_tg.edited_messages().len();
    mock_tg.push_text_message(7001, 7001, "ali", "/ask İstanbul faturası nedir?");
    let ask_texts = poll_until(
        Duration::from_secs(15),
        Duration::from_millis(100),
        || async {
            let texts: Vec<String> = mock_tg
                .sent_messages()
                .into_iter()
                .skip(count_before_ask)
                .map(|m| m.text)
                .chain(
                    mock_tg
                        .edited_messages()
                        .into_iter()
                        .skip(edited_before_ask)
                        .map(|m| m.text),
                )
                .collect();
            if texts.iter().any(|t| t.contains("1500 TL")) {
                Ok(Some(texts))
            } else {
                Ok(None)
            }
        },
    )
    .await
    .expect("expected reply to /ask containing '1500 TL'");
    assert!(
        ask_texts
            .iter()
            .all(|t| !t.to_ascii_lowercase().contains("error")),
        "expected /ask reply without error text: {ask_texts:?}"
    );

    mock_tg.push_text_message(7001, 7001, "ali", "/export pdf");
    let docs = poll_until(
        Duration::from_secs(15),
        Duration::from_millis(100),
        || async {
            let docs = mock_tg.sent_documents();
            if docs.is_empty() {
                Ok(None)
            } else {
                Ok(Some(docs))
            }
        },
    )
    .await
    .expect("expected PDF document from /export pdf");
    assert_valid_turkish_pdf(&docs[0].bytes);

    let count_before_pinned = mock_tg.sent_messages().len();
    let edited_before_pinned = mock_tg.edited_messages().len();
    mock_tg.push_text_message(7001, 7001, "ali", "/pinned");
    let pinned_texts = poll_until(
        Duration::from_secs(10),
        Duration::from_millis(100),
        || async {
            let texts: Vec<String> = mock_tg
                .sent_messages()
                .into_iter()
                .skip(count_before_pinned)
                .map(|m| m.text)
                .chain(
                    mock_tg
                        .edited_messages()
                        .into_iter()
                        .skip(edited_before_pinned)
                        .map(|m| m.text),
                )
                .filter(|t| !t.trim().is_empty())
                .collect();
            if !texts.is_empty() {
                Ok(Some(texts))
            } else {
                Ok(None)
            }
        },
    )
    .await
    .expect("expected non-empty reply to /pinned");
    assert!(
        pinned_texts
            .iter()
            .all(|t| !t.to_ascii_lowercase().contains("error")),
        "expected /pinned reply without 'error': {pinned_texts:?}"
    );

    let (chats_st, chats_val) = client.get_json("/api/chat").await.expect("GET /api/chat");
    assert_eq!(chats_st, StatusCode::OK);
    let chats = json_array(&chats_val, &["sessions", "chats"])
        .cloned()
        .or_else(|| chats_val.as_array().cloned())
        .unwrap_or_default();
    assert!(
        !chats.is_empty(),
        "expected Telegram bot session persisted and visible via GET /api/chat"
    );

    mock_imap.shutdown().await;
    mock_llm.shutdown().await;
    mock_tg.shutdown().await;
}

#[tokio::test]
async fn t3_16_actions_telegram_alert_and_inline_callbacks_done_archive() {
    let mock_tg = MockTelegramWebhookServer::start()
        .await
        .expect("start MockTelegramWebhookServer");
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    mock_llm.set_default_analysis_json(
        json!({
            "classification": "actionable",
            "priority": "high",
            "sentiment": "urgent",
            "summary": "Immediate wire approval needed",
            "actionItems": [
                { "task": "Approve wire", "deadline": "2026-12-10T10:00:00Z" }
            ]
        })
        .to_string(),
    );
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");

    let (_instance, client) = boot_admin_with_env(&telegram_envs(&mock_tg)).await;
    let (_, inactive) = compute_quiet_hours_pair();
    let set_resp = client
        .put_json(
            "/api/settings",
            &json!({ "quietHoursStart": inactive.0, "quietHoursEnd": inactive.1 }),
        )
        .await
        .expect("PUT /api/settings");
    assert!(set_resp.status().is_success());

    let pid = create_provider(&client, &mock_llm, "LLM", true).await;
    let _chan = create_telegram_channel(&client, "123:tok", &["7002"]).await;
    let aid = create_imap_account(
        &client,
        &mock_imap,
        "me@example.com",
        Some(&pid),
        false,
        false,
    )
    .await;

    mock_imap.add_inbox_email(eml_multipart_recent(
        "cfo@example.com",
        "me@example.com",
        "Urgent Wire Approval",
        "Please approve wire transfer today.",
        None,
        None,
        &[],
    ));
    let emails = trigger_sync_and_wait_emails(&client, &aid, 1).await;
    let eid = json_str(&emails[0], &["id"]).expect("eid").to_string();
    wait_email_analysis_status(&client, &eid, &["completed"]).await;

    let actions = fetch_actions(&client, "").await;
    let action_id = actions
        .iter()
        .find(|a| json_str(a, &["title"]) == Some("Approve wire"))
        .and_then(|a| json_str(a, &["id"]))
        .expect("Approve wire action id")
        .to_string();

    let alerts = poll_until(
        Duration::from_secs(15),
        Duration::from_millis(100),
        || async {
            let msgs = mock_tg.sent_messages();
            if msgs.is_empty() {
                Ok(None)
            } else {
                Ok(Some(msgs))
            }
        },
    )
    .await
    .expect("expected urgent Telegram alert");
    assert!(
        alerts.iter().any(|m| m.reply_markup.is_some()),
        "expected inline keyboard reply_markup on urgent alert: {alerts:?}"
    );

    mock_tg.push_callback_query(7002, 7002, 100, &format!("done:{action_id}"));
    mock_tg.push_callback_query(7002, 7002, 100, &format!("archive:{eid}"));

    poll_until(
        Duration::from_secs(15),
        Duration::from_millis(100),
        || async {
            if mock_tg.callback_answers().len() >= 2 {
                Ok(Some(()))
            } else {
                Ok(None)
            }
        },
    )
    .await
    .expect("expected 2 answerCallbackQuery calls");

    poll_until(
        Duration::from_secs(10),
        Duration::from_millis(100),
        || async {
            let list = fetch_actions(&client, "").await;
            let done = list.iter().any(|a| {
                json_str(a, &["id"]) == Some(action_id.as_str())
                    && json_str(a, &["status"]) == Some("done")
            });
            if done {
                Ok(Some(()))
            } else {
                Ok(None)
            }
        },
    )
    .await
    .expect("action should become status='done' after done:<id> callback");

    poll_until(
        Duration::from_secs(10),
        Duration::from_millis(100),
        || async {
            let d = fetch_email_detail(&client, &eid).await;
            if json_bool(&d, &["isArchived"]) == Some(true) {
                Ok(Some(()))
            } else {
                Ok(None)
            }
        },
    )
    .await
    .expect("email should become isArchived=true after archive:<id> callback");

    mock_imap.shutdown().await;
    mock_llm.shutdown().await;
    mock_tg.shutdown().await;
}

#[tokio::test]
async fn t3_17_sla_engine_quiet_hours_midnight_wrap_suppression_and_fire() {
    let mock_tg = MockTelegramWebhookServer::start()
        .await
        .expect("start MockTelegramWebhookServer");
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    mock_llm.set_default_analysis_json(
        json!({
            "classification": "actionable",
            "priority": "medium",
            "sentiment": "neutral",
            "summary": "SLA tracked task",
            "actionItems": [
                { "task": "Deliver SLA brief", "deadline": "2026-12-12T10:00:00Z" }
            ]
        })
        .to_string(),
    );
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");

    let (instance, client) = boot_admin_with_env(&telegram_envs(&mock_tg)).await;
    let ((active_start, active_end), (inactive_start, inactive_end)) = compute_quiet_hours_pair();
    assert!(
        active_start > active_end,
        "expected midnight-wrapping Quiet Hours: ({active_start}, {active_end})"
    );

    let set1 = client
        .put_json(
            "/api/settings",
            &json!({ "quietHoursStart": active_start, "quietHoursEnd": active_end }),
        )
        .await
        .expect("PUT /api/settings active quiet hours");
    assert!(set1.status().is_success());

    let pid = create_provider(&client, &mock_llm, "LLM", true).await;
    let _chan = create_telegram_channel(&client, "123:tok", &["7003"]).await;
    let aid = create_imap_account(
        &client,
        &mock_imap,
        "me@example.com",
        Some(&pid),
        false,
        false,
    )
    .await;

    mock_imap.add_inbox_email(eml_multipart(
        "ops@example.com",
        "me@example.com",
        "SLA Check Email",
        "Please prepare the SLA brief.",
        None,
        None,
        &[],
    ));
    let emails = trigger_sync_and_wait_emails(&client, &aid, 1).await;
    let eid = json_str(&emails[0], &["id"]).expect("eid");
    wait_email_analysis_status(&client, eid, &["completed"]).await;

    let actions = fetch_actions(&client, "").await;
    let act_id = actions
        .iter()
        .find(|a| json_str(a, &["title"]) == Some("Deliver SLA brief"))
        .and_then(|a| json_str(a, &["id"]))
        .expect("Deliver SLA brief action id")
        .to_string();

    mock_tg.clear_recorded();
    let due_past = (Utc::now() - chrono::Duration::seconds(2)).to_rfc3339();
    let sla_resp = client
        .post_json(
            &format!("/api/actions/{act_id}/sla"),
            &json!({ "remindAt": due_past, "escalated": false }),
        )
        .await
        .expect("POST /api/actions/{id}/sla");
    assert_eq!(sla_resp.status(), StatusCode::CREATED);

    // During active midnight-wrapping Quiet Hours, non-escalated SLA must be suppressed
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(
        mock_tg.sent_messages().is_empty(),
        "expected SLA reminder suppressed during midnight-wrapping Quiet Hours ({active_start}..{active_end})"
    );

    // Move Quiet Hours outside current UTC hour
    let set2 = client
        .put_json(
            "/api/settings",
            &json!({ "quietHoursStart": inactive_start, "quietHoursEnd": inactive_end }),
        )
        .await
        .expect("PUT /api/settings inactive quiet hours");
    assert!(set2.status().is_success());

    let msgs = poll_until(
        Duration::from_secs(20),
        Duration::from_millis(200),
        || async {
            let sent = mock_tg.sent_messages();
            if sent.is_empty() {
                Ok(None)
            } else {
                Ok(Some(sent))
            }
        },
    )
    .await
    .expect("expected SLA reminder notification after exiting Quiet Hours");
    assert!(
        msgs.iter().any(|m| m.text.contains("Deliver SLA brief")),
        "expected SLA notification mentioning action title, got {msgs:?}"
    );

    let fired_at: Option<String> = rusqlite::OptionalExtension::optional(
        instance
            .open_sqlite_readonly()
            .expect("sqlite")
            .query_row(
                "SELECT fired_at FROM sla_reminders WHERE action_item_id = ?1 AND fired_at IS NOT NULL LIMIT 1",
                [&act_id],
                |r| r.get(0),
            ),
    )
    .expect("query fired_at")
    .flatten();
    assert!(
        fired_at.is_some(),
        "expected sla_reminders.fired_at IS NOT NULL after firing"
    );

    mock_imap.shutdown().await;
    mock_llm.shutdown().await;
    mock_tg.shutdown().await;
}

#[tokio::test]
async fn t3_18_reports_xlsx_multisheet_actions_contacts_and_formula_safety() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    mock_llm.set_default_analysis_json(
        json!({
            "classification": "actionable",
            "priority": "high",
            "sentiment": "neutral",
            "summary": "Türkçe Özet: ğüşiöçİĞÜŞÖÇ",
            "actionItems": [
                { "task": "=CMD|'/C calc'!A0", "deadline": "2026-12-12T10:00:00Z" }
            ]
        })
        .to_string(),
    );
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");

    let (_instance, client) = boot_admin_default().await;
    let pid = create_provider(&client, &mock_llm, "LLM", true).await;
    let aid = create_imap_account(
        &client,
        &mock_imap,
        "me@example.com",
        Some(&pid),
        false,
        false,
    )
    .await;

    mock_imap.add_inbox_email(eml_multipart(
        "turkish@vendor.com",
        "me@example.com",
        "İstanbul Fatura Raporu",
        TURKISH_SAMPLE_TEXT,
        None,
        None,
        &[],
    ));
    mock_imap.add_inbox_email(eml_multipart(
        "formula@vendor.com",
        "me@example.com",
        "=1+1",
        "Formula injection test body",
        None,
        None,
        &[],
    ));

    let emails = trigger_sync_and_wait_emails(&client, &aid, 2).await;
    for em in &emails {
        let eid = json_str(em, &["id"]).expect("eid");
        wait_email_analysis_status(&client, eid, &["completed"]).await;
    }

    let (xlsx_st, _xlsx_hdrs, xlsx_bytes) = client
        .get_bytes("/api/reports/export?scope=digest&format=xlsx")
        .await
        .expect("GET /api/reports/export xlsx");
    assert_eq!(xlsx_st, StatusCode::OK);
    assert!(xlsx_bytes.starts_with(b"PK\x03\x04"));

    {
        let archive = ZipArchive::new(Cursor::new(&xlsx_bytes)).expect("open XLSX zip");
        assert!(archive.len() >= 3);
        let mut has_workbook = false;
        let mut has_sheet = false;
        for i in 0..archive.len() {
            let name = archive.name_for_index(i).unwrap_or("");
            if name == "xl/workbook.xml" {
                has_workbook = true;
            }
            if name.starts_with("xl/worksheets/sheet") && name.ends_with(".xml") {
                has_sheet = true;
            }
        }
        assert!(has_workbook && has_sheet, "expected OOXML workbook + sheet");
    }

    let mut wb: Xlsx<_> = open_workbook_from_rs(Cursor::new(&xlsx_bytes)).expect("calamine open");
    let sheet_names = wb.sheet_names();
    assert!(
        sheet_names.iter().any(|s| s == "Emails")
            && sheet_names.iter().any(|s| s == "Action Items")
            && sheet_names.iter().any(|s| s == "Contacts"),
        "expected multi-sheet Emails, Action Items, Contacts; got {sheet_names:?}"
    );

    let mut all_cells = String::new();
    for name in &sheet_names {
        if let Ok(range) = wb.worksheet_range(name) {
            for row in range.rows() {
                for cell in row {
                    if let Data::String(s) = cell {
                        all_cells.push_str(s);
                        all_cells.push('\n');
                    }
                }
            }
        }
    }
    assert!(
        all_cells.contains("İstanbul") && all_cells.contains("ğüşiöçİĞÜŞÖÇ"),
        "expected Turkish UTF-8 text preserved in XLSX cells"
    );

    let (csv_act_st, _h1, csv_act_bytes) = client
        .get_bytes("/api/reports/export?scope=actions&format=csv")
        .await
        .expect("GET /api/reports/export actions csv");
    assert_eq!(csv_act_st, StatusCode::OK);
    let csv_act = String::from_utf8(csv_act_bytes).expect("utf8 actions csv");
    assert!(
        csv_act.contains("'=CMD"),
        "expected '=CMD formula neutralization in actions CSV: {csv_act}"
    );

    let (csv_email_st, _h2, csv_email_bytes) = client
        .get_bytes("/api/reports/export?scope=emails&format=csv")
        .await
        .expect("GET /api/reports/export emails csv");
    assert_eq!(csv_email_st, StatusCode::OK);
    let csv_email = String::from_utf8(csv_email_bytes).expect("utf8 emails csv");
    assert!(
        csv_email.contains("'=1+1"),
        "expected '=1+1 formula neutralization in emails CSV: {csv_email}"
    );

    mock_imap.shutdown().await;
    mock_llm.shutdown().await;
}

#[tokio::test]
async fn t3_19_pipeline_llm_outage_dashboard_counts_and_requeue_recovery() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    mock_llm.set_global_chat_error(Some((503, "Service Unavailable".to_string())));
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");

    let (_instance, client) = boot_admin_default().await;
    let pid = create_provider(&client, &mock_llm, "LLM", true).await;
    let aid = create_imap_account(
        &client,
        &mock_imap,
        "me@example.com",
        Some(&pid),
        false,
        false,
    )
    .await;

    mock_imap.add_inbox_email(eml_multipart(
        "a@example.com",
        "me@example.com",
        "Outage Mail 1",
        "Body 1 during outage",
        None,
        None,
        &[],
    ));
    mock_imap.add_inbox_email(eml_multipart(
        "b@example.com",
        "me@example.com",
        "Outage Mail 2",
        "Body 2 during outage",
        None,
        None,
        &[],
    ));

    let emails = trigger_sync_and_wait_emails(&client, &aid, 2).await;
    for em in &emails {
        let eid = json_str(em, &["id"]).expect("eid");
        wait_email_analysis_status(&client, eid, &["failed"]).await;
    }

    let (dash_st, dash_val) = client
        .get_json("/api/stats/dashboard")
        .await
        .expect("GET /api/stats/dashboard");
    assert_eq!(dash_st, StatusCode::OK);
    assert!(
        json_i64(&dash_val, &["unprocessedCount"]).unwrap_or(0) >= 2,
        "expected unprocessedCount >= 2 during LLM outage: {dash_val}"
    );
    assert!(
        json_i64(&dash_val, &["failedAnalysis"]).unwrap_or(0) >= 2
            && json_array(&dash_val, &["failedAnalysisJobs"])
                .map(|a| a.len())
                .unwrap_or(0)
                >= 2,
        "expected failedAnalysis & failedAnalysisJobs >= 2 during LLM outage: {dash_val}"
    );

    mock_llm.set_global_chat_error(None);
    let req_resp = client
        .post_json("/api/emails/requeue-pending", &json!({}))
        .await
        .expect("POST /api/emails/requeue-pending");
    assert_eq!(req_resp.status(), StatusCode::OK);
    let req_val: Value = req_resp.json().await.expect("requeue json");
    assert!(
        json_i64(&req_val, &["queued"]).unwrap_or(0) >= 2,
        "expected queued >= 2 on requeue: {req_val}"
    );

    for em in &emails {
        let eid = json_str(em, &["id"]).expect("eid");
        wait_email_analysis_status(&client, eid, &["completed"]).await;
    }

    poll_until(
        Duration::from_secs(10),
        Duration::from_millis(100),
        || async {
            let (st, val) = client.get_json("/api/stats/dashboard").await?;
            if st != StatusCode::OK {
                return Ok(None);
            }
            if json_i64(&val, &["unprocessedCount"]) == Some(0)
                && json_i64(&val, &["failedAnalysis"]) == Some(0)
                && json_array(&val, &["failedAnalysisJobs"]).is_some_and(|a| a.is_empty())
            {
                Ok(Some(()))
            } else {
                Ok(None)
            }
        },
    )
    .await
    .expect("dashboard unprocessedCount and failedAnalysisJobs should drop to 0 after recovery");

    mock_imap.shutdown().await;
    mock_llm.shutdown().await;
}

#[tokio::test]
async fn t3_20_contact_purge_updates_rag_search_and_dashboard_stats() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");

    let (instance, client) = boot_admin_default().await;
    let pid = create_provider(&client, &mock_llm, "LLM", true).await;
    let aid = create_imap_account(
        &client,
        &mock_imap,
        "me@example.com",
        Some(&pid),
        false,
        false,
    )
    .await;

    mock_imap.add_inbox_email(eml_multipart(
        "purge.me@bulk.com",
        "me@example.com",
        "Bulk Offer 1 PURGE_TOKEN_991",
        "Promo content PURGE_TOKEN_991 alpha",
        None,
        None,
        &[],
    ));
    mock_imap.add_inbox_email(eml_multipart(
        "purge.me@bulk.com",
        "me@example.com",
        "Bulk Offer 2 PURGE_TOKEN_991",
        "Promo content PURGE_TOKEN_991 beta",
        None,
        None,
        &[],
    ));
    mock_imap.add_inbox_email(eml_multipart(
        "keep@good.com",
        "me@example.com",
        "Important Keep KEEP_TOKEN_101",
        "Keep this content KEEP_TOKEN_101",
        None,
        None,
        &[],
    ));

    let emails = trigger_sync_and_wait_emails(&client, &aid, 3).await;
    for em in &emails {
        let eid = json_str(em, &["id"]).expect("eid");
        wait_email_analysis_status(&client, eid, &["completed"]).await;
    }

    poll_until(
        Duration::from_secs(15),
        Duration::from_millis(100),
        || async {
            let conn = instance.open_sqlite_readonly()?;
            let cnt: i64 =
                conn.query_row("SELECT COUNT(*) FROM rag_chunks", [], |r| r.get(0))?;
            if cnt >= 3 {
                Ok(Some(()))
            } else {
                Ok(None)
            }
        },
    )
    .await
    .expect("expected >= 3 rag_chunks");

    let (dash_before_st, dash_before) = client
        .get_json("/api/stats/dashboard")
        .await
        .expect("dashboard before");
    assert_eq!(dash_before_st, StatusCode::OK);
    assert_eq!(json_i64(&dash_before, &["totalEmails"]), Some(3));
    let emb_before = json_i64(&dash_before, &["embeddingsCount"]).unwrap_or(0);
    assert!(emb_before >= 3);

    let contacts = fetch_contacts(&client, "search=purge.me@bulk.com").await;
    let purge_id = contacts
        .iter()
        .find(|c| json_str(c, &["emailAddress"]) == Some("purge.me@bulk.com"))
        .and_then(|c| json_str(c, &["id"]))
        .expect("purge contact id")
        .to_string();

    let purge_resp = client
        .delete(&format!("/api/contacts/{purge_id}/purge"))
        .await
        .expect("DELETE /api/contacts/{id}/purge");
    assert_eq!(purge_resp.status(), StatusCode::OK);
    let purge_val: Value = purge_resp.json().await.expect("purge json");
    assert_eq!(json_bool(&purge_val, &["success"]), Some(true));
    assert_eq!(json_i64(&purge_val, &["emailsDeleted"]), Some(2));

    let (dash_after_st, dash_after) = client
        .get_json("/api/stats/dashboard")
        .await
        .expect("dashboard after");
    assert_eq!(dash_after_st, StatusCode::OK);
    assert_eq!(json_i64(&dash_after, &["totalEmails"]), Some(1));
    let emb_after = json_i64(&dash_after, &["embeddingsCount"]).unwrap_or(0);
    assert!(
        emb_after < emb_before && emb_after >= 1,
        "expected embeddingsCount to decrement from {emb_before}, got {emb_after}"
    );

    mock_llm.clear_recorded();
    let sid = create_chat_session(&client, "Post Purge Search", None).await;
    let (_uid, _asst_id, _events) =
        send_chat_and_stream(&client, &sid, "Find PURGE_TOKEN_991").await;

    let recorded = mock_llm.recorded_chat_requests();
    for req in &recorded {
        let raw_prompt = req.raw.to_string();
        assert!(
            !raw_prompt.contains("Promo content PURGE_TOKEN_991")
                && !raw_prompt.contains("Bulk Offer")
                && !raw_prompt.contains("purge.me@bulk.com"),
            "purged-email-unique tokens leaked into LLM prompt: {raw_prompt}"
        );
        let mut check_val = req.raw.clone();
        // Strip the user's own question string even if wrapped with framing
        if let Some(msgs) = check_val.get_mut("messages").and_then(Value::as_array_mut) {
            for m in msgs {
                if json_str(m, &["role"]) == Some("user") {
                    if let Some(c) = m.get("content").and_then(Value::as_str) {
                        let redacted = c.replace("Find PURGE_TOKEN_991", "<redacted-query>");
                        m["content"] = Value::String(redacted);
                    }
                }
            }
        }
        assert!(
            !check_val.to_string().contains("PURGE_TOKEN_991"),
            "purged email RAG context leaked into LLM prompt: {check_val}"
        );
    }

    let (rem_st, rem_val) = client
        .get_json("/api/emails")
        .await
        .expect("GET /api/emails");
    assert_eq!(rem_st, StatusCode::OK);
    let rem = json_array(&rem_val, &["emails"]).expect("remaining emails");
    assert_eq!(rem.len(), 1);
    assert!(json_str(&rem[0], &["subject"])
        .unwrap_or("")
        .contains("KEEP_TOKEN_101"));

    mock_imap.shutdown().await;
    mock_llm.shutdown().await;
}

#[tokio::test]
async fn t3_21_telegram_daily_digest_dedup_and_audit_logs() {
    let mock_tg = MockTelegramWebhookServer::start()
        .await
        .expect("start MockTelegramWebhookServer");
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    mock_llm.set_default_analysis_json(
        json!({
            "classification": "actionable",
            "priority": "high",
            "sentiment": "neutral",
            "summary": "İstanbul günlük özet öğesi",
            "actionItems": [
                { "task": "Günlük raporu onayla", "deadline": "2026-12-12T10:00:00Z" }
            ]
        })
        .to_string(),
    );
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");

    let (_instance, client) = boot_admin_with_env(&telegram_envs(&mock_tg)).await;
    let (_, inactive) = compute_quiet_hours_pair();
    let set_resp = client
        .put_json(
            "/api/settings",
            &json!({
                "quietHoursStart": inactive.0,
                "quietHoursEnd": inactive.1,
                "digestSchedule": "* * * * *",
            }),
        )
        .await
        .expect("PUT /api/settings");
    assert!(set_resp.status().is_success());
    let set_val: Value = set_resp.json().await.expect("settings json");
    assert_eq!(
        json_str(&set_val, &["digestSchedule"]),
        Some("* * * * *"),
        "expected digestSchedule persisted: {set_val}"
    );

    let pid = create_provider(&client, &mock_llm, "LLM", true).await;
    let _chan = create_telegram_channel(&client, "123:tok", &["7004"]).await;
    let aid = create_imap_account(
        &client,
        &mock_imap,
        "me@example.com",
        Some(&pid),
        false,
        false,
    )
    .await;

    mock_imap.add_inbox_email(eml_multipart(
        "finans@sirket.com.tr",
        "me@example.com",
        "İstanbul Günlük Özet",
        TURKISH_SAMPLE_TEXT,
        None,
        None,
        &[],
    ));
    let emails = trigger_sync_and_wait_emails(&client, &aid, 1).await;
    let eid = json_str(&emails[0], &["id"]).expect("eid");
    wait_email_analysis_status(&client, eid, &["completed"]).await;

    mock_tg.clear_recorded();
    mock_tg.push_text_message(7004, 7004, "ops", "/digest");
    let docs = poll_until(
        Duration::from_secs(15),
        Duration::from_millis(100),
        || async {
            let d = mock_tg.sent_documents();
            if d.is_empty() {
                Ok(None)
            } else {
                Ok(Some(d))
            }
        },
    )
    .await
    .expect("expected Turkish PDF digest sent via Telegram");
    assert_valid_turkish_pdf(&docs[0].bytes);

    // Verify digest report export endpoint also returns a valid Turkish PDF
    let (rep_st, rep_hdrs, rep_bytes) = client
        .get_bytes("/api/reports/export?scope=digest&format=pdf")
        .await
        .expect("GET /api/reports/export?scope=digest&format=pdf");
    assert_eq!(rep_st, StatusCode::OK);
    let rep_ct = rep_hdrs
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        rep_ct.contains("application/pdf"),
        "expected application/pdf Content-Type for digest export, got {rep_ct}"
    );
    assert_valid_turkish_pdf(&rep_bytes);

    // Scheduled digest deduplication check with digestSchedule="* * * * *":
    // On the same UTC day, at most 1 scheduled digest can be emitted (0 if already sent/deduped
    // by /digest or prior tick, or 1 if the scheduled tick fires once now) and repeat ticks must
    // emit 0 additional scheduled digests.
    let count_before_window = mock_tg.sent_documents().len();
    tokio::time::sleep(Duration::from_secs(2)).await;
    let count_mid = mock_tg.sent_documents().len();
    assert!(
        count_mid <= count_before_window + 1,
        "expected at most 1 scheduled digest on same UTC day even with digestSchedule='* * * * *' (before={count_before_window}, mid={count_mid})"
    );
    if count_mid > count_before_window {
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(
            mock_tg.sent_documents().len(),
            count_mid,
            "same-day scheduled digest must be deduplicated after first scheduled emission"
        );
    }

    let (audit_st, audit_val) = client
        .get_json("/api/audit/logs?limit=100")
        .await
        .expect("GET /api/audit/logs");
    assert_eq!(audit_st, StatusCode::OK);
    let logs = json_array(&audit_val, &["logs"]).expect("audit logs array");
    let has_channel_or_digest_audit = logs.iter().any(|entry| {
        let action = json_str(entry, &["action"])
            .unwrap_or("")
            .to_ascii_lowercase();
        let entity = json_str(entry, &["entityType"])
            .unwrap_or("")
            .to_ascii_lowercase();
        ["channel", "telegram", "digest", "notif"]
            .iter()
            .any(|kw| action.contains(kw) || entity.contains(kw))
    });
    assert!(
        has_channel_or_digest_audit,
        "expected audit_logs entries matching channel/telegram/digest/notification in action/entityType: {logs:?}"
    );

    mock_imap.shutdown().await;
    mock_llm.shutdown().await;
    mock_tg.shutdown().await;
}

#[tokio::test]
async fn t3_22_multi_user_oauth_reindex_isolation_and_resync() {
    let mock_oauth = MockOAuthMailServer::start()
        .await
        .expect("start MockOAuthMailServer");
    mock_oauth.add_gmail_message(MockGmailMessage {
        id: "gm-u-1".to_string(),
        thread_id: "gt-u-1".to_string(),
        label_ids: vec!["INBOX".to_string()],
        internal_date_ms: 1_764_930_000_000,
        from: "one@gmail.com".to_string(),
        to: "mock.user@gmail.com".to_string(),
        cc: None,
        subject: "User A Gmail One".to_string(),
        internet_message_id: Some("<ua-1@gmail.com>".to_string()),
        in_reply_to: None,
        references: None,
        list_unsubscribe: None,
        list_unsubscribe_post: None,
        body_text: Some("User A body 1".to_string()),
        body_html: None,
        attachments: vec![],
    });
    mock_oauth.add_gmail_message(MockGmailMessage {
        id: "gm-u-2".to_string(),
        thread_id: "gt-u-2".to_string(),
        label_ids: vec!["INBOX".to_string()],
        internal_date_ms: 1_764_930_100_000,
        from: "two@gmail.com".to_string(),
        to: "mock.user@gmail.com".to_string(),
        cc: None,
        subject: "User A Gmail Two".to_string(),
        internet_message_id: Some("<ua-2@gmail.com>".to_string()),
        in_reply_to: None,
        references: None,
        list_unsubscribe: None,
        list_unsubscribe_post: None,
        body_text: Some("User A body 2".to_string()),
        body_html: None,
        attachments: vec![],
    });

    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    mock_imap.add_inbox_email(eml_multipart(
        "peer@imap.com",
        "userb@example.com",
        "User B Private Mail",
        "User B confidential data",
        None,
        None,
        &[],
    ));
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");

    // User A is admin (so POST /api/emails/reindex works whether user-scoped or AdminOnly)
    let (instance, user_a) = boot_admin_with_env(&oauth_envs(&mock_oauth)).await;
    let p_a = create_provider(&user_a, &mock_llm, "Provider A", true).await;
    let acc_a = connect_gmail_account(&user_a, Some(30)).await;
    let rule_resp = user_a
        .post_json(
            "/api/rules",
            &json!({
                "accountId": acc_a,
                "priorityOrder": 1,
                "conditionType": "subject_contains",
                "conditionValue": "VIP",
                "actionType": "force_priority",
                "actionValue": "high",
                "isEnabled": true
            }),
        )
        .await
        .expect("User A create rule");
    assert!(rule_resp.status().is_success());

    // Create User B as member
    let create_b = user_a
        .post_json(
            "/api/users",
            &json!({
                "username": "userb",
                "displayName": "User B",
                "role": "member",
                "password": "UserBPass123!",
            }),
        )
        .await
        .expect("create user B");
    assert_eq!(create_b.status(), StatusCode::CREATED);
    let create_b_val: Value = create_b.json().await.expect("user B json");
    let user_b_id = extract_id(&create_b_val).expect("user_b id");

    let mut user_b = ApiClient::new(instance.base_url()).expect("ApiClient user_b");
    user_b
        .login("userb", "UserBPass123!")
        .await
        .expect("login userb");
    let p_b = create_provider(&user_b, &mock_llm, "Provider B", true).await;
    let acc_b = create_imap_account(
        &user_b,
        &mock_imap,
        "userb@example.com",
        Some(&p_b),
        false,
        false,
    )
    .await;

    let a_emails = trigger_sync_and_wait_emails(&user_a, &acc_a, 2).await;
    for em in &a_emails {
        let eid = json_str(em, &["id"]).expect("eid");
        wait_email_analysis_status(&user_a, eid, &["completed"]).await;
    }

    let b_emails = trigger_sync_and_wait_emails(&user_b, &acc_b, 1).await;
    let b_eid = json_str(&b_emails[0], &["id"]).expect("b_eid").to_string();
    wait_email_analysis_status(&user_b, &b_eid, &["completed"]).await;

    // Wait for User B rag_chunks to exist before reindex
    poll_until(
        Duration::from_secs(15),
        Duration::from_millis(100),
        || async {
            let conn = instance.open_sqlite_readonly()?;
            let cnt: i64 = conn.query_row(
                "SELECT COUNT(*) FROM rag_chunks WHERE user_id = ?1",
                [&user_b_id],
                |r| r.get(0),
            )?;
            if cnt >= 1 {
                Ok(Some(()))
            } else {
                Ok(None)
            }
        },
    )
    .await
    .expect("expected User B rag_chunks");

    // User A triggers reindex
    let reindex_resp = user_a
        .post_json("/api/emails/reindex", &json!({}))
        .await
        .expect("POST /api/emails/reindex");
    assert_eq!(reindex_resp.status(), StatusCode::OK);

    // User A's emails & actions cleared while config (accounts, rules, providers) stays intact
    let (a_em_st, a_em_val) = user_a
        .get_json("/api/emails")
        .await
        .expect("User A GET /api/emails");
    assert_eq!(a_em_st, StatusCode::OK);
    assert_eq!(
        json_array(&a_em_val, &["emails"]).map(Vec::len),
        Some(0),
        "expected User A emails cleared after reindex"
    );

    let (a_acc_st, a_acc_val) = user_a
        .get_json("/api/accounts")
        .await
        .expect("User A GET /api/accounts");
    assert_eq!(a_acc_st, StatusCode::OK);
    assert!(a_acc_val.to_string().contains(&acc_a));

    let (a_rule_st, a_rule_val) = user_a
        .get_json("/api/rules")
        .await
        .expect("User A GET /api/rules");
    assert_eq!(a_rule_st, StatusCode::OK);
    assert!(a_rule_val.to_string().contains("VIP"));

    let (a_prov_st, a_prov_val) = user_a
        .get_json("/api/providers")
        .await
        .expect("User A GET /api/providers");
    assert_eq!(a_prov_st, StatusCode::OK);
    assert!(a_prov_val.to_string().contains(&p_a));

    // User B's emails, accounts, and RAG chunks remain 100% untouched
    let (b_em_st, b_em_val) = user_b
        .get_json("/api/emails")
        .await
        .expect("User B GET /api/emails");
    assert_eq!(b_em_st, StatusCode::OK);
    let b_list = json_array(&b_em_val, &["emails"]).expect("User B emails");
    assert_eq!(
        b_list.len(),
        1,
        "User B emails must be untouched by User A reindex"
    );
    assert_eq!(json_str(&b_list[0], &["id"]), Some(b_eid.as_str()));

    let b_rag_count: i64 = instance
        .open_sqlite_readonly()
        .expect("sqlite")
        .query_row(
            "SELECT COUNT(*) FROM rag_chunks WHERE user_id = ?1",
            [&user_b_id],
            |r| r.get(0),
        )
        .expect("User B rag_chunks count");
    assert!(
        b_rag_count >= 1,
        "User B rag_chunks must remain untouched after User A reindex"
    );

    // User A re-syncs all 2 Gmail messages cleanly
    let resynced = trigger_sync_and_wait_emails(&user_a, &acc_a, 2).await;
    assert_eq!(resynced.len(), 2);

    mock_llm.shutdown().await;
    mock_imap.shutdown().await;
    mock_oauth.shutdown().await;
}
