use crate::db::now_iso;
use crate::error::{AppError, AppResult};
use crate::middleware::auth::AuthUser;
use crate::services::email::{
    self,
    gmail::{build_gmail_auth_url, exchange_gmail_code},
    ms_graph::{initiate_device_code, poll_device_code_once, DevicePollOutcome},
    owa_cdp::{validate_owa_credentials_urls, OwaCdpConnector},
    AccountRuntimeContext,
};
use crate::services::embeddings::relink_or_cleanup_attachment_rag_on_removal;
use crate::state::AppState;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{get, post, put};
use axum::{Json, Router};
use axiom_shared::{
    AccountTestResultDto, AccountType, CreateAccountRequest, EmailAccountDto, GmailAuthUrlRequest,
    GmailAuthUrlResponse, GmailExchangeRequest, GmailExchangeResponse, MailFolderDto,
    MicrosoftDeviceCodeRequest, MicrosoftDeviceCodeResponse, MicrosoftPollRequest,
    MicrosoftPollResponse, OwaLoginRequest, OwaLoginResponse, SyncAccountResponse,
    TestAccountCredentialsRequest, UpdateAccountRequest, UserRole,
};
use rusqlite::{params, OptionalExtension, TransactionBehavior};
use serde_json::{json, Value};
use std::str::FromStr;
use uuid::Uuid;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", get(list_accounts).post(create_account))
        .route("/test-credentials", post(test_credentials))
        .route("/auth/microsoft-device-code", post(ms_device_code))
        .route("/auth/microsoft-poll", post(ms_poll))
        .route("/auth/gmail-url", post(gmail_url))
        .route("/auth/gmail-exchange", post(gmail_exchange))
        .route("/{id}", put(update_account).delete(delete_account))
        .route("/{id}/test", post(test_account))
        .route("/{id}/folders", get(list_account_folders))
        .route("/{id}/sync", post(sync_account))
        .route("/{id}/owa-login", post(owa_login))
}

fn map_account_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<EmailAccountDto> {
    let ptype_str: String = r.get(2)?;
    let cred_enc: String = r.get(5)?;
    let smtp_enc: Option<String> = r.get(6)?;
    let folders_json: String = r.get(7)?;
    Ok(EmailAccountDto {
        id: r.get(0)?,
        user_id: r.get(1)?,
        provider_type: AccountType::from_str(&ptype_str).unwrap_or(AccountType::Imap),
        email_address: r.get(3)?,
        display_name: r.get(4)?,
        has_credentials: !cred_enc.trim().is_empty(),
        has_smtp_config: smtp_enc.as_deref().map(|s| !s.trim().is_empty()).unwrap_or(false),
        selected_folders: serde_json::from_str(&folders_json)
            .unwrap_or_else(|_| vec!["INBOX".to_string()]),
        initial_sync_days: r.get(8)?,
        poll_interval_secs: r.get(9)?,
        two_way_sync: r.get::<_, i64>(10)? != 0,
        auto_draft_replies: r.get::<_, i64>(11)? != 0,
        custom_prompt: r.get(12)?,
        llm_provider_id: r.get(13)?,
        is_enabled: r.get::<_, i64>(14)? != 0,
        last_sync_at: r.get(15)?,
        last_error: r.get(16)?,
        created_at: r.get(17)?,
        updated_at: r.get(18)?,
    })
}

async fn verify_owned_llm_provider(
    state: &AppState,
    user_id: &str,
    provider_id: &str,
) -> AppResult<()> {
    let pid = provider_id.to_string();
    let uid = user_id.to_string();
    let chat_model: Option<String> = state
        .db
        .call(move |conn| {
            conn.query_row(
                "SELECT trim(chat_model) FROM llm_providers WHERE id = ?1 AND user_id = ?2",
                params![pid, uid],
                |r| r.get(0),
            )
            .optional()
            .map_err(Into::into)
        })
        .await?;
    let Some(chat_model) = chat_model else {
        return Err(AppError::BadRequest(
            "Invalid or unauthorized llmProviderId".to_string(),
        ));
    };
    if chat_model.is_empty() {
        return Err(AppError::BadRequest(
            "Selected AI provider is embedding-only and must specify a chatModel to be assigned to an email account".to_string(),
        ));
    }
    Ok(())
}

