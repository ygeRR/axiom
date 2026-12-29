use crate::error::{AppError, AppResult};
use crate::middleware::auth::AuthUser;
use crate::routes::emails::build_thread_messages_for_thread;
use crate::services::email::{cmp_email_timestamps_asc, cmp_email_timestamps_desc, FlagSyncOp};
use crate::services::pipeline::recompute_thread_stats;
use crate::state::AppState;
use axum::extract::{Path, Query, State};
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use axiom_shared::{
    fold_for_search, ArchiveEmailRequest, ArchiveEmailResponse, Classification, MarkReadRequest,
    MarkReadResponse, Priority, ThreadDetailDto, ThreadListQuery, ThreadListResponseDto,
    ThreadSummaryDto,
};
use rusqlite::{params, OptionalExtension, TransactionBehavior};
use serde_json::json;
use std::str::FromStr;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", get(list_threads))
        .route("/{threadId}", get(get_thread))
        .route("/{threadId}/read", patch(mark_thread_read))
        .route("/{threadId}/archive", post(archive_thread))
}

async fn list_threads(
    user: AuthUser,
    State(state): State<AppState>,
    Query(q): Query<ThreadListQuery>,
) -> AppResult<Json<ThreadListResponseDto>> {
    let uid = user.id;
    let account_filter = q.account_id.filter(|s| !s.trim().is_empty());
    let folder_filter = q.folder_name.filter(|s| !s.trim().is_empty());
    let class_filter = q.classification.filter(|s| !s.trim().is_empty());
    let is_read_filter = q.is_read;
    let is_archived_filter = q.is_archived;
    let exclude_sent = q.exclude_sent.unwrap_or(false);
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

    let rows = state
        .db
        .call(move |conn| {
            let is_draft_e = crate::services::email::sql_is_drafts_folder_expr("e.folder_name");
            let is_draft_plain = crate::services::email::sql_is_drafts_folder_expr("folder_name");
            let threads_sql = format!(
                "SELECT t.id, t.account_id, t.subject, t.snippet, t.participant_summary_json,
                        t.message_count, t.unread_count, t.max_priority, t.latest_received_at,
                        t.is_archived,
                        EXISTS(
                            SELECT 1 FROM emails e
                            WHERE e.thread_id = t.id AND e.has_attachments = 1 AND e.is_trashed = 0
                        ) AS has_atts,
                        EXISTS(
                            SELECT 1 FROM emails e
                            WHERE e.thread_id = t.id AND e.is_trashed = 0
                              AND ({is_draft_e} OR length(trim(COALESCE(e.draft_reply, ''))) > 0)
                        ) AS has_draft
                 FROM email_threads t
                 WHERE t.user_id = ?1 AND t.message_count > 0
                 ORDER BY t.latest_received_at DESC"
            );
            let mut stmt = conn.prepare(&threads_sql)?;
            let raw_rows = stmt.query_map(params![uid], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, i64>(5)?,
                    r.get::<_, i64>(6)?,
                    r.get::<_, String>(7)?,
                    r.get::<_, String>(8)?,
                    r.get::<_, i64>(9)? != 0,
                    r.get::<_, i64>(10)? != 0,
                    r.get::<_, i64>(11)? != 0,
                ))
            })?;

            let mut list = Vec::new();
            for item in raw_rows {
                let (
                    id,
                    account_id,
                    subject,
                    snippet,
                    part_json,
                    message_count,
                    unread_count,
                    max_prio_str,
                    latest_received_at,
                    is_archived,
                    has_attachments,
                    has_draft,
                ) = item?;

                if let Some(ref af) = account_filter {
                    if &account_id != af {
                        continue;
                    }
                }
                if let Some(arch) = is_archived_filter {
                    if is_archived != arch {
                        continue;
                    }
                }
                if let Some(read_flag) = is_read_filter {
                    let thread_is_read = unread_count == 0;
                    if thread_is_read != read_flag {
                        continue;
                    }
                }
                if exclude_sent {
                    let inbound_sql = format!(
                        "SELECT EXISTS(
                            SELECT 1 FROM emails
                            WHERE thread_id = ?1 AND is_trashed = 0 AND is_sent_by_me = 0
                              AND lower(trim(COALESCE(folder_name, ''))) NOT IN ('sent', 'sentitems', 'sent items')
                              AND NOT {is_draft_plain}
                         )"
                    );
                    let has_inbound: bool = conn
                        .query_row(&inbound_sql, params![id], |r| r.get(0))
                        .unwrap_or(false);
                    if !has_inbound {
                        continue;
                    }
                }
                if let Some(ref ff) = folder_filter {
                    let has_folder: bool = if ff.eq_ignore_ascii_case("Drafts") {
                        has_draft
                    } else if ff.eq_ignore_ascii_case("Sent") {
                        conn.query_row(
                            "SELECT EXISTS(
                                SELECT 1 FROM emails
                                WHERE thread_id = ?1 AND is_trashed = 0
                                  AND (lower(folder_name) IN ('sent', 'sentitems', 'sent items') OR is_sent_by_me = 1)
                            )",
                            params![id],
                            |r| r.get(0),
                        )
                        .unwrap_or(false)
                    } else {
                        conn.query_row(
                            "SELECT EXISTS(SELECT 1 FROM emails WHERE thread_id = ?1 AND lower(folder_name) = lower(?2) AND is_trashed = 0)",
                            params![id, ff],
                            |r| r.get(0),
                        )
                        .unwrap_or(false)
                    };
                    if !has_folder {
                        continue;
                    }
                }
                if let Some(ref cf) = class_filter {
                    let has_class: bool = conn
                        .query_row(
                            "SELECT EXISTS(SELECT 1 FROM emails WHERE thread_id = ?1 AND classification = ?2 AND is_trashed = 0)",
                            params![id, cf],
                            |r| r.get(0),
                        )
                        .unwrap_or(false);
                    if !has_class {
                        continue;
                    }
                }

                let participants: Vec<String> = serde_json::from_str(&part_json).unwrap_or_default();
                if let Some(ref needle) = search_folded {
                    let match_subj = fold_for_search(&subject).contains(needle);
                    let match_snip = fold_for_search(&snippet).contains(needle);
                    let match_part = participants
                        .iter()
                        .any(|p| fold_for_search(p).contains(needle));
                    if !match_subj && !match_snip && !match_part {
                        continue;
                    }
                }

                let is_drafts_view = folder_filter
                    .as_deref()
                    .map(|f| f.eq_ignore_ascii_case("Drafts"))
                    .unwrap_or(false);
                let latest_non_draft: Option<(String, Option<String>)> = if is_drafts_view {
                    None
                } else {
                    let q = format!(
                        "SELECT id, classification
                         FROM emails
                         WHERE thread_id = ?1
                           AND is_trashed = 0
                           AND NOT {is_draft_plain}
                         ORDER BY received_at DESC
                         LIMIT 1"
                    );
                    conn.query_row(&q, params![id], |r| Ok((r.get(0)?, r.get(1)?)))
                        .optional()?
                };
                let latest_any: Option<(String, Option<String>)> = match latest_non_draft {
                    Some(found) => Some(found),
                    None => conn
                        .query_row(
                            "SELECT id, classification
                             FROM emails
                             WHERE thread_id = ?1 AND is_trashed = 0
                             ORDER BY received_at DESC
                             LIMIT 1",
                            params![id],
                            |r| Ok((r.get(0)?, r.get(1)?)),
                        )
                        .optional()?,
                };
                let latest_inbound: Option<(String, String, Option<String>)> = conn
                    .query_row(
                        "SELECT from_address, from_name, classification
                         FROM emails
                         WHERE thread_id = ?1
                           AND is_trashed = 0
                           AND is_sent_by_me = 0
                           AND lower(trim(COALESCE(folder_name, ''))) NOT IN ('drafts', 'taslaklar', '[gmail]/drafts', 'inbox.drafts', 'draft')
                         ORDER BY received_at DESC
                         LIMIT 1",
                        params![id],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .optional()?;
                let latest_email_id = latest_any.as_ref().map(|(eid, _)| eid.clone());
                let (latest_from_address, latest_from_name) = match latest_inbound.as_ref() {
                    Some((faddr, fname, _)) => (Some(faddr.clone()), Some(fname.clone())),
                    None => (None, None),
                };
                let latest_classification = latest_inbound
                    .and_then(|(_, _, cls_s)| cls_s)
                    .or_else(|| latest_any.and_then(|(_, cls_s)| cls_s))
                    .and_then(|s| Classification::from_str(&s).ok());

                list.push(ThreadSummaryDto {
                    id: id.clone(),
                    thread_id: id,
                    account_id,
                    subject,
                    snippet,
                    participants,
                    message_count,
                    unread_count,
                    has_unread: unread_count > 0,
                    has_attachments,
                    has_draft,
                    max_priority: Priority::from_str(&max_prio_str).unwrap_or(Priority::Medium),
                    latest_received_at: latest_received_at.clone(),
                    latest_date: latest_received_at,
                    is_archived,
                    latest_email_id,
                    latest_from_address,
                    latest_from_name,
                    latest_classification,
                });
            }
            Ok(list)
        })
        .await?;

    let mut sorted = rows;
    match sort_mode.as_str() {
        "unread" => {
            sorted.sort_by(|a, b| {
                b.has_unread
                    .cmp(&a.has_unread)
                    .then_with(|| {
                        cmp_email_timestamps_desc(&a.latest_received_at, &b.latest_received_at)
                    })
            });
        }
        "smart" => {
            sorted.sort_by(|a, b| {
                b.has_unread
                    .cmp(&a.has_unread)
                    .then_with(|| {
                        let ra = a.max_priority.score() as i32;
                        let rb = b.max_priority.score() as i32;
                        rb.cmp(&ra)
                    })
                    .then_with(|| {
                        cmp_email_timestamps_desc(&a.latest_received_at, &b.latest_received_at)
                    })
            });
        }
        "oldest" => {
            sorted.sort_by(|a, b| {
                cmp_email_timestamps_asc(&a.latest_received_at, &b.latest_received_at)
            });
        }
        _ => {
            sorted.sort_by(|a, b| {
                cmp_email_timestamps_desc(&a.latest_received_at, &b.latest_received_at)
            });
        }
    }

    let total = sorted.len() as i64;
    let threads = sorted.into_iter().skip(offset).take(limit).collect();

    Ok(Json(ThreadListResponseDto { threads, total }))
}

