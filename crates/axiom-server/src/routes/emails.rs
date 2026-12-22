use crate::error::{AppError, AppResult};
use crate::middleware::auth::{AdminOnly, AuthUser};
use crate::services::email::{cmp_email_timestamps_asc, cmp_email_timestamps_desc, FlagSyncOp};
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
use rusqlite::{params, OptionalExtension, TransactionBehavior};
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

    let (items, oldest_email_at) = state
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

            let mut stmt = conn.prepare(
                "SELECT id, account_id, thread_id, folder_name, from_address, from_name,
                        to_json, subject, snippet, body_plain, is_read, is_starred,
                        is_archived, is_trashed, is_sent_by_me, received_at,
                        classification, priority, sentiment, ai_summary, ai_analysis_json,
                        analysis_status, has_attachments, created_at,
                        (length(trim(COALESCE(draft_reply, ''))) > 0) AS has_draft
                 FROM emails
                 WHERE user_id = ?1 AND is_trashed = 0
                 ORDER BY received_at DESC",
            )?;
            let rows = stmt.query_map(params![uid], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, String>(7)?,
                    r.get::<_, String>(8)?,
                    r.get::<_, String>(9)?,
                    r.get::<_, i64>(10)? != 0,
                    r.get::<_, i64>(11)? != 0,
                    r.get::<_, i64>(12)? != 0,
                    r.get::<_, i64>(13)? != 0,
                    r.get::<_, i64>(14)? != 0,
                    r.get::<_, String>(15)?,
                    r.get::<_, Option<String>>(16)?,
                    r.get::<_, Option<String>>(17)?,
                    r.get::<_, Option<String>>(18)?,
                    r.get::<_, Option<String>>(19)?,
                    r.get::<_, Option<String>>(20)?,
                    r.get::<_, String>(21)?,
                    r.get::<_, i64>(22)? != 0,
                    r.get::<_, String>(23)?,
                    r.get::<_, i64>(24)? != 0,
                ))
            })?;

            let mut filtered = Vec::new();
            for row in rows {
                let (
                    id,
                    account_id,
                    thread_id,
                    folder_name,
                    from_address,
                    from_name,
                    to_json,
                    subject,
                    snippet,
                    body_plain,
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
                    ai_analysis_json,
                    analysis_status,
                    has_attachments,
                    created_at,
                    has_draft,
                ) = row?;

                if let Some(ref af) = account_filter {
                    if &account_id != af {
                        continue;
                    }
                }
                if let Some(ref cf) = class_filter {
                    if class_str.as_deref() != Some(cf.as_str()) {
                        continue;
                    }
                }
                if let Some(ref pf) = prio_filter {
                    if prio_str.as_deref() != Some(pf.as_str()) {
                        continue;
                    }
                }
                if let Some(r_flag) = is_read_filter {
                    if is_read != r_flag {
                        continue;
                    }
                }
                if let Some(a_flag) = is_archived_filter {
                    if is_archived != a_flag {
                        continue;
                    }
                }
                if let Some(s_flag) = is_starred_filter {
                    if is_starred != s_flag {
                        continue;
                    }
                }
                if exclude_sent
                    && (is_sent_by_me
                        || folder_name.eq_ignore_ascii_case("Sent")
                        || folder_name.eq_ignore_ascii_case("SentItems")
                        || folder_name.eq_ignore_ascii_case("Sent Items")
                        || folder_name.eq_ignore_ascii_case("Drafts"))
                {
                    continue;
                }
                if let Some(ref ff) = folder_filter {
                    let matches_folder = if ff.eq_ignore_ascii_case("Drafts") {
                        folder_name.eq_ignore_ascii_case("Drafts") || has_draft
                    } else if ff.eq_ignore_ascii_case("Sent") {
                        folder_name.eq_ignore_ascii_case("Sent")
                            || folder_name.eq_ignore_ascii_case("SentItems")
                            || folder_name.eq_ignore_ascii_case("Sent Items")
                            || is_sent_by_me
                    } else {
                        folder_name.eq_ignore_ascii_case(ff)
                    };
                    if !matches_folder {
                        continue;
                    }
                }
                if let Some(ref ce) = contact_filter {
                    if !from_address.eq_ignore_ascii_case(ce) {
                        continue;
                    }
                }
                if let Some(ref needle) = search_folded {
                    let matched = fold_for_search(&subject).contains(needle)
                        || fold_for_search(&from_address).contains(needle)
                        || fold_for_search(&from_name).contains(needle)
                        || fold_for_search(&snippet).contains(needle)
                        || fold_for_search(&body_plain).contains(needle);
                    if !matched {
                        continue;
                    }
                }

                let labels = extract_labels(ai_analysis_json.as_deref());
                filtered.push(EmailListItemDto {
                    id,
                    account_id,
                    thread_id,
                    folder_name,
                    from_address,
                    from_name,
                    to: serde_json::from_str(&to_json).unwrap_or_default(),
                    subject,
                    snippet,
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
                    analysis_status,
                    has_attachments,
                    has_draft,
                    labels,
                    created_at,
                });
            }
            Ok((filtered, oldest))
        })
        .await?;

    let mut sorted = items;
    match sort_mode.as_str() {
        "unread" => {
            sorted.sort_by(|a, b| {
                a.is_read
                    .cmp(&b.is_read)
                    .then_with(|| cmp_email_timestamps_desc(&a.received_at, &b.received_at))
            });
        }
        "smart" => {
            sorted.sort_by(|a, b| {
                a.is_read
                    .cmp(&b.is_read)
                    .then_with(|| {
                        let ra = a.priority.unwrap_or_default().score() as i32;
                        let rb = b.priority.unwrap_or_default().score() as i32;
                        rb.cmp(&ra)
                    })
                    .then_with(|| cmp_email_timestamps_desc(&a.received_at, &b.received_at))
            });
        }
        "oldest" => {
            sorted.sort_by(|a, b| cmp_email_timestamps_asc(&a.received_at, &b.received_at));
        }
        _ => {
            sorted.sort_by(|a, b| cmp_email_timestamps_desc(&a.received_at, &b.received_at));
        }
    }

    let total = sorted.len() as i64;
    let emails = sorted.into_iter().skip(offset).take(limit).collect();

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
    let uid = user_id.to_string();
    let eid = email_id.to_string();
    state
        .db
        .call(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT ea.id, ea.email_id, ea.sha256, ea.original_filename, ea.mime_type,
                        ea.byte_size, ea.content_id, ea.is_inline, cb.ocr_status,
                        COALESCE(uco.edited_text, cb.extracted_text), ea.ai_summary
                 FROM email_attachments ea
                 LEFT JOIN cas_blobs cb ON cb.sha256 = ea.sha256
                 LEFT JOIN user_cas_overlays uco ON uco.sha256 = ea.sha256 AND uco.user_id = ea.user_id
                 WHERE ea.email_id = ?1 AND ea.user_id = ?2 AND ea.superseded_by_id IS NULL
                 ORDER BY ea.created_at ASC",
            )?;
            let rows = stmt.query_map(params![eid, uid], |r| {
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
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
        .await
        .map_err(Into::into)
}

fn render_email_html_variants(
    state: &AppState,
    raw_sanitized: Option<&str>,
    attachments: &[EmailAttachmentSummaryDto],
    allow_remote: bool,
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
    let crypto = state.crypto.clone();
    let refresher = move |cid: &str| -> Option<String> {
        let key = cid
            .trim()
            .trim_start_matches('<')
            .trim_end_matches('>')
            .to_ascii_lowercase();
        let sha = cid_to_sha.get(&key)?;
        let exp = Utc::now().timestamp() + 3600;
        let sig = crypto.sign_media_token(sha, exp);
        Some(format!(
            "/api/attachments/download?sha256={sha}&exp={exp}&sig={sig}&inline=1"
        ))
    };

    let light_or_unblocked =
        html_email::render_html_for_view(sanitized, allow_remote, false, Some(&refresher));
    let adapted_dark =
        html_email::render_html_for_view(sanitized, allow_remote, true, Some(&refresher));

    (Some(light_or_unblocked), Some(adapted_dark))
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
            let mut stmt = conn.prepare(
                "SELECT e.id, e.thread_id, e.account_id, e.from_address, e.from_name,
                        e.to_json, e.cc_json, e.subject, e.snippet, e.body_plain,
                        e.body_html_sanitized, e.has_remote_images, e.is_read, e.is_sent_by_me,
                        e.received_at, e.classification, e.priority, e.ai_summary,
                        COALESCE((SELECT c.allow_remote_images FROM contacts c WHERE c.user_id = e.user_id AND lower(c.email_address) = lower(e.from_address) LIMIT 1), 0)
                 FROM emails e
                 WHERE e.thread_id = ?1 AND e.user_id = ?2 AND e.is_trashed = 0
                 ORDER BY e.received_at ASC",
            )?;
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

    let mut out = Vec::with_capacity(rows.len());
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
        let atts = load_attachments_for_email(state, user_id, &id).await?;
        let allow_remote = allow_remote_sender || force_load_remote;
        let (body_html_sanitized, body_html_adapted) =
            render_email_html_variants(state, raw_html.as_deref(), &atts, allow_remote);
        let body_text_clean = if body_plain.trim().is_empty() {
            body_html_sanitized
                .as_deref()
                .map(html_email::html_to_clean_text)
                .unwrap_or_default()
        } else {
            body_plain.clone()
        };

        out.push(ThreadMessageSummaryDto {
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
            classification: class_str.as_deref().and_then(|s| Classification::from_str(s).ok()),
            priority: prio_str.as_deref().and_then(|s| Priority::from_str(s).ok()),
            ai_summary,
            attachments: atts,
        });
    }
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

    let attachments = load_attachments_for_email(&state, &user.id, &id).await?;
    let force_load = q.load_remote_images.unwrap_or(false);
    let allow_remote = allow_remote_sender || force_load;
    let _theme_hint = q.theme.as_deref();

    let (body_html_sanitized, body_html_adapted) =
        render_email_html_variants(&state, raw_html_sanitized.as_deref(), &attachments, allow_remote);

    let body_text_clean = if body_plain.trim().is_empty() {
        body_html_sanitized
            .as_deref()
            .map(html_email::html_to_clean_text)
            .unwrap_or_default()
    } else {
        body_plain.clone()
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
            let rows = conn.execute(
                "UPDATE emails SET draft_reply = ?1 WHERE id = ?2 AND user_id = ?3 AND is_trashed = 0",
                params![stored, eid, uid],
            )?;
            Ok(rows)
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
            let mut sync_ops = Vec::new();
            let mut count = 0usize;

            if act == "delete" {
                let mut existing_rows: Vec<(String, String, String, String, String)> = Vec::new();
                for eid in &ids {
                    let row: Option<(String, String, String, String)> = tx
                        .query_row(
                            "SELECT account_id, thread_id, provider_message_id, folder_name
                             FROM emails WHERE id = ?1 AND user_id = ?2 AND is_trashed = 0",
                            params![eid, uid],
                            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                        )
                        .optional()?;
                    if let Some((aid, tid, pmid, folder)) = row {
                        affected_threads.insert(tid.clone());
                        existing_rows.push((eid.clone(), aid, tid, pmid, folder));
                    }
                }
                let delete_ids: Vec<String> = existing_rows.iter().map(|r| r.0.clone()).collect();
                if !delete_ids.is_empty() {
                    relink_or_cleanup_attachment_rag_on_removal(&tx, &uid, &delete_ids, true)?;
                }
                for (eid, aid, _tid, pmid, folder) in existing_rows {
                    let changes = tx.execute(
                        "UPDATE emails SET is_trashed = 1 WHERE id = ?1 AND user_id = ?2",
                        params![eid, uid],
                    )?;
                    if changes > 0 {
                        tx.execute(
                            "DELETE FROM action_items WHERE source_type = 'email' AND source_id = ?1 AND user_id = ?2 AND status != 'done'",
                            params![eid, uid],
                        )?;
                        count += 1;
                        sync_ops.push((aid, pmid, folder));
                    }
                }
            } else {
                for eid in ids {
                    let row: Option<(String, String, String, String)> = tx
                        .query_row(
                            "SELECT account_id, thread_id, provider_message_id, folder_name
                             FROM emails WHERE id = ?1 AND user_id = ?2 AND is_trashed = 0",
                            params![eid, uid],
                            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                        )
                        .optional()?;
                    let Some((aid, tid, pmid, folder)) = row else {
                        continue;
                    };
                    affected_threads.insert(tid);
                    let changes = match act.as_str() {
                        "read" => tx.execute(
                            "UPDATE emails SET is_read = 1 WHERE id = ?1 AND user_id = ?2",
                            params![eid, uid],
                        )?,
                        "unread" => tx.execute(
                            "UPDATE emails SET is_read = 0 WHERE id = ?1 AND user_id = ?2",
                            params![eid, uid],
                        )?,
                        "archive" => tx.execute(
                            "UPDATE emails SET is_archived = 1 WHERE id = ?1 AND user_id = ?2",
                            params![eid, uid],
                        )?,
                        "unarchive" => tx.execute(
                            "UPDATE emails SET is_archived = 0 WHERE id = ?1 AND user_id = ?2",
                            params![eid, uid],
                        )?,
                        _ => 0,
                    };
                    if changes > 0 {
                        count += 1;
                        sync_ops.push((aid, pmid, folder));
                    }
                }
            }

            for tid in affected_threads {
                recompute_thread_stats(&tx, &tid)?;
            }
            tx.commit()?;
            Ok((count, sync_ops))
        })
        .await?;

    for (aid, pmid, folder) in ops {
        let op = match action.as_str() {
            "read" => Some(FlagSyncOp {
                provider_message_id: pmid,
                folder_name: folder,
                mark_read: Some(true),
                mark_starred: None,
                archive: false,
                trash: false,
            }),
            "unread" => Some(FlagSyncOp {
                provider_message_id: pmid,
                folder_name: folder,
                mark_read: Some(false),
                mark_starred: None,
                archive: false,
                trash: false,
            }),
            "archive" => Some(FlagSyncOp {
                provider_message_id: pmid,
                folder_name: folder,
                mark_read: None,
                mark_starred: None,
                archive: true,
                trash: false,
            }),
            "delete" => Some(FlagSyncOp {
                provider_message_id: pmid,
                folder_name: folder,
                mark_read: None,
                mark_starred: None,
                archive: false,
                trash: true,
            }),
            _ => None,
        };
        if let Some(flag_op) = op {
            sync_remote_flag_if_enabled(&state, &user.id, &aid, flag_op).await;
        }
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

    let mut bytes_opt = None;
    if let Some(ref key) = storage_key_opt {
        if let Ok(b) = state.storage.get_bytes(key).await {
            bytes_opt = Some(b);
        }
    }

    let bytes = if let Some(b) = bytes_opt {
        b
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
        fetched.bytes
    } else {
        return Err(AppError::NotFound(
            "Attachment blob missing from CAS storage".to_string(),
        ));
    };

    let mut resp = Response::new(Body::from(bytes));
    *resp.status_mut() = StatusCode::OK;
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(&mime_type)
            .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream")),
    );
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
