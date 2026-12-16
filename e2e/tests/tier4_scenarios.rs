use std::io::{Cursor, Read as _};
use std::time::Duration;

use axiom_e2e::fixtures::{
    eml_multipart, eml_multipart_recent, pdf_digital, pdf_digital_turkish, EmlAttachment,
    DIGITAL_PDF_SAMPLE_PAGE, TURKISH_SAMPLE_TEXT,
};
use axiom_e2e::harness::{
    json_array, json_bool, json_i64, json_str, poll_until, ApiClient, AxiomInstance,
    AxiomLaunchConfig, SseEvent,
};
use axiom_e2e::mocks::imap_smtp::MockImapSmtpServer;
use axiom_e2e::mocks::llm::{MockLlmServer, MockToolCall, ScriptedChatTurn};
use axiom_e2e::mocks::oauth_mail::{
    MockGmailMessage, MockGraphDeltaItem, MockGraphMessage, MockOAuthMailServer,
};
use axiom_e2e::mocks::telegram_webhook::MockTelegramWebhookServer;
use axiom_e2e::mocks::CanaryHttpServer;
use calamine::{open_workbook_from_rs, Data, Reader as _, Xlsx};
use chrono::{Timelike as _, Utc};
use lopdf::Document;
use quick_xml::events::Event;
use quick_xml::Reader as XmlReader;
use reqwest::StatusCode;
use serde_json::{json, Value};
use unicode_normalization::is_nfc;
use zip::ZipArchive;

// ── Shared Opaque-Box Helpers ────────────────────────────────────────────────────────────────────

async fn spawn_with_env(extra_env: Vec<(&str, String)>) -> AxiomInstance {
    let mut cfg = AxiomLaunchConfig::default();
    for (k, v) in extra_env {
        cfg = cfg.with_env(k, v);
    }
    AxiomInstance::spawn(cfg)
        .await
        .expect("spawn AxiomInstance")
}

async fn setup_admin_client(instance: &AxiomInstance) -> (ApiClient, String) {
    let mut client = instance.client();
    client
        .setup_admin("admin", Some("E2E Admin"), "StrongPass123!")
        .await
        .expect("POST /api/auth/setup");
    let token = client
        .access_token()
        .expect("admin accessToken after setup")
        .to_string();
    (client, token)
}

fn oauth_env_vars(mock_oauth: &MockOAuthMailServer) -> Vec<(&'static str, String)> {
    vec![
        ("AXIOM_MS_OAUTH_URL", mock_oauth.ms_oauth_base_url()),
        ("MS_OAUTH_BASE_URL", mock_oauth.ms_oauth_base_url()),
        ("AXIOM_MS_GRAPH_URL", mock_oauth.ms_graph_base_url()),
        ("MS_GRAPH_BASE_URL", mock_oauth.ms_graph_base_url()),
        ("AXIOM_GMAIL_OAUTH_URL", mock_oauth.gmail_oauth_base_url()),
        ("GOOGLE_OAUTH_BASE_URL", mock_oauth.gmail_oauth_base_url()),
        ("AXIOM_GMAIL_API_URL", mock_oauth.gmail_api_base_url()),
        ("GMAIL_API_BASE_URL", mock_oauth.gmail_api_base_url()),
    ]
}

fn telegram_env_vars(mock_tg: &MockTelegramWebhookServer) -> Vec<(&'static str, String)> {
    vec![
        ("TELEGRAM_API_BASE", mock_tg.base_url()),
        ("AXIOM_TELEGRAM_API_URL", mock_tg.base_url()),
        ("TZ", "UTC".to_string()),
    ]
}

async fn create_provider(client: &ApiClient, mock_llm: &MockLlmServer, name: &str) -> String {
    let payload = json!({
        "name": name,
        "providerKind": "openai",
        "baseUrl": mock_llm.openai_v1_url(),
        "apiKey": "sk-mock-e2e-key",
        "chatModel": "qwen3:8b",
        "visionModel": "qwen2.5vl:7b",
        "embeddingModel": "bge-m3",
        "isDefault": true,
    });
    let resp = client
        .post_json("/api/providers", &payload)
        .await
        .expect("POST /api/providers");
    let status = resp.status();
    let text = resp.text().await.expect("provider body");
    assert!(
        status.is_success(),
        "POST /api/providers failed ({status}): {text}"
    );
    let val: Value = serde_json::from_str(&text).expect("provider json");
    json_str(&val, &["id"])
        .or_else(|| val.get("provider").and_then(|p| json_str(p, &["id"])))
        .expect("provider id")
        .to_string()
}

