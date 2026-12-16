use std::collections::BTreeSet;
use std::io::{Cursor, Read as _};
use std::time::{Duration, Instant};

use axiom_e2e::fixtures::{
    docx_sample, eml_multipart, odt_sample, pdf_digital, png_text_card, rtf_sample_turkish,
    xlsx_sample, zip_archive, EmlAttachment, TURKISH_SAMPLE_TEXT,
};
use axiom_e2e::harness::{
    json_array, json_bool, json_i64, json_str, json_u64, poll_until, sha256_hex, ApiClient,
    AxiomInstance, SseEvent,
};
use axiom_e2e::mocks::imap_smtp::MockImapSmtpServer;
use axiom_e2e::mocks::llm::MockLlmServer;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine as _;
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

async fn create_provider(
    client: &ApiClient,
    mock_llm: &MockLlmServer,
    name: &str,
    embedding_model: Option<&str>,
    vision_model: Option<&str>,
    is_default: bool,
) -> String {
    let mut payload = json!({
        "name": name,
        "providerKind": "openai",
        "baseUrl": mock_llm.openai_v1_url(),
        "apiKey": "sk-mock-e2e-key",
        "chatModel": "qwen3:8b",
        "embeddingModel": embedding_model.unwrap_or("bge-m3"),
        "isDefault": is_default,
    });
    if let Some(vm) = vision_model {
        payload["visionModel"] = Value::String(vm.to_string());
    }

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
        Duration::from_secs(15),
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

async fn create_chat_session(client: &ApiClient, title: &str) -> String {
    let resp = client
        .post_json("/api/chat", &json!({ "title": title }))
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

fn sse_event_json(ev: &SseEvent) -> Option<Value> {
    if let Some(v) = ev.as_json() {
        return Some(v.clone());
    }
    if let SseEvent::Unknown { data, .. } = ev {
        return serde_json::from_str::<Value>(data).ok();
    }
    None
}

// ════════════════════════════════════════════════════════════════════════════════════════════════
// Feature #8: CAS `BlobStore`, Attachment Download & Streaming ZIP (5 Tests)
// ════════════════════════════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn t1_f08_01_cas_sharded_path_and_deduplication() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    let (instance, client) = boot_admin_env().await;

    let provider_id = create_provider(&client, &mock_llm, "CasLLM", None, None, true).await;
    let account_id =
        create_imap_account(&client, &mock_imap, "cas-user@example.com", Some(&provider_id)).await;

    let payload = b"hello axiom cas deduplication";
    let expected_sha = sha256_hex(payload);

    let eml = eml_multipart(
        "sender@example.com",
        "cas-user@example.com",
        "CAS Deduplication Check",
        "See two identical attachments.",
        None,
        None,
        &[
            EmlAttachment {
                filename: "copy1.txt",
                content_type: "text/plain",
                bytes: payload,
                content_id: None,
            },
            EmlAttachment {
                filename: "copy2.txt",
                content_type: "text/plain",
                bytes: payload,
                content_id: None,
            },
        ],
    );
    mock_imap.add_inbox_email(eml);

    let emails = trigger_sync_and_wait_emails(&client, &account_id, 1).await;
    let email_id = json_str(&emails[0], &["id"]).expect("email id");

    poll_until(Duration::from_secs(10), Duration::from_millis(100), || async {
        let detail = fetch_email_detail(&client, email_id).await;
        let atts = json_array(&detail, &["attachments"]).cloned().unwrap_or_default();
        if atts.len() >= 2 {
            Ok(Some(()))
        } else {
            Ok(None)
        }
    })
    .await
    .expect("attachments did not persist");

    let sharded_path = instance
        .data_dir()
        .join("storage")
        .join(&expected_sha[0..2])
        .join(&expected_sha[2..4])
        .join(format!("{expected_sha}.txt"));
    assert!(
        sharded_path.is_file(),
        "expected sharded CAS blob at {:?}",
        sharded_path
    );
    let disk_bytes = std::fs::read(&sharded_path).expect("read CAS blob");
    assert_eq!(disk_bytes, payload);

    let conn = instance.open_sqlite_readonly().expect("readonly sqlite");
    let cas_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM cas_blobs WHERE sha256 = ?1",
            [&expected_sha],
            |row| row.get(0),
        )
        .expect("count cas_blobs");
    assert_eq!(cas_count, 1, "expected deduplicated single cas_blobs row");

    let att_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM email_attachments WHERE email_id = ?1 AND sha256 = ?2",
            [email_id, expected_sha.as_str()],
            |row| row.get(0),
        )
        .expect("count email_attachments");
    assert_eq!(att_count, 2, "expected 2 email_attachments referencing sha256");

    mock_imap.shutdown().await;
    mock_llm.shutdown().await;
}

#[tokio::test]
async fn t1_f08_02_single_attachment_download_by_id_and_sha256() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    let (_instance, client) = boot_admin_env().await;

    let provider_id = create_provider(&client, &mock_llm, "DlLLM", None, None, true).await;
    let account_id =
        create_imap_account(&client, &mock_imap, "dl-user@example.com", Some(&provider_id)).await;

    let payload = b"exact-attachment-bytes";
    let expected_sha = sha256_hex(payload);
    let eml = eml_multipart(
        "sender@example.com",
        "dl-user@example.com",
        "Single Download Check",
        "Attachment included.",
        None,
        None,
        &[EmlAttachment {
            filename: "report.txt",
            content_type: "text/plain",
            bytes: payload,
            content_id: None,
        }],
    );
    mock_imap.add_inbox_email(eml);

    let emails = trigger_sync_and_wait_emails(&client, &account_id, 1).await;
    let email_id = json_str(&emails[0], &["id"]).expect("email id");
    let detail = fetch_email_detail(&client, email_id).await;
    let atts = json_array(&detail, &["attachments"]).expect("attachments array");
    assert!(!atts.is_empty(), "expected at least 1 attachment");

    let att_id = json_str(&atts[0], &["id"]).expect("attachment id");
    let att_sha = json_str(&atts[0], &["sha256"]).expect("attachment sha256");
    assert_eq!(att_sha, expected_sha);

    for key in [att_id, att_sha] {
        let (status, headers, bytes) = client
            .get_bytes(&format!("/api/emails/{email_id}/attachments/{key}/download"))
            .await
            .expect("download attachment");
        assert_eq!(status, StatusCode::OK, "download failed for key {key}");
        let disp = headers
            .get(reqwest::header::CONTENT_DISPOSITION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(
            disp.to_ascii_lowercase().starts_with("attachment;"),
            "expected Content-Disposition starting with 'attachment;', got: {disp}"
        );
        assert_eq!(bytes, payload, "downloaded bytes mismatch for key {key}");
    }

    mock_imap.shutdown().await;
    mock_llm.shutdown().await;
}

