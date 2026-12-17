use crate::db::now_iso;
use crate::error::{AppError, AppResult};
use crate::middleware::auth::AuthUser;
use crate::services::agy_cli::AgyCliService;
use crate::services::ai::AiService;
use crate::services::ai_queue::TaskUserContext;
use crate::services::ssrf::UrlPolicy;
use crate::state::AppState;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::IntoResponse;
use axum::routing::{get, post, put};
use axum::{Json, Router};
use axiom_shared::{
    normalize_thinking_effort, CreateProviderRequest, DiscoverModelsRequest,
    DiscoverModelsResponse, LlmProviderDto, ModelEffortDto, ModelEffortQueryRequest,
    ProviderHealthDto, ProviderKind, ProviderTestResultDto, PullModelRequest,
    UpdateProviderRequest, UseDefaultEverywhereResponseDto,
};
use futures_util::Stream;
use rusqlite::{params, OptionalExtension, TransactionBehavior};
use serde_json::{json, Value};
use std::convert::Infallible;
use std::str::FromStr;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", get(list_providers).post(create_provider))
        .route("/health", get(get_providers_health))
        .route("/use-default-everywhere", post(use_default_everywhere_handler))
        .route("/discover-models", post(discover_models_handler))
        .route("/model-effort", post(query_model_effort_handler))
        .route("/pull-model", post(pull_model_handler))
        .route("/{id}", put(update_provider).delete(delete_provider))
        .route("/{id}/test", post(test_provider_handler))
        .route("/{id}/models", get(list_provider_models_handler))
}

async fn apply_default_provider_to_mailboxes_and_requeue(
    state: &AppState,
    user_id: &str,
    reason: &str,
) -> AppResult<UseDefaultEverywhereResponseDto> {
    let uid = user_id.to_string();
    let ts = now_iso();
    let cleared_accounts = state
        .db
        .call(move |conn| {
            let changed = conn.execute(
                "UPDATE email_accounts
                 SET llm_provider_id = NULL, updated_at = ?1
                 WHERE user_id = ?2 AND llm_provider_id IS NOT NULL",
                params![ts, uid],
            )?;
            Ok(changed)
        })
        .await?;

    let cancelled_tasks = state
        .ai
        .queue()
        .cancel_user_background_tasks(user_id, reason);

    if cancelled_tasks > 0 {
        state
            .pipeline
            .wait_for_user_in_flight_drain(user_id, Duration::from_millis(500))
            .await;
    } else {
        tokio::task::yield_now().await;
    }

    let requeue_res = state.pipeline.requeue_pending(user_id).await?;
    Ok(UseDefaultEverywhereResponseDto {
        cleared_accounts,
        cancelled_tasks,
        requeued_emails: requeue_res.queued,
    })
}

async fn use_default_everywhere_handler(
    user: AuthUser,
    State(state): State<AppState>,
) -> AppResult<Json<UseDefaultEverywhereResponseDto>> {
    if !user.role.can_write() {
        return Err(AppError::Forbidden(
            "Viewer role cannot modify mailbox AI provider overrides".to_string(),
        ));
    }
    let res = apply_default_provider_to_mailboxes_and_requeue(
        &state,
        &user.id,
        "Reset all mailboxes to default AI provider",
    )
    .await?;
    state
        .audit
        .record(
            Some(&user.id),
            "PROVIDER_USE_DEFAULT_EVERYWHERE",
            "llm_provider",
            None,
            json!({
                "clearedAccounts": res.cleared_accounts,
                "cancelledTasks": res.cancelled_tasks,
                "requeuedEmails": res.requeued_emails,
            }),
        )
        .await;
    Ok(Json(res))
}

fn mask_api_key(plain: Option<&str>) -> (bool, Option<String>) {
    match plain.map(str::trim) {
        Some(k) if !k.is_empty() => {
            let suffix: String = k
                .chars()
                .rev()
                .take(4)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            (true, Some(format!("••••{suffix}")))
        }
        _ => (false, None),
    }
}

