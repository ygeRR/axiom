use crate::db::now_iso;
use crate::error::AppResult;
use crate::middleware::auth::AuthUser;
use crate::state::AppState;
use axum::extract::{Query, State};
use axum::routing::get;
use axum::{Json, Router};
use axiom_shared::{
    AccountStatsDto, AccountType, DailyVolumePointDto, DashboardStatsDto, FailedAnalysisJobDto,
    StatsQuery, StatsSummaryDto, UnindexedEmailDto,
};
use chrono::{Duration as ChronoDuration, Utc};
use rusqlite::{params, types::Value as SqlValue};
use std::collections::{BTreeMap, HashMap};
use std::str::FromStr;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", get(get_stats))
        .route("/dashboard", get(get_dashboard_stats))
}

async fn compute_dashboard_stats(
    user: &AuthUser,
    state: &AppState,
    q: &StatsQuery,
) -> AppResult<DashboardStatsDto> {
    let uid = user.id.clone();
    let account_id = q
        .account_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let period_days = q.days.unwrap_or(7).clamp(1, 365);
    let days_cutoff: Option<String> = q.days.map(|d| {
        let clamped = d.clamp(1, 365);
        (Utc::now() - ChronoDuration::days(clamped))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    });

    let now_s = now_iso();
    let today_prefix = Utc::now().format("%Y-%m-%d").to_string();
    let start_date = (Utc::now() - ChronoDuration::days(period_days - 1)).date_naive();
    let start_prefix = start_date.format("%Y-%m-%d").to_string();

    let ai_queue_report = state
        .ai_queue
        .get_status_for_user(Some(&user.id), user.role.is_admin());
    let ws_subscribers = state.ws.subscriber_count(&user.id);
    let ws_active = ws_subscribers > 0;

    let acct_filter_c = account_id.clone();
    let days_cutoff_c = days_cutoff.clone();
    let stats = state
        .db
        .call(move |conn| {
            let mut e_where = String::from("e.user_id = ? AND e.is_trashed = 0");
            let mut e_bind: Vec<SqlValue> = vec![SqlValue::Text(uid.clone())];
            if let Some(ref aid) = acct_filter_c {
                e_where.push_str(" AND e.account_id = ?");
                e_bind.push(SqlValue::Text(aid.clone()));
            }
            if let Some(ref cutoff) = days_cutoff_c {
                e_where.push_str(" AND e.received_at >= ?");
                e_bind.push(SqlValue::Text(cutoff.clone()));
            }

            let mut e_agg_bind = vec![
                SqlValue::Text(today_prefix.clone()),
                SqlValue::Text(today_prefix.clone()),
            ];
            e_agg_bind.extend(e_bind.iter().cloned());

            // Note: SQLite positional ? without index binds sequentially across the statement
            let e_agg_sql = format!(
                "SELECT
                    COUNT(*),
                    COALESCE(SUM(CASE WHEN e.is_read = 0 AND e.is_archived = 0 THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN e.classification = 'actionable' THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN e.classification = 'spam' THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN e.analysis_status IN ('pending', 'processing') THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN e.analysis_status = 'failed' THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN e.analysis_status IN ('pending', 'processing', 'failed') THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN e.analysis_status = 'completed' AND substr(e.received_at, 1, 10) = ? THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN e.analysis_status = 'failed' AND substr(e.created_at, 1, 10) = ? THEN 1 ELSE 0 END), 0)
                 FROM emails e WHERE {e_where}"
            );
            let (
                total_emails,
                unread_emails,
                actionable_emails,
                spam_emails,
                pending_analysis,
                failed_analysis,
                unprocessed_count,
                today_processed,
                today_errors,
            ): (i64, i64, i64, i64, i64, i64, i64, i64, i64) = conn.query_row(
                &e_agg_sql,
                rusqlite::params_from_iter(e_agg_bind.iter()),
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
                        r.get(8)?,
                    ))
                },
            )?;

            // Action items aggregate (matches chat_agent::tool_get_dashboard_stats)
            let mut a_where = String::from("user_id = ?");
            let mut a_bind: Vec<SqlValue> = vec![SqlValue::Text(uid.clone())];
            if let Some(ref aid) = acct_filter_c {
                a_where.push_str(" AND account_id = ?");
                a_bind.push(SqlValue::Text(aid.clone()));
            }
            let mut a_agg_bind = vec![SqlValue::Text(now_s.clone())];
            a_agg_bind.extend(a_bind.iter().cloned());

            let a_agg_sql = format!(
                "SELECT
                    COALESCE(SUM(CASE WHEN status = 'todo' THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN status = 'todo' AND deadline_at IS NOT NULL AND deadline_at < ? THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN status = 'done' THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN status = 'snoozed' THEN 1 ELSE 0 END), 0)
                 FROM action_items WHERE {a_where}"
            );
            let (pending_actions, overdue_actions, done_actions, snoozed_actions): (
                i64,
                i64,
                i64,
                i64,
            ) = conn.query_row(&a_agg_sql, rusqlite::params_from_iter(a_agg_bind.iter()), |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?;

            // RAG counts
            let (indexed_emails, total_rag_chunks_all): (i64, i64) = if let Some(ref cutoff) =
                days_cutoff_c
            {
                let mut r_join_where =
                    String::from("rc.user_id = ? AND e.is_trashed = 0 AND e.received_at >= ?");
                let mut r_join_bind: Vec<SqlValue> = vec![
                    SqlValue::Text(uid.clone()),
                    SqlValue::Text(cutoff.clone()),
                ];
                if let Some(ref aid) = acct_filter_c {
                    r_join_where.push_str(" AND rc.account_id = ?");
                    r_join_bind.push(SqlValue::Text(aid.clone()));
                }
                let ie: i64 = conn.query_row(
                    &format!(
                        "SELECT COUNT(DISTINCT rc.email_id)
                         FROM rag_chunks rc
                         JOIN emails e ON e.id = rc.email_id AND e.user_id = rc.user_id
                         WHERE {r_join_where} AND rc.email_id IS NOT NULL"
                    ),
                    rusqlite::params_from_iter(r_join_bind.iter()),
                    |r| r.get(0),
                )?;

                let mut r_all_where = String::from("rc.user_id = ?");
                let mut r_all_bind: Vec<SqlValue> = vec![SqlValue::Text(uid.clone())];
                if let Some(ref aid) = acct_filter_c {
                    r_all_where.push_str(" AND rc.account_id = ?");
                    r_all_bind.push(SqlValue::Text(aid.clone()));
                }
                r_all_where.push_str(
                    " AND (rc.email_id IS NULL OR (e.is_trashed = 0 AND e.received_at >= ?))",
                );
                r_all_bind.push(SqlValue::Text(cutoff.clone()));
                let total_all: i64 = conn.query_row(
                    &format!(
                        "SELECT COUNT(*)
                         FROM rag_chunks rc
                         LEFT JOIN emails e ON e.id = rc.email_id AND e.user_id = rc.user_id
                         WHERE {r_all_where}"
                    ),
                    rusqlite::params_from_iter(r_all_bind.iter()),
                    |r| r.get(0),
                )?;
                (ie, total_all)
            } else {
                let mut r_join_where = String::from("rc.user_id = ? AND e.is_trashed = 0");
                let mut r_join_bind: Vec<SqlValue> = vec![SqlValue::Text(uid.clone())];
                if let Some(ref aid) = acct_filter_c {
                    r_join_where.push_str(" AND rc.account_id = ?");
                    r_join_bind.push(SqlValue::Text(aid.clone()));
                }
                let ie: i64 = conn.query_row(
                    &format!(
                        "SELECT COUNT(DISTINCT rc.email_id)
                         FROM rag_chunks rc
                         JOIN emails e ON e.id = rc.email_id AND e.user_id = rc.user_id
                         WHERE {r_join_where} AND rc.email_id IS NOT NULL"
                    ),
                    rusqlite::params_from_iter(r_join_bind.iter()),
                    |r| r.get(0),
                )?;

                let mut r_all_where =
                    String::from("rc.user_id = ? AND (rc.email_id IS NULL OR e.is_trashed = 0)");
                let mut r_all_bind: Vec<SqlValue> = vec![SqlValue::Text(uid.clone())];
                if let Some(ref aid) = acct_filter_c {
                    r_all_where.push_str(" AND rc.account_id = ?");
                    r_all_bind.push(SqlValue::Text(aid.clone()));
                }
                let total_all: i64 = conn.query_row(
                    &format!(
                        "SELECT COUNT(*)
                         FROM rag_chunks rc
                         LEFT JOIN emails e ON e.id = rc.email_id AND e.user_id = rc.user_id
                         WHERE {r_all_where}"
                    ),
                    rusqlite::params_from_iter(r_all_bind.iter()),
                    |r| r.get(0),
                )?;
                (ie, total_all)
            };

            let mut unindexed_emails = Vec::new();
            let unindexed_count: i64 = {
                let mut ui_stmt = conn.prepare(&format!(
                    "SELECT id, subject, received_at
                     FROM emails e
                     WHERE {e_where}
                       AND analysis_status = 'completed'
                       AND length(trim(body_plain)) > 0
                       AND NOT EXISTS (
                           SELECT 1 FROM rag_chunks rc WHERE rc.email_id = e.id AND rc.user_id = e.user_id
                       )
                     ORDER BY received_at DESC LIMIT 50"
                ))?;
                let rows = ui_stmt.query_map(rusqlite::params_from_iter(e_bind.iter()), |r| {
                    Ok(UnindexedEmailDto {
                        id: r.get(0)?,
                        subject: r.get(1)?,
                        received_at: r.get(2)?,
                    })
                })?;
                for r in rows {
                    unindexed_emails.push(r?);
                }

                conn.query_row(
                    &format!(
                        "SELECT COUNT(*) FROM emails e
                         WHERE {e_where}
                           AND analysis_status = 'completed'
                           AND length(trim(body_plain)) > 0
                           AND NOT EXISTS (
                               SELECT 1 FROM rag_chunks rc WHERE rc.email_id = e.id AND rc.user_id = e.user_id
                           )"
                    ),
                    rusqlite::params_from_iter(e_bind.iter()),
                    |r| r.get(0),
                )?
            };

            let account_count: i64 = conn.query_row(
                "SELECT COUNT(*) FROM email_accounts WHERE user_id = ?1",
                params![uid],
                |r| r.get(0),
            )?;
            let provider_count: i64 = conn.query_row(
                "SELECT COUNT(*) FROM llm_providers WHERE user_id = ?1",
                params![uid],
                |r| r.get(0),
            )?;

            // Classification breakdown
            let mut classification_breakdown = BTreeMap::new();
            {
                let mut stmt = conn.prepare(&format!(
                    "SELECT COALESCE(NULLIF(trim(e.classification), ''), 'unclassified'), COUNT(*)
                     FROM emails e WHERE {e_where}
                     GROUP BY 1"
                ))?;
                let rows = stmt.query_map(rusqlite::params_from_iter(e_bind.iter()), |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
                })?;
                for r in rows {
                    let (k, v) = r?;
                    classification_breakdown.insert(k, v);
                }
            }

            // Priority breakdown
            let mut priority_breakdown = BTreeMap::new();
            {
                let mut stmt = conn.prepare(&format!(
                    "SELECT COALESCE(NULLIF(trim(e.priority), ''), 'unset'), COUNT(*)
                     FROM emails e WHERE {e_where}
                     GROUP BY 1"
                ))?;
                let rows = stmt.query_map(rusqlite::params_from_iter(e_bind.iter()), |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
                })?;
                for r in rows {
                    let (k, v) = r?;
                    priority_breakdown.insert(k, v);
                }
            }

            // Daily volume
            let mut vol_map: HashMap<String, (i64, i64, i64)> = HashMap::new();
            {
                let mut dv_bind = e_bind.clone();
                dv_bind.push(SqlValue::Text(start_prefix));
                let mut stmt = conn.prepare(&format!(
                    "SELECT substr(e.received_at, 1, 10) AS day_key,
                            COUNT(*),
                            COALESCE(SUM(CASE WHEN e.classification = 'actionable' THEN 1 ELSE 0 END), 0),
                            COALESCE(SUM(CASE WHEN e.analysis_status = 'failed' THEN 1 ELSE 0 END), 0)
                     FROM emails e
                     WHERE {e_where} AND substr(e.received_at, 1, 10) >= ?
                     GROUP BY day_key"
                ))?;
                let rows = stmt.query_map(rusqlite::params_from_iter(dv_bind.iter()), |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, i64>(3)?,
                    ))
                })?;
                for r in rows {
                    let (day, tot, act, fail) = r?;
                    vol_map.insert(day, (tot, act, fail));
                }
            }
            let mut daily_volume = Vec::with_capacity(period_days as usize);
            for offset in 0..period_days {
                let d = start_date + ChronoDuration::days(offset);
                let key = d.format("%Y-%m-%d").to_string();
                let (total, actionable, failed) = vol_map.get(&key).copied().unwrap_or((0, 0, 0));
                daily_volume.push(DailyVolumePointDto {
                    date: key,
                    total,
                    actionable,
                    failed,
                });
            }

            // Failed analysis jobs
            let mut failed_analysis_jobs = Vec::new();
            {
                let mut stmt = conn.prepare(&format!(
                    "SELECT e.id, e.subject, COALESCE(e.analysis_error, 'Analysis failed'), e.created_at
                     FROM emails e
                     WHERE {e_where} AND e.analysis_status = 'failed'
                     ORDER BY e.received_at DESC LIMIT 25"
                ))?;
                let rows = stmt.query_map(rusqlite::params_from_iter(e_bind.iter()), |r| {
                    Ok(FailedAnalysisJobDto {
                        email_id: r.get(0)?,
                        subject: r.get(1)?,
                        last_error: r.get(2)?,
                        attempts: 1,
                        created_at: r.get(3)?,
                    })
                })?;
                for r in rows {
                    failed_analysis_jobs.push(r?);
                }
            }

            // Per-account summary
            let mut per_account = Vec::new();
            {
                let (per_acct_sql, per_acct_bind) = if let Some(ref cutoff) = days_cutoff_c {
                    (
                        "SELECT a.id, a.email_address, a.display_name, a.provider_type, a.is_enabled,
                                a.last_sync_at, a.last_error,
                                COALESCE((SELECT COUNT(*) FROM emails e WHERE e.account_id = a.id AND e.user_id = a.user_id AND e.is_trashed = 0 AND e.received_at >= ?2), 0)
                         FROM email_accounts a
                         WHERE a.user_id = ?1
                         ORDER BY a.created_at ASC",
                        vec![SqlValue::Text(uid.clone()), SqlValue::Text(cutoff.clone())],
                    )
                } else {
                    (
                        "SELECT a.id, a.email_address, a.display_name, a.provider_type, a.is_enabled,
                                a.last_sync_at, a.last_error,
                                COALESCE((SELECT COUNT(*) FROM emails e WHERE e.account_id = a.id AND e.user_id = a.user_id AND e.is_trashed = 0), 0)
                         FROM email_accounts a
                         WHERE a.user_id = ?1
                         ORDER BY a.created_at ASC",
                        vec![SqlValue::Text(uid.clone())],
                    )
                };
                let mut stmt = conn.prepare(per_acct_sql)?;
                let rows = stmt.query_map(rusqlite::params_from_iter(per_acct_bind.iter()), |r| {
                    let ptype_str: String = r.get(3)?;
                    Ok(AccountStatsDto {
                        id: r.get(0)?,
                        email_address: r.get(1)?,
                        display_name: r.get(2)?,
                        provider_type: AccountType::from_str(&ptype_str).unwrap_or(AccountType::Imap),
                        is_enabled: r.get::<_, i64>(4)? != 0,
                        last_sync_at: r.get(5)?,
                        last_error: r.get(6)?,
                        email_count: r.get(7)?,
                    })
                })?;
                for r in rows {
                    per_account.push(r?);
                }
            }

            Ok(DashboardStatsDto {
                total_emails,
                unread_emails,
                actionable_emails,
                spam_emails,
                pending_analysis,
                failed_analysis,
                unprocessed_count,
                pending_actions,
                overdue_actions,
                done_actions,
                snoozed_actions,
                indexed_emails,
                embeddings_count: indexed_emails,
                total_rag_chunks: total_rag_chunks_all,
                unindexed_count,
                today_processed,
                today_errors,
                account_count,
                provider_count,
                ai_queue_active: ai_queue_report.total_active,
                ai_queue_queued: ai_queue_report.total_queued,
                ws_active,
                ws_subscribers,
                classification_breakdown,
                priority_breakdown,
                daily_volume,
                failed_analysis_jobs,
                unindexed_emails,
                per_account,
                period_days,
            })
        })
        .await?;

    Ok(stats)
}

