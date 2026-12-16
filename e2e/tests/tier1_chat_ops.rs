use std::io::{Cursor, Read as _};
use std::time::Duration;

use axiom_e2e::fixtures::{eml_multipart, EmlAttachment, TURKISH_SAMPLE_TEXT};
use axiom_e2e::harness::{
    json_array, json_bool, json_i64, json_str, poll_until, ApiClient, AxiomInstance,
    AxiomLaunchConfig, SseEvent,
};
use axiom_e2e::mocks::imap_smtp::MockImapSmtpServer;
use axiom_e2e::mocks::llm::{MockLlmServer, MockToolCall, ScriptedChatTurn};
use axiom_e2e::mocks::telegram_webhook::MockTelegramWebhookServer;
use calamine::{open_workbook_from_rs, Data, Reader, Xlsx};
use chrono::{Duration as ChronoDuration, Timelike, Utc};
use lopdf::Document as PdfDocument;
use quick_xml::events::Event as XmlEvent;
use quick_xml::Reader as XmlReader;
use reqwest::StatusCode;
use serde_json::{json, Value};
use zip::ZipArchive;

// ── Shared Opaque-Box Helpers ────────────────────────────────────────────────────────────────────

async fn boot_admin_with_env(extra_env: Vec<(&str, String)>) -> (AxiomInstance, ApiClient) {
    let mut cfg = AxiomLaunchConfig::default();
    for (k, v) in extra_env {
        cfg = cfg.with_env(k, v);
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

async fn boot_admin_env() -> (AxiomInstance, ApiClient) {
    boot_admin_with_env(Vec::new()).await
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
        "embeddingModel": "bge-m3",
        "isDefault": is_default,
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

async fn create_imap_account_with_folders(
    client: &ApiClient,
    mock_imap: &MockImapSmtpServer,
    email: &str,
    provider_id: Option<&str>,
    folders: &[&str],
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
        "selectedFolders": folders,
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

async fn create_imap_account(
    client: &ApiClient,
    mock_imap: &MockImapSmtpServer,
    email: &str,
    provider_id: Option<&str>,
) -> String {
    create_imap_account_with_folders(client, mock_imap, email, provider_id, &["INBOX"]).await
}

async fn trigger_sync_and_wait_settled(
    client: &ApiClient,
    account_id: &str,
    expected_count: usize,
) -> Vec<Value> {
    let sync_resp = client
        .post_json(&format!("/api/accounts/{account_id}/sync"), &json!({}))
        .await
        .expect("POST /api/accounts/{id}/sync");
    let sync_status = sync_resp.status();
    let sync_body = sync_resp.text().await.unwrap_or_default();
    assert!(
        sync_status.is_success(),
        "POST /api/accounts/{account_id}/sync failed ({sync_status}): {sync_body}"
    );

    poll_until(
        Duration::from_secs(15),
        Duration::from_millis(100),
        || async {
            let (status, val) = client
                .get_json(&format!("/api/emails?accountId={account_id}&limit=50"))
                .await?;
            if !status.is_success() {
                return Ok(None);
            }
            let list = json_array(&val, &["emails"])
                .cloned()
                .or_else(|| val.as_array().cloned())
                .unwrap_or_default();
            if list.len() < expected_count {
                return Ok(None);
            }
            let all_settled = list.iter().all(|e| {
                matches!(
                    json_str(e, &["analysisStatus", "analysis_status"]),
                    Some("completed" | "failed" | "skipped")
                )
            });
            if all_settled {
                Ok(Some(list))
            } else {
                Ok(None)
            }
        },
    )
    .await
    .expect("timed out waiting for synced & settled emails")
}

async fn wait_rag_chunks_at_least(instance: &AxiomInstance, min_chunks: i64) {
    poll_until(Duration::from_secs(15), Duration::from_millis(100), || async {
        let conn = instance.open_sqlite_readonly()?;
        let cnt: i64 = conn.query_row("SELECT COUNT(*) FROM rag_chunks", [], |r| r.get(0))?;
        Ok(if cnt >= min_chunks { Some(()) } else { None })
    })
    .await
    .expect("timed out waiting for rag_chunks");
}

async fn create_chat_session(
    client: &ApiClient,
    title: &str,
    account_scope_id: Option<&str>,
) -> String {
    let mut body = json!({ "title": title });
    if let Some(scope_id) = account_scope_id {
        body["accountScopeId"] = Value::String(scope_id.to_string());
    }
    let resp = client
        .post_json("/api/chat", &body)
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

async fn send_chat_message(client: &ApiClient, session_id: &str, question: &str) -> (String, String) {
    let resp = client
        .post_json(
            &format!("/api/chat/{session_id}/message"),
            &json!({ "question": question }),
        )
        .await
        .expect("POST /api/chat/{id}/message");
    let status = resp.status();
    let text = resp.text().await.expect("chat message response body");
    assert!(
        status.is_success(),
        "POST /api/chat/{session_id}/message failed ({status}): {text}"
    );
    let val: Value = serde_json::from_str(&text).expect("chat message response json");
    let user_msg_id = json_str(&val, &["userMsgId", "user_msg_id"])
        .expect("userMsgId")
        .to_string();
    let assistant_msg_id = json_str(&val, &["assistantMsgId", "assistant_msg_id"])
        .expect("assistantMsgId")
        .to_string();
    (user_msg_id, assistant_msg_id)
}

fn sse_event_json(ev: &SseEvent) -> Option<Value> {
    if let Some(v) = ev.as_json() {
        return Some(v.clone());
    }
    if let SseEvent::Unknown { data, .. } = ev {
        return serde_json::from_str::<Value>(data).ok();
    }
    None
}

async fn create_telegram_channel(
    client: &ApiClient,
    name: &str,
    bot_token: &str,
    authorized_chat_ids: &[&str],
) -> String {
    let primary_chat_id = authorized_chat_ids.first().copied().unwrap_or_default();
    let payload = json!({
        "kind": "telegram",
        "name": name,
        "config": {
            "botToken": bot_token,
            "chatId": primary_chat_id,
            "authorizedChatIds": authorized_chat_ids,
        },
        "isEnabled": true,
    });
    let resp = client
        .post_json("/api/channels", &payload)
        .await
        .expect("POST /api/channels");
    let status = resp.status();
    let text = resp.text().await.expect("channel body");
    assert_eq!(
        status,
        StatusCode::CREATED,
        "POST /api/channels failed ({status}): {text}"
    );
    let val: Value = serde_json::from_str(&text).expect("channel json");
    json_str(&val, &["id"]).expect("channel id").to_string()
}

async fn set_quiet_hours_outside_current_utc(client: &ApiClient) {
    let h = Utc::now().hour() as u8;
    let qh_start = (h + 2) % 24;
    let qh_end = (h + 3) % 24;
    let resp = client
        .put_json(
            "/api/settings",
            &json!({
                "quietHoursStart": qh_start,
                "quietHoursEnd": qh_end,
            }),
        )
        .await
        .expect("PUT /api/settings");
    assert_eq!(resp.status(), StatusCode::OK);
}

fn eml_with_date(
    from: &str,
    to: &str,
    subject: &str,
    body: &str,
    days_ago: i64,
) -> Vec<u8> {
    let base = String::from_utf8(eml_multipart(from, to, subject, body, None, None, &[]))
        .expect("eml utf8");
    let target_date = (Utc::now() - ChronoDuration::days(days_ago)).to_rfc2822();
    base.replacen(
        "Date: Sat, 05 Dec 2026 12:00:00 +0000",
        &format!("Date: {target_date}"),
        1,
    )
    .into_bytes()
}

// ════════════════════════════════════════════════════════════════════════════════════════════════
// Feature #16: 18-Tool Agentic RAG Chat + SSE + MermaidSvg (6 Tests)
// ════════════════════════════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn t1_f16_01_chat_session_sse_think_citations_and_auto_title() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    let (instance, client) = boot_admin_env().await;

    let provider_id = create_provider(&client, &mock_llm, "ChatLLM", true).await;
    let account_id =
        create_imap_account(&client, &mock_imap, "chat@example.com", Some(&provider_id)).await;

    let eml = eml_multipart(
        "fatura@uni.edu.tr",
        "chat@example.com",
        "Fatura FAT-2026-0091",
        "İstanbul Üniversitesi Şubesi fatura tutarı FAT-2026-0091 onaylandı.",
        None,
        None,
        &[],
    );
    mock_imap.add_inbox_email(eml);
    let emails = trigger_sync_and_wait_settled(&client, &account_id, 1).await;
    let email_id = json_str(&emails[0], &["id"]).expect("email id").to_string();
    wait_rag_chunks_at_least(&instance, 1).await;

    mock_llm.clear_chat_turns();
    mock_llm.clear_recorded();
    mock_llm.push_chat_turns([
        ScriptedChatTurn {
            content: Some(
                "<think>Analyzing RAG context...</think>Found invoice FAT-2026-0091.".to_string(),
            ),
            ..Default::default()
        },
        ScriptedChatTurn {
            content: Some("Invoice Inquiry".to_string()),
            ..Default::default()
        },
    ]);

    let sid = create_chat_session(&client, "New Conversation", None).await;
    let (_user_msg_id, assistant_msg_id) =
        send_chat_message(&client, &sid, "Find my invoice FAT-2026-0091").await;

    let events = client
        .stream_chat_sse(&assistant_msg_id)
        .await
        .expect("stream chat SSE");

    assert!(
        events.iter().any(|ev| matches!(ev, SseEvent::Done(_))),
        "expected SSE Done event, got: {:?}",
        events
    );

    let mut assembled_text = String::new();
    let mut sse_thinking = String::new();
    let mut sse_citations: Vec<Value> = Vec::new();
    for ev in &events {
        if let Some(v) = sse_event_json(ev) {
            match ev {
                SseEvent::Chunk(_) => {
                    if let Some(s) = json_str(&v, &["text", "content", "delta", "token"]) {
                        assembled_text.push_str(s);
                    }
                }
                SseEvent::Done(_) => {
                    if let Some(s) = json_str(&v, &["text", "content"]) {
                        if assembled_text.is_empty() {
                            assembled_text = s.to_string();
                        }
                    }
                    if let Some(t) = json_str(&v, &["thinkingContent", "thinking_content", "think"])
                    {
                        sse_thinking.push_str(t);
                    }
                    if let Some(arr) = json_array(&v, &["citations"]) {
                        sse_citations.extend(arr.clone());
                    }
                }
                SseEvent::Unknown { event, .. } => {
                    if event == "think" {
                        if let Some(t) = json_str(&v, &["text", "content", "delta", "think"]) {
                            sse_thinking.push_str(t);
                        }
                    } else if event == "citations" {
                        if let Some(arr) = json_array(&v, &["citations"]) {
                            sse_citations.extend(arr.clone());
                        } else if let Some(arr) = v.as_array() {
                            sse_citations.extend(arr.clone());
                        }
                    }
                }
                _ => {}
            }
        }
    }

    assert!(
        assembled_text.contains("Found invoice FAT-2026-0091."),
        "expected answer text in SSE stream, got: {assembled_text:?}"
    );

    let chat_val = poll_until(Duration::from_secs(5), Duration::from_millis(100), || async {
        let (st, val) = client.get_json(&format!("/api/chat/{sid}")).await?;
        if st != StatusCode::OK {
            return Ok(None);
        }
        let msgs = json_array(&val, &["messages"]).cloned().unwrap_or_default();
        let done = msgs.iter().any(|m| {
            json_str(m, &["id"]) == Some(assistant_msg_id.as_str())
                && json_str(m, &["status"]) == Some("completed")
        });
        let session_obj = val.get("session").unwrap_or(&val);
        let title_updated = json_str(session_obj, &["title"])
            .is_some_and(|t| !t.trim().is_empty() && t != "New Conversation");
        if done && title_updated {
            Ok(Some(val))
        } else {
            Ok(None)
        }
    })
    .await
    .expect("chat session completed with auto-title update");

    let msgs = json_array(&chat_val, &["messages"]).expect("messages array");
    let assistant_msg = msgs
        .iter()
        .find(|m| json_str(m, &["id"]) == Some(assistant_msg_id.as_str()))
        .expect("assistant message");

    assert_eq!(json_str(assistant_msg, &["status"]), Some("completed"));
    let persisted_thinking = json_str(assistant_msg, &["thinkingContent", "thinking_content"])
        .unwrap_or("");
    assert!(
        persisted_thinking.contains("Analyzing RAG context...")
            || sse_thinking.contains("Analyzing RAG context..."),
        "expected preserved thinking content, persisted={persisted_thinking:?}, sse={sse_thinking:?}"
    );

    let citations = json_array(assistant_msg, &["citations"])
        .cloned()
        .filter(|c| !c.is_empty())
        .unwrap_or(sse_citations);
    assert!(
        !citations.is_empty(),
        "expected non-empty RAG citations on assistant message or SSE stream"
    );
    assert!(
        citations
            .iter()
            .any(|c| json_str(c, &["emailId", "email_id"]) == Some(email_id.as_str())),
        "expected citations to reference synced email {email_id}, got: {citations:?}"
    );

    assert!(
        mock_llm.chat_call_count() >= 2,
        "expected >= 2 LLM calls (chat response + auto-title), got {}",
        mock_llm.chat_call_count()
    );
    let session_obj = chat_val.get("session").unwrap_or(&chat_val);
    let title = json_str(session_obj, &["title"]).unwrap_or("");
    assert!(
        !title.is_empty(),
        "expected non-empty chat session title in {chat_val}"
    );
    assert_ne!(
        title, "New Conversation",
        "expected auto-title to update default title"
    );

    mock_imap.shutdown().await;
    mock_llm.shutdown().await;
}

#[tokio::test]
async fn t1_f16_02_multi_turn_openai_tool_calls_search_create_action_reminder() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    let (instance, client) = boot_admin_env().await;

    let provider_id = create_provider(&client, &mock_llm, "ToolLLM", true).await;
    let account_id =
        create_imap_account(&client, &mock_imap, "tools@example.com", Some(&provider_id)).await;

    let eml = eml_multipart(
        "cfo@example.com",
        "tools@example.com",
        "Q4 Budget Review",
        "Please approve the Q4 budget proposal before Friday.",
        None,
        None,
        &[],
    );
    mock_imap.add_inbox_email(eml);
    let emails = trigger_sync_and_wait_settled(&client, &account_id, 1).await;
    let email_id = json_str(&emails[0], &["id"]).expect("email id").to_string();
    wait_rag_chunks_at_least(&instance, 1).await;

    mock_llm.clear_chat_turns();
    mock_llm.clear_recorded();
    mock_llm.push_chat_turns([
        ScriptedChatTurn {
            content: Some("<think>Searching emails</think>".to_string()),
            tool_calls: vec![MockToolCall {
                id: "tc1".to_string(),
                name: "search_emails".to_string(),
                arguments_json: r#"{"query":"budget","limit":5}"#.to_string(),
            }],
            ..Default::default()
        },
        ScriptedChatTurn {
            tool_calls: vec![
                MockToolCall {
                    id: "tc2".to_string(),
                    name: "create_action".to_string(),
                    arguments_json: format!(
                        r#"{{"task":"Approve Q4 budget","deadline":"2026-12-20T10:00:00Z","email_id":"{email_id}"}}"#
                    ),
                },
                MockToolCall {
                    id: "tc3".to_string(),
                    name: "set_reminder".to_string(),
                    arguments_json: format!(
                        r#"{{"email_id":"{email_id}","deadline":"2026-12-19T10:00:00Z"}}"#
                    ),
                },
            ],
            ..Default::default()
        },
        ScriptedChatTurn {
            content: Some("Created action and reminder.".to_string()),
            ..Default::default()
        },
    ]);

    let sid = create_chat_session(&client, "Tool Calling Session", None).await;
    let (_uid, aid) = send_chat_message(
        &client,
        &sid,
        "Search budget emails and create an action and reminder",
    )
    .await;

    let events = client
        .stream_chat_sse(&aid)
        .await
        .expect("stream tool SSE");

    let mut started_tools = Vec::new();
    let mut finished_tools = Vec::new();
    let mut saw_done = false;
    for ev in &events {
        match ev {
            SseEvent::ToolCallStart(v) => {
                if let Some(name) = json_str(v, &["name", "tool", "toolName"]) {
                    started_tools.push(name.to_string());
                }
            }
            SseEvent::ToolCallResult(v) => {
                if let Some(name) = json_str(v, &["name", "tool", "toolName"]) {
                    finished_tools.push(name.to_string());
                }
            }
            SseEvent::Done(_) => saw_done = true,
            _ => {}
        }
    }
    assert!(saw_done, "expected Done event in SSE");
    for tool in ["search_emails", "create_action", "set_reminder"] {
        assert!(
            started_tools.iter().any(|t| t == tool),
            "missing ToolCallStart for {tool}: {started_tools:?}"
        );
        assert!(
            finished_tools.iter().any(|t| t == tool),
            "missing ToolCallResult for {tool}: {finished_tools:?}"
        );
    }

    let (act_st, act_val) = client
        .get_json("/api/actions")
        .await
        .expect("GET /api/actions");
    assert_eq!(act_st, StatusCode::OK);
    let actions = act_val
        .as_array()
        .or_else(|| json_array(&act_val, &["actions", "items"]))
        .expect("actions array");
    assert!(
        actions
            .iter()
            .any(|a| json_str(a, &["title"]) == Some("Approve Q4 budget")),
        "expected 'Approve Q4 budget' in /api/actions: {actions:?}"
    );

    {
        let conn = instance.open_sqlite_readonly().expect("readonly sqlite");
        let reminder_cnt: i64 = conn
            .query_row("SELECT COUNT(*) FROM sla_reminders", [], |r| r.get(0))
            .expect("query sla_reminders");
        assert!(
            reminder_cnt >= 1,
            "expected set_reminder to insert into sla_reminders"
        );
    }

    let (chat_st, chat_val) = client
        .get_json(&format!("/api/chat/{sid}"))
        .await
        .expect("GET /api/chat/{sid}");
    assert_eq!(chat_st, StatusCode::OK);
    let msgs = json_array(&chat_val, &["messages"]).expect("messages");
    let asst = msgs
        .iter()
        .find(|m| json_str(m, &["id"]) == Some(aid.as_str()))
        .expect("assistant msg");
    let thinking = json_str(asst, &["thinkingContent", "thinking_content"]).unwrap_or("");
    assert!(
        thinking.contains("Searching emails"),
        "expected turn-1 <think> preserved across tool turns, got: {thinking:?}"
    );

    mock_imap.shutdown().await;
    mock_llm.shutdown().await;
}

#[tokio::test]
async fn t1_f16_03_xml_fallback_tool_execution_archives_email() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    let (_instance, client) = boot_admin_env().await;

    let provider_id = create_provider(&client, &mock_llm, "XmlToolLLM", true).await;
    let account_id =
        create_imap_account(&client, &mock_imap, "xml@example.com", Some(&provider_id)).await;

    let eml = eml_multipart(
        "news@example.com",
        "xml@example.com",
        "Weekly Digest",
        "Archive me via XML tool fallback.",
        None,
        None,
        &[],
    );
    mock_imap.add_inbox_email(eml);
    let emails = trigger_sync_and_wait_settled(&client, &account_id, 1).await;
    let email_id = json_str(&emails[0], &["id"]).expect("email id").to_string();

    mock_llm.clear_chat_turns();
    mock_llm.clear_recorded();
    mock_llm.push_chat_turns([
        ScriptedChatTurn {
            content: Some(format!(
                "<archive_email>{{\"email_id\":\"{email_id}\"}}</archive_email>"
            )),
            tool_calls: Vec::new(),
            ..Default::default()
        },
        ScriptedChatTurn {
            content: Some("Archived the email.".to_string()),
            ..Default::default()
        },
    ]);

    let sid = create_chat_session(&client, "XML Fallback Session", None).await;
    let (_uid, aid) = send_chat_message(&client, &sid, "Archive that email").await;
    let events = client.stream_chat_sse(&aid).await.expect("stream SSE");
    assert!(
        events.iter().any(|ev| matches!(ev, SseEvent::Done(_))),
        "expected Done event"
    );
    assert!(
        mock_llm.chat_call_count() >= 2,
        "expected >= 2 LLM turns for XML tool execution + final response"
    );

    let (em_st, em_val) = client
        .get_json(&format!("/api/emails/{email_id}"))
        .await
        .expect("GET /api/emails/{id}");
    assert_eq!(em_st, StatusCode::OK);
    assert_eq!(
        json_bool(&em_val, &["isArchived", "is_archived"]),
        Some(true),
        "expected email {email_id} to be archived via XML tool fallback: {em_val}"
    );

    mock_imap.shutdown().await;
    mock_llm.shutdown().await;
}

#[tokio::test]
async fn t1_f16_04_slash_system_commands_intercepted_without_llm() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let (_instance, client) = boot_admin_env().await;

    create_provider(&client, &mock_llm, "SysCmdLLM", true).await;
    mock_llm.set_global_chat_error(Some((500, "LLM must not be called for /system".to_string())));
    mock_llm.clear_recorded();

    let sid = create_chat_session(&client, "System Commands", None).await;
    let mut assistant_ids = Vec::new();
    for cmd in ["/system aiindexinfo", "/system appinfo", "/system aiinfo"] {
        let (_uid, aid) = send_chat_message(&client, &sid, cmd).await;
        let events = client.stream_chat_sse(&aid).await.expect("stream /system SSE");
        assert!(
            events.iter().any(|ev| matches!(ev, SseEvent::Done(_))),
            "expected Done event for {cmd}"
        );
        assistant_ids.push(aid);
    }

    assert_eq!(
        mock_llm.chat_call_count(),
        0,
        "/system commands must be intercepted without calling MockLlmServer"
    );

    let (st, chat_val) = client
        .get_json(&format!("/api/chat/{sid}"))
        .await
        .expect("GET /api/chat/{sid}");
    assert_eq!(st, StatusCode::OK);
    let msgs = json_array(&chat_val, &["messages"]).expect("messages");
    for aid in assistant_ids {
        let m = msgs
            .iter()
            .find(|m| json_str(m, &["id"]) == Some(aid.as_str()))
            .expect("persisted /system assistant message");
        assert_eq!(json_str(m, &["status"]), Some("completed"));
        assert!(
            !json_str(m, &["content"]).unwrap_or("").trim().is_empty(),
            "expected non-empty /system response content"
        );
    }

    mock_llm.shutdown().await;
}

#[tokio::test]
async fn t1_f16_05_message_pin_edit_regenerate_truncate_and_search() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let (_instance, client) = boot_admin_env().await;
    create_provider(&client, &mock_llm, "CrudChatLLM", true).await;

    mock_llm.push_chat_turns([
        ScriptedChatTurn {
            content: Some("Answer 1".to_string()),
            ..Default::default()
        },
        ScriptedChatTurn {
            content: Some("Answer 2 (edited)".to_string()),
            ..Default::default()
        },
        ScriptedChatTurn {
            content: Some("Answer 3 (regen)".to_string()),
            ..Default::default()
        },
    ]);

    let sid = create_chat_session(&client, "Edit Pin Regen", None).await;
    let (user_msg_id, asst1_id) = send_chat_message(&client, &sid, "Q1 alpha").await;
    let _ = client.stream_chat_sse(&asst1_id).await.expect("SSE 1");

    let pin_resp = client
        .post_json(&format!("/api/chat/{sid}/message/{asst1_id}/pin"), &json!({}))
        .await
        .expect("POST pin");
    assert_eq!(pin_resp.status(), StatusCode::OK);
    let pin_val: Value = pin_resp.json().await.expect("pin json");
    assert_eq!(json_bool(&pin_val, &["isPinned", "is_pinned"]), Some(true));

    let edit_resp = client
        .post_json(
            &format!("/api/chat/{sid}/message/{user_msg_id}/edit"),
            &json!({ "content": "Q1_v2 beta" }),
        )
        .await
        .expect("POST edit");
    assert!(
        edit_resp.status().is_success(),
        "edit failed: {}",
        edit_resp.status()
    );
    let edit_val: Value = edit_resp.json().await.expect("edit json");
    let asst2_id = json_str(&edit_val, &["assistantMsgId", "assistant_msg_id"])
        .expect("asst2_id")
        .to_string();
    let events2 = client.stream_chat_sse(&asst2_id).await.expect("SSE 2");
    assert!(
        events2.iter().any(|ev| {
            sse_event_json(ev)
                .and_then(|v| {
                    json_str(&v, &["text", "content", "delta", "token"])
                        .map(|s| s.contains("Answer 2 (edited)"))
                })
                .unwrap_or(false)
        }),
        "expected edited answer 'Answer 2 (edited)' in SSE stream: {events2:?}"
    );

    let regen_resp = client
        .post_json(
            &format!("/api/chat/{sid}/message/{asst2_id}/regenerate"),
            &json!({}),
        )
        .await
        .expect("POST regenerate");
    assert!(regen_resp.status().is_success());
    let regen_val: Value = regen_resp.json().await.expect("regen json");
    let asst3_id = json_str(&regen_val, &["assistantMsgId", "assistant_msg_id"])
        .expect("asst3_id")
        .to_string();
    let events3 = client.stream_chat_sse(&asst3_id).await.expect("SSE 3");
    assert!(events3.iter().any(|ev| {
        sse_event_json(ev)
            .and_then(|v| {
                json_str(&v, &["text", "content", "delta", "token"])
                    .map(|s| s.contains("Answer 3 (regen)"))
            })
            .unwrap_or(false)
    }));

    let (srch_st, srch_val) = client
        .get_json("/api/chat/search?q=Q1_v2")
        .await
        .expect("GET /api/chat/search");
    assert_eq!(srch_st, StatusCode::OK);
    let hits = srch_val
        .as_array()
        .or_else(|| json_array(&srch_val, &["results", "sessions"]))
        .expect("search results array");
    assert!(
        hits.iter()
            .any(|h| json_str(h, &["sessionId", "session_id", "id"]) == Some(sid.as_str())),
        "expected /api/chat/search to find session {sid}: {hits:?}"
    );

    let trunc_resp = client
        .post_json(&format!("/api/chat/{sid}/truncate"), &json!({ "fromIndex": 1 }))
        .await
        .expect("POST truncate");
    assert_eq!(trunc_resp.status(), StatusCode::OK);
    let trunc_val: Value = trunc_resp.json().await.expect("truncate json");
    assert_eq!(json_bool(&trunc_val, &["success"]), Some(true));
    assert!(
        json_i64(&trunc_val, &["deleted"]).unwrap_or(0) >= 1,
        "expected >= 1 truncated message: {trunc_val}"
    );

    let (get_st, chat_val) = client
        .get_json(&format!("/api/chat/{sid}"))
        .await
        .expect("GET /api/chat/{sid}");
    assert_eq!(get_st, StatusCode::OK);
    let remaining = json_array(&chat_val, &["messages"]).expect("messages");
    assert_eq!(remaining.len(), 1, "expected only index 0 remaining: {remaining:?}");
    assert_eq!(json_str(&remaining[0], &["content"]), Some("Q1_v2 beta"));

    mock_llm.shutdown().await;
}

