use crate::db::now_iso;
use crate::error::{AppError, AppResult};
use crate::middleware::auth::AuthUser;
use crate::state::AppState;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{patch, post};
use axum::{Json, Router};
use axiom_shared::{
    fold_for_search, ActionItemDto, ActionKind, ActionKindCountsDto, ActionStatus,
    ActionsListResponseDto, ActionsQuery, BulkActionResponse, BulkActionsIdsRequest,
    BulkActionsRequest, CreateActionRequest, CreateSlaReminderRequest, EmailAddressDto, Priority,
    SlaReminderDto, UpdateActionRequest,
};
use chrono::{DateTime, Duration as ChronoDuration, NaiveDate, SecondsFormat, Utc};
use rusqlite::{params, types::Value as SqlValue, OptionalExtension, TransactionBehavior};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::str::FromStr;
use uuid::Uuid;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", axum::routing::get(list_actions).post(create_action))
        .route("/bulk", patch(bulk_actions).delete(bulk_delete_actions))
        .route("/{id}", patch(update_action).delete(delete_action))
        .route("/{id}/sla", post(create_sla_reminder))
}

fn format_to_summary(to_json: Option<&str>) -> Option<String> {
    let raw = to_json?.trim();
    if raw.is_empty() {
        return None;
    }
    let addrs: Vec<EmailAddressDto> = serde_json::from_str(raw).unwrap_or_default();
    if addrs.is_empty() {
        return None;
    }
    let joined: Vec<String> = addrs
        .into_iter()
        .filter(|a| !a.address.trim().is_empty())
        .map(|a| {
            if let Some(n) = a.name.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                format!("{n} <{}>", a.address.trim())
            } else {
                a.address.trim().to_string()
            }
        })
        .collect();
    if joined.is_empty() {
        None
    } else {
        Some(joined.join(", "))
    }
}

fn parse_action_timestamp(raw: &str) -> AppResult<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(AppError::BadRequest("Timestamp cannot be empty".to_string()));
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Ok(dt
            .with_timezone(&Utc)
            .to_rfc3339_opts(SecondsFormat::Millis, true));
    }
    if let Ok(d) = NaiveDate::parse_from_str(trimmed, "%Y-%m-%d") {
        let dt = DateTime::<Utc>::from_naive_utc_and_offset(
            d.and_hms_opt(9, 0, 0).unwrap(),
            Utc,
        );
        return Ok(dt.to_rfc3339_opts(SecondsFormat::Millis, true));
    }
    if let Ok(ndt) = chrono::NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%dT%H:%M") {
        let dt = DateTime::<Utc>::from_naive_utc_and_offset(ndt, Utc);
        return Ok(dt.to_rfc3339_opts(SecondsFormat::Millis, true));
    }
    if let Ok(ndt) = chrono::NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%dT%H:%M:%S") {
        let dt = DateTime::<Utc>::from_naive_utc_and_offset(ndt, Utc);
        return Ok(dt.to_rfc3339_opts(SecondsFormat::Millis, true));
    }
    Err(AppError::BadRequest(format!(
        "Invalid date/time '{trimmed}': expected RFC 3339 or YYYY-MM-DD"
    )))
}

