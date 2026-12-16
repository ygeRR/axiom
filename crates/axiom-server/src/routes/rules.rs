use crate::db::now_iso;
use crate::error::{AppError, AppResult};
use crate::middleware::auth::AuthUser;
use crate::state::AppState;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, put};
use axum::{Json, Router};
use axiom_shared::{CreateRuleRequest, FilterRuleDto, UpdateRuleRequest};
use rusqlite::{params, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", get(list_rules).post(create_rule))
        .route("/{id}", put(update_rule).delete(delete_rule))
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RulesQuery {
    #[serde(default)]
    account_id: Option<String>,
}

fn validate_condition_type(s: &str) -> AppResult<String> {
    let t = s.trim().to_ascii_lowercase();
    match t.as_str() {
        "sender_equals" | "sender_contains" | "domain_equals" | "subject_contains"
        | "has_header" => Ok(t),
        _ => Err(AppError::BadRequest(format!(
            "Invalid rule conditionType: '{s}'"
        ))),
    }
}

fn validate_action_type(s: &str) -> AppResult<String> {
    let t = s.trim().to_ascii_lowercase();
    match t.as_str() {
        "skip" | "force_priority" | "force_classification" | "add_label" => Ok(t),
        _ => Err(AppError::BadRequest(format!(
            "Invalid rule actionType: '{s}'"
        ))),
    }
}

fn validate_action_value(action_type: &str, action_value: Option<&str>) -> AppResult<Option<String>> {
    let cleaned = action_value
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    match action_type {
        "skip" => Ok(None),
        "force_priority" => {
            let v = cleaned
                .as_deref()
                .map(|s| s.to_ascii_lowercase())
                .ok_or_else(|| {
                    AppError::BadRequest("force_priority requires actionValue".to_string())
                })?;
            if !matches!(v.as_str(), "high" | "medium" | "low") {
                return Err(AppError::BadRequest(format!(
                    "Invalid force_priority actionValue: '{v}'"
                )));
            }
            Ok(Some(v))
        }
        "force_classification" => {
            let v = cleaned
                .as_deref()
                .map(|s| s.to_ascii_lowercase())
                .ok_or_else(|| {
                    AppError::BadRequest("force_classification requires actionValue".to_string())
                })?;
            if !matches!(
                v.as_str(),
                "actionable" | "informational" | "spam" | "marketing" | "newsletter"
            ) {
                return Err(AppError::BadRequest(format!(
                    "Invalid force_classification actionValue: '{v}'"
                )));
            }
            Ok(Some(v))
        }
        "add_label" => {
            let v = cleaned.ok_or_else(|| {
                AppError::BadRequest("add_label requires non-empty actionValue".to_string())
            })?;
            Ok(Some(v))
        }
        _ => Ok(cleaned),
    }
}

fn map_rule_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<FilterRuleDto> {
    Ok(FilterRuleDto {
        id: r.get(0)?,
        user_id: r.get(1)?,
        account_id: r.get(2)?,
        priority_order: r.get(3)?,
        condition_type: r.get(4)?,
        condition_value: r.get(5)?,
        action_type: r.get(6)?,
        action_value: r.get(7)?,
        is_enabled: r.get::<_, i64>(8)? != 0,
        created_at: r.get(9)?,
    })
}

async fn list_rules(
    user: AuthUser,
    State(state): State<AppState>,
    Query(q): Query<RulesQuery>,
) -> AppResult<Json<Vec<FilterRuleDto>>> {
    let uid = user.id;
    let aid = q.account_id.filter(|s| !s.trim().is_empty());
    let rules = state
        .db
        .call(move |conn| {
            let mut list = Vec::new();
            if let Some(acc) = aid {
                let mut stmt = conn.prepare(
                    "SELECT id, user_id, account_id, priority_order, condition_type,
                            condition_value, action_type, action_value, is_enabled, created_at
                     FROM filter_rules
                     WHERE user_id = ?1 AND (account_id IS NULL OR account_id = ?2)
                     ORDER BY priority_order ASC, created_at ASC",
                )?;
                let rows = stmt.query_map(params![uid, acc], map_rule_row)?;
                for row in rows {
                    list.push(row?);
                }
            } else {
                let mut stmt = conn.prepare(
                    "SELECT id, user_id, account_id, priority_order, condition_type,
                            condition_value, action_type, action_value, is_enabled, created_at
                     FROM filter_rules
                     WHERE user_id = ?1
                     ORDER BY priority_order ASC, created_at ASC",
                )?;
                let rows = stmt.query_map(params![uid], map_rule_row)?;
                for row in rows {
                    list.push(row?);
                }
            }
            Ok(list)
        })
        .await?;
    Ok(Json(rules))
}

async fn create_rule(
    user: AuthUser,
    State(state): State<AppState>,
    Json(req): Json<CreateRuleRequest>,
) -> AppResult<(StatusCode, Json<FilterRuleDto>)> {
    if !user.role.can_write() {
        return Err(AppError::Forbidden("Write permission required".to_string()));
    }
    let cond_type = validate_condition_type(&req.condition_type)?;
    let cond_val = req.condition_value.trim().to_string();
    if cond_val.is_empty() {
        return Err(AppError::BadRequest(
            "conditionValue cannot be empty".to_string(),
        ));
    }
    let act_type = validate_action_type(&req.action_type)?;
    let act_val = validate_action_value(&act_type, req.action_value.as_deref())?;

    let account_id = req.account_id.filter(|s| !s.trim().is_empty());
    if let Some(ref aid) = account_id {
        let _ = state.pipeline.load_account_for_user(&user.id, aid).await?;
    }

    let id = Uuid::new_v4().to_string();
    let prio = req.priority_order.unwrap_or(0);
    let enabled = req.is_enabled.unwrap_or(true);
    let now = now_iso();

    let rid = id.clone();
    let uid = user.id.clone();
    let aid_c = account_id.clone();
    let ct_c = cond_type.clone();
    let cv_c = cond_val.clone();
    let at_c = act_type.clone();
    let av_c = act_val.clone();
    let now_c = now.clone();

    state
        .db
        .call(move |conn| {
            conn.execute(
                "INSERT INTO filter_rules (
                    id, user_id, account_id, priority_order, condition_type,
                    condition_value, action_type, action_value, is_enabled, created_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    rid,
                    uid,
                    aid_c,
                    prio,
                    ct_c,
                    cv_c,
                    at_c,
                    av_c,
                    if enabled { 1 } else { 0 },
                    now_c
                ],
            )?;
            Ok(())
        })
        .await?;

    Ok((
        StatusCode::CREATED,
        Json(FilterRuleDto {
            id,
            user_id: user.id,
            account_id,
            priority_order: prio,
            condition_type: cond_type,
            condition_value: cond_val,
            action_type: act_type,
            action_value: act_val,
            is_enabled: enabled,
            created_at: now,
        }),
    ))
}

