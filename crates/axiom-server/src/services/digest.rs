use crate::db::{now_iso, DbPool};
use crate::error::{AppError, AppResult};
use crate::services::ai::{self, AiService, ChatGenerationOptions};
use crate::services::ai_queue::TaskUserContext;
use crate::services::audit::AuditService;
use crate::services::export::{
    ExportActionRow, ExportContactRow, ExportEmailRow, ExportService, ReportBundle,
};
use crate::services::notifications::{escape_html, is_in_quiet_hours_at, NotificationDispatcher};
use crate::services::projects::{load_primary_project_links, PrimaryProjectLink};
use crate::services::settings::SettingsService;
use crate::services::webhooks::NotificationAttachment;
use axiom_shared::{
    truncate_utf8_safe, DailyPlanBlockDto, DailyPlanDto, ExportFormat, Priority, TaskPriority,
};
use chrono::{DateTime, Datelike, Duration as ChronoDuration, FixedOffset, Timelike, Utc};
use rusqlite::{params, OptionalExtension, TransactionBehavior};
use serde_json::{json, Value};
use std::str::FromStr;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DigestKind {
    Daily,
    Weekly,
}

impl DigestKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Daily => "daily",
            Self::Weekly => "weekly",
        }
    }

    pub fn job_type(&self) -> &'static str {
        match self {
            Self::Daily => "digest_daily",
            Self::Weekly => "digest_weekly",
        }
    }

    pub fn lookback_days(&self) -> i64 {
        match self {
            Self::Daily => 1,
            Self::Weekly => 7,
        }
    }

    pub fn period_key(&self, dt: DateTime<Utc>) -> String {
        match self {
            Self::Daily => dt.format("%Y-%m-%d").to_string(),
            Self::Weekly => dt.format("%G-W%V").to_string(),
        }
    }
}

pub fn cron_matches_now(expr: &str, dt: DateTime<Utc>) -> bool {
    let trimmed = expr.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("off") {
        return false;
    }
    let parts: Vec<&str> = trimmed.split_whitespace().collect();
    if parts.len() != 5 {
        return false;
    }

    let minute = dt.minute();
    let hour = dt.hour();
    let dom = dt.day();
    let month = dt.month();
    let dow = dt.weekday().num_days_from_sunday(); // 0 = Sun, 1 = Mon, ...

    cron_field_matches(parts[0], minute, 0, 59, false)
        && cron_field_matches(parts[1], hour, 0, 23, false)
        && cron_field_matches(parts[2], dom, 1, 31, false)
        && cron_field_matches(parts[3], month, 1, 12, false)
        && cron_field_matches(parts[4], dow, 0, 7, true)
}

fn cron_field_matches(field: &str, value: u32, min: u32, max: u32, is_dow: bool) -> bool {
    for part in field.split(',') {
        let p = part.trim();
        if p.is_empty() {
            continue;
        }
        let (range_part, step) = if let Some((l, r)) = p.split_once('/') {
            let Ok(st) = r.trim().parse::<u32>() else {
                return false;
            };
            if st == 0 {
                return false;
            }
            (l.trim(), Some(st))
        } else {
            (p, None)
        };

        let matched = if range_part == "*" {
            if let Some(st) = step {
                value.saturating_sub(min).is_multiple_of(st)
            } else {
                true
            }
        } else if let Some((a_s, b_s)) = range_part.split_once('-') {
            let (Ok(a), Ok(b)) = (a_s.trim().parse::<u32>(), b_s.trim().parse::<u32>()) else {
                return false;
            };
            if a < min || b > max || a > b {
                return false;
            }
            let check_val = if is_dow && value == 0 && b == 7 { 7 } else { value };
            if check_val < a || check_val > b {
                false
            } else if let Some(st) = step {
                (check_val - a).is_multiple_of(st)
            } else {
                true
            }
        } else {
            let Ok(exact) = range_part.parse::<u32>() else {
                return false;
            };
            let normalized_exact = if is_dow && exact == 7 { 0 } else { exact };
            if let Some(st) = step {
                value >= normalized_exact && (value - normalized_exact).is_multiple_of(st)
            } else {
                value == normalized_exact
            }
        };

        if matched {
            return true;
        }
    }
    false
}

/// Returns whether a schedule has already become due today (for Quiet Hours deferral catch-up).
fn cron_due_after_quiet_hours(
    expr: &str,
    dt: DateTime<Utc>,
    quiet_start: u8,
    quiet_end: u8,
) -> Option<DigestKind> {
    let trimmed = expr.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("off") {
        return None;
    }
    let parts: Vec<&str> = trimmed.split_whitespace().collect();
    if parts.len() != 5 {
        return None;
    }

    let kind = if parts[4] == "*" {
        DigestKind::Daily
    } else {
        DigestKind::Weekly
    };

    if cron_matches_now(trimmed, dt) {
        return Some(kind);
    }

    let sched_min = parts[0].parse::<u32>().ok()?;
    let sched_hour = parts[1].parse::<u32>().ok()?;
    if parts[2] != "*" || parts[3] != "*" || sched_hour > 23 || sched_min > 59 {
        return None;
    }

    let scheduled_was_quiet = is_in_quiet_hours_at(quiet_start, quiet_end, sched_hour as u8);
    if !scheduled_was_quiet {
        return None;
    }
    if is_in_quiet_hours_at(quiet_start, quiet_end, dt.hour() as u8) {
        return None;
    }

    let same_day_weekday_ok =
        cron_field_matches(parts[4], dt.weekday().num_days_from_sunday(), 0, 7, true);
    let now_past_schedule =
        dt.hour() > sched_hour || (dt.hour() == sched_hour && dt.minute() >= sched_min);
    if same_day_weekday_ok && now_past_schedule {
        return Some(kind);
    }

    // Midnight-wrapping Quiet Hours catch-up (e.g. 22:00..07:00 with evening schedule 23:00)
    if quiet_start > quiet_end && (sched_hour as u8) >= quiet_start {
        let prev_dt = dt - ChronoDuration::days(1);
        let prev_day_weekday_ok =
            cron_field_matches(parts[4], prev_dt.weekday().num_days_from_sunday(), 0, 7, true);
        let after_quiet_end_today =
            (dt.hour() as u8) >= quiet_end && (dt.hour() as u8) < quiet_start;
        if prev_day_weekday_ok && after_quiet_end_today {
            return Some(kind);
        }
    }

    None
}

#[derive(Debug, Clone)]
pub enum DigestOutcome {
    DeferredQuietHours,
    AlreadySent {
        period_key: String,
    },
    Sent {
        channels_sent: usize,
        telegram_chat_ids_sent: Vec<i64>,
        summary_html: String,
        pdf_bytes: Vec<u8>,
        filename: String,
    },
}

#[derive(Clone)]
pub struct DigestService {
    db: DbPool,
    settings: SettingsService,
    audit: AuditService,
    notifications: NotificationDispatcher,
    ai: Option<AiService>,
}

impl DigestService {
    pub fn new(
        db: DbPool,
        settings: SettingsService,
        audit: AuditService,
        notifications: NotificationDispatcher,
    ) -> Self {
        Self {
            db,
            settings,
            audit,
            notifications,
            ai: None,
        }
    }

