use std::collections::BTreeSet;
use std::io::{Cursor, Read as _};
use std::time::Duration;

use axiom_e2e::fixtures::{
    eml_multipart, pdf_digital, png_text_card, EmlAttachment, DIGITAL_PDF_SAMPLE_PAGE,
};
use axiom_e2e::harness::{
    json_array, json_bool, json_i64, json_str, json_u64, poll_until, ApiClient, AxiomInstance,
    AxiomLaunchConfig,
};
use axiom_e2e::mocks::cdp::MockCdpServer;
use axiom_e2e::mocks::imap_smtp::MockImapSmtpServer;
use axiom_e2e::mocks::llm::MockLlmServer;
use axiom_e2e::mocks::oauth_mail::{
    MockGmailMessage, MockGraphDeltaItem, MockGraphMessage, MockOAuthMailServer,
};
use reqwest::StatusCode;
use serde_json::{json, Value};
use zip::ZipArchive;

// ── Shared Opaque-Box Helpers ────────────────────────────────────────────────────────────────────

async fn boot_admin_env() -> (AxiomInstance, ApiClient) {
    let instance = AxiomInstance::spawn_default()
        .await
        .expect("spawn AxiomInstance");
    let mut client = instance.client();
    client
        .setup_admin("admin", Some("E2E Admin"), "StrongPass123!")
        .await
        .expect("setup_admin");
    (instance, client)
}

async fn boot_with_oauth_env(oauth: &MockOAuthMailServer) -> (AxiomInstance, ApiClient) {
    let cfg = AxiomLaunchConfig::default()
        .with_env("MS_OAUTH_BASE_URL", oauth.ms_oauth_base_url())
        .with_env("MS_GRAPH_BASE_URL", oauth.ms_graph_base_url())
        .with_env("GMAIL_OAUTH_BASE_URL", oauth.gmail_oauth_base_url())
        .with_env("GOOGLE_OAUTH_BASE_URL", oauth.gmail_oauth_base_url())
        .with_env("GMAIL_API_BASE_URL", oauth.gmail_api_base_url());
    let instance = AxiomInstance::spawn(cfg)
        .await
        .expect("spawn AxiomInstance with OAuth env");
    let mut client = instance.client();
    client
        .setup_admin("admin", Some("E2E Admin"), "StrongPass123!")
        .await
        .expect("setup_admin");
    (instance, client)
}

async fn boot_with_cdp_env(cdp: &MockCdpServer) -> (AxiomInstance, ApiClient) {
    let cfg = AxiomLaunchConfig::default()
        .with_env("AXIOM_OWA_CDP_URL", cdp.base_url())
        .with_env("OWA_CDP_URL", cdp.base_url())
        .with_env("AXIOM_OWA_CDP_WS_URL", cdp.page_ws_url("owa-1"))
        .with_env("OWA_CDP_WS_URL", cdp.page_ws_url("owa-1"));
    let instance = AxiomInstance::spawn(cfg)
        .await
        .expect("spawn AxiomInstance with CDP env");
    let mut client = instance.client();
    client
        .setup_admin("admin", Some("E2E Admin"), "StrongPass123!")
        .await
        .expect("setup_admin");
    (instance, client)
}

fn extract_id(val: &Value) -> String {
    json_str(val, &["id"])
        .or_else(|| val.get("account").and_then(|v| json_str(v, &["id"])))
        .or_else(|| val.get("provider").and_then(|v| json_str(v, &["id"])))
        .or_else(|| val.get("rule").and_then(|v| json_str(v, &["id"])))
        .or_else(|| val.get("template").and_then(|v| json_str(v, &["id"])))
        .or_else(|| val.get("contact").and_then(|v| json_str(v, &["id"])))
        .unwrap_or_else(|| panic!("missing id in JSON response: {val}"))
        .to_string()
}

async fn create_provider(client: &ApiClient, mock_llm: &MockLlmServer, name: &str) -> String {
    let payload = json!({
        "name": name,
        "providerKind": "openai",
        "baseUrl": mock_llm.openai_v1_url(),
        "apiKey": "sk-mock-e2e-key",
        "chatModel": "qwen3:8b",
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
    extract_id(&val)
}

async fn create_imap_account(
    client: &ApiClient,
    mock_imap: &MockImapSmtpServer,
    email: &str,
    provider_id: Option<&str>,
    selected_folders: &[&str],
    two_way_sync: bool,
    auto_draft: bool,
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
        "selectedFolders": selected_folders,
        "twoWaySync": two_way_sync,
        "autoDraftReplies": auto_draft,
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
    extract_id(&val)
}

async fn trigger_sync_and_wait_emails(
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

async fn wait_emails_analyzed(
    client: &ApiClient,
    account_id: &str,
    expected_count: usize,
) -> Vec<Value> {
    poll_until(
        Duration::from_secs(20),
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
            let all_done = list.iter().all(|e| {
                matches!(
                    json_str(e, &["analysisStatus", "analysis_status"]),
                    Some("completed" | "skipped" | "failed")
                )
            });
            if all_done {
                Ok(Some(list))
            } else {
                Ok(None)
            }
        },
    )
    .await
    .expect("timed out waiting for email analysis completion")
}

async fn fetch_email_detail(client: &ApiClient, email_id: &str) -> Value {
    let (status, val) = client
        .get_json(&format!("/api/emails/{email_id}"))
        .await
        .expect("GET /api/emails/{id}");
    assert_eq!(status, StatusCode::OK, "email detail failed: {val}");
    val
}

struct ThreadedEmlSpec<'a> {
    from: &'a str,
    to: &'a str,
    cc: Option<&'a str>,
    subject: &'a str,
    msg_id: &'a str,
    in_reply_to: Option<&'a str>,
    references: Option<&'a str>,
    body: &'a str,
}

fn build_threaded_eml(spec: ThreadedEmlSpec<'_>) -> Vec<u8> {
    let mut raw = String::new();
    raw.push_str(&format!("From: {}\r\n", spec.from));
    raw.push_str(&format!("To: {}\r\n", spec.to));
    if let Some(cc_val) = spec.cc {
        raw.push_str(&format!("Cc: {cc_val}\r\n"));
    }
    raw.push_str(&format!("Subject: {}\r\n", spec.subject));
    raw.push_str("Date: Sat, 05 Dec 2026 12:00:00 +0000\r\n");
    raw.push_str(&format!("Message-ID: {}\r\n", spec.msg_id));
    if let Some(irt) = spec.in_reply_to {
        raw.push_str(&format!("In-Reply-To: {irt}\r\n"));
    }
    if let Some(refs) = spec.references {
        raw.push_str(&format!("References: {refs}\r\n"));
    }
    raw.push_str("MIME-Version: 1.0\r\n");
    raw.push_str("Content-Type: text/plain; charset=utf-8\r\n\r\n");
    raw.push_str(spec.body);
    raw.push_str("\r\n");
    raw.into_bytes()
}

// ════════════════════════════════════════════════════════════════════════════════════════════════
// Feature #12: 4 EmailConnector Backends & Two-Way Sync (6 Tests)
// ════════════════════════════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn t1_f12_01_imap_account_create_test_credentials_and_folders() {
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    let (_instance, client) = boot_admin_env().await;

    let creds = json!({
        "host": mock_imap.host(),
        "port": mock_imap.imap_port(),
        "username": "t1-12-01@example.com",
        "password": "imap-password-123",
        "tls": false,
        "useTls": false,
        "imapHost": mock_imap.host(),
        "imapPort": mock_imap.imap_port(),
        "smtpHost": mock_imap.host(),
        "smtpPort": mock_imap.smtp_port(),
    });
    let smtp_cfg = json!({
        "host": mock_imap.host(),
        "port": mock_imap.smtp_port(),
        "username": "t1-12-01@example.com",
        "password": "imap-password-123",
        "tls": false,
        "useTls": false,
    });

    let test_resp = client
        .post_json(
            "/api/accounts/test-credentials",
            &json!({
                "providerType": "imap",
                "emailAddress": "t1-12-01@example.com",
                "displayName": "Test Account",
                "credentials": creds,
                "smtpConfig": smtp_cfg,
            }),
        )
        .await
        .expect("POST /api/accounts/test-credentials");
    assert_eq!(test_resp.status(), StatusCode::OK);
    let test_val: Value = test_resp.json().await.expect("test-credentials json");
    assert_eq!(json_bool(&test_val, &["success"]), Some(true));

    // Omit twoWaySync to verify safe default = false
    let create_resp = client
        .post_json(
            "/api/accounts",
            &json!({
                "providerType": "imap",
                "emailAddress": "t1-12-01@example.com",
                "displayName": "IMAP Primary",
                "credentials": creds,
                "smtpConfig": smtp_cfg,
                "selectedFolders": ["INBOX"],
                "isEnabled": true,
            }),
        )
        .await
        .expect("POST /api/accounts");
    assert_eq!(create_resp.status(), StatusCode::CREATED);
    let created: Value = create_resp.json().await.expect("created account json");
    assert_eq!(
        json_bool(&created, &["twoWaySync", "two_way_sync"]),
        Some(false)
    );
    let account_id = extract_id(&created);

    let (folders_status, folders_val) = client
        .get_json(&format!("/api/accounts/{account_id}/folders"))
        .await
        .expect("GET /api/accounts/{id}/folders");
    assert_eq!(folders_status, StatusCode::OK);
    let folders = folders_val
        .as_array()
        .or_else(|| json_array(&folders_val, &["folders"]))
        .expect("folders array");
    let folder_names: Vec<String> = folders
        .iter()
        .filter_map(|f| {
            json_str(f, &["displayName", "name", "id"])
                .or_else(|| f.as_str())
                .map(|s| s.to_ascii_lowercase())
        })
        .collect();
    for expected in ["inbox", "sent", "archive"] {
        assert!(
            folder_names.iter().any(|n| n == expected),
            "expected folder {expected:?} in {folder_names:?}"
        );
    }

    let list_resp = client.get("/api/accounts").await.expect("GET /api/accounts");
    assert_eq!(list_resp.status(), StatusCode::OK);
    let raw_list = list_resp.text().await.expect("accounts text");
    assert!(
        !raw_list.contains("imap-password-123"),
        "raw account secret leaked in GET /api/accounts: {raw_list}"
    );
    let accounts: Value = serde_json::from_str(&raw_list).expect("accounts json");
    let acc_arr = accounts.as_array().expect("accounts array");
    assert_eq!(acc_arr.len(), 1);
    let acc = &acc_arr[0];
    assert_eq!(
        json_bool(acc, &["hasCredentials", "has_credentials"]),
        Some(true)
    );
    assert_eq!(
        json_bool(acc, &["hasSmtpConfig", "has_smtp_config"]),
        Some(true)
    );
    assert!(acc.get("credentials").is_none());
    assert!(acc.get("credentialsEnc").is_none());
    assert!(acc.get("smtpConfigEnc").is_none());
}

