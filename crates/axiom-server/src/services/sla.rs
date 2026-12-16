use crate::db::{now_iso, DbPool};
use crate::error::AppResult;
use crate::services::audit::AuditService;
use crate::services::notifications::{escape_html, is_in_quiet_hours_at, NotificationDispatcher};
use crate::services::settings::SettingsService;
use crate::services::ws::WsHub;
use async_trait::async_trait;
use chrono::{DateTime, FixedOffset, SecondsFormat, Timelike, Utc};
use rusqlite::params;
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone)]
pub struct DueSlaAlert {
    pub reminder_id: String,
    pub user_id: String,
    pub action_item_id: Option<String>,
    pub email_id: Option<String>,
    pub title: String,
    pub email_subject: Option<String>,
    pub remind_at: String,
    pub deadline_at: Option<String>,
    pub escalated: bool,
    pub is_overdue: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SlaTickReport {
    pub evaluated: usize,
    pub fired: usize,
    pub skipped_done: usize,
    pub deferred_snoozed: usize,
    pub deferred_quiet_hours: usize,
    pub already_claimed: usize,
}

#[async_trait]
pub trait SlaNotifier: Send + Sync {
    async fn notify_sla(&self, alert: &DueSlaAlert);
}

#[derive(Clone)]
pub struct WsSlaNotifier {
    ws: WsHub,
    audit: AuditService,
}

impl WsSlaNotifier {
    pub fn new(ws: WsHub, audit: AuditService) -> Self {
        Self { ws, audit }
    }
}

#[async_trait]
impl SlaNotifier for WsSlaNotifier {
    async fn notify_sla(&self, alert: &DueSlaAlert) {
        self.ws.emit_to_user(
            &alert.user_id,
            "sla:reminder",
            json!({
                "reminderId": alert.reminder_id,
                "actionItemId": alert.action_item_id,
                "emailId": alert.email_id,
                "title": alert.title,
                "emailSubject": alert.email_subject,
                "remindAt": alert.remind_at,
                "deadlineAt": alert.deadline_at,
                "escalated": alert.escalated,
                "isOverdue": alert.is_overdue,
            }),
        );
        self.audit
            .record(
                Some(&alert.user_id),
                "SLA_REMINDER_FIRED",
                "sla_reminder",
                Some(&alert.reminder_id),
                json!({
                    "actionItemId": alert.action_item_id,
                    "emailId": alert.email_id,
                    "escalated": alert.escalated,
                    "isOverdue": alert.is_overdue,
                }),
            )
            .await;
    }
}

#[derive(Clone)]
pub struct ChannelSlaNotifier {
    ws: WsHub,
    audit: AuditService,
    notifications: NotificationDispatcher,
}

impl ChannelSlaNotifier {
    pub fn new(
        ws: WsHub,
        audit: AuditService,
        notifications: NotificationDispatcher,
    ) -> Self {
        Self {
            ws,
            audit,
            notifications,
        }
    }
}

#[async_trait]
impl SlaNotifier for ChannelSlaNotifier {
    async fn notify_sla(&self, alert: &DueSlaAlert) {
        self.ws.emit_to_user(
            &alert.user_id,
            "sla:reminder",
            json!({
                "reminderId": alert.reminder_id,
                "actionItemId": alert.action_item_id,
                "emailId": alert.email_id,
                "title": alert.title,
                "emailSubject": alert.email_subject,
                "remindAt": alert.remind_at,
                "deadlineAt": alert.deadline_at,
                "escalated": alert.escalated,
                "isOverdue": alert.is_overdue,
            }),
        );
        self.audit
            .record(
                Some(&alert.user_id),
                "SLA_REMINDER_FIRED",
                "sla_reminder",
                Some(&alert.reminder_id),
                json!({
                    "actionItemId": alert.action_item_id,
                    "emailId": alert.email_id,
                    "escalated": alert.escalated,
                    "isOverdue": alert.is_overdue,
                }),
            )
            .await;

        let prefix = if alert.escalated || alert.is_overdue {
            "🚨 <b>OVERDUE SLA REMINDER</b>"
        } else {
            "⏰ <b>SLA Reminder</b>"
        };
        let mut msg = format!("{prefix}\n<b>Task:</b> {}", escape_html(&alert.title));
        if let Some(ref subj) = alert.email_subject {
            msg.push_str(&format!("\n<b>Email:</b> {}", escape_html(subj)));
        }
        if let Some(ref dl) = alert.deadline_at {
            msg.push_str(&format!("\n<b>Deadline:</b> {}", escape_html(dl)));
        }

        let keyboard = alert.action_item_id.as_ref().map(|aid| {
            json!({
                "inline_keyboard": [[
                    { "text": "✅ Done", "callback_data": format!("done:{aid}") },
                    { "text": "💤 Snooze 24h", "callback_data": format!("snooze:{aid}") }
                ]]
            })
        });

        let _ = self
            .notifications
            .broadcast_to_user(
                &alert.user_id,
                &msg,
                Some(if alert.is_overdue {
                    "Overdue SLA Reminder"
                } else {
                    "SLA Reminder"
                }),
                None,
                keyboard.as_ref(),
                false, // Quiet hours already enforced before claiming
            )
            .await;
    }
}

#[derive(Clone)]
pub struct SlaService {
    db: DbPool,
    settings: SettingsService,
    notifier: Arc<dyn SlaNotifier>,
    wake: Arc<Notify>,
}

impl SlaService {
    pub fn new(
        db: DbPool,
        settings: SettingsService,
        audit: AuditService,
        ws: WsHub,
        notifications: NotificationDispatcher,
    ) -> Self {
        let notifier: Arc<dyn SlaNotifier> =
            Arc::new(ChannelSlaNotifier::new(ws, audit, notifications));
        Self {
            db,
            settings,
            notifier,
            wake: Arc::new(Notify::new()),
        }
    }

