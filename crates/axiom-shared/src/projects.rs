use crate::dtos::{deserialize_double_option, ActionItemDto, EmailAddressDto};
use crate::models::Priority;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;
use std::str::FromStr;

macro_rules! impl_str_enum {
    ($name:ident, $err_label:expr, { $($variant:ident => $str_val:literal),+ $(,)? }) => {
        impl $name {
            pub fn as_str(&self) -> &'static str {
                match self {
                    $(Self::$variant => $str_val,)+
                }
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl FromStr for $name {
            type Err = String;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                match s.trim().to_ascii_lowercase().as_str() {
                    $($str_val => Ok(Self::$variant),)+
                    other => Err(format!("Invalid {}: '{other}'", $err_label)),
                }
            }
        }
    };
}

fn default_true() -> bool {
    true
}

fn default_draft_mode() -> String {
    "reply".to_string()
}

/// Lifecycle status of a top-level Project.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ProjectStatus {
    Suggested,
    #[default]
    Active,
    Paused,
    Completed,
    Archived,
}

impl_str_enum!(ProjectStatus, "project status", {
    Suggested => "suggested",
    Active => "active",
    Paused => "paused",
    Completed => "completed",
    Archived => "archived",
});

/// Kind of second-level Project subtask or ongoing workstream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SubtaskKind {
    #[default]
    Deliverable,
    Workstream,
}

impl_str_enum!(SubtaskKind, "subtask kind", {
    Deliverable => "deliverable",
    Workstream => "workstream",
});

/// Lifecycle status of a Project subtask or workstream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SubtaskStatus {
    Suggested,
    #[default]
    Active,
    Waiting,
    Done,
    Archived,
}

impl_str_enum!(SubtaskStatus, "subtask status", {
    Suggested => "suggested",
    Active => "active",
    Waiting => "waiting",
    Done => "done",
    Archived => "archived",
});

/// Review state for AI-discovered or user-curated project entities and links.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ReviewStatus {
    #[default]
    NeedsReview,
    Approved,
    Rejected,
}

impl_str_enum!(ReviewStatus, "review status", {
    NeedsReview => "needs_review",
    Approved => "approved",
    Rejected => "rejected",
});

/// Origin of a project-to-email link.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum LinkSource {
    AiAuto,
    AiBootstrap,
    #[default]
    User,
}

impl_str_enum!(LinkSource, "link source", {
    AiAuto => "ai_auto",
    AiBootstrap => "ai_bootstrap",
    User => "user",
});

/// Category of an inspectable learned memory rule or fact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryFactType {
    RoutingPositive,
    RoutingNegative,
    Terminology,
    Decision,
    StakeholderRule,
    UserPreference,
}

impl_str_enum!(MemoryFactType, "memory fact type", {
    RoutingPositive => "routing_positive",
    RoutingNegative => "routing_negative",
    Terminology => "terminology",
    Decision => "decision",
    StakeholderRule => "stakeholder_rule",
    UserPreference => "user_preference",
});

/// Action performed when a Project Skill triggers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillActionType {
    DraftEmail,
    UpdateSubtask,
    CreateSubtask,
    FlagReview,
}

impl_str_enum!(SkillActionType, "skill action type", {
    DraftEmail => "draft_email",
    UpdateSubtask => "update_subtask",
    CreateSubtask => "create_subtask",
    FlagReview => "flag_review",
});

/// Activation status of a Project Skill.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SkillStatus {
    #[default]
    Suggested,
    Active,
    Disabled,
}

impl_str_enum!(SkillStatus, "skill status", {
    Suggested => "suggested",
    Active => "active",
    Disabled => "disabled",
});

/// Kind of staged reviewable AI/Skill proposal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposalType {
    SubtaskUpdate,
    ProjectBriefUpdate,
    DraftEmail,
    SkillUpdate,
    Alert,
}