#[tokio::test]
async fn t1_f12_02_imap_incremental_delta_sync_and_uid_tracking() {
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    mock_imap.ensure_folder("INBOX", 42);
    let uid1 = mock_imap.add_inbox_email(eml_multipart(
        "alice@example.com",
        "delta@example.com",
        "Msg One",
        "First email",
        None,
        None,
        &[],
    ));
    let uid2 = mock_imap.add_inbox_email(eml_multipart(
        "bob@example.com",
        "delta@example.com",
        "Msg Two",
        "Second email",
        None,
        None,
        &[],
    ));

    let (instance, client) = boot_admin_env().await;
    let account_id = create_imap_account(
        &client,
        &mock_imap,
        "delta@example.com",
        None,
        &["INBOX"],
        false,
        false,
    )
    .await;

    let batch1 = trigger_sync_and_wait_emails(&client, &account_id, 2).await;
    assert_eq!(batch1.len(), 2);
    assert_eq!(mock_imap.fetch_count("INBOX", uid1), 1);
    assert_eq!(mock_imap.fetch_count("INBOX", uid2), 1);

    let uid3 = mock_imap.add_inbox_email(eml_multipart(
        "carol@example.com",
        "delta@example.com",
        "Msg Three",
        "Third email",
        None,
        None,
        &[],
    ));
    let batch2 = trigger_sync_and_wait_emails(&client, &account_id, 3).await;
    assert_eq!(batch2.len(), 3);
    assert_eq!(mock_imap.fetch_count("INBOX", uid1), 1);
    assert_eq!(mock_imap.fetch_count("INBOX", uid2), 1);
    assert_eq!(mock_imap.fetch_count("INBOX", uid3), 1);

    let ids_before_sync3: BTreeSet<String> = batch2.iter().map(extract_id).collect();
    assert_eq!(ids_before_sync3.len(), 3);
    let uid1_before_sync3 = mock_imap.fetch_count("INBOX", uid1);
    let uid2_before_sync3 = mock_imap.fetch_count("INBOX", uid2);
    let uid3_before_sync3 = mock_imap.fetch_count("INBOX", uid3);
    let cmds_before_sync3 = mock_imap.recorded_imap_commands().len();

    // 3rd sync with no new messages must ingest 0 new emails and never re-fetch uid1/uid2
    // (allows either 0 FETCHes via UIDNEXT/SEARCH pre-check OR clamped UID FETCH (uid3+1):* with client-side uid > highest_uid filter)
    let sync3 = client
        .post_json(&format!("/api/accounts/{account_id}/sync"), &json!({}))
        .await
        .expect("3rd sync");
    assert!(sync3.status().is_success());

    poll_until(
        Duration::from_secs(10),
        Duration::from_millis(50),
        || async {
            if mock_imap.recorded_imap_commands().len() > cmds_before_sync3 {
                Ok(Some(()))
            } else {
                Ok(None)
            }
        },
    )
    .await
    .expect("3rd sync did not issue any IMAP commands");
    tokio::time::sleep(Duration::from_millis(250)).await;

    assert_eq!(mock_imap.fetch_count("INBOX", uid1), uid1_before_sync3);
    assert_eq!(mock_imap.fetch_count("INBOX", uid2), uid2_before_sync3);
    let uid3_after_sync3 = mock_imap.fetch_count("INBOX", uid3);
    let uid3_delta = uid3_after_sync3 - uid3_before_sync3;

    let cmds_sync3: Vec<String> = mock_imap
        .recorded_imap_commands()
        .into_iter()
        .skip(cmds_before_sync3)
        .collect();
    let min_next_uid = uid3 + 1;
    let sync3_fetch_sets: Vec<String> = cmds_sync3
        .iter()
        .filter_map(|cmd| {
            let tokens: Vec<&str> = cmd.split_whitespace().collect();
            if tokens.len() >= 4
                && tokens[1].eq_ignore_ascii_case("UID")
                && tokens[2].eq_ignore_ascii_case("FETCH")
            {
                Some(tokens[3].to_string())
            } else if tokens.len() >= 3 && tokens[1].eq_ignore_ascii_case("FETCH") {
                Some(tokens[2].to_string())
            } else {
                None
            }
        })
        .collect();
    for set_arg in &sync3_fetch_sets {
        assert!(
            set_arg.starts_with(&format!("{min_next_uid}:")) || set_arg == &min_next_uid.to_string(),
            "Sync 3 FETCH must only probe >= UID {min_next_uid} (not existing UIDs 1..={uid3}), got set {set_arg:?} in {cmds_sync3:?}"
        );
    }
    assert!(
        uid3_delta == 0 || (uid3_delta == 1 && !sync3_fetch_sets.is_empty()),
        "Sync 3 uid3 fetch delta must be 0 (UIDNEXT/SEARCH skip) or 1 (RFC 3501 UID FETCH {min_next_uid}:* clamp), got delta={uid3_delta}, cmds={cmds_sync3:?}"
    );

    let (status, list_val) = client
        .get_json(&format!("/api/emails?accountId={account_id}&limit=50"))
        .await
        .expect("GET /api/emails");
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_u64(&list_val, &["total"]), Some(3));
    let emails_after_sync3 = json_array(&list_val, &["emails"]).expect("emails array");
    assert_eq!(emails_after_sync3.len(), 3);
    let ids_after_sync3: BTreeSet<String> = emails_after_sync3.iter().map(extract_id).collect();
    assert_eq!(
        ids_after_sync3, ids_before_sync3,
        "Sync 3 must leave existing uid1/uid2/uid3 rows untouched without replacement or duplication"
    );

    let conn = instance.open_sqlite_readonly().expect("open sqlite RO");
    let db_email_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM emails WHERE account_id = ?1",
            [&account_id],
            |r| r.get(0),
        )
        .expect("count emails");
    assert_eq!(db_email_count, 3);
    let db_distinct_pmids: i64 = conn
        .query_row(
            "SELECT COUNT(DISTINCT provider_message_id) FROM emails WHERE account_id = ?1",
            [&account_id],
            |r| r.get(0),
        )
        .expect("count distinct provider_message_id");
    assert_eq!(db_distinct_pmids, 3);
    let cursor_json: String = conn
        .query_row(
            "SELECT sync_cursor_json FROM email_accounts WHERE id = ?1",
            [&account_id],
            |r| r.get(0),
        )
        .expect("query sync_cursor_json");
    assert!(
        cursor_json.contains("42") && cursor_json.contains(&uid3.to_string()),
        "expected sync_cursor_json to persist uid_validity 42 and highest_uid {uid3}, got: {cursor_json}"
    );
}

#[tokio::test]
async fn t1_f12_03_microsoft_device_code_oauth2_and_delta_sync() {
    let oauth = MockOAuthMailServer::start()
        .await
        .expect("start MockOAuthMailServer");
    oauth.set_ms_pending_polls(1);
    oauth.set_ms_delta_pages(
        "inbox",
        vec![vec![MockGraphDeltaItem::Message(MockGraphMessage {
            id: "ms-msg-1".to_string(),
            folder_id: "inbox".to_string(),
            subject: "MS Graph Delta Welcome".to_string(),
            from_name: Some("Alice Graph".to_string()),
            from_address: "alice@contoso.com".to_string(),
            to: vec![(Some("User".to_string()), "user@axiom-mock.onmicrosoft.com".to_string())],
            cc: vec![],
            received_at: "2026-12-05T12:00:00Z".to_string(),
            body_html: Some("<p>Hello from MS Graph</p>".to_string()),
            body_text: "Hello from MS Graph".to_string(),
            conversation_id: Some("conv-ms-1".to_string()),
            internet_headers: vec![("Message-ID".to_string(), "<ms-1@contoso.com>".to_string())],
            is_read: false,
            attachments: vec![],
        })]],
        "delta-tok-1",
    );

    let (instance, client) = boot_with_oauth_env(&oauth).await;

    let dc_resp = client
        .post_json(
            "/api/accounts/auth/microsoft-device-code",
            &json!({
                "oauthBaseUrl": oauth.ms_oauth_base_url(),
                "graphBaseUrl": oauth.ms_graph_base_url(),
            }),
        )
        .await
        .expect("POST /api/accounts/auth/microsoft-device-code");
    assert_eq!(dc_resp.status(), StatusCode::OK);
    let dc_val: Value = dc_resp.json().await.expect("device code json");
    assert_eq!(
        json_str(&dc_val, &["userCode", "user_code"]),
        Some("AXIOM-9988")
    );
    let device_code = json_str(&dc_val, &["deviceCode", "device_code"])
        .expect("deviceCode")
        .to_string();
    assert!(!device_code.is_empty());
    assert!(json_str(&dc_val, &["verificationUri", "verification_uri"]).is_some());

    // Poll 1 -> authorization_pending
    let poll1 = client
        .post_json(
            "/api/accounts/auth/microsoft-poll",
            &json!({
                "deviceCode": device_code,
                "oauthBaseUrl": oauth.ms_oauth_base_url(),
                "graphBaseUrl": oauth.ms_graph_base_url(),
            }),
        )
        .await
        .expect("poll 1");
    assert_eq!(poll1.status(), StatusCode::OK);
    let poll1_val: Value = poll1.json().await.expect("poll 1 json");
    assert_eq!(json_str(&poll1_val, &["status"]), Some("pending"));

    // Poll 2 -> success + account creation
    let poll2 = client
        .post_json(
            "/api/accounts/auth/microsoft-poll",
            &json!({
                "deviceCode": device_code,
                "oauthBaseUrl": oauth.ms_oauth_base_url(),
                "graphBaseUrl": oauth.ms_graph_base_url(),
            }),
        )
        .await
        .expect("poll 2");
    assert_eq!(poll2.status(), StatusCode::OK);
    let poll2_val: Value = poll2.json().await.expect("poll 2 json");
    assert_eq!(json_str(&poll2_val, &["status"]), Some("success"));
    let account = poll2_val.get("account").expect("account in poll response");
    assert_eq!(
        json_str(account, &["providerType", "provider_type"]),
        Some("microsoft")
    );
    let account_id = extract_id(account);

    let synced = trigger_sync_and_wait_emails(&client, &account_id, 1).await;
    assert_eq!(synced.len(), 1);
    assert_eq!(
        json_str(&synced[0], &["subject"]),
        Some("MS Graph Delta Welcome")
    );

    let conn = instance.open_sqlite_readonly().expect("open sqlite RO");
    let cursor_json: String = conn
        .query_row(
            "SELECT sync_cursor_json FROM email_accounts WHERE id = ?1",
            [&account_id],
            |r| r.get(0),
        )
        .expect("query sync_cursor_json");
    assert!(
        cursor_json.contains("delta-tok-1"),
        "expected delta-tok-1 persisted in sync_cursor_json, got: {cursor_json}"
    );
}