#[tokio::test]
async fn t1_f08_03_streaming_download_all_zip_integrity() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    let (_instance, client) = boot_admin_env().await;

    let provider_id = create_provider(&client, &mock_llm, "ZipLLM", None, None, true).await;
    let account_id =
        create_imap_account(&client, &mock_imap, "zip-user@example.com", Some(&provider_id)).await;

    let alpha_bytes = b"alpha-text-attachment-bytes";
    let beta_pdf_bytes = pdf_digital(&["Axiom Streaming ZIP PDF Page 1"]);
    let eml = eml_multipart(
        "sender@example.com",
        "zip-user@example.com",
        "ZIP Download All Check",
        "Two attachments.",
        None,
        None,
        &[
            EmlAttachment {
                filename: "alpha.txt",
                content_type: "text/plain",
                bytes: alpha_bytes,
                content_id: None,
            },
            EmlAttachment {
                filename: "beta.pdf",
                content_type: "application/pdf",
                bytes: &beta_pdf_bytes,
                content_id: None,
            },
        ],
    );
    mock_imap.add_inbox_email(eml);

    let emails = trigger_sync_and_wait_emails(&client, &account_id, 1).await;
    let email_id = json_str(&emails[0], &["id"]).expect("email id");

    let (status, headers, zip_bytes) = client
        .get_bytes(&format!("/api/emails/{email_id}/attachments/download-all"))
        .await
        .expect("GET download-all");
    assert_eq!(status, StatusCode::OK);

    let ct = headers
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        ct.to_ascii_lowercase().contains("application/zip"),
        "expected application/zip Content-Type, got: {ct}"
    );
    let disp = headers
        .get(reqwest::header::CONTENT_DISPOSITION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        disp.to_ascii_lowercase().contains("attachment;")
            && disp.to_ascii_lowercase().contains(".zip"),
        "expected attachment .zip Content-Disposition, got: {disp}"
    );

    let mut archive = ZipArchive::new(Cursor::new(zip_bytes)).expect("parse returned ZIP");
    assert_eq!(archive.len(), 2, "expected 2 ZIP entries");

    let mut read_alpha = Vec::new();
    archive
        .by_name("alpha.txt")
        .expect("alpha.txt in ZIP")
        .read_to_end(&mut read_alpha)
        .expect("read alpha.txt");
    assert_eq!(read_alpha, alpha_bytes);

    let mut read_beta = Vec::new();
    archive
        .by_name("beta.pdf")
        .expect("beta.pdf in ZIP")
        .read_to_end(&mut read_beta)
        .expect("read beta.pdf");
    assert_eq!(read_beta, beta_pdf_bytes);

    mock_imap.shutdown().await;
    mock_llm.shutdown().await;
}

#[tokio::test]
async fn t1_f08_04_download_all_zip_disambiguates_duplicate_filenames() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    let (_instance, client) = boot_admin_env().await;

    let provider_id = create_provider(&client, &mock_llm, "DupZipLLM", None, None, true).await;
    let account_id =
        create_imap_account(&client, &mock_imap, "dupzip@example.com", Some(&provider_id)).await;

    let first_payload = b"first-payload";
    let second_payload = b"second-payload";
    let eml = eml_multipart(
        "sender@example.com",
        "dupzip@example.com",
        "Duplicate Filename ZIP Check",
        "Two attachments with identical filename.",
        None,
        None,
        &[
            EmlAttachment {
                filename: "report.txt",
                content_type: "text/plain",
                bytes: first_payload,
                content_id: None,
            },
            EmlAttachment {
                filename: "report.txt",
                content_type: "text/plain",
                bytes: second_payload,
                content_id: None,
            },
        ],
    );
    mock_imap.add_inbox_email(eml);

    let emails = trigger_sync_and_wait_emails(&client, &account_id, 1).await;
    let email_id = json_str(&emails[0], &["id"]).expect("email id");

    let (status, _headers, zip_bytes) = client
        .get_bytes(&format!("/api/emails/{email_id}/attachments/download-all"))
        .await
        .expect("GET download-all");
    assert_eq!(status, StatusCode::OK);

    let mut archive = ZipArchive::new(Cursor::new(zip_bytes)).expect("parse ZIP");
    assert_eq!(archive.len(), 2, "expected 2 disambiguated entries in ZIP");

    let mut names = BTreeSet::new();
    let mut payloads: Vec<Vec<u8>> = Vec::new();
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).expect("zip entry");
        let name = entry.name().to_string();
        assert!(
            name.starts_with("report") && name.ends_with(".txt"),
            "unexpected disambiguated entry name: {name}"
        );
        names.insert(name);
        let mut buf = Vec::new();
        entry.read_to_end(&mut buf).expect("read zip entry");
        payloads.push(buf);
    }

    assert_eq!(names.len(), 2, "entry names must be distinct: {:?}", names);
    assert!(payloads.contains(&first_payload.to_vec()));
    assert!(payloads.contains(&second_payload.to_vec()));

    mock_imap.shutdown().await;
    mock_llm.shutdown().await;
}

#[tokio::test]
async fn t1_f08_05_signed_url_cas_download_without_auth_header() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    let (instance, client) = boot_admin_env().await;

    let provider_id = create_provider(&client, &mock_llm, "SignedLLM", None, None, true).await;
    let account_id =
        create_imap_account(&client, &mock_imap, "signed@example.com", Some(&provider_id)).await;

    let payload = b"signed-url-contract-exact-bytes";
    let sha256 = sha256_hex(payload);
    let eml = eml_multipart(
        "sender@example.com",
        "signed@example.com",
        "Signed URL Attachment",
        "Contract attached.",
        None,
        None,
        &[EmlAttachment {
            filename: "contract.txt",
            content_type: "text/plain",
            bytes: payload,
            content_id: None,
        }],
    );
    mock_imap.add_inbox_email(eml);

    let emails = trigger_sync_and_wait_emails(&client, &account_id, 1).await;
    let email_id = json_str(&emails[0], &["id"]).expect("email id");
    let _ = fetch_email_detail(&client, email_id).await;
    wait_attachment_ocr_done(&client, &sha256).await;

    let (status, signed_json) = client
        .get_json(&format!("/api/attachments/{sha256}/signed-url"))
        .await
        .expect("GET signed-url");
    assert_eq!(status, StatusCode::OK, "signed-url failed: {signed_json}");
    let raw_url = json_str(&signed_json, &["url"]).expect("signed-url missing `url`");
    let full_url = if raw_url.starts_with("http://") || raw_url.starts_with("https://") {
        raw_url.to_string()
    } else if raw_url.starts_with('/') {
        format!("{}{}", instance.base_url(), raw_url)
    } else {
        format!("{}/{}", instance.base_url(), raw_url)
    };

    // Unauthenticated client (zero Authorization / Cookie headers)
    let anon = reqwest::Client::new();
    let dl_resp = anon
        .get(&full_url)
        .send()
        .await
        .expect("unauthenticated GET signed_url");
    assert_eq!(dl_resp.status(), StatusCode::OK);
    let dl_bytes = dl_resp.bytes().await.expect("signed download bytes");
    assert_eq!(dl_bytes.as_ref(), payload);

    mock_imap.shutdown().await;
    mock_llm.shutdown().await;
}

