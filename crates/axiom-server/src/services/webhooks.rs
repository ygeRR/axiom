use crate::db::now_iso;
use crate::error::{AppError, AppResult};
use crate::services::ssrf::{SsrfGuard, UrlPolicy};
use axiom_shared::truncate_utf8_safe;
use regex::Regex;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::multipart::{Form, Part};
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::OnceLock;
use std::time::Duration;
use url::Url;

#[derive(Debug, Clone)]
pub struct NotificationAttachment {
    pub bytes: Vec<u8>,
    pub filename: String,
    pub mime_type: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscordChannelConfig {
    #[serde(alias = "url", alias = "webhook_url")]
    pub webhook_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SlackChannelConfig {
    #[serde(alias = "url", alias = "webhook_url")]
    pub webhook_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GenericWebhookConfig {
    #[serde(alias = "webhookUrl", alias = "webhook_url")]
    pub url: String,
    #[serde(default)]
    pub method: Option<String>,
    #[serde(default)]
    pub headers: Option<BTreeMap<String, String>>,
}

#[derive(Clone, Default)]
pub struct WebhookService {
    ssrf: SsrfGuard,
}

impl WebhookService {
    pub fn new(ssrf: SsrfGuard) -> Self {
        Self { ssrf }
    }

    pub async fn validate_webhook_url(&self, raw_url: &str) -> AppResult<Url> {
        let (url, _) = self
            .ssrf
            .validate_and_build_client(raw_url, UrlPolicy::StrictExternal, Duration::from_secs(15))
            .await?;
        Ok(url)
    }

    pub async fn send_discord(
        &self,
        cfg: &DiscordChannelConfig,
        message: &str,
        title: Option<&str>,
        attachment: Option<&NotificationAttachment>,
    ) -> AppResult<()> {
        let (url, client) = self
            .ssrf
            .validate_and_build_client(
                &cfg.webhook_url,
                UrlPolicy::StrictExternal,
                Duration::from_secs(15),
            )
            .await?;

        let md = html_to_markdown(message);
        let desc = truncate_utf8_safe(&md, 4000).to_string();
        let embed_title = truncate_utf8_safe(title.unwrap_or("Axiom Notification"), 256);

        let payload = json!({
            "embeds": [{
                "title": embed_title,
                "description": desc,
                "color": 0x3b82f6u32,
                "timestamp": now_iso(),
            }]
        });

        let resp = if let Some(att) = attachment {
            let payload_str = serde_json::to_string(&payload)
                .map_err(|e| AppError::Internal(format!("Discord payload encode failed: {e}")))?;
            let part = Part::bytes(att.bytes.clone())
                .file_name(att.filename.clone())
                .mime_str(&att.mime_type)
                .unwrap_or_else(|_| Part::bytes(att.bytes.clone()).file_name(att.filename.clone()));
            let form = Form::new()
                .text("payload_json", payload_str)
                .part("files[0]", part);
            client
                .post(url)
                .multipart(form)
                .send()
                .await
                .map_err(|e| {
                    AppError::BadGateway(format!(
                        "Discord webhook request failed: {}",
                        format_reqwest_error_without_url(e)
                    ))
                })?
        } else {
            client
                .post(url)
                .json(&payload)
                .send()
                .await
                .map_err(|e| {
                    AppError::BadGateway(format!(
                        "Discord webhook request failed: {}",
                        format_reqwest_error_without_url(e)
                    ))
                })?
        };

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(AppError::BadGateway(format!(
                "Discord webhook returned HTTP {status}: {}",
                redact_secrets_in_error(truncate_utf8_safe(&body, 300))
            )));
        }

        Ok(())
    }

    pub async fn send_slack(
        &self,
        cfg: &SlackChannelConfig,
        message: &str,
        title: Option<&str>,
    ) -> AppResult<()> {
        let (url, client) = self
            .ssrf
            .validate_and_build_client(
                &cfg.webhook_url,
                UrlPolicy::StrictExternal,
                Duration::from_secs(15),
            )
            .await?;

        let mrkdwn = truncate_utf8_safe(&html_to_slack_mrkdwn(message), 3000).to_string();
        let mut blocks = Vec::new();
        if let Some(t) = title.map(str::trim).filter(|s| !s.is_empty()) {
            blocks.push(json!({
                "type": "header",
                "text": {
                    "type": "plain_text",
                    "text": truncate_utf8_safe(t, 150),
                }
            }));
        }
        blocks.push(json!({
            "type": "section",
            "text": {
                "type": "mrkdwn",
                "text": mrkdwn,
            }
        }));

        let payload = json!({
            "text": truncate_utf8_safe(title.unwrap_or("Axiom Notification"), 150),
            "blocks": blocks,
        });

        let resp = client
            .post(url)
            .json(&payload)
            .send()
            .await
            .map_err(|e| {
                AppError::BadGateway(format!(
                    "Slack webhook request failed: {}",
                    format_reqwest_error_without_url(e)
                ))
            })?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(AppError::BadGateway(format!(
                "Slack webhook returned HTTP {status}: {}",
                redact_secrets_in_error(truncate_utf8_safe(&body, 300))
            )));
        }

        Ok(())
    }

    pub async fn send_generic_webhook(
        &self,
        cfg: &GenericWebhookConfig,
        message: &str,
        title: Option<&str>,
    ) -> AppResult<()> {
        let (url, client) = self
            .ssrf
            .validate_and_build_client(&cfg.url, UrlPolicy::StrictExternal, Duration::from_secs(15))
            .await?;

        let method_str = cfg
            .method
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("POST")
            .to_ascii_uppercase();

        let method = match method_str.as_str() {
            "POST" => Method::POST,
            "PUT" => Method::PUT,
            "PATCH" => Method::PATCH,
            other => {
                return Err(AppError::BadRequest(format!(
                    "Unsupported webhook HTTP method '{other}'; use POST, PUT, or PATCH"
                )));
            }
        };

        let mut header_map = HeaderMap::new();
        if let Some(ref headers) = cfg.headers {
            for (raw_k, raw_v) in headers {
                ensure_no_crlf(raw_k)?;
                ensure_no_crlf(raw_v)?;
                let name_lower = raw_k.trim().to_ascii_lowercase();
                if matches!(name_lower.as_str(), "host" | "content-length" | "transfer-encoding") {
                    return Err(AppError::BadRequest(format!(
                        "Header '{raw_k}' cannot be overridden on webhook requests"
                    )));
                }
                let hname = HeaderName::from_bytes(raw_k.trim().as_bytes()).map_err(|e| {
                    AppError::BadRequest(format!("Invalid webhook header name '{raw_k}': {e}"))
                })?;
                let hval = HeaderValue::from_str(raw_v.trim()).map_err(|e| {
                    AppError::BadRequest(format!("Invalid webhook header value for '{raw_k}': {e}"))
                })?;
                header_map.insert(hname, hval);
            }
        }

        let payload = json!({
            "source": "axiom",
            "title": title.unwrap_or("Axiom Notification"),
            "message": html_to_plain_text(message),
            "timestamp": now_iso(),
        });

        let resp = client
            .request(method, url)
            .headers(header_map)
            .json(&payload)
            .send()
            .await
            .map_err(|e| {
                AppError::BadGateway(format!(
                    "Generic webhook request failed: {}",
                    format_reqwest_error_without_url(e)
                ))
            })?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(AppError::BadGateway(format!(
                "Webhook returned HTTP {status}: {}",
                redact_secrets_in_error(truncate_utf8_safe(&body, 300))
            )));
        }

        Ok(())
    }
}