#[tokio::test]
async fn t1_f12_04_gmail_oauth2_exchange_and_history_sync() {
    let oauth = MockOAuthMailServer::start()
        .await
        .expect("start MockOAuthMailServer");
    oauth.set_gmail_profile_email("mock.user@gmail.com");
    oauth.set_gmail_history_id("1000");
    oauth.add_gmail_message(MockGmailMessage {
        id: "gm-1".to_string(),
        thread_id: "gth-1".to_string(),
        label_ids: vec!["INBOX".to_string(), "UNREAD".to_string()],
        internal_date_ms: 1764936000000,
        from: "Sender One <s1@gmail.com>".to_string(),
        to: "mock.user@gmail.com".to_string(),
        cc: None,
        subject: "Gmail Initial Msg".to_string(),
        internet_message_id: Some("<gm-1@gmail.com>".to_string()),
        in_reply_to: None,
        references: None,
        list_unsubscribe: None,
        list_unsubscribe_post: None,
        body_text: Some("First gmail body".to_string()),
        body_html: None,
        attachments: vec![],
    });

    let (instance, client) = boot_with_oauth_env(&oauth).await;

    let url_resp = client
        .post_json(
            "/api/accounts/auth/gmail-url",
            &json!({
                "oauthBaseUrl": oauth.gmail_oauth_base_url(),
            }),
        )
        .await
        .expect("POST /api/accounts/auth/gmail-url");
    assert_eq!(url_resp.status(), StatusCode::OK);
    let url_val: Value = url_resp.json().await.expect("gmail-url json");
    let auth_url = json_str(&url_val, &["authUrl", "auth_url"]).expect("authUrl");
    assert!(!auth_url.is_empty());
    let state = json_str(&url_val, &["state"]).expect("state in gmail-url response");

    let ex_resp = client
        .post_json(
            "/api/accounts/auth/gmail-exchange",
            &json!({
                "code": "mock-auth-code",
                "state": state,
                "oauthBaseUrl": oauth.gmail_oauth_base_url(),
                "apiBaseUrl": oauth.gmail_api_base_url(),
            }),
        )
        .await
        .expect("POST /api/accounts/auth/gmail-exchange");
    assert_eq!(ex_resp.status(), StatusCode::OK);
    let ex_val: Value = ex_resp.json().await.expect("gmail-exchange json");
    assert_eq!(json_str(&ex_val, &["status"]), Some("success"));
    let account = ex_val.get("account").expect("account");
    assert_eq!(
        json_str(account, &["providerType", "provider_type"]),
        Some("google")
    );
    let account_id = extract_id(account);

    let batch1 = trigger_sync_and_wait_emails(&client, &account_id, 1).await;
    assert_eq!(batch1.len(), 1);
    assert_eq!(
        json_str(&batch1[0], &["subject"]),
        Some("Gmail Initial Msg")
    );

    {
        let conn = instance.open_sqlite_readonly().expect("open sqlite RO");
        let cursor1: String = conn
            .query_row(
                "SELECT sync_cursor_json FROM email_accounts WHERE id = ?1",
                [&account_id],
                |r| r.get(0),
            )
            .expect("cursor1");
        assert!(
            cursor1.contains("1000"),
            "expected historyId 1000 in sync_cursor_json: {cursor1}"
        );
    }

    // Add second message and incremental history entry
    oauth.add_gmail_message(MockGmailMessage {
        id: "gm-2".to_string(),
        thread_id: "gth-2".to_string(),
        label_ids: vec!["INBOX".to_string(), "UNREAD".to_string()],
        internal_date_ms: 1764936060000,
        from: "Sender Two <s2@gmail.com>".to_string(),
        to: "mock.user@gmail.com".to_string(),
        cc: None,
        subject: "Gmail Incremental History".to_string(),
        internet_message_id: Some("<gm-2@gmail.com>".to_string()),
        in_reply_to: None,
        references: None,
        list_unsubscribe: None,
        list_unsubscribe_post: None,
        body_text: Some("Incremental body".to_string()),
        body_html: None,
        attachments: vec![],
    });
    oauth.set_gmail_history_id("1005");
    oauth.push_gmail_history_added("1005", "gm-2");

    let batch2 = trigger_sync_and_wait_emails(&client, &account_id, 2).await;
    assert_eq!(batch2.len(), 2);

    let conn = instance.open_sqlite_readonly().expect("open sqlite RO");
    let cursor2: String = conn
        .query_row(
            "SELECT sync_cursor_json FROM email_accounts WHERE id = ?1",
            [&account_id],
            |r| r.get(0),
        )
        .expect("cursor2");
    assert!(
        cursor2.contains("1005"),
        "expected updated historyId 1005 in sync_cursor_json: {cursor2}"
    );
}

#[tokio::test]
async fn t1_f12_05_two_way_sync_propagates_read_and_archive_flags() {
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    let uid1 = mock_imap.add_inbox_email(eml_multipart(
        "sender@example.com",
        "sync2way@example.com",
        "Two Way Flag Check",
        "Mark read and archive me.",
        None,
        None,
        &[],
    ));

    let (_instance, client) = boot_admin_env().await;
    let account_id = create_imap_account(
        &client,
        &mock_imap,
        "sync2way@example.com",
        None,
        &["INBOX"],
        true,
        false,
    )
    .await;

    let emails = trigger_sync_and_wait_emails(&client, &account_id, 1).await;
    let email_id = extract_id(&emails[0]);

    let read_resp = client
        .patch_json(
            &format!("/api/emails/{email_id}/read"),
            &json!({ "isRead": true }),
        )
        .await
        .expect("PATCH /api/emails/{id}/read");
    assert_eq!(read_resp.status(), StatusCode::OK);

    let archive_resp = client
        .post_json(&format!("/api/emails/{email_id}/archive"), &json!({}))
        .await
        .expect("POST /api/emails/{id}/archive");
    assert_eq!(archive_resp.status(), StatusCode::OK);

    let detail = fetch_email_detail(&client, &email_id).await;
    assert_eq!(json_bool(&detail, &["isRead", "is_read"]), Some(true));
    assert_eq!(
        json_bool(&detail, &["isArchived", "is_archived"]),
        Some(true)
    );

    let cmds = mock_imap.recorded_imap_commands();
    let has_store = cmds
        .iter()
        .any(|c| c.to_ascii_uppercase().contains("STORE"));
    let has_move_or_copy = cmds.iter().any(|c| {
        let up = c.to_ascii_uppercase();
        up.contains("MOVE") || up.contains("COPY")
    });
    assert!(
        has_store,
        "expected IMAP STORE command for two_way_sync=true, got: {cmds:?}"
    );
    assert!(
        has_move_or_copy || !mock_imap.folder_messages("Archive").is_empty(),
        "expected IMAP MOVE/COPY to Archive for two_way_sync=true (uid1={uid1}), cmds={cmds:?}"
    );
}