fn fetch_action_dto(
    conn: &rusqlite::Connection,
    user_id: &str,
    action_id: &str,
) -> rusqlite::Result<Option<ActionItemDto>> {
    let row = conn
        .query_row(
            "SELECT a.id, a.user_id, a.source_type, a.source_id, a.account_id,
                    a.kind, a.title, a.details, a.assignee, a.priority, a.status,
                    a.snooze_until, a.deadline_at, a.completed_at, a.created_at, a.updated_at,
                    e.from_address, e.from_name, e.to_json, e.subject, e.snippet,
                    e.received_at, e.is_sent_by_me
             FROM action_items a
             LEFT JOIN emails e ON a.source_type = 'email' AND e.id = a.source_id AND e.user_id = a.user_id AND e.is_trashed = 0
             WHERE a.id = ?1 AND a.user_id = ?2",
            params![action_id, user_id],
            |r| {
                let kind_s: String = r.get(5)?;
                let prio_s: String = r.get(9)?;
                let status_s: String = r.get(10)?;
                let from_address: Option<String> = r.get(16)?;
                let to_json: Option<String> = r.get(18)?;
                let to_summary = format_to_summary(to_json.as_deref());
                let is_sent_i: Option<i64> = r.get(22)?;
                Ok(ActionItemDto {
                    id: r.get(0)?,
                    user_id: r.get(1)?,
                    source_type: r.get(2)?,
                    source_id: r.get(3)?,
                    account_id: r.get(4)?,
                    kind: ActionKind::from_str(&kind_s).unwrap_or(ActionKind::Inbound),
                    title: r.get(6)?,
                    details: r.get(7)?,
                    assignee: r.get(8)?,
                    priority: Priority::from_str(&prio_s).unwrap_or(Priority::Medium),
                    status: ActionStatus::from_str(&status_s).unwrap_or(ActionStatus::Todo),
                    snooze_until: r.get(11)?,
                    deadline_at: r.get(12)?,
                    completed_at: r.get(13)?,
                    created_at: r.get(14)?,
                    updated_at: r.get(15)?,
                    from_address: from_address.clone(),
                    from_name: r.get(17)?,
                    to_summary: to_summary.clone(),
                    email_from: from_address,
                    email_to: to_summary,
                    email_subject: r.get(19)?,
                    email_snippet: r.get(20)?,
                    email_received_at: r.get(21)?,
                    is_sent_by_me: is_sent_i.unwrap_or(0) != 0,
                    sla_reminders: Vec::new(),
                })
            },
        )
        .optional()?;

    let Some(mut item) = row else {
        return Ok(None);
    };

    let mut rem_stmt = conn.prepare(
        "SELECT id, user_id, action_item_id, email_id, remind_at, escalated, fired_at, created_at
         FROM sla_reminders
         WHERE user_id = ?1 AND action_item_id = ?2
         ORDER BY remind_at ASC",
    )?;
    let rem_rows = rem_stmt.query_map(params![user_id, action_id], |r| {
        Ok(SlaReminderDto {
            id: r.get(0)?,
            user_id: r.get(1)?,
            action_item_id: r.get(2)?,
            email_id: r.get(3)?,
            remind_at: r.get(4)?,
            escalated: r.get::<_, i64>(5)? != 0,
            fired_at: r.get(6)?,
            created_at: r.get(7)?,
        })
    })?;
    for r in rem_rows {
        item.sla_reminders.push(r?);
    }

    Ok(Some(item))
}

