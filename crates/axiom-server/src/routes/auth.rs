use crate::db::now_iso;
use crate::error::{AppError, AppResult};
use crate::middleware::auth::{
    sign_access_jwt, AuthUser, AUTH_COOKIE_NAME, REFRESH_COOKIE_NAME, REFRESH_TOKEN_TTL_DAYS,
};
use crate::services::crypto::CryptoService;
use crate::state::AppState;
use axum::extract::State;
use axum::http::{header, HeaderMap};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use chrono::{Duration as ChronoDuration, SecondsFormat, Utc};
use cookie::time::Duration as CookieDuration;
use cookie::{Cookie, SameSite};
use axiom_shared::{
    AuthResponse, ChangePasswordRequest, LoginRequest, MeResponse, PublicUser, RefreshRequest,
    SessionInfo, SetupRequest, SetupStatusResponse, StreamTicketResponse, UserRole,
};
use rusqlite::{params, OptionalExtension, TransactionBehavior};
use serde_json::json;
use std::str::FromStr;
use uuid::Uuid;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/setup-status", get(setup_status_handler))
        .route("/setup", post(setup_handler))
        .route("/login", post(login_handler))
        .route("/refresh", post(refresh_handler))
        .route("/logout", post(logout_handler))
        .route("/me", get(me_handler))
        .route("/change-password", post(change_password_handler))
        .route("/sessions", get(list_sessions_handler))
        .route("/sessions/{id}", delete(revoke_session_handler))
        .route("/stream-ticket", post(stream_ticket_handler))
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

fn extract_header_ip(headers: &HeaderMap, header_name: &str) -> Option<String> {
    headers
        .get(header_name)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(',').next())
        .map(|s| s.trim().chars().take(64).collect::<String>())
        .filter(|s| !s.is_empty())
}

fn extract_client_meta(headers: &HeaderMap) -> (Option<String>, Option<String>) {
    let user_agent = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().chars().take(256).collect::<String>())
        .filter(|s| !s.is_empty());

    let ip_addr = extract_header_ip(headers, "cf-connecting-ip")
        .or_else(|| extract_header_ip(headers, "x-forwarded-for"));

    (user_agent, ip_addr)
}

pub fn is_https_request(headers: &HeaderMap) -> bool {
    if let Some(xfp) = headers.get("x-forwarded-proto").and_then(|v| v.to_str().ok()) {
        if let Some(first_hop) = xfp.split(',').map(str::trim).find(|s| !s.is_empty()) {
            if first_hop.eq_ignore_ascii_case("https") {
                return true;
            }
        }
    }

    if let Some(cfv) = headers.get("cf-visitor").and_then(|v| v.to_str().ok()) {
        if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(cfv) {
            if parsed
                .get("scheme")
                .and_then(|s| s.as_str())
                .is_some_and(|s| s.eq_ignore_ascii_case("https"))
            {
                return true;
            }
        } else {
            let compact: String = cfv
                .chars()
                .filter(|c| !c.is_ascii_whitespace())
                .collect::<String>()
                .to_ascii_lowercase();
            if compact.contains("\"scheme\":\"https\"") {
                return true;
            }
        }
    }

    if let Some(fwd) = headers.get("forwarded").and_then(|v| v.to_str().ok()) {
        if let Some(first_hop) = fwd.split(',').map(str::trim).find(|s| !s.is_empty()) {
            for param in first_hop.split(';') {
                if let Some((k, v)) = param.split_once('=') {
                    if k.trim().eq_ignore_ascii_case("proto") {
                        if v.trim().trim_matches('"').eq_ignore_ascii_case("https") {
                            return true;
                        }
                        break;
                    }
                }
            }
        }
    }

    false
}

fn build_auth_cookies(
    access_token: &str,
    refresh_token: &str,
    headers: &HeaderMap,
) -> (Cookie<'static>, Cookie<'static>) {
    let is_secure = is_https_request(headers);

    let access_cookie = Cookie::build((AUTH_COOKIE_NAME, access_token.to_string()))
        .http_only(true)
        .secure(is_secure)
        .same_site(SameSite::Lax)
        .path("/")
        .max_age(CookieDuration::seconds(86_400))
        .build();

    let refresh_cookie = Cookie::build((REFRESH_COOKIE_NAME, refresh_token.to_string()))
        .http_only(true)
        .secure(is_secure)
        .same_site(SameSite::Lax)
        .path("/api/auth")
        .max_age(CookieDuration::days(REFRESH_TOKEN_TTL_DAYS))
        .build();

    (access_cookie, refresh_cookie)
}