    pub fn with_ai(mut self, ai: AiService) -> Self {
        self.ai = Some(ai);
        self
    }

    /// Shifts a UTC timestamp into the user's configured local wall-clock (`timezoneOffsetMinutes`, default `180` = TRT)
    /// represented on a `DateTime<Utc>` carrier so hour/date/cron checks run in the user's local timezone.
    pub async fn user_local_clock(&self, user_id: &str, utc_now: DateTime<Utc>) -> DateTime<Utc> {
        let offset_mins = self
            .settings
            .get_user_settings_dto(user_id)
            .await
            .map(|s| s.timezone_offset_minutes)
            .unwrap_or(180);
        let offset = FixedOffset::east_opt(offset_mins.clamp(-720, 840) * 60)
            .unwrap_or_else(|| FixedOffset::east_opt(3 * 3600).unwrap());
        DateTime::<Utc>::from_naive_utc_and_offset(
            utc_now.with_timezone(&offset).naive_local(),
            Utc,
        )
    }

    pub async fn tomorrow_local_morning_utc_iso(
        &self,
        user_id: &str,
        utc_now: DateTime<Utc>,
    ) -> (String, String, String) {
        let offset_mins = self
            .settings
            .get_user_settings_dto(user_id)
            .await
            .map(|s| s.timezone_offset_minutes)
            .unwrap_or(180);
        let offset = FixedOffset::east_opt(offset_mins.clamp(-720, 840) * 60)
            .unwrap_or_else(|| FixedOffset::east_opt(3 * 3600).unwrap());
        let local_today = utc_now.with_timezone(&offset).date_naive();
        let local_tomorrow = local_today + ChronoDuration::days(1);
        let today_ymd = local_today.format("%Y-%m-%d").to_string();
        let tomorrow_ymd = local_tomorrow.format("%Y-%m-%d").to_string();
        let remind_utc = local_tomorrow
            .and_hms_opt(9, 0, 0)
            .and_then(|ndt| ndt.and_local_timezone(offset).single())
            .map(|dt| {
                let candidate = dt.with_timezone(&Utc);
                if candidate <= utc_now {
                    (utc_now + ChronoDuration::hours(12))
                        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
                } else {
                    candidate.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
                }
            })
            .unwrap_or_else(|| {
                (utc_now + ChronoDuration::hours(24))
                    .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
            });
        (today_ymd, tomorrow_ymd, remind_utc)
    }

    pub fn format_daily_plan_html(plan: &DailyPlanDto) -> String {
        let mut html = format!(
            "☀️ <b>My Day — Executive Plan ({})</b>\n\n{}",
            escape_html(&plan.plan_date),
            escape_html(&plan.executive_summary),
        );
        if !plan.top_focus.is_empty() {
            html.push_str("\n\n<b>🎯 Priority Schedule:</b>");
            for (idx, b) in plan.top_focus.iter().enumerate() {
                let icon = match b.priority {
                    Priority::High => "🔴",
                    Priority::Medium => "🟡",
                    Priority::Low => "🔵",
                };
                html.push_str(&format!(
                    "\n\n{}. {} <b>[{}] {}</b>\n<i>{}</i>",
                    idx + 1,
                    icon,
                    escape_html(&b.time_label),
                    escape_html(&b.title),
                    escape_html(&b.rationale),
                ));
            }
        }
        truncate_utf8_safe(&html, 3900).to_string()
    }

    pub async fn load_cached_daily_plan(
        &self,
        user_id: &str,
        plan_date: &str,
    ) -> AppResult<Option<DailyPlanDto>> {
        let uid = user_id.to_string();
        let pd = plan_date.to_string();
        self.db
            .call(move |conn| {
                let row: Option<(String, String, i64, String)> = conn
                    .query_row(
                        "SELECT executive_summary, blocks_json, sent_via_channels, generated_at
                         FROM daily_plans
                         WHERE user_id = ?1 AND plan_date = ?2",
                        params![uid, pd],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                    )
                    .optional()?;
                let Some((summary, blocks_str, sent_i, gen_at)) = row else {
                    return Ok(None);
                };
                let blocks: Vec<DailyPlanBlockDto> =
                    serde_json::from_str(&blocks_str).unwrap_or_default();
                Ok(Some(DailyPlanDto {
                    plan_date: pd,
                    executive_summary: summary,
                    top_focus: blocks,
                    generated_at: gen_at,
                    sent_via_channels: sent_i != 0,
                }))
            })
            .await
            .map_err(Into::into)
    }

