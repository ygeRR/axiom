use super::{
    build_rfc5322_message, extract_first_http_unsubscribe, parse_rfc5322_address_list,
    AccountRuntimeContext, DraftResult, EmailConnector, FlagSyncOp, OutboundPayload, RawEmail,
    RawEmailAttachment, SyncDeltaResult,
};
use crate::db::now_iso;
use crate::error::{AppError, AppResult};
use crate::services::html_email;
use crate::services::ssrf::SsrfGuard;
use async_trait::async_trait;
use axiom_shared::{
    ComposeMode, GmailAuthUrlRequest, GmailAuthUrlResponse, GmailExchangeRequest, MailFolderDto,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use reqwest::Method;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;

pub fn resolve_gmail_oauth_base(override_url: Option<&str>) -> String {
    if let Some(u) = override_url.map(str::trim).filter(|s| !s.is_empty()) {
        return u.trim_end_matches('/').to_string();
    }
    for key in [
        "AXIOM_GMAIL_OAUTH_URL",
        "GMAIL_OAUTH_BASE_URL",
        "GOOGLE_OAUTH_BASE_URL",
        "GMAIL_OAUTH_BASE",
    ] {
        if let Ok(v) = std::env::var(key) {
            let t = v.trim();
            if !t.is_empty() {
                return t.trim_end_matches('/').to_string();
            }
        }
    }
    "https://oauth2.googleapis.com".to_string()
}

pub fn resolve_gmail_api_base(override_url: Option<&str>) -> String {
    if let Some(u) = override_url.map(str::trim).filter(|s| !s.is_empty()) {
        return u.trim_end_matches('/').to_string();
    }
    for key in ["AXIOM_GMAIL_API_URL", "GMAIL_API_BASE_URL", "GMAIL_API_BASE"] {
        if let Ok(v) = std::env::var(key) {
            let t = v.trim();
            if !t.is_empty() {
                return t.trim_end_matches('/').to_string();
            }
        }
    }
    "https://gmail.googleapis.com".to_string()
}

pub fn resolve_gmail_client_id(override_id: Option<&str>) -> String {
    if let Some(id) = override_id.map(str::trim).filter(|s| !s.is_empty()) {
        return id.to_string();
    }
    for key in ["AXIOM_GMAIL_CLIENT_ID", "GMAIL_CLIENT_ID", "GOOGLE_CLIENT_ID"] {
        if let Ok(v) = std::env::var(key) {
            let t = v.trim();
            if !t.is_empty() {
                return t.to_string();
            }
        }
    }
    "axiom-gmail-client".to_string()
}

pub fn resolve_gmail_client_secret(override_secret: Option<&str>) -> String {
    if let Some(s) = override_secret.map(str::trim).filter(|s| !s.is_empty()) {
        return s.to_string();
    }
    for key in [
        "AXIOM_GMAIL_CLIENT_SECRET",
        "GMAIL_CLIENT_SECRET",
        "GOOGLE_CLIENT_SECRET",
    ] {
        if let Ok(v) = std::env::var(key) {
            let t = v.trim();
            if !t.is_empty() {
                return t.to_string();
            }
        }
    }
    String::new()
}

fn resolve_gmail_redirect_uri(override_uri: Option<&str>) -> String {
    if let Some(u) = override_uri.map(str::trim).filter(|s| !s.is_empty()) {
        return u.to_string();
    }
    std::env::var("GMAIL_REDIRECT_URI")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "http://localhost:3000/accounts".to_string())
}

fn env_gmail_oauth_urls() -> Vec<String> {
    [
        "AXIOM_GMAIL_OAUTH_URL",
        "GMAIL_OAUTH_BASE_URL",
        "GOOGLE_OAUTH_BASE_URL",
        "GMAIL_OAUTH_BASE",
    ]
    .iter()
    .filter_map(|k| std::env::var(k).ok())
    .map(|v| v.trim().trim_end_matches('/').to_string())
    .filter(|s| !s.is_empty())
    .collect()
}

