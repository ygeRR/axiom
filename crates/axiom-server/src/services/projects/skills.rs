use super::crud::apply_m1_proposal_with_override_sync;
use super::{
    current_ts, ensure_project_owned, fetch_global_skills_sync, fetch_proposal_by_id_sync,
    fetch_skill_by_id_sync, fetch_skills_for_project_sync, map_proposal_row, ProjectService,
    PROPOSAL_SELECT,
};
use crate::error::{AppError, AppResult};
use crate::services::email::ensure_no_crlf;
use crate::services::outbound::build_reply_subject;
use axiom_shared::dtos::EmailAddressDto;
use axiom_shared::projects::{
    CreateSkillRequest, DraftEmailProposalPayload, ExecuteProposalMode, ExecuteProposalRequest,
    ProjectBriefUpdateProposalPayload, ProjectProposalDto, ProjectSkillDto, ProposalM1Action,
    ProposalStatus, ProposalType, ReviewSkillAction, SkillStatus, SkillUpdateProposalPayload,
    SubtaskUpdateProposalPayload, UpdateSkillRequest,
};
use axiom_shared::{
    normalize_subject_for_thread, ComposeReplyRequest, ComposeSendRequest, RecipientDto,
    SaveNewDraftRequest,
};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde_json::Value;
use std::str::FromStr;
use uuid::Uuid;

fn validate_skill_confidence(raw: Option<f64>, default_val: f64) -> AppResult<f64> {
    let val = raw.unwrap_or(default_val);
    if !val.is_finite() || !(0.0..=1.0).contains(&val) {
        return Err(AppError::BadRequest(
            "minConfidence must be a number between 0.0 and 1.0".to_string(),
        ));
    }
    Ok(val)
}

fn validate_non_empty_bounded(raw: &str, field: &str, max_chars: usize) -> AppResult<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().count() > max_chars {
        return Err(AppError::BadRequest(format!(
            "{field} must be between 1 and {max_chars} characters"
        )));
    }
    Ok(trimmed.to_string())
}

fn validate_optional_bounded(
    raw: Option<&str>,
    field: &str,
    max_chars: usize,
) -> AppResult<Option<String>> {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if s.chars().count() > max_chars {
        return Err(AppError::BadRequest(format!(
            "{field} must be {max_chars} characters or fewer"
        )));
    }
    Ok(Some(s.to_string()))
}

impl ProjectService {
    /// Lists Skills scoped to a specific project (when `project_id` is `Some`),
    /// or global Skills (`project_id IS NULL`) when `project_id` is `None`.
    pub async fn list_skills(
        &self,
        user_id: &str,
        project_id: Option<&str>,
    ) -> AppResult<Vec<ProjectSkillDto>> {
        let uid = user_id.to_string();
        let pid = project_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);