async fn setup_status_handler(State(state): State<AppState>) -> AppResult<Json<SetupStatusResponse>> {
    let user_count: i64 = state
        .db
        .call(|conn| Ok(conn.query_row("SELECT COUNT(*) FROM users", [], |r| r.get(0))?))
        .await?;

    Ok(Json(SetupStatusResponse {
        needs_setup: user_count == 0,
        user_count,
    }))
}

async fn setup_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(body): Json<SetupRequest>,
) -> Result<Response, AppError> {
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

    let refresh_token = CryptoService::generate_opaque_token();
    let refresh_hash = CryptoService::hash_token(&refresh_token);
    let user_id = Uuid::new_v4().to_string();
    let session_id = Uuid::new_v4().to_string();
    let now = now_iso();
    let refresh_exp = (Utc::now() + ChronoDuration::days(REFRESH_TOKEN_TTL_DAYS))
        .to_rfc3339_opts(SecondsFormat::Millis, true);
    let (user_agent, ip_addr) = extract_client_meta(&headers);

    let uname_c = username.clone();
    let dname_c = display_name.clone();
    let uid_c = user_id.clone();
    let sid_c = session_id.clone();
    let now_c = now.clone();
    let audit_id = Uuid::new_v4().to_string();

    let setup_res = state
        .db
        .call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let count: i64 = tx.query_row("SELECT COUNT(*) FROM users", [], |r| r.get(0))?;
            if count > 0 {
                return Ok(Err(AppError::SetupAlreadyCompleted));
            }

            tx.execute(
                "INSERT INTO users (id, username, display_name, role, password_hash, settings_json, created_at, updated_at)
                 VALUES (?1, ?2, ?3, 'admin', ?4, '{}', ?5, ?5)",
                params![uid_c, uname_c, dname_c, pw_hash, now_c],
            )?;

            tx.execute(
                "INSERT INTO user_sessions (id, user_id, refresh_token_hash, user_agent, ip_addr, expires_at, last_used_at, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
                params![sid_c, uid_c, refresh_hash, user_agent, ip_addr, refresh_exp, now_c],
            )?;

            tx.execute(
                "INSERT INTO audit_logs (id, user_id, action, entity_type, entity_id, details_json, created_at)
                 VALUES (?1, ?2, 'USER_SETUP', 'user', ?2, ?3, ?4)",
                params![
                    audit_id,
                    uid_c,
                    json!({ "username": uname_c, "role": "admin" }).to_string(),
                    now_c
                ],
            )?;

            tx.commit()?;
            Ok(Ok(()))
        })
        .await?;

    setup_res?;

    let secret = state.crypto.jwt_secret();
    let (access_token, expires_at) = sign_access_jwt(
        &user_id,
        &session_id,
        &username,
        UserRole::Admin,
        secret.as_ref(),
    )?;

    let (access_cookie, refresh_cookie) = build_auth_cookies(&access_token, &refresh_token, &headers);
    let user = PublicUser {
        id: user_id,
        username,
        display_name,
        role: UserRole::Admin,
        created_at: now.clone(),
        updated_at: now,
    };

    Ok((
        jar.add(access_cookie).add(refresh_cookie),
        Json(AuthResponse {
            access_token,
            refresh_token,
            expires_at,
            user,
        }),
    )
        .into_response())
}