// ════════════════════════════════════════════════════════════════════════════════════════════════
// Feature #9: Extraction/OCR, `hayro` Thumbnails, Lossless Rotation & Vision Fallback (5 Tests)
// ════════════════════════════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn t1_f09_01_extract_digital_pdf_office_eml_odf_rtf_zip() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    let (_instance, client) = boot_admin_env().await;

    let provider_id = create_provider(&client, &mock_llm, "ExtractLLM", None, None, true).await;
    let account_id =
        create_imap_account(&client, &mock_imap, "extract@example.com", Some(&provider_id)).await;

    let pdf_bytes = pdf_digital(&["Axiom Digital PDF Marker 101"]);
    let docx_bytes = docx_sample(&["Axiom DOCX Marker 202"]);
    let xlsx_bytes = xlsx_sample(&[("Sheet1", vec![vec!["Header", "Axiom XLSX Marker 303"]])]);
    let odt_bytes = odt_sample(&["Axiom ODT Marker 404"]);
    let rtf_bytes = rtf_sample_turkish();
    let zip_bytes = zip_archive(&[("inner.txt", b"Axiom ZIP Marker 505")]);
    let nested_eml_bytes = eml_multipart(
        "nested@example.com",
        "extract@example.com",
        "Nested Subject",
        "Axiom Nested EML Marker 606",
        None,
        None,
        &[],
    );

    let cases: Vec<(&str, &str, Vec<u8>, &str)> = vec![
        ("digital.pdf", "application/pdf", pdf_bytes, "Axiom Digital PDF Marker 101"),
        (
            "doc.docx",
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
            docx_bytes,
            "Axiom DOCX Marker 202",
        ),
        (
            "sheet.xlsx",
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
            xlsx_bytes,
            "Axiom XLSX Marker 303",
        ),
        (
            "note.odt",
            "application/vnd.oasis.opendocument.text",
            odt_bytes,
            "Axiom ODT Marker 404",
        ),
        ("turkish.rtf", "application/rtf", rtf_bytes, "FAT-2026-0091"),
        ("bundle.zip", "application/zip", zip_bytes, "Axiom ZIP Marker 505"),
        ("nested.eml", "message/rfc822", nested_eml_bytes, "Axiom Nested EML Marker 606"),
    ];

    let attachments: Vec<EmlAttachment<'_>> = cases
        .iter()
        .map(|(name, ct, bytes, _)| EmlAttachment {
            filename: name,
            content_type: ct,
            bytes: bytes.as_slice(),
            content_id: None,
        })
        .collect();

    let eml = eml_multipart(
        "sender@example.com",
        "extract@example.com",
        "Multi-Format Extraction Batch",
        "All 7 document formats attached.",
        None,
        None,
        &attachments,
    );
    mock_imap.add_inbox_email(eml);

    trigger_sync_and_wait_emails(&client, &account_id, 1).await;

    for (name, _ct, bytes, marker) in &cases {
        let sha = sha256_hex(bytes);
        let meta = wait_attachment_ocr_done(&client, &sha).await;
        let ocr_status = json_str(&meta, &["ocrStatus", "ocr_status"]).unwrap_or("");
        assert!(
            matches!(ocr_status, "completed" | "processed"),
            "expected completed ocrStatus for {name}, got {ocr_status}: {meta}"
        );

        let (status, text_json) = client
            .get_json(&format!("/api/attachments/{sha}/text"))
            .await
            .expect("GET /api/attachments/{sha}/text");
        assert_eq!(status, StatusCode::OK, "GET /text failed for {name}: {text_json}");

        let extracted = json_str(&text_json, &["text", "extractedText"]).unwrap_or("");
        assert!(
            extracted.contains(marker),
            "expected {name} extracted text to contain '{marker}', got: {extracted}"
        );
        if *name == "turkish.rtf" {
            assert!(
                extracted.contains("İstanbul") && extracted.contains("ğüşıöç"),
                "expected Turkish characters in RTF extraction, got: {extracted}"
            );
        }
    }

    mock_imap.shutdown().await;
    mock_llm.shutdown().await;
}

#[tokio::test]
async fn t1_f09_02_pages_hayro_png_thumbnails() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    let (_instance, client) = boot_admin_env().await;

    let provider_id = create_provider(&client, &mock_llm, "PagesLLM", None, None, true).await;
    let account_id =
        create_imap_account(&client, &mock_imap, "pages@example.com", Some(&provider_id)).await;

    let pdf_bytes = pdf_digital(&[
        "Page 1 Axiom Digital Text Content",
        "Page 2 Axiom Digital Text Content",
        "Page 3 Axiom Digital Text Content",
    ]);
    let sha = sha256_hex(&pdf_bytes);
    let eml = eml_multipart(
        "sender@example.com",
        "pages@example.com",
        "3-Page PDF Thumbnails",
        "PDF attached.",
        None,
        None,
        &[EmlAttachment {
            filename: "three_pages.pdf",
            content_type: "application/pdf",
            bytes: &pdf_bytes,
            content_id: None,
        }],
    );
    mock_imap.add_inbox_email(eml);

    trigger_sync_and_wait_emails(&client, &account_id, 1).await;
    wait_attachment_ocr_done(&client, &sha).await;

    let (status, val) = client
        .get_json(&format!("/api/attachments/{sha}/pages?start=1&end=2"))
        .await
        .expect("GET /pages");
    assert_eq!(status, StatusCode::OK, "GET /pages failed: {val}");
    assert_eq!(json_u64(&val, &["pageCount"]), Some(3));

    let pages = json_array(&val, &["pages"]).expect("pages array");
    assert_eq!(pages.len(), 2, "expected 2 pages for start=1&end=2");

    for (idx, page) in pages.iter().enumerate() {
        let b64 = json_str(page, &["imageBase64"]).expect("imageBase64");
        let clean_b64 = b64
            .strip_prefix("data:image/png;base64,")
            .unwrap_or(b64);
        let decoded = BASE64_STANDARD
            .decode(clean_b64)
            .expect("decode imageBase64");
        assert!(
            decoded.starts_with(&[0x89, b'P', b'N', b'G']),
            "page {} thumbnail did not start with PNG magic bytes",
            idx + 1
        );
        assert_eq!(json_i64(page, &["currentPdfRotation"]), Some(0));
    }

    mock_imap.shutdown().await;
    mock_llm.shutdown().await;
}