    pub async fn generate_daily_plan(
        &self,
        user_id: &str,
        force_regenerate: bool,
        send_notification: bool,
    ) -> AppResult<DailyPlanDto> {
        let settings = self.settings.get_user_settings_dto(user_id).await?;
        let offset = FixedOffset::east_opt(settings.timezone_offset_minutes.clamp(-720, 840) * 60)
            .unwrap_or_else(|| FixedOffset::east_opt(3 * 3600).unwrap());
        let now_utc = Utc::now();
        let now_iso_s = now_utc.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let local_now = now_utc.with_timezone(&offset);
        let plan_date = local_now.format("%Y-%m-%d").to_string();
        let is_turkish = settings.language.trim().eq_ignore_ascii_case("tr");

        if !force_regenerate {
            if let Some(mut cached) = self.load_cached_daily_plan(user_id, &plan_date).await? {
                if send_notification && !cached.sent_via_channels {
                    let html = Self::format_daily_plan_html(&cached);
                    let sent = self
                        .notifications
                        .broadcast_to_user(
                            user_id,
                            &html,
                            Some("My Day — Daily Executive Plan"),
                            None,
                            None,
                            false,
                        )
                        .await
                        .unwrap_or(0);
                    if sent > 0 {
                        cached.sent_via_channels = true;
                        let uid_u = user_id.to_string();
                        let pd_u = plan_date.clone();
                        let _ = self
                            .db
                            .call(move |conn| {
                                conn.execute(
                                    "UPDATE daily_plans SET sent_via_channels = 1 WHERE user_id = ?1 AND plan_date = ?2",
                                    params![uid_u, pd_u],
                                )?;
                                Ok(())
                            })
                            .await;
                    }
                }
                return Ok(cached);
            }
        }

        // Gather open todo actions (excluding trashed emails), top unread non-spam emails, and today's .ics meetings
        let uid_q = user_id.to_string();
        let wake_ts = now_iso_s.clone();
        let today_start_utc = local_now
            .date_naive()
            .and_hms_opt(0, 0, 0)
            .and_then(|ndt| ndt.and_local_timezone(offset).single())
            .map(|dt| dt.with_timezone(&Utc).to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
            .unwrap_or_else(|| format!("{plan_date}T00:00:00.000Z"));
        let tomorrow_naive = local_now
            .date_naive()
            .checked_add_days(chrono::Days::new(1))
            .unwrap_or_else(|| local_now.date_naive());
        let tomorrow_start_utc = tomorrow_naive
            .and_hms_opt(0, 0, 0)
            .and_then(|ndt| ndt.and_local_timezone(offset).single())
            .map(|dt| dt.with_timezone(&Utc).to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
            .unwrap_or_else(|| format!("{}T00:00:00.000Z", tomorrow_naive.format("%Y-%m-%d")));
        let plan_date_q = plan_date.clone();
        let group_by_project = settings.group_my_day_by_project;
        #[allow(clippy::type_complexity)]
        let (todo_actions, unread_emails, today_meetings): (
            Vec<(String, String, String, String, Option<String>, Option<String>)>,
            Vec<(String, String, String, String, String, String)>,
            Vec<(String, String, Option<String>, bool, Option<String>)>,
        ) = self
            .db
            .call(move |conn| {
                let _ = conn.execute(
                    "UPDATE action_items
                     SET status = 'todo', snooze_until = NULL, updated_at = ?1
                     WHERE user_id = ?2 AND status = 'snoozed' AND snooze_until IS NOT NULL AND snooze_until <= ?1",
                    params![wake_ts, uid_q],
                );
                // When grouping by project, fetch all open actions so duplicates are collapsed
                // BEFORE the 25-item cap (otherwise unrelated tasks get crowded out).
                let limit_clause = if group_by_project { "" } else { "LIMIT 25" };
                let mut a_stmt = conn.prepare(&format!(
                    "SELECT a.id, a.kind, a.title, a.priority, a.deadline_at, e.subject, a.source_type, a.source_id
                     FROM action_items a
                     LEFT JOIN emails e ON a.source_type = 'email' AND e.id = a.source_id AND e.user_id = a.user_id AND e.is_trashed = 0
                     WHERE a.user_id = ?1
                       AND a.status = 'todo'
                       AND (a.source_type != 'email' OR e.id IS NOT NULL)
                     ORDER BY COALESCE(a.deadline_at, '9999') ASC,
                              CASE a.priority WHEN 'high' THEN 0 WHEN 'medium' THEN 1 ELSE 2 END ASC,
                              a.created_at DESC
                     {limit_clause}"
                ))?;
                let a_rows = a_stmt.query_map(params![uid_q], |r| {
                    Ok(PlanActionRow {
                        id: r.get(0)?,
                        kind: r.get(1)?,
                        title: r.get(2)?,
                        priority: r.get(3)?,
                        deadline_at: r.get(4)?,
                        subject: r.get(5)?,
                        source_type: r.get(6)?,
                        source_id: r.get(7)?,
                    })
                })?;
                let mut raw_acts = Vec::new();
                for r in a_rows {
                    raw_acts.push(r?);
                }
                if group_by_project {
                    let links = load_primary_project_links(conn, &uid_q)?;
                    raw_acts = collapse_project_plan_actions(raw_acts, &links, is_turkish);
                    raw_acts.truncate(25);
                }
                let acts: Vec<_> = raw_acts
                    .into_iter()
                    .map(|a| (a.id, a.kind, a.title, a.priority, a.deadline_at, a.subject))
                    .collect();

                let mut e_stmt = conn.prepare(
                    "SELECT id, from_name, from_address, subject, COALESCE(classification, 'informational'), COALESCE(priority, 'medium'), COALESCE(ai_summary, snippet, '')
                     FROM emails
                     WHERE user_id = ?1
                       AND is_trashed = 0
                       AND is_archived = 0
                       AND is_sent_by_me = 0
                       AND is_read = 0
                       AND COALESCE(classification, '') NOT IN ('spam', 'marketing', 'newsletter')
                     ORDER BY CASE COALESCE(priority, 'medium') WHEN 'high' THEN 0 WHEN 'medium' THEN 1 ELSE 2 END ASC,
                              received_at DESC
                     LIMIT 12",
                )?;
                let e_rows = e_stmt.query_map(params![uid_q], |r| {
                    let fnm: String = r.get(1)?;
                    let fad: String = r.get(2)?;
                    let sender = if fnm.trim().is_empty() {
                        fad
                    } else {
                        format!("{fnm} <{fad}>")
                    };
                    Ok((
                        r.get(0)?,
                        sender,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                    ))
                })?;
                let mut ems = Vec::new();
                for r in e_rows {
                    ems.push(r?);
                }

                let mut m_stmt = conn.prepare(
                    "SELECT c.title, c.start_at, c.end_at, c.all_day, c.location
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
                    params![uid_q, plan_date_q, today_start_utc, tomorrow_start_utc],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get::<_, i64>(3)? != 0,
                            r.get(4)?,
                        ))
                    },
                )?;
                let mut mtgs = Vec::new();
                for r in m_rows {
                    mtgs.push(r?);
                }
                Ok((acts, ems, mtgs))
            })
            .await?;

        let is_deadline_overdue = |dl_opt: Option<&str>| -> bool {
            dl_opt
                .map(|dl| {
                    let d = dl.trim();
                    if d.len() == 10 {
                        d < plan_date.as_str()
                    } else {
                        d < now_iso_s.as_str()
                    }
                })
                .unwrap_or(false)
        };

        // Build deterministic fallback first so we always have a rock-solid baseline
        let overdue_count = todo_actions
            .iter()
            .filter(|a| is_deadline_overdue(a.4.as_deref()))
            .count();

        let mut fallback_blocks: Vec<DailyPlanBlockDto> = Vec::new();
        for (aid, kind, title, prio_s, dl_opt, subj_opt) in todo_actions.iter().take(6) {
            let is_overdue = is_deadline_overdue(dl_opt.as_deref());
            let time_label = if is_overdue {
                if is_turkish { "Gecikmiş Öncelik" } else { "Overdue Priority" }.to_string()
            } else if kind == "follow_up" {
                if is_turkish { "Takip" } else { "Follow-Up" }.to_string()
            } else if prio_s == "high" {
                if is_turkish { "Sabah Odağı" } else { "Morning Focus" }.to_string()
            } else {
                if is_turkish { "Bugün" } else { "Today" }.to_string()
            };
            let rationale = match (dl_opt.as_deref(), subj_opt.as_deref()) {
                (Some(dl), Some(subj)) => format!(
                    "{}: {} ({})",
                    if is_turkish { "Son tarih" } else { "Deadline" },
                    truncate_utf8_safe(dl, 10),
                    truncate_utf8_safe(subj, 60)
                ),
                (None, Some(subj)) => format!(
                    "{}: {}",
                    if is_turkish { "Kaynak e-posta" } else { "From email" },
                    truncate_utf8_safe(subj, 70)
                ),
                (Some(dl), None) => format!(
                    "{}: {}",
                    if is_turkish { "Son tarih" } else { "Deadline" },
                    truncate_utf8_safe(dl, 10)
                ),
                (None, None) => if is_turkish {
                    "Açık görev listenizde öncelikli adım.".to_string()
                } else {
                    "Prioritized from your open tasks.".to_string()
                },
            };
            fallback_blocks.push(DailyPlanBlockDto {
                time_label,
                title: title.clone(),
                rationale,
                priority: Priority::from_str(prio_s).unwrap_or(Priority::Medium),
                action_id: Some(aid.clone()),
                email_id: None,
            });
        }

        if fallback_blocks.len() < 6 {
            for (eid, sender, subj, _cls, prio_s, summary) in
                unread_emails.iter().take(6 - fallback_blocks.len())
            {
                fallback_blocks.push(DailyPlanBlockDto {
                    time_label: if is_turkish {
                        "Hızlı Yanıt".to_string()
                    } else {
                        "Quick Reply".to_string()
                    },
                    title: format!(
                        "{}: {}",
                        if is_turkish { "İncele ve Yanıtla" } else { "Review & Reply" },
                        truncate_utf8_safe(subj, 70)
                    ),
                    rationale: format!(
                        "{} — {}",
                        truncate_utf8_safe(sender, 40),
                        truncate_utf8_safe(summary, 90)
                    ),
                    priority: Priority::from_str(prio_s).unwrap_or(Priority::Medium),
                    action_id: None,
                    email_id: Some(eid.clone()),
                });
            }
        }

