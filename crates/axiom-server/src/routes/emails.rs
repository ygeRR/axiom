use crate::error::{AppError, AppResult};
use crate::middleware::auth::{AdminOnly, AuthUser};
use crate::services::email::{cmp_email_timestamps_asc, FlagSyncOp};
use crate::services::embeddings::relink_or_cleanup_attachment_rag_on_removal;
use crate::services::html_email;
use crate::services::parser::ParserService;
use crate::services::pipeline::recompute_thread_stats;
use crate::services::storage::{ensure_cas_blob_row, sanitize_zip_entry_name, ZipBlobEntry};
use crate::state::AppState;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::Response;
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use axiom_shared::{
    fold_for_search, ActionKind, ActionStatus, ArchiveEmailRequest, ArchiveEmailResponse,
    BulkActionResponse, BulkEmailActionRequest, Classification, ContactPolicy,
    EmailActionSummaryDto, EmailAddressDto, EmailAttachmentSummaryDto, EmailDetailDto,
    EmailDetailQuery, EmailListItemDto, EmailListQuery, EmailListResponseDto, MarkReadRequest,
    MarkReadResponse, Priority, ReindexRequest, ReindexResponseDto, RequeueResponseDto, Sentiment,
    ThreadMessageSummaryDto, UpdateLocalDraftRequest, UpdateLocalDraftResponse,
};
use chrono::Utc;
use rusqlite::{params, types::Value as SqlValue, OptionalExtension, TransactionBehavior};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::str::FromStr;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", get(list_emails))
        .route("/bulk", patch(bulk_emails))
        .route("/requeue-pending", post(requeue_pending))
        .route("/reindex", post(reindex_emails))
        .route("/reindex-rag", post(reindex_emails_rag))
        .route("/{id}", get(get_email_detail).delete(delete_email))
        .route("/{id}/read", patch(mark_email_read))
        .route("/{id}/draft", patch(update_local_draft))
        .route("/{id}/archive", post(archive_email))
        .route("/{id}/attachments/download-all", get(download_all_attachments))
        .route(
            "/{id}/attachments/{attachmentId}/download",
            get(download_single_attachment),
        )
}

fn extract_labels(ai_json_str: Option<&str>) -> Vec<String> {
    let Some(s) = ai_json_str else {
        return Vec::new();
    };
    let Ok(val) = serde_json::from_str::<Value>(s) else {
        return Vec::new();
    };
    val["labels"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(ToString::to_string))
                .collect()
        })
        .unwrap_or_default()
}

