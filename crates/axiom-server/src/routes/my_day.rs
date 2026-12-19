use crate::db::now_iso;
use crate::error::{AppError, AppResult};
use crate::middleware::auth::AuthUser;
use crate::services::projects::{load_primary_project_links, PrimaryProjectLink};
use crate::state::AppState;
use axum::extract::State;
use axum::routing::{get, post};
use axum::{Json, Router};
use axiom_shared::{
    AccountStatsDto, AccountType, ActionItemDto, ActionKind, ActionStatus, CalendarEventDto,
    Classification, DailyPlanDto, EmailAddressDto, EmailListItemDto, GenerateDailyPlanRequest,
    MyDayProjectGroupDto, MyDayResponseDto, Priority, Sentiment, SlaReminderDto, SubtaskKind,
    SubtaskStatus,
};
use chrono::{Days, FixedOffset, SecondsFormat, Utc};
use rusqlite::params;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::str::FromStr;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", get(get_my_day))
        .route("/plan", post(generate_plan))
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

fn priority_rank(p: Priority) -> u8 {
    match p {
        Priority::High => 0,
        Priority::Medium => 1,
        Priority::Low => 2,
    }
}

/// Moves every email-sourced action whose email has a primary project link out of
/// `actions` into `(project, subtask)` groups, preserving the incoming order for
/// both the remaining flat list and the groups (first appearance = group order).
fn extract_project_groups(
    actions: &mut Vec<ActionItemDto>,
    links: &HashMap<String, PrimaryProjectLink>,
) -> Vec<MyDayProjectGroupDto> {
    let mut groups: Vec<MyDayProjectGroupDto> = Vec::new();
    let mut group_emails: Vec<HashSet<String>> = Vec::new();
    let mut index: HashMap<(String, Option<String>), usize> = HashMap::new();
    let mut remaining = Vec::with_capacity(actions.len());

    for item in actions.drain(..) {
        let link = if item.source_type == "email" {
            links.get(&item.source_id)
        } else {
            None
        };
        let Some(link) = link else {
            remaining.push(item);
            continue;
        };
        let key = (link.project_id.clone(), link.subtask_id.clone());
        let idx = *index.entry(key).or_insert_with(|| {
            let is_general = link.subtask_id.is_none();
            groups.push(MyDayProjectGroupDto {
                project_id: link.project_id.clone(),
                project_name: link.project_name.clone(),
                project_color: link.project_color.clone(),
                subtask_id: link.subtask_id.clone(),
                subtask_title: if is_general {
                    "General".to_string()
                } else {
                    link.subtask_title.clone().unwrap_or_default()
                },
                subtask_kind: if is_general {
                    SubtaskKind::Workstream
                } else {
                    link.subtask_kind
                        .as_deref()
                        .and_then(|k| SubtaskKind::from_str(k).ok())
                        .unwrap_or_default()
                },
                subtask_status: link
                    .subtask_status
                    .as_deref()
                    .and_then(|s| SubtaskStatus::from_str(s).ok()),
                next_step: link.subtask_next_step.clone().unwrap_or_default(),
                needs_review: false,
                earliest_deadline: None,
                max_priority: Priority::Low,
                email_count: 0,
                action_count: 0,
                actions: Vec::new(),
            });
            group_emails.push(HashSet::new());
            groups.len() - 1
        });
        let g = &mut groups[idx];
        g.needs_review |= link.needs_review;
        if let Some(dl) = item.deadline_at.as_deref() {
            if g.earliest_deadline.as_deref().is_none_or(|cur| dl < cur) {
                g.earliest_deadline = Some(dl.to_string());
            }
        }
        if priority_rank(item.priority) < priority_rank(g.max_priority) {
            g.max_priority = item.priority;
        }
        group_emails[idx].insert(item.source_id.clone());
        g.email_count = group_emails[idx].len() as i64;
        g.action_count += 1;
        g.actions.push(item);
    }

    *actions = remaining;
    groups
}