#[tokio::test]
async fn t1_f09_03_lossless_pdf_page_rotation() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    let (_instance, client) = boot_admin_env().await;

    let provider_id = create_provider(&client, &mock_llm, "RotateLLM", None, None, true).await;
    let account_id =
        create_imap_account(&client, &mock_imap, "rotate@example.com", Some(&provider_id)).await;

    let pdf_bytes = pdf_digital(&[
        "Page 1 Rotation Test Document",
        "Page 2 Rotation Test Document",
    ]);
    let orig_sha = sha256_hex(&pdf_bytes);
    let eml = eml_multipart(
        "sender@example.com",
        "rotate@example.com",
        "Lossless PDF Rotation",
        "Rotate page 1.",
        None,
        None,
        &[EmlAttachment {
            filename: "two_pages.pdf",
            content_type: "application/pdf",
            bytes: &pdf_bytes,
            content_id: None,
        }],
    );
    mock_imap.add_inbox_email(eml);

    trigger_sync_and_wait_emails(&client, &account_id, 1).await;
    wait_attachment_ocr_done(&client, &orig_sha).await;

    let rot_resp = client
        .post_json(
            &format!("/api/attachments/{orig_sha}/rotate"),
            &json!({ "rotations": { "1": 90 } }),
        )
        .await
        .expect("POST /rotate");
    assert_eq!(rot_resp.status(), StatusCode::OK);
    let rot_val: Value = rot_resp.json().await.expect("rotate json");
    let new_sha = json_str(&rot_val, &["newSha256", "sha256"])
        .expect("rotate response missing newSha256")
        .to_string();
    assert_ne!(new_sha, orig_sha, "rotated PDF must produce a new CAS sha256");

    let (st_new, pages_new) = client
        .get_json(&format!("/api/attachments/{new_sha}/pages?start=1&end=2"))
        .await
        .expect("GET rotated pages");
    assert_eq!(st_new, StatusCode::OK);
    let new_arr = json_array(&pages_new, &["pages"]).expect("new pages array");
    assert_eq!(new_arr.len(), 2);
    assert_eq!(json_i64(&new_arr[0], &["currentPdfRotation"]), Some(90));
    assert_eq!(json_i64(&new_arr[1], &["currentPdfRotation"]), Some(0));

    let (st_orig, pages_orig) = client
        .get_json(&format!("/api/attachments/{orig_sha}/pages?start=1&end=2"))
        .await
        .expect("GET original pages");
    assert_eq!(st_orig, StatusCode::OK);
    let orig_arr = json_array(&pages_orig, &["pages"]).expect("orig pages array");
    assert_eq!(orig_arr.len(), 2);
    assert_eq!(json_i64(&orig_arr[0], &["currentPdfRotation"]), Some(0));
    assert_eq!(json_i64(&orig_arr[1], &["currentPdfRotation"]), Some(0));

    mock_imap.shutdown().await;
    mock_llm.shutdown().await;
}

#[tokio::test]
async fn t1_f09_04_manual_text_edit_persists_ground_truth() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    let (instance, client) = boot_admin_env().await;

    let provider_id = create_provider(&client, &mock_llm, "EditTxtLLM", None, None, true).await;
    let account_id =
        create_imap_account(&client, &mock_imap, "edittxt@example.com", Some(&provider_id)).await;

    let note_bytes = b"Initial attachment text before manual ground-truth edit";
    let sha = sha256_hex(note_bytes);
    let eml = eml_multipart(
        "sender@example.com",
        "edittxt@example.com",
        "Manual Text Edit",
        "Note attached.",
        None,
        None,
        &[EmlAttachment {
            filename: "note.txt",
            content_type: "text/plain",
            bytes: note_bytes,
            content_id: None,
        }],
    );
    mock_imap.add_inbox_email(eml);

    trigger_sync_and_wait_emails(&client, &account_id, 1).await;
    wait_attachment_ocr_done(&client, &sha).await;

    let corrected = "Düzeltilmiş Türkçe metin ğüşiöç";
    let put_resp = client
        .put_json(
            &format!("/api/attachments/{sha}/text"),
            &json!({ "text": corrected, "reason": "Manual verification" }),
        )
        .await
        .expect("PUT /text");
    assert_eq!(put_resp.status(), StatusCode::OK);

    let (status, text_json) = client
        .get_json(&format!("/api/attachments/{sha}/text"))
        .await
        .expect("GET /text");
    assert_eq!(status, StatusCode::OK);
    let returned = json_str(&text_json, &["editedText", "text", "extractedText"])
        .expect("text field in GET /text");
    assert_eq!(returned, corrected);

    let conn = instance.open_sqlite_readonly().expect("readonly sqlite");
    let db_edited: Option<String> = conn
        .query_row(
            "SELECT edited_text FROM cas_blobs WHERE sha256 = ?1",
            [&sha],
            |row| row.get(0),
        )
        .expect("query cas_blobs.edited_text");
    assert_eq!(db_edited.as_deref(), Some(corrected));

    mock_imap.shutdown().await;
    mock_llm.shutdown().await;
}

#[tokio::test]
async fn t1_f09_05_vision_llm_fallback_via_ocr_vision_lane() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    mock_llm.set_vision_response("İstanbul Şubesi Fatura #2026");

    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    let (_instance, client) = boot_admin_env().await;

    let provider_id = create_provider(
        &client,
        &mock_llm,
        "VisionLLM",
        None,
        Some("qwen2.5vl:7b"),
        true,
    )
    .await;
    let account_id =
        create_imap_account(&client, &mock_imap, "vision@example.com", Some(&provider_id)).await;

    let png_bytes = png_text_card(400, 120);
    let sha = sha256_hex(&png_bytes);
    let eml = eml_multipart(
        "sender@example.com",
        "vision@example.com",
        "Scanned PNG Invoice",
        "Please OCR this scanned PNG.",
        None,
        None,
        &[EmlAttachment {
            filename: "scan.png",
            content_type: "image/png",
            bytes: &png_bytes,
            content_id: None,
        }],
    );
    mock_imap.add_inbox_email(eml);

    trigger_sync_and_wait_emails(&client, &account_id, 1).await;
    wait_attachment_ocr_done(&client, &sha).await;

    let vision_reqs = mock_llm.recorded_vision_requests();
    assert!(
        !vision_reqs.is_empty(),
        "expected MockLlmServer to receive at least 1 Vision image_url request"
    );
    assert!(
        vision_reqs
            .iter()
            .any(|r| r.has_image_url && r.raw.to_string().contains("data:image/png;base64,")),
        "expected data:image/png;base64 payload in Vision request"
    );

    let (status, text_json) = client
        .get_json(&format!("/api/attachments/{sha}/text"))
        .await
        .expect("GET /text");
    assert_eq!(status, StatusCode::OK);
    let extracted = json_str(&text_json, &["text", "extractedText"]).unwrap_or("");
    assert!(
        extracted.contains("İstanbul Şubesi Fatura #2026"),
        "expected Vision response text in attachment text, got: {extracted}"
    );

    mock_imap.shutdown().await;
    mock_llm.shutdown().await;
}