#[tokio::test]
async fn t1_f16_06_stop_mid_stream_aborts_cleanly() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let (_instance, client) = boot_admin_env().await;
    create_provider(&client, &mock_llm, "StopLLM", true).await;

    mock_llm.push_chat_turn(ScriptedChatTurn {
        content: Some("token ".repeat(40)),
        chunk_delay_ms: 80,
        ..Default::default()
    });

    let sid = create_chat_session(&client, "Stop Stream", None).await;
    let (_uid, aid) = send_chat_message(&client, &sid, "Stream slowly").await;

    let mut sse = client
        .open_chat_sse_stream(&aid)
        .await
        .expect("open SSE stream");
    assert!(sse.status().is_success());

    let mut saw_chunk = false;
    let first_chunk_deadline = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(ev) = sse.next_event().await? {
            if matches!(ev, SseEvent::Chunk(_))
                || matches!(&ev, SseEvent::Unknown { event, .. } if event == "think")
            {
                saw_chunk = true;
                break;
            }
        }
        Ok::<(), anyhow::Error>(())
    })
    .await;
    assert!(first_chunk_deadline.is_ok() && saw_chunk, "expected initial SSE chunk");

    let stop_resp = client
        .post_json(&format!("/api/chat/{sid}/message/{aid}/stop"), &json!({}))
        .await
        .expect("POST stop");
    assert_eq!(stop_resp.status(), StatusCode::OK);
    let stop_val: Value = stop_resp.json().await.expect("stop json");
    assert_eq!(json_bool(&stop_val, &["success"]), Some(true));

    let drain_res = tokio::time::timeout(Duration::from_secs(2), sse.collect_all()).await;
    assert!(
        drain_res.is_ok(),
        "SSE stream did not terminate promptly after /stop"
    );

    let final_status = poll_until(Duration::from_secs(5), Duration::from_millis(50), || async {
        let (st, val) = client.get_json(&format!("/api/chat/{sid}")).await?;
        if st != StatusCode::OK {
            return Ok(None);
        }
        let msgs = json_array(&val, &["messages"]).cloned().unwrap_or_default();
        let status = msgs
            .iter()
            .find(|m| json_str(m, &["id"]) == Some(aid.as_str()))
            .and_then(|m| json_str(m, &["status"]))
            .unwrap_or("generating")
            .to_string();
        if status != "generating" {
            Ok(Some(status))
        } else {
            Ok(None)
        }
    })
    .await
    .expect("assistant message stuck in generating after /stop");

    assert!(
        matches!(final_status.as_str(), "cancelled" | "completed"),
        "unexpected post-stop status: {final_status}"
    );

    mock_llm.shutdown().await;
}