async fn get_my_day(
    user: AuthUser,
    State(state): State<AppState>,
) -> AppResult<Json<MyDayResponseDto>> {
    let settings = state
        .settings
        .get_user_settings_dto(&user.id)
        .await
        .unwrap_or_default();
    let offset = FixedOffset::east_opt(settings.timezone_offset_minutes.clamp(-720, 840) * 60)
        .unwrap_or_else(|| FixedOffset::east_opt(3 * 3600).unwrap());
    let now_utc = Utc::now();
    let now_iso_s = now_utc.to_rfc3339_opts(SecondsFormat::Millis, true);
    let local_now = now_utc.with_timezone(&offset);
    let local_date = local_now.format("%Y-%m-%d").to_string();
    let today_start_utc_iso = local_now
        .date_naive()
        .and_hms_opt(0, 0, 0)
        .and_then(|ndt| ndt.and_local_timezone(offset).single())
        .map(|dt| dt.with_timezone(&Utc).to_rfc3339_opts(SecondsFormat::Millis, true))
        .unwrap_or_else(|| format!("{local_date}T00:00:00.000Z"));
    let tomorrow_date_naive = local_now
        .date_naive()
        .checked_add_days(Days::new(1))
        .unwrap_or_else(|| local_now.date_naive());
    let tomorrow_start_utc_iso = tomorrow_date_naive
        .and_hms_opt(0, 0, 0)
        .and_then(|ndt| ndt.and_local_timezone(offset).single())
        .map(|dt| dt.with_timezone(&Utc).to_rfc3339_opts(SecondsFormat::Millis, true))
        .unwrap_or_else(|| format!("{}T00:00:00.000Z", tomorrow_date_naive.format("%Y-%m-%d")));

    let mut daily_plan = state
        .digest
        .load_cached_daily_plan(&user.id, &local_date)
        .await
        .unwrap_or(None);

    let group_by_project = settings.group_my_day_by_project;
    let uid = user.id.clone();
    let wake_ts = now_iso();
    let now_cmp = now_iso_s;
    let today_cutoff = today_start_utc_iso;
    let tomorrow_cutoff = tomorrow_start_utc_iso;
    let local_date_q = local_date.clone();

    let (
        unread_count,
        today_received_count,
        pending_analysis_count,
        failed_analysis_count,
        overdue_actions,
        focus_today_actions,
        waiting_follow_ups,
        quick_reply_emails,
        accounts,
        today_meetings,
        has_projects,
        overdue_project_groups,
        focus_project_groups,
        open_action_ids,
    ) = state
        .db
        .call(move |conn| {
            let _ = conn.execute(
                "UPDATE action_items
                 SET status = 'todo', snooze_until = NULL, updated_at = ?1
                 WHERE user_id = ?2 AND status = 'snoozed' AND snooze_until IS NOT NULL AND snooze_until <= ?1",
                params![wake_ts, uid],
            );

            let unread_count: i64 = conn.query_row(
                "SELECT COUNT(*) FROM emails
                 WHERE user_id = ?1 AND is_trashed = 0 AND is_archived = 0 AND is_sent_by_me = 0
                   AND is_read = 0 AND COALESCE(classification, '') != 'spam'",
                params![uid],
                |r| r.get(0),
            )?;

            let today_received_count: i64 = conn.query_row(
                "SELECT COUNT(*) FROM emails
                 WHERE user_id = ?1 AND is_trashed = 0 AND is_sent_by_me = 0 AND received_at >= ?2",
                params![uid, today_cutoff],
                |r| r.get(0),
            )?;

            let pending_analysis_count: i64 = conn.query_row(
                "SELECT COUNT(*) FROM emails
                 WHERE user_id = ?1 AND is_trashed = 0 AND analysis_status IN ('pending', 'processing')",
                params![uid],
                |r| r.get(0),
            )?;

            let failed_analysis_count: i64 = conn.query_row(
                "SELECT COUNT(*) FROM emails
                 WHERE user_id = ?1 AND is_trashed = 0 AND analysis_status = 'failed'",
                params![uid],
                |r| r.get(0),
            )?;

            // Load reminders map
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
            let mut rem_map: HashMap<String, Vec<SlaReminderDto>> = HashMap::new();
            for rr in rem_rows {
                let dto = rr?;
                if let Some(ref aid) = dto.action_item_id {
                    rem_map.entry(aid.clone()).or_default().push(dto);
                }
            }

            // Load open todo action items (excluding trashed source emails)
            let mut a_stmt = conn.prepare(
                "SELECT a.id, a.user_id, a.source_type, a.source_id, a.account_id,
                        a.kind, a.title, a.details, a.assignee, a.priority, a.status,
                        a.snooze_until, a.deadline_at, a.completed_at, a.created_at, a.updated_at,
                        e.from_address, e.from_name, e.to_json, e.subject, e.snippet,
                        e.received_at, e.is_sent_by_me
                 FROM action_items a
                 LEFT JOIN emails e ON a.source_type = 'email' AND e.id = a.source_id AND e.user_id = a.user_id AND e.is_trashed = 0
                 WHERE a.user_id = ?1
                   AND a.status = 'todo'
                   AND (a.source_type != 'email' OR e.id IS NOT NULL)
                 ORDER BY COALESCE(a.deadline_at, '9999') ASC,
                          CASE a.priority WHEN 'high' THEN 0 WHEN 'medium' THEN 1 ELSE 2 END ASC,
                          COALESCE(e.received_at, a.created_at) DESC",
            )?;
            let a_rows = a_stmt.query_map(params![uid], |r| {
                let id: String = r.get(0)?;
                let kind_s: String = r.get(5)?;
                let prio_s: String = r.get(9)?;
                let status_s: String = r.get(10)?;
                let from_address: Option<String> = r.get(16)?;
                let to_json: Option<String> = r.get(18)?;
                let to_summary = format_to_summary(to_json.as_deref());
                let is_sent_i: Option<i64> = r.get(22)?;
                Ok(ActionItemDto {
                    id,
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

            let mut overdue = Vec::new();
            let mut focus = Vec::new();
            let mut follow_ups = Vec::new();
            let mut open_action_ids: HashSet<String> = HashSet::new();
            for row in a_rows {
                let mut item = row?;
                open_action_ids.insert(item.id.clone());
                if let Some(rems) = rem_map.remove(&item.id) {
                    item.sla_reminders = rems;
                }
                let is_overdue = item
                    .deadline_at
                    .as_deref()
                    .map(|dl| {
                        let d = dl.trim();
                        if d.len() == 10 {
                            d < local_date_q.as_str()
                        } else {
                            d < now_cmp.as_str()
                        }
                    })
                    .unwrap_or(false);
                if is_overdue {
                    overdue.push(item);
                } else if item.kind == ActionKind::FollowUp {
                    follow_ups.push(item);
                } else {
                    focus.push(item);
                }
            }
            let has_projects = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM projects WHERE user_id = ?1 AND status != 'archived')",
                params![uid],
                |r| r.get::<_, i64>(0),
            )? != 0;
            // Group project-linked actions BEFORE the cap so duplicates never crowd out unrelated tasks.
            let (overdue_groups, focus_groups) = if group_by_project && has_projects {
                let links = load_primary_project_links(conn, &uid)?;
                (
                    extract_project_groups(&mut overdue, &links),
                    extract_project_groups(&mut focus, &links),
                )
            } else {
                (Vec::new(), Vec::new())
            };

            focus.truncate(25);
            follow_ups.truncate(20);

            // Quick reply emails: unread actionable or high-priority emails
            let mut e_stmt = conn.prepare(
                "SELECT id, account_id, thread_id, folder_name, from_address, from_name,
                        to_json, subject, snippet, is_read, is_starred,
                        is_archived, is_trashed, is_sent_by_me, received_at,
                        classification, priority, sentiment, ai_summary, ai_analysis_json,
                        analysis_status, has_attachments, created_at,
                        (length(trim(COALESCE(draft_reply, ''))) > 0) AS has_draft
                 FROM emails
                 WHERE user_id = ?1
                   AND is_trashed = 0
                   AND is_archived = 0
                   AND is_sent_by_me = 0
                   AND is_read = 0
                   AND (classification = 'actionable' OR priority = 'high')
                 ORDER BY CASE COALESCE(priority, 'medium') WHEN 'high' THEN 0 WHEN 'medium' THEN 1 ELSE 2 END ASC,
                          received_at DESC
                 LIMIT 10",
            )?;
            let e_rows = e_stmt.query_map(params![uid], |r| {
                let to_json: String = r.get(6)?;
                let class_str: Option<String> = r.get(15)?;
                let prio_str: Option<String> = r.get(16)?;
                let sent_str: Option<String> = r.get(17)?;
                let ai_json: Option<String> = r.get(19)?;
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
                    classification: class_str.as_deref().and_then(|s| Classification::from_str(s).ok()),
                    priority: prio_str.as_deref().and_then(|s| Priority::from_str(s).ok()),
                    sentiment: sent_str.as_deref().and_then(|s| Sentiment::from_str(s).ok()),
                    ai_summary: r.get(18)?,
                    analysis_status: r.get(20)?,
                    has_attachments: r.get::<_, i64>(21)? != 0,
                    has_draft: r.get::<_, i64>(23)? != 0,
                    labels: extract_labels(ai_json.as_deref()),
                    created_at: r.get(22)?,
                })
            })?;
            let mut quick_emails = Vec::new();
            for row in e_rows {
                quick_emails.push(row?);
            }

            // Connected accounts health summary
            let mut acct_stmt = conn.prepare(
                "SELECT a.id, a.email_address, a.display_name, a.provider_type, a.is_enabled,
                        a.last_sync_at, a.last_error,
                        (SELECT COUNT(*) FROM emails e WHERE e.account_id = a.id AND e.is_trashed = 0)
                 FROM email_accounts a
                 WHERE a.user_id = ?1
                 ORDER BY a.created_at ASC",
            )?;
            let acct_rows = acct_stmt.query_map(params![uid], |r| {
                let ptype_s: String = r.get(3)?;
                Ok(AccountStatsDto {
                    id: r.get(0)?,
                    email_address: r.get(1)?,
                    display_name: r.get(2)?,
                    provider_type: AccountType::from_str(&ptype_s).unwrap_or(AccountType::Imap),
                    is_enabled: r.get::<_, i64>(4)? != 0,
                    last_sync_at: r.get(5)?,
                    last_error: r.get(6)?,
                    email_count: r.get(7)?,
                })
            })?;
            let mut accts = Vec::new();
            for row in acct_rows {
                accts.push(row?);
            }

            // Active .ics calendar meetings overlapping local today (excluding cancelled & trashed emails)
            let mut m_stmt = conn.prepare(
                "SELECT c.id, c.email_id, c.ics_uid, c.title, c.start_at, c.end_at,
                        c.all_day, c.location, c.organizer, c.status, e.account_id
                 FROM calendar_events c
                 JOIN emails e ON e.id = c.email_id AND e.user_id = c.user_id
                 WHERE c.user_id = ?1
                   AND e.is_trashed = 0
                   AND c.status != 'cancelled'
                   AND (
                       (c.all_day = 1 AND (
                           (c.end_at IS NOT NULL AND substr(c.end_at, 1, 10) > substr(c.start_at, 1, 10)
                            AND substr(c.start_at, 1, 10) <= ?2 AND substr(c.end_at, 1, 10) > ?2)
                           OR
                           ((c.end_at IS NULL OR substr(c.end_at, 1, 10) <= substr(c.start_at, 1, 10))
                            AND substr(c.start_at, 1, 10) = ?2)
                       ))
                       OR
                       (c.all_day = 0 AND c.start_at < ?4 AND COALESCE(c.end_at, c.start_at) >= ?3)
                   )
                 ORDER BY c.all_day DESC, c.start_at ASC",
            )?;
            let m_rows = m_stmt.query_map(
                params![uid, local_date_q, today_cutoff, tomorrow_cutoff],
                |r| {
                    Ok(CalendarEventDto {
                        id: r.get(0)?,
                        email_id: r.get(1)?,
                        account_id: r.get(10)?,
                        ics_uid: r.get(2)?,
                        title: r.get(3)?,
                        start_at: r.get(4)?,
                        end_at: r.get(5)?,
                        all_day: r.get::<_, i64>(6)? != 0,
                        location: r.get(7)?,
                        organizer: r.get(8)?,
                        status: r.get(9)?,
                    })
                },
            )?;
            let mut meetings = Vec::new();
            for row in m_rows {
                meetings.push(row?);
            }

            Ok((
                unread_count,
                today_received_count,
                pending_analysis_count,
                failed_analysis_count,
                overdue,
                focus,
                follow_ups,
                quick_emails,
                accts,
                meetings,
                has_projects,
                overdue_groups,
                focus_groups,
                open_action_ids,
            ))
        })
        .await?;

    // Drop any cached daily_plan focus blocks whose referenced action_item is no longer open
    // so marking a Daily Plan task Done removes it immediately on reload.
    if let Some(ref mut plan) = daily_plan {
        plan.top_focus.retain(|b| {
            b.action_id
                .as_deref()
                .map(|aid| open_action_ids.contains(aid))
                .unwrap_or(true)
        });
    }

    Ok(Json(MyDayResponseDto {
        local_date,
        unread_count,
        today_received_count,
        pending_analysis_count,
        failed_analysis_count,
        overdue_actions,
        focus_today_actions,
        waiting_follow_ups,
        quick_reply_emails,
        accounts,
        daily_plan,
        today_meetings,
        has_projects,
        group_by_project,
        overdue_project_groups,
        focus_project_groups,
    }))
}

async fn generate_plan(
    user: AuthUser,
    State(state): State<AppState>,
    Json(req): Json<GenerateDailyPlanRequest>,
) -> AppResult<Json<DailyPlanDto>> {
    if !user.role.can_write() {
        return Err(AppError::Forbidden("Write permission required".to_string()));
    }
    let plan = state
        .digest
        .generate_daily_plan(&user.id, req.force_regenerate, req.send_notification)
        .await?;
    Ok(Json(plan))
}
