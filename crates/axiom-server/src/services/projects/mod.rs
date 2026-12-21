pub mod brain;
pub mod crud;
pub mod skills;

pub use brain::{EmailRoutingInput, ProjectBrainService, ScoredProjectCandidate};

use crate::db::{now_iso, DbPool};
use crate::error::{AppError, AppResult};
use crate::services::outbound::OutboundService;
use crate::services::settings::SettingsService;
use crate::services::ws::WsHub;
use axiom_shared::projects::{
    DiscoverProjectsRequest, DiscoveryPreviewDto, DiscoveryStatusDto, MemoryFactType,
    ProjectLinkedAttachmentDto, ProjectLinkedEmailDto, ProjectMemoryFactDto, ProjectProposalDto,
    ProjectSkillDto, ProjectStakeholderDto, ProjectSubtaskDto, ProjectSummaryDto,
};
use axiom_shared::{normalize_subject_for_thread, truncate_utf8_safe};
use rusqlite::{params, Connection, OptionalExtension, Row};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::str::FromStr;
use uuid::Uuid;

#[derive(Clone)]
pub struct ProjectService {
    pub(crate) db: DbPool,
    #[allow(dead_code)]
    pub(crate) settings: SettingsService,
    pub(crate) ws: WsHub,
    pub(crate) brain: Option<ProjectBrainService>,
    pub(crate) outbound: Option<OutboundService>,
}

impl ProjectService {
    pub fn new(db: DbPool, settings: SettingsService, ws: WsHub) -> Self {
        Self {
            db,
            settings,
            ws,
            brain: None,
            outbound: None,
        }
    }

    pub fn with_brain(mut self, brain: ProjectBrainService) -> Self {
        self.brain = Some(brain);
        self
    }

    pub fn with_outbound(mut self, outbound: OutboundService) -> Self {
        self.outbound = Some(outbound);
        self
    }

    pub async fn start_discovery(
        &self,
        user_id: &str,
        req: DiscoverProjectsRequest,
    ) -> AppResult<DiscoveryStatusDto> {
        let brain = self.brain.as_ref().ok_or_else(|| {
            AppError::Internal("ProjectBrainService is not configured".to_string())
        })?;
        brain.start_discovery(user_id, req).await
    }

    pub fn get_discovery_status(&self, user_id: &str) -> DiscoveryStatusDto {
        match self.brain.as_ref() {
            Some(brain) => brain.get_discovery_status(user_id),
            None => DiscoveryStatusDto::default(),
        }
    }

    pub async fn get_discovery_preview(
        &self,
        user_id: &str,
        days: Option<u32>,
        all_mail: bool,
        include_previously_skipped: bool,
        account_id: Option<&str>,
    ) -> AppResult<DiscoveryPreviewDto> {
        let brain = self.brain.as_ref().ok_or_else(|| {
            AppError::Internal("ProjectBrainService is not configured".to_string())
        })?;
        brain
            .get_discovery_preview(user_id, days, all_mail, include_previously_skipped, account_id)
            .await
    }

    pub(crate) async fn db_app<F, T>(&self, f: F) -> AppResult<T>
    where
        F: FnOnce(&mut Connection) -> AppResult<T> + Send + 'static,
        T: Send + 'static,
    {
        self.db.call(move |conn| Ok(f(conn))).await?
    }

    pub(crate) async fn emit_project_updated(&self, user_id: &str, project_id: Option<&str>) {
        if let Ok(cnt) = self.count_needs_review(user_id).await {
            self.ws.emit_project_updated(user_id, project_id, cnt);
        }
    }
}

/// The single deterministic "primary" project link chosen for an email when
/// grouping My Day / Daily Plan tasks by `(project, subtask)`.
#[derive(Debug, Clone)]
pub struct PrimaryProjectLink {
    pub email_id: String,
    pub project_id: String,
    pub project_name: String,
    pub project_color: String,
    pub subtask_id: Option<String>,
    pub subtask_title: Option<String>,
    pub subtask_kind: Option<String>,
    pub subtask_status: Option<String>,
    pub subtask_next_step: Option<String>,
    /// True when the link is unapproved or the project/subtask is still a suggestion.
    pub needs_review: bool,
}

/// Loads exactly one primary non-rejected project link per email for `user_id`,
/// restricted to non-trashed emails and `active`/`suggested` projects. Ties are
/// broken deterministically: approved links first, then active projects, then
/// higher confidence, then oldest link.
pub fn load_primary_project_links(
    conn: &Connection,
    user_id: &str,
) -> rusqlite::Result<HashMap<String, PrimaryProjectLink>> {
    let mut stmt = conn.prepare(
        "SELECT l.email_id, l.project_id, p.name, p.color, l.subtask_id,
                s.title, s.kind, s.status, s.next_step,
                (l.review_status != 'approved'
                 OR p.status = 'suggested' OR p.review_status != 'approved'
                 OR COALESCE(s.status, '') = 'suggested'
                 OR COALESCE(s.review_status, 'approved') != 'approved') AS needs_review
         FROM project_email_links l
         JOIN projects p ON p.id = l.project_id AND p.user_id = l.user_id
         JOIN emails e ON e.id = l.email_id AND e.user_id = l.user_id AND e.is_trashed = 0
         LEFT JOIN project_subtasks s ON s.id = l.subtask_id AND s.user_id = l.user_id
         WHERE l.user_id = ?1
           AND l.review_status != 'rejected'
           AND p.status IN ('active', 'suggested')
         ORDER BY l.email_id ASC,
                  (l.review_status = 'approved') DESC,
                  (p.status = 'active') DESC,
                  l.confidence DESC,
                  l.created_at ASC,
                  l.id ASC",
    )?;
    let rows = stmt.query_map(params![user_id], |r| {
        let subtask_title: Option<String> = r.get(5)?;
        // A dangling subtask id (no joined row) is bucketed under "General".
        let subtask_id: Option<String> = if subtask_title.is_some() { r.get(4)? } else { None };
        Ok(PrimaryProjectLink {
            email_id: r.get(0)?,
            project_id: r.get(1)?,
            project_name: r.get(2)?,
            project_color: r.get(3)?,
            subtask_id,
            subtask_title,
            subtask_kind: r.get(6)?,
            subtask_status: r.get(7)?,
            subtask_next_step: r.get(8)?,
            needs_review: r.get::<_, i64>(9)? != 0,
        })
    })?;
    let mut out: HashMap<String, PrimaryProjectLink> = HashMap::new();
    for row in rows {
        let link = row?;
        out.entry(link.email_id.clone()).or_insert(link);
    }
    Ok(out)
}

