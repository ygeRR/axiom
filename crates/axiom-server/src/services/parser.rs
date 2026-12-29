use crate::services::ocr::{OcrService, VisionOcrProvider};
use crate::services::storage::sanitize_zip_entry_name;
use anyhow::Result;
use axiom_shared::{truncate_utf8_safe, TaskPriority};
use calamine::{open_workbook_auto_from_rs, open_workbook_from_rs, Data, Reader, Xls};
use encoding_rs::{Encoding, WINDOWS_1250, WINDOWS_1251, WINDOWS_1252, WINDOWS_1254};
use mail_parser::MessageParser;
use quick_xml::events::Event;
use quick_xml::Reader as XmlReader;
use std::collections::HashSet;
use std::io::{Cursor, Read};
use std::path::Path;
use std::sync::Arc;
use zip::ZipArchive;

pub const MAX_EXTRACTED_CHARS: usize = 200_000;
pub const MAX_ARCHIVE_DEPTH: usize = 3;
pub const MAX_ZIP_ENTRIES: usize = 100;
pub const MAX_CONTAINER_ZIP_ENTRIES: usize = 512;
pub const MAX_ZIP_ENTRY_BYTES: usize = 35 * 1024 * 1024;
pub const MAX_ZIP_TOTAL_BYTES: usize = 100 * 1024 * 1024;
pub const MAX_NESTED_MSG_ATTACHMENT_BYTES: usize = 15 * 1024 * 1024;
pub const MAX_OLE2_STREAM_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_MAPI_PROP_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_NESTED_ATTACHMENTS: usize = 32;
pub const MAX_NESTED_TOTAL_BYTES: usize = 32 * 1024 * 1024;

#[derive(Debug, Clone, Default)]
pub struct ParsedDocument {
    pub text: String,
    pub mime_type: String,
    pub page_count: usize,
    pub ocr_status: String,
    pub original_text: String,
    pub ocr_text: String,
    pub anomaly_category: Option<String>,
    pub anomaly_severity: Option<String>,
    pub anomaly_reason: Option<String>,
}

#[derive(Clone)]
pub struct ParserService {
    ocr: OcrService,
}

impl ParserService {
    pub fn new(ocr: OcrService) -> Self {
        Self { ocr }
    }

    pub fn guess_mime_type(filename: &str) -> String {
        let ext = Path::new(filename)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_lowercase();
        match ext.as_str() {
            "pdf" => "application/pdf".to_string(),
            "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
                .to_string(),
            "doc" => "application/msword".to_string(),
            "xlsx" | "xlsm" => {
                "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet".to_string()
            }
            "xls" => "application/vnd.ms-excel".to_string(),
            "xlsb" => "application/vnd.ms-excel.sheet.binary.macroEnabled.12".to_string(),
            "ods" => "application/vnd.oasis.opendocument.spreadsheet".to_string(),
            "odt" => "application/vnd.oasis.opendocument.text".to_string(),
            "odp" => "application/vnd.oasis.opendocument.presentation".to_string(),
            "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation"
                .to_string(),
            "ppt" => "application/vnd.ms-powerpoint".to_string(),
            "msg" => "application/vnd.ms-outlook".to_string(),
            "eml" => "message/rfc822".to_string(),
            "rtf" => "application/rtf".to_string(),
            "tif" | "tiff" => "image/tiff".to_string(),
            "png" => "image/png".to_string(),
            "jpg" | "jpeg" => "image/jpeg".to_string(),
            "webp" => "image/webp".to_string(),
            "bmp" => "image/bmp".to_string(),
            "gif" => "image/gif".to_string(),
            "zip" => "application/zip".to_string(),
            "html" | "htm" => "text/html".to_string(),
            "csv" => "text/csv".to_string(),
            "md" => "text/markdown".to_string(),
            "json" => "application/json".to_string(),
            "xml" => "application/xml".to_string(),
            "txt" | "log" | "tsv" | "yaml" | "yml" => "text/plain".to_string(),
            _ => mime_guess::from_path(filename)
                .first_or_octet_stream()
                .essence_str()
                .to_string(),
        }
    }

    pub fn parse_buffer_sync_office(filename: &str, bytes: &[u8]) -> Option<String> {
        let ext = Path::new(filename)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_lowercase();
        let raw = match ext.as_str() {
            "xlsx" | "xlsm" | "xls" | "xlsb" => Some(parse_excel_bytes(bytes)),
            "ods" => Some(parse_ods_bytes(bytes)),
            "docx" => Some(parse_docx_xml_text(bytes)),
            "doc" => Some(parse_legacy_doc_ole2(bytes)),
            "pptx" => Some(parse_pptx_xml_text(bytes)),
            "ppt" => Some(parse_legacy_ppt_ole2(bytes)),
            "odt" => Some(parse_odf_xml_text(bytes, false)),
            "odp" => Some(parse_odf_xml_text(bytes, true)),
            "rtf" => Some(parse_rtf_bytes(bytes)),
            "html" | "htm" => Some(decode_and_strip_html(bytes)),
            "txt" | "csv" | "tsv" | "md" | "json" | "xml" | "yaml" | "yml" | "log" => {
                Some(decode_text_utf8_or_cp1254(bytes))
            }
            _ => None,
        };
        raw.map(|s| cap_extracted_text(&s))
    }

    pub async fn parse_document(
        &self,
        filename: &str,
        bytes: &[u8],
        vision: Option<&Arc<dyn VisionOcrProvider>>,
        user_id: Option<&str>,
        priority: TaskPriority,
    ) -> Result<ParsedDocument> {
        let mime_type = Self::guess_mime_type(filename);
        let ext = Path::new(filename)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_lowercase();

        match ext.as_str() {
            "pdf" => {
                let res = self
                    .ocr
                    .process_pdf_with_filename(filename, bytes, None, None, vision, user_id, priority)
                    .await;
                if res.cancelled {
                    return Err(anyhow::Error::new(
                        crate::services::ai_queue::QueueTaskError::Cancelled(
                            "Attachment Vision OCR cancelled".to_string(),
                        ),
                    ));
                }
                let db_status = res.db_ocr_status().to_string();
                return Ok(ParsedDocument {
                    text: cap_extracted_text(&res.extracted_text),
                    mime_type,
                    page_count: res.page_count.max(1),
                    ocr_status: db_status,
                    original_text: cap_extracted_text(&res.original_text),
                    ocr_text: cap_extracted_text(&res.ocr_text),
                    anomaly_category: res.anomaly_category,
                    anomaly_severity: res.anomaly_severity,
                    anomaly_reason: res.anomaly_reason,
                });
            }
            "tif" | "tiff" => {
                let res = self
                    .ocr
                    .process_tiff_bytes(bytes, vision, user_id, priority)
                    .await;
                if res.cancelled {
                    return Err(anyhow::Error::new(
                        crate::services::ai_queue::QueueTaskError::Cancelled(
                            "Attachment Vision OCR cancelled".to_string(),
                        ),
                    ));
                }
                let db_status = res.db_ocr_status().to_string();
                return Ok(ParsedDocument {
                    text: cap_extracted_text(&res.extracted_text),
                    mime_type,
                    page_count: res.page_count.max(1),
                    ocr_status: db_status,
                    original_text: String::new(),
                    ocr_text: cap_extracted_text(&res.ocr_text),
                    anomaly_category: res.anomaly_category,
                    anomaly_severity: res.anomaly_severity,
                    anomaly_reason: res.anomaly_reason,
                });
            }
            "png" | "jpg" | "jpeg" | "webp" | "bmp" | "gif" => {
                let res = self
                    .ocr
                    .process_single_image_bytes(bytes, vision, user_id, priority)
                    .await;
                if res.cancelled {
                    return Err(anyhow::Error::new(
                        crate::services::ai_queue::QueueTaskError::Cancelled(
                            "Attachment Vision OCR cancelled".to_string(),
                        ),
                    ));
                }
                let db_status = res.db_ocr_status().to_string();
                return Ok(ParsedDocument {
                    text: cap_extracted_text(&res.extracted_text),
                    mime_type,
                    page_count: 1,
                    ocr_status: db_status,
                    original_text: String::new(),
                    ocr_text: cap_extracted_text(&res.ocr_text),
                    anomaly_category: res.anomaly_category,
                    anomaly_severity: res.anomaly_severity,
                    anomaly_reason: res.anomaly_reason,
                });
            }
            _ => {}
        }

        self.parse_non_pdf_bytes_with_depth(filename, bytes, 0, vision, user_id, priority)
            .await
    }

    pub async fn parse_non_pdf_bytes(
        &self,
        filename: &str,
        bytes: &[u8],
    ) -> Result<ParsedDocument> {
        self.parse_non_pdf_bytes_with_depth(filename, bytes, 0, None, None, TaskPriority::Normal)
            .await
    }