async fn list_emails(
    user: AuthUser,
    State(state): State<AppState>,
    Query(q): Query<EmailListQuery>,
) -> AppResult<Json<EmailListResponseDto>> {
    let uid = user.id;
    let account_filter = q.account_id.filter(|s| !s.trim().is_empty());
    let class_filter = q.classification.filter(|s| !s.trim().is_empty());
    let prio_filter = q.priority.filter(|s| !s.trim().is_empty());
    let is_read_filter = q.is_read;
    let is_archived_filter = q.is_archived;
    let is_starred_filter = q.is_starred;
    let exclude_sent = q.exclude_sent.unwrap_or(false);
    let folder_filter = q.folder_name.filter(|s| !s.trim().is_empty());
    let contact_filter = q
        .contact_email
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase());
    let search_folded = q
        .search
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(fold_for_search);
    let sort_mode = q
        .sort
        .as_deref()
        .unwrap_or("newest")
        .to_ascii_lowercase();
    let limit = q.limit.unwrap_or(50).clamp(1, 200) as usize;
    let offset = q.offset.unwrap_or(0).max(0) as usize;

    // Push all structured filters, ordering, total count, and pagination into SQLite without
    // reading `body_plain` overflow pages when no full-text search needle is given (SYN-006).
    let (emails, total, oldest_email_at) = state
        .db
        .call(move |conn| {
            let oldest: Option<String> = conn
                .query_row(
                    "SELECT MIN(received_at) FROM emails WHERE user_id = ?1 AND is_trashed = 0",
                    params![uid],
                    |r| r.get(0),
                )
                .optional()?
                .flatten();

            let mut where_sql = String::from("user_id = ?1 AND is_trashed = 0");
            let mut bind_params: Vec<SqlValue> = vec![SqlValue::Text(uid.clone())];

            if let Some(ref af) = account_filter {
                bind_params.push(SqlValue::Text(af.clone()));
                where_sql.push_str(&format!(" AND account_id = ?{}", bind_params.len()));
            }
            if let Some(ref cf) = class_filter {
                bind_params.push(SqlValue::Text(cf.clone()));
                where_sql.push_str(&format!(" AND classification = ?{}", bind_params.len()));
            }
            if let Some(ref pf) = prio_filter {
                bind_params.push(SqlValue::Text(pf.clone()));
                where_sql.push_str(&format!(" AND priority = ?{}", bind_params.len()));
            }
            if let Some(r_flag) = is_read_filter {
                bind_params.push(SqlValue::Integer(if r_flag { 1 } else { 0 }));
                where_sql.push_str(&format!(" AND is_read = ?{}", bind_params.len()));
            }
            if let Some(a_flag) = is_archived_filter {
                bind_params.push(SqlValue::Integer(if a_flag { 1 } else { 0 }));
                where_sql.push_str(&format!(" AND is_archived = ?{}", bind_params.len()));
            }
            if let Some(s_flag) = is_starred_filter {
                bind_params.push(SqlValue::Integer(if s_flag { 1 } else { 0 }));
                where_sql.push_str(&format!(" AND is_starred = ?{}", bind_params.len()));
            }
            let is_draft_sql = crate::services::email::sql_is_drafts_folder_expr("folder_name");
            if exclude_sent {
                where_sql.push_str(&format!(
                    " AND is_sent_by_me = 0
                      AND lower(trim(COALESCE(folder_name, ''))) NOT IN ('sent', 'sentitems', 'sent items')
                      AND NOT {is_draft_sql}"
                ));
            }
            if let Some(ref ff) = folder_filter {
                if ff.eq_ignore_ascii_case("Drafts") {
                    where_sql.push_str(&format!(
                        " AND ({is_draft_sql} OR length(trim(COALESCE(draft_reply, ''))) > 0)"
                    ));
                } else if ff.eq_ignore_ascii_case("Sent") {
                    where_sql.push_str(
                        " AND (is_sent_by_me = 1 OR lower(trim(COALESCE(folder_name, ''))) IN ('sent', 'sentitems', 'sent items'))",
                    );
                } else {
                    bind_params.push(SqlValue::Text(ff.clone()));
                    where_sql.push_str(&format!(
                        " AND lower(folder_name) = lower(?{})",
                        bind_params.len()
                    ));
                }
            }
            if let Some(ref ce) = contact_filter {
                bind_params.push(SqlValue::Text(ce.clone()));
                where_sql.push_str(&format!(
                    " AND lower(from_address) = lower(?{})",
                    bind_params.len()
                ));
            }

            let order_sql = match sort_mode.as_str() {
                "unread" => "is_read ASC, received_at DESC, id DESC",
                "smart" => {
                    "is_read ASC, CASE lower(COALESCE(priority, 'medium')) WHEN 'high' THEN 3 WHEN 'medium' THEN 2 WHEN 'low' THEN 1 ELSE 0 END DESC, received_at DESC, id DESC"
                }
                "oldest" => "received_at ASC, id ASC",
                _ => "received_at DESC, id DESC",
            };

            if let Some(ref needle) = search_folded {
                // Narrow strictly with SQL predicates & sort order first, check metadata before
                // allocating DTO fields, and keep full Turkish diacritic-insensitive matching.
                let search_sql = format!(
                    "SELECT id, account_id, thread_id, folder_name, from_address, from_name,
                            to_json, subject, snippet, body_plain, is_read, is_starred,
                            is_archived, is_trashed, is_sent_by_me, received_at,
                            classification, priority, sentiment, ai_summary, ai_analysis_json,
                            analysis_status, has_attachments, created_at,
                            (length(trim(COALESCE(draft_reply, ''))) > 0) AS has_draft
                     FROM emails
                     WHERE {where_sql}
                     ORDER BY {order_sql}"
                );
                let mut stmt = conn.prepare(&search_sql)?;
                let mut rows = stmt.query(rusqlite::params_from_iter(bind_params.iter()))?;
                let mut total_matched = 0i64;
                let mut page_items = Vec::with_capacity(limit);
                while let Some(r) = rows.next()? {
                    let from_address: String = r.get(4)?;
                    let from_name: String = r.get(5)?;
                    let subject: String = r.get(7)?;
                    let snippet: String = r.get(8)?;
                    let meta_match = fold_for_search(&subject).contains(needle)
                        || fold_for_search(&from_address).contains(needle)
                        || fold_for_search(&from_name).contains(needle)
                        || fold_for_search(&snippet).contains(needle);
                    let matched = if meta_match {
                        true
                    } else {
                        let body_plain: String = r.get(9)?;
                        fold_for_search(&body_plain).contains(needle)
                    };
                    if !matched {
                        continue;
                    }
                    let idx = total_matched as usize;
                    total_matched += 1;
                    if idx < offset || page_items.len() >= limit {
                        continue;
                    }
                    let to_json: String = r.get(6)?;
                    let class_str: Option<String> = r.get(16)?;
                    let prio_str: Option<String> = r.get(17)?;
                    let sent_str: Option<String> = r.get(18)?;
                    let ai_analysis_json: Option<String> = r.get(20)?;
                    let labels = extract_labels(ai_analysis_json.as_deref());
                    page_items.push(EmailListItemDto {
                        id: r.get(0)?,
                        account_id: r.get(1)?,
                        thread_id: r.get(2)?,
                        folder_name: r.get(3)?,
                        from_address,
                        from_name,
                        to: serde_json::from_str(&to_json).unwrap_or_default(),
                        subject,
                        snippet,
                        is_read: r.get::<_, i64>(10)? != 0,
                        is_starred: r.get::<_, i64>(11)? != 0,
                        is_archived: r.get::<_, i64>(12)? != 0,
                        is_trashed: r.get::<_, i64>(13)? != 0,
                        is_sent_by_me: r.get::<_, i64>(14)? != 0,
                        received_at: r.get(15)?,
                        classification: class_str
                            .as_deref()
                            .and_then(|s| Classification::from_str(s).ok()),
                        priority: prio_str
                            .as_deref()
                            .and_then(|s| Priority::from_str(s).ok()),
                        sentiment: sent_str
                            .as_deref()
                            .and_then(|s| Sentiment::from_str(s).ok()),
                        ai_summary: r.get(19)?,
                        analysis_status: r.get(21)?,
                        has_attachments: r.get::<_, i64>(22)? != 0,
                        has_draft: r.get::<_, i64>(24)? != 0,
                        labels,
                        created_at: r.get(23)?,
                    });
                }
                return Ok((page_items, total_matched, oldest));
            }

            // Fast SQL-pushed path: O(page_size) reads, zero `body_plain` I/O.
            let count_sql = format!("SELECT COUNT(*) FROM emails WHERE {where_sql}");
            let total: i64 = conn.query_row(
                &count_sql,
                rusqlite::params_from_iter(bind_params.iter()),
                |r| r.get(0),
            )?;

            let lim_idx = bind_params.len() + 1;
            let off_idx = bind_params.len() + 2;
            let page_sql = format!(
                "SELECT id, account_id, thread_id, folder_name, from_address, from_name,
                        to_json, subject, snippet, is_read, is_starred,
                        is_archived, is_trashed, is_sent_by_me, received_at,
                        classification, priority, sentiment, ai_summary, ai_analysis_json,
                        analysis_status, has_attachments, created_at,
                        (length(trim(COALESCE(draft_reply, ''))) > 0) AS has_draft
                 FROM emails
                 WHERE {where_sql}
                 ORDER BY {order_sql}
                 LIMIT ?{lim_idx} OFFSET ?{off_idx}"
            );
            bind_params.push(SqlValue::Integer(limit as i64));
            bind_params.push(SqlValue::Integer(offset as i64));

            let mut stmt = conn.prepare(&page_sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(bind_params.iter()), |r| {
                let to_json: String = r.get(6)?;
                let class_str: Option<String> = r.get(15)?;
                let prio_str: Option<String> = r.get(16)?;
                let sent_str: Option<String> = r.get(17)?;
                let ai_analysis_json: Option<String> = r.get(19)?;
                let labels = extract_labels(ai_analysis_json.as_deref());
                Ok(EmailListItemDto {
                    id: r.get(0)?,
                    account_id: r.get(1)?,
                    thread_id: r.get(2)?,
                    folder_name: r.get(3)?,
                    from_address: r.get(4)?,
                    from_name: r.get(5)?,
                    to: serde_json::from_str(&to_json).unwrap_or_default(),
                    subject: r.get(7)?,
                    snippet: r.get(8)?,
                    is_read: r.get::<_, i64>(9)? != 0,
                    is_starred: r.get::<_, i64>(10)? != 0,
                    is_archived: r.get::<_, i64>(11)? != 0,
                    is_trashed: r.get::<_, i64>(12)? != 0,
                    is_sent_by_me: r.get::<_, i64>(13)? != 0,
                    received_at: r.get(14)?,
                    classification: class_str
                        .as_deref()
                        .and_then(|s| Classification::from_str(s).ok()),
                    priority: prio_str
                        .as_deref()
                        .and_then(|s| Priority::from_str(s).ok()),
                    sentiment: sent_str
                        .as_deref()
                        .and_then(|s| Sentiment::from_str(s).ok()),
                    ai_summary: r.get(18)?,
                    analysis_status: r.get(20)?,
                    has_attachments: r.get::<_, i64>(21)? != 0,
                    has_draft: r.get::<_, i64>(23)? != 0,
                    labels,
                    created_at: r.get(22)?,
                })
            })?;

            let mut page_items = Vec::with_capacity(limit);
            for row in rows {
                page_items.push(row?);
            }
            Ok((page_items, total, oldest))
        })
        .await?;

    Ok(Json(EmailListResponseDto {
        emails,
        total,
        oldest_email_at,
    }))
}