pub(crate) const PROJECT_SUMMARY_SELECT: &str = "
SELECT
    p.id, p.user_id, p.name, p.description, p.living_brief,
    p.status, p.review_status, p.confidence, p.ai_rationale,
    p.color, p.created_by, p.last_activity_at, p.created_at, p.updated_at,
    (SELECT COUNT(*) FROM project_subtasks ps
     WHERE ps.user_id = p.user_id AND ps.project_id = p.id AND ps.status != 'archived') AS subtask_count,
    (SELECT COUNT(*) FROM project_email_links pel
     JOIN emails e ON e.id = pel.email_id AND e.user_id = pel.user_id
     WHERE pel.user_id = p.user_id AND pel.project_id = p.id
       AND pel.review_status != 'rejected' AND e.is_trashed = 0) AS email_count,
    (
        (CASE WHEN p.review_status = 'needs_review' THEN 1 ELSE 0 END)
        + (SELECT COUNT(*) FROM project_subtasks ps
           WHERE ps.user_id = p.user_id AND ps.project_id = p.id
             AND ps.status != 'archived' AND ps.review_status = 'needs_review')
        + (SELECT COUNT(*) FROM project_email_links pel
           JOIN emails e ON e.id = pel.email_id AND e.user_id = pel.user_id
           WHERE pel.user_id = p.user_id AND pel.project_id = p.id
             AND pel.review_status = 'needs_review' AND e.is_trashed = 0)
        + (SELECT COUNT(*) FROM project_stakeholders pst
           WHERE pst.user_id = p.user_id AND pst.project_id = p.id AND pst.review_status = 'needs_review')
        + (SELECT COUNT(*) FROM project_skills psk
           WHERE psk.user_id = p.user_id AND psk.project_id = p.id AND psk.review_status = 'needs_review')
        + (SELECT COUNT(*) FROM project_proposals pp
           WHERE pp.user_id = p.user_id AND pp.project_id = p.id AND pp.status = 'needs_review')
    ) AS needs_review_count,
    (SELECT COUNT(*) FROM project_subtasks ps
     WHERE ps.user_id = p.user_id AND ps.project_id = p.id
       AND ps.status IN ('suggested', 'active', 'waiting')
       AND ps.deadline_at IS NOT NULL AND trim(ps.deadline_at) != ''
       AND (CASE
           WHEN length(trim(ps.deadline_at)) = 10 THEN trim(ps.deadline_at) || 'T23:59:59.999Z'
           ELSE trim(ps.deadline_at)
       END) < ?1) AS overdue_subtask_count
FROM projects p";

pub(crate) fn parse_enum<T>(raw: &str, col_idx: usize, label: &str) -> rusqlite::Result<T>
where
    T: FromStr<Err = String>,
{
    T::from_str(raw).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(
            col_idx,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("{label}: {err}"),
            )),
        )
    })
}

pub(crate) fn normalize_email_address(raw: &str) -> AppResult<String> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty()
        || trimmed.len() > 320
        || trimmed.contains('\r')
        || trimmed.contains('\n')
        || trimmed.parse::<lettre::Address>().is_err()
    {
        return Err(AppError::BadRequest(format!(
            "Invalid email address: '{}'",
            raw.trim()
        )));
    }
    Ok(trimmed)
}

pub(crate) fn map_project_summary_row(r: &Row<'_>) -> rusqlite::Result<ProjectSummaryDto> {
    let status_s: String = r.get(5)?;
    let review_s: String = r.get(6)?;
    Ok(ProjectSummaryDto {
        id: r.get(0)?,
        user_id: r.get(1)?,
        name: r.get(2)?,
        description: r.get(3)?,
        living_brief: r.get(4)?,
        status: parse_enum(&status_s, 5, "project status")?,
        review_status: parse_enum(&review_s, 6, "review status")?,
        confidence: r.get(7)?,
        ai_rationale: r.get(8)?,
        color: r.get(9)?,
        created_by: r.get(10)?,
        last_activity_at: r.get(11)?,
        created_at: r.get(12)?,
        updated_at: r.get(13)?,
        subtask_count: r.get(14)?,
        email_count: r.get(15)?,
        needs_review_count: r.get(16)?,
        overdue_subtask_count: r.get(17)?,
    })
}

pub(crate) fn fetch_project_summary_sync(
    conn: &Connection,
    user_id: &str,
    project_id: &str,
    now: &str,
) -> AppResult<ProjectSummaryDto> {
    let sql = format!("{PROJECT_SUMMARY_SELECT} WHERE p.user_id = ?2 AND p.id = ?3");
    conn.query_row(&sql, params![now, user_id, project_id], map_project_summary_row)
        .optional()?
        .ok_or_else(|| AppError::NotFound("Project not found".to_string()))
}

