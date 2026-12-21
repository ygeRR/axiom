use crate::error::{AppError, AppResult};
use crate::middleware::auth::AuthUser;
use crate::state::AppState;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post, put};
use axum::{Json, Router};
use axiom_shared::projects::{
    ApplyProposalRequest, BulkApproveResponse, BulkApproveReviewRequest, CompleteSubtaskRequest,
    CreateMemoryFactRequest, CreateProjectRequest, CreateSkillRequest, CreateSubtaskRequest,
    DiscoverProjectsRequest, DiscoveryPreviewDto, DiscoveryStatusDto, ExecuteProposalRequest,
    ManualLinkEmailRequest, MergeProjectRequest, MergeSubtaskRequest, ProjectDetailDto,
    ProjectLinkedEmailDto, ProjectMemoryFactDto, ProjectProposalDto, ProjectReviewQueueDto,
    ProjectSkillDto, ProjectStakeholderDto, ProjectSubtaskDto, ProjectSummaryDto,
    ReviewDecisionRequest, ReviewLinkRequest, ReviewSkillRequest, UpdateMemoryFactRequest,
    UpdateProjectRequest, UpdateSkillRequest, UpdateSubtaskRequest, UpsertStakeholderRequest,
};
use serde::Deserialize;
use serde_json::{json, Value};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", get(list_projects).post(create_project))
        .route("/discover", post(discover_projects))
        .route("/discover/preview", get(get_discovery_preview))
        .route("/discover/status", get(get_discovery_status))
        .route("/review-queue", get(get_review_queue))
        .route(
            "/review-queue/bulk-approve",
            post(bulk_approve_review_queue),
        )
        .route("/links/{link_id}/review", post(review_email_link))
        .route(
            "/stakeholders/{sid}",
            put(update_stakeholder).delete(delete_stakeholder),
        )
        .route("/memory", post(create_global_memory_fact))
        .route(
            "/memory/{mid}",
            put(update_memory_fact).delete(delete_memory_fact),
        )
        .route("/skills", get(list_global_skills).post(create_global_skill))
        .route(
            "/skills/{skill_id}",
            put(update_skill).delete(delete_skill),
        )
        .route("/skills/{skill_id}/review", post(review_skill))
        .route("/proposals", get(list_proposals))
        .route("/proposals/{prop_id}/apply", post(apply_m1_proposal))
        .route("/proposals/{prop_id}/execute", post(execute_proposal))
        .route(
            "/{id}",
            get(get_project_detail)
                .put(update_project)
                .delete(delete_project),
        )
        .route("/{id}/review", post(review_project))
        .route("/{id}/merge", post(merge_projects))
        .route("/{id}/subtasks", post(create_subtask))
        .route(
            "/{id}/subtasks/{sid}",
            put(update_subtask).delete(delete_subtask),
        )
        .route("/{id}/subtasks/{sid}/review", post(review_subtask))
        .route("/{id}/subtasks/{sid}/complete", post(complete_subtask))
        .route("/{id}/subtasks/{sid}/merge", post(merge_subtasks))
        .route("/{id}/links", post(link_email_manual))
        .route("/{id}/stakeholders", post(upsert_stakeholder))
        .route("/{id}/memory", post(create_memory_fact))
        .route(
            "/{id}/skills",
            get(list_project_skills).post(create_project_skill),
        )
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListProjectsQuery {
    #[serde(default, alias = "include_archived")]
    include_archived: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DiscoveryPreviewQuery {
    #[serde(default)]
    days: Option<u32>,
    #[serde(default, alias = "all_mail")]
    all_mail: Option<bool>,
    #[serde(default, alias = "include_previously_skipped")]
    include_previously_skipped: Option<bool>,
    #[serde(default, alias = "account_id")]
    account_id: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListProposalsQuery {
    #[serde(default, alias = "project_id")]
    project_id: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default, alias = "proposal_type", alias = "type")]
    proposal_type: Option<String>,
}

fn require_write(user: &AuthUser) -> AppResult<()> {
    if !user.role.can_write() {
        return Err(AppError::Forbidden(
            "Viewer role cannot modify projects".to_string(),
        ));
    }
    Ok(())
}

async fn list_projects(
    user: AuthUser,
    State(state): State<AppState>,
    Query(q): Query<ListProjectsQuery>,
) -> AppResult<Json<Vec<ProjectSummaryDto>>> {
    let items = state
        .projects
        .list_projects(&user.id, q.include_archived.unwrap_or(false))
        .await?;
    Ok(Json(items))
}