async fn load_attachments_for_email(
    state: &AppState,
    user_id: &str,
    email_id: &str,
) -> AppResult<Vec<EmailAttachmentSummaryDto>> {
    let mut map =
        load_attachments_for_emails(state, user_id, &[email_id.to_string()], Some(email_id)).await?;
    Ok(map.remove(email_id).unwrap_or_default())
}

/// Batched attachment loader for thread detail views (eliminates N+1 DB calls and omits
/// multi-hundred-KB `ocr_text` blobs on non-active thread messages; SYN-033).
async fn load_attachments_for_emails(
    state: &AppState,
    user_id: &str,
    email_ids: &[String],
    include_ocr_for_id: Option<&str>,
) -> AppResult<HashMap<String, Vec<EmailAttachmentSummaryDto>>> {
    if email_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let uid = user_id.to_string();
    let ids = email_ids.to_vec();
    let active_ocr_id = include_ocr_for_id.map(str::to_string);
    state
        .db
        .call(move |conn| {
            let mut by_email: HashMap<String, Vec<EmailAttachmentSummaryDto>> = HashMap::new();
            for chunk in ids.chunks(400) {
                let placeholders = (0..chunk.len())
                    .map(|i| format!("?{}", i + 2))
                    .collect::<Vec<_>>()
                    .join(", ");
                let sql = format!(
                    "SELECT ea.id, ea.email_id, ea.sha256, ea.original_filename, ea.mime_type,
                            ea.byte_size, ea.content_id, ea.is_inline, cb.ocr_status,
                            CASE WHEN ea.email_id = ?{} THEN COALESCE(uco.edited_text, cb.extracted_text) ELSE NULL END,
                            ea.ai_summary
                     FROM email_attachments ea
                     LEFT JOIN cas_blobs cb ON cb.sha256 = ea.sha256
                     LEFT JOIN user_cas_overlays uco ON uco.sha256 = ea.sha256 AND uco.user_id = ea.user_id
                     WHERE ea.user_id = ?1 AND ea.superseded_by_id IS NULL AND ea.email_id IN ({placeholders})
                     ORDER BY ea.created_at ASC",
                    chunk.len() + 2
                );
                let mut bind: Vec<SqlValue> = Vec::with_capacity(chunk.len() + 2);
                bind.push(SqlValue::Text(uid.clone()));
                for eid in chunk {
                    bind.push(SqlValue::Text(eid.clone()));
                }
                bind.push(match &active_ocr_id {
                    Some(id) => SqlValue::Text(id.clone()),
                    None => SqlValue::Null,
                });
                let mut stmt = conn.prepare(&sql)?;
                let rows = stmt.query_map(rusqlite::params_from_iter(bind.iter()), |r| {
                    Ok(EmailAttachmentSummaryDto {
                        id: r.get(0)?,
                        email_id: r.get(1)?,
                        sha256: r.get(2)?,
                        original_filename: r.get(3)?,
                        mime_type: r.get(4)?,
                        byte_size: r.get(5)?,
                        content_id: r.get(6)?,
                        is_inline: r.get::<_, i64>(7)? != 0,
                        ocr_status: r.get(8)?,
                        ocr_text: r.get(9)?,
                        ai_summary: r.get(10)?,
                    })
                })?;
                for row in rows {
                    let att = row?;
                    by_email.entry(att.email_id.clone()).or_default().push(att);
                }
            }
            Ok(by_email)
        })
        .await
        .map_err(Into::into)
}

fn render_email_html_variants_sync(
    crypto: &crate::services::crypto::CryptoService,
    raw_sanitized: Option<&str>,
    attachments: &[EmailAttachmentSummaryDto],
    allow_remote: bool,
    theme_hint: Option<&str>,
) -> (Option<String>, Option<String>) {
    let Some(sanitized) = raw_sanitized else {
        return (None, None);
    };
    let mut cid_to_sha: HashMap<String, String> = HashMap::new();
    for att in attachments {
        if let Some(ref cid) = att.content_id {
            let clean = cid
                .trim()
                .trim_start_matches('<')
                .trim_end_matches('>')
                .to_ascii_lowercase();
            if !clean.is_empty() {
                cid_to_sha.insert(clean, att.sha256.clone());
            }
        }
    }
    let crypto_c = crypto.clone();
    let refresher = move |cid: &str| -> Option<String> {
        let key = cid
            .trim()
            .trim_start_matches('<')
            .trim_end_matches('>')
            .to_ascii_lowercase();
        let sha = cid_to_sha.get(&key)?;
        let exp = Utc::now().timestamp() + 3600;
        let sig = crypto_c.sign_media_token(sha, exp);
        Some(format!(
            "/api/attachments/download?sha256={sha}&exp={exp}&sig={sig}&inline=1"
        ))
    };

    let want_light = !matches!(theme_hint, Some("dark"));
    let want_dark = !matches!(theme_hint, Some("light"));
    let light_or_unblocked = if want_light {
        Some(html_email::render_html_for_view(
            sanitized,
            allow_remote,
            false,
            Some(&refresher),
        ))
    } else {
        None
    };
    let adapted_dark = if want_dark {
        Some(html_email::render_html_for_view(
            sanitized,
            allow_remote,
            true,
            Some(&refresher),
        ))
    } else {
        None
    };

    (light_or_unblocked, adapted_dark)
}