// ════════════════════════════════════════════════════════════════════════════════════════════════
// Feature #17: Pure-Rust Multi-Format Exports (5 Tests)
// ════════════════════════════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn t1_f17_01_chat_export_turkish_utf8_pdf() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let (_instance, client) = boot_admin_env().await;
    create_provider(&client, &mock_llm, "PdfLLM", true).await;

    mock_llm.push_chat_turn(ScriptedChatTurn {
        content: Some(TURKISH_SAMPLE_TEXT.to_string()),
        ..Default::default()
    });

    let sid = create_chat_session(&client, "Türkçe PDF Raporu", None).await;
    let (_uid, aid) = send_chat_message(&client, &sid, "Türkçe özet oluştur").await;
    let _ = client.stream_chat_sse(&aid).await.expect("stream SSE");

    let (status, headers, bytes) = client
        .get_bytes(&format!("/api/chat/{sid}/export/pdf"))
        .await
        .expect("GET export/pdf");
    assert_eq!(status, StatusCode::OK);

    let ct = headers
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(ct.contains("application/pdf"), "unexpected Content-Type: {ct}");

    let cd = headers
        .get(reqwest::header::CONTENT_DISPOSITION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        cd.contains("attachment") && cd.contains(".pdf"),
        "unexpected Content-Disposition: {cd}"
    );

    assert!(bytes.len() > 1024, "expected PDF > 1KB, got {}", bytes.len());
    assert!(bytes.starts_with(b"%PDF-1."), "missing %PDF-1. header");
    assert!(
        String::from_utf8_lossy(&bytes).trim_end().ends_with("%%EOF"),
        "missing %%EOF trailer"
    );

    let doc = PdfDocument::load_mem(&bytes).expect("valid PDF structure via lopdf");
    assert!(!doc.get_pages().is_empty(), "PDF must have >= 1 page");
    let has_embedded_font = doc.objects.values().any(|obj| {
        obj.as_dict().is_ok_and(|d| {
            d.has(b"FontDescriptor")
                || d.has(b"FontFile2")
                || d.has(b"ToUnicode")
                || d.get(b"Subtype")
                    .and_then(|s| s.as_name())
                    .is_ok_and(|n| n == b"Type0" || n == b"CIDFontType2")
        })
    });
    assert!(
        has_embedded_font,
        "PDF export must embed UTF-8 font descriptor / ToUnicode CMap"
    );

    mock_llm.shutdown().await;
}

