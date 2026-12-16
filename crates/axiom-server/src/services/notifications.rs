use crate::db::{now_iso, DbPool};
use crate::error::{AppError, AppResult};
use crate::services::audit::AuditService;
use crate::services::crypto::CryptoService;
use crate::services::settings::SettingsService;
use crate::services::webhooks::{
    format_reqwest_error_without_url, redact_secrets_in_error, DiscordChannelConfig,
    GenericWebhookConfig, NotificationAttachment, SlackChannelConfig, WebhookService,
};
use crate::services::ws::WsHub;
use axiom_shared::{truncate_utf8_safe, ChannelKind, ChannelTestResultDto};
use chrono::{FixedOffset, Timelike, Utc};
use reqwest::multipart::{Form, Part};
use rusqlite::{params, OptionalExtension};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::str::FromStr;
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct TelegramChannelConfig {
    pub bot_token: String,
    pub authorized_chat_ids: Vec<i64>,
}

impl TelegramChannelConfig {
    pub fn from_value(v: &Value) -> AppResult<Self> {
        let bot_token = v
            .get("botToken")
            .or_else(|| v.get("bot_token"))
            .and_then(|x| x.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::BadRequest("Telegram botToken is required".to_string()))?
            .to_string();

        let authorized_chat_ids = parse_authorized_chat_ids(v);
        Ok(Self {
            bot_token,
            authorized_chat_ids,
        })
    }
}

pub fn parse_authorized_chat_ids(v: &Value) -> Vec<i64> {
    let mut set = BTreeSet::new();
    let mut push_val = |val: &Value| {
        if let Some(id) = val.as_i64() {
            set.insert(id);
        } else if let Some(s) = val.as_str() {
            for part in s.split([',', ';', ' ', '\n', '\t']) {
                let p = part.trim();
                if !p.is_empty() {
                    if let Ok(id) = p.parse::<i64>() {
                        set.insert(id);
                    }
                }
            }
        }
    };

    if let Some(arr) = v
        .get("authorizedChatIds")
        .or_else(|| v.get("authorized_chat_ids"))
        .and_then(|x| x.as_array())
    {
        for item in arr {
            push_val(item);
        }
    } else if let Some(raw) = v
        .get("authorizedChatIds")
        .or_else(|| v.get("authorized_chat_ids"))
    {
        push_val(raw);
    }

    if let Some(single) = v.get("chatId").or_else(|| v.get("chat_id")) {
        push_val(single);
    }

    set.into_iter().collect()
}

