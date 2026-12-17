use super::{
    count_needs_review_sync, current_ts, ensure_project_owned, fetch_linked_email_by_id_sync,
    fetch_linked_emails_sync, fetch_memory_fact_by_id_sync, fetch_memory_facts_for_project_sync,
    fetch_open_action_counts_by_subtask_sync, fetch_pending_proposals_for_project_sync,
    fetch_project_summary_sync, fetch_skills_for_project_sync, fetch_stakeholder_by_id_sync,
    fetch_stakeholders_for_project_sync, fetch_subtask_by_id_sync, fetch_subtasks_for_project_sync,
    insert_memory_fact_sync, map_project_summary_row, normalize_email_address,
    NewMemoryFactParams, ProjectService, PROJECT_SUMMARY_SELECT,
};
use crate::error::{AppError, AppResult};
use axiom_shared::projects::{
    CreateMemoryFactRequest, CreateProjectRequest, CreateSubtaskRequest, ManualLinkEmailRequest,
    MemoryFactType, ProjectDetailDto, ProjectLinkedEmailDto, ProjectMemoryFactDto,
    ProjectStakeholderDto, ProjectStatus, ProjectSubtaskDto, ProjectSummaryDto, SubtaskKind,
    SubtaskStatus, UpdateMemoryFactRequest, UpdateProjectRequest, UpdateSubtaskRequest,
    UpsertStakeholderRequest,
};
use axiom_shared::Priority;
use rusqlite::{params, OptionalExtension, TransactionBehavior};
use serde_json::json;
use std::collections::HashMap;
use std::str::FromStr;
use uuid::Uuid;

