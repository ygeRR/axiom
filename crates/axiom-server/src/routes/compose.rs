use crate::error::{AppError, AppResult};
use crate::middleware::auth::AuthUser;
use crate::services::pipeline::DraftGenerationOptions;
use crate::state::AppState;
use axum::extract::{Path, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use axiom_shared::{
    CancelComposeResponse, ComposeForwardRequest, ComposeQueuedResponse, ComposeReplyRequest,
    ComposeSendRequest, DraftMode, GenerateDraftRequest, GenerateDraftResponse,
    GenerateNewDraftRequest, GenerateNewDraftResponse, PendingOutboundDto, SaveDraftResponse,
    SaveNewDraftRequest, SaveProviderDraftRequest,
};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/send", post(compose_send))
        .route("/reply/{emailId}", post(compose_reply))
        .route("/forward/{emailId}", post(compose_forward))
        .route("/cancel/{pendingId}", post(compose_cancel))
        .route("/pending", get(list_pending))
        .route("/save-provider-draft/{emailId}", post(save_provider_draft))
        .route("/save-new-draft", post(save_new_draft))
        .route("/draft", post(generate_draft))
        .route("/draft-new", post(generate_new_draft))
}

async fn compose_send(
    user: AuthUser,
    State(state): State<AppState>,
    Json(req): Json<ComposeSendRequest>,
) -> AppResult<Json<ComposeQueuedResponse>> {
    if !user.role.can_write() {
        return Err(AppError::Forbidden("Write permission required".to_string()));
    }
    let res = state.outbound.enqueue_send(&user.id, req).await?;
    Ok(Json(res))
}

async fn compose_reply(
    user: AuthUser,
    State(state): State<AppState>,
    Path(email_id): Path<String>,
    Json(req): Json<ComposeReplyRequest>,
) -> AppResult<Json<ComposeQueuedResponse>> {
    if !user.role.can_write() {
        return Err(AppError::Forbidden("Write permission required".to_string()));
    }
    let res = state.outbound.enqueue_reply(&user.id, &email_id, req).await?;
    Ok(Json(res))
}

async fn compose_forward(
    user: AuthUser,
    State(state): State<AppState>,
    Path(email_id): Path<String>,
    Json(req): Json<ComposeForwardRequest>,
) -> AppResult<Json<ComposeQueuedResponse>> {
    if !user.role.can_write() {
        return Err(AppError::Forbidden("Write permission required".to_string()));
    }
    let res = state
        .outbound
        .enqueue_forward(&user.id, &email_id, req)
        .await?;
    Ok(Json(res))
}

async fn compose_cancel(
    user: AuthUser,
    State(state): State<AppState>,
    Path(pending_id): Path<String>,
) -> AppResult<Json<CancelComposeResponse>> {
    if !user.role.can_write() {
        return Err(AppError::Forbidden("Write permission required".to_string()));
    }
    let res = state.outbound.cancel_pending(&user.id, &pending_id).await?;
    Ok(Json(res))
}

async fn list_pending(
    user: AuthUser,
    State(state): State<AppState>,
) -> AppResult<Json<Vec<PendingOutboundDto>>> {
    let list = state.outbound.list_pending(&user.id).await?;
    Ok(Json(list))
}

async fn save_provider_draft(
    user: AuthUser,
    State(state): State<AppState>,
    Path(email_id): Path<String>,
    Json(req): Json<SaveProviderDraftRequest>,
) -> AppResult<Json<SaveDraftResponse>> {
    if !user.role.can_write() {
        return Err(AppError::Forbidden("Write permission required".to_string()));
    }
    let res = state
        .outbound
        .save_provider_draft(&user.id, &email_id, req)
        .await?;
    Ok(Json(res))
}

async fn save_new_draft(
    user: AuthUser,
    State(state): State<AppState>,
    Json(req): Json<SaveNewDraftRequest>,
) -> AppResult<Json<SaveDraftResponse>> {
    if !user.role.can_write() {
        return Err(AppError::Forbidden("Write permission required".to_string()));
    }
    let res = state.outbound.save_new_draft(&user.id, req).await?;
    Ok(Json(res))
}

async fn generate_draft(
    user: AuthUser,
    State(state): State<AppState>,
    Json(req): Json<GenerateDraftRequest>,
) -> AppResult<Json<GenerateDraftResponse>> {
    if !user.role.can_write() {
        return Err(AppError::Forbidden("Write permission required".to_string()));
    }
    let mode = req.mode.unwrap_or(DraftMode::Reply);
    let draft = state
        .pipeline
        .generate_draft_with(
            &user.id,
            &req.email_id,
            DraftGenerationOptions {
                tone: req.tone,
                instructions: req.instructions,
                current_draft: req.current_draft,
                mode,
                persist: mode != DraftMode::Forward,
            },
        )
        .await?;
    Ok(Json(GenerateDraftResponse { draft }))
}

async fn generate_new_draft(
    user: AuthUser,
    State(state): State<AppState>,
    Json(req): Json<GenerateNewDraftRequest>,
) -> AppResult<Json<GenerateNewDraftResponse>> {
    if !user.role.can_write() {
        return Err(AppError::Forbidden("Write permission required".to_string()));
    }
    let res = state
        .pipeline
        .generate_new_compose_draft(&user.id, req)
        .await?;
    Ok(Json(res))
}