async fn get_thread(
    user: AuthUser,
    State(state): State<AppState>,
    Path(thread_id): Path<String>,
) -> AppResult<Json<ThreadDetailDto>> {
    let uid = user.id.clone();
    let tid = thread_id.clone();

    let header_opt = state
        .db
        .call(move |conn| {
            conn.query_row(
                "SELECT account_id, subject, participant_summary_json
                 FROM email_threads
                 WHERE id = ?1 AND user_id = ?2
                   AND EXISTS (
                       SELECT 1 FROM emails e
                       WHERE e.thread_id = email_threads.id AND e.user_id = email_threads.user_id AND e.is_trashed = 0
                   )",
                params![tid, uid],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()
            .map_err(Into::into)
        })
        .await?;

    let Some((account_id, subject, part_json)) = header_opt else {
        return Err(AppError::NotFound("Thread not found".to_string()));
    };

    let messages =
        build_thread_messages_for_thread(&state, &user.id, &thread_id, false).await?;
    let participants: Vec<String> = serde_json::from_str(&part_json).unwrap_or_default();
    let message_count = messages.len();

    Ok(Json(ThreadDetailDto {
        thread_id,
        account_id,
        subject,
        message_count,
        participants,
        messages,
    }))
}

async fn mark_thread_read(
    user: AuthUser,
    State(state): State<AppState>,
    Path(thread_id): Path<String>,
    Json(req): Json<MarkReadRequest>,
) -> AppResult<Json<MarkReadResponse>> {
    if !user.role.can_write() {
        return Err(AppError::Forbidden("Write permission required".to_string()));
    }
    let uid = user.id.clone();
    let tid = thread_id.clone();
    let is_read = req.is_read;

    let remote_msgs: Option<Vec<(String, String, String)>> = state
        .db
        .call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let exists: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM email_threads WHERE id = ?1 AND user_id = ?2)",
                params![tid, uid],
                |r| r.get(0),
            )?;
            if !exists {
                return Ok(None);
            }
            let mut stmt = tx.prepare(
                "SELECT account_id, provider_message_id, folder_name
                 FROM emails
                 WHERE thread_id = ?1 AND user_id = ?2 AND is_trashed = 0",
            )?;
            let msgs = stmt
                .query_map(params![tid, uid], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            drop(stmt);

            tx.execute(
                "UPDATE emails SET is_read = ?1 WHERE thread_id = ?2 AND user_id = ?3 AND is_trashed = 0",
                params![if is_read { 1 } else { 0 }, tid, uid],
            )?;
            recompute_thread_stats(&tx, &tid)?;
            tx.commit()?;
            Ok(Some(msgs))
        })
        .await?;

    let Some(msgs) = remote_msgs else {
        return Err(AppError::NotFound("Thread not found".to_string()));
    };

    for (aid, pmid, folder) in msgs {
        if let Ok(acct) = state.pipeline.load_account_for_user(&user.id, &aid).await {
            if acct.two_way_sync {
                if let Ok(conn) = state.pipeline.build_connector_from_row(&acct) {
                    let _ = conn
                        .sync_flags(&FlagSyncOp {
                            provider_message_id: pmid,
                            folder_name: folder,
                            mark_read: Some(is_read),
                            mark_starred: None,
                            archive: false,
                            trash: false,
                        })
                        .await;
                }
            }
        }
    }

    state.ws.emit_to_user(
        &user.id,
        "email:updated",
        json!({ "threadId": thread_id, "isRead": is_read }),
    );

    Ok(Json(MarkReadResponse {
        success: true,
        is_read,
    }))
}