async fn list_actions(
    user: AuthUser,
    State(state): State<AppState>,
    Query(q): Query<ActionsQuery>,
) -> AppResult<Json<ActionsListResponseDto>> {
    let status_filter = match q.status.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        None | Some("all") => None,
        Some(s) => {
            let parsed = ActionStatus::from_str(s)
                .map_err(|_| AppError::BadRequest(format!("Invalid action status filter '{s}'")))?;
            Some(parsed)
        }
    };

    let kind_filter = match q.kind.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        None | Some("all") => None,
        Some(k) => {
            let parsed = ActionKind::from_str(k)
                .map_err(|_| AppError::BadRequest(format!("Invalid action kind filter '{k}'")))?;
            Some(parsed)
        }
    };

    let account_filter = q
        .account_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let search_folded = q
        .search
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(fold_for_search);

    let uid = user.id.clone();
    let now_wake = now_iso();
    let (all_items, mut rem_map) = state
        .db
        .call(move |conn| {
            let _ = conn.execute(
                "UPDATE action_items
                 SET status = 'todo', snooze_until = NULL, updated_at = ?1
                 WHERE user_id = ?2 AND status = 'snoozed' AND snooze_until IS NOT NULL AND snooze_until <= ?1",
                params![now_wake, uid],
            );
            let mut stmt = conn.prepare(
                "SELECT a.id, a.user_id, a.source_type, a.source_id, a.account_id,
                        a.kind, a.title, a.details, a.assignee, a.priority, a.status,
                        a.snooze_until, a.deadline_at, a.completed_at, a.created_at, a.updated_at,
                        e.from_address, e.from_name, e.to_json, e.subject, e.snippet,
                        e.received_at, e.is_sent_by_me
                 FROM action_items a
                 LEFT JOIN emails e ON a.source_type = 'email' AND e.id = a.source_id AND e.user_id = a.user_id AND e.is_trashed = 0
                 WHERE a.user_id = ?1
                   AND (a.source_type != 'email' OR e.id IS NOT NULL)
                 ORDER BY COALESCE(e.received_at, a.created_at) DESC, a.created_at DESC",
            )?;
            let rows = stmt.query_map(params![uid], |r| {
                let kind_s: String = r.get(5)?;
                let prio_s: String = r.get(9)?;
                let status_s: String = r.get(10)?;
                let from_address: Option<String> = r.get(16)?;
                let to_json: Option<String> = r.get(18)?;
                let to_summary = format_to_summary(to_json.as_deref());
                let is_sent_i: Option<i64> = r.get(22)?;
                Ok(ActionItemDto {
                    id: r.get(0)?,
                    user_id: r.get(1)?,
                    source_type: r.get(2)?,
                    source_id: r.get(3)?,
                    account_id: r.get(4)?,
                    kind: ActionKind::from_str(&kind_s).unwrap_or(ActionKind::Inbound),
                    title: r.get(6)?,
                    details: r.get(7)?,
                    assignee: r.get(8)?,
                    priority: Priority::from_str(&prio_s).unwrap_or(Priority::Medium),
                    status: ActionStatus::from_str(&status_s).unwrap_or(ActionStatus::Todo),
                    snooze_until: r.get(11)?,
                    deadline_at: r.get(12)?,
                    completed_at: r.get(13)?,
                    created_at: r.get(14)?,
                    updated_at: r.get(15)?,
                    from_address: from_address.clone(),
                    from_name: r.get(17)?,
                    to_summary: to_summary.clone(),
                    email_from: from_address,
                    email_to: to_summary,
                    email_subject: r.get(19)?,
                    email_snippet: r.get(20)?,
                    email_received_at: r.get(21)?,
                    is_sent_by_me: is_sent_i.unwrap_or(0) != 0,
                    sla_reminders: Vec::new(),
                })
            })?;
            let mut items = Vec::new();
            for row in rows {
                items.push(row?);
            }

            let mut rem_stmt = conn.prepare(
                "SELECT id, user_id, action_item_id, email_id, remind_at, escalated, fired_at, created_at
                 FROM sla_reminders
                 WHERE user_id = ?1 AND action_item_id IS NOT NULL
                 ORDER BY remind_at ASC",
            )?;
            let rem_rows = rem_stmt.query_map(params![uid], |r| {
                Ok(SlaReminderDto {
                    id: r.get(0)?,
                    user_id: r.get(1)?,
                    action_item_id: r.get(2)?,
                    email_id: r.get(3)?,
                    remind_at: r.get(4)?,
                    escalated: r.get::<_, i64>(5)? != 0,
                    fired_at: r.get(6)?,
                    created_at: r.get(7)?,
                })
            })?;
            let mut map: HashMap<String, Vec<SlaReminderDto>> = HashMap::new();
            for r in rem_rows {
                let dto = r?;
                if let Some(ref aid) = dto.action_item_id {
                    map.entry(aid.clone()).or_default().push(dto);
                }
            }
            Ok((items, map))
        })
        .await?;

    let now_s = now_iso();
    let mut pre_kind_items = Vec::new();
    let mut counts = ActionKindCountsDto::default();

    for mut item in all_items {
        if let Some(ref aid) = account_filter {
            if item.account_id.as_deref() != Some(aid.as_str()) {
                continue;
            }
        }
        if let Some(st) = status_filter {
            if item.status != st {
                continue;
            }
        }
        if let Some(ref needle) = search_folded {
            let hay = [
                item.title.as_str(),
                item.details.as_deref().unwrap_or(""),
                item.assignee.as_deref().unwrap_or(""),
                item.email_subject.as_deref().unwrap_or(""),
                item.from_address.as_deref().unwrap_or(""),
                item.from_name.as_deref().unwrap_or(""),
                item.to_summary.as_deref().unwrap_or(""),
            ]
            .join(" ");
            if !fold_for_search(&hay).contains(needle) {
                continue;
            }
        }

        if let Some(rems) = rem_map.remove(&item.id) {
            item.sla_reminders = rems;
        }

        match item.kind {
            ActionKind::Inbound => counts.inbound += 1,
            ActionKind::Commitment => counts.commitment += 1,
            ActionKind::FollowUp => counts.follow_up += 1,
        }
        if item.status == ActionStatus::Todo {
            if let Some(ref dl) = item.deadline_at {
                if dl.as_str() < now_s.as_str() {
                    counts.overdue += 1;
                }
            }
        }

        pre_kind_items.push(item);
    }

    let filtered: Vec<ActionItemDto> = if let Some(kf) = kind_filter {
        pre_kind_items
            .into_iter()
            .filter(|a| a.kind == kf)
            .collect()
    } else {
        pre_kind_items
    };

    let total = filtered.len() as i64;
    let offset = q.offset.unwrap_or(0).max(0) as usize;
    let limit = q.limit.unwrap_or(200).clamp(1, 500) as usize;
    let paged = filtered.into_iter().skip(offset).take(limit).collect();

    Ok(Json(ActionsListResponseDto {
        actions: paged,
        total,
        counts,
    }))
}

