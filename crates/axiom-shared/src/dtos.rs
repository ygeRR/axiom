use crate::models::{
    AccountType, ActionKind, ActionStatus, AuditLogEntry, ChannelKind, Classification, ComposeMode,
    ContactPolicy, OutboundStatus, Priority, ProviderKind, PublicUser, QueueLane, Sentiment,
    TaskPriority, UserRole,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

pub mod error_code {
    pub const UNAUTHORIZED: &str = "UNAUTHORIZED";
    pub const FORBIDDEN: &str = "FORBIDDEN";
    pub const SETUP_ALREADY_COMPLETED: &str = "SETUP_ALREADY_COMPLETED";
    pub const INVALID_CREDENTIALS: &str = "INVALID_CREDENTIALS";
    pub const SSRF_BLOCKED: &str = "SSRF_BLOCKED";
    pub const NOT_FOUND: &str = "NOT_FOUND";
    pub const CONFLICT: &str = "CONFLICT";
    pub const VALIDATION_ERROR: &str = "VALIDATION_ERROR";
    pub const INTERNAL_ERROR: &str = "INTERNAL_ERROR";
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApiErrorResponse {
    pub error: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<String>,
}

// ── System, Health, Version, i18n ──────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct OnboardingStatusDto {
    pub has_llm_provider: bool,
    pub has_email_account: bool,
    pub rag_ready: bool,
    pub has_notification_channel: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HealthResponse {
    pub status: String,
    pub version: String,
    pub db_ok: bool,
    pub uptime_secs: u64,
    pub onboarding: OnboardingStatusDto,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VersionResponse {
    pub version: String,
    pub app_name: String,
    pub license: String,
    pub copyright: String,
    pub repository: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShutdownResponse {
    pub success: bool,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateStatusDto {
    pub current_version: String,
    #[serde(default)]
    pub current_exe_sha256: Option<String>,
    #[serde(default)]
    pub latest_tag: Option<String>,
    #[serde(default)]
    pub latest_commit_sha: Option<String>,
    pub update_available: bool,
    pub can_self_update: bool,
    #[serde(default)]
    pub cannot_update_reason: Option<String>,
    #[serde(default)]
    pub asset_name: Option<String>,
    #[serde(default)]
    pub asset_size_bytes: Option<u64>,
    #[serde(default)]
    pub expected_sha256: Option<String>,
    #[serde(default)]
    pub release_notes: Option<String>,
    #[serde(default)]
    pub release_url: Option<String>,
    #[serde(default)]
    pub published_at: Option<String>,
    #[serde(default)]
    pub checked_at: Option<String>,
    #[serde(default)]
    pub ai_busy_tasks: usize,
    #[serde(default)]
    pub check_error: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApplyUpdateRequest {
    #[serde(default)]
    pub expected_tag: Option<String>,
    #[serde(default)]
    pub force_while_busy: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApplyUpdateResponse {
    pub updated: bool,
    pub restart_initiated: bool,
    pub installed_tag: String,
    pub sha256: String,
    #[serde(default)]
    pub updated_lang_packs: usize,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LanguageMeta {
    pub code: String,
    pub name: String,
    pub native_name: String,
    pub direction: String,
    pub version: String,
    pub authors: Vec<String>,
    pub source: String,
    pub key_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LanguagesResponse {
    pub languages: Vec<LanguageMeta>,
    pub langs_dir: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NormalizedLanguagePack {
    #[serde(rename = "_meta")]
    pub meta: LanguageMeta,
    pub strings: BTreeMap<String, String>,
}

// ── Auth, Sessions, Users ──────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetupStatusResponse {
    pub needs_setup: bool,
    pub user_count: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetupRequest {
    pub username: String,
    #[serde(default)]
    pub display_name: Option<String>,
    pub password: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoginRequest {
    pub username: String,
    pub password: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RefreshRequest {
    #[serde(default)]
    pub refresh_token: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthResponse {
    pub access_token: String,
    pub refresh_token: String,
    pub expires_at: String,
    pub user: PublicUser,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MeResponse {
    pub user: Option<PublicUser>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamTicketResponse {
    pub ticket: String,
    pub expires_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangePasswordRequest {
    pub old_password: String,
    pub new_password: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateUserRequest {
    pub username: String,
    #[serde(default)]
    pub display_name: Option<String>,
    pub role: UserRole,
    pub password: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateUserRequest {
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub role: Option<UserRole>,
    #[serde(default)]
    pub password: Option<String>,
}

// ── Audit & Storage Integrity ──────────────────────────────────────────────────

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditLogsQuery {
    #[serde(default)]
    pub action: Option<String>,
    #[serde(default)]
    pub entity_type: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub offset: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditLogsResponse {
    pub logs: Vec<AuditLogEntry>,
    pub total: i64,
    pub limit: usize,
    pub offset: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectorHealthDto {
    pub id: String,
    pub email_address: String,
    pub display_name: String,
    pub provider_type: AccountType,
    pub is_enabled: bool,
    pub last_sync_at: Option<String>,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OwaProfileHealthDto {
    pub account_id: String,
    pub email_address: String,
    pub profile_exists: bool,
    pub has_devtools_port: bool,
    pub active_session: bool,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct OwaEnvironmentHealthDto {
    pub browser_detected: bool,
    pub browser_path: Option<String>,
    pub profiles_root_exists: bool,
    pub profiles_root_writable: bool,
    pub owa_accounts_count: usize,
    pub profiles: Vec<OwaProfileHealthDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StorageIntegrityReport {
    pub status: String,
    pub db_integrity_ok: bool,
    pub cas_root_exists: bool,
    pub cas_root_writable: bool,
    pub total_cas_blobs: i64,
    pub missing_blob_files: i64,
    #[serde(default)]
    pub corrupt_blob_files: i64,
    #[serde(default)]
    pub unreferenced_cas_blobs: i64,
    pub orphan_disk_files: i64,
    pub orphan_examples: Vec<String>,
    #[serde(default)]
    pub connectors: Vec<ConnectorHealthDto>,
    #[serde(default)]
    pub owa_health: Option<OwaEnvironmentHealthDto>,
    pub checked_at: String,
}

// ── Canonical WebSocket Envelope ───────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WsEnvelope {
    pub event: String,
    pub payload: Value,
    pub timestamp: String,
}

// ── AI Providers & Model Discovery / Pull (M2) ─────────────────────────────────

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LlmProviderDto {
    pub id: String,
    pub name: String,
    pub provider_kind: ProviderKind,
    pub base_url: String,
    pub has_api_key: bool,
    pub api_key_preview: Option<String>,
    pub chat_model: String,
    pub vision_model: Option<String>,
    pub embedding_model: Option<String>,
    #[serde(default)]
    pub thinking_effort: Option<String>,
    pub is_default: bool,
    #[serde(default)]
    pub is_embedding_default: bool,
    pub temperature: f64,
    pub timeout_secs: u32,
    pub max_retries: u32,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateProviderRequest {
    pub name: String,
    pub provider_kind: ProviderKind,
    pub base_url: String,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub chat_model: String,
    #[serde(default)]
    pub vision_model: Option<String>,
    #[serde(default)]
    pub embedding_model: Option<String>,
    #[serde(default)]
    pub thinking_effort: Option<String>,
    #[serde(default)]
    pub is_default: bool,
    #[serde(default)]
    pub is_embedding_default: Option<bool>,
    #[serde(default)]
    pub apply_to_all_mailboxes: Option<bool>,
    #[serde(default)]
    pub temperature: Option<f64>,
    #[serde(default)]
    pub timeout_secs: Option<u32>,
    #[serde(default)]
    pub max_retries: Option<u32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateProviderRequest {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub provider_kind: Option<ProviderKind>,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub clear_api_key: Option<bool>,
    #[serde(default)]
    pub chat_model: Option<String>,
    #[serde(default)]
    pub vision_model: Option<String>,
    #[serde(default)]
    pub embedding_model: Option<String>,
    #[serde(default)]
    pub thinking_effort: Option<String>,
    #[serde(default)]
    pub is_default: Option<bool>,
    #[serde(default)]
    pub is_embedding_default: Option<bool>,
    #[serde(default)]
    pub apply_to_all_mailboxes: Option<bool>,
    #[serde(default)]
    pub temperature: Option<f64>,
    #[serde(default)]
    pub timeout_secs: Option<u32>,
    #[serde(default)]
    pub max_retries: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UseDefaultEverywhereResponseDto {
    pub cleared_accounts: usize,
    pub cancelled_tasks: usize,
    pub requeued_emails: usize,
}

pub fn default_apply_to_all_mailboxes_on_edit(
    is_already_default: bool,
    overridden_mailbox_count: usize,
) -> bool {
    !is_already_default || overridden_mailbox_count == 0
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderHealthDto {
    pub id: String,
    pub name: String,
    pub is_default: bool,
    pub reachable: bool,
    #[serde(default)]
    pub latency_ms: Option<u64>,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderTestResultDto {
    pub success: bool,
    pub latency_ms: u64,
    pub model: String,
    #[serde(default)]
    pub response: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoverModelsRequest {
    pub base_url: String,
    #[serde(default)]
    pub provider_kind: Option<ProviderKind>,
    #[serde(default)]
    pub api_key: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveredModelDto {
    pub id: String,
    #[serde(default)]
    pub display_name: Option<String>,
    pub kind: String,
    pub loaded: bool,
    #[serde(default)]
    pub context_length: Option<u32>,
    #[serde(default)]
    pub effort_adjustable: bool,
    #[serde(default)]
    pub default_effort: Option<String>,
    #[serde(default)]
    pub available_efforts: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelEffortQueryRequest {
    #[serde(default)]
    pub executable: Option<String>,
    pub model: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ModelEffortDto {
    pub model: String,
    pub adjustable: bool,
    #[serde(default)]
    pub current: Option<String>,
    #[serde(default)]
    pub available: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct DiscoverModelsResponse {
    pub models: Vec<DiscoveredModelDto>,
    pub llm_models: Vec<String>,
    pub embedding_models: Vec<String>,
    pub vision_models: Vec<String>,
    pub normalized_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullModelRequest {
    pub base_url: String,
    pub model: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullProgressEvent {
    pub status: String,
    pub model: String,
    pub message: String,
    pub percent: u8,
    pub layer_count: usize,
    pub total_bytes: u64,
    pub completed_bytes: u64,
}

// ── 3-Lane AI Queue (M2) ──────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActiveTaskView {
    pub id: String,
    pub lane: QueueLane,
    #[serde(rename = "type")]
    pub task_type: String,
    pub priority: TaskPriority,
    pub description: String,
    pub username: String,
    pub started_at: u64,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueuedTaskView {
    pub id: String,
    pub lane: QueueLane,
    #[serde(rename = "type")]
    pub task_type: String,
    pub priority: TaskPriority,
    pub description: String,
    pub username: String,
    pub created_at: u64,
    pub wait_time_ms: u64,
    pub position: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct QueueMetricsView {
    pub total_processed: u64,
    pub total_cancelled: u64,
    pub avg_wait_time_ms: u64,
}

fn default_queue_concurrency_two() -> usize {
    2
}

fn default_queue_concurrency_one() -> usize {
    1
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueueStatusReport {
    pub is_busy: bool,
    pub total_active: usize,
    pub total_queued: usize,
    #[serde(default = "default_queue_concurrency_two")]
    pub generation_concurrency: usize,
    #[serde(default = "default_queue_concurrency_two")]
    pub embedding_concurrency: usize,
    #[serde(default = "default_queue_concurrency_one")]
    pub ocr_vision_concurrency: usize,
    pub active_generations: Vec<ActiveTaskView>,
    pub active_embeddings: Vec<ActiveTaskView>,
    pub active_ocr_vision: Vec<ActiveTaskView>,
    pub queued_generations: Vec<QueuedTaskView>,
    pub queued_embeddings: Vec<QueuedTaskView>,
    pub queued_ocr_vision: Vec<QueuedTaskView>,
    pub metrics: QueueMetricsView,
}

impl Default for QueueStatusReport {
    fn default() -> Self {
        Self {
            is_busy: false,
            total_active: 0,
            total_queued: 0,
            generation_concurrency: 2,
            embedding_concurrency: 2,
            ocr_vision_concurrency: 1,
            active_generations: Vec::new(),
            active_embeddings: Vec::new(),
            active_ocr_vision: Vec::new(),
            queued_generations: Vec::new(),
            queued_embeddings: Vec::new(),
            queued_ocr_vision: Vec::new(),
            metrics: QueueMetricsView::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueueConcurrencyUpdateRequest {
    pub lane: QueueLane,
    pub limit: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueueConcurrencyUpdateResponse {
    pub success: bool,
    pub lane: QueueLane,
    pub limit: usize,
    pub generation_concurrency: usize,
    pub embedding_concurrency: usize,
    pub ocr_vision_concurrency: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CancelQueueTaskRequest {
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CancelQueueTaskResponse {
    pub success: bool,
    pub task_id: String,
    pub cancelled: bool,
    pub message: String,
}

// ── Attachments, OCR & Forensics (M2) ─────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentLinkedEmailDto {
    pub email_id: String,
    pub attachment_id: String,
    pub original_filename: String,
    pub subject: String,
    pub from_address: String,
    pub received_at: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentMetadataDto {
    pub sha256: String,
    pub original_filename: String,
    pub mime_type: String,
    pub byte_size: i64,
    pub page_count: Option<i64>,
    pub ocr_status: String,
    pub extracted_text_chars: usize,
    pub anomaly_category: Option<String>,
    pub anomaly_severity: Option<String>,
    pub anomaly_reason: Option<String>,
    pub rotated_pages: Value,
    pub created_at: String,
    pub updated_at: String,
    pub linked_emails: Vec<AttachmentLinkedEmailDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SignedMediaUrlDto {
    pub url: String,
    pub sha256: String,
    pub filename: String,
    pub mime_type: String,
    pub expires_at: i64,
    pub expires_in_seconds: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentTextDto {
    pub sha256: String,
    pub ocr_status: String,
    pub text: Option<String>,
    pub original_text: Option<String>,
    pub ocr_text: Option<String>,
    pub edited_text: Option<String>,
    pub text_chars: usize,
    pub anomaly_category: Option<String>,
    pub anomaly_severity: Option<String>,
    pub anomaly_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateAttachmentTextRequest {
    #[serde(alias = "text")]
    pub edited_text: String,
    #[serde(default)]
    pub dismiss_anomaly: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PdfPageThumbnailDto {
    pub page_number: usize,
    pub image_base64: String,
    pub current_pdf_rotation: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentPagesResponseDto {
    pub sha256: String,
    pub page_count: usize,
    pub pages: Vec<PdfPageThumbnailDto>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RotatePdfRequest {
    pub rotations: BTreeMap<String, i32>,
    #[serde(default)]
    pub re_ocr: Option<bool>,
    #[serde(default)]
    pub email_attachment_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RotatePdfResponseDto {
    pub success: bool,
    pub old_sha256: String,
    pub new_sha256: String,
    pub page_count: usize,
    pub applied_count: usize,
    pub re_ocr_pages: Vec<usize>,
    pub ocr_status: String,
    pub extracted_text_chars: usize,
    pub anomaly_category: Option<String>,
    pub anomaly_severity: Option<String>,
    pub anomaly_reason: Option<String>,
}

// ── Hybrid RAG (M2) ───────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RagSearchHit {
    pub chunk_id: String,
    pub email_id: Option<String>,
    pub account_id: String,
    pub source_type: String,
    pub source_id: String,
    pub chunk_index: i32,
    pub title: String,
    pub sender: String,
    pub received_at: String,
    pub content_text: String,
    pub rrf_score: f64,
    pub vector_score: Option<f32>,
    pub fts_rank: Option<usize>,
}

// ── Email Accounts, OAuth2 & OWA CDP (M3) ──────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EmailAccountDto {
    pub id: String,
    pub user_id: String,
    pub provider_type: AccountType,
    pub email_address: String,
    pub display_name: String,
    pub has_credentials: bool,
    pub has_smtp_config: bool,
    pub selected_folders: Vec<String>,
    pub initial_sync_days: u32,
    pub poll_interval_secs: u32,
    pub two_way_sync: bool,
    pub auto_draft_replies: bool,
    pub custom_prompt: Option<String>,
    pub llm_provider_id: Option<String>,
    pub is_enabled: bool,
    pub last_sync_at: Option<String>,
    pub last_error: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateAccountRequest {
    pub provider_type: AccountType,
    pub email_address: String,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub credentials: Value,
    #[serde(default)]
    pub smtp_config: Option<Value>,
    #[serde(default)]
    pub selected_folders: Option<Vec<String>>,
    #[serde(default)]
    pub initial_sync_days: Option<u32>,
    #[serde(default)]
    pub poll_interval_secs: Option<u32>,
    #[serde(default)]
    pub two_way_sync: Option<bool>,
    #[serde(default)]
    pub auto_draft_replies: Option<bool>,
    #[serde(default)]
    pub custom_prompt: Option<String>,
    #[serde(default)]
    pub llm_provider_id: Option<String>,
    #[serde(default)]
    pub is_enabled: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateAccountRequest {
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub email_address: Option<String>,
    #[serde(default)]
    pub credentials: Option<Value>,
    #[serde(default)]
    pub smtp_config: Option<Value>,
    #[serde(default)]
    pub clear_smtp_config: Option<bool>,
    #[serde(default)]
    pub selected_folders: Option<Vec<String>>,
    #[serde(default)]
    pub initial_sync_days: Option<u32>,
    #[serde(default)]
    pub poll_interval_secs: Option<u32>,
    #[serde(default)]
    pub two_way_sync: Option<bool>,
    #[serde(default)]
    pub auto_draft_replies: Option<bool>,
    #[serde(default)]
    pub custom_prompt: Option<String>,
    #[serde(default)]
    pub llm_provider_id: Option<String>,
    #[serde(default)]
    pub is_enabled: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TestAccountCredentialsRequest {
    pub provider_type: AccountType,
    #[serde(default)]
    pub email_address: Option<String>,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub credentials: Value,
    #[serde(default)]
    pub smtp_config: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountTestResultDto {
    pub success: bool,
    pub message: String,
    #[serde(default)]
    pub folders_count: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MailFolderDto {
    pub id: String,
    pub name: String,
    pub display_name: String,
    #[serde(default)]
    pub total_count: Option<u64>,
    #[serde(default)]
    pub unread_count: Option<u64>,
    #[serde(default = "default_true")]
    pub selectable: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncAccountResponse {
    pub success: bool,
    pub status: String,
    pub account_id: String,
    pub synced_count: u32,
    pub skipped_count: u32,
    pub error_count: u32,
    pub message: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MicrosoftDeviceCodeRequest {
    #[serde(default)]
    pub client_id: Option<String>,
    #[serde(default)]
    pub tenant_id: Option<String>,
    #[serde(default)]
    pub oauth_base_url: Option<String>,
    #[serde(default)]
    pub graph_base_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MicrosoftDeviceCodeResponse {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub expires_in: u64,
    pub interval: u64,
    pub message: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MicrosoftPollRequest {
    pub device_code: String,
    #[serde(default)]
    pub client_id: Option<String>,
    #[serde(default)]
    pub tenant_id: Option<String>,
    #[serde(default)]
    pub oauth_base_url: Option<String>,
    #[serde(default)]
    pub graph_base_url: Option<String>,
    #[serde(default)]
    pub initial_sync_days: Option<u32>,
    #[serde(default)]
    pub display_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MicrosoftPollResponse {
    pub status: String,
    #[serde(default)]
    pub account: Option<EmailAccountDto>,
    #[serde(default)]
    pub message: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GmailAuthUrlRequest {
    #[serde(default)]
    pub client_id: Option<String>,
    #[serde(default)]
    pub client_secret: Option<String>,
    #[serde(default)]
    pub redirect_uri: Option<String>,
    #[serde(default)]
    pub oauth_base_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GmailAuthUrlResponse {
    pub auth_url: String,
    pub state: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GmailExchangeRequest {
    pub code: String,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub client_id: Option<String>,
    #[serde(default)]
    pub client_secret: Option<String>,
    #[serde(default)]
    pub redirect_uri: Option<String>,
    #[serde(default)]
    pub oauth_base_url: Option<String>,
    #[serde(default)]
    pub api_base_url: Option<String>,
    #[serde(default)]
    pub initial_sync_days: Option<u32>,
    #[serde(default)]
    pub display_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GmailExchangeResponse {
    pub status: String,
    pub account: EmailAccountDto,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OwaLoginRequest {
    #[serde(default)]
    pub owa_url: Option<String>,
    #[serde(default)]
    pub cdp_url: Option<String>,
    #[serde(default)]
    pub cdp_ws_url: Option<String>,
    #[serde(default)]
    pub browser_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OwaLoginResponse {
    pub success: bool,
    pub status: String,
    pub message: String,
    #[serde(default)]
    pub email: Option<String>,
}

// ── Emails, Threads & Safe HTML Viewer (M3) ────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EmailAddressDto {
    #[serde(default)]
    pub name: Option<String>,
    pub address: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EmailAttachmentSummaryDto {
    pub id: String,
    pub email_id: String,
    pub sha256: String,
    pub original_filename: String,
    pub mime_type: String,
    pub byte_size: i64,
    #[serde(default)]
    pub content_id: Option<String>,
    pub is_inline: bool,
    #[serde(default)]
    pub ocr_status: Option<String>,
    #[serde(default)]
    pub ocr_text: Option<String>,
    #[serde(default)]
    pub ai_summary: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EmailActionSummaryDto {
    pub id: String,
    pub kind: ActionKind,
    pub title: String,
    #[serde(default)]
    pub details: Option<String>,
    #[serde(default)]
    pub assignee: Option<String>,
    pub priority: Priority,
    pub status: ActionStatus,
    #[serde(default)]
    pub deadline_at: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EmailListQuery {
    #[serde(default)]
    pub account_id: Option<String>,
    #[serde(default)]
    pub classification: Option<String>,
    #[serde(default)]
    pub priority: Option<String>,
    #[serde(default)]
    pub is_read: Option<bool>,
    #[serde(default)]
    pub is_archived: Option<bool>,
    #[serde(default)]
    pub is_starred: Option<bool>,
    #[serde(default)]
    pub exclude_sent: Option<bool>,
    #[serde(default)]
    pub folder_name: Option<String>,
    #[serde(default)]
    pub contact_email: Option<String>,
    #[serde(default)]
    pub search: Option<String>,
    #[serde(default)]
    pub sort: Option<String>,
    #[serde(default)]
    pub limit: Option<i64>,
    #[serde(default)]
    pub offset: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EmailListItemDto {
    pub id: String,
    pub account_id: String,
    pub thread_id: String,
    pub folder_name: String,
    pub from_address: String,
    pub from_name: String,
    pub to: Vec<EmailAddressDto>,
    pub subject: String,
    pub snippet: String,
    pub is_read: bool,
    pub is_starred: bool,
    pub is_archived: bool,
    pub is_trashed: bool,
    pub is_sent_by_me: bool,
    pub received_at: String,
    pub classification: Option<Classification>,
    pub priority: Option<Priority>,
    pub sentiment: Option<Sentiment>,
    pub ai_summary: Option<String>,
    pub analysis_status: String,
    pub has_attachments: bool,
    #[serde(default)]
    pub has_draft: bool,
    pub labels: Vec<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EmailListResponseDto {
    pub emails: Vec<EmailListItemDto>,
    pub total: i64,
    pub oldest_email_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadMessageSummaryDto {
    pub id: String,
    pub thread_id: String,
    pub account_id: String,
    pub from_address: String,
    pub from_name: String,
    pub to: Vec<EmailAddressDto>,
    pub cc: Vec<EmailAddressDto>,
    pub subject: String,
    pub snippet: String,
    pub body_plain: String,
    pub body_text_clean: String,
    pub body_html_sanitized: Option<String>,
    pub body_html_adapted: Option<String>,
    pub has_remote_images: bool,
    pub allow_remote_images_for_sender: bool,
    pub is_read: bool,
    pub is_sent_by_me: bool,
    pub received_at: String,
    pub classification: Option<Classification>,
    pub priority: Option<Priority>,
    pub ai_summary: Option<String>,
    pub attachments: Vec<EmailAttachmentSummaryDto>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EmailDetailDto {
    pub id: String,
    pub account_id: String,
    pub thread_id: String,
    pub folder_name: String,
    pub provider_message_id: String,
    pub internet_message_id: Option<String>,
    pub from_address: String,
    pub from_name: String,
    pub sender_contact_id: Option<String>,
    #[serde(default)]
    pub sender_policy: Option<ContactPolicy>,
    pub to: Vec<EmailAddressDto>,
    pub cc: Vec<EmailAddressDto>,
    pub bcc: Vec<EmailAddressDto>,
    pub reply_to: Option<String>,
    pub list_unsubscribe: Option<String>,
    pub subject: String,
    pub snippet: String,
    pub body_plain: String,
    pub body_text_clean: String,
    pub body_html_sanitized: Option<String>,
    pub body_html_adapted: Option<String>,
    pub has_remote_images: bool,
    pub allow_remote_images_for_sender: bool,
    pub is_read: bool,
    pub is_starred: bool,
    pub is_archived: bool,
    pub is_trashed: bool,
    pub is_sent_by_me: bool,
    pub received_at: String,
    pub classification: Option<Classification>,
    pub priority: Option<Priority>,
    pub sentiment: Option<Sentiment>,
    pub ai_summary: Option<String>,
    pub ai_analysis: Option<Value>,
    pub draft_reply: Option<String>,
    pub analysis_status: String,
    pub analysis_error: Option<String>,
    pub has_attachments: bool,
    pub labels: Vec<String>,
    pub attachments: Vec<EmailAttachmentSummaryDto>,
    pub actions: Vec<EmailActionSummaryDto>,
    pub thread: Vec<ThreadMessageSummaryDto>,
    pub created_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EmailDetailQuery {
    #[serde(default)]
    pub theme: Option<String>,
    #[serde(default)]
    pub load_remote_images: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MarkReadRequest {
    pub is_read: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MarkReadResponse {
    pub success: bool,
    pub is_read: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArchiveEmailRequest {
    #[serde(default)]
    pub archived: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArchiveEmailResponse {
    pub success: bool,
    pub is_archived: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BulkEmailActionRequest {
    pub ids: Vec<String>,
    pub action: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BulkActionResponse {
    pub success: bool,
    pub updated: usize,
    #[serde(default)]
    pub count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequeueResponseDto {
    pub queued: usize,
    pub embedding_queued: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReindexRequest {
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default, alias = "account_id")]
    pub account_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReindexResponseDto {
    pub success: bool,
    pub deleted_emails: usize,
    pub deleted_chunks: usize,
    pub reset_accounts: usize,
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub reindexed_emails: usize,
    #[serde(default)]
    pub reindexed_chunks: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadListQuery {
    #[serde(default)]
    pub account_id: Option<String>,
    #[serde(default)]
    pub folder_name: Option<String>,
    #[serde(default)]
    pub classification: Option<String>,
    #[serde(default)]
    pub is_read: Option<bool>,
    #[serde(default)]
    pub is_archived: Option<bool>,
    #[serde(default)]
    pub exclude_sent: Option<bool>,
    #[serde(default)]
    pub search: Option<String>,
    #[serde(default)]
    pub sort: Option<String>,
    #[serde(default)]
    pub limit: Option<i64>,
    #[serde(default)]
    pub offset: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadSummaryDto {
    pub id: String,
    pub thread_id: String,
    pub account_id: String,
    pub subject: String,
    pub snippet: String,
    pub participants: Vec<String>,
    pub message_count: i64,
    pub unread_count: i64,
    pub has_unread: bool,
    pub has_attachments: bool,
    #[serde(default)]
    pub has_draft: bool,
    pub max_priority: Priority,
    pub latest_received_at: String,
    pub latest_date: String,
    pub is_archived: bool,
    #[serde(default)]
    pub latest_email_id: Option<String>,
    #[serde(default)]
    pub latest_from_address: Option<String>,
    #[serde(default)]
    pub latest_from_name: Option<String>,
    #[serde(default)]
    pub latest_classification: Option<Classification>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadListResponseDto {
    pub threads: Vec<ThreadSummaryDto>,
    pub total: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadDetailDto {
    pub thread_id: String,
    pub account_id: String,
    pub subject: String,
    pub message_count: usize,
    pub participants: Vec<String>,
    pub messages: Vec<ThreadMessageSummaryDto>,
}

// ── Compose & Durable Outbound Queue (M3) ──────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecipientDto {
    #[serde(default)]
    pub name: Option<String>,
    pub address: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutboundAttachmentInput {
    pub filename: String,
    #[serde(default)]
    pub mime_type: Option<String>,
    pub content_base64: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ComposeSendRequest {
    pub account_id: String,
    pub to: Vec<RecipientDto>,
    #[serde(default)]
    pub cc: Vec<RecipientDto>,
    #[serde(default)]
    pub bcc: Vec<RecipientDto>,
    pub subject: String,
    #[serde(default)]
    pub body_markdown: String,
    #[serde(default)]
    pub body_html: Option<String>,
    #[serde(default)]
    pub attachments: Vec<OutboundAttachmentInput>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ComposeReplyRequest {
    #[serde(default)]
    pub body_markdown: String,
    #[serde(default)]
    pub body_html: Option<String>,
    #[serde(default)]
    pub reply_all: bool,
    #[serde(default)]
    pub attachments: Vec<OutboundAttachmentInput>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ComposeForwardRequest {
    pub to: Vec<RecipientDto>,
    #[serde(default)]
    pub cc: Vec<RecipientDto>,
    #[serde(default)]
    pub bcc: Vec<RecipientDto>,
    #[serde(default)]
    pub body_markdown: String,
    #[serde(default)]
    pub body_html: Option<String>,
    #[serde(default)]
    pub attachments: Vec<OutboundAttachmentInput>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveProviderDraftRequest {
    #[serde(default)]
    pub body_markdown: Option<String>,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub reply_all: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveNewDraftRequest {
    pub account_id: String,
    #[serde(default)]
    pub to: Vec<RecipientDto>,
    #[serde(default)]
    pub cc: Vec<RecipientDto>,
    #[serde(default)]
    pub subject: String,
    #[serde(default)]
    pub body_markdown: Option<String>,
    #[serde(default)]
    pub body: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DraftMode {
    #[default]
    Reply,
    ReplyAll,
    Forward,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GenerateDraftRequest {
    pub email_id: String,
    #[serde(default)]
    pub tone: Option<String>,
    #[serde(default)]
    pub instructions: Option<String>,
    #[serde(default)]
    pub current_draft: Option<String>,
    #[serde(default)]
    pub mode: Option<DraftMode>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GenerateDraftResponse {
    pub draft: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GenerateNewDraftRequest {
    pub account_id: String,
    #[serde(default)]
    pub to: Vec<RecipientDto>,
    #[serde(default)]
    pub cc: Vec<RecipientDto>,
    #[serde(default)]
    pub subject: String,
    #[serde(default)]
    pub tone: Option<String>,
    #[serde(default)]
    pub instructions: Option<String>,
    #[serde(default)]
    pub current_draft: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GenerateNewDraftResponse {
    #[serde(default)]
    pub subject: Option<String>,
    pub draft: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateLocalDraftRequest {
    pub body_markdown: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateLocalDraftResponse {
    pub saved: bool,
    pub has_draft: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportBackupRequest {
    #[serde(default = "default_true")]
    pub include_attachments: bool,
    #[serde(default)]
    pub encrypt_with_passphrase: bool,
    #[serde(default)]
    pub passphrase: Option<String>,
}

impl Default for ExportBackupRequest {
    fn default() -> Self {
        Self {
            include_attachments: true,
            encrypt_with_passphrase: false,
            passphrase: None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupStatsDto {
    #[serde(default)]
    pub emails: usize,
    #[serde(default)]
    pub projects: usize,
    #[serde(default)]
    pub attachments: usize,
    #[serde(default)]
    pub storage_blobs: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupManifestDto {
    pub format_version: u32,
    pub app_version: String,
    pub schema_version: i64,
    pub created_at: String,
    pub encrypted_master_key: bool,
    pub includes_attachments: bool,
    #[serde(default)]
    pub stats: BackupStatsDto,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportBackupResponseDto {
    pub staged: bool,
    pub restart_initiated: bool,
    pub backup_created_at: String,
    pub stats: BackupStatsDto,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ComposeQueuedResponse {
    pub id: String,
    pub pending_id: String,
    pub undo_delay: u32,
    pub status: OutboundStatus,
    pub send_after_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingOutboundDto {
    pub id: String,
    pub pending_id: String,
    pub account_id: String,
    pub mode: ComposeMode,
    pub to: Vec<RecipientDto>,
    pub subject: String,
    pub status: OutboundStatus,
    pub send_after_at: String,
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CancelComposeResponse {
    pub success: bool,
    pub status: OutboundStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveDraftResponse {
    pub success: bool,
    #[serde(default)]
    pub provider_draft_id: Option<String>,
    pub folder_name: String,
}

// ── Contacts CRM, Filter Rules & Templates (M3) ────────────────────────────────

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContactsQuery {
    #[serde(default)]
    pub search: Option<String>,
    #[serde(default)]
    pub policy: Option<String>,
    #[serde(default)]
    pub limit: Option<i64>,
    #[serde(default)]
    pub offset: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContactDto {
    pub id: String,
    pub user_id: String,
    pub account_id: Option<String>,
    pub email_address: String,
    pub display_name: Option<String>,
    pub organization: Option<String>,
    pub policy: ContactPolicy,
    pub allow_remote_images: bool,
    pub unsubscribe_url: Option<String>,
    pub email_count: i64,
    pub avg_priority: f64,
    pub last_contacted_at: Option<String>,
    pub topics: Vec<String>,
    pub notes: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContactsListResponseDto {
    pub contacts: Vec<ContactDto>,
    pub total: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetSenderPolicyRequest {
    pub email_address: String,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub account_id: Option<String>,
    pub policy: ContactPolicy,
    #[serde(default)]
    pub archive_existing_unread: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateContactRequest {
    #[serde(default)]
    pub policy: Option<ContactPolicy>,
    #[serde(default)]
    pub allow_remote_images: Option<bool>,
    #[serde(default)]
    pub notes: Option<String>,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub organization: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnsubscribeResponse {
    pub success: bool,
    pub message: String,
    pub policy: ContactPolicy,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PurgeContactResponse {
    pub success: bool,
    pub emails_deleted: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FilterRuleDto {
    pub id: String,
    pub user_id: String,
    pub account_id: Option<String>,
    pub priority_order: i32,
    pub condition_type: String,
    pub condition_value: String,
    pub action_type: String,
    pub action_value: Option<String>,
    pub is_enabled: bool,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateRuleRequest {
    #[serde(default)]
    pub account_id: Option<String>,
    #[serde(default)]
    pub priority_order: Option<i32>,
    pub condition_type: String,
    pub condition_value: String,
    pub action_type: String,
    #[serde(default)]
    pub action_value: Option<String>,
    #[serde(default)]
    pub is_enabled: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateRuleRequest {
    #[serde(default)]
    pub account_id: Option<String>,
    #[serde(default)]
    pub priority_order: Option<i32>,
    #[serde(default)]
    pub condition_type: Option<String>,
    #[serde(default)]
    pub condition_value: Option<String>,
    #[serde(default)]
    pub action_type: Option<String>,
    #[serde(default)]
    pub action_value: Option<String>,
    #[serde(default)]
    pub is_enabled: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EmailTemplateDto {
    pub id: String,
    pub user_id: String,
    pub account_id: Option<String>,
    pub name: String,
    pub subject: String,
    pub body_markdown: String,
    pub shortcut: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateTemplateRequest {
    #[serde(default)]
    pub account_id: Option<String>,
    pub name: String,
    pub subject: String,
    pub body_markdown: String,
    #[serde(default)]
    pub shortcut: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateTemplateRequest {
    #[serde(default)]
    pub account_id: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub subject: Option<String>,
    #[serde(default)]
    pub body_markdown: Option<String>,
    #[serde(default)]
    pub shortcut: Option<String>,
}

// ── Agentic RAG Chat & Reports (M4) ────────────────────────────────────────────

pub(crate) fn deserialize_double_option<'de, T, D>(
    deserializer: D,
) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Deserialize::deserialize(deserializer).map(Some)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatCitationDto {
    pub email_id: String,
    #[serde(default)]
    pub attachment_id: Option<String>,
    #[serde(default)]
    pub sha256: Option<String>,
    pub subject: String,
    #[serde(alias = "from")]
    pub sender: String,
    #[serde(alias = "date")]
    pub received_at: String,
    pub relevance_score: f64,
    #[serde(default)]
    pub snippet: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatToolCallDto {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub arguments: Option<Value>,
    #[serde(default)]
    pub result_preview: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatLastMessagePreviewDto {
    pub id: String,
    pub role: String,
    pub preview: String,
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatSessionDto {
    pub id: String,
    pub user_id: String,
    pub title: String,
    #[serde(default)]
    pub account_scope_id: Option<String>,
    #[serde(default)]
    pub project_scope_id: Option<String>,
    pub is_pinned: bool,
    #[serde(default)]
    pub message_count: usize,
    #[serde(default)]
    pub last_message: Option<ChatLastMessagePreviewDto>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatMessageDto {
    pub id: String,
    pub session_id: String,
    pub role: String,
    pub content: String,
    #[serde(default)]
    pub thinking_content: Option<String>,
    #[serde(default)]
    pub tool_calls: Vec<ChatToolCallDto>,
    #[serde(default)]
    pub citations: Vec<ChatCitationDto>,
    pub status: String,
    pub is_pinned: bool,
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatSessionDetailDto {
    #[serde(flatten)]
    pub session: ChatSessionDto,
    pub messages: Vec<ChatMessageDto>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateChatSessionRequest {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default, alias = "accountScope")]
    pub account_scope_id: Option<String>,
    #[serde(default, alias = "projectScope")]
    pub project_scope_id: Option<String>,
    #[serde(default)]
    pub branch_from_session_id: Option<String>,
    #[serde(default)]
    pub branch_up_to_message_id: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateChatSessionRequest {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub is_pinned: Option<bool>,
    #[serde(
        default,
        alias = "accountScope",
        deserialize_with = "deserialize_double_option"
    )]
    pub account_scope_id: Option<Option<String>>,
    #[serde(default)]
    pub clear_account_scope: Option<bool>,
    #[serde(
        default,
        alias = "projectScope",
        deserialize_with = "deserialize_double_option"
    )]
    pub project_scope_id: Option<Option<String>>,
    #[serde(default)]
    pub clear_project_scope: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SendChatMessageRequest {
    #[serde(alias = "content", alias = "message")]
    pub question: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SendChatMessageResponse {
    pub user_msg_id: String,
    pub assistant_msg_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RegenerateChatResponse {
    pub assistant_msg_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EditChatMessageRequest {
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TruncateChatRequest {
    pub from_index: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TruncateChatResponse {
    pub success: bool,
    pub deleted: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PinChatMessageResponse {
    pub success: bool,
    pub is_pinned: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatSearchMatchDto {
    pub id: String,
    pub role: String,
    pub preview: String,
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatSearchResultDto {
    pub session_id: String,
    pub title: String,
    pub matches: Vec<ChatSearchMatchDto>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ChatSseEvent {
    Buffer {
        text: String,
        #[serde(rename = "thinkingText", default)]
        thinking_text: String,
    },
    Chunk {
        text: String,
    },
    Think {
        text: String,
    },
    Phase {
        phase: String,
    },
    #[serde(rename = "tool_call_start")]
    ToolCallStart {
        id: String,
        name: String,
        #[serde(default)]
        arguments: Option<String>,
    },
    #[serde(rename = "tool_call_result")]
    ToolCallResult {
        id: String,
        name: String,
        result: String,
    },
    #[serde(rename = "document_ready")]
    DocumentReady {
        title: String,
        content: String,
        format: String,
        #[serde(rename = "downloadUrl", default)]
        download_url: Option<String>,
    },
    #[serde(rename = "title_update")]
    TitleUpdate {
        title: String,
    },
    Citations {
        citations: Vec<ChatCitationDto>,
    },
    Done {
        text: String,
        #[serde(rename = "thinkingContent", default)]
        thinking_content: Option<String>,
        #[serde(default)]
        citations: Vec<ChatCitationDto>,
    },
    Error {
        error: String,
    },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReportsExportQuery {
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default)]
    pub format: Option<String>,
    #[serde(default, alias = "account_id")]
    pub account_id: Option<String>,
    #[serde(default)]
    pub from: Option<String>,
    #[serde(default)]
    pub to: Option<String>,
}

// ── Actions Hub & SLA Reminders (M5) ───────────────────────────────────────────

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActionsQuery {
    #[serde(default, alias = "type")]
    pub kind: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub search: Option<String>,
    #[serde(default, alias = "account_id")]
    pub account_id: Option<String>,
    #[serde(default)]
    pub limit: Option<i64>,
    #[serde(default)]
    pub offset: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SlaReminderDto {
    pub id: String,
    pub user_id: String,
    pub action_item_id: Option<String>,
    pub email_id: Option<String>,
    pub remind_at: String,
    pub escalated: bool,
    pub fired_at: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActionItemDto {
    pub id: String,
    pub user_id: String,
    pub source_type: String,
    pub source_id: String,
    pub account_id: Option<String>,
    pub kind: ActionKind,
    pub title: String,
    pub details: Option<String>,
    pub assignee: Option<String>,
    pub priority: Priority,
    pub status: ActionStatus,
    pub snooze_until: Option<String>,
    pub deadline_at: Option<String>,
    pub completed_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    #[serde(default)]
    pub from_address: Option<String>,
    #[serde(default)]
    pub from_name: Option<String>,
    #[serde(default)]
    pub to_summary: Option<String>,
    #[serde(default)]
    pub email_from: Option<String>,
    #[serde(default)]
    pub email_to: Option<String>,
    #[serde(default)]
    pub email_subject: Option<String>,
    #[serde(default)]
    pub email_snippet: Option<String>,
    #[serde(default)]
    pub email_received_at: Option<String>,
    #[serde(default)]
    pub is_sent_by_me: bool,
    #[serde(default)]
    pub sla_reminders: Vec<SlaReminderDto>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActionKindCountsDto {
    pub inbound: i64,
    pub commitment: i64,
    pub follow_up: i64,
    pub overdue: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActionsListResponseDto {
    pub actions: Vec<ActionItemDto>,
    pub total: i64,
    pub counts: ActionKindCountsDto,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateActionRequest {
    pub title: String,
    #[serde(default)]
    pub details: Option<String>,
    #[serde(default)]
    pub kind: Option<ActionKind>,
    #[serde(default)]
    pub priority: Option<Priority>,
    #[serde(default)]
    pub deadline_at: Option<String>,
    #[serde(default)]
    pub account_id: Option<String>,
    #[serde(default)]
    pub email_id: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateActionRequest {
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "task")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assignee: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<Priority>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<ActionStatus>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_double_option"
    )]
    pub snooze_until: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        alias = "deadline",
        deserialize_with = "deserialize_double_option"
    )]
    pub deadline_at: Option<Option<String>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BulkActionsRequest {
    pub ids: Vec<String>,
    #[serde(default)]
    pub action: Option<String>,
    #[serde(default)]
    pub status: Option<ActionStatus>,
    #[serde(default)]
    pub snooze_until: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BulkActionsIdsRequest {
    pub ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateSlaReminderRequest {
    #[serde(alias = "deadline")]
    pub remind_at: String,
    #[serde(default)]
    pub escalated: Option<bool>,
}

// ── Notification Channels & Alerts (M5) ────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NotificationChannelDto {
    pub id: String,
    pub user_id: String,
    pub kind: ChannelKind,
    pub name: String,
    pub is_enabled: bool,
    pub has_config: bool,
    pub config_summary: Value,
    pub last_tested_at: Option<String>,
    pub last_error: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateChannelRequest {
    #[serde(alias = "type")]
    pub kind: ChannelKind,
    pub name: String,
    pub config: Value,
    #[serde(default)]
    pub is_enabled: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateChannelRequest {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub config: Option<Value>,
    #[serde(default)]
    pub is_enabled: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelTestResultDto {
    pub success: bool,
    pub message: String,
    pub tested_at: String,
    #[serde(default)]
    pub error: Option<String>,
}

// ── Dashboard & Stats (M5) ─────────────────────────────────────────────────────

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StatsQuery {
    #[serde(default, alias = "account_id")]
    pub account_id: Option<String>,
    #[serde(default)]
    pub days: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FailedAnalysisJobDto {
    pub email_id: String,
    pub subject: String,
    pub last_error: String,
    pub attempts: i64,
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnindexedEmailDto {
    pub id: String,
    pub subject: String,
    pub received_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DailyVolumePointDto {
    pub date: String,
    pub total: i64,
    pub actionable: i64,
    pub failed: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountStatsDto {
    pub id: String,
    pub email_address: String,
    pub display_name: String,
    pub provider_type: AccountType,
    pub is_enabled: bool,
    pub last_sync_at: Option<String>,
    pub last_error: Option<String>,
    pub email_count: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DashboardStatsDto {
    pub total_emails: i64,
    pub unread_emails: i64,
    pub actionable_emails: i64,
    pub spam_emails: i64,
    pub pending_analysis: i64,
    pub failed_analysis: i64,
    pub unprocessed_count: i64,
    pub pending_actions: i64,
    pub overdue_actions: i64,
    pub done_actions: i64,
    pub snoozed_actions: i64,
    pub indexed_emails: i64,
    pub embeddings_count: i64,
    pub total_rag_chunks: i64,
    pub unindexed_count: i64,
    pub today_processed: i64,
    pub today_errors: i64,
    pub account_count: i64,
    pub provider_count: i64,
    pub ai_queue_active: usize,
    pub ai_queue_queued: usize,
    pub ws_active: bool,
    pub ws_subscribers: usize,
    pub classification_breakdown: BTreeMap<String, i64>,
    pub priority_breakdown: BTreeMap<String, i64>,
    pub daily_volume: Vec<DailyVolumePointDto>,
    pub failed_analysis_jobs: Vec<FailedAnalysisJobDto>,
    pub unindexed_emails: Vec<UnindexedEmailDto>,
    pub per_account: Vec<AccountStatsDto>,
    pub period_days: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StatsSummaryDto {
    pub total_emails: i64,
    pub emails_total: i64,
    pub emails_today: i64,
    pub unread_emails: i64,
    pub spam_filtered: i64,
    pub drafts_generated: i64,
    pub errors: i64,
    pub pending_actions: i64,
    pub overdue_actions: i64,
    pub indexed_emails: i64,
    pub period_days: i64,
    pub classification_breakdown: BTreeMap<String, i64>,
    pub priority_breakdown: BTreeMap<String, i64>,
    pub daily_volume: Vec<DailyVolumePointDto>,
    pub per_account: Vec<AccountStatsDto>,
}

// ── My Day & AI Daily Executive Planner ────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DailyPlanBlockDto {
    pub time_label: String,
    pub title: String,
    pub rationale: String,
    pub priority: Priority,
    #[serde(default)]
    pub action_id: Option<String>,
    #[serde(default)]
    pub email_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DailyPlanDto {
    pub plan_date: String,
    pub executive_summary: String,
    pub top_focus: Vec<DailyPlanBlockDto>,
    pub generated_at: String,
    pub sent_via_channels: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GenerateDailyPlanRequest {
    #[serde(default)]
    pub force_regenerate: bool,
    #[serde(default)]
    pub send_notification: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CalendarEventDto {
    pub id: String,
    pub email_id: String,
    pub account_id: String,
    pub ics_uid: String,
    pub title: String,
    pub start_at: String,
    #[serde(default)]
    pub end_at: Option<String>,
    #[serde(default)]
    pub all_day: bool,
    #[serde(default)]
    pub location: Option<String>,
    #[serde(default)]
    pub organizer: Option<String>,
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MyDayResponseDto {
    pub local_date: String,
    pub unread_count: i64,
    pub today_received_count: i64,
    pub pending_analysis_count: i64,
    pub failed_analysis_count: i64,
    pub overdue_actions: Vec<ActionItemDto>,
    pub focus_today_actions: Vec<ActionItemDto>,
    pub waiting_follow_ups: Vec<ActionItemDto>,
    pub quick_reply_emails: Vec<EmailListItemDto>,
    pub accounts: Vec<AccountStatsDto>,
    pub daily_plan: Option<DailyPlanDto>,
    #[serde(default)]
    pub today_meetings: Vec<CalendarEventDto>,
    #[serde(default)]
    pub has_projects: bool,
    #[serde(default)]
    pub group_by_project: bool,
    #[serde(default)]
    pub overdue_project_groups: Vec<crate::projects::MyDayProjectGroupDto>,
    #[serde(default)]
    pub focus_project_groups: Vec<crate::projects::MyDayProjectGroupDto>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::UserSettingsDto;

    #[test]
    fn canonical_dtos_serialize_camel_case_with_expected_defaults() {
        let settings = UserSettingsDto::default();
        let val = serde_json::to_value(&settings).unwrap();
        assert_eq!(val["defaultTone"], "professional");
        assert_eq!(val["undoSendSeconds"], 5);
        assert_eq!(val["pollIntervalSecs"], 60);
        assert_eq!(val["initialSyncDays"], 30);
        assert_eq!(val["quietHoursStart"], 23);
        assert_eq!(val["quietHoursEnd"], 7);
        assert_eq!(val["digestSchedule"], "0 8 * * *");
        assert_eq!(val["retentionDays"], 90);
        assert_eq!(val["theme"], "dark");
        assert_eq!(val["language"], "en");
        assert_eq!(val["enableEveningWrapup"], true);
        assert_eq!(val["eveningWrapupHour"], 18);
        assert_eq!(val["enableProjectsAutoLearn"], false);
        assert_eq!(val["groupMyDayByProject"], false);

        let status = SetupStatusResponse {
            needs_setup: true,
            user_count: 0,
        };
        let status_json = serde_json::to_value(&status).unwrap();
        assert_eq!(status_json["needsSetup"], true);
        assert_eq!(status_json["userCount"], 0);

        let env = WsEnvelope {
            event: "pong".to_string(),
            payload: serde_json::json!({}),
            timestamp: "2026-12-05T12:00:00.000Z".to_string(),
        };
        let env_json = serde_json::to_value(&env).unwrap();
        assert_eq!(env_json["event"], "pong");
        assert!(env_json.get("timestamp").is_some());

        // Double-option test for UpdateChatSessionRequest
        let u_null: UpdateChatSessionRequest =
            serde_json::from_str(r#"{"accountScopeId": null}"#).unwrap();
        assert_eq!(u_null.account_scope_id, Some(None));
        let u_missing: UpdateChatSessionRequest = serde_json::from_str(r#"{"title": "X"}"#).unwrap();
        assert_eq!(u_missing.account_scope_id, None);
        let u_val: UpdateChatSessionRequest =
            serde_json::from_str(r#"{"accountScope": "acc-1"}"#).unwrap();
        assert_eq!(u_val.account_scope_id, Some(Some("acc-1".to_string())));

        // ExportFormat test
        use crate::models::ExportFormat;
        use std::str::FromStr;
        assert_eq!(ExportFormat::from_str("markdown").unwrap(), ExportFormat::Md);
        assert_eq!(ExportFormat::Pdf.mime_type(), "application/pdf");
    }

    #[test]
    fn phase5_m5_dtos_and_channel_kind_roundtrip() {
        use std::str::FromStr;
        assert_eq!(ChannelKind::from_str("telegram").unwrap(), ChannelKind::Telegram);
        assert_eq!(ChannelKind::from_str("discord").unwrap(), ChannelKind::Discord);
        assert_eq!(ChannelKind::from_str("slack").unwrap(), ChannelKind::Slack);
        assert_eq!(ChannelKind::from_str("webhook").unwrap(), ChannelKind::Webhook);
        assert!(ChannelKind::from_str("fcm").is_err());
        assert!(ChannelKind::from_str("push").is_err());

        let act_upd: UpdateActionRequest =
            serde_json::from_str(r#"{"task":"Call vendor","deadline":null}"#).unwrap();
        assert_eq!(act_upd.title.as_deref(), Some("Call vendor"));
        assert_eq!(act_upd.deadline_at, Some(None));

        // Omitted double-option fields must NOT serialize as `null` when marking an action done
        let mark_done = UpdateActionRequest {
            status: Some(ActionStatus::Done),
            ..Default::default()
        };
        let mark_done_json = serde_json::to_value(&mark_done).unwrap();
        assert!(
            mark_done_json.get("deadlineAt").is_none(),
            "status-only PATCH must omit deadlineAt: {mark_done_json}"
        );
        assert!(
            mark_done_json.get("snoozeUntil").is_none(),
            "status-only PATCH must omit snoozeUntil: {mark_done_json}"
        );
        let mark_done_rt: UpdateActionRequest = serde_json::from_value(mark_done_json).unwrap();
        assert_eq!(mark_done_rt.deadline_at, None);
        assert_eq!(mark_done_rt.snooze_until, None);

        // Explicit `Some(None)` must still serialize `"deadlineAt": null` so clearing works
        let clear_dl = UpdateActionRequest {
            deadline_at: Some(None),
            ..Default::default()
        };
        let clear_dl_json = serde_json::to_value(&clear_dl).unwrap();
        assert_eq!(clear_dl_json.get("deadlineAt"), Some(&serde_json::Value::Null));
        let clear_dl_rt: UpdateActionRequest = serde_json::from_value(clear_dl_json).unwrap();
        assert_eq!(clear_dl_rt.deadline_at, Some(None));

        let ch_req: CreateChannelRequest = serde_json::from_str(
            r#"{"type":"telegram","name":"Ops","config":{"botToken":"123","authorizedChatIds":[1]}}"#,
        )
        .unwrap();
        assert_eq!(ch_req.kind, ChannelKind::Telegram);
        assert_eq!(ch_req.name, "Ops");

        let reindex_old: ReindexResponseDto = serde_json::from_str(
            r#"{"success":true,"deletedEmails":4,"deletedChunks":8,"resetAccounts":1}"#,
        )
        .unwrap();
        assert_eq!(reindex_old.deleted_emails, 4);
        assert_eq!(reindex_old.reindexed_emails, 0);

        let integrity_old: StorageIntegrityReport = serde_json::from_str(
            r#"{"status":"ok","dbIntegrityOk":true,"casRootExists":true,"casRootWritable":true,"totalCasBlobs":0,"missingBlobFiles":0,"orphanDiskFiles":0,"orphanExamples":[],"checkedAt":"2026-12-05T00:00:00Z"}"#,
        )
        .unwrap();
        assert_eq!(integrity_old.corrupt_blob_files, 0);
        assert!(integrity_old.owa_health.is_none());
    }

    #[test]
    fn default_apply_to_all_mailboxes_on_edit_preserves_intentional_overrides_on_existing_default() {
        // Promoting a non-default provider to Default defaults to applying across all mailboxes
        assert!(default_apply_to_all_mailboxes_on_edit(false, 0));
        assert!(default_apply_to_all_mailboxes_on_edit(false, 2));
        // Editing an already-default provider with zero overrides still cancels/requeues cleanly
        assert!(default_apply_to_all_mailboxes_on_edit(true, 0));
        // Editing an already-default provider when custom mailbox overrides exist preserves them unless opted in
        assert!(!default_apply_to_all_mailboxes_on_edit(true, 1));
        assert!(!default_apply_to_all_mailboxes_on_edit(true, 3));
    }

    #[test]
    fn project_dtos_roundtrip_camel_case_and_enum_parsing() {
        use crate::projects::{
            LinkSource, MemoryFactType, ProjectProposalDto, ProjectStatus, ProjectSummaryDto,
            ProposalStatus, ProposalType, ReviewStatus, SkillActionType, SkillStatus, SubtaskKind,
            SubtaskStatus,
        };
        use std::str::FromStr;

        assert_eq!(ProjectStatus::from_str("active").unwrap(), ProjectStatus::Active);
        assert_eq!(SubtaskKind::from_str("workstream").unwrap(), SubtaskKind::Workstream);
        assert_eq!(SubtaskStatus::from_str("waiting").unwrap(), SubtaskStatus::Waiting);
        assert_eq!(ReviewStatus::from_str("needs_review").unwrap(), ReviewStatus::NeedsReview);
        assert_eq!(LinkSource::from_str("ai_bootstrap").unwrap(), LinkSource::AiBootstrap);
        assert_eq!(
            MemoryFactType::from_str("stakeholder_rule").unwrap(),
            MemoryFactType::StakeholderRule
        );
        assert_eq!(SkillActionType::from_str("draft_email").unwrap(), SkillActionType::DraftEmail);
        assert_eq!(SkillStatus::from_str("suggested").unwrap(), SkillStatus::Suggested);
        assert_eq!(
            ProposalType::from_str("project_brief_update").unwrap(),
            ProposalType::ProjectBriefUpdate
        );
        assert_eq!(ProposalStatus::from_str("executed").unwrap(), ProposalStatus::Executed);

        let summary = ProjectSummaryDto {
            id: "proj-1".to_string(),
            user_id: "user-1".to_string(),
            name: "Criterion".to_string(),
            description: "Accelerator workstream".to_string(),
            living_brief: "Active milestone".to_string(),
            status: ProjectStatus::Active,
            review_status: ReviewStatus::Approved,
            confidence: 0.95,
            ai_rationale: "Matched threads".to_string(),
            color: "#6366f1".to_string(),
            created_by: "user".to_string(),
            last_activity_at: "2026-12-17T10:00:00Z".to_string(),
            created_at: "2026-12-17T09:00:00Z".to_string(),
            updated_at: "2026-12-17T10:00:00Z".to_string(),
            subtask_count: 3,
            email_count: 12,
            needs_review_count: 2,
            overdue_subtask_count: 1,
        };
        let sum_val = serde_json::to_value(&summary).unwrap();
        assert_eq!(sum_val["livingBrief"], "Active milestone");
        assert_eq!(sum_val["reviewStatus"], "approved");
        assert_eq!(sum_val["subtaskCount"], 3);
        assert_eq!(sum_val["needsReviewCount"], 2);
        let sum_back: ProjectSummaryDto = serde_json::from_value(sum_val).unwrap();
        assert_eq!(sum_back, summary);

        let proposal = ProjectProposalDto {
            id: "prop-1".to_string(),
            user_id: "user-1".to_string(),
            project_id: "proj-1".to_string(),
            project_name: Some("Istanbul Roundtable Meeting".to_string()),
            subtask_id: Some("sub-1".to_string()),
            subtask_title: Some("Organize logistics".to_string()),
            skill_id: Some("skill-1".to_string()),
            skill_name: Some("Notify Service Provider".to_string()),
            trigger_email_id: Some("email-1".to_string()),
            trigger_email_subject: Some("Participant change".to_string()),
            trigger_email_from: Some("guest@org.org".to_string()),
            trigger_email_snippet: Some("One panelist cancelled".to_string()),
            proposal_type: ProposalType::DraftEmail,
            title: "Notify Event Service Provider".to_string(),
            rationale: "Participant swap detected".to_string(),
            confidence: 0.91,
            payload: serde_json::json!({
                "mode": "reply",
                "subject": "Re: Budget",
                "bodyMarkdown": "Please update name tags."
            }),
            status: ProposalStatus::NeedsReview,
            executed_ref: None,
            created_at: "2026-12-17T11:00:00Z".to_string(),
            updated_at: "2026-12-17T11:00:00Z".to_string(),
        };
        let prop_val = serde_json::to_value(&proposal).unwrap();
        assert_eq!(prop_val["proposalType"], "draft_email");
        assert_eq!(prop_val["status"], "needs_review");
        assert_eq!(prop_val["triggerEmailId"], "email-1");
        assert_eq!(prop_val["payload"]["subject"], "Re: Budget");
        let prop_back: ProjectProposalDto = serde_json::from_value(prop_val).unwrap();
        assert_eq!(prop_back, proposal);

        // Verify double-option & camelCase request DTOs and MyDay/Chat backward compatibility
        use crate::projects::{
            ExecuteProposalMode, ExecuteProposalRequest, ReviewLinkAction, ReviewLinkRequest,
            UpdateSkillRequest, UpdateSubtaskRequest, UpsertStakeholderRequest,
        };

        let sub_null: UpdateSubtaskRequest =
            serde_json::from_str(r#"{"deadlineAt": null}"#).unwrap();
        assert_eq!(sub_null.deadline_at, Some(None));
        let sub_missing: UpdateSubtaskRequest =
            serde_json::from_str(r#"{"title": "Renamed"}"#).unwrap();
        assert_eq!(sub_missing.deadline_at, None);
        assert_eq!(sub_missing.title.as_deref(), Some("Renamed"));

        // Double-option Serialize -> Deserialize roundtrips must preserve None vs Some(None) vs Some(Some(v))
        for (case_val, expected) in [
            (
                UpdateSubtaskRequest {
                    title: Some("Renamed".to_string()),
                    ..Default::default()
                },
                None,
            ),
            (
                UpdateSubtaskRequest {
                    deadline_at: Some(None),
                    ..Default::default()
                },
                Some(None),
            ),
            (
                UpdateSubtaskRequest {
                    deadline_at: Some(Some("2026-12-31".to_string())),
                    ..Default::default()
                },
                Some(Some("2026-12-31".to_string())),
            ),
        ] {
            let json_val = serde_json::to_value(&case_val).unwrap();
            assert_eq!(json_val.get("deadlineAt").is_some(), expected.is_some());
            let decoded: UpdateSubtaskRequest = serde_json::from_value(json_val).unwrap();
            assert_eq!(decoded.deadline_at, expected);
        }

        for (case_val, expected) in [
            (
                UpsertStakeholderRequest {
                    email_address: "vendor@agency.com".to_string(),
                    ..Default::default()
                },
                None,
            ),
            (
                UpsertStakeholderRequest {
                    email_address: "vendor@agency.com".to_string(),
                    reference_thread_id: Some(None),
                    ..Default::default()
                },
                Some(None),
            ),
            (
                UpsertStakeholderRequest {
                    email_address: "vendor@agency.com".to_string(),
                    reference_thread_id: Some(Some("thread-42".to_string())),
                    ..Default::default()
                },
                Some(Some("thread-42".to_string())),
            ),
        ] {
            let json_val = serde_json::to_value(&case_val).unwrap();
            assert_eq!(
                json_val.get("referenceThreadId").is_some(),
                expected.is_some()
            );
            let decoded: UpsertStakeholderRequest = serde_json::from_value(json_val).unwrap();
            assert_eq!(decoded.reference_thread_id, expected);
        }

        for (case_val, expected) in [
            (
                UpdateSkillRequest {
                    name: Some("RT1 Notify".to_string()),
                    ..Default::default()
                },
                None,
            ),
            (
                UpdateSkillRequest {
                    target_role_hint: Some(None),
                    ..Default::default()
                },
                Some(None),
            ),
            (
                UpdateSkillRequest {
                    target_role_hint: Some(Some("Event Service Provider".to_string())),
                    ..Default::default()
                },
                Some(Some("Event Service Provider".to_string())),
            ),
        ] {
            let json_val = serde_json::to_value(&case_val).unwrap();
            assert_eq!(
                json_val.get("targetRoleHint").is_some(),
                expected.is_some()
            );
            let decoded: UpdateSkillRequest = serde_json::from_value(json_val).unwrap();
            assert_eq!(decoded.target_role_hint, expected);
        }

        let link_rev: ReviewLinkRequest = serde_json::from_str(
            r#"{"action":"move","targetProjectId":"p2","targetSubtaskId":"s2"}"#,
        )
        .unwrap();
        assert_eq!(link_rev.action, ReviewLinkAction::Move);
        assert_eq!(link_rev.target_project_id.as_deref(), Some("p2"));

        let exec_req: ExecuteProposalRequest = serde_json::from_str(
            r#"{"mode":"save_draft","updatedSkillInstructions":"Always include dietary notes."}"#,
        )
        .unwrap();
        assert_eq!(exec_req.mode, ExecuteProposalMode::SaveDraft);
        assert_eq!(
            exec_req.updated_skill_instructions.as_deref(),
            Some("Always include dietary notes.")
        );

        let chat_req: CreateChatSessionRequest =
            serde_json::from_str(r#"{"title":"RT1","projectScope":"proj-1"}"#).unwrap();
        assert_eq!(chat_req.project_scope_id.as_deref(), Some("proj-1"));

        let my_day_legacy: MyDayResponseDto = serde_json::from_str(
            r#"{"localDate":"2026-12-17","unreadCount":0,"todayReceivedCount":0,"pendingAnalysisCount":0,"failedAnalysisCount":0,"overdueActions":[],"focusTodayActions":[],"waitingFollowUps":[],"quickReplyEmails":[],"accounts":[],"dailyPlan":null}"#,
        )
        .unwrap();
        assert!(!my_day_legacy.has_projects);
        assert!(!my_day_legacy.group_by_project);
        assert!(my_day_legacy.overdue_project_groups.is_empty());
        assert!(my_day_legacy.focus_project_groups.is_empty());

        let upd_req: ApplyUpdateRequest =
            serde_json::from_str(r#"{"expectedTag":"v0.1.0-alpha-bugfix","forceWhileBusy":true}"#)
                .unwrap();
        assert_eq!(upd_req.expected_tag.as_deref(), Some("v0.1.0-alpha-bugfix"));
        assert!(upd_req.force_while_busy);
    }
}