        let fallback_summary = if todo_actions.is_empty() && unread_emails.is_empty() {
            if is_turkish {
                "Harika görünüyorsunuz — bekleyen acil göreviniz veya okunmamış önemli e-postanız bulunmuyor.".to_string()
            } else {
                "You are all caught up — no pending tasks or unread priority emails require your attention right now.".to_string()
            }
        } else if is_turkish {
            format!(
                "Bugün odaklanmanız gereken {} açık görev ({} gecikmiş) ve {} okunmamış önemli e-posta var. Önce gecikmiş ve yüksek öncelikli maddeleri tamamlayıp ardından hızlı yanıtları kapatmanız önerilir.",
                todo_actions.len(),
                overdue_count,
                unread_emails.len()
            )
        } else {
            format!(
                "You have {} open action item(s) ({} overdue) and {} unread priority email(s). Start with overdue and high-priority commitments first, then clear quick email replies.",
                todo_actions.len(),
                overdue_count,
                unread_emails.len()
            )
        };

        let (mut executive_summary, mut top_focus) = (fallback_summary, fallback_blocks);

        // Try AI synthesis if a provider is configured and there are items to plan
        if !(todo_actions.is_empty() && unread_emails.is_empty() && today_meetings.is_empty()) {
            if let Some(ref ai_svc) = self.ai {
                if ai_svc.has_configured_provider(user_id).await {
                    let mut ctx_buf = format!("Local Date: {plan_date}\n");
                    if !today_meetings.is_empty() {
                        ctx_buf.push_str("\nFIXED CALENDAR MEETINGS TODAY (schedule focus blocks around these):\n");
                        for (title, start_iso, end_iso, all_day, loc) in &today_meetings {
                            let when = if *all_day {
                                "All Day".to_string()
                            } else {
                                let st = chrono::DateTime::parse_from_rfc3339(start_iso)
                                    .map(|d| d.with_timezone(&offset).format("%H:%M").to_string())
                                    .unwrap_or_else(|_| start_iso.clone());
                                match end_iso.as_deref().and_then(|e| chrono::DateTime::parse_from_rfc3339(e).ok()) {
                                    Some(ed) => format!("{st}–{}", ed.with_timezone(&offset).format("%H:%M")),
                                    None => st,
                                }
                            };
                            let loc_s = loc.as_deref().map(|l| format!(" @ {l}")).unwrap_or_default();
                            ctx_buf.push_str(&format!("- [{when}] {title}{loc_s}\n"));
                        }
                    }
                    ctx_buf.push_str("\nOPEN ACTION ITEMS:\n");
                    for (aid, kind, title, prio, dl, subj) in &todo_actions {
                        let dl_str = dl.as_deref().unwrap_or("none");
                        let src_str = subj.as_deref().unwrap_or("manual task");
                        ctx_buf.push_str(&format!(
                            "- [actionId={aid}] ({kind}, priority={prio}, deadline={dl_str}) {title} [source: {src_str}]\n"
                        ));
                    }
                    ctx_buf.push_str("\nUNREAD IMPORTANT EMAILS:\n");
                    for (eid, sender, subj, cls, prio, sum) in &unread_emails {
                        ctx_buf.push_str(&format!(
                            "- [emailId={eid}] ({cls}, priority={prio}) From: {sender} | Subject: {subj} | Summary: {}\n",
                            truncate_utf8_safe(sum, 180)
                        ));
                    }

                    let lang_rule = if is_turkish {
                        "Write executiveSummary, timeLabel, title, and rationale in clear, natural Turkish."
                    } else {
                        "Write executiveSummary, timeLabel, title, and rationale in concise, natural English."
                    };
                    let sys_prompt = format!(
                        "You are Axiom, a personal executive assistant planning the user's day from their emails and tasks.\n\
                         {lang_rule}\n\
                         Return ONLY valid JSON with this exact schema:\n\
                         {{\n\
                           \"executiveSummary\": \"2-3 warm, concrete sentences summarizing today's priorities and recommended sequence\",\n\
                           \"topFocus\": [\n\
                             {{\n\
                               \"timeLabel\": \"First Priority | Morning Focus | Quick Reply | Afternoon | Follow-Up\",\n\
                               \"title\": \"Actionable step title\",\n\
                               \"rationale\": \"1 short sentence explaining why now\",\n\
                               \"priority\": \"high\" | \"medium\" | \"low\",\n\
                               \"actionId\": \"exact actionId if from OPEN ACTION ITEMS, else null\",\n\
                               \"emailId\": \"exact emailId if from UNREAD IMPORTANT EMAILS, else null\"\n\
                             }}\n\
                           ]\n\
                         }}\n\
                         Include 3 to 7 ordered items in topFocus. Prioritize overdue deadlines first, then high-priority commitments, quick high-value email replies, and follow-ups."
                    );

                    if let Ok(raw_resp) = ai_svc
                        .chat_completion(
                            user_id,
                            None,
                            ChatGenerationOptions {
                                prompt: ctx_buf,
                                system_instruction: Some(sys_prompt),
                                json_mode: true,
                                temperature: Some(0.3),
                                max_tokens: Some(2048),
                                priority: TaskPriority::High,
                                task_type: "daily_plan".to_string(),
                                description: format!("Plan My Day ({plan_date})"),
                                user_context: Some(TaskUserContext {
                                    user_id: Some(user_id.to_string()),
                                    username: user_id.to_string(),
                                }),
                                timeout_ms: Some(45_000),
                            },
                        )
                        .await
                    {
                        let cleaned = ai::strip_think_tags(&raw_resp);
                        if let Some(parsed) = parse_json_object_loose(&cleaned) {
                            if let Some(sum) = parsed
                                .get("executiveSummary")
                                .and_then(|v| v.as_str())
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                            {
                                executive_summary = sum.to_string();
                            }
                            if let Some(arr) = parsed.get("topFocus").and_then(|v| v.as_array()) {
                                let valid_action_ids: std::collections::HashSet<&str> =
                                    todo_actions.iter().map(|a| a.0.as_str()).collect();
                                let valid_email_ids: std::collections::HashSet<&str> =
                                    unread_emails.iter().map(|e| e.0.as_str()).collect();
                                let mut ai_blocks = Vec::new();
                                for item in arr.iter().take(8) {
                                    let Some(title) = item
                                        .get("title")
                                        .and_then(|v| v.as_str())
                                        .map(str::trim)
                                        .filter(|s| !s.is_empty())
                                    else {
                                        continue;
                                    };
                                    let time_label = item
                                        .get("timeLabel")
                                        .and_then(|v| v.as_str())
                                        .map(str::trim)
                                        .filter(|s| !s.is_empty())
                                        .unwrap_or(if is_turkish { "Bugün" } else { "Today" })
                                        .to_string();
                                    let rationale = item
                                        .get("rationale")
                                        .and_then(|v| v.as_str())
                                        .map(str::trim)
                                        .unwrap_or("")
                                        .to_string();
                                    let prio = item
                                        .get("priority")
                                        .and_then(|v| v.as_str())
                                        .and_then(|s| Priority::from_str(s).ok())
                                        .unwrap_or(Priority::Medium);
                                    let action_id = item
                                        .get("actionId")
                                        .and_then(|v| v.as_str())
                                        .map(str::trim)
                                        .filter(|id| valid_action_ids.contains(id))
                                        .map(ToString::to_string);
                                    let email_id = item
                                        .get("emailId")
                                        .and_then(|v| v.as_str())
                                        .map(str::trim)
                                        .filter(|id| valid_email_ids.contains(id))
                                        .map(ToString::to_string);
                                    ai_blocks.push(DailyPlanBlockDto {
                                        time_label,
                                        title: title.to_string(),
                                        rationale,
                                        priority: prio,
                                        action_id,
                                        email_id,
                                    });
                                }
                                if !ai_blocks.is_empty() {
                                    top_focus = ai_blocks;
                                }
                            }
                        }
                    }
                }
            }
        }