/// Formats a `reqwest::Error` with its target URL stripped and runs defense-in-depth redaction
/// so Telegram `botToken`s and webhook bearer URLs never leak into logs, DB columns, or responses.
pub fn format_reqwest_error_without_url(err: reqwest::Error) -> String {
    redact_secrets_in_error(&err.without_url().to_string())
}

/// Defense-in-depth redaction for `/bot<token>` segments and embedded `http(s)://...` URLs.
pub fn redact_secrets_in_error(raw: &str) -> String {
    static RE_BOT_TOKEN: OnceLock<Regex> = OnceLock::new();
    static RE_URL: OnceLock<Regex> = OnceLock::new();

    let re_bot = RE_BOT_TOKEN.get_or_init(|| Regex::new(r"(?i)(/bot)([^/\s?&#'\x22)]+)").unwrap());
    let re_url = RE_URL.get_or_init(|| Regex::new(r"(?i)\bhttps?://[^\s)'\x22<>]+").unwrap());

    let step1 = re_bot.replace_all(raw, "${1}[REDACTED]");
    re_url.replace_all(&step1, "[REDACTED_URL]").into_owned()
}

pub fn ensure_no_crlf(s: &str) -> AppResult<()> {
    if s.contains('\r') || s.contains('\n') || s.contains('\0') {
        return Err(AppError::BadRequest(
            "Header name/value must not contain CR, LF, or NUL bytes".to_string(),
        ));
    }
    Ok(())
}