async fn update_rule(
    user: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<UpdateRuleRequest>,
) -> AppResult<Json<FilterRuleDto>> {
    if !user.role.can_write() {
        return Err(AppError::Forbidden("Write permission required".to_string()));
    }
    let uid = user.id.clone();
    let rid = id.clone();
    let existing = state
        .db
        .call(move |conn| {
            conn.query_row(
                "SELECT id, user_id, account_id, priority_order, condition_type,
                        condition_value, action_type, action_value, is_enabled, created_at
                 FROM filter_rules WHERE id = ?1 AND user_id = ?2",
                params![rid, uid],
                map_rule_row,
            )
            .optional()
            .map_err(Into::into)
        })
        .await?
        .ok_or_else(|| AppError::NotFound("Filter rule not found".to_string()))?;

    let cond_type = match req.condition_type {
        Some(ct) => validate_condition_type(&ct)?,
        None => existing.condition_type,
    };
    let cond_val = match req.condition_value {
        Some(cv) => {
            let t = cv.trim().to_string();
            if t.is_empty() {
                return Err(AppError::BadRequest(
                    "conditionValue cannot be empty".to_string(),
                ));
            }
            t
        }
        None => existing.condition_value,
    };
    let act_type = match req.action_type {
        Some(at) => validate_action_type(&at)?,
        None => existing.action_type,
    };
    let act_val = if act_type == "skip" {
        None
    } else if req.action_value.is_some() {
        validate_action_value(&act_type, req.action_value.as_deref())?
    } else {
        validate_action_value(&act_type, existing.action_value.as_deref())?
    };

    let account_id = match req.account_id {
        Some(s) if s.trim().is_empty() => None,
        Some(s) => {
            let _ = state.pipeline.load_account_for_user(&user.id, &s).await?;
            Some(s)
        }
        None => existing.account_id,
    };
    let prio = req.priority_order.unwrap_or(existing.priority_order);
    let enabled = req.is_enabled.unwrap_or(existing.is_enabled);

    let rid_u = id.clone();
    let uid_u = user.id.clone();
    let aid_u = account_id.clone();
    let ct_u = cond_type.clone();
    let cv_u = cond_val.clone();
    let at_u = act_type.clone();
    let av_u = act_val.clone();

    state
        .db
        .call(move |conn| {
            conn.execute(
                "UPDATE filter_rules
                 SET account_id = ?1, priority_order = ?2, condition_type = ?3,
                     condition_value = ?4, action_type = ?5, action_value = ?6,
                     is_enabled = ?7
                 WHERE id = ?8 AND user_id = ?9",
                params![
                    aid_u,
                    prio,
                    ct_u,
                    cv_u,
                    at_u,
                    av_u,
                    if enabled { 1 } else { 0 },
                    rid_u,
                    uid_u,
                ],
            )?;
            Ok(())
        })
        .await?;

    Ok(Json(FilterRuleDto {
        id,
        user_id: user.id,
        account_id,
        priority_order: prio,
        condition_type: cond_type,
        condition_value: cond_val,
        action_type: act_type,
        action_value: act_val,
        is_enabled: enabled,
        created_at: existing.created_at,
    }))
}

async fn delete_rule(
    user: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<Json<Value>> {
    if !user.role.can_write() {
        return Err(AppError::Forbidden("Write permission required".to_string()));
    }
    let uid = user.id;
    let deleted = state
        .db
        .call(move |conn| {
            let c = conn.execute(
                "DELETE FROM filter_rules WHERE id = ?1 AND user_id = ?2",
                params![id, uid],
            )?;
            Ok(c)
        })
        .await?;
    if deleted == 0 {
        return Err(AppError::NotFound("Filter rule not found".to_string()));
    }
    Ok(Json(json!({ "success": true })))
}
