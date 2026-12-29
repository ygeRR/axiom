pub mod gmail;
pub mod imap_smtp;
pub mod ms_graph;
pub mod owa_cdp;

use crate::db::{now_iso, DbPool};
use crate::error::{AppError, AppResult};
use crate::services::crypto::CryptoService;
use crate::services::html_email;
use crate::services::ssrf::SsrfGuard;
use async_trait::async_trait;
use axiom_shared::{AccountType, ComposeMode, MailFolderDto};
use chrono::{DateTime, NaiveDateTime, SecondsFormat, TimeZone, Utc};
use lettre::message::{
    header as lettre_header, Attachment, Mailbox, MultiPart, SinglePart,
};
use lettre::Message;
use mail_parser::{AddressList, HeaderValue, MessageParser};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;

pub use owa_cdp::OwaSessionRegistry;

pub fn is_drafts_folder(folder_name: &str) -> bool {
    let lower = folder_name.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "drafts" | "taslaklar" | "[gmail]/drafts" | "inbox.drafts" | "draft"
    ) || lower.ends_with("/drafts")
        || lower.ends_with(".drafts")
}

/// Centralized SQL predicate matching every provider's Drafts folder naming convention
/// (`Drafts`, `DRAFT`, `Taslaklar`, `[Gmail]/Drafts`, `INBOX.Drafts`, `*/Drafts`, `*.Drafts`).
pub fn sql_is_drafts_folder_expr(col: &str) -> String {
    format!(
        "(lower(trim(COALESCE({col}, ''))) IN ('drafts', 'taslaklar', '[gmail]/drafts', 'inbox.drafts', 'draft') \
         OR lower(trim(COALESCE({col}, ''))) LIKE '%/drafts' \
         OR lower(trim(COALESCE({col}, ''))) LIKE '%.drafts')"
    )
}