pub async fn build_thread_messages_for_thread(
    state: &AppState,
    user_id: &str,
    thread_id: &str,
    force_load_remote: bool,
) -> AppResult<Vec<ThreadMessageSummaryDto>> {
    let uid = user_id.to_string();
    let tid = thread_id.to_string();
    #[allow(clippy::type_complexity)]
    let rows: Vec<(
        String,
        String,
        String,
        String,
        String,
        String,
        String,
        String,
        String,
        String,
        Option<String>,
        bool,
        bool,
        bool,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        bool,
    )> = state
        .db
        .call(move |conn| {
            let has_non_draft: bool = conn
                .query_row(
                    "SELECT EXISTS(
                        SELECT 1 FROM emails
                        WHERE thread_id = ?1
                          AND user_id = ?2
                          AND is_trashed = 0
                          AND lower(trim(COALESCE(folder_name, ''))) NOT IN ('drafts', 'taslaklar', '[gmail]/drafts', 'inbox.drafts', 'draft')
                    )",
                    params![tid, uid],
                    |r| r.get(0),
                )
                .unwrap_or(false);
            let sql = if has_non_draft {
                "SELECT e.id, e.thread_id, e.account_id, e.from_address, e.from_name,
                        e.to_json, e.cc_json, e.subject, e.snippet, e.body_plain,
                        e.body_html_sanitized, e.has_remote_images, e.is_read, e.is_sent_by_me,
                        e.received_at, e.classification, e.priority, e.ai_summary,
                        COALESCE((SELECT c.allow_remote_images FROM contacts c WHERE c.user_id = e.user_id AND lower(c.email_address) = lower(e.from_address) LIMIT 1), 0)
                 FROM emails e
                 WHERE e.thread_id = ?1
                   AND e.user_id = ?2
                   AND e.is_trashed = 0
                   AND lower(trim(COALESCE(e.folder_name, ''))) NOT IN ('drafts', 'taslaklar', '[gmail]/drafts', 'inbox.drafts', 'draft')
                 ORDER BY e.received_at ASC"
            } else {
                "SELECT e.id, e.thread_id, e.account_id, e.from_address, e.from_name,
                        e.to_json, e.cc_json, e.subject, e.snippet, e.body_plain,
                        e.body_html_sanitized, e.has_remote_images, e.is_read, e.is_sent_by_me,
                        e.received_at, e.classification, e.priority, e.ai_summary,
                        COALESCE((SELECT c.allow_remote_images FROM contacts c WHERE c.user_id = e.user_id AND lower(c.email_address) = lower(e.from_address) LIMIT 1), 0)
                 FROM emails e
                 WHERE e.thread_id = ?1 AND e.user_id = ?2 AND e.is_trashed = 0
                 ORDER BY e.received_at ASC"
            };
            let mut stmt = conn.prepare(sql)?;
            let mapped = stmt.query_map(params![tid, uid], |r| {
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
                    r.get::<_, i64>(11)? != 0,
                    r.get::<_, i64>(12)? != 0,
                    r.get::<_, i64>(13)? != 0,
                    r.get(14)?,
                    r.get(15)?,
                    r.get(16)?,
                    r.get(17)?,
                    r.get::<_, i64>(18)? != 0,
                ))
            })?;
            let mut out = Vec::new();
            for m in mapped {
                out.push(m?);
            }
            Ok(out)
        })
        .await?;

    let thread_email_ids: Vec<String> = rows.iter().map(|r| r.0.clone()).collect();
    let mut atts_by_email =
        load_attachments_for_emails(state, user_id, &thread_email_ids, None).await?;
    let crypto_bg = state.crypto.clone();

    let mut out = tokio::task::spawn_blocking(move || {
        let mut rendered = Vec::with_capacity(rows.len());
        for (
            id,
            thread_id,
            account_id,
            from_address,
            from_name,
            to_json,
            cc_json,
            subject,
            snippet,
            body_plain,
            raw_html,
            has_remote_images,
            is_read,
            is_sent_by_me,
            received_at,
            class_str,
            prio_str,
            ai_summary,
            allow_remote_sender,
        ) in rows
        {
            let atts = atts_by_email.remove(&id).unwrap_or_default();
            let allow_remote = allow_remote_sender || force_load_remote;
            let (body_html_sanitized, body_html_adapted) = render_email_html_variants_sync(
                &crypto_bg,
                raw_html.as_deref(),
                &atts,
                allow_remote,
                None,
            );
            let body_text_clean = if body_plain.trim().is_empty() {
                body_html_sanitized
                    .as_deref()
                    .map(html_email::html_to_clean_text)
                    .unwrap_or_default()
            } else {
                body_plain.clone()
            };

            rendered.push(ThreadMessageSummaryDto {
                id,
                thread_id,
                account_id,
                from_address,
                from_name,
                to: serde_json::from_str(&to_json).unwrap_or_default(),
                cc: serde_json::from_str(&cc_json).unwrap_or_default(),
                subject,
                snippet,
                body_plain,
                body_text_clean,
                body_html_sanitized,
                body_html_adapted,
                has_remote_images,
                allow_remote_images_for_sender: allow_remote_sender,
                is_read,
                is_sent_by_me,
                received_at,
                classification: class_str
                    .as_deref()
                    .and_then(|s| Classification::from_str(s).ok()),
                priority: prio_str
                    .as_deref()
                    .and_then(|s| Priority::from_str(s).ok()),
                ai_summary,
                attachments: atts,
            });
        }
        rendered
    })
    .await
    .map_err(|e| AppError::Internal(format!("Thread HTML rendering panicked: {e}")))?;
    out.sort_by(|a, b| cmp_email_timestamps_asc(&a.received_at, &b.received_at));
    Ok(out)
}

