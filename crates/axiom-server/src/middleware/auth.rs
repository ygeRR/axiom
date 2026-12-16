use crate::db::now_iso;
use crate::error::AppError;
use crate::state::AppState;
use axum::extract::FromRequestParts;
use axum::http::header;
use axum::http::request::Parts;
use axum_extra::extract::CookieJar;
use axiom_shared::{PublicUser, UserRole};
use chrono::{Duration as ChronoDuration, SecondsFormat, Utc};
use jsonwebtoken::{decode, encode, Algorithm, DecodingKey, EncodingKey, Header, Validation};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::str::FromStr;

pub const AUTH_COOKIE_NAME: &str = "axiom_auth_token";
pub const REFRESH_COOKIE_NAME: &str = "axiom_refresh_token";
pub const ACCESS_TOKEN_TTL_SECS: i64 = 86_400; // 24 hours
pub const REFRESH_TOKEN_TTL_DAYS: i64 = 7; // 7 days

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JwtClaims {
    pub sub: String,
    pub sid: String,
    pub username: String,
    pub role: String,
    pub typ: String,
    pub iat: usize,
    pub exp: usize,
}

pub fn sign_access_jwt(
    user_id: &str,
    session_id: &str,
    username: &str,
    role: UserRole,
    secret: &[u8],
) -> anyhow::Result<(String, String)> {
    let now = Utc::now();
    let exp_dt = now + ChronoDuration::seconds(ACCESS_TOKEN_TTL_SECS);
    let claims = JwtClaims {
        sub: user_id.to_string(),
        sid: session_id.to_string(),
        username: username.to_string(),
        role: role.as_str().to_string(),
        typ: "access".to_string(),
        iat: now.timestamp().max(0) as usize,
        exp: exp_dt.timestamp().max(0) as usize,
    };
    let key = EncodingKey::from_secret(secret)
        .map_err(|e| anyhow::anyhow!("Invalid JWT secret: {e}"))?;
    let token = encode(&Header::new(Algorithm::HS256), &claims, &key)
        .map_err(|e| anyhow::anyhow!("JWT signing failed: {e}"))?;
    Ok((
        token,
        exp_dt.to_rfc3339_opts(SecondsFormat::Millis, true),
    ))
}

pub fn verify_access_jwt(token: &str, secret: &[u8]) -> Option<JwtClaims> {
    let key = DecodingKey::from_secret(secret).ok()?;
    let mut validation = Validation::new(Algorithm::HS256);
    validation.leeway = 5;
    let data = decode::<JwtClaims>(token, &key, &validation).ok()?;
    if data.claims.typ != "access" {
        return None;
    }
    Some(data.claims)
}

#[derive(Debug, Clone)]
pub struct AuthUser {
    pub id: String,
    pub session_id: String,
    pub username: String,
    pub display_name: String,
    pub role: UserRole,
    pub created_at: String,
    pub updated_at: String,
}

impl From<AuthUser> for PublicUser {
    fn from(u: AuthUser) -> Self {
        Self {
            id: u.id,
            username: u.username,
            display_name: u.display_name,
            role: u.role,
            created_at: u.created_at,
            updated_at: u.updated_at,
        }
    }
}

fn has_query_token(parts: &Parts) -> bool {
    let Some(q) = parts.uri.query() else {
        return false;
    };
    url::form_urlencoded::parse(q.as_bytes()).any(|(k, _)| k == "token")
}

fn extract_query_param(parts: &Parts, key: &str) -> Option<String> {
    let q = parts.uri.query()?;
    url::form_urlencoded::parse(q.as_bytes())
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned())
}

fn extract_signed_media_param(parts: &Parts, key: &str) -> Option<String> {
    let q = parts.uri.query()?;
    url::form_urlencoded::parse(q.as_bytes())
        .find(|(k, _)| k == key || k.strip_prefix("amp;") == Some(key))
        .map(|(_, v)| v.into_owned())
}

fn resolve_jwt_from_headers(parts: &Parts) -> Option<String> {
    if let Some(auth_val) = parts
        .headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        if let Some(bearer) = auth_val
            .strip_prefix("Bearer ")
            .or_else(|| auth_val.strip_prefix("bearer "))
        {
            let trimmed = bearer.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }

    let jar = CookieJar::from_headers(&parts.headers);
    if let Some(c) = jar.get(AUTH_COOKIE_NAME) {
        let trimmed = c.value().trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }

    None
}

