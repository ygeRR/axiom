use crate::db::now_iso;
use crate::error::{AppError, AppResult};
use crate::middleware::auth::AuthUser;
use crate::services::notifications::parse_authorized_chat_ids;
use crate::services::webhooks::{ensure_no_crlf, redact_secrets_in_error};
use crate::state::AppState;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{get, post, put};
use axum::{Json, Router};
use axiom_shared::{
    ChannelKind, ChannelTestResultDto, CreateChannelRequest, NotificationChannelDto,
    UpdateChannelRequest,
};
use rusqlite::{params, OptionalExtension};
use serde_json::{json, Map, Value};
use std::str::FromStr;
use uuid::Uuid;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", get(list_channels).post(create_channel))
        .route("/{id}", put(update_channel).delete(delete_channel))
        .route("/{id}/test", post(test_channel))
}

fn mask_secret(s: &str) -> String {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() <= 4 {
        "••••".to_string()
    } else {
        let tail: String = chars[chars.len() - 4..].iter().collect();
        format!("••••{tail}")
    }
}

fn mask_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Ok(u) = url::Url::parse(trimmed) {
        let path_part = u.path().trim_start_matches('/');
        if path_part.is_empty() {
            format!("{}://••••", u.scheme())
        } else {
            let tail = mask_secret(path_part);
            format!("{}://••••/…{tail}", u.scheme())
        }
    } else {
        mask_secret(trimmed)
    }
}

