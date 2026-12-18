use super::{
    current_ts, ensure_project_owned, fetch_global_skills_sync, fetch_skill_by_id_sync,
    fetch_skills_for_project_sync, map_proposal_row, ProjectService, PROPOSAL_SELECT,
};
use crate::error::{AppError, AppResult};
use axiom_shared::projects::{
    CreateSkillRequest, ProjectProposalDto, ProjectSkillDto, ProposalStatus, ProposalType,
    ReviewSkillAction, SkillStatus, UpdateSkillRequest,
};
use rusqlite::{params, OptionalExtension, TransactionBehavior};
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
}
