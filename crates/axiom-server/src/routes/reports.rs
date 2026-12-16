use crate::db::now_iso;
use crate::error::{AppError, AppResult};
use crate::middleware::auth::AuthUser;
use crate::services::export::{
    content_disposition_attachment, sanitize_download_filename, ExportActionRow, ExportContactRow,
    ExportEmailRow, ExportService, ReportBundle,
};
use crate::state::AppState;
use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::Response;
use axum::routing::get;
use axum::Router;
use axiom_shared::{ExportFormat, ExportScope, ReportsExportQuery};
use chrono::{DateTime, NaiveDate, Utc};
use rusqlite::params_from_iter;
use rusqlite::types::Value as SqlValue;
use serde_json::Value;
use std::str::FromStr;

pub fn router() -> Router<AppState> {
    Router::new().route("/export", get(export_report_handler))
}

fn normalize_bound_date(raw: &str, is_end: bool) -> AppResult<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(AppError::BadRequest("Date bound cannot be empty".to_string()));
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Ok(dt.with_timezone(&Utc).to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
    }
    if let Ok(d) = NaiveDate::parse_from_str(trimmed, "%Y-%m-%d") {
        let time = if is_end {
            d.and_hms_milli_opt(23, 59, 59, 999).unwrap()
        } else {
            d.and_hms_milli_opt(0, 0, 0, 0).unwrap()
        };
        return Ok(DateTime::<Utc>::from_naive_utc_and_offset(time, Utc)
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
    }
    Err(AppError::BadRequest(format!(
        "Invalid date '{trimmed}': expected YYYY-MM-DD or RFC 3339 timestamp"
    )))
}

pub(crate) fn format_recipients_json(raw: &str) -> String {
    let Ok(val) = serde_json::from_str::<Value>(raw) else {
        return String::new();
    };
    val.as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    let addr = item.get("address").and_then(|v| v.as_str())?;
                    let name = item.get("name").and_then(|v| v.as_str()).unwrap_or("").trim();
                    if name.is_empty() {
                        Some(addr.to_string())
                    } else {
                        Some(format!("{name} <{addr}>"))
                    }
                })
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default()
}

pub(crate) fn format_topics_json(raw: &str) -> String {
    let Ok(val) = serde_json::from_str::<Value>(raw) else {
        return String::new();
    };
    val.as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    if let Some(s) = item.as_str() {
                        Some(s.to_string())
                    } else {
                        item.get("topic")
                            .and_then(|v| v.as_str())
                            .map(ToString::to_string)
                    }
                })
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default()
}