async fn create_action(
    user: AuthUser,
    State(state): State<AppState>,
    Json(req): Json<CreateActionRequest>,
) -> AppResult<(StatusCode, Json<ActionItemDto>)> {
    if !user.role.can_write() {
        return Err(AppError::Forbidden("Write permission required".to_string()));
    }
    let title = req.title.trim().to_string();
    if title.is_empty() {
        return Err(AppError::BadRequest(
            "Action title cannot be empty".to_string(),
        ));
    }
    let details = req
        .details
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let kind = req.kind.unwrap_or(ActionKind::Inbound);
    let priority = req.priority.unwrap_or(Priority::Medium);
    let deadline_at = match req
        .deadline_at
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => Some(parse_action_timestamp(raw)?),
        None => None,
    };
    let account_id_req = req
        .account_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let email_id_req = req
        .email_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    let action_id = Uuid::new_v4().to_string();
    let uid = user.id.clone();
    let aid_db = action_id.clone();
    let now = now_iso();

    let created: Result<Option<ActionItemDto>, AppError> = state
        .db
        .call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let (src_type, src_id, resolved_acct_id, rem_email_id) =
                if let Some(ref eid) = email_id_req {
                    let email_acct: Option<String> = tx
                        .query_row(
                            "SELECT account_id FROM emails WHERE id = ?1 AND user_id = ?2 AND is_trashed = 0",
                            params![eid, uid],
                            |r| r.get(0),
                        )
                        .optional()?;
                    let Some(e_acct) = email_acct else {
                        return Ok(Err(AppError::NotFound("Email not found".to_string())));
                    };
                    (
                        "email",
                        eid.clone(),
                        account_id_req.or(Some(e_acct)),
                        Some(eid.clone()),
                    )
                } else {
                    ("manual", aid_db.clone(), account_id_req, None)
                };

            tx.execute(
                "INSERT INTO action_items (
                    id, user_id, source_type, source_id, account_id,
                    kind, title, details, assignee, priority, status,
                    deadline_at, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, NULL, ?9, 'todo', ?10, ?11, ?11)",
                params![
                    aid_db,
                    uid,
                    src_type,
                    src_id,
                    resolved_acct_id,
                    kind.as_str(),
                    title,
                    details,
                    priority.as_str(),
                    deadline_at,
                    now,
                ],
            )?;

            if let Some(ref dl) = deadline_at {
                let rem_id = Uuid::new_v4().to_string();
                tx.execute(
                    "INSERT INTO sla_reminders (
                        id, user_id, action_item_id, email_id, remind_at, escalated, created_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, 0, ?6)",
                    params![rem_id, uid, aid_db, rem_email_id, dl, now],
                )?;
            }

            let dto = fetch_action_dto(&tx, &uid, &aid_db)?;
            tx.commit()?;
            Ok(Ok(dto))
        })
        .await?;

    let created = created?;

    let Some(dto) = created else {
        return Err(AppError::Internal(
            "Failed loading newly created action item".to_string(),
        ));
    };

    state
        .audit
        .record(
            Some(&user.id),
            "ACTION_CREATED",
            "action_item",
            Some(&action_id),
            json!({ "title": dto.title, "priority": dto.priority.as_str() }),
        )
        .await;

    state.ws.emit_to_user(
        &user.id,
        "actions:updated",
        json!({ "actionId": action_id }),
    );
    state.sla.notify_wake();

    Ok((StatusCode::CREATED, Json(dto)))
}