async fn create_imap_account(
    client: &ApiClient,
    mock_imap: &MockImapSmtpServer,
    email: &str,
    provider_id: Option<&str>,
    selected_folders: &[&str],
    two_way_sync: bool,
) -> String {
    let mut payload = json!({
        "providerType": "imap",
        "emailAddress": email,
        "displayName": format!("IMAP {email}"),
        "credentials": {
            "host": mock_imap.host(),
            "port": mock_imap.imap_port(),
            "username": email,
            "password": "imap-password-123",
            "tls": mock_imap.is_tls(),
            "useTls": mock_imap.is_tls(),
            "imapHost": mock_imap.host(),
            "imapPort": mock_imap.imap_port(),
            "imapTls": mock_imap.is_tls(),
            "smtpHost": mock_imap.host(),
            "smtpPort": mock_imap.smtp_port(),
            "smtpTls": mock_imap.is_tls(),
        },
        "smtpConfig": {
            "host": mock_imap.host(),
            "port": mock_imap.smtp_port(),
            "username": email,
            "password": "imap-password-123",
            "tls": mock_imap.is_tls(),
            "useTls": mock_imap.is_tls(),
        },
        "selectedFolders": selected_folders,
        "twoWaySync": two_way_sync,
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
    let text = resp.text().await.expect("account body");
    assert!(
        status.is_success(),
        "POST /api/accounts failed ({status}): {text}"
    );
    let val: Value = serde_json::from_str(&text).expect("account json");
    json_str(&val, &["id"])
        .or_else(|| val.get("account").and_then(|a| json_str(a, &["id"])))
        .expect("account id")
        .to_string()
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

fn extract_actions_list(val: &Value) -> Vec<Value> {
    if let Some(arr) = val.as_array() {
        return arr.clone();
    }
    if let Some(arr) = json_array(val, &["actions", "items", "data"]) {
        return arr.clone();
    }
    Vec::new()
}

fn extract_contacts_list(val: &Value) -> Vec<Value> {
    if let Some(arr) = val.as_array() {
        return arr.clone();
    }
    if let Some(arr) = json_array(val, &["contacts", "items", "data"]) {
        return arr.clone();
    }
    Vec::new()
}

async fn trigger_sync(client: &ApiClient, account_id: &str) {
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
}

async fn wait_emails_with_status(
    client: &ApiClient,
    account_id: &str,
    expected_count: usize,
    allowed_statuses: &[&str],
) -> Vec<Value> {
    poll_until(
        Duration::from_secs(20),
        Duration::from_millis(100),
        || async {
            let (status, val) = client
                .get_json(&format!("/api/emails?accountId={account_id}&limit=100"))
                .await?;
            if !status.is_success() {
                return Ok(None);
            }
            let list = extract_emails_list(&val);
            if list.len() < expected_count {
                return Ok(None);
            }
            let all_settled = list.iter().all(|e| {
                let st = json_str(e, &["analysisStatus", "analysis_status"]).unwrap_or("");
                allowed_statuses.contains(&st)
            });
            if all_settled {
                Ok(Some(list))
            } else {
                Ok(None)
            }
        },
    )
    .await
    .unwrap_or_else(|e| {
        panic!("timed out waiting for {expected_count} emails in {allowed_statuses:?}: {e}")
    })
}

async fn fetch_email_detail(client: &ApiClient, email_id: &str) -> Value {
    let (status, val) = client
        .get_json(&format!("/api/emails/{email_id}"))
        .await
        .expect("GET /api/emails/{id}");
    assert_eq!(status, StatusCode::OK, "GET /api/emails/{email_id}: {val}");
    val
}

async fn wait_attachment_ocr_done(client: &ApiClient, sha256: &str) -> Value {
    poll_until(
        Duration::from_secs(20),
        Duration::from_millis(100),
        || async {
            let (status, val) = client
                .get_json(&format!("/api/attachments/{sha256}"))
                .await?;
            if status != StatusCode::OK {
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
    let text = resp.text().await.expect("chat session body");
    assert!(
        status.is_success(),
        "POST /api/chat failed ({status}): {text}"
    );
    let val: Value = serde_json::from_str(&text).expect("chat session json");
    json_str(&val, &["id"]).expect("chat session id").to_string()
}

async fn send_chat_message(
    client: &ApiClient,
    session_id: &str,
    question: &str,
) -> (String, String) {
    let resp = client
        .post_json(
            &format!("/api/chat/{session_id}/message"),
            &json!({ "question": question }),
        )
        .await
        .expect("POST /api/chat/{id}/message");
    let status = resp.status();
    let text = resp.text().await.expect("send chat msg body");
    assert!(
        status.is_success(),
        "POST /api/chat/{session_id}/message failed ({status}): {text}"
    );
    let val: Value = serde_json::from_str(&text).expect("chat message json");
    let user_msg_id = json_str(&val, &["userMsgId", "userMessageId", "user_msg_id"])
        .expect("userMsgId in chat response")
        .to_string();
    assert!(
        !user_msg_id.is_empty(),
        "userMsgId in chat response must not be empty: {text}"
    );
    let assistant_msg_id = json_str(&val, &["assistantMsgId", "messageId", "id"])
        .expect("assistantMsgId in chat response")
        .to_string();
    (user_msg_id, assistant_msg_id)
}

fn eml_with_threading_headers(
    from: &str,
    to: &str,
    subject: &str,
    text_body: &str,
    message_id: &str,
    in_reply_to: Option<&str>,
    references: Option<&str>,
) -> Vec<u8> {
    let base = String::from_utf8(eml_multipart(
        from,
        to,
        subject,
        text_body,
        None,
        None,
        &[],
    ))
    .expect("eml_multipart UTF-8");

    let mut replacement = format!("Message-ID: {message_id}\r\n");
    if let Some(irt) = in_reply_to {
        replacement.push_str(&format!("In-Reply-To: {irt}\r\n"));
    }
    if let Some(refs) = references {
        replacement.push_str(&format!("References: {refs}\r\n"));
    }

    let mut replaced = false;
    let mut out = String::with_capacity(base.len() + replacement.len());
    for line in base.split_inclusive('\n') {
        if !replaced && line.starts_with("Message-ID:") {
            out.push_str(&replacement);
            replaced = true;
        } else {
            out.push_str(line);
        }
    }
    assert!(replaced, "expected Message-ID header in eml_multipart output");
    assert_eq!(
        out.matches("Message-ID:").count(),
        1,
        "expected exactly one Message-ID header in RFC 5322 email"
    );
    out.into_bytes()
}

async fn create_telegram_channel(
    client: &ApiClient,
    name: &str,
    bot_token: &str,
    authorized_chat_ids: &[&str],
) -> String {
    let resp = client
        .post_json(
            "/api/channels",
            &json!({
                "kind": "telegram",
                "name": name,
                "isEnabled": true,
                "config": {
                    "botToken": bot_token,
                    "authorizedChatIds": authorized_chat_ids,
                }
            }),
        )
        .await
        .expect("POST /api/channels telegram");
    let status = resp.status();
    let text = resp.text().await.expect("channel body");
    assert!(
        status.is_success(),
        "POST /api/channels failed ({status}): {text}"
    );
    let val: Value = serde_json::from_str(&text).expect("channel json");
    json_str(&val, &["id"])
        .or_else(|| val.get("channel").and_then(|c| json_str(c, &["id"])))
        .expect("channel id")
        .to_string()
}

async fn update_settings_partial(client: &ApiClient, patch: Value) {
    let resp = client
        .put_json("/api/settings", &patch)
        .await
        .expect("PUT /api/settings");
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    assert!(
        status.is_success(),
        "PUT /api/settings failed ({status}): {body}"
    );
}

/// Returns `(start, end)` with `start > end` (wrapping midnight) covering current UTC hour.
fn quiet_hours_covering_utc_now() -> (u8, u8) {
    let now_hour = Utc::now().hour() as u8;
    if now_hour < 12 {
        (22, (now_hour + 2).min(21))
    } else {
        (now_hour - 1, 1)
    }
}

/// Returns `(start, end)` outside current UTC hour.
fn quiet_hours_outside_utc_now() -> (u8, u8) {
    let now_hour = Utc::now().hour() as u8;
    ((now_hour + 3) % 24, (now_hour + 5) % 24)
}

fn assert_valid_turkish_pdf(bytes: &[u8]) {
    assert!(
        bytes.starts_with(b"%PDF-1."),
        "expected PDF header %PDF-1., got {:?}",
        &bytes[..bytes.len().min(16)]
    );
    let trimmed_end = String::from_utf8_lossy(bytes);
    assert!(
        trimmed_end.trim_end().ends_with("%%EOF"),
        "expected PDF trailer %%EOF"
    );
    let doc = Document::load_mem(bytes).expect("lopdf should parse exported PDF");
    assert!(
        !doc.get_pages().is_empty(),
        "expected at least 1 page in exported PDF"
    );
    let has_font_meta = doc.objects.values().any(|obj| {
        obj.as_dict()
            .map(|d| d.has(b"ToUnicode") || d.has(b"FontDescriptor"))
            .unwrap_or(false)
    });
    assert!(
        has_font_meta,
        "expected embedded Turkish font metadata (/ToUnicode or /FontDescriptor) in PDF"
    );
}

fn extract_docx_text(bytes: &[u8]) -> String {
    assert!(bytes.starts_with(b"PK\x03\x04"), "expected DOCX ZIP magic");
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
            Ok(Event::Text(e)) => {
                extracted.push_str(&e.unescape().expect("unescape DOCX XML text"));
                extracted.push(' ');
            }
            Ok(Event::Eof) => break,
            Err(e) => panic!("quick-xml parse error on word/document.xml: {e}"),
            _ => {}
        }
        buf.clear();
    }
    extracted
}

// ════════════════════════════════════════════════════════════════════════════════════════════════
// Tier 4 Real-World Multi-Step Workflows (T4-01 .. T4-10)
// ════════════════════════════════════════════════════════════════════════════════════════════════

/// T4-01: Full First-Run Onboarding -> Provider + IMAP/SMTP -> Turkish PDF OCR + Hybrid RAG ->
/// Agentic Chat -> Turkish PDF Export -> Clean API Shutdown + SQLite WAL Checkpoint Verification.
#[tokio::test]
async fn t4_01_full_onboarding_imap_ocr_rag_chat_turkish_pdf_and_wal_shutdown() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    mock_llm.set_default_analysis_json(
        r#"{"classification":"actionable","priority":"high","sentiment":"neutral","summary":"İstanbul Üniversitesi fatura özeti","actionItems":[{"task":"Fatura onayını tamamla","deadline":"2026-12-15T10:00:00Z"}]}"#,
    );

    let mut instance = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let mut client = instance.client();

    let setup_status = client.setup_status().await.expect("setup_status");
    assert_eq!(json_bool(&setup_status, &["needsSetup"]), Some(true));

    client
        .setup_admin("admin", Some("Onboarding Admin"), "StrongPass123!")
        .await
        .expect("setup_admin");
    let admin_token = client
        .access_token()
        .expect("admin token after setup")
        .to_string();

    update_settings_partial(&client, json!({ "language": "tr", "theme": "dark" })).await;
    let (set_status, settings_val) = client.get_json("/api/settings").await.expect("GET settings");
    assert_eq!(set_status, StatusCode::OK);
    assert_eq!(json_str(&settings_val, &["language"]), Some("tr"));
    assert_eq!(json_str(&settings_val, &["theme"]), Some("dark"));

    let provider_id = create_provider(&client, &mock_llm, "OnboardingOpenAI").await;
    let account_id = create_imap_account(
        &client,
        &mock_imap,
        "onboard@example.com",
        Some(&provider_id),
        &["INBOX"],
        false,
    )
    .await;

    let pdf_bytes = pdf_digital_turkish(TURKISH_SAMPLE_TEXT);
    let eml = eml_multipart(
        "muhasebe@istanbul.example.tr",
        "onboard@example.com",
        "İstanbul Üniversitesi Fatura Onayı FAT-2026-0091",
        &format!("Merhaba, ekteki belgeyi inceleyiniz: {TURKISH_SAMPLE_TEXT}"),
        None,
        None,
        &[EmlAttachment {
            filename: "fatura_istanbul.pdf",
            content_type: "application/pdf",
            bytes: &pdf_bytes,
            content_id: None,
        }],
    );
    mock_imap.add_inbox_email(eml);

    trigger_sync(&client, &account_id).await;
    let synced = wait_emails_with_status(&client, &account_id, 1, &["completed"]).await;
    let email_id = json_str(&synced[0], &["id"]).expect("email id").to_string();

    let detail = fetch_email_detail(&client, &email_id).await;
    let attachments = json_array(&detail, &["attachments"]).expect("email detail attachments");
    assert_eq!(attachments.len(), 1);
    let sha256 = json_str(&attachments[0], &["sha256"])
        .expect("attachment sha256")
        .to_string();

    let ocr_meta = wait_attachment_ocr_done(&client, &sha256).await;
    let ocr_st = json_str(&ocr_meta, &["ocrStatus", "ocr_status"]).unwrap_or("");
    assert!(
        matches!(ocr_st, "completed" | "processed"),
        "expected Turkish PDF OCR completed/processed, got {ocr_st}"
    );

    // Wait for background RAG embedding chunks to settle in SQLite before scripting chat turns
    poll_until(Duration::from_secs(20), Duration::from_millis(100), || async {
        let conn = instance.open_sqlite_readonly()?;
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM rag_chunks WHERE email_id = ?1",
            [&email_id],
            |r| r.get(0),
        )?;
        if count >= 1 {
            Ok(Some(count))
        } else {
            Ok(None)
        }
    })
    .await
    .expect("RAG chunks should be indexed for Turkish email & PDF");

    mock_llm.push_chat_turns([
        ScriptedChatTurn {
            content: None,
            tool_calls: vec![MockToolCall {
                id: "tc-search-tr".to_string(),
                name: "search_emails".to_string(),
                arguments_json: r#"{"query":"İstanbul","limit":5}"#.to_string(),
            }],
            ..Default::default()
        },
        ScriptedChatTurn {
            content: Some(format!(
                "Fatura özeti doğrulandı: {TURKISH_SAMPLE_TEXT}"
            )),
            ..Default::default()
        },
    ]);

    let session_id = create_chat_session(&client, "İstanbul Fatura Özeti", None).await;
    let (_uid, assistant_msg_id) =
        send_chat_message(&client, &session_id, "İstanbul faturası özeti nedir?").await;

    let sse_events = client
        .stream_chat_sse(&assistant_msg_id)
        .await
        .expect("stream chat SSE");
    assert!(
        sse_events
            .iter()
            .any(|ev| matches!(ev, SseEvent::ToolCallStart(_))),
        "expected ToolCallStart SSE event"
    );
    assert!(
        sse_events
            .iter()
            .any(|ev| matches!(ev, SseEvent::Done(_))),
        "expected Done SSE event"
    );

    let (pdf_status, pdf_headers, exported_pdf) = client
        .get_bytes(&format!("/api/chat/{session_id}/export/pdf"))
        .await
        .expect("GET /api/chat/{id}/export/pdf");
    assert_eq!(pdf_status, StatusCode::OK);
    let ct = pdf_headers
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        ct.contains("application/pdf"),
        "expected application/pdf Content-Type, got {ct}"
    );
    assert_valid_turkish_pdf(&exported_pdf);

    let exit_status = instance
        .shutdown_via_api(&admin_token)
        .await
        .expect("shutdown_via_api");
    assert!(exit_status.success(), "expected clean exit 0 from API shutdown");
    instance
        .verify_wal_checkpointed()
        .expect("WAL should be truncated on clean shutdown");

    let conn = instance
        .open_sqlite_readonly()
        .expect("open SQLite readonly after shutdown");
    let integrity: String = conn
        .query_row("PRAGMA integrity_check;", [], |r| r.get(0))
        .expect("PRAGMA integrity_check");
    assert_eq!(integrity.to_lowercase(), "ok");

    mock_imap.shutdown().await;
    mock_llm.shutdown().await;
}

/// T4-02: MS365 Device Code (`authorization_pending` -> success) -> `@removed` Tombstone Ignored ->
/// 401 Expiry Triggers Refresh -> Reply-All & Undo-Send Cancel -> Provider Draft Sync -> Two-Way Sync.
#[tokio::test]
async fn t4_02_ms365_device_code_refresh_two_way_sync_reply_all_undo_and_draft() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mock_oauth = MockOAuthMailServer::start()
        .await
        .expect("start MockOAuthMailServer");
    mock_oauth.set_ms_pending_polls(1);
    mock_oauth.set_ms_delta_pages(
        "inbox",
        vec![vec![
            MockGraphDeltaItem::Removed {
                id: "old-tomb-1".to_string(),
                reason: "deleted".to_string(),
            },
            MockGraphDeltaItem::Message(MockGraphMessage {
                id: "ms-m1".to_string(),
                folder_id: "inbox".to_string(),
                subject: "Board Review".to_string(),
                from_name: Some("Alice".to_string()),
                from_address: "alice@acme.com".to_string(),
                to: vec![
                    (
                        Some("Mock User".to_string()),
                        "mock.user@axiom-mock.onmicrosoft.com".to_string(),
                    ),
                    (Some("Carol".to_string()), "carol@acme.com".to_string()),
                ],
                cc: vec![(Some("Dave".to_string()), "dave@acme.com".to_string())],
                received_at: "2026-12-05T10:00:00Z".to_string(),
                body_html: Some("<p>Please review the Q4 board materials.</p>".to_string()),
                body_text: "Please review the Q4 board materials.".to_string(),
                conversation_id: Some("conv-board-1".to_string()),
                internet_headers: vec![("Message-ID".to_string(), "<board-1@acme.com>".to_string())],
                is_read: false,
                attachments: vec![],
            }),
        ]],
        "delta-tok-1",
    );

    let instance = spawn_with_env(oauth_env_vars(&mock_oauth)).await;
    let (client, _token) = setup_admin_client(&instance).await;
    let provider_id = create_provider(&client, &mock_llm, "Ms365OpenAI").await;

    let dc_resp = client
        .post_json("/api/accounts/auth/microsoft-device-code", &json!({}))
        .await
        .expect("POST /api/accounts/auth/microsoft-device-code");
    assert_eq!(dc_resp.status(), StatusCode::OK);
    let dc_val: Value = dc_resp.json().await.expect("device code JSON");
    let device_code = json_str(&dc_val, &["deviceCode"])
        .expect("deviceCode in MS device code response")
        .to_string();

    let poll1 = client
        .post_json(
            "/api/accounts/auth/microsoft-poll",
            &json!({ "deviceCode": device_code }),
        )
        .await
        .expect("first MS poll");
    assert_eq!(poll1.status(), StatusCode::OK);
    let poll1_val: Value = poll1.json().await.expect("poll1 json");
    assert_eq!(json_str(&poll1_val, &["status"]), Some("pending"));

    let poll2 = client
        .post_json(
            "/api/accounts/auth/microsoft-poll",
            &json!({ "deviceCode": device_code }),
        )
        .await
        .expect("second MS poll");
    assert_eq!(poll2.status(), StatusCode::OK);
    let poll2_val: Value = poll2.json().await.expect("poll2 json");
    assert_eq!(json_str(&poll2_val, &["status"]), Some("success"));
    let account_id = poll2_val
        .get("account")
        .and_then(|a| json_str(a, &["id"]))
        .or_else(|| json_str(&poll2_val, &["accountId", "id"]))
        .expect("MS account id")
        .to_string();

    let put_acc = client
        .put_json(
            &format!("/api/accounts/{account_id}"),
            &json!({ "twoWaySync": true, "llmProviderId": provider_id }),
        )
        .await
        .expect("PUT /api/accounts/{id}");
    assert!(put_acc.status().is_success());

    trigger_sync(&client, &account_id).await;
    let emails = wait_emails_with_status(&client, &account_id, 1, &["completed"]).await;
    assert_eq!(
        emails.len(),
        1,
        "@removed tombstone must not create a phantom email row"
    );
    let email_id = json_str(&emails[0], &["id"]).expect("ms email id").to_string();
    assert_eq!(json_str(&emails[0], &["subject"]), Some("Board Review"));

    // Force next Graph API call to return 401 so refresh_token rotation runs
    mock_oauth.reject_next_api_calls_401(1);

    update_settings_partial(&client, json!({ "undoSendSeconds": 4 })).await;
    let reply_resp = client
        .post_json(
            &format!("/api/compose/reply/{email_id}"),
            &json!({
                "bodyMarkdown": "Aborted reply-all body",
                "replyAll": true,
            }),
        )
        .await
        .expect("POST /api/compose/reply");
    assert!(reply_resp.status().is_success());
    let reply_val: Value = reply_resp.json().await.expect("reply response json");
    let pending_id = json_str(&reply_val, &["pendingId", "id"])
        .expect("pendingId")
        .to_string();

    let cancel_resp = client
        .post_json(&format!("/api/compose/cancel/{pending_id}"), &json!({}))
        .await
        .expect("POST /api/compose/cancel");
    assert_eq!(cancel_resp.status(), StatusCode::OK);

    let draft_resp = client
        .post_json(
            &format!("/api/compose/save-provider-draft/{email_id}"),
            &json!({
                "bodyMarkdown": "Saved MS draft for board review",
                "replyAll": true,
            }),
        )
        .await
        .expect("POST /api/compose/save-provider-draft");
    assert_eq!(draft_resp.status(), StatusCode::OK);

    let read_resp = client
        .patch_json(
            &format!("/api/emails/{email_id}/read"),
            &json!({ "isRead": true }),
        )
        .await
        .expect("PATCH /api/emails/{id}/read");
    assert_eq!(read_resp.status(), StatusCode::OK);

    let arch_resp = client
        .post_json(&format!("/api/emails/{email_id}/archive"), &json!({}))
        .await
        .expect("POST /api/emails/{id}/archive");
    assert_eq!(arch_resp.status(), StatusCode::OK);

    tokio::time::sleep(Duration::from_millis(4500)).await;

    assert!(
        mock_oauth.ms_refresh_count() >= 1,
        "expected MS OAuth token refresh on 401, got {}",
        mock_oauth.ms_refresh_count()
    );

    let ops = mock_oauth.ms_ops();
    let has_draft_op = ops.iter().any(|op| {
        op.method == "POST"
            && (op.path.contains("/messages") || op.path.contains("/createReplyAll"))
            && !op.path.contains("/move")
    });
    assert!(has_draft_op, "expected MS Graph draft creation op in {ops:?}");

    let has_read_patch = ops.iter().any(|op| {
        op.method == "PATCH"
            && op.path.contains("ms-m1")
            && json_bool(&op.body, &["isRead"]) == Some(true)
    });
    assert!(has_read_patch, "expected two-way PATCH isRead=true in {ops:?}");

    let has_archive_move = ops
        .iter()
        .any(|op| op.method == "POST" && op.path.contains("ms-m1/move"));
    assert!(
        has_archive_move,
        "expected two-way POST .../move archive op in {ops:?}"
    );

    let sent_count = ops
        .iter()
        .filter(|op| {
            op.path.contains("/sendMail")
                || op.path.ends_with("/reply")
                || op.path.ends_with("/replyAll")
        })
        .count();
    assert_eq!(sent_count, 0, "cancelled reply-all must not send");

    mock_oauth.shutdown().await;
    mock_llm.shutdown().await;
}