    pub fn with_notifier(
        db: DbPool,
        settings: SettingsService,
        notifier: Arc<dyn SlaNotifier>,
    ) -> Self {
        Self {
            db,
            settings,
            notifier,
            wake: Arc::new(Notify::new()),
        }
    }

    pub fn notify_wake(&self) {
        self.wake.notify_one();
    }

    pub async fn evaluate_due_reminders(
        &self,
        now_override: Option<DateTime<Utc>>,
        utc_hour_override: Option<u8>,
    ) -> AppResult<SlaTickReport> {
        let now_dt = now_override.unwrap_or_else(Utc::now);
        let now_iso_s = now_dt.to_rfc3339_opts(SecondsFormat::Millis, true);

        // Automatically wake expired snoozed action items back to 'todo'
        let now_wake = now_iso_s.clone();
        let _ = self
            .db
            .call(move |conn| {
                conn.execute(
                    "UPDATE action_items
                     SET status = 'todo', snooze_until = NULL, updated_at = ?1
                     WHERE status = 'snoozed' AND snooze_until IS NOT NULL AND snooze_until <= ?1",
                    params![now_wake],
                )?;
                Ok(())
            })
            .await;

        struct CandidateRow {
            id: String,
            user_id: String,
            action_item_id: Option<String>,
            email_id: Option<String>,
            remind_at: String,
            escalated: bool,
            action_title: Option<String>,
            action_status: Option<String>,
            snooze_until: Option<String>,
            deadline_at: Option<String>,
            email_subject: Option<String>,
        }

        let now_q = now_iso_s.clone();
        let candidates: Vec<CandidateRow> = self
            .db
            .call(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT r.id, r.user_id, r.action_item_id, r.email_id, r.remind_at, r.escalated,
                            a.title, a.status, a.snooze_until, a.deadline_at, e.subject
                     FROM sla_reminders r
                     LEFT JOIN action_items a ON a.id = r.action_item_id
                     LEFT JOIN emails e ON e.id = COALESCE(r.email_id, CASE WHEN a.source_type = 'email' THEN a.source_id ELSE NULL END) AND e.is_trashed = 0
                     WHERE r.fired_at IS NULL AND r.remind_at <= ?1
                     ORDER BY r.remind_at ASC
                     LIMIT 200",
                )?;
                let rows = stmt.query_map(params![now_q], |r| {
                    let esc_i: i64 = r.get(5)?;
                    Ok(CandidateRow {
                        id: r.get(0)?,
                        user_id: r.get(1)?,
                        action_item_id: r.get(2)?,
                        email_id: r.get(3)?,
                        remind_at: r.get(4)?,
                        escalated: esc_i != 0,
                        action_title: r.get(6)?,
                        action_status: r.get(7)?,
                        snooze_until: r.get(8)?,
                        deadline_at: r.get(9)?,
                        email_subject: r.get(10)?,
                    })
                })?;
                let mut out = Vec::new();
                for row in rows {
                    out.push(row?);
                }
                Ok(out)
            })
            .await?;

        let mut report = SlaTickReport {
            evaluated: candidates.len(),
            ..Default::default()
        };

        let mut quiet_cache: HashMap<String, bool> = HashMap::new();