        let generated_at = now_iso();
        let mut plan = DailyPlanDto {
            plan_date: plan_date.clone(),
            executive_summary: executive_summary.clone(),
            top_focus: top_focus.clone(),
            generated_at: generated_at.clone(),
            sent_via_channels: false,
        };

        if send_notification {
            let html = Self::format_daily_plan_html(&plan);
            let sent = self
                .notifications
                .broadcast_to_user(
                    user_id,
                    &html,
                    Some("My Day — Daily Executive Plan"),
                    None,
                    None,
                    false,
                )
                .await
                .unwrap_or(0);
            plan.sent_via_channels = sent > 0;
        }

        let uid_s = user_id.to_string();
        let pd_s = plan_date;
        let sum_s = executive_summary;
        let blocks_s = serde_json::to_string(&top_focus).unwrap_or_else(|_| "[]".to_string());
        let sent_i = if plan.sent_via_channels { 1i64 } else { 0i64 };
        let gen_s = generated_at;

        self.db
            .call(move |conn| {
                conn.execute(
                    "INSERT INTO daily_plans (user_id, plan_date, executive_summary, blocks_json, sent_via_channels, generated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                     ON CONFLICT(user_id, plan_date) DO UPDATE SET
                         executive_summary = excluded.executive_summary,
                         blocks_json = excluded.blocks_json,
                         sent_via_channels = CASE WHEN daily_plans.sent_via_channels = 1 THEN 1 ELSE excluded.sent_via_channels END,
                         generated_at = excluded.generated_at",
                    params![uid_s, pd_s, sum_s, blocks_s, sent_i, gen_s],
                )?;
                Ok(())
            })
            .await?;