#[tokio::test]
async fn t1_f17_02_chat_export_docx_and_report_multisheet_xlsx() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    let (_instance, client) = boot_admin_env().await;

    let provider_id = create_provider(&client, &mock_llm, "OfficeLLM", true).await;
    let account_id =
        create_imap_account(&client, &mock_imap, "office@example.com", Some(&provider_id)).await;

    mock_llm.set_default_analysis_json(
        json!({
            "classification": "actionable",
            "priority": "high",
            "sentiment": "neutral",
            "summary": TURKISH_SAMPLE_TEXT,
            "actionItems": [{ "task": TURKISH_SAMPLE_TEXT, "deadline": "2026-12-20" }]
        })
        .to_string(),
    );

    let eml = eml_multipart(
        "cagri@sirket.com.tr",
        "office@example.com",
        TURKISH_SAMPLE_TEXT,
        TURKISH_SAMPLE_TEXT,
        None,
        None,
        &[],
    );
    mock_imap.add_inbox_email(eml);
    trigger_sync_and_wait_settled(&client, &account_id, 1).await;

    mock_llm.clear_chat_turns();
    mock_llm.push_chat_turn(ScriptedChatTurn {
        content: Some(TURKISH_SAMPLE_TEXT.to_string()),
        ..Default::default()
    });
    let sid = create_chat_session(&client, "Türkçe DOCX", None).await;
    let (_uid, aid) = send_chat_message(&client, &sid, "Türkçe DOCX oluştur").await;
    let _ = client.stream_chat_sse(&aid).await.expect("stream SSE");

    // (a) DOCX verification
    let (docx_st, _docx_hdr, docx_bytes) = client
        .get_bytes(&format!("/api/chat/{sid}/export/docx"))
        .await
        .expect("GET export/docx");
    assert_eq!(docx_st, StatusCode::OK);
    assert!(docx_bytes.starts_with(b"PK\x03\x04"), "DOCX must be a ZIP");

    let mut docx_zip = ZipArchive::new(Cursor::new(&docx_bytes)).expect("open DOCX zip");
    assert!(
        docx_zip.by_name("[Content_Types].xml").is_ok(),
        "DOCX missing [Content_Types].xml"
    );
    let mut doc_xml = String::new();
    docx_zip
        .by_name("word/document.xml")
        .expect("DOCX missing word/document.xml")
        .read_to_string(&mut doc_xml)
        .expect("read word/document.xml");

    let mut xml_reader = XmlReader::from_str(&doc_xml);
    let mut extracted = String::new();
    let mut buf = Vec::new();
    loop {
        match xml_reader.read_event_into(&mut buf) {
            Ok(XmlEvent::Text(e)) => {
                extracted.push_str(&e.unescape().expect("unescape DOCX text"));
                extracted.push('\n');
            }
            Ok(XmlEvent::Eof) => break,
            Err(e) => panic!("DOCX XML parse error: {e}"),
            _ => {}
        }
        buf.clear();
    }
    assert!(
        extracted.contains(TURKISH_SAMPLE_TEXT),
        "expected TURKISH_SAMPLE_TEXT in DOCX word/document.xml, got: {extracted}"
    );

    // (b) XLSX verification
    let (xlsx_st, _xlsx_hdr, xlsx_bytes) = client
        .get_bytes("/api/reports/export?scope=emails&format=xlsx")
        .await
        .expect("GET reports/export xlsx");
    assert_eq!(xlsx_st, StatusCode::OK);
    assert!(xlsx_bytes.starts_with(b"PK\x03\x04"), "XLSX must be a ZIP");

    let mut xlsx_zip = ZipArchive::new(Cursor::new(&xlsx_bytes)).expect("open XLSX zip");
    assert!(
        xlsx_zip.by_name("xl/workbook.xml").is_ok(),
        "XLSX missing xl/workbook.xml"
    );
    assert!(
        xlsx_zip.by_name("xl/worksheets/sheet1.xml").is_ok(),
        "XLSX missing xl/worksheets/sheet1.xml"
    );

    let mut wb: Xlsx<_> = open_workbook_from_rs(Cursor::new(&xlsx_bytes)).expect("open XLSX");
    let sheets = wb.sheet_names();
    assert!(!sheets.is_empty(), "XLSX must have >= 1 sheet");
    let mut all_cells = String::new();
    for sheet_name in &sheets {
        let range = wb.worksheet_range(sheet_name).expect("read sheet range");
        for row in range.rows() {
            for cell in row {
                if let Data::String(s) = cell {
                    all_cells.push_str(s);
                    all_cells.push('\n');
                }
            }
        }
    }
    assert!(
        all_cells.contains(TURKISH_SAMPLE_TEXT),
        "expected TURKISH_SAMPLE_TEXT in XLSX cells, got: {all_cells}"
    );

    mock_imap.shutdown().await;
    mock_llm.shutdown().await;
}

#[tokio::test]
async fn t1_f17_03_chat_export_sanitized_html_and_gfm_markdown() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let (_instance, client) = boot_admin_env().await;
    create_provider(&client, &mock_llm, "HtmlMdLLM", true).await;

    mock_llm.push_chat_turn(ScriptedChatTurn {
        content: Some(
            "# Report\n\n| Col1 | Col2 |\n|---|---|\n| A | B |\n\n<script>alert(1)</script>Hello"
                .to_string(),
        ),
        ..Default::default()
    });

    let sid = create_chat_session(&client, "HTML and MD Export", None).await;
    let (_uid, aid) = send_chat_message(&client, &sid, "Render table").await;
    let _ = client.stream_chat_sse(&aid).await.expect("stream SSE");

    let (html_st, html_hdr, html_bytes) = client
        .get_bytes(&format!("/api/chat/{sid}/export/html"))
        .await
        .expect("GET export/html");
    assert_eq!(html_st, StatusCode::OK);
    let html_ct = html_hdr
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(html_ct.contains("text/html"), "unexpected HTML Content-Type: {html_ct}");
    let html_body = String::from_utf8(html_bytes).expect("utf8 html");
    let html_lower = html_body.to_ascii_lowercase();
    assert!(
        html_lower.contains("<!doctype html>"),
        "expected <!DOCTYPE html> in HTML export"
    );
    assert!(
        html_lower.contains("<h1>") && html_lower.contains("<table>"),
        "expected rendered <h1> and <table> in HTML export: {html_body}"
    );
    assert!(
        !html_lower.contains("<script"),
        "HTML export must strip <script> tags: {html_body}"
    );
    assert!(html_body.contains("Hello"), "expected surviving text in HTML");

    let (md_st, md_hdr, md_bytes) = client
        .get_bytes(&format!("/api/chat/{sid}/export/md"))
        .await
        .expect("GET export/md");
    assert_eq!(md_st, StatusCode::OK);
    let md_ct = md_hdr
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        md_ct.contains("text/markdown") || md_ct.contains("text/plain"),
        "unexpected MD Content-Type: {md_ct}"
    );
    let md_body = String::from_utf8(md_bytes).expect("utf8 md");
    assert!(md_body.contains("# Report"), "expected # Report in MD export");
    assert!(md_body.contains("| Col1 | Col2 |"), "expected table in MD export");

    mock_llm.shutdown().await;
}

#[tokio::test]
async fn t1_f17_04_report_export_formula_safe_csv_and_json() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    let (_instance, client) = boot_admin_env().await;

    let provider_id = create_provider(&client, &mock_llm, "CsvJsonLLM", true).await;
    let account_id =
        create_imap_account(&client, &mock_imap, "csv@example.com", Some(&provider_id)).await;

    mock_llm.set_default_analysis_json(
        json!({
            "classification": "actionable",
            "priority": "high",
            "sentiment": "neutral",
            "summary": "Formula check",
            "actionItems": [{ "task": "+1+1 follow up", "deadline": "2026-12-20" }]
        })
        .to_string(),
    );

    let eml = eml_multipart(
        "sender@example.com",
        "csv@example.com",
        "=CMD('calc')",
        "Payload check",
        None,
        None,
        &[],
    );
    mock_imap.add_inbox_email(eml);
    trigger_sync_and_wait_settled(&client, &account_id, 1).await;

    let (csv_act_st, csv_act_hdr, csv_act_bytes) = client
        .get_bytes("/api/reports/export?scope=actions&format=csv")
        .await
        .expect("GET actions CSV");
    assert_eq!(csv_act_st, StatusCode::OK);
    let csv_ct = csv_act_hdr
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(csv_ct.contains("text/csv"), "unexpected CSV Content-Type: {csv_ct}");
    let csv_act_text = String::from_utf8(csv_act_bytes).expect("utf8 csv");
    assert!(
        csv_act_text.lines().count() >= 2,
        "expected CSV header + >= 1 action row: {csv_act_text}"
    );
    assert!(
        csv_act_text.contains("'+1+1 follow up"),
        "expected formula-safe leading apostrophe on '+1+1 follow up': {csv_act_text}"
    );

    let (csv_em_st, _csv_em_hdr, csv_em_bytes) = client
        .get_bytes("/api/reports/export?scope=emails&format=csv")
        .await
        .expect("GET emails CSV");
    assert_eq!(csv_em_st, StatusCode::OK);
    let csv_em_text = String::from_utf8(csv_em_bytes).expect("utf8 email csv");
    assert!(
        csv_em_text.contains("'=CMD"),
        "expected formula-safe leading apostrophe on '=CMD': {csv_em_text}"
    );

    let (json_st, json_hdr, json_bytes) = client
        .get_bytes("/api/reports/export?scope=emails&format=json")
        .await
        .expect("GET emails JSON");
    assert_eq!(json_st, StatusCode::OK);
    let json_ct = json_hdr
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        json_ct.contains("application/json"),
        "unexpected JSON Content-Type: {json_ct}"
    );
    let parsed: Value = serde_json::from_slice(&json_bytes).expect("valid exported JSON");
    assert!(
        parsed.to_string().contains("=CMD('calc')"),
        "expected synced email in JSON report export: {parsed}"
    );

    mock_imap.shutdown().await;
    mock_llm.shutdown().await;
}

#[tokio::test]
async fn t1_f17_05_generate_document_tool_emits_document_ready_sse() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let (_instance, client) = boot_admin_env().await;
    create_provider(&client, &mock_llm, "DocToolLLM", true).await;

    mock_llm.push_chat_turns([
        ScriptedChatTurn {
            tool_calls: vec![MockToolCall {
                id: "gd1".to_string(),
                name: "generate_document".to_string(),
                arguments_json:
                    r##"{"title":"Q4 Summary","content":"# Q4\nAll good.","format":"pdf"}"##
                        .to_string(),
            }],
            ..Default::default()
        },
        ScriptedChatTurn {
            content: Some("Document generated.".to_string()),
            ..Default::default()
        },
    ]);

    let sid = create_chat_session(&client, "Doc Gen Tool", None).await;
    let (_uid, aid) = send_chat_message(&client, &sid, "Generate a Q4 Summary PDF").await;
    let events = client.stream_chat_sse(&aid).await.expect("stream SSE");

    assert!(
        events.iter().any(|ev| matches!(ev, SseEvent::Done(_))),
        "expected SSE Done event after generate_document tool: {events:?}"
    );

    let doc_payload = events
        .iter()
        .find_map(|ev| match ev {
            SseEvent::DocumentReady(v) => Some(v.clone()),
            SseEvent::Unknown { event, .. } if event == "document_ready" || event == "documentReady" => {
                sse_event_json(ev)
            }
            _ => None,
        })
        .expect("expected SSE document_ready event");

    assert_eq!(json_str(&doc_payload, &["title"]), Some("Q4 Summary"));
    assert_eq!(json_str(&doc_payload, &["format"]), Some("pdf"));

    if let Some(dl_url) = json_str(&doc_payload, &["url", "downloadUrl", "download_url"]) {
        let (dl_st, _hdr, dl_bytes) = client
            .get_bytes(dl_url)
            .await
            .expect("GET generated document");
        assert_eq!(dl_st, StatusCode::OK);
        assert!(dl_bytes.starts_with(b"%PDF-1."), "generated file must be PDF");
        let parsed_pdf = PdfDocument::load_mem(&dl_bytes).expect("valid generated PDF via lopdf");
        assert!(
            !parsed_pdf.get_pages().is_empty(),
            "generated PDF must have >= 1 page"
        );
    } else {
        let doc_content = json_str(&doc_payload, &["content"]).expect(
            "document_ready payload must include either url/downloadUrl/download_url or inline content",
        );
        assert!(
            doc_content.contains("# Q4") && doc_content.contains("All good."),
            "expected generated document content in document_ready payload, got: {doc_content:?}"
        );
    }

    mock_llm.shutdown().await;
}