#[allow(clippy::too_many_arguments)]
fn row_to_dto(
    crypto: &crate::services::crypto::CryptoService,
    id: String,
    name: String,
    kind_str: String,
    base_url: String,
    api_key_enc: Option<String>,
    chat_model: String,
    vision_model: Option<String>,
    embedding_model: Option<String>,
    thinking_effort: Option<String>,
    is_default: i64,
    is_embedding_default: bool,
    temperature: f64,
    timeout_secs: i64,
    max_retries: i64,
    created_at: String,
    updated_at: String,
) -> LlmProviderDto {
    let provider_kind = ProviderKind::from_str(&kind_str).unwrap_or(ProviderKind::Custom);
    let decrypted = crypto.decrypt_opt(api_key_enc.as_deref()).ok().flatten();
    let (has_api_key, api_key_preview) = mask_api_key(decrypted.as_deref());
    LlmProviderDto {
        id,
        name,
        provider_kind,
        base_url,
        has_api_key,
        api_key_preview,
        chat_model,
        vision_model: vision_model.filter(|s| !s.trim().is_empty()),
        embedding_model: embedding_model.filter(|s| !s.trim().is_empty()),
        thinking_effort: thinking_effort.filter(|s| !s.trim().is_empty()),
        is_default: is_default != 0,
        is_embedding_default,
        temperature,
        timeout_secs: timeout_secs.max(1) as u32,
        max_retries: max_retries.max(0) as u32,
        created_at,
        updated_at,
    }
}

async fn list_providers(
    user: AuthUser,
    State(state): State<AppState>,
) -> AppResult<Json<Vec<LlmProviderDto>>> {
    let embedding_pid = state
        .settings
        .get_embedding_provider_id(&user.id)
        .await
        .unwrap_or(None);
    let uid = user.id.clone();
    let crypto = state.crypto.clone();
    let items = state
        .db
        .call(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT id, name, provider_kind, base_url, api_key_enc, chat_model, vision_model,
                        embedding_model, thinking_effort, is_default, temperature, timeout_secs,
                        max_retries, created_at, updated_at
                 FROM llm_providers
                 WHERE user_id = ?1
                 ORDER BY is_default DESC, created_at ASC",
            )?;
            let rows = stmt.query_map(params![uid], |r| {
                let id: String = r.get(0)?;
                let is_emb_def = embedding_pid.as_deref() == Some(id.as_str());
                Ok(row_to_dto(
                    &crypto,
                    id,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                    r.get(8)?,
                    r.get(9)?,
                    is_emb_def,
                    r.get(10)?,
                    r.get(11)?,
                    r.get(12)?,
                    r.get(13)?,
                    r.get(14)?,
                ))
            })?;
            let mut list = Vec::new();
            for row in rows {
                list.push(row?);
            }
            Ok(list)
        })
        .await?;

    Ok(Json(items))
}