async fn login_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(body): Json<LoginRequest>,
) -> Result<Response, AppError> {
    let username = body.username.trim().to_string();
    if username.is_empty() || body.password.is_empty() {
        return Err(AppError::BadRequest(
            "Username and password are required".to_string(),
        ));
    }

    let uname_q = username.clone();
    let user_row: Option<(String, String, String, String, String, String, String)> = state
        .db
        .call(move |conn| {
            Ok(conn
                .query_row(
                    "SELECT id, username, display_name, role, password_hash, created_at, updated_at
                     FROM users WHERE username = ?1",
                    params![uname_q],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                            r.get(6)?,
                        ))
                    },
                )
                .optional()?)
        })
        .await?;

    let pw = body.password.clone();
    let (id, uname, display_name, role_str, pw_hash, created_at, updated_at) = match user_row {
        Some(row) => row,
        None => {
            // Constant-work dummy Argon2 verification on missing user
            let _ = tokio::task::spawn_blocking(move || {
                let _ = CryptoService::verify_password(
                    &pw,
                    "$argon2id$v=19$m=19456,t=2,p=1$AAAAAAAAAAAAAAAAAAAAAA$AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
                );
            })
            .await;
            return Err(AppError::Unauthorized("Invalid credentials".to_string()));
        }
    };

    let pw_hash_c = pw_hash.clone();
    let valid = tokio::task::spawn_blocking(move || CryptoService::verify_password(&pw, &pw_hash_c))
        .await
        .map_err(|e| AppError::Internal(format!("Password verify task panicked: {e}")))?;

    if !valid {
        return Err(AppError::Unauthorized("Invalid credentials".to_string()));
    }

    let role = UserRole::from_str(&role_str)
        .map_err(|_| AppError::Internal("Stored user role is invalid".to_string()))?;

    let refresh_token = CryptoService::generate_opaque_token();
    let refresh_hash = CryptoService::hash_token(&refresh_token);
    let session_id = Uuid::new_v4().to_string();
    let now = now_iso();
    let refresh_exp = (Utc::now() + ChronoDuration::days(REFRESH_TOKEN_TTL_DAYS))
        .to_rfc3339_opts(SecondsFormat::Millis, true);
    let (user_agent, ip_addr) = extract_client_meta(&headers);

    let uid_c = id.clone();
    let sid_c = session_id.clone();
    let now_c = now.clone();
    state
        .db
        .call(move |conn| {
            conn.execute(
                "INSERT INTO user_sessions (id, user_id, refresh_token_hash, user_agent, ip_addr, expires_at, last_used_at, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
                params![sid_c, uid_c, refresh_hash, user_agent, ip_addr, refresh_exp, now_c],
            )?;
            Ok(())
        })
        .await?;

    state
        .audit
        .record(
            Some(&id),
            "USER_LOGIN",
            "user",
            Some(&id),
            json!({ "username": uname, "sessionId": session_id }),
        )
        .await;

    let secret = state.crypto.jwt_secret();
    let (access_token, expires_at) =
        sign_access_jwt(&id, &session_id, &uname, role, secret.as_ref())?;
    let (access_cookie, refresh_cookie) = build_auth_cookies(&access_token, &refresh_token, &headers);

    Ok((
        jar.add(access_cookie).add(refresh_cookie),
        Json(AuthResponse {
            access_token,
            refresh_token,
            expires_at,
            user: PublicUser {
                id,
                username: uname,
                display_name,
                role,
                created_at,
                updated_at,
            },
        }),
    )
        .into_response())
}