        Ok(plan)
    }

    pub async fn build_user_digest_bundle(
        &self,
        user_id: &str,
        kind: DigestKind,
    ) -> AppResult<ReportBundle> {
        let uid = user_id.to_string();
        let cutoff = (Utc::now() - ChronoDuration::days(kind.lookback_days()))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let generated_at = now_iso();
        let title = match kind {
            DigestKind::Daily => "Axiom Daily Email Digest".to_string(),
            DigestKind::Weekly => "Axiom Weekly Email Digest".to_string(),
        };

        let (emails, actions, contacts) = self
            .db
            .call(move |conn| {
                let mut e_stmt = conn.prepare(
                    "SELECT id, account_id, received_at, from_name, from_address, to_json,
                            subject, folder_name, classification, priority, sentiment,
                            is_read, is_starred, is_archived, has_attachments, ai_summary
                     FROM emails
                     WHERE user_id = ?1 AND is_trashed = 0 AND received_at >= ?2
                     ORDER BY received_at DESC LIMIT 50",
                )?;
                let e_rows = e_stmt.query_map(params![uid, cutoff], |r| {
                    let to_raw: String = r.get(5)?;
                    Ok(ExportEmailRow {
                        id: r.get(0)?,
                        account_id: r.get(1)?,
                        received_at: r.get(2)?,
                        from_name: r.get(3)?,
                        from_address: r.get(4)?,
                        to_summary: crate::routes::reports::format_recipients_json(&to_raw),
                        subject: r.get(6)?,
                        folder_name: r.get(7)?,
                        classification: r.get::<_, Option<String>>(8)?.unwrap_or_default(),
                        priority: r.get::<_, Option<String>>(9)?.unwrap_or_default(),
                        sentiment: r.get::<_, Option<String>>(10)?.unwrap_or_default(),
                        is_read: r.get::<_, i64>(11)? != 0,
                        is_starred: r.get::<_, i64>(12)? != 0,
                        is_archived: r.get::<_, i64>(13)? != 0,
                        has_attachments: r.get::<_, i64>(14)? != 0,
                        ai_summary: r.get::<_, Option<String>>(15)?.unwrap_or_default(),
                    })
                })?;
                let mut emails = Vec::new();
                for r in e_rows {
                    emails.push(r?);
                }

                let mut a_stmt = conn.prepare(
                    "SELECT id, kind, title, details, assignee, priority, status,
                            deadline_at, snooze_until, completed_at, created_at
                     FROM action_items
                     WHERE user_id = ?1 AND status = 'todo'
                     ORDER BY COALESCE(deadline_at, '9999') ASC, created_at DESC LIMIT 50",
                )?;
                let a_rows = a_stmt.query_map(params![uid], |r| {
                    Ok(ExportActionRow {
                        id: r.get(0)?,
                        kind: r.get(1)?,
                        title: r.get(2)?,
                        details: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                        assignee: r.get::<_, Option<String>>(4)?.unwrap_or_default(),
                        priority: r.get(5)?,
                        status: r.get(6)?,
                        deadline_at: r.get::<_, Option<String>>(7)?.unwrap_or_default(),
                        snooze_until: r.get::<_, Option<String>>(8)?.unwrap_or_default(),
                        completed_at: r.get::<_, Option<String>>(9)?.unwrap_or_default(),
                        created_at: r.get(10)?,
                    })
                })?;
                let mut actions = Vec::new();
                for r in a_rows {
                    actions.push(r?);
                }

                let mut c_stmt = conn.prepare(
                    "SELECT id, email_address, display_name, organization, policy,
                            email_count, avg_priority, last_contacted_at, topics_json, notes
                     FROM contacts
                     WHERE user_id = ?1
                     ORDER BY email_count DESC LIMIT 20",
                )?;
                let c_rows = c_stmt.query_map(params![uid], |r| {
                    let topics_raw: String = r.get(8)?;
                    Ok(ExportContactRow {
                        id: r.get(0)?,
                        email_address: r.get(1)?,
                        display_name: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                        organization: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                        policy: r.get(4)?,
                        email_count: r.get(5)?,
                        avg_priority: r.get(6)?,
                        last_contacted_at: r.get::<_, Option<String>>(7)?.unwrap_or_default(),
                        topics_summary: crate::routes::reports::format_topics_json(&topics_raw),
                        notes: r.get::<_, Option<String>>(9)?.unwrap_or_default(),
                    })
                })?;
                let mut contacts = Vec::new();
                for r in c_rows {
                    contacts.push(r?);
                }

                Ok((emails, actions, contacts))
            })
            .await?;

        Ok(ReportBundle {
            title,
            generated_at,
            scope: "digest".to_string(),
            emails,
            actions,
            contacts,
        })
    }

    pub async fn build_user_digest_summary(
        &self,
        user_id: &str,
        kind: DigestKind,
    ) -> AppResult<(String, Vec<u8>, Vec<u8>)> {
        let bundle = self.build_user_digest_bundle(user_id, kind).await?;
        let md_bytes = ExportService::export_report(&bundle, ExportFormat::Md)
            .map_err(|e| AppError::Internal(format!("Digest MD export failed: {e}")))?;
        let pdf_bytes = ExportService::export_report(&bundle, ExportFormat::Pdf)
            .map_err(|e| AppError::Internal(format!("Digest PDF export failed: {e}")))?;

        let unread = bundle.emails.iter().filter(|e| !e.is_read).count();
        let high_prio = bundle.emails.iter().filter(|e| e.priority == "high").count();
        let mut summary = format!(
            "📊 <b>{}</b>\n• Emails ({}d): {} ({} unread, {} high priority)\n• Pending Actions: {}",
            escape_html(&bundle.title),
            kind.lookback_days(),
            bundle.emails.len(),
            unread,
            high_prio,
            bundle.actions.len(),
        );
        if !bundle.emails.is_empty() {
            summary.push_str("\n\n<b>Highlights:</b>");
            for e in bundle.emails.iter().take(5) {
                summary.push_str(&format!(
                    "\n• <b>{}</b> — {}",
                    escape_html(&e.subject),
                    escape_html(truncate_utf8_safe(&e.ai_summary, 120))
                ));
            }
        }
        if !bundle.actions.is_empty() {
            summary.push_str("\n\n<b>Top Actions:</b>");
            for a in bundle.actions.iter().take(5) {
                summary.push_str(&format!("\n• {}", escape_html(&a.title)));
            }
        }

        Ok((summary, md_bytes, pdf_bytes))
    }

    pub async fn send_digest_for_user(
        &self,
        user_id: &str,
        kind: DigestKind,
        now_dt: DateTime<Utc>,
    ) -> AppResult<bool> {
        let outcome = self
            .send_digest_for_user_detailed(user_id, kind, now_dt)
            .await?;
        Ok(matches!(
            outcome,
            DigestOutcome::Sent { channels_sent, .. } if channels_sent > 0
        ))
    }

    pub async fn send_digest_for_user_detailed(
        &self,
        user_id: &str,
        kind: DigestKind,
        now_dt: DateTime<Utc>,
    ) -> AppResult<DigestOutcome> {
        let settings = self.settings.get_user_settings_dto(user_id).await?;
        if is_in_quiet_hours_at(
            settings.quiet_hours_start,
            settings.quiet_hours_end,
            now_dt.hour() as u8,
        ) {
            return Ok(DigestOutcome::DeferredQuietHours);
        }

        let period_key = kind.period_key(now_dt);
        let job_id = format!("digest:{user_id}:{}:{period_key}", kind.as_str());
        let job_type = kind.job_type().to_string();
        let uid = user_id.to_string();
        let ts = now_iso();
        let payload_json = json!({
            "kind": kind.as_str(),
            "periodKey": period_key,
        })
        .to_string();

        let claimed = self
            .db
            .call(move |conn| {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                tx.execute(
                    "DELETE FROM background_jobs WHERE id = ?1 AND status = 'failed'",
                    params![job_id],
                )?;
                let changes = tx.execute(
                    "INSERT OR IGNORE INTO background_jobs
                     (id, user_id, job_type, priority, status, payload_json, attempts, max_attempts, run_after_at, heartbeat_at, created_at, updated_at)
                     VALUES (?1, ?2, ?3, 2, 'running', ?4, 1, 1, ?5, ?5, ?5, ?5)",
                    params![job_id, uid, job_type, payload_json, ts],
                )?;
                tx.commit()?;
                Ok((changes > 0, job_id))
            })
            .await?;

        let (is_owner, job_id_owned) = claimed;
        if !is_owner {
            return Ok(DigestOutcome::AlreadySent { period_key });
        }

        let res: AppResult<(String, Vec<u8>, String, crate::services::notifications::BroadcastReport)> = async {
            let (mut summary_html, _md_bytes, pdf_bytes) =
                self.build_user_digest_summary(user_id, kind).await?;
            if kind == DigestKind::Daily {
                if let Ok(plan) = self.generate_daily_plan(user_id, true, false).await {
                    summary_html = Self::format_daily_plan_html(&plan);
                }
            }
            let filename = format!(
                "axiom-{}-digest-{}.pdf",
                kind.as_str(),
                kind.period_key(now_dt)
            );
            let title = match kind {
                DigestKind::Daily => "My Day — Daily Executive Plan",
                DigestKind::Weekly => "Axiom Weekly Digest",
            };
            let att = NotificationAttachment {
                bytes: pdf_bytes.clone(),
                filename: filename.clone(),
                mime_type: "application/pdf".to_string(),
            };
            let report = self
                .notifications
                .broadcast_to_user_detailed(
                    user_id,
                    &summary_html,
                    Some(title),
                    Some(&att),
                    None,
                    false,
                )
                .await?;
            if report.enabled_channels > 0 && report.total_sent == 0 {
                return Err(AppError::BadGateway(
                    "All enabled notification channels failed to deliver digest".to_string(),
                ));
            }
            Ok((summary_html, pdf_bytes, filename, report))
        }
        .await;

        match res {
            Ok((summary_html, pdf_bytes, filename, report)) => {
                let jid = job_id_owned.clone();
                let done_ts = now_iso();
                self.db
                    .call(move |conn| {
                        conn.execute(
                            "UPDATE background_jobs SET status = 'completed', heartbeat_at = ?1, updated_at = ?1 WHERE id = ?2",
                            params![done_ts, jid],
                        )?;
                        Ok(())
                    })
                    .await?;

                self.audit
                    .record(
                        Some(user_id),
                        "DIGEST_SENT",
                        "background_job",
                        Some(&job_id_owned),
                        json!({
                            "kind": kind.as_str(),
                            "channelsSent": report.total_sent,
                        }),
                    )
                    .await;

                Ok(DigestOutcome::Sent {
                    channels_sent: report.total_sent,
                    telegram_chat_ids_sent: report.telegram_chat_ids_sent,
                    summary_html,
                    pdf_bytes,
                    filename,
                })
            }
            Err(err) => {
                let jid = job_id_owned;
                let err_ts = now_iso();
                let err_msg = truncate_utf8_safe(&err.to_string(), 400).to_string();
                let _ = self
                    .db
                    .call(move |conn| {
                        conn.execute(
                            "UPDATE background_jobs SET status = 'failed', error_message = ?1, updated_at = ?2 WHERE id = ?3",
                            params![err_msg, err_ts, jid],
                        )?;
                        Ok(())
                    })
                    .await;
                Err(err)
            }
        }
    }

    pub async fn run_due_digests(&self, now_override: Option<DateTime<Utc>>) -> AppResult<usize> {
        let now_dt = now_override.unwrap_or_else(Utc::now);

        let user_ids: Vec<String> = self
            .db
            .call(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT DISTINCT user_id FROM notification_channels WHERE is_enabled = 1",
                )?;
                let rows = stmt.query_map([], |r| r.get(0))?;
                let mut out = Vec::new();
                for r in rows {
                    out.push(r?);
                }
                Ok(out)
            })
            .await?;

        let mut sent_users = 0usize;
        for uid in user_ids {
            let Ok(settings) = self.settings.get_user_settings_dto(&uid).await else {
                continue;
            };
            // When running on live wall-clock schedule (now_override.is_none()), evaluate cron & quiet hours
            // in the user's configured local timezone (e.g. UTC+3 TRT)!
            let eval_dt = if now_override.is_some() {
                now_dt
            } else {
                self.user_local_clock(&uid, now_dt).await
            };

            if is_in_quiet_hours_at(
                settings.quiet_hours_start,
                settings.quiet_hours_end,
                eval_dt.hour() as u8,
            ) {
                continue;
            }
            let Some(kind) = cron_due_after_quiet_hours(
                &settings.digest_schedule,
                eval_dt,
                settings.quiet_hours_start,
                settings.quiet_hours_end,
            ) else {
                continue;
            };

            match self.send_digest_for_user(&uid, kind, eval_dt).await {
                Ok(true) => sent_users += 1,
                Ok(false) => {}
                Err(e) => {
                    tracing::warn!(user_id = %uid, error = %e, "Digest execution failed");
                }
            }
        }

        Ok(sent_users)
    }

    pub async fn send_evening_wrapup_for_user(
        &self,
        user_id: &str,
        eval_dt: DateTime<Utc>,
    ) -> AppResult<bool> {
        let settings = self.settings.get_user_settings_dto(user_id).await?;
        if !settings.enable_evening_wrapup {
            return Ok(false);
        }
        let cur_hour = eval_dt.hour() as u8;
        if cur_hour < settings.evening_wrapup_hour {
            return Ok(false);
        }
        if is_in_quiet_hours_at(settings.quiet_hours_start, settings.quiet_hours_end, cur_hour) {
            return Ok(false);
        }

        let local_date = eval_dt.format("%Y-%m-%d").to_string();
        let is_turkish = settings.language.trim().eq_ignore_ascii_case("tr");
        let uid_q = user_id.to_string();
        let ld_q = local_date.clone();

        #[allow(clippy::type_complexity)]
        let (has_channel, open_items): (bool, Vec<(String, String, String, Option<String>)>) = self
            .db
            .call(move |conn| {
                let ch_cnt: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM notification_channels WHERE user_id = ?1 AND is_enabled = 1",
                    params![uid_q],
                    |r| r.get(0),
                )?;
                if ch_cnt == 0 {
                    return Ok((false, Vec::new()));
                }
                let mut stmt = conn.prepare(
                    "SELECT a.id, a.title, a.priority, a.deadline_at
                     FROM action_items a
                     LEFT JOIN emails e ON a.source_type = 'email' AND e.id = a.source_id AND e.user_id = a.user_id AND e.is_trashed = 0
                     WHERE a.user_id = ?1
                       AND a.status = 'todo'
                       AND (a.source_type != 'email' OR e.id IS NOT NULL)
                       AND NOT (a.kind = 'follow_up' AND a.deadline_at IS NULL)
                       AND (a.deadline_at IS NULL OR substr(a.deadline_at, 1, 10) <= ?2)
                     ORDER BY CASE a.priority WHEN 'high' THEN 0 WHEN 'medium' THEN 1 ELSE 2 END ASC,
                              COALESCE(a.deadline_at, '9999') ASC,
                              a.created_at ASC
                     LIMIT 8",
                )?;
                let rows = stmt.query_map(params![uid_q, ld_q], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                })?;
                let mut items = Vec::new();
                for row in rows {
                    items.push(row?);
                }
                Ok((true, items))
            })
            .await?;

        if !has_channel || open_items.is_empty() {
            return Ok(false);
        }

        let job_id = format!("wrapup:{user_id}:{local_date}");
        let uid_c = user_id.to_string();
        let ts = now_iso();
        let payload_json = json!({
            "localDate": local_date,
            "openCount": open_items.len()
        })
        .to_string();

        let (is_owner, job_id_owned) = self
            .db
            .call(move |conn| {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                tx.execute(
                    "DELETE FROM background_jobs WHERE id = ?1 AND status = 'failed'",
                    params![job_id],
                )?;
                let changes = tx.execute(
                    "INSERT OR IGNORE INTO background_jobs
                     (id, user_id, job_type, priority, status, payload_json, attempts, max_attempts, run_after_at, heartbeat_at, created_at, updated_at)
                     VALUES (?1, ?2, 'evening_wrapup', 2, 'running', ?3, 1, 1, ?4, ?4, ?4, ?4)",
                    params![job_id, uid_c, payload_json, ts],
                )?;
                tx.commit()?;
                Ok((changes > 0, job_id))
            })
            .await?;

        if !is_owner {
            return Ok(false);
        }

        let mut html = if is_turkish {
            format!(
                "🌙 <b>Akşam Özeti — Evening Wrap-Up ({local_date})</b>\nBugünden açık kalan <b>{}</b> göreviniz var:\n\n",
                open_items.len()
            )
        } else {
            format!(
                "🌙 <b>Evening Wrap-Up ({local_date})</b>\nYou have <b>{}</b> open task(s) remaining today:\n\n",
                open_items.len()
            )
        };

        let mut rows_kb = Vec::new();
        for (idx, (aid, title, prio, dl)) in open_items.iter().enumerate() {
            let num = idx + 1;
            let prio_icon = match prio.as_str() {
                "high" => "🔴",
                "low" => "🟢",
                _ => "🟡",
            };
            let dl_tag = dl
                .as_deref()
                .map(|d| format!(" <i>({})</i>", escape_html(truncate_utf8_safe(d, 10))))
                .unwrap_or_default();
            html.push_str(&format!(
                "{num}. {prio_icon} <b>{}</b>{dl_tag}\n",
                escape_html(truncate_utf8_safe(title, 90))
            ));

            if idx < 6 {
                rows_kb.push(json!([
                    {
                        "text": if is_turkish {
                            format!("✅ #{num} Tamam")
                        } else {
                            format!("✅ #{num} Done")
                        },
                        "callback_data": format!("done:{aid}")
                    },
                    {
                        "text": if is_turkish {
                            format!("↪ #{num} Yarına")
                        } else {
                            format!("↪ #{num} Tomorrow")
                        },
                        "callback_data": format!("roll_tomorrow:{aid}")
                    }
                ]));
            }
        }

        rows_kb.push(json!([
            {
                "text": if is_turkish {
                    "↪ Tüm Açıkları Yarına Aktar"
                } else {
                    "↪ Roll All Open to Tomorrow"
                },
                "callback_data": format!("roll_all_tomorrow:{local_date}")
            }
        ]));
        let kb = json!({ "inline_keyboard": rows_kb });
        let title = if is_turkish {
            "Axiom Akşam Özeti"
        } else {
            "Axiom Evening Wrap-Up"
        };

        let send_res = self
            .notifications
            .broadcast_to_user_detailed(user_id, &html, Some(title), None, Some(&kb), false)
            .await;

        match send_res {
            Ok(report) if report.enabled_channels == 0 || report.total_sent > 0 => {
                let jid = job_id_owned.clone();
                let done_ts = now_iso();
                self.db
                    .call(move |conn| {
                        conn.execute(
                            "UPDATE background_jobs SET status = 'completed', heartbeat_at = ?1, updated_at = ?1 WHERE id = ?2",
                            params![done_ts, jid],
                        )?;
                        Ok(())
                    })
                    .await?;
                self.audit
                    .record(
                        Some(user_id),
                        "EVENING_WRAPUP_SENT",
                        "background_job",
                        Some(&job_id_owned),
                        json!({
                            "localDate": local_date,
                            "openTasks": open_items.len(),
                            "channelsSent": report.total_sent
                        }),
                    )
                    .await;
                Ok(true)
            }
            Ok(_) => {
                let jid = job_id_owned;
                let err_ts = now_iso();
                let _ = self
                    .db
                    .call(move |conn| {
                        conn.execute(
                            "UPDATE background_jobs SET status = 'failed', error_message = 'All enabled channels failed', updated_at = ?1 WHERE id = ?2",
                            params![err_ts, jid],
                        )?;
                        Ok(())
                    })
                    .await;
                Err(AppError::BadGateway(
                    "All enabled notification channels failed to deliver evening wrap-up"
                        .to_string(),
                ))
            }
            Err(err) => {
                let jid = job_id_owned;
                let err_ts = now_iso();
                let err_msg = truncate_utf8_safe(&err.to_string(), 400).to_string();
                let _ = self
                    .db
                    .call(move |conn| {
                        conn.execute(
                            "UPDATE background_jobs SET status = 'failed', error_message = ?1, updated_at = ?2 WHERE id = ?3",
                            params![err_msg, err_ts, jid],
                        )?;
                        Ok(())
                    })
                    .await;
                Err(err)
            }
        }
    }

    pub async fn run_due_evening_wrapups(
        &self,
        now_override: Option<DateTime<Utc>>,
    ) -> AppResult<usize> {
        let now_dt = now_override.unwrap_or_else(Utc::now);
        let user_ids: Vec<String> = self
            .db
            .call(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT DISTINCT user_id FROM notification_channels WHERE is_enabled = 1",
                )?;
                let rows = stmt.query_map([], |r| r.get(0))?;
                let mut out = Vec::new();
                for r in rows {
                    out.push(r?);
                }
                Ok(out)
            })
            .await?;

        let mut sent_users = 0usize;
        for uid in user_ids {
            let eval_dt = if now_override.is_some() {
                now_dt
            } else {
                self.user_local_clock(&uid, now_dt).await
            };
            match self.send_evening_wrapup_for_user(&uid, eval_dt).await {
                Ok(true) => sent_users += 1,
                Ok(false) => {}
                Err(e) => {
                    tracing::warn!(user_id = %uid, error = %e, "Evening wrap-up execution failed");
                }
            }
        }
        Ok(sent_users)
    }

    pub fn spawn_scheduler(&self, shutdown_token: CancellationToken) {
        let svc = self.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = shutdown_token.cancelled() => {
                        tracing::info!("Digest scheduler stopping on shutdown");
                        break;
                    }
                    _ = tokio::time::sleep(Duration::from_secs(20)) => {}
                }
                if let Err(e) = svc.run_due_digests(None).await {
                    tracing::warn!(error = %e, "Digest scheduler tick failed");
                }
                if let Err(e) = svc.run_due_evening_wrapups(None).await {
                    tracing::warn!(error = %e, "Evening wrap-up scheduler tick failed");
                }
            }
        });
    }
}

