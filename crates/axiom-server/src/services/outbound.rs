use crate::db::{now_iso, DbPool};
use crate::error::{AppError, AppResult};
use crate::services::audit::AuditService;
use crate::services::email::{ensure_no_crlf, EmailAddress, OutboundAttachment, OutboundPayload};
use crate::services::html_email;
use crate::services::pipeline::PipelineService;
use crate::services::settings::SettingsService;
use crate::services::ws::WsHub;
use axiom_shared::{
    apply_axiom_footer_html, apply_axiom_footer_plain, CancelComposeResponse,
    ComposeForwardRequest, ComposeMode, ComposeQueuedResponse, ComposeReplyRequest,
    ComposeSendRequest, OutboundAttachmentInput, OutboundStatus, PendingOutboundDto, RecipientDto,
    SaveDraftResponse, SaveNewDraftRequest, SaveProviderDraftRequest,
};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use chrono::{Duration as ChronoDuration, SecondsFormat, Utc};
use rusqlite::{params, OptionalExtension};
use serde_json::json;
use std::collections::HashSet;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const MAX_OUTBOUND_BODY_BYTES: usize = 5 * 1024 * 1024;

#[derive(Clone)]
pub struct OutboundService {
    db: DbPool,
    settings: SettingsService,
    audit: AuditService,
    ws: WsHub,
    pipeline: PipelineService,
    wake: Arc<Notify>,
}

impl OutboundService {
    pub fn new(
        db: DbPool,
        settings: SettingsService,
        audit: AuditService,
        ws: WsHub,
        pipeline: PipelineService,
    ) -> Self {
        Self {
            db,
            settings,
            audit,
            ws,
            pipeline,
            wake: Arc::new(Notify::new()),
        }
    }

    async fn should_include_axiom_footer(&self, user_id: &str) -> bool {
        self.settings
            .get_user_settings_dto(user_id)
            .await
            .map(|s| s.enable_sent_via_axiom)
            .unwrap_or(true)
    }

    fn validate_recipient_list(list: &[RecipientDto], required: bool) -> AppResult<()> {
        if required && list.is_empty() {
            return Err(AppError::BadRequest(
                "At least one recipient email address is required".to_string(),
            ));
        }
        for r in list {
            let addr = r.address.trim();
            ensure_no_crlf("recipient", addr)?;
            if let Some(ref name) = r.name {
                ensure_no_crlf("recipient_name", name)?;
            }
            if addr.parse::<lettre::Address>().is_err() {
                return Err(AppError::BadRequest(format!(
                    "Invalid recipient email address: '{addr}'"
                )));
            }
        }
        Ok(())
    }