// ════════════════════════════════════════════════════════════════════════════════════════════════
// Feature #18: Actions Hub & SlaReminderTask (5 Tests)
// ════════════════════════════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn t1_f18_01_list_and_filter_actions_by_kind_and_status_iso_dates() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    let (_instance, client) = boot_admin_env().await;

    let provider_id = create_provider(&client, &mock_llm, "ActionsLLM", true).await;
    let account_id = create_imap_account_with_folders(
        &client,
        &mock_imap,
        "me@example.com",
        Some(&provider_id),
        &["INBOX", "Sent"],
    )
    .await;

    mock_llm.push_chat_turn(ScriptedChatTurn {
        content: Some(
            json!({
                "classification": "actionable",
                "priority": "high",
                "sentiment": "neutral",
                "summary": "Inbound request",
                "actionItems": [{ "task": "Inbound Task", "deadline": "2026-12-10" }]
            })
            .to_string(),
        ),
        ..Default::default()
    });
    mock_imap.add_inbox_email(eml_multipart(
        "alice@example.com",
        "me@example.com",
        "Inbound Subject",
        "Please do Inbound Task",
        None,
        None,
        &[],
    ));
    trigger_sync_and_wait_settled(&client, &account_id, 1).await;

    mock_llm.push_chat_turn(ScriptedChatTurn {
        content: Some(
            json!({
                "classification": "informational",
                "priority": "medium",
                "sentiment": "neutral",
                "summary": "Sent accountability",
                "commitments": [{ "task": "Commit Task", "deadline": "2026-12-11" }],
                "followUps": [{ "task": "Followup Task", "deadline": "2026-12-12" }]
            })
            .to_string(),
        ),
        ..Default::default()
    });
    mock_imap.seed_email(
        "Sent",
        eml_multipart(
            "me@example.com",
            "bob@example.com",
            "Sent Subject",
            "I will send the contract; waiting for Bob sign-off.",
            None,
            None,
            &[],
        ),
        &["\\Seen"],
    );
    trigger_sync_and_wait_settled(&client, &account_id, 2).await;

    let (st, val) = client
        .get_json("/api/actions?kind=commitment&status=todo")
        .await
        .expect("GET /api/actions?kind=commitment&status=todo");
    assert_eq!(st, StatusCode::OK);
    let actions = val
        .as_array()
        .or_else(|| json_array(&val, &["actions", "items"]))
        .expect("actions array");

    assert!(
        actions
            .iter()
            .any(|a| json_str(a, &["title"]) == Some("Commit Task")),
        "expected 'Commit Task' in commitment actions: {actions:?}"
    );
    for item in actions {
        assert_eq!(json_str(item, &["kind"]), Some("commitment"));
        assert_eq!(json_str(item, &["status"]), Some("todo"));
        let title = json_str(item, &["title"]).unwrap_or("");
        assert_ne!(title, "Inbound Task");
        assert_ne!(title, "Followup Task");

        let deadline = json_str(item, &["deadlineAt", "deadline_at"]).unwrap_or("");
        assert!(
            deadline.contains("2026-12-"),
            "expected ISO deadlineAt, got: {deadline:?}"
        );
        let received = json_str(item, &["emailReceivedAt", "email_received_at"]).unwrap_or("");
        assert!(
            received.contains('T') && received.ends_with('Z'),
            "expected ISO-8601 UTC emailReceivedAt, got: {received:?}"
        );
        assert!(json_str(item, &["emailSubject", "email_subject"]).is_some());
        assert!(json_str(item, &["emailFrom", "email_from"]).is_some());
        assert!(item.get("emailTo").or_else(|| item.get("email_to")).is_some());
    }

    mock_imap.shutdown().await;
    mock_llm.shutdown().await;
}

#[tokio::test]
async fn t1_f18_02_patch_action_inline_edit_snooze_and_done() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    let (_instance, client) = boot_admin_env().await;

    let provider_id = create_provider(&client, &mock_llm, "PatchActLLM", true).await;
    let account_id =
        create_imap_account(&client, &mock_imap, "patchact@example.com", Some(&provider_id)).await;

    mock_llm.set_default_analysis_json(
        json!({
            "classification": "actionable",
            "priority": "high",
            "sentiment": "neutral",
            "summary": "Need action",
            "actionItems": [{ "task": "Initial Task", "deadline": "2026-12-15" }]
        })
        .to_string(),
    );
    mock_imap.add_inbox_email(eml_multipart(
        "alice@example.com",
        "patchact@example.com",
        "Action Seed",
        "Initial Task needed.",
        None,
        None,
        &[],
    ));
    trigger_sync_and_wait_settled(&client, &account_id, 1).await;

    let (act_st, list_val) = client.get_json("/api/actions").await.expect("GET actions");
    assert_eq!(act_st, StatusCode::OK);
    let actions = list_val
        .as_array()
        .or_else(|| json_array(&list_val, &["actions", "items"]))
        .expect("actions array");
    let a1_id = json_str(&actions[0], &["id"]).expect("action id").to_string();

    let snooze_resp = client
        .patch_json(
            &format!("/api/actions/{a1_id}"),
            &json!({
                "title": "Updated task",
                "status": "snoozed",
                "snoozeUntil": "2026-12-20T09:00:00Z"
            }),
        )
        .await
        .expect("PATCH snooze");
    assert_eq!(snooze_resp.status(), StatusCode::OK);

    let done_resp = client
        .patch_json(&format!("/api/actions/{a1_id}"), &json!({ "status": "done" }))
        .await
        .expect("PATCH done");
    assert_eq!(done_resp.status(), StatusCode::OK);

    let (done_st, done_list_val) = client
        .get_json("/api/actions?status=done")
        .await
        .expect("GET done actions");
    assert_eq!(done_st, StatusCode::OK);
    let done_list = done_list_val
        .as_array()
        .or_else(|| json_array(&done_list_val, &["actions", "items"]))
        .expect("done array");
    let item = done_list
        .iter()
        .find(|a| json_str(a, &["id"]) == Some(a1_id.as_str()))
        .expect("updated action in done list");
    assert_eq!(json_str(item, &["title"]), Some("Updated task"));
    assert_eq!(json_str(item, &["status"]), Some("done"));
    assert!(
        json_str(item, &["completedAt", "completed_at"]).is_some(),
        "expected completedAt populated when status=done: {item}"
    );

    mock_imap.shutdown().await;
    mock_llm.shutdown().await;
}

#[tokio::test]
async fn t1_f18_03_bulk_patch_and_bulk_delete_actions() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    let (_instance, client) = boot_admin_env().await;

    let provider_id = create_provider(&client, &mock_llm, "BulkActLLM", true).await;
    let account_id =
        create_imap_account(&client, &mock_imap, "bulkact@example.com", Some(&provider_id)).await;

    mock_llm.set_default_analysis_json(
        json!({
            "classification": "actionable",
            "priority": "high",
            "sentiment": "neutral",
            "summary": "Three tasks",
            "actionItems": [
                { "task": "Bulk 1", "deadline": "2026-12-15" },
                { "task": "Bulk 2", "deadline": "2026-12-16" },
                { "task": "Bulk 3", "deadline": "2026-12-17" }
            ]
        })
        .to_string(),
    );
    mock_imap.add_inbox_email(eml_multipart(
        "alice@example.com",
        "bulkact@example.com",
        "Three Tasks",
        "Do Bulk 1, Bulk 2, Bulk 3",
        None,
        None,
        &[],
    ));
    trigger_sync_and_wait_settled(&client, &account_id, 1).await;

    let (act_st, list_val) = client.get_json("/api/actions").await.expect("GET actions");
    assert_eq!(act_st, StatusCode::OK);
    let actions = list_val
        .as_array()
        .or_else(|| json_array(&list_val, &["actions", "items"]))
        .expect("actions array");
    assert_eq!(actions.len(), 3, "expected 3 seeded actions");

    let a1 = json_str(&actions[0], &["id"]).expect("a1").to_string();
    let a2 = json_str(&actions[1], &["id"]).expect("a2").to_string();
    let a3 = json_str(&actions[2], &["id"]).expect("a3").to_string();

    let patch_resp = client
        .patch_json(
            "/api/actions/bulk",
            &json!({ "ids": [a1, a2], "status": "done" }),
        )
        .await
        .expect("PATCH /api/actions/bulk");
    assert_eq!(patch_resp.status(), StatusCode::OK);
    let patch_val: Value = patch_resp.json().await.expect("bulk patch json");
    assert_eq!(json_bool(&patch_val, &["success"]), Some(true));
    assert_eq!(json_i64(&patch_val, &["count"]), Some(2));

    let del_resp = client
        .delete_json("/api/actions/bulk", &json!({ "ids": [a3] }))
        .await
        .expect("DELETE /api/actions/bulk");
    assert_eq!(del_resp.status(), StatusCode::OK);
    let del_val: Value = del_resp.json().await.expect("bulk delete json");
    assert_eq!(json_bool(&del_val, &["success"]), Some(true));
    assert_eq!(json_i64(&del_val, &["count"]), Some(1));

    let (get_st, after_val) = client.get_json("/api/actions").await.expect("GET actions");
    assert_eq!(get_st, StatusCode::OK);
    let after = after_val
        .as_array()
        .or_else(|| json_array(&after_val, &["actions", "items"]))
        .expect("after actions");
    assert_eq!(after.len(), 2, "expected a3 deleted: {after:?}");
    for id in [&a1, &a2] {
        let item = after
            .iter()
            .find(|a| json_str(a, &["id"]) == Some(id.as_str()))
            .expect("retained action");
        assert_eq!(json_str(item, &["status"]), Some("done"));
    }

    mock_imap.shutdown().await;
    mock_llm.shutdown().await;
}