// ════════════════════════════════════════════════════════════════════════════════════════════════
// Feature #10: 3-Lane AI Queue, Providers, Presets & SSE Ollama Pull (5 Tests)
// ════════════════════════════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn t1_f10_01_provider_crud_single_default_and_key_masking() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let (_instance, client) = boot_admin_env().await;

    let p1_resp = client
        .post_json(
            "/api/providers",
            &json!({
                "name": "Provider One",
                "providerKind": "openai",
                "baseUrl": mock_llm.openai_v1_url(),
                "apiKey": "sk-test-9876",
                "chatModel": "qwen3:8b",
                "isDefault": true
            }),
        )
        .await
        .expect("create P1");
    assert!(p1_resp.status().is_success());
    let p1_val: Value = p1_resp.json().await.expect("P1 json");
    let p1_id = json_str(&p1_val, &["id"])
        .expect("P1 id")
        .to_string();

    let p2_resp = client
        .post_json(
            "/api/providers",
            &json!({
                "name": "Provider Two",
                "providerKind": "openai",
                "baseUrl": mock_llm.openai_v1_url(),
                "apiKey": "sk-second-4321",
                "chatModel": "qwen3:8b",
                "isDefault": true
            }),
        )
        .await
        .expect("create P2");
    assert!(p2_resp.status().is_success());
    let p2_val: Value = p2_resp.json().await.expect("P2 json");
    let p2_id = json_str(&p2_val, &["id"])
        .expect("P2 id")
        .to_string();

    let list_resp = client.get("/api/providers").await.expect("GET providers");
    assert_eq!(list_resp.status(), StatusCode::OK);
    let raw_list_text = list_resp.text().await.expect("providers text");
    assert!(
        !raw_list_text.contains("sk-test-9876") && !raw_list_text.contains("sk-second-4321"),
        "GET /api/providers leaked plaintext API key: {raw_list_text}"
    );

    let list_val: Value = serde_json::from_str(&raw_list_text).expect("providers json");
    let providers = list_val
        .as_array()
        .or_else(|| json_array(&list_val, &["providers"]))
        .expect("providers list");
    let p1 = providers
        .iter()
        .find(|p| json_str(p, &["id"]) == Some(p1_id.as_str()))
        .expect("P1 in list");
    let p2 = providers
        .iter()
        .find(|p| json_str(p, &["id"]) == Some(p2_id.as_str()))
        .expect("P2 in list");

    assert_eq!(json_bool(p1, &["hasApiKey"]), Some(true));
    assert_eq!(json_bool(p1, &["isDefault"]), Some(false));
    assert_eq!(json_bool(p2, &["isDefault"]), Some(true));

    let upd_resp = client
        .put_json(
            &format!("/api/providers/{p1_id}"),
            &json!({ "name": "Updated" }),
        )
        .await
        .expect("PUT provider");
    assert_eq!(upd_resp.status(), StatusCode::OK);
    let upd_val: Value = upd_resp.json().await.expect("updated provider json");
    assert_eq!(json_str(&upd_val, &["name"]), Some("Updated"));

    let del_resp = client
        .delete(&format!("/api/providers/{p1_id}"))
        .await
        .expect("DELETE provider");
    assert_eq!(del_resp.status(), StatusCode::OK);

    let (_st, after_list) = client.get_json("/api/providers").await.expect("GET after delete");
    let after_arr = after_list
        .as_array()
        .or_else(|| json_array(&after_list, &["providers"]))
        .expect("after providers array");
    assert!(
        after_arr
            .iter()
            .all(|p| json_str(p, &["id"]) != Some(p1_id.as_str())),
        "deleted provider P1 still present"
    );

    mock_llm.shutdown().await;
}

#[tokio::test]
async fn t1_f10_02_provider_discover_test_and_models() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let (_instance, client) = boot_admin_env().await;

    let disc_resp = client
        .post_json(
            "/api/providers/discover-models",
            &json!({ "baseUrl": mock_llm.openai_v1_url() }),
        )
        .await
        .expect("POST discover-models");
    assert_eq!(disc_resp.status(), StatusCode::OK);
    let disc_text = disc_resp.text().await.expect("discover body");
    assert!(
        disc_text.contains("qwen3:8b") && disc_text.contains("bge-m3"),
        "expected mock model IDs in discover-models response: {disc_text}"
    );

    let p1_id = create_provider(&client, &mock_llm, "TestDiscover", None, None, true).await;

    let test_resp = client
        .post_json(&format!("/api/providers/{p1_id}/test"), &json!({}))
        .await
        .expect("POST /providers/{id}/test");
    assert_eq!(test_resp.status(), StatusCode::OK);
    let test_val: Value = test_resp.json().await.expect("test json");
    assert_eq!(json_bool(&test_val, &["success"]), Some(true));

    let (st_models, models_val) = client
        .get_json(&format!("/api/providers/{p1_id}/models"))
        .await
        .expect("GET /providers/{id}/models");
    assert_eq!(st_models, StatusCode::OK);
    let models_text = models_val.to_string();
    assert!(
        models_text.contains("qwen3:8b") && models_text.contains("bge-m3"),
        "expected mock model IDs in /models response: {models_text}"
    );

    mock_llm.shutdown().await;
}

#[tokio::test]
async fn t1_f10_03_sse_ollama_model_pull_streaming() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let (_instance, client) = boot_admin_env().await;

    let handle = client
        .post_sse(
            "/api/providers/pull-model",
            &json!({
                "baseUrl": mock_llm.base_url(),
                "model": "qwen3:8b"
            }),
        )
        .await
        .expect("POST /api/providers/pull-model");

    assert_eq!(handle.status(), StatusCode::OK);
    let ct = handle
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        ct.to_ascii_lowercase().contains("text/event-stream"),
        "expected text/event-stream Content-Type, got: {ct}"
    );

    let events = handle.collect_all().await.expect("collect SSE pull events");
    let payloads: Vec<Value> = events.iter().filter_map(sse_event_json).collect();
    assert!(!payloads.is_empty(), "expected non-empty SSE pull events");

    let has_pulling_manifest = payloads
        .iter()
        .any(|v| json_str(v, &["status"]) == Some("pulling manifest"));
    let has_downloading_with_percent = payloads.iter().any(|v| {
        json_str(v, &["status"]) == Some("downloading")
            && v.get("percent").and_then(|p| p.as_f64()).is_some()
    });
    let has_success_100 = payloads.iter().any(|v| {
        json_str(v, &["status"]) == Some("success")
            && v.get("percent")
                .and_then(|p| p.as_f64())
                .map(|p| (p - 100.0).abs() < 1e-6)
                .unwrap_or(false)
    });

    assert!(
        has_pulling_manifest,
        "missing 'pulling manifest' event in {:?}",
        payloads
    );
    assert!(
        has_downloading_with_percent,
        "missing 'downloading' with percent in {:?}",
        payloads
    );
    assert!(
        has_success_100,
        "missing 'success' with percent==100 in {:?}",
        payloads
    );
    assert!(!mock_llm.recorded_pull_requests().is_empty());

    mock_llm.shutdown().await;
}

