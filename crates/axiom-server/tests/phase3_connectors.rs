use axum::body::Body;
use axum::extract::ws::{Message as AxumWsMsg, WebSocketUpgrade};
use axum::extract::{Path as AxumPath, Request as AxumReq};
use axum::http::{Request, StatusCode};
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use axiom_server::routes::build_app_router;
use axiom_server::state::AppState;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tower::ServiceExt;

async fn setup_admin_and_token(app: &Router) -> String {
    let setup_req = Request::builder()
        .method("POST")
        .uri("/api/auth/setup")
        .header("Content-Type", "application/json")
        .body(Body::from(
            json!({
                "username": "admin",
                "displayName": "Admin User",
                "password": "Password123!"
            })
            .to_string(),
        ))
        .unwrap();
    let resp = app.clone().oneshot(setup_req).await.unwrap();
    assert!(resp.status().is_success(), "setup status={}", resp.status());
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let val: Value = serde_json::from_slice(&body).unwrap();
    val["accessToken"].as_str().unwrap().to_string()
}

fn auth_req(method: &str, uri: &str, token: &str, body: Option<Value>) -> Request<Body> {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("Authorization", format!("Bearer {token}"));
    if body.is_some() {
        builder = builder.header("Content-Type", "application/json");
    }
    let b = body
        .map(|v| Body::from(v.to_string()))
        .unwrap_or_else(Body::empty);
    builder.body(b).unwrap()
}

struct MockImapSmtpState {
    uid_validity: AtomicU32,
    uids: Mutex<Vec<(u32, String)>>,
    imap_commands: Mutex<Vec<String>>,
    appended_drafts: Mutex<Vec<String>>,
    smtp_messages: Mutex<Vec<String>>,
}

async fn start_mock_imap_smtp() -> (u16, u16, Arc<MockImapSmtpState>) {
    let state = Arc::new(MockImapSmtpState {
        uid_validity: AtomicU32::new(42),
        uids: Mutex::new(vec![
            (
                1,
                "From: Alice <alice@example.com>\r\nTo: user@example.com\r\nSubject: First IMAP Msg\r\nMessage-ID: <m1@example.com>\r\nDate: Mon, 01 Dec 2025 10:00:00 +0000\r\n\r\nHello from UID 1".to_string(),
            ),
            (
                2,
                "From: Bob <bob@example.com>\r\nTo: user@example.com\r\nSubject: Second IMAP Msg\r\nMessage-ID: <m2@example.com>\r\nDate: Mon, 01 Dec 2025 11:00:00 +0000\r\n\r\nHello from UID 2".to_string(),
            ),
        ]),
        imap_commands: Mutex::new(Vec::new()),
        appended_drafts: Mutex::new(Vec::new()),
        smtp_messages: Mutex::new(Vec::new()),
    });

    let imap_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let imap_port = imap_listener.local_addr().unwrap().port();
    let imap_state = state.clone();
    tokio::spawn(async move {
        while let Ok((socket, _)) = imap_listener.accept().await {
            let st = imap_state.clone();
            tokio::spawn(async move {
                let (rd, mut wr) = socket.into_split();
                let mut reader = BufReader::new(rd);
                let _ = wr
                    .write_all(b"* OK [CAPABILITY IMAP4rev1 AUTH=PLAIN MOVE UIDPLUS] Mock IMAP ready\r\n")
                    .await;
                let mut line = String::new();
                while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                    let trimmed = line.trim_end_matches(['\r', '\n']).to_string();
                    line.clear();
                    if trimmed.is_empty() {
                        continue;
                    }
                    st.imap_commands.lock().unwrap().push(trimmed.clone());
                    let mut parts = trimmed.splitn(3, ' ');
                    let tag = parts.next().unwrap_or("A0");
                    let cmd = parts.next().unwrap_or("").to_ascii_uppercase();
                    let arg = parts.next().unwrap_or("");

                    match cmd.as_str() {
                        "CAPABILITY" => {
                            let _ = wr
                                .write_all(b"* CAPABILITY IMAP4rev1 AUTH=PLAIN MOVE UIDPLUS\r\n")
                                .await;
                            let _ = wr.write_all(format!("{tag} OK CAPABILITY completed\r\n").as_bytes()).await;
                        }
                        "LOGIN" => {
                            let _ = wr.write_all(format!("{tag} OK LOGIN completed\r\n").as_bytes()).await;
                        }
                        "LIST" => {
                            let _ = wr
                                .write_all(b"* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\n")
                                .await;
                            let _ = wr
                                .write_all(b"* LIST (\\Noselect) \"/\" \"[Gmail]\"\r\n")
                                .await;
                            let _ = wr
                                .write_all(b"* LIST (\\Drafts) \"/\" \"Drafts\"\r\n")
                                .await;
                            let _ = wr
                                .write_all(b"* LIST (\\HasNoChildren) \"/\" \"Archive\"\r\n")
                                .await;
                            let _ = wr.write_all(format!("{tag} OK LIST completed\r\n").as_bytes()).await;
                        }
                        "SELECT" => {
                            let uv = st.uid_validity.load(Ordering::SeqCst);
                            let next_uid = st
                                .uids
                                .lock()
                                .unwrap()
                                .iter()
                                .map(|(u, _)| *u)
                                .max()
                                .unwrap_or(0)
                                + 1;
                            let count = st.uids.lock().unwrap().len();
                            let _ = wr
                                .write_all(
                                    format!(
                                        "* {count} EXISTS\r\n* 0 RECENT\r\n* OK [UIDVALIDITY {uv}] UIDs valid\r\n* OK [UIDNEXT {next_uid}] Predicted next UID\r\n{tag} OK [READ-WRITE] SELECT completed\r\n"
                                    )
                                    .as_bytes(),
                                )
                                .await;
                        }
                        "APPEND" => {
                            if let Some(open) = trimmed.rfind('{') {
                                if let Some(close) = trimmed[open..].find('}') {
                                    let len: usize = trimmed[open + 1..open + close]
                                        .trim_end_matches('+')
                                        .parse()
                                        .unwrap_or(0);
                                    let _ = wr.write_all(b"+ Ready for literal data\r\n").await;
                                    let mut buf = vec![0u8; len];
                                    let _ = reader.read_exact(&mut buf).await;
                                    let mut tail = String::new();
                                    let _ = reader.read_line(&mut tail).await;
                                    st.appended_drafts
                                        .lock()
                                        .unwrap()
                                        .push(String::from_utf8_lossy(&buf).into_owned());
                                }
                            }
                            let _ = wr.write_all(format!("{tag} OK APPEND completed\r\n").as_bytes()).await;
                        }
                        "UID" => {
                            let upper_arg = arg.to_ascii_uppercase();
                            if upper_arg.starts_with("SEARCH") {
                                let all_uids: Vec<String> = st
                                    .uids
                                    .lock()
                                    .unwrap()
                                    .iter()
                                    .map(|(u, _)| u.to_string())
                                    .collect();
                                let _ = wr
                                    .write_all(format!("* SEARCH {}\r\n", all_uids.join(" ")).as_bytes())
                                    .await;
                                let _ = wr.write_all(format!("{tag} OK UID SEARCH completed\r\n").as_bytes()).await;
                            } else if upper_arg.starts_with("FETCH") {
                                let range_tok = upper_arg.split_whitespace().nth(1).unwrap_or("");
                                let single_uid = range_tok.parse::<u32>().ok();
                                let items = st.uids.lock().unwrap().clone();
                                for (idx, (uid, raw)) in items.iter().enumerate() {
                                    if let Some(target) = single_uid {
                                        if *uid != target {
                                            continue;
                                        }
                                    }
                                    let seq = idx + 1;
                                    let resp = format!(
                                        "* {seq} FETCH (UID {uid} FLAGS () RFC822 {{{}}}\r\n{raw})\r\n",
                                        raw.len()
                                    );
                                    let _ = wr.write_all(resp.as_bytes()).await;
                                }
                                let _ = wr.write_all(format!("{tag} OK UID FETCH completed\r\n").as_bytes()).await;
                            } else if upper_arg.starts_with("MOVE") {
                                if let Some(target_uid) = upper_arg
                                    .split_whitespace()
                                    .nth(1)
                                    .and_then(|s| s.parse::<u32>().ok())
                                {
                                    st.uids.lock().unwrap().retain(|(u, _)| *u != target_uid);
                                }
                                let _ = wr.write_all(format!("{tag} OK UID {upper_arg} completed\r\n").as_bytes()).await;
                            } else if upper_arg.starts_with("STORE")
                                || upper_arg.starts_with("COPY")
                            {
                                let _ = wr.write_all(format!("{tag} OK UID {upper_arg} completed\r\n").as_bytes()).await;
                            } else {
                                let _ = wr.write_all(format!("{tag} OK UID completed\r\n").as_bytes()).await;
                            }
                        }
                        "EXPUNGE" | "CREATE" | "NOOP" => {
                            let _ = wr.write_all(format!("{tag} OK {cmd} completed\r\n").as_bytes()).await;
                        }
                        "LOGOUT" => {
                            let _ = wr.write_all(b"* BYE Mock IMAP logging out\r\n").await;
                            let _ = wr.write_all(format!("{tag} OK LOGOUT completed\r\n").as_bytes()).await;
                            break;
                        }
                        _ => {
                            let _ = wr.write_all(format!("{tag} OK {cmd}\r\n").as_bytes()).await;
                        }
                    }
                }
            });
        }
    });

    let smtp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let smtp_port = smtp_listener.local_addr().unwrap().port();
    let smtp_state = state.clone();
    tokio::spawn(async move {
        while let Ok((socket, _)) = smtp_listener.accept().await {
            let st = smtp_state.clone();
            tokio::spawn(async move {
                let (rd, mut wr) = socket.into_split();
                let mut reader = BufReader::new(rd);
                let _ = wr.write_all(b"220 mock-smtp.local ESMTP ready\r\n").await;
                let mut line = String::new();
                let mut in_data = false;
                let mut data_buf = String::new();
                while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                    let trimmed = line.trim_end_matches(['\r', '\n']).to_string();
                    line.clear();
                    if in_data {
                        if trimmed == "." {
                            in_data = false;
                            st.smtp_messages.lock().unwrap().push(data_buf.clone());
                            data_buf.clear();
                            let _ = wr.write_all(b"250 2.0.0 OK queued\r\n").await;
                        } else {
                            data_buf.push_str(&trimmed);
                            data_buf.push('\n');
                        }
                        continue;
                    }
                    let upper = trimmed.to_ascii_uppercase();
                    if upper.starts_with("EHLO") || upper.starts_with("HELO") {
                        let _ = wr.write_all(b"250-mock-smtp.local\r\n250 AUTH PLAIN LOGIN\r\n").await;
                    } else if upper.starts_with("AUTH") {
                        let _ = wr.write_all(b"235 2.7.0 Authentication successful\r\n").await;
                    } else if upper.starts_with("MAIL FROM") || upper.starts_with("RCPT TO") {
                        let _ = wr.write_all(b"250 2.1.0 OK\r\n").await;
                    } else if upper == "DATA" {
                        in_data = true;
                        let _ = wr.write_all(b"354 End data with <CR><LF>.<CR><LF>\r\n").await;
                    } else if upper == "QUIT" {
                        let _ = wr.write_all(b"221 2.0.0 Bye\r\n").await;
                        break;
                    } else {
                        let _ = wr.write_all(b"250 OK\r\n").await;
                    }
                }
            });
        }
    });

    (imap_port, smtp_port, state)
}