        self.db_app(move |conn| match pid {
            Some(project_id) => {
                ensure_project_owned(conn, &uid, &project_id)?;
                Ok(fetch_skills_for_project_sync(conn, &uid, &project_id)?)
            }
            None => Ok(fetch_global_skills_sync(conn, &uid)?),
        })
        .await
    }

    /// Creates a Project or Global Skill.
    ///
    /// Security invariant:
    /// - `created_by == "user"` creates `status = 'active'`, `review_status = 'approved'`.
    /// - `created_by == "ai"` or `"chat"` ALWAYS creates `status = 'suggested'`, `review_status = 'needs_review'`.
    pub async fn create_skill(
        &self,
        user_id: &str,
        project_id: Option<&str>,
        req: CreateSkillRequest,
        created_by: &str,
    ) -> AppResult<ProjectSkillDto> {
        let creator = created_by.trim().to_ascii_lowercase();
        if !matches!(creator.as_str(), "user" | "ai" | "chat") {
            return Err(AppError::BadRequest(format!(
                "Invalid skill creator: '{created_by}'"
            )));
        }

        let name = validate_non_empty_bounded(&req.name, "Skill name", 256)?;
        let description = req.description.unwrap_or_default().trim().to_string();
        if description.chars().count() > 1000 {
            return Err(AppError::BadRequest(
                "Skill description must be 1000 characters or fewer".to_string(),
            ));
        }
        let trigger_criteria =
            validate_non_empty_bounded(&req.trigger_criteria, "triggerCriteria", 2000)?;
        let action_instructions =
            validate_non_empty_bounded(&req.action_instructions, "actionInstructions", 4000)?;
        let target_role_hint =
            validate_optional_bounded(req.target_role_hint.as_deref(), "targetRoleHint", 256)?;
        let min_confidence = validate_skill_confidence(req.min_confidence, 0.65)?;
        let action_type = req.action_type;

        let effective_project_id = project_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                req.project_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .map(ToString::to_string);

        let (status, review_status) = if creator == "user" {
            ("active", "approved")
        } else {
            ("suggested", "needs_review")
        };

        let uid = user_id.to_string();
        let pid_clone = effective_project_id.clone();
        let skill_id = Uuid::new_v4().to_string();
        let ts = current_ts();

        let dto = self
            .db_app(move |conn| {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                if let Some(ref pid) = pid_clone {
                    ensure_project_owned(&tx, &uid, pid)?;
                }

                tx.execute(
                    "INSERT INTO project_skills (
                        id, user_id, project_id, name, description,
                        trigger_criteria, action_type, target_role_hint, action_instructions,
                        status, review_status, min_confidence,
                        times_triggered, times_approved, times_rejected,
                        created_by, created_at, updated_at
                     ) VALUES (
                        ?1, ?2, ?3, ?4, ?5,
                        ?6, ?7, ?8, ?9,
                        ?10, ?11, ?12,
                        0, 0, 0,
                        ?13, ?14, ?14
                     )",
                    params![
                        skill_id,
                        uid,
                        pid_clone,
                        name,
                        description,
                        trigger_criteria,
                        action_type.as_str(),
                        target_role_hint,
                        action_instructions,
                        status,
                        review_status,
                        min_confidence,
                        creator,
                        ts,
                    ],
                )?;

                let dto = fetch_skill_by_id_sync(&tx, &uid, &skill_id)?;
                tx.commit()?;
                Ok(dto)
            })
            .await?;

        self.emit_project_updated(user_id, dto.project_id.as_deref())
            .await;
        Ok(dto)
    }

    /// Updates an owned Project or Global Skill.
    pub async fn update_skill(
        &self,
        user_id: &str,
        skill_id: &str,
        req: UpdateSkillRequest,
    ) -> AppResult<ProjectSkillDto> {
        let uid = user_id.to_string();
        let skid = skill_id.to_string();
        let ts = current_ts();

        let next_name_opt = match req.name {
            Some(ref s) => Some(validate_non_empty_bounded(s, "Skill name", 256)?),
            None => None,
        };
        let next_desc_opt = match req.description {
            Some(ref s) => {
                let t = s.trim().to_string();
                if t.chars().count() > 1000 {
                    return Err(AppError::BadRequest(
                        "Skill description must be 1000 characters or fewer".to_string(),
                    ));
                }
                Some(t)
            }
            None => None,
        };
        let next_trigger_opt = match req.trigger_criteria {
            Some(ref s) => Some(validate_non_empty_bounded(s, "triggerCriteria", 2000)?),
            None => None,
        };
        let next_instr_opt = match req.action_instructions {
            Some(ref s) => Some(validate_non_empty_bounded(s, "actionInstructions", 4000)?),
            None => None,
        };
        let next_role_opt = match req.target_role_hint {
            None => None,
            Some(None) => Some(None),
            Some(Some(ref s)) => Some(validate_optional_bounded(
                Some(s.as_str()),
                "targetRoleHint",
                256,
            )?),
        };
        let next_conf_opt = match req.min_confidence {
            Some(v) => Some(validate_skill_confidence(Some(v), 0.65)?),
            None => None,
        };
        let next_action_opt = req.action_type;
        let next_status_opt = req.status;

        let dto = self
            .db_app(move |conn| {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let existing = fetch_skill_by_id_sync(&tx, &uid, &skid)?;

                let name = next_name_opt.unwrap_or(existing.name);
                let description = next_desc_opt.unwrap_or(existing.description);
                let trigger_criteria = next_trigger_opt.unwrap_or(existing.trigger_criteria);
                let action_type = next_action_opt.unwrap_or(existing.action_type);
                let target_role_hint = match next_role_opt {
                    None => existing.target_role_hint,
                    Some(v) => v,
                };
                let action_instructions = next_instr_opt.unwrap_or(existing.action_instructions);
                let status = next_status_opt.unwrap_or(existing.status);
                let review_status = match next_status_opt {
                    Some(SkillStatus::Active | SkillStatus::Disabled) => "approved",
                    Some(SkillStatus::Suggested) => "needs_review",
                    None => existing.review_status.as_str(),
                };
                let min_confidence = next_conf_opt.unwrap_or(existing.min_confidence);

                tx.execute(
                    "UPDATE project_skills
                     SET name = ?1, description = ?2, trigger_criteria = ?3,
                         action_type = ?4, target_role_hint = ?5, action_instructions = ?6,
                         status = ?7, review_status = ?8, min_confidence = ?9, updated_at = ?10
                     WHERE id = ?11 AND user_id = ?12",
                    params![
                        name,
                        description,
                        trigger_criteria,
                        action_type.as_str(),
                        target_role_hint,
                        action_instructions,
                        status.as_str(),
                        review_status,
                        min_confidence,
                        ts,
                        skid,
                        uid,
                    ],
                )?;

                let updated = fetch_skill_by_id_sync(&tx, &uid, &skid)?;
                tx.commit()?;
                Ok(updated)
            })
            .await?;

        self.emit_project_updated(user_id, dto.project_id.as_deref())
            .await;
        Ok(dto)
    }

    /// Deletes an owned Project or Global Skill.
    pub async fn delete_skill(&self, user_id: &str, skill_id: &str) -> AppResult<()> {
        let uid = user_id.to_string();
        let skid = skill_id.to_string();

        let project_id: Option<String> = self
            .db_app(move |conn| {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let pid: Option<Option<String>> = tx
                    .query_row(
                        "SELECT project_id FROM project_skills WHERE id = ?1 AND user_id = ?2",
                        params![skid, uid],
                        |r| r.get(0),
                    )
                    .optional()?;
                let Some(project_id) = pid else {
                    return Err(AppError::NotFound("Skill not found".to_string()));
                };
                tx.execute(
                    "DELETE FROM project_skills WHERE id = ?1 AND user_id = ?2",
                    params![skid, uid],
                )?;
                tx.commit()?;
                Ok(project_id)
            })
            .await?;

        self.emit_project_updated(user_id, project_id.as_deref())
            .await;
        Ok(())
    }

    /// Applies a review/lifecycle action (`approve`, `activate`, `disable`, `reject`) to an owned Skill.
    pub async fn review_skill(
        &self,
        user_id: &str,
        skill_id: &str,
        action: ReviewSkillAction,
    ) -> AppResult<ProjectSkillDto> {
        let uid = user_id.to_string();
        let skid = skill_id.to_string();
        let ts = current_ts();

        let dto = self
            .db_app(move |conn| {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let existing = fetch_skill_by_id_sync(&tx, &uid, &skid)?;

                let (next_status, bump_rejected) = match action {
                    ReviewSkillAction::Approve => {
                        let st = if existing.status == SkillStatus::Suggested {
                            SkillStatus::Active
                        } else {
                            existing.status
                        };
                        (st, false)
                    }
                    ReviewSkillAction::Activate => (SkillStatus::Active, false),
                    ReviewSkillAction::Disable => (SkillStatus::Disabled, false),
                    ReviewSkillAction::Reject => (SkillStatus::Disabled, true),
                };

                if bump_rejected {
                    tx.execute(
                        "UPDATE project_skills
                         SET status = ?1, review_status = 'approved',
                             times_rejected = times_rejected + 1, updated_at = ?2
                         WHERE id = ?3 AND user_id = ?4",
                        params![next_status.as_str(), ts, skid, uid],
                    )?;
                } else {
                    tx.execute(
                        "UPDATE project_skills
                         SET status = ?1, review_status = 'approved', updated_at = ?2
                         WHERE id = ?3 AND user_id = ?4",
                        params![next_status.as_str(), ts, skid, uid],
                    )?;
                }

                let updated = fetch_skill_by_id_sync(&tx, &uid, &skid)?;
                tx.commit()?;
                Ok(updated)
            })
            .await?;

        self.emit_project_updated(user_id, dto.project_id.as_deref())
            .await;
        Ok(dto)
    }

    /// Stages a `skill_update` proposal (`status = 'needs_review'`) against an owned Skill
    /// WITHOUT mutating the active Skill in place. Used by Chat `propose_skill_update`.
    #[allow(clippy::too_many_arguments)]
    pub async fn propose_skill_update(
        &self,
        user_id: &str,
        skill_id: &str,
        scoped_project_id: Option<&str>,
        fallback_project_id: Option<&str>,
        proposed_name: Option<&str>,
        proposed_trigger_criteria: Option<&str>,
        proposed_action_instructions: Option<&str>,
        proposed_target_role_hint: Option<&str>,
        rationale: Option<&str>,
    ) -> AppResult<ProjectProposalDto> {
        let skid = skill_id.trim().to_string();
        if skid.is_empty() {
            return Err(AppError::BadRequest("skillId cannot be empty".to_string()));
        }

        let clean_name = match proposed_name {
            Some(s) if !s.trim().is_empty() => {
                Some(validate_non_empty_bounded(s, "proposedName", 256)?)
            }
            _ => None,
        };
        let clean_trigger = match proposed_trigger_criteria {
            Some(s) if !s.trim().is_empty() => Some(validate_non_empty_bounded(
                s,
                "proposedTriggerCriteria",
                2000,
            )?),
            _ => None,
        };
        let clean_instr = match proposed_action_instructions {
            Some(s) if !s.trim().is_empty() => Some(validate_non_empty_bounded(
                s,
                "proposedActionInstructions",
                4000,
            )?),
            _ => None,
        };
        let clean_role = validate_optional_bounded(
            proposed_target_role_hint,
            "proposedTargetRoleHint",
            256,
        )?;

        if clean_name.is_none()
            && clean_trigger.is_none()
            && clean_instr.is_none()
            && clean_role.is_none()
        {
            return Err(AppError::BadRequest(
                "At least one proposed skill field must be provided".to_string(),
            ));
        }

        let clean_rationale = rationale
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().take(1000).collect::<String>())
            .unwrap_or_else(|| "Proposed skill update via Chat conversation".to_string());

        let scoped_pid = scoped_project_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let fallback_pid = fallback_project_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);

        let uid = user_id.to_string();
        let prop_id = Uuid::new_v4().to_string();
        let ts = current_ts();

        let dto = self
            .db_app(move |conn| {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let existing = fetch_skill_by_id_sync(&tx, &uid, &skid)?;

                if let (Some(ref sc), Some(ref sk_pid)) = (&scoped_pid, &existing.project_id) {
                    if sc != sk_pid {
                        return Err(AppError::NotFound(
                            "Skill is outside current project scope".to_string(),
                        ));
                    }
                }

                let target_project_id = match existing.project_id.clone() {
                    Some(pid) => {
                        ensure_project_owned(&tx, &uid, &pid)?;
                        pid
                    }
                    None => {
                        let chosen = scoped_pid.or(fallback_pid).ok_or_else(|| {
                            AppError::BadRequest(
                                "projectId is required to stage a skill_update proposal for a global skill".to_string(),
                            )
                        })?;
                        ensure_project_owned(&tx, &uid, &chosen)?;
                        chosen
                    }
                };

                let payload = SkillUpdateProposalPayload {
                    target_skill_id: existing.id.clone(),
                    proposed_name: clean_name,
                    proposed_trigger_criteria: clean_trigger,
                    proposed_action_instructions: clean_instr,
                    proposed_target_role_hint: clean_role,
                };
                let payload_json = serde_json::to_string(&payload)
                    .map_err(|e| AppError::Internal(e.to_string()))?;
                let title = format!("Update Skill: {}", existing.name);

                tx.execute(
                    "INSERT INTO project_proposals (
                        id, user_id, project_id, subtask_id, skill_id, trigger_email_id,
                        proposal_type, title, rationale, confidence, payload_json,
                        status, executed_ref, created_at, updated_at
                     ) VALUES (
                        ?1, ?2, ?3, NULL, ?4, NULL,
                        'skill_update', ?5, ?6, 1.0, ?7,
                        'needs_review', NULL, ?8, ?8
                     )",
                    params![
                        prop_id,
                        uid,
                        target_project_id,
                        existing.id,
                        title,
                        clean_rationale,
                        payload_json,
                        ts,
                    ],
                )?;

                let created = fetch_proposal_by_id_sync(&tx, &uid, &prop_id)?;
                tx.commit()?;
                Ok(created)
            })
            .await?;

        self.emit_project_updated(user_id, Some(&dto.project_id))
            .await;
        Ok(dto)
    }

    /// Lists reviewable proposals owned by `user_id`, optionally filtered by `project_id` and `status`.
    pub async fn list_proposals(
        &self,
        user_id: &str,
        project_id: Option<&str>,
        status: Option<&str>,
    ) -> AppResult<Vec<ProjectProposalDto>> {
        self.list_proposals_filtered(user_id, project_id, status, None)
            .await
    }

    /// Lists reviewable proposals owned by `user_id`, optionally filtered by `project_id`, `status`, and `proposal_type`.
    pub async fn list_proposals_filtered(
        &self,
        user_id: &str,
        project_id: Option<&str>,
        status: Option<&str>,
        proposal_type: Option<&str>,
    ) -> AppResult<Vec<ProjectProposalDto>> {
        let uid = user_id.to_string();
        let pid = project_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let parsed_status = match status.map(str::trim).filter(|s| !s.is_empty()) {
            Some(raw) => Some(ProposalStatus::from_str(raw).map_err(AppError::BadRequest)?),
            None => None,
        };
        let parsed_type = match proposal_type.map(str::trim).filter(|s| !s.is_empty()) {
            Some(raw) => Some(ProposalType::from_str(raw).map_err(AppError::BadRequest)?),
            None => None,
        };

        self.db_app(move |conn| {
            if let Some(ref project_id) = pid {
                ensure_project_owned(conn, &uid, project_id)?;
            }

            let mut sql = format!("{PROPOSAL_SELECT} WHERE pp.user_id = ?1");
            let mut bind: Vec<rusqlite::types::Value> =
                vec![rusqlite::types::Value::Text(uid.clone())];

            if let Some(ref project_id) = pid {
                bind.push(rusqlite::types::Value::Text(project_id.clone()));
                sql.push_str(&format!(" AND pp.project_id = ?{}", bind.len()));
            }
            if let Some(st) = parsed_status {
                bind.push(rusqlite::types::Value::Text(st.as_str().to_string()));
                sql.push_str(&format!(" AND pp.status = ?{}", bind.len()));
            }
            if let Some(pt) = parsed_type {
                bind.push(rusqlite::types::Value::Text(pt.as_str().to_string()));
                sql.push_str(&format!(" AND pp.proposal_type = ?{}", bind.len()));
            }

            sql.push_str(
                " ORDER BY CASE pp.status
                      WHEN 'needs_review' THEN 0
                      WHEN 'approved' THEN 1
                      WHEN 'executed' THEN 2
                      ELSE 3
                  END ASC, pp.created_at DESC",
            );

            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(bind), map_proposal_row)?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
        .await
    }

    /// Executes or dismisses a reviewable `project_proposals` row owned by `user_id`.
    ///
    /// Enforces Spec §10.1's Native Reply vs. Standalone Compose connector contract for
    /// `draft_email` proposals so `emails.draft_reply` is never clobbered and customized
    /// `To`/`Cc`/`Subject` (or threads whose latest message was sent by the user) always
    /// route cleanly via standalone `ComposeMode::Send`.
    pub async fn execute_proposal(
        &self,
        user_id: &str,
        proposal_id: &str,
        req: ExecuteProposalRequest,
    ) -> AppResult<ProjectProposalDto> {
        let updated_instructions = validate_optional_bounded(
            req.updated_skill_instructions.as_deref(),
            "updatedSkillInstructions",
            4000,
        )?;

        let uid_load = user_id.to_string();
        let pid_load = proposal_id.to_string();
        let proposal = self
            .db_app(move |conn| fetch_proposal_by_id_sync(conn, &uid_load, &pid_load))
            .await?;

        if proposal.status != ProposalStatus::NeedsReview {
            return Err(AppError::Conflict(format!(
                "Proposal has already been {}",
                proposal.status.as_str()
            )));
        }

        validate_proposal_mode(proposal.proposal_type, req.mode)?;

        match req.mode {
            ExecuteProposalMode::Dismiss => {
                let uid = user_id.to_string();
                let prop_id = proposal_id.to_string();
                let ts = current_ts();
                let dto = self
                    .db_app(move |conn| {
                        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                        let current = fetch_proposal_by_id_sync(&tx, &uid, &prop_id)?;
                        if current.status != ProposalStatus::NeedsReview {
                            return Err(AppError::Conflict(format!(
                                "Proposal has already been {}",
                                current.status.as_str()
                            )));
                        }
                        let changed = tx.execute(
                            "UPDATE project_proposals
                             SET status = 'dismissed', updated_at = ?1
                             WHERE id = ?2 AND user_id = ?3 AND status = 'needs_review'",
                            params![ts, prop_id, uid],
                        )?;
                        if changed == 0 {
                            return Err(AppError::Conflict(
                                "Proposal has already been processed".to_string(),
                            ));
                        }
                        if let Some(ref skid) = current.skill_id {
                            tx.execute(
                                "UPDATE project_skills
                                 SET times_rejected = times_rejected + 1, updated_at = ?1
                                 WHERE id = ?2 AND user_id = ?3",
                                params![ts, skid, uid],
                            )?;
                        }
                        let updated = fetch_proposal_by_id_sync(&tx, &uid, &prop_id)?;
                        tx.commit()?;
                        Ok(updated)
                    })
                    .await?;
                self.emit_project_updated(user_id, Some(&dto.project_id))
                    .await;
                Ok(dto)
            }
            ExecuteProposalMode::ApplySubtask | ExecuteProposalMode::ApplyBrief => {
                let merged_val =
                    merge_proposal_payload(&proposal.payload, req.edited_payload.as_ref())?;
                match proposal.proposal_type {
                    ProposalType::SubtaskUpdate => {
                        let _: SubtaskUpdateProposalPayload =
                            serde_json::from_value(merged_val.clone()).map_err(|e| {
                                AppError::BadRequest(format!("Invalid subtask_update payload: {e}"))
                            })?;
                    }
                    ProposalType::ProjectBriefUpdate => {
                        let _: ProjectBriefUpdateProposalPayload =
                            serde_json::from_value(merged_val.clone()).map_err(|e| {
                                AppError::BadRequest(format!(
                                    "Invalid project_brief_update payload: {e}"
                                ))
                            })?;
                    }
                    _ => unreachable!("guarded by validate_proposal_mode"),
                }
                let merged_json = if req.edited_payload.is_some() {
                    Some(
                        serde_json::to_string(&merged_val)
                            .map_err(|e| AppError::Internal(e.to_string()))?,
                    )
                } else {
                    None
                };

                let uid = user_id.to_string();
                let prop_id = proposal_id.to_string();
                let ts = current_ts();
                let dto = self
                    .db_app(move |conn| {
                        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                        let current = fetch_proposal_by_id_sync(&tx, &uid, &prop_id)?;
                        if current.status != ProposalStatus::NeedsReview {
                            return Err(AppError::Conflict(format!(
                                "Proposal has already been {}",
                                current.status.as_str()
                            )));
                        }
                        let updated = apply_m1_proposal_with_override_sync(
                            &tx,
                            &uid,
                            &prop_id,
                            ProposalM1Action::Apply,
                            merged_json.as_deref(),
                            &ts,
                        )?;
                        if let (Some(ref skid), Some(ref new_instr)) =
                            (&current.skill_id, &updated_instructions)
                        {
                            tx.execute(
                                "UPDATE project_skills
                                 SET action_instructions = ?1, updated_at = ?2
                                 WHERE id = ?3 AND user_id = ?4",
                                params![new_instr, ts, skid, uid],
                            )?;
                        }
                        tx.commit()?;
                        Ok(updated)
                    })
                    .await?;
                self.emit_project_updated(user_id, Some(&dto.project_id))
                    .await;
                Ok(dto)
            }
            ExecuteProposalMode::ApplySkillUpdate => {
                let merged_val =
                    merge_proposal_payload(&proposal.payload, req.edited_payload.as_ref())?;
                let payload: SkillUpdateProposalPayload =
                    serde_json::from_value(merged_val.clone()).map_err(|e| {
                        AppError::BadRequest(format!("Invalid skill_update payload: {e}"))
                    })?;

                let target_skill_id = payload.target_skill_id.trim().to_string();
                if target_skill_id.is_empty() {
                    return Err(AppError::BadRequest(
                        "skill_update proposal is missing targetSkillId".to_string(),
                    ));
                }
                let next_name_opt = match payload.proposed_name.as_deref() {
                    Some(s) => Some(validate_non_empty_bounded(s, "proposedName", 256)?),
                    None => None,
                };
                let next_trigger_opt = match payload.proposed_trigger_criteria.as_deref() {
                    Some(s) => Some(validate_non_empty_bounded(
                        s,
                        "proposedTriggerCriteria",
                        2000,
                    )?),
                    None => None,
                };
                let next_instr_opt = match payload.proposed_action_instructions.as_deref() {
                    Some(s) => Some(validate_non_empty_bounded(
                        s,
                        "proposedActionInstructions",
                        4000,
                    )?),
                    None => None,
                };
                let next_role_opt = match payload.proposed_target_role_hint.as_deref() {
                    Some(s) => Some(validate_optional_bounded(
                        Some(s),
                        "proposedTargetRoleHint",
                        256,
                    )?),
                    None => None,
                };
                let merged_json = serde_json::to_string(&merged_val)
                    .map_err(|e| AppError::Internal(e.to_string()))?;

                let uid = user_id.to_string();
                let prop_id = proposal_id.to_string();
                let ts = current_ts();
                let dto = self
                    .db_app(move |conn| {
                        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                        let current = fetch_proposal_by_id_sync(&tx, &uid, &prop_id)?;
                        if current.status != ProposalStatus::NeedsReview {
                            return Err(AppError::Conflict(format!(
                                "Proposal has already been {}",
                                current.status.as_str()
                            )));
                        }
                        if let Some(ref orig_skid) = current.skill_id {
                            if orig_skid != &target_skill_id {
                                return Err(AppError::BadRequest(
                                    "editedPayload targetSkillId does not match proposal skillId"
                                        .to_string(),
                                ));
                            }
                        }
                        let existing_skill = fetch_skill_by_id_sync(&tx, &uid, &target_skill_id)?;
                        if !(existing_skill.project_id.is_none()
                            || existing_skill.project_id.as_deref()
                                == Some(current.project_id.as_str()))
                        {
                            return Err(AppError::BadRequest(
                                "Target skill does not belong to this proposal's project"
                                    .to_string(),
                            ));
                        }
                        let name = next_name_opt.unwrap_or(existing_skill.name);
                        let trigger_criteria =
                            next_trigger_opt.unwrap_or(existing_skill.trigger_criteria);
                        let action_instructions = updated_instructions
                            .clone()
                            .or(next_instr_opt)
                            .unwrap_or(existing_skill.action_instructions);
                        let target_role_hint = match next_role_opt {
                            Some(v) => v,
                            None => existing_skill.target_role_hint,
                        };

                        tx.execute(
                            "UPDATE project_skills
                             SET name = ?1, trigger_criteria = ?2, action_instructions = ?3,
                                 target_role_hint = ?4, status = 'active',
                                 review_status = 'approved', updated_at = ?5
                             WHERE id = ?6 AND user_id = ?7",
                            params![
                                name,
                                trigger_criteria,
                                action_instructions,
                                target_role_hint,
                                ts,
                                target_skill_id,
                                uid,
                            ],
                        )?;

                        let changed = tx.execute(
                            "UPDATE project_proposals
                             SET status = 'executed', executed_ref = ?1, payload_json = ?2,
                                 updated_at = ?3
                             WHERE id = ?4 AND user_id = ?5 AND status = 'needs_review'",
                            params![target_skill_id, merged_json, ts, prop_id, uid],
                        )?;
                        if changed == 0 {
                            return Err(AppError::Conflict(
                                "Proposal has already been processed".to_string(),
                            ));
                        }
                        if let Some(ref skid) = current.skill_id {
                            tx.execute(
                                "UPDATE project_skills
                                 SET times_approved = times_approved + 1, updated_at = ?1
                                 WHERE id = ?2 AND user_id = ?3",
                                params![ts, skid, uid],
                            )?;
                        }
                        let updated = fetch_proposal_by_id_sync(&tx, &uid, &prop_id)?;
                        tx.commit()?;
                        Ok(updated)
                    })
                    .await?;
                self.emit_project_updated(user_id, Some(&dto.project_id))
                    .await;
                Ok(dto)
            }
            ExecuteProposalMode::SaveDraft | ExecuteProposalMode::Send => {
                let outbound = self.outbound.as_ref().ok_or_else(|| {
                    AppError::Internal("OutboundService is not configured".to_string())
                })?;

                let merged_val =
                    merge_proposal_payload(&proposal.payload, req.edited_payload.as_ref())?;
                let mut draft: DraftEmailProposalPayload =
                    serde_json::from_value(merged_val).map_err(|e| {
                        AppError::BadRequest(format!("Invalid draft_email payload: {e}"))
                    })?;

                draft.to = validate_and_clean_recipients(&draft.to, true)?;
                draft.cc = validate_and_clean_recipients(&draft.cc, false)?;
                ensure_no_crlf("subject", &draft.subject)?;
                draft.subject = draft.subject.trim().to_string();
                if draft.body_markdown.trim().is_empty() {
                    return Err(AppError::BadRequest(
                        "Draft body cannot be empty".to_string(),
                    ));
                }

                // Resolve & verify account ownership, decide native reply vs standalone compose,
                // and atomically claim the proposal ('needs_review' -> 'approved') before any
                // external provider side-effect to prevent double-execution races.
                let uid_prep = user_id.to_string();
                let prop_id_prep = proposal_id.to_string();
                let trigger_eid = proposal.trigger_email_id.clone();
                let draft_for_check = draft.clone();
                let claim_ts = current_ts();

                let (effective_account_id, native_reply_email_id) = self
                    .db_app(move |conn| {
                        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                        let current = fetch_proposal_by_id_sync(&tx, &uid_prep, &prop_id_prep)?;
                        if current.status != ProposalStatus::NeedsReview {
                            return Err(AppError::Conflict(format!(
                                "Proposal has already been {}",
                                current.status.as_str()
                            )));
                        }

                        let account_id = resolve_owned_account_id_sync(
                            &tx,
                            &uid_prep,
                            draft_for_check.account_id.as_deref(),
                            trigger_eid.as_deref(),
                        )?;

                        let native_reply_eid = resolve_native_reply_eligibility_sync(
                            &tx,
                            &uid_prep,
                            &account_id,
                            &draft_for_check,
                        )?;

                        let changed = tx.execute(
                            "UPDATE project_proposals
                             SET status = 'approved', updated_at = ?1
                             WHERE id = ?2 AND user_id = ?3 AND status = 'needs_review'",
                            params![claim_ts, prop_id_prep, uid_prep],
                        )?;
                        if changed == 0 {
                            return Err(AppError::Conflict(
                                "Proposal has already been processed".to_string(),
                            ));
                        }
                        tx.commit()?;
                        Ok((account_id, native_reply_eid))
                    })
                    .await?;

                draft.account_id = Some(effective_account_id.clone());

                let to_recips: Vec<RecipientDto> = draft
                    .to
                    .iter()
                    .map(|r| RecipientDto {
                        name: r.name.clone(),
                        address: r.address.clone(),
                    })
                    .collect();
                let cc_recips: Vec<RecipientDto> = draft
                    .cc
                    .iter()
                    .map(|r| RecipientDto {
                        name: r.name.clone(),
                        address: r.address.clone(),
                    })
                    .collect();

                let exec_res: AppResult<Option<String>> = match (req.mode, native_reply_email_id) {
                    (ExecuteProposalMode::SaveDraft, Some(reply_eid)) => {
                        outbound
                            .save_reply_draft_without_clobber(
                                user_id,
                                &reply_eid,
                                &draft.body_markdown,
                            )
                            .await
                            .map(|res| {
                                res.provider_draft_id
                                    .or_else(|| Some(format!("draft:{}", res.folder_name)))
                            })
                    }
                    (ExecuteProposalMode::SaveDraft, None) => {
                        outbound
                            .save_new_draft(
                                user_id,
                                SaveNewDraftRequest {
                                    account_id: effective_account_id,
                                    to: to_recips,
                                    cc: cc_recips,
                                    subject: draft.subject.clone(),
                                    body_markdown: Some(draft.body_markdown.clone()),
                                    body: None,
                                },
                            )
                            .await
                            .map(|res| {
                                res.provider_draft_id
                                    .or_else(|| Some(format!("draft:{}", res.folder_name)))
                            })
                    }
                    (ExecuteProposalMode::Send, Some(reply_eid)) => {
                        outbound
                            .enqueue_reply(
                                user_id,
                                &reply_eid,
                                ComposeReplyRequest {
                                    body_markdown: draft.body_markdown.clone(),
                                    body_html: None,
                                    reply_all: false,
                                    attachments: Vec::new(),
                                },
                            )
                            .await
                            .map(|res| Some(res.id))
                    }
                    (ExecuteProposalMode::Send, None) => {
                        outbound
                            .enqueue_send(
                                user_id,
                                ComposeSendRequest {
                                    account_id: effective_account_id,
                                    to: to_recips,
                                    cc: cc_recips,
                                    bcc: Vec::new(),
                                    subject: draft.subject.clone(),
                                    body_markdown: draft.body_markdown.clone(),
                                    body_html: None,
                                    attachments: Vec::new(),
                                },
                            )
                            .await
                            .map(|res| Some(res.id))
                    }
                    _ => unreachable!("guarded by outer match"),
                };

                let executed_ref = match exec_res {
                    Ok(eref) => eref,
                    Err(err) => {
                        // Roll back the in-flight claim so the user can retry after fixing/transient error.
                        let uid_rb = user_id.to_string();
                        let prop_id_rb = proposal_id.to_string();
                        let rb_ts = current_ts();
                        let _ = self
                            .db_app(move |conn| {
                                conn.execute(
                                    "UPDATE project_proposals
                                     SET status = 'needs_review', updated_at = ?1
                                     WHERE id = ?2 AND user_id = ?3 AND status = 'approved'",
                                    params![rb_ts, prop_id_rb, uid_rb],
                                )?;
                                Ok(())
                            })
                            .await;
                        return Err(err);
                    }
                };

                let final_payload_json = serde_json::to_string(&draft)
                    .map_err(|e| AppError::Internal(e.to_string()))?;
                let uid_fin = user_id.to_string();
                let prop_id_fin = proposal_id.to_string();
                let fin_ts = current_ts();

                let dto = self
                    .db_app(move |conn| {
                        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                        let current = fetch_proposal_by_id_sync(&tx, &uid_fin, &prop_id_fin)?;
                        tx.execute(
                            "UPDATE project_proposals
                             SET status = 'executed', executed_ref = ?1, payload_json = ?2,
                                 updated_at = ?3
                             WHERE id = ?4 AND user_id = ?5",
                            params![executed_ref, final_payload_json, fin_ts, prop_id_fin, uid_fin],
                        )?;
                        if let Some(ref skid) = current.skill_id {
                            if let Some(ref new_instr) = updated_instructions {
                                tx.execute(
                                    "UPDATE project_skills
                                     SET times_approved = times_approved + 1,
                                         action_instructions = ?1,
                                         updated_at = ?2
                                     WHERE id = ?3 AND user_id = ?4",
                                    params![new_instr, fin_ts, skid, uid_fin],
                                )?;
                            } else {
                                tx.execute(
                                    "UPDATE project_skills
                                     SET times_approved = times_approved + 1,
                                         updated_at = ?1
                                     WHERE id = ?2 AND user_id = ?3",
                                    params![fin_ts, skid, uid_fin],
                                )?;
                            }
                        }
                        let updated = fetch_proposal_by_id_sync(&tx, &uid_fin, &prop_id_fin)?;
                        tx.commit()?;
                        Ok(updated)
                    })
                    .await?;

                self.emit_project_updated(user_id, Some(&dto.project_id))
                    .await;
                Ok(dto)
            }
        }
    }
}