async fn get_email_detail(
    user: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<EmailDetailQuery>,
) -> AppResult<Json<EmailDetailDto>> {
    let uid = user.id.clone();
    let eid = id.clone();

    #[allow(clippy::type_complexity)]
    let row_opt = state
        .db
        .call(move |conn| {
            conn.query_row(
                "SELECT e.id, e.account_id, e.thread_id, e.folder_name, e.provider_message_id,
                        e.internet_message_id, e.from_address, e.from_name,
                        e.to_json, e.cc_json, e.bcc_json, e.reply_to, e.list_unsubscribe,
                        e.subject, e.snippet, e.body_plain, e.body_html_sanitized,
                        e.has_remote_images, e.is_read, e.is_starred, e.is_archived,
                        e.is_trashed, e.is_sent_by_me, e.received_at, e.classification,
                        e.priority, e.sentiment, e.ai_summary, e.ai_analysis_json,
                        e.draft_reply, e.analysis_status, e.analysis_error,
                        e.has_attachments, e.created_at,
                        c.id, COALESCE(c.allow_remote_images, 0), c.policy
                 FROM emails e
                 LEFT JOIN contacts c ON c.user_id = e.user_id AND lower(c.email_address) = lower(e.from_address)
                 WHERE e.id = ?1 AND e.user_id = ?2 AND e.is_trashed = 0",
                params![eid, uid],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, Option<String>>(5)?,
                        r.get::<_, String>(6)?,
                        r.get::<_, String>(7)?,
                        r.get::<_, String>(8)?,
                        r.get::<_, String>(9)?,
                        r.get::<_, String>(10)?,
                        r.get::<_, Option<String>>(11)?,
                        r.get::<_, Option<String>>(12)?,
                        r.get::<_, String>(13)?,
                        r.get::<_, String>(14)?,
                        r.get::<_, String>(15)?,
                        r.get::<_, Option<String>>(16)?,
                        r.get::<_, i64>(17)? != 0,
                        r.get::<_, i64>(18)? != 0,
                        r.get::<_, i64>(19)? != 0,
                        r.get::<_, i64>(20)? != 0,
                        r.get::<_, i64>(21)? != 0,
                        r.get::<_, i64>(22)? != 0,
                        r.get::<_, String>(23)?,
                        r.get::<_, Option<String>>(24)?,
                        r.get::<_, Option<String>>(25)?,
                        r.get::<_, Option<String>>(26)?,
                        r.get::<_, Option<String>>(27)?,
                        r.get::<_, Option<String>>(28)?,
                        r.get::<_, Option<String>>(29)?,
                        r.get::<_, String>(30)?,
                        r.get::<_, Option<String>>(31)?,
                        r.get::<_, i64>(32)? != 0,
                        r.get::<_, String>(33)?,
                        r.get::<_, Option<String>>(34)?,
                        r.get::<_, i64>(35)? != 0,
                        r.get::<_, Option<String>>(36)?,
                    ))
                },
            )
            .optional()
            .map_err(Into::into)
        })
        .await?;

    let Some((
        id,
        account_id,
        thread_id,
        folder_name,
        provider_message_id,
        internet_message_id,
        from_address,
        from_name,
        to_json,
        cc_json,
        bcc_json,
        reply_to,
        list_unsubscribe,
        subject,
        snippet,
        body_plain,
        raw_html_sanitized,
        has_remote_images,
        is_read,
        is_starred,
        is_archived,
        is_trashed,
        is_sent_by_me,
        received_at,
        class_str,
        prio_str,
        sent_str,
        ai_summary,
        ai_analysis_json_str,
        draft_reply,
        analysis_status,
        analysis_error,
        has_attachments,
        created_at,
        sender_contact_id,
        allow_remote_sender,
        sender_policy_str,
    )) = row_opt
    else {
        return Err(AppError::NotFound("Email not found".to_string()));
    };

    // When opening a synced Drafts-folder message directly (e.g. from Inbox -> Drafts),
    // treat the resolved non-draft parent email's `draft_reply` as canonical first so edits
    // or clears made on the parent never serve stale text from the Drafts row (SYN-022).
    let draft_reply = if crate::services::email::is_drafts_folder(&folder_name) {
        let uid_dr = user.id.clone();
        let eid_dr = id.clone();
        let bp_dr = body_plain.clone();
        let own_dr = draft_reply.clone();
        state
            .db
            .call(move |conn| {
                if let Some(parent_id) =
                    crate::services::email::resolve_non_draft_parent_email_id(conn, &uid_dr, &eid_dr)?
                {
                    if parent_id != eid_dr {
                        if let Some(parent_draft_opt) = conn
                            .query_row(
                                "SELECT draft_reply FROM emails WHERE id = ?1 AND user_id = ?2 AND is_trashed = 0",
                                params![parent_id, uid_dr],
                                |r| r.get::<_, Option<String>>(0),
                            )
                            .optional()?
                        {
                            if let Some(parent_draft) = parent_draft_opt.filter(|s| !s.trim().is_empty()) {
                                return Ok(Some(parent_draft));
                            }
                        }
                    }
                }
                if let Some(own) = own_dr.filter(|s| !s.trim().is_empty()) {
                    return Ok(Some(own));
                }
                let extracted = crate::services::email::extract_editable_draft_body(&bp_dr);
                Ok((!extracted.is_empty()).then_some(extracted))
            })
            .await?
    } else {
        draft_reply
    };

    let attachments = load_attachments_for_email(&state, &user.id, &id).await?;
    let force_load = q.load_remote_images.unwrap_or(false);
    let allow_remote = allow_remote_sender || force_load;
    let theme_hint = q
        .theme
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| s == "light" || s == "dark");

    let (body_html_sanitized, body_html_adapted, body_text_clean) = {
        let crypto_bg = state.crypto.clone();
        let raw_html_bg = raw_html_sanitized;
        let atts_bg = attachments.clone();
        let bp_bg = body_plain.clone();
        tokio::task::spawn_blocking(move || {
            let (light_html, dark_html) = render_email_html_variants_sync(
                &crypto_bg,
                raw_html_bg.as_deref(),
                &atts_bg,
                allow_remote,
                theme_hint.as_deref(),
            );
            let clean = if bp_bg.trim().is_empty() {
                light_html
                    .as_deref()
                    .or(dark_html.as_deref())
                    .map(html_email::html_to_clean_text)
                    .unwrap_or_default()
            } else {
                bp_bg
            };
            (light_html, dark_html, clean)
        })
        .await
        .map_err(|e| AppError::Internal(format!("Email HTML rendering panicked: {e}")))?
    };

    let uid_act = user.id.clone();
    let eid_act = id.clone();
    let actions = state
        .db
        .call(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT id, kind, title, details, assignee, priority, status, deadline_at
                 FROM action_items
                 WHERE user_id = ?1 AND source_type = 'email' AND source_id = ?2
                 ORDER BY created_at ASC",
            )?;
            let rows = stmt.query_map(params![uid_act, eid_act], |r| {
                let kind_s: String = r.get(1)?;
                let prio_s: String = r.get(5)?;
                let status_s: String = r.get(6)?;
                Ok(EmailActionSummaryDto {
                    id: r.get(0)?,
                    kind: ActionKind::from_str(&kind_s).unwrap_or(ActionKind::Inbound),
                    title: r.get(2)?,
                    details: r.get(3)?,
                    assignee: r.get(4)?,
                    priority: Priority::from_str(&prio_s).unwrap_or(Priority::Medium),
                    status: ActionStatus::from_str(&status_s).unwrap_or(ActionStatus::Todo),
                    deadline_at: r.get(7)?,
                })
            })?;
            let mut list = Vec::new();
            for row in rows {
                list.push(row?);
            }
            Ok(list)
        })
        .await?;

    let thread = build_thread_messages_for_thread(&state, &user.id, &thread_id, force_load).await?;
    let ai_analysis = ai_analysis_json_str
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok());
    let labels = extract_labels(ai_analysis_json_str.as_deref());
    let to: Vec<EmailAddressDto> = serde_json::from_str(&to_json).unwrap_or_default();
    let cc: Vec<EmailAddressDto> = serde_json::from_str(&cc_json).unwrap_or_default();
    let bcc: Vec<EmailAddressDto> = serde_json::from_str(&bcc_json).unwrap_or_default();

    Ok(Json(EmailDetailDto {
        id,
        account_id,
        thread_id,
        folder_name,
        provider_message_id,
        internet_message_id,
        from_address,
        from_name,
        sender_contact_id,
        sender_policy: sender_policy_str
            .as_deref()
            .and_then(|s| ContactPolicy::from_str(s).ok()),
        to,
        cc,
        bcc,
        reply_to,
        list_unsubscribe,
        subject,
        snippet,
        body_plain,
        body_text_clean,
        body_html_sanitized,
        body_html_adapted,
        has_remote_images,
        allow_remote_images_for_sender: allow_remote_sender,
        is_read,
        is_starred,
        is_archived,
        is_trashed,
        is_sent_by_me,
        received_at,
        classification: class_str.as_deref().and_then(|s| Classification::from_str(s).ok()),
        priority: prio_str.as_deref().and_then(|s| Priority::from_str(s).ok()),
        sentiment: sent_str.as_deref().and_then(|s| Sentiment::from_str(s).ok()),
        ai_summary,
        ai_analysis,
        draft_reply,
        analysis_status,
        analysis_error,
        has_attachments,
        labels,
        attachments,
        actions,
        thread,
        created_at,
    }))
}

async fn sync_remote_flag_if_enabled(
    state: &AppState,
    user_id: &str,
    account_id: &str,
    op: FlagSyncOp,
) {
    let Ok(acct) = state.pipeline.load_account_for_user(user_id, account_id).await else {
        return;
    };
    if !acct.two_way_sync {
        return;
    }
    if let Ok(conn) = state.pipeline.build_connector_from_row(&acct) {
        if let Err(e) = conn.sync_flags(&op).await {
            tracing::warn!(account_id = %account_id, error = %e, "Two-way sync_flags failed");
        }
    }
}