#[tokio::test]
async fn imap_connector_sync_uidvalidity_rotation_draft_and_two_way_sync() {
    let (imap_port, smtp_port, mock_state) = start_mock_imap_smtp().await;
    let data_dir = tempfile::tempdir().unwrap();
    let state = AppState::initialize(data_dir.path(), None).unwrap();
    let app = build_app_router(state);
    let token = setup_admin_and_token(&app).await;

    // 1. Reject deferred teams_playwright and unsupported pop3
    for bad_type in ["teams_playwright", "pop3"] {
        let resp = app
            .clone()
            .oneshot(auth_req(
                "POST",
                "/api/accounts",
                &token,
                Some(json!({
                    "providerType": bad_type,
                    "emailAddress": "x@example.com",
                    "credentials": {}
                })),
            ))
            .await
            .unwrap();
        assert!(
            resp.status() == StatusCode::BAD_REQUEST
                || resp.status() == StatusCode::UNPROCESSABLE_ENTITY,
            "Expected 400/422 for {bad_type}, got {}",
            resp.status()
        );
    }

    // 2. Create IMAP account (twoWaySync omitted -> defaults to false)
    let create_resp = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/accounts",
            &token,
            Some(json!({
                "providerType": "imap",
                "emailAddress": "user@example.com",
                "displayName": "Test IMAP",
                "credentials": {
                    "host": "127.0.0.1",
                    "port": imap_port,
                    "username": "user@example.com",
                    "password": "secret-imap-password",
                    "tls": false
                },
                "smtpConfig": {
                    "host": "127.0.0.1",
                    "port": smtp_port,
                    "username": "user@example.com",
                    "password": "secret-smtp-password",
                    "tls": false
                }
            })),
        ))
        .await
        .unwrap();
    assert_eq!(create_resp.status(), StatusCode::CREATED);
    let acct_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(create_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let acct_id = acct_val["id"].as_str().unwrap().to_string();
    assert_eq!(acct_val["twoWaySync"], false);
    assert_eq!(acct_val["hasCredentials"], true);
    assert_eq!(acct_val["hasSmtpConfig"], true);

    // 3. GET /api/accounts must NEVER leak secret credentials
    let list_resp = app
        .clone()
        .oneshot(auth_req("GET", "/api/accounts", &token, None))
        .await
        .unwrap();
    let list_text = String::from_utf8(
        axum::body::to_bytes(list_resp.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(!list_text.contains("secret-imap-password"));
    assert!(!list_text.contains("secret-smtp-password"));
    assert!(!list_text.contains("credentialsEnc"));

    // 4. List folders skips \Noselect
    let folders_resp = app
        .clone()
        .oneshot(auth_req(
            "GET",
            &format!("/api/accounts/{acct_id}/folders"),
            &token,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(folders_resp.status(), StatusCode::OK);
    let folders: Vec<Value> = serde_json::from_slice(
        &axum::body::to_bytes(folders_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let folder_names: Vec<&str> = folders.iter().filter_map(|f| f["name"].as_str()).collect();
    assert!(folder_names.contains(&"INBOX"));
    assert!(!folder_names.contains(&"[Gmail]"));

    // 5. Initial sync ingests 2 emails
    let sync1 = app
        .clone()
        .oneshot(auth_req(
            "POST",
            &format!("/api/accounts/{acct_id}/sync"),
            &token,
            Some(json!({})),
        ))
        .await
        .unwrap();
    assert_eq!(sync1.status(), StatusCode::OK);
    let sync1_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(sync1.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(sync1_val["syncedCount"], 2);

    // 6. Second sync with no new UIDs skips FETCH
    mock_state.imap_commands.lock().unwrap().clear();
    let sync2 = app
        .clone()
        .oneshot(auth_req(
            "POST",
            &format!("/api/accounts/{acct_id}/sync"),
            &token,
            Some(json!({})),
        ))
        .await
        .unwrap();
    assert_eq!(sync2.status(), StatusCode::OK);
    let cmds2 = mock_state.imap_commands.lock().unwrap().clone();
    assert!(
        !cmds2.iter().any(|c| c.to_ascii_uppercase().contains("FETCH")),
        "Expected 0 FETCH commands when uid_next == highest_uid + 1, got {cmds2:?}"
    );

    // 7. Rotate UIDVALIDITY 42 -> 99 and verify full resync
    mock_state.uid_validity.store(99, Ordering::SeqCst);
    mock_state.uids.lock().unwrap().push((
        3,
        "From: Carol <carol@example.com>\r\nTo: user@example.com\r\nSubject: Rotated UIDVALIDITY\r\nMessage-ID: <m3@example.com>\r\nDate: Tue, 02 Dec 2025 10:00:00 +0000\r\n\r\nNew email after rotation".to_string(),
    ));
    mock_state.imap_commands.lock().unwrap().clear();
    let sync3 = app
        .clone()
        .oneshot(auth_req(
            "POST",
            &format!("/api/accounts/{acct_id}/sync"),
            &token,
            Some(json!({})),
        ))
        .await
        .unwrap();
    assert_eq!(sync3.status(), StatusCode::OK);
    let cmds3 = mock_state.imap_commands.lock().unwrap().clone();
    assert!(
        cmds3
            .iter()
            .any(|c| c.to_ascii_uppercase().contains("UID FETCH 1:")),
        "Expected full resync UID FETCH 1:* on UIDVALIDITY rotation, got {cmds3:?}"
    );

    // 8. Fetch email ID and verify two_way_sync=false blocks remote STORE/MOVE
    let emails_resp = app
        .clone()
        .oneshot(auth_req("GET", "/api/emails", &token, None))
        .await
        .unwrap();
    let emails_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(emails_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let email_id = emails_val["emails"][0]["id"].as_str().unwrap().to_string();

    mock_state.imap_commands.lock().unwrap().clear();
    let read_resp = app
        .clone()
        .oneshot(auth_req(
            "PATCH",
            &format!("/api/emails/{email_id}/read"),
            &token,
            Some(json!({ "isRead": true })),
        ))
        .await
        .unwrap();
    assert_eq!(read_resp.status(), StatusCode::OK);
    let cmds_off = mock_state.imap_commands.lock().unwrap().clone();
    assert!(
        !cmds_off.iter().any(|c| c.to_ascii_uppercase().contains("STORE")),
        "twoWaySync=false must not issue IMAP STORE"
    );

    // Enable twoWaySync=true and verify STORE + MOVE
    let upd_resp = app
        .clone()
        .oneshot(auth_req(
            "PUT",
            &format!("/api/accounts/{acct_id}"),
            &token,
            Some(json!({ "twoWaySync": true })),
        ))
        .await
        .unwrap();
    assert_eq!(upd_resp.status(), StatusCode::OK);

    mock_state.imap_commands.lock().unwrap().clear();
    let read_on = app
        .clone()
        .oneshot(auth_req(
            "PATCH",
            &format!("/api/emails/{email_id}/read"),
            &token,
            Some(json!({ "isRead": false })),
        ))
        .await
        .unwrap();
    assert_eq!(read_on.status(), StatusCode::OK);
    let arch_on = app
        .clone()
        .oneshot(auth_req(
            "POST",
            &format!("/api/emails/{email_id}/archive"),
            &token,
            Some(json!({})),
        ))
        .await
        .unwrap();
    assert_eq!(arch_on.status(), StatusCode::OK);
    let cmds_on = mock_state.imap_commands.lock().unwrap().clone();
    assert!(cmds_on.iter().any(|c| c.to_ascii_uppercase().contains("UID STORE")));
    assert!(cmds_on.iter().any(|c| c.to_ascii_uppercase().contains("UID MOVE")));

    // 9. Save provider draft appends (\Draft)
    let draft_resp = app
        .clone()
        .oneshot(auth_req(
            "POST",
            &format!("/api/compose/save-provider-draft/{email_id}"),
            &token,
            Some(json!({ "bodyMarkdown": "Draft reply content" })),
        ))
        .await
        .unwrap();
    assert_eq!(draft_resp.status(), StatusCode::OK);
    let drafts = mock_state.appended_drafts.lock().unwrap().clone();
    assert_eq!(drafts.len(), 1);
    assert!(drafts[0].contains("Draft reply content"));
}

#[tokio::test]
async fn ms_graph_device_code_auto_refresh_401_and_tombstone_filter() {
    let poll_calls = Arc::new(AtomicU32::new(0));
    let force_401 = Arc::new(AtomicBool::new(true));
    let refresh_calls = Arc::new(AtomicU32::new(0));

    let poll_c = poll_calls.clone();
    let f401 = force_401.clone();
    let ref_c = refresh_calls.clone();

    let mock_router = Router::new()
        .route(
            "/{tenant}/oauth2/v2.0/devicecode",
            post(|| async {
                Json(json!({
                    "device_code": "dc-123",
                    "user_code": "ABCD-EFGH",
                    "verification_uri": "https://microsoft.com/devicelogin",
                    "expires_in": 900,
                    "interval": 1,
                    "message": "Enter code"
                }))
            }),
        )
        .route(
            "/{tenant}/oauth2/v2.0/token",
            post(move |body: String| {
                let poll_c = poll_c.clone();
                let ref_c = ref_c.clone();
                async move {
                    if body.contains("grant_type=refresh_token") {
                        ref_c.fetch_add(1, Ordering::SeqCst);
                        return (
                            StatusCode::OK,
                            Json(json!({
                                "access_token": "ms-access-refreshed",
                                "refresh_token": "ms-refresh-2",
                                "expires_in": 3600
                            })),
                        );
                    }
                    let n = poll_c.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        (
                            StatusCode::BAD_REQUEST,
                            Json(json!({ "error": "authorization_pending" })),
                        )
                    } else {
                        (
                            StatusCode::OK,
                            Json(json!({
                                "access_token": "ms-access-1",
                                "refresh_token": "ms-refresh-1",
                                "expires_in": 3600
                            })),
                        )
                    }
                }
            }),
        )
        .route(
            "/v1.0/me",
            get(|| async {
                Json(json!({
                    "mail": "msuser@contoso.com",
                    "displayName": "MS Contoso"
                }))
            }),
        )
        .route(
            "/v1.0/me/mailFolders/{folder}/messages/delta",
            get(move |req: AxumReq| {
                let f401 = f401.clone();
                async move {
                    let auth = req
                        .headers()
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    let _ = f401.swap(false, Ordering::SeqCst);
                    if auth == "Bearer ms-access-1" {
                        return (
                            StatusCode::UNAUTHORIZED,
                            Json(json!({ "error": { "code": "InvalidAuthenticationToken" } })),
                        );
                    }
                    (
                        StatusCode::OK,
                        Json(json!({
                            "value": [
                                {
                                    "id": "ms-msg-1",
                                    "subject": "Quarterly Review",
                                    "from": { "emailAddress": { "name": "Boss", "address": "boss@contoso.com" } },
                                    "toRecipients": [{ "emailAddress": { "address": "msuser@contoso.com" } }],
                                    "body": { "contentType": "HTML", "content": "<p>Hi team</p>" },
                                    "receivedDateTime": "2026-12-01T10:00:00Z",
                                    "isRead": false,
                                    "hasAttachments": false
                                },
                                {
                                    "id": "ms-deleted-1",
                                    "@removed": { "reason": "deleted" }
                                }
                            ],
                            "@odata.deltaLink": "http://placeholder/delta2"
                        })),
                    )
                }
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, mock_router).await;
    });
    let base_url = format!("http://127.0.0.1:{port}");

    let data_dir = tempfile::tempdir().unwrap();
    let state = AppState::initialize(data_dir.path(), None).unwrap();
    state.ssrf.allow_test_origin(&base_url);
    let app = build_app_router(state);
    let token = setup_admin_and_token(&app).await;

    let dc_resp = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/accounts/auth/microsoft-device-code",
            &token,
            Some(json!({ "oauthBaseUrl": base_url, "graphBaseUrl": base_url })),
        ))
        .await
        .unwrap();
    assert_eq!(dc_resp.status(), StatusCode::OK);

    // Poll 1 -> pending
    let p1 = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/accounts/auth/microsoft-poll",
            &token,
            Some(json!({ "deviceCode": "dc-123", "oauthBaseUrl": base_url, "graphBaseUrl": base_url })),
        ))
        .await
        .unwrap();
    let p1_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(p1.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(p1_val["status"], "pending");

    // Poll 2 -> success
    let p2 = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/accounts/auth/microsoft-poll",
            &token,
            Some(json!({ "deviceCode": "dc-123", "oauthBaseUrl": base_url, "graphBaseUrl": base_url })),
        ))
        .await
        .unwrap();
    let p2_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(p2.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(p2_val["status"], "success");
    let acct_id = p2_val["account"]["id"].as_str().unwrap().to_string();

    // Sync -> hits 401 on ms-access-1, refreshes to ms-access-refreshed, ingests ms-msg-1, skips @removed
    let sync = app
        .clone()
        .oneshot(auth_req(
            "POST",
            &format!("/api/accounts/{acct_id}/sync"),
            &token,
            Some(json!({})),
        ))
        .await
        .unwrap();
    assert_eq!(sync.status(), StatusCode::OK);
    let sync_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(sync.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(sync_val["syncedCount"], 1);
    assert_eq!(refresh_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn gmail_pagination_404_history_fallback_and_mime_draft() {
    let history_calls = Arc::new(AtomicU32::new(0));
    let draft_raw_captured = Arc::new(Mutex::new(Option::<String>::None));

    let hc = history_calls.clone();
    let dc = draft_raw_captured.clone();

    let mock_router = Router::new()
        .route(
            "/token",
            post(|| async {
                Json(json!({
                    "access_token": "gmail-acc-1",
                    "refresh_token": "gmail-ref-1",
                    "expires_in": 3600
                }))
            }),
        )
        .route(
            "/gmail/v1/users/me/profile",
            get(|| async {
                Json(json!({
                    "emailAddress": "guser@gmail.com",
                    "historyId": "200"
                }))
            }),
        )
        .route(
            "/gmail/v1/users/me/messages",
            get(|req: AxumReq| async move {
                let q = req.uri().query().unwrap_or("");
                if !q.contains("pageToken=p2") {
                    Json(json!({
                        "messages": [{ "id": "gm-1" }],
                        "nextPageToken": "p2"
                    }))
                } else {
                    Json(json!({
                        "messages": [{ "id": "gm-2" }]
                    }))
                }
            }),
        )
        .route(
            "/gmail/v1/users/me/history",
            get(move || {
                let hc = hc.clone();
                async move {
                    hc.fetch_add(1, Ordering::SeqCst);
                    (StatusCode::NOT_FOUND, Json(json!({ "error": { "code": 404 } })))
                }
            }),
        )
        .route(
            "/gmail/v1/users/me/messages/{id}",
            get(|AxumPath(id): AxumPath<String>| async move {
                let body_b64 = URL_SAFE_NO_PAD.encode(format!("Body of {id}").as_bytes());
                Json(json!({
                    "id": id,
                    "threadId": "gthread-1",
                    "labelIds": ["INBOX"],
                    "snippet": "Gmail snippet",
                    "internalDate": "1764583200000",
                    "payload": {
                        "mimeType": "text/plain",
                        "headers": [
                            { "name": "From", "value": "Sender <sender@gmail.com>" },
                            { "name": "To", "value": "guser@gmail.com" },
                            { "name": "Subject", "value": "Q4 Contract" },
                            { "name": "Message-ID", "value": format!("<{id}@gmail.com>") }
                        ],
                        "body": { "data": body_b64 }
                    }
                }))
            }),
        )
        .route(
            "/gmail/v1/users/me/drafts",
            post(move |Json(payload): Json<Value>| {
                let dc = dc.clone();
                async move {
                    *dc.lock().unwrap() = payload["message"]["raw"].as_str().map(ToString::to_string);
                    Json(json!({ "id": "draft-1" }))
                }
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, mock_router).await;
    });
    let base_url = format!("http://127.0.0.1:{port}");

    let data_dir = tempfile::tempdir().unwrap();
    let state = AppState::initialize(data_dir.path(), None).unwrap();
    state.ssrf.allow_test_origin(&base_url);
    let app = build_app_router(state);
    let token = setup_admin_and_token(&app).await;

    let exch = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/accounts/auth/gmail-exchange",
            &token,
            Some(json!({
                "code": "auth-code-1",
                "oauthBaseUrl": base_url,
                "apiBaseUrl": base_url
            })),
        ))
        .await
        .unwrap();
    assert_eq!(exch.status(), StatusCode::OK);
    let exch_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(exch.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let acct_id = exch_val["account"]["id"].as_str().unwrap().to_string();

    let sync1 = app
        .clone()
        .oneshot(auth_req(
            "POST",
            &format!("/api/accounts/{acct_id}/sync"),
            &token,
            Some(json!({})),
        ))
        .await
        .unwrap();
    assert_eq!(sync1.status(), StatusCode::OK);
    let sync1_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(sync1.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(sync1_val["syncedCount"], 2);

    // Save provider draft -> verify RFC 5322 MIME with In-Reply-To
    let emails_resp = app
        .clone()
        .oneshot(auth_req("GET", "/api/emails", &token, None))
        .await
        .unwrap();
    let emails_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(emails_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let eid = emails_val["emails"][0]["id"].as_str().unwrap().to_string();

    let draft_resp = app
        .clone()
        .oneshot(auth_req(
            "POST",
            &format!("/api/compose/save-provider-draft/{eid}"),
            &token,
            Some(json!({ "bodyMarkdown": "Signed off!" })),
        ))
        .await
        .unwrap();
    assert_eq!(draft_resp.status(), StatusCode::OK);
    let raw_b64 = draft_raw_captured.lock().unwrap().clone().unwrap();
    let decoded = String::from_utf8(URL_SAFE_NO_PAD.decode(raw_b64).unwrap()).unwrap();
    assert!(decoded.contains("In-Reply-To:"));
    assert!(decoded.contains("Subject: Re: Q4 Contract"));
}

#[tokio::test]
async fn owa_cdp_websocket_login_sync_and_missing_browser_graceful_error() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let ws_url = format!("ws://127.0.0.1:{port}/devtools/page/1");

    let ws_url_for_list = ws_url.clone();
    let cdp_router = Router::new()
        .route(
            "/json/list",
            get(move || {
                let u = ws_url_for_list.clone();
                async move { Json(json!([{ "id": "1", "type": "page", "webSocketDebuggerUrl": u }])) }
            }),
        )
        .route(
            "/devtools/page/1",
            get(|ws: WebSocketUpgrade| async move {
                ws.on_upgrade(|mut socket| async move {
                    while let Some(Ok(AxumWsMsg::Text(txt))) = socket.recv().await {
                        if let Ok(req) = serde_json::from_str::<Value>(&txt) {
                            let id = req["id"].as_u64().unwrap_or(0);
                            let method = req["method"].as_str().unwrap_or("");
                            if method == "Network.enable" {
                                let _ = socket
                                    .send(AxumWsMsg::Text(json!({ "id": id, "result": {} }).to_string().into()))
                                    .await;
                                let _ = socket
                                    .send(AxumWsMsg::Text(
                                        json!({
                                            "method": "Network.responseReceived",
                                            "params": {
                                                "requestId": "req-owa-1",
                                                "response": { "url": "https://outlook.office.com/api/v2.0/me/messages" }
                                            }
                                        })
                                        .to_string()
                                        .into(),
                                    ))
                                    .await;
                            } else if method == "Runtime.evaluate" {
                                let _ = socket
                                    .send(AxumWsMsg::Text(
                                        json!({
                                            "id": id,
                                            "result": { "result": { "value": "Outlook Web" } }
                                        })
                                        .to_string()
                                        .into(),
                                    ))
                                    .await;
                            } else if method == "Network.getResponseBody" {
                                let body_str = json!({
                                    "value": [{
                                        "Id": "owa-msg-1",
                                        "Subject": "OWA CDP Synced Mail",
                                        "From": { "EmailAddress": { "Name": "Corp", "Address": "corp@company.local" } },
                                        "Body": { "ContentType": "Text", "Content": "Hello via CDP" },
                                        "DateTimeReceived": "2026-12-01T12:00:00Z",
                                        "IsRead": false
                                    }]
                                })
                                .to_string();
                                let _ = socket
                                    .send(AxumWsMsg::Text(
                                        json!({
                                            "id": id,
                                            "result": { "body": body_str, "base64Encoded": false }
                                        })
                                        .to_string()
                                        .into(),
                                    ))
                                    .await;
                            } else {
                                let _ = socket
                                    .send(AxumWsMsg::Text(json!({ "id": id, "result": {} }).to_string().into()))
                                    .await;
                            }
                        }
                    }
                })
            }),
        );

    tokio::spawn(async move {
        let _ = axum::serve(listener, cdp_router).await;
    });

    let data_dir = tempfile::tempdir().unwrap();
    let state = AppState::initialize(data_dir.path(), None).unwrap();
    let cdp_http = format!("http://127.0.0.1:{port}");
    state.ssrf.allow_test_origin(&cdp_http);
    let app = build_app_router(state);
    let token = setup_admin_and_token(&app).await;

    // 1. OWA account with loopback CDP mock
    let create_owa = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/accounts",
            &token,
            Some(json!({
                "providerType": "owa_cdp",
                "emailAddress": "corp@company.local",
                "displayName": "Corporate OWA",
                "credentials": {
                    "owaUrl": "https://outlook.office.com/mail/",
                    "cdpUrl": cdp_http
                }
            })),
        ))
        .await
        .unwrap();
    assert_eq!(create_owa.status(), StatusCode::CREATED);
    let owa_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(create_owa.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let owa_id = owa_val["id"].as_str().unwrap().to_string();

    let login_resp = app
        .clone()
        .oneshot(auth_req(
            "POST",
            &format!("/api/accounts/{owa_id}/owa-login"),
            &token,
            Some(json!({})),
        ))
        .await
        .unwrap();
    assert_eq!(login_resp.status(), StatusCode::OK);

    let sync_resp = app
        .clone()
        .oneshot(auth_req(
            "POST",
            &format!("/api/accounts/{owa_id}/sync"),
            &token,
            Some(json!({})),
        ))
        .await
        .unwrap();
    assert_eq!(sync_resp.status(), StatusCode::OK);
    let sync_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(sync_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(sync_val["syncedCount"], 1);

    // 2. Missing browser binary returns clean JSON error and keeps /api/health healthy
    let create_bad_owa = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/accounts",
            &token,
            Some(json!({
                "providerType": "owa_cdp",
                "emailAddress": "bad@company.local",
                "credentials": {
                    "owaUrl": "https://outlook.office.com/mail/",
                    "browserPath": "/nonexistent/browser/binary_xyz"
                }
            })),
        ))
        .await
        .unwrap();
    let bad_owa_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(create_bad_owa.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let bad_id = bad_owa_val["id"].as_str().unwrap().to_string();

    let bad_login = app
        .clone()
        .oneshot(auth_req(
            "POST",
            &format!("/api/accounts/{bad_id}/owa-login"),
            &token,
            Some(json!({})),
        ))
        .await
        .unwrap();
    assert!(bad_login.status().is_client_error() || bad_login.status().is_server_error());

    let health = app
        .clone()
        .oneshot(Request::builder().uri("/api/health").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(health.status(), StatusCode::OK);
}

#[tokio::test]
async fn regression_imap_inline_cid_list_unsubscribe_reply_brackets_uidvalidity_reuse_and_account_edit() {
    let (imap_port, smtp_port, mock_state) = start_mock_imap_smtp().await;

    // 1x1 valid PNG encoded as base64
    let png_b64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
    let raw_mime = format!(
        concat!(
            "From: Newsletter <news@vendor.example>\r\n",
            "To: user@example.com\r\n",
            "Subject: Inline CID and Unsubscribe\r\n",
            "Message-ID: <orig-1@ex.com>\r\n",
            "List-Unsubscribe: <mailto:unsub@vendor.example>, <https://unsub.vendor.example/optout?u=42>\r\n",
            "List-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n",
            "Date: Mon, 01 Dec 2025 10:00:00 +0000\r\n",
            "MIME-Version: 1.0\r\n",
            "Content-Type: multipart/related; boundary=\"relbound\"\r\n",
            "\r\n",
            "--relbound\r\n",
            "Content-Type: text/html; charset=utf-8\r\n",
            "\r\n",
            "<div>Logo1: <img src=\"cid:logo1\"> Logo2: <img src=\"cid:img+(1)[2].png@mail\"></div>\r\n",
            "--relbound\r\n",
            "Content-Type: image/png\r\n",
            "Content-Transfer-Encoding: base64\r\n",
            "Content-Disposition: inline; filename=\"logo1.png\"\r\n",
            "Content-ID: <logo1>\r\n",
            "\r\n",
            "{png_b64}\r\n",
            "--relbound\r\n",
            "Content-Type: image/png\r\n",
            "Content-Transfer-Encoding: base64\r\n",
            "Content-Disposition: inline\r\n",
            "Content-ID: <img+(1)[2].png@mail>\r\n",
            "\r\n",
            "{png_b64}\r\n",
            "--relbound--\r\n"
        ),
        png_b64 = png_b64
    );

    mock_state.uid_validity.store(100, Ordering::SeqCst);
    *mock_state.uids.lock().unwrap() = vec![(1, raw_mime)];

    let data_dir = tempfile::tempdir().unwrap();
    let state = AppState::initialize(data_dir.path(), None).unwrap();
    let app = build_app_router(state.clone());
    let token = setup_admin_and_token(&app).await;

    // Disable undo-send delay so compose/reply dispatches immediately
    let set_resp = app
        .clone()
        .oneshot(auth_req(
            "PUT",
            "/api/settings",
            &token,
            Some(json!({ "undoSendSeconds": 0 })),
        ))
        .await
        .unwrap();
    assert_eq!(set_resp.status(), StatusCode::OK);

    // Create IMAP account
    let create_resp = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/accounts",
            &token,
            Some(json!({
                "providerType": "imap",
                "emailAddress": "user@example.com",
                "displayName": "Test IMAP",
                "credentials": {
                    "host": "127.0.0.1",
                    "port": imap_port,
                    "username": "user@example.com",
                    "password": "secret-imap-password",
                    "tls": false
                },
                "smtpConfig": {
                    "host": "127.0.0.1",
                    "port": smtp_port,
                    "username": "user@example.com",
                    "password": "secret-smtp-password",
                    "tls": false
                }
            })),
        ))
        .await
        .unwrap();
    assert_eq!(create_resp.status(), StatusCode::CREATED);
    let acct_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(create_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let acct_id = acct_val["id"].as_str().unwrap().to_string();

    // Regression #4: PUT /api/accounts/{id} with omitted or blank host/username/password preserves existing creds
    let edit_resp = app
        .clone()
        .oneshot(auth_req(
            "PUT",
            &format!("/api/accounts/{acct_id}"),
            &token,
            Some(json!({
                "twoWaySync": true,
                "credentials": {
                    "host": "",
                    "username": "",
                    "password": ""
                }
            })),
        ))
        .await
        .unwrap();
    assert_eq!(edit_resp.status(), StatusCode::OK);

    let test_after_edit = app
        .clone()
        .oneshot(auth_req(
            "POST",
            &format!("/api/accounts/{acct_id}/test"),
            &token,
            Some(json!({})),
        ))
        .await
        .unwrap();
    assert_eq!(
        test_after_edit.status(),
        StatusCode::OK,
        "Account test must still succeed after edit with blank host/username"
    );

    // Sync 1 (UIDVALIDITY=100, UID=1)
    let sync1 = app
        .clone()
        .oneshot(auth_req(
            "POST",
            &format!("/api/accounts/{acct_id}/sync"),
            &token,
            Some(json!({})),
        ))
        .await
        .unwrap();
    assert_eq!(sync1.status(), StatusCode::OK);
    let sync1_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(sync1.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(sync1_val["syncedCount"], 1);

    // Inspect ingested email: inline CIDs rewritten & List-Unsubscribe populated
    let list_resp = app
        .clone()
        .oneshot(auth_req("GET", "/api/emails", &token, None))
        .await
        .unwrap();
    let list_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(list_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let eid = list_val["emails"][0]["id"].as_str().unwrap().to_string();

    let detail_resp = app
        .clone()
        .oneshot(auth_req("GET", &format!("/api/emails/{eid}"), &token, None))
        .await
        .unwrap();
    assert_eq!(detail_resp.status(), StatusCode::OK);
    let detail: Value = serde_json::from_slice(
        &axum::body::to_bytes(detail_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();

    assert_eq!(
        detail["listUnsubscribe"].as_str(),
        Some("https://unsub.vendor.example/optout?u=42")
    );
    let html_sanitized = detail["bodyHtmlSanitized"].as_str().unwrap();
    assert!(
        !html_sanitized.contains("src=\"cid:logo1\""),
        "cid:logo1 must be rewritten: {html_sanitized}"
    );
    assert!(
        !html_sanitized.contains("src=\"cid:img+(1)[2].png@mail\""),
        "cid:img+(1)[2].png@mail must be rewritten: {html_sanitized}"
    );
    assert!(html_sanitized.contains("data-axiom-cid=\"logo1\""));
    assert!(html_sanitized.contains("data-axiom-cid=\"img+(1)[2].png@mail\""));
    assert!(html_sanitized.contains("/api/attachments/download?sha256="));
    assert_eq!(detail["attachments"].as_array().unwrap().len(), 2);

    // Contact CRM also receives extracted List-Unsubscribe URL
    let contacts_resp = app
        .clone()
        .oneshot(auth_req("GET", "/api/contacts?search=vendor.example", &token, None))
        .await
        .unwrap();
    let contacts_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(contacts_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        contacts_val["contacts"][0]["unsubscribeUrl"].as_str(),
        Some("https://unsub.vendor.example/optout?u=42")
    );

    // Regression #1c: Reply via save-provider-draft & SMTP preserves <...> around In-Reply-To & References
    let draft_resp = app
        .clone()
        .oneshot(auth_req(
            "POST",
            &format!("/api/compose/save-provider-draft/{eid}"),
            &token,
            Some(json!({ "bodyMarkdown": "Reply draft check" })),
        ))
        .await
        .unwrap();
    assert_eq!(draft_resp.status(), StatusCode::OK);
    let drafts = mock_state.appended_drafts.lock().unwrap().clone();
    assert_eq!(drafts.len(), 1);
    assert!(
        drafts[0].contains("In-Reply-To: <orig-1@ex.com>"),
        "Draft must emit bracketed In-Reply-To: {}",
        drafts[0]
    );
    assert!(
        drafts[0].contains("References: <orig-1@ex.com>"),
        "Draft must emit bracketed References: {}",
        drafts[0]
    );

    let reply_resp = app
        .clone()
        .oneshot(auth_req(
            "POST",
            &format!("/api/compose/reply/{eid}"),
            &token,
            Some(json!({ "bodyMarkdown": "SMTP reply check" })),
        ))
        .await
        .unwrap();
    assert_eq!(reply_resp.status(), StatusCode::OK);
    state.outbound.process_due_once().await;
    let smtp_raw = mock_state
        .smtp_messages
        .lock()
        .unwrap()
        .first()
        .cloned()
        .expect("Expected reply to be delivered over mock SMTP");
    assert!(
        smtp_raw.contains("In-Reply-To: <orig-1@ex.com>"),
        "SMTP reply must emit bracketed In-Reply-To: {smtp_raw}"
    );
    assert!(
        smtp_raw.contains("References: <orig-1@ex.com>"),
        "SMTP reply must emit bracketed References: {smtp_raw}"
    );

    // Regression #3: IMAP UIDVALIDITY rotation (100 -> 200) re-ingests reused UID 1
    mock_state.uid_validity.store(200, Ordering::SeqCst);
    *mock_state.uids.lock().unwrap() = vec![
        (
            1,
            "From: NewSender <new1@example.com>\r\nTo: user@example.com\r\nSubject: Rotated UID 1 Reused\r\nMessage-ID: <rot-uid1@ex.com>\r\nDate: Tue, 02 Dec 2025 10:00:00 +0000\r\n\r\nReused UID 1 body".to_string(),
        ),
        (
            2,
            "From: NewSender2 <new2@example.com>\r\nTo: user@example.com\r\nSubject: Rotated UID 2\r\nMessage-ID: <rot-uid2@ex.com>\r\nDate: Tue, 02 Dec 2025 11:00:00 +0000\r\n\r\nUID 2 body".to_string(),
        ),
    ];

    let sync2 = app
        .clone()
        .oneshot(auth_req(
            "POST",
            &format!("/api/accounts/{acct_id}/sync"),
            &token,
            Some(json!({})),
        ))
        .await
        .unwrap();
    assert_eq!(sync2.status(), StatusCode::OK);
    let sync2_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(sync2.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        sync2_val["syncedCount"], 2,
        "Rotated UIDVALIDITY 100->200 must ingest reused UID 1 and UID 2"
    );

    let list2_resp = app
        .clone()
        .oneshot(auth_req("GET", "/api/emails", &token, None))
        .await
        .unwrap();
    let list2_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(list2_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let subjects: Vec<&str> = list2_val["emails"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["subject"].as_str())
        .collect();
    assert!(subjects.contains(&"Inline CID and Unsubscribe"));
    assert!(subjects.contains(&"Rotated UID 1 Reused"));
    assert!(subjects.contains(&"Rotated UID 2"));

    // Verify sync_flags extracts UID 1 cleanly from INBOX:200:1
    let rot1_id = list2_val["emails"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["subject"] == "Rotated UID 1 Reused")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    mock_state.imap_commands.lock().unwrap().clear();
    let read_rot = app
        .clone()
        .oneshot(auth_req(
            "PATCH",
            &format!("/api/emails/{rot1_id}/read"),
            &token,
            Some(json!({ "isRead": true })),
        ))
        .await
        .unwrap();
    assert_eq!(read_rot.status(), StatusCode::OK);
    let cmds_rot = mock_state.imap_commands.lock().unwrap().clone();
    assert!(
        cmds_rot.iter().any(|c| c.to_ascii_uppercase().contains("UID STORE 1 +FLAGS")),
        "Expected UID STORE 1 +FLAGS for INBOX:200:1, got {cmds_rot:?}"
    );

    // Regression (Iteration 3): Pre-rotation INBOX:100:1 must NOT send UID STORE/MOVE/COPY to UV=200 mailbox
    mock_state.imap_commands.lock().unwrap().clear();
    let stale_read = app
        .clone()
        .oneshot(auth_req(
            "PATCH",
            &format!("/api/emails/{eid}/read"),
            &token,
            Some(json!({ "isRead": false })),
        ))
        .await
        .unwrap();
    assert_eq!(stale_read.status(), StatusCode::OK);
    let cmds_stale_read = mock_state.imap_commands.lock().unwrap().clone();
    assert!(
        !cmds_stale_read.iter().any(|c| {
            let u = c.to_ascii_uppercase();
            u.contains("UID STORE") || u.contains("UID MOVE") || u.contains("UID COPY")
        }),
        "Stale INBOX:100:1 read must not mutate UV=200 mailbox, got {cmds_stale_read:?}"
    );

    mock_state.imap_commands.lock().unwrap().clear();
    let stale_delete = app
        .clone()
        .oneshot(auth_req(
            "DELETE",
            &format!("/api/emails/{eid}"),
            &token,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(stale_delete.status(), StatusCode::OK);
    let cmds_stale_del = mock_state.imap_commands.lock().unwrap().clone();
    assert!(
        !cmds_stale_del.iter().any(|c| {
            let u = c.to_ascii_uppercase();
            u.contains("UID STORE") || u.contains("UID MOVE") || u.contains("UID COPY")
        }),
        "Stale INBOX:100:1 delete must not mutate/delete UV=200 mailbox, got {cmds_stale_del:?}"
    );
    assert!(
        mock_state.uids.lock().unwrap().iter().any(|(u, _)| *u == 1),
        "UV=200 UID 1 message must remain untouched on the IMAP server"
    );

    // Also verify fetch_attachment rejects stale INBOX:100:1 without issuing UID FETCH
    let owner_uid: String = state
        .db
        .call({
            let aid = acct_id.clone();
            move |conn| {
                conn.query_row(
                    "SELECT user_id FROM email_accounts WHERE id = ?1",
                    rusqlite::params![aid],
                    |r| r.get(0),
                )
                .map_err(Into::into)
            }
        })
        .await
        .unwrap();
    let acct_row = state
        .pipeline
        .load_account_for_user(&owner_uid, &acct_id)
        .await
        .unwrap();
    let connector = state.pipeline.build_connector_from_row(&acct_row).unwrap();
    mock_state.imap_commands.lock().unwrap().clear();
    let att_res = connector.fetch_attachment("INBOX:100:1", "logo1").await;
    assert!(
        att_res.is_err(),
        "fetch_attachment on stale INBOX:100:1 must fail when server UIDVALIDITY=200"
    );
    let cmds_stale_att = mock_state.imap_commands.lock().unwrap().clone();
    assert!(
        !cmds_stale_att
            .iter()
            .any(|c| c.to_ascii_uppercase().contains("UID FETCH")),
        "Stale INBOX:100:1 fetch_attachment must not issue UID FETCH, got {cmds_stale_att:?}"
    );
}

#[tokio::test]
async fn t5_srv_11_owa_cdp_blocks_ssrf_and_member_browser_path() {
    let data_dir = tempfile::tempdir().unwrap();
    let state = AppState::initialize(data_dir.path(), None).unwrap();
    let app = build_app_router(state);
    let admin_tok = setup_admin_and_token(&app).await;

    // Create member user
    let create_u = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/users",
            &admin_tok,
            Some(json!({
                "username": "owa_member",
                "displayName": "OWA Member",
                "role": "member",
                "password": "Password123!"
            })),
        ))
        .await
        .unwrap();
    assert_eq!(create_u.status(), StatusCode::CREATED);
    let login_u = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/login")
                .header("Content-Type", "application/json")
                .body(Body::from(
                    json!({ "username": "owa_member", "password": "Password123!" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(login_u.status(), StatusCode::OK);
    let login_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(login_u.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let member_tok = login_val["accessToken"].as_str().unwrap().to_string();

    // Member cannot pass link-local/private/http owaUrl
    let ssrf_resp = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/accounts/test-credentials",
            &member_tok,
            Some(json!({
                "providerType": "owa_cdp",
                "emailAddress": "m@company.local",
                "credentials": {
                    "owaUrl": "http://169.254.169.254/latest/meta-data/"
                }
            })),
        ))
        .await
        .unwrap();
    assert!(
        matches!(ssrf_resp.status(), StatusCode::BAD_REQUEST | StatusCode::FORBIDDEN),
        "owaUrl SSRF must be blocked, got {}",
        ssrf_resp.status()
    );

    // Member cannot supply browserPath
    let bp_resp = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/accounts/test-credentials",
            &member_tok,
            Some(json!({
                "providerType": "owa_cdp",
                "emailAddress": "m@company.local",
                "credentials": {
                    "owaUrl": "https://outlook.office.com/mail/",
                    "browserPath": "/bin/sh"
                }
            })),
        ))
        .await
        .unwrap();
    assert_eq!(bp_resp.status(), StatusCode::FORBIDDEN);
}

fn decode_mime_parts_text(raw_mime: &str) -> (String, String) {
    let parsed = mail_parser::MessageParser::default()
        .parse(raw_mime.as_bytes())
        .expect("valid RFC 5322 MIME");
    let plain = parsed
        .body_text(0)
        .map(|s| s.into_owned())
        .unwrap_or_default();
    let html = parsed
        .body_html(0)
        .map(|s| s.into_owned())
        .unwrap_or_default();
    (plain, html)
}

#[tokio::test]
async fn imap_smtp_reply_draft_and_send_quote_previous_email_without_leaking_local_cid_urls() {
    let (imap_port, smtp_port, mock_state) = start_mock_imap_smtp().await;
    let png_b64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
    let raw_mime = format!(
        concat!(
            "From: Alice Partner <alice@partner.example>\r\n",
            "To: user@example.com\r\n",
            "Subject: Contract Proposal\r\n",
            "Message-ID: <orig-quote-1@ex.com>\r\n",
            "Date: Mon, 01 Dec 2025 10:00:00 +0000\r\n",
            "MIME-Version: 1.0\r\n",
            "Content-Type: multipart/related; boundary=\"qbound\"\r\n",
            "\r\n",
            "--qbound\r\n",
            "Content-Type: text/html; charset=utf-8\r\n",
            "\r\n",
            "<div><p>Original contract terms line 1</p><img src=\"cid:logo1\"><img src=\"https://assets.partner.example/banner.png\"></div>\r\n",
            "--qbound\r\n",
            "Content-Type: image/png\r\n",
            "Content-Transfer-Encoding: base64\r\n",
            "Content-Disposition: inline; filename=\"logo1.png\"\r\n",
            "Content-ID: <logo1>\r\n",
            "\r\n",
            "{png_b64}\r\n",
            "--qbound--\r\n"
        ),
        png_b64 = png_b64
    );
    mock_state.uid_validity.store(100, Ordering::SeqCst);
    *mock_state.uids.lock().unwrap() = vec![(1, raw_mime)];

    let data_dir = tempfile::tempdir().unwrap();
    let state = AppState::initialize(data_dir.path(), None).unwrap();
    let app = build_app_router(state.clone());
    let token = setup_admin_and_token(&app).await;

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

    let create_resp = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/accounts",
            &token,
            Some(json!({
                "providerType": "imap",
                "emailAddress": "user@example.com",
                "displayName": "Test IMAP",
                "credentials": {
                    "host": "127.0.0.1",
                    "port": imap_port,
                    "username": "user@example.com",
                    "password": "pw",
                    "tls": false
                },
                "smtpConfig": {
                    "host": "127.0.0.1",
                    "port": smtp_port,
                    "username": "user@example.com",
                    "password": "pw",
                    "tls": false
                }
            })),
        ))
        .await
        .unwrap();
    let acct_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(create_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let acct_id = acct_val["id"].as_str().unwrap().to_string();

    let _ = app
        .clone()
        .oneshot(auth_req(
            "POST",
            &format!("/api/accounts/{acct_id}/sync"),
            &token,
            Some(json!({})),
        ))
        .await
        .unwrap();

    let list_resp = app
        .clone()
        .oneshot(auth_req("GET", "/api/emails", &token, None))
        .await
        .unwrap();
    let list_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(list_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let eid = list_val["emails"][0]["id"].as_str().unwrap().to_string();

    // 1. Save reply draft -> MIME must contain both the reply AND the quoted previous email
    let draft_resp = app
        .clone()
        .oneshot(auth_req(
            "POST",
            &format!("/api/compose/save-provider-draft/{eid}"),
            &token,
            Some(json!({ "bodyMarkdown": "My AI reply draft" })),
        ))
        .await
        .unwrap();
    assert_eq!(draft_resp.status(), StatusCode::OK);
    let drafts = mock_state.appended_drafts.lock().unwrap().clone();
    assert_eq!(drafts.len(), 1);
    let (draft_plain, draft_html) = decode_mime_parts_text(&drafts[0]);
    assert!(draft_plain.contains("My AI reply draft"), "plain={draft_plain}");
    assert!(
        draft_plain.contains("Original contract terms line 1") && draft_plain.contains("> "),
        "Draft plain text must quote original email: {draft_plain}"
    );
    assert!(
        draft_html.contains("My AI reply draft")
            && draft_html.contains("Original contract terms line 1")
            && draft_html.contains("<blockquote"),
        "Draft HTML must quote original email inside blockquote: {draft_html}"
    );
    assert!(
        draft_html.contains("src=\"https://assets.partner.example/banner.png\"")
            && !draft_html.contains("data-blocked-src"),
        "Quoted remote image src should be restored for mail clients: {draft_html}"
    );
    assert!(
        !draft_html.contains("/api/attachments/download")
            && !draft_html.contains("data-axiom-cid"),
        "Outbound draft HTML must never leak internal /api/attachments/download URLs: {draft_html}"
    );

    // Local draft_reply stored in SQLite must remain ONLY the unquoted editable reply markdown
    let detail_resp = app
        .clone()
        .oneshot(auth_req("GET", &format!("/api/emails/{eid}"), &token, None))
        .await
        .unwrap();
    let detail_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(detail_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(detail_val["draftReply"].as_str(), Some("My AI reply draft"));

    // 2. Send reply -> SMTP MIME must also quote the previous email
    let send_resp = app
        .clone()
        .oneshot(auth_req(
            "POST",
            &format!("/api/compose/reply/{eid}"),
            &token,
            Some(json!({ "bodyMarkdown": "Confirmed, sending signed copy." })),
        ))
        .await
        .unwrap();
    assert_eq!(send_resp.status(), StatusCode::OK);
    state.outbound.process_due_once().await;

    let smtp_msgs = mock_state.smtp_messages.lock().unwrap().clone();
    assert_eq!(smtp_msgs.len(), 1);
    let (sent_plain, sent_html) = decode_mime_parts_text(&smtp_msgs[0]);
    assert!(sent_plain.contains("Confirmed, sending signed copy."));
    assert!(
        sent_plain.contains("Original contract terms line 1") && sent_plain.contains("> "),
        "Sent SMTP reply plain text must quote original email: {sent_plain}"
    );
    assert!(
        sent_html.contains("Original contract terms line 1")
            && sent_html.contains("<blockquote")
            && !sent_html.contains("/api/attachments/download"),
        "Sent SMTP reply HTML must quote original email cleanly: {sent_html}"
    );
}

#[tokio::test]
async fn gmail_reply_draft_and_send_attach_thread_id_and_quote_previous_email() {
    let draft_payload_captured = Arc::new(Mutex::new(Option::<Value>::None));
    let send_payload_captured = Arc::new(Mutex::new(Option::<Value>::None));
    let dpc = draft_payload_captured.clone();
    let spc = send_payload_captured.clone();

    let mock_router = Router::new()
        .route(
            "/token",
            post(|| async {
                Json(json!({
                    "access_token": "gmail-acc-q",
                    "refresh_token": "gmail-ref-q",
                    "expires_in": 3600
                }))
            }),
        )
        .route(
            "/gmail/v1/users/me/profile",
            get(|| async {
                Json(json!({
                    "emailAddress": "guser@gmail.com",
                    "historyId": "300"
                }))
            }),
        )
        .route(
            "/gmail/v1/users/me/messages",
            get(|| async {
                Json(json!({
                    "messages": [{ "id": "gm-q1" }]
                }))
            }),
        )
        .route(
            "/gmail/v1/users/me/messages/send",
            post(move |Json(payload): Json<Value>| {
                let spc = spc.clone();
                async move {
                    *spc.lock().unwrap() = Some(payload);
                    Json(json!({ "id": "gm-sent-1" }))
                }
            }),
        )
        .route(
            "/gmail/v1/users/me/messages/{id}",
            get(|AxumPath(id): AxumPath<String>| async move {
                let body_b64 =
                    URL_SAFE_NO_PAD.encode("Original Gmail body from Alice".as_bytes());
                Json(json!({
                    "id": id,
                    "threadId": "gthread-xyz-99",
                    "labelIds": ["INBOX"],
                    "snippet": "Original Gmail body",
                    "internalDate": "1764583200000",
                    "payload": {
                        "mimeType": "text/plain",
                        "headers": [
                            { "name": "From", "value": "Alice <alice@gmail.com>" },
                            { "name": "To", "value": "guser@gmail.com" },
                            { "name": "Subject", "value": "Board Deck" },
                            { "name": "Message-ID", "value": format!("<{id}@gmail.com>") }
                        ],
                        "body": { "data": body_b64 }
                    }
                }))
            }),
        )
        .route(
            "/gmail/v1/users/me/drafts",
            post(move |Json(payload): Json<Value>| {
                let dpc = dpc.clone();
                async move {
                    *dpc.lock().unwrap() = Some(payload);
                    Json(json!({ "id": "draft-q1" }))
                }
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, mock_router).await;
    });
    let base_url = format!("http://127.0.0.1:{port}");

    let data_dir = tempfile::tempdir().unwrap();
    let state = AppState::initialize(data_dir.path(), None).unwrap();
    state.ssrf.allow_test_origin(&base_url);
    let app = build_app_router(state.clone());
    let token = setup_admin_and_token(&app).await;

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

    let exch = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/accounts/auth/gmail-exchange",
            &token,
            Some(json!({
                "code": "auth-code-q",
                "oauthBaseUrl": base_url,
                "apiBaseUrl": base_url
            })),
        ))
        .await
        .unwrap();
    let exch_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(exch.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let acct_id = exch_val["account"]["id"].as_str().unwrap().to_string();

    let _ = app
        .clone()
        .oneshot(auth_req(
            "POST",
            &format!("/api/accounts/{acct_id}/sync"),
            &token,
            Some(json!({})),
        ))
        .await
        .unwrap();

    let emails_resp = app
        .clone()
        .oneshot(auth_req("GET", "/api/emails", &token, None))
        .await
        .unwrap();
    let emails_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(emails_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let eid = emails_val["emails"][0]["id"].as_str().unwrap().to_string();

    // 1. Save reply draft -> Gmail payload must include message.threadId AND quoted body
    let draft_resp = app
        .clone()
        .oneshot(auth_req(
            "POST",
            &format!("/api/compose/save-provider-draft/{eid}"),
            &token,
            Some(json!({ "bodyMarkdown": "Looks great, thanks Alice!" })),
        ))
        .await
        .unwrap();
    assert_eq!(draft_resp.status(), StatusCode::OK);
    let draft_json = draft_payload_captured.lock().unwrap().clone().unwrap();
    assert_eq!(
        draft_json["message"]["threadId"].as_str(),
        Some("gthread-xyz-99"),
        "Gmail reply draft must attach threadId: {draft_json}"
    );
    let draft_mime = String::from_utf8(
        URL_SAFE_NO_PAD
            .decode(draft_json["message"]["raw"].as_str().unwrap())
            .unwrap(),
    )
    .unwrap();
    let (d_plain, d_html) = decode_mime_parts_text(&draft_mime);
    assert!(d_plain.contains("Looks great, thanks Alice!"));
    assert!(
        d_plain.contains("Original Gmail body from Alice"),
        "Gmail draft plain body must quote original email: {d_plain}"
    );
    assert!(
        d_html.contains("Original Gmail body from Alice") && d_html.contains("<blockquote"),
        "Gmail draft HTML body must quote original email: {d_html}"
    );

    // 2. Send reply -> Gmail messages/send must include threadId AND quoted body
    let send_resp = app
        .clone()
        .oneshot(auth_req(
            "POST",
            &format!("/api/compose/reply/{eid}"),
            &token,
            Some(json!({ "bodyMarkdown": "Deck approved." })),
        ))
        .await
        .unwrap();
    assert_eq!(send_resp.status(), StatusCode::OK);
    state.outbound.process_due_once().await;

    let send_json = send_payload_captured.lock().unwrap().clone().unwrap();
    assert_eq!(
        send_json["threadId"].as_str(),
        Some("gthread-xyz-99"),
        "Gmail sent reply must attach threadId: {send_json}"
    );
    let send_mime = String::from_utf8(
        URL_SAFE_NO_PAD
            .decode(send_json["raw"].as_str().unwrap())
            .unwrap(),
    )
    .unwrap();
    let (_, s_html) = decode_mime_parts_text(&send_mime);
    assert!(
        s_html.contains("Deck approved.") && s_html.contains("Original Gmail body from Alice"),
        "Gmail sent reply HTML must include quoted original email: {s_html}"
    );
}

#[tokio::test]
async fn ms_graph_reply_draft_and_send_use_create_reply_and_preserve_original_thread_body() {
    let create_reply_called = Arc::new(AtomicU32::new(0));
    let standalone_messages_post = Arc::new(AtomicU32::new(0));
    let patched_draft_body = Arc::new(Mutex::new(Option::<Value>::None));
    let sent_reply_body = Arc::new(Mutex::new(Option::<Value>::None));

    let crc = create_reply_called.clone();
    let smp = standalone_messages_post.clone();
    let pdb = patched_draft_body.clone();
    let srb = sent_reply_body.clone();

    let mock_router = Router::new()
        .route(
            "/{tenant}/oauth2/v2.0/devicecode",
            post(|| async {
                Json(json!({
                    "device_code": "dc-rep",
                    "user_code": "WXYZ-1234",
                    "verification_uri": "https://microsoft.com/devicelogin",
                    "expires_in": 900,
                    "interval": 1,
                    "message": "Enter code"
                }))
            }),
        )
        .route(
            "/{tenant}/oauth2/v2.0/token",
            post(|| async {
                Json(json!({
                    "access_token": "ms-token-ok",
                    "refresh_token": "ms-refresh-ok",
                    "expires_in": 3600
                }))
            }),
        )
        .route(
            "/v1.0/me",
            get(|| async {
                Json(json!({
                    "mail": "msuser@contoso.com",
                    "displayName": "MS Contoso"
                }))
            }),
        )
        .route(
            "/v1.0/me/mailFolders/{folder}/messages/delta",
            get(|| async {
                Json(json!({
                    "value": [{
                        "id": "ms-orig-42",
                        "conversationId": "ms-conv-42",
                        "subject": "Quarterly Forecast",
                        "from": { "emailAddress": { "name": "Boss", "address": "boss@contoso.com" } },
                        "toRecipients": [{ "emailAddress": { "address": "msuser@contoso.com" } }],
                        "body": { "contentType": "HTML", "content": "<p>Hi team, please review Q4 numbers.</p>" },
                        "receivedDateTime": "2026-12-01T10:00:00Z",
                        "isRead": false,
                        "hasAttachments": false
                    }],
                    "@odata.deltaLink": "http://placeholder/delta2"
                }))
            }),
        )
        .route(
            "/v1.0/me/messages",
            post(move || {
                let smp = smp.clone();
                async move {
                    smp.fetch_add(1, Ordering::SeqCst);
                    Json(json!({ "id": "standalone-wrong" }))
                }
            }),
        )
        .route(
            "/v1.0/me/messages/{id}/createReply",
            post(move |AxumPath(id): AxumPath<String>| {
                let crc = crc.clone();
                async move {
                    assert_eq!(id, "ms-orig-42");
                    crc.fetch_add(1, Ordering::SeqCst);
                    Json(json!({
                        "id": "ms-draft-reply-1",
                        "body": {
                            "contentType": "html",
                            "content": "<html><body dir=\"ltr\"><hr id=\"stopSpelling\"><div><b>From:</b> Boss<br><p>Hi team, please review Q4 numbers.</p></div></body></html>"
                        }
                    }))
                }
            }),
        )
        .route(
            "/v1.0/me/messages/{id}",
            patch(move |AxumPath(id): AxumPath<String>, Json(payload): Json<Value>| {
                let pdb = pdb.clone();
                async move {
                    assert_eq!(id, "ms-draft-reply-1");
                    *pdb.lock().unwrap() = Some(payload);
                    Json(json!({ "id": id }))
                }
            }),
        )
        .route(
            "/v1.0/me/messages/{id}/reply",
            post(move |AxumPath(id): AxumPath<String>, Json(payload): Json<Value>| {
                let srb = srb.clone();
                async move {
                    assert_eq!(id, "ms-orig-42");
                    *srb.lock().unwrap() = Some(payload);
                    Json(json!({}))
                }
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, mock_router).await;
    });
    let base_url = format!("http://127.0.0.1:{port}");

    let data_dir = tempfile::tempdir().unwrap();
    let state = AppState::initialize(data_dir.path(), None).unwrap();
    state.ssrf.allow_test_origin(&base_url);
    let app = build_app_router(state.clone());
    let token = setup_admin_and_token(&app).await;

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

    let _ = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/accounts/auth/microsoft-device-code",
            &token,
            Some(json!({ "oauthBaseUrl": base_url, "graphBaseUrl": base_url })),
        ))
        .await
        .unwrap();
    let p_resp = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/accounts/auth/microsoft-poll",
            &token,
            Some(json!({ "deviceCode": "dc-rep", "oauthBaseUrl": base_url, "graphBaseUrl": base_url })),
        ))
        .await
        .unwrap();
    let p_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(p_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let acct_id = p_val["account"]["id"].as_str().unwrap().to_string();

    let _ = app
        .clone()
        .oneshot(auth_req(
            "POST",
            &format!("/api/accounts/{acct_id}/sync"),
            &token,
            Some(json!({})),
        ))
        .await
        .unwrap();

    let emails_resp = app
        .clone()
        .oneshot(auth_req("GET", "/api/emails", &token, None))
        .await
        .unwrap();
    let emails_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(emails_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let eid = emails_val["emails"][0]["id"].as_str().unwrap().to_string();

    // 1. Save reply draft -> must call createReply + PATCH prepending reply above Exchange's thread HTML
    let draft_resp = app
        .clone()
        .oneshot(auth_req(
            "POST",
            &format!("/api/compose/save-provider-draft/{eid}"),
            &token,
            Some(json!({ "bodyMarkdown": "Reviewed **Q4** numbers!" })),
        ))
        .await
        .unwrap();
    assert_eq!(draft_resp.status(), StatusCode::OK);
    assert_eq!(
        create_reply_called.load(Ordering::SeqCst),
        1,
        "MS Graph reply draft must call /createReply instead of standalone POST /me/messages"
    );
    assert_eq!(standalone_messages_post.load(Ordering::SeqCst), 0);

    let patched = patched_draft_body.lock().unwrap().clone().unwrap();
    let patched_html = patched["body"]["content"].as_str().unwrap();
    let reply_pos = patched_html
        .find("Reviewed <strong>Q4</strong> numbers!")
        .expect("patched HTML must contain formatted reply");
    let orig_pos = patched_html
        .find("Hi team, please review Q4 numbers.")
        .expect("patched HTML must preserve Exchange's original thread HTML");
    assert!(
        reply_pos < orig_pos,
        "Reply must appear above original quoted thread: {patched_html}"
    );
    assert_eq!(
        patched_html.matches("Hi team, please review Q4 numbers.").count(),
        1,
        "Must not double-quote original email on MS Graph: {patched_html}"
    );

    // 2. Send reply -> must use comment without message.body wiping thread history
    let send_resp = app
        .clone()
        .oneshot(auth_req(
            "POST",
            &format!("/api/compose/reply/{eid}"),
            &token,
            Some(json!({ "bodyMarkdown": "Approved for board!" })),
        ))
        .await
        .unwrap();
    assert_eq!(send_resp.status(), StatusCode::OK);
    state.outbound.process_due_once().await;

    let sent_payload = sent_reply_body.lock().unwrap().clone().unwrap();
    let comment = sent_payload["comment"].as_str().unwrap_or("");
    assert!(
        comment.contains("Approved for board!"),
        "MS Graph reply comment should carry formatted reply: {sent_payload}"
    );
    assert!(
        sent_payload.get("message").is_none() || sent_payload["message"].get("body").is_none(),
        "MS Graph attachment-free reply must NOT pass message.body (which wipes original quote): {sent_payload}"
    );
}

#[tokio::test]
async fn owa_cdp_reply_draft_send_and_sync_use_reply_to_item_and_preserve_full_body() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let ws_url = format!("ws://127.0.0.1:{port}/devtools/page/1");
    let eval_expressions = Arc::new(Mutex::new(Vec::<String>::new()));
    let eval_c = eval_expressions.clone();

    let ws_url_for_list = ws_url.clone();
    let cdp_router = Router::new()
        .route(
            "/json/list",
            get(move || {
                let u = ws_url_for_list.clone();
                async move { Json(json!([{ "id": "1", "type": "page", "webSocketDebuggerUrl": u }])) }
            }),
        )
        .route(
            "/devtools/page/1",
            get(move |ws: WebSocketUpgrade| {
                let eval_c = eval_c.clone();
                async move {
                    ws.on_upgrade(move |mut socket| {
                        let eval_c = eval_c.clone();
                        async move {
                            while let Some(Ok(AxumWsMsg::Text(txt))) = socket.recv().await {
                                if let Ok(req) = serde_json::from_str::<Value>(&txt) {
                                    let id = req["id"].as_u64().unwrap_or(0);
                                    let method = req["method"].as_str().unwrap_or("");
                                    if method == "Network.enable" {
                                        let _ = socket
                                            .send(AxumWsMsg::Text(
                                                json!({ "id": id, "result": {} }).to_string().into(),
                                            ))
                                            .await;
                                        let _ = socket
                                            .send(AxumWsMsg::Text(
                                                json!({
                                                    "method": "Network.responseReceived",
                                                    "params": {
                                                        "requestId": "req-owa-svc-1",
                                                        "response": { "url": "https://outlook.office.com/owa/service.svc?action=GetItem" }
                                                    }
                                                })
                                                .to_string()
                                                .into(),
                                            ))
                                            .await;
                                    } else if method == "Runtime.evaluate" {
                                        let expr = req["params"]["expression"]
                                            .as_str()
                                            .unwrap_or("")
                                            .to_string();
                                        eval_c.lock().unwrap().push(expr.clone());
                                        let val = if expr.contains("CreateItemJsonRequest:#Exchange") {
                                            json!({ "ok": true, "id": "owa-reply-item-99" }).to_string()
                                        } else {
                                            "Outlook Web".to_string()
                                        };
                                        let _ = socket
                                            .send(AxumWsMsg::Text(
                                                json!({
                                                    "id": id,
                                                    "result": { "result": { "value": val } }
                                                })
                                                .to_string()
                                                .into(),
                                            ))
                                            .await;
                                    } else if method == "Network.getResponseBody" {
                                        // Simulate Exchange GetItem returning BOTH stripped UniqueBody and full Body
                                        let body_str = json!({
                                            "owaServiceItems": [{
                                                "ItemId": { "Id": "owa-orig-1", "ChangeKey": "ck-orig-1" },
                                                "ConversationId": { "Id": "owa-conv-1" },
                                                "InternetMessageId": "<owa-orig-1@company.local>",
                                                "Subject": "Project Helios",
                                                "From": { "Mailbox": { "Name": "Director", "EmailAddress": "director@company.local" } },
                                                "UniqueBody": { "BodyType": "HTML", "Value": "<div><p>Can you confirm timeline?</p></div>" },
                                                "Body": { "BodyType": "HTML", "Value": "<div><p>Can you confirm timeline?</p><hr><p>Earlier thread history in OWA</p></div>" },
                                                "DateTimeReceived": "2026-12-01T12:00:00Z",
                                                "IsRead": false
                                            }]
                                        })
                                        .to_string();
                                        let _ = socket
                                            .send(AxumWsMsg::Text(
                                                json!({
                                                    "id": id,
                                                    "result": { "body": body_str, "base64Encoded": false }
                                                })
                                                .to_string()
                                                .into(),
                                            ))
                                            .await;
                                    } else {
                                        let _ = socket
                                            .send(AxumWsMsg::Text(
                                                json!({ "id": id, "result": {} }).to_string().into(),
                                            ))
                                            .await;
                                    }
                                }
                            }
                        }
                    })
                }
            }),
        );

    tokio::spawn(async move {
        let _ = axum::serve(listener, cdp_router).await;
    });

    let data_dir = tempfile::tempdir().unwrap();
    let state = AppState::initialize(data_dir.path(), None).unwrap();
    let cdp_http = format!("http://127.0.0.1:{port}");
    state.ssrf.allow_test_origin(&cdp_http);
    let app = build_app_router(state.clone());
    let token = setup_admin_and_token(&app).await;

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

    let create_owa = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/accounts",
            &token,
            Some(json!({
                "providerType": "owa_cdp",
                "emailAddress": "me@company.local",
                "displayName": "Corporate OWA",
                "credentials": {
                    "owaUrl": "https://outlook.office.com/mail/",
                    "cdpUrl": cdp_http
                }
            })),
        ))
        .await
        .unwrap();
    let owa_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(create_owa.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let owa_id = owa_val["id"].as_str().unwrap().to_string();

    let _ = app
        .clone()
        .oneshot(auth_req(
            "POST",
            &format!("/api/accounts/{owa_id}/owa-login"),
            &token,
            Some(json!({})),
        ))
        .await
        .unwrap();
    let _ = app
        .clone()
        .oneshot(auth_req(
            "POST",
            &format!("/api/accounts/{owa_id}/sync"),
            &token,
            Some(json!({})),
        ))
        .await
        .unwrap();

    let emails_resp = app
        .clone()
        .oneshot(auth_req("GET", "/api/emails", &token, None))
        .await
        .unwrap();
    let emails_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(emails_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let eid = emails_val["emails"][0]["id"].as_str().unwrap().to_string();

    // 1. Synced OWA item must preserve full Body (including "Earlier thread history in OWA"), not stripped UniqueBody
    let detail_resp = app
        .clone()
        .oneshot(auth_req("GET", &format!("/api/emails/{eid}"), &token, None))
        .await
        .unwrap();
    let detail_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(detail_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let body_plain = detail_val["bodyPlain"].as_str().unwrap_or("");
    assert!(
        body_plain.contains("Earlier thread history in OWA"),
        "OWA parser must prefer full Body over stripped UniqueBody: {body_plain}"
    );

    // 2. Save reply draft via OWA CDP -> must generate ReplyToItem:#Exchange with ReferenceItemId & NewBodyContent
    eval_expressions.lock().unwrap().clear();
    let draft_resp = app
        .clone()
        .oneshot(auth_req(
            "POST",
            &format!("/api/compose/save-provider-draft/{eid}"),
            &token,
            Some(json!({ "bodyMarkdown": "Timeline confirmed for Friday." })),
        ))
        .await
        .unwrap();
    assert_eq!(draft_resp.status(), StatusCode::OK);
    let exprs = eval_expressions.lock().unwrap().clone();
    let create_draft_js = exprs
        .iter()
        .find(|e| e.contains("CreateItemJsonRequest:#Exchange"))
        .expect("Expected CreateItem JS evaluation");
    assert!(
        create_draft_js.contains("ReplyToItem:#Exchange")
            && create_draft_js.contains("ReferenceItemId")
            && create_draft_js.contains("NewBodyContent")
            && create_draft_js.contains("owa-orig-1")
            && create_draft_js.contains("SaveOnly"),
        "OWA save_draft_via_cdp must use ReplyToItem:#Exchange with ReferenceItemId & SaveOnly: {create_draft_js}"
    );
    assert!(
        create_draft_js.contains("Earlier thread history in OWA"),
        "OWA fallback fullHtml must also carry quoted previous email if ReferenceItemId lookup fails"
    );

    // 3. Send reply via OWA CDP -> must fall back to CDP CreateItem (SendAndSaveCopy) with ReplyToItem:#Exchange
    eval_expressions.lock().unwrap().clear();
    let send_resp = app
        .clone()
        .oneshot(auth_req(
            "POST",
            &format!("/api/compose/reply/{eid}"),
            &token,
            Some(json!({ "bodyMarkdown": "Sending final Helios schedule." })),
        ))
        .await
        .unwrap();
    assert_eq!(send_resp.status(), StatusCode::OK);
    state.outbound.process_due_once().await;

    let send_exprs = eval_expressions.lock().unwrap().clone();
    let send_js = send_exprs
        .iter()
        .find(|e| e.contains("CreateItemJsonRequest:#Exchange"))
        .expect("Expected OWA send_message to fall back to CDP CreateItem");
    assert!(
        send_js.contains("ReplyToItem:#Exchange")
            && send_js.contains("SendAndSaveCopy")
            && send_js.contains("owa-orig-1"),
        "OWA send_message_via_cdp must use ReplyToItem:#Exchange with SendAndSaveCopy: {send_js}"
    );
}

#[tokio::test]
async fn outlook_drafts_and_sends_preserve_single_newline_breaks_and_append_sent_via_axiom_above_quotes() {
    let patched_draft_body = Arc::new(Mutex::new(Option::<Value>::None));
    let standalone_draft_body = Arc::new(Mutex::new(Option::<Value>::None));
    let sent_mail_body = Arc::new(Mutex::new(Option::<Value>::None));
    let sent_reply_body = Arc::new(Mutex::new(Option::<Value>::None));

    let pdb = patched_draft_body.clone();
    let sdb = standalone_draft_body.clone();
    let smb = sent_mail_body.clone();
    let srb = sent_reply_body.clone();

    let mock_router = Router::new()
        .route(
            "/{tenant}/oauth2/v2.0/devicecode",
            post(|| async {
                Json(json!({
                    "device_code": "dc-sig",
                    "user_code": "ABCD-9999",
                    "verification_uri": "https://microsoft.com/devicelogin",
                    "expires_in": 900,
                    "interval": 1,
                    "message": "Enter code"
                }))
            }),
        )
        .route(
            "/{tenant}/oauth2/v2.0/token",
            post(|| async {
                Json(json!({
                    "access_token": "ms-token-sig",
                    "refresh_token": "ms-refresh-sig",
                    "expires_in": 3600
                }))
            }),
        )
        .route(
            "/v1.0/me",
            get(|| async {
                Json(json!({
                    "mail": "user@example.com",
                    "displayName": "Ayşe Yılmaz"
                }))
            }),
        )
        .route(
            "/v1.0/me/mailFolders/{folder}/messages/delta",
            get(|| async {
                Json(json!({
                    "value": [{
                        "id": "ms-orig-sig-1",
                        "conversationId": "ms-conv-sig-1",
                        "subject": "Quarterly Project Update",
                        "from": { "emailAddress": { "name": "Partner", "address": "partner@example.org" } },
                        "toRecipients": [{ "emailAddress": { "address": "user@example.com" } }],
                        "body": { "contentType": "HTML", "content": "<p>Could you confirm Friday's project agenda?</p>" },
                        "receivedDateTime": "2026-12-08T09:00:00Z",
                        "isRead": false,
                        "hasAttachments": false
                    }],
                    "@odata.deltaLink": "http://placeholder/delta-sig"
                }))
            }),
        )
        .route(
            "/v1.0/me/messages",
            post(move |Json(payload): Json<Value>| {
                let sdb = sdb.clone();
                async move {
                    *sdb.lock().unwrap() = Some(payload);
                    Json(json!({ "id": "ms-new-draft-1" }))
                }
            }),
        )
        .route(
            "/v1.0/me/messages/{id}/createReply",
            post(|AxumPath(_id): AxumPath<String>| async {
                Json(json!({
                    "id": "ms-draft-sig-1",
                    "body": {
                        "contentType": "html",
                        "content": "<html><body dir=\"ltr\"><hr id=\"stopSpelling\"><div><p>Could you confirm Friday's project agenda?</p></div></body></html>"
                    }
                }))
            }),
        )
        .route(
            "/v1.0/me/messages/{id}",
            patch(move |AxumPath(id): AxumPath<String>, Json(payload): Json<Value>| {
                let pdb = pdb.clone();
                async move {
                    *pdb.lock().unwrap() = Some(payload);
                    Json(json!({ "id": id }))
                }
            }),
        )
        .route(
            "/v1.0/me/messages/{id}/reply",
            post(move |AxumPath(_id): AxumPath<String>, Json(payload): Json<Value>| {
                let srb = srb.clone();
                async move {
                    *srb.lock().unwrap() = Some(payload);
                    Json(json!({}))
                }
            }),
        )
        .route(
            "/v1.0/me/sendMail",
            post(move |Json(payload): Json<Value>| {
                let smb = smb.clone();
                async move {
                    *smb.lock().unwrap() = Some(payload);
                    Json(json!({}))
                }
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, mock_router).await;
    });
    let base_url = format!("http://127.0.0.1:{port}");

    let data_dir = tempfile::tempdir().unwrap();
    let state = AppState::initialize(data_dir.path(), None).unwrap();
    state.ssrf.allow_test_origin(&base_url);
    let app = build_app_router(state.clone());
    let token = setup_admin_and_token(&app).await;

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

    let _ = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/accounts/auth/microsoft-device-code",
            &token,
            Some(json!({ "oauthBaseUrl": base_url, "graphBaseUrl": base_url })),
        ))
        .await
        .unwrap();
    let p_resp = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/accounts/auth/microsoft-poll",
            &token,
            Some(json!({ "deviceCode": "dc-sig", "oauthBaseUrl": base_url, "graphBaseUrl": base_url })),
        ))
        .await
        .unwrap();
    let p_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(p_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let acct_id = p_val["account"]["id"].as_str().unwrap().to_string();

    let _ = app
        .clone()
        .oneshot(auth_req(
            "POST",
            &format!("/api/accounts/{acct_id}/sync"),
            &token,
            Some(json!({})),
        ))
        .await
        .unwrap();

    let emails_resp = app
        .clone()
        .oneshot(auth_req("GET", "/api/emails", &token, None))
        .await
        .unwrap();
    let emails_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(emails_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let eid = emails_val["emails"][0]["id"].as_str().unwrap().to_string();

    // 1. Save reply draft with single newline sign-off ("Best regards,\nAyşe Yılmaz"), then re-save using stored draft_reply
    let signoff_md = "Confirmed for Friday's session.\n\nBest regards,\nAyşe Yılmaz";
    let d1 = app
        .clone()
        .oneshot(auth_req(
            "POST",
            &format!("/api/compose/save-provider-draft/{eid}"),
            &token,
            Some(json!({ "bodyMarkdown": signoff_md })),
        ))
        .await
        .unwrap();
    assert_eq!(d1.status(), StatusCode::OK);

    // Second save omitting bodyMarkdown (uses stored `emails.draft_reply` from SQLite -> must NOT duplicate footer!)
    let d2 = app
        .clone()
        .oneshot(auth_req(
            "POST",
            &format!("/api/compose/save-provider-draft/{eid}"),
            &token,
            Some(json!({})),
        ))
        .await
        .unwrap();
    assert_eq!(d2.status(), StatusCode::OK);

    let patched_html = patched_draft_body
        .lock()
        .unwrap()
        .clone()
        .unwrap()["body"]["content"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        patched_html.contains("<p>Best regards,<br />\nAyşe Yılmaz</p>"),
        "Outlook draft must preserve single newline before sender name via <br />: {patched_html}"
    );
    assert_eq!(
        patched_html.matches("https://github.com/ygeRR/axiom").count(),
        1,
        "Sent via Axiom repo link must appear exactly once even after re-saving: {patched_html}"
    );
    let name_pos = patched_html.find("Ayşe Yılmaz").unwrap();
    let footer_pos = patched_html.find("https://github.com/ygeRR/axiom").unwrap();
    let hr_pos = patched_html.find("<hr id=\"stopSpelling\">").unwrap();
    assert!(
        name_pos < footer_pos && footer_pos < hr_pos,
        "Sent via Axiom footer must sit below sender sign-off and ABOVE Outlook's quoted thread divider: {patched_html}"
    );

    // Stored SQLite draft_reply must stay clean without appended footer
    let detail_resp = app
        .clone()
        .oneshot(auth_req("GET", &format!("/api/emails/{eid}"), &token, None))
        .await
        .unwrap();
    let detail_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(detail_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(detail_val["draftReply"].as_str(), Some(signoff_md));

    // 2. Standalone new draft (`POST /api/compose/save-new-draft`) preserves <br /> and includes Sent via Axiom
    let nd_resp = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/compose/save-new-draft",
            &token,
            Some(json!({
                "accountId": acct_id,
                "to": [{ "address": "colleague@example.com" }],
                "subject": "New Proposal",
                "bodyMarkdown": "Please review attached.\nAyşe"
            })),
        ))
        .await
        .unwrap();
    assert_eq!(nd_resp.status(), StatusCode::OK);
    let new_draft_html = standalone_draft_body
        .lock()
        .unwrap()
        .clone()
        .unwrap()["body"]["content"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(new_draft_html.contains("Please review attached.<br />\nAyşe"));
    assert_eq!(
        new_draft_html.matches("https://github.com/ygeRR/axiom").count(),
        1
    );

    // 3. Forward (`POST /api/compose/forward/{eid}`) places Sent via Axiom ABOVE "--- Forwarded message ---"
    let fwd_resp = app
        .clone()
        .oneshot(auth_req(
            "POST",
            &format!("/api/compose/forward/{eid}"),
            &token,
            Some(json!({
                "to": [{ "address": "director@example.com" }],
                "bodyMarkdown": "Sharing for visibility,\nAyşe"
            })),
        ))
        .await
        .unwrap();
    assert_eq!(fwd_resp.status(), StatusCode::OK);
    state.outbound.process_due_once().await;

    let fwd_html = sent_mail_body
        .lock()
        .unwrap()
        .clone()
        .unwrap()["message"]["body"]["content"]
        .as_str()
        .unwrap()
        .to_string();
    let fwd_sign_pos = fwd_html.find("Sharing for visibility,<br />\nAyşe").unwrap();
    let fwd_footer_pos = fwd_html.find("https://github.com/ygeRR/axiom").unwrap();
    let fwd_divider_pos = fwd_html.find("Forwarded message").unwrap();
    assert!(
        fwd_sign_pos < fwd_footer_pos && fwd_footer_pos < fwd_divider_pos,
        "Forward must place Sent via Axiom above the forwarded message block: {fwd_html}"
    );

    // 4. Disabling `enableSentViaAxiom` omits footer while keeping `<br />` hard breaks
    let disable_resp = app
        .clone()
        .oneshot(auth_req(
            "PUT",
            "/api/settings",
            &token,
            Some(json!({ "enableSentViaAxiom": false })),
        ))
        .await
        .unwrap();
    assert_eq!(disable_resp.status(), StatusCode::OK);

    let rep_no_footer = app
        .clone()
        .oneshot(auth_req(
            "POST",
            &format!("/api/compose/reply/{eid}"),
            &token,
            Some(json!({ "bodyMarkdown": "Quick note,\nAyşe" })),
        ))
        .await
        .unwrap();
    assert_eq!(rep_no_footer.status(), StatusCode::OK);
    state.outbound.process_due_once().await;

    let reply_comment = sent_reply_body
        .lock()
        .unwrap()
        .clone()
        .unwrap()["comment"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(reply_comment.contains("Quick note,<br />\nAyşe"));
    assert!(
        !reply_comment.contains("https://github.com/ygeRR/axiom"),
        "Disabled enableSentViaAxiom must omit footer: {reply_comment}"
    );
}