fn validate_proposal_mode(ptype: ProposalType, mode: ExecuteProposalMode) -> AppResult<()> {
    let valid = match ptype {
        ProposalType::DraftEmail => matches!(
            mode,
            ExecuteProposalMode::SaveDraft
                | ExecuteProposalMode::Send
                | ExecuteProposalMode::Dismiss
        ),
        ProposalType::SubtaskUpdate => matches!(
            mode,
            ExecuteProposalMode::ApplySubtask | ExecuteProposalMode::Dismiss
        ),
        ProposalType::ProjectBriefUpdate => matches!(
            mode,
            ExecuteProposalMode::ApplyBrief | ExecuteProposalMode::Dismiss
        ),
        ProposalType::SkillUpdate => matches!(
            mode,
            ExecuteProposalMode::ApplySkillUpdate | ExecuteProposalMode::Dismiss
        ),
        ProposalType::Alert => matches!(mode, ExecuteProposalMode::Dismiss),
    };
    if !valid {
        return Err(AppError::BadRequest(format!(
            "Mode '{}' is not valid for proposal type '{}'",
            mode.as_str(),
            ptype.as_str()
        )));
    }
    Ok(())
}

fn merge_proposal_payload(stored: &Value, edited: Option<&Value>) -> AppResult<Value> {
    let Some(ed) = edited else {
        return Ok(stored.clone());
    };
    let Some(ed_map) = ed.as_object() else {
        return Err(AppError::BadRequest(
            "editedPayload must be a JSON object".to_string(),
        ));
    };
    let mut base = stored.as_object().cloned().unwrap_or_default();
    for (k, v) in ed_map {
        base.insert(k.clone(), v.clone());
    }
    Ok(Value::Object(base))
}