#[tokio::test]
async fn t1_f10_04_three_lane_queue_status_idle_and_active() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    mock_llm.set_chat_delay_ms(2000);
    let (_instance, client) = boot_admin_env().await;

    let _p1 = create_provider(&client, &mock_llm, "QueueLLM", None, None, true).await;
    let sid = create_chat_session(&client, "Queue Status Session").await;

    let (st_idle, idle_val) = client
        .get_json("/api/ai/queue")
        .await
        .expect("GET /api/ai/queue idle");
    assert_eq!(st_idle, StatusCode::OK);
    assert_eq!(json_bool(&idle_val, &["isBusy"]), Some(false));
    assert_eq!(json_u64(&idle_val, &["totalActive"]), Some(0));
    assert_eq!(json_u64(&idle_val, &["totalQueued"]), Some(0));
    for key in [
        "activeGenerations",
        "activeEmbeddings",
        "activeOcrVision",
        "queuedGenerations",
        "queuedEmbeddings",
        "queuedOcrVision",
        "metrics",
    ] {
        assert!(
            idle_val.get(key).is_some(),
            "queue status missing expected key '{key}': {idle_val}"
        );
    }

    let msg_resp = client
        .post_json(
            &format!("/api/chat/{sid}/message"),
            &json!({ "question": "Inspect active queue lane" }),
        )
        .await
        .expect("POST /api/chat/{sid}/message");
    assert!(msg_resp.status().is_success());

    let active_val = poll_until(
        Duration::from_secs(5),
        Duration::from_millis(50),
        || async {
            let (st, val) = client.get_json("/api/ai/queue").await?;
            if st != StatusCode::OK {
                return Ok(None);
            }
            let busy = json_bool(&val, &["isBusy"]).unwrap_or(false);
            let total_active = json_u64(&val, &["totalActive"]).unwrap_or(0);
            let active_gen = json_array(&val, &["activeGenerations"])
                .map(|a| !a.is_empty())
                .unwrap_or(false);
            if busy && total_active >= 1 && active_gen {
                Ok(Some(val))
            } else {
                Ok(None)
            }
        },
    )
    .await
    .expect("timed out waiting for active Generation task in AI queue");

    assert_eq!(json_bool(&active_val, &["isBusy"]), Some(true));
    assert!(json_u64(&active_val, &["totalActive"]).unwrap_or(0) >= 1);

    mock_llm.shutdown().await;
}

#[tokio::test]
async fn t1_f10_05_live_task_cancellation_aborts_in_flight_job() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    mock_llm.set_chat_delay_ms(10_000);
    let (_instance, client) = boot_admin_env().await;

    let _p1 = create_provider(&client, &mock_llm, "CancelLLM", None, None, true).await;
    let sid = create_chat_session(&client, "Queue Cancel Session").await;

    let msg_resp = client
        .post_json(
            &format!("/api/chat/{sid}/message"),
            &json!({ "question": "Long running task to cancel" }),
        )
        .await
        .expect("POST /api/chat/{sid}/message");
    assert!(msg_resp.status().is_success());

    let task_id = poll_until(
        Duration::from_secs(5),
        Duration::from_millis(50),
        || async {
            let (st, val) = client.get_json("/api/ai/queue").await?;
            if st != StatusCode::OK {
                return Ok(None);
            }
            for key in ["activeGenerations", "queuedGenerations"] {
                if let Some(arr) = json_array(&val, &[key]) {
                    if let Some(first) = arr.first() {
                        if let Some(tid) = json_str(first, &["id", "taskId"]) {
                            return Ok(Some(tid.to_string()));
                        }
                    }
                }
            }
            Ok(None)
        },
    )
    .await
    .expect("timed out finding active taskId in AI queue");

    let cancel_start = Instant::now();
    let cancel_resp = client
        .post_json(
            &format!("/api/ai/queue/{task_id}/cancel"),
            &json!({ "reason": "E2E cancel" }),
        )
        .await
        .expect("POST cancel");
    assert_eq!(cancel_resp.status(), StatusCode::OK);

    let cleared_val = poll_until(
        Duration::from_secs(3),
        Duration::from_millis(50),
        || async {
            let (st, val) = client.get_json("/api/ai/queue").await?;
            if st != StatusCode::OK {
                return Ok(None);
            }
            let total_active = json_u64(&val, &["totalActive"]).unwrap_or(1);
            let total_queued = json_u64(&val, &["totalQueued"]).unwrap_or(1);
            if total_active == 0 && total_queued == 0 {
                Ok(Some(val))
            } else {
                Ok(None)
            }
        },
    )
    .await
    .expect("cancelled task did not clear promptly");

    assert!(
        cancel_start.elapsed() < Duration::from_secs(3),
        "cancellation took too long: {:?}",
        cancel_start.elapsed()
    );
    let cancelled_count = cleared_val
        .get("metrics")
        .and_then(|m| json_u64(m, &["totalCancelled"]))
        .unwrap_or(0);
    assert!(
        cancelled_count >= 1,
        "expected metrics.totalCancelled >= 1, got: {cleared_val}"
    );

    mock_llm.shutdown().await;
}

// ════════════════════════════════════════════════════════════════════════════════════════════════
// Feature #11: Embedded SQLite Hybrid RAG (5 Tests)
// ════════════════════════════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn t1_f11_01_turkish_utf8_nfc_preserved_in_embeddings_and_db() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    let (instance, client) = boot_admin_env().await;

    let provider_id = create_provider(&client, &mock_llm, "RagNfcLLM", Some("bge-m3"), None, true).await;
    let account_id =
        create_imap_account(&client, &mock_imap, "rag-nfc@example.com", Some(&provider_id)).await;

    let eml = eml_multipart(
        "duyuru@uni.edu.tr",
        "rag-nfc@example.com",
        "Üniversite Duyurusu",
        TURKISH_SAMPLE_TEXT,
        None,
        None,
        &[],
    );
    mock_imap.add_inbox_email(eml);

    trigger_sync_and_wait_emails(&client, &account_id, 1).await;

    poll_until(Duration::from_secs(15), Duration::from_millis(100), || async {
        let conn = instance.open_sqlite_readonly()?;
        let cnt: i64 = conn.query_row("SELECT COUNT(*) FROM rag_chunks", [], |r| r.get(0))?;
        Ok(if cnt >= 1 { Some(()) } else { None })
    })
    .await
    .expect("rag_chunks not populated");

    let emb_reqs = mock_llm.recorded_embedding_requests();
    let joined_emb_json: String = emb_reqs.iter().map(Value::to_string).collect();
    for ch in ['İ', 'Ü', 'Ş', 'Ö', 'ğ', 'ç'] {
        assert!(
            joined_emb_json.contains(ch),
            "expected Turkish NFC char '{ch}' in /v1/embeddings payload: {joined_emb_json}"
        );
    }

    let conn = instance.open_sqlite_readonly().expect("readonly sqlite");
    let mut stmt = conn
        .prepare("SELECT content_text, vector_dim, length(vector_f32_le) FROM rag_chunks")
        .expect("prepare rag_chunks query");
    let rows: Vec<(String, i64, i64)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .expect("query rag_chunks")
        .map(|r| r.expect("row"))
        .collect();
    assert!(!rows.is_empty());
    assert!(
        rows.iter()
            .any(|(text, _, _)| text.contains("İstanbul Üniversitesi Şubesi") && text.contains("ğüşıöç")),
        "expected NFC Turkish text preserved in rag_chunks.content_text: {:?}",
        rows
    );
    for (_, dim, byte_len) in &rows {
        assert_eq!(
            *byte_len,
            4 * *dim,
            "expected vector_f32_le length == 4 * vector_dim"
        );
    }

    mock_imap.shutdown().await;
    mock_llm.shutdown().await;
}