pub(crate) fn ensure_project_owned(
    conn: &Connection,
    user_id: &str,
    project_id: &str,
) -> AppResult<(String, String, String)> {
    conn.query_row(
        "SELECT name, status, review_status FROM projects WHERE id = ?1 AND user_id = ?2",
        params![project_id, user_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )
    .optional()?
    .ok_or_else(|| AppError::NotFound("Project not found".to_string()))
}

pub(crate) fn count_needs_review_sync(conn: &Connection, user_id: &str) -> rusqlite::Result<i64> {
    conn.query_row(
        "SELECT
            (SELECT COUNT(*) FROM projects p
             WHERE p.user_id = ?1 AND p.status != 'archived' AND p.review_status = 'needs_review')
            + (SELECT COUNT(*) FROM project_subtasks ps
               JOIN projects p ON p.id = ps.project_id AND p.user_id = ps.user_id
               WHERE ps.user_id = ?1 AND p.status != 'archived'
                 AND ps.status != 'archived' AND ps.review_status = 'needs_review')
            + (SELECT COUNT(*) FROM project_email_links pel
               JOIN projects p ON p.id = pel.project_id AND p.user_id = pel.user_id
               JOIN emails e ON e.id = pel.email_id AND e.user_id = pel.user_id
               WHERE pel.user_id = ?1 AND p.status != 'archived'
                 AND e.is_trashed = 0 AND pel.review_status = 'needs_review')
            + (SELECT COUNT(*) FROM project_stakeholders pst
               JOIN projects p ON p.id = pst.project_id AND p.user_id = pst.user_id
               WHERE pst.user_id = ?1 AND p.status != 'archived' AND pst.review_status = 'needs_review')
            + (SELECT COUNT(*) FROM project_skills psk
               LEFT JOIN projects p ON p.id = psk.project_id AND p.user_id = psk.user_id
               WHERE psk.user_id = ?1 AND psk.review_status = 'needs_review'
                 AND (psk.project_id IS NULL OR (p.id IS NOT NULL AND p.status != 'archived')))
            + (SELECT COUNT(*) FROM project_proposals pp
               JOIN projects p ON p.id = pp.project_id AND p.user_id = pp.user_id
               WHERE pp.user_id = ?1 AND p.status != 'archived' AND pp.status = 'needs_review')",
        params![user_id],
        |r| r.get(0),
    )
}

pub(crate) struct NewMemoryFactParams<'a> {
    pub user_id: &'a str,
    pub project_id: Option<&'a str>,
    pub subtask_id: Option<&'a str>,
    pub fact_type: MemoryFactType,
    pub pattern_summary: &'a str,
    pub structured_json: &'a Value,
    pub weight: f64,
    pub created_from: &'a str,
    pub ts: &'a str,
}

pub(crate) fn insert_memory_fact_sync(
    conn: &Connection,
    p: NewMemoryFactParams<'_>,
) -> AppResult<ProjectMemoryFactDto> {
    let id = Uuid::new_v4().to_string();
    let structured_str = serde_json::to_string(p.structured_json)
        .map_err(|e| AppError::Internal(e.to_string()))?;
    conn.execute(
        "INSERT INTO project_memory_facts (
            id, user_id, project_id, subtask_id, fact_type,
            pattern_summary, structured_json, weight, created_from,
            is_active, created_at, updated_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 1, ?10, ?10)",
        params![
            id,
            p.user_id,
            p.project_id,
            p.subtask_id,
            p.fact_type.as_str(),
            p.pattern_summary,
            structured_str,
            p.weight,
            p.created_from,
            p.ts,
        ],
    )?;
    Ok(ProjectMemoryFactDto {
        id,
        user_id: p.user_id.to_string(),
        project_id: p.project_id.map(ToString::to_string),
        subtask_id: p.subtask_id.map(ToString::to_string),
        fact_type: p.fact_type,
        pattern_summary: p.pattern_summary.to_string(),
        structured_json: p.structured_json.clone(),
        weight: p.weight,
        created_from: p.created_from.to_string(),
        is_active: true,
        created_at: p.ts.to_string(),
        updated_at: p.ts.to_string(),
    })
}