async fn mark_email_read(
    user: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<MarkReadRequest>,
) -> AppResult<Json<MarkReadResponse>> {
    if !user.role.can_write() {
        return Err(AppError::Forbidden("Write permission required".to_string()));
    }
    let uid = user.id.clone();
    let eid = id.clone();
    let is_read = req.is_read;

    let meta = state
        .db
        .call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let found: Option<(String, String, String, String)> = tx
                .query_row(
                    "SELECT account_id, thread_id, provider_message_id, folder_name
                     FROM emails WHERE id = ?1 AND user_id = ?2 AND is_trashed = 0",
                    params![eid, uid],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .optional()?;
            let Some((aid, tid, pmid, folder)) = found else {
                return Ok(None);
            };
            tx.execute(
                "UPDATE emails SET is_read = ?1 WHERE id = ?2 AND user_id = ?3 AND is_trashed = 0",
                params![if is_read { 1 } else { 0 }, eid, uid],
            )?;
            recompute_thread_stats(&tx, &tid)?;
            tx.commit()?;
            Ok(Some((aid, pmid, folder)))
        })
        .await?;

    let Some((account_id, provider_message_id, folder_name)) = meta else {
        return Err(AppError::NotFound("Email not found".to_string()));
    };

    sync_remote_flag_if_enabled(
        &state,
        &user.id,
        &account_id,
        FlagSyncOp {
            provider_message_id,
            folder_name,
            mark_read: Some(is_read),
            mark_starred: None,
            archive: false,
            trash: false,
        },
    )
    .await;

    Ok(Json(MarkReadResponse {
        success: true,
        is_read,
    }))
}

async fn update_local_draft(
    user: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<UpdateLocalDraftRequest>,
) -> AppResult<Json<UpdateLocalDraftResponse>> {
    if !user.role.can_write() {
        return Err(AppError::Forbidden("Write permission required".to_string()));
    }
    if req.body_markdown.chars().count() > 50_000 {
        return Err(AppError::BadRequest(
            "Draft body cannot exceed 50000 characters".to_string(),
        ));
    }

    let has_draft = !req.body_markdown.trim().is_empty();
    let stored: Option<String> = if has_draft {
        Some(req.body_markdown)
    } else {
        None
    };
    let uid = user.id.clone();
    let eid = id.clone();

    let updated = state
        .db
        .call(move |conn| {
            crate::services::email::sync_draft_reply_across_thread(
                conn,
                &uid,
                &eid,
                stored.as_deref(),
            )
            .map_err(Into::into)
        })
        .await?;

    if updated == 0 {
        return Err(AppError::NotFound("Email not found".to_string()));
    }

    Ok(Json(UpdateLocalDraftResponse {
        saved: true,
        has_draft,
    }))
}

async fn archive_email(
    user: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
    body: Option<Json<ArchiveEmailRequest>>,
) -> AppResult<Json<ArchiveEmailResponse>> {
    if !user.role.can_write() {
        return Err(AppError::Forbidden("Write permission required".to_string()));
    }
    let archived = body.and_then(|b| b.0.archived).unwrap_or(true);
    let uid = user.id.clone();
    let eid = id.clone();

    let meta = state
        .db
        .call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let found: Option<(String, String, String, String)> = tx
                .query_row(
                    "SELECT account_id, thread_id, provider_message_id, folder_name
                     FROM emails WHERE id = ?1 AND user_id = ?2 AND is_trashed = 0",
                    params![eid, uid],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .optional()?;
            let Some((aid, tid, pmid, folder)) = found else {
                return Ok(None);
            };
            tx.execute(
                "UPDATE emails SET is_archived = ?1 WHERE id = ?2 AND user_id = ?3 AND is_trashed = 0",
                params![if archived { 1 } else { 0 }, eid, uid],
            )?;
            recompute_thread_stats(&tx, &tid)?;
            tx.commit()?;
            Ok(Some((aid, pmid, folder)))
        })
        .await?;

    let Some((account_id, provider_message_id, folder_name)) = meta else {
        return Err(AppError::NotFound("Email not found".to_string()));
    };

    if archived {
        sync_remote_flag_if_enabled(
            &state,
            &user.id,
            &account_id,
            FlagSyncOp {
                provider_message_id,
                folder_name,
                mark_read: None,
                mark_starred: None,
                archive: true,
                trash: false,
            },
        )
        .await;
    }

    Ok(Json(ArchiveEmailResponse {
        success: true,
        is_archived: archived,
    }))
}

async fn delete_email(
    user: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<Json<Value>> {
    if !user.role.can_write() {
        return Err(AppError::Forbidden("Write permission required".to_string()));
    }
    let uid = user.id.clone();
    let eid = id.clone();

    let meta = state
        .db
        .call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let found: Option<(String, String, String, String)> = tx
                .query_row(
                    "SELECT account_id, thread_id, provider_message_id, folder_name
                     FROM emails WHERE id = ?1 AND user_id = ?2",
                    params![eid, uid],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .optional()?;
            let Some((aid, tid, pmid, folder)) = found else {
                return Ok(None);
            };
            relink_or_cleanup_attachment_rag_on_removal(
                &tx,
                &uid,
                std::slice::from_ref(&eid),
                true,
            )?;
            tx.execute(
                "UPDATE emails SET is_trashed = 1 WHERE id = ?1 AND user_id = ?2",
                params![eid, uid],
            )?;
            tx.execute(
                "DELETE FROM action_items WHERE source_type = 'email' AND source_id = ?1 AND user_id = ?2 AND status != 'done'",
                params![eid, uid],
            )?;
            recompute_thread_stats(&tx, &tid)?;
            tx.commit()?;
            Ok(Some((aid, pmid, folder)))
        })
        .await?;

    let Some((account_id, provider_message_id, folder_name)) = meta else {
        return Err(AppError::NotFound("Email not found".to_string()));
    };

    sync_remote_flag_if_enabled(
        &state,
        &user.id,
        &account_id,
        FlagSyncOp {
            provider_message_id,
            folder_name,
            mark_read: None,
            mark_starred: None,
            archive: false,
            trash: true,
        },
    )
    .await;

    Ok(Json(json!({ "success": true })))
}