    async fn parse_non_pdf_bytes_with_depth(
        &self,
        filename: &str,
        bytes: &[u8],
        depth: usize,
        vision: Option<&Arc<dyn VisionOcrProvider>>,
        user_id: Option<&str>,
        priority: TaskPriority,
    ) -> Result<ParsedDocument> {
        let mime_type = Self::guess_mime_type(filename);
        let ext = Path::new(filename)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_lowercase();

        let text = match ext.as_str() {
            "xlsx" | "xlsm" | "xls" | "xlsb" => {
                let buf = bytes.to_vec();
                tokio::task::spawn_blocking(move || parse_excel_bytes(&buf))
                    .await
                    .unwrap_or_default()
            }
            "ods" => {
                let buf = bytes.to_vec();
                tokio::task::spawn_blocking(move || parse_ods_bytes(&buf))
                    .await
                    .unwrap_or_default()
            }
            "docx" => {
                self.parse_docx_with_ocr_fallback(bytes, vision, user_id, priority)
                    .await
            }
            "doc" => {
                let buf = bytes.to_vec();
                tokio::task::spawn_blocking(move || parse_legacy_doc_ole2(&buf))
                    .await
                    .unwrap_or_default()
            }
            "pptx" => {
                self.parse_pptx_with_ocr_fallback(bytes, vision, user_id, priority)
                    .await
            }
            "ppt" => {
                let buf = bytes.to_vec();
                tokio::task::spawn_blocking(move || parse_legacy_ppt_ole2(&buf))
                    .await
                    .unwrap_or_default()
            }
            "odt" => {
                let buf = bytes.to_vec();
                tokio::task::spawn_blocking(move || parse_odf_xml_text(&buf, false))
                    .await
                    .unwrap_or_default()
            }
            "odp" => {
                let buf = bytes.to_vec();
                tokio::task::spawn_blocking(move || parse_odf_xml_text(&buf, true))
                    .await
                    .unwrap_or_default()
            }
            "msg" => {
                self.parse_msg_with_attachments(bytes, depth, vision, user_id, priority)
                    .await
            }
            "eml" => {
                self.parse_eml_with_attachments(bytes, depth, vision, user_id, priority)
                    .await
            }
            "rtf" => {
                let buf = bytes.to_vec();
                tokio::task::spawn_blocking(move || parse_rtf_bytes(&buf))
                    .await
                    .unwrap_or_default()
            }
            "zip" => {
                if depth < MAX_ARCHIVE_DEPTH {
                    self.parse_zip_archive_depth(bytes, depth, vision, user_id, priority)
                        .await
                } else {
                    String::new()
                }
            }
            "html" | "htm" => {
                let buf = bytes.to_vec();
                tokio::task::spawn_blocking(move || decode_and_strip_html(&buf))
                    .await
                    .unwrap_or_default()
            }
            "txt" | "csv" | "tsv" | "md" | "json" | "xml" | "yaml" | "yml" | "log" => {
                let buf = bytes.to_vec();
                tokio::task::spawn_blocking(move || decode_text_utf8_or_cp1254(&buf))
                    .await
                    .unwrap_or_default()
            }
            _ => String::new(),
        };

        let capped = cap_extracted_text(&text);
        let ocr_status = if capped.trim().is_empty() {
            "skipped".to_string()
        } else {
            "completed".to_string()
        };

        Ok(ParsedDocument {
            original_text: capped.clone(),
            text: capped,
            mime_type,
            page_count: 1,
            ocr_status,
            ocr_text: String::new(),
            anomaly_category: None,
            anomaly_severity: None,
            anomaly_reason: None,
        })
    }

    async fn parse_docx_with_ocr_fallback(
        &self,
        bytes: &[u8],
        vision: Option<&Arc<dyn VisionOcrProvider>>,
        user_id: Option<&str>,
        priority: TaskPriority,
    ) -> String {
        let buf = bytes.to_vec();
        let Some(mut xml_txt) = tokio::task::spawn_blocking(move || {
            if !validate_zip_container_bounds(&buf) {
                return None;
            }
            Some(parse_docx_xml_text_inner(&buf))
        })
        .await
        .ok()
        .flatten() else {
            return String::new();
        };
        if xml_txt.chars().count() < 50 {
            let media_ocr = self
                .extract_zip_media_images_ocr(bytes, "word/media/", vision, user_id, priority)
                .await;
            if !media_ocr.trim().is_empty() {
                if !xml_txt.is_empty() {
                    xml_txt.push_str("\n\n");
                }
                xml_txt.push_str(media_ocr.trim());
            }
        }
        xml_txt
    }

    async fn parse_pptx_with_ocr_fallback(
        &self,
        bytes: &[u8],
        vision: Option<&Arc<dyn VisionOcrProvider>>,
        user_id: Option<&str>,
        priority: TaskPriority,
    ) -> String {
        if !bytes.starts_with(b"PK") {
            let buf = bytes.to_vec();
            return tokio::task::spawn_blocking(move || parse_legacy_ppt_ole2_inner(&buf))
                .await
                .unwrap_or_default();
        }
        let buf = bytes.to_vec();
        let Some(mut xml_txt) = tokio::task::spawn_blocking(move || {
            if !validate_zip_container_bounds(&buf) {
                return None;
            }
            Some(parse_pptx_xml_text_inner(&buf))
        })
        .await
        .ok()
        .flatten() else {
            return String::new();
        };
        if xml_txt.chars().count() < 50 {
            let media_ocr = self
                .extract_zip_media_images_ocr(bytes, "ppt/media/", vision, user_id, priority)
                .await;
            if !media_ocr.trim().is_empty() {
                if !xml_txt.is_empty() {
                    xml_txt.push_str("\n\n");
                }
                xml_txt.push_str(media_ocr.trim());
            }
        }
        xml_txt
    }

    async fn extract_zip_media_images_ocr(
        &self,
        zip_bytes: &[u8],
        media_prefix: &str,
        vision: Option<&Arc<dyn VisionOcrProvider>>,
        user_id: Option<&str>,
        priority: TaskPriority,
    ) -> String {
        if !zip_bytes.starts_with(b"PK") {
            return String::new();
        }
        let vision_avail = match vision {
            Some(v) => v.is_vision_available(user_id).await,
            None => false,
        };
        if !self.ocr.has_tesseract() && !vision_avail {
            return String::new();
        }

        let archive_vec = zip_bytes.to_vec();
        let prefix = media_prefix.to_string();
        let media_items: Vec<(String, Vec<u8>)> = tokio::task::spawn_blocking(move || {
            let Ok(mut zip) = ZipArchive::new(Cursor::new(archive_vec)) else {
                return Vec::new();
            };
            let mut items = Vec::new();
            let mut total_media_bytes: usize = 0;
            for i in 0..zip.len().min(MAX_CONTAINER_ZIP_ENTRIES) {
                if items.len() >= MAX_ZIP_ENTRIES {
                    break;
                }
                if let Ok(file) = zip.by_index(i) {
                    if !file.is_dir() && file.name().starts_with(&prefix) {
                        if file.size() > MAX_ZIP_ENTRY_BYTES as u64 {
                            continue;
                        }
                        if total_media_bytes.saturating_add(file.size() as usize)
                            > MAX_ZIP_TOTAL_BYTES
                        {
                            break;
                        }
                        let name = file.name().to_string();
                        let mut buf = Vec::new();
                        if file
                            .take(MAX_ZIP_ENTRY_BYTES as u64 + 1)
                            .read_to_end(&mut buf)
                            .is_ok()
                            && buf.len() <= MAX_ZIP_ENTRY_BYTES
                        {
                            if total_media_bytes.saturating_add(buf.len()) > MAX_ZIP_TOTAL_BYTES {
                                break;
                            }
                            total_media_bytes = total_media_bytes.saturating_add(buf.len());
                            items.push((name, buf));
                        }
                    }
                }
            }
            items.sort_by(|a, b| a.0.cmp(&b.0));
            items
        })
        .await
        .unwrap_or_default();

        let mut out = String::new();
        for (entry_name, img_buf) in media_items {
            let res = self
                .ocr
                .ocr_image_with_vision_fallback(&img_buf, 60_000, true, vision, user_id, priority)
                .await;
            let trimmed = res.text.trim();
            if !trimmed.is_empty() {
                out.push_str(&format!(
                    "\n--- Embedded Image: {entry_name} ---\n{trimmed}\n"
                ));
            }
        }
        out
    }

    async fn parse_zip_archive_depth(
        &self,
        zip_bytes: &[u8],
        depth: usize,
        vision: Option<&Arc<dyn VisionOcrProvider>>,
        user_id: Option<&str>,
        priority: TaskPriority,
    ) -> String {
        if depth >= MAX_ARCHIVE_DEPTH || !zip_bytes.starts_with(b"PK") {
            return String::new();
        }
        let zip_vec = zip_bytes.to_vec();
        let entries: Vec<(String, Vec<u8>)> = tokio::task::spawn_blocking(move || {
            let Ok(mut zip) = ZipArchive::new(Cursor::new(zip_vec)) else {
                return Vec::new();
            };
            let mut list = Vec::new();
            let mut total_bytes: usize = 0;

            for i in 0..zip.len().min(MAX_CONTAINER_ZIP_ENTRIES) {
                if list.len() >= MAX_ZIP_ENTRIES {
                    break;
                }
                if let Ok(file) = zip.by_index(i) {
                    if file.is_dir() {
                        continue;
                    }
                    let raw_name = file.name().to_string();
                    let lower = raw_name.replace('\\', "/").to_lowercase();
                    let base = lower.rsplit('/').next().unwrap_or(&lower);
                    if lower.contains("__macosx")
                        || base == ".ds_store"
                        || base == "thumbs.db"
                        || base.starts_with("._")
                        || base.starts_with("~$")
                    {
                        continue;
                    }
                    // Zip-Slip check: reject raw traversal path segments (allow benign filenames like invoice..2026.pdf)
                    let has_parent_seg = raw_name
                        .replace('\\', "/")
                        .split('/')
                        .any(|seg| seg == "..");
                    if has_parent_seg || raw_name.starts_with('/') || raw_name.starts_with('\\') {
                        continue;
                    }
                    let safe_name = sanitize_zip_entry_name(&raw_name);
                    let ext = Path::new(&safe_name)
                        .extension()
                        .and_then(|e| e.to_str())
                        .unwrap_or("")
                        .to_lowercase();

                    if !is_supported_archive_ext(&ext) {
                        continue;
                    }
                    // Zip-bomb header pre-check
                    if file.size() > MAX_ZIP_ENTRY_BYTES as u64 {
                        continue;
                    }
                    if total_bytes.saturating_add(file.size() as usize) > MAX_ZIP_TOTAL_BYTES {
                        break;
                    }

                    let mut buf = Vec::new();
                    if file
                        .take(MAX_ZIP_ENTRY_BYTES as u64 + 1)
                        .read_to_end(&mut buf)
                        .is_ok()
                    {
                        if buf.len() > MAX_ZIP_ENTRY_BYTES {
                            continue;
                        }
                        total_bytes = total_bytes.saturating_add(buf.len());
                        if total_bytes > MAX_ZIP_TOTAL_BYTES {
                            break;
                        }
                        list.push((safe_name, buf));
                    }
                }
            }
            list
        })
        .await
        .unwrap_or_default();

        let mut combined = String::new();
        for (entry_name, buf) in entries {
            let ext = Path::new(&entry_name)
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_lowercase();
            let inner_txt = match ext.as_str() {
                "pdf" => {
                    self.ocr
                        .process_pdf_with_filename(&entry_name, &buf, None, None, vision, user_id, priority)
                        .await
                        .extracted_text
                }
                "tif" | "tiff" => {
                    self.ocr
                        .process_tiff_bytes(&buf, vision, user_id, priority)
                        .await
                        .extracted_text
                }
                "png" | "jpg" | "jpeg" | "webp" | "bmp" | "gif" => {
                    self.ocr
                        .process_single_image_bytes(&buf, vision, user_id, priority)
                        .await
                        .extracted_text
                }
                _ => {
                    Box::pin(self.parse_non_pdf_bytes_with_depth(
                        &entry_name,
                        &buf,
                        depth + 1,
                        vision,
                        user_id,
                        priority,
                    ))
                    .await
                    .map(|d| d.text)
                    .unwrap_or_default()
                }
            };
            if !inner_txt.trim().is_empty() {
                combined.push_str(&format!(
                    "\n--- File in Zip: {entry_name} ---\n{}\n",
                    inner_txt.trim()
                ));
            }
        }
        combined.trim().to_string()
    }