async fn bulk_actions(
    user: AuthUser,
    State(state): State<AppState>,
    Json(req): Json<BulkActionsRequest>,
) -> AppResult<Json<BulkActionResponse>> {
    if !user.role.can_write() {
        return Err(AppError::Forbidden("Write permission required".to_string()));
    }
    let clean_ids: Vec<String> = req
        .ids
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if clean_ids.is_empty() {
        return Err(AppError::BadRequest(
            "At least one action ID is required".to_string(),
        ));
    }

    let op = if let Some(ref act) = req.action {
        let lower = act.trim().to_ascii_lowercase();
        match lower.as_str() {
            "done" | "todo" | "snoozed" | "delete" => lower,
            other => {
                return Err(AppError::BadRequest(format!(
                    "Unsupported bulk action '{other}'"
                )));
            }
        }
    } else if let Some(st) = req.status {
        st.as_str().to_string()
    } else {
        return Err(AppError::BadRequest(
            "Either 'action' or 'status' is required".to_string(),
        ));
    };

    let snooze_until_norm = match req
        .snooze_until
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => Some(parse_action_timestamp(raw)?),
        None => {
            if op == "snoozed" {
                Some(
                    (Utc::now() + ChronoDuration::hours(24))
                        .to_rfc3339_opts(SecondsFormat::Millis, true),
                )
            } else {
                None
            }
        }
    };

    let uid = user.id.clone();
    let mut seen_ids = std::collections::HashSet::new();
    let ids: Vec<String> = clean_ids
        .into_iter()
        .filter(|s| seen_ids.insert(s.clone()))
        .collect();
    let op_db = op.clone();
    let now = now_iso();

    let updated = state
        .db
        .call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let mut count = 0usize;
            for id in ids {
                let trimmed_id = id.trim();
                if trimmed_id.is_empty() {
                    continue;
                }
                if op_db == "delete" {
                    count += tx.execute(
                        "DELETE FROM action_items WHERE id = ?1 AND user_id = ?2",
                        params![trimmed_id, uid],
                    )?;
                } else {
                    let completed_at: Option<String> = if op_db == "done" {
                        Some(now.clone())
                    } else {
                        None
                    };
                    let snooze_val: Option<String> = if op_db == "snoozed" {
                        snooze_until_norm.clone()
                    } else {
                        None
                    };
                    let ch = tx.execute(
                        "UPDATE action_items
                         SET status = ?1, completed_at = ?2, snooze_until = ?3, updated_at = ?4
                         WHERE id = ?5 AND user_id = ?6",
                        params![op_db, completed_at, snooze_val, now, trimmed_id, uid],
                    )?;
                    if ch > 0 {
                        if op_db == "done" {
                            tx.execute(
                                "UPDATE sla_reminders SET fired_at = ?1
                                 WHERE action_item_id = ?2 AND user_id = ?3 AND fired_at IS NULL",
                                params![now, trimmed_id, uid],
                            )?;
                        } else if op_db == "snoozed" {
                            if let Some(ref snz) = snooze_until_norm {
                                tx.execute(
                                    "UPDATE sla_reminders SET remind_at = ?1, fired_at = NULL
                                     WHERE action_item_id = ?2 AND user_id = ?3",
                                    params![snz, trimmed_id, uid],
                                )?;
                            }
                        }
                    }
                    count += ch;
                }
            }
            tx.commit()?;
            Ok(count)
        })
        .await?;

    state
        .audit
        .record(
            Some(&user.id),
            if op == "delete" {
                "ACTION_BULK_DELETED"
            } else {
                "ACTION_BULK_UPDATED"
            },
            "action_item",
            None,
            json!({ "action": op, "count": updated }),
        )
        .await;

    state
        .ws
        .emit_to_user(&user.id, "actions:updated", json!({ "updated": updated }));
    state.sla.notify_wake();

    Ok(Json(BulkActionResponse {
        success: true,
        updated,
        count: updated,
    }))
}

async fn bulk_delete_actions(
    user: AuthUser,
    State(state): State<AppState>,
    Json(req): Json<BulkActionsIdsRequest>,
) -> AppResult<Json<BulkActionResponse>> {
    bulk_actions(
        user,
        State(state),
        Json(BulkActionsRequest {
            ids: req.ids,
            action: Some("delete".to_string()),
            status: None,
            snooze_until: None,
        }),
    )
    .await
}