fn build_config_summary(kind: ChannelKind, cfg: &Value) -> Value {
    match kind {
        ChannelKind::Telegram => {
            let tok = cfg
                .get("botToken")
                .or_else(|| cfg.get("bot_token"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let chat_ids = parse_authorized_chat_ids(cfg);
            json!({
                "hasBotToken": !tok.trim().is_empty(),
                "botTokenPreview": if tok.trim().is_empty() { Value::Null } else { json!(mask_secret(tok)) },
                "authorizedChatIds": chat_ids,
                "failClosed": chat_ids.is_empty(),
            })
        }
        ChannelKind::Discord | ChannelKind::Slack => {
            let url = cfg
                .get("webhookUrl")
                .or_else(|| cfg.get("webhook_url"))
                .or_else(|| cfg.get("url"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            json!({
                "hasWebhookUrl": !url.trim().is_empty(),
                "webhookUrlPreview": if url.trim().is_empty() { Value::Null } else { json!(mask_url(url)) },
            })
        }
        ChannelKind::Webhook => {
            let url = cfg
                .get("url")
                .or_else(|| cfg.get("webhookUrl"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let method = cfg
                .get("method")
                .and_then(|v| v.as_str())
                .unwrap_or("POST");
            let header_keys: Vec<String> = cfg
                .get("headers")
                .and_then(|v| v.as_object())
                .map(|m| m.keys().cloned().collect())
                .unwrap_or_default();
            json!({
                "hasUrl": !url.trim().is_empty(),
                "urlPreview": if url.trim().is_empty() { Value::Null } else { json!(mask_url(url)) },
                "method": method,
                "headerKeys": header_keys,
            })
        }
    }
}

async fn validate_and_normalize_channel_config(
    state: &AppState,
    kind: ChannelKind,
    raw: &Value,
    existing: Option<&Value>,
) -> AppResult<Value> {
    let mut map = raw
        .as_object()
        .cloned()
        .ok_or_else(|| AppError::BadRequest("Channel config must be a JSON object".to_string()))?;

    match kind {
        ChannelKind::Telegram => {
            let incoming_tok = map
                .get("botToken")
                .or_else(|| map.get("bot_token"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);

            let bot_token = match incoming_tok {
                Some(t) => t,
                None => existing
                    .and_then(|e| e.get("botToken").or_else(|| e.get("bot_token")))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
                    .ok_or_else(|| {
                        AppError::BadRequest("Telegram botToken is required".to_string())
                    })?,
            };

            let chat_ids = if map.contains_key("authorizedChatIds")
                || map.contains_key("authorized_chat_ids")
                || map.contains_key("chatId")
                || map.contains_key("chat_id")
            {
                parse_authorized_chat_ids(&Value::Object(map))
            } else if let Some(prev) = existing {
                parse_authorized_chat_ids(prev)
            } else {
                Vec::new()
            };

            Ok(json!({
                "botToken": bot_token,
                "authorizedChatIds": chat_ids,
            }))
        }
        ChannelKind::Discord | ChannelKind::Slack => {
            let incoming_url = map
                .get("webhookUrl")
                .or_else(|| map.get("webhook_url"))
                .or_else(|| map.get("url"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);

            let webhook_url = match incoming_url {
                Some(u) => u,
                None => existing
                    .and_then(|e| {
                        e.get("webhookUrl")
                            .or_else(|| e.get("webhook_url"))
                            .or_else(|| e.get("url"))
                    })
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
                    .ok_or_else(|| AppError::BadRequest("webhookUrl is required".to_string()))?,
            };

            state.webhooks.validate_webhook_url(&webhook_url).await?;
            Ok(json!({ "webhookUrl": webhook_url }))
        }
        ChannelKind::Webhook => {
            let incoming_url = map
                .get("url")
                .or_else(|| map.get("webhookUrl"))
                .or_else(|| map.get("webhook_url"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);

            let url = match incoming_url {
                Some(u) => u,
                None => existing
                    .and_then(|e| e.get("url").or_else(|| e.get("webhookUrl")))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
                    .ok_or_else(|| AppError::BadRequest("Webhook url is required".to_string()))?,
            };

            state.webhooks.validate_webhook_url(&url).await?;

            let method = map
                .remove("method")
                .and_then(|v| v.as_str().map(str::to_string))
                .or_else(|| {
                    existing
                        .and_then(|e| e.get("method"))
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                })
                .unwrap_or_else(|| "POST".to_string())
                .trim()
                .to_ascii_uppercase();

            if !matches!(method.as_str(), "POST" | "PUT" | "PATCH") {
                return Err(AppError::BadRequest(format!(
                    "Unsupported webhook HTTP method '{method}'; use POST, PUT, or PATCH"
                )));
            }

            let headers_val = if let Some(h) = map.get("headers") {
                if let Some(hobj) = h.as_object() {
                    let mut clean_headers = Map::new();
                    for (k, v) in hobj {
                        let vs = v.as_str().ok_or_else(|| {
                            AppError::BadRequest(format!("Header '{k}' value must be a string"))
                        })?;
                        ensure_no_crlf(k)?;
                        ensure_no_crlf(vs)?;
                        clean_headers.insert(k.trim().to_string(), Value::String(vs.trim().to_string()));
                    }
                    Value::Object(clean_headers)
                } else if h.is_null() {
                    Value::Object(Map::new())
                } else {
                    return Err(AppError::BadRequest(
                        "Webhook headers must be an object of string key/values".to_string(),
                    ));
                }
            } else if let Some(prev_h) = existing.and_then(|e| e.get("headers")) {
                prev_h.clone()
            } else {
                Value::Object(Map::new())
            };

            Ok(json!({
                "url": url,
                "method": method,
                "headers": headers_val,
            }))
        }
    }
}

struct ChannelRow {
    id: String,
    user_id: String,
    kind_str: String,
    name: String,
    config_enc: String,
    is_enabled: bool,
    last_tested_at: Option<String>,
    last_error: Option<String>,
    created_at: String,
}

fn row_to_channel_dto(state: &AppState, row: ChannelRow) -> AppResult<NotificationChannelDto> {
    let kind = ChannelKind::from_str(&row.kind_str)
        .map_err(|e| AppError::Internal(format!("Invalid channel kind '{}': {e}", row.kind_str)))?;
    let decrypted = state
        .crypto
        .decrypt(&row.config_enc)
        .unwrap_or_else(|_| "{}".to_string());
    let cfg_val: Value = serde_json::from_str(&decrypted).unwrap_or_else(|_| json!({}));
    let config_summary = build_config_summary(kind, &cfg_val);

    Ok(NotificationChannelDto {
        id: row.id,
        user_id: row.user_id,
        kind,
        name: row.name,
        is_enabled: row.is_enabled,
        has_config: true,
        config_summary,
        last_tested_at: row.last_tested_at,
        last_error: row.last_error.map(|e| redact_secrets_in_error(&e)),
        created_at: row.created_at,
    })
}

async fn list_channels(
    user: AuthUser,
    State(state): State<AppState>,
) -> AppResult<Json<Vec<NotificationChannelDto>>> {
    let uid = user.id.clone();
    let rows: Vec<ChannelRow> = state
        .db
        .call(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT id, user_id, kind, name, config_enc, is_enabled, last_tested_at, last_error, created_at
                 FROM notification_channels
                 WHERE user_id = ?1
                 ORDER BY created_at DESC",
            )?;
            let mapped = stmt.query_map(params![uid], |r| {
                Ok(ChannelRow {
                    id: r.get(0)?,
                    user_id: r.get(1)?,
                    kind_str: r.get(2)?,
                    name: r.get(3)?,
                    config_enc: r.get(4)?,
                    is_enabled: r.get::<_, i64>(5)? != 0,
                    last_tested_at: r.get(6)?,
                    last_error: r.get(7)?,
                    created_at: r.get(8)?,
                })
            })?;
            let mut out = Vec::new();
            for row in mapped {
                out.push(row?);
            }
            Ok(out)
        })
        .await?;

    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        out.push(row_to_channel_dto(&state, row)?);
    }

    Ok(Json(out))
}

async fn create_channel(
    user: AuthUser,
    State(state): State<AppState>,
    Json(req): Json<CreateChannelRequest>,
) -> AppResult<(StatusCode, Json<NotificationChannelDto>)> {
    if !user.role.can_write() {
        return Err(AppError::Forbidden("Write permission required".to_string()));
    }
    let name = req.name.trim().to_string();
    if name.is_empty() {
        return Err(AppError::BadRequest("Channel name is required".to_string()));
    }

    let normalized =
        validate_and_normalize_channel_config(&state, req.kind, &req.config, None).await?;
    let cfg_json = serde_json::to_string(&normalized)
        .map_err(|e| AppError::Internal(format!("Serialize channel config failed: {e}")))?;
    let config_enc = state
        .crypto
        .encrypt(&cfg_json)
        .map_err(|e| AppError::Internal(format!("Encrypt channel config failed: {e}")))?;

    let id = Uuid::new_v4().to_string();
    let uid = user.id.clone();
    let kind_str = req.kind.as_str().to_string();
    let is_enabled = req.is_enabled.unwrap_or(true);
    let created_at = now_iso();

    let id_db = id.clone();
    let uid_db = uid.clone();
    let kind_db = kind_str.clone();
    let name_db = name.clone();
    let enc_db = config_enc.clone();
    let ts_db = created_at.clone();

    state
        .db
        .call(move |conn| {
            conn.execute(
                "INSERT INTO notification_channels (id, user_id, kind, name, config_enc, is_enabled, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    id_db,
                    uid_db,
                    kind_db,
                    name_db,
                    enc_db,
                    if is_enabled { 1i64 } else { 0i64 },
                    ts_db
                ],
            )?;
            Ok(())
        })
        .await?;

    state
        .audit
        .record(
            Some(&user.id),
            "CHANNEL_CREATED",
            "notification_channel",
            Some(&id),
            json!({ "kind": kind_str, "name": name }),
        )
        .await;

    let dto = row_to_channel_dto(
        &state,
        ChannelRow {
            id,
            user_id: uid,
            kind_str,
            name,
            config_enc,
            is_enabled,
            last_tested_at: None,
            last_error: None,
            created_at,
        },
    )?;

    Ok((StatusCode::CREATED, Json(dto)))
}

async fn update_channel(
    user: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<UpdateChannelRequest>,
) -> AppResult<Json<NotificationChannelDto>> {
    if !user.role.can_write() {
        return Err(AppError::Forbidden("Write permission required".to_string()));
    }

    let uid = user.id.clone();
    let cid = id.clone();
    #[allow(clippy::type_complexity)]
    let existing: Option<(String, String, String, bool, Option<String>, Option<String>, String)> =
        state
            .db
            .call(move |conn| {
                conn.query_row(
                    "SELECT kind, name, config_enc, is_enabled, last_tested_at, last_error, created_at
                     FROM notification_channels WHERE id = ?1 AND user_id = ?2",
                    params![cid, uid],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get::<_, i64>(3)? != 0,
                            r.get(4)?,
                            r.get(5)?,
                            r.get(6)?,
                        ))
                    },
                )
                .optional()
                .map_err(Into::into)
            })
            .await?;

    let Some((kind_str, cur_name, cur_enc, cur_enabled, last_tested_at, last_error, created_at)) =
        existing
    else {
        return Err(AppError::NotFound(
            "Notification channel not found".to_string(),
        ));
    };

    let kind = ChannelKind::from_str(&kind_str)
        .map_err(|e| AppError::Internal(format!("Invalid channel kind: {e}")))?;

    let next_name = match req.name {
        Some(n) => {
            let trimmed = n.trim().to_string();
            if trimmed.is_empty() {
                return Err(AppError::BadRequest("Channel name cannot be empty".to_string()));
            }
            trimmed
        }
        None => cur_name,
    };

    let next_enabled = req.is_enabled.unwrap_or(cur_enabled);
    let next_enc = if let Some(ref cfg_patch) = req.config {
        let prev_dec = state
            .crypto
            .decrypt(&cur_enc)
            .unwrap_or_else(|_| "{}".to_string());
        let prev_val: Value = serde_json::from_str(&prev_dec).unwrap_or_else(|_| json!({}));
        let merged =
            validate_and_normalize_channel_config(&state, kind, cfg_patch, Some(&prev_val))
                .await?;
        let merged_json = serde_json::to_string(&merged)
            .map_err(|e| AppError::Internal(format!("Serialize channel config failed: {e}")))?;
        state
            .crypto
            .encrypt(&merged_json)
            .map_err(|e| AppError::Internal(format!("Encrypt channel config failed: {e}")))?
    } else {
        cur_enc
    };

    let cid_u = id.clone();
    let uid_u = user.id.clone();
    let name_u = next_name.clone();
    let enc_u = next_enc.clone();

    state
        .db
        .call(move |conn| {
            conn.execute(
                "UPDATE notification_channels
                 SET name = ?1, config_enc = ?2, is_enabled = ?3
                 WHERE id = ?4 AND user_id = ?5",
                params![
                    name_u,
                    enc_u,
                    if next_enabled { 1i64 } else { 0i64 },
                    cid_u,
                    uid_u
                ],
            )?;
            Ok(())
        })
        .await?;

    state
        .audit
        .record(
            Some(&user.id),
            "CHANNEL_UPDATED",
            "notification_channel",
            Some(&id),
            json!({ "kind": kind_str, "name": next_name, "isEnabled": next_enabled }),
        )
        .await;

    let dto = row_to_channel_dto(
        &state,
        ChannelRow {
            id,
            user_id: user.id,
            kind_str,
            name: next_name,
            config_enc: next_enc,
            is_enabled: next_enabled,
            last_tested_at,
            last_error,
            created_at,
        },
    )?;

    Ok(Json(dto))
}

async fn delete_channel(
    user: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<Json<Value>> {
    if !user.role.can_write() {
        return Err(AppError::Forbidden("Write permission required".to_string()));
    }
    let uid = user.id.clone();
    let cid = id.clone();
    let deleted = state
        .db
        .call(move |conn| {
            let ch = conn.execute(
                "DELETE FROM notification_channels WHERE id = ?1 AND user_id = ?2",
                params![cid, uid],
            )?;
            Ok(ch > 0)
        })
        .await?;

    if !deleted {
        return Err(AppError::NotFound(
            "Notification channel not found".to_string(),
        ));
    }

    state
        .audit
        .record(
            Some(&user.id),
            "CHANNEL_DELETED",
            "notification_channel",
            Some(&id),
            json!({}),
        )
        .await;

    Ok(Json(json!({ "success": true })))
}

async fn test_channel(
    user: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<Json<ChannelTestResultDto>> {
    if !user.role.can_write() {
        return Err(AppError::Forbidden("Write permission required".to_string()));
    }
    let res = state.notifications.test_channel(&user.id, &id).await?;
    Ok(Json(res))
}
