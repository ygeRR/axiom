use crate::error::AppResult;
use crate::middleware::auth::AdminOnly;
use crate::state::AppState;
use axum::extract::{Query, State};
use axum::routing::get;
use axum::{Json, Router};
use axiom_shared::{AuditLogsQuery, AuditLogsResponse, StorageIntegrityReport};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/logs", get(get_audit_logs))
        .route("/storage-integrity", get(get_storage_integrity))
}

async fn get_audit_logs(
    AdminOnly(_admin): AdminOnly,
    State(state): State<AppState>,
    Query(query): Query<AuditLogsQuery>,
) -> AppResult<Json<AuditLogsResponse>> {
    let res = state.audit.query_logs(query).await?;
    Ok(Json(res))
}

async fn get_storage_integrity(
    AdminOnly(_admin): AdminOnly,
    State(state): State<AppState>,
) -> AppResult<Json<StorageIntegrityReport>> {
    let report = state
        .audit
        .storage_integrity_with_owa(&state.data_dir, Some(&state.owa_sessions))
        .await?;
    Ok(Json(report))
}