impl ProjectService {
    pub async fn list_projects(
        &self,
        user_id: &str,
        include_archived: bool,
    ) -> AppResult<Vec<ProjectSummaryDto>> {
        let uid = user_id.to_string();
        let now = current_ts();
        self.db_app(move |conn| {
            let mut sql = format!("{PROJECT_SUMMARY_SELECT} WHERE p.user_id = ?2");
            if !include_archived {
                sql.push_str(" AND p.status != 'archived'");
            }
            sql.push_str(
                " ORDER BY CASE WHEN p.status = 'archived' THEN 1 ELSE 0 END ASC,
                           p.last_activity_at DESC,
                           p.created_at DESC",
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(params![now, uid], map_project_summary_row)?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
        .await
    }

    pub async fn create_project(
        &self,
        user_id: &str,
        req: CreateProjectRequest,
    ) -> AppResult<ProjectSummaryDto> {
        let name = req.name.trim().to_string();
        if name.is_empty() || name.len() > 256 {
            return Err(AppError::BadRequest(
                "Project name must be between 1 and 256 characters".to_string(),
            ));
        }
        let description = req.description.unwrap_or_default().trim().to_string();
        let living_brief = req.living_brief.unwrap_or_default().trim().to_string();
        let color = req
            .color
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("#6366f1")
            .to_string();
        if color.len() > 32 {
            return Err(AppError::BadRequest(
                "Project color must be 32 characters or fewer".to_string(),
            ));
        }

        let uid = user_id.to_string();
        let id = Uuid::new_v4().to_string();
        let ts = current_ts();
        let summary = self
            .db_app(move |conn| {
                conn.execute(
                    "INSERT INTO projects (
                        id, user_id, name, description, living_brief,
                        status, review_status, confidence, ai_rationale,
                        color, created_by, last_activity_at, created_at, updated_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, 'active', 'approved', 1.0, '', ?6, 'user', ?7, ?7, ?7)",
                    params![id, uid, name, description, living_brief, color, ts],
                )?;
                fetch_project_summary_sync(conn, &uid, &id, &ts)
            })
            .await?;

        self.emit_project_updated(user_id, Some(&summary.id)).await;
        Ok(summary)
    }

    pub async fn get_project_detail(
        &self,
        user_id: &str,
        project_id: &str,
    ) -> AppResult<ProjectDetailDto> {
        let uid = user_id.to_string();
        let pid = project_id.to_string();
        let now = current_ts();
        self.db_app(move |conn| {
            let project = fetch_project_summary_sync(conn, &uid, &pid, &now)?;
            let mut subtasks = fetch_subtasks_for_project_sync(conn, &uid, &pid)?;
            let open_counts = fetch_open_action_counts_by_subtask_sync(conn, &uid, &pid)?;
            let linked_emails = fetch_linked_emails_sync(conn, &uid, &pid, None)?;

            let mut subtask_idx: HashMap<String, usize> = HashMap::with_capacity(subtasks.len());
            for (idx, sub) in subtasks.iter_mut().enumerate() {
                sub.open_action_count = open_counts.get(&sub.id).copied().unwrap_or(0);
                subtask_idx.insert(sub.id.clone(), idx);
            }

            let mut unassigned_emails = Vec::new();
            for email in linked_emails {
                if let Some(ref sid) = email.subtask_id {
                    if let Some(&idx) = subtask_idx.get(sid) {
                        subtasks[idx].linked_emails.push(email);
                        continue;
                    }
                }
                unassigned_emails.push(email);
            }
            for sub in &mut subtasks {
                sub.email_count = sub.linked_emails.len() as i64;
            }

            let stakeholders = fetch_stakeholders_for_project_sync(conn, &uid, &pid)?;
            let memory_facts = fetch_memory_facts_for_project_sync(conn, &uid, &pid)?;
            let skills = fetch_skills_for_project_sync(conn, &uid, &pid)?;
            let proposals = fetch_pending_proposals_for_project_sync(conn, &uid, &pid)?;

            Ok(ProjectDetailDto {
                project,
                subtasks,
                unassigned_emails,
                stakeholders,
                memory_facts,
                skills,
                proposals,
            })
        })
        .await
    }

    pub async fn update_project(
        &self,
        user_id: &str,
        project_id: &str,
        req: UpdateProjectRequest,
    ) -> AppResult<ProjectSummaryDto> {
        let uid = user_id.to_string();
        let pid = project_id.to_string();
        let ts = current_ts();
        let summary = self
            .db_app(move |conn| {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let (old_name, old_desc, old_brief, old_status, old_review, old_color): (
                    String,
                    String,
                    String,
                    String,
                    String,
                    String,
                ) = tx
                    .query_row(
                        "SELECT name, description, living_brief, status, review_status, color
                         FROM projects WHERE id = ?1 AND user_id = ?2",
                        params![pid, uid],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
                    )
                    .optional()?
                    .ok_or_else(|| AppError::NotFound("Project not found".to_string()))?;

                let mut renamed_from: Option<String> = None;
                let next_name = match req.name {
                    Some(raw) => {
                        let trimmed = raw.trim().to_string();
                        if trimmed.is_empty() || trimmed.len() > 256 {
                            return Err(AppError::BadRequest(
                                "Project name must be between 1 and 256 characters".to_string(),
                            ));
                        }
                        if trimmed != old_name {
                            renamed_from = Some(old_name.clone());
                        }
                        trimmed
                    }
                    None => old_name,
                };
                let next_desc = req
                    .description
                    .map(|s| s.trim().to_string())
                    .unwrap_or(old_desc);
                let next_brief = req
                    .living_brief
                    .map(|s| s.trim().to_string())
                    .unwrap_or(old_brief);
                let next_color = match req.color {
                    Some(raw) => {
                        let c = raw.trim().to_string();
                        if c.is_empty() || c.len() > 32 {
                            return Err(AppError::BadRequest(
                                "Project color must be between 1 and 32 characters".to_string(),
                            ));
                        }
                        c
                    }
                    None => old_color,
                };
                let next_status = match req.status {
                    Some(st) => st.as_str().to_string(),
                    None if renamed_from.is_some() && old_status == "suggested" => {
                        ProjectStatus::Active.as_str().to_string()
                    }
                    None => old_status,
                };
                let next_review = if renamed_from.is_some() {
                    "approved".to_string()
                } else {
                    old_review
                };

                tx.execute(
                    "UPDATE projects
                     SET name = ?1, description = ?2, living_brief = ?3,
                         status = ?4, review_status = ?5, color = ?6,
                         last_activity_at = ?7, updated_at = ?7
                     WHERE id = ?8 AND user_id = ?9",
                    params![
                        next_name,
                        next_desc,
                        next_brief,
                        next_status,
                        next_review,
                        next_color,
                        ts,
                        pid,
                        uid,
                    ],
                )?;

                if let Some(prev_name) = renamed_from {
                    let summary_txt =
                        format!("Project \"{prev_name}\" renamed to \"{next_name}\"");
                    let structured = json!({
                        "aliases": [prev_name],
                        "canonicalName": next_name,
                        "kind": "project_rename",
                    });
                    insert_memory_fact_sync(
                        &tx,
                        NewMemoryFactParams {
                            user_id: &uid,
                            project_id: Some(&pid),
                            subtask_id: None,
                            fact_type: MemoryFactType::Terminology,
                            pattern_summary: &summary_txt,
                            structured_json: &structured,
                            weight: 1.0,
                            created_from: "review_rename",
                            ts: &ts,
                        },
                    )?;
                }

                let updated = fetch_project_summary_sync(&tx, &uid, &pid, &ts)?;
                tx.commit()?;
                Ok(updated)
            })
            .await?;

        self.emit_project_updated(user_id, Some(&summary.id)).await;
        Ok(summary)
    }

    pub async fn delete_project(&self, user_id: &str, project_id: &str) -> AppResult<()> {
        let uid = user_id.to_string();
        let pid = project_id.to_string();
        self.db_app(move |conn| {
            let deleted = conn.execute(
                "DELETE FROM projects WHERE id = ?1 AND user_id = ?2",
                params![pid, uid],
            )?;
            if deleted == 0 {
                return Err(AppError::NotFound("Project not found".to_string()));
            }
            Ok(())
        })
        .await?;

        self.emit_project_updated(user_id, None).await;
        Ok(())
    }

    pub async fn merge_projects(
        &self,
        user_id: &str,
        source_id: &str,
        target_id: &str,
    ) -> AppResult<ProjectSummaryDto> {
        if source_id.trim() == target_id.trim() {
            return Err(AppError::BadRequest(
                "Cannot merge a project into itself".to_string(),
            ));
        }
        let uid = user_id.to_string();
        let src_id = source_id.to_string();
        let tgt_id = target_id.to_string();
        let ts = current_ts();

        let summary = self
            .db_app(move |conn| {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

                let (src_name, src_desc, src_brief, src_last_act): (
                    String,
                    String,
                    String,
                    String,
                ) = tx
                    .query_row(
                        "SELECT name, description, living_brief, last_activity_at
                         FROM projects WHERE id = ?1 AND user_id = ?2",
                        params![src_id, uid],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                    )
                    .optional()?
                    .ok_or_else(|| AppError::NotFound("Source project not found".to_string()))?;

                let (tgt_name, tgt_desc, tgt_brief, tgt_last_act): (
                    String,
                    String,
                    String,
                    String,
                ) = tx
                    .query_row(
                        "SELECT name, description, living_brief, last_activity_at
                         FROM projects WHERE id = ?1 AND user_id = ?2",
                        params![tgt_id, uid],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                    )
                    .optional()?
                    .ok_or_else(|| AppError::NotFound("Target project not found".to_string()))?;

                // 1. Reassign subtasks first so colliding email links can safely carry source subtask_id.
                tx.execute(
                    "UPDATE project_subtasks SET project_id = ?1, updated_at = ?2
                     WHERE user_id = ?3 AND project_id = ?4",
                    params![tgt_id, ts, uid, src_id],
                )?;

                // 2. Deduplicate colliding project_email_links (preserving 'approved' over 'needs_review').
                #[allow(clippy::type_complexity)]
                let collisions: Vec<(
                    String,
                    Option<String>,
                    String,
                    String,
                    f64,
                    String,
                    String,
                    Option<String>,
                    String,
                    String,
                    f64,
                    String,
                )> = {
                    let mut stmt = tx.prepare(
                        "SELECT src.id, src.subtask_id, src.link_source, src.review_status,
                                src.confidence, src.rationale,
                                tgt.id, tgt.subtask_id, tgt.link_source, tgt.review_status,
                                tgt.confidence, tgt.rationale
                         FROM project_email_links src
                         JOIN project_email_links tgt
                           ON tgt.user_id = src.user_id
                          AND tgt.project_id = ?1
                          AND tgt.email_id = src.email_id
                         WHERE src.user_id = ?2 AND src.project_id = ?3",
                    )?;
                    let rows = stmt.query_map(params![tgt_id, uid, src_id], |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                            r.get(6)?,
                            r.get(7)?,
                            r.get(8)?,
                            r.get(9)?,
                            r.get(10)?,
                            r.get(11)?,
                        ))
                    })?;
                    let mut out = Vec::new();
                    for row in rows {
                        out.push(row?);
                    }
                    out
                };

                for (
                    src_link_id,
                    src_sub_id,
                    src_link_src,
                    src_rev,
                    src_conf,
                    src_rat,
                    tgt_link_id,
                    tgt_sub_id,
                    tgt_link_src,
                    tgt_rev,
                    tgt_conf,
                    tgt_rat,
                ) in collisions
                {
                    let merged_rev = if src_rev == "approved" || tgt_rev == "approved" {
                        "approved"
                    } else if src_rev == "needs_review" || tgt_rev == "needs_review" {
                        "needs_review"
                    } else {
                        "rejected"
                    };
                    let merged_sub = if src_rev == "approved" && tgt_rev != "approved" {
                        src_sub_id.or(tgt_sub_id)
                    } else {
                        tgt_sub_id.or(src_sub_id)
                    };
                    let merged_src = if src_link_src == "user" || tgt_link_src == "user" {
                        "user"
                    } else {
                        tgt_link_src.as_str()
                    };
                    let merged_conf = src_conf.max(tgt_conf);
                    let merged_rat = if tgt_rat.trim().is_empty() {
                        src_rat
                    } else {
                        tgt_rat
                    };

                    tx.execute(
                        "UPDATE project_email_links
                         SET subtask_id = ?1, link_source = ?2, review_status = ?3,
                             confidence = ?4, rationale = ?5, updated_at = ?6
                         WHERE id = ?7 AND user_id = ?8",
                        params![
                            merged_sub,
                            merged_src,
                            merged_rev,
                            merged_conf,
                            merged_rat,
                            ts,
                            tgt_link_id,
                            uid,
                        ],
                    )?;
                    tx.execute(
                        "DELETE FROM project_email_links WHERE id = ?1 AND user_id = ?2",
                        params![src_link_id, uid],
                    )?;
                }

                tx.execute(
                    "UPDATE project_email_links SET project_id = ?1, updated_at = ?2
                     WHERE user_id = ?3 AND project_id = ?4",
                    params![tgt_id, ts, uid, src_id],
                )?;

                // 3. Deduplicate colliding project_stakeholders (case-insensitive on email_address).
                struct StRow {
                    id: String,
                    email_address: String,
                    display_name: String,
                    organization: String,
                    role_label: String,
                    notes: String,
                    reference_thread_id: Option<String>,
                    source: String,
                    review_status: String,
                    confidence: f64,
                    last_seen_at: String,
                }
                let load_stakeholders = |proj_id: &str| -> AppResult<Vec<StRow>> {
                    let mut stmt = tx.prepare(
                        "SELECT id, email_address, display_name, organization, role_label, notes,
                                reference_thread_id, source, review_status, confidence, last_seen_at
                         FROM project_stakeholders
                         WHERE user_id = ?1 AND project_id = ?2
                         ORDER BY created_at ASC",
                    )?;
                    let rows = stmt.query_map(params![uid, proj_id], |r| {
                        Ok(StRow {
                            id: r.get(0)?,
                            email_address: r.get(1)?,
                            display_name: r.get(2)?,
                            organization: r.get(3)?,
                            role_label: r.get(4)?,
                            notes: r.get(5)?,
                            reference_thread_id: r.get(6)?,
                            source: r.get(7)?,
                            review_status: r.get(8)?,
                            confidence: r.get(9)?,
                            last_seen_at: r.get(10)?,
                        })
                    })?;
                    let mut out = Vec::new();
                    for row in rows {
                        out.push(row?);
                    }
                    Ok(out)
                };

                let tgt_stakeholders = load_stakeholders(&tgt_id)?;
                let src_stakeholders = load_stakeholders(&src_id)?;
                let mut tgt_by_email: HashMap<String, StRow> = HashMap::new();
                for row in tgt_stakeholders {
                    let norm = row.email_address.trim().to_ascii_lowercase();
                    tgt_by_email.insert(norm, row);
                }

                for src in src_stakeholders {
                    let norm = src.email_address.trim().to_ascii_lowercase();
                    if let Some(tgt) = tgt_by_email.get_mut(&norm) {
                        let prefer_src =
                            src.review_status == "approved" && tgt.review_status != "approved";
                        let merged_rev =
                            if src.review_status == "approved" || tgt.review_status == "approved" {
                                "approved"
                            } else {
                                "needs_review"
                            };
                        let merged_source = if src.source == "user" || tgt.source == "user" {
                            "user"
                        } else {
                            "ai"
                        };
                        let pick_text = |t: &str, s: &str| -> String {
                            if (prefer_src && !s.trim().is_empty()) || t.trim().is_empty() {
                                s.to_string()
                            } else {
                                t.to_string()
                            }
                        };
                        let next_display = pick_text(&tgt.display_name, &src.display_name);
                        let next_org = pick_text(&tgt.organization, &src.organization);
                        let next_role = pick_text(&tgt.role_label, &src.role_label);
                        let next_notes = pick_text(&tgt.notes, &src.notes);
                        let next_thread = if prefer_src {
                            src.reference_thread_id
                                .clone()
                                .or_else(|| tgt.reference_thread_id.clone())
                        } else {
                            tgt.reference_thread_id
                                .clone()
                                .or_else(|| src.reference_thread_id.clone())
                        };
                        let next_conf = src.confidence.max(tgt.confidence);
                        let next_seen = if src.last_seen_at > tgt.last_seen_at {
                            src.last_seen_at.clone()
                        } else {
                            tgt.last_seen_at.clone()
                        };

                        tx.execute(
                            "UPDATE project_stakeholders
                             SET display_name = ?1, organization = ?2, role_label = ?3,
                                 notes = ?4, reference_thread_id = ?5, source = ?6,
                                 review_status = ?7, confidence = ?8, last_seen_at = ?9,
                                 updated_at = ?10
                             WHERE id = ?11 AND user_id = ?12",
                            params![
                                next_display,
                                next_org,
                                next_role,
                                next_notes,
                                next_thread,
                                merged_source,
                                merged_rev,
                                next_conf,
                                next_seen,
                                ts,
                                tgt.id,
                                uid,
                            ],
                        )?;
                        tx.execute(
                            "DELETE FROM project_stakeholders WHERE id = ?1 AND user_id = ?2",
                            params![src.id, uid],
                        )?;

                        tgt.display_name = next_display;
                        tgt.organization = next_org;
                        tgt.role_label = next_role;
                        tgt.notes = next_notes;
                        tgt.reference_thread_id = next_thread;
                        tgt.source = merged_source.to_string();
                        tgt.review_status = merged_rev.to_string();
                        tgt.confidence = next_conf;
                        tgt.last_seen_at = next_seen;
                    } else {
                        tx.execute(
                            "UPDATE project_stakeholders
                             SET project_id = ?1, email_address = ?2, updated_at = ?3
                             WHERE id = ?4 AND user_id = ?5",
                            params![tgt_id, norm, ts, src.id, uid],
                        )?;
                        tgt_by_email.insert(
                            norm.clone(),
                            StRow {
                                email_address: norm,
                                ..src
                            },
                        );
                    }
                }

                // 4. Reassign memory facts, skills, proposals, and chat sessions.
                tx.execute(
                    "UPDATE project_memory_facts SET project_id = ?1, updated_at = ?2
                     WHERE user_id = ?3 AND project_id = ?4",
                    params![tgt_id, ts, uid, src_id],
                )?;
                tx.execute(
                    "UPDATE project_skills SET project_id = ?1, updated_at = ?2
                     WHERE user_id = ?3 AND project_id = ?4",
                    params![tgt_id, ts, uid, src_id],
                )?;
                tx.execute(
                    "UPDATE project_proposals SET project_id = ?1, updated_at = ?2
                     WHERE user_id = ?3 AND project_id = ?4",
                    params![tgt_id, ts, uid, src_id],
                )?;
                tx.execute(
                    "UPDATE chat_sessions SET project_scope_id = ?1, updated_at = ?2
                     WHERE user_id = ?3 AND project_scope_id = ?4",
                    params![tgt_id, ts, uid, src_id],
                )?;

                // 5. Record terminology alias memory fact on target.
                let summary_txt = format!("Project \"{src_name}\" merged into \"{tgt_name}\"");
                let structured = json!({
                    "aliases": [src_name],
                    "canonicalName": tgt_name,
                    "mergedFromProjectId": src_id,
                    "kind": "project_merge",
                });
                insert_memory_fact_sync(
                    &tx,
                    NewMemoryFactParams {
                        user_id: &uid,
                        project_id: Some(&tgt_id),
                        subtask_id: None,
                        fact_type: MemoryFactType::Terminology,
                        pattern_summary: &summary_txt,
                        structured_json: &structured,
                        weight: 1.0,
                        created_from: "review_merge",
                        ts: &ts,
                    },
                )?;

                // 6. Update target metadata & delete source project.
                let next_desc = if tgt_desc.trim().is_empty() {
                    src_desc
                } else {
                    tgt_desc
                };
                let next_brief = if tgt_brief.trim().is_empty() {
                    src_brief
                } else {
                    tgt_brief
                };
                let next_act = tgt_last_act.max(src_last_act).max(ts.clone());
                tx.execute(
                    "UPDATE projects
                     SET description = ?1, living_brief = ?2,
                         last_activity_at = ?3, updated_at = ?4
                     WHERE id = ?5 AND user_id = ?6",
                    params![next_desc, next_brief, next_act, ts, tgt_id, uid],
                )?;
                tx.execute(
                    "DELETE FROM projects WHERE id = ?1 AND user_id = ?2",
                    params![src_id, uid],
                )?;

                let merged = fetch_project_summary_sync(&tx, &uid, &tgt_id, &ts)?;
                tx.commit()?;
                Ok(merged)
            })
            .await?;