/// Synchronizes `draft_reply` bidirectionally between a target email, its resolved non-draft
/// parent email (when `email_id` is a `Drafts` row), and all `Drafts`-folder rows in the same
/// thread so edits or clears never leave stale draft text behind (SYN-022).
pub fn sync_draft_reply_across_thread(
    conn: &rusqlite::Connection,
    user_id: &str,
    email_id: &str,
    draft: Option<&str>,
) -> rusqlite::Result<usize> {
    use rusqlite::OptionalExtension;
    let updated = conn.execute(
        "UPDATE emails SET draft_reply = ?1 WHERE id = ?2 AND user_id = ?3 AND is_trashed = 0",
        params![draft, email_id, user_id],
    )?;
    if updated == 0 {
        return Ok(0);
    }

    if let Some(parent_id) = resolve_non_draft_parent_email_id(conn, user_id, email_id)? {
        if parent_id != email_id {
            let _ = conn.execute(
                "UPDATE emails SET draft_reply = ?1 WHERE id = ?2 AND user_id = ?3 AND is_trashed = 0",
                params![draft, parent_id, user_id],
            );
        }
    }

    let thread_id: Option<String> = conn
        .query_row(
            "SELECT thread_id FROM emails WHERE id = ?1 AND user_id = ?2 AND is_trashed = 0",
            params![email_id, user_id],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(tid) = thread_id.filter(|t| !t.trim().is_empty()) {
        let draft_sql = format!(
            "UPDATE emails SET draft_reply = ?1
             WHERE thread_id = ?2 AND user_id = ?3 AND is_trashed = 0 AND id != ?4 AND {}",
            sql_is_drafts_folder_expr("folder_name")
        );
        let _ = conn.execute(&draft_sql, params![draft, tid, user_id, email_id]);
    }

    Ok(updated)
}

/// If `email_id` points to a synced `Drafts`-folder row inside a thread that has a non-draft
/// parent email, resolves and returns that parent email's ID (matching `in_reply_to` first,
/// then latest non-draft email in the thread). Returns `Ok(None)` if `email_id` does not exist
/// or is trashed; returns `Ok(Some(email_id))` for normal emails or standalone drafts.
pub fn resolve_non_draft_parent_email_id(
    conn: &rusqlite::Connection,
    user_id: &str,
    email_id: &str,
) -> rusqlite::Result<Option<String>> {
    use rusqlite::OptionalExtension;
    let row: Option<(String, String, Option<String>)> = conn
        .query_row(
            "SELECT folder_name, thread_id, in_reply_to
             FROM emails
             WHERE id = ?1 AND user_id = ?2 AND is_trashed = 0",
            params![email_id, user_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((folder_name, thread_id, in_reply_to)) = row else {
        return Ok(None);
    };
    if !is_drafts_folder(&folder_name) {
        return Ok(Some(email_id.to_string()));
    }

    let not_draft_sql = format!("NOT {}", sql_is_drafts_folder_expr("folder_name"));
    if let Some(irt) = in_reply_to.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let q = format!(
            "SELECT id FROM emails
             WHERE user_id = ?1
               AND internet_message_id = ?2
               AND id != ?3
               AND is_trashed = 0
               AND {not_draft_sql}
             ORDER BY received_at DESC
             LIMIT 1"
        );
        if let Some(parent_id) = conn
            .query_row(&q, params![user_id, irt, email_id], |r| r.get::<_, String>(0))
            .optional()?
        {
            return Ok(Some(parent_id));
        }
    }

    let q2 = format!(
        "SELECT id FROM emails
         WHERE thread_id = ?1
           AND user_id = ?2
           AND id != ?3
           AND is_trashed = 0
           AND {not_draft_sql}
         ORDER BY CASE WHEN is_sent_by_me = 0 THEN 0 ELSE 1 END, received_at DESC
         LIMIT 1"
    );
    if let Some(parent_id) = conn
        .query_row(&q2, params![thread_id, user_id, email_id], |r| r.get::<_, String>(0))
        .optional()?
    {
        return Ok(Some(parent_id));
    }

    Ok(Some(email_id.to_string()))
}

/// Extracts the clean, editable reply text from a synced provider draft body by stripping
/// trailing quoted original-message blocks (`On ... wrote:\n>`, Outlook separators) and
/// Axiom's `"Sent via Axiom"` footer.
pub fn extract_editable_draft_body(raw_body_plain: &str) -> String {
    let normalized = raw_body_plain.replace("\r\n", "\n");
    let lines: Vec<&str> = normalized.lines().collect();
    let mut cut_idx = lines.len();

    for i in 0..lines.len() {
        let trimmed = lines[i].trim();
        // Standard RFC / Axiom `On ..., ... wrote:` followed by `>` quoted line
        if trimmed.starts_with("On ") && trimmed.ends_with(" wrote:") {
            let next_is_quote = lines
                .get(i + 1)
                .map(|l| l.trim_start().starts_with('>'))
                .unwrap_or(true);
            if next_is_quote {
                cut_idx = i;
                break;
            }
        }
        // Outlook / Exchange plain-text reply divider
        if trimmed == "-----Original Message-----"
            || (trimmed.len() >= 24 && trimmed.chars().all(|c| c == '_'))
        {
            cut_idx = i;
            break;
        }
        if trimmed.starts_with("From:")
            && lines
                .get(i + 1)
                .map(|l| {
                    let t = l.trim_start();
                    t.starts_with("Sent:") || t.starts_with("Date:")
                })
                .unwrap_or(false)
        {
            cut_idx = i;
            break;
        }
    }

    let mut kept = lines[..cut_idx].to_vec();
    while kept.last().is_some_and(|l| l.trim().is_empty()) {
        kept.pop();
    }

    // Strip Axiom's own "Sent via Axiom" footer line if present at the end of the draft body
    if let Some(last) = kept.last() {
        let lower = last.trim().to_ascii_lowercase();
        if lower == "sent via axiom"
            || (lower.starts_with("sent via axiom")
                && (lower.contains("github.com/ygerr/axiom") || lower.len() <= 80))
            || (lower.contains("sent via") && lower.contains("github.com/ygerr/axiom"))
        {
            kept.pop();
            while kept.last().is_some_and(|l| l.trim().is_empty()) {
                kept.pop();
            }
        }
    }

    kept.join("\n").trim().to_string()
}

/// Parses diverse email provider date formats (RFC 3339 with offsets, Exchange WCF `/Date(...)/`,
/// RFC 2822 headers, naive ISO-8601, and epoch ms/sec) into a UTC `DateTime<Utc>`.
pub fn parse_email_timestamp_utc(raw: &str) -> Option<DateTime<Utc>> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }

    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Some(dt.with_timezone(&Utc));
    }

    // Exchange / WCF JSON format: "/Date(1765108980000)/" or "/Date(1765108980000+0300)/"
    if let Some(inner) = s.strip_prefix("/Date(").and_then(|r| r.strip_suffix(")/")) {
        let ms_part = inner
            .find(|c: char| (c == '+' || c == '-') && inner[..inner.find(c).unwrap_or(0)].len() > 1)
            .map(|idx| &inner[..idx])
            .unwrap_or(inner)
            .trim();
        if let Ok(ms) = ms_part.parse::<i64>() {
            if let Some(dt) = DateTime::from_timestamp_millis(ms) {
                return Some(dt);
            }
        }
    }

    if let Ok(dt) = DateTime::parse_from_rfc2822(s) {
        return Some(dt.with_timezone(&Utc));
    }

    for fmt in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S",
    ] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(s, fmt) {
            return Some(Utc.from_utc_datetime(&naive));
        }
    }

    if s.chars().all(|c| c.is_ascii_digit()) {
        if let Ok(num) = s.parse::<i64>() {
            if num >= 100_000_000_000 {
                if let Some(dt) = DateTime::from_timestamp_millis(num) {
                    return Some(dt);
                }
            } else if num >= 100_000_000 {
                if let Some(dt) = DateTime::from_timestamp(num, 0) {
                    return Some(dt);
                }
            }
        }
    }

    None
}