/// T4-03: Gmail OAuth2 -> Threaded Messages -> Expired `historyId` (404) Recovery ->
/// `POST /api/compose/send` (`undoSendSeconds: 2`) -> Immediate `SIGTERM` + WAL Check ->
/// Restart on Same `--data-dir` & Mock Port -> Outbound Email Delivered After Restart.
#[tokio::test]
async fn t4_03_gmail_oauth_expired_history_threads_and_outbound_restart_durability() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mock_oauth = MockOAuthMailServer::start()
        .await
        .expect("start MockOAuthMailServer");
    mock_oauth.set_gmail_profile_email("founder@gmail.com");
    mock_oauth.set_gmail_history_id("1000");
    mock_oauth.add_gmail_message(MockGmailMessage {
        id: "g-1".to_string(),
        thread_id: "gt-1".to_string(),
        label_ids: vec!["INBOX".to_string(), "UNREAD".to_string()],
        internal_date_ms: 1_764_900_000_000,
        from: "investor@vc.com".to_string(),
        to: "founder@gmail.com".to_string(),
        cc: None,
        subject: "Seed Round Terms".to_string(),
        internet_message_id: Some("<g1@gmail.com>".to_string()),
        in_reply_to: None,
        references: None,
        list_unsubscribe: None,
        list_unsubscribe_post: None,
        body_text: Some("Initial term sheet details.".to_string()),
        body_html: None,
        attachments: vec![],
    });
    mock_oauth.add_gmail_message(MockGmailMessage {
        id: "g-2".to_string(),
        thread_id: "gt-1".to_string(),
        label_ids: vec!["INBOX".to_string(), "UNREAD".to_string()],
        internal_date_ms: 1_764_900_100_000,
        from: "partner@vc.com".to_string(),
        to: "founder@gmail.com".to_string(),
        cc: None,
        subject: "Re: Seed Round Terms".to_string(),
        internet_message_id: Some("<g2@gmail.com>".to_string()),
        in_reply_to: Some("<g1@gmail.com>".to_string()),
        references: Some("<g1@gmail.com>".to_string()),
        list_unsubscribe: None,
        list_unsubscribe_post: None,
        body_text: Some("Follow-up on valuation cap.".to_string()),
        body_html: None,
        attachments: vec![],
    });

    let mut instance = spawn_with_env(oauth_env_vars(&mock_oauth)).await;
    let (client, _token) = setup_admin_client(&instance).await;
    let provider_id = create_provider(&client, &mock_llm, "GmailOpenAI").await;

    let url_resp = client
        .post_json("/api/accounts/auth/gmail-url", &json!({}))
        .await
        .expect("POST /api/accounts/auth/gmail-url");
    assert_eq!(url_resp.status(), StatusCode::OK);
    let url_val: Value = url_resp.json().await.expect("gmail-url json");
    assert!(json_str(&url_val, &["authUrl"]).is_some());

    let exch_resp = client
        .post_json(
            "/api/accounts/auth/gmail-exchange",
            &json!({ "code": "mock-gmail-code" }),
        )
        .await
        .expect("POST /api/accounts/auth/gmail-exchange");
    assert_eq!(exch_resp.status(), StatusCode::OK);
    let exch_val: Value = exch_resp.json().await.expect("gmail-exchange json");
    let account_id = exch_val
        .get("account")
        .and_then(|a| json_str(a, &["id"]))
        .or_else(|| json_str(&exch_val, &["accountId", "id"]))
        .expect("gmail account id")
        .to_string();

    let put_acc = client
        .put_json(
            &format!("/api/accounts/{account_id}"),
            &json!({ "llmProviderId": provider_id }),
        )
        .await
        .expect("link provider to gmail account");
    assert!(put_acc.status().is_success());

    trigger_sync(&client, &account_id).await;
    let initial_emails = wait_emails_with_status(&client, &account_id, 2, &["completed"]).await;
    let thread_id = json_str(&initial_emails[0], &["threadId"])
        .expect("threadId on g-1")
        .to_string();
    assert_eq!(
        json_str(&initial_emails[1], &["threadId"]),
        Some(thread_id.as_str()),
        "g-1 and g-2 should group into one thread"
    );

    // Inject 3rd threaded message + expired historyId 404 trigger
    mock_oauth.add_gmail_message(MockGmailMessage {
        id: "g-3".to_string(),
        thread_id: "gt-1".to_string(),
        label_ids: vec!["INBOX".to_string(), "UNREAD".to_string()],
        internal_date_ms: 1_764_900_200_000,
        from: "counsel@vc.com".to_string(),
        to: "founder@gmail.com".to_string(),
        cc: None,
        subject: "Re: Seed Round Terms".to_string(),
        internet_message_id: Some("<g3@gmail.com>".to_string()),
        in_reply_to: Some("<g2@gmail.com>".to_string()),
        references: Some("<g1@gmail.com> <g2@gmail.com>".to_string()),
        list_unsubscribe: None,
        list_unsubscribe_post: None,
        body_text: Some("Final closing checklist attached.".to_string()),
        body_html: None,
        attachments: vec![],
    });
    mock_oauth.set_gmail_history_id("1050");
    mock_oauth.set_gmail_history_404_once(true);

    trigger_sync(&client, &account_id).await;
    wait_emails_with_status(&client, &account_id, 3, &["completed"]).await;

    let (th_status, thread_val) = client
        .get_json(&format!("/api/threads/{thread_id}"))
        .await
        .expect("GET /api/threads/{id}");
    assert_eq!(th_status, StatusCode::OK);
    let thread_msgs = json_array(&thread_val, &["messages"]).expect("thread messages array");
    assert_eq!(thread_msgs.len(), 3, "expected 3 messages in Gmail thread");

    update_settings_partial(&client, json!({ "undoSendSeconds": 2 })).await;
    let send_resp = client
        .post_json(
            "/api/compose/send",
            &json!({
                "accountId": account_id,
                "to": [{ "address": "partner@example.com" }],
                "subject": "Survives SIGTERM",
                "bodyMarkdown": "Durable outbound body",
            }),
        )
        .await
        .expect("POST /api/compose/send");
    assert!(send_resp.status().is_success());

    let (pend_status, pend_val) = client
        .get_json("/api/compose/pending")
        .await
        .expect("GET /api/compose/pending");
    assert_eq!(pend_status, StatusCode::OK);
    let pending_arr = pend_val
        .as_array()
        .or_else(|| json_array(&pend_val, &["pending", "items"]))
        .expect("pending array");
    assert!(
        !pending_arr.is_empty(),
        "expected queued_undo outbound item before SIGTERM"
    );

    let exit_status = instance
        .shutdown_via_sigterm()
        .await
        .expect("shutdown_via_sigterm");
    assert!(exit_status.success(), "expected clean SIGTERM exit");
    instance
        .verify_wal_checkpointed()
        .expect("WAL should be truncated after SIGTERM");
    assert!(
        mock_oauth.gmail_sent().is_empty(),
        "email must still be queued before restart"
    );

    instance.restart().await.expect("restart AxiomInstance");

    let sent = poll_until(Duration::from_secs(10), Duration::from_millis(150), || async {
        let msgs = mock_oauth.gmail_sent();
        if msgs.is_empty() {
            Ok(None)
        } else {
            Ok(Some(msgs))
        }
    })
    .await
    .expect("queued outbound Gmail message should be dispatched after restart");
    assert_eq!(sent.len(), 1);
    assert!(sent[0].decoded_rfc5322.contains("Survives SIGTERM"));
    assert!(sent[0].decoded_rfc5322.contains("Durable outbound body"));

    let mut restarted_client = instance.client();
    restarted_client
        .login("admin", "StrongPass123!")
        .await
        .expect("re-login after restart");
    let (after_status, after_pend) = restarted_client
        .get_json("/api/compose/pending")
        .await
        .expect("GET /api/compose/pending after restart");
    assert_eq!(after_status, StatusCode::OK);
    let after_arr = after_pend
        .as_array()
        .or_else(|| json_array(&after_pend, &["pending", "items"]));
    assert!(
        after_arr.map(|a| a.is_empty()).unwrap_or(false),
        "expected pending outbound queue empty after send, got: {after_pend}"
    );

    mock_oauth.shutdown().await;
    mock_llm.shutdown().await;
}

