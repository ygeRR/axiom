use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;
use std::str::FromStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum UserRole {
    Admin,
    #[default]
    Member,
    Viewer,
}

impl UserRole {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Admin => "admin",
            Self::Member => "member",
            Self::Viewer => "viewer",
        }
    }

    pub fn is_admin(&self) -> bool {
        matches!(self, Self::Admin)
    }

    pub fn can_write(&self) -> bool {
        matches!(self, Self::Admin | Self::Member)
    }
}

impl fmt::Display for UserRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for UserRole {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "admin" => Ok(Self::Admin),
            "member" => Ok(Self::Member),
            "viewer" => Ok(Self::Viewer),
            other => Err(format!("Unknown user role: '{other}'")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    Ollama,
    Lmstudio,
    Openai,
    Groq,
    Together,
    Custom,
    AgyCli,
}

impl ProviderKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Ollama => "ollama",
            Self::Lmstudio => "lmstudio",
            Self::Openai => "openai",
            Self::Groq => "groq",
            Self::Together => "together",
            Self::Custom => "custom",
            Self::AgyCli => "agy_cli",
        }
    }

    pub fn is_cli(&self) -> bool {
        matches!(self, Self::AgyCli)
    }
}

impl fmt::Display for ProviderKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ProviderKind {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "ollama" => Ok(Self::Ollama),
            "lmstudio" | "lm_studio" | "lm-studio" => Ok(Self::Lmstudio),
            "openai" => Ok(Self::Openai),
            "groq" => Ok(Self::Groq),
            "together" => Ok(Self::Together),
            "custom" => Ok(Self::Custom),
            "agy_cli" | "agy-cli" | "agy" | "antigravity" | "antigravity_cli" => Ok(Self::AgyCli),
            other => Err(format!("Unknown provider kind: '{other}'")),
        }
    }
}

/// Normalizes an optional reasoning/thinking effort identifier (e.g. `low`, `medium`, `high`,
/// `xhigh`, `max`). Empty or `"default"` resolves to `Ok(None)`.
pub fn normalize_thinking_effort(raw: &str) -> Result<Option<String>, String> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty() || trimmed == "default" || trimmed == "auto" {
        return Ok(None);
    }
    if trimmed.len() > 32
        || !trimmed
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
    {
        return Err(format!("Invalid thinking effort level: '{raw}'"));
    }
    Ok(Some(trimmed))
}

