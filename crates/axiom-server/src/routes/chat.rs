use crate::db::now_iso;
use crate::error::{AppError, AppResult};
use crate::middleware::auth::{AuthUser, StreamTicketAuth};
use crate::services::chat_agent::ToolExecContext;
use crate::services::export::{
    content_disposition_attachment, sanitize_download_filename, ExportChatMessage, ExportService,
};
use crate::state::AppState;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::Response;
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use axiom_shared::{
    fold_for_search, truncate_utf8_safe, ChatCitationDto, ChatLastMessagePreviewDto,
    ChatMessageDto, ChatSearchMatchDto, ChatSearchResultDto, ChatSessionDetailDto,
    ChatSessionDto, ChatSseEvent, ChatToolCallDto, CreateChatSessionRequest,
    EditChatMessageRequest, ExportFormat, PinChatMessageResponse, RegenerateChatResponse,
    SendChatMessageRequest, SendChatMessageResponse, TruncateChatRequest, TruncateChatResponse,
    UpdateChatSessionRequest,
};
use chrono::{Duration as ChronoDuration, SecondsFormat, Utc};
use rusqlite::{params, OptionalExtension, TransactionBehavior};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::convert::Infallible;
use std::str::FromStr;
use tokio::sync::broadcast::error::RecvError;
use uuid::Uuid;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", get(list_sessions).post(create_session))
        .route("/search", get(search_chats))
        .route("/document/{docId}", get(download_generated_document))
        .route("/stream/{messageId}", get(stream_chat_sse))
        .route("/message/{messageId}", delete(delete_single_message))
        .route(
            "/{id}",
            get(get_session_detail)
                .put(update_session)
                .delete(delete_session),
        )
        .route("/{id}/message", post(send_chat_message))
        .route("/{id}/message/{messageId}/stop", post(stop_chat_message))
        .route(
            "/{id}/message/{messageId}/regenerate",
            post(regenerate_chat_message),
        )
        .route("/{id}/message/{messageId}/edit", post(edit_chat_message))
        .route("/{id}/message/{messageId}/pin", post(pin_chat_message))
        .route("/{id}/truncate", post(truncate_chat_session))
        .route("/{id}/export/{format}", get(export_chat_session))
}

#[derive(Deserialize)]
struct SearchQuery {
    #[serde(default)]
    q: String,
}

fn require_write(user: &AuthUser) -> AppResult<()> {
    if !user.role.can_write() {
        return Err(AppError::Forbidden(
            "Viewer role cannot modify chat data".to_string(),
        ));
    }
    Ok(())
}

fn parse_tool_calls(raw: Option<String>) -> Vec<ChatToolCallDto> {
    raw.as_deref()
        .and_then(|s| serde_json::from_str::<Vec<ChatToolCallDto>>(s).ok())
        .unwrap_or_default()
}

fn parse_citations(raw: Option<String>) -> Vec<ChatCitationDto> {
    raw.as_deref()
        .and_then(|s| serde_json::from_str::<Vec<ChatCitationDto>>(s).ok())
        .unwrap_or_default()
}

fn map_message_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<ChatMessageDto> {
    let tc_raw: Option<String> = r.get(5)?;
    let cit_raw: Option<String> = r.get(6)?;
    Ok(ChatMessageDto {
        id: r.get(0)?,
        session_id: r.get(1)?,
        role: r.get(2)?,
        content: r.get(3)?,
        thinking_content: r.get(4)?,
        tool_calls: parse_tool_calls(tc_raw),
        citations: parse_citations(cit_raw),
        status: r.get(7)?,
        is_pinned: r.get::<_, i64>(8)? != 0,
        created_at: r.get(9)?,
    })
}