impl_str_enum!(ProposalType, "proposal type", {
    SubtaskUpdate => "subtask_update",
    ProjectBriefUpdate => "project_brief_update",
    DraftEmail => "draft_email",
    SkillUpdate => "skill_update",
    Alert => "alert",
});

/// Lifecycle state of a staged Project proposal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ProposalStatus {
    #[default]
    NeedsReview,
    Approved,
    Executed,
    Dismissed,
}

impl_str_enum!(ProposalStatus, "proposal status", {
    NeedsReview => "needs_review",
    Approved => "approved",
    Executed => "executed",
    Dismissed => "dismissed",
});

/// Binary review decision for suggested Projects and Subtasks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewDecisionAction {
    Approve,
    Reject,
}

impl_str_enum!(ReviewDecisionAction, "review decision action", {
    Approve => "approve",
    Reject => "reject",
});

/// Review decision for a project-email link.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewLinkAction {
    Approve,
    Move,
    Reject,
}

impl_str_enum!(ReviewLinkAction, "review link action", {
    Approve => "approve",
    Move => "move",
    Reject => "reject",
});

/// Milestone 1 apply/dismiss action for `subtask_update` and `project_brief_update` proposals.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposalM1Action {
    Apply,
    Dismiss,
}

impl_str_enum!(ProposalM1Action, "proposal M1 action", {
    Apply => "apply",
    Dismiss => "dismiss",
});

/// Review/lifecycle decision for a Project Skill.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewSkillAction {
    Approve,
    Activate,
    Disable,
    Reject,
}

impl_str_enum!(ReviewSkillAction, "review skill action", {
    Approve => "approve",
    Activate => "activate",
    Disable => "disable",
    Reject => "reject",
});

/// Execution mode for Milestone 2 `POST /api/projects/proposals/:prop_id/execute`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecuteProposalMode {
    SaveDraft,
    Send,
    ApplySubtask,
    ApplyBrief,
    ApplySkillUpdate,
    Dismiss,
}

impl_str_enum!(ExecuteProposalMode, "execute proposal mode", {
    SaveDraft => "save_draft",
    Send => "send",
    ApplySubtask => "apply_subtask",
    ApplyBrief => "apply_brief",
    ApplySkillUpdate => "apply_skill_update",
    Dismiss => "dismiss",
});

// ── Core DTOs ──────────────────────────────────────────────────────────────────

/// Summary view of a Project with aggregated counts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectSummaryDto {
    pub id: String,
    pub user_id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub living_brief: String,
    pub status: ProjectStatus,
    pub review_status: ReviewStatus,
    pub confidence: f64,
    #[serde(default)]
    pub ai_rationale: String,
    pub color: String,
    pub created_by: String,
    pub last_activity_at: String,
    pub created_at: String,
    pub updated_at: String,
    #[serde(default)]
    pub subtask_count: i64,
    #[serde(default)]
    pub email_count: i64,
    #[serde(default)]
    pub needs_review_count: i64,
    #[serde(default)]
    pub overdue_subtask_count: i64,
}

/// Attachment metadata surfaced inline inside a Project's linked emails.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectLinkedAttachmentDto {
    pub id: String,
    pub email_id: String,
    pub sha256: String,
    pub original_filename: String,
    pub mime_type: String,
    pub byte_size: i64,
    #[serde(default)]
    pub is_inline: bool,
    #[serde(default)]
    pub ocr_status: Option<String>,
    #[serde(default)]
    pub ocr_text: Option<String>,
    #[serde(default)]
    pub ai_summary: Option<String>,
}