#[tokio::test]
async fn t1_f11_02_fts5_lexical_match_turkish_diacritics_and_code() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    let (instance, client) = boot_admin_env().await;

    let provider_id = create_provider(&client, &mock_llm, "FtsLLM", Some("bge-m3"), None, true).await;
    let account_id =
        create_imap_account(&client, &mock_imap, "fts@example.com", Some(&provider_id)).await;

    let eml = eml_multipart(
        "fatura@uni.edu.tr",
        "fts@example.com",
        "Fatura Bildirimi",
        "İstanbul Üniversitesi Faturası FAT-2026-0091 onaylandı.",
        None,
        None,
        &[],
    );
    mock_imap.add_inbox_email(eml);

    trigger_sync_and_wait_emails(&client, &account_id, 1).await;

    poll_until(Duration::from_secs(15), Duration::from_millis(100), || async {
        let conn = instance.open_sqlite_readonly()?;
        let cnt: i64 = conn.query_row("SELECT COUNT(*) FROM rag_chunks", [], |r| r.get(0))?;
        Ok(if cnt >= 1 { Some(()) } else { None })
    })
    .await
    .expect("rag_chunks not populated");

    {
        let conn = instance.open_sqlite_readonly().expect("readonly sqlite");
        let fts_hits: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM rag_chunks_fts WHERE rag_chunks_fts MATCH 'istanbul'",
                [],
                |r| r.get(0),
            )
            .expect("FTS5 MATCH istanbul");
        assert!(
            fts_hits >= 1,
            "expected FTS5 unicode61 remove_diacritics 2 to match 'istanbul' against 'İstanbul'"
        );
    }

    mock_llm.clear_recorded();
    let sid = create_chat_session(&client, "FTS5 Lexical Query").await;
    let msg_resp = client
        .post_json(
            &format!("/api/chat/{sid}/message"),
            &json!({ "question": "istanbul FAT-2026-0091" }),
        )
        .await
        .expect("POST chat message");
    assert!(msg_resp.status().is_success());
    let msg_val: Value = msg_resp.json().await.expect("msg json");
    let assistant_id = json_str(&msg_val, &["assistantMsgId"]).expect("assistantMsgId");

    let _events = client
        .stream_chat_sse(assistant_id)
        .await
        .expect("stream chat SSE");

    let chat_reqs = mock_llm.recorded_chat_requests();
    assert!(
        chat_reqs
            .iter()
            .any(|r| r.raw.to_string().contains("FAT-2026-0091")),
        "expected RAG context sent to MockLlmServer to include 'FAT-2026-0091'"
    );

    mock_imap.shutdown().await;
    mock_llm.shutdown().await;
}

#[tokio::test]
async fn t1_f11_03_model_and_dim_coexistence_without_wipeout() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    mock_llm.set_embedding_dim(1024);

    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    let (instance, client) = boot_admin_env().await;

    let provider_id = create_provider(&client, &mock_llm, "CoexistLLM", Some("bge-m3"), None, true).await;
    let account_id =
        create_imap_account(&client, &mock_imap, "coexist@example.com", Some(&provider_id)).await;

    let eml1 = eml_multipart(
        "s1@example.com",
        "coexist@example.com",
        "Batch 1 bge-m3",
        "First email indexed under bge-m3 1024 dimensions.",
        None,
        None,
        &[],
    );
    mock_imap.add_inbox_email(eml1);
    trigger_sync_and_wait_emails(&client, &account_id, 1).await;

    poll_until(Duration::from_secs(15), Duration::from_millis(100), || async {
        let conn = instance.open_sqlite_readonly()?;
        let cnt: i64 = conn.query_row(
            "SELECT COUNT(*) FROM rag_chunks WHERE embedding_model = 'bge-m3' AND vector_dim = 1024",
            [],
            |r| r.get(0),
        )?;
        Ok(if cnt >= 1 { Some(()) } else { None })
    })
    .await
    .expect("bge-m3 1024-dim chunks not created");

    // Switch embedding model & dimension
    mock_llm.set_embedding_dim(1536);
    let upd_resp = client
        .put_json(
            &format!("/api/providers/{provider_id}"),
            &json!({ "embeddingModel": "text-embedding-3-small" }),
        )
        .await
        .expect("PUT provider embeddingModel");
    assert_eq!(upd_resp.status(), StatusCode::OK);

    let eml2 = eml_multipart(
        "s2@example.com",
        "coexist@example.com",
        "Batch 2 text-embedding-3-small",
        "Second email indexed under text-embedding-3-small 1536 dimensions.",
        None,
        None,
        &[],
    );
    mock_imap.add_inbox_email(eml2);
    trigger_sync_and_wait_emails(&client, &account_id, 2).await;

    poll_until(Duration::from_secs(15), Duration::from_millis(100), || async {
        let conn = instance.open_sqlite_readonly()?;
        let cnt: i64 = conn.query_row(
            "SELECT COUNT(*) FROM rag_chunks WHERE embedding_model = 'text-embedding-3-small' AND vector_dim = 1536",
            [],
            |r| r.get(0),
        )?;
        Ok(if cnt >= 1 { Some(()) } else { None })
    })
    .await
    .expect("text-embedding-3-small 1536-dim chunks not created");

    let conn = instance.open_sqlite_readonly().expect("readonly sqlite");
    let count_1024: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM rag_chunks WHERE embedding_model = 'bge-m3' AND vector_dim = 1024",
            [],
            |r| r.get(0),
        )
        .expect("count 1024");
    let count_1536: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM rag_chunks WHERE embedding_model = 'text-embedding-3-small' AND vector_dim = 1536",
            [],
            |r| r.get(0),
        )
        .expect("count 1536");

    assert!(count_1024 >= 1, "existing 1024-dim chunks were wiped out");
    assert!(count_1536 >= 1, "new 1536-dim chunks were not stored");

    mock_imap.shutdown().await;
    mock_llm.shutdown().await;
}

