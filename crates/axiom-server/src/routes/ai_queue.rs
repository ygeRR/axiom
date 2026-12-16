use crate::db::now_iso;
use crate::error::{AppError, AppResult};
use crate::middleware::auth::{AdminOnly, AuthUser};
use crate::services::ai_queue::{setting_key_for_lane, CancelOutcome};
use crate::state::AppState;
use axum::extract::{Path, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use axiom_shared::{
    CancelQueueTaskRequest, CancelQueueTaskResponse, QueueConcurrencyUpdateRequest,
    QueueConcurrencyUpdateResponse, QueueStatusReport,
};
use rusqlite::params;
use serde_json::{json, Value};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", get(get_queue_status))
        .route("/terminate-all", post(terminate_all_tasks))
        .route("/concurrency", post(set_lane_concurrency))
        .route("/{taskId}/cancel", post(cancel_queue_task))
}

async fn get_queue_status(
    user: AuthUser,
    State(state): State<AppState>,
) -> Json<QueueStatusReport> {
    let report = state
        .ai_queue
        .get_status_for_user(Some(&user.id), user.role.is_admin());
    Json(report)
}

async fn cancel_queue_task(
    user: AuthUser,
    State(state): State<AppState>,
    Path(task_id): Path<String>,
    body: Option<Json<CancelQueueTaskRequest>>,
) -> AppResult<Json<CancelQueueTaskResponse>> {
    if !user.role.can_write() {
        return Err(AppError::Forbidden(
            "Viewer role cannot cancel AI tasks".to_string(),
        ));
    }

    let reason = body
        .and_then(|b| b.0.reason)
        .unwrap_or_else(|| "Cancelled by user".to_string());

    match state.ai_queue.cancel_task_authorized(
        &task_id,
        &user.id,
        &user.username,
        user.role.is_admin(),
        &reason,
    ) {
        CancelOutcome::Cancelled { task_id, .. } => {
            state
                .audit
                .record(
                    Some(&user.id),
                    "AI_TASK_CANCELLED",
                    "ai_queue",
                    Some(&task_id),
                    json!({ "reason": reason }),
                )
                .await;
            Ok(Json(CancelQueueTaskResponse {
                success: true,
                task_id,
                cancelled: true,
                message: "AI task cancelled".to_string(),
            }))
        }
        CancelOutcome::Forbidden => Err(AppError::Forbidden(
            "You do not have permission to cancel another user's AI task".to_string(),
        )),
        CancelOutcome::NotFound => Err(AppError::NotFound(format!(
            "AI task '{task_id}' is not active or queued"
        ))),
    }
}

async fn terminate_all_tasks(
    AdminOnly(admin): AdminOnly,
    State(state): State<AppState>,
) -> Json<Value> {
    let count = state
        .ai_queue
        .terminate_all(&admin.username, "Terminated by administrator");
    state
        .audit
        .record(
            Some(&admin.id),
            "AI_QUEUE_TERMINATE_ALL",
            "ai_queue",
            None,
            json!({ "cancelledCount": count }),
        )
        .await;
    Json(json!({ "success": true, "cancelledCount": count }))
}

async fn set_lane_concurrency(
    AdminOnly(admin): AdminOnly,
    State(state): State<AppState>,
    Json(req): Json<QueueConcurrencyUpdateRequest>,
) -> AppResult<Json<QueueConcurrencyUpdateResponse>> {
    let clamped = state.ai_queue.set_concurrency(req.lane, req.limit);
    let setting_key = setting_key_for_lane(req.lane).to_string();
    let admin_id = admin.id.clone();
    let val_json = serde_json::to_string(&clamped).map_err(|e| AppError::Internal(e.to_string()))?;
    let ts = now_iso();
    state
        .db
        .call(move |conn| {
            conn.execute(
                "INSERT INTO user_settings (user_id, key, value_json, updated_at)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(user_id, key) DO UPDATE SET
                     value_json = excluded.value_json,
                     updated_at = excluded.updated_at",
                params![admin_id, setting_key, val_json, ts],
            )?;
            Ok(())
        })
        .await?;

    let report = state.ai_queue.get_status_for_user(Some(&admin.id), true);
    if let Ok(payload) = serde_json::to_value(&report) {
        state.ws.emit_ai_queue(&admin.id, payload);
    }

    state
        .audit
        .record(
            Some(&admin.id),
            "AI_QUEUE_CONCURRENCY_UPDATED",
            "ai_queue",
            Some(req.lane.as_str()),
            json!({ "lane": req.lane.as_str(), "limit": clamped }),
        )
        .await;

    Ok(Json(QueueConcurrencyUpdateResponse {
        success: true,
        lane: req.lane,
        limit: clamped,
        generation_concurrency: report.generation_concurrency,
        embedding_concurrency: report.embedding_concurrency,
        ocr_vision_concurrency: report.ocr_vision_concurrency,
    }))
}