        self.emit_project_updated(user_id, Some(&summary.id)).await;
        Ok(summary)
    }

    pub async fn create_subtask(
        &self,
        user_id: &str,
        project_id: &str,
        req: CreateSubtaskRequest,
    ) -> AppResult<ProjectSubtaskDto> {
        let title = req.title.trim().to_string();
        if title.is_empty() || title.len() > 256 {
            return Err(AppError::BadRequest(
                "Subtask title must be between 1 and 256 characters".to_string(),
            ));
        }
        let kind = req.kind.unwrap_or(SubtaskKind::Deliverable);
        let status = req.status.unwrap_or(SubtaskStatus::Active);
        let priority = req.priority.unwrap_or(Priority::Medium);
        let deadline_at = req
            .deadline_at
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let living_summary = req.living_summary.unwrap_or_default().trim().to_string();
        let next_step = req.next_step.unwrap_or_default().trim().to_string();

        let uid = user_id.to_string();
        let pid = project_id.to_string();
        let sid = Uuid::new_v4().to_string();
        let ts = current_ts();
        let completed_at = if status == SubtaskStatus::Done {
            Some(ts.clone())
        } else {
            None
        };

        let dto = self
            .db_app(move |conn| {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                ensure_project_owned(&tx, &uid, &pid)?;

                let sort_order = match req.sort_order {
                    Some(o) => o,
                    None => {
                        let max_ord: i32 = tx.query_row(
                            "SELECT COALESCE(MAX(sort_order), -1) FROM project_subtasks
                             WHERE project_id = ?1 AND user_id = ?2",
                            params![pid, uid],
                            |r| r.get(0),
                        )?;
                        max_ord.saturating_add(1)
                    }
                };

                tx.execute(
                    "INSERT INTO project_subtasks (
                        id, project_id, user_id, title, kind, status, review_status, priority,
                        deadline_at, living_summary, next_step, confidence, ai_rationale,
                        sort_order, created_by, last_activity_at, completed_at, created_at, updated_at
                     ) VALUES (
                        ?1, ?2, ?3, ?4, ?5, ?6, 'approved', ?7,
                        ?8, ?9, ?10, 1.0, '',
                        ?11, 'user', ?12, ?13, ?12, ?12
                     )",
                    params![
                        sid,
                        pid,
                        uid,
                        title,
                        kind.as_str(),
                        status.as_str(),
                        priority.as_str(),
                        deadline_at,
                        living_summary,
                        next_step,
                        sort_order,
                        ts,
                        completed_at,
                    ],
                )?;
                tx.execute(
                    "UPDATE projects SET last_activity_at = ?1, updated_at = ?1
                     WHERE id = ?2 AND user_id = ?3",
                    params![ts, pid, uid],
                )?;
                let sub = fetch_subtask_by_id_sync(&tx, &uid, &pid, &sid)?;
                tx.commit()?;
                Ok(sub)
            })
            .await?;

        self.emit_project_updated(user_id, Some(project_id)).await;
        Ok(dto)
    }

    pub async fn update_subtask(
        &self,
        user_id: &str,
        project_id: &str,
        subtask_id: &str,
        req: UpdateSubtaskRequest,
    ) -> AppResult<ProjectSubtaskDto> {
        let uid = user_id.to_string();
        let pid = project_id.to_string();
        let sid = subtask_id.to_string();
        let ts = current_ts();

        let dto = self
            .db_app(move |conn| {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                #[allow(clippy::type_complexity)]
                let (
                    old_title,
                    old_kind,
                    old_status,
                    old_review,
                    old_prio,
                    old_deadline,
                    old_summary,
                    old_next,
                    old_sort,
                    old_completed,
                ): (
                    String,
                    String,
                    String,
                    String,
                    String,
                    Option<String>,
                    String,
                    String,
                    i32,
                    Option<String>,
                ) = tx
                    .query_row(
                        "SELECT title, kind, status, review_status, priority,
                                deadline_at, living_summary, next_step, sort_order, completed_at
                         FROM project_subtasks
                         WHERE id = ?1 AND project_id = ?2 AND user_id = ?3",
                        params![sid, pid, uid],
                        |r| {
                            Ok((
                                r.get(0)?,
                                r.get(1)?,
                                r.get(2)?,
                                r.get(3)?,
                                r.get(4)?,
                                r.get(5)?,
                                r.get(6)?,
                                r.get(7)?,
                                r.get(8)?,
                                r.get(9)?,
                            ))
                        },
                    )
                    .optional()?
                    .ok_or_else(|| AppError::NotFound("Subtask not found".to_string()))?;

                let mut renamed_from: Option<String> = None;
                let next_title = match req.title {
                    Some(raw) => {
                        let trimmed = raw.trim().to_string();
                        if trimmed.is_empty() || trimmed.len() > 256 {
                            return Err(AppError::BadRequest(
                                "Subtask title must be between 1 and 256 characters".to_string(),
                            ));
                        }
                        if trimmed != old_title {
                            renamed_from = Some(old_title.clone());
                        }
                        trimmed
                    }
                    None => old_title,
                };
                let next_kind = req
                    .kind
                    .map(|k| k.as_str().to_string())
                    .unwrap_or(old_kind);
                let next_status = match req.status {
                    Some(st) => st.as_str().to_string(),
                    None if renamed_from.is_some() && old_status == "suggested" => {
                        SubtaskStatus::Active.as_str().to_string()
                    }
                    None => old_status,
                };
                let next_review = if renamed_from.is_some() {
                    "approved".to_string()
                } else {
                    old_review
                };
                let next_prio = req
                    .priority
                    .map(|p| p.as_str().to_string())
                    .unwrap_or(old_prio);
                let next_deadline = match req.deadline_at {
                    None => old_deadline,
                    Some(None) => None,
                    Some(Some(d)) => {
                        let trimmed = d.trim().to_string();
                        if trimmed.is_empty() {
                            None
                        } else {
                            Some(trimmed)
                        }
                    }
                };
                let next_summary = req
                    .living_summary
                    .map(|s| s.trim().to_string())
                    .unwrap_or(old_summary);
                let next_step = req
                    .next_step
                    .map(|s| s.trim().to_string())
                    .unwrap_or(old_next);
                let next_sort = req.sort_order.unwrap_or(old_sort);
                let next_completed = if next_status == "done" {
                    Some(old_completed.unwrap_or_else(|| ts.clone()))
                } else {
                    None
                };

                tx.execute(
                    "UPDATE project_subtasks
                     SET title = ?1, kind = ?2, status = ?3, review_status = ?4,
                         priority = ?5, deadline_at = ?6, living_summary = ?7,
                         next_step = ?8, sort_order = ?9, completed_at = ?10,
                         last_activity_at = ?11, updated_at = ?11
                     WHERE id = ?12 AND project_id = ?13 AND user_id = ?14",
                    params![
                        next_title,
                        next_kind,
                        next_status,
                        next_review,
                        next_prio,
                        next_deadline,
                        next_summary,
                        next_step,
                        next_sort,
                        next_completed,
                        ts,
                        sid,
                        pid,
                        uid,
                    ],
                )?;

                if let Some(prev_title) = renamed_from {
                    let summary_txt =
                        format!("Subtask \"{prev_title}\" renamed to \"{next_title}\"");
                    let structured = json!({
                        "aliases": [prev_title],
                        "canonicalTitle": next_title,
                        "subtaskId": sid,
                        "kind": "subtask_rename",
                    });
                    insert_memory_fact_sync(
                        &tx,
                        NewMemoryFactParams {
                            user_id: &uid,
                            project_id: Some(&pid),
                            subtask_id: Some(&sid),
                            fact_type: MemoryFactType::Terminology,
                            pattern_summary: &summary_txt,
                            structured_json: &structured,
                            weight: 1.0,
                            created_from: "review_rename",
                            ts: &ts,
                        },
                    )?;
                }

                tx.execute(
                    "UPDATE projects SET last_activity_at = ?1, updated_at = ?1
                     WHERE id = ?2 AND user_id = ?3",
                    params![ts, pid, uid],
                )?;

                let sub = fetch_subtask_by_id_sync(&tx, &uid, &pid, &sid)?;
                tx.commit()?;
                Ok(sub)
            })
            .await?;

        self.emit_project_updated(user_id, Some(project_id)).await;
        Ok(dto)
    }

    pub async fn complete_subtask(
        &self,
        user_id: &str,
        project_id: &str,
        subtask_id: &str,
        complete_linked_actions: bool,
    ) -> AppResult<ProjectSubtaskDto> {
        let uid = user_id.to_string();
        let pid = project_id.to_string();
        let sid = subtask_id.to_string();
        let ts = current_ts();

        let dto = self
            .db_app(move |conn| {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let kind_s: String = tx
                    .query_row(
                        "SELECT kind FROM project_subtasks
                         WHERE id = ?1 AND project_id = ?2 AND user_id = ?3",
                        params![sid, pid, uid],
                        |r| r.get(0),
                    )
                    .optional()?
                    .ok_or_else(|| AppError::NotFound("Subtask not found".to_string()))?;

                let kind = SubtaskKind::from_str(&kind_s)
                    .map_err(|e| AppError::Internal(format!("Invalid subtask kind: {e}")))?;

                match kind {
                    SubtaskKind::Deliverable => {
                        tx.execute(
                            "UPDATE project_subtasks
                             SET status = 'done',
                                 completed_at = COALESCE(completed_at, ?1),
                                 last_activity_at = ?1,
                                 updated_at = ?1
                             WHERE id = ?2 AND project_id = ?3 AND user_id = ?4",
                            params![ts, sid, pid, uid],
                        )?;
                    }
                    SubtaskKind::Workstream => {
                        tx.execute(
                            "UPDATE project_subtasks
                             SET status = 'active',
                                 completed_at = NULL,
                                 last_activity_at = ?1,
                                 updated_at = ?1
                             WHERE id = ?2 AND project_id = ?3 AND user_id = ?4",
                            params![ts, sid, pid, uid],
                        )?;
                    }
                }

                if complete_linked_actions {
                    tx.execute(
                        "UPDATE action_items
                         SET status = 'done',
                             snooze_until = NULL,
                             completed_at = COALESCE(completed_at, ?1),
                             updated_at = ?1
                         WHERE user_id = ?2
                           AND source_type = 'email'
                           AND status != 'done'
                           AND source_id IN (
                               SELECT email_id
                               FROM project_email_links
                               WHERE user_id = ?2
                                 AND project_id = ?3
                                 AND subtask_id = ?4
                                 AND review_status != 'rejected'
                           )",
                        params![ts, uid, pid, sid],
                    )?;
                }

                tx.execute(
                    "UPDATE projects SET last_activity_at = ?1, updated_at = ?1
                     WHERE id = ?2 AND user_id = ?3",
                    params![ts, pid, uid],
                )?;

                let sub = fetch_subtask_by_id_sync(&tx, &uid, &pid, &sid)?;
                tx.commit()?;
                Ok(sub)
            })
            .await?;

        self.emit_project_updated(user_id, Some(project_id)).await;
        Ok(dto)
    }

    pub async fn merge_subtasks(
        &self,
        user_id: &str,
        project_id: &str,
        source_subtask_id: &str,
        target_subtask_id: &str,
    ) -> AppResult<ProjectSubtaskDto> {
        if source_subtask_id.trim() == target_subtask_id.trim() {
            return Err(AppError::BadRequest(
                "Cannot merge a subtask into itself".to_string(),
            ));
        }

        let uid = user_id.to_string();
        let pid = project_id.to_string();
        let src_sid = source_subtask_id.to_string();
        let tgt_sid = target_subtask_id.to_string();
        let ts = current_ts();

        let dto = self
            .db_app(move |conn| {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                ensure_project_owned(&tx, &uid, &pid)?;

                let (src_title, src_summary, src_next, src_last_act): (
                    String,
                    String,
                    String,
                    String,
                ) = tx
                    .query_row(
                        "SELECT title, living_summary, next_step, last_activity_at
                         FROM project_subtasks
                         WHERE id = ?1 AND project_id = ?2 AND user_id = ?3",
                        params![src_sid, pid, uid],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                    )
                    .optional()?
                    .ok_or_else(|| AppError::NotFound("Source subtask not found".to_string()))?;

                let (tgt_title, tgt_summary, tgt_next, tgt_last_act): (
                    String,
                    String,
                    String,
                    String,
                ) = tx
                    .query_row(
                        "SELECT title, living_summary, next_step, last_activity_at
                         FROM project_subtasks
                         WHERE id = ?1 AND project_id = ?2 AND user_id = ?3",
                        params![tgt_sid, pid, uid],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                    )
                    .optional()?
                    .ok_or_else(|| AppError::NotFound("Target subtask not found".to_string()))?;

                tx.execute(
                    "UPDATE project_email_links SET subtask_id = ?1, updated_at = ?2
                     WHERE user_id = ?3 AND project_id = ?4 AND subtask_id = ?5",
                    params![tgt_sid, ts, uid, pid, src_sid],
                )?;
                tx.execute(
                    "UPDATE project_memory_facts SET subtask_id = ?1, updated_at = ?2
                     WHERE user_id = ?3 AND project_id = ?4 AND subtask_id = ?5",
                    params![tgt_sid, ts, uid, pid, src_sid],
                )?;
                tx.execute(
                    "UPDATE project_proposals SET subtask_id = ?1, updated_at = ?2
                     WHERE user_id = ?3 AND project_id = ?4 AND subtask_id = ?5",
                    params![tgt_sid, ts, uid, pid, src_sid],
                )?;

                let summary_txt =
                    format!("Subtask \"{src_title}\" merged into \"{tgt_title}\"");
                let structured = json!({
                    "aliases": [src_title],
                    "canonicalTitle": tgt_title,
                    "mergedFromSubtaskId": src_sid,
                    "targetSubtaskId": tgt_sid,
                    "kind": "subtask_merge",
                });
                insert_memory_fact_sync(
                    &tx,
                    NewMemoryFactParams {
                        user_id: &uid,
                        project_id: Some(&pid),
                        subtask_id: Some(&tgt_sid),
                        fact_type: MemoryFactType::Terminology,
                        pattern_summary: &summary_txt,
                        structured_json: &structured,
                        weight: 1.0,
                        created_from: "review_merge",
                        ts: &ts,
                    },
                )?;

                let next_summary = if tgt_summary.trim().is_empty() {
                    src_summary
                } else {
                    tgt_summary
                };
                let next_step = if tgt_next.trim().is_empty() {
                    src_next
                } else {
                    tgt_next
                };
                let next_act = tgt_last_act.max(src_last_act).max(ts.clone());

                tx.execute(
                    "UPDATE project_subtasks
                     SET living_summary = ?1, next_step = ?2,
                         last_activity_at = ?3, updated_at = ?4
                     WHERE id = ?5 AND project_id = ?6 AND user_id = ?7",
                    params![next_summary, next_step, next_act, ts, tgt_sid, pid, uid],
                )?;
                tx.execute(
                    "DELETE FROM project_subtasks WHERE id = ?1 AND project_id = ?2 AND user_id = ?3",
                    params![src_sid, pid, uid],
                )?;
                tx.execute(
                    "UPDATE projects SET last_activity_at = ?1, updated_at = ?1
                     WHERE id = ?2 AND user_id = ?3",
                    params![ts, pid, uid],
                )?;

                let sub = fetch_subtask_by_id_sync(&tx, &uid, &pid, &tgt_sid)?;
                tx.commit()?;
                Ok(sub)
            })
            .await?;

        self.emit_project_updated(user_id, Some(project_id)).await;
        Ok(dto)
    }

    pub async fn delete_subtask(
        &self,
        user_id: &str,
        project_id: &str,
        subtask_id: &str,
    ) -> AppResult<()> {
        let uid = user_id.to_string();
        let pid = project_id.to_string();
        let sid = subtask_id.to_string();
        self.db_app(move |conn| {
            let deleted = conn.execute(
                "DELETE FROM project_subtasks
                 WHERE id = ?1 AND project_id = ?2 AND user_id = ?3",
                params![sid, pid, uid],
            )?;
            if deleted == 0 {
                return Err(AppError::NotFound("Subtask not found".to_string()));
            }
            Ok(())
        })
        .await?;

        self.emit_project_updated(user_id, Some(project_id)).await;
        Ok(())
    }

    pub async fn link_email_manual(
        &self,
        user_id: &str,
        project_id: &str,
        req: ManualLinkEmailRequest,
    ) -> AppResult<ProjectLinkedEmailDto> {
        let uid = user_id.to_string();
        let pid = project_id.to_string();
        let email_id = req.email_id.trim().to_string();
        if email_id.is_empty() {
            return Err(AppError::BadRequest("emailId is required".to_string()));
        }
        let subtask_id = req
            .subtask_id
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let ts = current_ts();

        let dto = self
            .db_app(move |conn| {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                ensure_project_owned(&tx, &uid, &pid)?;

                let (thread_id, is_trashed): (String, i64) = tx
                    .query_row(
                        "SELECT thread_id, is_trashed FROM emails WHERE id = ?1 AND user_id = ?2",
                        params![email_id, uid],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()?
                    .ok_or_else(|| AppError::NotFound("Email not found".to_string()))?;

                if is_trashed != 0 {
                    return Err(AppError::BadRequest(
                        "Cannot link a trashed email to a project".to_string(),
                    ));
                }

                if let Some(ref sid) = subtask_id {
                    let exists: bool = tx
                        .query_row(
                            "SELECT 1 FROM project_subtasks
                             WHERE id = ?1 AND project_id = ?2 AND user_id = ?3",
                            params![sid, pid, uid],
                            |_| Ok(true),
                        )
                        .optional()?
                        .unwrap_or(false);
                    if !exists {
                        return Err(AppError::NotFound("Subtask not found".to_string()));
                    }
                }

                let link_id = Uuid::new_v4().to_string();
                tx.execute(
                    "INSERT INTO project_email_links (
                        id, user_id, project_id, subtask_id, email_id, thread_id,
                        link_source, review_status, confidence, rationale, created_at, updated_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'user', 'approved', 1.0, '', ?7, ?7)
                     ON CONFLICT(user_id, project_id, email_id) DO UPDATE SET
                        subtask_id = excluded.subtask_id,
                        link_source = 'user',
                        review_status = 'approved',
                        confidence = 1.0,
                        updated_at = excluded.updated_at",
                    params![link_id, uid, pid, subtask_id, email_id, thread_id, ts],
                )?;

                tx.execute(
                    "UPDATE projects SET last_activity_at = ?1, updated_at = ?1
                     WHERE id = ?2 AND user_id = ?3",
                    params![ts, pid, uid],
                )?;
                if let Some(ref sid) = subtask_id {
                    tx.execute(
                        "UPDATE project_subtasks SET last_activity_at = ?1, updated_at = ?1
                         WHERE id = ?2 AND project_id = ?3 AND user_id = ?4",
                        params![ts, sid, pid, uid],
                    )?;
                }

                let linked = fetch_linked_email_by_id_sync(&tx, &uid, &pid, &email_id)?;
                tx.commit()?;
                Ok(linked)
            })
            .await?;

        self.emit_project_updated(user_id, Some(project_id)).await;
        Ok(dto)
    }

    pub async fn upsert_stakeholder(
        &self,
        user_id: &str,
        project_id: &str,
        req: UpsertStakeholderRequest,
    ) -> AppResult<ProjectStakeholderDto> {
        let email = normalize_email_address(&req.email_address)?;
        let uid = user_id.to_string();
        let pid = project_id.to_string();
        let ts = current_ts();

        let dto = self
            .db_app(move |conn| {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                ensure_project_owned(&tx, &uid, &pid)?;

                if let Some(Some(ref tid)) = req.reference_thread_id {
                    let trimmed_tid = tid.trim();
                    if !trimmed_tid.is_empty() {
                        let exists: bool = tx
                            .query_row(
                                "SELECT 1 FROM email_threads WHERE id = ?1 AND user_id = ?2",
                                params![trimmed_tid, uid],
                                |_| Ok(true),
                            )
                            .optional()?
                            .unwrap_or(false);
                        if !exists {
                            return Err(AppError::NotFound(
                                "Reference thread not found".to_string(),
                            ));
                        }
                    }
                }

                #[allow(clippy::type_complexity)]
                let existing: Option<(
                    String,
                    String,
                    String,
                    String,
                    String,
                    Option<String>,
                    String,
                )> = tx
                    .query_row(
                        "SELECT id, display_name, organization, role_label, notes,
                                reference_thread_id, review_status
                         FROM project_stakeholders
                         WHERE user_id = ?1 AND project_id = ?2 AND lower(trim(email_address)) = ?3",
                        params![uid, pid, email],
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

                let review_status = match req.approve {
                    Some(true) | None => "approved",
                    Some(false) => "needs_review",
                };

                let st_id = if let Some((
                    id,
                    old_display,
                    old_org,
                    old_role,
                    old_notes,
                    old_thread,
                    _old_rev,
                )) = existing
                {
                    let display_name = req
                        .display_name
                        .map(|s| s.trim().to_string())
                        .unwrap_or(old_display);
                    let organization = req
                        .organization
                        .map(|s| s.trim().to_string())
                        .unwrap_or(old_org);
                    let role_label = req
                        .role_label
                        .map(|s| s.trim().to_string())
                        .unwrap_or(old_role);
                    let notes = req.notes.map(|s| s.trim().to_string()).unwrap_or(old_notes);
                    let reference_thread_id = match req.reference_thread_id {
                        None => old_thread,
                        Some(None) => None,
                        Some(Some(tid)) => {
                            let t = tid.trim().to_string();
                            if t.is_empty() {
                                None
                            } else {
                                Some(t)
                            }
                        }
                    };
                    tx.execute(
                        "UPDATE project_stakeholders
                         SET email_address = ?1, display_name = ?2, organization = ?3,
                             role_label = ?4, notes = ?5, reference_thread_id = ?6,
                             source = 'user', review_status = ?7, confidence = 1.0,
                             last_seen_at = ?8, updated_at = ?8
                         WHERE id = ?9 AND user_id = ?10",
                        params![
                            email,
                            display_name,
                            organization,
                            role_label,
                            notes,
                            reference_thread_id,
                            review_status,
                            ts,
                            id,
                            uid,
                        ],
                    )?;
                    id
                } else {
                    let id = Uuid::new_v4().to_string();
                    let display_name = req.display_name.unwrap_or_default().trim().to_string();
                    let organization = req.organization.unwrap_or_default().trim().to_string();
                    let role_label = req.role_label.unwrap_or_default().trim().to_string();
                    let notes = req.notes.unwrap_or_default().trim().to_string();
                    let reference_thread_id = req
                        .reference_thread_id
                        .flatten()
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty());

                    tx.execute(
                        "INSERT INTO project_stakeholders (
                            id, user_id, project_id, email_address, display_name,
                            organization, role_label, notes, reference_thread_id,
                            source, review_status, confidence, last_seen_at, created_at, updated_at
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'user', ?10, 1.0, ?11, ?11, ?11)",
                        params![
                            id,
                            uid,
                            pid,
                            email,
                            display_name,
                            organization,
                            role_label,
                            notes,
                            reference_thread_id,
                            review_status,
                            ts,
                        ],
                    )?;
                    id
                };

                let out = fetch_stakeholder_by_id_sync(&tx, &uid, &st_id)?;
                tx.commit()?;
                Ok(out)
            })
            .await?;

        self.emit_project_updated(user_id, Some(project_id)).await;
        Ok(dto)
    }

    pub async fn update_stakeholder(
        &self,
        user_id: &str,
        stakeholder_id: &str,
        req: UpsertStakeholderRequest,
    ) -> AppResult<ProjectStakeholderDto> {
        let next_email_opt = if req.email_address.trim().is_empty() {
            None
        } else {
            Some(normalize_email_address(&req.email_address)?)
        };

        let uid = user_id.to_string();
        let st_id = stakeholder_id.to_string();
        let ts = current_ts();

        let dto = self
            .db_app(move |conn| {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                #[allow(clippy::type_complexity)]
                let (
                    project_id,
                    old_email,
                    old_display,
                    old_org,
                    old_role,
                    old_notes,
                    old_thread,
                    old_rev,
                ): (
                    String,
                    String,
                    String,
                    String,
                    String,
                    String,
                    Option<String>,
                    String,
                ) = tx
                    .query_row(
                        "SELECT project_id, email_address, display_name, organization,
                                role_label, notes, reference_thread_id, review_status
                         FROM project_stakeholders
                         WHERE id = ?1 AND user_id = ?2",
                        params![st_id, uid],
                        |r| {
                            Ok((
                                r.get(0)?,
                                r.get(1)?,
                                r.get(2)?,
                                r.get(3)?,
                                r.get(4)?,
                                r.get(5)?,
                                r.get(6)?,
                                r.get(7)?,
                            ))
                        },
                    )
                    .optional()?
                    .ok_or_else(|| AppError::NotFound("Stakeholder not found".to_string()))?;

                let next_email = match next_email_opt {
                    Some(ref e) if e != &old_email => {
                        let conflict: bool = tx
                            .query_row(
                                "SELECT 1 FROM project_stakeholders
                                 WHERE user_id = ?1 AND project_id = ?2
                                   AND lower(trim(email_address)) = ?3 AND id != ?4",
                                params![uid, project_id, e, st_id],
                                |_| Ok(true),
                            )
                            .optional()?
                            .unwrap_or(false);
                        if conflict {
                            return Err(AppError::Conflict(format!(
                                "Stakeholder '{e}' already exists on this project"
                            )));
                        }
                        e.clone()
                    }
                    _ => old_email,
                };

                if let Some(Some(ref tid)) = req.reference_thread_id {
                    let trimmed_tid = tid.trim();
                    if !trimmed_tid.is_empty() {
                        let exists: bool = tx
                            .query_row(
                                "SELECT 1 FROM email_threads WHERE id = ?1 AND user_id = ?2",
                                params![trimmed_tid, uid],
                                |_| Ok(true),
                            )
                            .optional()?
                            .unwrap_or(false);
                        if !exists {
                            return Err(AppError::NotFound(
                                "Reference thread not found".to_string(),
                            ));
                        }
                    }
                }

                let next_display = req
                    .display_name
                    .map(|s| s.trim().to_string())
                    .unwrap_or(old_display);
                let next_org = req
                    .organization
                    .map(|s| s.trim().to_string())
                    .unwrap_or(old_org);
                let next_role = req
                    .role_label
                    .map(|s| s.trim().to_string())
                    .unwrap_or(old_role);
                let next_notes = req.notes.map(|s| s.trim().to_string()).unwrap_or(old_notes);
                let next_thread = match req.reference_thread_id {
                    None => old_thread,
                    Some(None) => None,
                    Some(Some(tid)) => {
                        let t = tid.trim().to_string();
                        if t.is_empty() {
                            None
                        } else {
                            Some(t)
                        }
                    }
                };
                let next_rev = match req.approve {
                    Some(true) => "approved".to_string(),
                    Some(false) => "needs_review".to_string(),
                    None => old_rev,
                };

                tx.execute(
                    "UPDATE project_stakeholders
                     SET email_address = ?1, display_name = ?2, organization = ?3,
                         role_label = ?4, notes = ?5, reference_thread_id = ?6,
                         review_status = ?7, updated_at = ?8
                     WHERE id = ?9 AND user_id = ?10",
                    params![
                        next_email,
                        next_display,
                        next_org,
                        next_role,
                        next_notes,
                        next_thread,
                        next_rev,
                        ts,
                        st_id,
                        uid,
                    ],
                )?;

                let out = fetch_stakeholder_by_id_sync(&tx, &uid, &st_id)?;
                tx.commit()?;
                Ok(out)
            })
            .await?;

        self.emit_project_updated(user_id, Some(&dto.project_id))
            .await;
        Ok(dto)
    }

    pub async fn delete_stakeholder(&self, user_id: &str, stakeholder_id: &str) -> AppResult<()> {
        let uid = user_id.to_string();
        let st_id = stakeholder_id.to_string();
        let project_id = self
            .db_app(move |conn| {
                let pid: Option<String> = conn
                    .query_row(
                        "SELECT project_id FROM project_stakeholders WHERE id = ?1 AND user_id = ?2",
                        params![st_id, uid],
                        |r| r.get(0),
                    )
                    .optional()?;
                let Some(pid) = pid else {
                    return Err(AppError::NotFound("Stakeholder not found".to_string()));
                };
                conn.execute(
                    "DELETE FROM project_stakeholders WHERE id = ?1 AND user_id = ?2",
                    params![st_id, uid],
                )?;
                Ok(pid)
            })
            .await?;

        self.emit_project_updated(user_id, Some(&project_id)).await;
        Ok(())
    }

    pub async fn create_memory_fact(
        &self,
        user_id: &str,
        project_id: Option<&str>,
        req: CreateMemoryFactRequest,
    ) -> AppResult<ProjectMemoryFactDto> {
        let summary = req.pattern_summary.trim().to_string();
        if summary.is_empty() || summary.len() > 2000 {
            return Err(AppError::BadRequest(
                "Memory fact patternSummary must be between 1 and 2000 characters".to_string(),
            ));
        }
        let weight = req.weight.unwrap_or(1.0);
        if !weight.is_finite() || weight < 0.0 {
            return Err(AppError::BadRequest(
                "Memory fact weight must be a non-negative finite number".to_string(),
            ));
        }
        let structured_json = req.structured_json.unwrap_or_else(|| json!({}));
        let pid_opt = project_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let sid_opt = req
            .subtask_id
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        if sid_opt.is_some() && pid_opt.is_none() {
            return Err(AppError::BadRequest(
                "subtaskId requires a projectId".to_string(),
            ));
        }

        let uid = user_id.to_string();
        let ts = current_ts();
        let fact_type = req.fact_type;
        let pid_for_evt = pid_opt.clone();

        let dto = self
            .db_app(move |conn| {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                if let Some(ref pid) = pid_opt {
                    ensure_project_owned(&tx, &uid, pid)?;
                    if let Some(ref sid) = sid_opt {
                        let exists: bool = tx
                            .query_row(
                                "SELECT 1 FROM project_subtasks
                                 WHERE id = ?1 AND project_id = ?2 AND user_id = ?3",
                                params![sid, pid, uid],
                                |_| Ok(true),
                            )
                            .optional()?
                            .unwrap_or(false);
                        if !exists {
                            return Err(AppError::NotFound("Subtask not found".to_string()));
                        }
                    }
                }
                let created = insert_memory_fact_sync(
                    &tx,
                    NewMemoryFactParams {
                        user_id: &uid,
                        project_id: pid_opt.as_deref(),
                        subtask_id: sid_opt.as_deref(),
                        fact_type,
                        pattern_summary: &summary,
                        structured_json: &structured_json,
                        weight,
                        created_from: "user_manual",
                        ts: &ts,
                    },
                )?;
                tx.commit()?;
                Ok(created)
            })
            .await?;

        self.emit_project_updated(user_id, pid_for_evt.as_deref())
            .await;
        Ok(dto)
    }

    pub async fn update_memory_fact(
        &self,
        user_id: &str,
        fact_id: &str,
        req: UpdateMemoryFactRequest,
    ) -> AppResult<ProjectMemoryFactDto> {
        let uid = user_id.to_string();
        let fid = fact_id.to_string();
        let ts = current_ts();

        let dto = self
            .db_app(move |conn| {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let existing = fetch_memory_fact_by_id_sync(&tx, &uid, &fid)?;

                let next_type = req.fact_type.unwrap_or(existing.fact_type);
                let next_summary = match req.pattern_summary {
                    Some(raw) => {
                        let s = raw.trim().to_string();
                        if s.is_empty() || s.len() > 2000 {
                            return Err(AppError::BadRequest(
                                "Memory fact patternSummary must be between 1 and 2000 characters"
                                    .to_string(),
                            ));
                        }
                        s
                    }
                    None => existing.pattern_summary,
                };
                let next_weight = match req.weight {
                    Some(w) => {
                        if !w.is_finite() || w < 0.0 {
                            return Err(AppError::BadRequest(
                                "Memory fact weight must be a non-negative finite number"
                                    .to_string(),
                            ));
                        }
                        w
                    }
                    None => existing.weight,
                };
                let next_json = req.structured_json.unwrap_or(existing.structured_json);
                let next_json_str = serde_json::to_string(&next_json)
                    .map_err(|e| AppError::Internal(e.to_string()))?;
                let next_active = req.is_active.unwrap_or(existing.is_active);

                tx.execute(
                    "UPDATE project_memory_facts
                     SET fact_type = ?1, pattern_summary = ?2, structured_json = ?3,
                         weight = ?4, is_active = ?5, updated_at = ?6
                     WHERE id = ?7 AND user_id = ?8",
                    params![
                        next_type.as_str(),
                        next_summary,
                        next_json_str,
                        next_weight,
                        if next_active { 1_i64 } else { 0_i64 },
                        ts,
                        fid,
                        uid,
                    ],
                )?;

                let updated = fetch_memory_fact_by_id_sync(&tx, &uid, &fid)?;
                tx.commit()?;
                Ok(updated)
            })
            .await?;

        self.emit_project_updated(user_id, dto.project_id.as_deref())
            .await;
        Ok(dto)
    }

    pub async fn delete_memory_fact(&self, user_id: &str, fact_id: &str) -> AppResult<()> {
        let uid = user_id.to_string();
        let fid = fact_id.to_string();
        let project_id: Option<String> = self
            .db_app(move |conn| {
                let pid: Option<Option<String>> = conn
                    .query_row(
                        "SELECT project_id FROM project_memory_facts WHERE id = ?1 AND user_id = ?2",
                        params![fid, uid],
                        |r| r.get(0),
                    )
                    .optional()?;
                let Some(pid) = pid else {
                    return Err(AppError::NotFound("Memory fact not found".to_string()));
                };
                conn.execute(
                    "DELETE FROM project_memory_facts WHERE id = ?1 AND user_id = ?2",
                    params![fid, uid],
                )?;
                Ok(pid)
            })
            .await?;

        self.emit_project_updated(user_id, project_id.as_deref())
            .await;
        Ok(())
    }

    pub async fn count_needs_review(&self, user_id: &str) -> AppResult<i64> {
        let uid = user_id.to_string();
        self.db_app(move |conn| Ok(count_needs_review_sync(conn, &uid)?))
            .await
    }
}