pub(crate) fn fetch_attachments_sync(
    conn: &Connection,
    user_id: &str,
    project_id: Option<&str>,
    subtask_filter: Option<&str>,
    only_needs_review: bool,
) -> rusqlite::Result<HashMap<String, Vec<ProjectLinkedAttachmentDto>>> {
    let mut sql = String::from(
        "SELECT ea.id, ea.email_id, ea.sha256, ea.original_filename, ea.mime_type,
                ea.byte_size, ea.is_inline, cb.ocr_status,
                COALESCE(uco.edited_text, cb.extracted_text, cb.ocr_text), ea.ai_summary
         FROM email_attachments ea
         JOIN emails e ON e.id = ea.email_id AND e.user_id = ea.user_id
         LEFT JOIN cas_blobs cb ON cb.sha256 = ea.sha256
         LEFT JOIN user_cas_overlays uco ON uco.sha256 = ea.sha256 AND uco.user_id = ea.user_id
         WHERE ea.user_id = ?1
           AND e.is_trashed = 0
           AND ea.superseded_by_id IS NULL
           AND EXISTS (
               SELECT 1
               FROM project_email_links pel
               JOIN projects p ON p.id = pel.project_id AND p.user_id = pel.user_id
               WHERE pel.email_id = ea.email_id
                 AND pel.user_id = ea.user_id",
    );
    if only_needs_review {
        sql.push_str(" AND pel.review_status = 'needs_review'");
    } else {
        sql.push_str(" AND pel.review_status != 'rejected'");
    }
    let mut bind: Vec<rusqlite::types::Value> = vec![rusqlite::types::Value::Text(user_id.to_string())];
    if let Some(pid) = project_id {
        bind.push(rusqlite::types::Value::Text(pid.to_string()));
        sql.push_str(&format!(" AND pel.project_id = ?{}", bind.len()));
    } else {
        sql.push_str(" AND p.status != 'archived'");
    }
    if let Some(sid) = subtask_filter {
        bind.push(rusqlite::types::Value::Text(sid.to_string()));
        sql.push_str(&format!(" AND pel.subtask_id = ?{}", bind.len()));
    }
    sql.push_str(" ) ORDER BY ea.created_at ASC");

    let mut stmt = conn.prepare(&sql)?;
    let mut map: HashMap<String, Vec<ProjectLinkedAttachmentDto>> = HashMap::new();
    let rows = stmt.query_map(rusqlite::params_from_iter(bind), |r| {
        Ok(ProjectLinkedAttachmentDto {
            id: r.get(0)?,
            email_id: r.get(1)?,
            sha256: r.get(2)?,
            original_filename: r.get(3)?,
            mime_type: r.get(4)?,
            byte_size: r.get(5)?,
            is_inline: r.get::<_, i64>(6)? != 0,
            ocr_status: r.get(7)?,
            ocr_text: r.get(8)?,
            ai_summary: r.get(9)?,
        })
    })?;
    for row in rows {
        let att = row?;
        map.entry(att.email_id.clone()).or_default().push(att);
    }
    Ok(map)
}

const LINKED_EMAIL_SELECT: &str = "
SELECT
    pel.id, pel.project_id, p.name, pel.subtask_id, ps.title,
    pel.email_id, pel.thread_id, e.account_id,
    pel.link_source, pel.review_status, pel.confidence, pel.rationale,
    e.subject, e.from_address, e.from_name, e.snippet, e.ai_summary,
    e.body_plain, e.body_html_sanitized, e.received_at, e.is_sent_by_me,
    e.has_attachments, pel.created_at, pel.updated_at
FROM project_email_links pel
JOIN projects p ON p.id = pel.project_id AND p.user_id = pel.user_id
JOIN emails e ON e.id = pel.email_id AND e.user_id = pel.user_id
LEFT JOIN project_subtasks ps ON ps.id = pel.subtask_id AND ps.user_id = pel.user_id";

fn map_linked_email_row(r: &Row<'_>) -> rusqlite::Result<ProjectLinkedEmailDto> {
    let src_s: String = r.get(8)?;
    let rev_s: String = r.get(9)?;
    let email_id: String = r.get(5)?;
    Ok(ProjectLinkedEmailDto {
        link_id: r.get(0)?,
        project_id: r.get(1)?,
        project_name: r.get(2)?,
        subtask_id: r.get(3)?,
        subtask_title: r.get(4)?,
        email_id,
        thread_id: r.get(6)?,
        account_id: r.get(7)?,
        link_source: parse_enum(&src_s, 8, "link source")?,
        review_status: parse_enum(&rev_s, 9, "review status")?,
        confidence: r.get(10)?,
        rationale: r.get(11)?,
        subject: r.get(12)?,
        from_address: r.get(13)?,
        from_name: r.get(14)?,
        snippet: r.get(15)?,
        ai_summary: r.get(16)?,
        body_plain: r.get(17)?,
        body_html_sanitized: r.get(18)?,
        received_at: r.get(19)?,
        is_sent_by_me: r.get::<_, i64>(20)? != 0,
        has_attachments: r.get::<_, i64>(21)? != 0,
        attachments: Vec::new(),
        created_at: r.get(22)?,
        updated_at: r.get(23)?,
    })
}

pub(crate) fn fetch_linked_emails_sync(
    conn: &Connection,
    user_id: &str,
    project_id: &str,
    subtask_filter: Option<&str>,
) -> rusqlite::Result<Vec<ProjectLinkedEmailDto>> {
    let mut att_map =
        fetch_attachments_sync(conn, user_id, Some(project_id), subtask_filter, false)?;

    let mut sql = format!(
        "{LINKED_EMAIL_SELECT}
         WHERE pel.user_id = ?1
           AND pel.project_id = ?2
           AND pel.review_status != 'rejected'
           AND e.is_trashed = 0"
    );
    let mut bind: Vec<rusqlite::types::Value> = vec![
        rusqlite::types::Value::Text(user_id.to_string()),
        rusqlite::types::Value::Text(project_id.to_string()),
    ];
    if let Some(sid) = subtask_filter {
        bind.push(rusqlite::types::Value::Text(sid.to_string()));
        sql.push_str(&format!(" AND pel.subtask_id = ?{}", bind.len()));
    }
    sql.push_str(" ORDER BY e.received_at DESC, pel.created_at DESC");

    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(bind), map_linked_email_row)?;
    let mut out = Vec::new();
    for row in rows {
        let mut dto = row?;
        if let Some(atts) = att_map.remove(&dto.email_id) {
            if !atts.is_empty() {
                dto.has_attachments = true;
            }
            dto.attachments = atts;
        }
        out.push(dto);
    }
    Ok(out)
}

pub(crate) fn fetch_pending_links_for_review_queue_sync(
    conn: &Connection,
    user_id: &str,
) -> rusqlite::Result<Vec<ProjectLinkedEmailDto>> {
    let att_map = fetch_attachments_sync(conn, user_id, None, None, true)?;
    let sql = format!(
        "{LINKED_EMAIL_SELECT}
         WHERE pel.user_id = ?1
           AND p.status != 'archived'
           AND pel.review_status = 'needs_review'
           AND e.is_trashed = 0
         ORDER BY pel.confidence DESC, e.received_at DESC, pel.created_at DESC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params![user_id], map_linked_email_row)?;
    let mut out = Vec::new();
    for row in rows {
        let mut dto = row?;
        if let Some(atts) = att_map.get(&dto.email_id) {
            if !atts.is_empty() {
                dto.has_attachments = true;
            }
            dto.attachments = atts.clone();
        }
        out.push(dto);
    }
    Ok(out)
}

pub(crate) fn fetch_linked_email_by_id_sync(
    conn: &Connection,
    user_id: &str,
    project_id: &str,
    email_id: &str,
) -> AppResult<ProjectLinkedEmailDto> {
    let mut att_map = fetch_attachments_sync(conn, user_id, Some(project_id), None, false)?;
    let sql = format!(
        "{LINKED_EMAIL_SELECT}
         WHERE pel.user_id = ?1
           AND pel.project_id = ?2
           AND pel.email_id = ?3
           AND pel.review_status != 'rejected'
           AND e.is_trashed = 0"
    );
    let mut dto = conn
        .query_row(&sql, params![user_id, project_id, email_id], map_linked_email_row)
        .optional()?
        .ok_or_else(|| AppError::NotFound("Project email link not found".to_string()))?;
    if let Some(atts) = att_map.remove(&dto.email_id) {
        if !atts.is_empty() {
            dto.has_attachments = true;
        }
        dto.attachments = atts;
    }
    Ok(dto)
}