async fn create_project(
    user: AuthUser,
    State(state): State<AppState>,
    Json(req): Json<CreateProjectRequest>,
) -> AppResult<(StatusCode, Json<ProjectSummaryDto>)> {
    require_write(&user)?;
    let dto = state.projects.create_project(&user.id, req).await?;
    state
        .audit
        .record(
            Some(&user.id),
            "PROJECT_CREATED",
            "project",
            Some(&dto.id),
            json!({ "name": dto.name }),
        )
        .await;
    Ok((StatusCode::CREATED, Json(dto)))
}

async fn get_project_detail(
    user: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<Json<ProjectDetailDto>> {
    let dto = state.projects.get_project_detail(&user.id, &id).await?;
    Ok(Json(dto))
}

async fn discover_projects(
    user: AuthUser,
    State(state): State<AppState>,
    body: Option<Json<DiscoverProjectsRequest>>,
) -> AppResult<(StatusCode, Json<DiscoveryStatusDto>)> {
    require_write(&user)?;
    let req = body.map(|Json(r)| r).unwrap_or_default();
    let status = state.projects.start_discovery(&user.id, req).await?;
    state
        .audit
        .record(
            Some(&user.id),
            "PROJECT_DISCOVERY_STARTED",
            "project_discovery",
            None,
            json!({ "phase": status.phase }),
        )
        .await;
    Ok((StatusCode::ACCEPTED, Json(status)))
}

async fn get_discovery_preview(
    user: AuthUser,
    State(state): State<AppState>,
    Query(q): Query<DiscoveryPreviewQuery>,
) -> AppResult<Json<DiscoveryPreviewDto>> {
    let preview = state
        .projects
        .get_discovery_preview(
            &user.id,
            q.days,
            q.all_mail.unwrap_or(false),
            q.include_previously_skipped.unwrap_or(false),
            q.account_id.as_deref(),
        )
        .await?;
    Ok(Json(preview))
}

async fn get_discovery_status(
    user: AuthUser,
    State(state): State<AppState>,
) -> AppResult<Json<DiscoveryStatusDto>> {
    let status = state.projects.get_discovery_status(&user.id);
    Ok(Json(status))
}

async fn update_project(
    user: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<UpdateProjectRequest>,
) -> AppResult<Json<ProjectSummaryDto>> {
    require_write(&user)?;
    let dto = state.projects.update_project(&user.id, &id, req).await?;
    state
        .audit
        .record(
            Some(&user.id),
            "PROJECT_UPDATED",
            "project",
            Some(&dto.id),
            json!({ "name": dto.name, "status": dto.status.as_str() }),
        )
        .await;
    Ok(Json(dto))
}

async fn delete_project(
    user: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<Json<Value>> {
    require_write(&user)?;
    state.projects.delete_project(&user.id, &id).await?;
    state
        .audit
        .record(
            Some(&user.id),
            "PROJECT_DELETED",
            "project",
            Some(&id),
            json!({}),
        )
        .await;
    Ok(Json(json!({ "success": true })))
}

async fn merge_projects(
    user: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<MergeProjectRequest>,
) -> AppResult<Json<ProjectSummaryDto>> {
    require_write(&user)?;
    let target_id = req.target_project_id.clone();
    let dto = state
        .projects
        .merge_projects(&user.id, &id, &req.target_project_id)
        .await?;
    state
        .audit
        .record(
            Some(&user.id),
            "PROJECT_MERGED",
            "project",
            Some(&dto.id),
            json!({ "sourceProjectId": id, "targetProjectId": target_id }),
        )
        .await;
    Ok(Json(dto))
}

async fn review_project(
    user: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<ReviewDecisionRequest>,
) -> AppResult<Json<Value>> {
    require_write(&user)?;
    state
        .projects
        .review_project(&user.id, &id, req.action)
        .await?;
    state
        .audit
        .record(
            Some(&user.id),
            "PROJECT_REVIEWED",
            "project",
            Some(&id),
            json!({ "action": req.action.as_str() }),
        )
        .await;
    Ok(Json(json!({ "success": true })))
}

async fn create_subtask(
    user: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<CreateSubtaskRequest>,
) -> AppResult<(StatusCode, Json<ProjectSubtaskDto>)> {
    require_write(&user)?;
    let dto = state.projects.create_subtask(&user.id, &id, req).await?;
    Ok((StatusCode::CREATED, Json(dto)))
}

async fn update_subtask(
    user: AuthUser,
    State(state): State<AppState>,
    Path((id, sid)): Path<(String, String)>,
    Json(req): Json<UpdateSubtaskRequest>,
) -> AppResult<Json<ProjectSubtaskDto>> {
    require_write(&user)?;
    let dto = state
        .projects
        .update_subtask(&user.id, &id, &sid, req)
        .await?;
    Ok(Json(dto))
}

async fn complete_subtask(
    user: AuthUser,
    State(state): State<AppState>,
    Path((id, sid)): Path<(String, String)>,
    body: Option<Json<CompleteSubtaskRequest>>,
) -> AppResult<Json<ProjectSubtaskDto>> {
    require_write(&user)?;
    let complete_linked = body.map(|Json(r)| r.complete_linked_actions).unwrap_or(true);
    let dto = state
        .projects
        .complete_subtask(&user.id, &id, &sid, complete_linked)
        .await?;
    state
        .audit
        .record(
            Some(&user.id),
            "PROJECT_SUBTASK_COMPLETED",
            "project_subtask",
            Some(&sid),
            json!({
                "projectId": id,
                "kind": dto.kind.as_str(),
                "completeLinkedActions": complete_linked,
            }),
        )
        .await;
    if complete_linked {
        state.sla.notify_wake();
    }
    Ok(Json(dto))
}

async fn merge_subtasks(
    user: AuthUser,
    State(state): State<AppState>,
    Path((id, sid)): Path<(String, String)>,
    Json(req): Json<MergeSubtaskRequest>,
) -> AppResult<Json<ProjectSubtaskDto>> {
    require_write(&user)?;
    let dto = state
        .projects
        .merge_subtasks(&user.id, &id, &sid, &req.target_subtask_id)
        .await?;
    Ok(Json(dto))
}

async fn review_subtask(
    user: AuthUser,
    State(state): State<AppState>,
    Path((id, sid)): Path<(String, String)>,
    Json(req): Json<ReviewDecisionRequest>,
) -> AppResult<Json<Value>> {
    require_write(&user)?;
    state
        .projects
        .review_subtask(&user.id, &id, &sid, req.action)
        .await?;
    state
        .audit
        .record(
            Some(&user.id),
            "PROJECT_SUBTASK_REVIEWED",
            "project_subtask",
            Some(&sid),
            json!({ "projectId": id, "action": req.action.as_str() }),
        )
        .await;
    Ok(Json(json!({ "success": true })))
}

async fn delete_subtask(
    user: AuthUser,
    State(state): State<AppState>,
    Path((id, sid)): Path<(String, String)>,
) -> AppResult<Json<Value>> {
    require_write(&user)?;
    state.projects.delete_subtask(&user.id, &id, &sid).await?;
    Ok(Json(json!({ "success": true })))
}

async fn link_email_manual(
    user: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<ManualLinkEmailRequest>,
) -> AppResult<(StatusCode, Json<ProjectLinkedEmailDto>)> {
    require_write(&user)?;
    let dto = state.projects.link_email_manual(&user.id, &id, req).await?;
    Ok((StatusCode::CREATED, Json(dto)))
}

async fn review_email_link(
    user: AuthUser,
    State(state): State<AppState>,
    Path(link_id): Path<String>,
    Json(req): Json<ReviewLinkRequest>,
) -> AppResult<Json<Value>> {
    require_write(&user)?;
    let action_s = req.action.as_str().to_string();
    state
        .projects
        .review_email_link(&user.id, &link_id, req)
        .await?;
    state
        .audit
        .record(
            Some(&user.id),
            "PROJECT_LINK_REVIEWED",
            "project_email_link",
            Some(&link_id),
            json!({ "action": action_s }),
        )
        .await;
    Ok(Json(json!({ "success": true })))
}

async fn upsert_stakeholder(
    user: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<UpsertStakeholderRequest>,
) -> AppResult<Json<ProjectStakeholderDto>> {
    require_write(&user)?;
    let dto = state.projects.upsert_stakeholder(&user.id, &id, req).await?;
    Ok(Json(dto))
}

async fn update_stakeholder(
    user: AuthUser,
    State(state): State<AppState>,
    Path(sid): Path<String>,
    Json(req): Json<UpsertStakeholderRequest>,
) -> AppResult<Json<ProjectStakeholderDto>> {
    require_write(&user)?;
    let dto = state
        .projects
        .update_stakeholder(&user.id, &sid, req)
        .await?;
    Ok(Json(dto))
}

async fn delete_stakeholder(
    user: AuthUser,
    State(state): State<AppState>,
    Path(sid): Path<String>,
) -> AppResult<Json<Value>> {
    require_write(&user)?;
    state.projects.delete_stakeholder(&user.id, &sid).await?;
    Ok(Json(json!({ "success": true })))
}

async fn create_memory_fact(
    user: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<CreateMemoryFactRequest>,
) -> AppResult<(StatusCode, Json<ProjectMemoryFactDto>)> {
    require_write(&user)?;
    let dto = state
        .projects
        .create_memory_fact(&user.id, Some(&id), req)
        .await?;
    Ok((StatusCode::CREATED, Json(dto)))
}

async fn create_global_memory_fact(
    user: AuthUser,
    State(state): State<AppState>,
    Json(req): Json<CreateMemoryFactRequest>,
) -> AppResult<(StatusCode, Json<ProjectMemoryFactDto>)> {
    require_write(&user)?;
    let dto = state
        .projects
        .create_memory_fact(&user.id, None, req)
        .await?;
    Ok((StatusCode::CREATED, Json(dto)))
}

async fn update_memory_fact(
    user: AuthUser,
    State(state): State<AppState>,
    Path(mid): Path<String>,
    Json(req): Json<UpdateMemoryFactRequest>,
) -> AppResult<Json<ProjectMemoryFactDto>> {
    require_write(&user)?;
    let dto = state
        .projects
        .update_memory_fact(&user.id, &mid, req)
        .await?;
    Ok(Json(dto))
}

async fn delete_memory_fact(
    user: AuthUser,
    State(state): State<AppState>,
    Path(mid): Path<String>,
) -> AppResult<Json<Value>> {
    require_write(&user)?;
    state.projects.delete_memory_fact(&user.id, &mid).await?;
    Ok(Json(json!({ "success": true })))
}

async fn get_review_queue(
    user: AuthUser,
    State(state): State<AppState>,
) -> AppResult<Json<ProjectReviewQueueDto>> {
    let queue = state.projects.get_review_queue(&user.id).await?;
    Ok(Json(queue))
}

async fn bulk_approve_review_queue(
    user: AuthUser,
    State(state): State<AppState>,
    Json(req): Json<BulkApproveReviewRequest>,
) -> AppResult<Json<BulkApproveResponse>> {
    require_write(&user)?;
    let res = state
        .projects
        .bulk_approve_review_queue(&user.id, req)
        .await?;
    state
        .audit
        .record(
            Some(&user.id),
            "PROJECT_REVIEW_BULK_APPROVED",
            "project_review_queue",
            None,
            json!({ "totalApproved": res.total_approved }),
        )
        .await;
    Ok(Json(res))
}

async fn apply_m1_proposal(
    user: AuthUser,
    State(state): State<AppState>,
    Path(prop_id): Path<String>,
    Json(req): Json<ApplyProposalRequest>,
) -> AppResult<Json<ProjectProposalDto>> {
    require_write(&user)?;
    let action_s = req.action.as_str().to_string();
    let dto = state
        .projects
        .apply_m1_proposal(&user.id, &prop_id, req.action)
        .await?;
    state
        .audit
        .record(
            Some(&user.id),
            "PROJECT_PROPOSAL_M1_ACTION",
            "project_proposal",
            Some(&prop_id),
            json!({ "action": action_s, "status": dto.status.as_str() }),
        )
        .await;
    Ok(Json(dto))
}

async fn list_global_skills(
    user: AuthUser,
    State(state): State<AppState>,
) -> AppResult<Json<Vec<ProjectSkillDto>>> {
    let items = state.projects.list_skills(&user.id, None).await?;
    Ok(Json(items))
}

async fn create_global_skill(
    user: AuthUser,
    State(state): State<AppState>,
    Json(req): Json<CreateSkillRequest>,
) -> AppResult<(StatusCode, Json<ProjectSkillDto>)> {
    require_write(&user)?;
    let dto = state
        .projects
        .create_skill(&user.id, None, req, "user")
        .await?;
    state
        .audit
        .record(
            Some(&user.id),
            "PROJECT_SKILL_CREATED",
            "project_skill",
            Some(&dto.id),
            json!({
                "projectId": dto.project_id,
                "name": dto.name,
                "actionType": dto.action_type.as_str(),
            }),
        )
        .await;
    Ok((StatusCode::CREATED, Json(dto)))
}

async fn list_project_skills(
    user: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<Json<Vec<ProjectSkillDto>>> {
    let items = state.projects.list_skills(&user.id, Some(&id)).await?;
    Ok(Json(items))
}

async fn create_project_skill(
    user: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<CreateSkillRequest>,
) -> AppResult<(StatusCode, Json<ProjectSkillDto>)> {
    require_write(&user)?;
    let dto = state
        .projects
        .create_skill(&user.id, Some(&id), req, "user")
        .await?;
    state
        .audit
        .record(
            Some(&user.id),
            "PROJECT_SKILL_CREATED",
            "project_skill",
            Some(&dto.id),
            json!({
                "projectId": dto.project_id,
                "name": dto.name,
                "actionType": dto.action_type.as_str(),
            }),
        )
        .await;
    Ok((StatusCode::CREATED, Json(dto)))
}

async fn update_skill(
    user: AuthUser,
    State(state): State<AppState>,
    Path(skill_id): Path<String>,
    Json(req): Json<UpdateSkillRequest>,
) -> AppResult<Json<ProjectSkillDto>> {
    require_write(&user)?;
    let dto = state
        .projects
        .update_skill(&user.id, &skill_id, req)
        .await?;
    state
        .audit
        .record(
            Some(&user.id),
            "PROJECT_SKILL_UPDATED",
            "project_skill",
            Some(&dto.id),
            json!({
                "name": dto.name,
                "status": dto.status.as_str(),
            }),
        )
        .await;
    Ok(Json(dto))
}

async fn delete_skill(
    user: AuthUser,
    State(state): State<AppState>,
    Path(skill_id): Path<String>,
) -> AppResult<Json<Value>> {
    require_write(&user)?;
    state.projects.delete_skill(&user.id, &skill_id).await?;
    state
        .audit
        .record(
            Some(&user.id),
            "PROJECT_SKILL_DELETED",
            "project_skill",
            Some(&skill_id),
            json!({}),
        )
        .await;
    Ok(Json(json!({ "success": true })))
}

async fn review_skill(
    user: AuthUser,
    State(state): State<AppState>,
    Path(skill_id): Path<String>,
    Json(req): Json<ReviewSkillRequest>,
) -> AppResult<Json<ProjectSkillDto>> {
    require_write(&user)?;
    let action_s = req.action.as_str().to_string();
    let dto = state
        .projects
        .review_skill(&user.id, &skill_id, req.action)
        .await?;
    state
        .audit
        .record(
            Some(&user.id),
            "PROJECT_SKILL_REVIEWED",
            "project_skill",
            Some(&dto.id),
            json!({
                "action": action_s,
                "status": dto.status.as_str(),
                "reviewStatus": dto.review_status.as_str(),
            }),
        )
        .await;
    Ok(Json(dto))
}

async fn list_proposals(
    user: AuthUser,
    State(state): State<AppState>,
    Query(q): Query<ListProposalsQuery>,
) -> AppResult<Json<Vec<ProjectProposalDto>>> {
    let items = state
        .projects
        .list_proposals_filtered(
            &user.id,
            q.project_id.as_deref(),
            q.status.as_deref(),
            q.proposal_type.as_deref(),
        )
        .await?;
    Ok(Json(items))
}

async fn execute_proposal(
    user: AuthUser,
    State(state): State<AppState>,
    Path(prop_id): Path<String>,
    Json(req): Json<ExecuteProposalRequest>,
) -> AppResult<Json<ProjectProposalDto>> {
    require_write(&user)?;
    let mode_s = req.mode.as_str().to_string();
    let dto = state
        .projects
        .execute_proposal(&user.id, &prop_id, req)
        .await?;
    state
        .audit
        .record(
            Some(&user.id),
            "PROJECT_PROPOSAL_EXECUTED",
            "project_proposal",
            Some(&prop_id),
            json!({
                "mode": mode_s,
                "proposalType": dto.proposal_type.as_str(),
                "status": dto.status.as_str(),
                "executedRef": dto.executed_ref,
            }),
        )
        .await;
    Ok(Json(dto))
}
