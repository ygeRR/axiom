use crate::db::{now_iso, DbPool};
use crate::error::{AppError, AppResult};
use crate::services::ai::{self, AiService, ChatGenerationOptions};
use crate::services::ai_queue::TaskUserContext;
use crate::services::audit::AuditService;
use crate::services::chat_agent::{ChatAgentService, ToolExecContext};
use crate::services::crypto::CryptoService;
use crate::services::digest::{DigestKind, DigestOutcome, DigestService};
use crate::services::email::FlagSyncOp;
use crate::services::embeddings::{
    relink_or_cleanup_attachment_rag_on_removal, EmbeddingService, HybridSearchRequest,
};
use crate::services::export::{ExportChatMessage, ExportService};
use crate::services::notifications::{
    escape_html, resolve_telegram_api_base, TelegramChannelConfig,
};
use crate::services::outbound::OutboundService;
use crate::services::pipeline::{recompute_thread_stats, PipelineService};
use crate::services::webhooks::{format_reqwest_error_without_url, redact_secrets_in_error};
use crate::services::ws::WsHub;
use axiom_shared::{truncate_utf8_safe, ExportFormat, SaveProviderDraftRequest, TaskPriority};
use chrono::{Duration as ChronoDuration, SecondsFormat, Utc};
use regex::Regex;
use reqwest::multipart::{Form, Part};
use rusqlite::{params, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TgUser {
    pub id: i64,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub first_name: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TgChat {
    pub id: i64,
    #[serde(default, rename = "type")]
    pub kind: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TgMessage {
    pub message_id: i64,
    #[serde(default)]
    pub from: Option<TgUser>,
    pub chat: TgChat,
    #[serde(default)]
    pub text: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TgCallbackQuery {
    pub id: String,
    pub from: TgUser,
    #[serde(default)]
    pub message: Option<TgMessage>,
    #[serde(default)]
    pub data: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TgUpdate {
    pub update_id: i64,
    #[serde(default)]
    pub message: Option<TgMessage>,
    #[serde(default)]
    pub callback_query: Option<TgCallbackQuery>,
}

#[derive(Debug, Clone, Deserialize)]
struct TgGetUpdatesResponse {
    ok: bool,
    #[serde(default)]
    result: Vec<TgUpdate>,
}

#[derive(Clone)]
pub struct TelegramBotService {
    db: DbPool,
    crypto: CryptoService,
    audit: AuditService,
    ai: AiService,
    rag: EmbeddingService,
    pipeline: PipelineService,
    outbound: Option<OutboundService>,
    chat_agent: ChatAgentService,
    digest: DigestService,
    ws: WsHub,
    shutdown_token: CancellationToken,
    last_offsets: Arc<Mutex<HashMap<String, i64>>>,
    http: reqwest::Client,
}

impl TelegramBotService {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        db: DbPool,
        crypto: CryptoService,
        audit: AuditService,
        ai: AiService,
        rag: EmbeddingService,
        pipeline: PipelineService,
        chat_agent: ChatAgentService,
        digest: DigestService,
        ws: WsHub,
        shutdown_token: CancellationToken,
    ) -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(35))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            db,
            crypto,
            audit,
            ai,
            rag,
            pipeline,
            outbound: None,
            chat_agent,
            digest,
            ws,
            shutdown_token,
            last_offsets: Arc::new(Mutex::new(HashMap::new())),
            http,
        }
    }

    pub fn with_outbound(mut self, outbound: OutboundService) -> Self {
        self.outbound = Some(outbound);
        self
    }

    async fn send_text(
        &self,
        bot_token: &str,
        chat_id: i64,
        html_text: &str,
        inline_keyboard: Option<&Value>,
    ) -> AppResult<()> {
        let base = resolve_telegram_api_base();
        let url = format!("{base}/bot{bot_token}/sendMessage");
        let text = truncate_utf8_safe(html_text, 4000).to_string();
        let mut payload = json!({
            "chat_id": chat_id,
            "text": text,
            "parse_mode": "HTML",
            "disable_web_page_preview": true,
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
            tracing::warn!(status = %status, body = %truncate_utf8_safe(&body, 200), "Telegram sendMessage non-2xx");
        }
        Ok(())
    }

    async fn send_document(
        &self,
        bot_token: &str,
        chat_id: i64,
        filename: &str,
        mime_type: &str,
        bytes: Vec<u8>,
        caption: &str,
    ) -> AppResult<()> {
        let base = resolve_telegram_api_base();
        let url = format!("{base}/bot{bot_token}/sendDocument");
        let part = Part::bytes(bytes.clone())
            .file_name(filename.to_string())
            .mime_str(mime_type)
            .unwrap_or_else(|_| Part::bytes(bytes).file_name(filename.to_string()));
        let form = Form::new()
            .text("chat_id", chat_id.to_string())
            .text("caption", truncate_utf8_safe(caption, 1000).to_string())
            .text("parse_mode", "HTML")
            .part("document", part);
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
                truncate_utf8_safe(&body, 200)
            )));
        }
        Ok(())
    }

    async fn answer_callback(
        &self,
        bot_token: &str,
        callback_id: &str,
        text: &str,
    ) -> AppResult<()> {
        let base = resolve_telegram_api_base();
        let url = format!("{base}/bot{bot_token}/answerCallbackQuery");
        let _ = self
            .http
            .post(&url)
            .json(&json!({
                "callback_query_id": callback_id,
                "text": truncate_utf8_safe(text, 200),
            }))
            .send()
            .await;
        Ok(())
    }

    pub async fn process_update(
        &self,
        user_id: &str,
        bot_token: &str,
        allowed_chat_ids: &[i64],
        update: TgUpdate,
    ) -> AppResult<()> {
        if let Some(cb) = update.callback_query {
            let chat_id = cb
                .message
                .as_ref()
                .map(|m| m.chat.id)
                .unwrap_or(cb.from.id);

            // FAIL-CLOSED: empty allowlist OR unrecognized chatId MUST reject
            if allowed_chat_ids.is_empty() || !allowed_chat_ids.contains(&chat_id) {
                self.answer_callback(bot_token, &cb.id, "🔒 Unauthorized")
                    .await?;
                self.audit
                    .record(
                        Some(user_id),
                        "TELEGRAM_UNAUTHORIZED",
                        "notification_channel",
                        None,
                        json!({ "chatId": chat_id, "kind": "callback_query" }),
                    )
                    .await;
                return Ok(());
            }

            let data = cb.data.unwrap_or_default();
            return self
                .handle_callback(user_id, bot_token, chat_id, &cb.id, &data)
                .await;
        }

        if let Some(msg) = update.message {
            let chat_id = msg.chat.id;
            // FAIL-CLOSED: empty allowlist OR unrecognized chatId MUST reject
            if allowed_chat_ids.is_empty() || !allowed_chat_ids.contains(&chat_id) {
                let reject_msg = format!(
                    "🔒 <b>Unauthorized</b>\nYour chat ID is <code>{chat_id}</code>.\nAdd it to your Axiom Notification Channel allowlist to authorize."
                );
                self.send_text(bot_token, chat_id, &reject_msg, None)
                    .await?;
                self.audit
                    .record(
                        Some(user_id),
                        "TELEGRAM_UNAUTHORIZED",
                        "notification_channel",
                        None,
                        json!({ "chatId": chat_id, "kind": "message" }),
                    )
                    .await;
                return Ok(());
            }

            let text = msg.text.unwrap_or_default();
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return Ok(());
            }

            return self
                .handle_message(user_id, bot_token, chat_id, trimmed)
                .await;
        }

        Ok(())
    }

    async fn handle_message(
        &self,
        user_id: &str,
        bot_token: &str,
        chat_id: i64,
        text: &str,
    ) -> AppResult<()> {
        let lower = text.to_ascii_lowercase();
        if lower == "/start" || lower.starts_with("/start ") {
            let welcome = "👋 <b>Welcome to Axiom Personal Assistant</b>\n\nCommands:\n\
                /plan — AI Daily Executive Plan (priorities &amp; schedule)\n\
                /actions — Open action items (Done / Snooze)\n\
                /digest — Today's executive briefing\n\
                /status — Account &amp; inbox overview\n\
                /ask &lt;question&gt; — Ask your AI assistant (or send plain text)\n\
                /search &lt;query&gt; — Search across all emails\n\
                /newchat — Start a fresh chat session\n\
                /help — Show this help";
            return self.send_text(bot_token, chat_id, welcome, None).await;
        }
        if lower == "/help" || lower.starts_with("/help ") {
            let help = "📖 <b>Axiom Personal Assistant Help</b>\n\
                • <code>/plan</code> — Generate or refresh your AI Daily Plan\n\
                • <code>/actions</code> — Pending tasks with Done / Snooze buttons\n\
                • <code>/digest</code> — Instant executive daily briefing\n\
                • <code>/status</code> — Connected accounts, unread emails &amp; pending actions\n\
                • <code>/ask &lt;question&gt;</code> — Ask anything about your emails or schedule\n\
                • <code>/search &lt;query&gt;</code> — Semantic + keyword search\n\
                • <code>/newchat</code> — Start a new conversation session";
            return self.send_text(bot_token, chat_id, help, None).await;
        }
        if lower == "/status" || lower.starts_with("/status ") {
            let summary = self.build_status_text(user_id).await?;
            return self.send_text(bot_token, chat_id, &summary, None).await;
        }
        if lower == "/plan" || lower.starts_with("/plan ") {
            return self
                .handle_plan_command(user_id, bot_token, chat_id, true)
                .await;
        }
        if lower == "/digest" || lower.starts_with("/digest ") {
            return self
                .handle_digest_command(user_id, bot_token, chat_id)
                .await;
        }
        if lower == "/actions" || lower.starts_with("/actions ") {
            return self.handle_actions_command(user_id, bot_token, chat_id).await;
        }
        if lower == "/newchat" || lower.starts_with("/newchat ") {
            let sid = self.create_new_telegram_session(user_id, chat_id).await?;
            return self
                .send_text(
                    bot_token,
                    chat_id,
                    &format!("🆕 Started new chat session (<code>{}</code>).", escape_html(&sid)),
                    None,
                )
                .await;
        }
        if lower == "/pinned" || lower.starts_with("/pinned ") {
            return self.handle_pinned_command(user_id, bot_token, chat_id).await;
        }
        if lower == "/search" || lower.starts_with("/search ") {
            let query = text.get(7..).unwrap_or("").trim();
            if query.is_empty() {
                return self
                    .send_text(bot_token, chat_id, "Usage: <code>/search &lt;query&gt;</code>", None)
                    .await;
            }
            return self
                .handle_search_command(user_id, bot_token, chat_id, query)
                .await;
        }
        if lower == "/export" || lower.starts_with("/export ") {
            let fmt = text.get(7..).unwrap_or("").trim();
            return self
                .handle_export_command(user_id, bot_token, chat_id, fmt)
                .await;
        }
        if lower == "/generate" || lower.starts_with("/generate ") {
            let rest = text.get(9..).unwrap_or("").trim();
            return self
                .handle_generate_command(user_id, bot_token, chat_id, rest)
                .await;
        }

        let question = if lower.starts_with("/ask ") {
            text.get(5..).unwrap_or("").trim()
        } else if lower == "/ask" {
            ""
        } else if text.starts_with('/') {
            return self
                .send_text(
                    bot_token,
                    chat_id,
                    "Unknown command. Send /help for available commands.",
                    None,
                )
                .await;
        } else {
            text
        };

        if question.is_empty() {
            return self
                .send_text(bot_token, chat_id, "Usage: <code>/ask &lt;question&gt;</code>", None)
                .await;
        }

        self.handle_ask_command(user_id, bot_token, chat_id, question)
            .await
    }

    async fn handle_plan_command(
        &self,
        user_id: &str,
        bot_token: &str,
        chat_id: i64,
        force_refresh: bool,
    ) -> AppResult<()> {
        let plan = self
            .digest
            .generate_daily_plan(user_id, force_refresh, false)
            .await?;
        let html = DigestService::format_daily_plan_html(&plan);
        self.send_text(bot_token, chat_id, &html, None).await
    }

    async fn handle_digest_command(
        &self,
        user_id: &str,
        bot_token: &str,
        chat_id: i64,
    ) -> AppResult<()> {
        let eval_dt = self.digest.user_local_clock(user_id, Utc::now()).await;
        match self
            .digest
            .send_digest_for_user_detailed(user_id, DigestKind::Daily, eval_dt)
            .await?
        {
            DigestOutcome::DeferredQuietHours => {
                self.send_text(
                    bot_token,
                    chat_id,
                    "⏸ <b>Quiet Hours Active</b> — Daily digest deferred until quiet hours end. Send <code>/plan</code> anytime for an instant AI Daily Plan.",
                    None,
                )
                .await
            }
            DigestOutcome::AlreadySent { period_key } => {
                self.send_text(
                    bot_token,
                    chat_id,
                    &format!(
                        "ℹ️ Today's daily digest (<code>{}</code>) has already been sent today. Send <code>/plan</code> anytime to refresh your AI Daily Plan.",
                        escape_html(&period_key)
                    ),
                    None,
                )
                .await
            }
            DigestOutcome::Sent {
                telegram_chat_ids_sent,
                summary_html,
                pdf_bytes,
                filename,
                ..
            } => {
                if !telegram_chat_ids_sent.contains(&chat_id) {
                    self.send_document(
                        bot_token,
                        chat_id,
                        &filename,
                        "application/pdf",
                        pdf_bytes,
                        &summary_html,
                    )
                    .await?;
                }
                Ok(())
            }
        }
    }

    async fn build_status_text(&self, user_id: &str) -> AppResult<String> {
        let uid = user_id.to_string();
        let (emails, unread, accounts, pending_actions, rag_chunks, providers) = self
            .db
            .call(move |conn| {
                let emails: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM emails WHERE user_id = ?1 AND is_trashed = 0",
                    params![uid],
                    |r| r.get(0),
                )?;
                let unread: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM emails WHERE user_id = ?1 AND is_trashed = 0 AND is_read = 0 AND is_archived = 0",
                    params![uid],
                    |r| r.get(0),
                )?;
                let accounts: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM email_accounts WHERE user_id = ?1 AND is_enabled = 1",
                    params![uid],
                    |r| r.get(0),
                )?;
                let pending_actions: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM action_items WHERE user_id = ?1 AND status = 'todo'",
                    params![uid],
                    |r| r.get(0),
                )?;
                let rag_chunks: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM rag_chunks WHERE user_id = ?1",
                    params![uid],
                    |r| r.get(0),
                )?;
                let providers: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM llm_providers WHERE user_id = ?1",
                    params![uid],
                    |r| r.get(0),
                )?;
                Ok((emails, unread, accounts, pending_actions, rag_chunks, providers))
            })
            .await?;

        Ok(format!(
            "📊 <b>Axiom Status</b>\n\
             • Accounts: {accounts}\n\
             • Emails: {emails} ({unread} unread)\n\
             • Pending Actions: {pending_actions}\n\
             • RAG Chunks: {rag_chunks}\n\
             • AI Providers: {providers}"
        ))
    }

    async fn handle_actions_command(
        &self,
        user_id: &str,
        bot_token: &str,
        chat_id: i64,
    ) -> AppResult<()> {
        let uid = user_id.to_string();
        let items: Vec<(String, String, String, Option<String>)> = self
            .db
            .call(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT id, title, priority, deadline_at
                     FROM action_items
                     WHERE user_id = ?1 AND status = 'todo'
                     ORDER BY COALESCE(deadline_at, '9999') ASC, created_at DESC
                     LIMIT 10",
                )?;
                let rows = stmt.query_map(params![uid], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                })?;
                let mut out = Vec::new();
                for r in rows {
                    out.push(r?);
                }
                Ok(out)
            })
            .await?;

        if items.is_empty() {
            return self
                .send_text(bot_token, chat_id, "✅ No pending action items.", None)
                .await;
        }

        let mut text = String::from("📋 <b>Pending Action Items</b>");
        let mut keyboard_rows = Vec::new();
        for (idx, (id, title, prio, deadline)) in items.iter().enumerate() {
            let dl_str = deadline
                .as_deref()
                .map(|d| format!(" (due {})", escape_html(truncate_utf8_safe(d, 10))))
                .unwrap_or_default();
            text.push_str(&format!(
                "\n{}. [{}] <b>{}</b>{}",
                idx + 1,
                escape_html(prio),
                escape_html(truncate_utf8_safe(title, 80)),
                dl_str
            ));
            keyboard_rows.push(json!([
                {
                    "text": format!("✅ Done #{}", idx + 1),
                    "callback_data": format!("done:{id}")
                },
                {
                    "text": format!("💤 Snooze #{}", idx + 1),
                    "callback_data": format!("snooze:{id}")
                }
            ]));
        }

        let kb = json!({ "inline_keyboard": keyboard_rows });
        self.send_text(bot_token, chat_id, &text, Some(&kb)).await
    }

    async fn get_or_create_telegram_session(
        &self,
        user_id: &str,
        chat_id: i64,
    ) -> AppResult<String> {
        let uid = user_id.to_string();
        let exact_title = format!("[Telegram] #{chat_id}");
        let prefix_pattern = format!("[Telegram] #{chat_id} %");
        let cutoff = (Utc::now() - ChronoDuration::minutes(30))
            .to_rfc3339_opts(SecondsFormat::Millis, true);
        let new_id = Uuid::new_v4().to_string();
        let now = now_iso();
        let new_title = format!("[Telegram] #{chat_id}");

        self.db
            .call(move |conn| {
                let existing: Option<(String, String)> = conn
                    .query_row(
                        "SELECT id, updated_at FROM chat_sessions
                         WHERE user_id = ?1 AND (title = ?2 OR title LIKE ?3)
                         ORDER BY updated_at DESC LIMIT 1",
                        params![uid, exact_title, prefix_pattern],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()?;
                if let Some((sid, updated_at)) = existing {
                    if updated_at >= cutoff {
                        conn.execute(
                            "UPDATE chat_sessions SET updated_at = ?1 WHERE id = ?2",
                            params![now, sid],
                        )?;
                        return Ok(sid);
                    }
                }
                conn.execute(
                    "INSERT INTO chat_sessions (id, user_id, title, is_pinned, created_at, updated_at)
                     VALUES (?1, ?2, ?3, 0, ?4, ?4)",
                    params![new_id, uid, new_title, now],
                )?;
                Ok(new_id)
            })
            .await
            .map_err(Into::into)
    }

    async fn create_new_telegram_session(&self, user_id: &str, chat_id: i64) -> AppResult<String> {
        let uid = user_id.to_string();
        let sid = Uuid::new_v4().to_string();
        let now = now_iso();
        let title = format!("[Telegram] #{chat_id} — {}", truncate_utf8_safe(&now, 16));
        let sid_c = sid.clone();
        self.db
            .call(move |conn| {
                conn.execute(
                    "INSERT INTO chat_sessions (id, user_id, title, is_pinned, created_at, updated_at)
                     VALUES (?1, ?2, ?3, 0, ?4, ?4)",
                    params![sid_c, uid, title, now],
                )?;
                Ok(())
            })
            .await?;
        Ok(sid)
    }

    async fn handle_ask_command(
        &self,
        user_id: &str,
        bot_token: &str,
        chat_id: i64,
        question: &str,
    ) -> AppResult<()> {
        let session_id = self.get_or_create_telegram_session(user_id, chat_id).await?;
        let user_msg_id = Uuid::new_v4().to_string();
        let assistant_msg_id = Uuid::new_v4().to_string();
        let now = now_iso();

        let uid_db = user_id.to_string();
        let sid_db = session_id.clone();
        let umid = user_msg_id.clone();
        let amid = assistant_msg_id.clone();
        let q_db = question.to_string();
        let username: String = self
            .db
            .call(move |conn| {
                let uname: String = conn
                    .query_row(
                        "SELECT username FROM users WHERE id = ?1",
                        params![uid_db],
                        |r| r.get(0),
                    )
                    .optional()?
                    .unwrap_or_else(|| uid_db.clone());
                conn.execute(
                    "INSERT INTO chat_messages (id, session_id, user_id, role, content, status, is_pinned, created_at)
                     VALUES (?1, ?2, ?3, 'user', ?4, 'completed', 0, ?5)",
                    params![umid, sid_db, uid_db, q_db, now],
                )?;
                conn.execute(
                    "INSERT INTO chat_messages (id, session_id, user_id, role, content, status, is_pinned, created_at)
                     VALUES (?1, ?2, ?3, 'assistant', '', 'generating', 0, ?4)",
                    params![amid, sid_db, uid_db, now],
                )?;
                Ok(uname)
            })
            .await?;

        let ctx = ToolExecContext {
            user_id: user_id.to_string(),
            username,
            can_write: true,
            session_id,
            account_scope_id: None,
            project_scope_id: None,
        };

        match self
            .chat_agent
            .ask_and_wait(ctx, assistant_msg_id, question.to_string())
            .await
        {
            Ok((answer, citations)) => {
                let mut reply = escape_html(truncate_utf8_safe(&answer, 3400));
                if !citations.is_empty() {
                    reply.push_str("\n\n<b>Sources:</b>");
                    for c in citations.iter().take(3) {
                        reply.push_str(&format!(
                            "\n• {} — <i>{}</i>",
                            escape_html(&c.subject),
                            escape_html(&c.sender)
                        ));
                    }
                }
                self.send_text(bot_token, chat_id, &reply, None).await
            }
            Err(err) => {
                self.send_text(
                    bot_token,
                    chat_id,
                    &format!("⚠️ Assistant error: {}", escape_html(&err)),
                    None,
                )
                .await
            }
        }
    }

    async fn handle_search_command(
        &self,
        user_id: &str,
        bot_token: &str,
        chat_id: i64,
        query: &str,
    ) -> AppResult<()> {
        let hits = self
            .rag
            .hybrid_search(HybridSearchRequest {
                user_id: user_id.to_string(),
                query: query.to_string(),
                account_id: None,
                email_id: None,
                project_id: None,
                embedding_model_override: None,
                limit: 5,
            })
            .await?;

        if hits.is_empty() {
            return self
                .send_text(
                    bot_token,
                    chat_id,
                    &format!("🔍 No results for <code>{}</code>.", escape_html(query)),
                    None,
                )
                .await;
        }

        let mut msg = format!("🔍 <b>Search results for '{}'</b>", escape_html(query));
        for (i, h) in hits.iter().enumerate() {
            msg.push_str(&format!(
                "\n\n{}. <b>{}</b> ({})\n{}",
                i + 1,
                escape_html(&h.title),
                escape_html(&h.sender),
                escape_html(truncate_utf8_safe(h.content_text.trim(), 180))
            ));
        }
        self.send_text(bot_token, chat_id, &msg, None).await
    }

    async fn handle_pinned_command(
        &self,
        user_id: &str,
        bot_token: &str,
        chat_id: i64,
    ) -> AppResult<()> {
        let uid = user_id.to_string();
        let exact_title = format!("[Telegram] #{chat_id}");
        let prefix_pattern = format!("[Telegram] #{chat_id} %");
        let rows: Vec<(String, String, String)> = self
            .db
            .call(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT m.role, m.content, m.created_at
                     FROM chat_messages m
                     JOIN chat_sessions s ON s.id = m.session_id
                     WHERE s.user_id = ?1 AND (s.title = ?2 OR s.title LIKE ?3) AND m.is_pinned = 1
                     ORDER BY m.created_at DESC LIMIT 10",
                )?;
                let mapped = stmt.query_map(params![uid, exact_title, prefix_pattern], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })?;
                let mut out = Vec::new();
                for row in mapped {
                    out.push(row?);
                }
                Ok(out)
            })
            .await?;

        if rows.is_empty() {
            return self
                .send_text(
                    bot_token,
                    chat_id,
                    "📌 No pinned messages in your Telegram chat sessions.",
                    None,
                )
                .await;
        }

        let mut msg = String::from("📌 <b>Pinned Messages</b>");
        for (idx, (role, content, _ts)) in rows.iter().enumerate() {
            msg.push_str(&format!(
                "\n\n{}. <b>[{}]</b> {}",
                idx + 1,
                escape_html(role),
                escape_html(truncate_utf8_safe(content.trim(), 300))
            ));
        }
        self.send_text(bot_token, chat_id, &msg, None).await
    }

    async fn handle_export_command(
        &self,
        user_id: &str,
        bot_token: &str,
        chat_id: i64,
        raw_fmt: &str,
    ) -> AppResult<()> {
        let fmt_str = if raw_fmt.is_empty() { "md" } else { raw_fmt };
        let Ok(fmt) = ExportFormat::from_str(fmt_str) else {
            return self
                .send_text(
                    bot_token,
                    chat_id,
                    "Unsupported export format. Use: md, pdf, docx, json, or html.",
                    None,
                )
                .await;
        };
        if matches!(fmt, ExportFormat::Csv | ExportFormat::Xlsx) {
            return self
                .send_text(
                    bot_token,
                    chat_id,
                    "Chat export supports: md, pdf, docx, json, html.",
                    None,
                )
                .await;
        }

        let uid = user_id.to_string();
        let exact_title = format!("[Telegram] #{chat_id}");
        let prefix_pattern = format!("[Telegram] #{chat_id} %");
        let loaded: Option<(String, Vec<ExportChatMessage>)> = self
            .db
            .call(move |conn| {
                let sess: Option<(String, String)> = conn
                    .query_row(
                        "SELECT id, title FROM chat_sessions WHERE user_id = ?1 AND (title = ?2 OR title LIKE ?3) ORDER BY updated_at DESC LIMIT 1",
                        params![uid, exact_title, prefix_pattern],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()?;
                let Some((sid, title)) = sess else {
                    return Ok(None);
                };
                let mut stmt = conn.prepare(
                    "SELECT id, role, content, thinking_content, citations_json, created_at
                     FROM chat_messages WHERE session_id = ?1 AND user_id = ?2 ORDER BY created_at ASC, rowid ASC",
                )?;
                let rows = stmt.query_map(params![sid, uid], |r| {
                    let cit_raw: Option<String> = r.get(4)?;
                    let citations = cit_raw.and_then(|s| serde_json::from_str::<Value>(&s).ok());
                    Ok(ExportChatMessage {
                        id: r.get(0)?,
                        role: r.get(1)?,
                        content: r.get(2)?,
                        thinking_content: r.get(3)?,
                        citations,
                        created_at: r.get(5)?,
                    })
                })?;
                let mut msgs = Vec::new();
                for m in rows {
                    msgs.push(m?);
                }
                Ok(Some((title, msgs)))
            })
            .await?;

        let Some((title, msgs)) = loaded else {
            return self
                .send_text(bot_token, chat_id, "No active Telegram chat session to export.", None)
                .await;
        };

        let bytes = ExportService::export_chat(&title, &msgs, fmt)
            .map_err(|e| AppError::Internal(format!("Chat export failed: {e}")))?;
        let filename = format!("axiom-chat.{}", fmt.extension());
        self.send_document(
            bot_token,
            chat_id,
            &filename,
            fmt.mime_type(),
            bytes,
            &format!("Exported chat: <b>{}</b>", escape_html(&title)),
        )
        .await
    }

    async fn handle_generate_command(
        &self,
        user_id: &str,
        bot_token: &str,
        chat_id: i64,
        rest: &str,
    ) -> AppResult<()> {
        static RE_QUOTED: OnceLock<Regex> = OnceLock::new();
        let re = RE_QUOTED.get_or_init(|| Regex::new(r#"^"([^"]+)"\s+(\S+)$"#).unwrap());

        let (title, fmt_raw) = if let Some(caps) = re.captures(rest) {
            (caps[1].trim().to_string(), caps[2].trim().to_string())
        } else {
            let mut parts = rest.rsplitn(2, ' ');
            let f = parts.next().unwrap_or("").trim().to_string();
            let t = parts.next().unwrap_or("").trim().to_string();
            if t.is_empty() || f.is_empty() {
                return self
                    .send_text(
                        bot_token,
                        chat_id,
                        "Usage: <code>/generate \"Document Title\" pdf</code>",
                        None,
                    )
                    .await;
            }
            (t, f)
        };

        let Ok(fmt) = ExportFormat::from_str(&fmt_raw) else {
            return self
                .send_text(
                    bot_token,
                    chat_id,
                    "Unsupported format. Use: md, pdf, docx, or html.",
                    None,
                )
                .await;
        };
        if !matches!(
            fmt,
            ExportFormat::Md | ExportFormat::Pdf | ExportFormat::Docx | ExportFormat::Html
        ) {
            return self
                .send_text(
                    bot_token,
                    chat_id,
                    "Document generation supports: md, pdf, docx, html.",
                    None,
                )
                .await;
        }

        let prompt = format!(
            "Write a well-structured professional document in Markdown titled \"{title}\". Include clear headings and actionable sections."
        );
        let raw_md = self
            .ai
            .chat_completion(
                user_id,
                None,
                ChatGenerationOptions {
                    prompt,
                    system_instruction: Some(
                        "You are Axiom Document Generator. Output clean Markdown only.".to_string(),
                    ),
                    json_mode: false,
                    temperature: Some(0.4),
                    max_tokens: Some(1500),
                    priority: TaskPriority::Normal,
                    task_type: "telegram_generate".to_string(),
                    description: format!("Telegram /generate: {}", truncate_utf8_safe(&title, 40)),
                    user_context: Some(TaskUserContext {
                        user_id: Some(user_id.to_string()),
                        username: user_id.to_string(),
                    }),
                    timeout_ms: Some(60_000),
                },
            )
            .await
            .map_err(|e| AppError::BadGateway(format!("AI generation failed: {e}")))?;
        let md = ai::strip_think_tags(&raw_md);
        let bytes = ExportService::export_document(&title, &md, fmt)
            .map_err(|e| AppError::Internal(format!("Document export failed: {e}")))?;
        let filename = crate::services::export::sanitize_download_filename(
            &title,
            "document",
            fmt.extension(),
        );
        self.send_document(
            bot_token,
            chat_id,
            &filename,
            fmt.mime_type(),
            bytes,
            &format!("📄 Generated: <b>{}</b>", escape_html(&title)),
        )
        .await
    }

    async fn handle_callback(
        &self,
        user_id: &str,
        bot_token: &str,
        chat_id: i64,
        callback_id: &str,
        data: &str,
    ) -> AppResult<()> {
        if data == "sys_stats" {
            let status = self.build_status_text(user_id).await?;
            self.send_text(bot_token, chat_id, &status, None).await?;
            return self
                .answer_callback(bot_token, callback_id, "📊 System stats sent")
                .await;
        }

        let Some((action, target_id)) = data.split_once(':') else {
            return self
                .answer_callback(bot_token, callback_id, "Unknown action")
                .await;
        };
        let target_id = target_id.trim();

        match action {
            "read" => {
                let uid = user_id.to_string();
                let eid = target_id.to_string();
                let meta: Option<(String, String, String, String)> = self
                    .db
                    .call(move |conn| {
                        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                        let row: Option<(String, String, String, String)> = tx
                            .query_row(
                                "SELECT account_id, thread_id, provider_message_id, folder_name FROM emails WHERE id = ?1 AND user_id = ?2 AND is_trashed = 0",
                                params![eid, uid],
                                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                            )
                            .optional()?;
                        if let Some((_, ref tid, _, _)) = row {
                            tx.execute(
                                "UPDATE emails SET is_read = 1 WHERE id = ?1 AND user_id = ?2 AND is_trashed = 0",
                                params![eid, uid],
                            )?;
                            recompute_thread_stats(&tx, tid)?;
                        }
                        tx.commit()?;
                        Ok(row)
                    })
                    .await?;
                if let Some((aid, _, pmid, folder)) = meta {
                    self.sync_flag_if_enabled(
                        user_id,
                        &aid,
                        FlagSyncOp {
                            folder_name: folder,
                            provider_message_id: pmid,
                            mark_read: Some(true),
                            mark_starred: None,
                            archive: false,
                            trash: false,
                        },
                    )
                    .await;
                    self.ws
                        .emit_to_user(user_id, "email:updated", json!({ "emailId": target_id }));
                    self.answer_callback(bot_token, callback_id, "✅ Marked as read")
                        .await
                } else {
                    self.answer_callback(bot_token, callback_id, "Email not found")
                        .await
                }
            }
            "archive" => {
                let uid = user_id.to_string();
                let eid = target_id.to_string();
                let meta: Option<(String, String, String, String)> = self
                    .db
                    .call(move |conn| {
                        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                        let row: Option<(String, String, String, String)> = tx
                            .query_row(
                                "SELECT account_id, thread_id, provider_message_id, folder_name FROM emails WHERE id = ?1 AND user_id = ?2 AND is_trashed = 0",
                                params![eid, uid],
                                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                            )
                            .optional()?;
                        if let Some((_, ref tid, _, _)) = row {
                            tx.execute(
                                "UPDATE emails SET is_archived = 1 WHERE id = ?1 AND user_id = ?2 AND is_trashed = 0",
                                params![eid, uid],
                            )?;
                            recompute_thread_stats(&tx, tid)?;
                        }
                        tx.commit()?;
                        Ok(row)
                    })
                    .await?;
                if let Some((aid, _, pmid, folder)) = meta {
                    self.sync_flag_if_enabled(
                        user_id,
                        &aid,
                        FlagSyncOp {
                            folder_name: folder,
                            provider_message_id: pmid,
                            mark_read: None,
                            mark_starred: None,
                            archive: true,
                            trash: false,
                        },
                    )
                    .await;
                    self.ws
                        .emit_to_user(user_id, "email:updated", json!({ "emailId": target_id }));
                    self.answer_callback(bot_token, callback_id, "📥 Archived")
                        .await
                } else {
                    self.answer_callback(bot_token, callback_id, "Email not found")
                        .await
                }
            }
            "delete" => {
                let uid = user_id.to_string();
                let eid = target_id.to_string();
                let meta: Option<(String, String, String, String)> = self
                    .db
                    .call(move |conn| {
                        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                        let row: Option<(String, String, String, String)> = tx
                            .query_row(
                                "SELECT account_id, thread_id, provider_message_id, folder_name FROM emails WHERE id = ?1 AND user_id = ?2 AND is_trashed = 0",
                                params![eid, uid],
                                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                            )
                            .optional()?;
                        if let Some((_, ref tid, _, _)) = row {
                            relink_or_cleanup_attachment_rag_on_removal(
                                &tx,
                                &uid,
                                std::slice::from_ref(&eid),
                                true,
                            )?;
                            tx.execute(
                                "UPDATE emails SET is_trashed = 1 WHERE id = ?1 AND user_id = ?2 AND is_trashed = 0",
                                params![eid, uid],
                            )?;
                            tx.execute(
                                "DELETE FROM action_items WHERE source_type = 'email' AND source_id = ?1 AND user_id = ?2 AND status != 'done'",
                                params![eid, uid],
                            )?;
                            recompute_thread_stats(&tx, tid)?;
                        }
                        tx.commit()?;
                        Ok(row)
                    })
                    .await?;
                if let Some((aid, _, pmid, folder)) = meta {
                    self.sync_flag_if_enabled(
                        user_id,
                        &aid,
                        FlagSyncOp {
                            folder_name: folder,
                            provider_message_id: pmid,
                            mark_read: None,
                            mark_starred: None,
                            archive: false,
                            trash: true,
                        },
                    )
                    .await;
                    self.ws
                        .emit_to_user(user_id, "email:deleted", json!({ "emailId": target_id }));
                    self.answer_callback(bot_token, callback_id, "🗑 Deleted")
                        .await
                } else {
                    self.answer_callback(bot_token, callback_id, "Email not found")
                        .await
                }
            }
            "draft" | "reply" => {
                let uid = user_id.to_string();
                let eid = target_id.to_string();
                let email_meta: Option<(String, String)> = self
                    .db
                    .call(move |conn| {
                        conn.query_row(
                            "SELECT from_address, subject FROM emails WHERE id = ?1 AND user_id = ?2 AND is_trashed = 0",
                            params![eid, uid],
                            |r| Ok((r.get(0)?, r.get(1)?)),
                        )
                        .optional()
                        .map_err(Into::into)
                    })
                    .await?;
                let Some((from_addr, subject)) = email_meta else {
                    return self
                        .answer_callback(bot_token, callback_id, "Email not found")
                        .await;
                };
                match self
                    .pipeline
                    .generate_draft_reply(user_id, target_id, None)
                    .await
                {
                    Ok(draft) => {
                        let header = format!(
                            "✍️ <b>AI Reply Draft Ready</b>\n<b>To:</b> {}\n<b>Subject:</b> Re: {}\n\n",
                            escape_html(&from_addr),
                            escape_html(&subject)
                        );
                        let kb = json!({
                            "inline_keyboard": [[
                                {
                                    "text": "💾 Save to Mail Drafts",
                                    "callback_data": format!("savedraft:{target_id}")
                                }
                            ]]
                        });
                        self.send_text(
                            bot_token,
                            chat_id,
                            &format!("{header}{}", escape_html(truncate_utf8_safe(&draft, 3200))),
                            Some(&kb),
                        )
                        .await?;
                        self.answer_callback(bot_token, callback_id, "✍️ Draft generated")
                            .await
                    }
                    Err(e) => {
                        self.answer_callback(
                            bot_token,
                            callback_id,
                            &format!("Draft failed: {}", truncate_utf8_safe(&e.to_string(), 120)),
                        )
                        .await
                    }
                }
            }
            "savedraft" => {
                let Some(ref outbound) = self.outbound else {
                    return self
                        .answer_callback(bot_token, callback_id, "Draft save service unavailable")
                        .await;
                };
                match outbound
                    .save_provider_draft(
                        user_id,
                        target_id,
                        SaveProviderDraftRequest {
                            body_markdown: None,
                            body: None,
                            reply_all: false,
                        },
                    )
                    .await
                {
                    Ok(res) => {
                        self.answer_callback(
                            bot_token,
                            callback_id,
                            &format!("💾 Saved to {}", res.folder_name),
                        )
                        .await
                    }
                    Err(e) => {
                        self.answer_callback(
                            bot_token,
                            callback_id,
                            &format!(
                                "Save failed: {}",
                                truncate_utf8_safe(&e.to_string(), 110)
                            ),
                        )
                        .await
                    }
                }
            }
            "done" => {
                let uid = user_id.to_string();
                let aid = target_id.to_string();
                let now = now_iso();
                let updated = self
                    .db
                    .call(move |conn| {
                        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                        let ch = tx.execute(
                            "UPDATE action_items SET status = 'done', completed_at = ?1, updated_at = ?1
                             WHERE id = ?2 AND user_id = ?3",
                            params![now, aid, uid],
                        )?;
                        if ch > 0 {
                            tx.execute(
                                "UPDATE sla_reminders SET fired_at = ?1
                                 WHERE action_item_id = ?2 AND user_id = ?3 AND fired_at IS NULL",
                                params![now, aid, uid],
                            )?;
                        }
                        tx.commit()?;
                        Ok(ch > 0)
                    })
                    .await?;
                if updated {
                    self.ws
                        .emit_to_user(user_id, "actions:updated", json!({ "actionId": target_id }));
                    self.answer_callback(bot_token, callback_id, "✅ Action completed")
                        .await
                } else {
                    self.answer_callback(bot_token, callback_id, "Action not found")
                        .await
                }
            }
            "snooze" => {
                let uid = user_id.to_string();
                let aid = target_id.to_string();
                let now = now_iso();
                let snooze_until = (Utc::now() + ChronoDuration::hours(24))
                    .to_rfc3339_opts(SecondsFormat::Millis, true);
                let updated = self
                    .db
                    .call(move |conn| {
                        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                        let ch = tx.execute(
                            "UPDATE action_items SET status = 'snoozed', snooze_until = ?1, updated_at = ?2
                             WHERE id = ?3 AND user_id = ?4",
                            params![snooze_until, now, aid, uid],
                        )?;
                        if ch > 0 {
                            tx.execute(
                                "UPDATE sla_reminders SET remind_at = ?1, fired_at = NULL
                                 WHERE action_item_id = ?2 AND user_id = ?3",
                                params![snooze_until, aid, uid],
                            )?;
                        }
                        tx.commit()?;
                        Ok(ch > 0)
                    })
                    .await?;
                if updated {
                    self.ws
                        .emit_to_user(user_id, "actions:updated", json!({ "actionId": target_id }));
                    self.answer_callback(bot_token, callback_id, "💤 Snoozed 24h")
                        .await
                } else {
                    self.answer_callback(bot_token, callback_id, "Action not found")
                        .await
                }
            }
            "roll_tomorrow" => {
                let (_today_ymd, tomorrow_str, next_remind_utc) = self
                    .digest
                    .tomorrow_local_morning_utc_iso(user_id, Utc::now())
                    .await;
                let uid = user_id.to_string();
                let aid = target_id.to_string();
                let now = now_iso();
                let updated = self
                    .db
                    .call(move |conn| {
                        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                        let ch = tx.execute(
                            "UPDATE action_items
                             SET deadline_at = ?1, status = 'todo', snooze_until = NULL, updated_at = ?2
                             WHERE id = ?3 AND user_id = ?4",
                            params![tomorrow_str, now, aid, uid],
                        )?;
                        if ch > 0 {
                            tx.execute(
                                "UPDATE sla_reminders
                                 SET remind_at = ?1, fired_at = NULL
                                 WHERE action_item_id = ?2 AND user_id = ?3 AND fired_at IS NULL",
                                params![next_remind_utc, aid, uid],
                            )?;
                        }
                        tx.commit()?;
                        Ok(ch > 0)
                    })
                    .await?;
                if updated {
                    self.ws
                        .emit_to_user(user_id, "actions:updated", json!({ "actionId": target_id }));
                    self.answer_callback(bot_token, callback_id, "↪ Rolled to tomorrow")
                        .await
                } else {
                    self.answer_callback(bot_token, callback_id, "Action not found")
                        .await
                }
            }
            "roll_all_tomorrow" => {
                let (computed_today, tomorrow_str, next_remind_utc) = self
                    .digest
                    .tomorrow_local_morning_utc_iso(user_id, Utc::now())
                    .await;
                let today_local = if target_id.len() == 10 {
                    target_id.to_string()
                } else {
                    computed_today
                };
                let uid = user_id.to_string();
                let now = now_iso();
                let count = self
                    .db
                    .call(move |conn| {
                        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                        let mut stmt = tx.prepare(
                            "SELECT id FROM action_items
                             WHERE user_id = ?1
                               AND status = 'todo'
                               AND NOT (kind = 'follow_up' AND deadline_at IS NULL)
                               AND (deadline_at IS NULL OR substr(deadline_at, 1, 10) <= ?2)",
                        )?;
                        let ids: Vec<String> = stmt
                            .query_map(params![uid, today_local], |r| r.get(0))?
                            .collect::<rusqlite::Result<Vec<_>>>()?;
                        drop(stmt);

                        let ch = tx.execute(
                            "UPDATE action_items
                             SET deadline_at = ?1, status = 'todo', snooze_until = NULL, updated_at = ?2
                             WHERE user_id = ?3
                               AND status = 'todo'
                               AND NOT (kind = 'follow_up' AND deadline_at IS NULL)
                               AND (deadline_at IS NULL OR substr(deadline_at, 1, 10) <= ?4)",
                            params![tomorrow_str, now, uid, today_local],
                        )?;
                        for aid in ids {
                            tx.execute(
                                "UPDATE sla_reminders
                                 SET remind_at = ?1, fired_at = NULL
                                 WHERE action_item_id = ?2 AND user_id = ?3 AND fired_at IS NULL",
                                params![next_remind_utc, aid, uid],
                            )?;
                        }
                        tx.commit()?;
                        Ok(ch)
                    })
                    .await?;
                self.ws
                    .emit_to_user(user_id, "actions:updated", json!({ "rolledCount": count }));
                self.answer_callback(
                    bot_token,
                    callback_id,
                    &format!("↪ Rolled {count} task(s) to tomorrow"),
                )
                .await
            }
            "ask" => {
                let uid = user_id.to_string();
                let eid = target_id.to_string();
                let email_row: Option<(String, String, String)> = self
                    .db
                    .call(move |conn| {
                        conn.query_row(
                            "SELECT subject, from_address, COALESCE(ai_summary, snippet, '')
                             FROM emails WHERE id = ?1 AND user_id = ?2 AND is_trashed = 0",
                            params![eid, uid],
                            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                        )
                        .optional()
                        .map_err(Into::into)
                    })
                    .await?;
                let Some((subject, from_addr, summary)) = email_row else {
                    return self
                        .answer_callback(bot_token, callback_id, "Email not found")
                        .await;
                };
                let sid = self.get_or_create_telegram_session(user_id, chat_id).await?;
                let mid = Uuid::new_v4().to_string();
                let now = now_iso();
                let uid_m = user_id.to_string();
                let context_note = format!(
                    "Loaded email context (ID: {target_id})\nFrom: {from_addr}\nSubject: {subject}\nSummary: {summary}"
                );
                self.db
                    .call(move |conn| {
                        conn.execute(
                            "INSERT INTO chat_messages (id, session_id, user_id, role, content, status, is_pinned, created_at)
                             VALUES (?1, ?2, ?3, 'assistant', ?4, 'completed', 0, ?5)",
                            params![mid, sid, uid_m, context_note, now],
                        )?;
                        Ok(())
                    })
                    .await?;
                self.send_text(
                    bot_token,
                    chat_id,
                    &format!(
                        "❓ Context loaded for <b>{}</b>. Send your question!",
                        escape_html(&subject)
                    ),
                    None,
                )
                .await?;
                self.answer_callback(bot_token, callback_id, "❓ Context loaded")
                    .await
            }
            _ => {
                self.answer_callback(bot_token, callback_id, "Unknown action")
                    .await
            }
        }
    }

    async fn sync_flag_if_enabled(&self, user_id: &str, account_id: &str, op: FlagSyncOp) {
        let Ok(acct) = self
            .pipeline
            .load_account_for_user(user_id, account_id)
            .await
        else {
            return;
        };
        if !acct.two_way_sync {
            return;
        }
        if let Ok(conn) = self.pipeline.build_connector_from_row(&acct) {
            let _ = conn.sync_flags(&op).await;
        }
    }

    pub async fn poll_once(&self) -> AppResult<usize> {
        if self.shutdown_token.is_cancelled() {
            return Ok(0);
        }
        let channels: Vec<(String, String, String)> = self
            .db
            .call(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT id, user_id, config_enc
                     FROM notification_channels
                     WHERE kind = 'telegram' AND is_enabled = 1",
                )?;
                let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
                let mut out = Vec::new();
                for r in rows {
                    out.push(r?);
                }
                Ok(out)
            })
            .await?;

        let mut processed = 0usize;
        let base = resolve_telegram_api_base();

        for (cid, uid, config_enc) in channels {
            let Ok(decrypted) = self.crypto.decrypt(&config_enc) else {
                continue;
            };
            let Ok(val) = serde_json::from_str::<Value>(&decrypted) else {
                continue;
            };
            let Ok(cfg) = TelegramChannelConfig::from_value(&val) else {
                continue;
            };

            let offset = {
                let cached = {
                    let guard = self.last_offsets.lock().await;
                    guard.get(&cid).copied()
                };
                if let Some(off) = cached {
                    off
                } else {
                    let key_q = format!("tg_offset:{cid}");
                    let persisted = self
                        .db
                        .call(move |conn| {
                            let val: Option<String> = conn
                                .query_row(
                                    "SELECT payload_json FROM background_jobs WHERE id = ?1",
                                    params![key_q],
                                    |r| r.get(0),
                                )
                                .optional()?;
                            Ok(val.and_then(|s| s.trim().parse::<i64>().ok()).unwrap_or(0))
                        })
                        .await
                        .unwrap_or(0);
                    let mut guard = self.last_offsets.lock().await;
                    guard.insert(cid.clone(), persisted);
                    persisted
                }
            };

            let url = format!(
                "{base}/bot{}/getUpdates?offset={offset}&timeout=5",
                cfg.bot_token
            );
            let resp = match self.http.get(&url).send().await {
                Ok(r) => r,
                Err(e) => {
                    tracing::debug!(channel_id = %cid, error = %format_reqwest_error_without_url(e), "Telegram getUpdates error");
                    continue;
                }
            };
            if !resp.status().is_success() {
                continue;
            }
            let Ok(parsed) = resp.json::<TgGetUpdatesResponse>().await else {
                continue;
            };
            if !parsed.ok {
                continue;
            }

            let mut max_id = offset;
            for upd in parsed.result {
                if upd.update_id >= max_id {
                    max_id = upd.update_id + 1;
                }
                processed += 1;
                if let Err(e) = self
                    .process_update(&uid, &cfg.bot_token, &cfg.authorized_chat_ids, upd)
                    .await
                {
                    tracing::warn!(channel_id = %cid, error = %redact_secrets_in_error(&e.to_string()), "Telegram process_update failed");
                }
            }
            if max_id > offset {
                {
                    let mut guard = self.last_offsets.lock().await;
                    guard.insert(cid.clone(), max_id);
                }
                let key_u = format!("tg_offset:{cid}");
                let uid_u = uid.clone();
                let off_s = max_id.to_string();
                let ts_u = now_iso();
                let _ = self
                    .db
                    .call(move |conn| {
                        conn.execute(
                            "INSERT INTO background_jobs
                             (id, user_id, job_type, priority, status, payload_json, attempts, max_attempts, run_after_at, heartbeat_at, created_at, updated_at)
                             VALUES (?1, ?2, 'telegram_offset', 1, 'completed', ?3, 1, 1, ?4, ?4, ?4, ?4)
                             ON CONFLICT(id) DO UPDATE SET
                                 payload_json = excluded.payload_json,
                                 updated_at = excluded.updated_at",
                            params![key_u, uid_u, off_s, ts_u],
                        )?;
                        Ok(())
                    })
                    .await;
            }
        }

        Ok(processed)
    }

    pub fn spawn_polling_loop(&self, shutdown_token: CancellationToken) {
        let svc = self.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = shutdown_token.cancelled() => {
                        tracing::info!("Telegram bot polling loop stopping on shutdown");
                        break;
                    }
                    _ = tokio::time::sleep(Duration::from_secs(3)) => {}
                }
                if shutdown_token.is_cancelled() {
                    break;
                }
                if let Err(e) = svc.poll_once().await {
                    tracing::debug!(error = %e, "Telegram poll_once error");
                }
            }
        });
    }
}