async fn create_provider(
    user: AuthUser,
    State(state): State<AppState>,
    Json(req): Json<CreateProviderRequest>,
) -> AppResult<(StatusCode, Json<LlmProviderDto>)> {
    if !user.role.can_write() {
        return Err(AppError::Forbidden(
            "Viewer role cannot create AI providers".to_string(),
        ));
    }

    let name = req.name.trim().to_string();
    let chat_model = req.chat_model.trim().to_string();
    let embedding_model_pre = req
        .embedding_model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if name.is_empty() {
        return Err(AppError::BadRequest("Provider name is required".to_string()));
    }
    if req.provider_kind == ProviderKind::AgyCli {
        if chat_model.is_empty() {
            return Err(AppError::BadRequest(
                "Antigravity CLI requires a chatModel".to_string(),
            ));
        }
        if req.is_embedding_default == Some(true) {
            return Err(AppError::BadRequest(
                "Antigravity CLI does not support vector embeddings; choose a local or API provider for embeddings".to_string(),
            ));
        }
    } else if chat_model.is_empty() && embedding_model_pre.is_none() {
        return Err(AppError::BadRequest(
            "At least one of chatModel or embeddingModel is required".to_string(),
        ));
    }
    if req.is_default && chat_model.is_empty() {
        return Err(AppError::BadRequest(
            "A provider must specify a chatModel to be set as the Default AI provider".to_string(),
        ));
    }
    if req.is_embedding_default == Some(true) && embedding_model_pre.is_none() {
        return Err(AppError::BadRequest(
            "A provider must specify an embeddingModel to be set as the Embedding provider"
                .to_string(),
        ));
    }

    let stored_base_url = if req.provider_kind == ProviderKind::AgyCli {
        let normalized = AgyCliService::normalize_stored_executable(&req.base_url);
        AgyCliService::resolve_agy_binary(&normalized)?;
        normalized
    } else {
        let (_, openai_v1) = AiService::normalize_provider_urls(req.provider_kind, &req.base_url);
        let raw_url_to_validate = if req.base_url.trim().is_empty() {
            openai_v1
        } else {
            req.base_url.trim().to_string()
        };
        state
            .ssrf
            .validate_and_build_client(
                &raw_url_to_validate,
                UrlPolicy::AllowAdminLocalAi,
                Duration::from_secs(5),
            )
            .await?;
        raw_url_to_validate
    };

    let thinking_effort = match req.thinking_effort.as_deref() {
        Some(raw) => normalize_thinking_effort(raw).map_err(AppError::BadRequest)?,
        None => None,
    };

    let api_key_clean = req
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let api_key_enc = state
        .crypto
        .encrypt_opt(api_key_clean.as_deref())
        .map_err(|e| AppError::Internal(format!("Encryption failed: {e}")))?;

    let vision_model = req
        .vision_model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let embedding_model = if req.provider_kind == ProviderKind::AgyCli {
        None
    } else {
        embedding_model_pre
    };
    let temperature = req.temperature.unwrap_or(0.2).clamp(0.0, 2.0);
    let timeout_secs = req.timeout_secs.unwrap_or(120).clamp(5, 3600);
    let max_retries = req.max_retries.unwrap_or(2).clamp(0, 10);

    let id = format!("prov_{}", uuid::Uuid::new_v4().simple());
    let ts = now_iso();
    let uid = user.id.clone();
    let kind_str = req.provider_kind.as_str().to_string();

    let id_q = id.clone();
    let name_q = name.clone();
    let kind_q = kind_str.clone();
    let url_q = stored_base_url.clone();
    let enc_q = api_key_enc.clone();
    let chat_q = chat_model.clone();
    let vis_q = vision_model.clone();
    let emb_q = embedding_model.clone();
    let eff_q = thinking_effort.clone();
    let ts_q = ts.clone();
    let want_default = req.is_default;

    let actual_is_default = state
        .db
        .call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let existing_chat_count: i64 = tx.query_row(
                "SELECT COUNT(*) FROM llm_providers WHERE user_id = ?1 AND trim(chat_model) != ''",
                params![uid],
                |r| r.get(0),
            )?;
            let effective_default =
                !chat_q.is_empty() && (want_default || existing_chat_count == 0);
            if effective_default {
                tx.execute(
                    "UPDATE llm_providers SET is_default = 0 WHERE user_id = ?1",
                    params![uid],
                )?;
            }
            tx.execute(
                "INSERT INTO llm_providers (
                    id, user_id, name, provider_kind, base_url, api_key_enc, chat_model,
                    vision_model, embedding_model, thinking_effort, is_default, temperature,
                    timeout_secs, max_retries, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?15)",
                params![
                    id_q,
                    uid,
                    name_q,
                    kind_q,
                    url_q,
                    enc_q,
                    chat_q,
                    vis_q,
                    emb_q,
                    eff_q,
                    if effective_default { 1 } else { 0 },
                    temperature,
                    timeout_secs as i64,
                    max_retries as i64,
                    ts_q,
                ],
            )?;
            tx.commit()?;
            Ok(effective_default)
        })
        .await?;

    let existing_emb_pid = state
        .settings
        .get_embedding_provider_id(&user.id)
        .await
        .unwrap_or(None);
    let actual_is_embedding_default = if req.is_embedding_default == Some(true)
        || (req.is_embedding_default.is_none()
            && chat_model.is_empty()
            && embedding_model.is_some()
            && existing_emb_pid.is_none())
    {
        state
            .settings
            .set_embedding_provider_id(&user.id, Some(&id))
            .await?;
        true
    } else {
        false
    };

    let apply_to_mailboxes = req.apply_to_all_mailboxes.unwrap_or(true);
    if actual_is_default && apply_to_mailboxes {
        let _ = apply_default_provider_to_mailboxes_and_requeue(
            &state,
            &user.id,
            "Default AI provider created",
        )
        .await;
    }

    state
        .audit
        .record(
            Some(&user.id),
            "PROVIDER_CREATED",
            "llm_provider",
            Some(&id),
            json!({
                "name": name,
                "kind": kind_str,
                "isDefault": actual_is_default,
                "isEmbeddingDefault": actual_is_embedding_default,
                "appliedToAllMailboxes": actual_is_default && apply_to_mailboxes,
            }),
        )
        .await;

    let (has_api_key, api_key_preview) = mask_api_key(api_key_clean.as_deref());
    Ok((
        StatusCode::CREATED,
        Json(LlmProviderDto {
            id,
            name,
            provider_kind: req.provider_kind,
            base_url: stored_base_url,
            has_api_key,
            api_key_preview,
            chat_model,
            vision_model,
            embedding_model,
            thinking_effort,
            is_default: actual_is_default,
            is_embedding_default: actual_is_embedding_default,
            temperature,
            timeout_secs,
            max_retries,
            created_at: ts.clone(),
            updated_at: ts,
        }),
    ))
}

