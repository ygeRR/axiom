pub mod accounts;
pub mod actions;
pub mod ai_queue;
pub mod attachments;
pub mod audit;
pub mod auth;
pub mod backup;
pub mod channels;
pub mod chat;
pub mod compose;
pub mod contacts;
pub mod emails;
pub mod i18n;
pub mod my_day;
pub mod projects;
pub mod providers;
pub mod reports;
pub mod rules;
pub mod settings;
pub mod stats;
pub mod templates;
pub mod threads;
pub mod updater;
pub mod users;
pub mod ws;

use crate::error::AppError;
use crate::middleware::auth::AdminOnly;
use crate::state::AppState;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{header, HeaderName, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use axiom_shared::{
    app_version_tag, HealthResponse, OnboardingStatusDto, ShutdownResponse, VersionResponse,
    APP_COPYRIGHT, APP_LICENSE, APP_NAME, APP_REPOSITORY_URL,
};
use rust_embed::RustEmbed;
use serde_json::json;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tower_http::cors::{AllowOrigin, CorsLayer};

#[derive(RustEmbed)]
#[folder = "../axiom-ui/dist/"]
struct UiAssets;

pub fn build_app_router(state: AppState) -> Router {
    let cors = CorsLayer::new()
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::PATCH,
            Method::DELETE,
            Method::OPTIONS,
        ])
        .allow_headers([
            header::CONTENT_TYPE,
            header::AUTHORIZATION,
            header::ACCEPT,
            header::COOKIE,
            HeaderName::from_static("x-client-host"),
        ])
        .expose_headers([header::CONTENT_DISPOSITION])
        .allow_origin(AllowOrigin::mirror_request())
        .allow_credentials(true);

    let api = Router::new()
        .route("/health", get(health_handler))
        .route("/version", get(version_handler))
        .route("/system/shutdown", post(shutdown_handler))
        .nest("/system/update", updater::router())
        .nest("/auth", auth::router())
        .nest("/backup", backup::router())
        .nest("/users", users::router())
        .nest("/settings", settings::router())
        .nest("/audit", audit::router())
        .nest("/i18n", i18n::router())
        .nest("/ws", ws::router())
        .nest("/providers", providers::router())
        .nest("/ai/queue", ai_queue::router())
        .nest("/attachments", attachments::router())
        .nest("/accounts", accounts::router())
        .nest("/emails", emails::router())
        .nest("/threads", threads::router())
        .nest("/compose", compose::router())
        .nest("/contacts", contacts::router())
        .nest("/rules", rules::router())
        .nest("/templates", templates::router())
        .nest("/actions", actions::router())
        .nest("/my-day", my_day::router())
        .nest("/projects", projects::router())
        .nest("/channels", channels::router())
        .nest("/stats", stats::router())
        .nest("/chat", chat::router())
        .nest("/reports", reports::router());

    Router::new()
        .nest("/api", api)
        .fallback(spa_fallback_handler)
        .layer(DefaultBodyLimit::max(50 * 1024 * 1024))
        .layer(cors)
        .with_state(state)
}

async fn health_handler(State(state): State<AppState>) -> Response {
    let db_res = state
        .db
        .call(|conn| {
            let one: i64 = conn.query_row("SELECT 1", [], |r| r.get(0))?;
            let rag_ready: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'rag_chunks')",
                    [],
                    |r| r.get(0),
                )
                .unwrap_or(false);
            let providers: i64 = conn
                .query_row("SELECT COUNT(*) FROM llm_providers", [], |r| r.get(0))
                .unwrap_or(0);
            let accounts: i64 = conn
                .query_row("SELECT COUNT(*) FROM email_accounts", [], |r| r.get(0))
                .unwrap_or(0);
            let channels: i64 = conn
                .query_row("SELECT COUNT(*) FROM notification_channels", [], |r| {
                    r.get(0)
                })
                .unwrap_or(0);
            Ok((one == 1, rag_ready, providers > 0, accounts > 0, channels > 0))
        })
        .await;

    let (db_ok, onboarding) = match db_res {
        Ok((ok, rag_ready, has_llm_provider, has_email_account, has_notification_channel)) => (
            ok,
            OnboardingStatusDto {
                has_llm_provider,
                has_email_account,
                rag_ready,
                has_notification_channel,
            },
        ),
        Err(_) => (false, OnboardingStatusDto::default()),
    };

    let status_code = if db_ok {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };

    (
        status_code,
        Json(HealthResponse {
            status: if db_ok { "ok" } else { "degraded" }.to_string(),
            version: app_version_tag(),
            db_ok,
            uptime_secs: state.started_at.elapsed().as_secs(),
            onboarding,
        }),
    )
        .into_response()
}

async fn version_handler() -> Json<VersionResponse> {
    Json(VersionResponse {
        version: app_version_tag(),
        app_name: APP_NAME.to_string(),
        license: APP_LICENSE.to_string(),
        copyright: APP_COPYRIGHT.to_string(),
        repository: APP_REPOSITORY_URL.to_string(),
    })
}

async fn shutdown_handler(
    AdminOnly(admin): AdminOnly,
    State(state): State<AppState>,
) -> Result<Json<ShutdownResponse>, AppError> {
    state.shutdown_requested.store(true, Ordering::SeqCst);
    state
        .ai_queue
        .terminate_all(&admin.username, "Server shutdown initiated");

    state
        .audit
        .record(
            Some(&admin.id),
            "SERVER_SHUTDOWN",
            "system",
            Some("axiom-server"),
            json!({ "initiatedBy": admin.username }),
        )
        .await;

    let _ = state
        .db
        .call(|conn| {
            let _ = conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
            Ok(())
        })
        .await;

    let token = state.shutdown_token.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        token.cancel();
    });

    Ok(Json(ShutdownResponse {
        success: true,
        message: "Axiom server is shutting down cleanly.".to_string(),
    }))
}

async fn spa_fallback_handler(uri: Uri) -> Response {
    let path = uri.path();
    if path == "/api" || path.starts_with("/api/") {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "API endpoint not found" })),
        )
            .into_response();
    }

    let trimmed = path.trim_start_matches('/');
    let rel_path = if trimmed.is_empty() {
        "index.html"
    } else {
        trimmed
    };

    if let Some(asset) = UiAssets::get(rel_path) {
        let mime = if rel_path.ends_with(".wasm") {
            "application/wasm".to_string()
        } else {
            mime_guess::from_path(rel_path)
                .first_or_octet_stream()
                .essence_str()
                .to_string()
        };
        let cache = if rel_path == "index.html" {
            "no-cache, no-store, must-revalidate"
        } else {
            "public, max-age=31536000, immutable"
        };
        return (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, mime),
                (header::CACHE_CONTROL, cache.to_string()),
            ],
            asset.data,
        )
            .into_response();
    }

    if let Some(index) = UiAssets::get("index.html") {
        return (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, "text/html; charset=utf-8"),
                (header::CACHE_CONTROL, "no-cache, no-store, must-revalidate"),
            ],
            index.data,
        )
            .into_response();
    }

    (
        StatusCode::NOT_FOUND,
        "Axiom UI bundle not found. Run `trunk build --release` in crates/axiom-ui.",
    )
        .into_response()
}