async fn get_account_dto(state: &AppState, user_id: &str, id: &str) -> AppResult<EmailAccountDto> {
    let uid = user_id.to_string();
    let aid = id.to_string();
    state
        .db
        .call(move |conn| {
            conn.query_row(
                "SELECT id, user_id, provider_type, email_address, display_name,
                        credentials_enc, smtp_config_enc, selected_folders_json,
                        initial_sync_days, poll_interval_secs, two_way_sync,
                        auto_draft_replies, custom_prompt, llm_provider_id,
                        is_enabled, last_sync_at, last_error, created_at, updated_at
                 FROM email_accounts WHERE id = ?1 AND user_id = ?2",
                params![aid, uid],
                map_account_row,
            )
            .optional()
            .map_err(Into::into)
        })
        .await?
        .ok_or_else(|| AppError::NotFound("Email account not found".to_string()))
}

async fn list_accounts(
    user: AuthUser,
    State(state): State<AppState>,
) -> AppResult<Json<Vec<EmailAccountDto>>> {
    let uid = user.id;
    let list = state
        .db
        .call(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT id, user_id, provider_type, email_address, display_name,
                        credentials_enc, smtp_config_enc, selected_folders_json,
                        initial_sync_days, poll_interval_secs, two_way_sync,
                        auto_draft_replies, custom_prompt, llm_provider_id,
                        is_enabled, last_sync_at, last_error, created_at, updated_at
                 FROM email_accounts WHERE user_id = ?1 ORDER BY created_at DESC",
            )?;
            let rows = stmt.query_map(params![uid], map_account_row)?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r?);
            }
            Ok(out)
        })
        .await?;
    Ok(Json(list))
}

fn credentials_has_browser_path(creds: &Value) -> bool {
    creds
        .get("browserPath")
        .and_then(|v| v.as_str())
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false)
}

async fn create_account(
    user: AuthUser,
    State(state): State<AppState>,
    Json(req): Json<CreateAccountRequest>,
) -> AppResult<(StatusCode, Json<EmailAccountDto>)> {
    if !user.role.can_write() {
        return Err(AppError::Forbidden("Write permission required".to_string()));
    }
    if req.provider_type == AccountType::OwaCdp {
        if user.role != UserRole::Admin && credentials_has_browser_path(&req.credentials) {
            return Err(AppError::Forbidden(
                "Only administrators may specify a custom browserPath".to_string(),
            ));
        }
        validate_owa_credentials_urls(&state.ssrf, &req.credentials, None).await?;
    }
    let email_addr = req.email_address.trim().to_ascii_lowercase();
    if email_addr.is_empty() || !email_addr.contains('@') {
        return Err(AppError::BadRequest("Valid emailAddress is required".to_string()));
    }
    let display_name = req
        .display_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&email_addr)
        .to_string();

    let id = Uuid::new_v4().to_string();
    let mut final_creds = req.credentials.clone();
    if req.provider_type == AccountType::OwaCdp {
        if let Some(promoted) = state
            .owa_sessions
            .promote_pending_session(&email_addr, &id, &state.data_dir)
            .await
        {
            if let (Some(dst), Some(src)) = (final_creds.as_object_mut(), promoted.as_object()) {
                for (k, v) in src {
                    dst.insert(k.clone(), v.clone());
                }
            }
        }
    }

    let creds_str = serde_json::to_string(&final_creds).unwrap_or_else(|_| "{}".into());
    let creds_enc = state
        .crypto
        .encrypt(&creds_str)
        .map_err(|e| AppError::Internal(format!("Credential encryption failed: {e}")))?;

    let smtp_enc = match req.smtp_config {
        Some(ref s) if !s.is_null() => {
            let s_str = serde_json::to_string(s).unwrap_or_else(|_| "{}".into());
            Some(
                state
                    .crypto
                    .encrypt(&s_str)
                    .map_err(|e| AppError::Internal(format!("SMTP encryption failed: {e}")))?,
            )
        }
        _ => None,
    };

    let folders = req
        .selected_folders
        .filter(|f| !f.is_empty())
        .unwrap_or_else(|| vec!["INBOX".to_string()]);
    let folders_json = serde_json::to_string(&folders).unwrap_or_else(|_| "[\"INBOX\"]".into());
    let initial_sync_days = req.initial_sync_days.unwrap_or(30).clamp(1, 3650);
    let poll_interval_secs = req.poll_interval_secs.unwrap_or(60).clamp(15, 86400);
    let two_way_sync = req.two_way_sync.unwrap_or(false);
    let auto_draft_replies = req.auto_draft_replies.unwrap_or(false);
    let is_enabled = req.is_enabled.unwrap_or(true);
    let now = now_iso();

    let uid = user.id.clone();
    let aid = id.clone();
    let ptype = req.provider_type.as_str().to_string();
    let custom_prompt = req.custom_prompt.clone();
    let llm_provider_id = req.llm_provider_id.filter(|s| !s.trim().is_empty());
    if let Some(ref pid) = llm_provider_id {
        verify_owned_llm_provider(&state, &user.id, pid).await?;
    }

    state
        .db
        .call(move |conn| {
            conn.execute(
                "INSERT INTO email_accounts (
                    id, user_id, provider_type, email_address, display_name,
                    credentials_enc, smtp_config_enc, selected_folders_json,
                    initial_sync_days, poll_interval_secs, two_way_sync,
                    auto_draft_replies, custom_prompt, llm_provider_id,
                    sync_cursor_json, is_enabled, created_at, updated_at
                 ) VALUES (
                    ?1, ?2, ?3, ?4, ?5,
                    ?6, ?7, ?8,
                    ?9, ?10, ?11,
                    ?12, ?13, ?14,
                    '{}', ?15, ?16, ?16
                 )",
                params![
                    aid,
                    uid,
                    ptype,
                    email_addr,
                    display_name,
                    creds_enc,
                    smtp_enc,
                    folders_json,
                    initial_sync_days,
                    poll_interval_secs,
                    if two_way_sync { 1 } else { 0 },
                    if auto_draft_replies { 1 } else { 0 },
                    custom_prompt,
                    llm_provider_id,
                    if is_enabled { 1 } else { 0 },
                    now,
                ],
            )?;
            Ok(())
        })
        .await?;

    state
        .audit
        .record(
            Some(&user.id),
            "ACCOUNT_CREATE",
            "email_account",
            Some(&id),
            json!({ "providerType": req.provider_type.as_str() }),
        )
        .await;

    let dto = get_account_dto(&state, &user.id, &id).await?;
    Ok((StatusCode::CREATED, Json(dto)))
}

