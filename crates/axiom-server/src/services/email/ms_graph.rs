use super::{
    extract_first_http_unsubscribe, AccountRuntimeContext, DraftResult, EmailAddress,
    EmailConnector, FlagSyncOp, OutboundPayload, RawEmail, RawEmailAttachment, SyncDeltaResult,
};
use crate::db::now_iso;
use crate::error::{AppError, AppResult};
use crate::services::html_email;
use crate::services::ssrf::SsrfGuard;
use async_trait::async_trait;
use axiom_shared::{
    ComposeMode, MailFolderDto, MicrosoftDeviceCodeRequest, MicrosoftDeviceCodeResponse,
};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use chrono::{Duration as ChronoDuration, Utc};
use reqwest::Method;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;

pub fn resolve_ms_oauth_base(override_url: Option<&str>) -> String {
    if let Some(u) = override_url.map(str::trim).filter(|s| !s.is_empty()) {
        return u.trim_end_matches('/').to_string();
    }
    for key in ["AXIOM_MS_OAUTH_URL", "MS_OAUTH_BASE_URL", "MS_OAUTH_BASE"] {
        if let Ok(v) = std::env::var(key) {
            let t = v.trim();
            if !t.is_empty() {
                return t.trim_end_matches('/').to_string();
            }
        }
    }
    "https://login.microsoftonline.com".to_string()
}

pub fn resolve_ms_graph_base(override_url: Option<&str>) -> String {
    let raw = if let Some(u) = override_url.map(str::trim).filter(|s| !s.is_empty()) {
        u.trim_end_matches('/').to_string()
    } else {
        let mut found = None;
        for key in ["AXIOM_MS_GRAPH_URL", "MS_GRAPH_BASE_URL", "MS_GRAPH_BASE"] {
            if let Ok(v) = std::env::var(key) {
                let t = v.trim();
                if !t.is_empty() {
                    found = Some(t.trim_end_matches('/').to_string());
                    break;
                }
            }
        }
        found.unwrap_or_else(|| "https://graph.microsoft.com/v1.0".to_string())
    };
    if raw.ends_with("/v1.0") || raw.ends_with("/beta") {
        raw
    } else {
        format!("{raw}/v1.0")
    }
}

pub fn resolve_ms_client_id(override_id: Option<&str>) -> String {
    if let Some(id) = override_id.map(str::trim).filter(|s| !s.is_empty()) {
        return id.to_string();
    }
    for key in ["AXIOM_MS_CLIENT_ID", "MS_GRAPH_CLIENT_ID", "MICROSOFT_CLIENT_ID"] {
        if let Ok(v) = std::env::var(key) {
            let t = v.trim();
            if !t.is_empty() {
                return t.to_string();
            }
        }
    }
    "axiom-desktop-client".to_string()
}

pub fn resolve_ms_tenant_id(override_tenant: Option<&str>) -> String {
    if let Some(t) = override_tenant.map(str::trim).filter(|s| !s.is_empty()) {
        return t.to_string();
    }
    for key in ["AXIOM_MS_TENANT_ID", "MS_GRAPH_TENANT_ID", "MICROSOFT_TENANT_ID"] {
        if let Ok(v) = std::env::var(key) {
            let tr = v.trim();
            if !tr.is_empty() {
                return tr.to_string();
            }
        }
    }
    "common".to_string()
}

