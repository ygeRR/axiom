use crate::db::now_iso;
use crate::error::{AppError, AppResult};
use crate::middleware::auth::AdminOnly;
use crate::services::crypto::CryptoService;
use crate::state::AppState;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{get, put};
use axum::{Json, Router};
use axiom_shared::{CreateUserRequest, PublicUser, UpdateUserRequest, UserRole};
use rusqlite::{params, OptionalExtension, TransactionBehavior};
use serde_json::json;
use std::str::FromStr;
use uuid::Uuid;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", get(list_users).post(create_user))
        .route("/{id}", put(update_user).delete(delete_user))
}

fn validate_username(raw: &str) -> Result<String, AppError> {
    let trimmed = raw.trim();
    if trimmed.len() < 3 || trimmed.len() > 64 {
        return Err(AppError::BadRequest(
            "Username must be between 3 and 64 characters".to_string(),
        ));
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
    {
        return Err(AppError::BadRequest(
            "Username may only contain letters, digits, '_', '-', and '.'".to_string(),
        ));
    }
    Ok(trimmed.to_string())
}

async fn list_users(
    AdminOnly(_admin): AdminOnly,
    State(state): State<AppState>,
) -> AppResult<Json<Vec<PublicUser>>> {
    let users = state
        .db
        .call(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, username, display_name, role, created_at, updated_at
                 FROM users
                 ORDER BY created_at ASC",
            )?;
            let rows = stmt.query_map([], |r| {
                let role_str: String = r.get(3)?;
                let role = UserRole::from_str(&role_str).unwrap_or(UserRole::Member);
                Ok(PublicUser {
                    id: r.get(0)?,
                    username: r.get(1)?,
                    display_name: r.get(2)?,
                    role,
                    created_at: r.get(4)?,
                    updated_at: r.get(5)?,
                })
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
        .await?;

    Ok(Json(users))
}

async fn create_user(
    AdminOnly(admin): AdminOnly,
    State(state): State<AppState>,
    Json(body): Json<CreateUserRequest>,
) -> AppResult<(StatusCode, Json<PublicUser>)> {
    let username = validate_username(&body.username)?;
    if body.password.len() < 8 {
        return Err(AppError::BadRequest(
            "Password must be at least 8 characters".to_string(),
        ));
    }
    let display_name = body
        .display_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&username)
        .to_string();

    let pw = body.password.clone();
    let pw_hash = tokio::task::spawn_blocking(move || CryptoService::hash_password(&pw))
        .await
        .map_err(|e| AppError::Internal(format!("Password hash task panicked: {e}")))??;

    let id = Uuid::new_v4().to_string();
    let now = now_iso();
    let role = body.role;

    let id_c = id.clone();
    let uname_c = username.clone();
    let dname_c = display_name.clone();
    let now_c = now.clone();
    let role_str = role.as_str().to_string();

    let insert_res: Result<(), AppError> = state
        .db
        .call(move |conn| {
            let exists: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM users WHERE username = ?1)",
                    params![uname_c],
                    |r| r.get(0),
                )?;
            if exists {
                return Ok(Err(AppError::Conflict(format!(
                    "Username '{uname_c}' already exists"
                ))));
            }
            conn.execute(
                "INSERT INTO users (id, username, display_name, role, password_hash, settings_json, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, '{}', ?6, ?6)",
                params![id_c, uname_c, dname_c, role_str, pw_hash, now_c],
            )?;
            Ok(Ok(()))
        })
        .await?;

    insert_res?;

    state
        .audit
        .record(
            Some(&admin.id),
            "USER_CREATED",
            "user",
            Some(&id),
            json!({ "username": username, "role": role.as_str() }),
        )
        .await;

    Ok((
        StatusCode::CREATED,
        Json(PublicUser {
            id,
            username,
            display_name,
            role,
            created_at: now.clone(),
            updated_at: now,
        }),
    ))
}