#[tokio::test]
async fn t1_f12_06_owa_cdp_account_folders_and_login() {
    let cdp = MockCdpServer::start().await.expect("start MockCdpServer");
    cdp.set_eval_result("document.title", json!("Outlook - Mail"));
    cdp.set_eval_result(
        "",
        json!({
            "authenticated": true,
            "email": "owa-t1@corp.example.com",
        }),
    );
    cdp.queue_on_enable_response(
        "owa-req-1",
        "https://outlook.office.com/owa/service.svc?action=FindItem",
        200,
        json!({
            "Items": [{
                "ItemId": { "Id": "owa-msg-1" },
                "Subject": "OWA CDP Test Email",
                "From": {
                    "Mailbox": {
                        "Name": "Corp Sender",
                        "EmailAddress": "sender@corp.example.com"
                    }
                },
                "Body": {
                    "BodyType": "Text",
                    "Value": "Hello via OWA CDP"
                }
            }]
        })
        .to_string(),
    );

    let (instance, client) = boot_with_cdp_env(&cdp).await;

    // Omit twoWaySync to verify safe default = false
    let create_resp = client
        .post_json(
            "/api/accounts",
            &json!({
                "providerType": "owa_cdp",
                "emailAddress": "owa-t1@corp.example.com",
                "displayName": "Corporate OWA",
                "credentials": {
                    "owaUrl": "https://outlook.office.com/mail/",
                    "cdpUrl": cdp.base_url(),
                    "cdpWsUrl": cdp.page_ws_url("owa-1"),
                },
                "selectedFolders": ["INBOX"],
                "isEnabled": true,
            }),
        )
        .await
        .expect("POST /api/accounts owa_cdp");
    assert_eq!(create_resp.status(), StatusCode::CREATED);
    let created: Value = create_resp.json().await.expect("created owa_cdp json");
    assert_eq!(
        json_str(&created, &["providerType", "provider_type"]),
        Some("owa_cdp")
    );
    assert_eq!(
        json_bool(&created, &["twoWaySync", "two_way_sync"]),
        Some(false)
    );
    let account_id = extract_id(&created);

    let list_resp = client.get("/api/accounts").await.expect("GET /api/accounts");
    assert_eq!(list_resp.status(), StatusCode::OK);
    let raw_list = list_resp.text().await.expect("accounts text");
    assert!(
        !raw_list.contains(&cdp.page_ws_url("owa-1"))
            && !raw_list.contains("credentialsEnc")
            && !raw_list.contains("smtpConfigEnc"),
        "raw account secret/enc fields leaked in GET /api/accounts: {raw_list}"
    );
    let accounts: Value = serde_json::from_str(&raw_list).expect("accounts json");
    let acc_arr = accounts.as_array().expect("accounts array");
    assert_eq!(acc_arr.len(), 1);
    let acc = &acc_arr[0];
    assert_eq!(
        json_bool(acc, &["hasCredentials", "has_credentials"]),
        Some(true)
    );
    assert!(acc.get("credentials").is_none());

    let (folders_status, folders_val) = client
        .get_json(&format!("/api/accounts/{account_id}/folders"))
        .await
        .expect("GET /api/accounts/{id}/folders");
    assert_eq!(folders_status, StatusCode::OK);
    let folders = folders_val
        .as_array()
        .or_else(|| json_array(&folders_val, &["folders"]))
        .expect("folders array");
    let folder_names: Vec<String> = folders
        .iter()
        .filter_map(|f| {
            json_str(f, &["displayName", "name", "id"])
                .or_else(|| f.as_str())
                .map(|s| s.to_ascii_lowercase())
        })
        .collect();
    assert!(
        folder_names.iter().any(|n| n == "inbox"),
        "expected inbox folder in {folder_names:?}"
    );

    let login_resp = client
        .post_json(
            &format!("/api/accounts/{account_id}/owa-login"),
            &json!({
                "cdpUrl": cdp.base_url(),
                "cdpWsUrl": cdp.page_ws_url("owa-1"),
            }),
        )
        .await
        .expect("POST /api/accounts/{id}/owa-login");
    let login_status = login_resp.status();
    let login_text = login_resp.text().await.expect("owa-login body");
    assert!(
        login_status == StatusCode::OK || login_status == StatusCode::ACCEPTED,
        "owa-login failed ({login_status}): {login_text}"
    );
    let login_val: Value = serde_json::from_str(&login_text).expect("owa-login json");
    assert!(
        login_val.get("status").is_some()
            || login_val.get("message").is_some()
            || login_val.get("success").is_some(),
        "expected status/message/success in owa-login response: {login_val}"
    );

    let sync_resp = client
        .post_json(&format!("/api/accounts/{account_id}/sync"), &json!({}))
        .await
        .expect("POST /api/accounts/{id}/sync");
    let sync_status = sync_resp.status();
    assert!(
        sync_status == StatusCode::OK || sync_status == StatusCode::ACCEPTED,
        "expected 200/202 from owa_cdp sync, got {sync_status}"
    );

    poll_until(
        Duration::from_secs(5),
        Duration::from_millis(100),
        || async {
            let calls = cdp.recorded_calls();
            if !calls.is_empty() {
                Ok(Some(calls))
            } else {
                Ok(None)
            }
        },
    )
    .await
    .expect("expected MockCdpServer to receive CDP calls during owa_cdp login/sync");

    {
        let conn = instance
            .open_sqlite_readonly()
            .expect("open_sqlite_readonly");
        let (provider_type, two_way_sync): (String, i64) = conn
            .query_row(
                "SELECT provider_type, two_way_sync FROM email_accounts WHERE id = ?1",
                [&account_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .expect("query email_accounts");
        assert_eq!(provider_type, "owa_cdp");
        assert_eq!(two_way_sync, 0);
    }

    cdp.shutdown().await;
}

// ════════════════════════════════════════════════════════════════════════════════════════════════
// Feature #13: Ingestion Pipeline, Safe HTML Viewer & Threads (6 Tests)
// ════════════════════════════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn t1_f13_01_full_ai_ingestion_pipeline_actions_crm_rag_ws() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    mock_llm.set_default_analysis_json(
        json!({
            "classification": "actionable",
            "priority": "high",
            "sentiment": "urgent",
            "summary": "Budget approval needed",
            "actionItems": [{ "task": "Approve Q4 budget", "deadline": "2026-12-10" }],
            "topics": ["budget"]
        })
        .to_string(),
    );

    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    mock_imap.add_inbox_email(eml_multipart(
        "Alice <alice@acme.com>",
        "pipeline@example.com",
        "Q4 Budget Approval",
        "Please approve Q4 budget before Dec 10.",
        None,
        None,
        &[],
    ));

    let (instance, client) = boot_admin_env().await;
    let mut ws = client
        .connect_ws_with_ticket()
        .await
        .expect("connect /api/ws");

    let provider_id = create_provider(&client, &mock_llm, "PipelineLLM").await;
    let account_id = create_imap_account(
        &client,
        &mock_imap,
        "pipeline@example.com",
        Some(&provider_id),
        &["INBOX"],
        false,
        false,
    )
    .await;

    let emails = trigger_sync_and_wait_emails(&client, &account_id, 1).await;
    let email_id = extract_id(&emails[0]);
    let analyzed = wait_emails_analyzed(&client, &account_id, 1).await;
    assert_eq!(
        json_str(&analyzed[0], &["analysisStatus", "analysis_status"]),
        Some("completed")
    );

    let detail = fetch_email_detail(&client, &email_id).await;
    assert_eq!(json_str(&detail, &["classification"]), Some("actionable"));
    assert_eq!(json_str(&detail, &["priority"]), Some("high"));

    // Verify WebSocket received at least one pipeline/sync event
    let mut received_ws_event = false;
    for _ in 0..8 {
        if let Some(frame) = ws
            .next_json_timeout(Duration::from_secs(2))
            .await
            .expect("ws read")
        {
            if let Some(ev) = json_str(&frame, &["event"]) {
                if matches!(
                    ev,
                    "email:synced"
                        | "email:analyzing"
                        | "email:analyzed"
                        | "sync:complete"
                        | "ai:queue"
                ) {
                    received_ws_event = true;
                    break;
                }
            }
        } else {
            break;
        }
    }
    assert!(received_ws_event, "expected WS event during ingestion");
    let _ = ws.close().await;

    // Verify Action Item created
    let (act_status, act_val) = client
        .get_json("/api/actions")
        .await
        .expect("GET /api/actions");
    assert_eq!(act_status, StatusCode::OK);
    let actions = act_val
        .as_array()
        .or_else(|| json_array(&act_val, &["actions"]))
        .expect("actions array");
    assert!(
        actions.iter().any(|a| {
            json_str(a, &["title"]) == Some("Approve Q4 budget")
                && json_str(a, &["kind"]) == Some("inbound")
        }),
        "expected inbound action 'Approve Q4 budget' in {actions:?}"
    );

    // Verify CRM Contact updated
    let (c_status, c_val) = client
        .get_json("/api/contacts?search=alice@acme.com")
        .await
        .expect("GET /api/contacts");
    assert_eq!(c_status, StatusCode::OK);
    let contacts = json_array(&c_val, &["contacts"])
        .or_else(|| c_val.as_array())
        .expect("contacts array");
    let alice = contacts
        .iter()
        .find(|c| json_str(c, &["emailAddress", "email_address"]) == Some("alice@acme.com"))
        .expect("alice@acme.com contact");
    assert_eq!(json_i64(alice, &["emailCount", "email_count"]), Some(1));
    let topics_str = alice.get("topics").map(|t| t.to_string()).unwrap_or_default();
    assert!(
        topics_str.contains("budget"),
        "expected 'budget' topic in contact: {alice}"
    );

    // Verify RAG chunks indexed in SQLite RO
    let rag_count: i64 = poll_until(
        Duration::from_secs(10),
        Duration::from_millis(100),
        || async {
            let conn = instance.open_sqlite_readonly()?;
            let cnt: i64 = conn.query_row(
                "SELECT COUNT(*) FROM rag_chunks WHERE email_id = ?1",
                [&email_id],
                |r| r.get(0),
            )?;
            if cnt >= 1 {
                Ok(Some(cnt))
            } else {
                Ok(None)
            }
        },
    )
    .await
    .expect("expected rag_chunks >= 1 for ingested email");
    assert!(rag_count >= 1);
}

#[tokio::test]
async fn t1_f13_02_sent_email_analysis_extracts_commitments_and_followups() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    mock_llm.set_default_analysis_json(
        json!({
            "classification": "informational",
            "priority": "medium",
            "sentiment": "neutral",
            "summary": "Sent contract to Bob",
            "commitments": [{ "task": "Send contract", "deadline": "2026-12-08" }],
            "followUps": [{ "task": "Wait for Bob sign-off", "deadline": "2026-12-09" }],
            "actionItems": []
        })
        .to_string(),
    );

    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    let sent_eml = eml_multipart(
        "me@example.com",
        "bob@partner.com",
        "Contract Sign-off",
        "I will send the final contract by Dec 8; waiting for Bob sign-off.",
        None,
        None,
        &[],
    );
    mock_imap.seed_email("Sent", sent_eml, &["\\Seen"]);

    let (_instance, client) = boot_admin_env().await;
    let provider_id = create_provider(&client, &mock_llm, "SentLLM").await;
    let account_id = create_imap_account(
        &client,
        &mock_imap,
        "me@example.com",
        Some(&provider_id),
        &["INBOX", "Sent"],
        false,
        false,
    )
    .await;

    let _ = trigger_sync_and_wait_emails(&client, &account_id, 1).await;
    let _ = wait_emails_analyzed(&client, &account_id, 1).await;

    let (c_status, c_val) = client
        .get_json("/api/actions?kind=commitment")
        .await
        .expect("GET /api/actions?kind=commitment");
    assert_eq!(c_status, StatusCode::OK);
    let commitments = c_val
        .as_array()
        .or_else(|| json_array(&c_val, &["actions"]))
        .expect("commitments array");
    assert!(
        commitments
            .iter()
            .any(|a| json_str(a, &["title"]) == Some("Send contract")),
        "expected 'Send contract' commitment in {commitments:?}"
    );

    let (f_status, f_val) = client
        .get_json("/api/actions?kind=follow_up")
        .await
        .expect("GET /api/actions?kind=follow_up");
    assert_eq!(f_status, StatusCode::OK);
    let follow_ups = f_val
        .as_array()
        .or_else(|| json_array(&f_val, &["actions"]))
        .expect("follow_ups array");
    assert!(
        follow_ups
            .iter()
            .any(|a| json_str(a, &["title"]) == Some("Wait for Bob sign-off")),
        "expected 'Wait for Bob sign-off' follow_up in {follow_ups:?}"
    );
}