    async fn parse_eml_with_attachments(
        &self,
        bytes: &[u8],
        depth: usize,
        vision: Option<&Arc<dyn VisionOcrProvider>>,
        user_id: Option<&str>,
        priority: TaskPriority,
    ) -> String {
        let raw_buf = bytes.to_vec();
        let collect_nested = depth < MAX_ARCHIVE_DEPTH;
        let parsed = tokio::task::spawn_blocking(move || {
            let msg = MessageParser::new().parse(&raw_buf)?;
            let mut parts = Vec::new();
            if let Some(subj) = msg.subject() {
                if !subj.trim().is_empty() {
                    parts.push(format!("Subject: {}", subj.trim()));
                }
            }
            if let Some(from) = msg.from() {
                let formatted = format_address_list(from);
                if !formatted.is_empty() {
                    parts.push(format!("From: {formatted}"));
                }
            }
            if let Some(to) = msg.to() {
                let formatted = format_address_list(to);
                if !formatted.is_empty() {
                    parts.push(format!("To: {formatted}"));
                }
            }
            if let Some(cc) = msg.cc() {
                let formatted = format_address_list(cc);
                if !formatted.is_empty() {
                    parts.push(format!("Cc: {formatted}"));
                }
            }
            if let Some(dt) = msg.date() {
                parts.push(format!("Date: {}", dt.to_rfc3339()));
            }

            let body_text = msg
                .body_text(0)
                .map(|c| c.into_owned())
                .filter(|s| !s.trim().is_empty())
                .or_else(|| {
                    msg.body_html(0)
                        .map(|h| mail_parser::html_to_text(h.as_ref()))
                        .filter(|s| !s.trim().is_empty())
                })
                .unwrap_or_default();

            if !body_text.trim().is_empty() {
                parts.push(String::new());
                parts.push(body_text.trim().to_string());
            }

            let mut nested_attachments: Vec<(String, Vec<u8>)> = Vec::new();
            if collect_nested {
                let mut total_nested_bytes: usize = 0;
                for att in msg.attachments() {
                    if nested_attachments.len() >= MAX_NESTED_ATTACHMENTS {
                        break;
                    }
                    let raw_name = att.attachment_name().unwrap_or("attachment.bin");
                    let safe_name = sanitize_zip_entry_name(raw_name);
                    let data = att.decoded();
                    if data.is_empty() || data.len() > MAX_NESTED_MSG_ATTACHMENT_BYTES {
                        continue;
                    }
                    if total_nested_bytes.saturating_add(data.len()) > MAX_NESTED_TOTAL_BYTES {
                        break;
                    }
                    total_nested_bytes = total_nested_bytes.saturating_add(data.len());
                    nested_attachments.push((safe_name, data.into_owned()));
                }
            }

            Some((parts, nested_attachments))
        })
        .await
        .ok()
        .flatten();

        let Some((mut parts, nested_attachments)) = parsed else {
            return String::new();
        };

        if collect_nested {
            for (att_name, att_bytes) in nested_attachments {
                let ext = Path::new(&att_name)
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("")
                    .to_lowercase();
                if !is_supported_archive_ext(&ext) {
                    continue;
                }
                let extracted = match ext.as_str() {
                    "pdf" => {
                        self.ocr
                            .process_pdf_with_filename(&att_name, &att_bytes, None, None, vision, user_id, priority)
                            .await
                            .extracted_text
                    }
                    "tif" | "tiff" => {
                        self.ocr
                            .process_tiff_bytes(&att_bytes, vision, user_id, priority)
                            .await
                            .extracted_text
                    }
                    "png" | "jpg" | "jpeg" | "webp" | "bmp" | "gif" => {
                        self.ocr
                            .process_single_image_bytes(&att_bytes, vision, user_id, priority)
                            .await
                            .extracted_text
                    }
                    _ => {
                        Box::pin(self.parse_non_pdf_bytes_with_depth(
                            &att_name,
                            &att_bytes,
                            depth + 1,
                            vision,
                            user_id,
                            priority,
                        ))
                        .await
                        .map(|d| d.text)
                        .unwrap_or_default()
                    }
                };
                if !extracted.trim().is_empty() {
                    parts.push(format!(
                        "\n--- Attachment: {att_name} ---\n{}",
                        extracted.trim()
                    ));
                }
            }
        }

        parts.join("\n").trim().to_string()
    }

    async fn parse_msg_with_attachments(
        &self,
        bytes: &[u8],
        depth: usize,
        vision: Option<&Arc<dyn VisionOcrProvider>>,
        user_id: Option<&str>,
        priority: TaskPriority,
    ) -> String {
        let raw_buf = bytes.to_vec();
        let (mut text, attachments) =
            tokio::task::spawn_blocking(move || parse_msg_ole2_with_attachments(&raw_buf))
                .await
                .unwrap_or_default();
        if depth < MAX_ARCHIVE_DEPTH && !attachments.is_empty() {
            let mut att_names = Vec::new();
            for (name, _) in &attachments {
                att_names.push(name.clone());
            }
            if !att_names.is_empty() {
                if !text.is_empty() {
                    text.push_str("\n\n");
                }
                text.push_str(&format!("Attachments: {}", att_names.join(", ")));
            }

            for (att_name, att_bytes) in attachments {
                if att_bytes.is_empty() || att_bytes.len() > MAX_NESTED_MSG_ATTACHMENT_BYTES {
                    continue;
                }
                let ext = Path::new(&att_name)
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("")
                    .to_lowercase();
                if !is_supported_archive_ext(&ext) {
                    continue;
                }
                let extracted = match ext.as_str() {
                    "pdf" => {
                        self.ocr
                            .process_pdf_with_filename(&att_name, &att_bytes, None, None, vision, user_id, priority)
                            .await
                            .extracted_text
                    }
                    "tif" | "tiff" => {
                        self.ocr
                            .process_tiff_bytes(&att_bytes, vision, user_id, priority)
                            .await
                            .extracted_text
                    }
                    "png" | "jpg" | "jpeg" | "webp" | "bmp" | "gif" => {
                        self.ocr
                            .process_single_image_bytes(&att_bytes, vision, user_id, priority)
                            .await
                            .extracted_text
                    }
                    _ => {
                        Box::pin(self.parse_non_pdf_bytes_with_depth(
                            &att_name,
                            &att_bytes,
                            depth + 1,
                            vision,
                            user_id,
                            priority,
                        ))
                        .await
                        .map(|d| d.text)
                        .unwrap_or_default()
                    }
                };
                if !extracted.trim().is_empty() {
                    text.push_str(&format!(
                        "\n\n--- Attachment: {att_name} ---\n{}",
                        extracted.trim()
                    ));
                }
            }
        }
        text.trim().to_string()
    }
}

fn is_supported_archive_ext(ext: &str) -> bool {
    matches!(
        ext,
        "pdf"
            | "docx"
            | "doc"
            | "xlsx"
            | "xlsm"
            | "xls"
            | "xlsb"
            | "ods"
            | "odt"
            | "odp"
            | "pptx"
            | "ppt"
            | "eml"
            | "msg"
            | "rtf"
            | "txt"
            | "csv"
            | "tsv"
            | "md"
            | "html"
            | "htm"
            | "json"
            | "xml"
            | "log"
            | "tif"
            | "tiff"
            | "png"
            | "jpg"
            | "jpeg"
            | "webp"
            | "bmp"
            | "zip"
    )
}