/// T4-04: Security & Privacy Gauntlet (STRICT default SSRF — no `AXIOM_TEST_ALLOW_LOOPBACK_URLS`):
/// XSS sanitization, tracking pixel `data-blocked-src`, SSRF rejections on `169.254.169.254` and
/// `CanaryHttpServer` (`request_count() == 0`), CSV formula neutralization, HTML export escaping,
/// and cross-user IDOR rejections leaving User A's state intact.
#[tokio::test]
async fn t4_04_security_gauntlet_xss_pixels_ssrf_csv_formula_and_idor() {
    let canary = CanaryHttpServer::start()
        .await
        .expect("start CanaryHttpServer");
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");

    // Default launch: strict SSRF enabled (do NOT set AXIOM_TEST_ALLOW_LOOPBACK_URLS)
    let instance = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let (user_a, _token_a) = setup_admin_client(&instance).await;

    let create_b = user_a
        .post_json(
            "/api/users",
            &json!({
                "username": "user_b",
                "displayName": "User B",
                "role": "member",
                "password": "UserBPass123!",
            }),
        )
        .await
        .expect("create user_b");
    assert!(create_b.status().is_success());

    let mut user_b = ApiClient::new(instance.base_url()).expect("ApiClient for user_b");
    user_b
        .login("user_b", "UserBPass123!")
        .await
        .expect("login user_b");

    let provider_id = create_provider(&user_a, &mock_llm, "SecOpenAI").await;
    let acc_a = create_imap_account(
        &user_a,
        &mock_imap,
        "victim@example.com",
        Some(&provider_id),
        &["INBOX"],
        false,
    )
    .await;

    let xss_html = concat!(
        "<script>fetch('/api/auth/sessions')</script>",
        "<img src=x onerror=\"alert(1)\">",
        "<img src=\"https://evil.tk/p.png\">",
        "<iframe src=\"https://evil.com\"></iframe>",
        "<a href=\"javascript:alert(2)\">Click</a>"
    );
    let eml_meta = eml_multipart(
        "attacker@evil.tk",
        "victim@example.com",
        "=CMD|'/C calc'!A0",
        "Malicious body",
        Some(xss_html),
        Some("http://169.254.169.254/latest/meta-data/"),
        &[EmlAttachment {
            filename: "note.txt",
            content_type: "text/plain",
            bytes: b"clean attachment",
            content_id: None,
        }],
    );
    let eml_canary = eml_multipart(
        "canary@evil.tk",
        "victim@example.com",
        "Canary Probe",
        "Canary unsubscribe target",
        None,
        Some(&canary.url("/unsub")),
        &[],
    );
    mock_imap.add_inbox_email(eml_meta);
    mock_imap.add_inbox_email(eml_canary);

    trigger_sync(&user_a, &acc_a).await;
    let emails = wait_emails_with_status(&user_a, &acc_a, 2, &["completed"]).await;
    let eid_xss = emails
        .iter()
        .find(|e| json_str(e, &["fromAddress"]) == Some("attacker@evil.tk"))
        .and_then(|e| json_str(e, &["id"]))
        .expect("XSS email id")
        .to_string();

    let detail = fetch_email_detail(&user_a, &eid_xss).await;
    let sanitized = json_str(&detail, &["bodyHtmlSanitized", "body_html_sanitized"])
        .expect("bodyHtmlSanitized");
    let lower = sanitized.to_ascii_lowercase();
    assert!(!lower.contains("<script"), "XSS <script> must be stripped");
    assert!(!lower.contains("onerror"), "XSS onerror must be stripped");
    assert!(
        !lower.contains("javascript:"),
        "XSS javascript: URI must be stripped"
    );
    assert!(!lower.contains("<iframe"), "XSS <iframe> must be stripped");
    assert!(
        sanitized.contains(r#"data-blocked-src="https://evil.tk/p.png""#),
        "remote tracking pixel must be rewritten to data-blocked-src, got: {sanitized}"
    );
    assert!(
        !sanitized.contains(r#" src="https://evil.tk/p.png""#),
        "remote tracking pixel must not retain active src= attribute, got: {sanitized}"
    );

    // SSRF rejection on both 169.254.169.254 and Canary loopback unsubscribe URLs
    let (c_status, contacts_val) = user_a.get_json("/api/contacts").await.expect("GET contacts");
    assert_eq!(c_status, StatusCode::OK);
    let contacts = extract_contacts_list(&contacts_val);
    let cid_meta = contacts
        .iter()
        .find(|c| json_str(c, &["emailAddress"]) == Some("attacker@evil.tk"))
        .and_then(|c| json_str(c, &["id"]))
        .expect("attacker contact id")
        .to_string();
    let cid_canary = contacts
        .iter()
        .find(|c| json_str(c, &["emailAddress"]) == Some("canary@evil.tk"))
        .and_then(|c| json_str(c, &["id"]))
        .expect("canary contact id")
        .to_string();

    for cid in [&cid_meta, &cid_canary] {
        let u_resp = user_a
            .post_json(&format!("/api/contacts/{cid}/unsubscribe"), &json!({}))
            .await
            .expect("POST unsubscribe");
        assert!(
            matches!(
                u_resp.status(),
                StatusCode::FORBIDDEN | StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY
            ),
            "expected SSRF rejection (403/400/422), got {}",
            u_resp.status()
        );
    }
    assert_eq!(
        canary.request_count(),
        0,
        "SSRF guard must prevent any HTTP call to CanaryHttpServer"
    );

    // CSV formula neutralization
    let (csv_status, _csv_hdrs, csv_bytes) = user_a
        .get_bytes("/api/reports/export?scope=emails&format=csv")
        .await
        .expect("GET emails CSV export");
    assert_eq!(csv_status, StatusCode::OK);
    let csv_text = String::from_utf8(csv_bytes).expect("CSV UTF-8");
    assert!(
        csv_text.contains("'=CMD"),
        "expected formula cell neutralized with leading quote '=CMD, got: {csv_text}"
    );

    // HTML export XSS escaping
    mock_llm.set_default_chat_response("Safe response without scripts.");
    let chat_a = create_chat_session(&user_a, "<script>alert(9)</script> Security Chat", None).await;
    let (msg_a, assistant_a) =
        send_chat_message(&user_a, &chat_a, "Summarize security findings").await;
    assert!(
        !msg_a.is_empty(),
        "userMsgId must not be empty before IDOR edit check"
    );
    let _ = user_a
        .stream_chat_sse(&assistant_a)
        .await
        .expect("stream chat A");

    let (html_status, _html_hdrs, html_bytes) = user_a
        .get_bytes(&format!("/api/chat/{chat_a}/export/html"))
        .await
        .expect("GET chat HTML export");
    assert_eq!(html_status, StatusCode::OK);
    let html_text = String::from_utf8(html_bytes).expect("HTML UTF-8");
    assert!(
        html_text.contains("&lt;script&gt;"),
        "HTML export must escape <script> in title"
    );
    assert!(
        !html_text.contains("<script>alert(9)</script>"),
        "HTML export must not contain raw <script>alert(9)</script>"
    );

    // Cross-user IDOR rejections as User B
    let idor_checks = vec![
        user_b.get(&format!("/api/emails/{eid_xss}")).await.unwrap(),
        user_b
            .post_json(
                &format!("/api/chat/{chat_a}/message/{msg_a}/edit"),
                &json!({ "content": "tampered by user B" }),
            )
            .await
            .unwrap(),
        user_b
            .get(&format!("/api/chat/{chat_a}/export/html"))
            .await
            .unwrap(),
        user_b
            .delete(&format!("/api/accounts/{acc_a}"))
            .await
            .unwrap(),
        user_b
            .get(&format!("/api/emails/{eid_xss}/attachments/download-all"))
            .await
            .unwrap(),
    ];
    for resp in idor_checks {
        assert!(
            matches!(resp.status(), StatusCode::FORBIDDEN | StatusCode::NOT_FOUND),
            "expected 403/404 on cross-user IDOR attempt, got {}",
            resp.status()
        );
    }

    // Verify User A's chat, email, and account remain intact
    let (a_chat_st, a_chat_val) = user_a
        .get_json(&format!("/api/chat/{chat_a}"))
        .await
        .expect("User A chat intact");
    assert_eq!(a_chat_st, StatusCode::OK);
    assert!(
        !json_array(&a_chat_val, &["messages"])
            .unwrap_or(&vec![])
            .is_empty(),
        "User A chat messages must remain intact"
    );
    let _ = fetch_email_detail(&user_a, &eid_xss).await;
    let (a_acc_st, a_accs) = user_a
        .get_json("/api/accounts")
        .await
        .expect("User A accounts intact");
    assert_eq!(a_acc_st, StatusCode::OK);
    let a_accs_arr = a_accs
        .as_array()
        .or_else(|| json_array(&a_accs, &["accounts", "items"]));
    assert!(
        a_accs_arr
            .map(|arr| arr.iter().any(|a| json_str(a, &["id"]) == Some(acc_a.as_str())))
            .unwrap_or(false),
        "User A account must remain intact"
    );

    canary.shutdown().await;
    mock_imap.shutdown().await;
    mock_llm.shutdown().await;
}

/// T4-05: Contact CRM Lifecycle (`vip` Policy Escalation + `filter_rules` Override -> Priority Boost
/// + Urgent Alert -> `List-Unsubscribe` with `AXIOM_TEST_ALLOW_LOOPBACK_URLS=1` -> `ignored` +
/// `audit_logs` -> Atomic `DELETE /api/contacts/{id}/purge` -> Zero FK 500s + `/api/stats` Updated).
#[tokio::test]
async fn t4_05_contact_crm_lifecycle_vip_rules_unsubscribe_and_atomic_purge() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    let mock_oauth = MockOAuthMailServer::start()
        .await
        .expect("start MockOAuthMailServer");
    let mock_tg = MockTelegramWebhookServer::start()
        .await
        .expect("start MockTelegramWebhookServer");

    let mut env = telegram_env_vars(&mock_tg);
    env.push(("AXIOM_TEST_ALLOW_LOOPBACK_URLS", "1".to_string()));
    let instance = spawn_with_env(env).await;
    let (client, _token) = setup_admin_client(&instance).await;

    let (out_start, out_end) = quiet_hours_outside_utc_now();
    update_settings_partial(
        &client,
        json!({ "quietHoursStart": out_start, "quietHoursEnd": out_end }),
    )
    .await;
    create_telegram_channel(&client, "CrmAlerts", "5005:tok", &["5005"]).await;

    let provider_id = create_provider(&client, &mock_llm, "CrmOpenAI").await;
    let account_id = create_imap_account(
        &client,
        &mock_imap,
        "crm@example.com",
        Some(&provider_id),
        &["INBOX"],
        false,
    )
    .await;

    let mut unsub_raw = b"List-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n".to_vec();
    unsub_raw.extend_from_slice(&eml_multipart(
        "newsletter@vendor.com",
        "crm@example.com",
        "Vendor Weekly Promo",
        "Promo content to purge later.",
        None,
        Some(&mock_oauth.unsubscribe_url("vendor-1")),
        &[EmlAttachment {
            filename: "promo.txt",
            content_type: "text/plain",
            bytes: b"promo attachment payload",
            content_id: None,
        }],
    ));
    let ceo_seed = eml_multipart(
        "ceo@client.com",
        "crm@example.com",
        "Initial Intro",
        "Hello from CEO.",
        None,
        None,
        &[],
    );
    mock_imap.add_inbox_email(unsub_raw);
    mock_imap.add_inbox_email(ceo_seed);

    trigger_sync(&client, &account_id).await;
    wait_emails_with_status(&client, &account_id, 2, &["completed"]).await;

    let (c_st, contacts_val) = client.get_json("/api/contacts").await.expect("GET contacts");
    assert_eq!(c_st, StatusCode::OK);
    let contacts = extract_contacts_list(&contacts_val);

    let vendor = contacts
        .iter()
        .find(|c| json_str(c, &["emailAddress"]) == Some("newsletter@vendor.com"))
        .expect("vendor contact");
    let vendor_id = json_str(vendor, &["id"]).expect("vendor id").to_string();
    assert!(
        json_str(vendor, &["unsubscribeUrl"]).is_some(),
        "expected unsubscribeUrl extracted for vendor contact"
    );

    let ceo = contacts
        .iter()
        .find(|c| json_str(c, &["emailAddress"]) == Some("ceo@client.com"))
        .expect("ceo contact");
    let ceo_id = json_str(ceo, &["id"]).expect("ceo id").to_string();
    assert!(json_i64(ceo, &["emailCount"]).unwrap_or(0) >= 1);
    assert!(
        ceo.get("avgPriority")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0)
            > 0.0,
        "expected avgPriority > 0.0 for ceo contact"
    );

    let patch_ceo = client
        .patch_json(
            &format!("/api/contacts/{ceo_id}"),
            &json!({ "policy": "vip", "notes": "Tier 1 VIP" }),
        )
        .await
        .expect("PATCH ceo VIP");
    assert_eq!(patch_ceo.status(), StatusCode::OK);

    let rule_resp = client
        .post_json(
            "/api/rules",
            &json!({
                "accountId": account_id,
                "priorityOrder": 1,
                "conditionType": "sender_equals",
                "conditionValue": "ceo@client.com",
                "actionType": "force_priority",
                "actionValue": "high",
                "isEnabled": true,
            }),
        )
        .await
        .expect("POST /api/rules");
    assert!(rule_resp.status().is_success());

    // Even when LLM returns low priority, VIP + force_priority rule boosts to high + triggers alert
    mock_llm.set_default_analysis_json(
        r#"{"classification":"actionable","priority":"low","sentiment":"urgent","summary":"Urgent CEO ask","actionItems":[{"task":"Respond to CEO immediately","deadline":"2026-12-10T10:00:00Z"}]}"#,
    );
    mock_tg.clear_recorded();
    mock_imap.add_inbox_email(eml_multipart_recent(
        "ceo@client.com",
        "crm@example.com",
        "Urgent Contract Review",
        "Please sign today.",
        None,
        None,
        &[],
    ));
    trigger_sync(&client, &account_id).await;
    let all_emails = wait_emails_with_status(&client, &account_id, 3, &["completed"]).await;
    let ceo_urgent = all_emails
        .iter()
        .find(|e| json_str(e, &["subject"]) == Some("Urgent Contract Review"))
        .expect("new CEO email");
    assert_eq!(json_str(ceo_urgent, &["priority"]), Some("high"));

    poll_until(Duration::from_secs(15), Duration::from_millis(100), || async {
        let msgs = mock_tg.sent_messages();
        if msgs.is_empty() {
            Ok(None)
        } else {
            Ok(Some(msgs))
        }
    })
    .await
    .expect("expected Telegram urgent alert for VIP/high-priority CEO email");

    // Unsubscribe vendor (loopback allowed explicitly via AXIOM_TEST_ALLOW_LOOPBACK_URLS=1)
    let unsub_resp = client
        .post_json(&format!("/api/contacts/{vendor_id}/unsubscribe"), &json!({}))
        .await
        .expect("POST unsubscribe");
    assert_eq!(unsub_resp.status(), StatusCode::OK);
    assert!(
        !mock_oauth.unsubscribe_hits().is_empty(),
        "expected HTTP hit on mock List-Unsubscribe target"
    );

    let (v_st, v_after) = client
        .get_json(&format!("/api/contacts/{vendor_id}"))
        .await
        .expect("GET vendor after unsubscribe");
    assert_eq!(v_st, StatusCode::OK);
    assert_eq!(json_str(&v_after, &["policy"]), Some("ignored"));

    let (audit_st, audit_val) = client
        .get_json("/api/audit/logs?limit=50")
        .await
        .expect("GET /api/audit/logs");
    assert_eq!(audit_st, StatusCode::OK);
    let logs = json_array(&audit_val, &["logs"]).expect("audit logs array");
    assert!(
        logs.iter().any(|l| {
            json_str(l, &["action"])
                .unwrap_or("")
                .to_ascii_lowercase()
                .contains("unsub")
        }),
        "expected unsubscribe audit log entry in {logs:?}"
    );

    let (_st1, stats_before) = client.get_json("/api/stats").await.expect("stats before");
    let before_total = json_i64(&stats_before, &["emailsTotal", "totalEmails"]).unwrap_or(0);
    assert!(before_total >= 3);

    let purge_resp = client
        .delete(&format!("/api/contacts/{vendor_id}/purge"))
        .await
        .expect("DELETE /api/contacts/{id}/purge");
    assert_eq!(purge_resp.status(), StatusCode::OK);
    let purge_val: Value = purge_resp.json().await.expect("purge json");
    assert!(json_i64(&purge_val, &["emailsDeleted"]).unwrap_or(0) >= 1);

    let (_st2, stats_after) = client.get_json("/api/stats").await.expect("stats after");
    let after_total = json_i64(&stats_after, &["emailsTotal", "totalEmails"]).unwrap_or(0);
    assert!(
        after_total < before_total,
        "expected /api/stats email total to decrease after purge ({before_total} -> {after_total})"
    );

    let conn = instance.open_sqlite_readonly().expect("open sqlite");
    let integrity: String = conn
        .query_row("PRAGMA integrity_check;", [], |r| r.get(0))
        .expect("PRAGMA integrity_check");
    assert_eq!(integrity.to_lowercase(), "ok");

    mock_tg.shutdown().await;
    mock_oauth.shutdown().await;
    mock_imap.shutdown().await;
    mock_llm.shutdown().await;
}