/// Email linked to a Project (and optional Subtask) with inline preview & attachments.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectLinkedEmailDto {
    pub link_id: String,
    pub project_id: String,
    #[serde(default)]
    pub project_name: Option<String>,
    #[serde(default)]
    pub subtask_id: Option<String>,
    #[serde(default)]
    pub subtask_title: Option<String>,
    pub email_id: String,
    pub thread_id: String,
    pub account_id: String,
    pub link_source: LinkSource,
    pub review_status: ReviewStatus,
    pub confidence: f64,
    #[serde(default)]
    pub rationale: String,
    pub subject: String,
    pub from_address: String,
    #[serde(default)]
    pub from_name: String,
    #[serde(default)]
    pub snippet: String,
    #[serde(default)]
    pub ai_summary: Option<String>,
    #[serde(default)]
    pub body_plain: String,
    #[serde(default)]
    pub body_html_sanitized: Option<String>,
    pub received_at: String,
    #[serde(default)]
    pub is_sent_by_me: bool,
    #[serde(default)]
    pub has_attachments: bool,
    #[serde(default)]
    pub attachments: Vec<ProjectLinkedAttachmentDto>,
    pub created_at: String,
    pub updated_at: String,
}

/// Deliverable or ongoing workstream inside a Project.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectSubtaskDto {
    pub id: String,
    pub project_id: String,
    pub user_id: String,
    #[serde(default)]
    pub project_name: Option<String>,
    pub title: String,
    pub kind: SubtaskKind,
    pub status: SubtaskStatus,
    pub review_status: ReviewStatus,
    pub priority: Priority,
    #[serde(default)]
    pub deadline_at: Option<String>,
    #[serde(default)]
    pub living_summary: String,
    #[serde(default)]
    pub next_step: String,
    pub confidence: f64,
    #[serde(default)]
    pub ai_rationale: String,
    #[serde(default)]
    pub sort_order: i32,
    pub created_by: String,
    pub last_activity_at: String,
    #[serde(default)]
    pub completed_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    #[serde(default)]
    pub email_count: i64,
    #[serde(default)]
    pub open_action_count: i64,
    #[serde(default)]
    pub linked_emails: Vec<ProjectLinkedEmailDto>,
}

/// Stakeholder and functional role tracked for a Project.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectStakeholderDto {
    pub id: String,
    pub user_id: String,
    pub project_id: String,
    #[serde(default)]
    pub project_name: Option<String>,
    pub email_address: String,
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub organization: String,
    #[serde(default)]
    pub role_label: String,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub reference_thread_id: Option<String>,
    #[serde(default)]
    pub reference_thread_subject: Option<String>,
    pub source: String,
    pub review_status: ReviewStatus,
    pub confidence: f64,
    pub last_seen_at: String,
    pub created_at: String,
    pub updated_at: String,
}

/// Inspectable institutional memory fact or routing rule.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectMemoryFactDto {
    pub id: String,
    pub user_id: String,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub subtask_id: Option<String>,
    pub fact_type: MemoryFactType,
    pub pattern_summary: String,
    #[serde(default, alias = "structured")]
    pub structured_json: Value,
    pub weight: f64,
    pub created_from: String,
    pub is_active: bool,
    pub created_at: String,
    pub updated_at: String,
}

/// Plain-language proactive cross-thread Skill playbook.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectSkillDto {
    pub id: String,
    pub user_id: String,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub project_name: Option<String>,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub trigger_criteria: String,
    pub action_type: SkillActionType,
    #[serde(default)]
    pub target_role_hint: Option<String>,
    pub action_instructions: String,
    pub status: SkillStatus,
    pub review_status: ReviewStatus,
    pub min_confidence: f64,
    #[serde(default)]
    pub times_triggered: i64,
    #[serde(default)]
    pub times_approved: i64,
    #[serde(default)]
    pub times_rejected: i64,
    pub created_by: String,
    pub created_at: String,
    pub updated_at: String,
}