async fn bulk_emails(
    user: AuthUser,
    State(state): State<AppState>,
    Json(req): Json<BulkEmailActionRequest>,
) -> AppResult<Json<BulkActionResponse>> {
    if !user.role.can_write() {
        return Err(AppError::Forbidden("Write permission required".to_string()));
    }
    let action = req.action.trim().to_ascii_lowercase();
    if !matches!(
        action.as_str(),
        "read" | "unread" | "archive" | "unarchive" | "delete"
    ) {
        return Err(AppError::BadRequest(format!(
            "Invalid bulk action: '{}'",
            req.action
        )));
    }
    if req.ids.is_empty() {
        return Ok(Json(BulkActionResponse {
            success: true,
            updated: 0,
            count: 0,
        }));
    }

    let uid = user.id.clone();
    let mut seen_ids = HashSet::new();
    let ids: Vec<String> = req
        .ids
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && seen_ids.insert(s.clone()))
        .collect();
    let act = action.clone();
    let (updated, ops) = state
        .db
        .call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let mut affected_threads = HashSet::new();
            let mut existing_rows: Vec<(String, String, String, String)> = Vec::new();

            // Batch-fetch matching email rows via chunked IN (...) queries (SYN-015)
            for chunk in ids.chunks(400) {
                let ph = (0..chunk.len())
                    .map(|i| format!("?{}", i + 2))
                    .collect::<Vec<_>>()
                    .join(", ");
                let sql = format!(
                    "SELECT id, account_id, thread_id, provider_message_id, folder_name
                     FROM emails WHERE user_id = ?1 AND is_trashed = 0 AND id IN ({ph})"
                );
                let mut bind: Vec<SqlValue> = Vec::with_capacity(chunk.len() + 1);
                bind.push(SqlValue::Text(uid.clone()));
                for eid in chunk {
                    bind.push(SqlValue::Text(eid.clone()));
                }
                let mut stmt = tx.prepare(&sql)?;
                let rows = stmt.query_map(rusqlite::params_from_iter(bind.iter()), |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                    ))
                })?;
                for r in rows {
                    let (eid, aid, tid, pmid, folder) = r?;
                    affected_threads.insert(tid);
                    existing_rows.push((eid, aid, pmid, folder));
                }
            }

            if existing_rows.is_empty() {
                tx.commit()?;
                return Ok((0usize, Vec::new()));
            }

            let matched_ids: Vec<String> = existing_rows.iter().map(|r| r.0.clone()).collect();
            if act == "delete" {
                relink_or_cleanup_attachment_rag_on_removal(&tx, &uid, &matched_ids, true)?;
            }

            let mut count = 0usize;
            for chunk in matched_ids.chunks(400) {
                let ph = (0..chunk.len())
                    .map(|i| format!("?{}", i + 2))
                    .collect::<Vec<_>>()
                    .join(", ");
                let mut bind: Vec<SqlValue> = Vec::with_capacity(chunk.len() + 1);
                bind.push(SqlValue::Text(uid.clone()));
                for eid in chunk {
                    bind.push(SqlValue::Text(eid.clone()));
                }
                let update_sql = match act.as_str() {
                    "delete" => format!(
                        "UPDATE emails SET is_trashed = 1 WHERE user_id = ?1 AND id IN ({ph})"
                    ),
                    "read" => format!(
                        "UPDATE emails SET is_read = 1 WHERE user_id = ?1 AND id IN ({ph})"
                    ),
                    "unread" => format!(
                        "UPDATE emails SET is_read = 0 WHERE user_id = ?1 AND id IN ({ph})"
                    ),
                    "archive" => format!(
                        "UPDATE emails SET is_archived = 1 WHERE user_id = ?1 AND id IN ({ph})"
                    ),
                    "unarchive" => format!(
                        "UPDATE emails SET is_archived = 0 WHERE user_id = ?1 AND id IN ({ph})"
                    ),
                    _ => continue,
                };
                count += tx.execute(&update_sql, rusqlite::params_from_iter(bind.iter()))?;
                if act == "delete" {
                    let del_act_sql = format!(
                        "DELETE FROM action_items
                         WHERE source_type = 'email' AND user_id = ?1 AND status != 'done' AND source_id IN ({ph})"
                    );
                    tx.execute(&del_act_sql, rusqlite::params_from_iter(bind.iter()))?;
                }
            }

            for tid in affected_threads {
                recompute_thread_stats(&tx, &tid)?;
            }
            tx.commit()?;
            let sync_ops: Vec<(String, String, String)> = existing_rows
                .into_iter()
                .map(|(_eid, aid, pmid, folder)| (aid, pmid, folder))
                .collect();
            Ok((count, sync_ops))
        })
        .await?;

    // Dispatch remote two-way flag sync asynchronously, grouped by account_id so each account
    // loads/decrypts credentials and constructs a single connector once (SYN-015).
    if matches!(action.as_str(), "read" | "unread" | "archive" | "delete") && !ops.is_empty() {
        let mut by_account: HashMap<String, Vec<FlagSyncOp>> = HashMap::new();
        for (aid, pmid, folder) in ops {
            let op = match action.as_str() {
                "read" => FlagSyncOp {
                    provider_message_id: pmid,
                    folder_name: folder,
                    mark_read: Some(true),
                    mark_starred: None,
                    archive: false,
                    trash: false,
                },
                "unread" => FlagSyncOp {
                    provider_message_id: pmid,
                    folder_name: folder,
                    mark_read: Some(false),
                    mark_starred: None,
                    archive: false,
                    trash: false,
                },
                "archive" => FlagSyncOp {
                    provider_message_id: pmid,
                    folder_name: folder,
                    mark_read: None,
                    mark_starred: None,
                    archive: true,
                    trash: false,
                },
                "delete" => FlagSyncOp {
                    provider_message_id: pmid,
                    folder_name: folder,
                    mark_read: None,
                    mark_starred: None,
                    archive: false,
                    trash: true,
                },
                _ => continue,
            };
            by_account.entry(aid).or_default().push(op);
        }
        let state_bg = state.clone();
        let uid_bg = user.id.clone();
        tokio::spawn(async move {
            for (aid, acct_ops) in by_account {
                let Ok(acct) = state_bg.pipeline.load_account_for_user(&uid_bg, &aid).await else {
                    continue;
                };
                if !acct.two_way_sync {
                    continue;
                }
                let Ok(connector) = state_bg.pipeline.build_connector_from_row(&acct) else {
                    continue;
                };
                for op in acct_ops {
                    if let Err(e) = connector.sync_flags(&op).await {
                        tracing::warn!(account_id = %aid, error = %e, "Background bulk sync_flags failed");
                    }
                }
            }
        });
    }

    Ok(Json(BulkActionResponse {
        success: true,
        updated,
        count: updated,
    }))
}

async fn requeue_pending(
    user: AuthUser,
    State(state): State<AppState>,
) -> AppResult<Json<RequeueResponseDto>> {
    if !user.role.can_write() {
        return Err(AppError::Forbidden("Write permission required".to_string()));
    }
    let res = state.pipeline.requeue_pending(&user.id).await?;
    Ok(Json(res))
}

async fn reindex_emails(
    AdminOnly(admin): AdminOnly,
    State(state): State<AppState>,
    body: Option<Json<ReindexRequest>>,
) -> AppResult<Json<ReindexResponseDto>> {
    let req = body.map(|b| b.0).unwrap_or_default();
    let mode = req
        .mode
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("full")
        .to_ascii_lowercase();

    let res = match mode.as_str() {
        "rag" => {
            state
                .pipeline
                .reindex_rag_atomic(&admin.id, req.account_id.as_deref())
                .await?
        }
        "full" => state.pipeline.reindex_user_data(&admin.id).await?,
        other => {
            return Err(AppError::BadRequest(format!(
                "Unsupported reindex mode '{other}'; expected 'full' or 'rag'"
            )));
        }
    };
    Ok(Json(res))
}

async fn reindex_emails_rag(
    AdminOnly(admin): AdminOnly,
    State(state): State<AppState>,
    body: Option<Json<ReindexRequest>>,
) -> AppResult<Json<ReindexResponseDto>> {
    let req = body.map(|b| b.0).unwrap_or_default();
    let res = state
        .pipeline
        .reindex_rag_atomic(&admin.id, req.account_id.as_deref())
        .await?;
    Ok(Json(res))
}