async fn load_live_user_session(
    state: &AppState,
    user_id: String,
    session_id: String,
) -> Result<AuthUser, AppError> {
    let now = now_iso();
    let uid_q = user_id.clone();
    let sid_q = session_id.clone();
    let row = state
        .db
        .call(move |conn| {
            let res: Option<(String, String, String, String, String, String, String)> = conn
                .query_row(
                    "SELECT u.id, u.username, u.display_name, u.role, u.created_at, u.updated_at, s.expires_at
                     FROM users u
                     INNER JOIN user_sessions s ON s.user_id = u.id
                     WHERE u.id = ?1 AND s.id = ?2",
                    params![uid_q, sid_q],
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
                .optional()?;
            Ok(res)
        })
        .await?;

    let Some((id, username, display_name, role_str, created_at, updated_at, expires_at)) = row
    else {
        return Err(AppError::Unauthorized(
            "Session is invalid or has been revoked".to_string(),
        ));
    };

    if expires_at <= now {
        return Err(AppError::Unauthorized("Session has expired".to_string()));
    }

    let role = UserRole::from_str(&role_str)
        .map_err(|_| AppError::Unauthorized("Invalid user role".to_string()))?;

    Ok(AuthUser {
        id,
        session_id,
        username,
        display_name,
        role,
        created_at,
        updated_at,
    })
}

async fn authenticate_from_jwt(parts: &Parts, state: &AppState) -> Result<AuthUser, AppError> {
    let token = resolve_jwt_from_headers(parts)
        .ok_or_else(|| AppError::Unauthorized("Authentication required".to_string()))?;
    let secret = state.crypto.jwt_secret();
    let claims = verify_access_jwt(&token, secret.as_ref())
        .ok_or_else(|| AppError::Unauthorized("Invalid or expired access token".to_string()))?;
    load_live_user_session(state, claims.sub, claims.sid).await
}

impl FromRequestParts<AppState> for AuthUser {
    type Rejection = AppError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        if has_query_token(parts) {
            return Err(AppError::Unauthorized(
                "Query parameter ?token= is not permitted; use Authorization header or HttpOnly cookie".to_string(),
            ));
        }
        authenticate_from_jwt(parts, state).await
    }
}

#[derive(Debug, Clone)]
pub struct AdminOnly(pub AuthUser);

impl FromRequestParts<AppState> for AdminOnly {
    type Rejection = AppError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let user = AuthUser::from_request_parts(parts, state).await?;
        if !user.role.is_admin() {
            return Err(AppError::Forbidden(
                "Administrator privileges required".to_string(),
            ));
        }
        Ok(Self(user))
    }
}

#[derive(Debug, Clone)]
pub struct StreamTicketAuth(pub AuthUser);

impl FromRequestParts<AppState> for StreamTicketAuth {
    type Rejection = AppError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        if has_query_token(parts) {
            return Err(AppError::Unauthorized(
                "Query parameter ?token= is not permitted; use stream ticket, Authorization header, or HttpOnly cookie".to_string(),
            ));
        }

        if resolve_jwt_from_headers(parts).is_some() {
            let user = authenticate_from_jwt(parts, state).await?;
            return Ok(Self(user));
        }

        let ticket = extract_query_param(parts, "ticket")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                AppError::Unauthorized("Authentication or stream ticket required".to_string())
            })?;

        let entry = state.stream_tickets.consume(&ticket).ok_or_else(|| {
            AppError::Unauthorized("Invalid, expired, or already-used stream ticket".to_string())
        })?;

        let user = load_live_user_session(state, entry.user_id, entry.session_id).await?;
        Ok(Self(user))
    }
}

#[derive(Debug, Clone)]
pub struct SignedMediaAuth {
    pub sha256: String,
    pub exp: i64,
}

impl FromRequestParts<AppState> for SignedMediaAuth {
    type Rejection = AppError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let sha256 = extract_signed_media_param(parts, "sha256")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                AppError::BadRequest("Missing required parameter 'sha256'".to_string())
            })?;
        let exp_str = extract_signed_media_param(parts, "exp")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::BadRequest("Missing required parameter 'exp'".to_string()))?;
        let sig = extract_signed_media_param(parts, "sig")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::BadRequest("Missing required parameter 'sig'".to_string()))?;

        let exp: i64 = exp_str
            .parse()
            .map_err(|_| AppError::BadRequest("Invalid 'exp' timestamp".to_string()))?;

        if !state.crypto.verify_media_token(&sha256, exp, &sig) {
            return Err(AppError::Forbidden(
                "Invalid or expired signed media token".to_string(),
            ));
        }

        Ok(Self { sha256, exp })
    }
}