fn validate_and_clean_recipients(
    list: &[EmailAddressDto],
    required: bool,
) -> AppResult<Vec<EmailAddressDto>> {
    if required && list.is_empty() {
        return Err(AppError::BadRequest(
            "At least one recipient email address is required".to_string(),
        ));
    }
    let mut out = Vec::with_capacity(list.len());
    for r in list {
        let addr = r.address.trim();
        ensure_no_crlf("recipient", addr)?;
        if addr.is_empty() || addr.len() > 320 || addr.parse::<lettre::Address>().is_err() {
            return Err(AppError::BadRequest(format!(
                "Invalid recipient email address: '{addr}'"
            )));
        }
        let clean_name = match r.name.as_deref() {
            Some(n) => {
                ensure_no_crlf("recipient_name", n)?;
                let trimmed = n.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_string())
                }
            }
            None => None,
        };
        out.push(EmailAddressDto {
            name: clean_name,
            address: addr.to_string(),
        });
    }
    Ok(out)
}

fn extract_bare_email_lower(raw: &str) -> String {
    let trimmed = raw.trim();
    if let (Some(l), Some(r)) = (trimmed.rfind('<'), trimmed.rfind('>')) {
        if l < r {
            return trimmed[l + 1..r].trim().to_ascii_lowercase();
        }
    }
    trimmed.to_ascii_lowercase()
}