async fn list_sessions(
    user: AuthUser,
    State(state): State<AppState>,
) -> AppResult<Json<Vec<ChatSessionDto>>> {
    let uid = user.id;
    let sessions = state
        .db
        .call(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT s.id, s.user_id, s.title, s.account_scope_id, s.project_scope_id, s.is_pinned, s.created_at, s.updated_at,
                        (SELECT COUNT(*) FROM chat_messages m WHERE m.session_id = s.id),
                        (SELECT m2.id FROM chat_messages m2 WHERE m2.session_id = s.id ORDER BY m2.created_at DESC, m2.rowid DESC LIMIT 1),
                        (SELECT m2.role FROM chat_messages m2 WHERE m2.session_id = s.id ORDER BY m2.created_at DESC, m2.rowid DESC LIMIT 1),
                        (SELECT m2.content FROM chat_messages m2 WHERE m2.session_id = s.id ORDER BY m2.created_at DESC, m2.rowid DESC LIMIT 1),
                        (SELECT m2.created_at FROM chat_messages m2 WHERE m2.session_id = s.id ORDER BY m2.created_at DESC, m2.rowid DESC LIMIT 1)
                 FROM chat_sessions s
                 WHERE s.user_id = ?1
                 ORDER BY s.is_pinned DESC, s.updated_at DESC",
            )?;
            let rows = stmt
                .query_map(params![uid], |r| {
                    let last_id: Option<String> = r.get(9)?;
                    let last_role: Option<String> = r.get(10)?;
                    let last_content: Option<String> = r.get(11)?;
                    let last_at: Option<String> = r.get(12)?;
                    let last_message = match (last_id, last_role, last_content, last_at) {
                        (Some(id), Some(role), Some(content), Some(created_at)) => {
                            Some(ChatLastMessagePreviewDto {
                                id,
                                role,
                                preview: truncate_utf8_safe(content.trim(), 120).to_string(),
                                created_at,
                            })
                        }
                        _ => None,
                    };
                    Ok(ChatSessionDto {
                        id: r.get(0)?,
                        user_id: r.get(1)?,
                        title: r.get(2)?,
                        account_scope_id: r.get(3)?,
                        project_scope_id: r.get(4)?,
                        is_pinned: r.get::<_, i64>(5)? != 0,
                        created_at: r.get(6)?,
                        updated_at: r.get(7)?,
                        message_count: r.get::<_, i64>(8)?.max(0) as usize,
                        last_message,
                    })
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await?;
    Ok(Json(sessions))
}

async fn create_session(
    user: AuthUser,
    State(state): State<AppState>,
    Json(req): Json<CreateChatSessionRequest>,
) -> AppResult<(StatusCode, Json<ChatSessionDto>)> {
    require_write(&user)?;
    let uid = user.id;
    let title = req
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| truncate_utf8_safe(s, 120).to_string())
        .unwrap_or_else(|| "New Conversation".to_string());
    let scope_id = req
        .account_scope_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let project_scope_id = req
        .project_scope_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let branch_sid = req
        .branch_from_session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let branch_mid = req
        .branch_up_to_message_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    let new_id = Uuid::new_v4().to_string();
    let now = now_iso();

    let created = state
        .db
        .call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let mut effective_scope = scope_id.clone();
            if let Some(ref aid) = effective_scope {
                let owns: Option<String> = tx
                    .query_row(
                        "SELECT id FROM email_accounts WHERE id = ?1 AND user_id = ?2",
                        params![aid, uid],
                        |r| r.get(0),
                    )
                    .optional()?;
                if owns.is_none() {
                    return Err(anyhow::anyhow!("ACCOUNT_NOT_FOUND"));
                }
            }
            let mut effective_project_scope = project_scope_id.clone();
            if let Some(ref pid) = effective_project_scope {
                let owns: Option<String> = tx
                    .query_row(
                        "SELECT id FROM projects WHERE id = ?1 AND user_id = ?2",
                        params![pid, uid],
                        |r| r.get(0),
                    )
                    .optional()?;
                if owns.is_none() {
                    return Err(anyhow::anyhow!("PROJECT_NOT_FOUND"));
                }
            }

            #[allow(clippy::type_complexity)]
            let mut branched_msgs: Vec<(String, String, Option<String>, Option<String>, Option<String>, String, i64, String)> = Vec::new();
            if let Some(ref src_sid) = branch_sid {
                let src_scopes: Option<(Option<String>, Option<String>)> = tx
                    .query_row(
                        "SELECT account_scope_id, project_scope_id FROM chat_sessions WHERE id = ?1 AND user_id = ?2",
                        params![src_sid, uid],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()?;
                let Some((s_scope, s_proj_scope)) = src_scopes else {
                    return Err(anyhow::anyhow!("BRANCH_SOURCE_NOT_FOUND"));
                };
                if effective_scope.is_none() {
                    effective_scope = s_scope;
                }
                if effective_project_scope.is_none() {
                    effective_project_scope = s_proj_scope;
                }
                let mut stmt = tx.prepare(
                    "SELECT id, role, content, thinking_content, tool_calls_json, citations_json, status, is_pinned, created_at
                     FROM chat_messages
                     WHERE session_id = ?1 AND user_id = ?2
                     ORDER BY created_at ASC, rowid ASC",
                )?;
                let rows = stmt
                    .query_map(params![src_sid, uid], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, Option<String>>(3)?,
                            r.get::<_, Option<String>>(4)?,
                            r.get::<_, Option<String>>(5)?,
                            r.get::<_, String>(6)?,
                            r.get::<_, i64>(7)?,
                            r.get::<_, String>(8)?,
                        ))
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                let mut found_stop = branch_mid.is_none();
                for (mid, role, content, think, tc, cit, status, pinned, cat) in rows {
                    branched_msgs.push((role, content, think, tc, cit, status, pinned, cat));
                    if let Some(ref stop_mid) = branch_mid {
                        if mid == *stop_mid {
                            found_stop = true;
                            break;
                        }
                    }
                }
                if !found_stop {
                    return Err(anyhow::anyhow!("BRANCH_MESSAGE_NOT_FOUND"));
                }
            }

            tx.execute(
                "INSERT INTO chat_sessions (id, user_id, title, account_scope_id, project_scope_id, is_pinned, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, 0, ?6, ?6)",
                params![new_id, uid, title, effective_scope, effective_project_scope, now],
            )?;

            let msg_count = branched_msgs.len();
            let mut last_message = None;
            for (role, content, think, tc, cit, status, pinned, cat) in branched_msgs {
                let copy_id = Uuid::new_v4().to_string();
                let final_status = if status == "generating" {
                    "completed".to_string()
                } else {
                    status
                };
                last_message = Some(ChatLastMessagePreviewDto {
                    id: copy_id.clone(),
                    role: role.clone(),
                    preview: truncate_utf8_safe(content.trim(), 120).to_string(),
                    created_at: cat.clone(),
                });
                tx.execute(
                    "INSERT INTO chat_messages (id, session_id, user_id, role, content, thinking_content, tool_calls_json, citations_json, status, is_pinned, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                    params![copy_id, new_id, uid, role, content, think, tc, cit, final_status, pinned, cat],
                )?;
            }

            tx.commit()?;
            Ok(ChatSessionDto {
                id: new_id,
                user_id: uid,
                title,
                account_scope_id: effective_scope,
                project_scope_id: effective_project_scope,
                is_pinned: false,
                message_count: msg_count,
                last_message,
                created_at: now.clone(),
                updated_at: now,
            })
        })
        .await
        .map_err(|e| {
            let msg = e.to_string();
            if msg.contains("ACCOUNT_NOT_FOUND") {
                AppError::NotFound("Account scope not found".to_string())
            } else if msg.contains("PROJECT_NOT_FOUND") {
                AppError::NotFound("Project scope not found".to_string())
            } else if msg.contains("BRANCH_SOURCE_NOT_FOUND") {
                AppError::NotFound("Branch source session not found".to_string())
            } else if msg.contains("BRANCH_MESSAGE_NOT_FOUND") {
                AppError::NotFound("Branch target message not found".to_string())
            } else {
                AppError::Internal(msg)
            }
        })?;

    Ok((StatusCode::CREATED, Json(created)))
}