fn build_attachment_disposition(filename: &str) -> HeaderValue {
    let clean = sanitize_zip_entry_name(filename).replace('"', "'");
    HeaderValue::from_str(&format!("attachment; filename=\"{clean}\""))
        .unwrap_or_else(|_| HeaderValue::from_static("attachment; filename=\"attachment.bin\""))
}

async fn download_single_attachment(
    user: AuthUser,
    State(state): State<AppState>,
    Path((email_id, attachment_id)): Path<(String, String)>,
) -> Result<Response, AppError> {
    let uid = user.id.clone();
    let eid = email_id.clone();
    let aid = attachment_id.clone();

    #[allow(clippy::type_complexity)]
    let row: Option<(
        String,
        Option<String>,
        Option<String>,
        String,
        String,
        String,
        String,
    )> = state
        .db
        .call(move |conn| {
            let email_exists: bool = conn
                .query_row(
                    "SELECT COUNT(*) FROM emails WHERE id = ?1 AND user_id = ?2 AND is_trashed = 0",
                    params![eid, uid],
                    |r| r.get::<_, i64>(0),
                )
                .map(|c| c > 0)?;
            if !email_exists {
                return Ok(None);
            }

            conn.query_row(
                "SELECT ea.id, cb.storage_key, ea.provider_attachment_id,
                        ea.original_filename, ea.mime_type, e.account_id, e.provider_message_id
                 FROM email_attachments ea
                 JOIN emails e ON e.id = ea.email_id
                 LEFT JOIN cas_blobs cb ON cb.sha256 = ea.sha256
                 WHERE ea.email_id = ?1
                   AND ea.user_id = ?2
                   AND e.user_id = ?2
                   AND e.is_trashed = 0
                   AND ea.superseded_by_id IS NULL
                   AND (ea.id = ?3 OR ea.provider_attachment_id = ?3 OR ea.sha256 = ?3)
                 LIMIT 1",
                params![eid, uid, aid],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                    ))
                },
            )
            .optional()
            .map_err(Into::into)
        })
        .await?;

    let (ea_id, storage_key_opt, provider_att_id, mut filename, mut mime_type, account_id, provider_msg_id) =
        row.ok_or_else(|| AppError::NotFound("Email or attachment not found".to_string()))?;

    let mut streamed_opt = None;
    if let Some(ref key) = storage_key_opt {
        if let Ok((stream, len)) = state.storage.open_stream(key).await {
            streamed_opt = Some((Body::from_stream(stream), len));
        }
    }

    let (body, byte_len) = if let Some(streamed) = streamed_opt {
        streamed
    } else if let Some(paid) = provider_att_id {
        let acct = state
            .pipeline
            .load_account_for_user(&user.id, &account_id)
            .await?;
        let connector = state.pipeline.build_connector_from_row(&acct)?;
        let fetched = connector.fetch_attachment(&provider_msg_id, &paid).await?;
        if !fetched.filename.is_empty() && filename.is_empty() {
            filename = fetched.filename.clone();
        }
        if !fetched.mime_type.is_empty() && mime_type == "application/octet-stream" {
            mime_type = fetched.mime_type.clone();
        }
        let ext = std::path::Path::new(&filename)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("bin");
        let blob = state
            .storage
            .put_bytes(&fetched.bytes, ext)
            .await
            .map_err(|e| AppError::Internal(format!("CAS store failed: {e}")))?;
        let mime_use = if mime_type.is_empty() {
            ParserService::guess_mime_type(&filename)
        } else {
            mime_type.clone()
        };
        let _ = ensure_cas_blob_row(&state.db, &blob, &mime_use, None, "pending").await;
        let new_sha = blob.sha256.clone();
        let new_size = blob.byte_size as i64;
        let new_mime = mime_use.clone();
        let uid_u = user.id.clone();
        let _ = state
            .db
            .call(move |conn| {
                conn.execute(
                    "UPDATE email_attachments SET sha256 = ?1, byte_size = ?2, mime_type = ?3 WHERE id = ?4 AND user_id = ?5",
                    params![new_sha, new_size, new_mime, ea_id, uid_u],
                )?;
                Ok(())
            })
            .await;
        let len = fetched.bytes.len() as u64;
        (Body::from(fetched.bytes), len)
    } else {
        return Err(AppError::NotFound(
            "Attachment blob missing from CAS storage".to_string(),
        ));
    };

    let mut resp = Response::new(body);
    *resp.status_mut() = StatusCode::OK;
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(&mime_type)
            .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream")),
    );
    if let Ok(len_val) = HeaderValue::from_str(&byte_len.to_string()) {
        resp.headers_mut().insert(header::CONTENT_LENGTH, len_val);
    }
    resp.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    resp.headers_mut().insert(
        header::CONTENT_DISPOSITION,
        build_attachment_disposition(&filename),
    );
    Ok(resp)
}

async fn download_all_attachments(
    user: AuthUser,
    State(state): State<AppState>,
    Path(email_id): Path<String>,
) -> Result<Response, AppError> {
    let uid = user.id.clone();
    let eid = email_id.clone();

    let (subject_opt, entries): (Option<String>, Vec<ZipBlobEntry>) = state
        .db
        .call(move |conn| {
            let subj: Option<String> = conn
                .query_row(
                    "SELECT subject FROM emails WHERE id = ?1 AND user_id = ?2 AND is_trashed = 0",
                    params![eid, uid],
                    |r| r.get(0),
                )
                .optional()?;
            if subj.is_none() {
                return Ok((None, Vec::new()));
            }

            let mut stmt = conn.prepare(
                "SELECT cb.storage_key, ea.original_filename
                 FROM email_attachments ea
                 JOIN cas_blobs cb ON cb.sha256 = ea.sha256
                 WHERE ea.email_id = ?1
                   AND ea.user_id = ?2
                   AND ea.superseded_by_id IS NULL
                 ORDER BY ea.created_at ASC",
            )?;
            let rows = stmt.query_map(params![eid, uid], |r| {
                Ok(ZipBlobEntry {
                    storage_key: r.get(0)?,
                    filename: r.get(1)?,
                })
            })?;
            let mut list = Vec::new();
            for row in rows {
                list.push(row?);
            }
            Ok((subj, list))
        })
        .await?;

    let Some(subject) = subject_opt else {
        return Err(AppError::NotFound("Email not found".to_string()));
    };
    if entries.is_empty() {
        return Err(AppError::NotFound(
            "No attachments found for this email".to_string(),
        ));
    }

    let stream = state
        .storage
        .stream_zip(entries)
        .await
        .map_err(|e| AppError::NotFound(format!("Failed preparing attachment archive: {e}")))?;

    let safe_subj = sanitize_zip_entry_name(if subject.trim().is_empty() {
        "email"
    } else {
        subject.trim()
    });
    let zip_name = format!("{safe_subj}_attachments.zip");

    let mut resp = Response::new(Body::from_stream(stream));
    *resp.status_mut() = StatusCode::OK;
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/zip"),
    );
    resp.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    resp.headers_mut().insert(
        header::CONTENT_DISPOSITION,
        build_attachment_disposition(&zip_name),
    );
    Ok(resp)
}