pub fn html_to_markdown(input: &str) -> String {
    static RE_BOLD: OnceLock<Regex> = OnceLock::new();
    static RE_ITALIC: OnceLock<Regex> = OnceLock::new();
    static RE_CODE: OnceLock<Regex> = OnceLock::new();
    static RE_LINK: OnceLock<Regex> = OnceLock::new();
    static RE_BR: OnceLock<Regex> = OnceLock::new();
    static RE_TAG: OnceLock<Regex> = OnceLock::new();

    let re_bold = RE_BOLD.get_or_init(|| Regex::new(r"(?is)<(b|strong)>(.*?)</(?:b|strong)>").unwrap());
    let re_italic = RE_ITALIC.get_or_init(|| Regex::new(r"(?is)<(i|em)>(.*?)</(?:i|em)>").unwrap());
    let re_code = RE_CODE.get_or_init(|| Regex::new(r"(?is)<code>(.*?)</code>").unwrap());
    let re_link =
        RE_LINK.get_or_init(|| Regex::new(r#"(?is)<a\s+[^>]*href=["']([^"']+)["'][^>]*>(.*?)</a>"#).unwrap());
    let re_br = RE_BR.get_or_init(|| Regex::new(r"(?is)<br\s*/?>").unwrap());
    let re_tag = RE_TAG.get_or_init(|| Regex::new(r"(?s)<[^>]+>").unwrap());

    let s = re_br.replace_all(input, "\n");
    let s = re_bold.replace_all(&s, "**$2**");
    let s = re_italic.replace_all(&s, "*$2*");
    let s = re_code.replace_all(&s, "`$1`");
    let s = re_link.replace_all(&s, "[$2]($1)");
    let s = re_tag.replace_all(&s, "");
    unescape_basic_html(&s)
}

pub fn html_to_slack_mrkdwn(input: &str) -> String {
    static RE_BOLD: OnceLock<Regex> = OnceLock::new();
    static RE_ITALIC: OnceLock<Regex> = OnceLock::new();
    static RE_CODE: OnceLock<Regex> = OnceLock::new();
    static RE_LINK: OnceLock<Regex> = OnceLock::new();
    static RE_BR: OnceLock<Regex> = OnceLock::new();
    static RE_TAG: OnceLock<Regex> = OnceLock::new();

    let re_bold = RE_BOLD.get_or_init(|| Regex::new(r"(?is)<(b|strong)>(.*?)</(?:b|strong)>").unwrap());
    let re_italic = RE_ITALIC.get_or_init(|| Regex::new(r"(?is)<(i|em)>(.*?)</(?:i|em)>").unwrap());
    let re_code = RE_CODE.get_or_init(|| Regex::new(r"(?is)<code>(.*?)</code>").unwrap());
    let re_link =
        RE_LINK.get_or_init(|| Regex::new(r#"(?is)<a\s+[^>]*href=["']([^"']+)["'][^>]*>(.*?)</a>"#).unwrap());
    let re_br = RE_BR.get_or_init(|| Regex::new(r"(?is)<br\s*/?>").unwrap());
    let re_tag = RE_TAG.get_or_init(|| Regex::new(r"(?s)<[^>]+>").unwrap());

    let s = re_br.replace_all(input, "\n");
    let s = re_bold.replace_all(&s, "*$2*");
    let s = re_italic.replace_all(&s, "_$2_");
    let s = re_code.replace_all(&s, "`$1`");
    let s = re_link.replace_all(&s, "<$1|$2>");
    let s = re_tag.replace_all(&s, "");
    unescape_basic_html(&s)
}

pub fn html_to_plain_text(input: &str) -> String {
    static RE_BR: OnceLock<Regex> = OnceLock::new();
    static RE_TAG: OnceLock<Regex> = OnceLock::new();

    let re_br = RE_BR.get_or_init(|| Regex::new(r"(?is)<br\s*/?>").unwrap());
    let re_tag = RE_TAG.get_or_init(|| Regex::new(r"(?s)<[^>]+>").unwrap());

    let s = re_br.replace_all(input, "\n");
    let s = re_tag.replace_all(&s, "");
    unescape_basic_html(&s)
}

fn unescape_basic_html(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&")
}