pub fn resolve_telegram_api_base() -> String {
    for key in ["AXIOM_TELEGRAM_API_URL", "TELEGRAM_API_BASE"] {
        if let Ok(val) = std::env::var(key) {
            let trimmed = val.trim().trim_end_matches('/');
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    "https://api.telegram.org".to_string()
}

pub fn is_in_quiet_hours_at(start_hour: u8, end_hour: u8, current_hour: u8) -> bool {
    if start_hour == end_hour {
        return false;
    }
    if start_hour > end_hour {
        current_hour >= start_hour || current_hour < end_hour
    } else {
        current_hour >= start_hour && current_hour < end_hour
    }
}

#[derive(Debug, Clone)]
pub struct EmailNotifyContext {
    pub email_id: String,
    pub from_address: String,
    pub from_name: String,
    pub subject: String,
    pub received_at: String,
    pub has_attachments: bool,
    pub classification: String,
    pub priority: String,
    pub summary: String,
    pub action_titles: Vec<String>,
    pub contact_policy: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct BroadcastReport {
    pub enabled_channels: usize,
    pub total_sent: usize,
    pub telegram_chat_ids_sent: Vec<i64>,
}

#[derive(Clone)]
pub struct NotificationDispatcher {
    db: DbPool,
    crypto: CryptoService,
    settings: SettingsService,
    audit: AuditService,
    webhooks: WebhookService,
    ws: Option<WsHub>,
    http: reqwest::Client,
}

impl NotificationDispatcher {
    pub fn new(
        db: DbPool,
        crypto: CryptoService,
        settings: SettingsService,
        audit: AuditService,
        webhooks: WebhookService,
    ) -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            db,
            crypto,
            settings,
            audit,
            webhooks,
            ws: None,
            http,
        }
    }

    pub fn with_ws(mut self, ws: WsHub) -> Self {
        self.ws = Some(ws);
        self
    }

    pub fn webhooks(&self) -> &WebhookService {
        &self.webhooks
    }

    pub async fn is_user_in_quiet_hours(&self, user_id: &str) -> bool {
        let Ok(dto) = self.settings.get_user_settings_dto(user_id).await else {
            return false;
        };
        let offset = FixedOffset::east_opt(dto.timezone_offset_minutes.clamp(-720, 840) * 60)
            .unwrap_or_else(|| FixedOffset::east_opt(3 * 3600).unwrap());
        let local_hour = Utc::now().with_timezone(&offset).hour() as u8;
        is_in_quiet_hours_at(dto.quiet_hours_start, dto.quiet_hours_end, local_hour)
    }

    pub async fn send_telegram_message(
        &self,
        cfg: &TelegramChannelConfig,
        message_html: &str,
        inline_keyboard: Option<&Value>,
        attachment: Option<&NotificationAttachment>,
    ) -> AppResult<()> {
        self.send_telegram_message_opts(cfg, message_html, inline_keyboard, attachment, false)
            .await
    }

    pub async fn send_telegram_message_opts(
        &self,
        cfg: &TelegramChannelConfig,
        message_html: &str,
        inline_keyboard: Option<&Value>,
        attachment: Option<&NotificationAttachment>,
        disable_notification: bool,
    ) -> AppResult<()> {
        if cfg.authorized_chat_ids.is_empty() {
            tracing::warn!("Refusing outbound Telegram send: authorizedChatIds is empty (fail-closed)");
            return Err(AppError::BadRequest(
                "Telegram channel has no authorizedChatIds configured".to_string(),
            ));
        }

        let base = resolve_telegram_api_base();
        let text_truncated = truncate_utf8_safe(message_html, 4000).to_string();

        for &chat_id in &cfg.authorized_chat_ids {
            if let Some(att) = attachment {
                let url = format!("{base}/bot{}/sendDocument", cfg.bot_token);
                let caption = truncate_utf8_safe(message_html, 1000).to_string();
                let part = Part::bytes(att.bytes.clone())
                    .file_name(att.filename.clone())
                    .mime_str(&att.mime_type)
                    .unwrap_or_else(|_| {
                        Part::bytes(att.bytes.clone()).file_name(att.filename.clone())
                    });
                let mut form = Form::new()
                    .text("chat_id", chat_id.to_string())
                    .text("caption", caption)
                    .text("parse_mode", "HTML")
                    .part("document", part);
                if disable_notification {
                    form = form.text("disable_notification", "true");
                }
                if let Some(kb) = inline_keyboard {
                    form = form.text("reply_markup", kb.to_string());
                }
                let resp = self
                    .http
                    .post(&url)
                    .multipart(form)
                    .send()
                    .await
                    .map_err(|e| {
                        AppError::BadGateway(format!(
                            "Telegram sendDocument failed: {}",
                            format_reqwest_error_without_url(e)
                        ))
                    })?;
                if !resp.status().is_success() {
                    let status = resp.status();
                    let body = resp.text().await.unwrap_or_default();
                    return Err(AppError::BadGateway(format!(
                        "Telegram sendDocument HTTP {status}: {}",
                        redact_secrets_in_error(truncate_utf8_safe(&body, 300))
                    )));
                }
            } else {
                let url = format!("{base}/bot{}/sendMessage", cfg.bot_token);
                let mut payload = json!({
                    "chat_id": chat_id,
                    "text": text_truncated,
                    "parse_mode": "HTML",
                    "disable_web_page_preview": true,
                    "disable_notification": disable_notification,
                });
                if let Some(kb) = inline_keyboard {
                    payload["reply_markup"] = kb.clone();
                }
                let resp = self
                    .http
                    .post(&url)
                    .json(&payload)
                    .send()
                    .await
                    .map_err(|e| {
                        AppError::BadGateway(format!(
                            "Telegram sendMessage failed: {}",
                            format_reqwest_error_without_url(e)
                        ))
                    })?;
                if !resp.status().is_success() {
                    let status = resp.status();
                    let body = resp.text().await.unwrap_or_default();
                    return Err(AppError::BadGateway(format!(
                        "Telegram sendMessage HTTP {status}: {}",
                        redact_secrets_in_error(truncate_utf8_safe(&body, 300))
                    )));
                }
            }
        }

        Ok(())
    }

    pub async fn dispatch_to_config(
        &self,
        kind: ChannelKind,
        config_val: &Value,
        message: &str,
        title: Option<&str>,
        attachment: Option<&NotificationAttachment>,
        inline_keyboard: Option<&Value>,
    ) -> AppResult<()> {
        match kind {
            ChannelKind::Telegram => {
                let cfg = TelegramChannelConfig::from_value(config_val)?;
                self.send_telegram_message(&cfg, message, inline_keyboard, attachment)
                    .await
            }
            ChannelKind::Discord => {
                let cfg: DiscordChannelConfig = serde_json::from_value(config_val.clone())
                    .map_err(|e| AppError::BadRequest(format!("Invalid Discord config: {e}")))?;
                self.webhooks
                    .send_discord(&cfg, message, title, attachment)
                    .await
            }
            ChannelKind::Slack => {
                let cfg: SlackChannelConfig = serde_json::from_value(config_val.clone())
                    .map_err(|e| AppError::BadRequest(format!("Invalid Slack config: {e}")))?;
                self.webhooks.send_slack(&cfg, message, title).await
            }
            ChannelKind::Webhook => {
                let cfg: GenericWebhookConfig = serde_json::from_value(config_val.clone())
                    .map_err(|e| AppError::BadRequest(format!("Invalid webhook config: {e}")))?;
                self.webhooks
                    .send_generic_webhook(&cfg, message, title)
                    .await
            }
        }
    }

    pub async fn test_channel(
        &self,
        user_id: &str,
        channel_id: &str,
    ) -> AppResult<ChannelTestResultDto> {
        let uid = user_id.to_string();
        let cid = channel_id.to_string();
        let row: Option<(String, String, String)> = self
            .db
            .call(move |conn| {
                use rusqlite::OptionalExtension;
                conn.query_row(
                    "SELECT kind, name, config_enc FROM notification_channels WHERE id = ?1 AND user_id = ?2",
                    params![cid, uid],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()
                .map_err(Into::into)
            })
            .await?;

        let Some((kind_str, name, config_enc)) = row else {
            return Err(AppError::NotFound(
                "Notification channel not found".to_string(),
            ));
        };

        let kind = ChannelKind::from_str(&kind_str)
            .map_err(|e| AppError::Internal(format!("Invalid stored channel kind: {e}")))?;
        let decrypted = self
            .crypto
            .decrypt(&config_enc)
            .map_err(|e| AppError::Internal(format!("Channel config decrypt failed: {e}")))?;
        let config_val: Value = serde_json::from_str(&decrypted)
            .map_err(|e| AppError::Internal(format!("Channel config JSON invalid: {e}")))?;

        let tested_at = now_iso();
        let res = self
            .dispatch_to_config(
                kind,
                &config_val,
                &format!(
                    "✅ <b>Axiom Test Notification</b>\nChannel <b>{}</b> is configured and working.",
                    escape_html(&name)
                ),
                Some("Axiom Test Notification"),
                None,
                None,
            )
            .await;

        let cid_u = channel_id.to_string();
        let uid_u = user_id.to_string();
        let ts_u = tested_at.clone();

        match res {
            Ok(()) => {
                self.db
                    .call(move |conn| {
                        conn.execute(
                            "UPDATE notification_channels SET last_tested_at = ?1, last_error = NULL WHERE id = ?2 AND user_id = ?3",
                            params![ts_u, cid_u, uid_u],
                        )?;
                        Ok(())
                    })
                    .await?;
                self.audit
                    .record(
                        Some(user_id),
                        "CHANNEL_TESTED",
                        "notification_channel",
                        Some(channel_id),
                        json!({ "kind": kind.as_str(), "success": true }),
                    )
                    .await;
                Ok(ChannelTestResultDto {
                    success: true,
                    message: "Test notification sent successfully.".to_string(),
                    tested_at,
                    error: None,
                })
            }
            Err(AppError::SsrfBlocked(msg)) => {
                let safe_msg = redact_channel_secrets(&msg, &config_val);
                let err_msg = truncate_utf8_safe(&safe_msg, 500).to_string();
                self.db
                    .call(move |conn| {
                        conn.execute(
                            "UPDATE notification_channels SET last_tested_at = ?1, last_error = ?2 WHERE id = ?3 AND user_id = ?4",
                            params![ts_u, err_msg, cid_u, uid_u],
                        )?;
                        Ok(())
                    })
                    .await?;
                self.audit
                    .record(
                        Some(user_id),
                        "CHANNEL_TESTED",
                        "notification_channel",
                        Some(channel_id),
                        json!({ "kind": kind.as_str(), "success": false, "ssrfBlocked": true, "error": safe_msg }),
                    )
                    .await;
                Err(AppError::SsrfBlocked(safe_msg))
            }
            Err(err) => {
                let err_str = redact_channel_secrets(&err.to_string(), &config_val);
                let err_db = truncate_utf8_safe(&err_str, 500).to_string();
                self.db
                    .call(move |conn| {
                        conn.execute(
                            "UPDATE notification_channels SET last_tested_at = ?1, last_error = ?2 WHERE id = ?3 AND user_id = ?4",
                            params![ts_u, err_db, cid_u, uid_u],
                        )?;
                        Ok(())
                    })
                    .await?;
                self.audit
                    .record(
                        Some(user_id),
                        "CHANNEL_TESTED",
                        "notification_channel",
                        Some(channel_id),
                        json!({ "kind": kind.as_str(), "success": false, "error": err_str }),
                    )
                    .await;
                Ok(ChannelTestResultDto {
                    success: false,
                    message: err_str.clone(),
                    tested_at,
                    error: Some(err_str),
                })
            }
        }
    }

    pub async fn broadcast_to_user(
        &self,
        user_id: &str,
        message: &str,
        title: Option<&str>,
        attachment: Option<&NotificationAttachment>,
        inline_keyboard: Option<&Value>,
        respect_quiet_hours: bool,
    ) -> AppResult<usize> {
        let report = self
            .broadcast_to_user_detailed(
                user_id,
                message,
                title,
                attachment,
                inline_keyboard,
                respect_quiet_hours,
            )
            .await?;
        Ok(report.total_sent)
    }

    pub async fn broadcast_to_user_detailed(
        &self,
        user_id: &str,
        message: &str,
        title: Option<&str>,
        attachment: Option<&NotificationAttachment>,
        inline_keyboard: Option<&Value>,
        respect_quiet_hours: bool,
    ) -> AppResult<BroadcastReport> {
        if respect_quiet_hours && self.is_user_in_quiet_hours(user_id).await {
            tracing::debug!(user_id = %user_id, "Suppressing notification dispatch during Quiet Hours");
            return Ok(BroadcastReport::default());
        }

        let uid = user_id.to_string();
        let channels: Vec<(String, String, String)> = self
            .db
            .call(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT id, kind, config_enc FROM notification_channels WHERE user_id = ?1 AND is_enabled = 1",
                )?;
                let rows = stmt.query_map(params![uid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
                let mut out = Vec::new();
                for r in rows {
                    out.push(r?);
                }
                Ok(out)
            })
            .await?;

        let mut report = BroadcastReport {
            enabled_channels: channels.len(),
            ..Default::default()
        };
        for (cid, kind_str, config_enc) in channels {
            let Ok(kind) = ChannelKind::from_str(&kind_str) else {
                continue;
            };
            let Ok(decrypted) = self.crypto.decrypt(&config_enc) else {
                continue;
            };
            let Ok(config_val) = serde_json::from_str::<Value>(&decrypted) else {
                continue;
            };

            match self
                .dispatch_to_config(
                    kind,
                    &config_val,
                    message,
                    title,
                    attachment,
                    inline_keyboard,
                )
                .await
            {
                Ok(()) => {
                    report.total_sent += 1;
                    if kind == ChannelKind::Telegram {
                        if let Ok(cfg) = TelegramChannelConfig::from_value(&config_val) {
                            report
                                .telegram_chat_ids_sent
                                .extend(cfg.authorized_chat_ids);
                        }
                    }
                }
                Err(e) => {
                    let safe_err = redact_channel_secrets(&e.to_string(), &config_val);
                    tracing::warn!(channel_id = %cid, kind = %kind_str, error = %safe_err, "Notification channel dispatch failed");
                }
            }
        }

        Ok(report)
    }

    pub async fn notify_new_email(
        &self,
        user_id: &str,
        ctx: &EmailNotifyContext,
    ) -> AppResult<usize> {
        let eid_check = ctx.email_id.clone();
        let uid_check = user_id.to_string();
        let already_notified: bool = self
            .db
            .call(move |conn| {
                let val: Option<Option<String>> = conn
                    .query_row(
                        "SELECT notified_at FROM emails WHERE id = ?1 AND user_id = ?2",
                        params![eid_check, uid_check],
                        |r| r.get(0),
                    )
                    .optional()?;
                Ok(val.flatten().is_some())
            })
            .await
            .unwrap_or(false);

        if already_notified {
            return Ok(0);
        }

        let stamp_notified = |db: DbPool, eid: String, uid: String, marker: String| async move {
            let _ = db
                .call(move |conn| {
                    conn.execute(
                        "UPDATE emails SET notified_at = ?1 WHERE id = ?2 AND user_id = ?3 AND notified_at IS NULL",
                        params![marker, eid, uid],
                    )?;
                    Ok(())
                })
                .await;
        };

        let policy = ctx.contact_policy.as_deref().unwrap_or("normal");
        if policy == "ignored" || ctx.classification == "spam" {
            stamp_notified(
                self.db.clone(),
                ctx.email_id.clone(),
                user_id.to_string(),
                "skipped_spam".to_string(),
            )
            .await;
            return Ok(0);
        }

        let settings = self
            .settings
            .get_user_settings_dto(user_id)
            .await
            .unwrap_or_default();

        if settings.mute_marketing_notifications
            && policy != "vip"
            && matches!(ctx.classification.as_str(), "marketing" | "newsletter")
        {
            stamp_notified(
                self.db.clone(),
                ctx.email_id.clone(),
                user_id.to_string(),
                "muted_marketing".to_string(),
            )
            .await;
            return Ok(0);
        }

        let offset = FixedOffset::east_opt(settings.timezone_offset_minutes.clamp(-720, 840) * 60)
            .unwrap_or_else(|| FixedOffset::east_opt(3 * 3600).unwrap());
        let local_hour = Utc::now().with_timezone(&offset).hour() as u8;
        let in_quiet_hours = is_in_quiet_hours_at(
            settings.quiet_hours_start,
            settings.quiet_hours_end,
            local_hour,
        );

        let sender_display = if ctx.from_name.trim().is_empty() {
            ctx.from_address.clone()
        } else {
            format!("{} <{}>", ctx.from_name.trim(), ctx.from_address.trim())
        };

        let prio_badge = if policy == "vip" {
            "⭐ <b>VIP</b>"
        } else {
            match ctx.priority.as_str() {
                "high" => "🔴 <b>High Priority</b>",
                "medium" => "🟡 <b>Medium Priority</b>",
                _ => "🔵 <b>New Email</b>",
            }
        };

        let mut body = format!(
            "{prio_badge} · <i>{}</i>\n<b>From:</b> {}\n<b>Subject:</b> {}\n\n{}",
            escape_html(&ctx.classification),
            escape_html(&sender_display),
            escape_html(&ctx.subject),
            escape_html(&ctx.summary),
        );
        if !ctx.action_titles.is_empty() {
            body.push_str("\n\n<b>📋 Action Items:</b>");
            for t in ctx.action_titles.iter().take(5) {
                body.push_str(&format!("\n• {}", escape_html(t)));
            }
        }
        if ctx.has_attachments {
            body.push_str("\n📎 <i>Attachment included</i>");
        }
        let msg = truncate_utf8_safe(&body, 3900).to_string();

        let keyboard = json!({
            "inline_keyboard": [
                [
                    { "text": "✅ Mark Read", "callback_data": format!("read:{}", ctx.email_id) },
                    { "text": "📥 Archive", "callback_data": format!("archive:{}", ctx.email_id) }
                ],
                [
                    { "text": "✍️ AI Draft Reply", "callback_data": format!("draft:{}", ctx.email_id) },
                    { "text": "🗑 Trash", "callback_data": format!("delete:{}", ctx.email_id) }
                ]
            ]
        });

        // Emit live WebSocket event for Browser/Desktop notification when enabled and outside Quiet Hours
        if settings.enable_desktop_notifications && !in_quiet_hours {
            if let Some(ref ws) = self.ws {
                ws.emit_to_user(
                    user_id,
                    "notification:email",
                    json!({
                        "emailId": ctx.email_id,
                        "from": sender_display,
                        "subject": ctx.subject,
                        "summary": ctx.summary,
                        "classification": ctx.classification,
                        "priority": ctx.priority,
                        "actionCount": ctx.action_titles.len(),
                    }),
                );
            }
        }

        // Dispatch to Telegram channels (delivering silently with disable_notification=true during Quiet Hours so zero overnight emails are lost!)
        let uid = user_id.to_string();
        let channels: Vec<(String, String, String)> = self
            .db
            .call(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT id, kind, config_enc FROM notification_channels WHERE user_id = ?1 AND is_enabled = 1",
                )?;
                let rows = stmt.query_map(params![uid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
                let mut out = Vec::new();
                for r in rows {
                    out.push(r?);
                }
                Ok(out)
            })
            .await?;

        let mut sent_count = 0usize;
        for (cid, kind_str, config_enc) in &channels {
            let Ok(kind) = ChannelKind::from_str(kind_str) else {
                continue;
            };
            let Ok(decrypted) = self.crypto.decrypt(config_enc) else {
                continue;
            };
            let Ok(config_val) = serde_json::from_str::<Value>(&decrypted) else {
                continue;
            };

            let res = match kind {
                ChannelKind::Telegram => match TelegramChannelConfig::from_value(&config_val) {
                    Ok(cfg) => {
                        self.send_telegram_message_opts(
                            &cfg,
                            &msg,
                            Some(&keyboard),
                            None,
                            in_quiet_hours,
                        )
                        .await
                    }
                    Err(e) => Err(e),
                },
                other => {
                    if in_quiet_hours {
                        continue;
                    }
                    self.dispatch_to_config(
                        other,
                        &config_val,
                        &msg,
                        Some(&format!("New Email: {}", ctx.subject)),
                        None,
                        Some(&keyboard),
                    )
                    .await
                }
            };

            match res {
                Ok(()) => sent_count += 1,
                Err(e) => {
                    let safe_err = redact_channel_secrets(&e.to_string(), &config_val);
                    tracing::warn!(channel_id = %cid, kind = %kind_str, error = %safe_err, "Email notification dispatch failed");
                }
            }
        }

        // Stamp notified_at if no external channels exist or at least one channel succeeded
        if channels.is_empty() || sent_count > 0 {
            stamp_notified(
                self.db.clone(),
                ctx.email_id.clone(),
                user_id.to_string(),
                now_iso(),
            )
            .await;
        }

        Ok(sent_count)
    }
}

fn redact_channel_secrets(raw: &str, config_val: &Value) -> String {
    let mut out = redact_secrets_in_error(raw);
    for key in ["botToken", "bot_token", "webhookUrl", "webhook_url", "url"] {
        if let Some(secret) = config_val.get(key).and_then(|v| v.as_str()).map(str::trim) {
            if !secret.is_empty() {
                out = out.replace(secret, "[REDACTED]");
                if let Ok(parsed) = url::Url::parse(secret) {
                    let path = parsed.path().trim_matches('/');
                    if path.len() >= 4 {
                        out = out.replace(path, "[REDACTED]");
                    }
                    if let Some(q) = parsed.query() {
                        if q.len() >= 4 {
                            out = out.replace(q, "[REDACTED]");
                        }
                    }
                }
            }
        }
    }
    out
}

pub fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}