async fn export_report_handler(
    user: AuthUser,
    State(state): State<AppState>,
    Query(q): Query<ReportsExportQuery>,
) -> AppResult<Response> {
    let scope = match q.scope.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => ExportScope::from_str(raw).map_err(AppError::BadRequest)?,
        None => ExportScope::Digest,
    };
    let format = match q.format.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => ExportFormat::from_str(raw).map_err(AppError::BadRequest)?,
        None => ExportFormat::Pdf,
    };

    let account_id = q
        .account_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    let from_iso = match q.from.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => Some(normalize_bound_date(s, false)?),
        None => None,
    };
    let to_iso = match q.to.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => Some(normalize_bound_date(s, true)?),
        None => None,
    };
    if let (Some(ref f), Some(ref t)) = (&from_iso, &to_iso) {
        if f > t {
            return Err(AppError::BadRequest(
                "Invalid date range: 'from' must be before or equal to 'to'".to_string(),
            ));
        }
    }

    let uid = user.id.clone();
    let aid_q = account_id.clone();
    let from_q = from_iso.clone();
    let to_q = to_iso.clone();

    let bundle = state
        .db
        .call(move |conn| {
            let include_emails = matches!(scope, ExportScope::Emails | ExportScope::Digest);
            let include_actions = matches!(scope, ExportScope::Actions | ExportScope::Digest);
            let include_contacts = matches!(scope, ExportScope::Contacts | ExportScope::Digest);

            let mut emails = Vec::new();
            if include_emails {
                let mut sql = String::from(
                    "SELECT id, account_id, received_at, from_name, from_address, to_json,
                            subject, folder_name, COALESCE(classification, ''), COALESCE(priority, ''),
                            COALESCE(sentiment, ''), is_read, is_starred, is_archived, has_attachments,
                            COALESCE(ai_summary, '')
                     FROM emails
                     WHERE user_id = ? AND is_trashed = 0",
                );
                let mut bind: Vec<SqlValue> = vec![SqlValue::Text(uid.clone())];
                if let Some(ref aid) = aid_q {
                    sql.push_str(" AND account_id = ?");
                    bind.push(SqlValue::Text(aid.clone()));
                }
                if let Some(ref f) = from_q {
                    sql.push_str(" AND received_at >= ?");
                    bind.push(SqlValue::Text(f.clone()));
                }
                if let Some(ref t) = to_q {
                    sql.push_str(" AND received_at <= ?");
                    bind.push(SqlValue::Text(t.clone()));
                }
                sql.push_str(" ORDER BY received_at DESC LIMIT 5000");

                let mut stmt = conn.prepare(&sql)?;
                let rows = stmt.query_map(params_from_iter(bind.iter()), |r| {
                    let to_raw: String = r.get(5)?;
                    Ok(ExportEmailRow {
                        id: r.get(0)?,
                        account_id: r.get(1)?,
                        received_at: r.get(2)?,
                        from_name: r.get(3)?,
                        from_address: r.get(4)?,
                        to_summary: format_recipients_json(&to_raw),
                        subject: r.get(6)?,
                        folder_name: r.get(7)?,
                        classification: r.get(8)?,
                        priority: r.get(9)?,
                        sentiment: r.get(10)?,
                        is_read: r.get::<_, i64>(11)? != 0,
                        is_starred: r.get::<_, i64>(12)? != 0,
                        is_archived: r.get::<_, i64>(13)? != 0,
                        has_attachments: r.get::<_, i64>(14)? != 0,
                        ai_summary: r.get(15)?,
                    })
                })?;
                for row in rows {
                    emails.push(row?);
                }
            }

            let mut actions = Vec::new();
            if include_actions {
                let mut sql = String::from(
                    "SELECT id, kind, title, COALESCE(details, ''), COALESCE(assignee, ''),
                            priority, status, COALESCE(deadline_at, ''), COALESCE(snooze_until, ''),
                            COALESCE(completed_at, ''), created_at
                     FROM action_items
                     WHERE user_id = ?",
                );
                let mut bind: Vec<SqlValue> = vec![SqlValue::Text(uid.clone())];
                if let Some(ref aid) = aid_q {
                    sql.push_str(" AND account_id = ?");
                    bind.push(SqlValue::Text(aid.clone()));
                }
                if let Some(ref f) = from_q {
                    sql.push_str(" AND created_at >= ?");
                    bind.push(SqlValue::Text(f.clone()));
                }
                if let Some(ref t) = to_q {
                    sql.push_str(" AND created_at <= ?");
                    bind.push(SqlValue::Text(t.clone()));
                }
                sql.push_str(" ORDER BY created_at DESC LIMIT 5000");

                let mut stmt = conn.prepare(&sql)?;
                let rows = stmt.query_map(params_from_iter(bind.iter()), |r| {
                    Ok(ExportActionRow {
                        id: r.get(0)?,
                        kind: r.get(1)?,
                        title: r.get(2)?,
                        details: r.get(3)?,
                        assignee: r.get(4)?,
                        priority: r.get(5)?,
                        status: r.get(6)?,
                        deadline_at: r.get(7)?,
                        snooze_until: r.get(8)?,
                        completed_at: r.get(9)?,
                        created_at: r.get(10)?,
                    })
                })?;
                for row in rows {
                    actions.push(row?);
                }
            }

            let mut contacts = Vec::new();
            if include_contacts {
                let mut sql = String::from(
                    "SELECT id, email_address, COALESCE(display_name, ''), COALESCE(organization, ''),
                            policy, email_count, avg_priority, COALESCE(last_contacted_at, ''),
                            topics_json, notes
                     FROM contacts
                     WHERE user_id = ?",
                );
                let mut bind: Vec<SqlValue> = vec![SqlValue::Text(uid.clone())];
                if let Some(ref aid) = aid_q {
                    sql.push_str(" AND (account_id = ? OR account_id IS NULL)");
                    bind.push(SqlValue::Text(aid.clone()));
                }
                if let Some(ref f) = from_q {
                    sql.push_str(" AND updated_at >= ?");
                    bind.push(SqlValue::Text(f.clone()));
                }
                if let Some(ref t) = to_q {
                    sql.push_str(" AND updated_at <= ?");
                    bind.push(SqlValue::Text(t.clone()));
                }
                sql.push_str(" ORDER BY email_count DESC, updated_at DESC LIMIT 5000");

                let mut stmt = conn.prepare(&sql)?;
                let rows = stmt.query_map(params_from_iter(bind.iter()), |r| {
                    let topics_raw: String = r.get(8)?;
                    Ok(ExportContactRow {
                        id: r.get(0)?,
                        email_address: r.get(1)?,
                        display_name: r.get(2)?,
                        organization: r.get(3)?,
                        policy: r.get(4)?,
                        email_count: r.get(5)?,
                        avg_priority: r.get(6)?,
                        last_contacted_at: r.get(7)?,
                        topics_summary: format_topics_json(&topics_raw),
                        notes: r.get(9)?,
                    })
                })?;
                for row in rows {
                    contacts.push(row?);
                }
            }

            let title = match scope {
                ExportScope::Emails => "Axiom Emails Report",
                ExportScope::Actions => "Axiom Action Items Report",
                ExportScope::Contacts => "Axiom Contacts & CRM Report",
                ExportScope::Digest => "Axiom Executive Intelligence Digest",
            };

            Ok(ReportBundle {
                title: title.to_string(),
                generated_at: now_iso(),
                scope: scope.as_str().to_string(),
                emails,
                actions,
                contacts,
            })
        })
        .await?;

    let bytes = tokio::task::spawn_blocking(move || ExportService::export_report(&bundle, format))
        .await
        .map_err(|e| AppError::Internal(format!("Export task panicked: {e}")))?
        .map_err(|e| AppError::Internal(format!("Export generation failed: {e}")))?;

    let date_tag = Utc::now().format("%Y-%m-%d").to_string();
    let filename = sanitize_download_filename(
        &format!("axiom-{}-{date_tag}", scope.as_str()),
        "axiom-report",
        format.extension(),
    );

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
