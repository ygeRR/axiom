use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::routing::post;
use axum::{Json, Router};
use axiom_server::routes::build_app_router;
use axiom_server::services::email::{EmailAddress, RawEmail, RawEmailAttachment};
use axiom_server::services::html_email::{render_html_for_view, sanitize_email_html};
use axiom_server::services::pipeline::IngestOutcome;
use axiom_server::state::AppState;
use rusqlite::params;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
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

#[test]
fn html_sanitizer_blocks_xss_tracking_pixels_and_handles_regex_metachar_cids() {
    let mut cid_map = HashMap::new();
    cid_map.insert(
        "img+(1)[2].png@mail".to_string(),
        "/api/attachments/download?sha256=deadbeef&exp=9999&sig=sig&inline=1".to_string(),
    );

    let dirty = r##"
        <div style="background-color: #ffffff; color: #000000;" bgcolor="#ffffff">
            <script>alert('xss')</script>
            <iframe src="https://evil.com"></iframe>
            <form action="https://phish.com"><input type="text"></form>
            <img src="cid:img+(1)[2].png@mail" onload="steal()" />
            <img src="https://track.example.com/1x1.gif" width="1" height="1" />
            <a href="https://good.example.com" onclick="evil()">Open</a>
            <a href="javascript:alert(1)">BadLink</a>
        </div>
    "##;

    let out = sanitize_email_html(dirty, &cid_map);
    assert!(!out.body_html_sanitized.contains("<script"));
    assert!(!out.body_html_sanitized.contains("<iframe"));
    assert!(!out.body_html_sanitized.contains("<form"));
    assert!(!out.body_html_sanitized.contains("onload"));
    assert!(!out.body_html_sanitized.contains("onclick"));
    assert!(!out.body_html_sanitized.contains("javascript:"));
    assert!(out.has_remote_images);
    assert!(out
        .body_html_sanitized
        .contains("data-blocked-src=\"https://track.example.com/1x1.gif\""));
    assert!(out
        .body_html_sanitized
        .contains("/api/attachments/download?sha256=deadbeef"));
    assert!(out.body_html_sanitized.contains("noopener noreferrer"));
    assert!(out.body_html_sanitized.contains("target=\"_blank\""));

    let adapted = render_html_for_view(&out.body_html_sanitized, false, true, None);
    assert!(!adapted.contains("#ffffff"));
    assert!(adapted.contains("#16162a"));
    assert!(adapted.contains("data-blocked-src="));

    let unblocked = render_html_for_view(&out.body_html_sanitized, true, false, None);
    assert!(unblocked.contains("src=\"https://track.example.com/1x1.gif\""));
    assert!(!unblocked.contains("data-blocked-src="));
}

#[test]
fn regression_proto_rel_pixel_css_escapes_comments_and_dark_bg_preservation() {
    let cid_map = HashMap::new();
    let dirty = r#"
        <div>
            <img src="//evil.com/proto-rel.png" />
            <div style="background:u\72l(https://evil.com/csshex.png)">hex</div>
            <div style="background:u/*x*/rl(https://evil.com/csscomment.png)">comment</div>
            <div style="background-color: #000000; color: #000000;">dark1</div>
            <div style="background-color:#000000;color:#000000;">dark2</div>
        </div>
    "#;

    let out = sanitize_email_html(dirty, &cid_map);
    assert!(out.has_remote_images);
    assert!(
        out.body_html_sanitized
            .contains("data-blocked-src=\"//evil.com/proto-rel.png\""),
        "Protocol-relative //evil.com image must be blocked: {}",
        out.body_html_sanitized
    );
    assert!(
        !out.body_html_sanitized
            .contains(" src=\"//evil.com/proto-rel.png\""),
        "Protocol-relative src must not remain unblocked: {}",
        out.body_html_sanitized
    );
    assert!(
        !out.body_html_sanitized.contains("csshex.png"),
        "CSS hex-escaped url() must be stripped: {}",
        out.body_html_sanitized
    );
    assert!(
        !out.body_html_sanitized.contains("csscomment.png"),
        "CSS comment-obfuscated url() must be stripped: {}",
        out.body_html_sanitized
    );

    let adapted = render_html_for_view(&out.body_html_sanitized, false, true, None);
    assert!(
        adapted.contains("background-color: #000000; color: #e8e8f0;"),
        "background-color: #000000 must be preserved while foreground color becomes #e8e8f0: {adapted}"
    );
    assert!(
        adapted.contains("background-color:#000000;color:#e8e8f0;"),
        "background-color:#000000;color:#e8e8f0 must preserve semicolon cleanly: {adapted}"
    );
}

#[test]
fn regression_css_image_set_and_webkit_image_set_stripped() {
    let cid_map = HashMap::new();
    let dirty = r#"
        <div>
            <div style="background-image:image-set('https://evil.com/is1.png' 1x)">is1</div>
            <div style="background:-webkit-image-set('https://evil.com/is3.png' 1x)">is3</div>
            <div style="background-image:cross-fade(url('https://evil.com/cf.png'), 50%)">cf</div>
            <div style="background-image:src('https://evil.com/src.png')">src</div>
            <div style="background:https://evil.com/bare.png">bare</div>
        </div>
    "#;

    let out = sanitize_email_html(dirty, &cid_map);
    for blocked in ["is1.png", "is3.png", "cf.png", "src.png", "bare.png", "image-set", "-webkit-image-set", "cross-fade"] {
        assert!(
            !out.body_html_sanitized.contains(blocked),
            "Sanitized HTML must strip {blocked}: {}",
            out.body_html_sanitized
        );
    }
    assert!(!out.body_html_sanitized.contains("style="));

    let adapted = render_html_for_view(&out.body_html_sanitized, false, true, None);
    for blocked in ["is1.png", "is3.png", "cf.png", "src.png", "bare.png", "image-set", "-webkit-image-set"] {
        assert!(
            !adapted.contains(blocked),
            "Adapted HTML must strip {blocked}: {adapted}"
        );
    }
}