fn map_subtask_row(r: &Row<'_>) -> rusqlite::Result<ProjectSubtaskDto> {
    let kind_s: String = r.get(5)?;
    let status_s: String = r.get(6)?;
    let rev_s: String = r.get(7)?;
    let prio_s: String = r.get(8)?;
    Ok(ProjectSubtaskDto {
        id: r.get(0)?,
        project_id: r.get(1)?,
        user_id: r.get(2)?,
        project_name: r.get(3)?,
        title: r.get(4)?,
        kind: parse_enum(&kind_s, 5, "subtask kind")?,
        status: parse_enum(&status_s, 6, "subtask status")?,
        review_status: parse_enum(&rev_s, 7, "review status")?,
        priority: parse_enum(&prio_s, 8, "priority")?,
        deadline_at: r.get(9)?,
        living_summary: r.get(10)?,
        next_step: r.get(11)?,
        confidence: r.get(12)?,
        ai_rationale: r.get(13)?,
        sort_order: r.get(14)?,
        created_by: r.get(15)?,
        last_activity_at: r.get(16)?,
        completed_at: r.get(17)?,
        created_at: r.get(18)?,
        updated_at: r.get(19)?,
        email_count: 0,
        open_action_count: 0,
        linked_emails: Vec::new(),
    })
}

pub(crate) fn fetch_open_action_counts_by_subtask_sync(
    conn: &Connection,
    user_id: &str,
    project_id: &str,
) -> rusqlite::Result<HashMap<String, i64>> {
    let mut stmt = conn.prepare(
        "SELECT pel.subtask_id, COUNT(DISTINCT ai.id)
         FROM project_email_links pel
         JOIN emails e ON e.id = pel.email_id AND e.user_id = pel.user_id
         JOIN action_items ai ON ai.user_id = pel.user_id
             AND ai.source_type = 'email'
             AND ai.source_id = pel.email_id
         WHERE pel.user_id = ?1
           AND pel.project_id = ?2
           AND pel.subtask_id IS NOT NULL
           AND pel.review_status != 'rejected'
           AND e.is_trashed = 0
           AND ai.status != 'done'
         GROUP BY pel.subtask_id",
    )?;
    let rows = stmt.query_map(params![user_id, project_id], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
    })?;
    let mut out = HashMap::new();
    for row in rows {
        let (sid, cnt) = row?;
        out.insert(sid, cnt);
    }
    Ok(out)
}

pub(crate) fn fetch_subtask_by_id_sync(
    conn: &Connection,
    user_id: &str,
    project_id: &str,
    subtask_id: &str,
) -> AppResult<ProjectSubtaskDto> {
    let mut dto = conn
        .query_row(
            "SELECT ps.id, ps.project_id, ps.user_id, p.name, ps.title,
                    ps.kind, ps.status, ps.review_status, ps.priority,
                    ps.deadline_at, ps.living_summary, ps.next_step, ps.confidence,
                    ps.ai_rationale, ps.sort_order, ps.created_by, ps.last_activity_at,
                    ps.completed_at, ps.created_at, ps.updated_at
             FROM project_subtasks ps
             JOIN projects p ON p.id = ps.project_id AND p.user_id = ps.user_id
             WHERE ps.id = ?1 AND ps.project_id = ?2 AND ps.user_id = ?3",
            params![subtask_id, project_id, user_id],
            map_subtask_row,
        )
        .optional()?
        .ok_or_else(|| AppError::NotFound("Subtask not found".to_string()))?;

    let linked = fetch_linked_emails_sync(conn, user_id, project_id, Some(subtask_id))?;
    let open_counts = fetch_open_action_counts_by_subtask_sync(conn, user_id, project_id)?;
    dto.email_count = linked.len() as i64;
    dto.open_action_count = open_counts.get(subtask_id).copied().unwrap_or(0);
    dto.linked_emails = linked;
    Ok(dto)
}

pub(crate) fn fetch_subtasks_for_project_sync(
    conn: &Connection,
    user_id: &str,
    project_id: &str,
) -> rusqlite::Result<Vec<ProjectSubtaskDto>> {
    let mut stmt = conn.prepare(
        "SELECT ps.id, ps.project_id, ps.user_id, p.name, ps.title,
                ps.kind, ps.status, ps.review_status, ps.priority,
                ps.deadline_at, ps.living_summary, ps.next_step, ps.confidence,
                ps.ai_rationale, ps.sort_order, ps.created_by, ps.last_activity_at,
                ps.completed_at, ps.created_at, ps.updated_at
         FROM project_subtasks ps
         JOIN projects p ON p.id = ps.project_id AND p.user_id = ps.user_id
         WHERE ps.project_id = ?1 AND ps.user_id = ?2
         ORDER BY ps.sort_order ASC, ps.created_at ASC",
    )?;
    let rows = stmt.query_map(params![project_id, user_id], map_subtask_row)?;
    let mut subtasks = Vec::new();
    for row in rows {
        subtasks.push(row?);
    }
    Ok(subtasks)
}

fn map_stakeholder_row(r: &Row<'_>) -> rusqlite::Result<ProjectStakeholderDto> {
    let rev_s: String = r.get(11)?;
    Ok(ProjectStakeholderDto {
        id: r.get(0)?,
        user_id: r.get(1)?,
        project_id: r.get(2)?,
        project_name: r.get(3)?,
        email_address: r.get(4)?,
        display_name: r.get(5)?,
        organization: r.get(6)?,
        role_label: r.get(7)?,
        notes: r.get(8)?,
        reference_thread_id: r.get(9)?,
        reference_thread_subject: r.get(10)?,
        source: r.get(12)?,
        review_status: parse_enum(&rev_s, 11, "review status")?,
        confidence: r.get(13)?,
        last_seen_at: r.get(14)?,
        created_at: r.get(15)?,
        updated_at: r.get(16)?,
    })
}