/// T4-06: Sent-Mail Commitments & Follow-Ups -> `POST /api/actions/{id}/sla` -> `SlaReminderTask`
/// Fires to Telegram -> `push_callback_query` `done:<id>` -> `PATCH /api/actions/bulk` Snooze ->
/// Verify Final `/api/actions`.
#[tokio::test]
async fn t4_06_sent_commitments_follow_ups_bulk_triage_sla_and_telegram_callbacks() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    let mock_tg = MockTelegramWebhookServer::start()
        .await
        .expect("start MockTelegramWebhookServer");

    mock_llm.set_default_analysis_json(
        r#"{"classification":"informational","priority":"medium","sentiment":"neutral","summary":"Sent commitments and follow-ups","actionItems":[],"commitments":[{"task":"Deliver SLA report","deadline":"2026-12-12T10:00:00Z"}],"followUps":[{"task":"Check vendor invoice","deadline":"2026-12-13T10:00:00Z"}]}"#,
    );

    let instance = spawn_with_env(telegram_env_vars(&mock_tg)).await;
    let (client, _token) = setup_admin_client(&instance).await;

    let (out_start, out_end) = quiet_hours_outside_utc_now();
    update_settings_partial(
        &client,
        json!({ "quietHoursStart": out_start, "quietHoursEnd": out_end }),
    )
    .await;
    create_telegram_channel(&client, "SlaBot", "8001:tok", &["8001"]).await;

    let provider_id = create_provider(&client, &mock_llm, "SlaOpenAI").await;
    let account_id = create_imap_account(
        &client,
        &mock_imap,
        "owner@corp.com",
        Some(&provider_id),
        &["INBOX", "Sent"],
        false,
    )
    .await;

    let sent_eml = eml_multipart(
        "owner@corp.com",
        "vendor@partner.com",
        "Q4 Deliverables & Invoice",
        "I will deliver the SLA report by Dec 12. Please confirm the vendor invoice by Dec 13.",
        None,
        None,
        &[],
    );
    mock_imap.seed_email("Sent", sent_eml, &["\\Seen"]);

    trigger_sync(&client, &account_id).await;
    wait_emails_with_status(&client, &account_id, 1, &["completed"]).await;

    let (comm_st, comm_val) = client
        .get_json("/api/actions?kind=commitment")
        .await
        .expect("GET commitment actions");
    assert_eq!(comm_st, StatusCode::OK);
    let commitments = extract_actions_list(&comm_val);
    let act_commit = commitments
        .iter()
        .find(|a| json_str(a, &["title"]).unwrap_or("").contains("Deliver SLA report"))
        .expect("commitment action item");
    let act1_id = json_str(act_commit, &["id"])
        .expect("commitment id")
        .to_string();

    let (fu_st, fu_val) = client
        .get_json("/api/actions?kind=follow_up")
        .await
        .expect("GET follow_up actions");
    assert_eq!(fu_st, StatusCode::OK);
    let follow_ups = extract_actions_list(&fu_val);
    let act_fu = follow_ups
        .iter()
        .find(|a| {
            json_str(a, &["title"])
                .unwrap_or("")
                .contains("Check vendor invoice")
        })
        .expect("follow_up action item");
    let act2_id = json_str(act_fu, &["id"])
        .expect("follow_up id")
        .to_string();

    mock_tg.clear_recorded();
    let sla_resp = client
        .post_json(
            &format!("/api/actions/{act1_id}/sla"),
            &json!({
                "remindAt": (Utc::now() + chrono::Duration::seconds(1)).to_rfc3339(),
                "escalated": true,
            }),
        )
        .await
        .expect("POST /api/actions/{id}/sla");
    assert!(sla_resp.status().is_success());

    poll_until(Duration::from_secs(20), Duration::from_millis(150), || async {
        let msgs = mock_tg.sent_messages();
        if msgs.iter().any(|m| m.chat_id == "8001") {
            Ok(Some(msgs))
        } else {
            Ok(None)
        }
    })
    .await
    .expect("SlaReminderTask should fire SLA notification to Telegram");

    mock_tg.push_callback_query(8001, 8001, 100, &format!("done:{act1_id}"));
    poll_until(Duration::from_secs(15), Duration::from_millis(100), || async {
        let (st, val) = client.get_json("/api/actions?status=done").await?;
        if st != StatusCode::OK {
            return Ok(None);
        }
        let items = extract_actions_list(&val);
        if items
            .iter()
            .any(|a| json_str(a, &["id"]) == Some(act1_id.as_str()))
        {
            Ok(Some(()))
        } else {
            Ok(None)
        }
    })
    .await
    .expect("Telegram callback done:<id> should mark action as done");

    let bulk_resp = client
        .patch_json(
            "/api/actions/bulk",
            &json!({
                "ids": [act2_id],
                "status": "snoozed",
                "snoozeUntil": "2026-12-25T09:00:00Z",
            }),
        )
        .await
        .expect("PATCH /api/actions/bulk");
    assert_eq!(bulk_resp.status(), StatusCode::OK);
    let bulk_val: Value = bulk_resp.json().await.expect("bulk json");
    assert_eq!(json_i64(&bulk_val, &["count"]), Some(1));

    let (snz_st, snz_val) = client
        .get_json("/api/actions?status=snoozed")
        .await
        .expect("GET snoozed actions");
    assert_eq!(snz_st, StatusCode::OK);
    let snoozed_items = extract_actions_list(&snz_val);
    assert!(
        snoozed_items
            .iter()
            .any(|a| json_str(a, &["id"]) == Some(act2_id.as_str())),
        "expected act2 in snoozed actions"
    );

    let (todo_st, todo_val) = client
        .get_json("/api/actions?status=todo")
        .await
        .expect("GET todo actions");
    assert_eq!(todo_st, StatusCode::OK);
    let todo_items = extract_actions_list(&todo_val);
    assert!(
        !todo_items.iter().any(|a| {
            let id = json_str(a, &["id"]).unwrap_or("");
            id == act1_id || id == act2_id
        }),
        "resolved/snoozed actions must not remain in todo"
    );

    mock_tg.shutdown().await;
    mock_imap.shutdown().await;
    mock_llm.shutdown().await;
}

/// T4-07: Fail-Closed Telegram (`authorizedChatIds: []` -> attacker `666` rejected with 0 LLM calls
/// and 0 leaks) -> Update `authorizedChatIds: ["777"]` -> `/start`, `/status`, `/ask`, `/search`,
/// `/export docx`, `/generate "Weekly Brief" pdf`, `/pinned` -> Verify `/api/chat`.
#[tokio::test]
async fn t4_07_fail_closed_telegram_bot_session_and_multiformat_doc_generation() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    let mock_tg = MockTelegramWebhookServer::start()
        .await
        .expect("start MockTelegramWebhookServer");

    let instance = spawn_with_env(telegram_env_vars(&mock_tg)).await;
    let (client, _token) = setup_admin_client(&instance).await;
    let provider_id = create_provider(&client, &mock_llm, "TgOpenAI").await;
    let account_id = create_imap_account(
        &client,
        &mock_imap,
        "tgops@example.com",
        Some(&provider_id),
        &["INBOX"],
        false,
    )
    .await;

    mock_imap.add_inbox_email(eml_multipart(
        "finance@corp.tr",
        "tgops@example.com",
        "İstanbul Confidential Budget",
        &format!("Secret budget details: {TURKISH_SAMPLE_TEXT}"),
        None,
        None,
        &[],
    ));
    trigger_sync(&client, &account_id).await;
    wait_emails_with_status(&client, &account_id, 1, &["completed"]).await;
    mock_llm.clear_recorded();

    let chan_id = create_telegram_channel(&client, "OpsBot", "777:secret", &[]).await;

    // Attacker chatId 666 must be rejected fail-closed
    mock_tg.push_text_message(666, 666, "attacker", "/status");
    mock_tg.push_text_message(666, 666, "attacker", "/ask confidential");
    mock_tg.push_callback_query(666, 666, 100, "sys_stats");

    poll_until(Duration::from_secs(15), Duration::from_millis(150), || async {
        let msgs_666 = mock_tg
            .sent_messages()
            .iter()
            .filter(|m| m.chat_id == "666")
            .count();
        if msgs_666 >= 2 && !mock_tg.callback_answers().is_empty() {
            Ok(Some(()))
        } else {
            Ok(None)
        }
    })
    .await
    .expect("bot should actively reply with unauthorized rejections to chatId 666");

    assert_eq!(
        mock_llm.chat_call_count(),
        0,
        "fail-closed Telegram must make 0 LLM calls for unauthorized chatId 666"
    );
    let attacker_msgs: Vec<_> = mock_tg
        .sent_messages()
        .into_iter()
        .filter(|m| m.chat_id == "666")
        .collect();
    assert!(
        attacker_msgs.len() >= 2,
        "expected >= 2 unauthorized rejection messages to chatId 666, got {}",
        attacker_msgs.len()
    );
    for msg in &attacker_msgs {
        let lower = msg.text.to_ascii_lowercase();
        assert!(
            lower.contains("unauthorized")
                || lower.contains("not authorized")
                || lower.contains("denied"),
            "expected unauthorized rejection text for chatId 666, got: {}",
            msg.text
        );
        assert!(
            !lower.contains("confidential")
                && !lower.contains("istanbul")
                && !lower.contains("accounts:")
                && !lower.contains("emails:"),
            "unauthorized reply leaked sensitive/stats data: {}",
            msg.text
        );
    }
    for cb in mock_tg.callback_answers() {
        if let Some(txt) = cb.text {
            let lower = txt.to_ascii_lowercase();
            assert!(
                !lower.contains("confidential")
                    && !lower.contains("istanbul")
                    && !lower.contains("accounts:")
                    && !lower.contains("emails:"),
                "unauthorized callback answer leaked sensitive/stats data: {txt}"
            );
        }
    }

    // Authorize chatId 777
    let upd = client
        .put_json(
            &format!("/api/channels/{chan_id}"),
            &json!({
                "name": "OpsBot",
                "isEnabled": true,
                "config": {
                    "botToken": "777:secret",
                    "authorizedChatIds": ["777"],
                }
            }),
        )
        .await
        .expect("PUT /api/channels/{id}");
    assert_eq!(upd.status(), StatusCode::OK);
    mock_tg.clear_recorded();
    mock_llm.set_default_chat_response("Summary for Telegram: İstanbul budget reviewed.");

    mock_tg.push_text_message(777, 777, "ops", "/start");
    let start_msgs = poll_until(Duration::from_secs(15), Duration::from_millis(100), || async {
        let msgs: Vec<_> = mock_tg
            .sent_messages()
            .into_iter()
            .filter(|m| m.chat_id == "777")
            .collect();
        if !msgs.is_empty() {
            Ok(Some(msgs))
        } else {
            Ok(None)
        }
    })
    .await
    .expect("/start reply");
    let start_reply = start_msgs.last().expect("/start reply text");
    assert!(
        !start_reply.text.trim().is_empty()
            && !start_reply.text.to_ascii_lowercase().contains("unauthorized"),
        "expected non-empty authorized /start reply, got: {:?}",
        start_reply.text
    );

    let count_after_start = start_msgs.len();
    mock_tg.push_text_message(777, 777, "ops", "/status");
    let status_msgs = poll_until(Duration::from_secs(15), Duration::from_millis(100), || async {
        let msgs: Vec<_> = mock_tg
            .sent_messages()
            .into_iter()
            .filter(|m| m.chat_id == "777")
            .collect();
        if msgs.len() > count_after_start {
            Ok(Some(msgs))
        } else {
            Ok(None)
        }
    })
    .await
    .expect("/status reply");
    let status_reply = status_msgs.last().expect("/status reply text");
    let status_lower = status_reply.text.to_ascii_lowercase();
    assert!(
        !status_reply.text.trim().is_empty()
            && !status_lower.contains("unauthorized")
            && !status_lower.contains("error"),
        "expected valid authorized /status reply, got: {:?}",
        status_reply.text
    );

    let count_after_status = status_msgs.len();
    mock_tg.push_text_message(777, 777, "ops", "/ask Summarize unread");
    let ask_msgs = poll_until(Duration::from_secs(15), Duration::from_millis(100), || async {
        let msgs: Vec<_> = mock_tg
            .sent_messages()
            .into_iter()
            .filter(|m| m.chat_id == "777")
            .collect();
        if msgs.len() > count_after_status {
            Ok(Some(msgs))
        } else {
            Ok(None)
        }
    })
    .await
    .expect("/ask reply");
    let ask_reply = ask_msgs.last().expect("/ask reply text");
    let ask_lower = ask_reply.text.to_ascii_lowercase();
    assert!(
        !ask_reply.text.trim().is_empty()
            && !ask_lower.contains("unauthorized")
            && !ask_lower.contains("error"),
        "expected valid authorized /ask reply, got: {:?}",
        ask_reply.text
    );

    let count_after_ask = ask_msgs.len();
    mock_tg.push_text_message(777, 777, "ops", "/search İstanbul");
    let search_msgs = poll_until(Duration::from_secs(15), Duration::from_millis(100), || async {
        let msgs: Vec<_> = mock_tg
            .sent_messages()
            .into_iter()
            .filter(|m| m.chat_id == "777")
            .collect();
        if msgs.len() > count_after_ask {
            Ok(Some(msgs))
        } else {
            Ok(None)
        }
    })
    .await
    .expect("/search reply");
    let search_reply = search_msgs.last().expect("/search reply text");
    let search_lower = search_reply.text.to_ascii_lowercase();
    assert!(
        !search_reply.text.trim().is_empty()
            && !search_lower.contains("unauthorized")
            && !search_lower.contains("error"),
        "expected valid authorized /search reply, got: {:?}",
        search_reply.text
    );

    mock_tg.push_text_message(777, 777, "ops", "/export docx");
    poll_until(Duration::from_secs(15), Duration::from_millis(100), || async {
        let docs = mock_tg.sent_documents();
        if docs.iter().any(|d| d.filename.ends_with(".docx")) {
            Ok(Some(()))
        } else {
            Ok(None)
        }
    })
    .await
    .expect("/export docx document");

    mock_tg.push_text_message(777, 777, "ops", r#"/generate "Weekly Brief" pdf"#);
    poll_until(Duration::from_secs(15), Duration::from_millis(100), || async {
        let docs = mock_tg.sent_documents();
        if docs.iter().any(|d| d.filename.ends_with(".pdf")) {
            Ok(Some(()))
        } else {
            Ok(None)
        }
    })
    .await
    .expect("/generate pdf document");

    let count_before_pinned = mock_tg
        .sent_messages()
        .iter()
        .filter(|m| m.chat_id == "777")
        .count();
    mock_tg.push_text_message(777, 777, "ops", "/pinned");
    let pinned_msgs = poll_until(Duration::from_secs(15), Duration::from_millis(100), || async {
        let msgs: Vec<_> = mock_tg
            .sent_messages()
            .into_iter()
            .filter(|m| m.chat_id == "777")
            .collect();
        if msgs.len() > count_before_pinned {
            Ok(Some(msgs))
        } else {
            Ok(None)
        }
    })
    .await
    .expect("/pinned reply");
    let pinned_reply = pinned_msgs.last().expect("/pinned reply text");
    let pinned_lower = pinned_reply.text.to_ascii_lowercase();
    assert!(
        !pinned_reply.text.trim().is_empty()
            && !pinned_lower.contains("unauthorized")
            && !pinned_lower.contains("error"),
        "expected valid authorized /pinned reply, got: {:?}",
        pinned_reply.text
    );

    let docs = mock_tg.sent_documents();
    let docx_doc = docs
        .iter()
        .find(|d| d.filename.ends_with(".docx"))
        .expect("exported DOCX document");
    let docx_text = extract_docx_text(&docx_doc.bytes);
    assert!(!docx_text.trim().is_empty(), "DOCX text should be non-empty");

    let pdf_doc = docs
        .iter()
        .find(|d| d.filename.ends_with(".pdf"))
        .expect("generated PDF document");
    assert!(pdf_doc.bytes.starts_with(b"%PDF-1."));
    assert!(String::from_utf8_lossy(&pdf_doc.bytes)
        .trim_end()
        .ends_with("%%EOF"));
    let parsed_pdf = Document::load_mem(&pdf_doc.bytes).expect("lopdf parse Telegram PDF");
    assert!(!parsed_pdf.get_pages().is_empty());

    let (chat_st, chat_list) = client.get_json("/api/chat").await.expect("GET /api/chat");
    assert_eq!(chat_st, StatusCode::OK);
    let sessions = chat_list
        .as_array()
        .cloned()
        .or_else(|| json_array(&chat_list, &["sessions", "chats"]).cloned())
        .expect("chat sessions array");
    assert!(
        !sessions.is_empty(),
        "expected Telegram session persisted in /api/chat"
    );

    mock_tg.shutdown().await;
    mock_imap.shutdown().await;
    mock_llm.shutdown().await;
}