/// Reviewable proposal staged by ProjectBrainService or Project Skills.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectProposalDto {
    pub id: String,
    pub user_id: String,
    pub project_id: String,
    #[serde(default)]
    pub project_name: Option<String>,
    #[serde(default)]
    pub subtask_id: Option<String>,
    #[serde(default)]
    pub subtask_title: Option<String>,
    #[serde(default)]
    pub skill_id: Option<String>,
    #[serde(default)]
    pub skill_name: Option<String>,
    #[serde(default)]
    pub trigger_email_id: Option<String>,
    #[serde(default)]
    pub trigger_email_subject: Option<String>,
    #[serde(default)]
    pub trigger_email_from: Option<String>,
    #[serde(default)]
    pub trigger_email_snippet: Option<String>,
    pub proposal_type: ProposalType,
    pub title: String,
    #[serde(default)]
    pub rationale: String,
    pub confidence: f64,
    #[serde(default, alias = "payloadJson")]
    pub payload: Value,
    pub status: ProposalStatus,
    #[serde(default)]
    pub executed_ref: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

/// Full detail view for a single Project.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectDetailDto {
    pub project: ProjectSummaryDto,
    #[serde(default)]
    pub subtasks: Vec<ProjectSubtaskDto>,
    #[serde(default)]
    pub unassigned_emails: Vec<ProjectLinkedEmailDto>,
    #[serde(default)]
    pub stakeholders: Vec<ProjectStakeholderDto>,
    #[serde(default)]
    pub memory_facts: Vec<ProjectMemoryFactDto>,
    #[serde(default)]
    pub skills: Vec<ProjectSkillDto>,
    #[serde(default)]
    pub proposals: Vec<ProjectProposalDto>,
}

/// Unified queue of items awaiting user review across all Projects.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectReviewQueueDto {
    #[serde(default)]
    pub total_count: i64,
    #[serde(default)]
    pub proposals: Vec<ProjectProposalDto>,
    #[serde(default)]
    pub suggested_projects: Vec<ProjectSummaryDto>,
    #[serde(default)]
    pub suggested_subtasks: Vec<ProjectSubtaskDto>,
    #[serde(default)]
    pub pending_links: Vec<ProjectLinkedEmailDto>,
    #[serde(default)]
    pub pending_stakeholders: Vec<ProjectStakeholderDto>,
    #[serde(default)]
    pub suggested_skills: Vec<ProjectSkillDto>,
}

/// Server-side grouped Project/Subtask agenda bucket for `My Day`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MyDayProjectGroupDto {
    pub project_id: String,
    pub project_name: String,
    pub project_color: String,
    #[serde(default)]
    pub subtask_id: Option<String>,
    pub subtask_title: String,
    pub subtask_kind: SubtaskKind,
    #[serde(default)]
    pub subtask_status: Option<SubtaskStatus>,
    #[serde(default)]
    pub next_step: String,
    #[serde(default)]
    pub needs_review: bool,
    #[serde(default)]
    pub earliest_deadline: Option<String>,
    pub max_priority: Priority,
    #[serde(default)]
    pub email_count: i64,
    #[serde(default)]
    pub action_count: i64,
    #[serde(default)]
    pub actions: Vec<ActionItemDto>,
}