async fn search_chats(
    user: AuthUser,
    State(state): State<AppState>,
    Query(q): Query<SearchQuery>,
) -> AppResult<Json<Vec<ChatSearchResultDto>>> {
    let trimmed = q.q.trim();
    if trimmed.chars().count() < 2 {
        return Ok(Json(Vec::new()));
    }
    let needle = fold_for_search(trimmed);
    let uid = user.id;

    let results = state
        .db
        .call(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT m.id, m.session_id, s.title, m.role, m.content, m.created_at
                 FROM chat_messages m
                 INNER JOIN chat_sessions s ON s.id = m.session_id
                 WHERE s.user_id = ?1 AND m.user_id = ?1
                 ORDER BY m.created_at DESC, m.rowid DESC
                 LIMIT 2000",
            )?;
            let rows = stmt
                .query_map(params![uid], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, String>(5)?,
                    ))
                })?
                .collect::<Result<Vec<_>, _>>()?;

            let mut grouped: Vec<ChatSearchResultDto> = Vec::new();
            let mut idx_map: HashMap<String, usize> = HashMap::new();
            let mut total_matches = 0usize;

            for (mid, sid, title, role, content, created_at) in rows {
                if total_matches >= 50 {
                    break;
                }
                let folded_content = fold_for_search(&content);
                let folded_title = fold_for_search(&title);
                if folded_content.contains(&needle) || folded_title.contains(&needle) {
                    total_matches += 1;
                    let m_dto = ChatSearchMatchDto {
                        id: mid,
                        role,
                        preview: truncate_utf8_safe(content.trim(), 160).to_string(),
                        created_at,
                    };
                    if let Some(&pos) = idx_map.get(&sid) {
                        grouped[pos].matches.push(m_dto);
                    } else {
                        let pos = grouped.len();
                        idx_map.insert(sid.clone(), pos);
                        grouped.push(ChatSearchResultDto {
                            session_id: sid,
                            title,
                            matches: vec![m_dto],
                        });
                    }
                }
            }
            Ok(grouped)
        })
        .await?;

    Ok(Json(results))
}

async fn download_generated_document(
    user: AuthUser,
    State(state): State<AppState>,
    Path(doc_id): Path<String>,
) -> AppResult<Response> {
    let Some(doc) = state.chat_agent.generated_docs.get_for_user(&doc_id, &user.id) else {
        return Err(AppError::NotFound("Generated document not found".to_string()));
    };
    let mut resp = Response::new(Body::from(doc.bytes));
    *resp.status_mut() = StatusCode::OK;
    resp.headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(doc.mime_type));
    resp.headers_mut().insert(
        header::CONTENT_DISPOSITION,
        content_disposition_attachment(&doc.filename),
    );
    resp.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(resp)
}

async fn get_session_detail(
    user: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<Json<ChatSessionDetailDto>> {
    let uid = user.id;
    let detail = state
        .db
        .call(move |conn| {
            #[allow(clippy::type_complexity)]
            let sess: Option<(String, String, String, Option<String>, Option<String>, i64, String, String)> = conn
                .query_row(
                    "SELECT id, user_id, title, account_scope_id, project_scope_id, is_pinned, created_at, updated_at
                     FROM chat_sessions WHERE id = ?1 AND user_id = ?2",
                    params![id, uid],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                            r.get(6)?,
                            r.get(7)?,
                        ))
                    },
                )
                .optional()?;

            let Some((sid, s_uid, title, scope, proj_scope, pinned, created_at, updated_at)) = sess else {
                return Ok(None);
            };

            let mut stmt = conn.prepare(
                "SELECT id, session_id, role, content, thinking_content, tool_calls_json, citations_json, status, is_pinned, created_at
                 FROM chat_messages
                 WHERE session_id = ?1 AND user_id = ?2
                 ORDER BY created_at ASC, rowid ASC",
            )?;
            let messages = stmt
                .query_map(params![sid, s_uid], map_message_row)?
                .collect::<Result<Vec<_>, _>>()?;

            let last_message = messages.last().map(|m| ChatLastMessagePreviewDto {
                id: m.id.clone(),
                role: m.role.clone(),
                preview: truncate_utf8_safe(m.content.trim(), 120).to_string(),
                created_at: m.created_at.clone(),
            });

            Ok(Some(ChatSessionDetailDto {
                session: ChatSessionDto {
                    id: sid,
                    user_id: s_uid,
                    title,
                    account_scope_id: scope,
                    project_scope_id: proj_scope,
                    is_pinned: pinned != 0,
                    message_count: messages.len(),
                    last_message,
                    created_at,
                    updated_at,
                },
                messages,
            }))
        })
        .await?;

    let Some(d) = detail else {
        return Err(AppError::NotFound("Chat session not found".to_string()));
    };
    Ok(Json(d))
}