fn subject_matches_native_reply(payload_subject: &str, orig_subject: &str) -> bool {
    let collapse = |s: &str| {
        s.split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_ascii_lowercase()
    };
    let norm_payload = collapse(payload_subject);
    if norm_payload.is_empty() {
        return false;
    }
    let stripped = normalize_subject_for_thread(orig_subject);
    let canonical = if stripped.is_empty() {
        "re: (no subject)".to_string()
    } else {
        format!("re: {}", stripped.to_ascii_lowercase())
    };
    let built = collapse(&build_reply_subject(orig_subject));
    norm_payload == canonical || norm_payload == built
}

fn resolve_owned_account_id_sync(
    conn: &Connection,
    user_id: &str,
    payload_account_id: Option<&str>,
    trigger_email_id: Option<&str>,
) -> AppResult<String> {
    let candidate = payload_account_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    let resolved = match candidate {
        Some(aid) => aid,
        None => {
            if let Some(teid) = trigger_email_id.map(str::trim).filter(|s| !s.is_empty()) {
                conn.query_row(
                    "SELECT account_id FROM emails WHERE id = ?1 AND user_id = ?2",
                    params![teid, user_id],
                    |r| r.get::<_, String>(0),
                )
                .optional()?
                .ok_or_else(|| {
                    AppError::BadRequest("accountId is required for draft_email proposal".to_string())
                })?
            } else {
                return Err(AppError::BadRequest(
                    "accountId is required for draft_email proposal".to_string(),
                ));
            }
        }
    };

    let owned: bool = conn
        .query_row(
            "SELECT 1 FROM email_accounts WHERE id = ?1 AND user_id = ?2",
            params![resolved, user_id],
            |_| Ok(true),
        )
        .optional()?
        .unwrap_or(false);
    if !owned {
        return Err(AppError::NotFound("Email account not found".to_string()));
    }
    Ok(resolved)
}