async fn refresh_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    jar: CookieJar,
    body: Option<Json<RefreshRequest>>,
) -> Result<Response, AppError> {
    let raw_refresh = body
        .and_then(|Json(b)| b.refresh_token)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            jar.get(REFRESH_COOKIE_NAME)
                .map(|c| c.value().trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .ok_or_else(|| AppError::BadRequest("Refresh token is required".to_string()))?;

    let incoming_hash = CryptoService::hash_token(&raw_refresh);
    let new_refresh_token = CryptoService::generate_opaque_token();
    let new_hash = CryptoService::hash_token(&new_refresh_token);
    let now = now_iso();
    let new_expires = (Utc::now() + ChronoDuration::days(REFRESH_TOKEN_TTL_DAYS))
        .to_rfc3339_opts(SecondsFormat::Millis, true);
    let (user_agent, ip_addr) = extract_client_meta(&headers);

    let result: Result<(String, PublicUser), AppError> = state
        .db
        .call(move |conn| {
            struct RefreshRow {
                sid: String,
                uid: String,
                exp_at: String,
                uname: String,
                dname: String,
                role_str: String,
                created_at: String,
                updated_at: String,
            }

            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let row: Option<RefreshRow> = tx
                .query_row(
                    "SELECT s.id, s.user_id, s.expires_at, u.username, u.display_name, u.role, u.created_at, u.updated_at
                     FROM user_sessions s
                     INNER JOIN users u ON u.id = s.user_id
                     WHERE s.refresh_token_hash = ?1",
                    params![incoming_hash],
                    |r| {
                        Ok(RefreshRow {
                            sid: r.get(0)?,
                            uid: r.get(1)?,
                            exp_at: r.get(2)?,
                            uname: r.get(3)?,
                            dname: r.get(4)?,
                            role_str: r.get(5)?,
                            created_at: r.get(6)?,
                            updated_at: r.get(7)?,
                        })
                    },
                )
                .optional()?;

            let Some(RefreshRow {
                sid,
                uid,
                exp_at,
                uname,
                dname,
                role_str,
                created_at,
                updated_at,
            }) = row
            else {
                return Ok(Err(AppError::Unauthorized("Invalid refresh token".to_string())));
            };

            if exp_at <= now {
                tx.execute("DELETE FROM user_sessions WHERE id = ?1", params![sid])?;
                tx.commit()?;
                return Ok(Err(AppError::Unauthorized("Refresh token expired".to_string())));
            }

            tx.execute(
                "UPDATE user_sessions
                 SET refresh_token_hash = ?1,
                     expires_at = ?2,
                     last_used_at = ?3,
                     user_agent = COALESCE(?4, user_agent),
                     ip_addr = COALESCE(?5, ip_addr)
                 WHERE id = ?6",
                params![new_hash, new_expires, now, user_agent, ip_addr, sid],
            )?;
            tx.commit()?;

            let role = UserRole::from_str(&role_str)
                .map_err(|e| anyhow::anyhow!("Invalid stored role: {e}"))?;
            Ok(Ok((
                sid,
                PublicUser {
                    id: uid,
                    username: uname,
                    display_name: dname,
                    role,
                    created_at,
                    updated_at,
                },
            )))
        })
        .await?;

    let (session_id, user) = result?;
    let secret = state.crypto.jwt_secret();
    let (access_token, expires_at) = sign_access_jwt(
        &user.id,
        &session_id,
        &user.username,
        user.role,
        secret.as_ref(),
    )?;
    let (access_cookie, refresh_cookie) =
        build_auth_cookies(&access_token, &new_refresh_token, &headers);

    Ok((
        jar.add(access_cookie).add(refresh_cookie),
        Json(AuthResponse {
            access_token,
            refresh_token: new_refresh_token,
            expires_at,
            user,
        }),
    )
        .into_response())
}

async fn logout_handler(
    user: AuthUser,
    State(state): State<AppState>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<Response, AppError> {
    let uid = user.id.clone();
    let sid = user.session_id.clone();
    state
        .db
        .call(move |conn| {
            conn.execute(
                "DELETE FROM user_sessions WHERE id = ?1 AND user_id = ?2",
                params![sid, uid],
            )?;
            Ok(())
        })
        .await?;

    state
        .audit
        .record(
            Some(&user.id),
            "USER_LOGOUT",
            "user",
            Some(&user.id),
            json!({ "sessionId": user.session_id }),
        )
        .await;

    let is_secure = is_https_request(&headers);
    let rm_access = Cookie::build((AUTH_COOKIE_NAME, ""))
        .http_only(true)
        .secure(is_secure)
        .same_site(SameSite::Lax)
        .path("/")
        .max_age(CookieDuration::seconds(0))
        .build();
    let rm_refresh = Cookie::build((REFRESH_COOKIE_NAME, ""))
        .http_only(true)
        .secure(is_secure)
        .same_site(SameSite::Lax)
        .path("/api/auth")
        .max_age(CookieDuration::seconds(0))
        .build();

    Ok((
        jar.add(rm_access).add(rm_refresh),
        Json(json!({ "success": true })),
    )
        .into_response())
}

async fn me_handler(user: AuthUser) -> Json<MeResponse> {
    Json(MeResponse {
        user: Some(PublicUser::from(user)),
    })
}

async fn change_password_handler(
    user: AuthUser,
    State(state): State<AppState>,
    Json(body): Json<ChangePasswordRequest>,
) -> AppResult<Json<serde_json::Value>> {
    if body.new_password.len() < 8 {
        return Err(AppError::BadRequest(
            "New password must be at least 8 characters".to_string(),
        ));
    }

    let uid = user.id.clone();
    let current_hash: String = state
        .db
        .call(move |conn| {
            Ok(conn.query_row(
                "SELECT password_hash FROM users WHERE id = ?1",
                params![uid],
                |r| r.get(0),
            )?)
        })
        .await?;

    let old_pw = body.old_password.clone();
    let new_pw = body.new_password.clone();
    let new_hash = tokio::task::spawn_blocking(move || -> Result<String, AppError> {
        if !CryptoService::verify_password(&old_pw, &current_hash) {
            return Err(AppError::Unauthorized(
                "Current password is incorrect".to_string(),
            ));
        }
        Ok(CryptoService::hash_password(&new_pw)?)
    })
    .await
    .map_err(|e| AppError::Internal(format!("Password change task panicked: {e}")))??;

    let uid2 = user.id.clone();
    let current_sid = user.session_id.clone();
    let updated_at = now_iso();
    state
        .db
        .call(move |conn| {
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            tx.execute(
                "UPDATE users SET password_hash = ?1, updated_at = ?2 WHERE id = ?3",
                params![new_hash, updated_at, uid2],
            )?;
            tx.execute(
                "DELETE FROM user_sessions WHERE user_id = ?1 AND id != ?2",
                params![uid2, current_sid],
            )?;
            tx.commit()?;
            Ok(())
        })
        .await?;

    state
        .audit
        .record(
            Some(&user.id),
            "PASSWORD_CHANGED",
            "user",
            Some(&user.id),
            json!({}),
        )
        .await;

    Ok(Json(json!({ "success": true })))
}

async fn list_sessions_handler(
    user: AuthUser,
    State(state): State<AppState>,
) -> AppResult<Json<Vec<SessionInfo>>> {
    let uid = user.id.clone();
    let current_sid = user.session_id.clone();
    let now = now_iso();

    let sessions = state
        .db
        .call(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT id, user_agent, ip_addr, expires_at, last_used_at, created_at
                 FROM user_sessions
                 WHERE user_id = ?1 AND expires_at > ?2
                 ORDER BY last_used_at DESC",
            )?;
            let rows = stmt.query_map(params![uid, now], |r| {
                let id: String = r.get(0)?;
                Ok(SessionInfo {
                    is_current: id == current_sid,
                    id,
                    user_agent: r.get(1)?,
                    ip_addr: r.get(2)?,
                    expires_at: r.get(3)?,
                    last_used_at: r.get(4)?,
                    created_at: r.get(5)?,
                })
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
        .await?;

    Ok(Json(sessions))
}

async fn revoke_session_handler(
    user: AuthUser,
    State(state): State<AppState>,
    axum::extract::Path(session_id): axum::extract::Path<String>,
) -> AppResult<Json<serde_json::Value>> {
    let uid = user.id.clone();
    let sid = session_id.clone();
    let affected = state
        .db
        .call(move |conn| {
            let n = conn.execute(
                "DELETE FROM user_sessions WHERE id = ?1 AND user_id = ?2",
                params![sid, uid],
            )?;
            Ok(n)
        })
        .await?;

    if affected == 0 {
        return Err(AppError::NotFound("Session not found".to_string()));
    }

    state
        .audit
        .record(
            Some(&user.id),
            "SESSION_REVOKED",
            "user_session",
            Some(&session_id),
            json!({}),
        )
        .await;

    Ok(Json(json!({ "success": true })))
}

async fn stream_ticket_handler(
    user: AuthUser,
    State(state): State<AppState>,
) -> Json<StreamTicketResponse> {
    let (ticket, expires_at) = state.stream_tickets.issue(user.id, user.session_id);
    Json(StreamTicketResponse { ticket, expires_at })
}