async fn update_account(
    user: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<UpdateAccountRequest>,
) -> AppResult<Json<EmailAccountDto>> {
    if !user.role.can_write() {
        return Err(AppError::Forbidden("Write permission required".to_string()));
    }
    let existing = state.pipeline.load_account_for_user(&user.id, &id).await?;

    let display_name = req
        .display_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&existing.display_name)
        .to_string();
    let email_address = req
        .email_address
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| existing.email_address.clone());

    let merged_creds = if let Some(new_creds) = req.credentials {
        if existing.provider_type == AccountType::OwaCdp
            && user.role != UserRole::Admin
            && credentials_has_browser_path(&new_creds)
        {
            return Err(AppError::Forbidden(
                "Only administrators may specify a custom browserPath".to_string(),
            ));
        }
        let mut base = existing.credentials_json.clone();
        if let (Some(base_obj), Some(new_obj)) = (base.as_object_mut(), new_creds.as_object()) {
            for (k, v) in new_obj {
                let is_blank_str = v.as_str().map(|s| s.trim().is_empty()).unwrap_or(false);
                let skip_blank_protected = matches!(
                    k.as_str(),
                    "password"
                        | "pass"
                        | "imapPass"
                        | "smtpPass"
                        | "clientSecret"
                        | "host"
                        | "imapHost"
                        | "username"
                        | "imapUser"
                        | "smtpHost"
                        | "smtpUser"
                        | "owaUrl"
                        | "tenantId"
                        | "clientId"
                ) && is_blank_str;
                if !skip_blank_protected && !v.is_null() {
                    base_obj.insert(k.clone(), v.clone());
                }
            }
            base
        } else {
            new_creds
        }
    } else {
        existing.credentials_json.clone()
    };
    if existing.provider_type == AccountType::OwaCdp {
        validate_owa_credentials_urls(&state.ssrf, &merged_creds, None).await?;
    }
    let cred_enc = state
        .crypto
        .encrypt(&serde_json::to_string(&merged_creds).unwrap_or_else(|_| "{}".into()))
        .map_err(|e| AppError::Internal(format!("Encrypt credentials failed: {e}")))?;

    let smtp_enc = if req.clear_smtp_config == Some(true) {
        None
    } else if let Some(new_smtp) = req.smtp_config {
        let mut base = existing.smtp_config_json.clone().unwrap_or_else(|| json!({}));
        if let (Some(base_obj), Some(new_obj)) = (base.as_object_mut(), new_smtp.as_object()) {
            for (k, v) in new_obj {
                let is_blank_str = v.as_str().map(|s| s.trim().is_empty()).unwrap_or(false);
                let skip_blank = matches!(
                    k.as_str(),
                    "password" | "pass" | "smtpPass" | "host" | "smtpHost" | "username" | "smtpUser"
                ) && is_blank_str;
                if !skip_blank && !v.is_null() {
                    base_obj.insert(k.clone(), v.clone());
                }
            }
        } else {
            base = new_smtp;
        }
        Some(
            state
                .crypto
                .encrypt(&serde_json::to_string(&base).unwrap_or_else(|_| "{}".into()))
                .map_err(|e| AppError::Internal(format!("Encrypt SMTP failed: {e}")))?,
        )
    } else if let Some(ref existing_smtp) = existing.smtp_config_json {
        Some(
            state
                .crypto
                .encrypt(&serde_json::to_string(existing_smtp).unwrap_or_else(|_| "{}".into()))
                .map_err(|e| AppError::Internal(format!("Encrypt SMTP failed: {e}")))?,
        )
    } else {
        None
    };

    let folders = req
        .selected_folders
        .filter(|f| !f.is_empty())
        .unwrap_or_else(|| existing.selected_folders.clone());
    let folders_json = serde_json::to_string(&folders).unwrap_or_else(|_| "[\"INBOX\"]".into());
    let initial_sync_days = req
        .initial_sync_days
        .unwrap_or(existing.initial_sync_days)
        .clamp(1, 3650);
    let poll_interval_secs = req
        .poll_interval_secs
        .unwrap_or(existing.poll_interval_secs)
        .clamp(15, 86400);
    let two_way_sync = req.two_way_sync.unwrap_or(existing.two_way_sync);
    let auto_draft_replies = req.auto_draft_replies.unwrap_or(existing.auto_draft_replies);
    let custom_prompt = match req.custom_prompt {
        Some(s) if s.trim().is_empty() => None,
        Some(s) => Some(s),
        None => existing.custom_prompt,
    };
    let llm_provider_id = match req.llm_provider_id {
        Some(s) if s.trim().is_empty() => None,
        Some(s) => {
            let trimmed = s.trim().to_string();
            verify_owned_llm_provider(&state, &user.id, &trimmed).await?;
            Some(trimmed)
        }
        None => existing.llm_provider_id,
    };
    let is_enabled = req.is_enabled.unwrap_or(existing.is_enabled);
    let now = now_iso();

    let aid = id.clone();
    let uid = user.id.clone();
    state
        .db
        .call(move |conn| {
            conn.execute(
                "UPDATE email_accounts
                 SET email_address = ?1, display_name = ?2, credentials_enc = ?3,
                     smtp_config_enc = ?4, selected_folders_json = ?5,
                     initial_sync_days = ?6, poll_interval_secs = ?7, two_way_sync = ?8,
                     auto_draft_replies = ?9, custom_prompt = ?10, llm_provider_id = ?11,
                     is_enabled = ?12, updated_at = ?13
                 WHERE id = ?14 AND user_id = ?15",
                params![
                    email_address,
                    display_name,
                    cred_enc,
                    smtp_enc,
                    folders_json,
                    initial_sync_days,
                    poll_interval_secs,
                    if two_way_sync { 1 } else { 0 },
                    if auto_draft_replies { 1 } else { 0 },
                    custom_prompt,
                    llm_provider_id,
                    if is_enabled { 1 } else { 0 },
                    now,
                    aid,
                    uid,
                ],
            )?;
            Ok(())
        })
        .await?;

    let dto = get_account_dto(&state, &user.id, &id).await?;
    Ok(Json(dto))
}