#[tokio::test]
async fn t1_f13_03_thread_grouping_via_headers_and_threads_endpoints() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");

    mock_imap.add_inbox_email(build_threaded_eml(ThreadedEmlSpec {
        from: "alice@ex.com",
        to: "team@ex.com",
        cc: None,
        subject: "Q4 Contract",
        msg_id: "<m1@ex.com>",
        in_reply_to: None,
        references: None,
        body: "Initial proposal",
    }));
    mock_imap.add_inbox_email(build_threaded_eml(ThreadedEmlSpec {
        from: "bob@ex.com",
        to: "team@ex.com",
        cc: None,
        subject: "Re: Q4 Contract",
        msg_id: "<m2@ex.com>",
        in_reply_to: Some("<m1@ex.com>"),
        references: Some("<m1@ex.com>"),
        body: "Looks good, one question.",
    }));
    mock_imap.add_inbox_email(build_threaded_eml(ThreadedEmlSpec {
        from: "alice@ex.com",
        to: "team@ex.com",
        cc: None,
        subject: "Re: Q4 Contract",
        msg_id: "<m3@ex.com>",
        in_reply_to: Some("<m2@ex.com>"),
        references: Some("<m1@ex.com> <m2@ex.com>"),
        body: "Answered above.",
    }));

    let (_instance, client) = boot_admin_env().await;
    let provider_id = create_provider(&client, &mock_llm, "ThreadLLM").await;
    let account_id = create_imap_account(
        &client,
        &mock_imap,
        "team@ex.com",
        Some(&provider_id),
        &["INBOX"],
        false,
        false,
    )
    .await;

    let _ = trigger_sync_and_wait_emails(&client, &account_id, 3).await;

    let (t_status, t_val) = client
        .get_json(&format!("/api/threads?accountId={account_id}"))
        .await
        .expect("GET /api/threads");
    assert_eq!(t_status, StatusCode::OK);
    let threads = json_array(&t_val, &["threads"])
        .or_else(|| t_val.as_array())
        .expect("threads array");
    assert_eq!(threads.len(), 1, "expected 1 grouped thread, got {threads:?}");
    let th = &threads[0];
    assert_eq!(json_i64(th, &["messageCount", "message_count"]), Some(3));
    assert_eq!(json_i64(th, &["unreadCount", "unread_count"]), Some(3));
    let thread_id = json_str(th, &["threadId", "id", "thread_id"])
        .expect("threadId")
        .to_string();

    let (d_status, d_val) = client
        .get_json(&format!("/api/threads/{thread_id}"))
        .await
        .expect("GET /api/threads/{threadId}");
    assert_eq!(d_status, StatusCode::OK);
    let messages = json_array(&d_val, &["messages"]).expect("messages array");
    assert_eq!(messages.len(), 3);
    for msg in messages {
        assert_eq!(
            json_str(msg, &["threadId", "thread_id"]),
            Some(thread_id.as_str())
        );
    }
}

#[tokio::test]
async fn t1_f13_04_safe_html_sanitization_dark_mode_and_hmac_cid_rewrite() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    let png_bytes = png_text_card(64, 32);

    mock_imap.add_inbox_email(eml_multipart(
        "designer@example.com",
        "viewer@example.com",
        "Inline Logo & Light Theme",
        "Hello inline image",
        Some(r#"<div style="background:#ffffff;color:#000000">Hello <img src="cid:logo1"></div>"#),
        None,
        &[EmlAttachment {
            filename: "logo.png",
            content_type: "image/png",
            bytes: &png_bytes,
            content_id: Some("logo1"),
        }],
    ));

    let (_instance, client) = boot_admin_env().await;
    let provider_id = create_provider(&client, &mock_llm, "HtmlLLM").await;
    let account_id = create_imap_account(
        &client,
        &mock_imap,
        "viewer@example.com",
        Some(&provider_id),
        &["INBOX"],
        false,
        false,
    )
    .await;

    let emails = trigger_sync_and_wait_emails(&client, &account_id, 1).await;
    let email_id = extract_id(&emails[0]);
    let detail = fetch_email_detail(&client, &email_id).await;

    let sanitized = json_str(&detail, &["bodyHtmlSanitized", "body_html_sanitized"])
        .expect("bodyHtmlSanitized");
    assert!(
        !sanitized.contains("cid:logo1"),
        "cid:logo1 must be rewritten: {sanitized}"
    );
    let marker = "/api/attachments/download?";
    let start = sanitized
        .find(marker)
        .unwrap_or_else(|| panic!("expected signed download URL in sanitized HTML: {sanitized}"));
    let rest = &sanitized[start..];
    let end = rest
        .find(['"', '\'', ' ', '>'])
        .unwrap_or(rest.len());
    let cid_url = &rest[..end];
    assert!(cid_url.contains("sha256="), "missing sha256 param: {cid_url}");
    assert!(cid_url.contains("exp="), "missing exp param: {cid_url}");
    assert!(cid_url.contains("sig="), "missing sig param: {cid_url}");

    // SignedMediaAuth must allow unauthenticated fetch of rewritten cid URL
    let (dl_status, _hdrs, dl_bytes) = client
        .without_auth()
        .get_bytes(cid_url)
        .await
        .expect("GET signed cid URL");
    assert_eq!(dl_status, StatusCode::OK);
    assert_eq!(dl_bytes, png_bytes);

    // Check dark-mode CSS adaptation variant
    let adapted_html = if let Some(adapted) = json_str(&detail, &["bodyHtmlAdapted", "body_html_adapted"]) {
        adapted.to_string()
    } else {
        let (ds, dv) = client
            .get_json(&format!("/api/emails/{email_id}?theme=dark"))
            .await
            .expect("GET /api/emails/{id}?theme=dark");
        assert_eq!(ds, StatusCode::OK);
        json_str(&dv, &["bodyHtmlAdapted", "body_html_adapted", "bodyHtmlSanitized", "body_html_sanitized"])
            .expect("adapted html")
            .to_string()
    };
    assert!(
        !adapted_html.trim().is_empty(),
        "adapted dark-mode HTML must not be empty"
    );
    assert!(
        adapted_html.contains("Hello"),
        "adapted dark-mode HTML must preserve body content ('Hello'), got: {adapted_html}"
    );
    let lower_adapted = adapted_html.to_ascii_lowercase();
    assert!(
        !lower_adapted.contains("background:#ffffff") && !lower_adapted.contains("background: #ffffff"),
        "expected Smart Dark-Mode CSS to adapt #ffffff light background, got: {adapted_html}"
    );
}

#[tokio::test]
async fn t1_f13_05_email_list_filtering_sorting_and_pagination() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    mock_llm.set_default_analysis_json(
        json!({
            "classification": "actionable",
            "priority": "medium",
            "sentiment": "neutral",
            "summary": "Actionable item",
            "actionItems": []
        })
        .to_string(),
    );
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");

    let (_instance, client) = boot_admin_env().await;
    let provider_id = create_provider(&client, &mock_llm, "FilterLLM").await;
    let account_id = create_imap_account(
        &client,
        &mock_imap,
        "filter@example.com",
        Some(&provider_id),
        &["INBOX"],
        false,
        false,
    )
    .await;

    // Create deterministic rules for classification separation
    let r1 = client
        .post_json(
            "/api/rules",
            &json!({
                "accountId": account_id,
                "priorityOrder": 1,
                "conditionType": "sender_contains",
                "conditionValue": "vip@corp.com",
                "actionType": "force_classification",
                "actionValue": "actionable",
            }),
        )
        .await
        .expect("rule 1");
    assert!(r1.status().is_success());
    let r2 = client
        .post_json(
            "/api/rules",
            &json!({
                "accountId": account_id,
                "priorityOrder": 2,
                "conditionType": "sender_contains",
                "conditionValue": "promo@ads.com",
                "actionType": "force_classification",
                "actionValue": "marketing",
            }),
        )
        .await
        .expect("rule 2");
    assert!(r2.status().is_success());

    for i in 1..=3 {
        mock_imap.add_inbox_email(eml_multipart(
            "vip@corp.com",
            "filter@example.com",
            &format!("Actionable Task {i}"),
            "Please review",
            None,
            None,
            &[],
        ));
    }
    for i in 1..=2 {
        mock_imap.add_inbox_email(eml_multipart(
            "promo@ads.com",
            "filter@example.com",
            &format!("Newsletter {i}"),
            "Special offer",
            None,
            None,
            &[],
        ));
    }

    let _ = trigger_sync_and_wait_emails(&client, &account_id, 5).await;
    let _ = wait_emails_analyzed(&client, &account_id, 5).await;

    let (s1, p1) = client
        .get_json(&format!(
            "/api/emails?accountId={account_id}&classification=actionable&sort=smart&limit=2&offset=0"
        ))
        .await
        .expect("page 1");
    assert_eq!(s1, StatusCode::OK);
    let e1 = json_array(&p1, &["emails"]).expect("emails p1");
    assert_eq!(e1.len(), 2);
    assert_eq!(json_u64(&p1, &["total"]), Some(3));
    assert!(json_str(&p1, &["oldestEmailAt", "oldest_email_at"]).is_some());
    for item in e1 {
        assert_eq!(json_str(item, &["classification"]), Some("actionable"));
    }

    let (s2, p2) = client
        .get_json(&format!(
            "/api/emails?accountId={account_id}&classification=actionable&sort=smart&limit=2&offset=2"
        ))
        .await
        .expect("page 2");
    assert_eq!(s2, StatusCode::OK);
    let e2 = json_array(&p2, &["emails"]).expect("emails p2");
    assert_eq!(e2.len(), 1);
    assert_eq!(json_u64(&p2, &["total"]), Some(3));
    assert_eq!(json_str(&e2[0], &["classification"]), Some("actionable"));
}