async fn update_session(
    user: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<UpdateChatSessionRequest>,
) -> AppResult<Json<ChatSessionDto>> {
    require_write(&user)?;
    let uid = user.id;
    let now = now_iso();

    let updated = state
        .db
        .call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            #[allow(clippy::type_complexity)]
            let current: Option<(String, Option<String>, Option<String>, i64, String)> = tx
                .query_row(
                    "SELECT title, account_scope_id, project_scope_id, is_pinned, created_at
                     FROM chat_sessions WHERE id = ?1 AND user_id = ?2",
                    params![id, uid],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )
                .optional()?;

            let Some((cur_title, cur_scope, cur_project_scope, cur_pinned, created_at)) = current else {
                return Ok(None);
            };

            let next_title = match req.title {
                Some(ref t) => {
                    let trimmed = t.trim();
                    if trimmed.is_empty() {
                        return Err(anyhow::anyhow!("VALIDATION:Title cannot be empty"));
                    }
                    truncate_utf8_safe(trimmed, 120).to_string()
                }
                None => cur_title,
            };

            let next_pinned = req.is_pinned.unwrap_or(cur_pinned != 0);

            let next_scope = if req.clear_account_scope == Some(true) {
                None
            } else if let Some(outer) = req.account_scope_id {
                match outer.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    Some(aid) => {
                        let owns: Option<String> = tx
                            .query_row(
                                "SELECT id FROM email_accounts WHERE id = ?1 AND user_id = ?2",
                                params![aid, uid],
                                |r| r.get(0),
                            )
                            .optional()?;
                        if owns.is_none() {
                            return Err(anyhow::anyhow!("NOT_FOUND:Account scope not found"));
                        }
                        Some(aid.to_string())
                    }
                    None => None,
                }
            } else {
                cur_scope
            };

            let next_project_scope = if req.clear_project_scope == Some(true) {
                None
            } else if let Some(outer) = req.project_scope_id {
                match outer.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    Some(pid) => {
                        let owns: Option<String> = tx
                            .query_row(
                                "SELECT id FROM projects WHERE id = ?1 AND user_id = ?2",
                                params![pid, uid],
                                |r| r.get(0),
                            )
                            .optional()?;
                        if owns.is_none() {
                            return Err(anyhow::anyhow!("NOT_FOUND:Project scope not found"));
                        }
                        Some(pid.to_string())
                    }
                    None => None,
                }
            } else {
                cur_project_scope
            };

            tx.execute(
                "UPDATE chat_sessions
                 SET title = ?1, is_pinned = ?2, account_scope_id = ?3, project_scope_id = ?4, updated_at = ?5
                 WHERE id = ?6 AND user_id = ?7",
                params![
                    next_title,
                    if next_pinned { 1 } else { 0 },
                    next_scope,
                    next_project_scope,
                    now,
                    id,
                    uid
                ],
            )?;

            let msg_count: i64 = tx.query_row(
                "SELECT COUNT(*) FROM chat_messages WHERE session_id = ?1",
                params![id],
                |r| r.get(0),
            )?;

            tx.commit()?;
            Ok(Some(ChatSessionDto {
                id,
                user_id: uid,
                title: next_title,
                account_scope_id: next_scope,
                project_scope_id: next_project_scope,
                is_pinned: next_pinned,
                message_count: msg_count.max(0) as usize,
                last_message: None,
                created_at,
                updated_at: now,
            }))
        })
        .await
        .map_err(|e| {
            let m = e.to_string();
            if let Some(rest) = m.strip_prefix("VALIDATION:") {
                AppError::BadRequest(rest.to_string())
            } else if let Some(rest) = m.strip_prefix("NOT_FOUND:") {
                AppError::NotFound(rest.to_string())
            } else {
                AppError::Internal(m)
            }
        })?;

    let Some(dto) = updated else {
        return Err(AppError::NotFound("Chat session not found".to_string()));
    };
    Ok(Json(dto))
}

async fn delete_session(
    user: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<Json<Value>> {
    require_write(&user)?;
    state.chat_agent.streams.cancel_session_streams(&id, &user.id);
    let uid = user.id;
    let changes = state
        .db
        .call(move |conn| {
            let n = conn.execute(
                "DELETE FROM chat_sessions WHERE id = ?1 AND user_id = ?2",
                params![id, uid],
            )?;
            Ok(n)
        })
        .await?;
    if changes == 0 {
        return Err(AppError::NotFound("Chat session not found".to_string()));
    }
    Ok(Json(json!({ "success": true })))
}

async fn send_chat_message(
    user: AuthUser,
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    Json(req): Json<SendChatMessageRequest>,
) -> AppResult<(StatusCode, Json<SendChatMessageResponse>)> {
    require_write(&user)?;
    let question = req.question.trim().to_string();
    if question.is_empty() {
        return Err(AppError::BadRequest("Question cannot be empty".to_string()));
    }

    let uid = user.id.clone();
    let sid = session_id.clone();
    let user_msg_id = Uuid::new_v4().to_string();
    let assistant_msg_id = Uuid::new_v4().to_string();
    let t0 = Utc::now();
    let t_user = t0.to_rfc3339_opts(SecondsFormat::Millis, true);
    let t_asst = (t0 + ChronoDuration::milliseconds(1)).to_rfc3339_opts(SecondsFormat::Millis, true);

    let umid = user_msg_id.clone();
    let amid = assistant_msg_id.clone();
    let q_db = question.clone();

    let scope_opt = state
        .db
        .call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let sess: Option<(Option<String>, Option<String>)> = tx
                .query_row(
                    "SELECT account_scope_id, project_scope_id FROM chat_sessions WHERE id = ?1 AND user_id = ?2",
                    params![sid, uid],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let Some((account_scope_id, project_scope_id)) = sess else {
                return Ok(None);
            };
            tx.execute(
                "INSERT INTO chat_messages (id, session_id, user_id, role, content, status, is_pinned, created_at)
                 VALUES (?1, ?2, ?3, 'user', ?4, 'completed', 0, ?5)",
                params![umid, sid, uid, q_db, t_user],
            )?;
            tx.execute(
                "INSERT INTO chat_messages (id, session_id, user_id, role, content, status, is_pinned, created_at)
                 VALUES (?1, ?2, ?3, 'assistant', '', 'generating', 0, ?4)",
                params![amid, sid, uid, t_asst],
            )?;
            tx.execute(
                "UPDATE chat_sessions SET updated_at = ?1 WHERE id = ?2 AND user_id = ?3",
                params![t_asst, sid, uid],
            )?;
            tx.commit()?;
            Ok(Some((account_scope_id, project_scope_id)))
        })
        .await?;

    let Some((account_scope_id, project_scope_id)) = scope_opt else {
        return Err(AppError::NotFound("Chat session not found".to_string()));
    };

    state.chat_agent.start_background_chat(
        ToolExecContext {
            user_id: user.id,
            username: user.username,
            can_write: user.role.can_write(),
            session_id,
            account_scope_id,
            project_scope_id,
        },
        assistant_msg_id.clone(),
        question,
    );

    Ok((
        StatusCode::ACCEPTED,
        Json(SendChatMessageResponse {
            user_msg_id,
            assistant_msg_id,
        }),
    ))
}