async fn delete_account(
    user: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<Json<Value>> {
    if !user.role.can_write() {
        return Err(AppError::Forbidden("Write permission required".to_string()));
    }

    let uid = user.id.clone();
    let aid = id.clone();
    let deleted = state
        .db
        .call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let mut stmt = tx.prepare(
                "SELECT id FROM emails WHERE account_id = ?1 AND user_id = ?2",
            )?;
            let acct_eids = stmt
                .query_map(params![aid, uid], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            drop(stmt);
            if !acct_eids.is_empty() {
                relink_or_cleanup_attachment_rag_on_removal(&tx, &uid, &acct_eids, false)?;
            }
            let c = tx.execute(
                "DELETE FROM email_accounts WHERE id = ?1 AND user_id = ?2",
                params![aid, uid],
            )?;
            tx.commit()?;
            Ok(c)
        })
        .await?;

    if deleted == 0 {
        return Err(AppError::NotFound("Email account not found".to_string()));
    }

    state.owa_sessions.remove_account(&id).await;

    state
        .audit
        .record(
            Some(&user.id),
            "ACCOUNT_DELETE",
            "email_account",
            Some(&id),
            json!({}),
        )
        .await;

    Ok(Json(json!({ "success": true })))
}

async fn test_credentials(
    user: AuthUser,
    State(state): State<AppState>,
    Json(req): Json<TestAccountCredentialsRequest>,
) -> AppResult<Json<AccountTestResultDto>> {
    if !user.role.can_write() {
        return Err(AppError::Forbidden("Write permission required".to_string()));
    }
    if req.provider_type == AccountType::OwaCdp
        && user.role != UserRole::Admin
        && credentials_has_browser_path(&req.credentials)
    {
        return Err(AppError::Forbidden(
            "Only administrators may specify a custom browserPath".to_string(),
        ));
    }
    let ctx = AccountRuntimeContext {
        account_id: None,
        user_id: user.id,
        email_address: req.email_address.unwrap_or_default(),
        display_name: req.display_name.unwrap_or_default(),
        credentials_json: req.credentials,
        smtp_config_json: req.smtp_config,
        db: state.db.clone(),
        crypto: state.crypto.clone(),
        data_dir: state.data_dir.clone(),
        owa_registry: state.owa_sessions.clone(),
        ssrf: state.ssrf.clone(),
        allow_custom_browser_path: user.role == UserRole::Admin,
    };
    let connector = email::create_connector(req.provider_type, ctx)?;
    connector.test_connection().await?;
    let folders_count = connector.list_folders().await.ok().map(|f| f.len());
    Ok(Json(AccountTestResultDto {
        success: true,
        message: "Connection verified successfully".to_string(),
        folders_count,
    }))
}