fn env_gmail_api_urls() -> Vec<String> {
    ["AXIOM_GMAIL_API_URL", "GMAIL_API_BASE_URL", "GMAIL_API_BASE"]
        .iter()
        .filter_map(|k| std::env::var(k).ok())
        .map(|v| v.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

fn env_gmail_all_urls() -> Vec<String> {
    let mut out = env_gmail_oauth_urls();
    out.extend(env_gmail_api_urls());
    out
}

pub fn build_gmail_auth_url(req: &GmailAuthUrlRequest, state_token: &str) -> GmailAuthUrlResponse {
    let oauth_base = resolve_gmail_oauth_base(req.oauth_base_url.as_deref());
    let client_id = resolve_gmail_client_id(req.client_id.as_deref());
    let redirect_uri = resolve_gmail_redirect_uri(req.redirect_uri.as_deref());
    let auth_endpoint = if oauth_base.contains("oauth2.googleapis.com") {
        "https://accounts.google.com/o/oauth2/v2/auth".to_string()
    } else {
        format!("{oauth_base}/o/oauth2/v2/auth")
    };
    let mut url = reqwest::Url::parse(&auth_endpoint)
        .unwrap_or_else(|_| reqwest::Url::parse("https://accounts.google.com/o/oauth2/v2/auth").unwrap());
    url.query_pairs_mut()
        .append_pair("client_id", &client_id)
        .append_pair("redirect_uri", &redirect_uri)
        .append_pair("response_type", "code")
        .append_pair(
            "scope",
            "https://www.googleapis.com/auth/gmail.modify https://www.googleapis.com/auth/gmail.send",
        )
        .append_pair("access_type", "offline")
        .append_pair("prompt", "consent")
        .append_pair("state", state_token);
    GmailAuthUrlResponse {
        auth_url: url.to_string(),
        state: state_token.to_string(),
    }
}

pub struct GmailExchangeOutcome {
    pub email_address: String,
    pub display_name: String,
    pub credentials_json: Value,
    pub initial_cursor: Value,
}

pub async fn exchange_gmail_code(
    ssrf: &SsrfGuard,
    req: &GmailExchangeRequest,
) -> AppResult<GmailExchangeOutcome> {
    let oauth_base = resolve_gmail_oauth_base(req.oauth_base_url.as_deref());
    let api_base = resolve_gmail_api_base(req.api_base_url.as_deref());
    let client_id = resolve_gmail_client_id(req.client_id.as_deref());
    let client_secret = resolve_gmail_client_secret(req.client_secret.as_deref());
    let redirect_uri = resolve_gmail_redirect_uri(req.redirect_uri.as_deref());

    let token_url = format!("{oauth_base}/token");
    let (_, oauth_client) = ssrf
        .validate_external_or_allowed_url(&token_url, &env_gmail_oauth_urls(), Duration::from_secs(30))
        .await?;
    let prof_url = format!("{api_base}/gmail/v1/users/me/profile");
    let (_, api_client) = ssrf
        .validate_external_or_allowed_url(&prof_url, &env_gmail_api_urls(), Duration::from_secs(30))
        .await?;

    let mut form = vec![
        ("grant_type", "authorization_code"),
        ("code", req.code.trim()),
        ("client_id", client_id.as_str()),
        ("redirect_uri", redirect_uri.as_str()),
    ];
    if !client_secret.is_empty() {
        form.push(("client_secret", client_secret.as_str()));
    }

    let resp = oauth_client
        .post(&token_url)
        .form(&form)
        .send()
        .await
        .map_err(|e| AppError::BadRequest(format!("Gmail token exchange failed: {e}")))?;
    let status = resp.status();
    let val: Value = resp
        .json()
        .await
        .map_err(|e| AppError::BadRequest(format!("Gmail token invalid JSON: {e}")))?;
    if !status.is_success() {
        let msg = val["error_description"]
            .as_str()
            .or_else(|| val["error"].as_str())
            .unwrap_or("Gmail OAuth exchange failed");
        return Err(AppError::BadRequest(msg.to_string()));
    }

    let access_token = val["access_token"]
        .as_str()
        .ok_or_else(|| AppError::BadRequest("Gmail response missing access_token".to_string()))?
        .to_string();
    let refresh_token = val["refresh_token"].as_str().unwrap_or("").to_string();
    let expires_in = val["expires_in"].as_i64().unwrap_or(3600);
    let expires_at = Utc::now().timestamp() + expires_in;

    let prof_resp = api_client
        .get(&prof_url)
        .bearer_auth(&access_token)
        .send()
        .await
        .map_err(|e| AppError::BadRequest(format!("Gmail profile fetch failed: {e}")))?;
    let prof_status = prof_resp.status();
    let prof_val: Value = prof_resp.json().await.unwrap_or(Value::Null);
    if !prof_status.is_success() {
        return Err(AppError::BadRequest(format!(
            "Gmail profile returned HTTP {prof_status}"
        )));
    }

    let email_address = prof_val["emailAddress"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::BadRequest("Gmail profile missing emailAddress".to_string()))?
        .to_ascii_lowercase();
    let display_name = req
        .display_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&email_address)
        .to_string();

    let creds = json!({
        "accessToken": access_token,
        "refreshToken": refresh_token,
        "expiresAt": expires_at,
        "clientId": client_id,
        "clientSecret": client_secret,
        "oauthBaseUrl": oauth_base,
        "apiBaseUrl": api_base,
    });

    Ok(GmailExchangeOutcome {
        email_address,
        display_name,
        credentials_json: creds,
        initial_cursor: json!({}),
    })
}

pub struct GmailConnector {
    ctx: AccountRuntimeContext,
    creds: Arc<Mutex<Value>>,
    refresh_lock: Arc<Mutex<()>>,
}

impl GmailConnector {
    pub fn new(ctx: AccountRuntimeContext) -> AppResult<Self> {
        let creds = Arc::new(Mutex::new(ctx.credentials_json.clone()));
        Ok(Self {
            ctx,
            creds,
            refresh_lock: Arc::new(Mutex::new(())),
        })
    }

    async fn bases_and_client_creds(&self) -> (String, String, String, String) {
        let g = self.creds.lock().await;
        (
            resolve_gmail_oauth_base(g["oauthBaseUrl"].as_str()),
            resolve_gmail_api_base(g["apiBaseUrl"].as_str()),
            resolve_gmail_client_id(g["clientId"].as_str()),
            resolve_gmail_client_secret(g["clientSecret"].as_str()),
        )
    }

    async fn refresh_tokens(&self) -> AppResult<String> {
        let _guard = self.refresh_lock.lock().await;
        let (oauth_base, _, client_id, client_secret) = self.bases_and_client_creds().await;
        let refresh_tok = {
            let g = self.creds.lock().await;
            g["refreshToken"]
                .as_str()
                .or_else(|| g["refresh_token"].as_str())
                .unwrap_or("")
                .to_string()
        };
        if refresh_tok.is_empty() {
            return Err(AppError::Unauthorized(
                "Gmail refresh_token missing; re-authentication required".to_string(),
            ));
        }

        let token_url = format!("{oauth_base}/token");
        let mut form = vec![
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_tok.as_str()),
            ("client_id", client_id.as_str()),
        ];
        if !client_secret.is_empty() {
            form.push(("client_secret", client_secret.as_str()));
        }

        let resp = {
            let (_, client) = self
                .ctx
                .ssrf
                .validate_external_or_allowed_url(
                    &token_url,
                    &env_gmail_oauth_urls(),
                    Duration::from_secs(30),
                )
                .await?;
            client
                .post(&token_url)
                .form(&form)
                .send()
                .await
                .map_err(|e| AppError::BadRequest(format!("Gmail token refresh failed: {e}")))?
        };
        let status = resp.status();
        let val: Value = resp
            .json()
            .await
            .map_err(|e| AppError::BadRequest(format!("Gmail refresh invalid JSON: {e}")))?;
        if !status.is_success() {
            let msg = val["error_description"]
                .as_str()
                .or_else(|| val["error"].as_str())
                .unwrap_or("Gmail refresh rejected");
            return Err(AppError::Unauthorized(msg.to_string()));
        }

        let new_access = val["access_token"]
            .as_str()
            .ok_or_else(|| AppError::Unauthorized("Gmail refresh missing access_token".to_string()))?
            .to_string();
        let new_refresh = val["refresh_token"]
            .as_str()
            .map(|s| s.to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or(refresh_tok);
        let expires_in = val["expires_in"].as_i64().unwrap_or(3600);
        let expires_at = Utc::now().timestamp() + expires_in;

        let snapshot = {
            let mut g = self.creds.lock().await;
            if let Some(obj) = g.as_object_mut() {
                obj.insert("accessToken".to_string(), json!(new_access));
                obj.insert("refreshToken".to_string(), json!(new_refresh));
                obj.insert("expiresAt".to_string(), json!(expires_at));
            }
            g.clone()
        };

        self.ctx.persist_updated_credentials(&snapshot).await?;
        Ok(new_access)
    }

    async fn current_access_token(&self) -> AppResult<String> {
        let (access, expires_at, has_refresh) = {
            let g = self.creds.lock().await;
            let acc = g["accessToken"]
                .as_str()
                .or_else(|| g["access_token"].as_str())
                .unwrap_or("")
                .to_string();
            let exp = g["expiresAt"]
                .as_i64()
                .or_else(|| g["expires_at"].as_i64())
                .unwrap_or(0);
            let has_ref = g["refreshToken"]
                .as_str()
                .or_else(|| g["refresh_token"].as_str())
                .map(|s| !s.is_empty())
                .unwrap_or(false);
            (acc, exp, has_ref)
        };
        if access.is_empty() || (expires_at > 0 && Utc::now().timestamp() + 60 >= expires_at && has_refresh)
        {
            return self.refresh_tokens().await;
        }
        Ok(access)
    }

    async fn authed_request(
        &self,
        method: Method,
        url: &str,
        json_body: Option<&Value>,
    ) -> AppResult<(reqwest::StatusCode, String)> {
        let env_allowed = env_gmail_all_urls();
        let mut token = self.current_access_token().await?;
        for attempt in 0..2 {
            let (_, client) = self
                .ctx
                .ssrf
                .validate_external_or_allowed_url(url, &env_allowed, Duration::from_secs(30))
                .await?;
            let mut req = client.request(method.clone(), url).bearer_auth(&token);
            if let Some(body) = json_body {
                req = req.json(body);
            }
            let resp = req
                .send()
                .await
                .map_err(|e| AppError::BadRequest(format!("Gmail API request failed: {e}")))?;
            let status = resp.status();
            if status == reqwest::StatusCode::UNAUTHORIZED && attempt == 0 {
                token = self.refresh_tokens().await?;
                continue;
            }
            let text = resp.text().await.unwrap_or_default();
            return Ok((status, text));
        }
        Err(AppError::Unauthorized("Gmail unauthorized after refresh".to_string()))
    }

    async fn authed_json(
        &self,
        method: Method,
        url: &str,
        json_body: Option<&Value>,
    ) -> AppResult<Value> {
        let (status, text) = self.authed_request(method, url, json_body).await?;
        if !status.is_success() {
            return Err(AppError::BadRequest(format!(
                "Gmail API HTTP {status}: {}",
                text.chars().take(300).collect::<String>()
            )));
        }
        if text.trim().is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(&text)
            .map_err(|e| AppError::BadRequest(format!("Gmail API invalid JSON: {e}")))
    }

    async fn fetch_attachment_bytes(
        &self,
        api_base: &str,
        msg_id: &str,
        att_id: &str,
    ) -> Vec<u8> {
        let url = format!("{api_base}/gmail/v1/users/me/messages/{msg_id}/attachments/{att_id}");
        let Ok(val) = self.authed_json(Method::GET, &url, None).await else {
            return Vec::new();
        };
        val["data"]
            .as_str()
            .and_then(|s| decode_gmail_b64(s).ok())
            .unwrap_or_default()
    }

    async fn collect_parts_recursive(
        &self,
        api_base: &str,
        msg_id: &str,
        part: &Value,
        plain_out: &mut Option<String>,
        html_out: &mut Option<String>,
        atts_out: &mut Vec<RawEmailAttachment>,
    ) {
        let mime = part["mimeType"]
            .as_str()
            .unwrap_or("")
            .to_ascii_lowercase();
        let filename = part["filename"].as_str().unwrap_or("").trim().to_string();

        if let Some(subparts) = part["parts"].as_array() {
            for sp in subparts {
                Box::pin(self.collect_parts_recursive(
                    api_base,
                    msg_id,
                    sp,
                    plain_out,
                    html_out,
                    atts_out,
                ))
                .await;
            }
        }

        let mut content_id = None;
        let mut is_inline_disp = false;
        if let Some(hdrs) = part["headers"].as_array() {
            for h in hdrs {
                if let (Some(n), Some(v)) = (h["name"].as_str(), h["value"].as_str()) {
                    if n.eq_ignore_ascii_case("Content-ID") {
                        content_id = Some(
                            v.trim()
                                .trim_start_matches('<')
                                .trim_end_matches('>')
                                .to_string(),
                        );
                    } else if n.eq_ignore_ascii_case("Content-Disposition")
                        && v.to_ascii_lowercase().starts_with("inline")
                    {
                        is_inline_disp = true;
                    }
                }
            }
        }

        if let Some(body) = part.get("body") {
            let att_id = body["attachmentId"].as_str().map(ToString::to_string);
            let inline_data = body["data"].as_str();
            let is_calendar_mime =
                mime.starts_with("text/calendar") || mime.starts_with("application/ics");

            if !filename.is_empty() || att_id.is_some() || is_calendar_mime {
                let bytes = if let Some(raw_b64) = inline_data {
                    decode_gmail_b64(raw_b64).unwrap_or_default()
                } else if let Some(ref aid) = att_id {
                    self.fetch_attachment_bytes(api_base, msg_id, aid).await
                } else {
                    Vec::new()
                };
                if !bytes.is_empty() {
                    atts_out.push(RawEmailAttachment {
                        provider_attachment_id: att_id,
                        filename: if filename.is_empty() {
                            if is_calendar_mime {
                                "invite.ics".to_string()
                            } else {
                                "attachment.bin".to_string()
                            }
                        } else {
                            filename
                        },
                        mime_type: if mime.is_empty() {
                            "application/octet-stream".to_string()
                        } else {
                            mime
                        },
                        content_id: content_id.clone(),
                        is_inline: content_id.is_some() || is_inline_disp,
                        bytes,
                    });
                }
                return;
            }

            if let Some(raw_b64) = inline_data {
                if let Ok(bytes) = decode_gmail_b64(raw_b64) {
                    let text = String::from_utf8_lossy(&bytes).into_owned();
                    if mime == "text/plain" && plain_out.is_none() {
                        *plain_out = Some(text);
                    } else if mime == "text/html" && html_out.is_none() {
                        *html_out = Some(text);
                    }
                }
            }
        }
    }

    async fn fetch_and_map_message(
        &self,
        api_base: &str,
        msg_id: &str,
        selected_folders: &[String],
    ) -> AppResult<Option<RawEmail>> {
        let url = format!("{api_base}/gmail/v1/users/me/messages/{msg_id}?format=full");
        let val = self.authed_json(Method::GET, &url, None).await?;

        let label_ids: Vec<String> = val["labelIds"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(ToString::to_string))
                    .collect()
            })
            .unwrap_or_default();

        if !selected_folders.is_empty() && !label_ids.is_empty() {
            let matches = label_ids.iter().any(|lbl| {
                selected_folders
                    .iter()
                    .any(|sf| sf.eq_ignore_ascii_case(lbl))
            });
            if !matches {
                return Ok(None);
            }
        }

        let folder_name = label_ids
            .iter()
            .find(|l| {
                selected_folders
                    .iter()
                    .any(|sf| sf.eq_ignore_ascii_case(l))
            })
            .or_else(|| label_ids.first())
            .cloned()
            .unwrap_or_else(|| "INBOX".to_string());

        let mut headers = BTreeMap::new();
        let mut from_raw = String::new();
        let mut to_raw = String::new();
        let mut cc_raw = String::new();
        let mut subject = "(no subject)".to_string();
        let mut date_raw = String::new();
        let mut internet_message_id = None;
        let mut in_reply_to = None;
        let mut references = Vec::new();
        let mut list_unsubscribe = None;
        let mut list_unsubscribe_post = None;

        if let Some(hdrs) = val["payload"]["headers"].as_array() {
            for h in hdrs {
                if let (Some(n), Some(v)) = (h["name"].as_str(), h["value"].as_str()) {
                    headers.insert(n.to_string(), v.to_string());
                    if n.eq_ignore_ascii_case("From") {
                        from_raw = v.to_string();
                    } else if n.eq_ignore_ascii_case("To") {
                        to_raw = v.to_string();
                    } else if n.eq_ignore_ascii_case("Cc") {
                        cc_raw = v.to_string();
                    } else if n.eq_ignore_ascii_case("Subject") {
                        subject = v.to_string();
                    } else if n.eq_ignore_ascii_case("Date") {
                        date_raw = v.to_string();
                    } else if n.eq_ignore_ascii_case("Message-ID") {
                        internet_message_id = Some(v.trim().to_string());
                    } else if n.eq_ignore_ascii_case("In-Reply-To") {
                        in_reply_to = Some(v.trim().to_string());
                    } else if n.eq_ignore_ascii_case("References") {
                        references.extend(v.split_whitespace().map(ToString::to_string));
                    } else if n.eq_ignore_ascii_case("List-Unsubscribe") {
                        list_unsubscribe = Some(
                            extract_first_http_unsubscribe(v).unwrap_or_else(|| v.to_string()),
                        );
                    } else if n.eq_ignore_ascii_case("List-Unsubscribe-Post") {
                        list_unsubscribe_post = Some(v.to_string());
                    }
                }
            }
        }

        let from_addrs = parse_rfc5322_address_list(&from_raw);
        let (from_address, from_name) = from_addrs
            .first()
            .map(|a| {
                (
                    a.address.to_ascii_lowercase(),
                    a.name.clone().unwrap_or_else(|| a.address.clone()),
                )
            })
            .unwrap_or_else(|| ("unknown@unknown".to_string(), "Unknown".to_string()));
        let to = parse_rfc5322_address_list(&to_raw);
        let cc = parse_rfc5322_address_list(&cc_raw);

        let mut plain_out = None;
        let mut html_out = None;
        let mut atts_out = Vec::new();
        self.collect_parts_recursive(
            api_base,
            msg_id,
            &val["payload"],
            &mut plain_out,
            &mut html_out,
            &mut atts_out,
        )
        .await;

        let body_plain = plain_out.unwrap_or_else(|| {
            html_out
                .as_deref()
                .map(html_email::html_to_clean_text)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| val["snippet"].as_str().unwrap_or("").to_string())
        });

        let received_at = if let Some(ms_str) = val["internalDate"].as_str() {
            if let Ok(ms) = ms_str.parse::<i64>() {
                DateTime::<Utc>::from_timestamp_millis(ms)
                    .map(|dt| dt.to_rfc3339())
                    .unwrap_or_else(now_iso)
            } else {
                now_iso()
            }
        } else if !date_raw.is_empty() {
            DateTime::parse_from_rfc2822(&date_raw)
                .map(|dt| dt.with_timezone(&Utc).to_rfc3339())
                .unwrap_or_else(|_| now_iso())
        } else {
            now_iso()
        };

        let is_read = !label_ids.iter().any(|l| l == "UNREAD");
        let is_starred = label_ids.iter().any(|l| l == "STARRED");
        let is_sent_by_me = label_ids.iter().any(|l| l == "SENT")
            || (!self.ctx.email_address.is_empty()
                && from_address.eq_ignore_ascii_case(self.ctx.email_address.trim()));

        Ok(Some(RawEmail {
            provider_message_id: msg_id.to_string(),
            provider_thread_id: val["threadId"].as_str().map(ToString::to_string),
            internet_message_id,
            in_reply_to,
            references,
            folder_name,
            from_address,
            from_name,
            to,
            cc,
            bcc: Vec::new(),
            reply_to: None,
            list_unsubscribe,
            list_unsubscribe_post,
            subject,
            body_plain,
            body_html: html_out,
            received_at,
            is_read,
            is_starred,
            is_sent_by_me,
            headers,
            attachments: atts_out,
        }))
    }
}