/// Open action row gathered for the Daily Plan (kept private to this module).
struct PlanActionRow {
    id: String,
    kind: String,
    title: String,
    priority: String,
    deadline_at: Option<String>,
    subject: Option<String>,
    source_type: String,
    source_id: String,
}

fn plan_priority_rank(p: &str) -> u8 {
    match p {
        "high" => 0,
        "medium" => 1,
        _ => 2,
    }
}

/// Collapses open actions whose source email shares the same primary
/// `(project_id, subtask_id)` link into one representative entry (the first,
/// i.e. earliest-deadline action, in the incoming order) titled
/// `Project › Subtask: <title> (+N related tasks)` with the group's highest priority.
fn collapse_project_plan_actions(
    rows: Vec<PlanActionRow>,
    links: &std::collections::HashMap<String, PrimaryProjectLink>,
    is_turkish: bool,
) -> Vec<PlanActionRow> {
    let mut out: Vec<PlanActionRow> = Vec::with_capacity(rows.len());
    // group key -> (index in `out`, member count, project/subtask label)
    let mut groups: std::collections::HashMap<(String, Option<String>), (usize, usize, String)> =
        std::collections::HashMap::new();
    for row in rows {
        let link = if row.source_type == "email" {
            links.get(&row.source_id)
        } else {
            None
        };
        let Some(link) = link else {
            out.push(row);
            continue;
        };
        let key = (link.project_id.clone(), link.subtask_id.clone());
        if let Some((idx, count, _)) = groups.get_mut(&key) {
            *count += 1;
            let rep = &mut out[*idx];
            if plan_priority_rank(&row.priority) < plan_priority_rank(&rep.priority) {
                rep.priority = row.priority;
            }
            continue;
        }
        let subtask_label = link.subtask_title.clone().unwrap_or_else(|| "General".to_string());
        let label = format!("{} › {}", link.project_name, subtask_label);
        groups.insert(key, (out.len(), 1, label));
        out.push(row);
    }
    for (idx, count, label) in groups.into_values() {
        let rep = &mut out[idx];
        rep.title = if count > 1 {
            let related = if is_turkish { "ilgili görev" } else { "related tasks" };
            format!("{label}: {} (+{} {related})", rep.title, count - 1)
        } else {
            format!("{label}: {}", rep.title)
        };
    }
    out
}