async fn test_account(
    user: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<Json<AccountTestResultDto>> {
    if !user.role.can_write() {
        return Err(AppError::Forbidden("Write permission required".to_string()));
    }
    let acct = state.pipeline.load_account_for_user(&user.id, &id).await?;
    if acct.provider_type == AccountType::OwaCdp
        && user.role != UserRole::Admin
        && credentials_has_browser_path(&acct.credentials_json)
    {
        return Err(AppError::Forbidden(
            "Only administrators may specify a custom browserPath".to_string(),
        ));
    }
    let connector = state.pipeline.build_connector_from_row(&acct)?;
    match connector.test_connection().await {
        Ok(()) => {
            let aid = id.clone();
            let ts = now_iso();
            let _ = state
                .db
                .call(move |conn| {
                    conn.execute(
                        "UPDATE email_accounts SET last_error = NULL, updated_at = ?1 WHERE id = ?2",
                        params![ts, aid],
                    )?;
                    Ok(())
                })
                .await;
            let folders_count = connector.list_folders().await.ok().map(|f| f.len());
            Ok(Json(AccountTestResultDto {
                success: true,
                message: "Connection verified successfully".to_string(),
                folders_count,
            }))
        }
        Err(e) => {
            let err_msg = e.to_string();
            let aid = id.clone();
            let ts = now_iso();
            let err_db = err_msg.clone();
            let _ = state
                .db
                .call(move |conn| {
                    conn.execute(
                        "UPDATE email_accounts SET last_error = ?1, updated_at = ?2 WHERE id = ?3",
                        params![err_db, ts, aid],
                    )?;
                    Ok(())
                })
                .await;
            Err(e)
        }
    }
}

async fn list_account_folders(
    user: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<Json<Vec<MailFolderDto>>> {
    let acct = state.pipeline.load_account_for_user(&user.id, &id).await?;
    if acct.provider_type == AccountType::OwaCdp
        && user.role != UserRole::Admin
        && credentials_has_browser_path(&acct.credentials_json)
    {
        return Err(AppError::Forbidden(
            "Only administrators may specify a custom browserPath".to_string(),
        ));
    }
    let connector = state.pipeline.build_connector_from_row(&acct)?;
    let folders = connector.list_folders().await?;
    Ok(Json(folders))
}

async fn sync_account(
    user: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<Json<SyncAccountResponse>> {
    if !user.role.can_write() {
        return Err(AppError::Forbidden("Write permission required".to_string()));
    }
    let acct = state.pipeline.load_account_for_user(&user.id, &id).await?;
    if acct.provider_type == AccountType::OwaCdp
        && user.role != UserRole::Admin
        && credentials_has_browser_path(&acct.credentials_json)
    {
        return Err(AppError::Forbidden(
            "Only administrators may specify a custom browserPath".to_string(),
        ));
    }
    let res = state.pipeline.sync_account(&user.id, &id).await?;
    Ok(Json(res))
}

async fn ms_device_code(
    user: AuthUser,
    State(state): State<AppState>,
    Json(req): Json<MicrosoftDeviceCodeRequest>,
) -> AppResult<Json<MicrosoftDeviceCodeResponse>> {
    if !user.role.can_write() {
        return Err(AppError::Forbidden("Write permission required".to_string()));
    }
    let resp = initiate_device_code(&state.ssrf, &req).await?;
    Ok(Json(resp))
}

async fn ms_poll(
    user: AuthUser,
    State(state): State<AppState>,
    Json(req): Json<MicrosoftPollRequest>,
) -> AppResult<Json<MicrosoftPollResponse>> {
    if !user.role.can_write() {
        return Err(AppError::Forbidden("Write permission required".to_string()));
    }
    match poll_device_code_once(
        &state.ssrf,
        &req.device_code,
        req.client_id.as_deref(),
        req.tenant_id.as_deref(),
        req.oauth_base_url.as_deref(),
        req.graph_base_url.as_deref(),
    )
    .await?
    {
        DevicePollOutcome::Pending => Ok(Json(MicrosoftPollResponse {
            status: "pending".to_string(),
            account: None,
            message: Some("Waiting for authorization".to_string()),
        })),
        DevicePollOutcome::Success {
            email_address,
            display_name,
            credentials_json,
        } => {
            let final_disp = req
                .display_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(&display_name)
                .to_string();
            let account = upsert_oauth_account(
                &state,
                &user.id,
                AccountType::Microsoft,
                &email_address,
                &final_disp,
                &credentials_json,
                req.initial_sync_days.unwrap_or(30),
            )
            .await?;
            Ok(Json(MicrosoftPollResponse {
                status: "success".to_string(),
                account: Some(account),
                message: Some("Microsoft account connected".to_string()),
            }))
        }
    }
}

async fn gmail_url(
    user: AuthUser,
    State(state): State<AppState>,
    Json(req): Json<GmailAuthUrlRequest>,
) -> AppResult<Json<GmailAuthUrlResponse>> {
    if !user.role.can_write() {
        return Err(AppError::Forbidden("Write permission required".to_string()));
    }
    let state_tok = Uuid::new_v4().to_string();
    state.oauth_states.store(state_tok.clone(), user.id.clone());
    Ok(Json(build_gmail_auth_url(&req, &state_tok)))
}

async fn gmail_exchange(
    user: AuthUser,
    State(state): State<AppState>,
    Json(req): Json<GmailExchangeRequest>,
) -> AppResult<Json<GmailExchangeResponse>> {
    if !user.role.can_write() {
        return Err(AppError::Forbidden("Write permission required".to_string()));
    }
    if req.code.trim().is_empty() {
        return Err(AppError::BadRequest("Authorization code is required".to_string()));
    }
    if let Some(ref st) = req.state {
        let trimmed = st.trim();
        if trimmed.is_empty() || !state.oauth_states.consume(trimmed, &user.id) {
            return Err(AppError::BadRequest(
                "Invalid or expired OAuth state".to_string(),
            ));
        }
    }
    let outcome = exchange_gmail_code(&state.ssrf, &req).await?;
    let account = upsert_oauth_account(
        &state,
        &user.id,
        AccountType::Google,
        &outcome.email_address,
        &outcome.display_name,
        &outcome.credentials_json,
        req.initial_sync_days.unwrap_or(30),
    )
    .await?;
    Ok(Json(GmailExchangeResponse {
        status: "success".to_string(),
        account,
    }))
}

async fn upsert_oauth_account(
    state: &AppState,
    user_id: &str,
    provider_type: AccountType,
    email_address: &str,
    display_name: &str,
    credentials_json: &Value,
    initial_sync_days: u32,
) -> AppResult<EmailAccountDto> {
    let cred_str = serde_json::to_string(credentials_json).unwrap_or_else(|_| "{}".into());
    let cred_enc = state
        .crypto
        .encrypt(&cred_str)
        .map_err(|e| AppError::Internal(format!("Credential encryption failed: {e}")))?;

    let uid = user_id.to_string();
    let ptype = provider_type.as_str().to_string();
    let email = email_address.to_ascii_lowercase();
    let disp = display_name.to_string();
    let sync_days = initial_sync_days.clamp(1, 3650);
    let now = now_iso();

    let account_id = state
        .db
        .call(move |conn| {
            let existing: Option<String> = conn
                .query_row(
                    "SELECT id FROM email_accounts
                     WHERE user_id = ?1 AND provider_type = ?2 AND lower(email_address) = ?3
                     LIMIT 1",
                    params![uid, ptype, email],
                    |r| r.get(0),
                )
                .optional()?;

            if let Some(eid) = existing {
                conn.execute(
                    "UPDATE email_accounts
                     SET display_name = ?1, credentials_enc = ?2, last_error = NULL, updated_at = ?3
                     WHERE id = ?4",
                    params![disp, cred_enc, now, eid],
                )?;
                Ok(eid)
            } else {
                let nid = Uuid::new_v4().to_string();
                conn.execute(
                    "INSERT INTO email_accounts (
                        id, user_id, provider_type, email_address, display_name,
                        credentials_enc, selected_folders_json, initial_sync_days,
                        poll_interval_secs, two_way_sync, auto_draft_replies,
                        sync_cursor_json, is_enabled, created_at, updated_at
                     ) VALUES (
                        ?1, ?2, ?3, ?4, ?5,
                        ?6, '[\"INBOX\"]', ?7,
                        60, 0, 0,
                        '{}', 1, ?8, ?8
                     )",
                    params![nid, uid, ptype, email, disp, cred_enc, sync_days, now],
                )?;
                Ok(nid)
            }
        })
        .await?;

    state
        .audit
        .record(
            Some(user_id),
            "ACCOUNT_OAUTH_CONNECT",
            "email_account",
            Some(&account_id),
            json!({ "providerType": provider_type.as_str(), "email": email_address }),
        )
        .await;

    get_account_dto(state, user_id, &account_id).await
}

async fn owa_login(
    user: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
    body: Option<Json<OwaLoginRequest>>,
) -> AppResult<Json<OwaLoginResponse>> {
    if !user.role.can_write() {
        return Err(AppError::Forbidden("Write permission required".to_string()));
    }
    let acct = state.pipeline.load_account_for_user(&user.id, &id).await?;
    if acct.provider_type != AccountType::OwaCdp {
        return Err(AppError::BadRequest(format!(
            "Account providerType '{}' is not 'owa_cdp'",
            acct.provider_type
        )));
    }
    let req = body.map(|b| b.0).unwrap_or_default();
    let req_has_browser_path = req
        .browser_path
        .as_deref()
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);
    if user.role != UserRole::Admin
        && (req_has_browser_path || credentials_has_browser_path(&acct.credentials_json))
    {
        return Err(AppError::Forbidden(
            "Only administrators may specify a custom browserPath".to_string(),
        ));
    }
    let connector = OwaCdpConnector::new(AccountRuntimeContext {
        account_id: Some(acct.id.clone()),
        user_id: acct.user_id.clone(),
        email_address: acct.email_address.clone(),
        display_name: acct.display_name.clone(),
        credentials_json: acct.credentials_json.clone(),
        smtp_config_json: acct.smtp_config_json.clone(),
        db: state.db.clone(),
        crypto: state.crypto.clone(),
        data_dir: state.data_dir.clone(),
        owa_registry: state.owa_sessions.clone(),
        ssrf: state.ssrf.clone(),
        allow_custom_browser_path: user.role == UserRole::Admin,
    })?;
    let res = connector.interactive_login(&req).await?;
    let aid_clear = id.clone();
    let ts_clear = now_iso();
    let _ = state
        .db
        .call(move |conn| {
            conn.execute(
                "UPDATE email_accounts SET last_error = NULL, updated_at = ?1 WHERE id = ?2",
                params![ts_clear, aid_clear],
            )?;
            Ok(())
        })
        .await;
    Ok(Json(res))
}