async fn update_user(
    AdminOnly(admin): AdminOnly,
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<UpdateUserRequest>,
) -> AppResult<Json<PublicUser>> {
    let display_name = body
        .display_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let new_pw_hash = if let Some(ref pw) = body.password {
        if pw.len() < 8 {
            return Err(AppError::BadRequest(
                "Password must be at least 8 characters".to_string(),
            ));
        }
        let pw_c = pw.clone();
        let hash = tokio::task::spawn_blocking(move || CryptoService::hash_password(&pw_c))
            .await
            .map_err(|e| AppError::Internal(format!("Password hash task panicked: {e}")))??;
        Some(hash)
    } else {
        None
    };

    if display_name.is_none() && body.role.is_none() && new_pw_hash.is_none() {
        return Err(AppError::BadRequest(
            "No valid fields provided to update".to_string(),
        ));
    }

    let id_c = id.clone();
    let new_role = body.role;
    let now = now_iso();

    let updated_res: Result<PublicUser, AppError> = state
        .db
        .call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let existing: Option<(String, String, String, String)> = tx
                .query_row(
                    "SELECT username, display_name, role, created_at FROM users WHERE id = ?1",
                    params![id_c],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .optional()?;

            let Some((uname, cur_dname, cur_role_str, created_at)) = existing else {
                return Ok(Err(AppError::NotFound("User not found".to_string())));
            };

            let cur_role = UserRole::from_str(&cur_role_str).unwrap_or(UserRole::Member);
            let target_role = new_role.unwrap_or(cur_role);

            if cur_role == UserRole::Admin && target_role != UserRole::Admin {
                let other_admins: i64 = tx.query_row(
                    "SELECT COUNT(*) FROM users WHERE role = 'admin' AND id != ?1",
                    params![id_c],
                    |r| r.get(0),
                )?;
                if other_admins == 0 {
                    return Ok(Err(AppError::BadRequest(
                        "Cannot demote the last administrator".to_string(),
                    )));
                }
            }

            let target_dname = display_name.unwrap_or(cur_dname);
            if let Some(ref hash) = new_pw_hash {
                tx.execute(
                    "UPDATE users SET display_name = ?1, role = ?2, password_hash = ?3, updated_at = ?4 WHERE id = ?5",
                    params![target_dname, target_role.as_str(), hash, now, id_c],
                )?;
                // Revoke existing sessions on admin password reset
                tx.execute("DELETE FROM user_sessions WHERE user_id = ?1", params![id_c])?;
            } else {
                tx.execute(
                    "UPDATE users SET display_name = ?1, role = ?2, updated_at = ?3 WHERE id = ?4",
                    params![target_dname, target_role.as_str(), now, id_c],
                )?;
            }

            tx.commit()?;
            Ok(Ok(PublicUser {
                id: id_c,
                username: uname,
                display_name: target_dname,
                role: target_role,
                created_at,
                updated_at: now,
            }))
        })
        .await?;

    let updated = updated_res?;

    state
        .audit
        .record(
            Some(&admin.id),
            "USER_UPDATED",
            "user",
            Some(&id),
            json!({
                "role": updated.role.as_str(),
                "passwordChanged": body.password.is_some(),
            }),
        )
        .await;

    Ok(Json(updated))
}

async fn delete_user(
    AdminOnly(admin): AdminOnly,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<Json<serde_json::Value>> {
    if id == admin.id {
        return Err(AppError::BadRequest(
            "Cannot delete your own administrator account".to_string(),
        ));
    }

    let id_c = id.clone();
    let del_res: Result<String, AppError> = state
        .db
        .call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let target: Option<(String, String)> = tx
                .query_row(
                    "SELECT username, role FROM users WHERE id = ?1",
                    params![id_c],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;

            let Some((uname, role)) = target else {
                return Ok(Err(AppError::NotFound("User not found".to_string())));
            };

            if role == "admin" {
                let other_admins: i64 = tx.query_row(
                    "SELECT COUNT(*) FROM users WHERE role = 'admin' AND id != ?1",
                    params![id_c],
                    |r| r.get(0),
                )?;
                if other_admins == 0 {
                    return Ok(Err(AppError::BadRequest(
                        "Cannot delete the last administrator".to_string(),
                    )));
                }
            }

            tx.execute("DELETE FROM users WHERE id = ?1", params![id_c])?;
            tx.commit()?;
            Ok(Ok(uname))
        })
        .await?;

    let deleted_username = del_res?;

    state
        .audit
        .record(
            Some(&admin.id),
            "USER_DELETED",
            "user",
            Some(&id),
            json!({ "username": deleted_username }),
        )
        .await;

    Ok(Json(json!({ "success": true })))
}