#[tokio::test]
async fn regression_verbatim_amp_escaped_signed_cid_url_downloads_unauthenticated() {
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
                "emailAddress": "me@company.com",
                "displayName": "Work",
                "credentials": { "host": "127.0.0.1", "port": 143, "password": "pw", "tls": false }
            })),
        ))
        .await
        .unwrap();
    assert_eq!(acct_resp.status(), StatusCode::CREATED);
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

    let png_bytes = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01\x08\x06\x00\x00\x00\x1f\x15c4".to_vec();
    let out = state
        .pipeline
        .ingest_raw_email(
            &acct_row,
            RawEmail {
                provider_message_id: "INBOX:100:7".to_string(),
                provider_thread_id: None,
                internet_message_id: Some("<cid-amp@example.com>".to_string()),
                in_reply_to: None,
                references: Vec::new(),
                folder_name: "INBOX".to_string(),
                from_address: "sender@example.com".to_string(),
                from_name: "Sender".to_string(),
                to: vec![EmailAddress {
                    name: None,
                    address: "me@company.com".to_string(),
                }],
                cc: Vec::new(),
                bcc: Vec::new(),
                reply_to: None,
                list_unsubscribe: None,
                list_unsubscribe_post: None,
                subject: "Inline CID Download Test".to_string(),
                body_plain: "Inline image".to_string(),
                body_html: Some(r#"<div><img src="cid:logo@example.com" /></div>"#.to_string()),
                received_at: "2026-12-01T09:00:00Z".to_string(),
                is_read: false,
                is_starred: false,
                is_sent_by_me: false,
                headers: BTreeMap::new(),
                attachments: vec![RawEmailAttachment {
                    provider_attachment_id: Some("cid-1".to_string()),
                    filename: "logo.png".to_string(),
                    mime_type: "image/png".to_string(),
                    content_id: Some("logo@example.com".to_string()),
                    is_inline: true,
                    bytes: png_bytes.clone(),
                }],
            },
        )
        .await
        .unwrap();
    let eid = match out {
        IngestOutcome::Queued(id) => id,
        _ => panic!("Expected Queued"),
    };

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
    let html_sanitized = detail["bodyHtmlSanitized"].as_str().unwrap();

    // Slice verbatim src="..." (containing &amp;) from bodyHtmlSanitized without unescaping
    let marker = "src=\"/api/attachments/download?";
    let start = html_sanitized
        .find(marker)
        .expect("Expected rewritten signed attachment src")
        + "src=\"".len();
    let end = html_sanitized[start..].find('"').unwrap() + start;
    let verbatim_src = &html_sanitized[start..end];
    assert!(
        verbatim_src.contains("&amp;exp=") && verbatim_src.contains("&amp;sig="),
        "Expected HTML-escaped &amp; query delimiters in bodyHtmlSanitized: {verbatim_src}"
    );

    // Request the verbatim URL unauthenticated (no Authorization header)
    let dl_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(verbatim_src)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        dl_resp.status(),
        StatusCode::OK,
        "Verbatim &amp;-escaped signed media URL must return 200 OK"
    );
    let disp = dl_resp
        .headers()
        .get("content-disposition")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        disp.starts_with("inline;"),
        "Expected inline Content-Disposition via &amp;inline=1, got: {disp}"
    );
    let body_bytes = axum::body::to_bytes(dl_resp.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(body_bytes.as_ref(), png_bytes.as_slice());

    // Tampered signature with &amp; delimiter must still fail HMAC check with 403 Forbidden
    let tampered_src = verbatim_src.replacen("&amp;sig=", "&amp;sig=tamper", 1);
    let bad_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(&tampered_src)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_resp.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn ingestion_pipeline_rules_vip_threads_analysis_failure_and_dynamic_remote_unblock() {
    let return_bad_json = Arc::new(AtomicBool::new(false));
    let rbj = return_bad_json.clone();

    let mock_ai = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(req): Json<Value>| {
            let rbj = rbj.clone();
            async move {
                if rbj.load(Ordering::SeqCst) {
                    return (
                        StatusCode::OK,
                        Json(json!({
                            "choices": [{ "message": { "content": "not valid json output" } }]
                        })),
                    );
                }
                let prompt_txt = req["messages"]
                    .as_array()
                    .and_then(|a| a.last())
                    .and_then(|m| m["content"].as_str())
                    .unwrap_or("");
                let sys_txt = req["messages"]
                    .as_array()
                    .and_then(|a| a.first())
                    .and_then(|m| m["content"].as_str())
                    .unwrap_or("");

                let content = if sys_txt.contains("commitments") {
                    json!({
                        "classification": "actionable",
                        "priority": "medium",
                        "sentiment": "neutral",
                        "summary": "Sent proposal with commitments.",
                        "commitments": [{ "task": "Send signed contract", "deadline": "2026-12-20T12:00:00Z", "priority": "high" }],
                        "followUps": [{ "task": "Confirm receipt", "assignee": "client@example.com", "deadline": "2026-12-22T12:00:00Z", "priority": "medium" }]
                    })
                    .to_string()
                } else if sys_txt.contains("Draft") || prompt_txt.contains("Draft a reply") {
                    "Thank you, we will review this today.".to_string()
                } else {
                    json!({
                        "classification": "actionable",
                        "priority": "low",
                        "sentiment": "urgent",
                        "summary": "Vendor requires urgent approval.",
                        "actionItems": [{ "task": "Approve invoice #42", "deadline": "2026-12-15T09:00:00Z", "assignee": "Admin", "priority": "high" }],
                        "topics": ["finance", "invoice"],
                        "requiresReply": true
                    })
                    .to_string()
                };

                (
                    StatusCode::OK,
                    Json(json!({
                        "choices": [{ "message": { "content": content } }]
                    })),
                )
            }
        }),
    );

    let ai_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ai_port = ai_listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(ai_listener, mock_ai).await;
    });

    let data_dir = tempfile::tempdir().unwrap();
    let state = AppState::initialize(data_dir.path(), None).unwrap();
    let app = build_app_router(state.clone());
    let (token, user_id) = setup_admin_and_token(&app).await;

    // Configure mock LLM provider
    let prov_resp = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/providers",
            &token,
            Some(json!({
                "name": "Mock OpenAI",
                "providerKind": "openai",
                "baseUrl": format!("http://127.0.0.1:{ai_port}/v1"),
                "chatModel": "gpt-test",
                "isDefault": true
            })),
        ))
        .await
        .unwrap();
    assert_eq!(prov_resp.status(), StatusCode::CREATED);

    // Create account with autoDraftReplies=true
    let acct_resp = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/accounts",
            &token,
            Some(json!({
                "providerType": "imap",
                "emailAddress": "me@company.com",
                "displayName": "Work",
                "autoDraftReplies": true,
                "credentials": { "host": "127.0.0.1", "port": 143, "password": "pw", "tls": false }
            })),
        ))
        .await
        .unwrap();
    assert_eq!(acct_resp.status(), StatusCode::CREATED);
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

    // Add filter rules: has_header -> add_label, sender_contains spammer -> skip
    let r1 = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/rules",
            &token,
            Some(json!({
                "priorityOrder": 1,
                "conditionType": "has_header",
                "conditionValue": "X-Urgent-Vendor: true",
                "actionType": "add_label",
                "actionValue": "UrgentVendor"
            })),
        ))
        .await
        .unwrap();
    assert_eq!(r1.status(), StatusCode::CREATED);

    let r2 = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/rules",
            &token,
            Some(json!({
                "priorityOrder": 2,
                "conditionType": "sender_contains",
                "conditionValue": "spammer@",
                "actionType": "skip"
            })),
        ))
        .await
        .unwrap();
    assert_eq!(r2.status(), StatusCode::CREATED);

    // Ingest 1: Skipped email
    let mut skip_headers = BTreeMap::new();
    skip_headers.insert("From".to_string(), "spammer@bad.com".to_string());
    let skip_res = state
        .pipeline
        .ingest_raw_email(
            &acct_row,
            RawEmail {
                provider_message_id: "INBOX:1".to_string(),
                provider_thread_id: None,
                internet_message_id: Some("<skip1@bad.com>".to_string()),
                in_reply_to: None,
                references: Vec::new(),
                folder_name: "INBOX".to_string(),
                from_address: "spammer@bad.com".to_string(),
                from_name: "Spammer".to_string(),
                to: vec![EmailAddress { name: None, address: "me@company.com".to_string() }],
                cc: Vec::new(),
                bcc: Vec::new(),
                reply_to: None,
                list_unsubscribe: None,
                list_unsubscribe_post: None,
                subject: "Buy now".to_string(),
                body_plain: "Spam".to_string(),
                body_html: None,
                received_at: "2026-12-01T08:00:00Z".to_string(),
                is_read: false,
                is_starred: false,
                is_sent_by_me: false,
                headers: skip_headers,
                attachments: Vec::new(),
            },
        )
        .await
        .unwrap();
    assert!(matches!(skip_res, IngestOutcome::Skipped));

    // Ingest 2: VIP-eligible vendor email with X-Urgent-Vendor header, remote image, and attachment
    let mut v_headers = BTreeMap::new();
    v_headers.insert("X-Urgent-Vendor".to_string(), "true".to_string());
    let out1 = state
        .pipeline
        .ingest_raw_email(
            &acct_row,
            RawEmail {
                provider_message_id: "INBOX:2".to_string(),
                provider_thread_id: None,
                internet_message_id: Some("<v1@vendor.com>".to_string()),
                in_reply_to: None,
                references: Vec::new(),
                folder_name: "INBOX".to_string(),
                from_address: "vip@vendor.com".to_string(),
                from_name: "VIP Vendor".to_string(),
                to: vec![EmailAddress { name: None, address: "me@company.com".to_string() }],
                cc: Vec::new(),
                bcc: Vec::new(),
                reply_to: None,
                list_unsubscribe: Some("https://vendor.com/unsub".to_string()),
                list_unsubscribe_post: None,
                subject: "Q4 Invoice".to_string(),
                body_plain: "Please approve invoice #42.".to_string(),
                body_html: Some("<div style=\"background:#ffffff\"><img src=\"https://cdn.vendor.com/logo.png\" />Invoice #42</div>".to_string()),
                received_at: "2026-12-01T09:00:00Z".to_string(),
                is_read: false,
                is_starred: false,
                is_sent_by_me: false,
                headers: v_headers,
                attachments: vec![RawEmailAttachment {
                    provider_attachment_id: Some("att-1".to_string()),
                    filename: "notes.txt".to_string(),
                    mime_type: "text/plain".to_string(),
                    content_id: None,
                    is_inline: false,
                    bytes: b"Attachment invoice amount: $4200".to_vec(),
                }],
            },
        )
        .await
        .unwrap();
    let eid_vip = match out1 {
        IngestOutcome::Queued(id) => id,
        _ => panic!("Expected Queued"),
    };

    // Set contact policy to VIP before analysis
    let contacts_resp = app
        .clone()
        .oneshot(auth_req("GET", "/api/contacts?search=vip", &token, None))
        .await
        .unwrap();
    let contacts_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(contacts_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let vip_cid = contacts_val["contacts"][0]["id"].as_str().unwrap().to_string();
    let _ = app
        .clone()
        .oneshot(auth_req(
            "PATCH",
            &format!("/api/contacts/{vip_cid}"),
            &token,
            Some(json!({ "policy": "vip" })),
        ))
        .await
        .unwrap();

    // Run analysis -> VIP elevates low -> high, label UrgentVendor preserved, auto-draft created, SLA reminder linked
    state.pipeline.analyze_email(&eid_vip).await.unwrap();

    // Check email detail before allowing remote images
    let d1_resp = app
        .clone()
        .oneshot(auth_req("GET", &format!("/api/emails/{eid_vip}"), &token, None))
        .await
        .unwrap();
    let d1: Value = serde_json::from_slice(
        &axum::body::to_bytes(d1_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(d1["priority"], "high");
    assert_eq!(d1["analysisStatus"], "completed");
    assert_eq!(d1["hasRemoteImages"], true);
    assert_eq!(d1["allowRemoteImagesForSender"], false);
    assert!(d1["bodyHtmlSanitized"]
        .as_str()
        .unwrap()
        .contains("data-blocked-src=\"https://cdn.vendor.com/logo.png\""));
    assert!(d1["labels"]
        .as_array()
        .unwrap()
        .iter()
        .any(|l| l == "UrgentVendor"));
    assert!(d1["draftReply"].as_str().is_some());

    // Toggle allowRemoteImages on contact -> GET /api/emails/{id} dynamically unblocks src=
    let _ = app
        .clone()
        .oneshot(auth_req(
            "PATCH",
            &format!("/api/contacts/{vip_cid}"),
            &token,
            Some(json!({ "allowRemoteImages": true })),
        ))
        .await
        .unwrap();
    let d2_resp = app
        .clone()
        .oneshot(auth_req("GET", &format!("/api/emails/{eid_vip}"), &token, None))
        .await
        .unwrap();
    let d2: Value = serde_json::from_slice(
        &axum::body::to_bytes(d2_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(d2["allowRemoteImagesForSender"], true);
    assert!(d2["bodyHtmlSanitized"]
        .as_str()
        .unwrap()
        .contains("src=\"https://cdn.vendor.com/logo.png\""));

    // Verify SLA reminder has BOTH action_item_id AND email_id
    let sla_count: i64 = state
        .db
        .call(move |conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM sla_reminders WHERE email_id = ?1 AND action_item_id IS NOT NULL",
                params![eid_vip],
                |r| r.get(0),
            )
            .map_err(Into::into)
        })
        .await
        .unwrap();
    assert_eq!(sla_count, 1);

    // Ingest 3: Thread reply grouped by In-Reply-To / Subject normalization
    let out_reply = state
        .pipeline
        .ingest_raw_email(
            &acct_row,
            RawEmail {
                provider_message_id: "INBOX:3".to_string(),
                provider_thread_id: None,
                internet_message_id: Some("<v2@vendor.com>".to_string()),
                in_reply_to: Some("<v1@vendor.com>".to_string()),
                references: vec!["<v1@vendor.com>".to_string()],
                folder_name: "INBOX".to_string(),
                from_address: "vip@vendor.com".to_string(),
                from_name: "VIP Vendor".to_string(),
                to: vec![EmailAddress { name: None, address: "me@company.com".to_string() }],
                cc: Vec::new(),
                bcc: Vec::new(),
                reply_to: None,
                list_unsubscribe: None,
                list_unsubscribe_post: None,
                subject: "Re: Ynt: Q4 Invoice".to_string(),
                body_plain: "Following up on invoice.".to_string(),
                body_html: None,
                received_at: "2026-12-01T10:00:00Z".to_string(),
                is_read: false,
                is_starred: false,
                is_sent_by_me: false,
                headers: BTreeMap::new(),
                attachments: Vec::new(),
            },
        )
        .await
        .unwrap();
    let eid_reply = match out_reply {
        IngestOutcome::Queued(id) => id,
        _ => panic!("Expected Queued"),
    };

    let threads_resp = app
        .clone()
        .oneshot(auth_req("GET", "/api/threads", &token, None))
        .await
        .unwrap();
    let threads_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(threads_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let vip_thread = threads_val["threads"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["subject"] == "Q4 Invoice")
        .unwrap();
    assert_eq!(vip_thread["messageCount"], 2);

    // Malformed LLM output marks analysisStatus = failed
    return_bad_json.store(true, Ordering::SeqCst);
    assert!(state.pipeline.analyze_email(&eid_reply).await.is_err());
    let d_fail_resp = app
        .clone()
        .oneshot(auth_req("GET", &format!("/api/emails/{eid_reply}"), &token, None))
        .await
        .unwrap();
    let d_fail: Value = serde_json::from_slice(
        &axum::body::to_bytes(d_fail_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(d_fail["analysisStatus"], "failed");
    assert!(d_fail["analysisError"].as_str().is_some());

    // Sent email analysis creates commitment + follow_up
    return_bad_json.store(false, Ordering::SeqCst);
    let out_sent = state
        .pipeline
        .ingest_raw_email(
            &acct_row,
            RawEmail {
                provider_message_id: "Sent:1".to_string(),
                provider_thread_id: None,
                internet_message_id: Some("<s1@company.com>".to_string()),
                in_reply_to: None,
                references: Vec::new(),
                folder_name: "Sent".to_string(),
                from_address: "me@company.com".to_string(),
                from_name: "Me".to_string(),
                to: vec![EmailAddress { name: None, address: "client@example.com".to_string() }],
                cc: Vec::new(),
                bcc: Vec::new(),
                reply_to: None,
                list_unsubscribe: None,
                list_unsubscribe_post: None,
                subject: "Proposal".to_string(),
                body_plain: "I will send signed contract by Dec 20.".to_string(),
                body_html: None,
                received_at: "2026-12-01T11:00:00Z".to_string(),
                is_read: true,
                is_starred: false,
                is_sent_by_me: true,
                headers: BTreeMap::new(),
                attachments: Vec::new(),
            },
        )
        .await
        .unwrap();
    let eid_sent = match out_sent {
        IngestOutcome::Queued(id) => id,
        _ => panic!("Expected Queued"),
    };
    state.pipeline.analyze_email(&eid_sent).await.unwrap();

    let sent_actions: Vec<String> = state
        .db
        .call(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT kind FROM action_items WHERE source_id = ?1 ORDER BY kind ASC",
            )?;
            let rows = stmt.query_map(params![eid_sent], |r| r.get(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
        })
        .await
        .unwrap();
    assert_eq!(sent_actions, vec!["commitment".to_string(), "follow_up".to_string()]);

    // Requeue pending & Admin Reindex
    let req_resp = app
        .clone()
        .oneshot(auth_req("POST", "/api/emails/requeue-pending", &token, Some(json!({}))))
        .await
        .unwrap();
    assert_eq!(req_resp.status(), StatusCode::OK);

    let reindex_resp = app
        .clone()
        .oneshot(auth_req("POST", "/api/emails/reindex", &token, Some(json!({}))))
        .await
        .unwrap();
    assert_eq!(reindex_resp.status(), StatusCode::OK);
    let r_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(reindex_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(r_val["deletedEmails"].as_u64().unwrap() >= 4);

    // Filter rules preserved across reindex
    let rules_after = app
        .clone()
        .oneshot(auth_req("GET", "/api/rules", &token, None))
        .await
        .unwrap();
    let rules_arr: Vec<Value> = serde_json::from_slice(
        &axum::body::to_bytes(rules_after.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(rules_arr.len(), 2);
}

#[tokio::test]
async fn t5_srv_13_requeue_pending_ignores_trashed_tombstone_emails() {
    let mock_ai = Router::new()
        .route(
            "/v1/chat/completions",
            post(|| async {
                Json(json!({
                    "choices": [{
                        "message": {
                            "role": "assistant",
                            "content": json!({
                                "classification": "actionable",
                                "priority": "high",
                                "sentiment": "neutral",
                                "summary": "Should never be generated for trashed email",
                                "actionItems": [{ "task": "Zombie task from trashed email", "priority": "high" }],
                                "topics": ["zombie"],
                                "requiresReply": false
                            }).to_string()
                        }
                    }]
                }))
            }),
        )
        .route(
            "/v1/embeddings",
            post(|Json(body): Json<Value>| async move {
                let inputs = body["input"].as_array().cloned().unwrap_or_default();
                let data: Vec<Value> = inputs
                    .iter()
                    .enumerate()
                    .map(|(i, _)| json!({ "index": i, "embedding": [1.0, 0.0, 0.0, 0.0] }))
                    .collect();
                Json(json!({ "data": data, "model": "mock-emb" }))
            }),
        );
    let ai_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ai_port = ai_listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(ai_listener, mock_ai).await;
    });

    let data_dir = tempfile::tempdir().unwrap();
    let state = AppState::initialize(data_dir.path(), None).unwrap();
    let app = build_app_router(state.clone());
    let (token, user_id) = setup_admin_and_token(&app).await;

    let prov_resp = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/providers",
            &token,
            Some(json!({
                "name": "Mock OpenAI",
                "providerKind": "openai",
                "baseUrl": format!("http://127.0.0.1:{ai_port}/v1"),
                "chatModel": "gpt-test",
                "embeddingModel": "mock-emb",
                "isDefault": true
            })),
        ))
        .await
        .unwrap();
    assert_eq!(prov_resp.status(), StatusCode::CREATED);

    let acct_resp = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/accounts",
            &token,
            Some(json!({
                "providerType": "imap",
                "emailAddress": "u@example.com",
                "displayName": "Work",
                "credentials": { "host": "127.0.0.1", "port": 143, "password": "pw", "tls": false }
            })),
        ))
        .await
        .unwrap();
    assert_eq!(acct_resp.status(), StatusCode::CREATED);
    let acct_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(acct_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let acct_id = acct_val["id"].as_str().unwrap().to_string();

    // Seed a surviving thread containing one live completed email and one @removed trashed pending email
    state
        .db
        .call({
            let uid_c = user_id.clone();
            let aid_c = acct_id.clone();
            move |conn| {
                let ts = "2026-12-01T10:00:00Z";
                conn.execute(
                    "INSERT INTO email_threads (id, user_id, account_id, subject, latest_received_at, message_count, unread_count, updated_at)
                     VALUES ('th_surv', ?1, ?2, 'Surviving Thread', ?3, 1, 0, ?3)",
                    params![uid_c, aid_c, ts],
                )?;
                conn.execute(
                    "INSERT INTO emails (id, user_id, account_id, thread_id, provider_message_id, from_address, subject, body_plain, analysis_status, is_read, is_trashed, received_at, created_at)
                     VALUES ('em_live', ?1, ?2, 'th_surv', 'pm_live', 'live@example.com', 'Surviving Thread', 'Live body', 'completed', 1, 0, ?3, ?3)",
                    params![uid_c, aid_c, ts],
                )?;
                conn.execute(
                    "INSERT INTO emails (id, user_id, account_id, thread_id, provider_message_id, from_address, subject, body_plain, analysis_status, is_read, is_trashed, received_at, created_at)
                     VALUES ('em_trashed', ?1, ?2, 'th_surv', 'pm_trashed', 'dead@example.com', 'Surviving Thread', 'ZombieTrashedUniqueBodyToken', 'pending', 1, 1, ?3, ?3)",
                    params![uid_c, aid_c, ts],
                )?;
                Ok(())
            }
        })
        .await
        .unwrap();

    // Seed RAG chunk for em_live so Pass #2 doesn't queue em_live either
    state
        .rag
        .store_precomputed_chunks(
            axiom_server::services::embeddings::IndexChunkInput {
                user_id: user_id.clone(),
                account_id: acct_id,
                source_type: "email".to_string(),
                source_id: "em_live".to_string(),
                email_id: Some("em_live".to_string()),
                title: "Surviving Thread".to_string(),
                sender: "live@example.com".to_string(),
                received_at: "2026-12-01T10:00:00Z".to_string(),
                content_text: "Live body".to_string(),
            },
            "mock-emb",
            &[axiom_server::services::embeddings::TextChunk {
                chunk_index: 0,
                text: "Live body".to_string(),
            }],
            &[vec![1.0, 0.0, 0.0, 0.0]],
        )
        .await
        .unwrap();

    let req_resp = app
        .clone()
        .oneshot(auth_req("POST", "/api/emails/requeue-pending", &token, Some(json!({}))))
        .await
        .unwrap();
    assert_eq!(req_resp.status(), StatusCode::OK);
    let res: Value = serde_json::from_slice(
        &axum::body::to_bytes(req_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(res["queued"].as_u64(), Some(0), "trashed email must not be requeued");
    assert_eq!(res["embeddingQueued"].as_u64(), Some(0));

    // Also verify direct analyze_email("em_trashed") is a no-op
    state.pipeline.analyze_email("em_trashed").await.unwrap();

    let (rag_cnt, act_cnt, status): (i64, i64, String) = state
        .db
        .call(|conn| {
            let r: i64 = conn.query_row(
                "SELECT COUNT(*) FROM rag_chunks WHERE email_id = 'em_trashed'",
                [],
                |r| r.get(0),
            )?;
            let a: i64 = conn.query_row(
                "SELECT COUNT(*) FROM action_items WHERE source_id = 'em_trashed'",
                [],
                |r| r.get(0),
            )?;
            let s: String = conn.query_row(
                "SELECT analysis_status FROM emails WHERE id = 'em_trashed'",
                [],
                |r| r.get(0),
            )?;
            Ok((r, a, s))
        })
        .await
        .unwrap();
    assert_eq!(rag_cnt, 0);
    assert_eq!(act_cnt, 0);
    assert_eq!(status, "pending");
}

#[tokio::test]
async fn ics_invite_ingestion_populates_my_day_meetings_and_hides_cancelled_or_trashed() {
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

    // Discover the server's current localDate for this user so our .ics falls cleanly on today
    let init_my_day = app
        .clone()
        .oneshot(auth_req("GET", "/api/my-day", &token, None))
        .await
        .unwrap();
    assert_eq!(init_my_day.status(), StatusCode::OK);
    let init_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(init_my_day.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let local_date = init_val["localDate"].as_str().unwrap().to_string();
    let yyyymmdd = local_date.replace('-', "");

    // 1. Ingest active meeting invite for today
    let invite_1 = format!(
        "BEGIN:VCALENDAR\r\n\
         VERSION:2.0\r\n\
         METHOD:REQUEST\r\n\
         BEGIN:VEVENT\r\n\
         UID:uid-q4-1@axiom.local\r\n\
         SUMMARY:Q4 Strateji Toplantısı\r\n\
         DTSTART;TZID=Europe/Istanbul:{yyyymmdd}T140000\r\n\
         DTEND;TZID=Europe/Istanbul:{yyyymmdd}T150000\r\n\
         LOCATION:Zoom\r\n\
         ORGANIZER;CN=Ayşe Yılmaz:mailto:ayse@example.com\r\n\
         STATUS:CONFIRMED\r\n\
         END:VEVENT\r\n\
         END:VCALENDAR\r\n"
    );
    let out1 = state
        .pipeline
        .ingest_raw_email(
            &acct_row,
            RawEmail {
                provider_message_id: "INBOX:ics-1".to_string(),
                provider_thread_id: None,
                internet_message_id: Some("<ics-1@example.com>".to_string()),
                in_reply_to: None,
                references: Vec::new(),
                folder_name: "INBOX".to_string(),
                from_address: "ayse@example.com".to_string(),
                from_name: "Ayşe Yılmaz".to_string(),
                to: vec![EmailAddress {
                    name: None,
                    address: "me@example.com".to_string(),
                }],
                cc: Vec::new(),
                bcc: Vec::new(),
                reply_to: None,
                list_unsubscribe: None,
                list_unsubscribe_post: None,
                subject: "Invite: Q4 Strateji Toplantısı".to_string(),
                body_plain: "Please join our strategy sync.".to_string(),
                body_html: None,
                received_at: format!("{local_date}T07:00:00Z"),
                is_read: false,
                is_starred: false,
                is_sent_by_me: false,
                headers: BTreeMap::new(),
                attachments: vec![RawEmailAttachment {
                    provider_attachment_id: Some("att-ics-1".to_string()),
                    filename: "invite.ics".to_string(),
                    mime_type: "text/calendar; method=REQUEST".to_string(),
                    content_id: None,
                    is_inline: false,
                    bytes: invite_1.into_bytes(),
                }],
            },
        )
        .await
        .unwrap();
    let eid1 = match out1 {
        IngestOutcome::Queued(id) => id,
        _ => panic!("Expected Queued"),
    };

    let md1 = app
        .clone()
        .oneshot(auth_req("GET", "/api/my-day", &token, None))
        .await
        .unwrap();
    let md1_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(md1.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let meetings1 = md1_val["todayMeetings"].as_array().unwrap();
    assert_eq!(meetings1.len(), 1);
    assert_eq!(meetings1[0]["title"], "Q4 Strateji Toplantısı");
    assert_eq!(meetings1[0]["location"], "Zoom");
    assert_eq!(meetings1[0]["emailId"], eid1);

    // 2. Ingest METHOD:CANCEL for same UID -> hidden from todayMeetings
    let cancel_1 = format!(
        "BEGIN:VCALENDAR\r\n\
         VERSION:2.0\r\n\
         METHOD:CANCEL\r\n\
         BEGIN:VEVENT\r\n\
         UID:uid-q4-1@axiom.local\r\n\
         SUMMARY:Canceled: Q4 Strateji Toplantısı\r\n\
         DTSTART;TZID=Europe/Istanbul:{yyyymmdd}T140000\r\n\
         STATUS:CANCELLED\r\n\
         END:VEVENT\r\n\
         END:VCALENDAR\r\n"
    );
    state
        .pipeline
        .ingest_raw_email(
            &acct_row,
            RawEmail {
                provider_message_id: "INBOX:ics-2".to_string(),
                provider_thread_id: None,
                internet_message_id: Some("<ics-2@example.com>".to_string()),
                in_reply_to: None,
                references: Vec::new(),
                folder_name: "INBOX".to_string(),
                from_address: "ayse@example.com".to_string(),
                from_name: "Ayşe Yılmaz".to_string(),
                to: vec![EmailAddress {
                    name: None,
                    address: "me@example.com".to_string(),
                }],
                cc: Vec::new(),
                bcc: Vec::new(),
                reply_to: None,
                list_unsubscribe: None,
                list_unsubscribe_post: None,
                subject: "Canceled: Q4 Strateji Toplantısı".to_string(),
                body_plain: "Meeting cancelled.".to_string(),
                body_html: None,
                received_at: format!("{local_date}T08:00:00Z"),
                is_read: false,
                is_starred: false,
                is_sent_by_me: false,
                headers: BTreeMap::new(),
                attachments: vec![RawEmailAttachment {
                    provider_attachment_id: Some("att-ics-2".to_string()),
                    filename: "cancel.ics".to_string(),
                    mime_type: "text/calendar; method=CANCEL".to_string(),
                    content_id: None,
                    is_inline: false,
                    bytes: cancel_1.into_bytes(),
                }],
            },
        )
        .await
        .unwrap();

    let md2 = app
        .clone()
        .oneshot(auth_req("GET", "/api/my-day", &token, None))
        .await
        .unwrap();
    let md2_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(md2.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(md2_val["todayMeetings"].as_array().unwrap().len(), 0);

    // 3. Ingest a second active invite, then soft-trash its source email via DELETE /api/emails/{id}
    let invite_2 = format!(
        "BEGIN:VCALENDAR\r\n\
         VERSION:2.0\r\n\
         BEGIN:VEVENT\r\n\
         UID:uid-q4-2@axiom.local\r\n\
         SUMMARY:1:1 Design Review\r\n\
         DTSTART;TZID=Europe/Istanbul:{yyyymmdd}T163000\r\n\
         DTEND;TZID=Europe/Istanbul:{yyyymmdd}T170000\r\n\
         END:VEVENT\r\n\
         END:VCALENDAR\r\n"
    );
    let out3 = state
        .pipeline
        .ingest_raw_email(
            &acct_row,
            RawEmail {
                provider_message_id: "INBOX:ics-3".to_string(),
                provider_thread_id: None,
                internet_message_id: Some("<ics-3@example.com>".to_string()),
                in_reply_to: None,
                references: Vec::new(),
                folder_name: "INBOX".to_string(),
                from_address: "design@example.com".to_string(),
                from_name: "Design Lead".to_string(),
                to: vec![EmailAddress {
                    name: None,
                    address: "me@example.com".to_string(),
                }],
                cc: Vec::new(),
                bcc: Vec::new(),
                reply_to: None,
                list_unsubscribe: None,
                list_unsubscribe_post: None,
                subject: "Invite: 1:1 Design Review".to_string(),
                body_plain: "Quick design sync".to_string(),
                body_html: None,
                received_at: format!("{local_date}T08:30:00Z"),
                is_read: false,
                is_starred: false,
                is_sent_by_me: false,
                headers: BTreeMap::new(),
                attachments: vec![RawEmailAttachment {
                    provider_attachment_id: Some("att-ics-3".to_string()),
                    filename: "meeting.ICS".to_string(),
                    mime_type: "application/ics".to_string(),
                    content_id: None,
                    is_inline: false,
                    bytes: invite_2.into_bytes(),
                }],
            },
        )
        .await
        .unwrap();
    let eid3 = match out3 {
        IngestOutcome::Queued(id) => id,
        _ => panic!("Expected Queued"),
    };

    let md3 = app
        .clone()
        .oneshot(auth_req("GET", "/api/my-day", &token, None))
        .await
        .unwrap();
    let md3_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(md3.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(md3_val["todayMeetings"].as_array().unwrap().len(), 1);

    // Soft-trash source email
    let trash_resp = app
        .clone()
        .oneshot(auth_req("DELETE", &format!("/api/emails/{eid3}"), &token, None))
        .await
        .unwrap();
    assert_eq!(trash_resp.status(), StatusCode::OK);

    let md4 = app
        .clone()
        .oneshot(auth_req("GET", "/api/my-day", &token, None))
        .await
        .unwrap();
    let md4_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(md4.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(md4_val["todayMeetings"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn review_fixes_rfc6047_inline_ics_reverse_cancel_thread_actions_and_exclude_sent() {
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

    let init_md = app
        .clone()
        .oneshot(auth_req("GET", "/api/my-day", &token, None))
        .await
        .unwrap();
    let init_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(init_md.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let local_date = init_val["localDate"].as_str().unwrap().to_string();
    let yyyymmdd = local_date.replace('-', "");

    // 1. RFC 6047 multipart/alternative inline text/calendar WITHOUT Content-Disposition or filename
    let raw_mime = format!(
        "From: Organizer <org@example.com>\r\n\
         To: me@example.com\r\n\
         Subject: Board Sync\r\n\
         Message-ID: <imip-1@example.com>\r\n\
         MIME-Version: 1.0\r\n\
         Content-Type: multipart/alternative; boundary=\"b1\"\r\n\
         \r\n\
         --b1\r\n\
         Content-Type: text/plain; charset=\"UTF-8\"\r\n\
         \r\n\
         Board sync invite.\r\n\
         --b1\r\n\
         Content-Type: text/calendar; method=REQUEST; charset=\"UTF-8\"\r\n\
         \r\n\
         BEGIN:VCALENDAR\r\n\
         VERSION:2.0\r\n\
         METHOD:REQUEST\r\n\
         BEGIN:VEVENT\r\n\
         UID:imip-inline-1@axiom.local\r\n\
         SUMMARY:Inline iMIP Board Sync\r\n\
         DTSTART;TZID=Europe/Istanbul:{yyyymmdd}T100000\r\n\
         DTEND;TZID=Europe/Istanbul:{yyyymmdd}T103000\r\n\
         END:VEVENT\r\n\
         END:VCALENDAR\r\n\
         --b1--\r\n"
    );
    let parsed_raw = axiom_server::services::email::parse_rfc5322_email(
        raw_mime.as_bytes(),
        "INBOX:imip-1".to_string(),
        "INBOX",
        "me@example.com",
        false,
        false,
    )
    .expect("parse RFC 6047 email");
    assert_eq!(
        parsed_raw.attachments.len(),
        1,
        "RFC 6047 inline text/calendar without filename must be retained as attachment"
    );
    state
        .pipeline
        .ingest_raw_email(&acct_row, parsed_raw)
        .await
        .unwrap();

    // 2. Newest-first reverse sync: METHOD:CANCEL (10:00Z) ingested BEFORE older METHOD:REQUEST (09:00Z)
    let cancel_first = format!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nMETHOD:CANCEL\r\nBEGIN:VEVENT\r\n\
         UID:rev-sync-1@axiom.local\r\nSUMMARY:Cancelled Sync\r\n\
         DTSTART;TZID=Europe/Istanbul:{yyyymmdd}T130000\r\nSTATUS:CANCELLED\r\n\
         END:VEVENT\r\nEND:VCALENDAR\r\n"
    );
    state
        .pipeline
        .ingest_raw_email(
            &acct_row,
            RawEmail {
                provider_message_id: "INBOX:rev-cancel".to_string(),
                provider_thread_id: None,
                internet_message_id: Some("<rev-cancel@example.com>".to_string()),
                in_reply_to: None,
                references: Vec::new(),
                folder_name: "INBOX".to_string(),
                from_address: "org@example.com".to_string(),
                from_name: "Organizer".to_string(),
                to: vec![EmailAddress {
                    name: None,
                    address: "me@example.com".to_string(),
                }],
                cc: Vec::new(),
                bcc: Vec::new(),
                reply_to: None,
                list_unsubscribe: None,
                list_unsubscribe_post: None,
                subject: "Canceled: Sync".to_string(),
                body_plain: "Cancelled".to_string(),
                body_html: None,
                received_at: format!("{local_date}T10:00:00Z"),
                is_read: false,
                is_starred: false,
                is_sent_by_me: false,
                headers: BTreeMap::new(),
                attachments: vec![RawEmailAttachment {
                    provider_attachment_id: None,
                    filename: "cancel.ics".to_string(),
                    mime_type: "text/calendar".to_string(),
                    content_id: None,
                    is_inline: false,
                    bytes: cancel_first.into_bytes(),
                }],
            },
        )
        .await
        .unwrap();

    let older_request = format!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nMETHOD:REQUEST\r\nBEGIN:VEVENT\r\n\
         UID:rev-sync-1@axiom.local\r\nSUMMARY:Cancelled Sync\r\n\
         DTSTART;TZID=Europe/Istanbul:{yyyymmdd}T130000\r\nSTATUS:CONFIRMED\r\n\
         END:VEVENT\r\nEND:VCALENDAR\r\n"
    );
    state
        .pipeline
        .ingest_raw_email(
            &acct_row,
            RawEmail {
                provider_message_id: "INBOX:rev-req".to_string(),
                provider_thread_id: None,
                internet_message_id: Some("<rev-req@example.com>".to_string()),
                in_reply_to: None,
                references: Vec::new(),
                folder_name: "INBOX".to_string(),
                from_address: "org@example.com".to_string(),
                from_name: "Organizer".to_string(),
                to: vec![EmailAddress {
                    name: None,
                    address: "me@example.com".to_string(),
                }],
                cc: Vec::new(),
                bcc: Vec::new(),
                reply_to: None,
                list_unsubscribe: None,
                list_unsubscribe_post: None,
                subject: "Invite: Sync".to_string(),
                body_plain: "Original invite".to_string(),
                body_html: None,
                received_at: format!("{local_date}T09:00:00Z"),
                is_read: false,
                is_starred: false,
                is_sent_by_me: false,
                headers: BTreeMap::new(),
                attachments: vec![RawEmailAttachment {
                    provider_attachment_id: None,
                    filename: "invite.ics".to_string(),
                    mime_type: "text/calendar".to_string(),
                    content_id: None,
                    is_inline: false,
                    bytes: older_request.into_bytes(),
                }],
            },
        )
        .await
        .unwrap();

    let md_after = app
        .clone()
        .oneshot(auth_req("GET", "/api/my-day", &token, None))
        .await
        .unwrap();
    let md_after_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(md_after.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let mtgs = md_after_val["todayMeetings"].as_array().unwrap();
    assert_eq!(
        mtgs.len(),
        1,
        "Only Inline iMIP Board Sync must appear; older REQUEST must not resurrect newer CANCEL"
    );
    assert_eq!(mtgs[0]["title"], "Inline iMIP Board Sync");

    // 3. Multi-message thread (2 unread inbound + 1 sent reply) + standalone sent email:
    //    excludeSent, external latestFromAddress, thread mark-read, and thread archive
    for idx in 1..=2 {
        state
            .pipeline
            .ingest_raw_email(
                &acct_row,
                RawEmail {
                    provider_message_id: format!("INBOX:th-{idx}"),
                    provider_thread_id: Some("prov-th-1".to_string()),
                    internet_message_id: Some(format!("<th-{idx}@partner.example>")),
                    in_reply_to: if idx == 2 {
                        Some("<th-1@partner.example>".to_string())
                    } else {
                        None
                    },
                    references: Vec::new(),
                    folder_name: "INBOX".to_string(),
                    from_address: "alice@partner.example".to_string(),
                    from_name: "Alice Partner".to_string(),
                    to: vec![EmailAddress {
                        name: None,
                        address: "me@example.com".to_string(),
                    }],
                    cc: Vec::new(),
                    bcc: Vec::new(),
                    reply_to: None,
                    list_unsubscribe: None,
                    list_unsubscribe_post: None,
                    subject: "Multi-message Deal".to_string(),
                    body_plain: format!("Inbound message #{idx}"),
                    body_html: None,
                    received_at: format!("{local_date}T11:0{idx}:00Z"),
                    is_read: false,
                    is_starred: false,
                    is_sent_by_me: false,
                    headers: BTreeMap::new(),
                    attachments: Vec::new(),
                },
            )
            .await
            .unwrap();
    }
    // User replied last in that thread
    state
        .pipeline
        .ingest_raw_email(
            &acct_row,
            RawEmail {
                provider_message_id: "Sent:th-3".to_string(),
                provider_thread_id: Some("prov-th-1".to_string()),
                internet_message_id: Some("<th-3@me.example>".to_string()),
                in_reply_to: Some("<th-2@partner.example>".to_string()),
                references: Vec::new(),
                folder_name: "Sent".to_string(),
                from_address: "me@example.com".to_string(),
                from_name: "Me".to_string(),
                to: vec![EmailAddress {
                    name: None,
                    address: "alice@partner.example".to_string(),
                }],
                cc: Vec::new(),
                bcc: Vec::new(),
                reply_to: None,
                list_unsubscribe: None,
                list_unsubscribe_post: None,
                subject: "Re: Multi-message Deal".to_string(),
                body_plain: "Looks great!".to_string(),
                body_html: None,
                received_at: format!("{local_date}T11:05:00Z"),
                is_read: true,
                is_starred: false,
                is_sent_by_me: true,
                headers: BTreeMap::new(),
                attachments: Vec::new(),
            },
        )
        .await
        .unwrap();
    // Standalone outbound email
    state
        .pipeline
        .ingest_raw_email(
            &acct_row,
            RawEmail {
                provider_message_id: "Sent:solo-1".to_string(),
                provider_thread_id: Some("prov-th-solo".to_string()),
                internet_message_id: Some("<solo-1@me.example>".to_string()),
                in_reply_to: None,
                references: Vec::new(),
                folder_name: "Sent".to_string(),
                from_address: "me@example.com".to_string(),
                from_name: "Me".to_string(),
                to: vec![EmailAddress {
                    name: None,
                    address: "bob@example.com".to_string(),
                }],
                cc: Vec::new(),
                bcc: Vec::new(),
                reply_to: None,
                list_unsubscribe: None,
                list_unsubscribe_post: None,
                subject: "Solo Outbound".to_string(),
                body_plain: "FYI".to_string(),
                body_html: None,
                received_at: format!("{local_date}T11:10:00Z"),
                is_read: true,
                is_starred: false,
                is_sent_by_me: true,
                headers: BTreeMap::new(),
                attachments: Vec::new(),
            },
        )
        .await
        .unwrap();

    // Flat Priority query with excludeSent=true excludes outbound emails
    let flat_prio = app
        .clone()
        .oneshot(auth_req(
            "GET",
            "/api/emails?isArchived=false&excludeSent=true",
            &token,
            None,
        ))
        .await
        .unwrap();
    let flat_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(flat_prio.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(
        flat_val["emails"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["isSentByMe"] == false),
        "excludeSent=true must exclude sent emails from flat Priority/Unread"
    );

    // Threaded Priority query with excludeSent=true excludes solo outbound thread and exposes external latestFromAddress
    let th_prio = app
        .clone()
        .oneshot(auth_req(
            "GET",
            "/api/threads?isArchived=false&excludeSent=true",
            &token,
            None,
        ))
        .await
        .unwrap();
    let th_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(th_prio.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let th_arr = th_val["threads"].as_array().unwrap();
    assert!(
        !th_arr.iter().any(|t| t["subject"] == "Solo Outbound"),
        "Outbound-only thread must be excluded when excludeSent=true"
    );
    let deal_th = th_arr
        .iter()
        .find(|t| t["subject"].as_str().unwrap_or("").contains("Multi-message Deal"))
        .expect("Multi-message Deal thread");
    assert_eq!(
        deal_th["latestFromAddress"], "alice@partner.example",
        "VIP sender on thread must be latest inbound sender, never user's own sent address"
    );
    let deal_tid = deal_th["threadId"].as_str().unwrap().to_string();

    // Thread-wide Mark Read marks ALL messages in the multi-message thread read
    let th_read_resp = app
        .clone()
        .oneshot(auth_req(
            "PATCH",
            &format!("/api/threads/{deal_tid}/read"),
            &token,
            Some(json!({ "isRead": true })),
        ))
        .await
        .unwrap();
    assert_eq!(th_read_resp.status(), StatusCode::OK);

    let th_after_read = app
        .clone()
        .oneshot(auth_req(
            "GET",
            "/api/threads?isArchived=false&excludeSent=true",
            &token,
            None,
        ))
        .await
        .unwrap();
    let th_after_read_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(th_after_read.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let deal_after_read = th_after_read_val["threads"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["threadId"] == deal_tid)
        .unwrap();
    assert_eq!(deal_after_read["hasUnread"], false);

    // Thread-wide Archive archives ALL messages in the multi-message thread so it leaves Priority
    let th_arch_resp = app
        .clone()
        .oneshot(auth_req(
            "POST",
            &format!("/api/threads/{deal_tid}/archive"),
            &token,
            Some(json!({ "archived": true })),
        ))
        .await
        .unwrap();
    assert_eq!(th_arch_resp.status(), StatusCode::OK);

    let th_after_arch = app
        .clone()
        .oneshot(auth_req(
            "GET",
            "/api/threads?isArchived=false&excludeSent=true",
            &token,
            None,
        ))
        .await
        .unwrap();
    let th_after_arch_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(th_after_arch.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(
        !th_after_arch_val["threads"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["threadId"] == deal_tid),
        "Archived multi-message thread must leave Priority (isArchived=false)"
    );
}