async fn archive_thread(
    user: AuthUser,
    State(state): State<AppState>,
    Path(thread_id): Path<String>,
    Json(req): Json<ArchiveEmailRequest>,
) -> AppResult<Json<ArchiveEmailResponse>> {
    if !user.role.can_write() {
        return Err(AppError::Forbidden("Write permission required".to_string()));
    }
    let uid = user.id.clone();
    let tid = thread_id.clone();
    let archived = req.archived.unwrap_or(true);

    let remote_msgs: Option<Vec<(String, String, String)>> = state
        .db
        .call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let exists: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM email_threads WHERE id = ?1 AND user_id = ?2)",
                params![tid, uid],
                |r| r.get(0),
            )?;
            if !exists {
                return Ok(None);
            }
            let mut stmt = tx.prepare(
                "SELECT account_id, provider_message_id, folder_name
                 FROM emails
                 WHERE thread_id = ?1 AND user_id = ?2 AND is_trashed = 0",
            )?;
            let msgs = stmt
                .query_map(params![tid, uid], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            drop(stmt);

            tx.execute(
                "UPDATE emails SET is_archived = ?1 WHERE thread_id = ?2 AND user_id = ?3 AND is_trashed = 0",
                params![if archived { 1 } else { 0 }, tid, uid],
            )?;
            recompute_thread_stats(&tx, &tid)?;
            tx.commit()?;
            Ok(Some(msgs))
        })
        .await?;

    let Some(msgs) = remote_msgs else {
        return Err(AppError::NotFound("Thread not found".to_string()));
    };

    if archived {
        for (aid, pmid, folder) in msgs {
            if let Ok(acct) = state.pipeline.load_account_for_user(&user.id, &aid).await {
                if acct.two_way_sync {
                    if let Ok(conn) = state.pipeline.build_connector_from_row(&acct) {
                        let _ = conn
                            .sync_flags(&FlagSyncOp {
                                provider_message_id: pmid,
                                folder_name: folder,
                                mark_read: None,
                                mark_starred: None,
                                archive: true,
                                trash: false,
                            })
                            .await;
                    }
                }
            }
        }
    }

    state.ws.emit_to_user(
        &user.id,
        "email:updated",
        json!({ "threadId": thread_id, "isArchived": archived }),
    );

    Ok(Json(ArchiveEmailResponse {
        success: true,
        is_archived: archived,
    }))
}