fn decode_gmail_b64(raw: &str) -> Result<Vec<u8>, base64::DecodeError> {
    let normalized = raw.trim().replace('-', "+").replace('_', "/");
    let pad = (4 - (normalized.len() % 4)) % 4;
    let padded = format!("{normalized}{}", "=".repeat(pad));
    base64::engine::general_purpose::STANDARD.decode(padded)
}

#[async_trait]
impl EmailConnector for GmailConnector {
    async fn test_connection(&self) -> AppResult<()> {
        let (_, api_base, _, _) = self.bases_and_client_creds().await;
        let _ = self
            .authed_json(
                Method::GET,
                &format!("{api_base}/gmail/v1/users/me/profile"),
                None,
            )
            .await?;
        Ok(())
    }

    async fn list_folders(&self) -> AppResult<Vec<MailFolderDto>> {
        let (_, api_base, _, _) = self.bases_and_client_creds().await;
        let val = self
            .authed_json(
                Method::GET,
                &format!("{api_base}/gmail/v1/users/me/labels"),
                None,
            )
            .await?;
        let mut out = Vec::new();
        if let Some(arr) = val["labels"].as_array() {
            for l in arr {
                let id = l["id"].as_str().unwrap_or_default().to_string();
                let name = l["name"].as_str().unwrap_or(&id).to_string();
                if id.is_empty() {
                    continue;
                }
                out.push(MailFolderDto {
                    id: id.clone(),
                    name: id,
                    display_name: name,
                    total_count: l["messagesTotal"].as_u64(),
                    unread_count: l["messagesUnread"].as_u64(),
                    selectable: true,
                });
            }
        }
        if out.is_empty() {
            out.push(MailFolderDto {
                id: "INBOX".to_string(),
                name: "INBOX".to_string(),
                display_name: "INBOX".to_string(),
                total_count: None,
                unread_count: None,
                selectable: true,
            });
        }
        Ok(out)
    }