#[tokio::test]
async fn t1_f13_06_attachment_download_and_streaming_zip() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");

    let pdf_bytes = pdf_digital(&[DIGITAL_PDF_SAMPLE_PAGE]);
    let notes_bytes = b"Pipeline notes content".to_vec();

    mock_imap.add_inbox_email(eml_multipart(
        "docs@example.com",
        "att@example.com",
        "Two Attachments",
        "See attached files.",
        None,
        None,
        &[
            EmlAttachment {
                filename: "report.pdf",
                content_type: "application/pdf",
                bytes: &pdf_bytes,
                content_id: None,
            },
            EmlAttachment {
                filename: "notes.txt",
                content_type: "text/plain",
                bytes: &notes_bytes,
                content_id: None,
            },
        ],
    ));

    let (_instance, client) = boot_admin_env().await;
    let provider_id = create_provider(&client, &mock_llm, "AttLLM").await;
    let account_id = create_imap_account(
        &client,
        &mock_imap,
        "att@example.com",
        Some(&provider_id),
        &["INBOX"],
        false,
        false,
    )
    .await;

    let emails = trigger_sync_and_wait_emails(&client, &account_id, 1).await;
    let email_id = extract_id(&emails[0]);
    let detail = fetch_email_detail(&client, &email_id).await;
    let attachments = json_array(&detail, &["attachments"]).expect("attachments array");
    assert_eq!(attachments.len(), 2);

    let pdf_att = attachments
        .iter()
        .find(|a| json_str(a, &["originalFilename", "original_filename", "filename"]) == Some("report.pdf"))
        .expect("report.pdf attachment meta");
    let att_id = extract_id(pdf_att);

    let (dl_status, dl_headers, dl_bytes) = client
        .get_bytes(&format!(
            "/api/emails/{email_id}/attachments/{att_id}/download"
        ))
        .await
        .expect("single attachment download");
    assert_eq!(dl_status, StatusCode::OK);
    let disp = dl_headers
        .get("content-disposition")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        disp.starts_with("attachment;"),
        "expected attachment Content-Disposition, got: {disp:?}"
    );
    assert_eq!(dl_bytes, pdf_bytes);

    let (zip_status, zip_headers, zip_bytes) = client
        .get_bytes(&format!("/api/emails/{email_id}/attachments/download-all"))
        .await
        .expect("download-all ZIP");
    assert_eq!(zip_status, StatusCode::OK);
    let ct = zip_headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        ct.contains("application/zip"),
        "expected application/zip, got: {ct:?}"
    );

    let mut archive = ZipArchive::new(Cursor::new(zip_bytes)).expect("parse ZIP");
    assert_eq!(archive.len(), 2);

    let mut seen_pdf = false;
    let mut seen_notes = false;
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).expect("zip entry");
        let mut buf = Vec::new();
        entry.read_to_end(&mut buf).expect("read zip entry");
        if entry.name().ends_with("report.pdf") {
            assert_eq!(buf, pdf_bytes);
            seen_pdf = true;
        } else if entry.name().ends_with("notes.txt") {
            assert_eq!(buf, notes_bytes);
            seen_notes = true;
        }
    }
    assert!(seen_pdf && seen_notes, "ZIP missing expected entries");
}

// ════════════════════════════════════════════════════════════════════════════════════════════════
// Feature #14: Outbound Mail & Durable Undo-Send (5 Tests)
// ════════════════════════════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn t1_f14_01_compose_send_undo_window_and_smtp_delivery() {
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    let (_instance, client) = boot_admin_env().await;

    let set_resp = client
        .put_json("/api/settings", &json!({ "undoSendSeconds": 1 }))
        .await
        .expect("PUT /api/settings");
    assert_eq!(set_resp.status(), StatusCode::OK);

    let account_id = create_imap_account(
        &client,
        &mock_imap,
        "sender@example.com",
        None,
        &["INBOX"],
        false,
        false,
    )
    .await;

    let send_resp = client
        .post_json(
            "/api/compose/send",
            &json!({
                "accountId": account_id,
                "to": [{ "address": "bob@example.com" }],
                "subject": "Hello",
                "bodyMarkdown": "Hi Bob",
            }),
        )
        .await
        .expect("POST /api/compose/send");
    assert!(send_resp.status().is_success());
    let send_val: Value = send_resp.json().await.expect("send json");
    let pending_id = json_str(&send_val, &["pendingId", "pending_id"])
        .expect("pendingId")
        .to_string();
    assert_eq!(json_i64(&send_val, &["undoDelay", "undo_delay"]), Some(1));
    assert_eq!(json_str(&send_val, &["status"]), Some("queued_undo"));

    let (p_status, p_val) = client
        .get_json("/api/compose/pending")
        .await
        .expect("GET /api/compose/pending");
    assert_eq!(p_status, StatusCode::OK);
    let pending = p_val
        .as_array()
        .or_else(|| json_array(&p_val, &["pending"]))
        .expect("pending array");
    assert!(
        pending.iter().any(|p| json_str(p, &["id"]) == Some(&pending_id)),
        "expected {pending_id} in immediate /pending: {pending:?}"
    );

    let delivered = poll_until(
        Duration::from_secs(10),
        Duration::from_millis(100),
        || async {
            let msgs = mock_imap.captured_smtp();
            if msgs.len() == 1 {
                Ok(Some(msgs))
            } else {
                Ok(None)
            }
        },
    )
    .await
    .expect("timed out waiting for SMTP delivery");

    assert!(delivered[0].rcpt_to.iter().any(|r| r.contains("bob@example.com")));
    assert!(delivered[0].raw_text.contains("Hello"));
    assert!(delivered[0].raw_text.contains("Hi Bob"));

    let (after_status, after_val) = client
        .get_json("/api/compose/pending")
        .await
        .expect("GET /api/compose/pending after delivery");
    assert_eq!(after_status, StatusCode::OK);
    let after_arr = after_val
        .as_array()
        .or_else(|| json_array(&after_val, &["pending"]))
        .expect("pending array");
    assert!(
        !after_arr.iter().any(|p| json_str(p, &["id"]) == Some(&pending_id)),
        "delivered item must leave /api/compose/pending"
    );
}

#[tokio::test]
async fn t1_f14_02_compose_cancel_within_undo_window_prevents_delivery() {
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    let (instance, client) = boot_admin_env().await;

    let set_resp = client
        .put_json("/api/settings", &json!({ "undoSendSeconds": 5 }))
        .await
        .expect("PUT /api/settings");
    assert_eq!(set_resp.status(), StatusCode::OK);

    let account_id = create_imap_account(
        &client,
        &mock_imap,
        "sender@example.com",
        None,
        &["INBOX"],
        false,
        false,
    )
    .await;

    let send_resp = client
        .post_json(
            "/api/compose/send",
            &json!({
                "accountId": account_id,
                "to": [{ "address": "bob@example.com" }],
                "subject": "Abort This",
                "bodyMarkdown": "Should never arrive",
            }),
        )
        .await
        .expect("POST /api/compose/send");
    assert!(send_resp.status().is_success());
    let send_val: Value = send_resp.json().await.expect("send json");
    let pending_id = json_str(&send_val, &["pendingId", "pending_id"])
        .expect("pendingId")
        .to_string();

    let cancel_resp = client
        .post_json(&format!("/api/compose/cancel/{pending_id}"), &json!({}))
        .await
        .expect("POST /api/compose/cancel/{id}");
    assert_eq!(cancel_resp.status(), StatusCode::OK);
    let cancel_val: Value = cancel_resp.json().await.expect("cancel json");
    assert_eq!(json_bool(&cancel_val, &["success"]), Some(true));
    assert_eq!(json_str(&cancel_val, &["status"]), Some("cancelled"));

    let (p_status, p_val) = client
        .get_json("/api/compose/pending")
        .await
        .expect("GET /api/compose/pending");
    assert_eq!(p_status, StatusCode::OK);
    let pending = p_val
        .as_array()
        .or_else(|| json_array(&p_val, &["pending"]))
        .expect("pending array");
    assert!(!pending.iter().any(|p| json_str(p, &["id"]) == Some(&pending_id)));

    // Wait past the 5s undo window to guarantee dispatcher did not send cancelled item
    tokio::time::sleep(Duration::from_millis(5500)).await;
    assert!(
        mock_imap.captured_smtp().is_empty(),
        "cancelled outbound mail was unexpectedly sent"
    );

    let conn = instance.open_sqlite_readonly().expect("open sqlite RO");
    let db_status: String = conn
        .query_row(
            "SELECT status FROM outbound_queue WHERE id = ?1",
            [&pending_id],
            |r| r.get(0),
        )
        .expect("query outbound_queue status");
    assert_eq!(db_status, "cancelled");
}

#[tokio::test]
async fn t1_f14_03_compose_reply_and_reply_all_headers() {
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    mock_imap.add_inbox_email(build_threaded_eml(ThreadedEmlSpec {
        from: "alice@ex.com",
        to: "me@ex.com, carol@ex.com",
        cc: Some("dave@ex.com"),
        subject: "Project Update",
        msg_id: "<orig-1@ex.com>",
        in_reply_to: None,
        references: None,
        body: "Original update body",
    }));

    let (_instance, client) = boot_admin_env().await;
    let set_resp = client
        .put_json("/api/settings", &json!({ "undoSendSeconds": 0 }))
        .await
        .expect("PUT /api/settings");
    assert_eq!(set_resp.status(), StatusCode::OK);

    let account_id = create_imap_account(
        &client,
        &mock_imap,
        "me@ex.com",
        None,
        &["INBOX"],
        false,
        false,
    )
    .await;

    let emails = trigger_sync_and_wait_emails(&client, &account_id, 1).await;
    let email_id = extract_id(&emails[0]);

    let reply_resp = client
        .post_json(
            &format!("/api/compose/reply/{email_id}"),
            &json!({
                "bodyMarkdown": "Noted",
                "replyAll": true,
            }),
        )
        .await
        .expect("POST /api/compose/reply/{id}");
    assert!(reply_resp.status().is_success());

    let delivered = poll_until(
        Duration::from_secs(10),
        Duration::from_millis(100),
        || async {
            let msgs = mock_imap.captured_smtp();
            if msgs.len() == 1 {
                Ok(Some(msgs))
            } else {
                Ok(None)
            }
        },
    )
    .await
    .expect("timed out waiting for reply SMTP delivery");

    let msg = &delivered[0];
    assert!(
        msg.rcpt_to.iter().any(|r| r.contains("alice@ex.com")),
        "missing To recipient alice@ex.com: {:?}",
        msg.rcpt_to
    );
    assert!(
        msg.rcpt_to.iter().any(|r| r.contains("carol@ex.com")),
        "missing Reply-All recipient carol@ex.com: {:?}",
        msg.rcpt_to
    );
    assert!(
        msg.rcpt_to.iter().any(|r| r.contains("dave@ex.com")),
        "missing Reply-All recipient dave@ex.com: {:?}",
        msg.rcpt_to
    );
    assert!(
        !msg.rcpt_to.iter().any(|r| r.contains("me@ex.com")),
        "own address me@ex.com should be excluded from Reply-All recipients: {:?}",
        msg.rcpt_to
    );
    assert!(
        msg.raw_text.contains("Re: Project Update"),
        "expected Re: subject in raw SMTP: {}",
        msg.raw_text
    );
    assert!(
        msg.raw_text.contains("<orig-1@ex.com>"),
        "expected In-Reply-To <orig-1@ex.com> in raw SMTP: {}",
        msg.raw_text
    );
    assert!(msg.raw_text.contains("Noted"));
}