/// Evaluates Spec §10.1's Native Reply vs. Standalone Compose connector contract.
///
/// Returns `Some(reply_to_email_id)` ONLY when ALL conditions hold:
/// (a) `payload.mode == "reply"` (case-insensitive),
/// (b) `payload.reply_to_email_id` resolves to a non-trashed owned email on `account_id` with
///     `is_sent_by_me == 0` AND the latest non-trashed message in `reference_thread_id` (or that
///     email's thread) also has `is_sent_by_me == 0`,
/// (c) `payload.to` has exactly 1 recipient whose normalized address matches the email's native
///     reply target (`reply_to` if set, else `from_address`) AND `payload.cc` is empty,
/// (d) `payload.subject` matches the unmodified native reply subject (`Re: <stripped subject>`).
fn resolve_native_reply_eligibility_sync(
    conn: &Connection,
    user_id: &str,
    account_id: &str,
    payload: &DraftEmailProposalPayload,
) -> AppResult<Option<String>> {
    if !payload.mode.trim().eq_ignore_ascii_case("reply") {
        return Ok(None);
    }
    if payload.to.len() != 1 || !payload.cc.is_empty() {
        return Ok(None);
    }
    let Some(reply_eid) = payload
        .reply_to_email_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Ok(None);
    };

    #[allow(clippy::type_complexity)]
    let target_row: Option<(String, String, String, Option<String>, String, i64)> = conn
        .query_row(
            "SELECT thread_id, account_id, from_address, reply_to, subject, is_sent_by_me
             FROM emails
             WHERE id = ?1 AND user_id = ?2 AND is_trashed = 0",
            params![reply_eid, user_id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )
        .optional()?;

    let Some((thread_id, email_acct_id, from_address, reply_to, orig_subject, is_sent_by_me)) =
        target_row
    else {
        return Ok(None);
    };

    if email_acct_id != account_id || is_sent_by_me != 0 {
        return Ok(None);
    }

    // Never native-reply if the latest non-trashed, non-draft message in the reference thread was sent by user.
    let check_thread_id = payload
        .reference_thread_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(thread_id.as_str());
    let latest_is_sent: Option<i64> = conn
        .query_row(
            "SELECT is_sent_by_me
             FROM emails
             WHERE user_id = ?1 AND thread_id = ?2 AND is_trashed = 0
               AND lower(folder_name) NOT IN ('drafts', 'draft')
             ORDER BY received_at DESC, created_at DESC
             LIMIT 1",
            params![user_id, check_thread_id],
            |r| r.get(0),
        )
        .optional()?;
    if latest_is_sent.unwrap_or(0) != 0 {
        return Ok(None);
    }

    let native_target_raw = reply_to
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(from_address.as_str());
    let norm_native_target = extract_bare_email_lower(native_target_raw);
    let norm_to = extract_bare_email_lower(&payload.to[0].address);
    if norm_native_target.is_empty() || norm_to != norm_native_target {
        return Ok(None);
    }

    if !subject_matches_native_reply(&payload.subject, &orig_subject) {
        return Ok(None);
    }

    Ok(Some(reply_eid.to_string()))
}