/// Formats an effort identifier (such as `xhigh` or `medium`) for human display.
pub fn format_thinking_effort_label(effort: &str) -> String {
    match effort.trim().to_ascii_lowercase().as_str() {
        "low" => "Low".to_string(),
        "medium" => "Medium".to_string(),
        "high" => "High".to_string(),
        "xhigh" => "XHigh".to_string(),
        "max" => "Max".to_string(),
        other if !other.is_empty() => {
            let mut chars = other.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        }
        _ => String::new(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountType {
    Imap,
    Microsoft,
    Google,
    OwaCdp,
}

impl AccountType {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Imap => "imap",
            Self::Microsoft => "microsoft",
            Self::Google => "google",
            Self::OwaCdp => "owa_cdp",
        }
    }
}

impl fmt::Display for AccountType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for AccountType {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "imap" => Ok(Self::Imap),
            "microsoft" => Ok(Self::Microsoft),
            "google" => Ok(Self::Google),
            "owa_cdp" => Ok(Self::OwaCdp),
            other => Err(format!("Unsupported account providerType: '{other}'")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ContactPolicy {
    #[default]
    Normal,
    Vip,
    SummaryOnly,
    Ignored,
}

impl ContactPolicy {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Vip => "vip",
            Self::SummaryOnly => "summary_only",
            Self::Ignored => "ignored",
        }
    }
}

impl fmt::Display for ContactPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ContactPolicy {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "normal" => Ok(Self::Normal),
            "vip" => Ok(Self::Vip),
            "summary_only" => Ok(Self::SummaryOnly),
            "ignored" => Ok(Self::Ignored),
            other => Err(format!("Invalid contact policy: '{other}'")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Classification {
    Actionable,
    Informational,
    Spam,
    Marketing,
    Newsletter,
}

impl Classification {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Actionable => "actionable",
            Self::Informational => "informational",
            Self::Spam => "spam",
            Self::Marketing => "marketing",
            Self::Newsletter => "newsletter",
        }
    }
}

impl fmt::Display for Classification {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Classification {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "actionable" => Ok(Self::Actionable),
            "informational" => Ok(Self::Informational),
            "spam" => Ok(Self::Spam),
            "marketing" => Ok(Self::Marketing),
            "newsletter" => Ok(Self::Newsletter),
            other => Err(format!("Invalid classification: '{other}'")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Priority {
    High,
    #[default]
    Medium,
    Low,
}

impl Priority {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::High => "high",
            Self::Medium => "medium",
            Self::Low => "low",
        }
    }

    pub fn score(&self) -> f64 {
        match self {
            Self::High => 3.0,
            Self::Medium => 2.0,
            Self::Low => 1.0,
        }
    }
}

impl fmt::Display for Priority {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Priority {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "high" => Ok(Self::High),
            "medium" => Ok(Self::Medium),
            "low" => Ok(Self::Low),
            other => Err(format!("Invalid priority: '{other}'")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Sentiment {
    Urgent,
    #[default]
    Neutral,
    Positive,
    Negative,
}

impl Sentiment {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Urgent => "urgent",
            Self::Neutral => "neutral",
            Self::Positive => "positive",
            Self::Negative => "negative",
        }
    }
}

impl fmt::Display for Sentiment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Sentiment {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "urgent" => Ok(Self::Urgent),
            "neutral" => Ok(Self::Neutral),
            "positive" => Ok(Self::Positive),
            "negative" => Ok(Self::Negative),
            other => Err(format!("Invalid sentiment: '{other}'")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionKind {
    Inbound,
    Commitment,
    FollowUp,
}

impl ActionKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Inbound => "inbound",
            Self::Commitment => "commitment",
            Self::FollowUp => "follow_up",
        }
    }
}

impl fmt::Display for ActionKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ActionKind {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "inbound" => Ok(Self::Inbound),
            "commitment" => Ok(Self::Commitment),
            "follow_up" => Ok(Self::FollowUp),
            other => Err(format!("Invalid action kind: '{other}'")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ActionStatus {
    #[default]
    Todo,
    Done,
    Snoozed,
}

impl ActionStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Todo => "todo",
            Self::Done => "done",
            Self::Snoozed => "snoozed",
        }
    }
}

impl fmt::Display for ActionStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ActionStatus {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "todo" => Ok(Self::Todo),
            "done" => Ok(Self::Done),
            "snoozed" => Ok(Self::Snoozed),
            other => Err(format!("Invalid action status: '{other}'")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutboundStatus {
    QueuedUndo,
    Sending,
    Sent,
    Cancelled,
    Failed,
}

impl OutboundStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::QueuedUndo => "queued_undo",
            Self::Sending => "sending",
            Self::Sent => "sent",
            Self::Cancelled => "cancelled",
            Self::Failed => "failed",
        }
    }
}

impl fmt::Display for OutboundStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for OutboundStatus {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "queued_undo" => Ok(Self::QueuedUndo),
            "sending" => Ok(Self::Sending),
            "sent" => Ok(Self::Sent),
            "cancelled" => Ok(Self::Cancelled),
            "failed" => Ok(Self::Failed),
            other => Err(format!("Invalid outbound status: '{other}'")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComposeMode {
    Send,
    Reply,
    ReplyAll,
    Forward,
}

impl ComposeMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Send => "send",
            Self::Reply => "reply",
            Self::ReplyAll => "reply_all",
            Self::Forward => "forward",
        }
    }
}