#[tokio::test]
async fn t1_f14_04_compose_forward_preserves_original_body() {
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    mock_imap.add_inbox_email(eml_multipart(
        "vendor@ex.com",
        "me@ex.com",
        "Invoice",
        "Total $100",
        None,
        None,
        &[],
    ));

    let (_instance, client) = boot_admin_env().await;
    let set_resp = client
        .put_json("/api/settings", &json!({ "undoSendSeconds": 0 }))
        .await
        .expect("PUT /api/settings");
    assert_eq!(set_resp.status(), StatusCode::OK);

    let account_id = create_imap_account(
        &client,
        &mock_imap,
        "me@ex.com",
        None,
        &["INBOX"],
        false,
        false,
    )
    .await;

    let emails = trigger_sync_and_wait_emails(&client, &account_id, 1).await;
    let email_id = extract_id(&emails[0]);

    let fwd_resp = client
        .post_json(
            &format!("/api/compose/forward/{email_id}"),
            &json!({
                "to": [{ "address": "finance@ex.com" }],
                "bodyMarkdown": "Please pay",
            }),
        )
        .await
        .expect("POST /api/compose/forward/{id}");
    assert!(fwd_resp.status().is_success());

    let delivered = poll_until(
        Duration::from_secs(10),
        Duration::from_millis(100),
        || async {
            let msgs = mock_imap.captured_smtp();
            if msgs.len() == 1 {
                Ok(Some(msgs))
            } else {
                Ok(None)
            }
        },
    )
    .await
    .expect("timed out waiting for forward SMTP delivery");

    let msg = &delivered[0];
    assert!(msg.rcpt_to.iter().any(|r| r.contains("finance@ex.com")));
    assert!(
        msg.raw_text.contains("Fwd: Invoice"),
        "expected Fwd: Invoice subject: {}",
        msg.raw_text
    );
    assert!(msg.raw_text.contains("Please pay"));
    assert!(msg.raw_text.contains("Total $100"));
}

#[tokio::test]
async fn t1_f14_05_save_provider_draft_and_save_new_draft() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    mock_llm.set_default_chat_response("Thanks, we will review this shortly.");
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    mock_imap.add_inbox_email(eml_multipart(
        "client@ex.com",
        "drafts@ex.com",
        "Need Quote",
        "Can you send a Q4 quote?",
        None,
        None,
        &[],
    ));

    let (_instance, client) = boot_admin_env().await;
    let provider_id = create_provider(&client, &mock_llm, "DraftLLM").await;
    let account_id = create_imap_account(
        &client,
        &mock_imap,
        "drafts@ex.com",
        Some(&provider_id),
        &["INBOX"],
        false,
        true,
    )
    .await;

    let emails = trigger_sync_and_wait_emails(&client, &account_id, 1).await;
    let email_id = extract_id(&emails[0]);
    let _ = wait_emails_analyzed(&client, &account_id, 1).await;

    let save_reply_resp = client
        .post_json(
            &format!("/api/compose/save-provider-draft/{email_id}"),
            &json!({
                "bodyMarkdown": "Draft reply text",
            }),
        )
        .await
        .expect("POST /api/compose/save-provider-draft/{id}");
    assert_eq!(save_reply_resp.status(), StatusCode::OK);
    let r1: Value = save_reply_resp.json().await.expect("save-provider-draft json");
    assert_eq!(json_bool(&r1, &["success"]), Some(true));

    let save_new_resp = client
        .post_json(
            "/api/compose/save-new-draft",
            &json!({
                "accountId": account_id,
                "to": [{ "address": "new@ex.com" }],
                "subject": "New Draft",
                "bodyMarkdown": "Fresh draft body",
            }),
        )
        .await
        .expect("POST /api/compose/save-new-draft");
    assert_eq!(save_new_resp.status(), StatusCode::OK);
    let r2: Value = save_new_resp.json().await.expect("save-new-draft json");
    assert_eq!(json_bool(&r2, &["success"]), Some(true));

    let drafts = mock_imap.drafts();
    assert_eq!(drafts.len(), 2, "expected 2 IMAP drafts appended");
    for d in &drafts {
        assert!(
            d.flags.iter().any(|f| f.eq_ignore_ascii_case("\\Draft")),
            "expected \\Draft flag on appended draft: {:?}",
            d.flags
        );
    }
    let combined: String = drafts
        .iter()
        .map(|d| String::from_utf8_lossy(&d.raw_rfc5322).into_owned())
        .collect::<Vec<_>>()
        .join("\n---\n");
    assert!(combined.contains("Draft reply text"));
    assert!(combined.contains("Fresh draft body"));
}

// ════════════════════════════════════════════════════════════════════════════════════════════════
// Feature #15: Contacts CRM, Filter Rules & Email Templates (5 Tests)
// ════════════════════════════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn t1_f15_01_contact_list_policy_update_and_allow_remote_images() {
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    mock_imap.add_inbox_email(eml_multipart(
        "Alice Smith <alice@client.com>",
        "crm@example.com",
        "Account Check-in",
        "Hello from Alice.",
        None,
        None,
        &[],
    ));

    let (_instance, client) = boot_admin_env().await;
    let account_id = create_imap_account(
        &client,
        &mock_imap,
        "crm@example.com",
        None,
        &["INBOX"],
        false,
        false,
    )
    .await;

    let _ = trigger_sync_and_wait_emails(&client, &account_id, 1).await;

    let (list_status, list_val) = client
        .get_json("/api/contacts?search=alice")
        .await
        .expect("GET /api/contacts");
    assert_eq!(list_status, StatusCode::OK);
    let contacts = json_array(&list_val, &["contacts"])
        .or_else(|| list_val.as_array())
        .expect("contacts array");
    let alice = contacts
        .iter()
        .find(|c| json_str(c, &["emailAddress", "email_address"]) == Some("alice@client.com"))
        .expect("alice@client.com contact");
    let cid = extract_id(alice);

    let patch_resp = client
        .patch_json(
            &format!("/api/contacts/{cid}"),
            &json!({
                "policy": "vip",
                "allowRemoteImages": true,
                "notes": "Key client",
            }),
        )
        .await
        .expect("PATCH /api/contacts/{id}");
    assert_eq!(patch_resp.status(), StatusCode::OK);

    let (get_status, fetched) = client
        .get_json(&format!("/api/contacts/{cid}"))
        .await
        .expect("GET /api/contacts/{id}");
    assert_eq!(get_status, StatusCode::OK);
    assert_eq!(json_str(&fetched, &["policy"]), Some("vip"));
    assert_eq!(
        json_bool(&fetched, &["allowRemoteImages", "allow_remote_images"]),
        Some(true)
    );
    assert_eq!(json_str(&fetched, &["notes"]), Some("Key client"));
}

#[tokio::test]
async fn t1_f15_02_list_unsubscribe_extracted_into_contact_crm() {
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    mock_imap.add_inbox_email(eml_multipart(
        "news@lists.example.com",
        "sub@example.com",
        "Weekly Digest",
        "Newsletter body",
        None,
        Some("https://lists.example.com/unsub?id=42"),
        &[],
    ));

    let (_instance, client) = boot_admin_env().await;
    let account_id = create_imap_account(
        &client,
        &mock_imap,
        "sub@example.com",
        None,
        &["INBOX"],
        false,
        false,
    )
    .await;

    let _ = trigger_sync_and_wait_emails(&client, &account_id, 1).await;

    let (status, val) = client
        .get_json("/api/contacts?search=lists.example.com")
        .await
        .expect("GET /api/contacts");
    assert_eq!(status, StatusCode::OK);
    let contacts = json_array(&val, &["contacts"])
        .or_else(|| val.as_array())
        .expect("contacts array");
    let contact = contacts
        .iter()
        .find(|c| json_str(c, &["emailAddress", "email_address"]) == Some("news@lists.example.com"))
        .expect("news@lists.example.com contact");
    let unsub = json_str(contact, &["unsubscribeUrl", "unsubscribe_url"]).unwrap_or("");
    assert!(
        unsub.contains("https://lists.example.com/unsub?id=42"),
        "expected List-Unsubscribe URL in contact, got: {unsub:?}"
    );
}