fn env_ms_oauth_urls() -> Vec<String> {
    ["AXIOM_MS_OAUTH_URL", "MS_OAUTH_BASE_URL", "MS_OAUTH_BASE"]
        .iter()
        .filter_map(|k| std::env::var(k).ok())
        .map(|v| v.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

fn env_ms_graph_urls() -> Vec<String> {
    ["AXIOM_MS_GRAPH_URL", "MS_GRAPH_BASE_URL", "MS_GRAPH_BASE"]
        .iter()
        .filter_map(|k| std::env::var(k).ok())
        .map(|v| v.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

fn env_ms_all_urls() -> Vec<String> {
    let mut out = env_ms_oauth_urls();
    out.extend(env_ms_graph_urls());
    out
}

pub async fn initiate_device_code(
    ssrf: &SsrfGuard,
    req: &MicrosoftDeviceCodeRequest,
) -> AppResult<MicrosoftDeviceCodeResponse> {
    let oauth_base = resolve_ms_oauth_base(req.oauth_base_url.as_deref());
    let client_id = resolve_ms_client_id(req.client_id.as_deref());
    let tenant = resolve_ms_tenant_id(req.tenant_id.as_deref());
    let url = format!("{oauth_base}/{tenant}/oauth2/v2.0/devicecode");

    let (_, client) = ssrf
        .validate_external_or_allowed_url(&url, &env_ms_oauth_urls(), Duration::from_secs(30))
        .await?;
    let resp = client
        .post(&url)
        .form(&[
            ("client_id", client_id.as_str()),
            ("scope", "Mail.Read Mail.ReadWrite Mail.Send offline_access User.Read"),
        ])
        .send()
        .await
        .map_err(|e| AppError::BadRequest(format!("Microsoft devicecode request failed: {e}")))?;

    let status = resp.status();
    let val: Value = resp.json().await.map_err(|e| {
        AppError::BadRequest(format!("Microsoft devicecode invalid JSON ({status}): {e}"))
    })?;
    if !status.is_success() {
        let msg = val["error_description"]
            .as_str()
            .or_else(|| val["error"].as_str())
            .unwrap_or("Microsoft devicecode failed");
        return Err(AppError::BadRequest(msg.to_string()));
    }

    Ok(MicrosoftDeviceCodeResponse {
        device_code: val["device_code"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
        user_code: val["user_code"].as_str().unwrap_or_default().to_string(),
        verification_uri: val["verification_uri"]
            .as_str()
            .or_else(|| val["verification_url"].as_str())
            .unwrap_or("https://microsoft.com/devicelogin")
            .to_string(),
        expires_in: val["expires_in"].as_u64().unwrap_or(900),
        interval: val["interval"].as_u64().unwrap_or(5),
        message: val["message"]
            .as_str()
            .unwrap_or("Enter the code to sign in with Microsoft.")
            .to_string(),
    })
}

pub enum DevicePollOutcome {
    Pending,
    Success {
        email_address: String,
        display_name: String,
        credentials_json: Value,
    },
}

pub async fn poll_device_code_once(
    ssrf: &SsrfGuard,
    device_code: &str,
    client_id_opt: Option<&str>,
    tenant_id_opt: Option<&str>,
    oauth_base_opt: Option<&str>,
    graph_base_opt: Option<&str>,
) -> AppResult<DevicePollOutcome> {
    let oauth_base = resolve_ms_oauth_base(oauth_base_opt);
    let graph_base = resolve_ms_graph_base(graph_base_opt);
    let client_id = resolve_ms_client_id(client_id_opt);
    let tenant = resolve_ms_tenant_id(tenant_id_opt);
    let token_url = format!("{oauth_base}/{tenant}/oauth2/v2.0/token");

    let (_, oauth_client) = ssrf
        .validate_external_or_allowed_url(&token_url, &env_ms_oauth_urls(), Duration::from_secs(30))
        .await?;
    let me_url = format!("{graph_base}/me");
    let (_, graph_client) = ssrf
        .validate_external_or_allowed_url(&me_url, &env_ms_graph_urls(), Duration::from_secs(30))
        .await?;

    let resp = oauth_client
        .post(&token_url)
        .form(&[
            ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
            ("client_id", client_id.as_str()),
            ("device_code", device_code),
        ])
        .send()
        .await
        .map_err(|e| AppError::BadRequest(format!("Microsoft token poll failed: {e}")))?;

    let status = resp.status();
    let val: Value = resp
        .json()
        .await
        .map_err(|e| AppError::BadRequest(format!("Microsoft token invalid JSON: {e}")))?;

    if !status.is_success() {
        let err_code = val["error"].as_str().unwrap_or("");
        if err_code == "authorization_pending" || err_code == "slow_down" {
            return Ok(DevicePollOutcome::Pending);
        }
        let msg = val["error_description"]
            .as_str()
            .or_else(|| val["error"].as_str())
            .unwrap_or("Microsoft authentication failed");
        return Err(AppError::BadRequest(msg.to_string()));
    }

    let access_token = val["access_token"]
        .as_str()
        .ok_or_else(|| AppError::BadRequest("Missing access_token from Microsoft".to_string()))?
        .to_string();
    let refresh_token = val["refresh_token"].as_str().unwrap_or("").to_string();
    let expires_in = val["expires_in"].as_i64().unwrap_or(3600);
    let expires_at = Utc::now().timestamp() + expires_in;

    // Fetch /me profile
    let me_resp = graph_client
        .get(&me_url)
        .bearer_auth(&access_token)
        .send()
        .await
        .map_err(|e| AppError::BadRequest(format!("Microsoft Graph /me failed: {e}")))?;

    let me_status = me_resp.status();
    let me_val: Value = me_resp.json().await.unwrap_or(Value::Null);
    if !me_status.is_success() {
        return Err(AppError::BadRequest(format!(
            "Microsoft Graph /me returned {me_status}"
        )));
    }

    let email_address = me_val["mail"]
        .as_str()
        .or_else(|| me_val["userPrincipalName"].as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::BadRequest("Microsoft profile missing email address".to_string()))?
        .to_ascii_lowercase();
    let display_name = me_val["displayName"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&email_address)
        .to_string();

    let creds = json!({
        "accessToken": access_token,
        "refreshToken": refresh_token,
        "expiresAt": expires_at,
        "clientId": client_id,
        "tenantId": tenant,
        "oauthBaseUrl": oauth_base,
        "graphBaseUrl": graph_base,
    });

    Ok(DevicePollOutcome::Success {
        email_address,
        display_name,
        credentials_json: creds,
    })
}

pub struct MsGraphConnector {
    ctx: AccountRuntimeContext,
    creds: Arc<Mutex<Value>>,
    refresh_lock: Arc<Mutex<()>>,
}

impl MsGraphConnector {
    pub fn new(ctx: AccountRuntimeContext) -> AppResult<Self> {
        let creds = Arc::new(Mutex::new(ctx.credentials_json.clone()));
        Ok(Self {
            ctx,
            creds,
            refresh_lock: Arc::new(Mutex::new(())),
        })
    }

    async fn oauth_and_graph_bases(&self) -> (String, String, String, String) {
        let g = self.creds.lock().await;
        let oauth_override = g["oauthBaseUrl"].as_str();
        let graph_override = g["graphBaseUrl"].as_str();
        let client_override = g["clientId"].as_str();
        let tenant_override = g["tenantId"].as_str();
        (
            resolve_ms_oauth_base(oauth_override),
            resolve_ms_graph_base(graph_override),
            resolve_ms_client_id(client_override),
            resolve_ms_tenant_id(tenant_override),
        )
    }

    async fn refresh_tokens(&self) -> AppResult<String> {
        let _guard = self.refresh_lock.lock().await;
        let (oauth_base, _, client_id, tenant) = self.oauth_and_graph_bases().await;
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
                "Microsoft refresh_token missing; re-authentication required".to_string(),
            ));
        }

        let token_url = format!("{oauth_base}/{tenant}/oauth2/v2.0/token");
        let (_, client) = self
            .ctx
            .ssrf
            .validate_external_or_allowed_url(&token_url, &env_ms_oauth_urls(), Duration::from_secs(30))
            .await?;
        let resp = client
            .post(&token_url)
            .form(&[
                ("grant_type", "refresh_token"),
                ("client_id", client_id.as_str()),
                ("refresh_token", refresh_tok.as_str()),
                ("scope", "Mail.Read Mail.ReadWrite Mail.Send offline_access User.Read"),
            ])
            .send()
            .await
            .map_err(|e| AppError::BadRequest(format!("Microsoft token refresh failed: {e}")))?;

        let status = resp.status();
        let val: Value = resp
            .json()
            .await
            .map_err(|e| AppError::BadRequest(format!("Microsoft refresh invalid JSON: {e}")))?;
        if !status.is_success() {
            let msg = val["error_description"]
                .as_str()
                .or_else(|| val["error"].as_str())
                .unwrap_or("Microsoft token refresh rejected");
            return Err(AppError::Unauthorized(msg.to_string()));
        }

        let new_access = val["access_token"]
            .as_str()
            .ok_or_else(|| AppError::Unauthorized("Refresh missing access_token".to_string()))?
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
    ) -> AppResult<reqwest::Response> {
        let env_allowed = env_ms_all_urls();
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
                .map_err(|e| AppError::BadRequest(format!("Microsoft Graph request failed: {e}")))?;
            if resp.status() == reqwest::StatusCode::UNAUTHORIZED && attempt == 0 {
                token = self.refresh_tokens().await?;
                continue;
            }
            return Ok(resp);
        }
        Err(AppError::Unauthorized(
            "Microsoft Graph unauthorized after token refresh".to_string(),
        ))
    }

    async fn authed_json(
        &self,
        method: Method,
        url: &str,
        json_body: Option<&Value>,
    ) -> AppResult<Value> {
        let resp = self.authed_request(method, url, json_body).await?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(AppError::BadRequest(format!(
                "Microsoft Graph HTTP {status}: {}",
                text.chars().take(300).collect::<String>()
            )));
        }
        if text.trim().is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(&text)
            .map_err(|e| AppError::BadRequest(format!("Microsoft Graph invalid JSON: {e}")))
    }

    fn map_graph_recipient(r: &Value) -> Option<EmailAddress> {
        let ea = r.get("emailAddress")?;
        let address = ea.get("address")?.as_str()?.trim().to_string();
        if address.is_empty() {
            return None;
        }
        let name = ea
            .get("name")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        Some(EmailAddress { name, address })
    }

    async fn fetch_graph_attachments(
        &self,
        graph_base: &str,
        msg_id: &str,
    ) -> Vec<RawEmailAttachment> {
        let url = format!("{graph_base}/me/messages/{msg_id}/attachments");
        let Ok(val) = self.authed_json(Method::GET, &url, None).await else {
            return Vec::new();
        };
        let Some(arr) = val.get("value").and_then(|v| v.as_array()) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for item in arr {
            let att_id = item["id"].as_str().map(ToString::to_string);
            let name = item["name"]
                .as_str()
                .unwrap_or("attachment.bin")
                .to_string();
            let mime = item["contentType"]
                .as_str()
                .unwrap_or("application/octet-stream")
                .to_string();
            let content_id = item["contentId"]
                .as_str()
                .map(|s| s.trim().trim_start_matches('<').trim_end_matches('>').to_string())
                .filter(|s| !s.is_empty());
            let is_inline = item["isInline"].as_bool().unwrap_or(false) || content_id.is_some();
            let bytes = if let Some(b64) = item["contentBytes"].as_str() {
                B64.decode(b64).unwrap_or_default()
            } else if let Some(ref aid) = att_id {
                let raw_url = format!("{graph_base}/me/messages/{msg_id}/attachments/{aid}/$value");
                if let Ok(resp) = self.authed_request(Method::GET, &raw_url, None).await {
                    resp.bytes().await.map(|b| b.to_vec()).unwrap_or_default()
                } else {
                    Vec::new()
                }
            } else {
                Vec::new()
            };
            if !bytes.is_empty() {
                out.push(RawEmailAttachment {
                    provider_attachment_id: att_id,
                    filename: name,
                    mime_type: mime,
                    content_id,
                    is_inline,
                    bytes,
                });
            }
        }
        out
    }

    async fn map_graph_message(
        &self,
        graph_base: &str,
        item: &Value,
        folder: &str,
    ) -> Option<RawEmail> {
        // Filter tombstones cleanly
        if item.get("@removed").is_some() {
            return None;
        }
        let id = item["id"].as_str()?.to_string();
        let subject = item["subject"]
            .as_str()
            .unwrap_or("(no subject)")
            .to_string();
        let from = Self::map_graph_recipient(&item["from"]).unwrap_or(EmailAddress {
            name: Some("Unknown".to_string()),
            address: "unknown@unknown".to_string(),
        });
        let to: Vec<EmailAddress> = item["toRecipients"]
            .as_array()
            .map(|a| a.iter().filter_map(Self::map_graph_recipient).collect())
            .unwrap_or_default();
        let cc: Vec<EmailAddress> = item["ccRecipients"]
            .as_array()
            .map(|a| a.iter().filter_map(Self::map_graph_recipient).collect())
            .unwrap_or_default();

        let body_content = item["body"]["content"].as_str().unwrap_or("").to_string();
        let body_type = item["body"]["contentType"]
            .as_str()
            .unwrap_or("text")
            .to_ascii_lowercase();
        let (body_html, body_plain) = if body_type == "html" {
            let clean = html_email::html_to_clean_text(&body_content);
            let plain = if clean.is_empty() {
                item["bodyPreview"].as_str().unwrap_or("").to_string()
            } else {
                clean
            };
            (Some(body_content), plain)
        } else {
            let plain = if body_content.is_empty() {
                item["bodyPreview"].as_str().unwrap_or("").to_string()
            } else {
                body_content
            };
            (None, plain)
        };

        let mut headers = BTreeMap::new();
        let mut internet_message_id = item["internetMessageId"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let mut in_reply_to = None;
        let mut references = Vec::new();
        let mut list_unsubscribe = None;
        let mut list_unsubscribe_post = None;

        if let Some(hdrs) = item["internetMessageHeaders"].as_array() {
            for h in hdrs {
                if let (Some(name), Some(val)) = (h["name"].as_str(), h["value"].as_str()) {
                    headers.insert(name.to_string(), val.to_string());
                    if name.eq_ignore_ascii_case("Message-ID") && internet_message_id.is_none() {
                        internet_message_id = Some(val.trim().to_string());
                    } else if name.eq_ignore_ascii_case("In-Reply-To") && in_reply_to.is_none() {
                        in_reply_to = Some(val.trim().to_string());
                    } else if name.eq_ignore_ascii_case("References") {
                        references.extend(val.split_whitespace().map(ToString::to_string));
                    } else if name.eq_ignore_ascii_case("List-Unsubscribe")
                        && list_unsubscribe.is_none()
                    {
                        list_unsubscribe = Some(
                            extract_first_http_unsubscribe(val).unwrap_or_else(|| val.to_string()),
                        );
                    } else if name.eq_ignore_ascii_case("List-Unsubscribe-Post")
                        && list_unsubscribe_post.is_none()
                    {
                        list_unsubscribe_post = Some(val.to_string());
                    }
                }
            }
        }

        let attachments = if item["hasAttachments"].as_bool().unwrap_or(false) {
            self.fetch_graph_attachments(graph_base, &id).await
        } else {
            Vec::new()
        };

        let is_sent_by_me = (!self.ctx.email_address.is_empty()
            && from
                .address
                .eq_ignore_ascii_case(self.ctx.email_address.trim()))
            || folder.to_ascii_lowercase().contains("sent");

        Some(RawEmail {
            provider_message_id: id,
            provider_thread_id: item["conversationId"].as_str().map(ToString::to_string),
            internet_message_id,
            in_reply_to,
            references,
            folder_name: folder.to_string(),
            from_address: from.address.to_ascii_lowercase(),
            from_name: from.name.unwrap_or_else(|| from.address.clone()),
            to,
            cc,
            bcc: Vec::new(),
            reply_to: None,
            list_unsubscribe,
            list_unsubscribe_post,
            subject,
            body_plain,
            body_html,
            received_at: item["receivedDateTime"]
                .as_str()
                .or_else(|| item["sentDateTime"].as_str())
                .or_else(|| item["createdDateTime"].as_str())
                .and_then(super::normalize_email_timestamp)
                .unwrap_or_else(now_iso),
            is_read: item["isRead"].as_bool().unwrap_or(false),
            is_starred: item["flag"]["flagStatus"].as_str() == Some("flagged"),
            is_sent_by_me,
            headers,
            attachments,
        })
    }
}

#[async_trait]
impl EmailConnector for MsGraphConnector {
    async fn test_connection(&self) -> AppResult<()> {
        let (_, graph_base, _, _) = self.oauth_and_graph_bases().await;
        let _ = self
            .authed_json(Method::GET, &format!("{graph_base}/me"), None)
            .await?;
        Ok(())
    }

    async fn list_folders(&self) -> AppResult<Vec<MailFolderDto>> {
        let (_, graph_base, _, _) = self.oauth_and_graph_bases().await;
        let val = self
            .authed_json(
                Method::GET,
                &format!("{graph_base}/me/mailFolders?$top=100"),
                None,
            )
            .await?;
        let mut out = Vec::new();
        if let Some(arr) = val["value"].as_array() {
            for f in arr {
                let id = f["id"].as_str().unwrap_or_default().to_string();
                let disp = f["displayName"].as_str().unwrap_or(&id).to_string();
                if id.is_empty() && disp.is_empty() {
                    continue;
                }
                out.push(MailFolderDto {
                    id: if id.is_empty() { disp.clone() } else { id },
                    name: disp.clone(),
                    display_name: disp,
                    total_count: f["totalItemCount"].as_u64(),
                    unread_count: f["unreadItemCount"].as_u64(),
                    selectable: true,
                });
            }
        }
        if out.is_empty() {
            out.push(MailFolderDto {
                id: "INBOX".to_string(),
                name: "INBOX".to_string(),
                display_name: "Inbox".to_string(),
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
        let (_, graph_base, _, _) = self.oauth_and_graph_bases().await;
        let folders_to_sync: Vec<String> = if selected_folders.is_empty() {
            vec!["INBOX".to_string()]
        } else {
            selected_folders.to_vec()
        };

        let mut new_folders_cursor = cursor
            .get("folders")
            .and_then(|v| v.as_object())
            .cloned()
            .unwrap_or_default();
        let mut emails = Vec::new();
        let mut removed = Vec::new();

        for folder in &folders_to_sync {
            let folder_id = if folder.eq_ignore_ascii_case("INBOX") {
                "inbox".to_string()
            } else {
                folder.clone()
            };

            let mut next_url = new_folders_cursor
                .get(folder)
                .and_then(|v| v.as_str())
                .map(ToString::to_string)
                .unwrap_or_else(|| {
                    let since = (Utc::now() - ChronoDuration::days(initial_sync_days.max(1) as i64))
                        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
                    format!(
                        "{graph_base}/me/mailFolders/{folder_id}/messages/delta?$filter=receivedDateTime ge {since}&$select=id,parentFolderId,subject,from,toRecipients,ccRecipients,receivedDateTime,bodyPreview,body,hasAttachments,conversationId,internetMessageHeaders,isRead&$top=50"
                    )
                });

            let mut latest_delta: Option<String> = None;
            loop {
                let val = self.authed_json(Method::GET, &next_url, None).await?;
                if let Some(arr) = val["value"].as_array() {
                    for item in arr {
                        if item.get("@removed").is_some() {
                            if let Some(rid) = item["id"].as_str() {
                                removed.push(rid.to_string());
                            }
                            continue;
                        }
                        if let Some(mapped) = self.map_graph_message(&graph_base, item, folder).await
                        {
                            emails.push(mapped);
                        }
                    }
                }
                if let Some(dl) = val["@odata.deltaLink"].as_str() {
                    latest_delta = Some(dl.to_string());
                }
                if let Some(nl) = val["@odata.nextLink"].as_str() {
                    next_url = nl.to_string();
                } else {
                    break;
                }
            }

            if let Some(dl) = latest_delta {
                new_folders_cursor.insert(folder.clone(), json!(dl));
            }
        }

        Ok(SyncDeltaResult {
            emails,
            removed_provider_ids: removed,
            new_cursor: json!({ "folders": new_folders_cursor }),
        })
    }

    async fn fetch_attachment(
        &self,
        provider_message_id: &str,
        provider_attachment_id: &str,
    ) -> AppResult<RawEmailAttachment> {
        let (_, graph_base, _, _) = self.oauth_and_graph_bases().await;
        let meta_url =
            format!("{graph_base}/me/messages/{provider_message_id}/attachments/{provider_attachment_id}");
        let val = self.authed_json(Method::GET, &meta_url, None).await?;
        let name = val["name"]
            .as_str()
            .unwrap_or("attachment.bin")
            .to_string();
        let mime = val["contentType"]
            .as_str()
            .unwrap_or("application/octet-stream")
            .to_string();
        let content_id = val["contentId"].as_str().map(ToString::to_string);
        let is_inline = val["isInline"].as_bool().unwrap_or(false);
        let bytes = if let Some(b64) = val["contentBytes"].as_str() {
            B64.decode(b64).unwrap_or_default()
        } else {
            let raw_url = format!("{meta_url}/$value");
            let resp = self.authed_request(Method::GET, &raw_url, None).await?;
            resp.bytes().await.map(|b| b.to_vec()).unwrap_or_default()
        };
        Ok(RawEmailAttachment {
            provider_attachment_id: Some(provider_attachment_id.to_string()),
            filename: name,
            mime_type: mime,
            content_id,
            is_inline,
            bytes,
        })
    }

    async fn send_message(&self, msg: &OutboundPayload) -> AppResult<Option<String>> {
        let (_, graph_base, _, _) = self.oauth_and_graph_bases().await;
        let html_content = msg
            .body_html
            .clone()
            .filter(|h| !h.trim().is_empty())
            .unwrap_or_else(|| html_email::markdown_to_html(&msg.body_plain));
        let reply_only = msg
            .reply_only_html
            .as_deref()
            .filter(|h| !h.trim().is_empty())
            .unwrap_or(&html_content);

        let attachments: Vec<Value> = msg
            .attachments
            .iter()
            .map(|a| {
                json!({
                    "@odata.type": "#microsoft.graph.fileAttachment",
                    "name": a.filename,
                    "contentType": a.mime_type,
                    "contentBytes": B64.encode(&a.bytes),
                })
            })
            .collect();

        if matches!(msg.mode, ComposeMode::Reply | ComposeMode::ReplyAll) {
            if let Some(pid) = msg
                .in_reply_to_provider_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let endpoint = if msg.mode == ComposeMode::ReplyAll {
                    "replyAll"
                } else {
                    "reply"
                };
                let enc_pid: String =
                    url::form_urlencoded::byte_serialize(pid.as_bytes()).collect();
                let url = format!("{graph_base}/me/messages/{enc_pid}/{endpoint}");
                // Note: In Microsoft Graph `/reply`, passing `message.body` overwrites the entire
                // thread history! Only pass `comment` (HTML-capable) when attachment-free; when
                // attachments are present, `html_content` already includes the quoted original email.
                let body = if attachments.is_empty() {
                    json!({ "comment": reply_only })
                } else {
                    json!({
                        "message": {
                            "body": { "contentType": "HTML", "content": html_content },
                            "attachments": attachments,
                        }
                    })
                };
                let _ = self.authed_json(Method::POST, &url, Some(&body)).await?;
                return Ok(None);
            }
        }

        let map_recips = |list: &[EmailAddress]| -> Vec<Value> {
            list.iter()
                .map(|r| {
                    json!({
                        "emailAddress": {
                            "address": r.address,
                            "name": r.name.as_deref().unwrap_or(&r.address)
                        }
                    })
                })
                .collect()
        };

        let payload = json!({
            "message": {
                "subject": msg.subject,
                "body": { "contentType": "HTML", "content": html_content },
                "toRecipients": map_recips(&msg.to),
                "ccRecipients": map_recips(&msg.cc),
                "bccRecipients": map_recips(&msg.bcc),
                "attachments": attachments,
            },
            "saveToSentItems": true,
        });
        let _ = self
            .authed_json(Method::POST, &format!("{graph_base}/me/sendMail"), Some(&payload))
            .await?;
        Ok(None)
    }

    async fn save_draft(&self, msg: &OutboundPayload) -> AppResult<DraftResult> {
        let (_, graph_base, _, _) = self.oauth_and_graph_bases().await;
        let html_content = msg
            .body_html
            .clone()
            .filter(|h| !h.trim().is_empty())
            .unwrap_or_else(|| html_email::markdown_to_html(&msg.body_plain));
        let reply_only = msg
            .reply_only_html
            .as_deref()
            .filter(|h| !h.trim().is_empty())
            .unwrap_or(&html_content);

        // For replies, use native Graph `createReply` / `createReplyAll` so Exchange links the draft
        // to the original conversationId / In-Reply-To / References, then prepend our reply HTML
        // right above Exchange's generated quoted thread body via PATCH.
        if matches!(msg.mode, ComposeMode::Reply | ComposeMode::ReplyAll) {
            if let Some(pid) = msg
                .in_reply_to_provider_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let endpoint = if msg.mode == ComposeMode::ReplyAll {
                    "createReplyAll"
                } else {
                    "createReply"
                };
                let enc_pid: String =
                    url::form_urlencoded::byte_serialize(pid.as_bytes()).collect();
                let create_url = format!("{graph_base}/me/messages/{enc_pid}/{endpoint}");
                if let Ok(created) = self
                    .authed_json(Method::POST, &create_url, Some(&json!({})))
                    .await
                {
                    if let Some(draft_id) = created["id"].as_str().filter(|s| !s.is_empty()) {
                        let existing_body = created["body"]["content"].as_str().unwrap_or("");
                        let combined_html = if !existing_body.trim().is_empty() {
                            html_email::prepend_html_into_email_body(reply_only, existing_body)
                        } else {
                            html_content.clone()
                        };
                        let enc_did: String =
                            url::form_urlencoded::byte_serialize(draft_id.as_bytes()).collect();
                        let _ = self
                            .authed_json(
                                Method::PATCH,
                                &format!("{graph_base}/me/messages/{enc_did}"),
                                Some(&json!({
                                    "body": { "contentType": "HTML", "content": combined_html }
                                })),
                            )
                            .await?;
                        return Ok(DraftResult {
                            provider_draft_id: Some(draft_id.to_string()),
                            folder_name: "Drafts".to_string(),
                        });
                    }
                }
            }
        }

        let map_recips = |list: &[EmailAddress]| -> Vec<Value> {
            list.iter()
                .map(|r| {
                    json!({
                        "emailAddress": {
                            "address": r.address,
                            "name": r.name.as_deref().unwrap_or(&r.address)
                        }
                    })
                })
                .collect()
        };

        let body = json!({
            "subject": msg.subject,
            "body": { "contentType": "HTML", "content": html_content },
            "toRecipients": map_recips(&msg.to),
            "ccRecipients": map_recips(&msg.cc),
        });

        let created = self
            .authed_json(Method::POST, &format!("{graph_base}/me/messages"), Some(&body))
            .await?;
        Ok(DraftResult {
            provider_draft_id: created["id"].as_str().map(ToString::to_string),
            folder_name: "Drafts".to_string(),
        })
    }

    async fn sync_flags(&self, op: &FlagSyncOp) -> AppResult<()> {
        let (_, graph_base, _, _) = self.oauth_and_graph_bases().await;
        let msg_id = &op.provider_message_id;

        if op.mark_read.is_some() || op.mark_starred.is_some() {
            let mut patch = serde_json::Map::new();
            if let Some(read) = op.mark_read {
                patch.insert("isRead".to_string(), json!(read));
            }
            if let Some(starred) = op.mark_starred {
                patch.insert(
                    "flag".to_string(),
                    json!({ "flagStatus": if starred { "flagged" } else { "notFlagged" } }),
                );
            }
            let _ = self
                .authed_json(
                    Method::PATCH,
                    &format!("{graph_base}/me/messages/{msg_id}"),
                    Some(&Value::Object(patch)),
                )
                .await?;
        }

        if op.archive {
            let mut dest_id = "archive".to_string();
            if let Ok(folders) = self.list_folders().await {
                if let Some(arch) = folders
                    .into_iter()
                    .find(|f| f.display_name.eq_ignore_ascii_case("Archive"))
                {
                    dest_id = arch.id;
                }
            }
            let _ = self
                .authed_json(
                    Method::POST,
                    &format!("{graph_base}/me/messages/{msg_id}/move"),
                    Some(&json!({ "destinationId": dest_id })),
                )
                .await?;
        }

        if op.trash {
            let _ = self
                .authed_json(
                    Method::DELETE,
                    &format!("{graph_base}/me/messages/{msg_id}"),
                    None,
                )
                .await?;
        }

        Ok(())
    }
}