impl fmt::Display for ComposeMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ComposeMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "send" => Ok(Self::Send),
            "reply" => Ok(Self::Reply),
            "reply_all" => Ok(Self::ReplyAll),
            "forward" => Ok(Self::Forward),
            other => Err(format!("Invalid compose mode: '{other}'")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueLane {
    Generation,
    Embedding,
    OcrVision,
}

impl QueueLane {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Generation => "generation",
            Self::Embedding => "embedding",
            Self::OcrVision => "ocr_vision",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TaskPriority {
    High,
    #[default]
    Normal,
    Background,
}

impl TaskPriority {
    pub fn rank(&self) -> u8 {
        match self {
            Self::Background => 1,
            Self::Normal => 2,
            Self::High => 3,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::High => "high",
            Self::Normal => "normal",
            Self::Background => "background",
        }
    }
}

impl PartialOrd for TaskPriority {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for TaskPriority {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.rank().cmp(&other.rank())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExportFormat {
    Pdf,
    Docx,
    Xlsx,
    Html,
    Md,
    Csv,
    Json,
}

impl ExportFormat {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Pdf => "pdf",
            Self::Docx => "docx",
            Self::Xlsx => "xlsx",
            Self::Html => "html",
            Self::Md => "md",
            Self::Csv => "csv",
            Self::Json => "json",
        }
    }

    pub fn extension(&self) -> &'static str {
        self.as_str()
    }

    pub fn mime_type(&self) -> &'static str {
        match self {
            Self::Pdf => "application/pdf",
            Self::Docx => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
            Self::Xlsx => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
            Self::Html => "text/html; charset=utf-8",
            Self::Md => "text/markdown; charset=utf-8",
            Self::Csv => "text/csv; charset=utf-8",
            Self::Json => "application/json; charset=utf-8",
        }
    }

    pub fn is_chat_supported(&self) -> bool {
        matches!(self, Self::Pdf | Self::Docx | Self::Html | Self::Md | Self::Json)
    }
}

impl fmt::Display for ExportFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ExportFormat {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "pdf" => Ok(Self::Pdf),
            "docx" => Ok(Self::Docx),
            "xlsx" => Ok(Self::Xlsx),
            "html" => Ok(Self::Html),
            "md" | "markdown" => Ok(Self::Md),
            "csv" => Ok(Self::Csv),
            "json" => Ok(Self::Json),
            other => Err(format!("Unsupported export format: '{other}'")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ExportScope {
    Emails,
    Actions,
    Contacts,
    #[default]
    Digest,
}

impl ExportScope {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Emails => "emails",
            Self::Actions => "actions",
            Self::Contacts => "contacts",
            Self::Digest => "digest",
        }
    }
}

impl fmt::Display for ExportScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ExportScope {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "emails" => Ok(Self::Emails),
            "actions" => Ok(Self::Actions),
            "contacts" => Ok(Self::Contacts),
            "digest" => Ok(Self::Digest),
            other => Err(format!("Unsupported export scope: '{other}'")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AiTone {
    #[default]
    Professional,
    Friendly,
    Brief,
    Detailed,
}

impl AiTone {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Professional => "professional",
            Self::Friendly => "friendly",
            Self::Brief => "brief",
            Self::Detailed => "detailed",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum ThemeId {
    #[default]
    Dark,
    Light,
    SolarizedLight,
    SolarizedDark,
    Colorful,
}

impl ThemeId {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Dark => "dark",
            Self::Light => "light",
            Self::SolarizedLight => "solarized-light",
            Self::SolarizedDark => "solarized-dark",
            Self::Colorful => "colorful",
        }
    }

    pub const ALL: [ThemeId; 5] = [
        ThemeId::Dark,
        ThemeId::Light,
        ThemeId::SolarizedLight,
        ThemeId::SolarizedDark,
        ThemeId::Colorful,
    ];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelKind {
    Telegram,
    Discord,
    Slack,
    Webhook,
}

impl ChannelKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Telegram => "telegram",
            Self::Discord => "discord",
            Self::Slack => "slack",
            Self::Webhook => "webhook",
        }
    }
}