async fn stream_chat_sse(
    StreamTicketAuth(user): StreamTicketAuth,
    State(state): State<AppState>,
    Path(message_id): Path<String>,
) -> AppResult<Response> {
    let uid = user.id.clone();
    let mid = message_id.clone();
    let db_msg = state
        .db
        .call(move |conn| {
            conn.query_row(
                "SELECT content, thinking_content, citations_json, status
                 FROM chat_messages
                 WHERE id = ?1 AND user_id = ?2",
                params![mid, uid],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                },
            )
            .optional()
            .map_err(Into::into)
        })
        .await?;

    let Some((db_content, db_thinking, db_cits_raw, db_status)) = db_msg else {
        return Err(AppError::NotFound("Chat message not found".to_string()));
    };

    let active_opt = state
        .chat_agent
        .streams
        .get(&message_id)
        .filter(|s| s.user_id == user.id);

    let (out_tx, out_rx) = tokio::sync::mpsc::channel::<Event>(256);

    if let Some(stream) = active_opt {
        let (mut rx, buf, think_buf, tool_calls, cits, terminal) = stream.subscribe_catchup();
        let db_pool = state.db.clone();
        let chat_agent_sse = state.chat_agent.clone();
        let msg_id_c = message_id.clone();
        let uid_c = user.id.clone();

        tokio::spawn(async move {
            if !buf.is_empty() || !think_buf.is_empty() {
                let ev = ChatSseEvent::Buffer {
                    text: buf,
                    thinking_text: think_buf,
                };
                if let Ok(json_s) = serde_json::to_string(&ev) {
                    if out_tx.send(Event::default().data(json_s)).await.is_err() {
                        return;
                    }
                }
            }
            for tc in tool_calls {
                let start_ev = ChatSseEvent::ToolCallStart {
                    id: tc.id.clone(),
                    name: tc.name.clone(),
                    arguments: tc.arguments.as_ref().map(|v| v.to_string()),
                };
                if let Ok(json_s) = serde_json::to_string(&start_ev) {
                    if out_tx.send(Event::default().data(json_s)).await.is_err() {
                        return;
                    }
                }
                if let Some(res_p) = tc.result_preview {
                    let res_ev = ChatSseEvent::ToolCallResult {
                        id: tc.id,
                        name: tc.name,
                        result: res_p,
                    };
                    if let Ok(json_s) = serde_json::to_string(&res_ev) {
                        if out_tx.send(Event::default().data(json_s)).await.is_err() {
                            return;
                        }
                    }
                }
            }
            if !cits.is_empty() {
                let ev = ChatSseEvent::Citations { citations: cits };
                if let Ok(json_s) = serde_json::to_string(&ev) {
                    if out_tx.send(Event::default().data(json_s)).await.is_err() {
                        return;
                    }
                }
            }

            if let Some(term) = terminal {
                if let Ok(json_s) = serde_json::to_string(&term) {
                    let _ = out_tx.send(Event::default().data(json_s)).await;
                }
                return;
            }

            loop {
                match rx.recv().await {
                    Ok(ev) => {
                        let is_term = matches!(ev, ChatSseEvent::Done { .. } | ChatSseEvent::Error { .. });
                        if let Ok(json_s) = serde_json::to_string(&ev) {
                            if out_tx.send(Event::default().data(json_s)).await.is_err() {
                                break;
                            }
                        }
                        if is_term {
                            break;
                        }
                    }
                    Err(RecvError::Lagged(_)) => {
                        if let Ok(Some((c, th, cr, st))) = db_pool
                            .call({
                                let m_c = msg_id_c.clone();
                                let u_c = uid_c.clone();
                                move |conn| {
                                    conn.query_row(
                                        "SELECT content, thinking_content, citations_json, status FROM chat_messages WHERE id = ?1 AND user_id = ?2",
                                        params![m_c, u_c],
                                        |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, Option<String>>(2)?, r.get::<_, String>(3)?)),
                                    )
                                    .optional()
                                    .map_err(Into::into)
                                }
                            })
                            .await
                        {
                            if st != "generating" {
                                let ev = if st == "error" {
                                    let err_txt = chat_agent_sse
                                        .get_error_message(&msg_id_c)
                                        .filter(|s| !s.trim().is_empty())
                                        .or_else(|| {
                                            if c.trim().is_empty() {
                                                None
                                            } else {
                                                Some(c)
                                            }
                                        })
                                        .unwrap_or_else(|| "Stream interrupted".to_string());
                                    ChatSseEvent::Error { error: err_txt }
                                } else {
                                    ChatSseEvent::Done {
                                        text: c,
                                        thinking_content: th,
                                        citations: parse_citations(cr),
                                    }
                                };
                                if let Ok(json_s) = serde_json::to_string(&ev) {
                                    let _ = out_tx.send(Event::default().data(json_s)).await;
                                }
                                break;
                            }
                        }
                    }
                    Err(RecvError::Closed) => break,
                }
            }
        });
    } else {
        let cits = parse_citations(db_cits_raw);
        let term = if db_status == "error" {
            let err_txt = state
                .chat_agent
                .get_error_message(&message_id)
                .filter(|s| !s.trim().is_empty())
                .or_else(|| {
                    if db_content.trim().is_empty() {
                        None
                    } else {
                        Some(db_content)
                    }
                })
                .unwrap_or_else(|| "Chat generation failed".to_string());
            ChatSseEvent::Error { error: err_txt }
        } else {
            ChatSseEvent::Done {
                text: db_content,
                thinking_content: db_thinking,
                citations: cits,
            }
        };
        if let Ok(json_s) = serde_json::to_string(&term) {
            let _ = out_tx.try_send(Event::default().data(json_s));
        }
    }

    let sse_stream = futures_util::stream::unfold(out_rx, |mut r| async move {
        let ev = r.recv().await?;
        Some((Ok::<Event, Infallible>(ev), r))
    });

    let mut resp = axum::response::IntoResponse::into_response(
        Sse::new(sse_stream).keep_alive(KeepAlive::default()),
    );
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-cache, no-store"),
    );
    resp.headers_mut().insert(
        header::HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );
    Ok(resp)
}