fn format_address_list(list: mail_parser::AddressList<'_>) -> String {
    list.mailboxes()
        .filter_map(|m| match (m.name(), m.address()) {
            (Some(n), Some(a)) if !n.trim().is_empty() => Some(format!("{} <{}>", n.trim(), a)),
            (_, Some(a)) => Some(a.to_string()),
            (Some(n), None) => Some(n.to_string()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn cap_extracted_text(s: &str) -> String {
    let trimmed = s.trim();
    if trimmed.chars().count() <= MAX_EXTRACTED_CHARS {
        trimmed.to_string()
    } else {
        truncate_utf8_safe(trimmed, MAX_EXTRACTED_CHARS).to_string()
    }
}

fn decode_text_utf8_or_cp1254(bytes: &[u8]) -> String {
    if let Ok(utf8) = std::str::from_utf8(bytes) {
        return utf8.to_string();
    }
    let (cow, _, _) = WINDOWS_1254.decode(bytes);
    cow.into_owned()
}

fn read_zip_entry_capped<R: Read>(
    file: &mut zip::read::ZipFile<'_, R>,
    max_bytes: usize,
) -> Option<String> {
    if file.size() > max_bytes as u64 {
        return None;
    }
    let mut buf = Vec::new();
    if file
        .by_ref()
        .take(max_bytes as u64 + 1)
        .read_to_end(&mut buf)
        .is_err()
    {
        return None;
    }
    if buf.len() > max_bytes {
        return None;
    }
    Some(decode_text_utf8_or_cp1254(&buf))
}

fn decode_and_strip_html(bytes: &[u8]) -> String {
    let html = decode_text_utf8_or_cp1254(bytes);
    mail_parser::html_to_text(&html).trim().to_string()
}

/// Validates that a PK-prefixed ZIP container (e.g., `.xlsx`, `.xlsm`, `.xlsb`, `.ods`,
/// `.docx`, `.pptx`, `.odt`, `.odp`) stays within entry-count, per-entry decompressed
/// size (`MAX_ZIP_ENTRY_BYTES`), and cumulative decompressed size (`MAX_ZIP_TOTAL_BYTES`)
/// bounds using zero-heap-allocation streaming into `std::io::sink()`.
pub fn validate_zip_container_bounds(bytes: &[u8]) -> bool {
    if !bytes.starts_with(b"PK") {
        return false;
    }
    let Ok(mut archive) = ZipArchive::new(Cursor::new(bytes)) else {
        tracing::warn!("Rejecting malformed PK-prefixed archive");
        return false;
    };
    let entry_count = archive.len();
    if entry_count > MAX_CONTAINER_ZIP_ENTRIES {
        tracing::warn!(
            entry_count,
            max_entries = MAX_CONTAINER_ZIP_ENTRIES,
            "Rejecting ZIP container exceeding max entry count"
        );
        return false;
    }

    let max_entry = MAX_ZIP_ENTRY_BYTES as u64;
    let max_total = MAX_ZIP_TOTAL_BYTES as u64;
    let mut total_decompressed: u64 = 0;

    for i in 0..entry_count {
        let Ok(mut file) = archive.by_index(i) else {
            tracing::warn!(entry_index = i, "Rejecting unreadable ZIP container entry");
            return false;
        };
        if file.size() > max_entry {
            tracing::warn!(
                entry = file.name(),
                declared_size = file.size(),
                max_entry,
                "Rejecting ZIP container entry exceeding MAX_ZIP_ENTRY_BYTES header bound"
            );
            return false;
        }
        let Ok(copied) = std::io::copy(
            &mut file.by_ref().take(max_entry + 1),
            &mut std::io::sink(),
        ) else {
            tracing::warn!(
                entry = file.name(),
                "Rejecting ZIP container entry that failed decompression during bounds check"
            );
            return false;
        };
        if copied > max_entry {
            tracing::warn!(
                entry = file.name(),
                decompressed_bytes = copied,
                max_entry,
                "Rejecting ZIP container entry exceeding MAX_ZIP_ENTRY_BYTES decompressed bound"
            );
            return false;
        }
        total_decompressed = total_decompressed.saturating_add(copied);
        if total_decompressed > max_total {
            tracing::warn!(
                entry = file.name(),
                total_decompressed,
                max_total,
                "Rejecting ZIP container exceeding MAX_ZIP_TOTAL_BYTES cumulative bound"
            );
            return false;
        }
    }

    true
}

fn extract_calamine_sheets<RS, W>(workbook: &mut W) -> String
where
    RS: std::io::Read + std::io::Seek,
    W: Reader<RS>,
{
    let mut out = String::new();
    for sheet_name in workbook.sheet_names().to_owned() {
        if let Ok(range) = workbook.worksheet_range(&sheet_name) {
            let mut cleaned_rows: Vec<String> = Vec::new();
            for row in range.rows() {
                let cells: Vec<String> = row
                    .iter()
                    .filter_map(format_calamine_cell)
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
                if !cells.is_empty() {
                    cleaned_rows.push(cells.join(" | "));
                }
            }
            if !cleaned_rows.is_empty() {
                out.push_str(&format!("--- Sheet: {sheet_name} ---\n"));
                out.push_str(&cleaned_rows.join("\n"));
                out.push_str("\n\n");
            }
        }
    }
    out.trim().to_string()
}

pub fn parse_excel_bytes(bytes: &[u8]) -> String {
    if !bytes.starts_with(b"PK") {
        let Ok(mut xls) = open_workbook_from_rs::<Xls<_>, _>(Cursor::new(bytes)) else {
            return String::new();
        };
        return extract_calamine_sheets(&mut xls);
    }

    if !validate_zip_container_bounds(bytes) {
        return String::new();
    }
    let Ok(mut workbook) = open_workbook_auto_from_rs(Cursor::new(bytes)) else {
        return parse_xlsx_raw_xml_fallback(bytes);
    };

    let trimmed = extract_calamine_sheets(&mut workbook);
    if trimmed.is_empty() {
        parse_xlsx_raw_xml_fallback(bytes)
    } else {
        trimmed
    }
}

pub fn parse_ods_bytes(bytes: &[u8]) -> String {
    if !validate_zip_container_bounds(bytes) {
        return String::new();
    }
    if let Ok(mut workbook) = open_workbook_auto_from_rs(Cursor::new(bytes)) {
        let trimmed = extract_calamine_sheets(&mut workbook);
        if !trimmed.is_empty() {
            return trimmed;
        }
    }
    parse_ods_raw_xml_fallback(bytes)
}

fn parse_ods_raw_xml_fallback(bytes: &[u8]) -> String {
    if !bytes.starts_with(b"PK") {
        return String::new();
    }
    let Ok(mut zip) = ZipArchive::new(Cursor::new(bytes)) else {
        return String::new();
    };
    let Ok(mut f) = zip.by_name("content.xml") else {
        return String::new();
    };
    let Some(xml) = read_zip_entry_capped(&mut f, MAX_ZIP_ENTRY_BYTES) else {
        return String::new();
    };

    let mut reader = XmlReader::from_str(&xml);
    reader.config_mut().trim_text(false);
    let mut buf = Vec::new();

    let mut out = String::new();
    let mut current_sheet = String::new();
    let mut sheet_rows: Vec<String> = Vec::new();
    let mut row_cells: Vec<String> = Vec::new();
    let mut cell_text = String::new();
    let mut in_table = false;
    let mut in_row = false;
    let mut in_cell = false;
    let mut in_p = false;

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => match e.local_name().as_ref() {
                b"table" => {
                    in_table = true;
                    sheet_rows.clear();
                    current_sheet = "Sheet".to_string();
                    for attr in e.attributes().flatten() {
                        if attr.key.local_name().as_ref() == b"name" {
                            if let Ok(val) = attr.unescape_value() {
                                if !val.trim().is_empty() {
                                    current_sheet = val.trim().to_string();
                                }
                            }
                        }
                    }
                }
                b"table-row" if in_table => {
                    in_row = true;
                    row_cells.clear();
                }
                b"table-cell" if in_row => {
                    in_cell = true;
                    cell_text.clear();
                }
                b"p" if in_cell => {
                    in_p = true;
                    if !cell_text.is_empty() && !cell_text.ends_with(' ') {
                        cell_text.push(' ');
                    }
                }
                b"s" if in_p => cell_text.push(' '),
                b"tab" if in_p => cell_text.push('\t'),
                _ => {}
            },
            Ok(Event::Empty(e)) => match e.local_name().as_ref() {
                b"s" if in_p => cell_text.push(' '),
                b"tab" if in_p => cell_text.push('\t'),
                b"line-break" if in_p => cell_text.push(' '),
                _ => {}
            },
            Ok(Event::Text(e)) if in_cell && in_p => {
                if let Ok(t) = e.unescape() {
                    cell_text.push_str(&t);
                }
            }
            Ok(Event::End(e)) => match e.local_name().as_ref() {
                b"p" => in_p = false,
                b"table-cell" => {
                    if in_cell {
                        let t = cell_text.trim().to_string();
                        if !t.is_empty() {
                            row_cells.push(t);
                        }
                        in_cell = false;
                        in_p = false;
                    }
                }
                b"table-row" => {
                    if in_row {
                        if !row_cells.is_empty() {
                            sheet_rows.push(row_cells.join(" | "));
                        }
                        in_row = false;
                    }
                }
                b"table" if in_table => {
                    if !sheet_rows.is_empty() {
                        out.push_str(&format!("--- Sheet: {current_sheet} ---\n"));
                        out.push_str(&sheet_rows.join("\n"));
                        out.push_str("\n\n");
                    }
                    in_table = false;
                }
                _ => {}
            },
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    out.trim().to_string()
}

pub fn parse_odf_xml_text(bytes: &[u8], is_presentation: bool) -> String {
    if !validate_zip_container_bounds(bytes) {
        return String::new();
    }
    let Ok(mut zip) = ZipArchive::new(Cursor::new(bytes)) else {
        return String::new();
    };
    let Ok(mut f) = zip.by_name("content.xml") else {
        return String::new();
    };
    let Some(xml) = read_zip_entry_capped(&mut f, MAX_ZIP_ENTRY_BYTES) else {
        return String::new();
    };

    let mut reader = XmlReader::from_str(&xml);
    reader.config_mut().trim_text(false);
    let mut buf = Vec::new();
    let mut out = String::new();
    let mut slide_idx = 0usize;
    let mut in_text_node = false;

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => match e.local_name().as_ref() {
                b"page" if is_presentation => {
                    slide_idx += 1;
                    if !out.is_empty() && !out.ends_with('\n') {
                        out.push('\n');
                    }
                    out.push_str(&format!("\n--- Slide {slide_idx} ---\n"));
                }
                b"p" | b"h" => {
                    in_text_node = true;
                    if !out.is_empty() && !out.ends_with('\n') {
                        out.push('\n');
                    }
                }
                b"tab" if in_text_node => out.push('\t'),
                b"s" if in_text_node => out.push(' '),
                b"line-break" if in_text_node => out.push('\n'),
                _ => {}
            },
            Ok(Event::Empty(e)) => match e.local_name().as_ref() {
                b"tab" if in_text_node => out.push('\t'),
                b"s" if in_text_node => out.push(' '),
                b"line-break" if in_text_node => out.push('\n'),
                _ => {}
            },
            Ok(Event::Text(e)) if in_text_node => {
                if let Ok(t) = e.unescape() {
                    out.push_str(&t);
                }
            }
            Ok(Event::End(e)) => match e.local_name().as_ref() {
                b"p" | b"h" => {
                    in_text_node = false;
                    if !out.ends_with('\n') {
                        out.push('\n');
                    }
                }
                _ => {}
            },
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }

    out.trim().to_string()
}

pub fn parse_eml_bytes(bytes: &[u8]) -> String {
    let Some(msg) = MessageParser::new().parse(bytes) else {
        return String::new();
    };
    let mut parts = Vec::new();
    if let Some(subj) = msg.subject() {
        if !subj.trim().is_empty() {
            parts.push(format!("Subject: {}", subj.trim()));
        }
    }
    if let Some(from) = msg.from() {
        let s = format_address_list(from);
        if !s.is_empty() {
            parts.push(format!("From: {s}"));
        }
    }
    if let Some(to) = msg.to() {
        let s = format_address_list(to);
        if !s.is_empty() {
            parts.push(format!("To: {s}"));
        }
    }
    if let Some(cc) = msg.cc() {
        let s = format_address_list(cc);
        if !s.is_empty() {
            parts.push(format!("Cc: {s}"));
        }
    }
    if let Some(dt) = msg.date() {
        parts.push(format!("Date: {}", dt.to_rfc3339()));
    }
    let body = msg
        .body_text(0)
        .map(|c| c.into_owned())
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            msg.body_html(0)
                .map(|h| mail_parser::html_to_text(h.as_ref()))
                .filter(|s| !s.trim().is_empty())
        })
        .unwrap_or_default();
    if !body.trim().is_empty() {
        parts.push(String::new());
        parts.push(body.trim().to_string());
    }
    parts.join("\n").trim().to_string()
}

pub fn parse_msg_ole2(bytes: &[u8]) -> String {
    parse_msg_ole2_with_attachments(bytes).0
}

fn parse_msg_ole2_with_attachments(bytes: &[u8]) -> (String, Vec<(String, Vec<u8>)>) {
    let Ok(mut comp) = cfb::CompoundFile::open(Cursor::new(bytes)) else {
        return (String::new(), Vec::new());
    };

    let subject = read_mapi_string(&mut comp, "", "0037");
    let sender_name = read_mapi_string(&mut comp, "", "0C1A");
    let sender_email = read_mapi_string(&mut comp, "", "0C1F")
        .or_else(|| read_mapi_string(&mut comp, "", "0065"));
    let to_str = read_mapi_string(&mut comp, "", "0E04");
    let cc_str = read_mapi_string(&mut comp, "", "0E03");

    let body = read_mapi_string(&mut comp, "", "1000").or_else(|| {
        let html_raw = read_mapi_bytes(&mut comp, "", "1013001F", MAX_MAPI_PROP_BYTES)
            .map(|b| decode_utf16le_trim(&b))
            .or_else(|| {
                read_mapi_bytes(&mut comp, "", "1013001E", MAX_MAPI_PROP_BYTES)
                    .or_else(|| read_mapi_bytes(&mut comp, "", "10130102", MAX_MAPI_PROP_BYTES))
                    .map(|b| decode_text_utf8_or_cp1254(&b))
            });
        html_raw
            .map(|h| mail_parser::html_to_text(&h).trim().to_string())
            .filter(|s| !s.is_empty())
    });

    let mut out = Vec::new();
    if let Some(s) = subject {
        if !s.is_empty() {
            out.push(format!("Subject: {s}"));
        }
    }
    match (sender_name, sender_email) {
        (Some(n), Some(e)) if !n.is_empty() && !e.is_empty() => out.push(format!("From: {n} <{e}>")),
        (_, Some(e)) if !e.is_empty() => out.push(format!("From: {e}")),
        (Some(n), _) if !n.is_empty() => out.push(format!("From: {n}")),
        _ => {}
    }
    if let Some(t) = to_str {
        if !t.is_empty() {
            out.push(format!("To: {t}"));
        }
    }
    if let Some(c) = cc_str {
        if !c.is_empty() {
            out.push(format!("Cc: {c}"));
        }
    }
    if let Some(b) = body {
        if !b.is_empty() {
            out.push(String::new());
            out.push(b);
        }
    }

    // Collect attachment storages (`/__attach_version1.0_#*`)
    let mut attach_dirs: Vec<String> = Vec::new();
    if let Ok(entries) = comp.read_storage("/") {
        for entry in entries {
            if entry.is_storage() && entry.name().starts_with("__attach_version1.0_") {
                attach_dirs.push(format!("/{}", entry.name()));
            }
        }
    }
    attach_dirs.sort();

    let mut attachments = Vec::new();
    let mut total_att_bytes: usize = 0;
    for dir in attach_dirs {
        if attachments.len() >= MAX_NESTED_ATTACHMENTS {
            break;
        }
        let fname = read_mapi_string(&mut comp, &dir, "3707")
            .or_else(|| read_mapi_string(&mut comp, &dir, "3704"))
            .unwrap_or_else(|| "attachment.bin".to_string());
        let safe_name = sanitize_zip_entry_name(&fname);
        if let Some(data) =
            read_mapi_bytes(&mut comp, &dir, "37010102", MAX_NESTED_MSG_ATTACHMENT_BYTES)
        {
            if !data.is_empty() {
                if total_att_bytes.saturating_add(data.len()) > MAX_NESTED_TOTAL_BYTES {
                    break;
                }
                total_att_bytes = total_att_bytes.saturating_add(data.len());
                attachments.push((safe_name, data));
            }
        }
    }

    (out.join("\n").trim().to_string(), attachments)
}

fn read_stream_bounded<R: Read>(stream: R, max_bytes: usize) -> Option<Vec<u8>> {
    let mut buf = Vec::new();
    stream
        .take(max_bytes as u64 + 1)
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() > max_bytes {
        return None;
    }
    Some(buf)
}

fn read_mapi_bytes<R: Read + std::io::Seek>(
    comp: &mut cfb::CompoundFile<R>,
    prefix: &str,
    suffix: &str,
    max_bytes: usize,
) -> Option<Vec<u8>> {
    let path = if prefix.is_empty() {
        format!("/__substg1.0_{suffix}")
    } else {
        format!("{prefix}/__substg1.0_{suffix}")
    };
    let stream = comp.open_stream(&path).ok()?;
    read_stream_bounded(stream, max_bytes)
}

fn read_mapi_string<R: Read + std::io::Seek>(
    comp: &mut cfb::CompoundFile<R>,
    prefix: &str,
    tag_hex: &str,
) -> Option<String> {
    if let Some(b) = read_mapi_bytes(comp, prefix, &format!("{tag_hex}001F"), MAX_MAPI_PROP_BYTES) {
        let s = decode_utf16le_trim(&b);
        if !s.is_empty() {
            return Some(s);
        }
    }
    if let Some(b) = read_mapi_bytes(comp, prefix, &format!("{tag_hex}001E"), MAX_MAPI_PROP_BYTES) {
        let (cow, _, _) = WINDOWS_1254.decode(&b);
        let s = cow.trim_end_matches('\0').trim().to_string();
        if !s.is_empty() {
            return Some(s);
        }
    }
    None
}

fn decode_utf16le_trim(bytes: &[u8]) -> String {
    let u16s: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c))
        .collect();
    String::from_utf16_lossy(&u16s)
        .trim_end_matches('\0')
        .trim()
        .to_string()
}

