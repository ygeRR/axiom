use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axiom_server::db::now_iso;
use axiom_server::routes::build_app_router;
use axiom_server::services::ocr::{trim_image_margins, OcrService, VisionOcrProvider};
use axiom_server::services::parser::{
    parse_docx_xml_text, parse_excel_bytes, parse_legacy_ppt_ole2, parse_odf_xml_text,
    parse_ods_bytes, parse_pptx_xml_text, parse_rtf_bytes, validate_zip_container_bounds,
    ParserService, MAX_CONTAINER_ZIP_ENTRIES, MAX_ZIP_ENTRY_BYTES,
};
use axiom_server::services::storage::{
    ensure_cas_blob_row, BlobStore, LocalBlobStore, ZipBlobEntry,
};
use axiom_server::state::AppState;
use axiom_shared::TaskPriority;
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use image::{ImageFormat, Rgba, RgbaImage};
use lopdf::content::{Content, Operation};
use lopdf::{dictionary, Document, Object, Stream};
use rusqlite::params;
use serde_json::{json, Value};
use std::io::{Cursor, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tower::ServiceExt;
use zip::write::SimpleFileOptions;
use zip::{ZipArchive, ZipWriter};

async fn setup_app_and_users() -> (tempfile::TempDir, axum::Router, String, String, String) {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = AppState::initialize(dir.path(), None).expect("init AppState");
    let app = build_app_router(state.clone());

    // Admin setup
    let setup_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/setup")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "username": "admin",
                        "displayName": "Admin",
                        "password": "AdminPassword123!"
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(setup_resp.status(), StatusCode::OK);
    let setup_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(setup_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let admin_tok = setup_val["accessToken"].as_str().unwrap().to_string();

    // Create Member 2 + Viewer
    for (uname, role) in [("member2", "member"), ("viewer1", "viewer")] {
        let r = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/users")
                    .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&json!({
                            "username": uname,
                            "password": "UserPassword123!",
                            "role": role
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::CREATED);
    }

    let login = |u: &str| {
        let app_c = app.clone();
        let u_s = u.to_string();
        async move {
            let resp = app_c
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/api/auth/login")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(
                            serde_json::to_vec(&json!({
                                "username": u_s,
                                "password": "UserPassword123!"
                            }))
                            .unwrap(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let v: Value = serde_json::from_slice(
                &axum::body::to_bytes(resp.into_body(), usize::MAX)
                    .await
                    .unwrap(),
            )
            .unwrap();
            v["accessToken"].as_str().unwrap().to_string()
        }
    };

    let member2_tok = login("member2").await;
    let viewer_tok = login("viewer1").await;
    (dir, app, admin_tok, member2_tok, viewer_tok)
}

fn build_synthetic_pdf(pages_text: &[&str]) -> Vec<u8> {
    let mut doc = Document::with_version("1.5");
    let pages_id = doc.new_object_id();
    let font_id = doc.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type1",
        "BaseFont" => "Helvetica",
    });
    let resources_id = doc.add_object(dictionary! {
        "Font" => dictionary! {
            "F1" => font_id,
        }
    });

    let mut page_ids = Vec::new();
    for text in pages_text {
        let content = Content {
            operations: vec![
                Operation::new("BT", vec![]),
                Operation::new("Tf", vec!["F1".into(), 12.into()]),
                Operation::new("Td", vec![50.into(), 720.into()]),
                Operation::new("Tj", vec![Object::string_literal(*text)]),
                Operation::new("ET", vec![]),
            ],
        };
        let content_id = doc.add_object(Stream::new(dictionary! {}, content.encode().unwrap()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => content_id,
            "Resources" => resources_id,
            "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
        });
        page_ids.push(page_id.into());
    }

    let pages = dictionary! {
        "Type" => "Pages",
        "Kids" => page_ids,
        "Count" => pages_text.len() as i64,
    };
    doc.objects.insert(pages_id, Object::Dictionary(pages));
    let catalog_id = doc.add_object(dictionary! {
        "Type" => "Catalog",
        "Pages" => pages_id,
    });
    doc.trailer.set("Root", catalog_id);
    let mut out = Vec::new();
    doc.save_to(&mut out).unwrap();
    out
}

fn make_zip_bytes(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut buf = Cursor::new(Vec::new());
    {
        let mut zw = ZipWriter::new(&mut buf);
        let opts = SimpleFileOptions::default();
        for (name, data) in entries {
            zw.start_file(*name, opts).unwrap();
            zw.write_all(data).unwrap();
        }
        zw.finish().unwrap();
    }
    buf.into_inner()
}

#[tokio::test]
async fn cas_storage_deduplication_traversal_guards_and_streaming_zip() {
    let dir = tempfile::tempdir().unwrap();
    let store = LocalBlobStore::new(dir.path()).unwrap();

    let payload = b"Axiom CAS deterministic payload 123";
    let b1 = store.put_bytes(payload, "PDF").await.unwrap();
    let b2 = store.put_bytes(payload, ".pdf").await.unwrap();
    assert_eq!(b1.sha256, b2.sha256);
    assert_eq!(b1.storage_key, b2.storage_key);
    assert!(b1.storage_key.ends_with(".pdf"));
    assert!(store.exists(&b1.storage_key).await.unwrap());
    assert_eq!(store.get_bytes(&b1.storage_key).await.unwrap(), payload);

    // Path traversal & invalid SHA rejections
    assert!(store.get_bytes("../../etc/passwd").await.is_err());
    assert!(store.get_bytes("aa/bb/not_a_sha.pdf").await.is_err());
    assert!(store.exists("../outside.bin").await.is_err());

    // Streaming ZIP with colliding names and hostile Zip-Slip name
    let p_other = store.put_bytes(b"Second file content", "txt").await.unwrap();
    let stream = store
        .stream_zip(vec![
            ZipBlobEntry {
                storage_key: b1.storage_key.clone(),
                filename: "report.pdf".to_string(),
            },
            ZipBlobEntry {
                storage_key: b1.storage_key.clone(),
                filename: "report.pdf".to_string(),
            },
            ZipBlobEntry {
                storage_key: p_other.storage_key.clone(),
                filename: "../../evil.txt".to_string(),
            },
        ])
        .await
        .unwrap();

    use futures_util::StreamExt;
    let mut zip_bytes = Vec::new();
    let mut pinned = stream;
    while let Some(chunk) = pinned.next().await {
        zip_bytes.extend_from_slice(&chunk.unwrap());
    }

    let mut archive = ZipArchive::new(Cursor::new(zip_bytes)).unwrap();
    let mut names = Vec::new();
    for i in 0..archive.len() {
        let f = archive.by_index(i).unwrap();
        names.push(f.name().to_string());
    }
    assert_eq!(names, vec!["report.pdf", "report_2.pdf", "evil.txt"]);

    store.delete(&p_other.storage_key).await.unwrap();
    assert!(!store.exists(&p_other.storage_key).await.unwrap());
}

#[tokio::test]
async fn attachments_api_ownership_signed_urls_rotation_and_storage_integrity() {
    let (dir, app, admin_tok, member2_tok, viewer_tok) = setup_app_and_users().await;

    let pdf_bytes = build_synthetic_pdf(&["Axiom Invoice Page 1", "Axiom Contract Page 2"]);
    let store = LocalBlobStore::new(dir.path()).unwrap();
    let blob = store.put_bytes(&pdf_bytes, "pdf").await.unwrap();

    // Seed an email + attachment owned by admin
    let db = axiom_server::db::DbPool::new(dir.path().join("sqlite.db")).unwrap();
    ensure_cas_blob_row(&db, &blob, "application/pdf", Some(2), "completed")
        .await
        .unwrap();

    let blob_sha = blob.sha256.clone();
    let blob_size = blob.byte_size as i64;
    let (admin_uid, att_id, email_id) = db
        .call(move |conn| {
            let admin_uid: String =
                conn.query_row("SELECT id FROM users WHERE username = 'admin'", [], |r| r.get(0))?;
            let ts = now_iso();
            let prov_id = "prov_test_1";
            conn.execute(
                "INSERT INTO llm_providers (id, user_id, name, provider_kind, base_url, chat_model, is_default, created_at, updated_at)
                 VALUES (?1, ?2, 'Test', 'ollama', 'http://localhost:11434', 'qwen2.5:14b', 1, ?3, ?3)",
                params![prov_id, admin_uid, ts],
            )?;
            let acct_id = "acct_test_1";
            conn.execute(
                "INSERT INTO email_accounts (id, user_id, provider_type, email_address, display_name, credentials_enc, created_at, updated_at)
                 VALUES (?1, ?2, 'imap', 'admin@example.com', 'Admin', 'enc', ?3, ?3)",
                params![acct_id, admin_uid, ts],
            )?;
            let thread_id = "thr_test_1";
            conn.execute(
                "INSERT INTO email_threads (id, user_id, account_id, subject, latest_received_at, updated_at)
                 VALUES (?1, ?2, ?3, 'Invoice PDF', ?4, ?4)",
                params![thread_id, admin_uid, acct_id, ts],
            )?;
            let email_id = "eml_test_1";
            conn.execute(
                "INSERT INTO emails (id, user_id, account_id, thread_id, provider_message_id, from_address, subject, received_at, has_attachments, created_at)
                 VALUES (?1, ?2, ?3, ?4, 'msg-1', 'vendor@example.com', 'Invoice PDF', ?5, 1, ?5)",
                params![email_id, admin_uid, acct_id, thread_id, ts],
            )?;
            let att_id = "att_test_1";
            conn.execute(
                "INSERT INTO email_attachments (id, email_id, user_id, sha256, original_filename, mime_type, byte_size, created_at)
                 VALUES (?1, ?2, ?3, ?4, 'invoice.pdf', 'application/pdf', ?5, ?6)",
                params![att_id, email_id, admin_uid, blob_sha, blob_size, ts],
            )?;
            Ok((admin_uid, att_id.to_string(), email_id.to_string()))
        })
        .await
        .unwrap();
    let _ = admin_uid;

    // 1. Storage integrity must report "ok" with 0 missing/orphan blobs
    let integ_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/audit/storage-integrity")
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(integ_resp.status(), StatusCode::OK);
    let integ: Value = serde_json::from_slice(
        &axum::body::to_bytes(integ_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(integ["status"], "ok");
    assert_eq!(integ["missingBlobFiles"], 0);
    assert_eq!(integ["orphanDiskFiles"], 0);

    // 2. Cross-user isolation: member2 gets 404 on admin's sha256 and email download
    let m2_meta = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/attachments/{}", blob.sha256))
                .header(header::AUTHORIZATION, format!("Bearer {member2_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(m2_meta.status(), StatusCode::NOT_FOUND);

    let m2_dl = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/emails/{email_id}/attachments/{att_id}/download"))
                .header(header::AUTHORIZATION, format!("Bearer {member2_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(m2_dl.status(), StatusCode::NOT_FOUND);

    // 3. Invalid SHA-256 rejected with 400
    let bad_sha = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/attachments/not-a-valid-sha")
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_sha.status(), StatusCode::BAD_REQUEST);

    // 4. Signed URL generation + download + tampered signature rejection
    let signed_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/attachments/{}/signed-url", blob.sha256))
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(signed_resp.status(), StatusCode::OK);
    let signed_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(signed_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let dl_url = signed_val["url"].as_str().unwrap();
    let dl_resp = app
        .clone()
        .oneshot(Request::builder().uri(dl_url).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(dl_resp.status(), StatusCode::OK);
    assert_eq!(
        dl_resp.headers().get(header::X_CONTENT_TYPE_OPTIONS).unwrap(),
        "nosniff"
    );
    let dl_bytes = axum::body::to_bytes(dl_resp.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(dl_bytes.as_ref(), pdf_bytes.as_slice());

    let tampered_url = dl_url.replace("&sig=", "&sig=ff");
    let tampered_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(tampered_url)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(tampered_resp.status(), StatusCode::FORBIDDEN);

    // 5. Email single download + download-all ZIP
    let zip_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/emails/{email_id}/attachments/download-all"))
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(zip_resp.status(), StatusCode::OK);
    assert_eq!(zip_resp.headers().get(header::CONTENT_TYPE).unwrap(), "application/zip");
    let zip_data = axum::body::to_bytes(zip_resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let mut zarch = ZipArchive::new(Cursor::new(zip_data)).unwrap();
    assert_eq!(zarch.len(), 1);
    assert_eq!(zarch.by_index(0).unwrap().name(), "invoice.pdf");

    // 6. PDF thumbnail rendering via hayro
    let pages_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/attachments/{}/pages?start=1&end=2", blob.sha256))
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(pages_resp.status(), StatusCode::OK);
    let pages_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(pages_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(pages_val["pageCount"], 2);
    let first_b64 = pages_val["pages"][0]["imageBase64"]
        .as_str()
        .unwrap()
        .strip_prefix("data:image/png;base64,")
        .unwrap();
    let decoded_png = B64.decode(first_b64).unwrap();
    assert_eq!(&decoded_png[..8], b"\x89PNG\r\n\x1a\n");

    // 7. Viewer forbidden on write endpoints
    let viewer_edit = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(format!("/api/attachments/{}/text", blob.sha256))
                .header(header::AUTHORIZATION, format!("Bearer {viewer_tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"editedText":"hack"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(viewer_edit.status(), StatusCode::FORBIDDEN);

    // 8. Lossless PDF rotation creates new CAS blob + updates lineage
    let rot_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/attachments/{}/rotate", blob.sha256))
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "rotations": { "1": 90 },
                        "reOcr": true
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(rot_resp.status(), StatusCode::OK);
    let rot_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(rot_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(rot_val["success"], true);
    assert_eq!(rot_val["pageCount"], 2);
    assert_eq!(rot_val["appliedCount"], 1);
    assert_eq!(rot_val["ocrStatus"], "completed");
    let new_sha = rot_val["newSha256"].as_str().unwrap().to_string();
    assert_ne!(new_sha, blob.sha256);

    // Verify new PDF page 1 /Rotate == 90 and lineage pointers exist
    let new_pages_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/attachments/{new_sha}/pages"))
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(new_pages_resp.status(), StatusCode::OK);
    let np_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(new_pages_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(np_val["pages"][0]["currentPdfRotation"], 90);
    assert_eq!(np_val["pages"][1]["currentPdfRotation"], 0);

    let (superseded_by, replaces_id): (Option<String>, Option<String>) = db
        .call(move |conn| {
            let sup: Option<String> = conn.query_row(
                "SELECT superseded_by_id FROM email_attachments WHERE id = ?1",
                params![att_id],
                |r| r.get(0),
            )?;
            let rep: Option<String> = conn.query_row(
                "SELECT replaces_attachment_id FROM email_attachments WHERE sha256 = ?1",
                params![new_sha],
                |r| r.get(0),
            )?;
            Ok((sup, rep))
        })
        .await
        .unwrap();
    assert!(superseded_by.is_some());
    assert_eq!(replaces_id.as_deref(), Some("att_test_1"));
}

struct MockVisionOcr {
    calls: AtomicUsize,
}

#[async_trait::async_trait]
impl VisionOcrProvider for MockVisionOcr {
    async fn is_vision_available(&self, _user_id: Option<&str>) -> bool {
        true
    }

    async fn extract_text_from_png(
        &self,
        png_base64: &str,
        _user_id: Option<&str>,
        _priority: TaskPriority,
    ) -> anyhow::Result<Option<String>> {
        assert!(!png_base64.is_empty());
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(Some("Vision Extracted Fatura 2026 — İstanbul".to_string()))
    }
}

#[tokio::test]
async fn ocr_vision_fallback_triggers_on_non_blank_and_skips_blank_pages() {
    let ocr = OcrService::without_tesseract();
    let mock = Arc::new(MockVisionOcr {
        calls: AtomicUsize::new(0),
    });
    let vision_trait: Arc<dyn VisionOcrProvider> = mock.clone();

    // 1. Blank white PNG -> ink_density < 0.001 -> must NOT call Vision LLM
    let blank_img = RgbaImage::from_pixel(200, 200, Rgba([255, 255, 255, 255]));
    let mut blank_png = Cursor::new(Vec::new());
    blank_img.write_to(&mut blank_png, ImageFormat::Png).unwrap();

    let blank_res = ocr
        .process_single_image_bytes(blank_png.get_ref(), Some(&vision_trait), Some("u1"), TaskPriority::Normal)
        .await;
    assert_eq!(mock.calls.load(Ordering::SeqCst), 0);
    assert_eq!(blank_res.db_ocr_status(), "failed");

    // 2. Non-blank PNG with dark text/strokes -> calls Vision LLM when tesseract is absent
    let mut non_blank = RgbaImage::from_pixel(200, 200, Rgba([255, 255, 255, 255]));
    for x in 20..180 {
        for y in 40..80 {
            non_blank.put_pixel(x, y, Rgba([10, 10, 10, 255]));
        }
    }
    let mut non_blank_png = Cursor::new(Vec::new());
    non_blank
        .write_to(&mut non_blank_png, ImageFormat::Png)
        .unwrap();

    let vis_res = ocr
        .process_single_image_bytes(
            non_blank_png.get_ref(),
            Some(&vision_trait),
            Some("u1"),
            TaskPriority::High,
        )
        .await;
    assert_eq!(mock.calls.load(Ordering::SeqCst), 1);
    assert_eq!(vis_res.db_ocr_status(), "completed");
    assert!(vis_res.extracted_text.contains("Vision Extracted Fatura 2026"));
}

#[tokio::test]
async fn pure_rust_parsers_handle_office_odf_eml_msg_rtf_and_bounded_zip() {
    let ocr = OcrService::without_tesseract();
    let parser = ParserService::new(ocr);

    // 1. Digital PDF extraction
    let pdf_bytes = build_synthetic_pdf(&["Axiom Digital Report"]);
    let pdf_doc = parser
        .parse_document("report.pdf", &pdf_bytes, None, None, TaskPriority::Normal)
        .await
        .unwrap();
    assert!(pdf_doc.text.contains("Axiom Digital Report"));
    assert_eq!(pdf_doc.ocr_status, "completed");

    // 2. DOCX
    let docx_bytes = make_zip_bytes(&[(
        "word/document.xml",
        r#"<?xml version="1.0" encoding="UTF-8"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>Merhaba DOCX Sözleşme</w:t></w:r></w:p></w:body></w:document>"#.as_bytes(),
    )]);
    let docx_doc = parser
        .parse_non_pdf_bytes("contract.docx", &docx_bytes)
        .await
        .unwrap();
    assert!(docx_doc.text.contains("Merhaba DOCX Sözleşme"));

    // 3. XLSX (raw XML fallback works cleanly too)
    let xlsx_bytes = make_zip_bytes(&[
        (
            "xl/workbook.xml",
            br#"<workbook><sheets><sheet name="Budget" sheetId="1"/></sheets></workbook>"#,
        ),
        (
            "xl/sharedStrings.xml",
            br#"<sst><si><t>Kalem</t></si><si><t>Tutar</t></si></sst>"#,
        ),
        (
            "xl/worksheets/sheet1.xml",
            br#"<worksheet><sheetData><row><c t="s"><v>0</v></c><c t="s"><v>1</v></c></row><row><c t="inlineStr"><is><t>Sunucu</t></is></c><c><v>1500</v></c></row></sheetData></worksheet>"#,
        ),
    ]);
    let xlsx_doc = parser
        .parse_non_pdf_bytes("budget.xlsx", &xlsx_bytes)
        .await
        .unwrap();
    assert!(xlsx_doc.text.contains("Budget"));
    assert!(xlsx_doc.text.contains("Kalem | Tutar"));
    assert!(xlsx_doc.text.contains("Sunucu | 1500"));

    // 4. ODS
    let ods_bytes = make_zip_bytes(&[(
        "content.xml",
        r#"<office:document-content><office:body><office:spreadsheet><table:table table:name="OdsSheet"><table:table-row><table:table-cell><text:p>Ürün</text:p></table:table-cell><table:table-cell><text:p>420</text:p></table:table-cell></table:table-row></table:table></office:spreadsheet></office:body></office:document-content>"#.as_bytes(),
    )]);
    let ods_doc = parser
        .parse_non_pdf_bytes("sheet.ods", &ods_bytes)
        .await
        .unwrap();
    assert!(ods_doc.text.contains("OdsSheet"));
    assert!(ods_doc.text.contains("Ürün | 420"));

    // 5. PPTX, ODT, ODP
    let pptx_bytes = make_zip_bytes(&[(
        "ppt/slides/slide1.xml",
        br#"<p:sld><p:cSld><p:spTree><p:sp><p:txBody><a:p><a:r><a:t>Q4 Roadmap Slide</a:t></a:r></a:p></p:txBody></p:sp></p:spTree></p:cSld></p:sld>"#,
    )]);
    assert!(parser
        .parse_non_pdf_bytes("deck.pptx", &pptx_bytes)
        .await
        .unwrap()
        .text
        .contains("Q4 Roadmap Slide"));

    let odt_bytes = make_zip_bytes(&[(
        "content.xml",
        r#"<office:document-content><office:body><office:text><text:h>ODT Başlık</text:h><text:p>İçerik metni.</text:p></office:text></office:body></office:document-content>"#.as_bytes(),
    )]);
    let odt_txt = parser.parse_non_pdf_bytes("doc.odt", &odt_bytes).await.unwrap().text;
    assert!(odt_txt.contains("ODT Başlık"));
    assert!(odt_txt.contains("İçerik metni."));

    let odp_bytes = make_zip_bytes(&[(
        "content.xml",
        br#"<office:document-content><office:body><office:presentation><draw:page><text:p>ODP Sunum</text:p></draw:page></office:presentation></office:body></office:document-content>"#,
    )]);
    assert!(parser
        .parse_non_pdf_bytes("pres.odp", &odp_bytes)
        .await
        .unwrap()
        .text
        .contains("ODP Sunum"));

    // 6. EML with Turkish UTF-8 + nested attachment
    let eml_raw = b"From: Ali <ali@example.com>\r\nTo: Veli <veli@example.com>\r\nSubject: =?UTF-8?B?xLBzdGFuYnVsIFJhcG9ydQ==?=\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"B1\"\r\n\r\n--B1\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nMerhaba T\xC3\xBCrkiye!\r\n--B1\r\nContent-Type: text/plain; name=\"not.txt\"\r\nContent-Disposition: attachment; filename=\"not.txt\"\r\n\r\nEk dosya i\xC3\xA7eri\xC4\x9Fi\r\n--B1--\r\n";
    let eml_txt = parser.parse_non_pdf_bytes("msg.eml", eml_raw).await.unwrap().text;
    assert!(eml_txt.contains("İstanbul Raporu"));
    assert!(eml_txt.contains("Merhaba Türkiye!"));
    assert!(eml_txt.contains("Ek dosya içeriği"));

    // 7. Synthetic OLE2 .msg via cfb with UTF-16LE subject + CP1254 Turkish body + nested attachment
    let mut msg_buf = Cursor::new(Vec::new());
    {
        let mut comp = cfb::CompoundFile::create(&mut msg_buf).unwrap();
        let subj_u16: Vec<u8> = "Teklif Özeti\0"
            .encode_utf16()
            .flat_map(|u| u.to_le_bytes())
            .collect();
        comp.create_stream("/__substg1.0_0037001F")
            .unwrap()
            .write_all(&subj_u16)
            .unwrap();
        let (body_cp1254, _, _) = encoding_rs::WINDOWS_1254.encode("Gelişme raporu hazırlandı.");
        comp.create_stream("/__substg1.0_1000001E")
            .unwrap()
            .write_all(&body_cp1254)
            .unwrap();
        comp.create_storage("/__attach_version1.0_#00000000").unwrap();
        let fname_u16: Vec<u8> = "ek.txt\0"
            .encode_utf16()
            .flat_map(|u| u.to_le_bytes())
            .collect();
        comp.create_stream("/__attach_version1.0_#00000000/__substg1.0_3707001F")
            .unwrap()
            .write_all(&fname_u16)
            .unwrap();
        comp.create_stream("/__attach_version1.0_#00000000/__substg1.0_37010102")
            .unwrap()
            .write_all(b"MSG nested attachment text")
            .unwrap();
    }
    let msg_txt = parser
        .parse_non_pdf_bytes("outlook.msg", msg_buf.get_ref())
        .await
        .unwrap()
        .text;
    assert!(msg_txt.contains("Teklif Özeti"));
    assert!(msg_txt.contains("Gelişme raporu hazırlandı."));
    assert!(msg_txt.contains("MSG nested attachment text"));

    // 8. RTF with Turkish Windows-1254 escapes \'fd (ı), \'fe (ş), \'f0 (ğ) + \u287? (ğ)
    let rtf_raw = br#"{\rtf1\ansi\ansicpg1254{\fonttbl{\f0 Arial;}}\uc1 Ka\'f0\'fdt i\'felemi \u287? tamam.\par}"#;
    let rtf_txt = parser.parse_non_pdf_bytes("note.rtf", rtf_raw).await.unwrap().text;
    assert!(rtf_txt.contains("Kağıt işlemi ğ tamam."));

    // 9. Bounded ZIP skipping __MACOSX + Zip-Slip while extracting valid nested files
    let zip_raw = make_zip_bytes(&[
        ("__MACOSX/._hidden.txt", b"junk"),
        ("../../escape.txt", b"should be skipped"),
        ("docs/nested.docx", &docx_bytes),
        ("readme.txt", b"Valid archive text"),
    ]);
    let zip_txt = parser.parse_non_pdf_bytes("bundle.zip", &zip_raw).await.unwrap().text;
    assert!(zip_txt.contains("Merhaba DOCX Sözleşme"));
    assert!(zip_txt.contains("Valid archive text"));
    assert!(!zip_txt.contains("should be skipped"));
    assert!(!zip_txt.contains("junk"));
}

#[tokio::test]
async fn regression_zip_bomb_office_odf_double_dot_filename_and_rtf_raw_bytes() {
    let ocr = OcrService::without_tesseract();
    let parser = ParserService::new(ocr);

    // 1. Office/ODF XML Zip-bomb (> 35 MiB compressed down to tiny bytes) rejected cleanly without OOM
    let bomb_len = MAX_ZIP_ENTRY_BYTES + 1024 * 1024;
    let bomb_xml = format!(
        "<w:document><w:body><w:p><w:r><w:t>BOMBPAYLOAD{}</w:t></w:r></w:p></w:body></w:document>",
        " ".repeat(bomb_len)
    );
    let bomb_docx = make_zip_bytes(&[("word/document.xml", bomb_xml.as_bytes())]);
    assert!(bomb_docx.len() < 1024 * 1024, "deflated bomb should be tiny");
    let docx_res = parser
        .parse_non_pdf_bytes("bomb.docx", &bomb_docx)
        .await
        .unwrap();
    assert!(
        !docx_res.text.contains("BOMBPAYLOAD"),
        "oversized DOCX XML entry must be dropped"
    );

    let bomb_odt = make_zip_bytes(&[("content.xml", bomb_xml.as_bytes())]);
    let odt_res = parser
        .parse_non_pdf_bytes("bomb.odt", &bomb_odt)
        .await
        .unwrap();
    assert!(
        !odt_res.text.contains("BOMBPAYLOAD"),
        "oversized ODT content.xml must be dropped"
    );

    // 2. Benign filename containing ".." (`invoice..2026.pdf`) inside ZIP must NOT be skipped,
    //    while path-segment traversal (`../../secret.txt`) IS skipped.
    let valid_pdf = build_synthetic_pdf(&["Double Dot Filename Invoice 2026"]);
    let zip_bytes = make_zip_bytes(&[
        ("invoice..2026.pdf", &valid_pdf),
        ("../../secret.txt", b"TOP_SECRET_TRAVERSAL"),
    ]);
    let zip_res = parser
        .parse_non_pdf_bytes("docs.zip", &zip_bytes)
        .await
        .unwrap();
    assert!(zip_res.text.contains("Double Dot Filename Invoice 2026"));
    assert!(!zip_res.text.contains("TOP_SECRET_TRAVERSAL"));

    // 3. RTF raw non-ASCII UTF-8 and CP1254 bytes alongside \'hh and \uN escapes
    let rtf_utf8 = "{\\rtf1\\ansi Merhaba Dünya — İstanbul \\'fe\\'fd}".as_bytes();
    let parsed_utf8 = parse_rtf_bytes(rtf_utf8);
    assert!(parsed_utf8.contains("Merhaba Dünya — İstanbul şı"));

    let mut rtf_cp1254 = br#"{\rtf1\ansi\ansicpg1254 "#.to_vec();
    let (cp_bytes, _, _) = encoding_rs::WINDOWS_1254.encode("Gelişme raporu");
    rtf_cp1254.extend_from_slice(&cp_bytes);
    rtf_cp1254.extend_from_slice(br#" \'f0\u287?}"#);
    let parsed_cp = parse_rtf_bytes(&rtf_cp1254);
    assert!(parsed_cp.contains("Gelişme raporu ğğ"));
}

#[tokio::test]
async fn regression_trim_image_margins_preserves_pure_black_ink_with_gray_regions() {
    use image::GenericImageView;

    let mut img = RgbaImage::from_pixel(400, 400, Rgba([255, 255, 255, 255]));
    // Light-gray box in top-left
    for x in 30..100 {
        for y in 30..100 {
            img.put_pixel(x, y, Rgba([180, 180, 180, 255]));
        }
    }
    // Pure-black text/ink in bottom-right
    for x in 200..350 {
        for y in 200..350 {
            img.put_pixel(x, y, Rgba([0, 0, 0, 255]));
        }
    }

    let mut png_in = Cursor::new(Vec::new());
    img.write_to(&mut png_in, ImageFormat::Png).unwrap();

    let trimmed = trim_image_margins(png_in.get_ref());
    let decoded = image::load_from_memory(&trimmed).unwrap();
    let (tw, th) = decoded.dimensions();
    assert!(tw >= 300 && th >= 300, "unexpected crop dims: ({tw}, {th})");
    let has_pure_black = decoded
        .to_rgba8()
        .pixels()
        .any(|p| p.0[0] <= 15 && p.0[1] <= 15 && p.0[2] <= 15 && p.0[3] > 50);
    assert!(has_pure_black, "pure-black ink must be preserved after trimming");
}

#[tokio::test]
async fn regression_selective_rotate_with_missing_extracted_text_preserves_unrotated_pages() {
    let (dir, app, admin_tok, _m2, _v) = setup_app_and_users().await;

    let pdf_bytes = build_synthetic_pdf(&[
        "Unrotated Page 1 Digital Text Preserved?",
        "Page 2 Digital Text Being Rotated Today",
    ]);
    let store = LocalBlobStore::new(dir.path()).unwrap();
    let blob = store.put_bytes(&pdf_bytes, "pdf").await.unwrap();
    let db = axiom_server::db::DbPool::new(dir.path().join("sqlite.db")).unwrap();
    // Explicitly insert cas_blobs with extracted_text = NULL and ocr_status = 'pending'
    ensure_cas_blob_row(&db, &blob, "application/pdf", Some(2), "pending")
        .await
        .unwrap();

    let blob_sha = blob.sha256.clone();
    let blob_size = blob.byte_size as i64;
    db.call(move |conn| {
        let admin_uid: String =
            conn.query_row("SELECT id FROM users WHERE username = 'admin'", [], |r| r.get(0))?;
        let ts = now_iso();
        conn.execute(
            "INSERT INTO email_accounts (id, user_id, provider_type, email_address, display_name, credentials_enc, created_at, updated_at)
             VALUES ('acct_rot_null', ?1, 'imap', 'a@ex.com', 'A', 'enc', ?2, ?2)",
            params![admin_uid, ts],
        )?;
        conn.execute(
            "INSERT INTO email_threads (id, user_id, account_id, subject, latest_received_at, updated_at)
             VALUES ('thr_rot_null', ?1, 'acct_rot_null', 'Rotate Null Test', ?2, ?2)",
            params![admin_uid, ts],
        )?;
        conn.execute(
            "INSERT INTO emails (id, user_id, account_id, thread_id, provider_message_id, from_address, subject, received_at, has_attachments, created_at)
             VALUES ('eml_rot_null', ?1, 'acct_rot_null', 'thr_rot_null', 'msg-rot-null', 'v@ex.com', 'Rotate Null Test', ?2, 1, ?2)",
            params![admin_uid, ts],
        )?;
        conn.execute(
            "INSERT INTO email_attachments (id, email_id, user_id, sha256, original_filename, mime_type, byte_size, created_at)
             VALUES ('att_rot_null', 'eml_rot_null', ?1, ?2, 'doc.pdf', 'application/pdf', ?3, ?4)",
            params![admin_uid, blob_sha, blob_size, ts],
        )?;
        Ok(())
    })
    .await
    .unwrap();

    let rot_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/attachments/{}/rotate", blob.sha256))
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "rotations": { "2": 90 },
                        "reOcr": true
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(rot_resp.status(), StatusCode::OK);
    let rot_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(rot_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let new_sha = rot_val["newSha256"].as_str().unwrap().to_string();

    let text_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/attachments/{new_sha}/text"))
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(text_resp.status(), StatusCode::OK);
    let text_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(text_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let extracted = text_val["text"].as_str().unwrap();
    assert!(
        extracted.contains("Unrotated Page 1 Digital Text Preserved?"),
        "Unrotated Page 1 digital text was lost: {extracted}"
    );
    assert!(
        !extracted.contains("Page 1 (Blank / No text detected)"),
        "Unrotated Page 1 was falsely marked Blank: {extracted}"
    );
    assert!(extracted.contains("Page 2 Digital Text Being Rotated Today"));
}

#[tokio::test]
async fn regression_multiframe_tiff_ocr_pipeline() {
    let mut tiff_buf = Cursor::new(Vec::new());
    {
        let mut enc = tiff::encoder::TiffEncoder::new(&mut tiff_buf).unwrap();
        // Frame 1: non-blank dark RGB rectangle
        let mut f1 = vec![255u8; 120 * 120 * 3];
        for y in 20..100 {
            for x in 20..100 {
                let idx = (y * 120 + x) * 3;
                f1[idx] = 10;
                f1[idx + 1] = 10;
                f1[idx + 2] = 10;
            }
        }
        enc.write_image::<tiff::encoder::colortype::RGB8>(120, 120, &f1)
            .unwrap();

        // Frame 2: blank white RGB
        let f2 = vec![255u8; 120 * 120 * 3];
        enc.write_image::<tiff::encoder::colortype::RGB8>(120, 120, &f2)
            .unwrap();

        // Frame 3: non-blank dark Gray8
        let mut f3 = vec![255u8; 120 * 120];
        for y in 30..90 {
            for x in 30..90 {
                f3[y * 120 + x] = 0;
            }
        }
        enc.write_image::<tiff::encoder::colortype::Gray8>(120, 120, &f3)
            .unwrap();
    }

    let ocr = OcrService::without_tesseract();
    let parser = ParserService::new(ocr);
    let mock = Arc::new(MockVisionOcr {
        calls: AtomicUsize::new(0),
    });
    let vision: Arc<dyn VisionOcrProvider> = mock.clone();

    let doc = parser
        .parse_document(
            "scan_multipage.tiff",
            tiff_buf.get_ref(),
            Some(&vision),
            Some("u1"),
            TaskPriority::Normal,
        )
        .await
        .unwrap();

    assert_eq!(doc.page_count, 3);
    assert_eq!(doc.ocr_status, "completed");
    assert_eq!(mock.calls.load(Ordering::SeqCst), 2);
    assert!(doc.text.contains("--- Page 1 (OCR) ---"));
    assert!(doc.text.contains("--- Page 2 (Blank / No text detected) ---"));
    assert!(doc.text.contains("--- Page 3 (OCR) ---"));
}

#[tokio::test]
async fn regression_unspoofed_xlsx_ods_and_cumulative_docx_zip_bombs_rejected() {
    let ocr = OcrService::without_tesseract();
    let parser = ParserService::new(ocr);

    // 1. Valid normal OOXML .xlsx (opened by calamine) extracts 100% of text
    let valid_xlsx = make_zip_bytes(&[
        (
            "[Content_Types].xml",
            br#"<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/><Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/><Override PartName="/xl/sharedStrings.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sharedStrings+xml"/></Types>"#,
        ),
        (
            "_rels/.rels",
            br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/></Relationships>"#,
        ),
        (
            "xl/workbook.xml",
            br#"<?xml version="1.0" encoding="UTF-8"?><workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="Summary" sheetId="1" r:id="rId1"/></sheets></workbook>"#,
        ),
        (
            "xl/_rels/workbook.xml.rels",
            br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/><Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/sharedStrings" Target="sharedStrings.xml"/></Relationships>"#,
        ),
        (
            "xl/sharedStrings.xml",
            br#"<?xml version="1.0" encoding="UTF-8"?><sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" count="1" uniqueCount="1"><si><t>VALID_XLSX_CALAMINE_OK</t></si></sst>"#,
        ),
        (
            "xl/worksheets/sheet1.xml",
            br#"<?xml version="1.0" encoding="UTF-8"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData><row r="1"><c r="A1" t="s"><v>0</v></c></row></sheetData></worksheet>"#,
        ),
    ]);
    assert!(validate_zip_container_bounds(&valid_xlsx));
    let valid_xlsx_res = parser
        .parse_non_pdf_bytes("valid_calamine.xlsx", &valid_xlsx)
        .await
        .unwrap();
    assert!(valid_xlsx_res.text.contains("VALID_XLSX_CALAMINE_OK"));

    // 2. Unspoofed valid .xlsx Zip bomb (40 MiB deflated xl/sharedStrings.xml, normal headers)
    let bomb_40m_len = 40 * 1024 * 1024;
    let mut xlsx_bomb_ss = String::with_capacity(bomb_40m_len + 256);
    xlsx_bomb_ss.push_str(r#"<?xml version="1.0" encoding="UTF-8"?><sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" count="1" uniqueCount="1"><si><t>XLSX_CALAMINE_BOMB_OK"#);
    for _ in 0..bomb_40m_len {
        xlsx_bomb_ss.push(' ');
    }
    xlsx_bomb_ss.push_str("</t></si></sst>");

    let bomb_xlsx = make_zip_bytes(&[
        (
            "[Content_Types].xml",
            br#"<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/><Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/><Override PartName="/xl/sharedStrings.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sharedStrings+xml"/></Types>"#,
        ),
        (
            "_rels/.rels",
            br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/></Relationships>"#,
        ),
        (
            "xl/workbook.xml",
            br#"<?xml version="1.0" encoding="UTF-8"?><workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="Sheet1" sheetId="1" r:id="rId1"/></sheets></workbook>"#,
        ),
        (
            "xl/_rels/workbook.xml.rels",
            br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/><Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/sharedStrings" Target="sharedStrings.xml"/></Relationships>"#,
        ),
        ("xl/sharedStrings.xml", xlsx_bomb_ss.as_bytes()),
        (
            "xl/worksheets/sheet1.xml",
            br#"<?xml version="1.0" encoding="UTF-8"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData><row r="1"><c r="A1" t="s"><v>0</v></c></row></sheetData></worksheet>"#,
        ),
    ]);
    drop(xlsx_bomb_ss);
    assert!(bomb_xlsx.len() < 1024 * 1024, "compressed xlsx bomb should be small");
    assert!(!validate_zip_container_bounds(&bomb_xlsx));
    assert!(parse_excel_bytes(&bomb_xlsx).is_empty());
    let xlsx_bomb_doc = parser
        .parse_non_pdf_bytes("unspoofed_bomb.xlsx", &bomb_xlsx)
        .await
        .unwrap();
    assert!(
        xlsx_bomb_doc.text.is_empty(),
        "unspoofed 40 MiB .xlsx bomb must be rejected cleanly"
    );

    // 3. Unspoofed valid .ods Zip bomb (40 MiB deflated content.xml, normal headers)
    let mut ods_bomb_xml = String::with_capacity(bomb_40m_len + 512);
    ods_bomb_xml.push_str(
        r#"<?xml version="1.0" encoding="UTF-8"?><office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0" office:version="1.2"><office:body><office:spreadsheet><table:table table:name="Sheet1"><table:table-row><table:table-cell office:value-type="string"><text:p>ODS_CALAMINE_BOMB_OK"#,
    );
    for _ in 0..bomb_40m_len {
        ods_bomb_xml.push(' ');
    }
    ods_bomb_xml.push_str(
        "</text:p></table:table-cell></table:table-row></table:table></office:spreadsheet></office:body></office:document-content>",
    );

    let bomb_ods = make_zip_bytes(&[
        ("mimetype", b"application/vnd.oasis.opendocument.spreadsheet"),
        (
            "META-INF/manifest.xml",
            br#"<?xml version="1.0" encoding="UTF-8"?><manifest:manifest xmlns:manifest="urn:oasis:names:tc:opendocument:xmlns:manifest:1.0"><manifest:file-entry manifest:full-path="/" manifest:media-type="application/vnd.oasis.opendocument.spreadsheet"/><manifest:file-entry manifest:full-path="content.xml" manifest:media-type="text/xml"/></manifest:manifest>"#,
        ),
        ("content.xml", ods_bomb_xml.as_bytes()),
    ]);
    drop(ods_bomb_xml);
    assert!(bomb_ods.len() < 1024 * 1024, "compressed ods bomb should be small");
    assert!(!validate_zip_container_bounds(&bomb_ods));
    assert!(parse_ods_bytes(&bomb_ods).is_empty());
    let ods_bomb_doc = parser
        .parse_non_pdf_bytes("unspoofed_bomb.ods", &bomb_ods)
        .await
        .unwrap();
    assert!(
        ods_bomb_doc.text.is_empty(),
        "unspoofed 40 MiB .ods bomb must be rejected cleanly"
    );

    // 4. Cumulative multi-entry .docx Zip bomb (4 x 30 MiB = 120 MiB > MAX_ZIP_TOTAL_BYTES)
    let chunk_30m_len = 30 * 1024 * 1024;
    let mut part_30m = String::with_capacity(chunk_30m_len + 256);
    part_30m.push_str(
        r#"<?xml version="1.0" encoding="UTF-8"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>CUMULATIVE_DOCX_BOMB"#,
    );
    for _ in 0..chunk_30m_len {
        part_30m.push(' ');
    }
    part_30m.push_str("</w:t></w:r></w:p></w:body></w:document>");

    let part_bytes = part_30m.as_bytes();
    let cumulative_docx = make_zip_bytes(&[
        ("word/document.xml", part_bytes),
        ("word/header1.xml", part_bytes),
        ("word/header2.xml", part_bytes),
        ("word/footer1.xml", part_bytes),
    ]);
    drop(part_30m);
    assert!(!validate_zip_container_bounds(&cumulative_docx));
    assert!(parse_docx_xml_text(&cumulative_docx).is_empty());
    let docx_bomb_doc = parser
        .parse_non_pdf_bytes("cumulative_bomb.docx", &cumulative_docx)
        .await
        .unwrap();
    assert!(
        docx_bomb_doc.text.is_empty(),
        "cumulative 120 MiB .docx bomb must be rejected cleanly"
    );

    // 5. Unspoofed .xlsx bomb inside xl/worksheets/sheet1.xml (40 MiB) also rejected cleanly
    let mut sheet_bomb_xml = String::with_capacity(bomb_40m_len + 256);
    sheet_bomb_xml.push_str(
        r#"<?xml version="1.0" encoding="UTF-8"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>SHEET_BOMB"#,
    );
    for _ in 0..bomb_40m_len {
        sheet_bomb_xml.push(' ');
    }
    sheet_bomb_xml.push_str("</t></is></c></row></sheetData></worksheet>");
    let bomb_sheet_xlsx = make_zip_bytes(&[
        (
            "[Content_Types].xml",
            br#"<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/><Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/></Types>"#,
        ),
        (
            "_rels/.rels",
            br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/></Relationships>"#,
        ),
        (
            "xl/workbook.xml",
            br#"<?xml version="1.0" encoding="UTF-8"?><workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="Sheet1" sheetId="1" r:id="rId1"/></sheets></workbook>"#,
        ),
        (
            "xl/_rels/workbook.xml.rels",
            br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/></Relationships>"#,
        ),
        ("xl/worksheets/sheet1.xml", sheet_bomb_xml.as_bytes()),
    ]);
    drop(sheet_bomb_xml);
    assert!(!validate_zip_container_bounds(&bomb_sheet_xlsx));
    assert!(parse_excel_bytes(&bomb_sheet_xlsx).is_empty());

    // 6. Non-PK binary bytes (e.g. OLE2 .xls magic) bypass ZIP pre-check cleanly without panic
    let fake_ole2_xls = b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1not_a_complete_ole2_workbook";
    assert!(!validate_zip_container_bounds(fake_ole2_xls));
    assert!(parse_excel_bytes(fake_ole2_xls).is_empty());
}

fn with_preamble(prefix: &[u8], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(prefix.len() + payload.len());
    out.extend_from_slice(prefix);
    out.extend_from_slice(payload);
    out
}

fn make_non_blank_png_bytes() -> Vec<u8> {
    let mut img = RgbaImage::from_pixel(64, 64, Rgba([255, 255, 255, 255]));
    for y in 12..52 {
        for x in 12..52 {
            img.put_pixel(x, y, Rgba([10, 10, 10, 255]));
        }
    }
    let mut png_buf = Cursor::new(Vec::new());
    img.write_to(&mut png_buf, ImageFormat::Png).unwrap();
    png_buf.into_inner()
}

#[tokio::test]
async fn regression_preamble_polyglot_zip_bombs_rejected_with_zero_vision_calls() {
    let ocr = OcrService::without_tesseract();
    let parser = ParserService::new(ocr);
    let mock = Arc::new(MockVisionOcr {
        calls: AtomicUsize::new(0),
    });
    let vision: Arc<dyn VisionOcrProvider> = mock.clone();

    let bomb_40m_len = 40 * 1024 * 1024;
    let chunk_30m_len = 30 * 1024 * 1024;
    let padding_30m = " ".repeat(chunk_30m_len);
    let padding_40m = " ".repeat(bomb_40m_len);
    let non_blank_png = make_non_blank_png_bytes();

    // 1. 40 MiB .xlsx bomb
    let xlsx_ss = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" count="1" uniqueCount="1"><si><t>POLY_XLSX_BOMB{padding_40m}</t></si></sst>"#
    );
    let bomb_xlsx = make_zip_bytes(&[
        (
            "[Content_Types].xml",
            br#"<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/><Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/><Override PartName="/xl/sharedStrings.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sharedStrings+xml"/></Types>"#,
        ),
        (
            "_rels/.rels",
            br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/></Relationships>"#,
        ),
        (
            "xl/workbook.xml",
            br#"<?xml version="1.0" encoding="UTF-8"?><workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="Sheet1" sheetId="1" r:id="rId1"/></sheets></workbook>"#,
        ),
        (
            "xl/_rels/workbook.xml.rels",
            br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/><Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/sharedStrings" Target="sharedStrings.xml"/></Relationships>"#,
        ),
        ("xl/sharedStrings.xml", xlsx_ss.as_bytes()),
        (
            "xl/worksheets/sheet1.xml",
            br#"<?xml version="1.0" encoding="UTF-8"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData><row r="1"><c r="A1" t="s"><v>0</v></c></row></sheetData></worksheet>"#,
        ),
    ]);
    drop(xlsx_ss);

    // 2. 40 MiB .ods bomb
    let ods_xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0" office:version="1.2"><office:body><office:spreadsheet><table:table table:name="Sheet1"><table:table-row><table:table-cell office:value-type="string"><text:p>POLY_ODS_BOMB{padding_40m}</text:p></table:table-cell></table:table-row></table:table></office:spreadsheet></office:body></office:document-content>"#
    );
    let bomb_ods = make_zip_bytes(&[
        ("mimetype", b"application/vnd.oasis.opendocument.spreadsheet"),
        ("content.xml", ods_xml.as_bytes()),
    ]);
    drop(ods_xml);

    // 3. 40 MiB .odt bomb
    let odt_xml = format!(
        r#"<office:document-content><office:body><office:text><text:p>POLY_ODT_BOMB{padding_40m}</text:p></office:text></office:body></office:document-content>"#
    );
    let bomb_odt = make_zip_bytes(&[("content.xml", odt_xml.as_bytes())]);
    drop(odt_xml);
    drop(padding_40m);

    // 4. Cumulative 4 x 30 MiB .docx XML bomb
    let docx_xml_part = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>POLY_DOCX_XML_BOMB{padding_30m}</w:t></w:r></w:p></w:body></w:document>"#
    );
    let bomb_docx_xml = make_zip_bytes(&[
        ("word/document.xml", docx_xml_part.as_bytes()),
        ("word/header1.xml", docx_xml_part.as_bytes()),
        ("word/header2.xml", docx_xml_part.as_bytes()),
        ("word/footer1.xml", docx_xml_part.as_bytes()),
    ]);
    drop(docx_xml_part);

    // 5. .docx media bomb (tiny XML < 50 chars + PNG + 4 x 30 MiB word/media/*)
    let tiny_docx_xml = br#"<?xml version="1.0" encoding="UTF-8"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>tiny</w:t></w:r></w:p></w:body></w:document>"#;
    let bomb_docx_media = make_zip_bytes(&[
        ("word/document.xml", tiny_docx_xml),
        ("word/media/img0.png", &non_blank_png),
        ("word/media/blob1.bin", padding_30m.as_bytes()),
        ("word/media/blob2.bin", padding_30m.as_bytes()),
        ("word/media/blob3.bin", padding_30m.as_bytes()),
        ("word/media/blob4.bin", padding_30m.as_bytes()),
    ]);

    // 6. Cumulative 4 x 30 MiB .pptx slides bomb
    let pptx_slide_part = format!(
        r#"<p:sld xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><p:cSld><p:spTree><p:sp><p:txBody><a:p><a:r><a:t>POLY_PPTX_XML_BOMB{padding_30m}</a:t></a:r></a:p></p:txBody></p:sp></p:spTree></p:cSld></p:sld>"#
    );
    let bomb_pptx_slides = make_zip_bytes(&[
        ("ppt/slides/slide1.xml", pptx_slide_part.as_bytes()),
        ("ppt/slides/slide2.xml", pptx_slide_part.as_bytes()),
        ("ppt/slides/slide3.xml", pptx_slide_part.as_bytes()),
        ("ppt/slides/slide4.xml", pptx_slide_part.as_bytes()),
    ]);
    drop(pptx_slide_part);

    // 7. .pptx media bomb (tiny slide < 50 chars + PNG + 4 x 30 MiB ppt/media/*)
    let tiny_pptx_slide = br#"<p:sld xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><p:cSld><p:spTree><p:sp><p:txBody><a:p><a:r><a:t>tiny</a:t></a:r></a:p></p:txBody></p:sp></p:spTree></p:cSld></p:sld>"#;
    let bomb_pptx_media = make_zip_bytes(&[
        ("ppt/slides/slide1.xml", tiny_pptx_slide),
        ("ppt/media/img0.png", &non_blank_png),
        ("ppt/media/blob1.bin", padding_30m.as_bytes()),
        ("ppt/media/blob2.bin", padding_30m.as_bytes()),
        ("ppt/media/blob3.bin", padding_30m.as_bytes()),
        ("ppt/media/blob4.bin", padding_30m.as_bytes()),
    ]);
    drop(padding_30m);

    let prefixes: [&[u8]; 2] = [
        b"GARBAGE_PREFIX__",
        b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1",
    ];

    for prefix in prefixes {
        let p_xlsx = with_preamble(prefix, &bomb_xlsx);
        assert!(parse_excel_bytes(&p_xlsx).is_empty());
        assert!(ParserService::parse_buffer_sync_office("bomb.xlsx", &p_xlsx)
            .unwrap()
            .is_empty());
        assert!(parser
            .parse_document("bomb.xlsx", &p_xlsx, Some(&vision), Some("u1"), TaskPriority::Normal)
            .await
            .unwrap()
            .text
            .is_empty());

        let p_ods = with_preamble(prefix, &bomb_ods);
        assert!(parse_ods_bytes(&p_ods).is_empty());
        assert!(parser
            .parse_document("bomb.ods", &p_ods, Some(&vision), Some("u1"), TaskPriority::Normal)
            .await
            .unwrap()
            .text
            .is_empty());

        let p_odt = with_preamble(prefix, &bomb_odt);
        assert!(parse_odf_xml_text(&p_odt, false).is_empty());
        assert!(parser
            .parse_document("bomb.odt", &p_odt, Some(&vision), Some("u1"), TaskPriority::Normal)
            .await
            .unwrap()
            .text
            .is_empty());

        let p_docx_xml = with_preamble(prefix, &bomb_docx_xml);
        assert!(parse_docx_xml_text(&p_docx_xml).is_empty());
        assert!(parser
            .parse_document(
                "bomb_xml.docx",
                &p_docx_xml,
                Some(&vision),
                Some("u1"),
                TaskPriority::Normal
            )
            .await
            .unwrap()
            .text
            .is_empty());

        let p_docx_media = with_preamble(prefix, &bomb_docx_media);
        assert!(parse_docx_xml_text(&p_docx_media).is_empty());
        assert!(parser
            .parse_document(
                "bomb_media.docx",
                &p_docx_media,
                Some(&vision),
                Some("u1"),
                TaskPriority::Normal
            )
            .await
            .unwrap()
            .text
            .is_empty());

        let p_pptx_slides = with_preamble(prefix, &bomb_pptx_slides);
        assert!(parse_pptx_xml_text(&p_pptx_slides).is_empty());
        assert!(parse_legacy_ppt_ole2(&p_pptx_slides).is_empty());
        assert!(parser
            .parse_document(
                "bomb_slides.pptx",
                &p_pptx_slides,
                Some(&vision),
                Some("u1"),
                TaskPriority::Normal
            )
            .await
            .unwrap()
            .text
            .is_empty());

        let p_pptx_media = with_preamble(prefix, &bomb_pptx_media);
        assert!(parse_pptx_xml_text(&p_pptx_media).is_empty());
        assert!(parser
            .parse_document(
                "bomb_media.pptx",
                &p_pptx_media,
                Some(&vision),
                Some("u1"),
                TaskPriority::Normal
            )
            .await
            .unwrap()
            .text
            .is_empty());
    }

    assert_eq!(
        mock.calls.load(Ordering::SeqCst),
        0,
        "preamble polyglot bombs must trigger zero Vision OCR calls"
    );
}

#[tokio::test]
async fn regression_zip_entry_count_boundary_and_cumulative_pptx_odt_bombs() {
    let ocr = OcrService::without_tesseract();
    let parser = ParserService::new(ocr);
    let mock = Arc::new(MockVisionOcr {
        calls: AtomicUsize::new(0),
    });
    let vision: Arc<dyn VisionOcrProvider> = mock.clone();

    // 1. Entry-count boundary: 512 entries accepted vs 513 entries rejected
    let build_docx_with_entries = |count: usize| -> Vec<u8> {
        let mut buf = Cursor::new(Vec::new());
        {
            let mut zw = ZipWriter::new(&mut buf);
            let opts = SimpleFileOptions::default();
            zw.start_file("word/document.xml", opts).unwrap();
            zw.write_all(
                br#"<?xml version="1.0" encoding="UTF-8"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>BOUNDARY_512_DOCX_OK</w:t></w:r></w:p></w:body></w:document>"#,
            )
            .unwrap();
            for i in 1..count {
                zw.start_file(format!("custom/item_{i}.txt"), opts).unwrap();
                zw.write_all(b"x").unwrap();
            }
            zw.finish().unwrap();
        }
        buf.into_inner()
    };

    let docx_512 = build_docx_with_entries(MAX_CONTAINER_ZIP_ENTRIES);
    assert!(validate_zip_container_bounds(&docx_512));
    assert!(parse_docx_xml_text(&docx_512).contains("BOUNDARY_512_DOCX_OK"));

    let docx_513 = build_docx_with_entries(MAX_CONTAINER_ZIP_ENTRIES + 1);
    assert!(!validate_zip_container_bounds(&docx_513));
    assert!(parse_docx_xml_text(&docx_513).is_empty());
    assert!(parser
        .parse_document(
            "too_many_entries.docx",
            &docx_513,
            Some(&vision),
            Some("u1"),
            TaskPriority::Normal
        )
        .await
        .unwrap()
        .text
        .is_empty());

    // 2. Cumulative 4 x 30 MiB .pptx and .odt bombs rejected cleanly
    let chunk_30m = " ".repeat(30 * 1024 * 1024);
    let slide_30m = format!(
        r#"<p:sld xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><p:cSld><p:spTree><p:sp><p:txBody><a:p><a:r><a:t>CUM_PPTX{chunk_30m}</a:t></a:r></a:p></p:txBody></p:sp></p:spTree></p:cSld></p:sld>"#
    );
    let cum_pptx = make_zip_bytes(&[
        ("ppt/slides/slide1.xml", slide_30m.as_bytes()),
        ("ppt/slides/slide2.xml", slide_30m.as_bytes()),
        ("ppt/slides/slide3.xml", slide_30m.as_bytes()),
        ("ppt/slides/slide4.xml", slide_30m.as_bytes()),
    ]);
    drop(slide_30m);
    assert!(!validate_zip_container_bounds(&cum_pptx));
    assert!(parse_pptx_xml_text(&cum_pptx).is_empty());
    assert!(parser
        .parse_document(
            "cum_bomb.pptx",
            &cum_pptx,
            Some(&vision),
            Some("u1"),
            TaskPriority::Normal
        )
        .await
        .unwrap()
        .text
        .is_empty());

    let odt_30m = format!(
        r#"<office:document-content><office:body><office:text><text:p>CUM_ODT{chunk_30m}</text:p></office:text></office:body></office:document-content>"#
    );
    let cum_odt = make_zip_bytes(&[
        ("content.xml", odt_30m.as_bytes()),
        ("styles.xml", chunk_30m.as_bytes()),
        ("meta.xml", chunk_30m.as_bytes()),
        ("settings.xml", chunk_30m.as_bytes()),
    ]);
    drop(odt_30m);
    drop(chunk_30m);
    assert!(!validate_zip_container_bounds(&cum_odt));
    assert!(parse_odf_xml_text(&cum_odt, false).is_empty());
    assert!(parser
        .parse_document(
            "cum_bomb.odt",
            &cum_odt,
            Some(&vision),
            Some("u1"),
            TaskPriority::Normal
        )
        .await
        .unwrap()
        .text
        .is_empty());
    assert_eq!(mock.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn regression_legitimate_ole2_ppt_and_office_odf_non_regression() {
    let ocr = OcrService::without_tesseract();
    let parser = ParserService::new(ocr);

    // 1. Construct a legitimate non-PK OLE2 CFB .ppt with a PowerPoint Document stream
    let mut ppt_stream = Vec::new();
    // Record 1: 0x0FA0 TextCharsAtom (UTF-16LE)
    let u16_bytes: Vec<u8> = "Sunum Başlığı 2026"
        .encode_utf16()
        .flat_map(|u| u.to_le_bytes())
        .collect();
    ppt_stream.extend_from_slice(&0u16.to_le_bytes()); // ver/inst
    ppt_stream.extend_from_slice(&0x0FA0u16.to_le_bytes());
    ppt_stream.extend_from_slice(&(u16_bytes.len() as u32).to_le_bytes());
    ppt_stream.extend_from_slice(&u16_bytes);

    // Record 2: 0x0FA8 TextBytesAtom (Windows-1254)
    let (cp1254_bytes, _, _) = encoding_rs::WINDOWS_1254.encode("İstanbul Teklif Özeti");
    ppt_stream.extend_from_slice(&0u16.to_le_bytes());
    ppt_stream.extend_from_slice(&0x0FA8u16.to_le_bytes());
    ppt_stream.extend_from_slice(&(cp1254_bytes.len() as u32).to_le_bytes());
    ppt_stream.extend_from_slice(&cp1254_bytes);

    let mut ppt_buf = Cursor::new(Vec::new());
    {
        let mut comp = cfb::CompoundFile::create(&mut ppt_buf).unwrap();
        comp.create_stream("/PowerPoint Document")
            .unwrap()
            .write_all(&ppt_stream)
            .unwrap();
    }
    let ppt_bytes = ppt_buf.into_inner();
    assert!(!ppt_bytes.starts_with(b"PK"));
    assert!(!validate_zip_container_bounds(&ppt_bytes));

    let via_legacy = parse_legacy_ppt_ole2(&ppt_bytes);
    assert!(via_legacy.contains("Sunum Başlığı 2026"));
    assert!(via_legacy.contains("İstanbul Teklif Özeti"));

    let via_pptx_fn = parse_pptx_xml_text(&ppt_bytes);
    assert!(via_pptx_fn.contains("Sunum Başlığı 2026"));
    assert!(via_pptx_fn.contains("İstanbul Teklif Özeti"));

    let via_doc_ppt = parser
        .parse_document("legacy.ppt", &ppt_bytes, None, None, TaskPriority::Normal)
        .await
        .unwrap();
    assert!(via_doc_ppt.text.contains("Sunum Başlığı 2026"));
    assert!(via_doc_ppt.text.contains("İstanbul Teklif Özeti"));

    let via_doc_pptx_ext = parser
        .parse_document(
            "legacy_ole2_named.pptx",
            &ppt_bytes,
            None,
            None,
            TaskPriority::Normal,
        )
        .await
        .unwrap();
    assert!(via_doc_pptx_ext.text.contains("Sunum Başlığı 2026"));
    assert!(via_doc_pptx_ext.text.contains("İstanbul Teklif Özeti"));

    // 2. Valid .docx, .pptx, .ods, .odt, .odp non-regression + embedded media Vision OCR
    let valid_ods = make_zip_bytes(&[
        ("mimetype", b"application/vnd.oasis.opendocument.spreadsheet"),
        (
            "content.xml",
            br#"<office:document-content><office:body><office:spreadsheet><table:table table:name="Rapor"><table:table-row><table:table-cell><text:p>ODS_OK_2026</text:p></table:table-cell></table:table-row></table:table></office:spreadsheet></office:body></office:document-content>"#,
        ),
    ]);
    assert!(parser
        .parse_document("ok.ods", &valid_ods, None, None, TaskPriority::Normal)
        .await
        .unwrap()
        .text
        .contains("ODS_OK_2026"));

    let valid_odt = make_zip_bytes(&[(
        "content.xml",
        br#"<office:document-content><office:body><office:text><text:p>ODT_OK_2026</text:p></office:text></office:body></office:document-content>"#,
    )]);
    assert!(parser
        .parse_document("ok.odt", &valid_odt, None, None, TaskPriority::Normal)
        .await
        .unwrap()
        .text
        .contains("ODT_OK_2026"));

    let valid_odp = make_zip_bytes(&[(
        "content.xml",
        br#"<office:document-content><office:body><office:presentation><draw:page><text:p>ODP_OK_2026</text:p></draw:page></office:presentation></office:body></office:document-content>"#,
    )]);
    let odp_text = parser
        .parse_document("ok.odp", &valid_odp, None, None, TaskPriority::Normal)
        .await
        .unwrap()
        .text;
    assert!(odp_text.contains("--- Slide 1 ---"));
    assert!(odp_text.contains("ODP_OK_2026"));

    let mock = Arc::new(MockVisionOcr {
        calls: AtomicUsize::new(0),
    });
    let vision: Arc<dyn VisionOcrProvider> = mock.clone();
    let png = make_non_blank_png_bytes();

    let valid_docx_with_media = make_zip_bytes(&[
        (
            "word/document.xml",
            br#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>Scan</w:t></w:r></w:p></w:body></w:document>"#,
        ),
        ("word/media/image1.png", &png),
    ]);
    let docx_media_doc = parser
        .parse_document(
            "scanned.docx",
            &valid_docx_with_media,
            Some(&vision),
            Some("u1"),
            TaskPriority::Normal,
        )
        .await
        .unwrap();
    assert!(docx_media_doc.text.contains("Scan"));
    assert!(docx_media_doc.text.contains("Vision Extracted Fatura 2026"));

    let valid_pptx_with_media = make_zip_bytes(&[
        (
            "ppt/slides/slide1.xml",
            br#"<p:sld xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><p:cSld><p:spTree><p:sp><p:txBody><a:p><a:r><a:t>Slide</a:t></a:r></a:p></p:txBody></p:sp></p:spTree></p:cSld></p:sld>"#,
        ),
        ("ppt/media/image1.png", &png),
    ]);
    let pptx_media_doc = parser
        .parse_document(
            "scanned.pptx",
            &valid_pptx_with_media,
            Some(&vision),
            Some("u1"),
            TaskPriority::Normal,
        )
        .await
        .unwrap();
    assert!(pptx_media_doc.text.contains("Slide"));
    assert!(pptx_media_doc.text.contains("Vision Extracted Fatura 2026"));
    assert_eq!(mock.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn attachment_text_edit_accepts_text_alias_and_rejects_empty_payload() {
    let (dir, app, admin_tok, _member2_tok, _viewer_tok) = setup_app_and_users().await;
    let pdf_bytes = build_synthetic_pdf(&["Alias Edit Test"]);
    let store = LocalBlobStore::new(dir.path()).unwrap();
    let blob = store.put_bytes(&pdf_bytes, "pdf").await.unwrap();

    let db = axiom_server::db::DbPool::new(dir.path().join("sqlite.db")).unwrap();
    ensure_cas_blob_row(&db, &blob, "application/pdf", Some(1), "completed")
        .await
        .unwrap();

    let blob_sha = blob.sha256.clone();
    let blob_size = blob.byte_size as i64;
    db.call(move |conn| {
        let admin_uid: String =
            conn.query_row("SELECT id FROM users WHERE username = 'admin'", [], |r| r.get(0))?;
        let ts = now_iso();
        conn.execute(
            "INSERT INTO email_accounts (id, user_id, provider_type, email_address, display_name, credentials_enc, created_at, updated_at)
             VALUES ('acct_alias_1', ?1, 'imap', 'admin@example.com', 'Admin', 'enc', ?2, ?2)",
            params![admin_uid, ts],
        )?;
        conn.execute(
            "INSERT INTO email_threads (id, user_id, account_id, subject, latest_received_at, updated_at)
             VALUES ('thr_alias_1', ?1, 'acct_alias_1', 'Alias Test', ?2, ?2)",
            params![admin_uid, ts],
        )?;
        conn.execute(
            "INSERT INTO emails (id, user_id, account_id, thread_id, provider_message_id, from_address, subject, received_at, has_attachments, created_at)
             VALUES ('eml_alias_1', ?1, 'acct_alias_1', 'thr_alias_1', 'msg-alias', 'sender@example.com', 'Alias Test', ?2, 1, ?2)",
            params![admin_uid, ts],
        )?;
        conn.execute(
            "INSERT INTO email_attachments (id, email_id, user_id, sha256, original_filename, mime_type, byte_size, created_at)
             VALUES ('att_alias_1', 'eml_alias_1', ?1, ?2, 'alias.pdf', 'application/pdf', ?3, ?4)",
            params![admin_uid, blob_sha, blob_size, ts],
        )?;
        Ok(())
    })
    .await
    .unwrap();

    // 1. Whitespace-only edit via canonical "editedText" -> 400 Bad Request
    let empty_canon = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(format!("/api/attachments/{}/text", blob.sha256))
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"editedText":"   \n\t  "}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(empty_canon.status(), StatusCode::BAD_REQUEST);

    // 2. Whitespace-only edit via "text" alias -> 400 Bad Request
    let empty_alias = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(format!("/api/attachments/{}/text", blob.sha256))
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"text":"   "}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(empty_alias.status(), StatusCode::BAD_REQUEST);

    // 3. Valid edit via "text" alias -> 200 OK & persisted
    let valid_alias = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(format!("/api/attachments/{}/text", blob.sha256))
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"text":"Düzeltilmiş metin"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(valid_alias.status(), StatusCode::OK);
    let val: Value = serde_json::from_slice(
        &axum::body::to_bytes(valid_alias.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(val["editedText"], "Düzeltilmiş metin");
}

#[tokio::test]
async fn pdf_missing_font_descriptor_does_not_panic_in_ocr_service() {
    // Build a Type0 CIDFontType2 PDF deliberately missing /FontDescriptor (triggers pdf-extract panic)
    let mut doc = Document::with_version("1.4");
    let pages_id = doc.new_object_id();
    let cmap = b"/CIDInit /ProcSet findresource begin\n12 dict begin\nbegincmap\n1 begincodespacerange\n<0000> <FFFF>\nendcodespacerange\n1 beginbfchar\n<0001> <0041>\nendbfchar\nendcmap\nCMapName currentdict /CMap defineresource pop\nend\nend\n";
    let to_unicode_id = doc.add_object(Stream::new(dictionary! {}, cmap.to_vec()));
    let cid_font_id = doc.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "CIDFontType2",
        "BaseFont" => "MissingDescriptorMock",
        "CIDSystemInfo" => dictionary! {
            "Registry" => Object::string_literal("Adobe"),
            "Ordering" => Object::string_literal("Identity"),
            "Supplement" => 0,
        },
        "DW" => 600,
    });
    let type0_font_id = doc.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type0",
        "BaseFont" => "MissingDescriptorMock",
        "Encoding" => "Identity-H",
        "DescendantFonts" => vec![cid_font_id.into()],
        "ToUnicode" => to_unicode_id,
    });
    let resources_id = doc.add_object(dictionary! {
        "Font" => dictionary! { "F1" => type0_font_id },
    });
    let content = Content {
        operations: vec![
            Operation::new("BT", vec![]),
            Operation::new("Tf", vec!["F1".into(), 12.into()]),
            Operation::new("Td", vec![72.into(), 750.into()]),
            Operation::new(
                "Tj",
                vec![Object::String(vec![0x00, 0x01], lopdf::StringFormat::Hexadecimal)],
            ),
            Operation::new("ET", vec![]),
        ],
    };
    let content_id = doc.add_object(Stream::new(dictionary! {}, content.encode().unwrap()));
    let page_id = doc.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
        "Resources" => resources_id,
        "Contents" => content_id,
    });
    doc.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => vec![page_id.into()],
            "Count" => 1,
        }),
    );
    let catalog_id = doc.add_object(dictionary! {
        "Type" => "Catalog",
        "Pages" => pages_id,
    });
    doc.trailer.set("Root", catalog_id);
    let mut pdf_bytes = Vec::new();
    doc.save_to(&mut pdf_bytes).unwrap();

    let ocr = OcrService::without_tesseract();
    let sync_res = ocr.extract_system_generated_pdf_text(&pdf_bytes);
    assert_eq!(sync_res.page_count, 1);

    let async_res = ocr
        .process_pdf_with_filename(
            "broken_cid.pdf",
            &pdf_bytes,
            None,
            None,
            None,
            Some("u1"),
            TaskPriority::Normal,
        )
        .await;
    assert_eq!(async_res.page_count, 1);
    assert!(matches!(async_res.ocr_status.as_str(), "completed" | "failed"));
}