async fn stop_chat_message(
    user: AuthUser,
    State(state): State<AppState>,
    Path((session_id, message_id)): Path<(String, String)>,
) -> AppResult<Json<Value>> {
    require_write(&user)?;
    let uid = user.id.clone();
    let sid = session_id.clone();
    let mid = message_id.clone();

    let exists: Option<String> = state
        .db
        .call(move |conn| {
            conn.query_row(
                "SELECT status FROM chat_messages WHERE id = ?1 AND session_id = ?2 AND user_id = ?3",
                params![mid, sid, uid],
                |r| r.get(0),
            )
            .optional()
            .map_err(Into::into)
        })
        .await?;

    let Some(status) = exists else {
        return Err(AppError::NotFound("Chat message not found".to_string()));
    };

    let cancelled_active = state
        .chat_agent
        .streams
        .cancel_message(&message_id, &session_id, &user.id);

    if !cancelled_active && status == "generating" {
        let uid2 = user.id;
        let sid2 = session_id;
        let mid2 = message_id;
        let _ = state
            .db
            .call(move |conn| {
                conn.execute(
                    "UPDATE chat_messages SET status = 'cancelled' WHERE id = ?1 AND session_id = ?2 AND user_id = ?3",
                    params![mid2, sid2, uid2],
                )?;
                Ok(())
            })
            .await;
    }

    Ok(Json(json!({ "success": true, "cancelled": true })))
}

async fn regenerate_chat_message(
    user: AuthUser,
    State(state): State<AppState>,
    Path((session_id, message_id)): Path<(String, String)>,
) -> AppResult<(StatusCode, Json<RegenerateChatResponse>)> {
    require_write(&user)?;
    state
        .chat_agent
        .streams
        .cancel_session_streams(&session_id, &user.id);

    let uid = user.id.clone();
    let sid = session_id.clone();
    let mid = message_id.clone();
    let new_assistant_id = Uuid::new_v4().to_string();
    let amid = new_assistant_id.clone();
    let now = now_iso();

    let prep = state
        .db
        .call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let scope_opt: Option<(Option<String>, Option<String>)> = tx
                .query_row(
                    "SELECT account_scope_id, project_scope_id FROM chat_sessions WHERE id = ?1 AND user_id = ?2",
                    params![sid, uid],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let Some((account_scope_id, project_scope_id)) = scope_opt else {
                return Err(anyhow::anyhow!("NOT_FOUND:Chat session not found"));
            };

            let mut stmt = tx.prepare(
                "SELECT id, role, content
                 FROM chat_messages
                 WHERE session_id = ?1 AND user_id = ?2
                 ORDER BY created_at ASC, rowid ASC",
            )?;
            let msgs = stmt
                .query_map(params![sid, uid], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            drop(stmt);

            let Some(target_idx) = msgs.iter().position(|(id, _, _)| *id == mid) else {
                return Err(anyhow::anyhow!("NOT_FOUND:Chat message not found"));
            };

            let (_, ref target_role, ref target_content) = msgs[target_idx];
            let (prompt_question, delete_from_idx) = if target_role == "user" {
                (target_content.clone(), target_idx + 1)
            } else {
                let Some(prev_user) = msgs[..target_idx]
                    .iter()
                    .rev()
                    .find(|(_, r, _)| r == "user")
                else {
                    return Err(anyhow::anyhow!(
                        "BAD_REQUEST:No preceding user message found to regenerate"
                    ));
                };
                (prev_user.2.clone(), target_idx)
            };

            for (del_id, _, _) in &msgs[delete_from_idx..] {
                tx.execute(
                    "DELETE FROM chat_messages WHERE id = ?1 AND session_id = ?2 AND user_id = ?3",
                    params![del_id, sid, uid],
                )?;
            }

            tx.execute(
                "INSERT INTO chat_messages (id, session_id, user_id, role, content, status, is_pinned, created_at)
                 VALUES (?1, ?2, ?3, 'assistant', '', 'generating', 0, ?4)",
                params![amid, sid, uid, now],
            )?;
            tx.execute(
                "UPDATE chat_sessions SET updated_at = ?1 WHERE id = ?2 AND user_id = ?3",
                params![now, sid, uid],
            )?;
            tx.commit()?;
            Ok((account_scope_id, project_scope_id, prompt_question))
        })
        .await
        .map_err(|e| {
            let m = e.to_string();
            if let Some(rest) = m.strip_prefix("NOT_FOUND:") {
                AppError::NotFound(rest.to_string())
            } else if let Some(rest) = m.strip_prefix("BAD_REQUEST:") {
                AppError::BadRequest(rest.to_string())
            } else {
                AppError::Internal(m)
            }
        })?;

    let (account_scope_id, project_scope_id, question) = prep;
    state.chat_agent.start_background_chat(
        ToolExecContext {
            user_id: user.id,
            username: user.username,
            can_write: user.role.can_write(),
            session_id,
            account_scope_id,
            project_scope_id,
        },
        new_assistant_id.clone(),
        question,
    );

    Ok((
        StatusCode::ACCEPTED,
        Json(RegenerateChatResponse {
            assistant_msg_id: new_assistant_id,
        }),
    ))
}