#[tokio::test]
async fn t1_f18_04_post_action_sla_creates_persistent_reminder() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    let (instance, client) = boot_admin_env().await;

    let provider_id = create_provider(&client, &mock_llm, "SlaCreateLLM", true).await;
    let account_id =
        create_imap_account(&client, &mock_imap, "slac@example.com", Some(&provider_id)).await;

    mock_llm.set_default_analysis_json(
        json!({
            "classification": "actionable",
            "priority": "high",
            "sentiment": "neutral",
            "summary": "SLA seed",
            "actionItems": [{ "task": "Review SLA", "deadline": "2026-12-30" }]
        })
        .to_string(),
    );
    mock_imap.add_inbox_email(eml_multipart(
        "alice@example.com",
        "slac@example.com",
        "SLA Seed",
        "Review SLA",
        None,
        None,
        &[],
    ));
    trigger_sync_and_wait_settled(&client, &account_id, 1).await;

    let (act_st, list_val) = client.get_json("/api/actions").await.expect("GET actions");
    assert_eq!(act_st, StatusCode::OK);
    let actions = list_val
        .as_array()
        .or_else(|| json_array(&list_val, &["actions", "items"]))
        .expect("actions");
    let a1_id = json_str(&actions[0], &["id"]).expect("a1 id").to_string();

    let sla_resp = client
        .post_json(
            &format!("/api/actions/{a1_id}/sla"),
            &json!({ "remindAt": "2026-12-30T10:00:00Z", "escalated": false }),
        )
        .await
        .expect("POST /api/actions/{id}/sla");
    assert_eq!(sla_resp.status(), StatusCode::CREATED);
    let sla_val: Value = sla_resp.json().await.expect("sla json");
    let sla_id = json_str(&sla_val, &["id"]).expect("sla id").to_string();
    assert_eq!(
        json_str(&sla_val, &["actionItemId", "action_item_id"]),
        Some(a1_id.as_str())
    );
    assert_eq!(json_bool(&sla_val, &["escalated"]), Some(false));
    assert!(
        sla_val
            .get("firedAt")
            .or_else(|| sla_val.get("fired_at"))
            .is_some_and(Value::is_null),
        "expected firedAt null on newly created SLA: {sla_val}"
    );

    let conn = instance.open_sqlite_readonly().expect("readonly sqlite");
    let (db_action_id, db_fired): (String, Option<String>) = conn
        .query_row(
            "SELECT action_item_id, fired_at FROM sla_reminders WHERE id = ?1",
            [&sla_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .expect("sla_reminders row");
    assert_eq!(db_action_id, a1_id);
    assert!(db_fired.is_none());

    mock_imap.shutdown().await;
    mock_llm.shutdown().await;
}

#[tokio::test]
async fn t1_f18_05_sla_reminder_task_fires_due_alert_once() {
    let tg = MockTelegramWebhookServer::start()
        .await
        .expect("start MockTelegramWebhookServer");
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");

    let (instance, client) = boot_admin_with_env(vec![
        ("TELEGRAM_API_BASE", tg.base_url()),
        ("TZ", "UTC".to_string()),
    ])
    .await;

    set_quiet_hours_outside_current_utc(&client).await;
    create_telegram_channel(&client, "SLA Bot", "123456:SLA_TOKEN", &["12345"]).await;

    let provider_id = create_provider(&client, &mock_llm, "SlaFireLLM", true).await;
    let account_id =
        create_imap_account(&client, &mock_imap, "slafire@example.com", Some(&provider_id)).await;

    mock_llm.set_default_analysis_json(
        json!({
            "classification": "actionable",
            "priority": "high",
            "sentiment": "urgent",
            "summary": "Urgent SLA",
            "actionItems": [{ "task": "Urgent SLA Task", "deadline": "2026-12-20" }]
        })
        .to_string(),
    );
    mock_imap.add_inbox_email(eml_multipart(
        "boss@example.com",
        "slafire@example.com",
        "Urgent SLA",
        "Complete Urgent SLA Task immediately",
        None,
        None,
        &[],
    ));
    trigger_sync_and_wait_settled(&client, &account_id, 1).await;

    let (act_st, list_val) = client.get_json("/api/actions").await.expect("GET actions");
    assert_eq!(act_st, StatusCode::OK);
    let actions = list_val
        .as_array()
        .or_else(|| json_array(&list_val, &["actions", "items"]))
        .expect("actions");
    let a1_id = json_str(&actions[0], &["id"]).expect("a1 id").to_string();

    let due_at = (Utc::now() - ChronoDuration::seconds(2)).to_rfc3339();
    let sla_resp = client
        .post_json(
            &format!("/api/actions/{a1_id}/sla"),
            &json!({ "remindAt": due_at, "escalated": true }),
        )
        .await
        .expect("POST due SLA");
    assert_eq!(sla_resp.status(), StatusCode::CREATED);
    let sla_val: Value = sla_resp.json().await.expect("sla json");
    let sla_id = json_str(&sla_val, &["id"]).expect("sla id").to_string();

    poll_until(Duration::from_secs(20), Duration::from_millis(150), || async {
        let msgs = tg.sent_messages();
        if msgs.iter().any(|m| m.text.contains("Urgent SLA Task")) {
            Ok(Some(()))
        } else {
            Ok(None)
        }
    })
    .await
    .expect("SLA reminder did not fire to Telegram channel");

    {
        let conn = instance.open_sqlite_readonly().expect("readonly sqlite");
        let fired_at: Option<String> = conn
            .query_row(
                "SELECT fired_at FROM sla_reminders WHERE id = ?1",
                [&sla_id],
                |r| r.get(0),
            )
            .expect("query sla fired_at");
        assert!(fired_at.is_some(), "expected fired_at populated in SQLite");
    }

    tokio::time::sleep(Duration::from_millis(1500)).await;
    let count = tg
        .sent_messages()
        .iter()
        .filter(|m| m.text.contains("Urgent SLA Task"))
        .count();
    assert_eq!(count, 1, "SLA reminder must fire exactly once, got {count}");

    mock_imap.shutdown().await;
    mock_llm.shutdown().await;
    tg.shutdown().await;
}

// ════════════════════════════════════════════════════════════════════════════════════════════════
// Feature #19: Fail-Closed Telegram Bot, Webhooks, Quiet Hours & Digests (5 Tests)
// ════════════════════════════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn t1_f19_01_channel_crud_and_secret_masking() {
    let (_instance, client) = boot_admin_env().await;

    let specs = [
        (
            "telegram",
            "TG Channel",
            json!({
                "botToken": "123:secret",
                "chatId": "12345",
                "authorizedChatIds": ["12345"]
            }),
        ),
        (
            "discord",
            "Discord Channel",
            json!({ "webhookUrl": "https://93.184.216.34/hooks/discord" }),
        ),
        (
            "slack",
            "Slack Channel",
            json!({ "webhookUrl": "https://93.184.216.34/hooks/slack" }),
        ),
        (
            "webhook",
            "Webhook Channel",
            json!({ "url": "https://93.184.216.34/hook", "method": "POST" }),
        ),
    ];

    let mut created_ids = Vec::new();
    for (kind, name, config) in specs {
        let resp = client
            .post_json(
                "/api/channels",
                &json!({
                    "kind": kind,
                    "name": name,
                    "config": config,
                    "isEnabled": true,
                }),
            )
            .await
            .expect("POST /api/channels");
        let st = resp.status();
        let body = resp.text().await.expect("channel resp body");
        assert_eq!(st, StatusCode::CREATED, "create {kind} failed ({st}): {body}");
        let val: Value = serde_json::from_str(&body).expect("channel json");
        created_ids.push(json_str(&val, &["id"]).expect("channel id").to_string());
    }

    let (get_st, list_val) = client.get_json("/api/channels").await.expect("GET /api/channels");
    assert_eq!(get_st, StatusCode::OK);
    let raw_json = list_val.to_string();
    assert!(
        !raw_json.contains("123:secret") && !raw_json.contains("93.184.216.34"),
        "GET /api/channels leaked raw secret/URL: {raw_json}"
    );
    let channels = list_val
        .as_array()
        .or_else(|| json_array(&list_val, &["channels"]))
        .expect("channels array");
    assert_eq!(channels.len(), 4);
    for ch in channels {
        assert_eq!(json_bool(ch, &["hasConfig", "has_config"]), Some(true));
    }

    let first_id = &created_ids[0];
    let put_resp = client
        .put_json(
            &format!("/api/channels/{first_id}"),
            &json!({ "name": "TG Updated", "isEnabled": false }),
        )
        .await
        .expect("PUT /api/channels/{id}");
    assert_eq!(put_resp.status(), StatusCode::OK);
    let put_val: Value = put_resp.json().await.expect("put json");
    assert_eq!(json_str(&put_val, &["name"]), Some("TG Updated"));

    for id in &created_ids {
        let del_resp = client
            .delete(&format!("/api/channels/{id}"))
            .await
            .expect("DELETE /api/channels/{id}");
        assert_eq!(del_resp.status(), StatusCode::OK);
    }
}

#[tokio::test]
async fn t1_f19_02_test_telegram_channel_delivers_message_and_updates_status() {
    let tg = MockTelegramWebhookServer::start()
        .await
        .expect("start MockTelegramWebhookServer");
    let (_instance, client) = boot_admin_with_env(vec![
        ("TELEGRAM_API_BASE", tg.base_url()),
        ("TZ", "UTC".to_string()),
    ])
    .await;

    let channel_id =
        create_telegram_channel(&client, "Test TG", "123:TEST_TOKEN", &["12345"]).await;

    let resp = client
        .post_json(&format!("/api/channels/{channel_id}/test"), &json!({}))
        .await
        .expect("POST /api/channels/{id}/test");
    assert_eq!(resp.status(), StatusCode::OK);
    let val: Value = resp.json().await.expect("test channel json");
    assert_eq!(json_bool(&val, &["success"]), Some(true));

    let sent = tg.sent_messages();
    assert_eq!(sent.len(), 1, "expected 1 Telegram test message: {sent:?}");
    assert_eq!(sent[0].chat_id, "12345");
    assert_eq!(sent[0].parse_mode.as_deref(), Some("HTML"));

    let (list_st, list_val) = client.get_json("/api/channels").await.expect("GET channels");
    assert_eq!(list_st, StatusCode::OK);
    let channels = list_val
        .as_array()
        .or_else(|| json_array(&list_val, &["channels"]))
        .expect("channels array");
    let ch = channels
        .iter()
        .find(|c| json_str(c, &["id"]) == Some(channel_id.as_str()))
        .expect("tested channel");
    assert!(
        json_str(ch, &["lastTestedAt", "last_tested_at"]).is_some(),
        "expected lastTestedAt updated: {ch}"
    );
    assert!(
        ch.get("lastError")
            .or_else(|| ch.get("last_error"))
            .is_none_or(Value::is_null),
        "expected lastError null after successful test: {ch}"
    );

    tg.shutdown().await;
}

#[tokio::test]
async fn t1_f19_03_telegram_authorized_commands_and_document_exports() {
    let tg = MockTelegramWebhookServer::start()
        .await
        .expect("start MockTelegramWebhookServer");
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");

    let (instance, client) = boot_admin_with_env(vec![
        ("TELEGRAM_API_BASE", tg.base_url()),
        ("TZ", "UTC".to_string()),
    ])
    .await;
    set_quiet_hours_outside_current_utc(&client).await;

    let provider_id = create_provider(&client, &mock_llm, "TgCmdLLM", true).await;
    let account_id =
        create_imap_account(&client, &mock_imap, "tgcmd@example.com", Some(&provider_id)).await;

    mock_llm.set_default_analysis_json(
        json!({
            "classification": "actionable",
            "priority": "high",
            "sentiment": "neutral",
            "summary": "Invoice pending",
            "actionItems": [{ "task": "Pay invoice", "deadline": "2026-12-20" }]
        })
        .to_string(),
    );
    mock_imap.add_inbox_email(eml_multipart(
        "vendor@example.com",
        "tgcmd@example.com",
        "Invoice #882",
        "Please pay invoice #882.",
        None,
        None,
        &[],
    ));
    trigger_sync_and_wait_settled(&client, &account_id, 1).await;
    wait_rag_chunks_at_least(&instance, 1).await;

    create_telegram_channel(&client, "Cmd Bot", "123:CMD_TOKEN", &["12345"]).await;

    // Phase 1: Non-chat commands + /digest
    for cmd in ["/start", "/help", "/status", "/actions", "/digest"] {
        tg.push_text_message(12345, 12345, "admin_user", cmd);
    }
    poll_until(Duration::from_secs(20), Duration::from_millis(150), || async {
        let msgs = tg.sent_messages();
        let has_digest_pdf = tg.sent_documents().iter().any(|d| {
            d.bytes.starts_with(b"%PDF-1.") && d.caption.as_deref().is_some_and(|c| !c.is_empty())
        });
        if msgs.len() >= 4 && has_digest_pdf {
            Ok(Some(()))
        } else {
            Ok(None)
        }
    })
    .await
    .expect("timed out waiting for initial Telegram commands and /digest PDF");

    let pdfs_after_digest = tg
        .sent_documents()
        .iter()
        .filter(|d| d.bytes.starts_with(b"%PDF-1."))
        .count();

    // Phase 2: /ask sequenced deterministically after /digest settles
    mock_llm.clear_chat_turns();
    mock_llm.push_chat_turns([
        ScriptedChatTurn {
            content: Some("You have 1 pending action: Pay invoice.".to_string()),
            ..Default::default()
        },
        ScriptedChatTurn {
            content: Some("Telegram Ask Title".to_string()),
            ..Default::default()
        },
    ]);
    tg.push_text_message(12345, 12345, "admin_user", "/ask What is pending?");
    poll_until(Duration::from_secs(15), Duration::from_millis(150), || async {
        if tg
            .sent_messages()
            .iter()
            .any(|m| m.text.contains("You have 1 pending action: Pay invoice."))
        {
            Ok(Some(()))
        } else {
            Ok(None)
        }
    })
    .await
    .expect("expected /ask reply matching scripted LLM response");

    // Phase 3: /search, /export pdf (on the /ask session), /generate, /newchat, /pinned
    for cmd in [
        "/search invoice",
        "/export pdf",
        "/generate \"Summary\" md",
        "/newchat",
        "/pinned",
    ] {
        tg.push_text_message(12345, 12345, "admin_user", cmd);
    }

    poll_until(Duration::from_secs(20), Duration::from_millis(200), || async {
        let msgs = tg.sent_messages();
        let docs = tg.sent_documents();
        let pdf_count = docs.iter().filter(|d| d.bytes.starts_with(b"%PDF-1.")).count();
        let has_md = docs.iter().any(|d| {
            d.filename.ends_with(".md")
                && String::from_utf8_lossy(&d.bytes).contains("Summary")
        });
        if msgs.len() >= 8 && pdf_count > pdfs_after_digest && has_md {
            Ok(Some(()))
        } else {
            Ok(None)
        }
    })
    .await
    .expect("timed out waiting for remaining Telegram commands, /export pdf, and /generate md");

    mock_imap.shutdown().await;
    mock_llm.shutdown().await;
    tg.shutdown().await;
}