fn parse_json_object_loose(raw: &str) -> Option<Value> {
    let trimmed = raw.trim();
    if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
        if v.is_object() {
            return Some(v);
        }
    }
    let start = trimmed.find('{')?;
    let end = trimmed.rfind('}')?;
    if end <= start {
        return None;
    }
    serde_json::from_str::<Value>(&trimmed[start..=end])
        .ok()
        .filter(|v| v.is_object())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn cron_due_after_quiet_hours_handles_midnight_wrap_evening_schedule() {
        let after_qh = Utc.with_ymd_and_hms(2026, 12, 6, 7, 5, 0).unwrap();
        assert_eq!(
            cron_due_after_quiet_hours("0 23 * * *", after_qh, 22, 7),
            Some(DigestKind::Daily),
            "Midnight-wrapping Quiet Hours exit at 07:05 must catch up 23:00 schedule"
        );

        // 2026-12-05 is Saturday; 2026-12-04 was Friday = weekday 5.
        let sat_0705 = Utc.with_ymd_and_hms(2026, 12, 5, 7, 5, 0).unwrap();
        assert_eq!(
            cron_due_after_quiet_hours("0 23 * * 5", sat_0705, 22, 7),
            Some(DigestKind::Weekly),
            "Midnight-wrapping weekly digest on Friday 23:00 must catch up Saturday 07:05"
        );
    }
}