async fn update_action(
    user: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<UpdateActionRequest>,
) -> AppResult<Json<ActionItemDto>> {
    if !user.role.can_write() {
        return Err(AppError::Forbidden("Write permission required".to_string()));
    }

    if let Some(ref t) = req.title {
        if t.trim().is_empty() {
            return Err(AppError::BadRequest("Action title cannot be empty".to_string()));
        }
    }

    let deadline_patch: Option<Option<String>> = match req.deadline_at {
        None => None,
        Some(None) => Some(None),
        Some(Some(raw)) => {
            if raw.trim().is_empty() {
                Some(None)
            } else {
                Some(Some(parse_action_timestamp(&raw)?))
            }
        }
    };

    let snooze_patch: Option<Option<String>> = match req.snooze_until {
        None => None,
        Some(None) => Some(None),
        Some(Some(raw)) => {
            if raw.trim().is_empty() {
                Some(None)
            } else {
                Some(Some(parse_action_timestamp(&raw)?))
            }
        }
    };

    let uid = user.id.clone();
    let aid = id.clone();
    let now = now_iso();

    let updated = state
        .db
        .call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let existing: Option<(String, Option<String>, Option<String>)> = tx
                .query_row(
                    "SELECT status, snooze_until, completed_at FROM action_items WHERE id = ?1 AND user_id = ?2",
                    params![aid, uid],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;

            let Some((cur_status, cur_snooze, cur_completed)) = existing else {
                return Ok(None);
            };

            let next_status = req
                .status
                .map(|s| s.as_str().to_string())
                .unwrap_or(cur_status);

            let mut next_completed = cur_completed;
            let mut next_snooze = match snooze_patch {
                Some(ref v) => v.clone(),
                None => cur_snooze,
            };

            if req.status.is_some() {
                match next_status.as_str() {
                    "done" => {
                        next_completed = Some(now.clone());
                        next_snooze = None;
                    }
                    "todo" => {
                        next_completed = None;
                        if snooze_patch.is_none() {
                            next_snooze = None;
                        }
                    }
                    "snoozed" => {
                        next_completed = None;
                        if next_snooze.is_none() {
                            next_snooze = Some(
                                (Utc::now() + ChronoDuration::hours(24))
                                    .to_rfc3339_opts(SecondsFormat::Millis, true),
                            );
                        }
                    }
                    _ => {}
                }
            }

            let mut sets = vec![
                "status = ?".to_string(),
                "completed_at = ?".to_string(),
                "snooze_until = ?".to_string(),
                "updated_at = ?".to_string(),
            ];
            let mut bind: Vec<SqlValue> = vec![
                SqlValue::Text(next_status.clone()),
                next_completed
                    .clone()
                    .map(SqlValue::Text)
                    .unwrap_or(SqlValue::Null),
                next_snooze
                    .clone()
                    .map(SqlValue::Text)
                    .unwrap_or(SqlValue::Null),
                SqlValue::Text(now.clone()),
            ];

            if let Some(ref title) = req.title {
                sets.push("title = ?".to_string());
                bind.push(SqlValue::Text(title.trim().to_string()));
            }
            if let Some(ref details) = req.details {
                sets.push("details = ?".to_string());
                let trimmed = details.trim();
                bind.push(if trimmed.is_empty() {
                    SqlValue::Null
                } else {
                    SqlValue::Text(trimmed.to_string())
                });
            }
            if let Some(ref assignee) = req.assignee {
                sets.push("assignee = ?".to_string());
                let trimmed = assignee.trim();
                bind.push(if trimmed.is_empty() {
                    SqlValue::Null
                } else {
                    SqlValue::Text(trimmed.to_string())
                });
            }
            if let Some(prio) = req.priority {
                sets.push("priority = ?".to_string());
                bind.push(SqlValue::Text(prio.as_str().to_string()));
            }
            if let Some(ref dl_opt) = deadline_patch {
                sets.push("deadline_at = ?".to_string());
                bind.push(
                    dl_opt
                        .clone()
                        .map(SqlValue::Text)
                        .unwrap_or(SqlValue::Null),
                );
            }

            let id_idx = bind.len() + 1;
            let uid_idx = bind.len() + 2;
            bind.push(SqlValue::Text(aid.clone()));
            bind.push(SqlValue::Text(uid.clone()));

            let sql = format!(
                "UPDATE action_items SET {} WHERE id = ?{id_idx} AND user_id = ?{uid_idx}",
                sets.join(", ")
            );
            tx.execute(&sql, rusqlite::params_from_iter(bind.iter()))?;

            if let Some(Some(ref new_dl)) = deadline_patch {
                tx.execute(
                    "UPDATE sla_reminders SET remind_at = ?1, fired_at = NULL
                     WHERE action_item_id = ?2 AND user_id = ?3",
                    params![new_dl, aid, uid],
                )?;
            }
            if next_status == "done" {
                tx.execute(
                    "UPDATE sla_reminders SET fired_at = ?1
                     WHERE action_item_id = ?2 AND user_id = ?3 AND fired_at IS NULL",
                    params![now, aid, uid],
                )?;
            } else if next_status == "snoozed" {
                if let Some(ref snz) = next_snooze {
                    tx.execute(
                        "UPDATE sla_reminders SET remind_at = ?1, fired_at = NULL
                         WHERE action_item_id = ?2 AND user_id = ?3",
                        params![snz, aid, uid],
                    )?;
                }
            }

            let dto = fetch_action_dto(&tx, &uid, &aid)?;
            tx.commit()?;
            Ok(dto)
        })
        .await?;

    let Some(dto) = updated else {
        return Err(AppError::NotFound("Action item not found".to_string()));
    };

    state
        .audit
        .record(
            Some(&user.id),
            "ACTION_UPDATED",
            "action_item",
            Some(&id),
            json!({ "status": dto.status.as_str() }),
        )
        .await;

    state
        .ws
        .emit_to_user(&user.id, "actions:updated", json!({ "actionId": id }));
    state.sla.notify_wake();

    Ok(Json(dto))
}