/// Pure-Rust RTF state-machine parser supporting `\ansicpgN` (Turkish 1254, 1252, 1251, 1250),
/// consecutive `\'hh` hex byte runs, `\uN` signed 16-bit Unicode code points with `\ucN` fallback
/// skipping, and destination group filtering (`fonttbl`, `colortbl`, `stylesheet`, `pict`, etc.).
pub fn parse_rtf_bytes(bytes: &[u8]) -> String {
    let chars = bytes;
    let len = chars.len();
    let mut i = 0usize;

    #[derive(Clone, Copy)]
    struct GroupState {
        skip: bool,
        uc: usize,
    }

    let mut stack: Vec<GroupState> = vec![GroupState { skip: false, uc: 1 }];
    let mut encoding: &'static Encoding = WINDOWS_1254;
    let mut out = String::new();
    let mut hex_buf: Vec<u8> = Vec::new();
    let mut raw_non_ascii: Vec<u8> = Vec::new();
    let mut skip_fallback_chars: usize = 0;

    let flush_hex = |buf: &mut Vec<u8>, enc: &'static Encoding, dest: &mut String| {
        if !buf.is_empty() {
            let (cow, _, _) = enc.decode(buf);
            dest.push_str(&cow);
            buf.clear();
        }
    };
    let flush_raw = |buf: &mut Vec<u8>, enc: &'static Encoding, dest: &mut String| {
        if !buf.is_empty() {
            if let Ok(utf8) = std::str::from_utf8(buf) {
                dest.push_str(utf8);
            } else {
                let (cow, _, _) = enc.decode(buf);
                dest.push_str(&cow);
            }
            buf.clear();
        }
    };

    while i < len {
        let b = chars[i];
        match b {
            b'{' => {
                flush_hex(&mut hex_buf, encoding, &mut out);
                flush_raw(&mut raw_non_ascii, encoding, &mut out);
                let cur = *stack.last().unwrap_or(&GroupState { skip: false, uc: 1 });
                stack.push(cur);
                skip_fallback_chars = 0;
                i += 1;
            }
            b'}' => {
                flush_hex(&mut hex_buf, encoding, &mut out);
                flush_raw(&mut raw_non_ascii, encoding, &mut out);
                if stack.len() > 1 {
                    stack.pop();
                }
                skip_fallback_chars = 0;
                i += 1;
            }
            b'\\' => {
                i += 1;
                if i >= len {
                    break;
                }
                let next = chars[i];
                if next == b'\'' {
                    flush_raw(&mut raw_non_ascii, encoding, &mut out);
                    // Hex escape \'hh
                    if i + 2 < len {
                        if let (Some(h1), Some(h2)) =
                            (hex_val(chars[i + 1]), hex_val(chars[i + 2]))
                        {
                            let byte_val = (h1 << 4) | h2;
                            if skip_fallback_chars > 0 {
                                skip_fallback_chars -= 1;
                            } else if !stack.last().map(|g| g.skip).unwrap_or(false) {
                                hex_buf.push(byte_val);
                            }
                            i += 3;
                            continue;
                        }
                    }
                    i += 1;
                    continue;
                }

                flush_hex(&mut hex_buf, encoding, &mut out);
                flush_raw(&mut raw_non_ascii, encoding, &mut out);

                if next == b'*' {
                    if let Some(top) = stack.last_mut() {
                        top.skip = true;
                    }
                    i += 1;
                    continue;
                }

                if matches!(next, b'\\' | b'{' | b'}') {
                    if skip_fallback_chars > 0 {
                        skip_fallback_chars -= 1;
                    } else if !stack.last().map(|g| g.skip).unwrap_or(false) {
                        out.push(next as char);
                    }
                    i += 1;
                    continue;
                }

                if next == b'~' {
                    if !stack.last().map(|g| g.skip).unwrap_or(false) {
                        out.push(' ');
                    }
                    i += 1;
                    continue;
                }

                if next == b'-' || next == b'_' {
                    if !stack.last().map(|g| g.skip).unwrap_or(false) && next == b'_' {
                        out.push('-');
                    }
                    i += 1;
                    continue;
                }

                if next == b'\n' || next == b'\r' {
                    if !stack.last().map(|g| g.skip).unwrap_or(false) {
                        out.push('\n');
                    }
                    i += 1;
                    continue;
                }

                // Read control word
                let word_start = i;
                while i < len && chars[i].is_ascii_alphabetic() {
                    i += 1;
                }
                let word = std::str::from_utf8(&chars[word_start..i]).unwrap_or("");

                // Optional signed numeric parameter
                let mut param_str = String::new();
                if i < len && (chars[i] == b'-' || chars[i].is_ascii_digit()) {
                    let num_start = i;
                    if chars[i] == b'-' {
                        i += 1;
                    }
                    while i < len && chars[i].is_ascii_digit() {
                        i += 1;
                    }
                    param_str = std::str::from_utf8(&chars[num_start..i])
                        .unwrap_or("")
                        .to_string();
                }

                // Consume single optional delimiter space after control word
                if i < len && chars[i] == b' ' {
                    i += 1;
                }

                let skip = stack.last().map(|g| g.skip).unwrap_or(false);

                match word {
                    "ansicpg" => {
                        if let Ok(cp) = param_str.parse::<u32>() {
                            encoding = match cp {
                                1254 => WINDOWS_1254,
                                1252 => WINDOWS_1252,
                                1251 => WINDOWS_1251,
                                1250 => WINDOWS_1250,
                                _ => WINDOWS_1254,
                            };
                        }
                    }
                    "uc" => {
                        if let Ok(n) = param_str.parse::<usize>() {
                            if let Some(top) = stack.last_mut() {
                                top.uc = n;
                            }
                        }
                    }
                    "fonttbl" | "colortbl" | "stylesheet" | "info" | "pict" | "object"
                    | "header" | "footer" | "headerl" | "headerr" | "headerf" | "footerl"
                    | "footerr" | "footerf" | "fldinst" | "themedata" | "colorschememapping"
                    | "latentstyles" | "datastore" | "xmlnstbl" | "listtable" | "listoverridetable" => {
                        if let Some(top) = stack.last_mut() {
                            top.skip = true;
                        }
                    }
                    "u" if !skip => {
                        if let Ok(raw_n) = param_str.parse::<i32>() {
                            let code = if raw_n < 0 {
                                (raw_n + 65536) as u32
                            } else {
                                raw_n as u32
                            };
                            if let Some(ch) = char::from_u32(code) {
                                out.push(ch);
                            }
                            skip_fallback_chars = stack.last().map(|g| g.uc).unwrap_or(1);
                        }
                    }
                    "par" | "line" if !skip => out.push('\n'),
                    "tab" if !skip => out.push('\t'),
                    "emdash" if !skip => out.push('—'),
                    "endash" if !skip => out.push('–'),
                    "lquote" if !skip => out.push('‘'),
                    "rquote" if !skip => out.push('’'),
                    "ldblquote" if !skip => out.push('“'),
                    "rdblquote" if !skip => out.push('”'),
                    "bullet" if !skip => out.push('•'),
                    _ => {}
                }
            }
            b'\r' | b'\n' => {
                flush_raw(&mut raw_non_ascii, encoding, &mut out);
                i += 1;
            }
            other if other >= 0x80 => {
                flush_hex(&mut hex_buf, encoding, &mut out);
                if skip_fallback_chars > 0 {
                    skip_fallback_chars -= 1;
                } else if !stack.last().map(|g| g.skip).unwrap_or(false) {
                    raw_non_ascii.push(other);
                }
                i += 1;
            }
            other => {
                flush_hex(&mut hex_buf, encoding, &mut out);
                flush_raw(&mut raw_non_ascii, encoding, &mut out);
                if skip_fallback_chars > 0 {
                    skip_fallback_chars -= 1;
                } else if !stack.last().map(|g| g.skip).unwrap_or(false) {
                    out.push(other as char);
                }
                i += 1;
            }
        }
    }
    flush_hex(&mut hex_buf, encoding, &mut out);
    flush_raw(&mut raw_non_ascii, encoding, &mut out);
    out.trim().to_string()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn format_calamine_cell(cell: &Data) -> Option<String> {
    match cell {
        Data::Empty => None,
        Data::String(s) => Some(s.clone()),
        Data::Float(f) => {
            if f.is_finite() && f.abs() < 1e15 && f.fract() == 0.0 {
                Some(format!("{}", *f as i64))
            } else if f.is_finite() {
                Some(format!("{f}"))
            } else {
                None
            }
        }
        Data::Int(i) => Some(i.to_string()),
        Data::Bool(b) => Some(b.to_string()),
        Data::DateTime(dt) => Some(format!("{dt}")),
        Data::DateTimeIso(s) | Data::DurationIso(s) => Some(s.clone()),
        Data::Error(_) => None,
    }
}