    fn validate_body_and_subject(
        subject: &str,
        body_markdown: &str,
        body_html: Option<&str>,
    ) -> AppResult<String> {
        ensure_no_crlf("subject", subject)?;
        let md_empty = body_markdown.trim().is_empty();
        let html_empty = body_html.map(|h| h.trim().is_empty()).unwrap_or(true);
        if md_empty && html_empty {
            return Err(AppError::BadRequest(
                "Email body cannot be empty".to_string(),
            ));
        }
        let html_len = body_html.map(|h| h.len()).unwrap_or(0);
        if body_markdown.len() > MAX_OUTBOUND_BODY_BYTES || html_len > MAX_OUTBOUND_BODY_BYTES {
            return Err(AppError::BadRequest(
                "Email body exceeds 5 MiB limit".to_string(),
            ));
        }
        let rendered_html = body_html
            .map(str::trim)
            .filter(|h| !h.is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(|| html_email::markdown_to_html(body_markdown));
        Ok(rendered_html)
    }

    fn decode_attachments(inputs: &[OutboundAttachmentInput]) -> AppResult<Vec<OutboundAttachment>> {
        let mut out = Vec::with_capacity(inputs.len());
        let mut total = 0usize;
        for att in inputs {
            ensure_no_crlf("attachment_filename", &att.filename)?;
            let bytes = B64
                .decode(att.content_base64.trim())
                .map_err(|_| AppError::BadRequest("Invalid base64 attachment payload".to_string()))?;
            total = total.saturating_add(bytes.len());
            if total > 25 * 1024 * 1024 {
                return Err(AppError::BadRequest(
                    "Total outbound attachments exceed 25 MiB limit".to_string(),
                ));
            }
            out.push(OutboundAttachment {
                filename: att.filename.clone(),
                mime_type: att
                    .mime_type
                    .clone()
                    .unwrap_or_else(|| "application/octet-stream".to_string()),
                bytes,
            });
        }
        Ok(out)
    }

    pub async fn enqueue_send(
        &self,
        user_id: &str,
        req: ComposeSendRequest,
    ) -> AppResult<ComposeQueuedResponse> {
        let _acct = self
            .pipeline
            .load_account_for_user(user_id, &req.account_id)
            .await?;
        Self::validate_recipient_list(&req.to, true)?;
        Self::validate_recipient_list(&req.cc, false)?;
        Self::validate_recipient_list(&req.bcc, false)?;
        let body_html = Self::validate_body_and_subject(
            &req.subject,
            &req.body_markdown,
            req.body_html.as_deref(),
        )?;
        let _ = Self::decode_attachments(&req.attachments)?;

        self.insert_outbound_row(
            user_id,
            &req.account_id,
            ComposeMode::Send,
            None,
            &req.to,
            &req.cc,
            &req.bcc,
            req.subject.trim(),
            &req.body_markdown,
            &body_html,
            &req.attachments,
        )
        .await
    }

    pub async fn enqueue_reply(
        &self,
        user_id: &str,
        email_id: &str,
        req: ComposeReplyRequest,
    ) -> AppResult<ComposeQueuedResponse> {
        let eid = email_id.to_string();
        let uid = user_id.to_string();
        let orig = self
            .db
            .call(move |conn| {
                let Some(target_eid) =
                    crate::services::email::resolve_non_draft_parent_email_id(conn, &uid, &eid)?
                else {
                    return Ok(None);
                };
                conn.query_row(
                    "SELECT id, account_id, from_address, from_name, to_json, cc_json, subject, reply_to
                     FROM emails WHERE id = ?1 AND user_id = ?2 AND is_trashed = 0",
                    params![target_eid, uid],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, String>(4)?,
                            r.get::<_, String>(5)?,
                            r.get::<_, String>(6)?,
                            r.get::<_, Option<String>>(7)?,
                        ))
                    },
                )
                .optional()
                .map_err(Into::into)
            })
            .await?;

        let Some((resolved_email_id, account_id, from_addr, from_name, to_json, cc_json, orig_subj, reply_to)) = orig
        else {
            return Err(AppError::NotFound("Original email not found".to_string()));
        };

        let acct = self
            .pipeline
            .load_account_for_user(user_id, &account_id)
            .await?;
        let own_lower = acct.email_address.trim().to_ascii_lowercase();

        let target_addr = reply_to
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| from_addr.clone());
        let to_list = vec![RecipientDto {
            name: if from_name.trim().is_empty() {
                None
            } else {
                Some(from_name)
            },
            address: target_addr.clone(),
        }];

        let mut cc_list = Vec::new();
        if req.reply_all {
            let mut seen = HashSet::new();
            seen.insert(own_lower.clone());
            seen.insert(target_addr.trim().to_ascii_lowercase());

            let orig_to: Vec<RecipientDto> = serde_json::from_str(&to_json).unwrap_or_default();
            let orig_cc: Vec<RecipientDto> = serde_json::from_str(&cc_json).unwrap_or_default();
            for r in orig_to.into_iter().chain(orig_cc) {
                let norm = r.address.trim().to_ascii_lowercase();
                if !norm.is_empty() && seen.insert(norm) {
                    cc_list.push(r);
                }
            }
        }

        let subject = build_reply_subject(&orig_subj);
        let body_html = Self::validate_body_and_subject(
            &subject,
            &req.body_markdown,
            req.body_html.as_deref(),
        )?;
        let _ = Self::decode_attachments(&req.attachments)?;

        let mode = if req.reply_all {
            ComposeMode::ReplyAll
        } else {
            ComposeMode::Reply
        };

        self.insert_outbound_row(
            user_id,
            &account_id,
            mode,
            Some(&resolved_email_id),
            &to_list,
            &cc_list,
            &[],
            &subject,
            &req.body_markdown,
            &body_html,
            &req.attachments,
        )
        .await
    }

    pub async fn enqueue_forward(
        &self,
        user_id: &str,
        email_id: &str,
        req: ComposeForwardRequest,
    ) -> AppResult<ComposeQueuedResponse> {
        Self::validate_recipient_list(&req.to, true)?;
        Self::validate_recipient_list(&req.cc, false)?;
        Self::validate_recipient_list(&req.bcc, false)?;

        let eid = email_id.to_string();
        let uid = user_id.to_string();
        let orig = self
            .db
            .call(move |conn| {
                conn.query_row(
                    "SELECT account_id, from_address, from_name, subject, received_at, body_plain
                     FROM emails WHERE id = ?1 AND user_id = ?2 AND is_trashed = 0",
                    params![eid, uid],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, String>(4)?,
                            r.get::<_, String>(5)?,
                        ))
                    },
                )
                .optional()
                .map_err(Into::into)
            })
            .await?;

        let Some((account_id, from_addr, from_name, orig_subj, received_at, orig_body)) = orig
        else {
            return Err(AppError::NotFound("Original email not found".to_string()));
        };

        let _acct = self
            .pipeline
            .load_account_for_user(user_id, &account_id)
            .await?;
        let subject = build_forward_subject(&orig_subj);
        let _ = Self::validate_body_and_subject(
            &subject,
            &req.body_markdown,
            req.body_html.as_deref(),
        )?;
        let _ = Self::decode_attachments(&req.attachments)?;

        let include_footer = self.should_include_axiom_footer(user_id).await;
        let user_plain = apply_axiom_footer_plain(&req.body_markdown, include_footer);
        let fwd_block = format!(
            "\n\n---------- Forwarded message ---------\nFrom: {} <{}>\nDate: {}\nSubject: {}\n\n{}",
            from_name, from_addr, received_at, orig_subj, orig_body
        );
        let full_markdown = format!("{}{}", user_plain.trim_end(), fwd_block);
        let base_user_html = match req.body_html {
            Some(h) if !h.trim().is_empty() => h,
            _ => html_email::markdown_to_html(&req.body_markdown),
        };
        let user_html_with_footer = apply_axiom_footer_html(&base_user_html, include_footer);
        let full_html = format!(
            "{}<hr/><p><strong>---------- Forwarded message ---------</strong><br/>From: {} &lt;{}&gt;<br/>Date: {}<br/>Subject: {}</p><pre>{}</pre>",
            user_html_with_footer,
            escape_basic(&from_name),
            escape_basic(&from_addr),
            escape_basic(&received_at),
            escape_basic(&orig_subj),
            escape_basic(&orig_body)
        );

        self.insert_outbound_row(
            user_id,
            &account_id,
            ComposeMode::Forward,
            Some(email_id),
            &req.to,
            &req.cc,
            &req.bcc,
            &subject,
            &full_markdown,
            &full_html,
            &req.attachments,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn insert_outbound_row(
        &self,
        user_id: &str,
        account_id: &str,
        mode: ComposeMode,
        in_reply_to_email_id: Option<&str>,
        to: &[RecipientDto],
        cc: &[RecipientDto],
        bcc: &[RecipientDto],
        subject: &str,
        body_markdown: &str,
        body_html: &str,
        attachments: &[OutboundAttachmentInput],
    ) -> AppResult<ComposeQueuedResponse> {
        let user_settings = self.settings.get_user_settings_dto(user_id).await?;
        let undo_delay = user_settings.undo_send_seconds;
        let send_after = (Utc::now() + ChronoDuration::seconds(undo_delay as i64))
            .to_rfc3339_opts(SecondsFormat::Millis, true);
        let pending_id = Uuid::new_v4().to_string();
        let created_at = now_iso();

        let uid = user_id.to_string();
        let aid = account_id.to_string();
        let pid = pending_id.clone();
        let mode_str = mode.as_str().to_string();
        let reply_id = in_reply_to_email_id.map(ToString::to_string);
        let to_json = serde_json::to_string(to).unwrap_or_else(|_| "[]".into());
        let cc_json = serde_json::to_string(cc).unwrap_or_else(|_| "[]".into());
        let bcc_json = serde_json::to_string(bcc).unwrap_or_else(|_| "[]".into());
        let atts_json = serde_json::to_string(attachments).unwrap_or_else(|_| "[]".into());
        let subj = subject.to_string();
        let md = body_markdown.to_string();
        let html = body_html.to_string();
        let sa = send_after.clone();
        let ca = created_at.clone();

        self.db
            .call(move |conn| {
                conn.execute(
                    "INSERT INTO outbound_queue (
                        id, user_id, account_id, mode, in_reply_to_email_id,
                        to_json, cc_json, bcc_json, subject, body_markdown, body_html,
                        attachments_json, status, send_after_at, created_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 'queued_undo', ?13, ?14)",
                    params![
                        pid, uid, aid, mode_str, reply_id, to_json, cc_json, bcc_json, subj, md,
                        html, atts_json, sa, ca
                    ],
                )?;
                Ok(())
            })
            .await?;

        self.ws.emit_outbound_updated(
            user_id,
            &pending_id,
            "queued_undo",
            Some(subject),
            None,
        );

        if undo_delay == 0 {
            self.wake.notify_one();
        }

        Ok(ComposeQueuedResponse {
            id: pending_id.clone(),
            pending_id,
            undo_delay,
            status: OutboundStatus::QueuedUndo,
            send_after_at: send_after,
        })
    }

    pub async fn cancel_pending(
        &self,
        user_id: &str,
        pending_id: &str,
    ) -> AppResult<CancelComposeResponse> {
        let uid = user_id.to_string();
        let pid = pending_id.to_string();
        let existing: Option<(String, String)> = self
            .db
            .call(move |conn| {
                conn.query_row(
                    "SELECT status, subject FROM outbound_queue WHERE id = ?1 AND user_id = ?2",
                    params![pid, uid],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .map_err(Into::into)
            })
            .await?;

        let Some((_status, subject)) = existing else {
            return Err(AppError::NotFound("Pending outbound message not found".to_string()));
        };

        let uid_u = user_id.to_string();
        let pid_u = pending_id.to_string();
        let changes = self
            .db
            .call(move |conn| {
                let c = conn.execute(
                    "UPDATE outbound_queue SET status = 'cancelled' WHERE id = ?1 AND user_id = ?2 AND status = 'queued_undo'",
                    params![pid_u, uid_u],
                )?;
                Ok(c)
            })
            .await?;

        if changes == 0 {
            return Err(AppError::Conflict(
                "Message is already sending or sent and cannot be cancelled".to_string(),
            ));
        }

        self.ws.emit_outbound_updated(
            user_id,
            pending_id,
            "cancelled",
            Some(&subject),
            None,
        );

        Ok(CancelComposeResponse {
            success: true,
            status: OutboundStatus::Cancelled,
        })
    }

    pub async fn list_pending(&self, user_id: &str) -> AppResult<Vec<PendingOutboundDto>> {
        let uid = user_id.to_string();
        self.db
            .call(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT id, account_id, mode, to_json, subject, status, send_after_at, created_at
                     FROM outbound_queue
                     WHERE user_id = ?1 AND status = 'queued_undo'
                     ORDER BY created_at DESC",
                )?;
                let rows = stmt.query_map(params![uid], |r| {
                    let id: String = r.get(0)?;
                    let account_id: String = r.get(1)?;
                    let mode_str: String = r.get(2)?;
                    let to_json: String = r.get(3)?;
                    let subject: String = r.get(4)?;
                    let status_str: String = r.get(5)?;
                    let send_after_at: String = r.get(6)?;
                    let created_at: String = r.get(7)?;
                    Ok(PendingOutboundDto {
                        id: id.clone(),
                        pending_id: id,
                        account_id,
                        mode: ComposeMode::from_str(&mode_str).unwrap_or(ComposeMode::Send),
                        to: serde_json::from_str(&to_json).unwrap_or_default(),
                        subject,
                        status: OutboundStatus::from_str(&status_str)
                            .unwrap_or(OutboundStatus::QueuedUndo),
                        send_after_at,
                        created_at,
                    })
                })?;
                let mut out = Vec::new();
                for row in rows {
                    out.push(row?);
                }
                Ok(out)
            })
            .await
            .map_err(Into::into)
    }

    pub async fn save_provider_draft(
        &self,
        user_id: &str,
        email_id: &str,
        req: SaveProviderDraftRequest,
    ) -> AppResult<SaveDraftResponse> {
        self.save_provider_draft_inner(user_id, email_id, req, true)
            .await
    }

    pub async fn save_reply_draft_without_clobber(
        &self,
        user_id: &str,
        email_id: &str,
        body_md: &str,
    ) -> AppResult<SaveDraftResponse> {
        self.save_provider_draft_inner(
            user_id,
            email_id,
            SaveProviderDraftRequest {
                body_markdown: Some(body_md.to_string()),
                body: None,
                reply_all: false,
            },
            false,
        )
        .await
    }

    async fn save_provider_draft_inner(
        &self,
        user_id: &str,
        email_id: &str,
        req: SaveProviderDraftRequest,
        persist_email_draft_column: bool,
    ) -> AppResult<SaveDraftResponse> {
        let eid = email_id.to_string();
        let uid = user_id.to_string();
        #[allow(clippy::type_complexity)]
        let orig = self
            .db
            .call(move |conn| {
                let Some(target_eid) =
                    crate::services::email::resolve_non_draft_parent_email_id(conn, &uid, &eid)?
                else {
                    return Ok(None);
                };
                conn.query_row(
                    "SELECT e.id, e.account_id, e.provider_message_id, e.internet_message_id, e.references_json,
                            e.from_address, e.from_name, e.to_json, e.cc_json, e.reply_to, e.subject,
                            e.draft_reply, e.received_at, e.body_plain, e.body_html_sanitized,
                            t.provider_thread_id
                     FROM emails e
                     LEFT JOIN email_threads t ON t.id = e.thread_id
                     WHERE e.id = ?1 AND e.user_id = ?2 AND e.is_trashed = 0",
                    params![target_eid, uid],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, Option<String>>(3)?,
                            r.get::<_, String>(4)?,
                            r.get::<_, String>(5)?,
                            r.get::<_, String>(6)?,
                            r.get::<_, String>(7)?,
                            r.get::<_, String>(8)?,
                            r.get::<_, Option<String>>(9)?,
                            r.get::<_, String>(10)?,
                            r.get::<_, Option<String>>(11)?,
                            r.get::<_, String>(12)?,
                            r.get::<_, String>(13)?,
                            r.get::<_, Option<String>>(14)?,
                            r.get::<_, Option<String>>(15)?,
                        ))
                    },
                )
                .optional()
                .map_err(Into::into)
            })
            .await?;

        let Some((
            resolved_email_id,
            account_id,
            provider_msg_id,
            internet_msg_id,
            refs_json,
            from_addr,
            from_name,
            to_json,
            cc_json,
            reply_to,
            orig_subj,
            stored_draft,
            received_at,
            orig_body_plain,
            orig_body_html_sanitized,
            provider_thread_id,
        )) = orig
        else {
            return Err(AppError::NotFound("Email not found".to_string()));
        };

        let body_md = req
            .body_markdown
            .or(req.body)
            .or(if persist_email_draft_column {
                stored_draft
            } else {
                None
            })
            .unwrap_or_default();
        if body_md.trim().is_empty() {
            return Err(AppError::BadRequest("Draft body cannot be empty".to_string()));
        }

        let acct = self
            .pipeline
            .load_account_for_user(user_id, &account_id)
            .await?;
        let connector = self.pipeline.build_connector_from_row(&acct)?;

        let own_lower = acct.email_address.trim().to_ascii_lowercase();
        let target_addr = reply_to
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| from_addr.clone());
        let orig_to: Vec<EmailAddress> = serde_json::from_str(&to_json).unwrap_or_default();
        let to = if target_addr.trim().to_ascii_lowercase() == own_lower && !orig_to.is_empty() {
            orig_to.clone()
        } else {
            vec![EmailAddress {
                name: if from_name.trim().is_empty() {
                    None
                } else {
                    Some(from_name.clone())
                },
                address: target_addr.clone(),
            }]
        };
        let mut cc = Vec::new();
        if req.reply_all {
            let mut seen = HashSet::new();
            seen.insert(own_lower);
            for t_item in &to {
                seen.insert(t_item.address.trim().to_ascii_lowercase());
            }
            let orig_cc: Vec<EmailAddress> = serde_json::from_str(&cc_json).unwrap_or_default();
            for r in orig_to.into_iter().chain(orig_cc) {
                let norm = r.address.trim().to_ascii_lowercase();
                if !norm.is_empty() && seen.insert(norm) {
                    cc.push(r);
                }
            }
        }

        let mut references: Vec<String> = serde_json::from_str(&refs_json).unwrap_or_default();
        if let Some(ref mid) = internet_msg_id {
            if !references.contains(mid) {
                references.push(mid.clone());
            }
        }

        let include_footer = self.should_include_axiom_footer(user_id).await;
        let reply_plain_out = apply_axiom_footer_plain(&body_md, include_footer);
        let reply_only_html =
            apply_axiom_footer_html(&html_email::markdown_to_html(&body_md), include_footer);
        let (full_plain, full_html) = html_email::format_quoted_reply(
            &reply_plain_out,
            &reply_only_html,
            &received_at,
            &from_name,
            &from_addr,
            &orig_body_plain,
            orig_body_html_sanitized.as_deref(),
        );

        let payload = OutboundPayload {
            mode: if req.reply_all {
                ComposeMode::ReplyAll
            } else {
                ComposeMode::Reply
            },
            to,
            cc,
            bcc: Vec::new(),
            subject: build_reply_subject(&orig_subj),
            body_plain: full_plain,
            body_html: Some(full_html),
            reply_only_html: Some(reply_only_html),
            in_reply_to_message_id: internet_msg_id,
            in_reply_to_provider_id: Some(provider_msg_id),
            provider_thread_id,
            references,
            attachments: Vec::new(),
        };

        if persist_email_draft_column {
            // Always persist the unquoted editable draft_reply locally in SQLite so it remains
            // cleanly editable in Axiom without accumulating duplicate nested quotes on re-save.
            let eid_save = resolved_email_id.clone();
            let uid_save = user_id.to_string();
            let draft_save = body_md.clone();
            let _ = self
                .db
                .call(move |conn| {
                    crate::services::email::sync_draft_reply_across_thread(
                        conn,
                        &uid_save,
                        &eid_save,
                        Some(&draft_save),
                    )?;
                    Ok(())
                })
                .await;

            self.ws
                .emit_to_user(user_id, "email:updated", json!({ "emailId": resolved_email_id }));
        }

        let res = connector.save_draft(&payload).await?;
        Ok(SaveDraftResponse {
            success: true,
            provider_draft_id: res.provider_draft_id,
            folder_name: res.folder_name,
        })
    }

    pub async fn save_new_draft(
        &self,
        user_id: &str,
        req: SaveNewDraftRequest,
    ) -> AppResult<SaveDraftResponse> {
        Self::validate_recipient_list(&req.to, false)?;
        Self::validate_recipient_list(&req.cc, false)?;
        ensure_no_crlf("subject", &req.subject)?;
        let body_md = req.body_markdown.or(req.body).unwrap_or_default();
        if body_md.trim().is_empty() {
            return Err(AppError::BadRequest("Draft body cannot be empty".to_string()));
        }

        let acct = self
            .pipeline
            .load_account_for_user(user_id, &req.account_id)
            .await?;
        let connector = self.pipeline.build_connector_from_row(&acct)?;

        let include_footer = self.should_include_axiom_footer(user_id).await;
        let out_plain = apply_axiom_footer_plain(&body_md, include_footer);
        let out_html =
            apply_axiom_footer_html(&html_email::markdown_to_html(&body_md), include_footer);

        let payload = OutboundPayload {
            mode: ComposeMode::Send,
            to: req
                .to
                .into_iter()
                .map(|r| EmailAddress {
                    name: r.name,
                    address: r.address,
                })
                .collect(),
            cc: req
                .cc
                .into_iter()
                .map(|r| EmailAddress {
                    name: r.name,
                    address: r.address,
                })
                .collect(),
            bcc: Vec::new(),
            subject: req.subject.trim().to_string(),
            body_plain: out_plain.clone(),
            body_html: Some(out_html),
            reply_only_html: None,
            in_reply_to_message_id: None,
            in_reply_to_provider_id: None,
            provider_thread_id: None,
            references: Vec::new(),
            attachments: Vec::new(),
        };

        let res = connector.save_draft(&payload).await?;

        // Also mirror standalone drafts locally under folder_name = "Drafts" so they appear
        // immediately in Axiom's Drafts view without waiting for the next poll cycle.
        let local_pid = res
            .provider_draft_id
            .clone()
            .unwrap_or_else(|| format!("local_draft_{}", uuid::Uuid::new_v4().simple()));
        let raw_draft = crate::services::email::RawEmail {
            provider_message_id: local_pid,
            provider_thread_id: None,
            internet_message_id: None,
            in_reply_to: None,
            references: Vec::new(),
            folder_name: "Drafts".to_string(),
            from_address: acct.email_address.clone(),
            from_name: acct.display_name.clone(),
            to: payload.to,
            cc: payload.cc,
            bcc: Vec::new(),
            reply_to: None,
            list_unsubscribe: None,
            list_unsubscribe_post: None,
            subject: payload.subject,
            body_plain: out_plain,
            body_html: payload.body_html,
            received_at: crate::db::now_iso(),
            is_read: true,
            is_starred: false,
            is_sent_by_me: true,
            headers: std::collections::BTreeMap::new(),
            attachments: Vec::new(),
        };
        let _ = self.pipeline.ingest_raw_email(&acct, raw_draft).await;

        Ok(SaveDraftResponse {
            success: true,
            provider_draft_id: res.provider_draft_id,
            folder_name: res.folder_name,
        })
    }

    pub async fn process_due_once(&self) {
        let now_rfc = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
        #[allow(clippy::type_complexity)]
        let due_rows: Vec<(
            String,
            String,
            String,
            String,
            Option<String>,
            String,
            String,
            String,
            String,
            String,
            String,
            String,
        )> = self
            .db
            .call(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT id, user_id, account_id, mode, in_reply_to_email_id,
                            to_json, cc_json, bcc_json, subject, body_markdown,
                            body_html, attachments_json
                     FROM outbound_queue
                     WHERE status = 'queued_undo' AND send_after_at <= ?1
                     ORDER BY send_after_at ASC LIMIT 20",
                )?;
                let rows = stmt.query_map(params![now_rfc], |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                        r.get(7)?,
                        r.get(8)?,
                        r.get(9)?,
                        r.get(10)?,
                        r.get(11)?,
                    ))
                })?;
                let mut out = Vec::new();
                for row in rows {
                    out.push(row?);
                }
                Ok(out)
            })
            .await
            .unwrap_or_default();

        for (
            id,
            user_id,
            account_id,
            mode_str,
            reply_email_id,
            to_json,
            cc_json,
            bcc_json,
            subject,
            body_markdown,
            body_html,
            atts_json,
        ) in due_rows
        {
            // Atomically claim row
            let claim_id = id.clone();
            let claimed = self
                .db
                .call(move |conn| {
                    let c = conn.execute(
                        "UPDATE outbound_queue SET status = 'sending' WHERE id = ?1 AND status = 'queued_undo'",
                        params![claim_id],
                    )?;
                    Ok(c > 0)
                })
                .await
                .unwrap_or(false);
            if !claimed {
                continue;
            }

            let send_res = self
                .dispatch_claimed_row(
                    &user_id,
                    &account_id,
                    &mode_str,
                    reply_email_id.as_deref(),
                    &to_json,
                    &cc_json,
                    &bcc_json,
                    &subject,
                    &body_markdown,
                    &body_html,
                    &atts_json,
                )
                .await;

            match send_res {
                Ok(()) => {
                    let eid_done = id.clone();
                    let ts = now_iso();
                    let _ = self
                        .db
                        .call(move |conn| {
                            conn.execute(
                                "UPDATE outbound_queue SET status = 'sent', sent_at = ?1, error_message = NULL WHERE id = ?2",
                                params![ts, eid_done],
                            )?;
                            Ok(())
                        })
                        .await;
                    self.ws
                        .emit_outbound_updated(&user_id, &id, "sent", Some(&subject), None);
                    self.audit
                        .record(
                            Some(&user_id),
                            "EMAIL_SENT",
                            "outbound_queue",
                            Some(&id),
                            json!({ "accountId": account_id, "subject": subject }),
                        )
                        .await;
                }
                Err(e) => {
                    let err_str = e.to_string();
                    let eid_fail = id.clone();
                    let err_db = err_str.clone();
                    let _ = self
                        .db
                        .call(move |conn| {
                            conn.execute(
                                "UPDATE outbound_queue SET status = 'failed', error_message = ?1 WHERE id = ?2",
                                params![err_db, eid_fail],
                            )?;
                            Ok(())
                        })
                        .await;
                    self.ws.emit_outbound_updated(
                        &user_id,
                        &id,
                        "failed",
                        Some(&subject),
                        Some(&err_str),
                    );
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn dispatch_claimed_row(
        &self,
        user_id: &str,
        account_id: &str,
        mode_str: &str,
        reply_email_id: Option<&str>,
        to_json: &str,
        cc_json: &str,
        bcc_json: &str,
        subject: &str,
        body_markdown: &str,
        body_html: &str,
        atts_json: &str,
    ) -> AppResult<()> {
        let acct = self
            .pipeline
            .load_account_for_user(user_id, account_id)
            .await?;
        let connector = self.pipeline.build_connector_from_row(&acct)?;

        let mode = ComposeMode::from_str(mode_str).unwrap_or(ComposeMode::Send);
        let mut in_reply_to_msg_id = None;
        let mut in_reply_to_provider_id = None;
        let mut provider_thread_id = None;
        let mut references = Vec::new();
        let mut orig_quote_ctx: Option<(String, String, String, String, Option<String>)> = None;

        if let Some(eid) = reply_email_id {
            let eid_s = eid.to_string();
            let uid_s = user_id.to_string();
            #[allow(clippy::type_complexity)]
            let fetched: Result<
                Option<(
                    String,
                    Option<String>,
                    String,
                    String,
                    String,
                    String,
                    String,
                    Option<String>,
                    Option<String>,
                )>,
                _,
            > = self
                .db
                .call(move |conn| {
                    conn.query_row(
                        "SELECT e.provider_message_id, e.internet_message_id, e.references_json,
                                e.from_address, e.from_name, e.received_at, e.body_plain,
                                e.body_html_sanitized, t.provider_thread_id
                         FROM emails e
                         LEFT JOIN email_threads t ON t.id = e.thread_id
                         WHERE e.id = ?1 AND e.user_id = ?2",
                        params![eid_s, uid_s],
                        |r| {
                            Ok((
                                r.get::<_, String>(0)?,
                                r.get::<_, Option<String>>(1)?,
                                r.get::<_, String>(2)?,
                                r.get::<_, String>(3)?,
                                r.get::<_, String>(4)?,
                                r.get::<_, String>(5)?,
                                r.get::<_, String>(6)?,
                                r.get::<_, Option<String>>(7)?,
                                r.get::<_, Option<String>>(8)?,
                            ))
                        },
                    )
                    .optional()
                    .map_err(Into::into)
                })
                .await;

            if let Ok(Some((
                pid,
                mid,
                refs_str,
                from_addr,
                from_name,
                received_at,
                orig_plain,
                orig_html_sanitized,
                ptid,
            ))) = fetched
            {
                // Only emit In-Reply-To / References / provider_thread_id for Reply / ReplyAll —
                // never for Forward, so forwarded mail starts an independent thread (SYN-023).
                if matches!(mode, ComposeMode::Reply | ComposeMode::ReplyAll) {
                    in_reply_to_provider_id = Some(pid);
                    in_reply_to_msg_id = mid.clone();
                    provider_thread_id = ptid;
                    references = serde_json::from_str(&refs_str).unwrap_or_default();
                    if let Some(m) = mid {
                        if !references.contains(&m) {
                            references.push(m);
                        }
                    }
                }
                orig_quote_ctx = Some((
                    received_at,
                    from_name,
                    from_addr,
                    orig_plain,
                    orig_html_sanitized,
                ));
            }
        }

        let map_recips = |raw: &str| -> Vec<EmailAddress> {
            serde_json::from_str::<Vec<RecipientDto>>(raw)
                .unwrap_or_default()
                .into_iter()
                .map(|r| EmailAddress {
                    name: r.name,
                    address: r.address,
                })
                .collect()
        };

        let att_inputs: Vec<OutboundAttachmentInput> =
            serde_json::from_str(atts_json).unwrap_or_default();
        let attachments = Self::decode_attachments(&att_inputs)?;

        let include_footer = self.should_include_axiom_footer(user_id).await;
        let (final_plain, final_html, reply_only_html) =
            if matches!(mode, ComposeMode::Reply | ComposeMode::ReplyAll) {
                let r_plain = apply_axiom_footer_plain(body_markdown, include_footer);
                let r_html_base = if body_html.trim().is_empty() {
                    html_email::markdown_to_html(body_markdown)
                } else {
                    body_html.to_string()
                };
                let r_html = apply_axiom_footer_html(&r_html_base, include_footer);
                if let Some((received_at, from_name, from_addr, orig_plain, orig_html_san)) =
                    orig_quote_ctx
                {
                    let (fp, fh) = html_email::format_quoted_reply(
                        &r_plain,
                        &r_html,
                        &received_at,
                        &from_name,
                        &from_addr,
                        &orig_plain,
                        orig_html_san.as_deref(),
                    );
                    (fp, Some(fh), Some(r_html))
                } else {
                    (r_plain, Some(r_html.clone()), Some(r_html))
                }
            } else {
                let out_plain = apply_axiom_footer_plain(body_markdown, include_footer);
                let base_html = if body_html.trim().is_empty() {
                    html_email::markdown_to_html(body_markdown)
                } else {
                    body_html.to_string()
                };
                let out_html = apply_axiom_footer_html(&base_html, include_footer);
                (out_plain, Some(out_html), None)
            };

        let payload = OutboundPayload {
            mode,
            to: map_recips(to_json),
            cc: map_recips(cc_json),
            bcc: map_recips(bcc_json),
            subject: subject.to_string(),
            body_plain: final_plain,
            body_html: final_html,
            reply_only_html,
            in_reply_to_message_id: in_reply_to_msg_id,
            in_reply_to_provider_id,
            provider_thread_id,
            references,
            attachments,
        };

        connector.send_message(&payload).await?;
        Ok(())
    }

    pub fn spawn_dispatcher(&self, shutdown_token: CancellationToken) {
        let svc = self.clone();
        tokio::spawn(async move {
            // Crash recovery: reset any interrupted 'sending' rows from a prior process
            let _ = svc
                .db
                .call(|conn| {
                    conn.execute(
                        "UPDATE outbound_queue SET status = 'queued_undo' WHERE status = 'sending'",
                        [],
                    )?;
                    Ok(())
                })
                .await;

            loop {
                svc.process_due_once().await;
                tokio::select! {
                    _ = shutdown_token.cancelled() => {
                        tracing::info!("Outbound queue dispatcher stopping on shutdown");
                        break;
                    }
                    _ = svc.wake.notified() => {}
                    _ = tokio::time::sleep(Duration::from_millis(250)) => {}
                }
            }
        });
    }
}

pub(crate) fn build_reply_subject(orig: &str) -> String {
    let t = orig.trim();
    if t.to_ascii_lowercase().starts_with("re:") {
        t.to_string()
    } else if t.is_empty() {
        "Re: (no subject)".to_string()
    } else {
        format!("Re: {t}")
    }
}

fn build_forward_subject(orig: &str) -> String {
    let t = orig.trim();
    let lower = t.to_ascii_lowercase();
    if lower.starts_with("fwd:") || lower.starts_with("fw:") {
        t.to_string()
    } else if t.is_empty() {
        "Fwd: (no subject)".to_string()
    } else {
        format!("Fwd: {t}")
    }
}

fn escape_basic(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}