async fn edit_chat_message(
    user: AuthUser,
    State(state): State<AppState>,
    Path((session_id, message_id)): Path<(String, String)>,
    Json(req): Json<EditChatMessageRequest>,
) -> AppResult<(StatusCode, Json<RegenerateChatResponse>)> {
    require_write(&user)?;
    let new_content = req.content.trim().to_string();
    if new_content.is_empty() {
        return Err(AppError::BadRequest("Content cannot be empty".to_string()));
    }

    state
        .chat_agent
        .streams
        .cancel_session_streams(&session_id, &user.id);

    let uid = user.id.clone();
    let sid = session_id.clone();
    let mid = message_id.clone();
    let new_assistant_id = Uuid::new_v4().to_string();
    let amid = new_assistant_id.clone();
    let nc_db = new_content.clone();
    let now = now_iso();

    let (account_scope_id, project_scope_id) = state
        .db
        .call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let scope_opt: Option<(Option<String>, Option<String>)> = tx
                .query_row(
                    "SELECT account_scope_id, project_scope_id FROM chat_sessions WHERE id = ?1 AND user_id = ?2",
                    params![sid, uid],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let Some((account_scope_id, project_scope_id)) = scope_opt else {
                return Err(anyhow::anyhow!("NOT_FOUND:Chat session not found"));
            };

            let mut stmt = tx.prepare(
                "SELECT id, role
                 FROM chat_messages
                 WHERE session_id = ?1 AND user_id = ?2
                 ORDER BY created_at ASC, rowid ASC",
            )?;
            let msgs = stmt
                .query_map(params![sid, uid], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            drop(stmt);

            let Some(target_idx) = msgs.iter().position(|(id, _)| *id == mid) else {
                return Err(anyhow::anyhow!("NOT_FOUND:Chat message not found"));
            };
            if msgs[target_idx].1 != "user" {
                return Err(anyhow::anyhow!("BAD_REQUEST:Only user messages can be edited"));
            }

            tx.execute(
                "UPDATE chat_messages SET content = ?1 WHERE id = ?2 AND session_id = ?3 AND user_id = ?4",
                params![nc_db, mid, sid, uid],
            )?;
            for (del_id, _) in &msgs[target_idx + 1..] {
                tx.execute(
                    "DELETE FROM chat_messages WHERE id = ?1 AND session_id = ?2 AND user_id = ?3",
                    params![del_id, sid, uid],
                )?;
            }
            tx.execute(
                "INSERT INTO chat_messages (id, session_id, user_id, role, content, status, is_pinned, created_at)
                 VALUES (?1, ?2, ?3, 'assistant', '', 'generating', 0, ?4)",
                params![amid, sid, uid, now],
            )?;
            tx.execute(
                "UPDATE chat_sessions SET updated_at = ?1 WHERE id = ?2 AND user_id = ?3",
                params![now, sid, uid],
            )?;
            tx.commit()?;
            Ok((account_scope_id, project_scope_id))
        })
        .await
        .map_err(|e| {
            let m = e.to_string();
            if let Some(rest) = m.strip_prefix("NOT_FOUND:") {
                AppError::NotFound(rest.to_string())
            } else if let Some(rest) = m.strip_prefix("BAD_REQUEST:") {
                AppError::BadRequest(rest.to_string())
            } else {
                AppError::Internal(m)
            }
        })?;

    state.chat_agent.start_background_chat(
        ToolExecContext {
            user_id: user.id,
            username: user.username,
            can_write: user.role.can_write(),
            session_id,
            account_scope_id,
            project_scope_id,
        },
        new_assistant_id.clone(),
        new_content,
    );

    Ok((
        StatusCode::ACCEPTED,
        Json(RegenerateChatResponse {
            assistant_msg_id: new_assistant_id,
        }),
    ))
}

async fn pin_chat_message(
    user: AuthUser,
    State(state): State<AppState>,
    Path((session_id, message_id)): Path<(String, String)>,
) -> AppResult<Json<PinChatMessageResponse>> {
    require_write(&user)?;
    let uid = user.id;
    let sid = session_id;
    let mid = message_id;

    let pinned_opt = state
        .db
        .call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let cur: Option<i64> = tx
                .query_row(
                    "SELECT is_pinned FROM chat_messages WHERE id = ?1 AND session_id = ?2 AND user_id = ?3",
                    params![mid, sid, uid],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(cur_val) = cur else {
                return Ok(None);
            };
            let next = cur_val == 0;
            tx.execute(
                "UPDATE chat_messages SET is_pinned = ?1 WHERE id = ?2 AND session_id = ?3 AND user_id = ?4",
                params![if next { 1 } else { 0 }, mid, sid, uid],
            )?;
            tx.commit()?;
            Ok(Some(next))
        })
        .await?;

    let Some(is_pinned) = pinned_opt else {
        return Err(AppError::NotFound("Chat message not found".to_string()));
    };
    Ok(Json(PinChatMessageResponse {
        success: true,
        is_pinned,
    }))
}