fn parse_xlsx_raw_xml_fallback(bytes: &[u8]) -> String {
    if !bytes.starts_with(b"PK") {
        return String::new();
    }
    let Ok(mut zip) = ZipArchive::new(Cursor::new(bytes)) else {
        return String::new();
    };

    let shared_strings: Vec<String> =
        if let Ok(mut shared_file) = zip.by_name("xl/sharedStrings.xml") {
            read_zip_entry_capped(&mut shared_file, MAX_ZIP_ENTRY_BYTES)
                .map(|xml| parse_xlsx_shared_strings(&xml))
                .unwrap_or_default()
        } else {
            Vec::new()
        };

    let workbook_sheet_names: Vec<String> = if let Ok(mut wb_file) = zip.by_name("xl/workbook.xml")
    {
        read_zip_entry_capped(&mut wb_file, MAX_ZIP_ENTRY_BYTES)
            .map(|xml| parse_xlsx_workbook_sheet_names(&xml))
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    let mut sheet_entries: Vec<String> = Vec::new();
    for i in 0..zip.len() {
        if let Ok(f) = zip.by_index(i) {
            let n = f.name().to_string();
            if n.starts_with("xl/worksheets/sheet") && n.ends_with(".xml") {
                sheet_entries.push(n);
            }
        }
    }
    sheet_entries.sort_by(|a, b| {
        extract_indexed_xml_number(a, "xl/worksheets/sheet")
            .cmp(&extract_indexed_xml_number(b, "xl/worksheets/sheet"))
    });

    let mut out = String::new();
    for (idx, entry_name) in sheet_entries.iter().enumerate() {
        if let Ok(mut f) = zip.by_name(entry_name) {
            if let Some(xml) = read_zip_entry_capped(&mut f, MAX_ZIP_ENTRY_BYTES) {
                let rows = parse_xlsx_worksheet_xml(&xml, &shared_strings);
                if !rows.is_empty() {
                    let sheet_label = workbook_sheet_names
                        .get(idx)
                        .cloned()
                        .unwrap_or_else(|| format!("Sheet{}", idx + 1));
                    out.push_str(&format!("--- Sheet: {sheet_label} ---\n"));
                    out.push_str(&rows.join("\n"));
                    out.push_str("\n\n");
                }
            }
        }
    }

    if !out.trim().is_empty() {
        return out.trim().to_string();
    }

    shared_strings
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn parse_xlsx_shared_strings(xml: &str) -> Vec<String> {
    let mut reader = XmlReader::from_str(xml);
    reader.config_mut().trim_text(false);
    let mut items = Vec::new();
    let mut buf = Vec::new();
    let mut in_si = false;
    let mut in_t = false;
    let mut in_rph = false;
    let mut current = String::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => match e.local_name().as_ref() {
                b"si" => {
                    in_si = true;
                    in_t = false;
                    in_rph = false;
                    current.clear();
                }
                b"rPh" if in_si => in_rph = true,
                b"t" if in_si && !in_rph => in_t = true,
                _ => {}
            },
            Ok(Event::Empty(e)) => {
                if e.local_name().as_ref() == b"si" {
                    items.push(String::new());
                }
            }
            Ok(Event::Text(e)) if in_si && in_t && !in_rph => {
                if let Ok(txt) = e.unescape() {
                    current.push_str(&txt);
                }
            }
            Ok(Event::CData(e)) if in_si && in_t && !in_rph => {
                current.push_str(&String::from_utf8_lossy(e.as_ref()));
            }
            Ok(Event::End(e)) => match e.local_name().as_ref() {
                b"t" => in_t = false,
                b"rPh" => in_rph = false,
                b"si" if in_si => {
                    items.push(std::mem::take(&mut current));
                    in_si = false;
                }
                _ => {}
            },
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    items
}

fn parse_xlsx_workbook_sheet_names(xml: &str) -> Vec<String> {
    let mut reader = XmlReader::from_str(xml);
    let mut names = Vec::new();
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                if e.local_name().as_ref() == b"sheet" {
                    for attr in e.attributes().flatten() {
                        if attr.key.local_name().as_ref() == b"name" {
                            let val = attr
                                .unescape_value()
                                .map(|c| c.into_owned())
                                .unwrap_or_else(|_| {
                                    String::from_utf8_lossy(attr.value.as_ref()).into_owned()
                                });
                            if !val.trim().is_empty() {
                                names.push(val.trim().to_string());
                            }
                        }
                    }
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    names
}

fn parse_xlsx_worksheet_xml(xml: &str, shared_strings: &[String]) -> Vec<String> {
    let mut reader = XmlReader::from_str(xml);
    reader.config_mut().trim_text(false);
    let mut rows = Vec::new();
    let mut row_cells: Vec<String> = Vec::new();
    let mut buf = Vec::new();

    let mut in_c = false;
    let mut cell_type = String::new();
    let mut in_v = false;
    let mut in_is = false;
    let mut in_t = false;
    let mut in_rph = false;
    let mut cell_v = String::new();
    let mut cell_inline = String::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => match e.local_name().as_ref() {
                b"row" => row_cells.clear(),
                b"c" => {
                    in_c = true;
                    in_v = false;
                    in_is = false;
                    in_t = false;
                    in_rph = false;
                    cell_type.clear();
                    cell_v.clear();
                    cell_inline.clear();
                    for attr in e.attributes().flatten() {
                        if attr.key.local_name().as_ref() == b"t" {
                            cell_type = attr
                                .unescape_value()
                                .map(|c| c.into_owned())
                                .unwrap_or_else(|_| {
                                    String::from_utf8_lossy(attr.value.as_ref()).into_owned()
                                });
                        }
                    }
                }
                b"v" if in_c => in_v = true,
                b"is" if in_c => in_is = true,
                b"rPh" if in_is => in_rph = true,
                b"t" if in_c && (in_is || cell_type == "inlineStr") && !in_rph => in_t = true,
                _ => {}
            },
            Ok(Event::Text(e)) if in_c => {
                if in_v {
                    if let Ok(txt) = e.unescape() {
                        cell_v.push_str(&txt);
                    }
                } else if in_t && !in_rph {
                    if let Ok(txt) = e.unescape() {
                        cell_inline.push_str(&txt);
                    }
                }
            }
            Ok(Event::CData(e)) if in_c => {
                if in_v {
                    cell_v.push_str(&String::from_utf8_lossy(e.as_ref()));
                } else if in_t && !in_rph {
                    cell_inline.push_str(&String::from_utf8_lossy(e.as_ref()));
                }
            }
            Ok(Event::End(e)) => match e.local_name().as_ref() {
                b"v" => in_v = false,
                b"t" => in_t = false,
                b"rPh" => in_rph = false,
                b"is" => in_is = false,
                b"c" => {
                    if in_c {
                        let resolved: Option<String> = match cell_type.as_str() {
                            "s" => cell_v
                                .trim()
                                .parse::<usize>()
                                .ok()
                                .and_then(|idx| shared_strings.get(idx).cloned()),
                            "inlineStr" => Some(std::mem::take(&mut cell_inline)),
                            "b" => match cell_v.trim() {
                                "1" | "true" | "TRUE" => Some("true".to_string()),
                                "0" | "false" | "FALSE" => Some("false".to_string()),
                                other if !other.is_empty() => Some(other.to_string()),
                                _ => None,
                            },
                            "e" => None,
                            "str" => Some(std::mem::take(&mut cell_v)),
                            _ => {
                                let raw_v = cell_v.trim();
                                if !raw_v.is_empty() {
                                    match raw_v.parse::<f64>() {
                                        Ok(f)
                                            if f.is_finite()
                                                && f.abs() < 1e15
                                                && f.fract() == 0.0 =>
                                        {
                                            Some(format!("{}", f as i64))
                                        }
                                        Ok(f) if f.is_finite() => Some(format!("{f}")),
                                        Ok(_) => None,
                                        Err(_) => Some(raw_v.to_string()),
                                    }
                                } else if !cell_inline.trim().is_empty() {
                                    Some(std::mem::take(&mut cell_inline))
                                } else {
                                    None
                                }
                            }
                        };
                        if let Some(val) = resolved {
                            let trimmed = val.trim();
                            if !trimmed.is_empty() {
                                row_cells.push(trimmed.to_string());
                            }
                        }
                        in_c = false;
                        in_v = false;
                        in_is = false;
                        in_t = false;
                        in_rph = false;
                    }
                }
                b"row" if !row_cells.is_empty() => {
                    rows.push(row_cells.join(" | "));
                    row_cells.clear();
                }
                _ => {}
            },
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }

    rows
}

fn extract_indexed_xml_number<'a>(name: &'a str, prefix: &str) -> (usize, &'a str) {
    let num = name
        .strip_prefix(prefix)
        .and_then(|s| s.strip_suffix(".xml"))
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(usize::MAX);
    (num, name)
}

pub fn parse_docx_xml_text(bytes: &[u8]) -> String {
    if !validate_zip_container_bounds(bytes) {
        return String::new();
    }
    parse_docx_xml_text_inner(bytes)
}

fn parse_docx_xml_text_inner(bytes: &[u8]) -> String {
    let Ok(mut zip) = ZipArchive::new(Cursor::new(bytes)) else {
        return String::new();
    };
    let mut xml_names: Vec<String> = Vec::new();
    for i in 0..zip.len() {
        if let Ok(f) = zip.by_index(i) {
            let n = f.name().to_string();
            if n == "word/document.xml"
                || (n.starts_with("word/header") && n.ends_with(".xml"))
                || (n.starts_with("word/footer") && n.ends_with(".xml"))
                || n == "word/footnotes.xml"
                || n == "word/endnotes.xml"
            {
                xml_names.push(n);
            }
        }
    }
    xml_names.sort_by(|a, b| {
        let rank = |n: &str| {
            if n == "word/document.xml" {
                0
            } else if n.starts_with("word/header") {
                1
            } else if n == "word/footnotes.xml" {
                2
            } else if n == "word/endnotes.xml" {
                3
            } else {
                4
            }
        };
        rank(a).cmp(&rank(b)).then_with(|| a.cmp(b))
    });

    let mut sections = Vec::new();
    for name in xml_names {
        if let Ok(mut f) = zip.by_name(&name) {
            if let Some(xml) = read_zip_entry_capped(&mut f, MAX_ZIP_ENTRY_BYTES) {
                let txt = extract_xml_text_nodes(&xml, &[b"p", b"tr", b"br"]);
                if !txt.trim().is_empty() {
                    sections.push(txt.trim().to_string());
                }
            }
        }
    }
    sections.join("\n\n").trim().to_string()
}

pub fn parse_pptx_xml_text(bytes: &[u8]) -> String {
    if !bytes.starts_with(b"PK") {
        return parse_legacy_ppt_ole2_inner(bytes);
    }
    if !validate_zip_container_bounds(bytes) {
        return String::new();
    }
    parse_pptx_xml_text_inner(bytes)
}

fn parse_pptx_xml_text_inner(bytes: &[u8]) -> String {
    let Ok(mut zip) = ZipArchive::new(Cursor::new(bytes)) else {
        return String::new();
    };
    let mut slide_names: Vec<String> = Vec::new();
    let mut notes_names: Vec<String> = Vec::new();
    for i in 0..zip.len() {
        if let Ok(f) = zip.by_index(i) {
            let n = f.name().to_string();
            if n.starts_with("ppt/slides/slide") && n.ends_with(".xml") {
                slide_names.push(n);
            } else if n.starts_with("ppt/notesSlides/notesSlide") && n.ends_with(".xml") {
                notes_names.push(n);
            }
        }
    }
    slide_names.sort_by(|a, b| {
        extract_indexed_xml_number(a, "ppt/slides/slide")
            .cmp(&extract_indexed_xml_number(b, "ppt/slides/slide"))
    });
    notes_names.sort_by(|a, b| {
        extract_indexed_xml_number(a, "ppt/notesSlides/notesSlide")
            .cmp(&extract_indexed_xml_number(b, "ppt/notesSlides/notesSlide"))
    });

    let mut slides = Vec::new();
    for name in slide_names.into_iter().chain(notes_names) {
        if let Ok(mut f) = zip.by_name(&name) {
            if let Some(xml) = read_zip_entry_capped(&mut f, MAX_ZIP_ENTRY_BYTES) {
                let txt = extract_xml_text_nodes(&xml, &[b"p", b"br"]);
                if !txt.trim().is_empty() {
                    slides.push(txt.trim().to_string());
                }
            }
        }
    }
    slides.join("\n\n").trim().to_string()
}

fn extract_xml_text_nodes(xml: &str, newline_local_tags: &[&[u8]]) -> String {
    let mut reader = XmlReader::from_str(xml);
    reader.config_mut().trim_text(false);
    let mut out = String::with_capacity(xml.len() / 4);
    let mut buf = Vec::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Text(e)) => {
                if let Ok(txt) = e.unescape() {
                    out.push_str(&txt);
                }
            }
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                let local = e.local_name();
                if local.as_ref() == b"tab" || local.as_ref() == b"tc" {
                    out.push('\t');
                } else if newline_local_tags.iter().any(|t| *t == local.as_ref())
                    && !out.ends_with('\n')
                {
                    out.push('\n');
                }
            }
            Ok(Event::End(e)) => {
                let local = e.local_name();
                if newline_local_tags.iter().any(|t| *t == local.as_ref()) && !out.ends_with('\n') {
                    out.push('\n');
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    out
}

pub fn parse_legacy_doc_ole2(bytes: &[u8]) -> String {
    let Ok(mut comp) = cfb::CompoundFile::open(Cursor::new(bytes)) else {
        return String::new();
    };

    let Some(word_doc) = comp
        .open_stream("/WordDocument")
        .ok()
        .and_then(|s| read_stream_bounded(s, MAX_OLE2_STREAM_BYTES))
    else {
        return String::new();
    };
    if word_doc.len() < 0x200 {
        return String::new();
    }

    let flags = u16::from_le_bytes([word_doc[0x000A], word_doc[0x000B]]);
    let table_name = if (flags & 0x0200) != 0 {
        "/1Table"
    } else {
        "/0Table"
    };

    if word_doc.len() >= 0x01AA {
        let fc_clx = u32::from_le_bytes([
            word_doc[0x01A2],
            word_doc[0x01A3],
            word_doc[0x01A4],
            word_doc[0x01A5],
        ]) as usize;
        let lcb_clx = u32::from_le_bytes([
            word_doc[0x01A6],
            word_doc[0x01A7],
            word_doc[0x01A8],
            word_doc[0x01A9],
        ]) as usize;

        if lcb_clx > 0 {
            if let Some(table_buf) = comp
                .open_stream(table_name)
                .ok()
                .and_then(|s| read_stream_bounded(s, MAX_OLE2_STREAM_BYTES))
            {
                if let Some(clx_end) = fc_clx.checked_add(lcb_clx) {
                    if clx_end <= table_buf.len() {
                        if let Some(extracted) =
                            decode_msdoc_clx(&word_doc, &table_buf[fc_clx..clx_end])
                        {
                            if extracted.trim().chars().count() >= 10 {
                                return extracted;
                            }
                        }
                    }
                }
            }
        }
    }

    carve_readable_doc_text(&word_doc)
}

fn decode_msdoc_clx(word_doc: &[u8], mut clx: &[u8]) -> Option<String> {
    while !clx.is_empty() && clx[0] == 0x01 {
        if clx.len() < 3 {
            return None;
        }
        let cb = u16::from_le_bytes([clx[1], clx[2]]) as usize;
        let skip = 3usize.checked_add(cb)?;
        if clx.len() < skip {
            return None;
        }
        clx = &clx[skip..];
    }
    if clx.len() < 5 || clx[0] != 0x02 {
        return None;
    }
    let lcb = u32::from_le_bytes([clx[1], clx[2], clx[3], clx[4]]) as usize;
    let plc_end = 5usize.checked_add(lcb)?;
    let plc_pcd = clx.get(5..plc_end)?;
    if plc_pcd.len() < 16 || (plc_pcd.len() - 4) % 12 != 0 {
        return None;
    }
    let n = (plc_pcd.len() - 4) / 12;
    let mut out = String::new();
    let mut total_chars: usize = 0;

    for i in 0..n {
        if total_chars >= MAX_EXTRACTED_CHARS {
            break;
        }
        let cp_start = u32::from_le_bytes(plc_pcd[i * 4..i * 4 + 4].try_into().ok()?) as usize;
        let cp_end =
            u32::from_le_bytes(plc_pcd[(i + 1) * 4..(i + 1) * 4 + 4].try_into().ok()?) as usize;
        if cp_end <= cp_start {
            continue;
        }
        let remaining = MAX_EXTRACTED_CHARS.saturating_sub(total_chars);
        let char_count = (cp_end - cp_start).min(remaining);
        let pcd_offset = (n + 1) * 4 + i * 8;
        let fc_raw = u32::from_le_bytes(plc_pcd[pcd_offset + 2..pcd_offset + 6].try_into().ok()?);
        let is_compressed = (fc_raw & 0x4000_0000) != 0;
        let fc_cleared = (fc_raw & 0x3FFF_FFFF) as usize;

        if is_compressed {
            let byte_offset = fc_cleared / 2;
            if let Some(end) = byte_offset.checked_add(char_count) {
                if let Some(slice) = word_doc.get(byte_offset..end) {
                    let (cow, _, _) = WINDOWS_1254.decode(slice);
                    total_chars = total_chars.saturating_add(cow.chars().count());
                    out.push_str(&cow);
                }
            }
        } else if let Some(byte_len) = char_count.checked_mul(2) {
            if let Some(end) = fc_cleared.checked_add(byte_len) {
                if let Some(slice) = word_doc.get(fc_cleared..end) {
                    let u16s: Vec<u16> = slice
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|c| u16::from_le_bytes(*c))
                        .collect();
                    let decoded = String::from_utf16_lossy(&u16s);
                    total_chars = total_chars.saturating_add(decoded.chars().count());
                    out.push_str(&decoded);
                }
            }
        }
    }

    Some(normalize_msdoc_control_chars(&out))
}