async fn update_provider(
    user: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<UpdateProviderRequest>,
) -> AppResult<Json<LlmProviderDto>> {
    if !user.role.can_write() {
        return Err(AppError::Forbidden(
            "Viewer role cannot update AI providers".to_string(),
        ));
    }

    let uid = user.id.clone();
    let pid = id.clone();
    let existing = state
        .db
        .call(move |conn| {
            conn.query_row(
                "SELECT id, name, provider_kind, base_url, api_key_enc, chat_model, vision_model,
                        embedding_model, thinking_effort, is_default, temperature, timeout_secs,
                        max_retries, created_at, updated_at
                 FROM llm_providers
                 WHERE id = ?1 AND user_id = ?2",
                params![pid, uid],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, Option<String>>(4)?,
                        r.get::<_, String>(5)?,
                        r.get::<_, Option<String>>(6)?,
                        r.get::<_, Option<String>>(7)?,
                        r.get::<_, Option<String>>(8)?,
                        r.get::<_, i64>(9)?,
                        r.get::<_, f64>(10)?,
                        r.get::<_, i64>(11)?,
                        r.get::<_, i64>(12)?,
                        r.get::<_, String>(13)?,
                        r.get::<_, String>(14)?,
                    ))
                },
            )
            .optional()
            .map_err(Into::into)
        })
        .await?;

    let Some((
        _id,
        cur_name,
        cur_kind_str,
        cur_url,
        cur_key_enc,
        cur_chat,
        cur_vision,
        cur_emb,
        cur_effort,
        cur_default,
        cur_temp,
        cur_timeout,
        cur_retries,
        created_at,
        _,
    )) = existing
    else {
        return Err(AppError::NotFound(format!("Provider '{id}' not found")));
    };

    let next_name = req
        .name
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or(cur_name);
    let next_kind = req
        .provider_kind
        .unwrap_or_else(|| ProviderKind::from_str(&cur_kind_str).unwrap_or(ProviderKind::Custom));
    let raw_next_url = req
        .base_url
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or(cur_url);

    let next_url = if next_kind == ProviderKind::AgyCli {
        let normalized = AgyCliService::normalize_stored_executable(&raw_next_url);
        AgyCliService::resolve_agy_binary(&normalized)?;
        normalized
    } else {
        state
            .ssrf
            .validate_and_build_client(
                &raw_next_url,
                UrlPolicy::AllowAdminLocalAi,
                Duration::from_secs(5),
            )
            .await?;
        raw_next_url
    };

    let next_key_enc = if req.clear_api_key == Some(true) {
        None
    } else if let Some(ref k) = req.api_key {
        let trimmed = k.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(
                state
                    .crypto
                    .encrypt(trimmed)
                    .map_err(|e| AppError::Internal(format!("Encryption failed: {e}")))?,
            )
        }
    } else {
        cur_key_enc
    };

    let next_chat = match req.chat_model {
        Some(s) => s.trim().to_string(),
        None => cur_chat,
    };
    let next_vision = match req.vision_model {
        Some(v) => {
            let t = v.trim();
            if t.is_empty() {
                None
            } else {
                Some(t.to_string())
            }
        }
        None => cur_vision,
    };
    let next_emb = if next_kind == ProviderKind::AgyCli {
        None
    } else {
        match req.embedding_model {
            Some(v) => {
                let t = v.trim();
                if t.is_empty() {
                    None
                } else {
                    Some(t.to_string())
                }
            }
            None => cur_emb,
        }
    };
    let next_effort = match req.thinking_effort {
        Some(v) => normalize_thinking_effort(&v).map_err(AppError::BadRequest)?,
        None => cur_effort,
    };
    let next_default = req.is_default.unwrap_or(cur_default != 0);

    if next_kind == ProviderKind::AgyCli {
        if next_chat.is_empty() {
            return Err(AppError::BadRequest(
                "Antigravity CLI requires a chatModel".to_string(),
            ));
        }
        if req.is_embedding_default == Some(true) {
            return Err(AppError::BadRequest(
                "Antigravity CLI does not support vector embeddings".to_string(),
            ));
        }
    } else if next_chat.is_empty() && next_emb.is_none() {
        return Err(AppError::BadRequest(
            "At least one of chatModel or embeddingModel is required".to_string(),
        ));
    }
    if next_default && next_chat.is_empty() {
        return Err(AppError::BadRequest(
            "A provider must specify a chatModel to be set as the Default AI provider".to_string(),
        ));
    }
    if req.is_embedding_default == Some(true) && next_emb.is_none() {
        return Err(AppError::BadRequest(
            "A provider must specify an embeddingModel to be set as the Embedding provider"
                .to_string(),
        ));
    }

    let cur_emb_pid = state
        .settings
        .get_embedding_provider_id(&user.id)
        .await
        .unwrap_or(None);
    let next_embedding_default = match req.is_embedding_default {
        Some(true) => {
            state
                .settings
                .set_embedding_provider_id(&user.id, Some(&id))
                .await?;
            true
        }
        Some(false) => {
            if cur_emb_pid.as_deref() == Some(id.as_str()) {
                state
                    .settings
                    .set_embedding_provider_id(&user.id, None)
                    .await?;
            }
            false
        }
        None => {
            if cur_emb_pid.as_deref() == Some(id.as_str()) {
                if next_emb.is_none() || next_kind == ProviderKind::AgyCli {
                    state
                        .settings
                        .set_embedding_provider_id(&user.id, None)
                        .await?;
                    false
                } else {
                    true
                }
            } else {
                false
            }
        }
    };
    let next_temp = req.temperature.unwrap_or(cur_temp).clamp(0.0, 2.0);
    let next_timeout = req
        .timeout_secs
        .unwrap_or(cur_timeout.max(5) as u32)
        .clamp(5, 3600);
    let next_retries = req
        .max_retries
        .unwrap_or(cur_retries.max(0) as u32)
        .clamp(0, 10);
    let ts = now_iso();

    let uid_q = user.id.clone();
    let pid_q = id.clone();
    let crypto = state.crypto.clone();
    let dto = state
        .db
        .call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if next_default {
                tx.execute(
                    "UPDATE llm_providers SET is_default = 0 WHERE user_id = ?1",
                    params![uid_q],
                )?;
            }
            tx.execute(
                "UPDATE llm_providers
                 SET name = ?1, provider_kind = ?2, base_url = ?3, api_key_enc = ?4,
                     chat_model = ?5, vision_model = ?6, embedding_model = ?7,
                     thinking_effort = ?8, is_default = ?9, temperature = ?10,
                     timeout_secs = ?11, max_retries = ?12, updated_at = ?13
                 WHERE id = ?14 AND user_id = ?15",
                params![
                    next_name,
                    next_kind.as_str(),
                    next_url,
                    next_key_enc,
                    next_chat,
                    next_vision,
                    next_emb,
                    next_effort,
                    if next_default { 1 } else { 0 },
                    next_temp,
                    next_timeout as i64,
                    next_retries as i64,
                    ts,
                    pid_q,
                    uid_q,
                ],
            )?;
            if next_chat.is_empty() {
                tx.execute(
                    "UPDATE email_accounts
                     SET llm_provider_id = NULL, updated_at = ?1
                     WHERE user_id = ?2 AND llm_provider_id = ?3",
                    params![ts, uid_q, pid_q],
                )?;
            }
            tx.commit()?;
            Ok(row_to_dto(
                &crypto,
                pid_q,
                next_name,
                next_kind.as_str().to_string(),
                next_url,
                next_key_enc,
                next_chat,
                next_vision,
                next_emb,
                next_effort,
                if next_default { 1 } else { 0 },
                next_embedding_default,
                next_temp,
                next_timeout as i64,
                next_retries as i64,
                created_at,
                ts,
            ))
        })
        .await?;

    let apply_to_mailboxes = req.apply_to_all_mailboxes.unwrap_or(true);
    if dto.is_default && apply_to_mailboxes {
        let _ = apply_default_provider_to_mailboxes_and_requeue(
            &state,
            &user.id,
            "Default AI provider updated",
        )
        .await;
    }

    state
        .audit
        .record(
            Some(&user.id),
            "PROVIDER_UPDATED",
            "llm_provider",
            Some(&id),
            json!({
                "isDefault": dto.is_default,
                "appliedToAllMailboxes": dto.is_default && apply_to_mailboxes,
            }),
        )
        .await;

    Ok(Json(dto))
}