    async fn sync_delta(
        &self,
        cursor: &Value,
        initial_sync_days: u32,
        selected_folders: &[String],
    ) -> AppResult<SyncDeltaResult> {
        let (_, api_base, _, _) = self.bases_and_client_creds().await;
        let mut msg_ids: Vec<String> = Vec::new();
        let mut seen_ids: HashSet<String> = HashSet::new();
        let mut latest_history_id = cursor["historyId"].as_str().map(ToString::to_string);
        let mut need_full_list = latest_history_id.is_none();

        if let Some(start_hid) = latest_history_id.clone() {
            let mut page_token: Option<String> = None;
            loop {
                let mut url = format!(
                    "{api_base}/gmail/v1/users/me/history?startHistoryId={start_hid}&historyTypes=messageAdded"
                );
                if let Some(ref pt) = page_token {
                    url.push_str(&format!("&pageToken={pt}"));
                }
                let (status, text) = self.authed_request(Method::GET, &url, None).await?;
                if status == reqwest::StatusCode::NOT_FOUND {
                    // Expired historyId -> fallback to full bounded sync
                    need_full_list = true;
                    msg_ids.clear();
                    seen_ids.clear();
                    latest_history_id = None;
                    break;
                }
                if !status.is_success() {
                    return Err(AppError::BadRequest(format!(
                        "Gmail history.list HTTP {status}: {}",
                        text.chars().take(240).collect::<String>()
                    )));
                }
                let val: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
                if let Some(hid) = val["historyId"].as_str() {
                    latest_history_id = Some(hid.to_string());
                }
                if let Some(hist) = val["history"].as_array() {
                    for entry in hist {
                        if let Some(added) = entry["messagesAdded"].as_array() {
                            for item in added {
                                if let Some(id) = item["message"]["id"].as_str() {
                                    if seen_ids.insert(id.to_string()) {
                                        msg_ids.push(id.to_string());
                                    }
                                }
                            }
                        }
                    }
                }
                if let Some(next_pt) = val["nextPageToken"].as_str().filter(|s| !s.is_empty()) {
                    page_token = Some(next_pt.to_string());
                } else {
                    break;
                }
            }
        }

        if need_full_list {
            let after_unix =
                (Utc::now() - ChronoDuration::days(initial_sync_days.max(1) as i64)).timestamp();
            let mut page_token: Option<String> = None;
            loop {
                let mut url = format!(
                    "{api_base}/gmail/v1/users/me/messages?q=after:{after_unix}&maxResults=100"
                );
                if let Some(ref pt) = page_token {
                    url.push_str(&format!("&pageToken={pt}"));
                }
                let val = self.authed_json(Method::GET, &url, None).await?;
                if let Some(arr) = val["messages"].as_array() {
                    for m in arr {
                        if let Some(id) = m["id"].as_str() {
                            if seen_ids.insert(id.to_string()) {
                                msg_ids.push(id.to_string());
                            }
                        }
                    }
                }
                if let Some(next_pt) = val["nextPageToken"].as_str().filter(|s| !s.is_empty()) {
                    page_token = Some(next_pt.to_string());
                } else {
                    break;
                }
            }

            if let Ok(prof) = self
                .authed_json(
                    Method::GET,
                    &format!("{api_base}/gmail/v1/users/me/profile"),
                    None,
                )
                .await
            {
                if let Some(hid) = prof["historyId"].as_str() {
                    latest_history_id = Some(hid.to_string());
                }
            }
        }

        let mut emails = Vec::new();
        let mut fetch_failures = 0usize;
        for id in msg_ids {
            match self
                .fetch_and_map_message(&api_base, &id, selected_folders)
                .await
            {
                Ok(Some(mapped)) => emails.push(mapped),
                Ok(None) => {}
                Err(AppError::NotFound(_)) => {}
                Err(e) => {
                    fetch_failures += 1;
                    tracing::warn!(msg_id = %id, error = %e, "Failed fetching Gmail message");
                }
            }
        }

        // Hold back cursor advancement if any non-404 message fetches failed so transient errors
        // never permanently drop messages (SYN-020).
        let new_cursor = if fetch_failures > 0 {
            cursor.clone()
        } else if let Some(hid) = latest_history_id {
            json!({ "historyId": hid })
        } else {
            json!({})
        };

        Ok(SyncDeltaResult {
            emails,
            removed_provider_ids: Vec::new(),
            new_cursor,
        })
    }