fn normalize_msdoc_control_chars(raw: &str) -> String {
    let mut cleaned = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\r' | '\x0B' | '\x0C' => cleaned.push('\n'),
            '\x07' => cleaned.push('\t'),
            '\t' | '\n' => cleaned.push(ch),
            c if (c as u32) >= 0x20 => cleaned.push(c),
            _ => {}
        }
    }
    cleaned.trim().to_string()
}

fn carve_readable_doc_text(word_doc: &[u8]) -> String {
    let body = if word_doc.len() > 0x800 {
        &word_doc[0x800..]
    } else {
        word_doc
    };
    let u16s: Vec<u16> = body
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c))
        .collect();
    let utf16_candidate = normalize_msdoc_control_chars(&String::from_utf16_lossy(&u16s));
    let printable_utf16: String = utf16_candidate
        .lines()
        .filter(|l| l.chars().filter(|c| c.is_alphanumeric()).count() >= 4)
        .collect::<Vec<_>>()
        .join("\n");
    if printable_utf16.chars().count() >= 40 {
        return printable_utf16;
    }

    let (cp1254, _, _) = WINDOWS_1254.decode(body);
    cp1254
        .chars()
        .filter(|c| c.is_alphanumeric() || c.is_whitespace() || ".,;:-/()\"'%".contains(*c))
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn parse_legacy_ppt_ole2(bytes: &[u8]) -> String {
    if bytes.starts_with(b"PK") {
        return parse_pptx_xml_text(bytes);
    }
    parse_legacy_ppt_ole2_inner(bytes)
}