async fn delete_provider(
    user: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<Json<Value>> {
    if !user.role.can_write() {
        return Err(AppError::Forbidden(
            "Viewer role cannot delete AI providers".to_string(),
        ));
    }

    let uid = user.id.clone();
    let pid = id.clone();
    let deleted = state
        .db
        .call(move |conn| {
            let changes = conn.execute(
                "DELETE FROM llm_providers WHERE id = ?1 AND user_id = ?2",
                params![pid, uid],
            )?;
            Ok(changes)
        })
        .await?;

    if deleted == 0 {
        return Err(AppError::NotFound(format!("Provider '{id}' not found")));
    }

    if state
        .settings
        .get_embedding_provider_id(&user.id)
        .await
        .unwrap_or(None)
        .as_deref()
        == Some(id.as_str())
    {
        let _ = state.settings.set_embedding_provider_id(&user.id, None).await;
    }

    state
        .audit
        .record(
            Some(&user.id),
            "PROVIDER_DELETED",
            "llm_provider",
            Some(&id),
            json!({}),
        )
        .await;

    Ok(Json(json!({ "success": true, "id": id })))
}

async fn test_provider_handler(
    user: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<Json<ProviderTestResultDto>> {
    if !user.role.can_write() {
        return Err(AppError::Forbidden(
            "Viewer role cannot run provider tests".to_string(),
        ));
    }

    let provider = state.ai.resolve_provider(&user.id, Some(&id)).await?;
    let user_ctx = Some(TaskUserContext {
        user_id: Some(user.id.clone()),
        username: user.username.clone(),
    });
    let res = state.ai.test_provider_record(&provider, user_ctx).await;
    Ok(Json(res))
}

async fn list_provider_models_handler(
    user: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<Json<DiscoverModelsResponse>> {
    let provider = state.ai.resolve_provider(&user.id, Some(&id)).await?;
    let res = state
        .ai
        .discover_models(
            &provider.base_url,
            Some(provider.provider_kind),
            provider.api_key.as_deref(),
        )
        .await?;
    Ok(Json(res))
}

async fn discover_models_handler(
    user: AuthUser,
    State(state): State<AppState>,
    Json(req): Json<DiscoverModelsRequest>,
) -> AppResult<Json<DiscoverModelsResponse>> {
    if !user.role.can_write() {
        return Err(AppError::Forbidden(
            "Viewer role cannot probe model discovery".to_string(),
        ));
    }
    let res = state
        .ai
        .discover_models(&req.base_url, req.provider_kind, req.api_key.as_deref())
        .await?;
    Ok(Json(res))
}

async fn query_model_effort_handler(
    user: AuthUser,
    State(state): State<AppState>,
    Json(req): Json<ModelEffortQueryRequest>,
) -> AppResult<Json<ModelEffortDto>> {
    if !user.role.can_write() {
        return Err(AppError::Forbidden(
            "Viewer role cannot probe model effort".to_string(),
        ));
    }
    let info = state
        .ai
        .agy()
        .probe_model_effort(req.executable.as_deref(), &req.model, false)
        .await?;
    Ok(Json(info))
}

async fn get_providers_health(
    user: AuthUser,
    State(state): State<AppState>,
) -> AppResult<Json<Vec<ProviderHealthDto>>> {
    let uid = user.id.clone();
    let rows: Vec<(String, String, String, String, bool)> = state
        .db
        .call(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT id, name, provider_kind, base_url, is_default
                 FROM llm_providers
                 WHERE user_id = ?1
                 ORDER BY is_default DESC, created_at ASC",
            )?;
            let mapped = stmt.query_map(params![uid], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)? != 0,
                ))
            })?;
            let mut out = Vec::new();
            for item in mapped {
                out.push(item?);
            }
            Ok(out)
        })
        .await?;

    let mut handles = Vec::with_capacity(rows.len());
    for (id, name, kind_str, base_url, is_default) in rows {
        let ssrf = state.ssrf.clone();
        let agy = state.ai.agy().clone();
        handles.push(tokio::spawn(async move {
            let kind = ProviderKind::from_str(&kind_str).unwrap_or(ProviderKind::Custom);
            if kind == ProviderKind::AgyCli {
                return match agy.check_health(&base_url).await {
                    Ok(ms) => ProviderHealthDto {
                        id,
                        name,
                        is_default,
                        reachable: true,
                        latency_ms: Some(ms),
                        error: None,
                    },
                    Err(err) => ProviderHealthDto {
                        id,
                        name,
                        is_default,
                        reachable: false,
                        latency_ms: None,
                        error: Some(err),
                    },
                };
            }
            let (native_base, openai_v1) = AiService::normalize_provider_urls(kind, &base_url);
            let probe_url = match kind {
                ProviderKind::Ollama => format!("{native_base}/api/tags"),
                ProviderKind::Lmstudio => format!("{native_base}/api/v0/models"),
                _ => format!("{openai_v1}/models"),
            };

            let start = Instant::now();
            match ssrf
                .validate_and_build_client(
                    &probe_url,
                    UrlPolicy::AllowAdminLocalAi,
                    Duration::from_secs(3),
                )
                .await
            {
                Ok((url, client)) => {
                    let host = url
                        .host_str()
                        .unwrap_or("localhost")
                        .trim_start_matches('[')
                        .trim_end_matches(']')
                        .to_string();
                    let port = url.port_or_known_default().unwrap_or(80);
                    let tcp_ok = tokio::time::timeout(
                        Duration::from_secs(3),
                        tokio::net::TcpStream::connect((host.as_str(), port)),
                    )
                    .await;
                    match tcp_ok {
                        Ok(Ok(_)) => {
                            let http_res = client.get(&probe_url).send().await;
                            let ms = start.elapsed().as_millis() as u64;
                            match http_res {
                                Ok(r) if r.status().as_u16() < 500 => ProviderHealthDto {
                                    id,
                                    name,
                                    is_default,
                                    reachable: true,
                                    latency_ms: Some(ms),
                                    error: None,
                                },
                                Ok(r) => ProviderHealthDto {
                                    id,
                                    name,
                                    is_default,
                                    reachable: false,
                                    latency_ms: Some(ms),
                                    error: Some(format!("HTTP {}", r.status())),
                                },
                                Err(e) => ProviderHealthDto {
                                    id,
                                    name,
                                    is_default,
                                    reachable: false,
                                    latency_ms: Some(ms),
                                    error: Some(e.to_string()),
                                },
                            }
                        }
                        Ok(Err(e)) => ProviderHealthDto {
                            id,
                            name,
                            is_default,
                            reachable: false,
                            latency_ms: None,
                            error: Some(e.to_string()),
                        },
                        Err(_) => ProviderHealthDto {
                            id,
                            name,
                            is_default,
                            reachable: false,
                            latency_ms: None,
                            error: Some("Connection timed out".to_string()),
                        },
                    }
                }
                Err(e) => ProviderHealthDto {
                    id,
                    name,
                    is_default,
                    reachable: false,
                    latency_ms: None,
                    error: Some(e.to_string()),
                },
            }
        }));
    }

    let mut results = Vec::with_capacity(handles.len());
    for h in handles {
        if let Ok(item) = h.await {
            results.push(item);
        }
    }
    Ok(Json(results))
}