#[tokio::test]
async fn t1_f15_03_contact_purge_atomic_cascade() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    mock_llm.set_default_analysis_json(
        json!({
            "classification": "actionable",
            "priority": "medium",
            "sentiment": "neutral",
            "summary": "Review bulk item",
            "actionItems": [{ "task": "Review bulk item", "deadline": "2026-12-12" }]
        })
        .to_string(),
    );
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");

    for i in 1..=3 {
        let att_bytes = format!("attachment payload {i}").into_bytes();
        mock_imap.add_inbox_email(eml_multipart(
            "bulk@news.com",
            "purge@example.com",
            &format!("Bulk Mail {i}"),
            &format!("Bulk content {i}"),
            None,
            None,
            &[EmlAttachment {
                filename: &format!("bulk_{i}.txt"),
                content_type: "text/plain",
                bytes: &att_bytes,
                content_id: None,
            }],
        ));
    }
    mock_imap.add_inbox_email(eml_multipart(
        "keep@partner.com",
        "purge@example.com",
        "Keep Partner Mail",
        "Important partner update",
        None,
        None,
        &[],
    ));

    let (instance, client) = boot_admin_env().await;
    let provider_id = create_provider(&client, &mock_llm, "PurgeLLM").await;
    let account_id = create_imap_account(
        &client,
        &mock_imap,
        "purge@example.com",
        Some(&provider_id),
        &["INBOX"],
        false,
        false,
    )
    .await;

    let _ = trigger_sync_and_wait_emails(&client, &account_id, 4).await;
    let analyzed = wait_emails_analyzed(&client, &account_id, 4).await;
    for e in &analyzed {
        assert_eq!(
            json_str(e, &["analysisStatus", "analysis_status"]),
            Some("completed"),
            "expected all emails analyzed before purge: {e}"
        );
    }
    let bulk_email_ids: Vec<String> = analyzed
        .iter()
        .filter(|e| json_str(e, &["fromAddress", "from_address"]) == Some("bulk@news.com"))
        .map(extract_id)
        .collect();
    assert_eq!(bulk_email_ids.len(), 3, "expected 3 bulk@news.com emails");
    let keep_email_id = analyzed
        .iter()
        .find(|e| json_str(e, &["fromAddress", "from_address"]) == Some("keep@partner.com"))
        .map(extract_id)
        .expect("keep@partner.com email");

    let (act_before_st, act_before_val) = client
        .get_json("/api/actions")
        .await
        .expect("GET /api/actions before purge");
    assert_eq!(act_before_st, StatusCode::OK);
    let actions_before = act_before_val
        .as_array()
        .or_else(|| json_array(&act_before_val, &["actions"]))
        .expect("actions_before array");
    let bulk_actions_before = actions_before
        .iter()
        .filter(|a| {
            json_str(a, &["sourceId", "source_id"])
                .is_some_and(|sid| bulk_email_ids.iter().any(|b| b == sid))
        })
        .count();
    assert_eq!(
        bulk_actions_before, 3,
        "expected 3 pre-purge action_items for bulk@news.com emails in {actions_before:?}"
    );
    assert!(
        actions_before.iter().any(|a| {
            json_str(a, &["sourceId", "source_id"]) == Some(keep_email_id.as_str())
        }),
        "expected pre-purge action_item for keep@partner.com in {actions_before:?}"
    );

    let (c_status, c_val) = client
        .get_json("/api/contacts?search=bulk@news.com")
        .await
        .expect("GET /api/contacts");
    assert_eq!(c_status, StatusCode::OK);
    let contacts = json_array(&c_val, &["contacts"])
        .or_else(|| c_val.as_array())
        .expect("contacts array");
    let bulk_contact = contacts
        .iter()
        .find(|c| json_str(c, &["emailAddress", "email_address"]) == Some("bulk@news.com"))
        .expect("bulk@news.com contact");
    let bulk_cid = extract_id(bulk_contact);

    let purge_resp = client
        .delete(&format!("/api/contacts/{bulk_cid}/purge"))
        .await
        .expect("DELETE /api/contacts/{id}/purge");
    assert_eq!(purge_resp.status(), StatusCode::OK);
    let purge_val: Value = purge_resp.json().await.expect("purge json");
    assert_eq!(json_bool(&purge_val, &["success"]), Some(true));
    assert_eq!(
        json_i64(&purge_val, &["emailsDeleted", "emails_deleted"]),
        Some(3)
    );

    let (e_status, e_val) = client
        .get_json(&format!("/api/emails?accountId={account_id}&limit=50"))
        .await
        .expect("GET /api/emails");
    assert_eq!(e_status, StatusCode::OK);
    let remaining = json_array(&e_val, &["emails"]).expect("emails array");
    assert_eq!(remaining.len(), 1);
    assert_eq!(
        json_str(&remaining[0], &["fromAddress", "from_address"]),
        Some("keep@partner.com")
    );

    let conn = instance.open_sqlite_readonly().expect("open sqlite RO");
    let bulk_emails_cnt: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM emails WHERE from_address = 'bulk@news.com'",
            [],
            |r| r.get(0),
        )
        .expect("count bulk emails");
    assert_eq!(bulk_emails_cnt, 0);

    let bulk_rag_cnt: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM rag_chunks WHERE sender LIKE '%bulk@news.com%'",
            [],
            |r| r.get(0),
        )
        .expect("count bulk rag_chunks");
    assert_eq!(bulk_rag_cnt, 0);

    let (act_after_st, act_after_val) = client
        .get_json("/api/actions")
        .await
        .expect("GET /api/actions after purge");
    assert_eq!(act_after_st, StatusCode::OK);
    let actions_after = act_after_val
        .as_array()
        .or_else(|| json_array(&act_after_val, &["actions"]))
        .expect("actions_after array");
    assert!(
        !actions_after.iter().any(|a| {
            json_str(a, &["sourceId", "source_id"])
                .is_some_and(|sid| bulk_email_ids.iter().any(|b| b == sid))
                || json_str(a, &["emailFrom", "email_from"])
                    .is_some_and(|f| f.contains("bulk@news.com"))
        }),
        "purged contact bulk@news.com actions must not appear in GET /api/actions: {actions_after:?}"
    );
    assert!(
        actions_after.iter().any(|a| {
            json_str(a, &["sourceId", "source_id"]) == Some(keep_email_id.as_str())
        }),
        "keep@partner.com action must remain intact after bulk@news.com purge: {actions_after:?}"
    );

    let orphan_email_actions: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM action_items WHERE source_type = 'email' AND source_id NOT IN (SELECT id FROM emails)",
            [],
            |r| r.get(0),
        )
        .expect("count orphan email action_items");
    assert_eq!(
        orphan_email_actions, 0,
        "action_items must have zero orphaned email rows after contact purge"
    );

    let keep_action_cnt: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM action_items WHERE source_type = 'email' AND source_id = ?1",
            [&keep_email_id],
            |r| r.get(0),
        )
        .expect("count keep@partner.com action_items");
    assert_eq!(
        keep_action_cnt, 1,
        "keep@partner.com action_item must remain in action_items after purge"
    );
}

#[tokio::test]
async fn t1_f15_04_filter_rules_crud_and_account_scoping() {
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    let (_instance, client) = boot_admin_env().await;

    let acc1 = create_imap_account(
        &client,
        &mock_imap,
        "rules@example.com",
        None,
        &["INBOX"],
        false,
        false,
    )
    .await;

    let global_resp = client
        .post_json(
            "/api/rules",
            &json!({
                "priorityOrder": 20,
                "conditionType": "has_header",
                "conditionValue": "X-Priority",
                "actionType": "add_label",
                "actionValue": "important",
                "isEnabled": true,
            }),
        )
        .await
        .expect("POST /api/rules global");
    assert_eq!(global_resp.status(), StatusCode::CREATED);
    let global_val: Value = global_resp.json().await.expect("global rule json");
    let global_id = extract_id(&global_val);

    let scoped_resp = client
        .post_json(
            "/api/rules",
            &json!({
                "accountId": acc1,
                "priorityOrder": 10,
                "conditionType": "sender_contains",
                "conditionValue": "boss",
                "actionType": "force_priority",
                "actionValue": "high",
                "isEnabled": true,
            }),
        )
        .await
        .expect("POST /api/rules scoped");
    assert_eq!(scoped_resp.status(), StatusCode::CREATED);
    let scoped_val: Value = scoped_resp.json().await.expect("scoped rule json");
    let scoped_id = extract_id(&scoped_val);

    let (list_status, list_val) = client
        .get_json(&format!("/api/rules?accountId={acc1}"))
        .await
        .expect("GET /api/rules");
    assert_eq!(list_status, StatusCode::OK);
    let rules = list_val
        .as_array()
        .or_else(|| json_array(&list_val, &["rules"]))
        .expect("rules array");
    assert!(rules.len() >= 2);

    let pos_scoped = rules
        .iter()
        .position(|r| extract_id(r) == scoped_id)
        .expect("scoped rule present");
    let pos_global = rules
        .iter()
        .position(|r| extract_id(r) == global_id)
        .expect("global rule present");
    assert!(
        pos_scoped < pos_global,
        "expected priorityOrder 10 before 20 in {rules:?}"
    );

    let put_resp = client
        .put_json(
            &format!("/api/rules/{scoped_id}"),
            &json!({
                "priorityOrder": 5,
                "conditionType": "sender_contains",
                "conditionValue": "ceo",
                "actionType": "force_priority",
                "actionValue": "high",
                "isEnabled": false,
            }),
        )
        .await
        .expect("PUT /api/rules/{id}");
    assert_eq!(put_resp.status(), StatusCode::OK);
    let updated: Value = put_resp.json().await.expect("updated rule json");
    assert_eq!(
        json_i64(&updated, &["priorityOrder", "priority_order"]),
        Some(5)
    );
    assert_eq!(
        json_bool(&updated, &["isEnabled", "is_enabled"]),
        Some(false)
    );

    let del_resp = client
        .delete(&format!("/api/rules/{scoped_id}"))
        .await
        .expect("DELETE /api/rules/{id}");
    assert_eq!(del_resp.status(), StatusCode::OK);
    let del_val: Value = del_resp.json().await.expect("delete rule json");
    assert_eq!(json_bool(&del_val, &["success"]), Some(true));

    let (after_status, after_val) = client
        .get_json(&format!("/api/rules?accountId={acc1}"))
        .await
        .expect("GET /api/rules after delete");
    assert_eq!(after_status, StatusCode::OK);
    let after_rules = after_val
        .as_array()
        .or_else(|| json_array(&after_val, &["rules"]))
        .expect("after rules array");
    assert!(!after_rules.iter().any(|r| extract_id(r) == scoped_id));
}

#[tokio::test]
async fn t1_f15_05_email_templates_crud_and_account_scoping() {
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    let (_instance, client) = boot_admin_env().await;

    let acc1 = create_imap_account(
        &client,
        &mock_imap,
        "templates@example.com",
        None,
        &["INBOX"],
        false,
        false,
    )
    .await;

    let create_resp = client
        .post_json(
            "/api/templates",
            &json!({
                "accountId": acc1,
                "name": "Welcome",
                "subject": "Hello",
                "bodyMarkdown": "Hi {{name}}",
                "shortcut": "/welcome",
            }),
        )
        .await
        .expect("POST /api/templates");
    assert_eq!(create_resp.status(), StatusCode::CREATED);
    let created: Value = create_resp.json().await.expect("created template json");
    let tid = extract_id(&created);

    let (list_status, list_val) = client
        .get_json(&format!("/api/templates?accountId={acc1}"))
        .await
        .expect("GET /api/templates");
    assert_eq!(list_status, StatusCode::OK);
    let templates = list_val
        .as_array()
        .or_else(|| json_array(&list_val, &["templates"]))
        .expect("templates array");
    assert!(
        templates
            .iter()
            .any(|t| extract_id(t) == tid && json_str(t, &["name"]) == Some("Welcome")),
        "expected Welcome template in {templates:?}"
    );

    let put_resp = client
        .put_json(
            &format!("/api/templates/{tid}"),
            &json!({
                "name": "Welcome v2",
                "subject": "Hello {{name}}",
                "bodyMarkdown": "Hello {{name}}, welcome!",
                "shortcut": "/welcome",
            }),
        )
        .await
        .expect("PUT /api/templates/{id}");
    assert_eq!(put_resp.status(), StatusCode::OK);
    let updated: Value = put_resp.json().await.expect("updated template json");
    assert_eq!(json_str(&updated, &["name"]), Some("Welcome v2"));

    let del_resp = client
        .delete(&format!("/api/templates/{tid}"))
        .await
        .expect("DELETE /api/templates/{id}");
    assert_eq!(del_resp.status(), StatusCode::OK);
    let del_val: Value = del_resp.json().await.expect("delete template json");
    assert_eq!(json_bool(&del_val, &["success"]), Some(true));

    let (after_status, after_val) = client
        .get_json(&format!("/api/templates?accountId={acc1}"))
        .await
        .expect("GET /api/templates after delete");
    assert_eq!(after_status, StatusCode::OK);
    let after_templates = after_val
        .as_array()
        .or_else(|| json_array(&after_val, &["templates"]))
        .expect("after templates array");
    assert!(!after_templates.iter().any(|t| extract_id(t) == tid));
}