fn parse_legacy_ppt_ole2_inner(bytes: &[u8]) -> String {
    let Ok(mut comp) = cfb::CompoundFile::open(Cursor::new(bytes)) else {
        return String::new();
    };

    let opened = comp
        .open_stream("/PowerPoint Document")
        .or_else(|_| comp.open_stream("PowerPoint Document"));
    let Some(ppt_doc) = opened
        .ok()
        .and_then(|s| read_stream_bounded(s, MAX_OLE2_STREAM_BYTES))
    else {
        return String::new();
    };
    if ppt_doc.is_empty() {
        return String::new();
    }

    let mut record_blocks = Vec::new();
    let mut total_chars = 0usize;
    extract_ppt_records_text(&ppt_doc, &mut record_blocks, &mut total_chars, 0);
    // Preserve order while deduping consecutive identical blocks
    let mut seen = HashSet::new();
    record_blocks.retain(|b| seen.insert(b.clone()));
    let structured = record_blocks.join("\n\n").trim().to_string();
    if !structured.is_empty() {
        return structured;
    }

    carve_ppt_stream_text(&ppt_doc)
}

fn extract_ppt_records_text(
    buf: &[u8],
    out: &mut Vec<String>,
    total_chars: &mut usize,
    depth: usize,
) {
    if depth > 20 || *total_chars >= MAX_EXTRACTED_CHARS {
        return;
    }
    let mut pos = 0usize;
    while pos + 8 <= buf.len() && *total_chars < MAX_EXTRACTED_CHARS {
        let ver_inst = u16::from_le_bytes([buf[pos], buf[pos + 1]]);
        let rec_ver = ver_inst & 0x000F;
        let rec_type = u16::from_le_bytes([buf[pos + 2], buf[pos + 3]]);
        let rec_len =
            u32::from_le_bytes([buf[pos + 4], buf[pos + 5], buf[pos + 6], buf[pos + 7]]) as usize;
        let payload_start = pos + 8;
        let Some(payload_end) = payload_start.checked_add(rec_len) else {
            break;
        };
        if payload_end > buf.len() {
            break;
        }
        let payload = &buf[payload_start..payload_end];

        match rec_type {
            0x0FA0 => {
                let u16s: Vec<u16> = payload
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|c| u16::from_le_bytes(*c))
                    .collect();
                let s = normalize_msdoc_control_chars(&String::from_utf16_lossy(&u16s));
                if !s.is_empty() {
                    *total_chars = total_chars.saturating_add(s.chars().count());
                    out.push(s);
                }
            }
            0x0FA8 => {
                let (cow, _, _) = WINDOWS_1254.decode(payload);
                let s = normalize_msdoc_control_chars(&cow);
                if !s.is_empty() {
                    *total_chars = total_chars.saturating_add(s.chars().count());
                    out.push(s);
                }
            }
            0x0FBA => {
                let u16s: Vec<u16> = payload
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|c| u16::from_le_bytes(*c))
                    .collect();
                let s = normalize_msdoc_control_chars(&String::from_utf16_lossy(&u16s));
                if !s.is_empty() && !s.starts_with("___PPT") {
                    *total_chars = total_chars.saturating_add(s.chars().count());
                    out.push(s);
                }
            }
            0x07D5 | 0x1388 | 0x138A => {}
            _ if rec_ver == 0x000F || rec_type == 0xF00D => {
                extract_ppt_records_text(payload, out, total_chars, depth + 1);
            }
            _ => {}
        }

        pos = payload_end;
    }
}

fn is_ppt_utf16_char(u: u16) -> Option<char> {
    match u {
        0x0009 => Some('\t'),
        0x000A..=0x000D => Some('\n'),
        0x0020..=0x007E | 0x00A0..=0x017F => char::from_u32(u as u32),
        0x2013 | 0x2014 | 0x2018 | 0x2019 | 0x201C | 0x201D | 0x2022 | 0x2026 | 0x20AC | 0x20BA => {
            char::from_u32(u as u32)
        }
        _ => None,
    }
}

fn is_ppt_single_byte_text(b: u8) -> bool {
    matches!(b, b'\t' | b'\n' | b'\r' | 0x20..=0x7E)
        || matches!(
            b,
            0xC7 | 0xD0 | 0xD6 | 0xDC | 0xDD | 0xDE | 0xE7 | 0xF0 | 0xF6 | 0xFC | 0xFD | 0xFE
        )
}

fn carve_ppt_stream_text(data: &[u8]) -> String {
    let mut runs: Vec<String> = Vec::new();
    let mut i = 0usize;

    while i < data.len() {
        if i + 8 <= data.len() {
            let mut j = i;
            let mut utf16_run = String::new();
            let mut low_plane_alnum = 0usize;
            while j + 1 < data.len() {
                let u = u16::from_le_bytes([data[j], data[j + 1]]);
                if let Some(ch) = is_ppt_utf16_char(u) {
                    if u <= 0x017F && ch.is_alphanumeric() {
                        low_plane_alnum += 1;
                    }
                    utf16_run.push(ch);
                    j += 2;
                } else {
                    break;
                }
            }
            if utf16_run.chars().count() >= 4 && low_plane_alnum >= 3 {
                let trimmed = utf16_run.trim();
                if !trimmed.is_empty() {
                    runs.push(trimmed.to_string());
                }
                i = j;
                continue;
            }
        }

        if is_ppt_single_byte_text(data[i]) {
            let mut j = i;
            while j < data.len() && is_ppt_single_byte_text(data[j]) {
                j += 1;
            }
            if j - i >= 4 {
                let (cow, _, _) = WINDOWS_1254.decode(&data[i..j]);
                let norm = normalize_msdoc_control_chars(&cow);
                let alnum = norm.chars().filter(|c| c.is_alphanumeric()).count();
                if norm.chars().count() >= 4 && alnum >= 3 {
                    runs.push(norm);
                }
            }
            i = j;
            continue;
        }

        i += 1;
    }

    runs.dedup();
    runs.join("\n").trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_stream_bounded_rejects_oversized_ole2_streams() {
        let exact = vec![b'a'; 16];
        assert_eq!(
            read_stream_bounded(Cursor::new(&exact), 16).map(|v| v.len()),
            Some(16)
        );
        let oversized = vec![b'a'; 17];
        assert!(read_stream_bounded(Cursor::new(&oversized), 16).is_none());
    }

    #[test]
    fn decode_msdoc_clx_caps_amplification_and_guards_overflow() {
        // Craft a 1024-byte WordDocument buffer and a CLX piece table that repeats the same
        // 1000-char compressed slice 500 times (500,000 chars > MAX_EXTRACTED_CHARS).
        let word_doc = vec![b'A'; 1024];
        let pieces: usize = 500;
        let mut plc_pcd = Vec::new();
        for i in 0..=pieces {
            plc_pcd.extend_from_slice(&((i * 1000) as u32).to_le_bytes());
        }
        for _ in 0..pieces {
            // 8-byte PCD: 2 bytes flags, 4 bytes fc (compressed bit 0x4000_0000, offset 0), 2 bytes prm
            plc_pcd.extend_from_slice(&0u16.to_le_bytes());
            plc_pcd.extend_from_slice(&0x4000_0000u32.to_le_bytes());
            plc_pcd.extend_from_slice(&0u16.to_le_bytes());
        }
        let mut clx = vec![0x02];
        clx.extend_from_slice(&(plc_pcd.len() as u32).to_le_bytes());
        clx.extend_from_slice(&plc_pcd);

        let extracted = decode_msdoc_clx(&word_doc, &clx).expect("clx decode");
        assert_eq!(extracted.chars().count(), MAX_EXTRACTED_CHARS);
    }
}
