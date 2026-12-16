use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axiom_server::db::now_iso;
use axiom_server::routes::build_app_router;
use axiom_server::services::export::{
    ExportActionRow, ExportContactRow, ExportEmailRow, ExportService, ReportBundle,
};
use axiom_server::services::ocr::OcrService;
use axiom_server::services::parser::parse_docx_xml_text;
use axiom_server::state::AppState;
use axiom_shared::ExportFormat;
use calamine::{open_workbook_auto_from_rs, Data, Reader};
use rusqlite::params;
use serde_json::{json, Value};
use std::io::Cursor;
use tower::ServiceExt;
use zip::ZipArchive;

#[test]
fn pdf_turkish_utf8_roundtrip_extracts_and_renders() {
    let md = r#"# Türkçe Başlık — Fatura Özeti

Bu belgede **kalın yazı**, *italik metin*, `kod_parçası` ve [bağlantı](https://example.com) yer alır.

- Öğe 1: Pijamalı hasta yağız şoföre çabucak güvendi.
- Öğe 2: ĞÜŞİÖÇ ğüşiöç ₺500 €100 → ✓

> Önemli not: Tüm karakterler UTF-8 gömülü yazı tipiyle basılır.

| Müşteri | Tutar | Durum |
| --- | --- | --- |
| Şükrü Öztürk | ₺1.250,00 | Onaylandı |
| Çağla Güneş | €450,00 | Beklemede |

```rust
let selam = "Merhaba Dünya — ğüşiöç";
```
"#;

    let bytes = ExportService::export_document("Türkçe Rapor Özeti", md, ExportFormat::Pdf)
        .expect("export PDF");
    assert!(bytes.starts_with(b"%PDF-"), "PDF header missing");

    let lo_doc = lopdf::Document::load_mem(&bytes).expect("lopdf load_mem");
    assert_eq!(lo_doc.get_pages().len(), 1);

    let extracted = pdf_extract::extract_text_from_mem(&bytes).expect("pdf_extract text");
    for expected in [
        "Türkçe",
        "Başlık",
        "Pijamalı",
        "yağız",
        "şoföre",
        "çabucak",
        "güvendi",
        "ĞÜŞİÖÇ",
        "ğüşiöç",
        "₺500",
        "€100",
        "Şükrü",
        "Öztürk",
        "Çağla",
        "Güneş",
        "Onaylandı",
    ] {
        assert!(
            extracted.contains(expected),
            "Extracted PDF text missing '{expected}':\n{extracted}"
        );
    }

    let rendered = OcrService::render_pdf_pages_for_ocr(&bytes, &[1]).expect("hayro render");
    let png = rendered.get(&1).expect("page 1 PNG");
    assert!(png.starts_with(b"\x89PNG"), "Rendered output should be PNG");
    assert!(png.len() > 2000, "Rendered PNG should be non-blank");
}

#[test]
fn pdf_multipage_pagination_and_table_wrapping() {
    let mut md = String::from("# Çok Sayfalı Rapor\n\n");
    for i in 1..=85 {
        md.push_str(&format!(
            "Paragraf {i}: İstanbul ve İzmir şubelerinden gelen Türkçe fatura kayıtları doğrulandı (ğüşiöçĞÜŞİÖÇ).\n\n"
        ));
    }
    md.push_str("| Satır | Açıklama |\n| --- | --- |\n");
    for i in 1..=15 {
        md.push_str(&format!(
            "| #{i} | Uzun tablo hücresi açıklaması — Şirket ödeme planı ve vade tarihi kontrolü |\n"
        ));
    }

    let bytes = ExportService::export_document("Çok Sayfalı Rapor", &md, ExportFormat::Pdf)
        .expect("export multipage PDF");
    let lo_doc = lopdf::Document::load_mem(&bytes).expect("lopdf load");
    let page_count = lo_doc.get_pages().len();
    assert!(
        page_count >= 2,
        "Expected >= 2 pages, got {page_count}"
    );

    let pages_text = pdf_extract::extract_text_from_mem_by_pages(&bytes).expect("extract by pages");
    assert_eq!(pages_text.len(), page_count);
    let last_page = pages_text.last().unwrap();
    assert!(
        last_page.contains(&format!("Page {page_count} / {page_count}")),
        "Final page missing footer: {last_page}"
    );
    assert!(
        last_page.contains("Şirket") || last_page.contains("Paragraf"),
        "Final page missing expected body text: {last_page}"
    );
}

#[test]
fn docx_ooxml_structure_and_turkish_roundtrip() {
    let md = r#"## Aksiyon Özeti

**Önemli:** `<script>` ve `A & B "test"` XML kaçışı doğrulanmalıdır.

- Görev 1: Şube denetimi (ğüşiöçĞÜŞİÖÇ)

| Kişi | Rol |
| --- | --- |
| Çağrı | Yönetici |

```json
{"durum": "hazır"}
```
"#;

    let bytes = ExportService::export_document("Türkçe DOCX & Test", md, ExportFormat::Docx)
        .expect("export DOCX");
    assert!(bytes.starts_with(b"PK"), "DOCX must be a ZIP archive");

    let mut archive = ZipArchive::new(Cursor::new(&bytes)).expect("open DOCX zip");
    for required in [
        "[Content_Types].xml",
        "_rels/.rels",
        "word/_rels/document.xml.rels",
        "word/styles.xml",
        "word/document.xml",
    ] {
        assert!(
            archive.by_name(required).is_ok(),
            "Missing required OOXML entry '{required}'"
        );
    }

    let parsed_text = parse_docx_xml_text(&bytes);
    assert!(parsed_text.contains("Türkçe DOCX & Test"));
    assert!(parsed_text.contains("ğüşiöçĞÜŞİÖÇ"));
    assert!(parsed_text.contains("Çağrı"));
    assert!(parsed_text.contains("Yönetici"));
}

#[test]
fn xlsx_multisheet_calamine_roundtrip_and_formula_safety() {
    let bundle = ReportBundle {
        title: "Digest".to_string(),
        generated_at: "2026-12-05T12:00:00Z".to_string(),
        scope: "digest".to_string(),
        emails: vec![ExportEmailRow {
            id: "e1".to_string(),
            account_id: "a1".to_string(),
            received_at: "2026-12-05T10:00:00Z".to_string(),
            from_name: "Şükrü".to_string(),
            from_address: "sukru@example.com".to_string(),
            to_summary: "ali@example.com".to_string(),
            subject: "=CMD|' /C calc'!A0 Türkçe Konu".to_string(),
            folder_name: "INBOX".to_string(),
            classification: "actionable".to_string(),
            priority: "high".to_string(),
            sentiment: "neutral".to_string(),
            is_read: false,
            is_starred: true,
            is_archived: false,
            has_attachments: false,
            ai_summary: "Fatura özeti ğüşiöç".to_string(),
        }],
        actions: vec![ExportActionRow {
            id: "act1".to_string(),
            kind: "inbound".to_string(),
            title: "Ödemeyi onayla".to_string(),
            details: "Detay".to_string(),
            assignee: "Çağla".to_string(),
            priority: "high".to_string(),
            status: "todo".to_string(),
            deadline_at: "2026-12-10T09:00:00Z".to_string(),
            snooze_until: String::new(),
            completed_at: String::new(),
            created_at: "2026-12-05T10:05:00Z".to_string(),
        }],
        contacts: vec![ExportContactRow {
            id: "c1".to_string(),
            email_address: "sukru@example.com".to_string(),
            display_name: "Şükrü Öztürk".to_string(),
            organization: "Anadolu A.Ş.".to_string(),
            policy: "vip".to_string(),
            email_count: 12,
            avg_priority: 2.8,
            last_contacted_at: "2026-12-05T10:00:00Z".to_string(),
            topics_summary: "Fatura, Sözleşme".to_string(),
            notes: "VIP müşteri".to_string(),
        }],
    };

    let bytes = ExportService::export_report(&bundle, ExportFormat::Xlsx).expect("export XLSX");
    assert!(bytes.starts_with(b"PK"));

    let mut wb = open_workbook_auto_from_rs(Cursor::new(bytes)).expect("calamine open XLSX");
    let names = wb.sheet_names();
    assert_eq!(names, vec!["Emails", "Action Items", "Contacts"]);

    let emails_range = wb.worksheet_range("Emails").expect("Emails sheet");
    let subj_cell = emails_range.get((1, 6)).expect("subject cell");
    assert_eq!(
        subj_cell,
        &Data::String("=CMD|' /C calc'!A0 Türkçe Konu".to_string())
    );

    let contacts_range = wb.worksheet_range("Contacts").expect("Contacts sheet");
    assert_eq!(
        contacts_range.get((1, 3)).unwrap(),
        &Data::String("Anadolu A.Ş.".to_string())
    );
}

#[test]
fn html_sanitizes_xss_and_escapes_title() {
    let title = r#"<script>alert("xss")</script> Türkçe Başlık"#;
    let md = r#"
Merhaba <script>evil()</script>

<img src="x" onerror="alert(1)" />

[tıkla](javascript:alert(2)) ve [güvenli](https://example.com)
"#;

    let bytes = ExportService::export_document(title, md, ExportFormat::Html).expect("export HTML");
    let html = String::from_utf8(bytes).expect("utf8");
    assert!(!html.contains("<script"), "Script tag leaked: {html}");
    assert!(!html.contains("onerror="), "Event handler leaked: {html}");
    assert!(!html.contains("javascript:"), "javascript: URI leaked: {html}");
    assert!(html.contains("&lt;script&gt;alert(&quot;xss&quot;)&lt;/script&gt;"));
    assert!(html.contains("Türkçe Başlık"));
    assert!(html.contains("https://example.com"));
}

#[test]
fn csv_formula_injection_and_rfc4180_quoting() {
    let bundle = ReportBundle {
        title: "CSV Test".to_string(),
        generated_at: "2026-12-05T12:00:00Z".to_string(),
        scope: "emails".to_string(),
        emails: vec![
            ExportEmailRow {
                id: "1".to_string(),
                subject: "=1+1".to_string(),
                from_name: "+cmd".to_string(),
                from_address: "-10".to_string(),
                to_summary: "@SUM(A1)".to_string(),
                ai_summary: "  =hidden".to_string(),
                ..Default::default()
            },
            ExportEmailRow {
                id: "2".to_string(),
                subject: "Hello, \"World\"\nLine2 — ğüşiöç".to_string(),
                ..Default::default()
            },
        ],
        ..Default::default()
    };

    let bytes = ExportService::export_report(&bundle, ExportFormat::Csv).expect("export CSV");
    let csv = String::from_utf8(bytes).expect("utf8");
    assert!(csv.contains("'=1+1"));
    assert!(csv.contains("'+cmd"));
    assert!(csv.contains("'-10"));
    assert!(csv.contains("'@SUM(A1)"));
    assert!(csv.contains("'  =hidden"));
    assert!(csv.contains("\"Hello, \"\"World\"\"\nLine2 — ğüşiöç\""));
}

#[tokio::test]
async fn http_routes_auth_and_user_isolation() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = AppState::initialize(dir.path(), None).expect("init AppState");
    let app = build_app_router(state.clone());

    // Setup admin (User A)
    let setup_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/setup")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "username": "user_a",
                        "displayName": "User A",
                        "password": "Password123!"
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(setup_resp.status(), StatusCode::OK);
    let a_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(setup_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let tok_a = a_val["accessToken"].as_str().unwrap().to_string();
    let uid_a = a_val["user"]["id"].as_str().unwrap().to_string();

    // Create User B
    let u_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/users")
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "username": "user_b",
                        "password": "Password123!",
                        "role": "member"
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(u_resp.status(), StatusCode::CREATED);
    let b_user: Value = serde_json::from_slice(
        &axum::body::to_bytes(u_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let uid_b = b_user["id"].as_str().unwrap().to_string();

    let login_b = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/login")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "username": "user_b",
                        "password": "Password123!"
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let tok_b = serde_json::from_slice::<Value>(
        &axum::body::to_bytes(login_b.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap()["accessToken"]
        .as_str()
        .unwrap()
        .to_string();

    // Seed accounts, emails, and chat session for User A & User B
    let now = now_iso();
    state
        .db
        .call(move |conn| {
            for (uid, aid, tid, eid, subj) in [
                (&uid_a, "acc_a", "thr_a", "email_a", "User A Confidential Turkish Şube"),
                (&uid_b, "acc_b", "thr_b", "email_b", "User B Secret Payroll"),
            ] {
                conn.execute(
                    "INSERT INTO email_accounts (id, user_id, provider_type, email_address, display_name, credentials_enc, created_at, updated_at)
                     VALUES (?1, ?2, 'imap', ?3, ?3, 'enc', ?4, ?4)",
                    params![aid, uid, format!("{uid}@example.com"), now],
                )?;
                conn.execute(
                    "INSERT INTO email_threads (id, user_id, account_id, provider_thread_id, subject, snippet, latest_received_at, updated_at)
                     VALUES (?1, ?2, ?3, ?1, ?4, '', ?5, ?5)",
                    params![tid, uid, aid, subj, now],
                )?;
                conn.execute(
                    "INSERT INTO emails (id, user_id, account_id, thread_id, provider_message_id, from_address, subject, received_at, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?1, 'sender@example.com', ?5, ?6, ?6)",
                    params![eid, uid, aid, tid, subj, now],
                )?;
            }

            conn.execute(
                "INSERT INTO chat_sessions (id, user_id, title, is_pinned, created_at, updated_at)
                 VALUES ('sess_a', ?1, '../../evil\" Türkçe Sohbet', 0, ?2, ?2)",
                params![uid_a, now],
            )?;
            conn.execute(
                "INSERT INTO chat_messages (id, session_id, user_id, role, content, status, is_pinned, created_at)
                 VALUES ('msg_a1', 'sess_a', ?1, 'user', 'Merhaba ğüşiöç', 'completed', 0, ?2)",
                params![uid_a, now],
            )?;
            Ok(())
        })
        .await
        .unwrap();

    // Unauthenticated rejected
    let unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/reports/export?scope=emails&format=json")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    // Invalid format / scope / date range rejected
    let bad_fmt = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/reports/export?scope=emails&format=exe")
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_fmt.status(), StatusCode::BAD_REQUEST);

    let bad_dates = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/reports/export?scope=emails&format=json&from=2026-12-10&to=2026-12-01")
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_dates.status(), StatusCode::BAD_REQUEST);

    // User A exports all 7 formats, and User B's secret email is never included
    for fmt in ["pdf", "docx", "xlsx", "html", "md", "csv", "json"] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/reports/export?scope=digest&format={fmt}"))
                    .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "format {fmt} failed");
        assert_eq!(
            resp.headers().get(header::X_CONTENT_TYPE_OPTIONS).unwrap(),
            "nosniff"
        );
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(!bytes.is_empty());
        if fmt == "json" || fmt == "md" || fmt == "csv" || fmt == "html" {
            let txt = String::from_utf8_lossy(&bytes);
            assert!(txt.contains("User A Confidential Turkish"));
            assert!(!txt.contains("User B Secret Payroll"));
        }
    }

    // Chat export: User A succeeds, Content-Disposition is sanitized; User B gets 404; unsupported csv/xlsx gets 400
    for fmt in ["pdf", "docx", "html", "md", "json"] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/chat/sess_a/export/{fmt}"))
                    .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "chat export {fmt}");
        let cd = resp
            .headers()
            .get(header::CONTENT_DISPOSITION)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert!(!cd.contains(".."), "Traversal leaked in Content-Disposition: {cd}");
    }

    let chat_bad_fmt = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/chat/sess_a/export/csv")
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(chat_bad_fmt.status(), StatusCode::BAD_REQUEST);

    let cross_user_chat = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/chat/sess_a/export/pdf")
                .header(header::AUTHORIZATION, format!("Bearer {tok_b}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cross_user_chat.status(), StatusCode::NOT_FOUND);

    // Ownership check MUST run before format validation (User B + unsupported xlsx -> 404, not 400)
    let cross_user_xlsx = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/chat/sess_a/export/xlsx")
                .header(header::AUTHORIZATION, format!("Bearer {tok_b}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cross_user_xlsx.status(), StatusCode::NOT_FOUND);
}

#[test]
fn pdf_prefixed_long_tokens_wrap_within_content_width() {
    let long100 = "0123456789abcdef".repeat(6) + "0123";
    let sha256 = "a1b2c3d4e5f60718293a4b5c6d7e8f90112233445566778899aabbccddeeff00";
    let md = format!(
        "# Wrapping Test\n\n\
         Prefixed long100: {long100}\n\n\
         | Col A | Col B | Hash |\n\
         | --- | --- | --- |\n\
         | Alpha | Beta | Hash: {sha256} |\n"
    );

    let bytes = ExportService::export_document("Long Token Wrap", &md, ExportFormat::Pdf)
        .expect("export PDF");
    let lo_doc = lopdf::Document::load_mem(&bytes).expect("lopdf load");
    assert_eq!(lo_doc.get_pages().len(), 1);

    // Check extracted lines: neither long100 nor sha256 should remain on a single unbroken line
    let extracted = pdf_extract::extract_text_from_mem(&bytes).expect("extract text");
    assert!(
        !extracted.lines().any(|l| l.contains(&long100)),
        "100-hex token should be wrapped across lines:\n{extracted}"
    );
    assert!(
        !extracted.lines().any(|l| l.contains(sha256)),
        "64-hex SHA256 in 3-col table should be wrapped across lines:\n{extracted}"
    );

    // Check PDF content stream Tm x-coordinates stay inside [48.0, 547.28)
    let page_id = *lo_doc.get_pages().get(&1).unwrap();
    let content_bytes = lo_doc.get_page_content(page_id);
    let content = lopdf::content::Content::decode(&content_bytes).expect("decode content");
    for op in &content.operations {
        if op.operator == "Tm" && op.operands.len() == 6 {
            let x = match op.operands[4] {
                lopdf::Object::Real(v) => v,
                lopdf::Object::Integer(v) => v as f32,
                _ => continue,
            };
            assert!(
                (48.0..=547.28).contains(&x),
                "PDF text Tm x={x} outside content bounds [48.0, 547.28]"
            );
        }
    }
}

#[test]
fn docx_strips_xml10_illegal_control_chars() {
    use quick_xml::events::Event;
    use quick_xml::Reader;
    use std::io::Read;

    let title = "Title\x00\x07\x0B\x0C\x1FTest";
    let md = "Body\x00\x01\x08\x0B\x0C\x0E\x1FText — ğüşiöç\n\n| H\x021 | H2 |\n| --- | --- |\n| C\x031 | C2 |\n";
    let bytes = ExportService::export_document(title, md, ExportFormat::Docx).expect("export DOCX");
    let mut archive = ZipArchive::new(Cursor::new(&bytes)).expect("open zip");
    let mut doc_xml = String::new();
    archive
        .by_name("word/document.xml")
        .expect("word/document.xml")
        .read_to_string(&mut doc_xml)
        .expect("read xml");

    for bad in ['\x00', '\x01', '\x02', '\x03', '\x07', '\x08', '\x0B', '\x0C', '\x0E', '\x1F'] {
        assert!(!doc_xml.contains(bad), "Illegal XML 1.0 char {bad:?} leaked into DOCX XML");
    }

    let mut reader = Reader::from_str(&doc_xml);
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(e) => panic!("DOCX word/document.xml failed XML parse: {e}"),
        }
        buf.clear();
    }

    let parsed = parse_docx_xml_text(&bytes);
    assert!(parsed.contains("TitleTest"), "parsed={parsed}");
    assert!(parsed.contains("BodyText — ğüşiöç"), "parsed={parsed}");
}
