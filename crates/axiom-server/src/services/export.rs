use crate::services::html_email;
use crate::services::storage::sanitize_zip_entry_name;
use anyhow::{anyhow, Context, Result};
use axum::http::HeaderValue;
use axiom_shared::{fold_for_search, ExportFormat, ExportScope};
use lopdf::{dictionary, Document as LoDocument, Object, ObjectId, Stream};
use quick_xml::events::{BytesDecl, BytesEnd, BytesStart, BytesText, Event};
use quick_xml::Writer as XmlWriter;
use rust_xlsxwriter::{Format as XlsxFormat, Workbook};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::io::Cursor;
use std::io::Write as _;
use ttf_parser::{Face as TtfFace, GlyphId};
use unicode_normalization::UnicodeNormalization;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

const FONT_REGULAR_TTF: &[u8] = include_bytes!("../../assets/fonts/DejaVuSans.ttf");
const FONT_BOLD_TTF: &[u8] = include_bytes!("../../assets/fonts/DejaVuSans-Bold.ttf");
const FONT_MONO_TTF: &[u8] = include_bytes!("../../assets/fonts/DejaVuSansMono.ttf");

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum PdfFontFace {
    Regular,
    Bold,
    Mono,
}

impl PdfFontFace {
    fn pdf_res_name(self) -> &'static str {
        match self {
            Self::Regular => "F1",
            Self::Bold => "F2",
            Self::Mono => "F3",
        }
    }

    fn base_font_name(self) -> &'static str {
        match self {
            Self::Regular => "DejaVuSans",
            Self::Bold => "DejaVuSans-Bold",
            Self::Mono => "DejaVuSansMono",
        }
    }

    fn ttf_bytes(self) -> &'static [u8] {
        match self {
            Self::Regular => FONT_REGULAR_TTF,
            Self::Bold => FONT_BOLD_TTF,
            Self::Mono => FONT_MONO_TTF,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportChatMessage {
    pub id: String,
    pub role: String,
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking_content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub citations: Option<serde_json::Value>,
    pub created_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportEmailRow {
    pub id: String,
    pub account_id: String,
    pub received_at: String,
    pub from_name: String,
    pub from_address: String,
    pub to_summary: String,
    pub subject: String,
    pub folder_name: String,
    pub classification: String,
    pub priority: String,
    pub sentiment: String,
    pub is_read: bool,
    pub is_starred: bool,
    pub is_archived: bool,
    pub has_attachments: bool,
    pub ai_summary: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportActionRow {
    pub id: String,
    pub kind: String,
    pub title: String,
    pub details: String,
    pub assignee: String,
    pub priority: String,
    pub status: String,
    pub deadline_at: String,
    pub snooze_until: String,
    pub completed_at: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportContactRow {
    pub id: String,
    pub email_address: String,
    pub display_name: String,
    pub organization: String,
    pub policy: String,
    pub email_count: i64,
    pub avg_priority: f64,
    pub last_contacted_at: String,
    pub topics_summary: String,
    pub notes: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReportBundle {
    pub title: String,
    pub generated_at: String,
    pub scope: String,
    pub emails: Vec<ExportEmailRow>,
    pub actions: Vec<ExportActionRow>,
    pub contacts: Vec<ExportContactRow>,
}

#[derive(Clone, Default)]
pub struct ExportService;

impl ExportService {
    pub fn new() -> Self {
        Self
    }

    pub fn export_document(
        title: &str,
        markdown: &str,
        format: ExportFormat,
    ) -> Result<Vec<u8>> {
        let clean_title: String = title.nfc().collect();
        let clean_md: String = markdown.nfc().collect();
        match format {
            ExportFormat::Md => Ok(format!("# {clean_title}\n\n{clean_md}\n").into_bytes()),
            ExportFormat::Html => Ok(render_sanitized_html(&clean_title, &clean_md).into_bytes()),
            ExportFormat::Pdf => render_markdown_pdf(&clean_title, None, &clean_md),
            ExportFormat::Docx => render_markdown_docx(&clean_title, None, &clean_md),
            ExportFormat::Xlsx => render_document_xlsx(&clean_title, &clean_md),
            ExportFormat::Csv => Ok(render_document_csv(&clean_title, &clean_md).into_bytes()),
            ExportFormat::Json => {
                let payload = serde_json::json!({
                    "title": clean_title,
                    "content": clean_md,
                });
                Ok(serde_json::to_vec_pretty(&payload)?)
            }
        }
    }

    pub fn export_chat(
        title: &str,
        messages: &[ExportChatMessage],
        format: ExportFormat,
    ) -> Result<Vec<u8>> {
        let clean_title: String = title.nfc().collect();
        match format {
            ExportFormat::Json => {
                let payload = serde_json::json!({
                    "title": clean_title,
                    "messages": messages,
                });
                Ok(serde_json::to_vec_pretty(&payload)?)
            }
            ExportFormat::Md => Ok(format_chat_markdown(&clean_title, messages).into_bytes()),
            ExportFormat::Html => {
                let md = format_chat_markdown_body(messages);
                Ok(render_sanitized_html(&clean_title, &md).into_bytes())
            }
            ExportFormat::Pdf => {
                let md = format_chat_markdown_body(messages);
                render_markdown_pdf(&clean_title, Some("Axiom Chat Export"), &md)
            }
            ExportFormat::Docx => {
                let md = format_chat_markdown_body(messages);
                render_markdown_docx(&clean_title, Some("Axiom Chat Export"), &md)
            }
            ExportFormat::Csv | ExportFormat::Xlsx => {
                Err(anyhow!("Format '{format}' is not supported for chat export"))
            }
        }
    }

    pub fn export_report(bundle: &ReportBundle, format: ExportFormat) -> Result<Vec<u8>> {
        let scope = bundle
            .scope
            .parse::<ExportScope>()
            .unwrap_or(ExportScope::Digest);
        match format {
            ExportFormat::Json => Ok(serde_json::to_vec_pretty(bundle)?),
            ExportFormat::Md => Ok(format_report_markdown(bundle, scope).into_bytes()),
            ExportFormat::Html => {
                let md = format_report_markdown_body(bundle, scope);
                Ok(render_sanitized_html(&bundle.title, &md).into_bytes())
            }
            ExportFormat::Pdf => {
                let md = format_report_markdown_body(bundle, scope);
                let subtitle = format!("Generated: {}", bundle.generated_at);
                render_markdown_pdf(&bundle.title, Some(&subtitle), &md)
            }
            ExportFormat::Docx => {
                let md = format_report_markdown_body(bundle, scope);
                let subtitle = format!("Generated: {}", bundle.generated_at);
                render_markdown_docx(&bundle.title, Some(&subtitle), &md)
            }
            ExportFormat::Xlsx => render_report_xlsx(bundle, scope),
            ExportFormat::Csv => Ok(render_report_csv(bundle, scope).into_bytes()),
        }
    }
}

pub fn sanitize_download_filename(raw: &str, fallback: &str, ext: &str) -> String {
    let trimmed = raw.trim();
    let base = if trimmed.is_empty() { fallback } else { trimmed };
    let clean_ext = ext.trim().trim_start_matches('.');
    let mut sanitized = sanitize_zip_entry_name(base)
        .replace(['"', '\'', ';', '\r', '\n'], "_")
        .trim_matches('.')
        .to_string();
    if sanitized.is_empty() {
        sanitized = fallback.to_string();
    }
    let suffix = format!(".{clean_ext}");
    if sanitized.to_ascii_lowercase().ends_with(&suffix.to_ascii_lowercase()) {
        sanitized
    } else {
        format!("{sanitized}{suffix}")
    }
}

pub fn content_disposition_attachment(filename: &str) -> HeaderValue {
    let clean = sanitize_zip_entry_name(filename).replace(['"', '\r', '\n'], "'");
    let ascii_fallback = make_ascii_filename(&clean);
    if clean == ascii_fallback {
        let val = format!("attachment; filename=\"{clean}\"");
        HeaderValue::from_str(&val)
            .unwrap_or_else(|_| HeaderValue::from_static("attachment; filename=\"export.bin\""))
    } else {
        let encoded = percent_encode_rfc5987(&clean);
        let val = format!("attachment; filename=\"{ascii_fallback}\"; filename*=UTF-8''{encoded}");
        HeaderValue::from_str(&val)
            .unwrap_or_else(|_| HeaderValue::from_static("attachment; filename=\"export.bin\""))
    }
}

fn make_ascii_filename(s: &str) -> String {
    let folded = fold_for_search(s);
    let mut out = String::with_capacity(s.len());
    for (orig_ch, _) in s.chars().zip(std::iter::repeat(())) {
        if orig_ch.is_ascii() && !orig_ch.is_control() && orig_ch != '"' {
            out.push(orig_ch);
        } else {
            let mapped = match orig_ch {
                'ğ' | 'Ğ' => 'g',
                'ü' | 'Ü' => 'u',
                'ş' | 'Ş' => 's',
                'ı' | 'İ' => 'i',
                'ö' | 'Ö' => 'o',
                'ç' | 'Ç' => 'c',
                _ => '_',
            };
            out.push(mapped);
        }
    }
    let _ = folded;
    let trimmed = out.trim();
    if trimmed.is_empty() {
        "export.bin".to_string()
    } else {
        trimmed.to_string()
    }
}

fn percent_encode_rfc5987(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 2);
    for &b in input.as_bytes() {
        let is_unreserved = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~');
        if is_unreserved {
            out.push(b as char);
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

// ── Chat & Report Markdown Formatters ─────────────────────────────────────────

fn format_chat_markdown(title: &str, messages: &[ExportChatMessage]) -> String {
    format!("# {title}\n\n{}", format_chat_markdown_body(messages))
}

fn format_chat_markdown_body(messages: &[ExportChatMessage]) -> String {
    let mut out = String::new();
    for m in messages {
        let role_label = match m.role.as_str() {
            "user" => "USER",
            "assistant" => "ASSISTANT",
            "tool" => "TOOL",
            other => other,
        };
        let _ = writeln!(out, "### {role_label} ({})\n", m.created_at);
        if m.role == "tool" {
            let trimmed = m.content.trim();
            if trimmed.starts_with('{') || trimmed.starts_with('[') {
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) {
                    let pretty = serde_json::to_string_pretty(&val).unwrap_or_else(|_| trimmed.to_string());
                    let _ = writeln!(out, "```json\n{pretty}\n```\n");
                } else {
                    let _ = writeln!(out, "{trimmed}\n");
                }
            } else {
                let _ = writeln!(out, "{trimmed}\n");
            }
        } else {
            if let Some(ref thinking) = m.thinking_content {
                let t = thinking.trim();
                if !t.is_empty() {
                    let _ = writeln!(out, "> **Thought Process:** {}\n", t.replace('\n', " "));
                }
            }
            let _ = writeln!(out, "{}\n", m.content.trim());
        }
        if let Some(ref cits) = m.citations {
            if let Some(arr) = cits.as_array() {
                if !arr.is_empty() {
                    out.push_str("**Sources:**\n");
                    for c in arr {
                        let subj = c["subject"].as_str().unwrap_or("Email");
                        let sender = c["sender"].as_str().or_else(|| c["from"].as_str()).unwrap_or("");
                        let date = c["receivedAt"].as_str().or_else(|| c["date"].as_str()).unwrap_or("");
                        let _ = writeln!(out, "- {subj} — {sender} ({date})");
                    }
                    out.push('\n');
                }
            }
        }
        out.push_str("---\n\n");
    }
    out
}

fn format_report_markdown(bundle: &ReportBundle, scope: ExportScope) -> String {
    format!(
        "# {}\n\nGenerated: {}\n\n{}",
        bundle.title,
        bundle.generated_at,
        format_report_markdown_body(bundle, scope)
    )
}

fn md_escape_cell(s: &str) -> String {
    s.replace('|', "\\|").replace(['\r', '\n'], " ").trim().to_string()
}

fn format_report_markdown_body(bundle: &ReportBundle, scope: ExportScope) -> String {
    let mut out = String::new();
    let include_emails = matches!(scope, ExportScope::Emails | ExportScope::Digest);
    let include_actions = matches!(scope, ExportScope::Actions | ExportScope::Digest);
    let include_contacts = matches!(scope, ExportScope::Contacts | ExportScope::Digest);

    if scope == ExportScope::Digest {
        let unread = bundle.emails.iter().filter(|e| !e.is_read).count();
        let high = bundle
            .emails
            .iter()
            .filter(|e| e.priority.eq_ignore_ascii_case("high"))
            .count();
        let todo_actions = bundle
            .actions
            .iter()
            .filter(|a| a.status.eq_ignore_ascii_case("todo"))
            .count();
        let _ = writeln!(out, "## Executive Summary\n");
        let _ = writeln!(out, "- **Emails in scope:** {} ({} unread, {} high priority)", bundle.emails.len(), unread, high);
        let _ = writeln!(out, "- **Action Items in scope:** {} ({} pending)", bundle.actions.len(), todo_actions);
        let _ = writeln!(out, "- **Contacts in scope:** {}\n", bundle.contacts.len());
    }

    if include_emails {
        let _ = writeln!(out, "## Emails ({})\n", bundle.emails.len());
        if bundle.emails.is_empty() {
            out.push_str("_No emails matched the selected filters._\n\n");
        } else {
            out.push_str("| Received | From | Subject | Priority | Classification | Summary |\n");
            out.push_str("| --- | --- | --- | --- | --- | --- |\n");
            for e in bundle.emails.iter().take(500) {
                let from = if e.from_name.trim().is_empty() {
                    e.from_address.clone()
                } else {
                    format!("{} <{}>", e.from_name, e.from_address)
                };
                let _ = writeln!(
                    out,
                    "| {} | {} | {} | {} | {} | {} |",
                    md_escape_cell(&e.received_at),
                    md_escape_cell(&from),
                    md_escape_cell(&e.subject),
                    md_escape_cell(&e.priority),
                    md_escape_cell(&e.classification),
                    md_escape_cell(&e.ai_summary),
                );
            }
            out.push('\n');
        }
    }

    if include_actions {
        let _ = writeln!(out, "## Action Items ({})\n", bundle.actions.len());
        if bundle.actions.is_empty() {
            out.push_str("_No action items matched the selected filters._\n\n");
        } else {
            out.push_str("| Kind | Title | Status | Priority | Assignee | Deadline |\n");
            out.push_str("| --- | --- | --- | --- | --- | --- |\n");
            for a in bundle.actions.iter().take(500) {
                let _ = writeln!(
                    out,
                    "| {} | {} | {} | {} | {} | {} |",
                    md_escape_cell(&a.kind),
                    md_escape_cell(&a.title),
                    md_escape_cell(&a.status),
                    md_escape_cell(&a.priority),
                    md_escape_cell(&a.assignee),
                    md_escape_cell(&a.deadline_at),
                );
            }
            out.push('\n');
        }
    }

    if include_contacts {
        let _ = writeln!(out, "## Contacts ({})\n", bundle.contacts.len());
        if bundle.contacts.is_empty() {
            out.push_str("_No contacts matched the selected filters._\n\n");
        } else {
            out.push_str("| Name | Email | Organization | Policy | Emails | Topics |\n");
            out.push_str("| --- | --- | --- | --- | --- | --- |\n");
            for c in bundle.contacts.iter().take(500) {
                let _ = writeln!(
                    out,
                    "| {} | {} | {} | {} | {} | {} |",
                    md_escape_cell(&c.display_name),
                    md_escape_cell(&c.email_address),
                    md_escape_cell(&c.organization),
                    md_escape_cell(&c.policy),
                    c.email_count,
                    md_escape_cell(&c.topics_summary),
                );
            }
            out.push('\n');
        }
    }

    out
}

// ── Sanitized HTML Writer ─────────────────────────────────────────────────────

fn escape_html(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 8);
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

fn render_sanitized_html(title: &str, markdown: &str) -> String {
    let raw_html = html_email::markdown_to_document_html(markdown);
    let mut builder = ammonia::Builder::default();
    builder
        .tags([
            "h1", "h2", "h3", "h4", "h5", "h6", "p", "br", "hr", "blockquote", "pre", "code",
            "ul", "ol", "li", "table", "thead", "tbody", "tr", "th", "td", "strong", "em", "b",
            "i", "del", "s", "a", "span", "div",
        ].into_iter().collect())
        .tag_attributes(HashMap::from([("a", ["href", "title"].into_iter().collect())]))
        .url_schemes(["https", "http", "mailto"].into_iter().collect())
        .link_rel(Some("noopener noreferrer"));

    let clean_fragment = builder.clean(&raw_html).to_string();
    let safe_title = escape_html(title);

    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width, initial-scale=1" />
<title>{safe_title}</title>
<style>
  body {{ font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif; color: #111827; background: #ffffff; max-width: 920px; margin: 2rem auto; padding: 0 1.25rem; line-height: 1.6; }}
  h1, h2, h3, h4 {{ color: #0f172a; margin-top: 1.5rem; margin-bottom: 0.5rem; }}
  h1 {{ border-bottom: 2px solid #e2e8f0; padding-bottom: 0.4rem; }}
  pre {{ background: #f8fafc; border: 1px solid #e2e8f0; border-left: 3px solid #3b82f6; border-radius: 6px; padding: 0.85rem; overflow-x: auto; font-family: ui-monospace, SFMono-Regular, Menlo, monospace; font-size: 0.9rem; }}
  code {{ background: #f1f5f9; padding: 0.12rem 0.35rem; border-radius: 4px; font-family: ui-monospace, SFMono-Regular, Menlo, monospace; font-size: 0.9em; }}
  pre code {{ background: transparent; padding: 0; }}
  blockquote {{ border-left: 3px solid #94a3b8; margin: 0.85rem 0; padding: 0.25rem 0.9rem; color: #475569; background: #f8fafc; }}
  table {{ width: 100%; border-collapse: collapse; margin: 1rem 0; font-size: 0.92rem; }}
  th, td {{ border: 1px solid #cbd5e1; padding: 0.5rem 0.65rem; text-align: left; vertical-align: top; }}
  th {{ background: #f1f5f9; font-weight: 600; }}
  hr {{ border: none; border-top: 1px solid #e2e8f0; margin: 1.5rem 0; }}
  a {{ color: #2563eb; }}
</style>
</head>
<body>
<h1>{safe_title}</h1>
{clean_fragment}
</body>
</html>"#
    )
}

// ── Formula-Safe RFC 4180 CSV Writer ──────────────────────────────────────────

fn csv_neutralize_formula(raw: &str) -> Cow<'_, str> {
    let trimmed = raw.trim_start_matches([' ', '\t']);
    if raw.starts_with(['=', '+', '-', '@', '\t', '\r'])
        || trimmed.starts_with(['=', '+', '-', '@'])
    {
        Cow::Owned(format!("'{raw}"))
    } else {
        Cow::Borrowed(raw)
    }
}

fn csv_escape_cell(raw: &str) -> String {
    let safe = csv_neutralize_formula(raw);
    if safe.contains([',', '"', '\n', '\r']) {
        let escaped = safe.replace('"', "\"\"");
        format!("\"{escaped}\"")
    } else {
        safe.into_owned()
    }
}

fn push_csv_row(out: &mut String, cols: &[&str]) {
    for (idx, col) in cols.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        out.push_str(&csv_escape_cell(col));
    }
    out.push_str("\r\n");
}

fn render_report_csv(bundle: &ReportBundle, scope: ExportScope) -> String {
    let mut out = String::new();
    match scope {
        ExportScope::Emails => {
            push_csv_row(
                &mut out,
                &[
                    "id",
                    "account_id",
                    "received_at",
                    "from_name",
                    "from_address",
                    "to",
                    "subject",
                    "folder",
                    "classification",
                    "priority",
                    "sentiment",
                    "is_read",
                    "is_starred",
                    "is_archived",
                    "has_attachments",
                    "ai_summary",
                ],
            );
            for e in &bundle.emails {
                push_csv_row(
                    &mut out,
                    &[
                        &e.id,
                        &e.account_id,
                        &e.received_at,
                        &e.from_name,
                        &e.from_address,
                        &e.to_summary,
                        &e.subject,
                        &e.folder_name,
                        &e.classification,
                        &e.priority,
                        &e.sentiment,
                        if e.is_read { "true" } else { "false" },
                        if e.is_starred { "true" } else { "false" },
                        if e.is_archived { "true" } else { "false" },
                        if e.has_attachments { "true" } else { "false" },
                        &e.ai_summary,
                    ],
                );
            }
        }
        ExportScope::Actions => {
            push_csv_row(
                &mut out,
                &[
                    "id",
                    "kind",
                    "title",
                    "details",
                    "assignee",
                    "priority",
                    "status",
                    "deadline_at",
                    "snooze_until",
                    "completed_at",
                    "created_at",
                ],
            );
            for a in &bundle.actions {
                push_csv_row(
                    &mut out,
                    &[
                        &a.id,
                        &a.kind,
                        &a.title,
                        &a.details,
                        &a.assignee,
                        &a.priority,
                        &a.status,
                        &a.deadline_at,
                        &a.snooze_until,
                        &a.completed_at,
                        &a.created_at,
                    ],
                );
            }
        }
        ExportScope::Contacts => {
            push_csv_row(
                &mut out,
                &[
                    "id",
                    "email_address",
                    "display_name",
                    "organization",
                    "policy",
                    "email_count",
                    "avg_priority",
                    "last_contacted_at",
                    "topics",
                    "notes",
                ],
            );
            for c in &bundle.contacts {
                let cnt = c.email_count.to_string();
                let prio = format!("{:.2}", c.avg_priority);
                push_csv_row(
                    &mut out,
                    &[
                        &c.id,
                        &c.email_address,
                        &c.display_name,
                        &c.organization,
                        &c.policy,
                        &cnt,
                        &prio,
                        &c.last_contacted_at,
                        &c.topics_summary,
                        &c.notes,
                    ],
                );
            }
        }
        ExportScope::Digest => {
            push_csv_row(
                &mut out,
                &[
                    "record_type",
                    "id",
                    "title_or_subject",
                    "party",
                    "status_or_classification",
                    "priority",
                    "timestamp",
                    "summary_or_details",
                ],
            );
            for e in &bundle.emails {
                push_csv_row(
                    &mut out,
                    &[
                        "email",
                        &e.id,
                        &e.subject,
                        &e.from_address,
                        &e.classification,
                        &e.priority,
                        &e.received_at,
                        &e.ai_summary,
                    ],
                );
            }
            for a in &bundle.actions {
                push_csv_row(
                    &mut out,
                    &[
                        "action",
                        &a.id,
                        &a.title,
                        &a.assignee,
                        &a.status,
                        &a.priority,
                        &a.deadline_at,
                        &a.details,
                    ],
                );
            }
            for c in &bundle.contacts {
                push_csv_row(
                    &mut out,
                    &[
                        "contact",
                        &c.id,
                        &c.display_name,
                        &c.email_address,
                        &c.policy,
                        &format!("{:.2}", c.avg_priority),
                        &c.last_contacted_at,
                        &c.notes,
                    ],
                );
            }
        }
    }
    out
}

fn render_document_csv(title: &str, markdown: &str) -> String {
    let mut out = String::new();
    let blocks = parse_markdown_blocks(markdown);
    for b in &blocks {
        if let MdBlock::Table { headers, rows } = b {
            let hdr_strs: Vec<String> = headers.iter().map(|s| spans_plain_text(s)).collect();
            let hdr_refs: Vec<&str> = hdr_strs.iter().map(String::as_str).collect();
            push_csv_row(&mut out, &hdr_refs);
            for r in rows {
                let row_strs: Vec<String> = r.iter().map(|s| spans_plain_text(s)).collect();
                let row_refs: Vec<&str> = row_strs.iter().map(String::as_str).collect();
                push_csv_row(&mut out, &row_refs);
            }
            return out;
        }
    }
    push_csv_row(&mut out, &["title", "line_number", "content"]);
    for (idx, line) in markdown.lines().enumerate() {
        let num = (idx + 1).to_string();
        push_csv_row(&mut out, &[title, &num, line]);
    }
    out
}

// ── Pure-Rust Multi-Sheet XLSX Writer (rust_xlsxwriter) ───────────────────────

fn render_report_xlsx(bundle: &ReportBundle, scope: ExportScope) -> Result<Vec<u8>> {
    let mut workbook = Workbook::new();
    let header_fmt = XlsxFormat::new()
        .set_bold()
        .set_background_color(rust_xlsxwriter::Color::RGB(0xE2E8F0));
    let wrap_fmt = XlsxFormat::new().set_text_wrap();

    if matches!(scope, ExportScope::Emails | ExportScope::Digest) {
        let ws = workbook.add_worksheet();
        ws.set_name("Emails")?;
        ws.set_freeze_panes(1, 0)?;
        let headers = [
            "ID",
            "Account ID",
            "Received At",
            "From Name",
            "From Address",
            "To",
            "Subject",
            "Folder",
            "Classification",
            "Priority",
            "Sentiment",
            "Read",
            "Starred",
            "Archived",
            "Has Attachments",
            "AI Summary",
        ];
        for (c, h) in headers.iter().enumerate() {
            ws.write_string_with_format(0, c as u16, *h, &header_fmt)?;
            ws.set_column_width(c as u16, if c == 6 || c == 15 { 36.0 } else { 18.0 })?;
        }
        for (idx, e) in bundle.emails.iter().enumerate() {
            let r = (idx + 1) as u32;
            let vals: [&str; 16] = [
                &e.id,
                &e.account_id,
                &e.received_at,
                &e.from_name,
                &e.from_address,
                &e.to_summary,
                &e.subject,
                &e.folder_name,
                &e.classification,
                &e.priority,
                &e.sentiment,
                if e.is_read { "true" } else { "false" },
                if e.is_starred { "true" } else { "false" },
                if e.is_archived { "true" } else { "false" },
                if e.has_attachments { "true" } else { "false" },
                &e.ai_summary,
            ];
            for (c, v) in vals.iter().enumerate() {
                if c == 6 || c == 15 {
                    ws.write_string_with_format(r, c as u16, *v, &wrap_fmt)?;
                } else {
                    ws.write_string(r, c as u16, *v)?;
                }
            }
        }
    }

    if matches!(scope, ExportScope::Actions | ExportScope::Digest) {
        let ws = workbook.add_worksheet();
        ws.set_name("Action Items")?;
        ws.set_freeze_panes(1, 0)?;
        let headers = [
            "ID",
            "Kind",
            "Title",
            "Details",
            "Assignee",
            "Priority",
            "Status",
            "Deadline",
            "Snooze Until",
            "Completed At",
            "Created At",
        ];
        for (c, h) in headers.iter().enumerate() {
            ws.write_string_with_format(0, c as u16, *h, &header_fmt)?;
            ws.set_column_width(c as u16, if c == 2 || c == 3 { 34.0 } else { 18.0 })?;
        }
        for (idx, a) in bundle.actions.iter().enumerate() {
            let r = (idx + 1) as u32;
            let vals: [&str; 11] = [
                &a.id,
                &a.kind,
                &a.title,
                &a.details,
                &a.assignee,
                &a.priority,
                &a.status,
                &a.deadline_at,
                &a.snooze_until,
                &a.completed_at,
                &a.created_at,
            ];
            for (c, v) in vals.iter().enumerate() {
                if c == 2 || c == 3 {
                    ws.write_string_with_format(r, c as u16, *v, &wrap_fmt)?;
                } else {
                    ws.write_string(r, c as u16, *v)?;
                }
            }
        }
    }

    if matches!(scope, ExportScope::Contacts | ExportScope::Digest) {
        let ws = workbook.add_worksheet();
        ws.set_name("Contacts")?;
        ws.set_freeze_panes(1, 0)?;
        let headers = [
            "ID",
            "Email Address",
            "Display Name",
            "Organization",
            "Policy",
            "Email Count",
            "Avg Priority",
            "Last Contacted At",
            "Topics",
            "Notes",
        ];
        for (c, h) in headers.iter().enumerate() {
            ws.write_string_with_format(0, c as u16, *h, &header_fmt)?;
            ws.set_column_width(c as u16, if c == 8 || c == 9 { 32.0 } else { 18.0 })?;
        }
        for (idx, ct) in bundle.contacts.iter().enumerate() {
            let r = (idx + 1) as u32;
            let cnt_str = ct.email_count.to_string();
            let prio_str = format!("{:.2}", ct.avg_priority);
            let vals: [&str; 10] = [
                &ct.id,
                &ct.email_address,
                &ct.display_name,
                &ct.organization,
                &ct.policy,
                &cnt_str,
                &prio_str,
                &ct.last_contacted_at,
                &ct.topics_summary,
                &ct.notes,
            ];
            for (c, v) in vals.iter().enumerate() {
                if c == 8 || c == 9 {
                    ws.write_string_with_format(r, c as u16, *v, &wrap_fmt)?;
                } else {
                    ws.write_string(r, c as u16, *v)?;
                }
            }
        }
    }

    Ok(workbook.save_to_buffer()?)
}

fn sanitize_xlsx_sheet_name(title: &str, fallback: &str) -> String {
    let filtered: String = title
        .chars()
        .filter(|c| !matches!(c, '[' | ']' | '*' | '?' | '/' | '\\' | ':'))
        .collect();
    let trimmed = filtered
        .trim_matches(|c: char| c == '\'' || c.is_whitespace());
    let truncated: String = trimmed.chars().take(31).collect();
    let clean = truncated
        .trim_matches(|c: char| c == '\'' || c.is_whitespace());
    if clean.is_empty() {
        fallback.to_string()
    } else if clean.eq_ignore_ascii_case("history") {
        "History_1".to_string()
    } else {
        clean.to_string()
    }
}

fn render_document_xlsx(title: &str, markdown: &str) -> Result<Vec<u8>> {
    let mut workbook = Workbook::new();
    let header_fmt = XlsxFormat::new()
        .set_bold()
        .set_background_color(rust_xlsxwriter::Color::RGB(0xE2E8F0));

    type MdTableRef<'a> = (&'a [Vec<InlineSpan>], &'a [Vec<Vec<InlineSpan>>]);
    let blocks = parse_markdown_blocks(markdown);
    let tables: Vec<MdTableRef<'_>> = blocks
        .iter()
        .filter_map(|b| match b {
            MdBlock::Table { headers, rows } => Some((headers.as_slice(), rows.as_slice())),
            _ => None,
        })
        .collect();

    if tables.is_empty() {
        let ws = workbook.add_worksheet();
        ws.set_name(sanitize_xlsx_sheet_name(title, "Document"))?;
        ws.set_freeze_panes(1, 0)?;
        ws.write_string_with_format(0, 0, "Line", &header_fmt)?;
        ws.write_string_with_format(0, 1, "Content", &header_fmt)?;
        ws.set_column_width(1, 72.0)?;
        for (idx, line) in markdown.lines().enumerate() {
            ws.write_string((idx + 1) as u32, 0, (idx + 1).to_string())?;
            ws.write_string((idx + 1) as u32, 1, line)?;
        }
    } else {
        let mut used_names = std::collections::HashSet::new();
        for (t_idx, (headers, rows)) in tables.iter().enumerate() {
            let ws = workbook.add_worksheet();
            let base_name = if t_idx == 0 {
                sanitize_xlsx_sheet_name(title, "Document")
            } else {
                format!("Table_{}", t_idx + 1)
            };
            let mut sheet_name = base_name.clone();
            let mut suffix = 2usize;
            while !used_names.insert(sheet_name.to_ascii_lowercase()) {
                let tag = format!("_{suffix}");
                let max_stem = 31usize.saturating_sub(tag.len());
                let stem: String = base_name.chars().take(max_stem).collect();
                sheet_name = format!("{stem}{tag}");
                suffix += 1;
            }
            ws.set_name(&sheet_name)?;
            ws.set_freeze_panes(1, 0)?;
            for (c, h) in headers.iter().enumerate() {
                ws.write_string_with_format(0, c as u16, spans_plain_text(h), &header_fmt)?;
                ws.set_column_width(c as u16, 22.0)?;
            }
            for (r_idx, r) in rows.iter().enumerate() {
                for (c, cell) in r.iter().enumerate() {
                    ws.write_string((r_idx + 1) as u32, c as u16, spans_plain_text(cell))?;
                }
            }
        }

        let prose_lines: Vec<String> = blocks
            .iter()
            .filter_map(|b| match b {
                MdBlock::Table { .. } | MdBlock::HorizontalRule => None,
                MdBlock::Heading { spans, .. }
                | MdBlock::Paragraph { spans }
                | MdBlock::Blockquote { spans } => {
                    let s = spans_plain_text(spans);
                    if s.trim().is_empty() { None } else { Some(s) }
                }
                MdBlock::ListItem { spans, .. } => Some(format!("- {}", spans_plain_text(spans))),
                MdBlock::CodeBlock { lines, .. } => Some(lines.join("\n")),
            })
            .collect();
        if !prose_lines.is_empty() {
            let ws = workbook.add_worksheet();
            let mut notes_name = "Notes".to_string();
            if !used_names.insert(notes_name.to_ascii_lowercase()) {
                notes_name = "Notes_1".to_string();
            }
            ws.set_name(&notes_name)?;
            ws.set_freeze_panes(1, 0)?;
            ws.write_string_with_format(0, 0, "Line", &header_fmt)?;
            ws.write_string_with_format(0, 1, "Content", &header_fmt)?;
            ws.set_column_width(1, 72.0)?;
            for (idx, line) in prose_lines.iter().enumerate() {
                ws.write_string((idx + 1) as u32, 0, (idx + 1).to_string())?;
                ws.write_string((idx + 1) as u32, 1, line)?;
            }
        }
    }
    Ok(workbook.save_to_buffer()?)
}

// ── Markdown Block & Inline Parser (Shared by PDF & DOCX) ─────────────────────

#[derive(Debug, Clone)]
struct InlineSpan {
    text: String,
    bold: bool,
    italic: bool,
    code: bool,
}

#[derive(Debug, Clone)]
enum MdBlock {
    Heading {
        level: u8,
        spans: Vec<InlineSpan>,
    },
    Paragraph {
        spans: Vec<InlineSpan>,
    },
    ListItem {
        indent: usize,
        prefix: String,
        spans: Vec<InlineSpan>,
    },
    Blockquote {
        spans: Vec<InlineSpan>,
    },
    CodeBlock {
        lang: String,
        lines: Vec<String>,
    },
    Table {
        headers: Vec<Vec<InlineSpan>>,
        rows: Vec<Vec<Vec<InlineSpan>>>,
    },
    HorizontalRule,
}

fn spans_plain_text(spans: &[InlineSpan]) -> String {
    let mut s = String::new();
    for sp in spans {
        s.push_str(&sp.text);
    }
    s
}

fn parse_inline_spans(input: &str) -> Vec<InlineSpan> {
    let mut spans = Vec::new();
    let mut buf = String::new();
    let chars: Vec<char> = input.chars().collect();
    let n = chars.len();
    let mut i = 0;

    let flush_buf = |buf: &mut String, spans: &mut Vec<InlineSpan>| {
        if !buf.is_empty() {
            spans.push(InlineSpan {
                text: std::mem::take(buf),
                bold: false,
                italic: false,
                code: false,
            });
        }
    };

    while i < n {
        // Inline code: `...`
        if chars[i] == '`' {
            if let Some(rel_end) = chars[i + 1..].iter().position(|&c| c == '`') {
                flush_buf(&mut buf, &mut spans);
                let code_txt: String = chars[i + 1..i + 1 + rel_end].iter().collect();
                spans.push(InlineSpan {
                    text: code_txt,
                    bold: false,
                    italic: false,
                    code: true,
                });
                i += 1 + rel_end + 1;
                continue;
            }
        }
        // Bold: **...** or __...__
        if i + 1 < n
            && ((chars[i] == '*' && chars[i + 1] == '*') || (chars[i] == '_' && chars[i + 1] == '_'))
        {
            let marker = chars[i];
            if let Some(end_idx) = find_double_marker(&chars, i + 2, marker) {
                flush_buf(&mut buf, &mut spans);
                let txt: String = chars[i + 2..end_idx].iter().collect();
                spans.push(InlineSpan {
                    text: txt,
                    bold: true,
                    italic: false,
                    code: false,
                });
                i = end_idx + 2;
                continue;
            }
        }
        // Italic: *...*
        if chars[i] == '*' && (i + 1 >= n || chars[i + 1] != '*') {
            if let Some(rel_end) = chars[i + 1..].iter().position(|&c| c == '*') {
                if rel_end > 0 {
                    flush_buf(&mut buf, &mut spans);
                    let txt: String = chars[i + 1..i + 1 + rel_end].iter().collect();
                    spans.push(InlineSpan {
                        text: txt,
                        bold: false,
                        italic: true,
                        code: false,
                    });
                    i += 1 + rel_end + 1;
                    continue;
                }
            }
        }
        // Markdown link: [label](url) -> label (url)
        if chars[i] == '[' {
            if let Some(close_brack) = chars[i + 1..].iter().position(|&c| c == ']') {
                let after_brack = i + 1 + close_brack + 1;
                if after_brack < n && chars[after_brack] == '(' {
                    if let Some(close_paren) = chars[after_brack + 1..].iter().position(|&c| c == ')')
                    {
                        let label: String = chars[i + 1..i + 1 + close_brack].iter().collect();
                        let url: String = chars[after_brack + 1..after_brack + 1 + close_paren]
                            .iter()
                            .collect();
                        flush_buf(&mut buf, &mut spans);
                        spans.push(InlineSpan {
                            text: if url.trim().is_empty() {
                                label
                            } else {
                                format!("{label} ({url})")
                            },
                            bold: false,
                            italic: false,
                            code: false,
                        });
                        i = after_brack + 1 + close_paren + 1;
                        continue;
                    }
                }
            }
        }
        buf.push(chars[i]);
        i += 1;
    }
    flush_buf(&mut buf, &mut spans);
    if spans.is_empty() {
        spans.push(InlineSpan {
            text: String::new(),
            bold: false,
            italic: false,
            code: false,
        });
    }
    spans
}

fn find_double_marker(chars: &[char], start: usize, marker: char) -> Option<usize> {
    let mut i = start;
    while i + 1 < chars.len() {
        if chars[i] == marker && chars[i + 1] == marker {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn is_pipe_table_row(line: &str) -> bool {
    let t = line.trim();
    t.starts_with('|') && t.ends_with('|') && t.len() >= 3
}

fn is_pipe_separator_row(line: &str) -> bool {
    let t = line.trim();
    if !is_pipe_table_row(t) {
        return false;
    }
    let cells = split_pipe_row(t);
    !cells.is_empty()
        && cells.iter().all(|c| {
            let ct = c.trim();
            !ct.is_empty() && ct.chars().all(|ch| matches!(ch, '-' | ':')) && ct.contains('-')
        })
}

fn split_pipe_row(line: &str) -> Vec<String> {
    let t = line.trim();
    let inner = t.strip_prefix('|').unwrap_or(t);
    let inner = inner.strip_suffix('|').unwrap_or(inner);
    let mut cells = Vec::new();
    let mut cur = String::new();
    let mut prev_bs = false;
    for ch in inner.chars() {
        if ch == '\\' && !prev_bs {
            prev_bs = true;
            continue;
        }
        if ch == '|' && !prev_bs {
            cells.push(cur.trim().to_string());
            cur.clear();
        } else {
            if prev_bs && ch != '|' {
                cur.push('\\');
            }
            cur.push(ch);
        }
        prev_bs = false;
    }
    cells.push(cur.trim().to_string());
    cells
}

fn parse_markdown_blocks(markdown: &str) -> Vec<MdBlock> {
    let lines: Vec<&str> = markdown.lines().collect();
    let mut blocks = Vec::new();
    let mut i = 0;

    while i < lines.len() {
        let raw = lines[i];
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            i += 1;
            continue;
        }

        // Fenced code block
        if let Some(fence_rest) = trimmed.strip_prefix("```") {
            let lang = fence_rest.trim().to_string();
            let mut code_lines = Vec::new();
            i += 1;
            while i < lines.len() {
                if lines[i].trim().starts_with("```") {
                    i += 1;
                    break;
                }
                code_lines.push(lines[i].to_string());
                i += 1;
            }
            blocks.push(MdBlock::CodeBlock {
                lang,
                lines: code_lines,
            });
            continue;
        }

        // Horizontal rule
        if trimmed == "---" || trimmed == "***" || trimmed == "___" {
            blocks.push(MdBlock::HorizontalRule);
            i += 1;
            continue;
        }

        // Heading
        if trimmed.starts_with('#') {
            let hashes = trimmed.chars().take_while(|&c| c == '#').count();
            if (1..=6).contains(&hashes) && trimmed.chars().nth(hashes) == Some(' ') {
                let text = trimmed[hashes + 1..].trim();
                blocks.push(MdBlock::Heading {
                    level: hashes as u8,
                    spans: parse_inline_spans(text),
                });
                i += 1;
                continue;
            }
        }

        // GFM Table
        if is_pipe_table_row(trimmed)
            && i + 1 < lines.len()
            && is_pipe_separator_row(lines[i + 1])
        {
            let hdr_cells = split_pipe_row(trimmed);
            let headers: Vec<Vec<InlineSpan>> =
                hdr_cells.iter().map(|c| parse_inline_spans(c)).collect();
            i += 2;
            let mut rows = Vec::new();
            while i < lines.len() && is_pipe_table_row(lines[i]) {
                let mut r_cells = split_pipe_row(lines[i]);
                while r_cells.len() < headers.len() {
                    r_cells.push(String::new());
                }
                r_cells.truncate(headers.len());
                rows.push(r_cells.iter().map(|c| parse_inline_spans(c)).collect());
                i += 1;
            }
            blocks.push(MdBlock::Table { headers, rows });
            continue;
        }

        // Blockquote
        if let Some(q_rest) = trimmed.strip_prefix('>') {
            let mut q_buf = q_rest.trim_start().to_string();
            i += 1;
            while i < lines.len() {
                if let Some(next_q) = lines[i].trim().strip_prefix('>') {
                    if !q_buf.is_empty() {
                        q_buf.push(' ');
                    }
                    q_buf.push_str(next_q.trim_start());
                    i += 1;
                } else {
                    break;
                }
            }
            blocks.push(MdBlock::Blockquote {
                spans: parse_inline_spans(&q_buf),
            });
            continue;
        }

        // List item (unordered or ordered)
        let indent = raw.chars().take_while(|c| *c == ' ').count() / 2;
        if let Some(rest) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
            .or_else(|| trimmed.strip_prefix("• "))
        {
            blocks.push(MdBlock::ListItem {
                indent,
                prefix: "•".to_string(),
                spans: parse_inline_spans(rest),
            });
            i += 1;
            continue;
        }
        if let Some((num_prefix, rest)) = split_ordered_list(trimmed) {
            blocks.push(MdBlock::ListItem {
                indent,
                prefix: num_prefix,
                spans: parse_inline_spans(rest),
            });
            i += 1;
            continue;
        }

        // Paragraph: collect contiguous non-special lines
        let mut p_lines = vec![trimmed.to_string()];
        i += 1;
        while i < lines.len() {
            let nxt = lines[i].trim();
            if nxt.is_empty()
                || nxt.starts_with("```")
                || nxt.starts_with('#')
                || nxt.starts_with('>')
                || nxt == "---"
                || nxt == "***"
                || nxt.starts_with("- ")
                || nxt.starts_with("* ")
                || is_pipe_table_row(nxt)
                || split_ordered_list(nxt).is_some()
            {
                break;
            }
            p_lines.push(nxt.to_string());
            i += 1;
        }
        blocks.push(MdBlock::Paragraph {
            spans: parse_inline_spans(&p_lines.join(" ")),
        });
    }

    blocks
}

fn split_ordered_list(trimmed: &str) -> Option<(String, &str)> {
    let dot_idx = trimmed.find(". ")?;
    let num_part = &trimmed[..dot_idx];
    if !num_part.is_empty() && num_part.len() <= 4 && num_part.chars().all(|c| c.is_ascii_digit()) {
        Some((format!("{num_part}."), trimmed[dot_idx + 2..].trim()))
    } else {
        None
    }
}

// ── Pure-Rust UTF-8 PDF Writer (lopdf + ttf-parser) ───────────────────────────

struct FontProgram<'a> {
    face: TtfFace<'a>,
    units_per_em: f64,
    used_glyphs: BTreeMap<u16, char>,
}

impl<'a> FontProgram<'a> {
    fn new(kind: PdfFontFace) -> Result<Self> {
        let face = TtfFace::parse(kind.ttf_bytes(), 0)
            .map_err(|e| anyhow!("Failed parsing embedded TTF {:?}: {e:?}", kind.base_font_name()))?;
        let units_per_em = f64::from(face.units_per_em()).max(1.0);
        let mut used_glyphs = BTreeMap::new();
        if let Some(sp_gid) = face.glyph_index(' ') {
            used_glyphs.insert(sp_gid.0, ' ');
        }
        Ok(Self {
            face,
            units_per_em,
            used_glyphs,
        })
    }

    fn glyph_id_and_advance(&mut self, ch: char, font_size: f32) -> (u16, f32) {
        let resolved_ch = if ch == '\t' { ' ' } else { ch };
        let (gid, mapped_ch) = match self.face.glyph_index(resolved_ch) {
            Some(g) => (g.0, resolved_ch),
            None => match self.face.glyph_index('?') {
                Some(q) => (q.0, '?'),
                None => (0, resolved_ch),
            },
        };
        if gid != 0 {
            self.used_glyphs.entry(gid).or_insert(mapped_ch);
        }
        let adv_raw = self.face.glyph_hor_advance(GlyphId(gid)).unwrap_or(600);
        let w_1000 = (f64::from(adv_raw) * 1000.0 / self.units_per_em).round();
        let pt_width = (w_1000 as f32) * font_size / 1000.0;
        (gid, pt_width)
    }

    fn measure_str(&mut self, text: &str, font_size: f32) -> f32 {
        let mut w = 0.0f32;
        for ch in text.chars() {
            w += self.glyph_id_and_advance(ch, font_size).1;
        }
        w
    }

    fn encode_hex_gids(&mut self, text: &str, font_size: f32) -> (String, f32) {
        let mut hex = String::with_capacity(text.len() * 4);
        let mut total_w = 0.0f32;
        for ch in text.chars() {
            let (gid, adv) = self.glyph_id_and_advance(ch, font_size);
            let _ = write!(hex, "{gid:04X}");
            total_w += adv;
        }
        (hex, total_w)
    }
}

struct PdfFontTracker<'a> {
    regular: FontProgram<'a>,
    bold: FontProgram<'a>,
    mono: FontProgram<'a>,
    used_faces: [bool; 3],
}

impl<'a> PdfFontTracker<'a> {
    fn new() -> Result<Self> {
        Ok(Self {
            regular: FontProgram::new(PdfFontFace::Regular)?,
            bold: FontProgram::new(PdfFontFace::Bold)?,
            mono: FontProgram::new(PdfFontFace::Mono)?,
            used_faces: [true, false, false],
        })
    }

    fn face_mut(&mut self, face: PdfFontFace) -> &mut FontProgram<'a> {
        match face {
            PdfFontFace::Regular => {
                self.used_faces[0] = true;
                &mut self.regular
            }
            PdfFontFace::Bold => {
                self.used_faces[1] = true;
                &mut self.bold
            }
            PdfFontFace::Mono => {
                self.used_faces[2] = true;
                &mut self.mono
            }
        }
    }

    fn measure(&mut self, face: PdfFontFace, text: &str, font_size: f32) -> f32 {
        self.face_mut(face).measure_str(text, font_size)
    }

    fn encode(&mut self, face: PdfFontFace, text: &str, font_size: f32) -> (String, f32) {
        self.face_mut(face).encode_hex_gids(text, font_size)
    }
}

#[derive(Clone)]
struct SpanRun {
    text: String,
    face: PdfFontFace,
    size: f32,
    r: f32,
    g: f32,
    b: f32,
}

fn span_style(sp: &InlineSpan, base_face: PdfFontFace, base_size: f32) -> (PdfFontFace, f32, f32, f32, f32) {
    if sp.code {
        (PdfFontFace::Mono, (base_size - 1.0).max(8.0), 0.15, 0.25, 0.45)
    } else if sp.bold {
        (PdfFontFace::Bold, base_size, 0.08, 0.10, 0.15)
    } else if sp.italic {
        (base_face, base_size, 0.24, 0.28, 0.36)
    } else {
        (base_face, base_size, 0.10, 0.12, 0.18)
    }
}

fn push_oversized_token(
    tracker: &mut PdfFontTracker<'_>,
    tok: SpanRun,
    max_width: f32,
    lines: &mut Vec<Vec<SpanRun>>,
    cur_line: &mut Vec<SpanRun>,
    cur_w: &mut f32,
) {
    let mut part = String::new();
    let mut part_w = 0.0f32;
    for ch in tok.text.chars() {
        let cw = tracker.face_mut(tok.face).glyph_id_and_advance(ch, tok.size).1;
        if part_w + cw > max_width && !part.is_empty() {
            lines.push(vec![SpanRun {
                text: std::mem::take(&mut part),
                face: tok.face,
                size: tok.size,
                r: tok.r,
                g: tok.g,
                b: tok.b,
            }]);
            part_w = 0.0;
        }
        part.push(ch);
        part_w += cw;
    }
    if !part.is_empty() {
        cur_line.push(SpanRun {
            text: part,
            face: tok.face,
            size: tok.size,
            r: tok.r,
            g: tok.g,
            b: tok.b,
        });
        *cur_w = part_w;
    }
}

fn wrap_spans_to_lines(
    tracker: &mut PdfFontTracker<'_>,
    spans: &[InlineSpan],
    base_face: PdfFontFace,
    base_size: f32,
    max_width: f32,
) -> Vec<Vec<SpanRun>> {
    // Tokenize spans into words + spaces preserving style
    let mut tokens: Vec<SpanRun> = Vec::new();
    for sp in spans {
        let (face, size, r, g, b) = span_style(sp, base_face, base_size);
        let mut word = String::new();
        for ch in sp.text.chars() {
            if ch == ' ' || ch == '\t' {
                if !word.is_empty() {
                    tokens.push(SpanRun {
                        text: std::mem::take(&mut word),
                        face,
                        size,
                        r,
                        g,
                        b,
                    });
                }
                tokens.push(SpanRun {
                    text: " ".to_string(),
                    face,
                    size,
                    r,
                    g,
                    b,
                });
            } else {
                word.push(ch);
            }
        }
        if !word.is_empty() {
            tokens.push(SpanRun {
                text: word,
                face,
                size,
                r,
                g,
                b,
            });
        }
    }

    let mut lines: Vec<Vec<SpanRun>> = Vec::new();
    let mut cur_line: Vec<SpanRun> = Vec::new();
    let mut cur_w = 0.0f32;

    for tok in tokens {
        if tok.text == " " && cur_line.is_empty() {
            continue;
        }
        let tok_w = tracker.measure(tok.face, &tok.text, tok.size);
        if cur_w + tok_w <= max_width || cur_line.is_empty() {
            if tok_w > max_width && cur_line.is_empty() {
                push_oversized_token(
                    tracker,
                    tok,
                    max_width,
                    &mut lines,
                    &mut cur_line,
                    &mut cur_w,
                );
            } else {
                push_merged_run(&mut cur_line, tok);
                cur_w += tok_w;
            }
        } else {
            trim_trailing_space(&mut cur_line);
            if !cur_line.is_empty() {
                lines.push(std::mem::take(&mut cur_line));
            }
            cur_w = 0.0;
            if tok.text != " " {
                if tok_w > max_width {
                    push_oversized_token(
                        tracker,
                        tok,
                        max_width,
                        &mut lines,
                        &mut cur_line,
                        &mut cur_w,
                    );
                } else {
                    cur_w = tok_w;
                    cur_line.push(tok);
                }
            }
        }
    }

    trim_trailing_space(&mut cur_line);
    if !cur_line.is_empty() {
        lines.push(cur_line);
    }
    if lines.is_empty() {
        lines.push(Vec::new());
    }
    lines
}

fn push_merged_run(line: &mut Vec<SpanRun>, run: SpanRun) {
    if let Some(last) = line.last_mut() {
        if last.face == run.face
            && (last.size - run.size).abs() < 0.01
            && (last.r - run.r).abs() < 0.01
            && (last.g - run.g).abs() < 0.01
            && (last.b - run.b).abs() < 0.01
        {
            last.text.push_str(&run.text);
            return;
        }
    }
    line.push(run);
}

fn trim_trailing_space(line: &mut Vec<SpanRun>) {
    while let Some(last) = line.last_mut() {
        let trimmed = last.text.trim_end_matches(' ');
        if trimmed.is_empty() {
            line.pop();
        } else {
            if trimmed.len() != last.text.len() {
                last.text = trimmed.to_string();
            }
            break;
        }
    }
}

fn wrap_plain_line(tracker: &mut PdfFontTracker<'_>, face: PdfFontFace, size: f32, line: &str, max_width: f32) -> Vec<String> {
    if line.is_empty() {
        return vec![String::new()];
    }
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut cur_w = 0.0f32;
    for ch in line.chars() {
        let cw = tracker.face_mut(face).glyph_id_and_advance(ch, size).1;
        if cur_w + cw > max_width && !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
            cur_w = 0.0;
        }
        cur.push(ch);
        cur_w += cw;
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

struct PdfCanvas<'a> {
    tracker: PdfFontTracker<'a>,
    pages: Vec<String>,
    cur_buf: String,
    cursor_y: f32,
}

const PAGE_W: f32 = 595.28;
const PAGE_H: f32 = 841.89;
const MARGIN_X: f32 = 48.0;
const MARGIN_TOP: f32 = 54.0;
const MARGIN_BOTTOM: f32 = 54.0;
const CONTENT_W: f32 = PAGE_W - 2.0 * MARGIN_X;

impl<'a> PdfCanvas<'a> {
    fn new() -> Result<Self> {
        Ok(Self {
            tracker: PdfFontTracker::new()?,
            pages: Vec::new(),
            cur_buf: String::with_capacity(8192),
            cursor_y: PAGE_H - MARGIN_TOP,
        })
    }

    fn new_page(&mut self) {
        if !self.cur_buf.is_empty() {
            self.pages.push(std::mem::take(&mut self.cur_buf));
        }
        self.cursor_y = PAGE_H - MARGIN_TOP;
    }

    fn ensure_space(&mut self, needed: f32) {
        if self.cursor_y - needed < MARGIN_BOTTOM {
            self.new_page();
        }
    }

    fn draw_runs_line(&mut self, x: f32, y: f32, runs: &[SpanRun]) {
        if runs.is_empty() {
            return;
        }
        let mut cx = x;
        self.cur_buf.push_str("BT\n");
        for run in runs {
            let (hex, w) = self.tracker.encode(run.face, &run.text, run.size);
            if !hex.is_empty() {
                let _ = writeln!(
                    self.cur_buf,
                    "{:.3} {:.3} {:.3} rg\n/{} {:.2} Tf\n1 0 0 1 {:.2} {:.2} Tm\n<{hex}> Tj",
                    run.r,
                    run.g,
                    run.b,
                    run.face.pdf_res_name(),
                    run.size,
                    cx,
                    y
                );
            }
            cx += w;
        }
        self.cur_buf.push_str("ET\n");
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_single_text(&mut self, x: f32, y: f32, face: PdfFontFace, size: f32, r: f32, g: f32, b: f32, text: &str) {
        let (hex, _) = self.tracker.encode(face, text, size);
        if hex.is_empty() {
            return;
        }
        let _ = writeln!(
            self.cur_buf,
            "BT\n{r:.3} {g:.3} {b:.3} rg\n/{} {size:.2} Tf\n1 0 0 1 {x:.2} {y:.2} Tm\n<{hex}> Tj\nET",
            face.pdf_res_name()
        );
    }

    fn draw_rule(&mut self, x1: f32, y: f32, x2: f32) {
        let _ = writeln!(
            self.cur_buf,
            "q\n0.82 0.85 0.90 RG\n0.6 w\n{x1:.2} {y:.2} m {x2:.2} {y:.2} l S\nQ"
        );
    }

    fn finish_pages(mut self) -> (PdfFontTracker<'a>, Vec<String>) {
        if !self.cur_buf.is_empty() || self.pages.is_empty() {
            self.pages.push(std::mem::take(&mut self.cur_buf));
        }
        let total = self.pages.len();
        for (idx, page_buf) in self.pages.iter_mut().enumerate() {
            let footer = format!("Page {} / {total}", idx + 1);
            let w = self.tracker.measure(PdfFontFace::Regular, &footer, 8.5);
            let fx = PAGE_W - MARGIN_X - w;
            let fy = 26.0f32;
            let (hex, _) = self.tracker.encode(PdfFontFace::Regular, &footer, 8.5);
            let _ = writeln!(
                page_buf,
                "BT\n0.45 0.48 0.55 rg\n/F1 8.50 Tf\n1 0 0 1 {fx:.2} {fy:.2} Tm\n<{hex}> Tj\nET"
            );
        }
        (self.tracker, self.pages)
    }
}

fn render_markdown_pdf(title: &str, subtitle: Option<&str>, markdown: &str) -> Result<Vec<u8>> {
    let mut canvas = PdfCanvas::new()?;

    // Title block
    let title_spans = vec![InlineSpan {
        text: title.to_string(),
        bold: true,
        italic: false,
        code: false,
    }];
    let title_lines = wrap_spans_to_lines(&mut canvas.tracker, &title_spans, PdfFontFace::Bold, 18.0, CONTENT_W);
    for line in &title_lines {
        canvas.ensure_space(24.0);
        canvas.cursor_y -= 20.0;
        let y = canvas.cursor_y;
        canvas.draw_runs_line(MARGIN_X, y, line);
    }
    if let Some(sub) = subtitle {
        canvas.ensure_space(16.0);
        canvas.cursor_y -= 15.0;
        let y = canvas.cursor_y;
        canvas.draw_single_text(MARGIN_X, y, PdfFontFace::Regular, 9.5, 0.42, 0.46, 0.54, sub);
    }
    canvas.cursor_y -= 8.0;
    let ry = canvas.cursor_y;
    canvas.draw_rule(MARGIN_X, ry, PAGE_W - MARGIN_X);
    canvas.cursor_y -= 14.0;

    let blocks = parse_markdown_blocks(markdown);
    for block in blocks {
        match block {
            MdBlock::HorizontalRule => {
                canvas.ensure_space(18.0);
                canvas.cursor_y -= 6.0;
                let y = canvas.cursor_y;
                canvas.draw_rule(MARGIN_X, y, PAGE_W - MARGIN_X);
                canvas.cursor_y -= 10.0;
            }
            MdBlock::Heading { level, spans } => {
                let (size, line_h) = match level {
                    1 => (16.0, 21.0),
                    2 => (13.5, 18.0),
                    _ => (11.5, 16.0),
                };
                let bold_spans: Vec<InlineSpan> = spans
                    .into_iter()
                    .map(|mut s| {
                        s.bold = true;
                        s
                    })
                    .collect();
                let lines = wrap_spans_to_lines(&mut canvas.tracker, &bold_spans, PdfFontFace::Bold, size, CONTENT_W);
                canvas.ensure_space((lines.len() as f32) * line_h + 22.0); // keep_with_next
                canvas.cursor_y -= 6.0;
                for line in &lines {
                    canvas.cursor_y -= line_h;
                    let y = canvas.cursor_y;
                    canvas.draw_runs_line(MARGIN_X, y, line);
                }
                canvas.cursor_y -= 5.0;
            }
            MdBlock::Paragraph { spans } => {
                let lines = wrap_spans_to_lines(&mut canvas.tracker, &spans, PdfFontFace::Regular, 10.0, CONTENT_W);
                for line in &lines {
                    canvas.ensure_space(15.0);
                    canvas.cursor_y -= 14.5;
                    let y = canvas.cursor_y;
                    canvas.draw_runs_line(MARGIN_X, y, line);
                }
                canvas.cursor_y -= 6.0;
            }
            MdBlock::ListItem { indent, prefix, spans } => {
                let left_pad = (indent as f32) * 14.0;
                let prefix_w = 14.0;
                let avail_w = (CONTENT_W - left_pad - prefix_w).max(120.0);
                let lines = wrap_spans_to_lines(&mut canvas.tracker, &spans, PdfFontFace::Regular, 10.0, avail_w);
                for (idx, line) in lines.iter().enumerate() {
                    canvas.ensure_space(15.0);
                    canvas.cursor_y -= 14.5;
                    let y = canvas.cursor_y;
                    if idx == 0 {
                        canvas.draw_single_text(MARGIN_X + left_pad, y, PdfFontFace::Bold, 10.0, 0.20, 0.35, 0.65, &prefix);
                    }
                    canvas.draw_runs_line(MARGIN_X + left_pad + prefix_w, y, line);
                }
                canvas.cursor_y -= 3.0;
            }
            MdBlock::Blockquote { spans } => {
                let lines = wrap_spans_to_lines(&mut canvas.tracker, &spans, PdfFontFace::Regular, 9.8, CONTENT_W - 18.0);
                for line in &lines {
                    canvas.ensure_space(16.0);
                    let top_y = canvas.cursor_y;
                    canvas.cursor_y -= 14.5;
                    let y = canvas.cursor_y;
                    let _ = writeln!(
                        canvas.cur_buf,
                        "q\n0.55 0.62 0.72 rg\n{:.2} {:.2} 2.5 {:.2} re f\nQ",
                        MARGIN_X + 4.0,
                        top_y - 14.5,
                        14.5
                    );
                    canvas.draw_runs_line(MARGIN_X + 14.0, y, line);
                }
                canvas.cursor_y -= 6.0;
            }
            MdBlock::CodeBlock { lang, lines } => {
                let display_lines = if lines.is_empty() {
                    vec![String::new()]
                } else {
                    lines
                };
                let label = if lang.eq_ignore_ascii_case("mermaid") {
                    Some("MERMAID")
                } else if !lang.is_empty() {
                    Some(lang.as_str())
                } else {
                    None
                };
                if let Some(lbl) = label {
                    canvas.ensure_space(28.0);
                    canvas.cursor_y -= 12.0;
                    let y = canvas.cursor_y;
                    canvas.draw_single_text(MARGIN_X + 6.0, y, PdfFontFace::Bold, 8.0, 0.35, 0.45, 0.65, &lbl.to_ascii_uppercase());
                }
                for raw_line in display_lines {
                    let wrapped = wrap_plain_line(&mut canvas.tracker, PdfFontFace::Mono, 8.5, &raw_line, CONTENT_W - 18.0);
                    for wl in wrapped {
                        canvas.ensure_space(14.0);
                        let top_y = canvas.cursor_y;
                        canvas.cursor_y -= 12.5;
                        let y = canvas.cursor_y;
                        let _ = writeln!(
                            canvas.cur_buf,
                            "q\n0.95 0.96 0.98 rg\n{:.2} {:.2} {:.2} 13.0 re f\n0.24 0.48 0.88 rg\n{:.2} {:.2} 2.2 13.0 re f\nQ",
                            MARGIN_X,
                            top_y - 12.5,
                            CONTENT_W,
                            MARGIN_X,
                            top_y - 12.5
                        );
                        canvas.draw_single_text(MARGIN_X + 8.0, y + 2.5, PdfFontFace::Mono, 8.5, 0.12, 0.16, 0.24, &wl);
                    }
                }
                canvas.cursor_y -= 8.0;
            }
            MdBlock::Table { headers, rows } => {
                let cols = headers.len().max(1);
                let col_w = CONTENT_W / (cols as f32);
                let cell_inner_w = (col_w - 8.0).max(24.0);

                let draw_table_row = |canvas: &mut PdfCanvas<'_>, cells: &[Vec<InlineSpan>], is_header: bool| {
                    let mut wrapped_cells = Vec::with_capacity(cols);
                    let mut max_lines = 1usize;
                    for c_idx in 0..cols {
                        let cell_spans = cells.get(c_idx).cloned().unwrap_or_default();
                        let base_face = if is_header { PdfFontFace::Bold } else { PdfFontFace::Regular };
                        let wrapped = wrap_spans_to_lines(&mut canvas.tracker, &cell_spans, base_face, 8.5, cell_inner_w);
                        max_lines = max_lines.max(wrapped.len());
                        wrapped_cells.push(wrapped);
                    }
                    let line_h = 11.5f32;
                    let row_h = (max_lines as f32) * line_h + 8.0;
                    canvas.ensure_space(row_h);
                    let top_y = canvas.cursor_y;
                    let bot_y = top_y - row_h;

                    if is_header {
                        let _ = writeln!(
                            canvas.cur_buf,
                            "q\n0.92 0.94 0.97 rg\n{MARGIN_X:.2} {bot_y:.2} {CONTENT_W:.2} {row_h:.2} re f\nQ"
                        );
                    }
                    let _ = writeln!(
                        canvas.cur_buf,
                        "q\n0.82 0.84 0.88 RG\n0.5 w\n{MARGIN_X:.2} {bot_y:.2} {CONTENT_W:.2} {row_h:.2} re S"
                    );
                    for c_idx in 1..cols {
                        let vx = MARGIN_X + (c_idx as f32) * col_w;
                        let _ = writeln!(canvas.cur_buf, "{vx:.2} {bot_y:.2} m {vx:.2} {top_y:.2} l S");
                    }
                    canvas.cur_buf.push_str("Q\n");

                    for (c_idx, cell_lines) in wrapped_cells.iter().enumerate() {
                        let cx = MARGIN_X + (c_idx as f32) * col_w + 4.0;
                        for (l_idx, line) in cell_lines.iter().enumerate() {
                            let ly = top_y - 11.5 - (l_idx as f32) * line_h;
                            canvas.draw_runs_line(cx, ly, line);
                        }
                    }
                    canvas.cursor_y = bot_y;
                };

                let measure_row_height = |canvas: &mut PdfCanvas<'_>, cells: &[Vec<InlineSpan>], is_header: bool| -> f32 {
                    let mut max_lines = 1usize;
                    let base_face = if is_header { PdfFontFace::Bold } else { PdfFontFace::Regular };
                    for c_idx in 0..cols {
                        let cell_spans = cells.get(c_idx).cloned().unwrap_or_default();
                        let wrapped = wrap_spans_to_lines(&mut canvas.tracker, &cell_spans, base_face, 8.5, cell_inner_w);
                        max_lines = max_lines.max(wrapped.len());
                    }
                    (max_lines as f32) * 11.5f32 + 8.0
                };

                let header_h = measure_row_height(&mut canvas, &headers, true);
                canvas.ensure_space(header_h + 22.0);
                draw_table_row(&mut canvas, &headers, true);
                for r in rows {
                    let row_h = measure_row_height(&mut canvas, &r, false);
                    if canvas.cursor_y - row_h < MARGIN_BOTTOM {
                        canvas.new_page();
                        draw_table_row(&mut canvas, &headers, true);
                    }
                    draw_table_row(&mut canvas, &r, false);
                }
                canvas.cursor_y -= 10.0;
            }
        }
    }

    let (tracker, page_streams) = canvas.finish_pages();
    build_lopdf_document(tracker, page_streams)
}

fn build_lopdf_document(tracker: PdfFontTracker<'_>, page_streams: Vec<String>) -> Result<Vec<u8>> {
    let mut doc = LoDocument::with_version("1.4");
    let mut font_resources = lopdf::Dictionary::new();

    let faces = [
        (PdfFontFace::Regular, tracker.used_faces[0], &tracker.regular),
        (PdfFontFace::Bold, tracker.used_faces[1], &tracker.bold),
        (PdfFontFace::Mono, tracker.used_faces[2], &tracker.mono),
    ];

    for (kind, is_used, prog) in faces {
        if !is_used {
            continue;
        }
        let font_id = embed_type0_ttf_font(&mut doc, kind, prog)?;
        font_resources.set(kind.pdf_res_name(), font_id);
    }

    let resources_id = doc.add_object(dictionary! {
        "Font" => font_resources,
    });

    let pages_id = doc.new_object_id();
    let mut kids: Vec<Object> = Vec::with_capacity(page_streams.len());

    for raw_stream in page_streams {
        let mut stream = Stream::new(dictionary! {}, raw_stream.into_bytes());
        stream.compress()?;
        let content_id = doc.add_object(stream);
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), PAGE_W.into(), PAGE_H.into()],
            "Resources" => resources_id,
            "Contents" => content_id,
        });
        kids.push(page_id.into());
    }

    doc.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => kids.clone(),
            "Count" => kids.len() as i64,
        }),
    );

    let catalog_id = doc.add_object(dictionary! {
        "Type" => "Catalog",
        "Pages" => pages_id,
    });
    doc.trailer.set("Root", catalog_id);

    let mut out = Vec::new();
    doc.save_to(&mut out).context("Failed serializing PDF document")?;
    Ok(out)
}

fn embed_type0_ttf_font(
    doc: &mut LoDocument,
    kind: PdfFontFace,
    prog: &FontProgram<'_>,
) -> Result<ObjectId> {
    let ttf_bytes = kind.ttf_bytes();
    let mut font_stream = Stream::new(
        dictionary! {
            "Length1" => ttf_bytes.len() as i64,
        },
        ttf_bytes.to_vec(),
    );
    font_stream.compress()?;
    let font_file_id = doc.add_object(font_stream);

    let scale = 1000.0 / prog.units_per_em;
    let bbox = prog.face.global_bounding_box();
    let ascent = (f64::from(prog.face.ascender()) * scale).round() as i64;
    let descent = (f64::from(prog.face.descender()) * scale).round() as i64;
    let cap_height = prog
        .face
        .capital_height()
        .map(|v| (f64::from(v) * scale).round() as i64)
        .unwrap_or(ascent);

    let base_name = kind.base_font_name();
    let flags = if kind == PdfFontFace::Mono { 33 } else { 32 };
    let stem_v = if kind == PdfFontFace::Bold { 120 } else { 80 };

    let descriptor_id = doc.add_object(dictionary! {
        "Type" => "FontDescriptor",
        "FontName" => base_name,
        "Flags" => flags,
        "FontBBox" => vec![
            ((f64::from(bbox.x_min) * scale).round() as i64).into(),
            ((f64::from(bbox.y_min) * scale).round() as i64).into(),
            ((f64::from(bbox.x_max) * scale).round() as i64).into(),
            ((f64::from(bbox.y_max) * scale).round() as i64).into(),
        ],
        "ItalicAngle" => 0,
        "Ascent" => ascent,
        "Descent" => descent,
        "CapHeight" => cap_height,
        "StemV" => stem_v,
        "FontFile2" => font_file_id,
    });

    // Build /W using contiguous [first_gid [w0 w1 ...]] array syntax (avoids pdf-extract 3-tuple bug)
    let mut w_array: Vec<Object> = Vec::new();
    let mut run_start: Option<u16> = None;
    let mut run_prev: u16 = 0;
    let mut run_widths: Vec<Object> = Vec::new();

    for &gid in prog.used_glyphs.keys() {
        let adv_raw = prog.face.glyph_hor_advance(GlyphId(gid)).unwrap_or(600);
        let w_1000 = (f64::from(adv_raw) * scale).round() as i64;
        match run_start {
            Some(_start) if gid == run_prev + 1 => {
                run_widths.push(w_1000.into());
                run_prev = gid;
            }
            Some(start) => {
                w_array.push(i64::from(start).into());
                w_array.push(Object::Array(std::mem::take(&mut run_widths)));
                run_start = Some(gid);
                run_prev = gid;
                run_widths.push(w_1000.into());
            }
            None => {
                run_start = Some(gid);
                run_prev = gid;
                run_widths.push(w_1000.into());
            }
        }
    }
    if let Some(start) = run_start {
        w_array.push(i64::from(start).into());
        w_array.push(Object::Array(run_widths));
    }

    let cid_font_id = doc.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "CIDFontType2",
        "BaseFont" => base_name,
        "CIDSystemInfo" => dictionary! {
            "Registry" => Object::string_literal("Adobe"),
            "Ordering" => Object::string_literal("Identity"),
            "Supplement" => 0,
        },
        "FontDescriptor" => descriptor_id,
        "DW" => 1000,
        "W" => w_array,
        "CIDToGIDMap" => "Identity",
    });

    let cmap_bytes = build_tounicode_cmap(&prog.used_glyphs);
    let mut cmap_stream = Stream::new(dictionary! {}, cmap_bytes);
    cmap_stream.compress()?;
    let to_unicode_id = doc.add_object(cmap_stream);

    let type0_id = doc.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type0",
        "BaseFont" => base_name,
        "Encoding" => "Identity-H",
        "DescendantFonts" => vec![cid_font_id.into()],
        "ToUnicode" => to_unicode_id,
    });

    Ok(type0_id)
}

fn build_tounicode_cmap(used_glyphs: &BTreeMap<u16, char>) -> Vec<u8> {
    let mut out = String::from(
        "/CIDInit /ProcSet findresource begin\n\
         12 dict begin\n\
         begincmap\n\
         /CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n\
         /CMapName /Adobe-Identity-UCS def\n\
         /CMapType 2 def\n\
         1 begincodespacerange\n\
         <0000> <FFFF>\n\
         endcodespacerange\n",
    );

    let entries: Vec<(u16, char)> = used_glyphs.iter().map(|(&g, &c)| (g, c)).collect();
    for chunk in entries.chunks(100) {
        let _ = writeln!(out, "{} beginbfchar", chunk.len());
        for &(gid, ch) in chunk {
            let mut u16_buf = [0u16; 2];
            let units = ch.encode_utf16(&mut u16_buf);
            let mut dst_hex = String::with_capacity(units.len() * 4);
            for u in units {
                let _ = write!(dst_hex, "{u:04X}");
            }
            let _ = writeln!(out, "<{gid:04X}> <{dst_hex}>");
        }
        out.push_str("endbfchar\n");
    }

    out.push_str(
        "endcmap\n\
         CMapName currentdict /CMap defineresource pop\n\
         end\n\
         end\n",
    );
    out.into_bytes()
}

// ── Pure-Rust DOCX Writer (zip + quick-xml) ───────────────────────────────────

const DOCX_CONTENT_TYPES: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/>
  <Override PartName="/word/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.styles+xml"/>
</Types>"#;

const DOCX_RELS: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/>
</Relationships>"#;

const DOCX_DOC_RELS: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/>
</Relationships>"#;

const DOCX_STYLES: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:styles xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:style w:type="paragraph" w:default="1" w:styleId="Normal">
    <w:name w:val="Normal"/>
    <w:rPr><w:rFonts w:ascii="DejaVu Sans" w:hAnsi="DejaVu Sans"/><w:sz w:val="21"/><w:color w:val="111827"/></w:rPr>
    <w:pPr><w:spacing w:after="120" w:line="276" w:lineRule="auto"/></w:pPr>
  </w:style>
  <w:style w:type="paragraph" w:styleId="Heading1">
    <w:name w:val="heading 1"/>
    <w:basedOn w:val="Normal"/>
    <w:pPr><w:spacing w:before="240" w:after="120"/></w:pPr>
    <w:rPr><w:b/><w:sz w:val="34"/><w:color w:val="0F172A"/></w:rPr>
  </w:style>
  <w:style w:type="paragraph" w:styleId="Heading2">
    <w:name w:val="heading 2"/>
    <w:basedOn w:val="Normal"/>
    <w:pPr><w:spacing w:before="200" w:after="80"/></w:pPr>
    <w:rPr><w:b/><w:sz w:val="28"/><w:color w:val="1E293B"/></w:rPr>
  </w:style>
  <w:style w:type="paragraph" w:styleId="Heading3">
    <w:name w:val="heading 3"/>
    <w:basedOn w:val="Normal"/>
    <w:pPr><w:spacing w:before="160" w:after="60"/></w:pPr>
    <w:rPr><w:b/><w:sz w:val="24"/><w:color w:val="334155"/></w:rPr>
  </w:style>
  <w:style w:type="paragraph" w:styleId="Code">
    <w:name w:val="Code"/>
    <w:basedOn w:val="Normal"/>
    <w:pPr><w:shd w:val="clear" w:fill="F3F4F6"/><w:spacing w:after="40"/></w:pPr>
    <w:rPr><w:rFonts w:ascii="DejaVu Sans Mono" w:hAnsi="DejaVu Sans Mono"/><w:sz w:val="18"/><w:color w:val="1E293B"/></w:rPr>
  </w:style>
</w:styles>"#;

fn render_markdown_docx(title: &str, subtitle: Option<&str>, markdown: &str) -> Result<Vec<u8>> {
    let document_xml = build_docx_document_xml(title, subtitle, markdown)?;
    let mut cursor = Cursor::new(Vec::new());
    {
        let mut zip = ZipWriter::new(&mut cursor);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

        zip.start_file("[Content_Types].xml", opts)?;
        zip.write_all(DOCX_CONTENT_TYPES.as_bytes())?;

        zip.start_file("_rels/.rels", opts)?;
        zip.write_all(DOCX_RELS.as_bytes())?;

        zip.start_file("word/_rels/document.xml.rels", opts)?;
        zip.write_all(DOCX_DOC_RELS.as_bytes())?;

        zip.start_file("word/styles.xml", opts)?;
        zip.write_all(DOCX_STYLES.as_bytes())?;

        zip.start_file("word/document.xml", opts)?;
        zip.write_all(&document_xml)?;

        zip.finish()?;
    }
    Ok(cursor.into_inner())
}

fn build_docx_document_xml(title: &str, subtitle: Option<&str>, markdown: &str) -> Result<Vec<u8>> {
    let mut writer = XmlWriter::new(Cursor::new(Vec::new()));
    writer.write_event(Event::Decl(BytesDecl::new("1.0", Some("UTF-8"), Some("yes"))))?;

    let mut doc_start = BytesStart::new("w:document");
    doc_start.push_attribute((
        "xmlns:w",
        "http://schemas.openxmlformats.org/wordprocessingml/2006/main",
    ));
    writer.write_event(Event::Start(doc_start))?;
    writer.write_event(Event::Start(BytesStart::new("w:body")))?;

    write_docx_paragraph(
        &mut writer,
        Some("Heading1"),
        &[InlineSpan {
            text: title.to_string(),
            bold: true,
            italic: false,
            code: false,
        }],
        None,
    )?;
    if let Some(sub) = subtitle {
        write_docx_paragraph(
            &mut writer,
            None,
            &[InlineSpan {
                text: sub.to_string(),
                bold: false,
                italic: true,
                code: false,
            }],
            None,
        )?;
    }

    let blocks = parse_markdown_blocks(markdown);
    for b in blocks {
        match b {
            MdBlock::HorizontalRule => {
                write_docx_paragraph(
                    &mut writer,
                    None,
                    &[InlineSpan {
                        text: "────────────────────────────────────────".to_string(),
                        bold: false,
                        italic: false,
                        code: false,
                    }],
                    None,
                )?;
            }
            MdBlock::Heading { level, spans } => {
                let style = match level {
                    1 => "Heading1",
                    2 => "Heading2",
                    _ => "Heading3",
                };
                write_docx_paragraph(&mut writer, Some(style), &spans, None)?;
            }
            MdBlock::Paragraph { spans } => {
                write_docx_paragraph(&mut writer, None, &spans, None)?;
            }
            MdBlock::ListItem { indent, prefix, spans } => {
                let mut item_spans = Vec::with_capacity(spans.len() + 1);
                let pad = "  ".repeat(indent);
                item_spans.push(InlineSpan {
                    text: format!("{pad}{prefix} "),
                    bold: true,
                    italic: false,
                    code: false,
                });
                item_spans.extend(spans);
                write_docx_paragraph(&mut writer, None, &item_spans, None)?;
            }
            MdBlock::Blockquote { spans } => {
                write_docx_paragraph(&mut writer, None, &spans, Some("F8FAFC"))?;
            }
            MdBlock::CodeBlock { lang, lines } => {
                if !lang.is_empty() {
                    write_docx_paragraph(
                        &mut writer,
                        Some("Code"),
                        &[InlineSpan {
                            text: format!("[{}]", lang.to_ascii_uppercase()),
                            bold: true,
                            italic: false,
                            code: true,
                        }],
                        Some("F3F4F6"),
                    )?;
                }
                for line in lines {
                    write_docx_paragraph(
                        &mut writer,
                        Some("Code"),
                        &[InlineSpan {
                            text: line,
                            bold: false,
                            italic: false,
                            code: true,
                        }],
                        Some("F3F4F6"),
                    )?;
                }
            }
            MdBlock::Table { headers, rows } => {
                write_docx_table(&mut writer, &headers, &rows)?;
            }
        }
    }

    writer.write_event(Event::End(BytesEnd::new("w:body")))?;
    writer.write_event(Event::End(BytesEnd::new("w:document")))?;
    Ok(writer.into_inner().into_inner())
}

fn strip_xml10_illegal_chars(input: &str) -> String {
    input
        .chars()
        .filter(|&c| {
            let cp = c as u32;
            !matches!(cp, 0x00..=0x08 | 0x0B | 0x0C | 0x0E..=0x1F | 0xFFFE | 0xFFFF)
        })
        .collect()
}

fn write_docx_paragraph(
    writer: &mut XmlWriter<Cursor<Vec<u8>>>,
    style: Option<&str>,
    spans: &[InlineSpan],
    shading_fill: Option<&str>,
) -> Result<()> {
    writer.write_event(Event::Start(BytesStart::new("w:p")))?;
    if style.is_some() || shading_fill.is_some() {
        writer.write_event(Event::Start(BytesStart::new("w:pPr")))?;
        if let Some(st) = style {
            let mut ps = BytesStart::new("w:pStyle");
            ps.push_attribute(("w:val", st));
            writer.write_event(Event::Empty(ps))?;
        }
        if let Some(fill) = shading_fill {
            let mut shd = BytesStart::new("w:shd");
            shd.push_attribute(("w:val", "clear"));
            shd.push_attribute(("w:fill", fill));
            writer.write_event(Event::Empty(shd))?;
        }
        writer.write_event(Event::End(BytesEnd::new("w:pPr")))?;
    }

    for sp in spans {
        writer.write_event(Event::Start(BytesStart::new("w:r")))?;
        if sp.bold || sp.italic || sp.code {
            writer.write_event(Event::Start(BytesStart::new("w:rPr")))?;
            if sp.bold {
                writer.write_event(Event::Empty(BytesStart::new("w:b")))?;
            }
            if sp.italic {
                writer.write_event(Event::Empty(BytesStart::new("w:i")))?;
            }
            if sp.code {
                let mut rf = BytesStart::new("w:rFonts");
                rf.push_attribute(("w:ascii", "DejaVu Sans Mono"));
                rf.push_attribute(("w:hAnsi", "DejaVu Sans Mono"));
                writer.write_event(Event::Empty(rf))?;
                let mut shd = BytesStart::new("w:shd");
                shd.push_attribute(("w:val", "clear"));
                shd.push_attribute(("w:fill", "F3F4F6"));
                writer.write_event(Event::Empty(shd))?;
            }
            writer.write_event(Event::End(BytesEnd::new("w:rPr")))?;
        }
        let mut wt = BytesStart::new("w:t");
        wt.push_attribute(("xml:space", "preserve"));
        writer.write_event(Event::Start(wt))?;
        let clean_text = strip_xml10_illegal_chars(&sp.text);
        writer.write_event(Event::Text(BytesText::new(&clean_text)))?;
        writer.write_event(Event::End(BytesEnd::new("w:t")))?;
        writer.write_event(Event::End(BytesEnd::new("w:r")))?;
    }

    writer.write_event(Event::End(BytesEnd::new("w:p")))?;
    Ok(())
}

fn write_docx_table(
    writer: &mut XmlWriter<Cursor<Vec<u8>>>,
    headers: &[Vec<InlineSpan>],
    rows: &[Vec<Vec<InlineSpan>>],
) -> Result<()> {
    let cols = headers.len().max(1);
    let col_w = (9000 / cols).to_string();

    writer.write_event(Event::Start(BytesStart::new("w:tbl")))?;
    writer.write_event(Event::Start(BytesStart::new("w:tblPr")))?;
    let borders = BytesStart::new("w:tblBorders");
    writer.write_event(Event::Start(borders.borrow()))?;
    for side in ["w:top", "w:left", "w:bottom", "w:right", "w:insideH", "w:insideV"] {
        let mut b = BytesStart::new(side);
        b.push_attribute(("w:val", "single"));
        b.push_attribute(("w:sz", "4"));
        b.push_attribute(("w:color", "CBD5E1"));
        writer.write_event(Event::Empty(b))?;
    }
    writer.write_event(Event::End(BytesEnd::new("w:tblBorders")))?;
    writer.write_event(Event::End(BytesEnd::new("w:tblPr")))?;

    writer.write_event(Event::Start(BytesStart::new("w:tblGrid")))?;
    for _ in 0..cols {
        let mut gc = BytesStart::new("w:gridCol");
        gc.push_attribute(("w:w", col_w.as_str()));
        writer.write_event(Event::Empty(gc))?;
    }
    writer.write_event(Event::End(BytesEnd::new("w:tblGrid")))?;

    // Header row
    write_docx_table_row(writer, headers, cols, true)?;
    for row in rows {
        write_docx_table_row(writer, row, cols, false)?;
    }
    writer.write_event(Event::End(BytesEnd::new("w:tbl")))?;
    Ok(())
}

fn write_docx_table_row(
    writer: &mut XmlWriter<Cursor<Vec<u8>>>,
    cells: &[Vec<InlineSpan>],
    cols: usize,
    is_header: bool,
) -> Result<()> {
    writer.write_event(Event::Start(BytesStart::new("w:tr")))?;
    for c_idx in 0..cols {
        writer.write_event(Event::Start(BytesStart::new("w:tc")))?;
        if is_header {
            writer.write_event(Event::Start(BytesStart::new("w:tcPr")))?;
            let mut shd = BytesStart::new("w:shd");
            shd.push_attribute(("w:val", "clear"));
            shd.push_attribute(("w:fill", "E5E7EB"));
            writer.write_event(Event::Empty(shd))?;
            writer.write_event(Event::End(BytesEnd::new("w:tcPr")))?;
        }
        let mut cell_spans = cells.get(c_idx).cloned().unwrap_or_default();
        if is_header {
            for sp in &mut cell_spans {
                sp.bold = true;
            }
        }
        write_docx_paragraph(writer, None, &cell_spans, None)?;
        writer.write_event(Event::End(BytesEnd::new("w:tc")))?;
    }
    writer.write_event(Event::End(BytesEnd::new("w:tr")))?;
    Ok(())
}