/// T4-08: Account-Scoped Multi-Turn Agentic Chat (`acc1` vs `acc2`), `<think>` Preservation,
/// XML Fallback `<archive_email>`, `acc2` Untouched, and All 7 Export Formats (`pdf`, `docx`,
/// `xlsx`, `html`, `md`, `csv`, `json`).
#[tokio::test]
async fn t4_08_account_scoped_18_tool_chat_think_xml_fallback_and_7_exports() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mock_imap_1 = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer 1");
    let mock_imap_2 = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer 2");

    let instance = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let (client, _token) = setup_admin_client(&instance).await;
    let provider_id = create_provider(&client, &mock_llm, "ScopedChatOpenAI").await;

    let acc1 = create_imap_account(
        &client,
        &mock_imap_1,
        "alpha@corp.com",
        Some(&provider_id),
        &["INBOX"],
        false,
    )
    .await;
    let acc2 = create_imap_account(
        &client,
        &mock_imap_2,
        "beta@corp.com",
        Some(&provider_id),
        &["INBOX"],
        false,
    )
    .await;

    let eml1 = eml_with_threading_headers(
        "partner@vendor.tr",
        "alpha@corp.com",
        "İstanbul Sözleşme İncelemesi",
        &format!("İlk mesaj: {TURKISH_SAMPLE_TEXT}"),
        "<th-1@vendor.tr>",
        None,
        None,
    );
    let eml2 = eml_with_threading_headers(
        "partner@vendor.tr",
        "alpha@corp.com",
        "Re: İstanbul Sözleşme İncelemesi",
        "Yanıt bekliyoruz.",
        "<th-2@vendor.tr>",
        Some("<th-1@vendor.tr>"),
        Some("<th-1@vendor.tr>"),
    );
    mock_imap_1.add_inbox_email(eml1);
    mock_imap_1.add_inbox_email(eml2);

    mock_imap_2.add_inbox_email(eml_multipart(
        "secret@beta.com",
        "beta@corp.com",
        "DO_NOT_TOUCH_ACC2",
        "Confidential acc2 payload DO_NOT_TOUCH_ACC2",
        None,
        None,
        &[],
    ));

    trigger_sync(&client, &acc1).await;
    trigger_sync(&client, &acc2).await;

    let acc1_emails = wait_emails_with_status(&client, &acc1, 2, &["completed"]).await;
    let acc2_emails = wait_emails_with_status(&client, &acc2, 1, &["completed"]).await;
    let eid1 = json_str(&acc1_emails[0], &["id"])
        .expect("acc1 email 1 id")
        .to_string();
    let eid_acc2 = json_str(&acc2_emails[0], &["id"])
        .expect("acc2 email id")
        .to_string();

    // Ingestion settled; now push multi-turn scripted tool calls + <think> + XML fallback
    mock_llm.clear_recorded();
    mock_llm.push_chat_turns([
        ScriptedChatTurn {
            content: Some("<think>Step 1: inspect thread and contact</think>".to_string()),
            tool_calls: vec![
                MockToolCall {
                    id: "tc-1".to_string(),
                    name: "search_emails".to_string(),
                    arguments_json: r#"{"query":"DO_NOT_TOUCH_ACC2","limit":5}"#.to_string(),
                },
                MockToolCall {
                    id: "tc-1b".to_string(),
                    name: "search_emails".to_string(),
                    arguments_json: r#"{"query":"İstanbul","limit":5}"#.to_string(),
                },
                MockToolCall {
                    id: "tc-2".to_string(),
                    name: "get_thread".to_string(),
                    arguments_json: format!(r#"{{"email_id":"{eid1}"}}"#),
                },
                MockToolCall {
                    id: "tc-3".to_string(),
                    name: "get_contact_info".to_string(),
                    arguments_json: r#"{"email":"partner@vendor.tr"}"#.to_string(),
                },
                MockToolCall {
                    id: "tc-4".to_string(),
                    name: "create_contact_note".to_string(),
                    arguments_json:
                        r#"{"email":"partner@vendor.tr","note":"Verified Turkish partner"}"#
                            .to_string(),
                },
            ],
            ..Default::default()
        },
        ScriptedChatTurn {
            content: Some("<think>Step 2: escalate, draft, and generate doc</think>".to_string()),
            tool_calls: vec![
                MockToolCall {
                    id: "tc-5".to_string(),
                    name: "change_priority".to_string(),
                    arguments_json: format!(r#"{{"email_id":"{eid1}","priority":"high"}}"#),
                },
                MockToolCall {
                    id: "tc-6".to_string(),
                    name: "draft_reply".to_string(),
                    arguments_json: format!(
                        r#"{{"email_id":"{eid1}","instructions":"Reply politely in Turkish","save_to_provider":true}}"#
                    ),
                },
                MockToolCall {
                    id: "tc-7".to_string(),
                    name: "generate_document".to_string(),
                    arguments_json:
                        r#"{"title":"Özet","content":"İstanbul Raporu: ğüşiöçİĞÜŞÖÇ","format":"md"}"#
                            .to_string(),
                },
            ],
            ..Default::default()
        },
        // Turn consumed by tool_draft_reply's internal ai.chat_completion() call
        ScriptedChatTurn {
            content: Some("Teşekkürler, en kısa sürede dönüş yapacağız.".to_string()),
            ..Default::default()
        },
        ScriptedChatTurn {
            content: Some(format!(
                "<think>Step 3: archive via XML fallback</think><archive_email>{eid1}</archive_email>"
            )),
            ..Default::default()
        },
        ScriptedChatTurn {
            content: Some(format!("Completed audit for İstanbul: {TURKISH_SAMPLE_TEXT}")),
            ..Default::default()
        },
    ]);

    let sid = create_chat_session(&client, "18-Tool Audit — İstanbul", Some(&acc1)).await;
    let (_uid, assistant_msg_id) = send_chat_message(
        &client,
        &sid,
        "Run full scoped audit on İstanbul emails and check DO_NOT_TOUCH_ACC2",
    )
    .await;

    let events = client
        .stream_chat_sse(&assistant_msg_id)
        .await
        .expect("stream chat SSE");
    assert!(events
        .iter()
        .any(|e| matches!(e, SseEvent::ToolCallStart(_))));
    assert!(events
        .iter()
        .any(|e| matches!(e, SseEvent::ToolCallResult(_))));
    assert!(events
        .iter()
        .any(|e| matches!(e, SseEvent::DocumentReady(_))));
    assert!(events.iter().any(|e| matches!(e, SseEvent::Done(_))));

    // Verify scope isolation: search_emails executed for both queries, returned acc1, and never leaked acc2
    let recorded_chats = mock_llm.recorded_chat_requests();
    let has_acc2_search_tool_msg = recorded_chats.iter().any(|req| {
        req.raw["messages"]
            .as_array()
            .map(|msgs| {
                msgs.iter().any(|m| {
                    json_str(m, &["role"]) == Some("tool")
                        && (json_str(m, &["tool_call_id"]) == Some("tc-1")
                            || json_str(m, &["name"]) == Some("search_emails"))
                })
            })
            .unwrap_or(false)
    });
    assert!(
        has_acc2_search_tool_msg,
        "expected role == \"tool\" message for search_emails(DO_NOT_TOUCH_ACC2) in recorded LLM requests"
    );
    let has_acc1_search_hit = recorded_chats.iter().any(|req| {
        req.raw["messages"]
            .as_array()
            .map(|msgs| {
                msgs.iter().any(|m| {
                    json_str(m, &["role"]) == Some("tool")
                        && (json_str(m, &["tool_call_id"]) == Some("tc-1b")
                            || json_str(m, &["name"]) == Some("search_emails"))
                        && json_str(m, &["content"])
                            .unwrap_or("")
                            .contains("İstanbul")
                })
            })
            .unwrap_or(false)
    });
    assert!(
        has_acc1_search_hit,
        "expected search_emails(\"İstanbul\") tool result returning acc1 content"
    );
    let leaked_acc2 = recorded_chats.iter().any(|req| {
        req.raw["messages"]
            .as_array()
            .map(|msgs| {
                msgs.iter().any(|m| {
                    json_str(m, &["role"]) == Some("tool")
                        && (json_str(m, &["content"])
                            .unwrap_or("")
                            .contains("Confidential acc2 payload")
                            || json_str(m, &["content"])
                                .unwrap_or("")
                                .contains("secret@beta.com"))
                })
            })
            .unwrap_or(false)
    });
    assert!(
        !leaked_acc2,
        "account-scoped chat must not return emails from acc2"
    );

    let (chat_st, chat_val) = client
        .get_json(&format!("/api/chat/{sid}"))
        .await
        .expect("GET /api/chat/{sid}");
    assert_eq!(chat_st, StatusCode::OK);
    let msgs = json_array(&chat_val, &["messages"]).expect("chat messages");
    let assistant_msg = msgs
        .iter()
        .find(|m| json_str(m, &["id"]) == Some(assistant_msg_id.as_str()))
        .expect("persisted assistant message");
    let thinking = json_str(assistant_msg, &["thinkingContent", "thinking_content"]).unwrap_or("");
    assert!(
        thinking.contains("Step 1:") && thinking.contains("Step 2:"),
        "expected <think> blocks preserved across tool turns, got: {thinking}"
    );

    let eid1_after = fetch_email_detail(&client, &eid1).await;
    assert_eq!(json_str(&eid1_after, &["priority"]), Some("high"));
    assert_eq!(json_bool(&eid1_after, &["isArchived"]), Some(true));
    assert!(
        !mock_imap_1.drafts().is_empty(),
        "expected draft_reply(saveToProvider: true) to save draft in IMAP Drafts"
    );

    let eid2_after = fetch_email_detail(&client, &eid_acc2).await;
    assert_eq!(json_bool(&eid2_after, &["isArchived"]), Some(false));

    // Export all 7 formats
    let (pdf_st, _h, pdf_bytes) = client
        .get_bytes(&format!("/api/chat/{sid}/export/pdf"))
        .await
        .expect("export pdf");
    assert_eq!(pdf_st, StatusCode::OK);
    assert_valid_turkish_pdf(&pdf_bytes);

    let (docx_st, _h, docx_bytes) = client
        .get_bytes(&format!("/api/chat/{sid}/export/docx"))
        .await
        .expect("export docx");
    assert_eq!(docx_st, StatusCode::OK);
    let docx_text = extract_docx_text(&docx_bytes);
    assert!(docx_text.contains("İstanbul"), "DOCX missing İstanbul text");

    // Tabular XLSX and CSV live on /api/reports/export (chat export supports pdf, docx, html, md, json)
    let (chat_xlsx_st, _, _) = client
        .get_bytes(&format!("/api/chat/{sid}/export/xlsx"))
        .await
        .expect("chat xlsx rejected");
    assert_eq!(chat_xlsx_st, StatusCode::BAD_REQUEST);

    let (xlsx_st, _h, xlsx_bytes) = client
        .get_bytes("/api/reports/export?scope=digest&format=xlsx")
        .await
        .expect("export xlsx");
    assert_eq!(xlsx_st, StatusCode::OK);
    assert!(xlsx_bytes.starts_with(b"PK\x03\x04"));
    {
        let mut z = ZipArchive::new(Cursor::new(&xlsx_bytes)).expect("open XLSX zip");
        assert!(z.by_name("xl/workbook.xml").is_ok());
    }
    let mut wb: Xlsx<_> = open_workbook_from_rs(Cursor::new(xlsx_bytes)).expect("calamine open XLSX");
    let sheet_names = wb.sheet_names();
    assert!(!sheet_names.is_empty(), "XLSX must have >= 1 sheet");
    let mut xlsx_cells = String::new();
    for sname in &sheet_names {
        let range = wb.worksheet_range(sname).expect("worksheet_range");
        for row in range.rows() {
            for cell in row {
                if let Data::String(s) = cell {
                    xlsx_cells.push_str(s);
                    xlsx_cells.push('\n');
                }
            }
        }
    }
    assert!(
        xlsx_cells.contains("İstanbul"),
        "XLSX missing Turkish İstanbul cell text, got: {xlsx_cells}"
    );

    let (html_st, _h, html_bytes) = client
        .get_bytes(&format!("/api/chat/{sid}/export/html"))
        .await
        .expect("export html");
    assert_eq!(html_st, StatusCode::OK);
    let html_str = String::from_utf8(html_bytes).expect("HTML UTF-8");
    assert!(html_str.to_ascii_lowercase().contains("<!doctype html>"));
    assert!(!html_str.to_ascii_lowercase().contains("<script"));
    assert!(
        html_str.contains("İstanbul"),
        "HTML export missing Turkish İstanbul content"
    );

    let (md_st, _h, md_bytes) = client
        .get_bytes(&format!("/api/chat/{sid}/export/md"))
        .await
        .expect("export md");
    assert_eq!(md_st, StatusCode::OK);
    let md_str = String::from_utf8(md_bytes).expect("MD UTF-8");
    assert!(
        md_str.contains("### USER") || md_str.contains("USER"),
        "expected USER heading in MD export"
    );
    assert!(
        md_str.contains("### ASSISTANT") || md_str.contains("ASSISTANT"),
        "expected ASSISTANT heading in MD export"
    );
    assert!(
        md_str.contains("İstanbul"),
        "MD export missing Turkish İstanbul content"
    );

    let (chat_csv_st, _, _) = client
        .get_bytes(&format!("/api/chat/{sid}/export/csv"))
        .await
        .expect("chat csv rejected");
    assert_eq!(chat_csv_st, StatusCode::BAD_REQUEST);

    let (csv_st, _h, csv_bytes) = client
        .get_bytes("/api/reports/export?scope=digest&format=csv")
        .await
        .expect("export csv");
    assert_eq!(csv_st, StatusCode::OK);
    let csv_str = String::from_utf8(csv_bytes).expect("CSV UTF-8");
    assert!(!csv_str.trim().is_empty(), "CSV export must be non-empty");
    assert!(csv_str.contains("İstanbul"));

    let (json_st, _h, json_bytes) = client
        .get_bytes(&format!("/api/chat/{sid}/export/json"))
        .await
        .expect("export json");
    assert_eq!(json_st, StatusCode::OK);
    let exported_json: Value =
        serde_json::from_slice(&json_bytes).expect("valid JSON in /export/json");
    assert!(exported_json.is_object() || exported_json.is_array());
    assert!(
        exported_json.to_string().contains("İstanbul"),
        "JSON export missing Turkish İstanbul content"
    );

    mock_imap_2.shutdown().await;
    mock_imap_1.shutdown().await;
    mock_llm.shutdown().await;
}

/// T4-09: Midnight-Wrapping `QuietHours` (`u8` `0..=23`) Covering Current UTC Hour ->
/// Suppresses Medium Email & Non-Escalated Due SLA -> Exit Quiet Hours -> `/digest` + SLA Tick ->
/// Telegram Turkish PDF Digest + Webhook Delivery (`AXIOM_TEST_ALLOW_LOOPBACK_URLS=1`) + Same-Day Dedup.
#[tokio::test]
async fn t4_09_quiet_hours_midnight_wrap_exit_daily_pdf_digest_and_channels() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    let mock_tg = MockTelegramWebhookServer::start()
        .await
        .expect("start MockTelegramWebhookServer");

    mock_llm.set_default_analysis_json(
        r#"{"classification":"actionable","priority":"medium","sentiment":"neutral","summary":"İstanbul günlük özet öğesi","actionItems":[{"task":"Review İstanbul Quiet Report","deadline":"2026-12-12T10:00:00Z"}]}"#,
    );

    let mut env = telegram_env_vars(&mock_tg);
    env.push(("AXIOM_TEST_ALLOW_LOOPBACK_URLS", "1".to_string()));
    let instance = spawn_with_env(env).await;
    let (client, _token) = setup_admin_client(&instance).await;

    let (q_start, q_end) = quiet_hours_covering_utc_now();
    assert!(
        q_start > q_end,
        "expected midnight-wrapping QuietHours ({q_start}..{q_end})"
    );
    update_settings_partial(
        &client,
        json!({ "quietHoursStart": q_start, "quietHoursEnd": q_end }),
    )
    .await;

    create_telegram_channel(&client, "DigestBot", "9001:tok", &["9001"]).await;
    let wh_resp = client
        .post_json(
            "/api/channels",
            &json!({
                "kind": "slack",
                "name": "DigestWebhook",
                "isEnabled": true,
                "config": {
                    "webhookUrl": mock_tg.webhook_url("slack", "digest"),
                }
            }),
        )
        .await
        .expect("POST /api/channels slack webhook");
    assert!(wh_resp.status().is_success());
    let wh_val: Value = wh_resp.json().await.expect("slack webhook json");
    let wh_id = json_str(&wh_val, &["id"])
        .or_else(|| wh_val.get("channel").and_then(|c| json_str(c, &["id"])))
        .expect("slack webhook channel id")
        .to_string();

    let provider_id = create_provider(&client, &mock_llm, "QuietOpenAI").await;
    let account_id = create_imap_account(
        &client,
        &mock_imap,
        "quiet@example.com",
        Some(&provider_id),
        &["INBOX"],
        false,
    )
    .await;

    mock_imap.add_inbox_email(eml_multipart(
        "ops@corp.tr",
        "quiet@example.com",
        "İstanbul Günlük Rapor",
        &format!("Orta öncelikli bilgi: {TURKISH_SAMPLE_TEXT}"),
        None,
        None,
        &[],
    ));
    trigger_sync(&client, &account_id).await;
    wait_emails_with_status(&client, &account_id, 1, &["completed"]).await;

    let (_act_st, act_val) = client.get_json("/api/actions").await.expect("GET actions");
    let actions = extract_actions_list(&act_val);
    let act_id = json_str(&actions[0], &["id"])
        .expect("action id")
        .to_string();

    let sla_resp = client
        .post_json(
            &format!("/api/actions/{act_id}/sla"),
            &json!({
                "remindAt": (Utc::now() - chrono::Duration::seconds(3)).to_rfc3339(),
                "escalated": false,
            }),
        )
        .await
        .expect("POST non-escalated due SLA");
    assert!(sla_resp.status().is_success());

    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(
        mock_tg.sent_messages().is_empty(),
        "expected Telegram notifications suppressed during QuietHours"
    );
    assert!(
        mock_tg.sent_documents().is_empty(),
        "expected Telegram documents suppressed during QuietHours"
    );
    assert!(
        mock_tg.captured_webhooks().is_empty(),
        "expected webhook notifications suppressed during QuietHours"
    );
    {
        let conn = instance.open_sqlite_readonly().expect("open sqlite");
        let fired_during_quiet: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sla_reminders WHERE action_item_id = ?1 AND fired_at IS NOT NULL",
                [&act_id],
                |r| r.get(0),
            )
            .expect("query sla_reminders during quiet hours");
        assert_eq!(
            fired_during_quiet, 0,
            "non-escalated SLA reminder must remain unfired during QuietHours"
        );
    }

    // Exit Quiet Hours
    let (out_start, out_end) = quiet_hours_outside_utc_now();
    update_settings_partial(
        &client,
        json!({ "quietHoursStart": out_start, "quietHoursEnd": out_end }),
    )
    .await;

    // Wait specifically for SlaReminderTask to fire act_id in SQLite AND notify Telegram + Slack
    poll_until(Duration::from_secs(20), Duration::from_millis(150), || async {
        let conn = instance.open_sqlite_readonly()?;
        let fired_count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM sla_reminders WHERE action_item_id = ?1 AND fired_at IS NOT NULL",
            [&act_id],
            |r| r.get(0),
        )?;
        let tg_sla = mock_tg.sent_messages().iter().any(|m| {
            m.chat_id == "9001" && m.text.contains("Review İstanbul Quiet Report")
        });
        let slack_sla = mock_tg.captured_webhooks().iter().any(|w| {
            w.kind == "slack"
                && String::from_utf8_lossy(&w.body).contains("Review İstanbul Quiet Report")
        });
        if fired_count >= 1 && tg_sla && slack_sla {
            Ok(Some(()))
        } else {
            Ok(None)
        }
    })
    .await
    .expect("expected SlaReminderTask to set fired_at and notify Telegram + Slack with action title");

    // Inspect Slack SLA webhook payload specifically
    let sla_webhooks: Vec<_> = mock_tg
        .captured_webhooks()
        .into_iter()
        .filter(|w| {
            w.kind == "slack"
                && String::from_utf8_lossy(&w.body).contains("Review İstanbul Quiet Report")
        })
        .collect();
    assert_eq!(
        sla_webhooks.len(),
        1,
        "expected exactly 1 Slack SLA webhook for act_id"
    );
    let sla_wh_json: Value =
        serde_json::from_slice(&sla_webhooks[0].body).expect("Slack SLA webhook valid JSON");
    assert!(
        sla_wh_json.is_object(),
        "expected JSON object in Slack SLA webhook: {sla_wh_json}"
    );
    assert_eq!(sla_webhooks[0].method, "POST");

    // Trigger Telegram /digest and wait specifically for Turkish PDF document
    let docs_before_digest = mock_tg.sent_documents().len();
    mock_tg.push_text_message(9001, 9001, "ops", "/digest");

    let docs = poll_until(Duration::from_secs(20), Duration::from_millis(150), || async {
        let d = mock_tg.sent_documents();
        if d.len() > docs_before_digest && d.iter().any(|doc| doc.filename.ends_with(".pdf")) {
            Ok(Some(d))
        } else {
            Ok(None)
        }
    })
    .await
    .expect("expected Telegram Turkish PDF digest after /digest command");
    let pdf_digest = docs
        .iter()
        .find(|d| d.filename.ends_with(".pdf"))
        .expect("PDF digest");
    assert_valid_turkish_pdf(&pdf_digest.bytes);

    // Verify GET /api/reports/export?scope=digest&format=pdf & md return valid Turkish exports
    let (rep_st, rep_hdrs, rep_pdf) = client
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
        "expected application/pdf for digest export, got {rep_ct}"
    );
    assert_valid_turkish_pdf(&rep_pdf);

    let (rep_md_st, _rep_md_hdrs, rep_md) = client
        .get_bytes("/api/reports/export?scope=digest&format=md")
        .await
        .expect("GET /api/reports/export?scope=digest&format=md");
    assert_eq!(rep_md_st, StatusCode::OK);
    let rep_md_str = String::from_utf8(rep_md).expect("digest MD UTF-8");
    assert!(
        rep_md_str.contains("İstanbul") || rep_md_str.contains("Review İstanbul Quiet Report"),
        "expected Turkish digest content in MD export, got: {rep_md_str}"
    );

    // Verify Slack channel test dispatch payload specifically (separate from SLA webhook)
    let wh_before_test = mock_tg.captured_webhooks().len();
    let test_wh_resp = client
        .post_json(&format!("/api/channels/{wh_id}/test"), &json!({}))
        .await
        .expect("POST /api/channels/{id}/test");
    assert_eq!(test_wh_resp.status(), StatusCode::OK);
    let all_wh = mock_tg.captured_webhooks();
    assert_eq!(
        all_wh.len(),
        wh_before_test + 1,
        "expected Slack channel /test to dispatch 1 webhook request"
    );
    let test_wh = all_wh.last().expect("Slack test webhook");
    assert_eq!(test_wh.kind, "slack");
    let test_wh_json: Value =
        serde_json::from_slice(&test_wh.body).expect("Slack test webhook JSON");
    assert!(
        test_wh_json.is_object() && !test_wh_json.to_string().is_empty(),
        "expected non-empty Slack test JSON payload: {test_wh_json}"
    );

    // Verify audit_logs records channel/settings/digest/SLA activity
    let (aud_st, aud_val) = client
        .get_json("/api/audit/logs?limit=50")
        .await
        .expect("GET /api/audit/logs");
    assert_eq!(aud_st, StatusCode::OK);
    let logs = json_array(&aud_val, &["logs"]).expect("audit logs array");
    assert!(
        logs.iter().any(|l| {
            let act = json_str(l, &["action"]).unwrap_or("").to_ascii_lowercase();
            let ent = json_str(l, &["entityType", "entity_type"])
                .unwrap_or("")
                .to_ascii_lowercase();
            act.contains("channel")
                || act.contains("digest")
                || act.contains("settings")
                || ent.contains("channel")
        }),
        "expected channel/settings/digest audit log entries in {logs:?}"
    );

    // Verify SLA fired exactly once and no duplicate digest or SLA notifications occur
    tokio::time::sleep(Duration::from_secs(2)).await;
    let conn = instance.open_sqlite_readonly().expect("open sqlite");
    let fired_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sla_reminders WHERE action_item_id = ?1 AND fired_at IS NOT NULL",
            [&act_id],
            |r| r.get(0),
        )
        .expect("query sla_reminders fired_at");
    assert_eq!(fired_count, 1);

    let tg_sla_count = mock_tg
        .sent_messages()
        .iter()
        .filter(|m| m.chat_id == "9001" && m.text.contains("Review İstanbul Quiet Report"))
        .count();
    assert_eq!(tg_sla_count, 1, "SLA Telegram notification must not duplicate");

    let slack_sla_count = mock_tg
        .captured_webhooks()
        .iter()
        .filter(|w| {
            if w.kind != "slack" {
                return false;
            }
            let body = String::from_utf8_lossy(&w.body);
            body.contains("Review İstanbul Quiet Report")
                && body.contains("SLA Reminder")
                && !body.contains("Axiom Daily Digest")
        })
        .count();
    assert_eq!(slack_sla_count, 1, "SLA Slack webhook must not duplicate");

    let pdf_doc_count = mock_tg
        .sent_documents()
        .iter()
        .filter(|d| d.filename.ends_with(".pdf"))
        .count();
    assert_eq!(
        pdf_doc_count, 1,
        "same-day scheduled digest must not emit unrequested duplicate PDFs"
    );

    mock_tg.shutdown().await;
    mock_imap.shutdown().await;
    mock_llm.shutdown().await;
}

