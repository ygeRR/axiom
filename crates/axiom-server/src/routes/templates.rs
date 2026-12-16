use crate::db::now_iso;
use crate::error::{AppError, AppResult};
use crate::middleware::auth::AuthUser;
use crate::state::AppState;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, put};
use axum::{Json, Router};
use axiom_shared::{CreateTemplateRequest, EmailTemplateDto, UpdateTemplateRequest};
use rusqlite::{params, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", get(list_templates).post(create_template))
        .route("/{id}", put(update_template).delete(delete_template))
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TemplatesQuery {
    #[serde(default)]
    account_id: Option<String>,
}

fn map_template_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<EmailTemplateDto> {
    Ok(EmailTemplateDto {
        id: r.get(0)?,
        user_id: r.get(1)?,
        account_id: r.get(2)?,
        name: r.get(3)?,
        subject: r.get(4)?,
        body_markdown: r.get(5)?,
        shortcut: r.get(6)?,
        created_at: r.get(7)?,
        updated_at: r.get(8)?,
    })
}

async fn list_templates(
    user: AuthUser,
    State(state): State<AppState>,
    Query(q): Query<TemplatesQuery>,
) -> AppResult<Json<Vec<EmailTemplateDto>>> {
    let uid = user.id;
    let aid = q.account_id.filter(|s| !s.trim().is_empty());
    let list = state
        .db
        .call(move |conn| {
            let mut out = Vec::new();
            if let Some(acc) = aid {
                let mut stmt = conn.prepare(
                    "SELECT id, user_id, account_id, name, subject, body_markdown, shortcut, created_at, updated_at
                     FROM email_templates
                     WHERE user_id = ?1 AND (account_id IS NULL OR account_id = ?2)
                     ORDER BY name ASC",
                )?;
                let rows = stmt.query_map(params![uid, acc], map_template_row)?;
                for row in rows {
                    out.push(row?);
                }
            } else {
                let mut stmt = conn.prepare(
                    "SELECT id, user_id, account_id, name, subject, body_markdown, shortcut, created_at, updated_at
                     FROM email_templates
                     WHERE user_id = ?1
                     ORDER BY name ASC",
                )?;
                let rows = stmt.query_map(params![uid], map_template_row)?;
                for row in rows {
                    out.push(row?);
                }
            }
            Ok(out)
        })
        .await?;
    Ok(Json(list))
}

async fn create_template(
    user: AuthUser,
    State(state): State<AppState>,
    Json(req): Json<CreateTemplateRequest>,
) -> AppResult<(StatusCode, Json<EmailTemplateDto>)> {
    if !user.role.can_write() {
        return Err(AppError::Forbidden("Write permission required".to_string()));
    }
    let name = req.name.trim().to_string();
    let subject = req.subject.trim().to_string();
    let body_markdown = req.body_markdown.clone();
    if name.is_empty() || body_markdown.trim().is_empty() {
        return Err(AppError::BadRequest(
            "Template name and bodyMarkdown are required".to_string(),
        ));
    }
    let account_id = req.account_id.filter(|s| !s.trim().is_empty());
    if let Some(ref aid) = account_id {
        let _ = state.pipeline.load_account_for_user(&user.id, aid).await?;
    }
    let shortcut = req
        .shortcut
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let id = Uuid::new_v4().to_string();
    let now = now_iso();

    let tid = id.clone();
    let uid = user.id.clone();
    let aid_c = account_id.clone();
    let n_c = name.clone();
    let s_c = subject.clone();
    let b_c = body_markdown.clone();
    let sc_c = shortcut.clone();
    let now_c = now.clone();

    state
        .db
        .call(move |conn| {
            conn.execute(
                "INSERT INTO email_templates (
                    id, user_id, account_id, name, subject, body_markdown, shortcut, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8)",
                params![tid, uid, aid_c, n_c, s_c, b_c, sc_c, now_c],
            )?;
            Ok(())
        })
        .await?;

    Ok((
        StatusCode::CREATED,
        Json(EmailTemplateDto {
            id,
            user_id: user.id,
            account_id,
            name,
            subject,
            body_markdown,
            shortcut,
            created_at: now.clone(),
            updated_at: now,
        }),
    ))
}

async fn update_template(
    user: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<UpdateTemplateRequest>,
) -> AppResult<Json<EmailTemplateDto>> {
    if !user.role.can_write() {
        return Err(AppError::Forbidden("Write permission required".to_string()));
    }
    let uid = user.id.clone();
    let tid = id.clone();
    let existing = state
        .db
        .call(move |conn| {
            conn.query_row(
                "SELECT id, user_id, account_id, name, subject, body_markdown, shortcut, created_at, updated_at
                 FROM email_templates WHERE id = ?1 AND user_id = ?2",
                params![tid, uid],
                map_template_row,
            )
            .optional()
            .map_err(Into::into)
        })
        .await?
        .ok_or_else(|| AppError::NotFound("Email template not found".to_string()))?;

    let name = req
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&existing.name)
        .to_string();
    let subject = req
        .subject
        .as_deref()
        .map(str::trim)
        .map(ToString::to_string)
        .unwrap_or(existing.subject);
    let body_markdown = req.body_markdown.unwrap_or(existing.body_markdown);
    if body_markdown.trim().is_empty() {
        return Err(AppError::BadRequest(
            "Template bodyMarkdown cannot be empty".to_string(),
        ));
    }
    let shortcut = match req.shortcut {
        Some(s) if s.trim().is_empty() => None,
        Some(s) => Some(s.trim().to_string()),
        None => existing.shortcut,
    };
    let account_id = match req.account_id {
        Some(s) if s.trim().is_empty() => None,
        Some(s) => {
            let _ = state.pipeline.load_account_for_user(&user.id, &s).await?;
            Some(s)
        }
        None => existing.account_id,
    };
    let now = now_iso();

    let tid_u = id.clone();
    let uid_u = user.id.clone();
    let aid_u = account_id.clone();
    let n_u = name.clone();
    let s_u = subject.clone();
    let b_u = body_markdown.clone();
    let sc_u = shortcut.clone();
    let now_u = now.clone();

    state
        .db
        .call(move |conn| {
            conn.execute(
                "UPDATE email_templates
                 SET account_id = ?1, name = ?2, subject = ?3, body_markdown = ?4,
                     shortcut = ?5, updated_at = ?6
                 WHERE id = ?7 AND user_id = ?8",
                params![aid_u, n_u, s_u, b_u, sc_u, now_u, tid_u, uid_u],
            )?;
            Ok(())
        })
        .await?;

    Ok(Json(EmailTemplateDto {
        id,
        user_id: user.id,
        account_id,
        name,
        subject,
        body_markdown,
        shortcut,
        created_at: existing.created_at,
        updated_at: now,
    }))
}

async fn delete_template(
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
                "DELETE FROM email_templates WHERE id = ?1 AND user_id = ?2",
                params![id, uid],
            )?;
            Ok(c)
        })
        .await?;
    if deleted == 0 {
        return Err(AppError::NotFound("Email template not found".to_string()));
    }
    Ok(Json(json!({ "success": true })))
}