impl fmt::Display for ChannelKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ChannelKind {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "telegram" => Ok(Self::Telegram),
            "discord" => Ok(Self::Discord),
            "slack" => Ok(Self::Slack),
            "webhook" => Ok(Self::Webhook),
            other => Err(format!("Unsupported notification channel kind: '{other}'")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PublicUser {
    pub id: String,
    pub username: String,
    pub display_name: String,
    pub role: UserRole,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionInfo {
    pub id: String,
    pub user_agent: Option<String>,
    pub ip_addr: Option<String>,
    pub expires_at: String,
    pub last_used_at: String,
    pub created_at: String,
    pub is_current: bool,
}

pub type UserSessionDto = SessionInfo;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserSettingsDto {
    #[serde(default = "default_tone")]
    pub default_tone: AiTone,
    #[serde(default = "default_undo_send_seconds")]
    pub undo_send_seconds: u32,
    #[serde(default = "default_poll_interval_secs")]
    pub poll_interval_secs: u32,
    #[serde(default = "default_initial_sync_days")]
    pub initial_sync_days: u32,
    #[serde(default = "default_quiet_start")]
    pub quiet_hours_start: u8,
    #[serde(default = "default_quiet_end")]
    pub quiet_hours_end: u8,
    #[serde(default = "default_digest_schedule")]
    pub digest_schedule: String,
    #[serde(default = "default_retention_days")]
    pub retention_days: u32,
    #[serde(default)]
    pub disable_onboarding: bool,
    #[serde(default)]
    pub enable_chat_bubble: bool,
    #[serde(default = "default_mute_marketing_notifications")]
    pub mute_marketing_notifications: bool,
    #[serde(default = "default_enable_desktop_notifications")]
    pub enable_desktop_notifications: bool,
    #[serde(default = "default_timezone_offset_minutes")]
    pub timezone_offset_minutes: i32,
    #[serde(default = "default_enable_evening_wrapup")]
    pub enable_evening_wrapup: bool,
    #[serde(default = "default_evening_wrapup_hour")]
    pub evening_wrapup_hour: u8,
    #[serde(default = "default_enable_sent_via_axiom")]
    pub enable_sent_via_axiom: bool,
    #[serde(default)]
    pub embedding_provider_id: Option<String>,
    #[serde(default)]
    pub enable_projects_auto_learn: bool,
    #[serde(default)]
    pub group_my_day_by_project: bool,
    #[serde(default = "default_theme")]
    pub theme: String,
    #[serde(default = "default_language")]
    pub language: String,
}

impl Default for UserSettingsDto {
    fn default() -> Self {
        Self {
            default_tone: default_tone(),
            undo_send_seconds: default_undo_send_seconds(),
            poll_interval_secs: default_poll_interval_secs(),
            initial_sync_days: default_initial_sync_days(),
            quiet_hours_start: default_quiet_start(),
            quiet_hours_end: default_quiet_end(),
            digest_schedule: default_digest_schedule(),
            retention_days: default_retention_days(),
            disable_onboarding: false,
            enable_chat_bubble: false,
            mute_marketing_notifications: default_mute_marketing_notifications(),
            enable_desktop_notifications: default_enable_desktop_notifications(),
            timezone_offset_minutes: default_timezone_offset_minutes(),
            enable_evening_wrapup: default_enable_evening_wrapup(),
            evening_wrapup_hour: default_evening_wrapup_hour(),
            enable_sent_via_axiom: default_enable_sent_via_axiom(),
            embedding_provider_id: None,
            enable_projects_auto_learn: false,
            group_my_day_by_project: false,
            theme: default_theme(),
            language: default_language(),
        }
    }
}

fn default_enable_evening_wrapup() -> bool {
    true
}

fn default_enable_sent_via_axiom() -> bool {
    true
}

fn default_evening_wrapup_hour() -> u8 {
    18
}

fn default_mute_marketing_notifications() -> bool {
    true
}

fn default_enable_desktop_notifications() -> bool {
    true
}

fn default_timezone_offset_minutes() -> i32 {
    180
}

fn default_tone() -> AiTone {
    AiTone::Professional
}

fn default_undo_send_seconds() -> u32 {
    5
}

fn default_poll_interval_secs() -> u32 {
    60
}

fn default_initial_sync_days() -> u32 {
    30
}

fn default_quiet_start() -> u8 {
    23
}

fn default_quiet_end() -> u8 {
    7
}

fn default_digest_schedule() -> String {
    "0 8 * * *".to_string()
}

fn default_retention_days() -> u32 {
    90
}

fn default_theme() -> String {
    "dark".to_string()
}

fn default_language() -> String {
    "en".to_string()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditLogEntry {
    pub id: String,
    pub user_id: Option<String>,
    pub username: Option<String>,
    pub action: String,
    pub entity_type: String,
    pub entity_id: Option<String>,
    pub details: Value,
    pub created_at: String,
}

pub type AuditLogDto = AuditLogEntry;