/// Normalizes any supported email timestamp string to canonical UTC `YYYY-MM-DDTHH:MM:SS.sssZ`
/// so SQLite lexicographical sorting matches true chronological order.
pub fn normalize_email_timestamp(raw: &str) -> Option<String> {
    parse_email_timestamp_utc(raw).map(|dt| dt.to_rfc3339_opts(SecondsFormat::Millis, true))
}

/// Chronological descending comparator (newest first, oldest last).
pub fn cmp_email_timestamps_desc(a: &str, b: &str) -> std::cmp::Ordering {
    match (parse_email_timestamp_utc(a), parse_email_timestamp_utc(b)) {
        (Some(da), Some(db)) => db.cmp(&da),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => b.cmp(a),
    }
}

/// Chronological ascending comparator (oldest first, newest last).
pub fn cmp_email_timestamps_asc(a: &str, b: &str) -> std::cmp::Ordering {
    cmp_email_timestamps_desc(b, a)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmailAddress {
    pub name: Option<String>,
    pub address: String,
}

#[derive(Debug, Clone)]
pub struct RawEmailAttachment {
    pub provider_attachment_id: Option<String>,
    pub filename: String,
    pub mime_type: String,
    pub content_id: Option<String>,
    pub is_inline: bool,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct RawEmail {
    pub provider_message_id: String,
    pub provider_thread_id: Option<String>,
    pub internet_message_id: Option<String>,
    pub in_reply_to: Option<String>,
    pub references: Vec<String>,
    pub folder_name: String,
    pub from_address: String,
    pub from_name: String,
    pub to: Vec<EmailAddress>,
    pub cc: Vec<EmailAddress>,
    pub bcc: Vec<EmailAddress>,
    pub reply_to: Option<String>,
    pub list_unsubscribe: Option<String>,
    pub list_unsubscribe_post: Option<String>,
    pub subject: String,
    pub body_plain: String,
    pub body_html: Option<String>,
    pub received_at: String,
    pub is_read: bool,
    pub is_starred: bool,
    pub is_sent_by_me: bool,
    pub headers: BTreeMap<String, String>,
    pub attachments: Vec<RawEmailAttachment>,
}

#[derive(Debug, Clone)]
pub struct SyncDeltaResult {
    pub emails: Vec<RawEmail>,
    pub removed_provider_ids: Vec<String>,
    pub new_cursor: Value,
}

#[derive(Debug, Clone)]
pub struct FlagSyncOp {
    pub provider_message_id: String,
    pub folder_name: String,
    pub mark_read: Option<bool>,
    pub mark_starred: Option<bool>,
    pub archive: bool,
    pub trash: bool,
}

#[derive(Debug, Clone)]
pub struct OutboundAttachment {
    pub filename: String,
    pub mime_type: String,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct OutboundPayload {
    pub mode: ComposeMode,
    pub to: Vec<EmailAddress>,
    pub cc: Vec<EmailAddress>,
    pub bcc: Vec<EmailAddress>,
    pub subject: String,
    pub body_plain: String,
    pub body_html: Option<String>,
    pub reply_only_html: Option<String>,
    pub in_reply_to_message_id: Option<String>,
    pub in_reply_to_provider_id: Option<String>,
    pub provider_thread_id: Option<String>,
    pub references: Vec<String>,
    pub attachments: Vec<OutboundAttachment>,
}

#[derive(Debug, Clone)]
pub struct DraftResult {
    pub provider_draft_id: Option<String>,
    pub folder_name: String,
}

#[async_trait]
pub trait EmailConnector: Send + Sync {
    async fn test_connection(&self) -> AppResult<()>;
    async fn list_folders(&self) -> AppResult<Vec<MailFolderDto>>;
    async fn sync_delta(
        &self,
        cursor: &Value,
        initial_sync_days: u32,
        selected_folders: &[String],
    ) -> AppResult<SyncDeltaResult>;
    async fn fetch_attachment(
        &self,
        provider_message_id: &str,
        provider_attachment_id: &str,
    ) -> AppResult<RawEmailAttachment>;
    async fn send_message(&self, msg: &OutboundPayload) -> AppResult<Option<String>>;
    async fn save_draft(&self, msg: &OutboundPayload) -> AppResult<DraftResult>;
    async fn sync_flags(&self, op: &FlagSyncOp) -> AppResult<()>;
}

#[derive(Clone)]
pub struct AccountRuntimeContext {
    pub account_id: Option<String>,
    pub user_id: String,
    pub email_address: String,
    pub display_name: String,
    pub credentials_json: Value,
    pub smtp_config_json: Option<Value>,
    pub db: DbPool,
    pub crypto: CryptoService,
    pub data_dir: PathBuf,
    pub owa_registry: OwaSessionRegistry,
    pub ssrf: SsrfGuard,
    pub allow_custom_browser_path: bool,
}

impl AccountRuntimeContext {
    pub async fn persist_updated_credentials(&self, new_creds: &Value) -> AppResult<()> {
        let Some(account_id) = self.account_id.clone() else {
            return Ok(());
        };
        let uid = self.user_id.clone();
        let serialized = serde_json::to_string(new_creds)
            .map_err(|e| AppError::Internal(format!("Serialize credentials failed: {e}")))?;
        let enc = self
            .crypto
            .encrypt(&serialized)
            .map_err(|e| AppError::Internal(format!("Encrypt credentials failed: {e}")))?;
        let ts = now_iso();
        self.db
            .call(move |conn| {
                conn.execute(
                    "UPDATE email_accounts SET credentials_enc = ?1, updated_at = ?2 WHERE id = ?3 AND user_id = ?4",
                    params![enc, ts, account_id, uid],
                )?;
                Ok(())
            })
            .await?;
        Ok(())
    }
}

pub fn create_connector(
    provider_type: AccountType,
    ctx: AccountRuntimeContext,
) -> AppResult<Box<dyn EmailConnector>> {
    match provider_type {
        AccountType::Imap => Ok(Box::new(imap_smtp::ImapSmtpConnector::new(ctx)?)),
        AccountType::Microsoft => Ok(Box::new(ms_graph::MsGraphConnector::new(ctx)?)),
        AccountType::Google => Ok(Box::new(gmail::GmailConnector::new(ctx)?)),
        AccountType::OwaCdp => Ok(Box::new(owa_cdp::OwaCdpConnector::new(ctx)?)),
    }
}

pub fn ensure_no_crlf(field: &str, value: &str) -> AppResult<()> {
    if value.contains('\r') || value.contains('\n') || value.contains('\0') {
        return Err(AppError::BadRequest(format!(
            "Header injection blocked: '{field}' must not contain CR/LF/NUL characters"
        )));
    }
    Ok(())
}

fn to_mailbox(name: Option<&str>, address: &str) -> AppResult<Mailbox> {
    ensure_no_crlf("email_address", address)?;
    let addr: lettre::Address = address
        .trim()
        .parse()
        .map_err(|_| AppError::BadRequest(format!("Invalid email address: '{}'", address.trim())))?;
    let clean_name = match name {
        Some(n) if !n.trim().is_empty() => {
            ensure_no_crlf("display_name", n)?;
            Some(n.trim().to_string())
        }
        _ => None,
    };
    Ok(Mailbox::new(clean_name, addr))
}

pub fn normalize_message_id(raw: &str) -> Option<String> {
    let inner = raw
        .trim()
        .trim_start_matches('<')
        .trim_end_matches('>')
        .trim();
    if inner.is_empty() {
        None
    } else {
        Some(format!("<{inner}>"))
    }
}

pub fn build_rfc5322_message(
    from_email: &str,
    from_name: &str,
    msg: &OutboundPayload,
) -> AppResult<Vec<u8>> {
    ensure_no_crlf("subject", &msg.subject)?;
    let from_mb = to_mailbox(
        if from_name.trim().is_empty() {
            None
        } else {
            Some(from_name)
        },
        from_email,
    )?;

    let mut builder = Message::builder()
        .from(from_mb)
        .subject(msg.subject.trim());

    for r in &msg.to {
        builder = builder.to(to_mailbox(r.name.as_deref(), &r.address)?);
    }
    for r in &msg.cc {
        builder = builder.cc(to_mailbox(r.name.as_deref(), &r.address)?);
    }
    for r in &msg.bcc {
        builder = builder.bcc(to_mailbox(r.name.as_deref(), &r.address)?);
    }

    if let Some(in_reply) = msg.in_reply_to_message_id.as_deref() {
        ensure_no_crlf("In-Reply-To", in_reply)?;
        if let Some(bracketed) = normalize_message_id(in_reply) {
            builder = builder.in_reply_to(bracketed);
        }
    }
    let mut ref_tokens: Vec<String> = Vec::new();
    for r in &msg.references {
        ensure_no_crlf("References", r)?;
        for tok in r.split_whitespace() {
            if let Some(bracketed) = normalize_message_id(tok) {
                if !ref_tokens.contains(&bracketed) {
                    ref_tokens.push(bracketed);
                }
            }
        }
    }
    if !ref_tokens.is_empty() {
        builder = builder.references(ref_tokens.join(" "));
    }

    let html_body = msg
        .body_html
        .clone()
        .filter(|h| !h.trim().is_empty())
        .unwrap_or_else(|| html_email::markdown_to_html(&msg.body_plain));

    let alt_part = MultiPart::alternative_plain_html(msg.body_plain.clone(), html_body);

    let built = if msg.attachments.is_empty() {
        builder
            .multipart(alt_part)
            .map_err(|e| AppError::BadRequest(format!("Failed constructing MIME message: {e}")))?
    } else {
        let mut mixed = MultiPart::mixed().multipart(alt_part);
        for att in &msg.attachments {
            let ct = att
                .mime_type
                .parse::<lettre_header::ContentType>()
                .unwrap_or(lettre_header::ContentType::TEXT_PLAIN);
            let safe_name = att.filename.replace(['\r', '\n', '\0', '"'], "_");
            let part = Attachment::new(safe_name).body(att.bytes.clone(), ct);
            mixed = mixed.singlepart(part);
        }
        let _ = SinglePart::plain(String::new());
        builder
            .multipart(mixed)
            .map_err(|e| AppError::BadRequest(format!("Failed constructing MIME message: {e}")))?
    };

    Ok(built.formatted())
}

fn map_mail_parser_addrs(addrs: Option<AddressList<'_>>) -> Vec<EmailAddress> {
    let Some(list) = addrs else {
        return Vec::new();
    };
    list.mailboxes()
        .filter_map(|m| {
            let addr = m.address()?.trim().to_string();
            if addr.is_empty() {
                None
            } else {
                Some(EmailAddress {
                    name: m.name().map(|n| n.trim().to_string()).filter(|n| !n.is_empty()),
                    address: addr,
                })
            }
        })
        .collect()
}

pub fn parse_rfc5322_address_list(raw: &str) -> Vec<EmailAddress> {
    let synthetic = format!("To: {raw}\r\n\r\n");
    if let Some(parsed) = MessageParser::default().parse(synthetic.as_bytes()) {
        return map_mail_parser_addrs(parsed.to());
    }
    Vec::new()
}

pub fn parse_rfc5322_email(
    raw: &[u8],
    provider_message_id: String,
    folder_name: &str,
    account_email: &str,
    is_read: bool,
    is_starred: bool,
) -> AppResult<RawEmail> {
    let message = MessageParser::default()
        .parse(raw)
        .ok_or_else(|| AppError::Internal("Failed parsing RFC 5322 email message".to_string()))?;

    let from_list = map_mail_parser_addrs(message.from());
    let (from_address, from_name) = from_list
        .first()
        .map(|a| {
            (
                a.address.to_ascii_lowercase(),
                a.name.clone().unwrap_or_else(|| a.address.clone()),
            )
        })
        .unwrap_or_else(|| ("unknown@unknown".to_string(), "Unknown".to_string()));

    let to = map_mail_parser_addrs(message.to());
    let cc = map_mail_parser_addrs(message.cc());
    let bcc = map_mail_parser_addrs(message.bcc());
    let reply_to = map_mail_parser_addrs(message.reply_to())
        .into_iter()
        .next()
        .map(|a| a.address);

    let internet_message_id = message.message_id().and_then(normalize_message_id);

    let in_reply_to = message
        .in_reply_to()
        .and_then(|tl| tl.iter().next().and_then(normalize_message_id));

    let references: Vec<String> = message
        .references()
        .map(|tl| {
            tl.iter()
                .flat_map(|s| s.split_whitespace())
                .filter_map(normalize_message_id)
                .collect()
        })
        .unwrap_or_default();

    let mut headers = BTreeMap::new();
    let mut list_unsubscribe = None;
    let mut list_unsubscribe_post = None;
    for h in message.headers().iter() {
        let name = h.raw_name().to_string();
        let val = match h.value() {
            HeaderValue::Text(t) => t.to_string(),
            HeaderValue::TextList(l) => l.iter().collect::<Vec<_>>().join(", "),
            HeaderValue::Address(addrs) => addrs
                .mailboxes()
                .filter_map(|m| {
                    let addr = m.address()?.trim();
                    if addr.is_empty() {
                        return None;
                    }
                    match m.name().map(str::trim).filter(|n| !n.is_empty()) {
                        Some(disp) => Some(format!("{disp} <{addr}>")),
                        None => Some(format!("<{addr}>")),
                    }
                })
                .collect::<Vec<_>>()
                .join(", "),
            HeaderValue::DateTime(dt) => dt.to_rfc3339(),
            HeaderValue::ContentType(ct) => ct.ctype().to_string(),
            HeaderValue::Empty if name.eq_ignore_ascii_case("List-Unsubscribe") => {
                String::from_utf8_lossy(h.raw_value()).trim().to_string()
            }
            _ => String::new(),
        };
        if !val.is_empty() {
            if name.eq_ignore_ascii_case("List-Unsubscribe") && list_unsubscribe.is_none() {
                list_unsubscribe =
                    Some(extract_first_http_unsubscribe(&val).unwrap_or_else(|| val.clone()));
            }
            if name.eq_ignore_ascii_case("List-Unsubscribe-Post") && list_unsubscribe_post.is_none()
            {
                list_unsubscribe_post = Some(val.clone());
            }
            headers.insert(name, val);
        }
    }
    if list_unsubscribe.is_none() {
        if let Some(addrs) = message.list_unsubscribe() {
            let formatted = addrs
                .mailboxes()
                .filter_map(|m| {
                    let addr = m.address()?.trim();
                    if addr.is_empty() {
                        None
                    } else {
                        Some(format!("<{addr}>"))
                    }
                })
                .collect::<Vec<_>>()
                .join(", ");
            if !formatted.is_empty() {
                list_unsubscribe = Some(
                    extract_first_http_unsubscribe(&formatted).unwrap_or_else(|| formatted.clone()),
                );
                headers
                    .entry("List-Unsubscribe".to_string())
                    .or_insert(formatted);
            }
        }
    }

    let subject = message.subject().unwrap_or("(no subject)").to_string();
    let body_html = message.body_html(0).map(|s| s.into_owned());
    let body_plain = message
        .body_text(0)
        .map(|s| s.into_owned())
        .unwrap_or_else(|| {
            body_html
                .as_deref()
                .map(html_email::html_to_clean_text)
                .unwrap_or_default()
        });

    let received_at = message
        .date()
        .and_then(|d| {
            DateTime::from_timestamp(d.to_timestamp(), 0)
                .map(|dt| dt.to_rfc3339_opts(SecondsFormat::Millis, true))
                .or_else(|| normalize_email_timestamp(&d.to_rfc3339()))
        })
        .unwrap_or_else(now_iso);

    let mut attachments = Vec::new();
    let mut seen_part_ids = HashSet::new();
    let mut att_idx = 0usize;
    for part in message.parts().chain(message.attachments()) {
        if !seen_part_ids.insert(part.id()) {
            continue;
        }
        if part.is_multipart() {
            continue;
        }
        let content_id = part
            .content_id()
            .map(|c| {
                c.trim()
                    .trim_start_matches('<')
                    .trim_end_matches('>')
                    .to_string()
            })
            .filter(|c| !c.is_empty());
        let att_name = part.attachment_name().map(str::to_string);
        let is_inline_part = part.is_inline();
        let is_att_role = part.is_attachment();
        let mime_type = part
            .content_type()
            .map(|ct| {
                if let Some(sub) = ct.subtype() {
                    format!("{}/{}", ct.ctype(), sub)
                } else {
                    ct.ctype().to_string()
                }
            })
            .unwrap_or_else(|| "application/octet-stream".to_string());
        let is_calendar_part = mime_type.eq_ignore_ascii_case("text/calendar")
            || mime_type.eq_ignore_ascii_case("application/ics");

        if !is_calendar_part {
            // Skip primary body text/html parts unless they carry an explicit Content-ID or filename.
            if part.is_text()
                && content_id.is_none()
                && att_name.is_none()
                && (part.in_text_body() || part.in_html_body())
            {
                continue;
            }
            // Skip nested message containers unless explicitly attached/named/CID-referenced.
            if part.is_message() && content_id.is_none() && att_name.is_none() && !is_att_role {
                continue;
            }
            if content_id.is_none() && !is_inline_part && att_name.is_none() && !is_att_role {
                continue;
            }
        }

        let bytes = part.decoded().into_owned();
        if bytes.is_empty() {
            continue;
        }

        let fname = att_name.unwrap_or_else(|| {
            if is_calendar_part {
                return "invite.ics".to_string();
            }
            let ext = mime_type
                .split('/')
                .nth(1)
                .and_then(|s| s.split(';').next())
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric()))
                .unwrap_or_else(|| "bin".to_string());
            format!("attachment_{}.{}", att_idx + 1, ext)
        });
        let is_inline = content_id.is_some() || is_inline_part;

        attachments.push(RawEmailAttachment {
            provider_attachment_id: Some(format!("mime-{att_idx}")),
            filename: fname,
            mime_type,
            content_id,
            is_inline,
            bytes,
        });
        att_idx += 1;
    }

    let is_sent_by_me = (!account_email.is_empty()
        && from_address.eq_ignore_ascii_case(account_email.trim()))
        || folder_name.to_ascii_lowercase().contains("sent");

    Ok(RawEmail {
        provider_message_id,
        provider_thread_id: None,
        internet_message_id,
        in_reply_to,
        references,
        folder_name: folder_name.to_string(),
        from_address,
        from_name,
        to,
        cc,
        bcc,
        reply_to,
        list_unsubscribe,
        list_unsubscribe_post,
        subject,
        body_plain,
        body_html,
        received_at,
        is_read,
        is_starred,
        is_sent_by_me,
        headers,
        attachments,
    })
}

pub fn extract_first_http_unsubscribe(raw: &str) -> Option<String> {
    for part in raw.split(',') {
        let trimmed = part.trim().trim_start_matches('<').trim_end_matches('>').trim();
        let lower = trimmed.to_ascii_lowercase();
        if lower.starts_with("https://") || lower.starts_with("http://") {
            return Some(trimmed.to_string());
        }
    }
    None
}