// ── Typed Proposal Payloads (Spec §6.7) ────────────────────────────────────────

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubtaskUpdateProposalPayload {
    #[serde(default)]
    pub proposed_summary: Option<String>,
    #[serde(default)]
    pub proposed_next_step: Option<String>,
    #[serde(default)]
    pub proposed_deadline_at: Option<String>,
    #[serde(default)]
    pub proposed_status: Option<SubtaskStatus>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectBriefUpdateProposalPayload {
    pub proposed_brief: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DraftEmailProposalPayload {
    #[serde(default)]
    pub account_id: Option<String>,
    #[serde(default = "default_draft_mode")]
    pub mode: String,
    #[serde(default)]
    pub reply_to_email_id: Option<String>,
    #[serde(default)]
    pub reference_thread_id: Option<String>,
    #[serde(default)]
    pub to: Vec<EmailAddressDto>,
    #[serde(default)]
    pub cc: Vec<EmailAddressDto>,
    pub subject: String,
    pub body_markdown: String,
    #[serde(default)]
    pub target_role: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillUpdateProposalPayload {
    pub target_skill_id: String,
    #[serde(default)]
    pub proposed_name: Option<String>,
    #[serde(default)]
    pub proposed_trigger_criteria: Option<String>,
    #[serde(default)]
    pub proposed_action_instructions: Option<String>,
    #[serde(default)]
    pub proposed_target_role_hint: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AlertProposalPayload {
    #[serde(default)]
    pub severity: String,
    pub summary: String,
    #[serde(default)]
    pub recommended_action: String,
}

// ── Requests & Responses ───────────────────────────────────────────────────────

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateProjectRequest {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub living_brief: Option<String>,
    #[serde(default)]
    pub color: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateProjectRequest {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub living_brief: Option<String>,
    #[serde(default)]
    pub status: Option<ProjectStatus>,
    #[serde(default)]
    pub color: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MergeProjectRequest {
    pub target_project_id: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateSubtaskRequest {
    pub title: String,
    #[serde(default)]
    pub kind: Option<SubtaskKind>,
    #[serde(default)]
    pub status: Option<SubtaskStatus>,
    #[serde(default)]
    pub priority: Option<Priority>,
    #[serde(default)]
    pub deadline_at: Option<String>,
    #[serde(default)]
    pub living_summary: Option<String>,
    #[serde(default)]
    pub next_step: Option<String>,
    #[serde(default)]
    pub sort_order: Option<i32>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateSubtaskRequest {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub kind: Option<SubtaskKind>,
    #[serde(default)]
    pub status: Option<SubtaskStatus>,
    #[serde(default)]
    pub priority: Option<Priority>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_double_option"
    )]
    pub deadline_at: Option<Option<String>>,
    #[serde(default)]
    pub living_summary: Option<String>,
    #[serde(default)]
    pub next_step: Option<String>,
    #[serde(default)]
    pub sort_order: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompleteSubtaskRequest {
    #[serde(default = "default_true")]
    pub complete_linked_actions: bool,
}

impl Default for CompleteSubtaskRequest {
    fn default() -> Self {
        Self {
            complete_linked_actions: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MergeSubtaskRequest {
    pub target_subtask_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManualLinkEmailRequest {
    pub email_id: String,
    #[serde(default)]
    pub subtask_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewLinkRequest {
    pub action: ReviewLinkAction,
    #[serde(default)]
    pub target_project_id: Option<String>,
    #[serde(default)]
    pub target_subtask_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewDecisionRequest {
    pub action: ReviewDecisionAction,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApplyProposalRequest {
    pub action: ProposalM1Action,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BulkApproveReviewRequest {
    #[serde(default)]
    pub min_confidence: Option<f64>,
    #[serde(default)]
    pub project_ids: Vec<String>,
    #[serde(default)]
    pub subtask_ids: Vec<String>,
    #[serde(default)]
    pub link_ids: Vec<String>,
    #[serde(default)]
    pub stakeholder_ids: Vec<String>,
    #[serde(default)]
    pub skill_ids: Vec<String>,
    #[serde(default)]
    pub proposal_ids: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BulkApproveResponse {
    #[serde(default)]
    pub approved_projects: usize,
    #[serde(default)]
    pub approved_subtasks: usize,
    #[serde(default)]
    pub approved_links: usize,
    #[serde(default)]
    pub approved_stakeholders: usize,
    #[serde(default)]
    pub approved_skills: usize,
    #[serde(default)]
    pub applied_proposals: usize,
    #[serde(default)]
    pub total_approved: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpsertStakeholderRequest {
    pub email_address: String,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub organization: Option<String>,
    #[serde(default)]
    pub role_label: Option<String>,
    #[serde(default)]
    pub notes: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_double_option"
    )]
    pub reference_thread_id: Option<Option<String>>,
    #[serde(default)]
    pub approve: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateMemoryFactRequest {
    #[serde(default)]
    pub subtask_id: Option<String>,
    pub fact_type: MemoryFactType,
    pub pattern_summary: String,
    #[serde(default, alias = "structured")]
    pub structured_json: Option<Value>,
    #[serde(default)]
    pub weight: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateMemoryFactRequest {
    #[serde(default)]
    pub fact_type: Option<MemoryFactType>,
    #[serde(default)]
    pub pattern_summary: Option<String>,
    #[serde(default, alias = "structured")]
    pub structured_json: Option<Value>,
    #[serde(default)]
    pub weight: Option<f64>,
    #[serde(default)]
    pub is_active: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateSkillRequest {
    #[serde(default)]
    pub project_id: Option<String>,
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    pub trigger_criteria: String,
    pub action_type: SkillActionType,
    #[serde(default)]
    pub target_role_hint: Option<String>,
    pub action_instructions: String,
    #[serde(default)]
    pub min_confidence: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateSkillRequest {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub trigger_criteria: Option<String>,
    #[serde(default)]
    pub action_type: Option<SkillActionType>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_double_option"
    )]
    pub target_role_hint: Option<Option<String>>,
    #[serde(default)]
    pub action_instructions: Option<String>,
    #[serde(default)]
    pub status: Option<SkillStatus>,
    #[serde(default)]
    pub min_confidence: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewSkillRequest {
    pub action: ReviewSkillAction,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecuteProposalRequest {
    pub mode: ExecuteProposalMode,
    #[serde(default)]
    pub edited_payload: Option<Value>,
    #[serde(default)]
    pub updated_skill_instructions: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoverProjectsRequest {
    #[serde(default)]
    pub days: Option<u32>,
    #[serde(default)]
    pub all_mail: bool,
    #[serde(default)]
    pub include_previously_skipped: bool,
    #[serde(default)]
    pub max_threads: Option<usize>,
    #[serde(default)]
    pub account_id: Option<String>,
}

/// Live pre-scan breakdown accounting for 100% of non-trashed emails in the selected window.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveryPreviewDto {
    #[serde(default)]
    pub days: Option<u32>,
    #[serde(default)]
    pub all_mail: bool,
    #[serde(default)]
    pub include_previously_skipped: bool,
    #[serde(default)]
    pub total_emails_in_window: usize,
    #[serde(default)]
    pub eligible_emails: usize,
    #[serde(default)]
    pub eligible_threads: usize,
    #[serde(default)]
    pub already_linked_emails: usize,
    #[serde(default)]
    pub dismissed_or_archived_emails: usize,
    #[serde(default)]
    pub excluded_noise_emails: usize,
    #[serde(default)]
    pub pending_analysis_emails: usize,
    #[serde(default)]
    pub previously_skipped_emails: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveryStatusDto {
    #[serde(default)]
    pub running: bool,
    #[serde(default)]
    pub phase: String,
    #[serde(default)]
    pub total_threads: usize,
    #[serde(default)]
    pub processed_threads: usize,
    #[serde(default)]
    pub total_emails: usize,
    #[serde(default)]
    pub processed_emails: usize,
    #[serde(default)]
    pub total_emails_in_window: usize,
    #[serde(default)]
    pub already_linked_emails: usize,
    #[serde(default)]
    pub dismissed_or_archived_emails: usize,
    #[serde(default)]
    pub excluded_noise_emails: usize,
    #[serde(default)]
    pub pending_analysis_emails: usize,
    #[serde(default)]
    pub previously_skipped_emails: usize,
    #[serde(default)]
    pub no_project_emails: usize,
    #[serde(default)]
    pub discovered_projects: usize,
    #[serde(default)]
    pub discovered_subtasks: usize,
    #[serde(default)]
    pub linked_emails: usize,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub started_at: Option<String>,
    #[serde(default)]
    pub finished_at: Option<String>,
}