async fn get_dashboard_stats(
    user: AuthUser,
    State(state): State<AppState>,
    Query(q): Query<StatsQuery>,
) -> AppResult<Json<DashboardStatsDto>> {
    let stats = compute_dashboard_stats(&user, &state, &q).await?;
    Ok(Json(stats))
}

async fn get_stats(
    user: AuthUser,
    State(state): State<AppState>,
    Query(q): Query<StatsQuery>,
) -> AppResult<Json<StatsSummaryDto>> {
    let dash = compute_dashboard_stats(&user, &state, &q).await?;
    let uid = user.id.clone();
    let aid = q
        .account_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let days_cutoff = q.days.map(|d| {
        let clamped = d.clamp(1, 365);
        (Utc::now() - ChronoDuration::days(clamped))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    });

    let drafts_generated: i64 = state
        .db
        .call(move |conn| {
            let mut where_sql = String::from(
                "user_id = ? AND is_trashed = 0 AND length(trim(COALESCE(draft_reply, ''))) > 0",
            );
            let mut bind: Vec<SqlValue> = vec![SqlValue::Text(uid)];
            if let Some(ref a) = aid {
                where_sql.push_str(" AND account_id = ?");
                bind.push(SqlValue::Text(a.clone()));
            }
            if let Some(ref cutoff) = days_cutoff {
                where_sql.push_str(" AND received_at >= ?");
                bind.push(SqlValue::Text(cutoff.clone()));
            }
            conn.query_row(
                &format!("SELECT COUNT(*) FROM emails WHERE {where_sql}"),
                rusqlite::params_from_iter(bind.iter()),
                |r| r.get(0),
            )
            .map_err(Into::into)
        })
        .await?;

    Ok(Json(StatsSummaryDto {
        total_emails: dash.total_emails,
        emails_total: dash.total_emails,
        emails_today: dash.today_processed,
        unread_emails: dash.unread_emails,
        spam_filtered: dash.spam_emails,
        drafts_generated,
        errors: dash.failed_analysis,
        pending_actions: dash.pending_actions,
        overdue_actions: dash.overdue_actions,
        indexed_emails: dash.indexed_emails,
        period_days: dash.period_days,
        classification_breakdown: dash.classification_breakdown,
        priority_breakdown: dash.priority_breakdown,
        daily_volume: dash.daily_volume,
        per_account: dash.per_account,
    }))
}