    async fn fetch_attachment(
        &self,
        provider_message_id: &str,
        provider_attachment_id: &str,
    ) -> AppResult<RawEmailAttachment> {
        let (_, api_base, _, _) = self.bases_and_client_creds().await;
        let bytes = self
            .fetch_attachment_bytes(&api_base, provider_message_id, provider_attachment_id)
            .await;
        if bytes.is_empty() {
            return Err(AppError::NotFound(
                "Attachment not found on Gmail".to_string(),
            ));
        }
        Ok(RawEmailAttachment {
            provider_attachment_id: Some(provider_attachment_id.to_string()),
            filename: "attachment.bin".to_string(),
            mime_type: "application/octet-stream".to_string(),
            content_id: None,
            is_inline: false,
            bytes,
        })
    }

    async fn send_message(&self, msg: &OutboundPayload) -> AppResult<Option<String>> {
        let (_, api_base, _, _) = self.bases_and_client_creds().await;
        let raw_mime = build_rfc5322_message(
            &self.ctx.email_address,
            &self.ctx.display_name,
            msg,
        )?;
        let encoded = URL_SAFE_NO_PAD.encode(&raw_mime);
        let mut req_body = json!({ "raw": encoded });
        if matches!(msg.mode, ComposeMode::Reply | ComposeMode::ReplyAll) {
            if let Some(tid) = msg
                .provider_thread_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                req_body["threadId"] = json!(tid);
            }
        }
        let resp = self
            .authed_json(
                Method::POST,
                &format!("{api_base}/gmail/v1/users/me/messages/send"),
                Some(&req_body),
            )
            .await?;
        Ok(resp["id"].as_str().map(ToString::to_string))
    }

    async fn save_draft(&self, msg: &OutboundPayload) -> AppResult<DraftResult> {
        let (_, api_base, _, _) = self.bases_and_client_creds().await;
        let raw_mime = build_rfc5322_message(
            &self.ctx.email_address,
            &self.ctx.display_name,
            msg,
        )?;
        let encoded = URL_SAFE_NO_PAD.encode(&raw_mime);
        let mut msg_obj = json!({ "raw": encoded });
        if matches!(msg.mode, ComposeMode::Reply | ComposeMode::ReplyAll) {
            if let Some(tid) = msg
                .provider_thread_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                msg_obj["threadId"] = json!(tid);
            }
        }
        let resp = self
            .authed_json(
                Method::POST,
                &format!("{api_base}/gmail/v1/users/me/drafts"),
                Some(&json!({ "message": msg_obj })),
            )
            .await?;
        Ok(DraftResult {
            provider_draft_id: resp["id"].as_str().map(ToString::to_string),
            folder_name: "DRAFT".to_string(),
        })
    }

    async fn sync_flags(&self, op: &FlagSyncOp) -> AppResult<()> {
        let (_, api_base, _, _) = self.bases_and_client_creds().await;
        let mut add_labels: Vec<&str> = Vec::new();
        let mut remove_labels: Vec<&str> = Vec::new();

        if let Some(read) = op.mark_read {
            if read {
                remove_labels.push("UNREAD");
            } else {
                add_labels.push("UNREAD");
            }
        }
        if let Some(starred) = op.mark_starred {
            if starred {
                add_labels.push("STARRED");
            } else {
                remove_labels.push("STARRED");
            }
        }
        if op.archive {
            remove_labels.push("INBOX");
        }
        if op.trash {
            add_labels.push("TRASH");
            remove_labels.push("INBOX");
        }

        if add_labels.is_empty() && remove_labels.is_empty() {
            return Ok(());
        }

        let _ = self
            .authed_json(
                Method::POST,
                &format!(
                    "{api_base}/gmail/v1/users/me/messages/{}/modify",
                    op.provider_message_id
                ),
                Some(&json!({
                    "addLabelIds": add_labels,
                    "removeLabelIds": remove_labels,
                })),
            )
            .await?;
        Ok(())
    }
}