/// T4-10: Ops Recovery: LLM Outage (503) -> 3 Failed Emails -> `/api/stats/dashboard` -> Restore LLM
/// -> `POST /api/emails/requeue-pending` -> All 3 Complete + `embeddingsCount >= 3` -> Delete 1 CAS
/// Blob File -> `GET /api/audit/storage-integrity` (`degraded`) -> `POST /api/emails/reindex` ->
/// Config Preserved, Audit Trail Recorded, Clean Re-Sync.
#[tokio::test]
async fn t4_10_ops_recovery_ai_outage_requeue_cas_corruption_reindex_and_audit() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");

    let instance = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let (client, _token) = setup_admin_client(&instance).await;
    let provider_id = create_provider(&client, &mock_llm, "RecoveryOpenAI").await;
    let account_id = create_imap_account(
        &client,
        &mock_imap,
        "ops@example.com",
        Some(&provider_id),
        &["INBOX"],
        false,
    )
    .await;

    // Inject LLM 503 outage before syncing 3 emails (1 with PDF attachment)
    mock_llm.set_global_chat_error(Some((503, r#"{"error":"LLM Down"}"#.to_string())));

    let pdf_bytes = pdf_digital(&[DIGITAL_PDF_SAMPLE_PAGE]);
    mock_imap.add_inbox_email(eml_multipart(
        "s1@example.com",
        "ops@example.com",
        "Outage Email 1 with PDF",
        "First email body during LLM outage.",
        None,
        None,
        &[EmlAttachment {
            filename: "invoice.pdf",
            content_type: "application/pdf",
            bytes: &pdf_bytes,
            content_id: None,
        }],
    ));
    mock_imap.add_inbox_email(eml_multipart(
        "s2@example.com",
        "ops@example.com",
        "Outage Email 2",
        "Second email body during LLM outage.",
        None,
        None,
        &[],
    ));
    mock_imap.add_inbox_email(eml_multipart(
        "s3@example.com",
        "ops@example.com",
        "Outage Email 3",
        &format!("Third email body: {TURKISH_SAMPLE_TEXT}"),
        None,
        None,
        &[],
    ));

    trigger_sync(&client, &account_id).await;
    wait_emails_with_status(&client, &account_id, 3, &["failed"]).await;

    let (dash_st, dash_failed) = client
        .get_json("/api/stats/dashboard")
        .await
        .expect("GET dashboard during outage");
    assert_eq!(dash_st, StatusCode::OK);
    let failed_jobs = json_i64(&dash_failed, &["failedAnalysisJobs"]).unwrap_or(0);
    let unprocessed = json_i64(&dash_failed, &["unprocessedCount"]).unwrap_or(0);
    assert!(
        failed_jobs >= 3 || unprocessed >= 3,
        "expected >= 3 failed/unprocessed in dashboard, got {dash_failed}"
    );

    // Restore LLM & requeue
    mock_llm.set_global_chat_error(None);
    let req_resp = client
        .post_json("/api/emails/requeue-pending", &json!({}))
        .await
        .expect("POST /api/emails/requeue-pending");
    assert_eq!(req_resp.status(), StatusCode::OK);

    wait_emails_with_status(&client, &account_id, 3, &["completed"]).await;

    let dash_recovered = poll_until(Duration::from_secs(20), Duration::from_millis(150), || async {
        let (st, val) = client.get_json("/api/stats/dashboard").await?;
        if st != StatusCode::OK {
            return Ok(None);
        }
        let emb = json_i64(&val, &["embeddingsCount"]).unwrap_or(0);
        let unproc = json_i64(&val, &["unprocessedCount"]).unwrap_or(0);
        let fail = json_i64(&val, &["failedAnalysisJobs"]).unwrap_or(0);
        if emb >= 3 && unproc == 0 && fail == 0 {
            Ok(Some(val))
        } else {
            Ok(None)
        }
    })
    .await
    .expect("dashboard should reflect embeddingsCount >= 3 and 0 failed/unprocessed");
    assert!(json_i64(&dash_recovered, &["embeddingsCount"]).unwrap_or(0) >= 3);

    // Query persisted rag_chunks rows in SQLite and verify Turkish text & Unicode NFC normalization
    let rag_texts: Vec<String> = poll_until(Duration::from_secs(10), Duration::from_millis(100), || async {
        let conn = instance.open_sqlite_readonly()?;
        let mut stmt = conn.prepare("SELECT content_text FROM rag_chunks")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        let texts: Vec<String> = rows.collect::<Result<Vec<_>, _>>()?;
        if texts.len() >= 3 {
            Ok(Some(texts))
        } else {
            Ok(None)
        }
    })
    .await
    .expect("expected >= 3 rag_chunks rows in SQLite");
    assert!(
        rag_texts
            .iter()
            .any(|t| t.contains("İstanbul") && t.contains("ğüşıöç")),
        "expected Turkish sample text persisted in rag_chunks, got: {rag_texts:?}"
    );
    for text in &rag_texts {
        assert!(
            is_nfc(text),
            "expected Unicode NFC normalized rag_chunks.content_text, got: {text:?}"
        );
    }

    // Delete 1 CAS blob file from disk and verify storage-integrity detects degradation
    let storage_key: String = poll_until(Duration::from_secs(10), Duration::from_millis(100), || async {
        let conn = instance.open_sqlite_readonly()?;
        let mut stmt = conn.prepare("SELECT storage_key FROM cas_blobs LIMIT 1")?;
        let mut rows = stmt.query([])?;
        if let Some(row) = rows.next()? {
            let key: String = row.get(0)?;
            Ok(Some(key))
        } else {
            Ok(None)
        }
    })
    .await
    .expect("cas_blobs row should exist");

    let blob_path = instance.data_dir().join("storage").join(&storage_key);
    assert!(blob_path.is_file(), "expected CAS blob at {blob_path:?}");
    std::fs::remove_file(&blob_path).expect("delete CAS blob file");

    let (int_st, int_val) = client
        .get_json("/api/audit/storage-integrity")
        .await
        .expect("GET /api/audit/storage-integrity");
    assert_eq!(int_st, StatusCode::OK);
    assert_eq!(json_str(&int_val, &["status"]), Some("degraded"));
    assert!(json_i64(&int_val, &["totalCasBlobs"]).unwrap_or(0) >= 1);
    assert!(json_i64(&int_val, &["missingBlobFiles"]).unwrap_or(0) >= 1);

    // Atomic reindex clears transactional emails while preserving accounts/providers/rules
    let reindex_resp = client
        .post_json("/api/emails/reindex", &json!({}))
        .await
        .expect("POST /api/emails/reindex");
    assert_eq!(reindex_resp.status(), StatusCode::OK);

    let (e_st, e_val) = client
        .get_json(&format!("/api/emails?accountId={account_id}"))
        .await
        .expect("GET emails after reindex");
    assert_eq!(e_st, StatusCode::OK);
    assert!(
        extract_emails_list(&e_val).is_empty(),
        "expected emails cleared after reindex"
    );

    let (a_st, a_val) = client.get_json("/api/accounts").await.expect("GET accounts");
    assert_eq!(a_st, StatusCode::OK);
    let a_arr = a_val
        .as_array()
        .or_else(|| json_array(&a_val, &["accounts", "items"]));
    assert!(a_arr
        .map(|arr| arr.iter().any(|a| json_str(a, &["id"]) == Some(account_id.as_str())))
        .unwrap_or(false));

    let (p_st, p_val) = client
        .get_json("/api/providers")
        .await
        .expect("GET providers");
    assert_eq!(p_st, StatusCode::OK);
    let p_arr = p_val
        .as_array()
        .or_else(|| json_array(&p_val, &["providers", "items"]));
    assert!(p_arr
        .map(|arr| arr.iter().any(|p| json_str(p, &["id"]) == Some(provider_id.as_str())))
        .unwrap_or(false));

    let (aud_st, aud_val) = client
        .get_json("/api/audit/logs?limit=50")
        .await
        .expect("GET audit logs");
    assert_eq!(aud_st, StatusCode::OK);
    let logs = json_array(&aud_val, &["logs"]).expect("audit logs array");
    assert!(
        logs.iter().any(|l| {
            let action = json_str(l, &["action"]).unwrap_or("").to_ascii_lowercase();
            action.contains("reindex") || action.contains("requeue")
        }),
        "expected reindex or requeue audit log entry in {logs:?}"
    );

    // Re-sync cleanly re-ingests all 3 emails
    trigger_sync(&client, &account_id).await;
    let resynced = wait_emails_with_status(&client, &account_id, 3, &["completed"]).await;
    assert_eq!(resynced.len(), 3);

    mock_imap.shutdown().await;
    mock_llm.shutdown().await;
}