#[tokio::test]
async fn t1_f19_04_telegram_inline_callbacks_mutate_email_and_action() {
    let tg = MockTelegramWebhookServer::start()
        .await
        .expect("start MockTelegramWebhookServer");
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");

    let (_instance, client) = boot_admin_with_env(vec![
        ("TELEGRAM_API_BASE", tg.base_url()),
        ("TZ", "UTC".to_string()),
    ])
    .await;

    let provider_id = create_provider(&client, &mock_llm, "TgCbLLM", true).await;
    let account_id =
        create_imap_account(&client, &mock_imap, "tgcb@example.com", Some(&provider_id)).await;

    mock_llm.set_default_analysis_json(
        json!({
            "classification": "actionable",
            "priority": "high",
            "sentiment": "neutral",
            "summary": "Needs reply",
            "actionItems": [{ "task": "Callback Task", "deadline": "2026-12-20" }]
        })
        .to_string(),
    );
    mock_imap.add_inbox_email(eml_multipart(
        "partner@example.com",
        "tgcb@example.com",
        "Contract Review",
        "Can we finalize the contract tomorrow?",
        None,
        None,
        &[],
    ));
    let emails = trigger_sync_and_wait_settled(&client, &account_id, 1).await;
    let email_id = json_str(&emails[0], &["id"]).expect("email id").to_string();

    let (act_st, act_val) = client.get_json("/api/actions").await.expect("GET actions");
    assert_eq!(act_st, StatusCode::OK);
    let actions = act_val
        .as_array()
        .or_else(|| json_array(&act_val, &["actions", "items"]))
        .expect("actions");
    let action_id = json_str(&actions[0], &["id"]).expect("action id").to_string();

    mock_llm.clear_chat_turns();
    mock_llm.push_chat_turn(ScriptedChatTurn {
        content: Some("Yes, let us finalize tomorrow at 10:00.".to_string()),
        ..Default::default()
    });

    create_telegram_channel(&client, "Cb Bot", "123:CB_TOKEN", &["12345"]).await;

    for data in [
        format!("read:{email_id}"),
        format!("archive:{email_id}"),
        format!("draft:{email_id}"),
        format!("done:{action_id}"),
        format!("snooze:{action_id}"),
    ] {
        tg.push_callback_query(12345, 12345, 100, &data);
    }

    poll_until(Duration::from_secs(20), Duration::from_millis(150), || async {
        let answers = tg.callback_answers();
        if answers.len() >= 5 {
            Ok(Some(()))
        } else {
            Ok(None)
        }
    })
    .await
    .expect("timed out waiting for Telegram callback answers");

    let (em_st, em_val) = client
        .get_json(&format!("/api/emails/{email_id}"))
        .await
        .expect("GET email detail");
    assert_eq!(em_st, StatusCode::OK);
    assert_eq!(json_bool(&em_val, &["isRead", "is_read"]), Some(true));
    assert_eq!(
        json_bool(&em_val, &["isArchived", "is_archived"]),
        Some(true)
    );
    assert!(
        json_str(&em_val, &["draftReply", "draft_reply"]).is_some(),
        "expected draftReply populated by draft callback: {em_val}"
    );

    let (act_st, after_act_val) = client.get_json("/api/actions").await.expect("GET actions");
    assert_eq!(act_st, StatusCode::OK);
    let after_acts = after_act_val
        .as_array()
        .or_else(|| json_array(&after_act_val, &["actions", "items"]))
        .expect("after actions");
    let updated_act = after_acts
        .iter()
        .find(|a| json_str(a, &["id"]) == Some(action_id.as_str()))
        .expect("action still exists");
    let status = json_str(updated_act, &["status"]).unwrap_or("");
    assert!(
        matches!(status, "snoozed" | "done"),
        "expected snoozed or done after callbacks, got: {status}"
    );

    mock_imap.shutdown().await;
    mock_llm.shutdown().await;
    tg.shutdown().await;
}

#[tokio::test]
async fn t1_f19_05_daily_digest_generates_turkish_utf8_pdf() {
    let tg = MockTelegramWebhookServer::start()
        .await
        .expect("start MockTelegramWebhookServer");
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");

    let (_instance, client) = boot_admin_with_env(vec![
        ("TELEGRAM_API_BASE", tg.base_url()),
        ("TZ", "UTC".to_string()),
    ])
    .await;
    set_quiet_hours_outside_current_utc(&client).await;

    let provider_id = create_provider(&client, &mock_llm, "DigestLLM", true).await;
    let account_id =
        create_imap_account(&client, &mock_imap, "digest@example.com", Some(&provider_id)).await;

    let past_deadline = (Utc::now() - ChronoDuration::days(1))
        .format("%Y-%m-%d")
        .to_string();
    mock_llm.set_default_analysis_json(
        json!({
            "classification": "actionable",
            "priority": "high",
            "sentiment": "urgent",
            "summary": TURKISH_SAMPLE_TEXT,
            "actionItems": [{ "task": "Geciken Fatura", "deadline": past_deadline }]
        })
        .to_string(),
    );
    mock_imap.add_inbox_email(eml_multipart(
        "muhasebe@uni.edu.tr",
        "digest@example.com",
        TURKISH_SAMPLE_TEXT,
        TURKISH_SAMPLE_TEXT,
        None,
        None,
        &[],
    ));
    trigger_sync_and_wait_settled(&client, &account_id, 1).await;

    create_telegram_channel(&client, "Digest Bot", "123:DIGEST_TOKEN", &["12345"]).await;
    tg.push_text_message(12345, 12345, "admin", "/digest");

    poll_until(Duration::from_secs(20), Duration::from_millis(150), || async {
        let docs = tg.sent_documents();
        let msgs = tg.sent_messages();
        if !docs.is_empty() && !msgs.is_empty() {
            Ok(Some(()))
        } else {
            Ok(None)
        }
    })
    .await
    .expect("timed out waiting for /digest PDF and summary");

    let pdf_doc = tg
        .sent_documents()
        .into_iter()
        .find(|d| d.filename.ends_with(".pdf") && d.bytes.starts_with(b"%PDF-1."))
        .expect("expected PDF attachment from /digest");
    let parsed_pdf = PdfDocument::load_mem(&pdf_doc.bytes).expect("valid digest PDF via lopdf");
    assert!(!parsed_pdf.get_pages().is_empty());

    let msgs = tg.sent_messages();
    assert!(
        msgs.iter().any(|m| !m.text.trim().is_empty()),
        "expected non-empty digest text summary"
    );

    mock_imap.shutdown().await;
    mock_llm.shutdown().await;
    tg.shutdown().await;
}

// ════════════════════════════════════════════════════════════════════════════════════════════════
// Feature #20: Dashboard, Atomic Reindex & Audit (5 Tests)
// ════════════════════════════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn t1_f20_01_stats_sql_filtered_by_account_and_days() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let imap_a = MockImapSmtpServer::start()
        .await
        .expect("start imap_a");
    let imap_b = MockImapSmtpServer::start()
        .await
        .expect("start imap_b");
    let (_instance, client) = boot_admin_env().await;

    let provider_id = create_provider(&client, &mock_llm, "StatsLLM", true).await;
    let acc_a =
        create_imap_account(&client, &imap_a, "acca@example.com", Some(&provider_id)).await;
    let acc_b =
        create_imap_account(&client, &imap_b, "accb@example.com", Some(&provider_id)).await;

    imap_a.add_inbox_email(eml_with_date(
        "s1@example.com",
        "acca@example.com",
        "Recent A",
        "Within 7 days",
        2,
    ));
    imap_a.add_inbox_email(eml_with_date(
        "s2@example.com",
        "acca@example.com",
        "Old A",
        "20 days old",
        20,
    ));
    imap_b.add_inbox_email(eml_with_date(
        "s3@example.com",
        "accb@example.com",
        "Recent B",
        "Other account",
        2,
    ));

    trigger_sync_and_wait_settled(&client, &acc_a, 2).await;
    trigger_sync_and_wait_settled(&client, &acc_b, 1).await;

    let (st, stats_val) = client
        .get_json(&format!("/api/stats?accountId={acc_a}&days=7"))
        .await
        .expect("GET /api/stats");
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        json_i64(&stats_val, &["emailsTotal", "emails_total"]),
        Some(1),
        "expected only 1 email from accA within 7 days: {stats_val}"
    );

    imap_b.shutdown().await;
    imap_a.shutdown().await;
    mock_llm.shutdown().await;
}

#[tokio::test]
async fn t1_f20_02_dashboard_stats_accurate_counts_and_no_teams_fields() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    let (instance, client) = boot_admin_env().await;

    let provider_id = create_provider(&client, &mock_llm, "DashLLM", true).await;
    let account_id =
        create_imap_account(&client, &mock_imap, "dash@example.com", Some(&provider_id)).await;

    let past_deadline = (Utc::now() - ChronoDuration::days(2))
        .format("%Y-%m-%d")
        .to_string();
    mock_llm.set_default_analysis_json(
        json!({
            "classification": "actionable",
            "priority": "high",
            "sentiment": "neutral",
            "summary": "Dash email",
            "actionItems": [{ "task": "Overdue Dash Task", "deadline": past_deadline }]
        })
        .to_string(),
    );

    mock_imap.add_inbox_email(eml_multipart(
        "a@example.com",
        "dash@example.com",
        "Dash 1",
        "First dashboard email",
        None,
        None,
        &[],
    ));
    mock_imap.add_inbox_email(eml_multipart(
        "b@example.com",
        "dash@example.com",
        "Dash 2",
        "Second dashboard email",
        None,
        None,
        &[],
    ));
    let first_batch = trigger_sync_and_wait_settled(&client, &account_id, 2).await;
    wait_rag_chunks_at_least(&instance, 2).await;

    let e1_id = json_str(&first_batch[0], &["id"]).expect("e1 id");
    let read_resp = client
        .patch_json(&format!("/api/emails/{e1_id}/read"), &json!({ "isRead": true }))
        .await
        .expect("mark read");
    assert_eq!(read_resp.status(), StatusCode::OK);

    mock_llm.set_global_chat_error(Some((500, "LLM down".to_string())));
    mock_imap.add_inbox_email(eml_multipart(
        "c@example.com",
        "dash@example.com",
        "Dash 3 Failed",
        "Third email while LLM is down",
        None,
        None,
        &[],
    ));
    trigger_sync_and_wait_settled(&client, &account_id, 3).await;

    let (st, dash) = client
        .get_json("/api/stats/dashboard")
        .await
        .expect("GET /api/stats/dashboard");
    assert_eq!(st, StatusCode::OK);

    assert_eq!(json_i64(&dash, &["totalEmails", "total_emails"]), Some(3));
    assert!(json_i64(&dash, &["unreadEmails", "unread_emails"]).unwrap_or(0) >= 1);
    let unprocessed = json_i64(&dash, &["unprocessedCount", "unprocessed_count"]).unwrap_or(0);
    let failed_jobs =
        json_i64(&dash, &["failedAnalysisJobs", "failed_analysis_jobs"]).unwrap_or(0);
    assert!(
        unprocessed >= 1 || failed_jobs >= 1,
        "expected unprocessedCount >= 1 or failedAnalysisJobs >= 1: {dash}"
    );
    assert!(json_i64(&dash, &["pendingActions", "pending_actions"]).unwrap_or(0) >= 1);
    assert!(json_i64(&dash, &["overdueActions", "overdue_actions"]).unwrap_or(0) >= 1);
    assert_eq!(json_i64(&dash, &["accountCount", "account_count"]), Some(1));
    assert!(dash.get("teamsMessageCount").is_none());
    assert!(dash.get("teamsWaveCount").is_none());

    mock_imap.shutdown().await;
    mock_llm.shutdown().await;
}