pub(crate) fn fetch_stakeholders_for_project_sync(
    conn: &Connection,
    user_id: &str,
    project_id: &str,
) -> rusqlite::Result<Vec<ProjectStakeholderDto>> {
    let mut stmt = conn.prepare(
        "SELECT pst.id, pst.user_id, pst.project_id, p.name, pst.email_address,
                pst.display_name, pst.organization, pst.role_label, pst.notes,
                pst.reference_thread_id, et.subject, pst.review_status, pst.source,
                pst.confidence, pst.last_seen_at, pst.created_at, pst.updated_at
         FROM project_stakeholders pst
         JOIN projects p ON p.id = pst.project_id AND p.user_id = pst.user_id
         LEFT JOIN email_threads et ON et.id = pst.reference_thread_id AND et.user_id = pst.user_id
         WHERE pst.user_id = ?1 AND pst.project_id = ?2
         ORDER BY pst.last_seen_at DESC, pst.created_at ASC",
    )?;
    let rows = stmt.query_map(params![user_id, project_id], map_stakeholder_row)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

pub(crate) fn fetch_stakeholder_by_id_sync(
    conn: &Connection,
    user_id: &str,
    stakeholder_id: &str,
) -> AppResult<ProjectStakeholderDto> {
    conn.query_row(
        "SELECT pst.id, pst.user_id, pst.project_id, p.name, pst.email_address,
                pst.display_name, pst.organization, pst.role_label, pst.notes,
                pst.reference_thread_id, et.subject, pst.review_status, pst.source,
                pst.confidence, pst.last_seen_at, pst.created_at, pst.updated_at
         FROM project_stakeholders pst
         JOIN projects p ON p.id = pst.project_id AND p.user_id = pst.user_id
         LEFT JOIN email_threads et ON et.id = pst.reference_thread_id AND et.user_id = pst.user_id
         WHERE pst.id = ?1 AND pst.user_id = ?2",
        params![stakeholder_id, user_id],
        map_stakeholder_row,
    )
    .optional()?
    .ok_or_else(|| AppError::NotFound("Stakeholder not found".to_string()))
}

fn map_memory_fact_row(r: &Row<'_>) -> rusqlite::Result<ProjectMemoryFactDto> {
    let ft_s: String = r.get(4)?;
    let raw_json: String = r.get(6)?;
    let structured_json = serde_json::from_str::<Value>(&raw_json).unwrap_or_else(|_| json!({}));
    Ok(ProjectMemoryFactDto {
        id: r.get(0)?,
        user_id: r.get(1)?,
        project_id: r.get(2)?,
        subtask_id: r.get(3)?,
        fact_type: parse_enum(&ft_s, 4, "memory fact type")?,
        pattern_summary: r.get(5)?,
        structured_json,
        weight: r.get(7)?,
        created_from: r.get(8)?,
        is_active: r.get::<_, i64>(9)? != 0,
        created_at: r.get(10)?,
        updated_at: r.get(11)?,
    })
}

pub(crate) fn fetch_memory_facts_for_project_sync(
    conn: &Connection,
    user_id: &str,
    project_id: &str,
) -> rusqlite::Result<Vec<ProjectMemoryFactDto>> {
    let mut stmt = conn.prepare(
        "SELECT id, user_id, project_id, subtask_id, fact_type,
                pattern_summary, structured_json, weight, created_from,
                is_active, created_at, updated_at
         FROM project_memory_facts
         WHERE user_id = ?1 AND project_id = ?2
         ORDER BY is_active DESC, weight DESC, created_at DESC",
    )?;
    let rows = stmt.query_map(params![user_id, project_id], map_memory_fact_row)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

pub(crate) fn fetch_memory_fact_by_id_sync(
    conn: &Connection,
    user_id: &str,
    fact_id: &str,
) -> AppResult<ProjectMemoryFactDto> {
    conn.query_row(
        "SELECT id, user_id, project_id, subtask_id, fact_type,
                pattern_summary, structured_json, weight, created_from,
                is_active, created_at, updated_at
         FROM project_memory_facts
         WHERE id = ?1 AND user_id = ?2",
        params![fact_id, user_id],
        map_memory_fact_row,
    )
    .optional()?
    .ok_or_else(|| AppError::NotFound("Memory fact not found".to_string()))
}

pub(crate) fn fetch_skills_for_project_sync(
    conn: &Connection,
    user_id: &str,
    project_id: &str,
) -> rusqlite::Result<Vec<ProjectSkillDto>> {
    fetch_skills_query_sync(
        conn,
        "WHERE psk.user_id = ?1 AND psk.project_id = ?2
         ORDER BY CASE psk.status WHEN 'active' THEN 0 WHEN 'suggested' THEN 1 ELSE 2 END,
                  psk.created_at DESC",
        params![user_id, project_id],
    )
}

pub(crate) fn fetch_global_skills_sync(
    conn: &Connection,
    user_id: &str,
) -> rusqlite::Result<Vec<ProjectSkillDto>> {
    fetch_skills_query_sync(
        conn,
        "WHERE psk.user_id = ?1 AND psk.project_id IS NULL
         ORDER BY CASE psk.status WHEN 'active' THEN 0 WHEN 'suggested' THEN 1 ELSE 2 END,
                  psk.created_at DESC",
        params![user_id],
    )
}

pub(crate) fn fetch_skill_by_id_sync(
    conn: &Connection,
    user_id: &str,
    skill_id: &str,
) -> AppResult<ProjectSkillDto> {
    let mut rows = fetch_skills_query_sync(
        conn,
        "WHERE psk.id = ?1 AND psk.user_id = ?2",
        params![skill_id, user_id],
    )?;
    rows.pop()
        .ok_or_else(|| AppError::NotFound("Skill not found".to_string()))
}

pub(crate) fn fetch_suggested_skills_for_review_queue_sync(
    conn: &Connection,
    user_id: &str,
) -> rusqlite::Result<Vec<ProjectSkillDto>> {
    fetch_skills_query_sync(
        conn,
        "WHERE psk.user_id = ?1
           AND psk.review_status = 'needs_review'
           AND (psk.project_id IS NULL OR (p.id IS NOT NULL AND p.status != 'archived'))
         ORDER BY psk.created_at DESC",
        params![user_id],
    )
}

pub(crate) fn fetch_skills_query_sync<P: rusqlite::Params>(
    conn: &Connection,
    where_clause: &str,
    bind: P,
) -> rusqlite::Result<Vec<ProjectSkillDto>> {
    let sql = format!(
        "SELECT psk.id, psk.user_id, psk.project_id, p.name, psk.name,
                psk.description, psk.trigger_criteria, psk.action_type,
                psk.target_role_hint, psk.action_instructions, psk.status,
                psk.review_status, psk.min_confidence, psk.times_triggered,
                psk.times_approved, psk.times_rejected, psk.created_by,
                psk.created_at, psk.updated_at
         FROM project_skills psk
         LEFT JOIN projects p ON p.id = psk.project_id AND p.user_id = psk.user_id
         {where_clause}"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(bind, |r| {
        let act_s: String = r.get(7)?;
        let st_s: String = r.get(10)?;
        let rev_s: String = r.get(11)?;
        Ok(ProjectSkillDto {
            id: r.get(0)?,
            user_id: r.get(1)?,
            project_id: r.get(2)?,
            project_name: r.get(3)?,
            name: r.get(4)?,
            description: r.get(5)?,
            trigger_criteria: r.get(6)?,
            action_type: parse_enum(&act_s, 7, "skill action type")?,
            target_role_hint: r.get(8)?,
            action_instructions: r.get(9)?,
            status: parse_enum(&st_s, 10, "skill status")?,
            review_status: parse_enum(&rev_s, 11, "review status")?,
            min_confidence: r.get(12)?,
            times_triggered: r.get(13)?,
            times_approved: r.get(14)?,
            times_rejected: r.get(15)?,
            created_by: r.get(16)?,
            created_at: r.get(17)?,
            updated_at: r.get(18)?,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

pub(crate) const PROPOSAL_SELECT: &str = "
SELECT pp.id, pp.user_id, pp.project_id, p.name,
       pp.subtask_id, ps.title, pp.skill_id, psk.name,
       pp.trigger_email_id, e.subject, e.from_address, e.snippet,
       pp.proposal_type, pp.title, pp.rationale, pp.confidence,
       pp.payload_json, pp.status, pp.executed_ref,
       pp.created_at, pp.updated_at
FROM project_proposals pp
JOIN projects p ON p.id = pp.project_id AND p.user_id = pp.user_id
LEFT JOIN project_subtasks ps ON ps.id = pp.subtask_id AND ps.user_id = pp.user_id
LEFT JOIN project_skills psk ON psk.id = pp.skill_id AND psk.user_id = pp.user_id
LEFT JOIN emails e ON e.id = pp.trigger_email_id AND e.user_id = pp.user_id AND e.is_trashed = 0";

pub(crate) fn map_proposal_row(r: &Row<'_>) -> rusqlite::Result<ProjectProposalDto> {
    let ptype_s: String = r.get(12)?;
    let status_s: String = r.get(17)?;
    let raw_payload: String = r.get(16)?;
    let payload = serde_json::from_str::<Value>(&raw_payload).unwrap_or_else(|_| json!({}));
    Ok(ProjectProposalDto {
        id: r.get(0)?,
        user_id: r.get(1)?,
        project_id: r.get(2)?,
        project_name: r.get(3)?,
        subtask_id: r.get(4)?,
        subtask_title: r.get(5)?,
        skill_id: r.get(6)?,
        skill_name: r.get(7)?,
        trigger_email_id: r.get(8)?,
        trigger_email_subject: r.get(9)?,
        trigger_email_from: r.get(10)?,
        trigger_email_snippet: r.get(11)?,
        proposal_type: parse_enum(&ptype_s, 12, "proposal type")?,
        title: r.get(13)?,
        rationale: r.get(14)?,
        confidence: r.get(15)?,
        payload,
        status: parse_enum(&status_s, 17, "proposal status")?,
        executed_ref: r.get(18)?,
        created_at: r.get(19)?,
        updated_at: r.get(20)?,
    })
}

pub(crate) fn fetch_proposal_by_id_sync(
    conn: &Connection,
    user_id: &str,
    proposal_id: &str,
) -> AppResult<ProjectProposalDto> {
    let sql = format!("{PROPOSAL_SELECT} WHERE pp.id = ?1 AND pp.user_id = ?2");
    conn.query_row(&sql, params![proposal_id, user_id], map_proposal_row)
        .optional()?
        .ok_or_else(|| AppError::NotFound("Proposal not found".to_string()))
}

pub(crate) fn fetch_pending_proposals_for_project_sync(
    conn: &Connection,
    user_id: &str,
    project_id: &str,
) -> rusqlite::Result<Vec<ProjectProposalDto>> {
    let sql = format!(
        "{PROPOSAL_SELECT}
         WHERE pp.user_id = ?1
           AND pp.project_id = ?2
           AND pp.status IN ('needs_review', 'approved')
         ORDER BY pp.created_at DESC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params![user_id, project_id], map_proposal_row)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

pub(crate) fn fetch_pending_proposals_for_review_queue_sync(
    conn: &Connection,
    user_id: &str,
) -> rusqlite::Result<Vec<ProjectProposalDto>> {
    let sql = format!(
        "{PROPOSAL_SELECT}
         WHERE pp.user_id = ?1
           AND p.status != 'archived'
           AND pp.status = 'needs_review'
         ORDER BY CASE pp.proposal_type
             WHEN 'draft_email' THEN 0
             WHEN 'alert' THEN 1
             WHEN 'skill_update' THEN 2
             WHEN 'subtask_update' THEN 3
             ELSE 4
         END ASC, pp.created_at DESC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params![user_id], map_proposal_row)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

pub(crate) fn fetch_suggested_projects_for_review_queue_sync(
    conn: &Connection,
    user_id: &str,
    now: &str,
) -> rusqlite::Result<Vec<ProjectSummaryDto>> {
    let sql = format!(
        "{PROJECT_SUMMARY_SELECT}
         WHERE p.user_id = ?2 AND p.status != 'archived' AND p.review_status = 'needs_review'
         ORDER BY p.confidence DESC, p.created_at DESC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params![now, user_id], map_project_summary_row)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

pub(crate) fn fetch_suggested_subtasks_for_review_queue_sync(
    conn: &Connection,
    user_id: &str,
) -> rusqlite::Result<Vec<ProjectSubtaskDto>> {
    let mut stmt = conn.prepare(
        "SELECT ps.id, ps.project_id, ps.user_id, p.name, ps.title,
                ps.kind, ps.status, ps.review_status, ps.priority,
                ps.deadline_at, ps.living_summary, ps.next_step, ps.confidence,
                ps.ai_rationale, ps.sort_order, ps.created_by, ps.last_activity_at,
                ps.completed_at, ps.created_at, ps.updated_at
         FROM project_subtasks ps
         JOIN projects p ON p.id = ps.project_id AND p.user_id = ps.user_id
         WHERE ps.user_id = ?1
           AND p.status != 'archived'
           AND ps.status != 'archived'
           AND ps.review_status = 'needs_review'
         ORDER BY ps.confidence DESC, ps.created_at DESC",
    )?;
    let rows = stmt.query_map(params![user_id], map_subtask_row)?;
    let mut out = Vec::new();
    for row in rows {
        let mut dto = row?;
        let email_count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM project_email_links pel
             JOIN emails e ON e.id = pel.email_id AND e.user_id = pel.user_id
             WHERE pel.user_id = ?1 AND pel.project_id = ?2 AND pel.subtask_id = ?3
               AND pel.review_status != 'rejected' AND e.is_trashed = 0",
            params![user_id, dto.project_id, dto.id],
            |r| r.get(0),
        )?;
        dto.email_count = email_count;
        out.push(dto);
    }
    Ok(out)
}

pub(crate) fn fetch_pending_stakeholders_for_review_queue_sync(
    conn: &Connection,
    user_id: &str,
) -> rusqlite::Result<Vec<ProjectStakeholderDto>> {
    let mut stmt = conn.prepare(
        "SELECT pst.id, pst.user_id, pst.project_id, p.name, pst.email_address,
                pst.display_name, pst.organization, pst.role_label, pst.notes,
                pst.reference_thread_id, et.subject, pst.review_status, pst.source,
                pst.confidence, pst.last_seen_at, pst.created_at, pst.updated_at
         FROM project_stakeholders pst
         JOIN projects p ON p.id = pst.project_id AND p.user_id = pst.user_id
         LEFT JOIN email_threads et ON et.id = pst.reference_thread_id AND et.user_id = pst.user_id
         WHERE pst.user_id = ?1 AND p.status != 'archived' AND pst.review_status = 'needs_review'
         ORDER BY pst.confidence DESC, pst.last_seen_at DESC",
    )?;
    let rows = stmt.query_map(params![user_id], map_stakeholder_row)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

pub(crate) struct RoutingCues {
    pub senders: Vec<String>,
    pub domains: Vec<String>,
    pub subject_phrases: Vec<String>,
    pub keywords: Vec<String>,
    pub primary_sender: Option<String>,
    pub cleaned_subject: String,
}

fn push_keywords_from_text(
    raw: &str,
    seen: &mut HashSet<String>,
    out: &mut Vec<String>,
    max_len: usize,
) {
    const STOPWORDS: &[&str] = &[
        "the", "and", "for", "with", "from", "this", "that", "your", "our", "are", "was", "were",
        "has", "have", "had", "not", "but", "you", "all", "can", "will", "about", "into", "over",
        "under", "per", "via", "new", "msg", "mail", "email", "fwd", "ile", "bir", "icin", "olan",
        "gibi", "daha",
    ];
    for tok in raw.split(|c: char| !c.is_alphanumeric() && c != '-' && c != '_') {
        if out.len() >= max_len {
            break;
        }
        let low = tok
            .trim_matches(|c: char| c == '-' || c == '_')
            .to_lowercase();
        if low.chars().count() < 3 || STOPWORDS.contains(&low.as_str()) {
            continue;
        }
        if seen.insert(low.clone()) {
            out.push(low);
        }
    }
}

pub(crate) fn extract_routing_cues(
    emails: &[(&str, &str)],
    extra_title: Option<&str>,
) -> RoutingCues {
    let mut seen_senders = HashSet::new();
    let mut seen_domains = HashSet::new();
    let mut seen_phrases = HashSet::new();
    let mut seen_keywords = HashSet::new();

    let mut senders = Vec::new();
    let mut domains = Vec::new();
    let mut subject_phrases = Vec::new();
    let mut keywords = Vec::new();
    let mut first_cleaned_subject = String::new();

    for (from_raw, subj_raw) in emails {
        let trimmed_from = from_raw.trim();
        let addr = if let (Some(l), Some(r)) = (trimmed_from.rfind('<'), trimmed_from.rfind('>')) {
            if l < r {
                trimmed_from[l + 1..r].trim().to_ascii_lowercase()
            } else {
                trimmed_from.to_ascii_lowercase()
            }
        } else {
            trimmed_from.to_ascii_lowercase()
        };
        if !addr.is_empty() && addr.contains('@') && !addr.chars().any(char::is_whitespace) {
            if seen_senders.insert(addr.clone()) {
                senders.push(addr.clone());
            }
            if let Some((_, dom)) = addr.split_once('@') {
                let dom_clean = dom.trim().to_string();
                if !dom_clean.is_empty() && seen_domains.insert(dom_clean.clone()) {
                    domains.push(dom_clean);
                }
            }
        }

        let cleaned = normalize_subject_for_thread(subj_raw);
        if first_cleaned_subject.is_empty() && !cleaned.is_empty() {
            first_cleaned_subject = cleaned.clone();
        }
        if !cleaned.is_empty() {
            let phrase_low = truncate_utf8_safe(&cleaned, 120).to_lowercase();
            if seen_phrases.insert(phrase_low.clone()) {
                subject_phrases.push(phrase_low.clone());
            }
            if seen_keywords.insert(phrase_low.clone()) {
                keywords.push(phrase_low);
            }
            push_keywords_from_text(&cleaned, &mut seen_keywords, &mut keywords, 24);
        }
    }

    if let Some(title) = extra_title {
        let cleaned_title = title.trim();
        if !cleaned_title.is_empty() {
            push_keywords_from_text(cleaned_title, &mut seen_keywords, &mut keywords, 24);
        }
    }

    let primary_sender = senders.first().cloned();
    RoutingCues {
        senders,
        domains,
        subject_phrases,
        keywords,
        primary_sender,
        cleaned_subject: first_cleaned_subject,
    }
}

pub(crate) fn current_ts() -> String {
    now_iso()
}
