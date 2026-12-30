use crate::error::AppResult;
use crate::middleware::auth::AdminOnly;
use crate::state::AppState;
use axum::extract::{Query, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use axiom_shared::{app_version_tag, ApplyUpdateRequest, ApplyUpdateResponse, UpdateStatusDto};
use serde::Deserialize;
use serde_json::json;
use std::sync::atomic::Ordering;
use std::time::Duration;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", get(check_update_handler))
        .route("/apply", post(apply_update_handler))
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CheckUpdateQuery {
    #[serde(default)]
    force: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApplyUpdateQuery {
    #[serde(default)]
    skip_restart: bool,
}

fn current_ai_busy_tasks(state: &AppState) -> usize {
    let report = state.ai_queue.get_status();
    report
        .total_active
        .saturating_add(report.total_queued)
        .saturating_add(state.ai_queue.reserved_foreground_count())
}

async fn check_update_handler(
    AdminOnly(_admin): AdminOnly,
    State(state): State<AppState>,
    Query(query): Query<CheckUpdateQuery>,
) -> AppResult<Json<UpdateStatusDto>> {
    let busy = current_ai_busy_tasks(&state);
    let dto = state.updater.check_for_updates(query.force, busy).await;
    Ok(Json(dto))
}

async fn apply_update_handler(
    AdminOnly(admin): AdminOnly,
    State(state): State<AppState>,
    Query(query): Query<ApplyUpdateQuery>,
    Json(req): Json<ApplyUpdateRequest>,
) -> AppResult<Json<ApplyUpdateResponse>> {
    let busy = current_ai_busy_tasks(&state);
    let (installed_tag, sha256, updated_lang_packs) = state
        .updater
        .apply_update(&req, &state.langs_dir, busy)
        .await?;

    state
        .audit
        .record(
            Some(&admin.id),
            "SYSTEM_UPDATE_APPLIED",
            "system",
            Some("updater"),
            json!({
                "fromVersion": app_version_tag(),
                "installedTag": installed_tag,
                "sha256": sha256,
                "updatedLangPacks": updated_lang_packs,
            }),
        )
        .await;

    let restart_initiated = !query.skip_restart;
    if restart_initiated {
        state.restart_requested.store(true, Ordering::SeqCst);
        state.shutdown_requested.store(true, Ordering::SeqCst);
        state
            .ai_queue
            .terminate_all(&admin.username, "Restarting Axiom to apply software update");
        let _ = state
            .db
            .call(|conn| {
                let _ = conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
                Ok(())
            })
            .await;

        let token = state.shutdown_token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(350)).await;
            token.cancel();
        });
    }

    Ok(Json(ApplyUpdateResponse {
        updated: true,
        restart_initiated,
        installed_tag: installed_tag.clone(),
        sha256,
        updated_lang_packs,
        message: format!("Installed Axiom {installed_tag}. Restarting server cleanly."),
    }))
}