        for c in candidates {
            if c.action_status.as_deref() == Some("done") {
                let rid = c.id.clone();
                let ts = now_iso_s.clone();
                self.db
                    .call(move |conn| {
                        conn.execute(
                            "UPDATE sla_reminders SET fired_at = ?1 WHERE id = ?2 AND fired_at IS NULL",
                            params![ts, rid],
                        )?;
                        Ok(())
                    })
                    .await?;
                report.skipped_done += 1;
                continue;
            }

            if c.action_status.as_deref() == Some("snoozed") {
                if let Some(ref snooze_ts) = c.snooze_until {
                    if snooze_ts.as_str() > now_iso_s.as_str() {
                        report.deferred_snoozed += 1;
                        continue;
                    }
                }
            }

            let in_quiet = if let Some(&cached) = quiet_cache.get(&c.user_id) {
                cached
            } else {
                let qh = self
                    .settings
                    .get_user_settings_dto(&c.user_id)
                    .await
                    .map(|s| {
                        let effective_hour = utc_hour_override.unwrap_or_else(|| {
                            let offset = FixedOffset::east_opt(s.timezone_offset_minutes.clamp(-720, 840) * 60)
                                .unwrap_or_else(|| FixedOffset::east_opt(3 * 3600).unwrap());
                            now_dt.with_timezone(&offset).hour() as u8
                        });
                        is_in_quiet_hours_at(s.quiet_hours_start, s.quiet_hours_end, effective_hour)
                    })
                    .unwrap_or(false);
                quiet_cache.insert(c.user_id.clone(), qh);
                qh
            };
            if in_quiet {
                report.deferred_quiet_hours += 1;
                continue;
            }

            let user_local_date = self
                .settings
                .get_user_settings_dto(&c.user_id)
                .await
                .map(|s| {
                    let offset =
                        FixedOffset::east_opt(s.timezone_offset_minutes.clamp(-720, 840) * 60)
                            .unwrap_or_else(|| FixedOffset::east_opt(3 * 3600).unwrap());
                    now_dt.with_timezone(&offset).format("%Y-%m-%d").to_string()
                })
                .unwrap_or_else(|_| now_dt.format("%Y-%m-%d").to_string());

            let is_overdue = c
                .deadline_at
                .as_deref()
                .map(|dl| {
                    let d = dl.trim();
                    if d.len() == 10 {
                        d < user_local_date.as_str()
                    } else {
                        d < now_iso_s.as_str()
                    }
                })
                .unwrap_or_else(|| c.remind_at.as_str() < now_iso_s.as_str());
            let next_escalated = c.escalated || is_overdue;

            let rid = c.id.clone();
            let fired_ts = now_iso();
            let esc_i = if next_escalated { 1i64 } else { 0i64 };
            let claimed = self
                .db
                .call(move |conn| {
                    let changes = conn.execute(
                        "UPDATE sla_reminders SET fired_at = ?1, escalated = ?2 WHERE id = ?3 AND fired_at IS NULL",
                        params![fired_ts, esc_i, rid],
                    )?;
                    Ok(changes > 0)
                })
                .await?;

            if !claimed {
                report.already_claimed += 1;
                continue;
            }

            let title = c
                .action_title
                .filter(|s| !s.trim().is_empty())
                .or_else(|| c.email_subject.clone())
                .unwrap_or_else(|| "Action Reminder".to_string());

            let alert = DueSlaAlert {
                reminder_id: c.id,
                user_id: c.user_id,
                action_item_id: c.action_item_id,
                email_id: c.email_id,
                title,
                email_subject: c.email_subject,
                remind_at: c.remind_at,
                deadline_at: c.deadline_at,
                escalated: next_escalated,
                is_overdue,
            };

            self.notifier.notify_sla(&alert).await;
            report.fired += 1;
        }

        Ok(report)
    }

    pub fn spawn_supervisor(&self, shutdown_token: CancellationToken) {
        let svc = self.clone();
        tokio::spawn(async move {
            loop {
                if shutdown_token.is_cancelled() {
                    tracing::info!("SLA reminder supervisor stopping on shutdown");
                    break;
                }
                if let Err(e) = svc.evaluate_due_reminders(None, None).await {
                    tracing::warn!(error = %e, "SLA reminder tick failed");
                }
                tokio::select! {
                    _ = shutdown_token.cancelled() => {
                        tracing::info!("SLA reminder supervisor stopping on shutdown");
                        break;
                    }
                    _ = svc.wake.notified() => {}
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                }
            }
        });
    }
}