async fn delete_action(
    user: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<Json<Value>> {
    if !user.role.can_write() {
        return Err(AppError::Forbidden("Write permission required".to_string()));
    }
    let uid = user.id.clone();
    let aid = id.clone();
    let deleted = state
        .db
        .call(move |conn| {
            let ch = conn.execute(
                "DELETE FROM action_items WHERE id = ?1 AND user_id = ?2",
                params![aid, uid],
            )?;
            Ok(ch > 0)
        })
        .await?;

    if !deleted {
        return Err(AppError::NotFound("Action item not found".to_string()));
    }

    state
        .audit
        .record(
            Some(&user.id),
            "ACTION_DELETED",
            "action_item",
            Some(&id),
            json!({}),
        )
        .await;
    state
        .ws
        .emit_to_user(&user.id, "actions:updated", json!({ "deletedId": id }));

    Ok(Json(json!({ "success": true })))
}

async fn create_sla_reminder(
    user: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<CreateSlaReminderRequest>,
) -> AppResult<(StatusCode, Json<SlaReminderDto>)> {
    if !user.role.can_write() {
        return Err(AppError::Forbidden("Write permission required".to_string()));
    }

    let remind_at = parse_action_timestamp(&req.remind_at)?;
    let escalated = req.escalated.unwrap_or(false);
    let uid = user.id.clone();
    let aid = id.clone();
    let rem_id = Uuid::new_v4().to_string();
    let now = now_iso();

    let created = state
        .db
        .call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let src: Option<(String, String)> = tx
                .query_row(
                    "SELECT source_type, source_id FROM action_items WHERE id = ?1 AND user_id = ?2",
                    params![aid, uid],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let Some((source_type, source_id)) = src else {
                return Ok(None);
            };

            let email_id = if source_type == "email" {
                tx.query_row(
                    "SELECT id FROM emails WHERE id = ?1 AND user_id = ?2 AND is_trashed = 0",
                    params![source_id, uid],
                    |r| r.get::<_, String>(0),
                )
                .optional()?
            } else {
                None
            };

            tx.execute(
                "INSERT INTO sla_reminders (id, user_id, action_item_id, email_id, remind_at, escalated, fired_at, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, ?7)",
                params![
                    rem_id,
                    uid,
                    aid,
                    email_id,
                    remind_at,
                    if escalated { 1i64 } else { 0i64 },
                    now
                ],
            )?;
            tx.commit()?;

            Ok(Some(SlaReminderDto {
                id: rem_id,
                user_id: uid,
                action_item_id: Some(aid),
                email_id,
                remind_at,
                escalated,
                fired_at: None,
                created_at: now,
            }))
        })
        .await?;

    let Some(dto) = created else {
        return Err(AppError::NotFound("Action item not found".to_string()));
    };

    state
        .audit
        .record(
            Some(&user.id),
            "SLA_REMINDER_CREATED",
            "sla_reminder",
            Some(&dto.id),
            json!({ "actionItemId": id, "remindAt": dto.remind_at, "escalated": dto.escalated }),
        )
        .await;

    state
        .ws
        .emit_to_user(&user.id, "actions:updated", json!({ "actionId": id }));
    state.sla.notify_wake();

    Ok((StatusCode::CREATED, Json(dto)))
}