#[tokio::test]
async fn t1_f11_04_little_endian_f32_vector_and_norm_accuracy() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    mock_llm.set_embedding_dim(4);
    mock_llm.set_fixed_embedding(Some(vec![3.0, 4.0, 0.0, 0.0]));

    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    let (instance, client) = boot_admin_env().await;

    let provider_id = create_provider(&client, &mock_llm, "NormLLM", Some("custom-4d"), None, true).await;
    let account_id =
        create_imap_account(&client, &mock_imap, "norm@example.com", Some(&provider_id)).await;

    let eml = eml_multipart(
        "sender@example.com",
        "norm@example.com",
        "Vector Norm Check",
        "Verify little-endian f32 serialization and Euclidean norm.",
        None,
        None,
        &[],
    );
    mock_imap.add_inbox_email(eml);
    trigger_sync_and_wait_emails(&client, &account_id, 1).await;

    poll_until(Duration::from_secs(15), Duration::from_millis(100), || async {
        let conn = instance.open_sqlite_readonly()?;
        let cnt: i64 = conn.query_row("SELECT COUNT(*) FROM rag_chunks", [], |r| r.get(0))?;
        Ok(if cnt >= 1 { Some(()) } else { None })
    })
    .await
    .expect("rag_chunks not populated");

    let conn = instance.open_sqlite_readonly().expect("readonly sqlite");
    let (dim, blob, norm): (i64, Vec<u8>, f64) = conn
        .query_row(
            "SELECT vector_dim, vector_f32_le, norm FROM rag_chunks LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .expect("query rag_chunks vector");

    assert_eq!(dim, 4);
    assert_eq!(blob.len(), 16, "4 f32 values must be 16 bytes");

    let decoded: Vec<f32> = blob
        .as_chunks::<4>()
        .0
        .iter()
        .map(|chunk| f32::from_le_bytes(*chunk))
        .collect();
    assert!((decoded[0] - 3.0).abs() < 1e-5);
    assert!((decoded[1] - 4.0).abs() < 1e-5);
    assert!(decoded[2].abs() < 1e-5);
    assert!(decoded[3].abs() < 1e-5);
    assert!(
        (norm - 5.0).abs() < 1e-4,
        "expected norm ~ 5.0, got {norm}"
    );

    mock_imap.shutdown().await;
    mock_llm.shutdown().await;
}

#[tokio::test]
async fn t1_f11_05_hybrid_rrf_ranking_and_citation_metadata() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let mock_imap = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    let (instance, client) = boot_admin_env().await;

    let provider_id = create_provider(&client, &mock_llm, "RrfLLM", Some("bge-m3"), None, true).await;
    let account_id =
        create_imap_account(&client, &mock_imap, "rrf@example.com", Some(&provider_id)).await;

    // E1: Concise exact match on "AlphaBudget" -> ranks top in both FTS5 BM25 and vector cosine
    let eml_both = eml_multipart(
        "finance@example.com",
        "rrf@example.com",
        "AlphaBudget",
        "AlphaBudget",
        None,
        None,
        &[],
    );
    // E2: Cosine-only partial overlap (no "AlphaBudget" token)
    let eml_cosine = eml_multipart(
        "ops@example.com",
        "rrf@example.com",
        "BetaForecast",
        "BetaForecast quarterly summary",
        None,
        None,
        &[],
    );
    // E3: FTS match diluted by many unrelated tokens -> lower cosine & lower BM25 than E1
    let eml_fts = eml_multipart(
        "archive@example.com",
        "rrf@example.com",
        "Miscellaneous Historical Archive Log",
        "AlphaBudget legacy notes covering unrelated warehouse inventory logistics shipping freight customs manifests audits maintenance schedules compliance filings",
        None,
        None,
        &[],
    );

    mock_imap.add_inbox_email(eml_both);
    mock_imap.add_inbox_email(eml_cosine);
    mock_imap.add_inbox_email(eml_fts);

    let emails = trigger_sync_and_wait_emails(&client, &account_id, 3).await;
    let e1_id = emails
        .iter()
        .find(|e| json_str(e, &["subject"]) == Some("AlphaBudget"))
        .and_then(|e| json_str(e, &["id"]))
        .expect("E1 id")
        .to_string();

    poll_until(Duration::from_secs(15), Duration::from_millis(100), || async {
        let conn = instance.open_sqlite_readonly()?;
        let cnt: i64 = conn.query_row(
            "SELECT COUNT(DISTINCT email_id) FROM rag_chunks",
            [],
            |r| r.get(0),
        )?;
        Ok(if cnt >= 3 { Some(()) } else { None })
    })
    .await
    .expect("all 3 emails not indexed into rag_chunks");

    mock_llm.clear_recorded();
    let sid = create_chat_session(&client, "Hybrid RRF Ranking").await;
    let msg_resp = client
        .post_json(
            &format!("/api/chat/{sid}/message"),
            &json!({ "question": "AlphaBudget" }),
        )
        .await
        .expect("POST chat message");
    assert!(msg_resp.status().is_success());
    let msg_val: Value = msg_resp.json().await.expect("msg json");
    let assistant_id = json_str(&msg_val, &["assistantMsgId"]).expect("assistantMsgId");

    let events = client
        .stream_chat_sse(assistant_id)
        .await
        .expect("stream chat SSE");

    let (st_chat, chat_val) = client
        .get_json(&format!("/api/chat/{sid}"))
        .await
        .expect("GET /api/chat/{sid}");
    assert_eq!(st_chat, StatusCode::OK);

    // Inspect citations from persisted assistant message or SSE events
    let msgs = json_array(&chat_val, &["messages"]).expect("chat messages");
    let assistant_msg = msgs
        .iter()
        .rev()
        .find(|m| json_str(m, &["id"]) == Some(assistant_id) || json_str(m, &["role"]) == Some("assistant"))
        .expect("assistant message");

    let citations: Vec<Value> = json_array(assistant_msg, &["citations"])
        .cloned()
        .or_else(|| {
            events.iter().find_map(|ev| {
                sse_event_json(ev).and_then(|v| json_array(&v, &["citations"]).cloned())
            })
        })
        .unwrap_or_default();

    assert!(
        !citations.is_empty(),
        "expected non-empty RAG citations on assistant message or SSE stream"
    );
    let first_cit = &citations[0];
    assert_eq!(
        json_str(first_cit, &["emailId", "email_id"]),
        Some(e1_id.as_str()),
        "expected E1 ('AlphaBudget') ranked first by RRF, got: {:?}",
        citations
    );
    assert!(
        json_str(first_cit, &["subject", "title"]).is_some(),
        "citation missing subject/title: {first_cit}"
    );
    assert!(
        json_str(first_cit, &["sender"]).is_some(),
        "citation missing sender: {first_cit}"
    );
    assert!(
        json_str(first_cit, &["receivedAt", "received_at"]).is_some(),
        "citation missing receivedAt: {first_cit}"
    );

    let chat_reqs = mock_llm.recorded_chat_requests();
    assert!(
        chat_reqs
            .iter()
            .any(|r| r.raw.to_string().contains("AlphaBudget")),
        "expected 'AlphaBudget' context sent to MockLlmServer"
    );

    mock_imap.shutdown().await;
    mock_llm.shutdown().await;
}