#[tokio::test]
async fn t1_f20_03_requeue_pending_queues_and_deduplicates() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    let (_instance, client) = boot_admin_env().await;

    let provider_id = create_provider(&client, &mock_llm, "RequeueLLM", true).await;
    let account_id =
        create_imap_account(&client, &mock_imap, "requeue@example.com", Some(&provider_id)).await;

    mock_llm.set_global_chat_error(Some((500, "LLM down".to_string())));
    mock_imap.add_inbox_email(eml_multipart(
        "sender@example.com",
        "requeue@example.com",
        "Failed Initially",
        "Should be requeued cleanly.",
        None,
        None,
        &[],
    ));
    trigger_sync_and_wait_settled(&client, &account_id, 1).await;

    mock_llm.set_global_chat_error(None);

    let r1 = client
        .post_json("/api/emails/requeue-pending", &json!({}))
        .await
        .expect("POST requeue-pending #1");
    assert_eq!(r1.status(), StatusCode::OK);
    let v1: Value = r1.json().await.expect("requeue json 1");
    let queued1 = json_i64(&v1, &["queued"]).unwrap_or(0);
    let emb1 = json_i64(&v1, &["embeddingQueued", "embedding_queued"]).unwrap_or(0);
    assert!(
        queued1 + emb1 >= 1,
        "expected >= 1 queued/embeddingQueued on first call: {v1}"
    );

    let r2 = client
        .post_json("/api/emails/requeue-pending", &json!({}))
        .await
        .expect("POST requeue-pending #2");
    assert_eq!(r2.status(), StatusCode::OK);
    let v2: Value = r2.json().await.expect("requeue json 2");
    assert_eq!(json_i64(&v2, &["queued"]), Some(0), "expected deduplicated 0: {v2}");
    assert_eq!(
        json_i64(&v2, &["embeddingQueued", "embedding_queued"]),
        Some(0),
        "expected deduplicated embeddingQueued 0: {v2}"
    );

    mock_imap.shutdown().await;
    mock_llm.shutdown().await;
}

#[tokio::test]
async fn t1_f20_04_atomic_reindex_preserves_config_and_clears_transactional_state() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    let (instance, client) = boot_admin_env().await;

    let provider_id = create_provider(&client, &mock_llm, "ReindexLLM", true).await;
    let account_id =
        create_imap_account(&client, &mock_imap, "reindex@example.com", Some(&provider_id)).await;

    let rule_resp = client
        .post_json(
            "/api/rules",
            &json!({
                "conditionType": "sender_contains",
                "conditionValue": "vip",
                "actionType": "force_priority",
                "actionValue": "high",
                "accountId": account_id,
            }),
        )
        .await
        .expect("POST /api/rules");
    assert_eq!(rule_resp.status(), StatusCode::CREATED);

    let tpl_resp = client
        .post_json(
            "/api/templates",
            &json!({
                "name": "Ack",
                "subject": "Received",
                "bodyMarkdown": "Thanks",
                "accountId": account_id,
            }),
        )
        .await
        .expect("POST /api/templates");
    assert_eq!(tpl_resp.status(), StatusCode::CREATED);

    mock_llm.set_default_analysis_json(
        json!({
            "classification": "actionable",
            "priority": "high",
            "sentiment": "neutral",
            "summary": "Reindex seed",
            "actionItems": [{ "task": "Reindex Action", "deadline": "2026-12-25" }]
        })
        .to_string(),
    );
    mock_imap.add_inbox_email(eml_multipart(
        "vip@example.com",
        "reindex@example.com",
        "Reindex Target",
        "Body with attachment and action.",
        None,
        None,
        &[EmlAttachment {
            filename: "report.txt",
            content_type: "text/plain",
            bytes: b"Attachment bytes for reindex test.",
            content_id: None,
        }],
    ));
    trigger_sync_and_wait_settled(&client, &account_id, 1).await;
    wait_rag_chunks_at_least(&instance, 1).await;

    let (act_st, act_val) = client.get_json("/api/actions").await.expect("GET actions");
    assert_eq!(act_st, StatusCode::OK);
    let actions = act_val
        .as_array()
        .or_else(|| json_array(&act_val, &["actions", "items"]))
        .expect("actions");
    let a1_id = json_str(&actions[0], &["id"]).expect("action id");
    let sla_resp = client
        .post_json(
            &format!("/api/actions/{a1_id}/sla"),
            &json!({ "remindAt": "2026-12-28T10:00:00Z", "escalated": false }),
        )
        .await
        .expect("POST sla");
    assert_eq!(sla_resp.status(), StatusCode::CREATED);

    create_chat_session(&client, "Reindex Chat", None).await;

    let reindex_resp = client
        .post_json("/api/emails/reindex", &json!({}))
        .await
        .expect("POST /api/emails/reindex");
    assert_eq!(reindex_resp.status(), StatusCode::OK);
    let reindex_val: Value = reindex_resp.json().await.expect("reindex json");
    assert_eq!(json_bool(&reindex_val, &["success"]), Some(true));

    let (em_st, em_val) = client.get_json("/api/emails").await.expect("GET emails");
    assert_eq!(em_st, StatusCode::OK);
    assert_eq!(
        json_array(&em_val, &["emails"]).map(|a| a.len()),
        Some(0),
        "expected emails cleared after reindex: {em_val}"
    );

    let (act_st, after_act) = client.get_json("/api/actions").await.expect("GET actions");
    assert_eq!(act_st, StatusCode::OK);
    let after_act_arr = after_act
        .as_array()
        .or_else(|| json_array(&after_act, &["actions", "items"]))
        .expect("actions array");
    assert!(after_act_arr.is_empty(), "expected actions cleared: {after_act}");

    {
        let conn = instance.open_sqlite_readonly().expect("readonly sqlite");
        let rag_cnt: i64 = conn
            .query_row("SELECT COUNT(*) FROM rag_chunks", [], |r| r.get(0))
            .expect("rag_chunks count");
        let thread_cnt: i64 = conn
            .query_row("SELECT COUNT(*) FROM email_threads", [], |r| r.get(0))
            .expect("email_threads count");
        let sla_cnt: i64 = conn
            .query_row("SELECT COUNT(*) FROM sla_reminders", [], |r| r.get(0))
            .expect("sla_reminders count");
        let cursor_json: String = conn
            .query_row(
                "SELECT sync_cursor_json FROM email_accounts WHERE id = ?1",
                [&account_id],
                |r| r.get(0),
            )
            .expect("sync_cursor_json");
        assert_eq!(rag_cnt, 0);
        assert_eq!(thread_cnt, 0);
        assert_eq!(sla_cnt, 0);
        assert_eq!(cursor_json, "{}");
    }

    let (accs_st, accs) = client.get_json("/api/accounts").await.expect("GET accounts");
    assert_eq!(accs_st, StatusCode::OK);
    assert!(!accs.as_array().expect("accounts array").is_empty());
    let (provs_st, provs) = client.get_json("/api/providers").await.expect("GET providers");
    assert_eq!(provs_st, StatusCode::OK);
    assert!(!provs.as_array().expect("providers array").is_empty());
    let (rules_st, rules) = client.get_json("/api/rules").await.expect("GET rules");
    assert_eq!(rules_st, StatusCode::OK);
    assert!(!rules.as_array().expect("rules array").is_empty());
    let (tpls_st, tpls) = client.get_json("/api/templates").await.expect("GET templates");
    assert_eq!(tpls_st, StatusCode::OK);
    assert!(!tpls.as_array().expect("templates array").is_empty());

    mock_imap.shutdown().await;
    mock_llm.shutdown().await;
}

#[tokio::test]
async fn t1_f20_05_audit_logs_and_storage_integrity_report() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    let (instance, client) = boot_admin_env().await;

    let provider_id = create_provider(&client, &mock_llm, "AuditLLM", true).await;
    let account_id =
        create_imap_account(&client, &mock_imap, "audit@example.com", Some(&provider_id)).await;

    mock_imap.add_inbox_email(eml_multipart(
        "sender@example.com",
        "audit@example.com",
        "Audit Attachment",
        "Verify CAS integrity and audit logs.",
        None,
        None,
        &[EmlAttachment {
            filename: "report.txt",
            content_type: "text/plain",
            bytes: b"Audit CAS report bytes",
            content_id: None,
        }],
    ));
    trigger_sync_and_wait_settled(&client, &account_id, 1).await;

    poll_until(Duration::from_secs(15), Duration::from_millis(100), || async {
        let conn = instance.open_sqlite_readonly()?;
        let cnt: i64 = conn.query_row("SELECT COUNT(*) FROM cas_blobs", [], |r| r.get(0))?;
        Ok(if cnt >= 1 { Some(()) } else { None })
    })
    .await
    .expect("timed out waiting for cas_blobs");

    let (audit_st, audit_val) = client
        .get_json("/api/audit/logs?limit=20")
        .await
        .expect("GET /api/audit/logs");
    assert_eq!(audit_st, StatusCode::OK);
    let logs = json_array(&audit_val, &["logs"]).expect("audit logs array");
    assert!(!logs.is_empty(), "expected non-empty audit logs");
    for entry in logs {
        assert!(json_str(entry, &["action"]).is_some());
        assert!(json_str(entry, &["entityType"]).is_some());
        assert!(json_str(entry, &["createdAt"]).is_some());
    }

    let (int_st, report) = client
        .get_json("/api/audit/storage-integrity")
        .await
        .expect("GET /api/audit/storage-integrity");
    assert_eq!(int_st, StatusCode::OK);
    assert_eq!(json_str(&report, &["status"]), Some("ok"));
    assert_eq!(json_bool(&report, &["dbIntegrityOk"]), Some(true));
    assert_eq!(json_bool(&report, &["casRootExists"]), Some(true));
    assert_eq!(json_bool(&report, &["casRootWritable"]), Some(true));
    assert!(
        json_i64(&report, &["totalCasBlobs"]).unwrap_or(0) >= 1,
        "expected totalCasBlobs >= 1: {report}"
    );
    assert_eq!(json_i64(&report, &["missingBlobFiles"]), Some(0));
    assert_eq!(json_i64(&report, &["orphanDiskFiles"]), Some(0));

    mock_imap.shutdown().await;
    mock_llm.shutdown().await;
}