async fn truncate_chat_session(
    user: AuthUser,
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    Json(req): Json<TruncateChatRequest>,
) -> AppResult<Json<TruncateChatResponse>> {
    require_write(&user)?;
    state
        .chat_agent
        .streams
        .cancel_session_streams(&session_id, &user.id);

    let uid = user.id;
    let sid = session_id;
    let from_index = req.from_index;
    let now = now_iso();

    let deleted_opt = state
        .db
        .call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let exists: Option<String> = tx
                .query_row(
                    "SELECT id FROM chat_sessions WHERE id = ?1 AND user_id = ?2",
                    params![sid, uid],
                    |r| r.get(0),
                )
                .optional()?;
            if exists.is_none() {
                return Ok(None);
            }

            let mut stmt = tx.prepare(
                "SELECT id FROM chat_messages
                 WHERE session_id = ?1 AND user_id = ?2
                 ORDER BY created_at ASC, rowid ASC",
            )?;
            let ids = stmt
                .query_map(params![sid, uid], |r| r.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            drop(stmt);

            let mut deleted = 0usize;
            if from_index < ids.len() {
                for mid in &ids[from_index..] {
                    deleted += tx.execute(
                        "DELETE FROM chat_messages WHERE id = ?1 AND session_id = ?2 AND user_id = ?3",
                        params![mid, sid, uid],
                    )?;
                }
            }
            tx.execute(
                "UPDATE chat_sessions SET updated_at = ?1 WHERE id = ?2 AND user_id = ?3",
                params![now, sid, uid],
            )?;
            tx.commit()?;
            Ok(Some(deleted))
        })
        .await?;

    let Some(deleted) = deleted_opt else {
        return Err(AppError::NotFound("Chat session not found".to_string()));
    };
    Ok(Json(TruncateChatResponse {
        success: true,
        deleted,
    }))
}

async fn delete_single_message(
    user: AuthUser,
    State(state): State<AppState>,
    Path(message_id): Path<String>,
) -> AppResult<Json<Value>> {
    require_write(&user)?;
    if let Some(s) = state.chat_agent.streams.get(&message_id) {
        if s.user_id == user.id {
            s.cancel_token.cancel();
        }
    }
    let uid = user.id;
    let changes = state
        .db
        .call(move |conn| {
            let n = conn.execute(
                "DELETE FROM chat_messages WHERE id = ?1 AND user_id = ?2",
                params![message_id, uid],
            )?;
            Ok(n)
        })
        .await?;
    if changes == 0 {
        return Err(AppError::NotFound("Chat message not found".to_string()));
    }
    Ok(Json(json!({ "success": true })))
}

async fn export_chat_session(
    user: AuthUser,
    State(state): State<AppState>,
    Path((session_id, raw_format)): Path<(String, String)>,
) -> AppResult<Response> {
    let uid = user.id;
    let sid = session_id;
    let loaded = state
        .db
        .call(move |conn| {
            let title_opt: Option<String> = conn
                .query_row(
                    "SELECT title FROM chat_sessions WHERE id = ?1 AND user_id = ?2",
                    params![sid, uid],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(title) = title_opt else {
                return Ok(None);
            };

            let mut stmt = conn.prepare(
                "SELECT id, role, content, thinking_content, citations_json, created_at
                 FROM chat_messages
                 WHERE session_id = ?1 AND user_id = ?2
                 ORDER BY created_at ASC, rowid ASC",
            )?;
            let msgs = stmt
                .query_map(params![sid, uid], |r| {
                    let cits_raw: Option<String> = r.get(4)?;
                    let citations = cits_raw
                        .as_deref()
                        .and_then(|s| serde_json::from_str::<Value>(s).ok());
                    Ok(ExportChatMessage {
                        id: r.get(0)?,
                        role: r.get(1)?,
                        content: r.get(2)?,
                        thinking_content: r.get(3)?,
                        citations,
                        created_at: r.get(5)?,
                    })
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(Some((title, msgs)))
        })
        .await?;

    let Some((title, messages)) = loaded else {
        return Err(AppError::NotFound("Chat session not found".to_string()));
    };

    let format = ExportFormat::from_str(&raw_format).map_err(AppError::BadRequest)?;
    if !format.is_chat_supported() {
        return Err(AppError::BadRequest(format!(
            "Format '{format}' is not supported for chat export; supported: pdf, docx, html, md, json"
        )));
    }

    let title_clone = title.clone();
    let bytes = tokio::task::spawn_blocking(move || {
        ExportService::export_chat(&title_clone, &messages, format)
    })
    .await
    .map_err(|e| AppError::Internal(format!("Export task panicked: {e}")))?
    .map_err(|e| AppError::Internal(format!("Chat export failed: {e}")))?;

    let filename = sanitize_download_filename(&title, "chat-export", format.extension());
    let mut resp = Response::new(Body::from(bytes));
    *resp.status_mut() = StatusCode::OK;
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(format.mime_type()),
    );
    resp.headers_mut()
        .insert(header::CONTENT_DISPOSITION, content_disposition_attachment(&filename));
    resp.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(resp)
}