struct CancelOnDrop(CancellationToken);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

async fn pull_model_handler(
    user: AuthUser,
    State(state): State<AppState>,
    Json(req): Json<PullModelRequest>,
) -> AppResult<impl IntoResponse> {
    if !user.role.can_write() {
        return Err(AppError::Forbidden(
            "Viewer role cannot pull Ollama models".to_string(),
        ));
    }

    let cancel_token = state.shutdown_token.child_token();
    let rx = state
        .ai
        .pull_ollama_model_stream(&req.base_url, &req.model, cancel_token.clone())
        .await?;

    state
        .audit
        .record(
            Some(&user.id),
            "PROVIDER_MODEL_PULL_STARTED",
            "llm_provider",
            Some(&req.model),
            json!({ "baseUrl": req.base_url, "model": req.model }),
        )
        .await;

    let stream = async_stream_channel(rx, CancelOnDrop(cancel_token));
    Ok(Sse::new(stream).keep_alive(KeepAlive::default()))
}

fn async_stream_channel(
    rx: tokio::sync::mpsc::Receiver<Result<axiom_shared::PullProgressEvent, String>>,
    guard: CancelOnDrop,
) -> impl Stream<Item = Result<Event, Infallible>> + Send {
    futures_util::stream::unfold((rx, Some(guard)), |(mut rx, guard)| async move {
        let item = rx.recv().await?;
        let ev = match item {
            Ok(progress) => {
                let data = serde_json::to_string(&progress).unwrap_or_else(|_| "{}".to_string());
                Event::default().data(data)
            }
            Err(err) => {
                let data = json!({
                    "status": "error",
                    "message": err,
                })
                .to_string();
                Event::default().data(data)
            }
        };
        Some((Ok(ev), (rx, guard)))
    })
}
