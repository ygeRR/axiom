use crate::db::DbPool;
use crate::error::AppError;
use crate::services::agy_cli::{AgyCliService, AgyRunError};
pub use crate::services::ai_queue::TaskStartHook;
use crate::services::ai_queue::{AiQueueService, QueueTaskError, TaskUserContext};
use crate::services::crypto::CryptoService;
use crate::services::ocr::VisionOcrProvider;
use crate::services::settings::SettingsService;
use crate::services::ssrf::{SsrfGuard, UrlPolicy};
use async_trait::async_trait;
use axiom_shared::{
    DiscoverModelsResponse, DiscoveredModelDto, ProviderKind, ProviderTestResultDto,
    PullProgressEvent, QueueLane, TaskPriority,
};
use futures_util::StreamExt;
use regex::Regex;
use rusqlite::{params, OptionalExtension};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, Mutex as AsyncMutex, Notify};
use tokio_util::sync::CancellationToken;

const DEFAULT_OCR_VISION_PROMPT: &str = "You are a document OCR engine. Extract ALL text from this scanned document page exactly as written. Preserve layout, headings, tables, numbers, dates, stamps, and Turkish/English characters faithfully. If the page is completely blank or contains no legible text, respond ONLY with `[BLANK PAGE]`.";

#[derive(Debug, Clone)]
pub struct ResolvedProvider {
    pub id: String,
    pub user_id: String,
    pub name: String,
    pub provider_kind: ProviderKind,
    pub base_url: String,
    pub native_base: String,
    pub openai_v1_base: String,
    pub api_key: Option<String>,
    pub chat_model: String,
    pub vision_model: Option<String>,
    pub embedding_model: Option<String>,
    pub thinking_effort: Option<String>,
    pub temperature: f64,
    pub timeout_secs: u32,
    pub max_retries: u32,
}

#[derive(Debug, Clone)]
pub enum AiStreamDelta {
    Content(String),
    Thinking(String),
    ToolCallStart {
        index: usize,
        id: String,
        name: String,
    },
    ToolCallArgs {
        index: usize,
        arguments_delta: String,
    },
    Done,
}

#[derive(Debug, Clone)]
pub enum ChatStreamError {
    UnsupportedTools(String),
    Cancelled,
    Other(String),
}

impl std::fmt::Display for ChatStreamError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnsupportedTools(msg) => write!(f, "Provider rejected tools: {msg}"),
            Self::Cancelled => write!(f, "Cancelled"),
            Self::Other(msg) => f.write_str(msg),
        }
    }
}

#[derive(Debug, Clone)]
enum StreamInnerOutcome {
    Completed,
    UnsupportedTools(String),
}

#[derive(Debug, Clone)]
pub struct ChatGenerationOptions {
    pub prompt: String,
    pub system_instruction: Option<String>,
    pub json_mode: bool,
    pub temperature: Option<f64>,
    pub max_tokens: Option<u32>,
    pub priority: TaskPriority,
    pub task_type: String,
    pub description: String,
    pub user_context: Option<TaskUserContext>,
    pub timeout_ms: Option<u64>,
}

const NO_EMBEDDING_PROVIDER_SENTINEL: &str = "AXIOM_NO_EMBEDDING_PROVIDER_CONFIGURED";

#[derive(Default)]
struct HostAffinityEntry {
    active_model: Option<String>,
    in_flight: usize,
    next_waiter_id: u64,
    waiters: Vec<(u64, String, TaskPriority)>,
}

struct HostAffinityBucket {
    state: StdMutex<HostAffinityEntry>,
    notify: Notify,
    loaders: StdMutex<HashMap<String, Arc<AsyncMutex<Option<Instant>>>>>,
}

impl Default for HostAffinityBucket {
    fn default() -> Self {
        Self {
            state: StdMutex::new(HostAffinityEntry::default()),
            notify: Notify::new(),
            loaders: StdMutex::new(HashMap::new()),
        }
    }
}

/// Coordinates requests targeting the SAME local single-GPU inference server (LM Studio or Ollama)
/// so that:
/// 1. Parallel requests for the **same model** execute concurrently at full speed (`in_flight > 1`),
/// 2. Requests for a **different model** on the same host wait until in-flight requests drain and
///    sticky same-model waiters finish (preventing mid-batch VRAM unload/reload thrashing and
///    mid-stream `"Model is unloaded."` evictions), and
/// 3. Cold model loads (`POST /api/v1/models/load`) are single-flighted per `(host, model_id)`.
#[derive(Clone, Default)]
struct LocalModelAffinityCoordinator {
    hosts: Arc<StdMutex<HashMap<String, Arc<HostAffinityBucket>>>>,
}

struct LocalModelLease {
    bucket: Arc<HostAffinityBucket>,
}

impl Drop for LocalModelLease {
    fn drop(&mut self) {
        if let Ok(mut g) = self.bucket.state.lock() {
            g.in_flight = g.in_flight.saturating_sub(1);
        }
        self.bucket.notify.notify_waiters();
    }
}

struct WaiterCleanupGuard<'a> {
    bucket: &'a HostAffinityBucket,
    waiter_id: u64,
    active: bool,
}

impl Drop for WaiterCleanupGuard<'_> {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        if let Ok(mut g) = self.bucket.state.lock() {
            g.waiters.retain(|(wid, _, _)| *wid != self.waiter_id);
        }
        self.bucket.notify.notify_waiters();
    }
}

fn canonical_local_host_key(native_base: &str) -> String {
    let trimmed = native_base.trim().trim_end_matches('/');
    rewrite_localhost_to_ipv4(trimmed)
        .unwrap_or_else(|| trimmed.to_string())
        .to_ascii_lowercase()
}

impl LocalModelAffinityCoordinator {
    fn new() -> Self {
        Self::default()
    }

    fn bucket_for(&self, native_base: &str) -> Arc<HostAffinityBucket> {
        let key = canonical_local_host_key(native_base);
        let mut map = self
            .hosts
            .lock()
            .expect("LocalModelAffinityCoordinator mutex poisoned");
        map.entry(key)
            .or_insert_with(|| Arc::new(HostAffinityBucket::default()))
            .clone()
    }

    fn loader_mutex(
        &self,
        native_base: &str,
        model_id: &str,
    ) -> Arc<AsyncMutex<Option<Instant>>> {
        let bucket = self.bucket_for(native_base);
        let mut loaders = bucket
            .loaders
            .lock()
            .expect("HostAffinityBucket loaders mutex poisoned");
        loaders
            .entry(model_id.trim().to_string())
            .or_insert_with(|| Arc::new(AsyncMutex::new(None)))
            .clone()
    }

    async fn acquire_if_local(
        &self,
        provider_kind: ProviderKind,
        native_base: &str,
        model_id: &str,
        priority: TaskPriority,
        cancel_token: &CancellationToken,
    ) -> Result<Option<LocalModelLease>, AiAttemptError> {
        if !matches!(provider_kind, ProviderKind::Lmstudio | ProviderKind::Ollama) {
            return Ok(None);
        }
        let clean_model = model_id.trim().to_string();
        let bucket = self.bucket_for(native_base);

        let waiter_id = {
            let mut g = bucket
                .state
                .lock()
                .expect("HostAffinityBucket state mutex poisoned");
            g.next_waiter_id = g.next_waiter_id.wrapping_add(1);
            let wid = g.next_waiter_id;
            g.waiters.push((wid, clean_model.clone(), priority));
            wid
        };

        let mut cleanup = WaiterCleanupGuard {
            bucket: &bucket,
            waiter_id,
            active: true,
        };

        loop {
            let notified = bucket.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            if cancel_token.is_cancelled() {
                return Err(AiAttemptError::Cancelled);
            }

            {
                let mut g = bucket
                    .state
                    .lock()
                    .expect("HostAffinityBucket state mutex poisoned");

                if g.in_flight > 0 {
                    if g.active_model.as_deref() == Some(clean_model.as_str()) {
                        let higher_other_waiting = g.waiters.iter().any(|(_, m, p)| {
                            m != &clean_model && p.rank() > priority.rank()
                        });
                        if !higher_other_waiting {
                            g.waiters.retain(|(wid, _, _)| *wid != waiter_id);
                            g.in_flight += 1;
                            cleanup.active = false;
                            drop(g);
                            return Ok(Some(LocalModelLease {
                                bucket: bucket.clone(),
                            }));
                        }
                    }
                } else {
                    let max_prio = g
                        .waiters
                        .iter()
                        .map(|(_, _, p)| p.rank())
                        .max()
                        .unwrap_or_else(|| priority.rank());

                    // Sticky VRAM affinity: if the model already resident in VRAM has any waiter at
                    // `max_prio`, continue draining that model before paying a VRAM unload/reload swap.
                    let chosen_model: Option<String> = g
                        .active_model
                        .as_ref()
                        .filter(|warm| {
                            g.waiters
                                .iter()
                                .any(|(_, m, p)| m == *warm && p.rank() == max_prio)
                        })
                        .cloned()
                        .or_else(|| {
                            g.waiters
                                .iter()
                                .filter(|(_, _, p)| p.rank() == max_prio)
                                .min_by_key(|(wid, _, _)| *wid)
                                .map(|(_, m, _)| m.clone())
                        });

                    if chosen_model.as_deref() == Some(clean_model.as_str()) {
                        g.waiters.retain(|(wid, _, _)| *wid != waiter_id);
                        g.active_model = Some(clean_model);
                        g.in_flight = 1;
                        cleanup.active = false;
                        drop(g);
                        bucket.notify.notify_waiters();
                        return Ok(Some(LocalModelLease {
                            bucket: bucket.clone(),
                        }));
                    }
                }
            }

            tokio::select! {
                _ = notified => {}
                _ = cancel_token.cancelled() => return Err(AiAttemptError::Cancelled),
            }
        }
    }
}

#[derive(Clone)]
pub struct AiService {
    db: DbPool,
    crypto: CryptoService,
    ssrf: SsrfGuard,
    queue: AiQueueService,
    settings: SettingsService,
    agy: AgyCliService,
    local_affinity: LocalModelAffinityCoordinator,
}

impl AiService {
    pub fn new(
        db: DbPool,
        crypto: CryptoService,
        ssrf: SsrfGuard,
        queue: AiQueueService,
        settings: SettingsService,
    ) -> Self {
        Self {
            db,
            crypto,
            ssrf,
            queue,
            settings,
            agy: AgyCliService::new(),
            local_affinity: LocalModelAffinityCoordinator::new(),
        }
    }

    pub fn queue(&self) -> &AiQueueService {
        &self.queue
    }

    pub fn agy(&self) -> &AgyCliService {
        &self.agy
    }

    pub fn is_no_embedding_provider_error(err: &QueueTaskError) -> bool {
        match err {
            QueueTaskError::Execution(msg) => msg.contains(NO_EMBEDDING_PROVIDER_SENTINEL),
            _ => false,
        }
    }

    pub fn normalize_provider_urls(kind: ProviderKind, raw_url: &str) -> (String, String) {
        if kind == ProviderKind::AgyCli {
            let exe = AgyCliService::normalize_stored_executable(raw_url);
            return (exe.clone(), exe);
        }
        let mut s = raw_url.trim().trim_end_matches('/').to_string();
        if s.is_empty() {
            s = match kind {
                ProviderKind::Ollama => "http://127.0.0.1:11434".to_string(),
                ProviderKind::Lmstudio => "http://127.0.0.1:1234".to_string(),
                ProviderKind::Openai => "https://api.openai.com/v1".to_string(),
                ProviderKind::Groq => "https://api.groq.com/openai/v1".to_string(),
                ProviderKind::Together => "https://api.together.xyz/v1".to_string(),
                ProviderKind::Custom => "http://localhost:8080/v1".to_string(),
                ProviderKind::AgyCli => "agy".to_string(),
            };
        }
        let lower = s.to_ascii_lowercase();
        if lower.starts_with("http://") {
            s = format!("http://{}", &s[7..]);
        } else if lower.starts_with("https://") {
            s = format!("https://{}", &s[8..]);
        } else if !has_explicit_scheme(&s) {
            s = format!("http://{s}");
        }

        match kind {
            ProviderKind::Ollama | ProviderKind::Lmstudio => {
                for suffix in [
                    "/v1/chat/completions",
                    "/v1/embeddings",
                    "/v1/models",
                    "/v1",
                    "/api/tags",
                    "/api/pull",
                    "/api/v0/models",
                    "/api",
                ] {
                    if let Some(stripped) = s.strip_suffix(suffix) {
                        s = stripped.trim_end_matches('/').to_string();
                        break;
                    }
                }
                let native = s.clone();
                let v1 = format!("{s}/v1");
                (native, v1)
            }
            ProviderKind::Openai | ProviderKind::Groq | ProviderKind::Together => {
                for suffix in ["/chat/completions", "/embeddings", "/models"] {
                    if let Some(stripped) = s.strip_suffix(suffix) {
                        s = stripped.trim_end_matches('/').to_string();
                        break;
                    }
                }
                let v1 = if s.ends_with("/v1") {
                    s.clone()
                } else {
                    format!("{s}/v1")
                };
                (s, v1)
            }
            ProviderKind::Custom => {
                for suffix in ["/chat/completions", "/embeddings", "/models"] {
                    if let Some(stripped) = s.strip_suffix(suffix) {
                        s = stripped.trim_end_matches('/').to_string();
                        break;
                    }
                }
                let has_nonempty_path = url::Url::parse(&s)
                    .map(|u| {
                        let p = u.path().trim_matches('/');
                        !p.is_empty()
                    })
                    .unwrap_or(false);
                let v1 = if has_nonempty_path {
                    s.clone()
                } else {
                    format!("{s}/v1")
                };
                (s, v1)
            }
            ProviderKind::AgyCli => unreachable!("handled above"),
        }
    }

    pub async fn resolve_provider(
        &self,
        user_id: &str,
        provider_id: Option<&str>,
    ) -> Result<ResolvedProvider, AppError> {
        let uid = user_id.to_string();
        let pid_opt = provider_id.map(str::to_string);

        let row = self
            .db
            .call(move |conn| {
                let res = if let Some(pid) = pid_opt {
                    conn.query_row(
                        "SELECT id, user_id, name, provider_kind, base_url, api_key_enc, chat_model, vision_model, embedding_model, thinking_effort, temperature, timeout_secs, max_retries
                         FROM llm_providers
                         WHERE id = ?1 AND user_id = ?2",
                        params![pid, uid],
                        |r| {
                            Ok((
                                r.get::<_, String>(0)?,
                                r.get::<_, String>(1)?,
                                r.get::<_, String>(2)?,
                                r.get::<_, String>(3)?,
                                r.get::<_, String>(4)?,
                                r.get::<_, Option<String>>(5)?,
                                r.get::<_, String>(6)?,
                                r.get::<_, Option<String>>(7)?,
                                r.get::<_, Option<String>>(8)?,
                                r.get::<_, Option<String>>(9)?,
                                r.get::<_, f64>(10)?,
                                r.get::<_, i64>(11)?,
                                r.get::<_, i64>(12)?,
                            ))
                        },
                    )
                    .optional()?
                } else {
                    conn.query_row(
                        "SELECT id, user_id, name, provider_kind, base_url, api_key_enc, chat_model, vision_model, embedding_model, thinking_effort, temperature, timeout_secs, max_retries
                         FROM llm_providers
                         WHERE user_id = ?1 AND trim(chat_model) != ''
                         ORDER BY is_default DESC, created_at ASC
                         LIMIT 1",
                        params![uid],
                        |r| {
                            Ok((
                                r.get::<_, String>(0)?,
                                r.get::<_, String>(1)?,
                                r.get::<_, String>(2)?,
                                r.get::<_, String>(3)?,
                                r.get::<_, String>(4)?,
                                r.get::<_, Option<String>>(5)?,
                                r.get::<_, String>(6)?,
                                r.get::<_, Option<String>>(7)?,
                                r.get::<_, Option<String>>(8)?,
                                r.get::<_, Option<String>>(9)?,
                                r.get::<_, f64>(10)?,
                                r.get::<_, i64>(11)?,
                                r.get::<_, i64>(12)?,
                            ))
                        },
                    )
                    .optional()?
                };
                Ok(res)
            })
            .await?;

        let Some((
            id,
            user_id,
            name,
            kind_str,
            base_url,
            api_key_enc,
            chat_model,
            vision_model,
            embedding_model,
            thinking_effort,
            temperature,
            timeout_secs,
            max_retries,
        )) = row
        else {
            return Err(AppError::NotFound(
                "No LLM provider configured for this user".to_string(),
            ));
        };

        let provider_kind = ProviderKind::from_str(&kind_str).unwrap_or(ProviderKind::Custom);
        let (native_base, openai_v1_base) = Self::normalize_provider_urls(provider_kind, &base_url);
        let api_key = self
            .crypto
            .decrypt_opt(api_key_enc.as_deref())
            .map_err(|e| AppError::Internal(format!("Failed decrypting provider API key: {e}")))?;

        Ok(ResolvedProvider {
            id,
            user_id,
            name,
            provider_kind,
            base_url,
            native_base,
            openai_v1_base,
            api_key,
            chat_model,
            vision_model: vision_model.filter(|s| !s.trim().is_empty()),
            embedding_model: embedding_model.filter(|s| !s.trim().is_empty()),
            thinking_effort: thinking_effort.filter(|s| !s.trim().is_empty()),
            temperature,
            timeout_secs: timeout_secs.clamp(5, 3600) as u32,
            max_retries: max_retries.clamp(0, 10) as u32,
        })
    }

    async fn resolve_dedicated_embedding_provider(
        &self,
        user_id: &str,
    ) -> Result<Option<ResolvedProvider>, AppError> {
        let uid = user_id.to_string();
        let emb_pid: Option<String> = self
            .db
            .call(move |conn| {
                let raw: Option<String> = conn
                    .query_row(
                        "SELECT value_json FROM user_settings WHERE user_id = ?1 AND key = 'embeddingProviderId'",
                        params![uid],
                        |r| r.get(0),
                    )
                    .optional()?;
                Ok(raw
                    .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                    .and_then(|v| v.as_str().map(str::trim).map(str::to_string))
                    .filter(|s| !s.is_empty()))
            })
            .await?;

        let Some(pid) = emb_pid else {
            return Ok(None);
        };
        match self.resolve_provider(user_id, Some(&pid)).await {
            Ok(p) if p.provider_kind != ProviderKind::AgyCli && p.embedding_model.is_some() => {
                Ok(Some(p))
            }
            Ok(_) | Err(AppError::NotFound(_)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    async fn resolve_fallback_embedding_provider(
        &self,
        user_id: &str,
    ) -> Result<Option<ResolvedProvider>, AppError> {
        let uid = user_id.to_string();
        let pid_opt: Option<String> = self
            .db
            .call(move |conn| {
                conn.query_row(
                    "SELECT id FROM llm_providers
                     WHERE user_id = ?1
                       AND provider_kind != 'agy_cli'
                       AND embedding_model IS NOT NULL
                       AND trim(embedding_model) != ''
                     ORDER BY is_default DESC, created_at ASC
                     LIMIT 1",
                    params![uid],
                    |r| r.get::<_, String>(0),
                )
                .optional()
                .map_err(Into::into)
            })
            .await?;

        match pid_opt {
            Some(pid) => self.resolve_provider(user_id, Some(&pid)).await.map(Some),
            None => Ok(None),
        }
    }

    pub async fn has_configured_provider(&self, user_id: &str) -> bool {
        let uid = user_id.to_string();
        self.db
            .call(move |conn| {
                let cnt: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM llm_providers WHERE user_id = ?1",
                    params![uid],
                    |r| r.get(0),
                )?;
                Ok(cnt > 0)
            })
            .await
            .unwrap_or(false)
    }

    async fn resolve_provider_with_default_fallback(
        &self,
        user_id: &str,
        provider_id: Option<&str>,
    ) -> Result<(ResolvedProvider, bool), AppError> {
        if let Some(pid) = provider_id {
            match self.resolve_provider(user_id, Some(pid)).await {
                Ok(p) => Ok((p, true)),
                Err(AppError::NotFound(_)) => {
                    let def = self.resolve_provider(user_id, None).await?;
                    tracing::warn!(
                        user_id = %user_id,
                        missing_provider_id = %pid,
                        fallback_provider_id = %def.id,
                        "Pinned AI provider not found; failing over to default provider"
                    );
                    Ok((def, false))
                }
                Err(e) => Err(e),
            }
        } else {
            let def = self.resolve_provider(user_id, None).await?;
            Ok((def, false))
        }
    }

    async fn resolve_distinct_default_provider(
        &self,
        user_id: &str,
        failed_provider_id: &str,
    ) -> Option<ResolvedProvider> {
        self.resolve_provider(user_id, None)
            .await
            .ok()
            .filter(|def| def.id != failed_provider_id)
    }

    pub async fn chat_completion(
        &self,
        user_id: &str,
        provider_id: Option<&str>,
        opts: ChatGenerationOptions,
    ) -> Result<String, QueueTaskError> {
        self.chat_completion_with_on_start(user_id, provider_id, opts, None)
            .await
    }

    pub async fn chat_completion_with_on_start(
        &self,
        user_id: &str,
        provider_id: Option<&str>,
        opts: ChatGenerationOptions,
        on_start: Option<TaskStartHook>,
    ) -> Result<String, QueueTaskError> {
        let (provider, was_pinned) = self
            .resolve_provider_with_default_fallback(user_id, provider_id)
            .await
            .map_err(|e| QueueTaskError::Execution(e.to_string()))?;

        let primary_id = provider.id.clone();
        match self
            .chat_completion_for_provider(user_id, provider, opts.clone(), on_start)
            .await
        {
            Ok(txt) => Ok(txt),
            Err(err) => {
                let (is_connect_err, clean_err) = strip_connect_err_tag(err);
                if was_pinned && is_connect_err {
                    if let Some(fallback_provider) = self
                        .resolve_distinct_default_provider(user_id, &primary_id)
                        .await
                    {
                        tracing::warn!(
                            user_id = %user_id,
                            failed_provider_id = %primary_id,
                            fallback_provider_id = %fallback_provider.id,
                            "Pinned AI provider unreachable; failing over to default provider"
                        );
                        let res = self
                            .chat_completion_for_provider(user_id, fallback_provider, opts, None)
                            .await;
                        return res.map_err(|e| strip_connect_err_tag(e).1);
                    }
                }
                Err(clean_err)
            }
        }
    }

    async fn chat_completion_for_provider(
        &self,
        user_id: &str,
        provider: ResolvedProvider,
        opts: ChatGenerationOptions,
        on_start: Option<TaskStartHook>,
    ) -> Result<String, QueueTaskError> {
        let timeout = Duration::from_millis(
            opts.timeout_ms
                .unwrap_or((provider.timeout_secs as u64).saturating_mul(1000)),
        );
        let user_ctx = opts.user_context.or_else(|| {
            Some(TaskUserContext {
                user_id: Some(user_id.to_string()),
                username: user_id.to_string(),
            })
        });

        let max_attempts = provider.max_retries.saturating_add(1).max(1);

        if provider.provider_kind == ProviderKind::AgyCli {
            let agy = self.agy.clone();
            let exe = provider.base_url.clone();
            let model = provider.chat_model.clone();
            let effort = provider.thinking_effort.clone();
            let sys = opts.system_instruction.clone();
            let prompt = opts.prompt.clone();
            let json_mode = opts.json_mode;

            return self
                .queue
                .run_task_with_on_start(
                    QueueLane::Generation,
                    opts.priority,
                    opts.task_type,
                    opts.description,
                    user_ctx,
                    None,
                    on_start,
                    move |cancel_token| async move {
                        let mut last_err = String::new();
                        for attempt in 0..max_attempts {
                            if cancel_token.is_cancelled() {
                                return Err("Cancelled".to_string());
                            }
                            match agy
                                .complete(
                                    &exe,
                                    &model,
                                    effort.as_deref(),
                                    sys.as_deref(),
                                    &prompt,
                                    json_mode,
                                    timeout,
                                    cancel_token.clone(),
                                )
                                .await
                            {
                                Ok(raw) => return Ok(strip_think_tags(&raw)),
                                Err(AgyRunError::Cancelled) => {
                                    return Err("Cancelled".to_string());
                                }
                                Err(AgyRunError::Execution(msg)) => {
                                    last_err = msg;
                                    if last_err.contains("authentication required")
                                        || attempt + 1 >= max_attempts
                                    {
                                        break;
                                    }
                                    tokio::time::sleep(Duration::from_millis(
                                        300 * (attempt as u64 + 1),
                                    ))
                                    .await;
                                }
                            }
                        }
                        Err(last_err)
                    },
                )
                .await;
        }

        let endpoint_check = format!("{}/chat/completions", provider.openai_v1_base);
        self.ssrf
            .validate_and_build_client(&endpoint_check, UrlPolicy::AllowAdminLocalAi, timeout)
            .await
            .map_err(|e| QueueTaskError::Execution(e.to_string()))?;

        let mut messages = Vec::new();
        if let Some(sys) = opts.system_instruction.as_ref() {
            if !sys.trim().is_empty() {
                messages.push(json!({ "role": "system", "content": sys }));
            }
        }
        messages.push(json!({ "role": "user", "content": opts.prompt }));

        let temp = opts.temperature.unwrap_or(provider.temperature);
        let max_tokens = opts.max_tokens.unwrap_or(4096);
        let is_lm = provider.provider_kind == ProviderKind::Lmstudio;

        let mut payload = json!({
            "model": provider.chat_model,
            "messages": messages,
            "temperature": temp,
            "max_tokens": max_tokens,
        });

        if opts.json_mode {
            payload["reasoning_effort"] = json!("none");
            if !is_lm {
                payload["response_format"] = json!({ "type": "json_object" });
            }
        } else if let Some(ref eff) = provider.thinking_effort {
            payload["reasoning_effort"] = json!(eff);
        }

        let ssrf = self.ssrf.clone();
        let affinity = self.local_affinity.clone();
        let req_prio = opts.priority;
        let model_for_load = provider.chat_model.clone();

        self.queue
            .run_task_with_on_start(
                QueueLane::Generation,
                opts.priority,
                opts.task_type,
                opts.description,
                user_ctx,
                None,
                on_start,
                move |cancel_token| async move {
                    execute_openai_chat_request(
                        &ssrf,
                        &affinity,
                        &provider,
                        &model_for_load,
                        req_prio,
                        payload,
                        timeout,
                        max_attempts,
                        cancel_token,
                    )
                    .await
                    .map_err(ai_attempt_error_to_queue_string)
                },
            )
            .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn chat_stream_with_tools(
        &self,
        user_id: &str,
        provider_id: Option<&str>,
        messages: Vec<Value>,
        tools: Option<Vec<Value>>,
        temperature: Option<f64>,
        max_tokens: Option<u32>,
        user_ctx: Option<TaskUserContext>,
        cancel_token: CancellationToken,
        delta_tx: mpsc::Sender<AiStreamDelta>,
    ) -> Result<(), ChatStreamError> {
        let provider = self
            .resolve_provider(user_id, provider_id)
            .await
            .map_err(|e| ChatStreamError::Other(e.to_string()))?;

        let timeout = Duration::from_secs((provider.timeout_secs as u64).max(30));
        let has_tools = tools.as_ref().map(|t| !t.is_empty()).unwrap_or(false);
        let ctx = user_ctx.or_else(|| {
            Some(TaskUserContext {
                user_id: Some(user_id.to_string()),
                username: user_id.to_string(),
            })
        });

        if cancel_token.is_cancelled() {
            return Err(ChatStreamError::Cancelled);
        }

        if provider.provider_kind == ProviderKind::AgyCli {
            if has_tools {
                return Err(ChatStreamError::UnsupportedTools(
                    "Antigravity CLI uses Axiom XML tool protocol".to_string(),
                ));
            }
            let agy = self.agy.clone();
            let exe = provider.base_url.clone();
            let model = provider.chat_model.clone();
            let effort = provider.thinking_effort.clone();
            let user_cancel = cancel_token.clone();

            let outcome = self
                .queue
                .run_task_with_cancel(
                    QueueLane::Generation,
                    TaskPriority::High,
                    "chat_stream",
                    "Agentic RAG chat generation (Antigravity CLI)",
                    ctx,
                    None,
                    cancel_token.clone(),
                    move |queue_cancel| async move {
                        let res = agy
                            .stream_messages(
                                &exe,
                                &model,
                                effort.as_deref(),
                                &messages,
                                timeout,
                                queue_cancel,
                                delta_tx,
                            )
                            .await;
                        match res {
                            Ok(()) => Ok(StreamInnerOutcome::Completed),
                            Err(AgyRunError::Cancelled) => Err("Cancelled".to_string()),
                            Err(AgyRunError::Execution(msg)) => Err(msg),
                        }
                    },
                )
                .await;

            return match outcome {
                Ok(StreamInnerOutcome::Completed) => Ok(()),
                Ok(StreamInnerOutcome::UnsupportedTools(msg)) => {
                    Err(ChatStreamError::UnsupportedTools(msg))
                }
                Err(QueueTaskError::Cancelled(_)) => Err(ChatStreamError::Cancelled),
                Err(QueueTaskError::Execution(_)) if user_cancel.is_cancelled() => {
                    Err(ChatStreamError::Cancelled)
                }
                Err(e) => Err(ChatStreamError::Other(e.to_string())),
            };
        }

        let endpoint = format!("{}/chat/completions", provider.openai_v1_base);
        let (_, client) = self
            .ssrf
            .validate_and_build_client(&endpoint, UrlPolicy::AllowAdminLocalAi, timeout)
            .await
            .map_err(|e| ChatStreamError::Other(e.to_string()))?;

        let temp = temperature.unwrap_or(provider.temperature);
        let max_tok = max_tokens.unwrap_or(4096);
        let mut payload = json!({
            "model": provider.chat_model,
            "messages": messages,
            "temperature": temp,
            "max_tokens": max_tok,
            "stream": true,
        });
        if let Some(t) = tools {
            if !t.is_empty() {
                payload["tools"] = Value::Array(t);
                payload["tool_choice"] = json!("auto");
            }
        }
        let auth_token = effective_auth_token(&provider);
        let ssrf = self.ssrf.clone();
        let affinity = self.local_affinity.clone();
        let provider_owned = provider.clone();
        let user_cancel = cancel_token.clone();

        let outcome = self
            .queue
            .run_task_with_cancel(
                QueueLane::Generation,
                TaskPriority::High,
                "chat_stream",
                "Agentic RAG chat generation",
                ctx,
                None,
                cancel_token.clone(),
                move |queue_cancel| async move {
                    stream_chat_sse_with_cancel(
                        &ssrf,
                        &affinity,
                        &client,
                        &provider_owned,
                        &endpoint,
                        &auth_token,
                        payload,
                        has_tools,
                        timeout,
                        queue_cancel,
                        delta_tx,
                    )
                    .await
                },
            )
            .await;

        match outcome {
            Ok(StreamInnerOutcome::Completed) => Ok(()),
            Ok(StreamInnerOutcome::UnsupportedTools(msg)) => {
                Err(ChatStreamError::UnsupportedTools(msg))
            }
            Err(QueueTaskError::Cancelled(_)) => Err(ChatStreamError::Cancelled),
            Err(QueueTaskError::Execution(_)) if user_cancel.is_cancelled() => {
                Err(ChatStreamError::Cancelled)
            }
            Err(e) => Err(ChatStreamError::Other(e.to_string())),
        }
    }

    pub async fn test_provider_record(
        &self,
        provider: &ResolvedProvider,
        user_ctx: Option<TaskUserContext>,
    ) -> ProviderTestResultDto {
        let start = Instant::now();
        let timeout = Duration::from_secs(provider.timeout_secs.clamp(5, 300) as u64);

        if provider.provider_kind == ProviderKind::AgyCli {
            let agy = self.agy.clone();
            let exe = provider.base_url.clone();
            let model = provider.chat_model.clone();
            let model_out = model.clone();
            let effort = provider.thinking_effort.clone();
            let res = self
                .queue
                .run_task(
                    QueueLane::Generation,
                    TaskPriority::High,
                    "provider_test",
                    format!("Testing Antigravity CLI provider {}", provider.name),
                    user_ctx,
                    Some(120_000),
                    move |cancel_token| async move {
                        agy.complete(
                            &exe,
                            &model,
                            effort.as_deref(),
                            None,
                            "Reply with exact word: OK",
                            false,
                            timeout,
                            cancel_token,
                        )
                        .await
                        .map_err(|e| e.to_string())
                    },
                )
                .await;
            let latency_ms = start.elapsed().as_millis() as u64;
            return match res {
                Ok(txt) => ProviderTestResultDto {
                    success: true,
                    latency_ms,
                    model: model_out,
                    response: Some(txt),
                    error: None,
                },
                Err(err) => ProviderTestResultDto {
                    success: false,
                    latency_ms,
                    model: model_out,
                    response: None,
                    error: Some(err.to_string()),
                },
            };
        }

        // Embedding-only provider (no chat_model configured): test `/embeddings` directly.
        if provider.chat_model.trim().is_empty() {
            let Some(emb_model) = provider
                .embedding_model
                .clone()
                .filter(|s| !s.trim().is_empty())
            else {
                return ProviderTestResultDto {
                    success: false,
                    latency_ms: start.elapsed().as_millis() as u64,
                    model: String::new(),
                    response: None,
                    error: Some(
                        "Neither chatModel nor embeddingModel is configured on this provider"
                            .to_string(),
                    ),
                };
            };

            let endpoint_check = format!("{}/embeddings", provider.openai_v1_base);
            if let Err(e) = self
                .ssrf
                .validate_and_build_client(&endpoint_check, UrlPolicy::AllowAdminLocalAi, timeout)
                .await
            {
                return ProviderTestResultDto {
                    success: false,
                    latency_ms: start.elapsed().as_millis() as u64,
                    model: emb_model,
                    response: None,
                    error: Some(e.to_string()),
                };
            }

            let mut payload = json!({
                "model": emb_model,
                "input": ["Axiom embedding connectivity check"],
            });
            if provider.provider_kind == ProviderKind::Lmstudio {
                payload["encoding_format"] = json!("float");
            }
            let model_out = emb_model.clone();
            let ssrf = self.ssrf.clone();
            let affinity = self.local_affinity.clone();
            let provider_owned = provider.clone();

            let res = self
                .queue
                .run_task(
                    QueueLane::Embedding,
                    TaskPriority::High,
                    "provider_test",
                    format!("Testing embedding provider {}", provider.name),
                    user_ctx,
                    Some(120_000),
                    move |cancel_token| async move {
                        execute_openai_embeddings_request(
                            &ssrf,
                            &affinity,
                            &provider_owned,
                            &emb_model,
                            TaskPriority::High,
                            payload,
                            1,
                            timeout,
                            cancel_token,
                        )
                        .await
                        .map_err(ai_attempt_error_to_queue_string)
                    },
                )
                .await;

            let latency_ms = start.elapsed().as_millis() as u64;
            return match res {
                Ok(vecs) => {
                    let dim = vecs.first().map(|v| v.len()).unwrap_or(0);
                    ProviderTestResultDto {
                        success: true,
                        latency_ms,
                        model: model_out,
                        response: Some(format!("OK ({dim}-dim embedding vector)")),
                        error: None,
                    }
                }
                Err(err) => ProviderTestResultDto {
                    success: false,
                    latency_ms,
                    model: model_out,
                    response: None,
                    error: Some(strip_connect_err_tag(err).1.to_string()),
                },
            };
        }

        let endpoint_check = format!("{}/chat/completions", provider.openai_v1_base);
        if let Err(e) = self
            .ssrf
            .validate_and_build_client(&endpoint_check, UrlPolicy::AllowAdminLocalAi, timeout)
            .await
        {
            return ProviderTestResultDto {
                success: false,
                latency_ms: start.elapsed().as_millis() as u64,
                model: provider.chat_model.clone(),
                response: None,
                error: Some(e.to_string()),
            };
        }

        let payload = json!({
            "model": provider.chat_model,
            "messages": [
                { "role": "user", "content": "Reply with exactly: OK" }
            ],
            "temperature": 0.0,
            "max_tokens": 256,
            "reasoning_effort": "none",
        });
        let model_name = provider.chat_model.clone();
        let model_for_load = model_name.clone();
        let ssrf = self.ssrf.clone();
        let affinity = self.local_affinity.clone();
        let provider_owned = provider.clone();

        let res = self
            .queue
            .run_task(
                QueueLane::Generation,
                TaskPriority::High,
                "provider_test",
                format!("Testing provider {}", provider.name),
                user_ctx,
                Some(120_000),
                move |cancel_token| async move {
                    execute_openai_chat_request(
                        &ssrf,
                        &affinity,
                        &provider_owned,
                        &model_for_load,
                        TaskPriority::High,
                        payload,
                        timeout,
                        1,
                        cancel_token,
                    )
                    .await
                    .map_err(ai_attempt_error_to_queue_string)
                },
            )
            .await;

        let latency_ms = start.elapsed().as_millis() as u64;
        match res {
            Ok(txt) => ProviderTestResultDto {
                success: true,
                latency_ms,
                model: model_name,
                response: Some(txt),
                error: None,
            },
            Err(err) => ProviderTestResultDto {
                success: false,
                latency_ms,
                model: model_name,
                response: None,
                error: Some(strip_connect_err_tag(err).1.to_string()),
            },
        }
    }

    pub async fn analyze_image(
        &self,
        user_id: &str,
        provider_id: Option<&str>,
        image_base64: &str,
        mime_type: &str,
        prompt: &str,
        priority: TaskPriority,
    ) -> Result<String, QueueTaskError> {
        let (provider, was_pinned) = self
            .resolve_provider_with_default_fallback(user_id, provider_id)
            .await
            .map_err(|e| QueueTaskError::Execution(e.to_string()))?;

        let primary_id = provider.id.clone();
        match self
            .analyze_image_for_provider(user_id, provider, image_base64, mime_type, prompt, priority)
            .await
        {
            Ok(txt) => Ok(txt),
            Err(err) => {
                let (is_connect_err, clean_err) = strip_connect_err_tag(err);
                if was_pinned && is_connect_err {
                    if let Some(fallback_provider) = self
                        .resolve_distinct_default_provider(user_id, &primary_id)
                        .await
                    {
                        tracing::warn!(
                            user_id = %user_id,
                            failed_provider_id = %primary_id,
                            fallback_provider_id = %fallback_provider.id,
                            "Pinned vision AI provider unreachable; failing over to default provider"
                        );
                        return self
                            .analyze_image_for_provider(
                                user_id,
                                fallback_provider,
                                image_base64,
                                mime_type,
                                prompt,
                                priority,
                            )
                            .await
                            .map_err(|e| strip_connect_err_tag(e).1);
                    }
                }
                Err(clean_err)
            }
        }
    }

    async fn analyze_image_for_provider(
        &self,
        user_id: &str,
        provider: ResolvedProvider,
        image_base64: &str,
        mime_type: &str,
        prompt: &str,
        priority: TaskPriority,
    ) -> Result<String, QueueTaskError> {
        let model = provider
            .vision_model
            .clone()
            .unwrap_or_else(|| provider.chat_model.clone());
        let timeout = Duration::from_secs(provider.timeout_secs.clamp(10, 300) as u64);

        if provider.provider_kind == ProviderKind::AgyCli {
            let agy = self.agy.clone();
            let exe = provider.base_url.clone();
            let effort = provider.thinking_effort.clone();
            let img_b64 = image_base64.to_string();
            let mime = mime_type.to_string();
            let prompt_owned = prompt.to_string();
            let user_ctx = Some(TaskUserContext {
                user_id: Some(user_id.to_string()),
                username: user_id.to_string(),
            });

            return self
                .queue
                .run_task(
                    QueueLane::OcrVision,
                    priority,
                    "vision_ocr",
                    format!("Vision OCR via {}", provider.name),
                    user_ctx,
                    None,
                    move |cancel_token| async move {
                        agy.analyze_image(
                            &exe,
                            &model,
                            effort.as_deref(),
                            &img_b64,
                            &mime,
                            &prompt_owned,
                            timeout,
                            cancel_token,
                        )
                        .await
                        .map_err(|e| match e {
                            AgyRunError::Cancelled => "Cancelled".to_string(),
                            AgyRunError::Execution(msg) => msg,
                        })
                    },
                )
                .await;
        }

        let endpoint_check = format!("{}/chat/completions", provider.openai_v1_base);
        self.ssrf
            .validate_and_build_client(&endpoint_check, UrlPolicy::AllowAdminLocalAi, timeout)
            .await
            .map_err(|e| QueueTaskError::Execution(e.to_string()))?;

        let data_url = format!("data:{mime_type};base64,{image_base64}");
        let payload = json!({
            "model": model,
            "messages": [
                {
                    "role": "user",
                    "content": [
                        { "type": "text", "text": prompt },
                        { "type": "image_url", "image_url": { "url": data_url } }
                    ]
                }
            ],
            "temperature": 0.1,
            "max_tokens": 4096
        });

        let user_ctx = Some(TaskUserContext {
            user_id: Some(user_id.to_string()),
            username: user_id.to_string(),
        });
        let ssrf = self.ssrf.clone();
        let affinity = self.local_affinity.clone();
        let provider_name = provider.name.clone();

        self.queue
            .run_task(
                QueueLane::OcrVision,
                priority,
                "vision_ocr",
                format!("Vision OCR via {provider_name}"),
                user_ctx,
                None,
                move |cancel_token| async move {
                    execute_openai_chat_request(
                        &ssrf,
                        &affinity,
                        &provider,
                        &model,
                        priority,
                        payload,
                        timeout,
                        1,
                        cancel_token,
                    )
                    .await
                    .map_err(ai_attempt_error_to_queue_string)
                },
            )
            .await
    }

    pub async fn generate_embeddings_raw(
        &self,
        user_id: &str,
        provider_id: Option<&str>,
        texts: &[String],
        priority: TaskPriority,
    ) -> Result<(String, Vec<Vec<f32>>), QueueTaskError> {
        if texts.is_empty() {
            return Ok((String::new(), Vec::new()));
        }

        // 1. Honor an explicitly assigned dedicated Embedding Provider first (e.g., local LM Studio
        //    paired with Antigravity CLI / cloud LLM for chat & analysis).
        if let Some(dedicated) = self
            .resolve_dedicated_embedding_provider(user_id)
            .await
            .map_err(|e| QueueTaskError::Execution(e.to_string()))?
        {
            return self
                .generate_embeddings_for_provider(user_id, dedicated, texts, priority)
                .await
                .map_err(|e| strip_connect_err_tag(e).1);
        }

        // 2. Fall back to the pinned/default provider, or any non-CLI provider with an embedding model.
        let resolved = match self
            .resolve_provider_with_default_fallback(user_id, provider_id)
            .await
        {
            Ok(pair) => pair,
            Err(AppError::NotFound(_)) => {
                match self
                    .resolve_fallback_embedding_provider(user_id)
                    .await
                    .map_err(|e| QueueTaskError::Execution(e.to_string()))?
                {
                    Some(fallback) => (fallback, false),
                    None => {
                        return Err(QueueTaskError::Execution(
                            NO_EMBEDDING_PROVIDER_SENTINEL.to_string(),
                        ));
                    }
                }
            }
            Err(e) => return Err(QueueTaskError::Execution(e.to_string())),
        };

        let (provider, was_pinned) = resolved;

        let primary_id = provider.id.clone();
        match self
            .generate_embeddings_for_provider(user_id, provider, texts, priority)
            .await
        {
            Ok(out) => Ok(out),
            Err(err) => {
                let (is_connect_err, clean_err) = strip_connect_err_tag(err);
                if was_pinned && is_connect_err {
                    if let Some(fallback_provider) = self
                        .resolve_distinct_default_provider(user_id, &primary_id)
                        .await
                    {
                        tracing::warn!(
                            user_id = %user_id,
                            failed_provider_id = %primary_id,
                            fallback_provider_id = %fallback_provider.id,
                            "Pinned embedding AI provider unreachable; failing over to default provider"
                        );
                        return self
                            .generate_embeddings_for_provider(
                                user_id,
                                fallback_provider,
                                texts,
                                priority,
                            )
                            .await
                            .map_err(|e| strip_connect_err_tag(e).1);
                    }
                }
                Err(clean_err)
            }
        }
    }

    async fn generate_embeddings_for_provider(
        &self,
        user_id: &str,
        mut provider: ResolvedProvider,
        texts: &[String],
        priority: TaskPriority,
    ) -> Result<(String, Vec<Vec<f32>>), QueueTaskError> {
        if provider.provider_kind == ProviderKind::AgyCli {
            match self
                .resolve_fallback_embedding_provider(user_id)
                .await
                .map_err(|e| QueueTaskError::Execution(e.to_string()))?
            {
                Some(fallback) => provider = fallback,
                None => {
                    return Err(QueueTaskError::Execution(
                        NO_EMBEDDING_PROVIDER_SENTINEL.to_string(),
                    ));
                }
            }
        } else if provider.embedding_model.is_none() {
            if let Some(fallback) = self
                .resolve_fallback_embedding_provider(user_id)
                .await
                .map_err(|e| QueueTaskError::Execution(e.to_string()))?
            {
                provider = fallback;
            }
        }

        let emb_model = provider
            .embedding_model
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| provider.chat_model.clone());

        let endpoint_check = format!("{}/embeddings", provider.openai_v1_base);
        let timeout = Duration::from_secs(provider.timeout_secs.clamp(10, 300) as u64);
        self.ssrf
            .validate_and_build_client(&endpoint_check, UrlPolicy::AllowAdminLocalAi, timeout)
            .await
            .map_err(|e| QueueTaskError::Execution(e.to_string()))?;

        let mut payload = json!({
            "model": emb_model,
            "input": texts,
        });
        if provider.provider_kind == ProviderKind::Lmstudio {
            payload["encoding_format"] = json!("float");
        }

        let model_out = emb_model.clone();
        let expected_len = texts.len();
        let user_ctx = Some(TaskUserContext {
            user_id: Some(user_id.to_string()),
            username: user_id.to_string(),
        });
        let ssrf = self.ssrf.clone();
        let affinity = self.local_affinity.clone();
        let provider_name = provider.name.clone();

        let vectors = self
            .queue
            .run_task(
                QueueLane::Embedding,
                priority,
                "embedding_batch",
                format!("Generating {expected_len} embeddings via {provider_name}"),
                user_ctx,
                None,
                move |cancel_token| async move {
                    execute_openai_embeddings_request(
                        &ssrf,
                        &affinity,
                        &provider,
                        &emb_model,
                        priority,
                        payload,
                        expected_len,
                        timeout,
                        cancel_token,
                    )
                    .await
                    .map_err(ai_attempt_error_to_queue_string)
                },
            )
            .await?;

        Ok((model_out, vectors))
    }

    pub async fn discover_models(
        &self,
        raw_url: &str,
        kind_opt: Option<ProviderKind>,
        api_key_opt: Option<&str>,
    ) -> Result<DiscoverModelsResponse, AppError> {
        let inferred_kind = kind_opt.unwrap_or_else(|| {
            let trimmed = raw_url.trim();
            let lower = trimmed.to_ascii_lowercase().replace('\\', "/");
            if lower == "agy"
                || lower == "agy.exe"
                || lower == "agy.cmd"
                || lower.ends_with("/agy")
                || lower.ends_with("/agy.exe")
                || lower.ends_with("/agy.cmd")
            {
                ProviderKind::AgyCli
            } else if lower.contains(":11434") || lower.contains("ollama") {
                ProviderKind::Ollama
            } else if lower.contains(":1234") {
                ProviderKind::Lmstudio
            } else {
                ProviderKind::Custom
            }
        });

        if inferred_kind == ProviderKind::AgyCli {
            return self.agy.discover_models(raw_url).await;
        }

        let raw_trimmed = raw_url.trim();
        let timeout = Duration::from_secs(10);
        if !raw_trimmed.is_empty() && has_explicit_scheme(raw_trimmed) {
            self.ssrf
                .validate_and_build_client(raw_trimmed, UrlPolicy::AllowAdminLocalAi, timeout)
                .await?;
        }

        let (native_base, openai_v1_base) =
            Self::normalize_provider_urls(inferred_kind, raw_trimmed);
        let (_, client) = self
            .ssrf
            .validate_and_build_client(&openai_v1_base, UrlPolicy::AllowAdminLocalAi, timeout)
            .await?;

        let mut models: Vec<DiscoveredModelDto> = Vec::new();
        let auth_header = api_key_opt
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        // 1. Ollama `/api/tags`
        if inferred_kind == ProviderKind::Ollama
            || raw_url.contains(":11434")
            || raw_url.to_ascii_lowercase().contains("ollama")
        {
            let tags_url = format!("{native_base}/api/tags");
            if let Ok(resp) =
                send_get_with_localhost_fallback(&client, &tags_url, auth_header.as_deref()).await
            {
                if resp.status().is_success() {
                    if let Ok(body) = resp.json::<Value>().await {
                        if let Some(arr) = body.get("models").and_then(|m| m.as_array()) {
                            for m in arr {
                                let id = m
                                    .get("name")
                                    .or_else(|| m.get("model"))
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .trim()
                                    .to_string();
                                if id.is_empty() {
                                    continue;
                                }
                                let kind = classify_model_kind(&id, m.get("capabilities"));
                                let ctx = m
                                    .get("details")
                                    .and_then(|d| d.get("context_length"))
                                    .and_then(|v| v.as_u64())
                                    .map(|v| v as u32);
                                models.push(DiscoveredModelDto {
                                    id,
                                    display_name: None,
                                    kind,
                                    loaded: true,
                                    context_length: ctx,
                                    effort_adjustable: false,
                                    default_effort: None,
                                    available_efforts: Vec::new(),
                                });
                            }
                        }
                    }
                }
            }
        }

        // 2. LM Studio `/api/v0/models`
        if models.is_empty()
            && (inferred_kind == ProviderKind::Lmstudio || raw_url.contains(":1234"))
        {
            let lms_url = format!("{native_base}/api/v0/models");
            if let Ok(resp) =
                send_get_with_localhost_fallback(&client, &lms_url, auth_header.as_deref()).await
            {
                if resp.status().is_success() {
                    if let Ok(body) = resp.json::<Value>().await {
                        if let Some(arr) = body.get("data").and_then(|d| d.as_array()) {
                            for m in arr {
                                let id = m
                                    .get("id")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .trim()
                                    .to_string();
                                if id.is_empty() {
                                    continue;
                                }
                                let raw_type = m.get("type").and_then(|v| v.as_str()).unwrap_or("");
                                let loaded = m
                                    .get("state")
                                    .and_then(|v| v.as_str())
                                    .map(|s| s == "loaded")
                                    .unwrap_or(false);
                                let ctx = m
                                    .get("loaded_context_length")
                                    .or_else(|| m.get("max_context_length"))
                                    .and_then(|v| v.as_u64())
                                    .map(|v| v as u32);
                                let kind = if raw_type == "embeddings" || is_embedding_model_name(&id)
                                {
                                    "embedding".to_string()
                                } else if raw_type == "vlm" || is_vision_model_name(&id) {
                                    "vision".to_string()
                                } else {
                                    "llm".to_string()
                                };
                                models.push(DiscoveredModelDto {
                                    id,
                                    display_name: None,
                                    kind,
                                    loaded,
                                    context_length: ctx,
                                    effort_adjustable: false,
                                    default_effort: None,
                                    available_efforts: Vec::new(),
                                });
                            }
                        }
                    }
                }
            }
        }

        // 3. Fallback OpenAI-compat `/v1/models`
        if models.is_empty() {
            let v1_url = format!("{openai_v1_base}/models");
            let allow_rewrite =
                matches!(inferred_kind, ProviderKind::Lmstudio | ProviderKind::Ollama);
            let resp = if allow_rewrite {
                send_get_with_localhost_fallback(&client, &v1_url, auth_header.as_deref()).await
            } else {
                let mut req = client.get(&v1_url);
                if let Some(ref key) = auth_header {
                    req = req.bearer_auth(key);
                }
                req.send().await
            }
            .map_err(|e| {
                AppError::BadRequest(format!("Failed reaching provider models endpoint: {e}"))
            })?;
            if !resp.status().is_success() {
                let st = resp.status();
                let txt = resp.text().await.unwrap_or_default();
                return Err(AppError::BadRequest(format!(
                    "Provider models endpoint returned HTTP {st}: {txt}"
                )));
            }
            let body: Value = resp.json().await.map_err(|e| {
                AppError::BadRequest(format!("Invalid JSON from models endpoint: {e}"))
            })?;
            if let Some(arr) = body.get("data").and_then(|d| d.as_array()) {
                for m in arr {
                    let id = m
                        .get("id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    if id.is_empty() {
                        continue;
                    }
                    let kind = classify_model_kind(&id, None);
                    models.push(DiscoveredModelDto {
                        id,
                        display_name: None,
                        kind,
                        loaded: true,
                        context_length: None,
                        effort_adjustable: false,
                        default_effort: None,
                        available_efforts: Vec::new(),
                    });
                }
            }
        }

        let mut llm_models = Vec::new();
        let mut embedding_models = Vec::new();
        let mut vision_models = Vec::new();

        for m in &models {
            match m.kind.as_str() {
                "embedding" => embedding_models.push(m.id.clone()),
                "vision" => {
                    vision_models.push(m.id.clone());
                    llm_models.push(m.id.clone());
                }
                _ => llm_models.push(m.id.clone()),
            }
        }

        Ok(DiscoverModelsResponse {
            models,
            llm_models,
            embedding_models,
            vision_models,
            normalized_url: openai_v1_base,
        })
    }

    pub async fn pull_ollama_model_stream(
        &self,
        raw_url: &str,
        model: &str,
        cancel_token: CancellationToken,
    ) -> Result<mpsc::Receiver<Result<PullProgressEvent, String>>, AppError> {
        let clean_model = model.trim().to_string();
        if clean_model.is_empty() {
            return Err(AppError::BadRequest("Model name is required".to_string()));
        }
        let raw_trimmed = raw_url.trim();
        if !raw_trimmed.is_empty() && has_explicit_scheme(raw_trimmed) {
            self.ssrf
                .validate_and_build_client(
                    raw_trimmed,
                    UrlPolicy::AllowAdminLocalAi,
                    Duration::from_secs(3600),
                )
                .await?;
        }
        let (native_base, _) = Self::normalize_provider_urls(ProviderKind::Ollama, raw_trimmed);
        let pull_url = format!("{native_base}/api/pull");
        let (_, client) = self
            .ssrf
            .validate_and_build_client(
                &pull_url,
                UrlPolicy::AllowAdminLocalAi,
                Duration::from_secs(3600),
            )
            .await?;

        let (tx, rx) = mpsc::channel(32);

        tokio::spawn(async move {
            let req = client
                .post(&pull_url)
                .json(&json!({ "name": clean_model, "stream": true }))
                .send();

            let resp = tokio::select! {
                r = req => match r {
                    Ok(resp) => resp,
                    Err(e) => {
                        let _ = tx.send(Err(format!("Failed connecting to Ollama pull: {e}"))).await;
                        return;
                    }
                },
                _ = cancel_token.cancelled() => return,
            };

            if !resp.status().is_success() {
                let st = resp.status();
                let txt = resp.text().await.unwrap_or_default();
                let _ = tx
                    .send(Err(format!("Ollama pull HTTP {st}: {txt}")))
                    .await;
                return;
            }

            let mut byte_stream = resp.bytes_stream();
            let mut raw_buf: Vec<u8> = Vec::new();
            let mut layers: HashMap<String, (u64, u64)> = HashMap::new();
            let mut saw_terminal_event = false;

            loop {
                let next_chunk = tokio::select! {
                    c = byte_stream.next() => c,
                    _ = cancel_token.cancelled() => return,
                };

                let Some(chunk_res) = next_chunk else {
                    break;
                };

                let bytes = match chunk_res {
                    Ok(b) => b,
                    Err(e) => {
                        let _ = tx.send(Err(format!("Stream read error: {e}"))).await;
                        return;
                    }
                };

                raw_buf.extend_from_slice(&bytes);
                while let Some(nl_idx) = raw_buf.iter().position(|&b| b == b'\n') {
                    let line_bytes: Vec<u8> = raw_buf.drain(..=nl_idx).collect();
                    let line = String::from_utf8_lossy(&line_bytes).trim().to_string();
                    if line.is_empty() {
                        continue;
                    }
                    if !process_ollama_pull_line(
                        &line,
                        &clean_model,
                        &mut layers,
                        &mut saw_terminal_event,
                        &tx,
                    )
                    .await
                    {
                        return;
                    }
                }
            }

            let trailing = String::from_utf8_lossy(&raw_buf).trim().to_string();
            if !trailing.is_empty()
                && !process_ollama_pull_line(
                    &trailing,
                    &clean_model,
                    &mut layers,
                    &mut saw_terminal_event,
                    &tx,
                )
                .await
            {
                return;
            }

            if !saw_terminal_event {
                let (total_bytes, completed_bytes): (u64, u64) =
                    layers.values().fold((0u64, 0u64), |acc, &(t, c)| {
                        (acc.0.saturating_add(t), acc.1.saturating_add(c))
                    });
                let percent = if total_bytes > 0 {
                    ((completed_bytes as f64 / total_bytes as f64) * 100.0)
                        .round()
                        .clamp(0.0, 99.0) as u8
                } else {
                    0
                };
                let _ = tx
                    .send(Ok(PullProgressEvent {
                        status: "error".to_string(),
                        model: clean_model,
                        message:
                            "Ollama pull stream ended unexpectedly before completion (incomplete stream)"
                                .to_string(),
                        percent,
                        layer_count: layers.len(),
                        total_bytes,
                        completed_bytes,
                    }))
                    .await;
            }
        });

        Ok(rx)
    }
}

fn has_explicit_scheme(s: &str) -> bool {
    if s.contains("://") {
        return true;
    }
    if s.starts_with('[') {
        return false;
    }
    if let Some(colon_idx) = s.find(':') {
        let prefix = &s[..colon_idx];
        let valid_scheme = !prefix.is_empty()
            && prefix.as_bytes()[0].is_ascii_alphabetic()
            && prefix
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'));
        if valid_scheme {
            let rest = &s[colon_idx + 1..];
            let port_candidate = rest.split(['/', '?', '#']).next().unwrap_or("");
            if port_candidate.parse::<u16>().is_err() {
                return true;
            }
        }
    }
    false
}

async fn process_ollama_pull_line(
    line: &str,
    clean_model: &str,
    layers: &mut HashMap<String, (u64, u64)>,
    saw_terminal_event: &mut bool,
    tx: &mpsc::Sender<Result<PullProgressEvent, String>>,
) -> bool {
    if let Ok(obj) = serde_json::from_str::<Value>(line) {
        if let Some(err_str) = obj.get("error").and_then(|v| v.as_str()) {
            *saw_terminal_event = true;
            let _ = tx.send(Err(err_str.to_string())).await;
            return false;
        }
        let status_str = obj
            .get("status")
            .and_then(|v| v.as_str())
            .unwrap_or("pulling")
            .to_string();
        if status_str == "success" || status_str == "error" {
            *saw_terminal_event = true;
        }
        if let Some(digest) = obj.get("digest").and_then(|v| v.as_str()) {
            let total = obj.get("total").and_then(|v| v.as_u64()).unwrap_or(0);
            let completed = obj.get("completed").and_then(|v| v.as_u64()).unwrap_or(0);
            let entry = layers.entry(digest.to_string()).or_insert((0, 0));
            if total > 0 {
                entry.0 = total;
            }
            if completed > entry.1 {
                entry.1 = completed;
            }
        }

        let (total_bytes, completed_bytes): (u64, u64) =
            layers.values().fold((0u64, 0u64), |acc, &(t, c)| {
                (acc.0.saturating_add(t), acc.1.saturating_add(c))
            });
        let percent = if status_str == "success" {
            100
        } else if total_bytes > 0 {
            ((completed_bytes as f64 / total_bytes as f64) * 100.0)
                .round()
                .clamp(0.0, 100.0) as u8
        } else {
            0
        };

        let evt = PullProgressEvent {
            status: status_str.clone(),
            model: clean_model.to_string(),
            message: status_str,
            percent,
            layer_count: layers.len(),
            total_bytes,
            completed_bytes,
        };
        if tx.send(Ok(evt)).await.is_err() {
            return false;
        }
    }
    true
}

#[async_trait]
impl VisionOcrProvider for AiService {
    async fn is_vision_available(&self, user_id: Option<&str>) -> bool {
        let Some(uid) = user_id else {
            return false;
        };
        self.resolve_provider(uid, None).await.is_ok()
    }

    async fn extract_text_from_png(
        &self,
        png_base64: &str,
        user_id: Option<&str>,
        priority: TaskPriority,
    ) -> anyhow::Result<Option<String>> {
        let Some(uid) = user_id else {
            return Ok(None);
        };
        let custom_vision_prompt = self
            .settings
            .get_effective_prompt(uid, axiom_shared::prompts::PROMPT_KEY_VISION)
            .await
            .ok();
        let prompt = match custom_vision_prompt {
            Some(p) if !p.trim().is_empty() && p.contains("[BLANK PAGE]") => p,
            _ => DEFAULT_OCR_VISION_PROMPT.to_string(),
        };

        let raw = self
            .analyze_image(uid, None, png_base64, "image/png", &prompt, priority)
            .await
            .map_err(anyhow::Error::new)?;

        let cleaned = strip_think_tags(&raw);
        if cleaned.is_empty() || cleaned.contains("[BLANK PAGE]") {
            return Ok(None);
        }
        Ok(Some(cleaned))
    }
}

fn effective_auth_token(provider: &ResolvedProvider) -> String {
    match provider.api_key.as_deref().map(str::trim) {
        Some(k) if !k.is_empty() => k.to_string(),
        _ => match provider.provider_kind {
            ProviderKind::Lmstudio => "lm-studio".to_string(),
            _ => "ollama".to_string(),
        },
    }
}

const CONNECT_ERR_TAG: &str = "AXIOM_CONNECT_ERR:";

#[derive(Debug, Clone)]
enum AiAttemptError {
    Cancelled,
    Connect(String),
    Http { status: u16, body: String },
    Other(String),
}

fn ai_attempt_error_to_queue_string(err: AiAttemptError) -> String {
    match err {
        AiAttemptError::Cancelled => "Cancelled".to_string(),
        AiAttemptError::Connect(msg) => format!("{CONNECT_ERR_TAG}{msg}"),
        AiAttemptError::Http { status, body } => format!("AI HTTP {status}: {body}"),
        AiAttemptError::Other(msg) => msg,
    }
}

fn strip_connect_err_tag(err: QueueTaskError) -> (bool, QueueTaskError) {
    match err {
        QueueTaskError::Execution(msg) => {
            if let Some(clean) = msg.strip_prefix(CONNECT_ERR_TAG) {
                (true, QueueTaskError::Execution(clean.to_string()))
            } else {
                (false, QueueTaskError::Execution(msg))
            }
        }
        other => (false, other),
    }
}

fn is_lmstudio_model_unloaded_error(status: u16, body: &str) -> bool {
    if !matches!(status, 400 | 404 | 503) {
        return false;
    }
    let lower = body.to_ascii_lowercase();
    lower.contains("no model loaded")
        || lower.contains("not loaded")
        || lower.contains("unloaded")
        || lower.contains("model_not_found")
        || lower.contains("failed to load model")
}

fn rewrite_localhost_to_ipv4(raw_url: &str) -> Option<String> {
    let mut parsed = url::Url::parse(raw_url).ok()?;
    let host = parsed.host_str()?.trim_end_matches('.');
    if !host.eq_ignore_ascii_case("localhost") {
        return None;
    }
    parsed.set_host(Some("127.0.0.1")).ok()?;
    let mut out = parsed.to_string();
    if !raw_url.ends_with('/')
        && parsed.path() == "/"
        && parsed.query().is_none()
        && parsed.fragment().is_none()
    {
        out.pop();
    }
    Some(out)
}

async fn load_lmstudio_model(
    ssrf: &SsrfGuard,
    native_base: &mut String,
    auth_token: &str,
    model_id: &str,
    request_timeout: Duration,
    cancel_token: CancellationToken,
) -> Result<(), AiAttemptError> {
    let load_timeout = request_timeout.max(Duration::from_secs(120));
    let mut load_url = format!("{}/api/v1/models/load", native_base.trim_end_matches('/'));
    let (_, load_client) = ssrf
        .validate_and_build_client(&load_url, UrlPolicy::AllowAdminLocalAi, load_timeout)
        .await
        .map_err(|e| AiAttemptError::Other(e.to_string()))?;
    let body = json!({ "model": model_id });

    let mut did_rewrite = false;
    let resp = loop {
        let req_fut = load_client
            .post(&load_url)
            .bearer_auth(auth_token)
            .json(&body)
            .send();
        let sent = tokio::select! {
            r = req_fut => r,
            _ = cancel_token.cancelled() => return Err(AiAttemptError::Cancelled),
        };
        match sent {
            Ok(r) => break r,
            Err(e) if e.is_connect() && !did_rewrite => {
                did_rewrite = true;
                if let Some(ipv4_native) = rewrite_localhost_to_ipv4(native_base) {
                    *native_base = ipv4_native;
                    load_url = format!("{}/api/v1/models/load", native_base.trim_end_matches('/'));
                    continue;
                }
                return Err(AiAttemptError::Connect(format!(
                    "LM Studio model load connect failed ({load_url}): {e}"
                )));
            }
            Err(e) if e.is_connect() => {
                return Err(AiAttemptError::Connect(format!(
                    "LM Studio model load connect failed ({load_url}): {e}"
                )));
            }
            Err(e) => {
                return Err(AiAttemptError::Other(format!(
                    "LM Studio model load request failed ({load_url}): {e}"
                )));
            }
        }
    };

    if !resp.status().is_success() {
        let st = resp.status().as_u16();
        let txt = resp.text().await.unwrap_or_default();
        return Err(AiAttemptError::Http {
            status: st,
            body: format!("LM Studio /api/v1/models/load failed ({st}): {txt}"),
        });
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn load_lmstudio_model_singleflight(
    ssrf: &SsrfGuard,
    affinity: &LocalModelAffinityCoordinator,
    native_base: &mut String,
    auth_token: &str,
    model_id: &str,
    attempt_started: Instant,
    request_timeout: Duration,
    cancel_token: CancellationToken,
) -> Result<(), AiAttemptError> {
    let loader_lock = affinity.loader_mutex(native_base, model_id);
    let mut last_loaded_guard = tokio::select! {
        g = loader_lock.lock() => g,
        _ = cancel_token.cancelled() => return Err(AiAttemptError::Cancelled),
    };
    // If a sibling parallel worker already finished loading `model_id` after our failed attempt began,
    // skip issuing a duplicate `/api/v1/models/load` request and retry inference immediately!
    if last_loaded_guard.is_some_and(|loaded_at| loaded_at >= attempt_started) {
        return Ok(());
    }
    load_lmstudio_model(
        ssrf,
        native_base,
        auth_token,
        model_id,
        request_timeout,
        cancel_token,
    )
    .await?;
    *last_loaded_guard = Some(Instant::now());
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn execute_openai_chat_request(
    ssrf: &SsrfGuard,
    affinity: &LocalModelAffinityCoordinator,
    provider: &ResolvedProvider,
    model_for_load: &str,
    priority: TaskPriority,
    payload: Value,
    timeout: Duration,
    max_attempts: u32,
    cancel_token: CancellationToken,
) -> Result<String, AiAttemptError> {
    let _local_lease = affinity
        .acquire_if_local(
            provider.provider_kind,
            &provider.native_base,
            model_for_load,
            priority,
            &cancel_token,
        )
        .await?;
    let allow_localhost_ipv4_rewrite =
        matches!(provider.provider_kind, ProviderKind::Lmstudio | ProviderKind::Ollama);
    let mut endpoint = format!("{}/chat/completions", provider.openai_v1_base);
    let mut native_base = provider.native_base.clone();
    let (_, client) = ssrf
        .validate_and_build_client(&endpoint, UrlPolicy::AllowAdminLocalAi, timeout)
        .await
        .map_err(|e| AiAttemptError::Other(e.to_string()))?;
    let auth_token = effective_auth_token(provider);

    let mut did_rewrite_localhost = false;
    let mut cold_load_attempts = 0u8;
    let mut last_err = String::new();

    for attempt in 0..max_attempts.max(1) {
        let res = loop {
            if cancel_token.is_cancelled() {
                return Err(AiAttemptError::Cancelled);
            }
            let attempt_started = Instant::now();
            match send_chat_request_once(
                &client,
                &endpoint,
                &auth_token,
                payload.clone(),
                cancel_token.clone(),
            )
            .await
            {
                Ok(txt) => break Ok(txt),
                Err(AiAttemptError::Connect(msg))
                    if allow_localhost_ipv4_rewrite && !did_rewrite_localhost =>
                {
                    did_rewrite_localhost = true;
                    if let Some(ipv4_ep) = rewrite_localhost_to_ipv4(&endpoint) {
                        endpoint = ipv4_ep;
                        if let Some(ipv4_native) = rewrite_localhost_to_ipv4(&native_base) {
                            native_base = ipv4_native;
                        }
                        continue;
                    }
                    break Err(AiAttemptError::Connect(msg));
                }
                Err(AiAttemptError::Http { status, body })
                    if cold_load_attempts < 2
                        && provider.provider_kind == ProviderKind::Lmstudio
                        && is_lmstudio_model_unloaded_error(status, &body) =>
                {
                    cold_load_attempts += 1;
                    load_lmstudio_model_singleflight(
                        ssrf,
                        affinity,
                        &mut native_base,
                        &auth_token,
                        model_for_load,
                        attempt_started,
                        timeout,
                        cancel_token.clone(),
                    )
                    .await?;
                    continue;
                }
                Err(other) => break Err(other),
            }
        };

        match res {
            Ok(txt) => return Ok(txt),
            Err(AiAttemptError::Cancelled) => return Err(AiAttemptError::Cancelled),
            Err(AiAttemptError::Connect(msg)) => return Err(AiAttemptError::Connect(msg)),
            Err(AiAttemptError::Http { status, body }) => {
                if status == 401 || status == 403 || attempt + 1 >= max_attempts {
                    return Err(AiAttemptError::Http { status, body });
                }
                last_err = format!("AI HTTP {status}: {body}");
            }
            Err(AiAttemptError::Other(msg)) => {
                if attempt + 1 >= max_attempts {
                    return Err(AiAttemptError::Other(msg));
                }
                last_err = msg;
            }
        }
        tokio::time::sleep(Duration::from_millis(300 * (attempt as u64 + 1))).await;
    }

    Err(AiAttemptError::Other(last_err))
}

#[allow(clippy::too_many_arguments)]
async fn execute_openai_embeddings_request(
    ssrf: &SsrfGuard,
    affinity: &LocalModelAffinityCoordinator,
    provider: &ResolvedProvider,
    emb_model: &str,
    priority: TaskPriority,
    payload: Value,
    expected_len: usize,
    timeout: Duration,
    cancel_token: CancellationToken,
) -> Result<Vec<Vec<f32>>, AiAttemptError> {
    let _local_lease = affinity
        .acquire_if_local(
            provider.provider_kind,
            &provider.native_base,
            emb_model,
            priority,
            &cancel_token,
        )
        .await?;
    let allow_localhost_ipv4_rewrite =
        matches!(provider.provider_kind, ProviderKind::Lmstudio | ProviderKind::Ollama);
    let mut endpoint = format!("{}/embeddings", provider.openai_v1_base);
    let mut native_base = provider.native_base.clone();
    let (_, client) = ssrf
        .validate_and_build_client(&endpoint, UrlPolicy::AllowAdminLocalAi, timeout)
        .await
        .map_err(|e| AiAttemptError::Other(e.to_string()))?;
    let auth_token = effective_auth_token(provider);

    let mut did_rewrite_localhost = false;
    let mut cold_load_attempts = 0u8;

    let resp = loop {
        if cancel_token.is_cancelled() {
            return Err(AiAttemptError::Cancelled);
        }
        let attempt_started = Instant::now();
        let req = client
            .post(&endpoint)
            .bearer_auth(&auth_token)
            .json(&payload)
            .send();

        let sent = tokio::select! {
            r = req => r,
            _ = cancel_token.cancelled() => return Err(AiAttemptError::Cancelled),
        };

        let r = match sent {
            Ok(r) => r,
            Err(e) if e.is_connect() && allow_localhost_ipv4_rewrite && !did_rewrite_localhost => {
                did_rewrite_localhost = true;
                if let Some(ipv4_ep) = rewrite_localhost_to_ipv4(&endpoint) {
                    endpoint = ipv4_ep;
                    if let Some(ipv4_native) = rewrite_localhost_to_ipv4(&native_base) {
                        native_base = ipv4_native;
                    }
                    continue;
                }
                return Err(AiAttemptError::Connect(format!(
                    "Embedding request failed ({endpoint}): {e}"
                )));
            }
            Err(e) if e.is_connect() => {
                return Err(AiAttemptError::Connect(format!(
                    "Embedding request failed ({endpoint}): {e}"
                )));
            }
            Err(e) => {
                return Err(AiAttemptError::Other(format!(
                    "Embedding request failed ({endpoint}): {e}"
                )));
            }
        };

        if !r.status().is_success() {
            let st = r.status().as_u16();
            let txt = r.text().await.unwrap_or_default();
            if cold_load_attempts < 2
                && provider.provider_kind == ProviderKind::Lmstudio
                && is_lmstudio_model_unloaded_error(st, &txt)
            {
                cold_load_attempts += 1;
                load_lmstudio_model_singleflight(
                    ssrf,
                    affinity,
                    &mut native_base,
                    &auth_token,
                    emb_model,
                    attempt_started,
                    timeout,
                    cancel_token.clone(),
                )
                .await?;
                continue;
            }
            return Err(AiAttemptError::Other(format!("Embedding HTTP {st}: {txt}")));
        }

        break r;
    };

    let data: Value = resp
        .json()
        .await
        .map_err(|e| AiAttemptError::Other(format!("Invalid embedding JSON: {e}")))?;

    let items = data
        .get("data")
        .and_then(|d| d.as_array())
        .ok_or_else(|| {
            AiAttemptError::Other("Missing 'data' array in embedding response".to_string())
        })?;

    let mut indexed: Vec<(usize, Vec<f32>)> = Vec::with_capacity(items.len());
    for (fallback_idx, item) in items.iter().enumerate() {
        let idx = item
            .get("index")
            .and_then(|v| v.as_u64())
            .map(|v| v as usize)
            .unwrap_or(fallback_idx);
        let emb_arr = item
            .get("embedding")
            .and_then(|v| v.as_array())
            .ok_or_else(|| {
                AiAttemptError::Other("Missing embedding array element".to_string())
            })?;
        let mut vec = Vec::with_capacity(emb_arr.len());
        for val in emb_arr {
            let f = val.as_f64().ok_or_else(|| {
                AiAttemptError::Other("Non-numeric embedding component".to_string())
            })?;
            vec.push(f as f32);
        }
        indexed.push((idx, vec));
    }
    indexed.sort_by_key(|(idx, _)| *idx);
    let out: Vec<Vec<f32>> = indexed.into_iter().map(|(_, v)| v).collect();
    if out.len() != expected_len {
        return Err(AiAttemptError::Other(format!(
            "Embedding count mismatch: expected {expected_len}, got {}",
            out.len()
        )));
    }
    Ok(out)
}

async fn send_chat_request_once(
    client: &reqwest::Client,
    endpoint: &str,
    auth_token: &str,
    mut payload: Value,
    cancel_token: CancellationToken,
) -> Result<String, AiAttemptError> {
    let req_fut = client
        .post(endpoint)
        .bearer_auth(auth_token)
        .json(&payload)
        .send();

    let mut resp = tokio::select! {
        r = req_fut => r.map_err(|e| {
            let msg = format!("AI request failed ({endpoint}): {e}");
            if e.is_connect() {
                AiAttemptError::Connect(msg)
            } else {
                AiAttemptError::Other(msg)
            }
        })?,
        _ = cancel_token.cancelled() => return Err(AiAttemptError::Cancelled),
    };

    if !resp.status().is_success() {
        let status = resp.status().as_u16();
        let err_txt = resp.text().await.unwrap_or_default();
        if is_lmstudio_model_unloaded_error(status, &err_txt) {
            return Err(AiAttemptError::Http {
                status,
                body: err_txt,
            });
        }
        if (err_txt.contains("reasoning_effort") || status == 400)
            && payload.get("reasoning_effort").is_some()
        {
            if let Some(obj) = payload.as_object_mut() {
                obj.remove("reasoning_effort");
            }
            let retry_fut = client
                .post(endpoint)
                .bearer_auth(auth_token)
                .json(&payload)
                .send();
            resp = tokio::select! {
                r = retry_fut => r.map_err(|e| {
                    let msg = format!("AI retry failed ({endpoint}): {e}");
                    if e.is_connect() {
                        AiAttemptError::Connect(msg)
                    } else {
                        AiAttemptError::Other(msg)
                    }
                })?,
                _ = cancel_token.cancelled() => return Err(AiAttemptError::Cancelled),
            };
            if !resp.status().is_success() {
                let st2 = resp.status().as_u16();
                let t2 = resp.text().await.unwrap_or_default();
                return Err(AiAttemptError::Http {
                    status: st2,
                    body: t2,
                });
            }
        } else {
            return Err(AiAttemptError::Http {
                status,
                body: err_txt,
            });
        }
    }

    let data: Value = resp
        .json()
        .await
        .map_err(|e| AiAttemptError::Other(format!("Invalid AI JSON response: {e}")))?;

    let msg_obj = data
        .get("choices")
        .and_then(|c| c.as_array())
        .and_then(|a| a.first())
        .and_then(|first| first.get("message"))
        .ok_or_else(|| {
            AiAttemptError::Other("Missing choices[0].message in AI response".to_string())
        })?;

    let raw_content = msg_obj
        .get("content")
        .and_then(|c| c.as_str())
        .unwrap_or("");
    let cleaned = strip_think_tags(raw_content);
    if !cleaned.is_empty() {
        return Ok(cleaned);
    }

    if let Some(reasoning) = msg_obj
        .get("reasoning_content")
        .or_else(|| msg_obj.get("reasoning"))
        .and_then(|r| r.as_str())
    {
        if let Some(rescued) = rescue_json_from_reasoning(reasoning) {
            return Ok(rescued);
        }
    }

    Err(AiAttemptError::Other(
        "AI model spent all completion tokens in reasoning without generating final output"
            .to_string(),
    ))
}

async fn send_get_with_localhost_fallback(
    client: &reqwest::Client,
    url: &str,
    auth_header: Option<&str>,
) -> Result<reqwest::Response, reqwest::Error> {
    let mut req = client.get(url);
    if let Some(key) = auth_header {
        req = req.bearer_auth(key);
    }
    match req.send().await {
        Ok(resp) => Ok(resp),
        Err(e) if e.is_connect() => {
            if let Some(ipv4_url) = rewrite_localhost_to_ipv4(url) {
                let mut retry_req = client.get(&ipv4_url);
                if let Some(key) = auth_header {
                    retry_req = retry_req.bearer_auth(key);
                }
                return retry_req.send().await;
            }
            Err(e)
        }
        Err(e) => Err(e),
    }
}

#[allow(clippy::too_many_arguments)]
async fn stream_chat_sse_with_cancel(
    ssrf: &SsrfGuard,
    affinity: &LocalModelAffinityCoordinator,
    client: &reqwest::Client,
    provider: &ResolvedProvider,
    endpoint: &str,
    auth_token: &str,
    payload: Value,
    has_tools: bool,
    timeout: Duration,
    cancel_token: CancellationToken,
    delta_tx: mpsc::Sender<AiStreamDelta>,
) -> Result<StreamInnerOutcome, String> {
    let _local_lease = affinity
        .acquire_if_local(
            provider.provider_kind,
            &provider.native_base,
            &provider.chat_model,
            TaskPriority::High,
            &cancel_token,
        )
        .await
        .map_err(ai_attempt_error_to_queue_string)?;
    let allow_localhost_ipv4_rewrite =
        matches!(provider.provider_kind, ProviderKind::Lmstudio | ProviderKind::Ollama);
    let mut active_endpoint = endpoint.to_string();
    let mut native_base = provider.native_base.clone();
    let mut did_rewrite_localhost = false;
    let mut cold_load_attempts = 0u8;

    let resp = loop {
        let attempt_started = Instant::now();
        let req_fut = client
            .post(&active_endpoint)
            .bearer_auth(auth_token)
            .json(&payload)
            .send();

        let sent = tokio::select! {
            r = req_fut => r,
            _ = cancel_token.cancelled() => return Err("Cancelled".to_string()),
        };

        let r = match sent {
            Ok(r) => r,
            Err(e) if e.is_connect() && allow_localhost_ipv4_rewrite && !did_rewrite_localhost => {
                did_rewrite_localhost = true;
                if let Some(ipv4_ep) = rewrite_localhost_to_ipv4(&active_endpoint) {
                    active_endpoint = ipv4_ep;
                    if let Some(ipv4_native) = rewrite_localhost_to_ipv4(&native_base) {
                        native_base = ipv4_native;
                    }
                    continue;
                }
                return Err(format!("AI stream request failed ({active_endpoint}): {e}"));
            }
            Err(e) => {
                return Err(format!("AI stream request failed ({active_endpoint}): {e}"));
            }
        };

        let status = r.status();
        if !status.is_success() {
            let err_txt = r.text().await.unwrap_or_default();
            if cold_load_attempts < 2
                && provider.provider_kind == ProviderKind::Lmstudio
                && is_lmstudio_model_unloaded_error(status.as_u16(), &err_txt)
            {
                cold_load_attempts += 1;
                load_lmstudio_model_singleflight(
                    ssrf,
                    affinity,
                    &mut native_base,
                    auth_token,
                    &provider.chat_model,
                    attempt_started,
                    timeout,
                    cancel_token.clone(),
                )
                .await
                .map_err(|e| match e {
                    AiAttemptError::Cancelled => "Cancelled".to_string(),
                    AiAttemptError::Connect(m) | AiAttemptError::Other(m) => m,
                    AiAttemptError::Http { status: s, body: b } => format!("AI HTTP {s}: {b}"),
                })?;
                continue;
            }
            if has_tools && (status.as_u16() == 400 || status.as_u16() == 422) {
                return Ok(StreamInnerOutcome::UnsupportedTools(format!(
                    "HTTP {status}: {err_txt}"
                )));
            }
            return Err(format!("AI HTTP {status}: {err_txt}"));
        }

        break r;
    };

    let is_json_resp = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|ct| ct.to_ascii_lowercase().contains("application/json"))
        .unwrap_or(false);

    if is_json_resp {
        let txt = tokio::select! {
            r = resp.text() => r.map_err(|e| format!("AI response read error: {e}"))?,
            _ = cancel_token.cancelled() => return Err("Cancelled".to_string()),
        };
        if let Ok(val) = serde_json::from_str::<Value>(&txt) {
            if let Some(err_msg) = extract_sse_error_message(&val) {
                return Err(format!("AI stream error: {err_msg}"));
            }
            let _ = emit_deltas_from_openai_chunk(&val, &delta_tx).await?;
            let _ = delta_tx.send(AiStreamDelta::Done).await;
            return Ok(StreamInnerOutcome::Completed);
        }
        return Err("Invalid JSON response from AI stream endpoint".to_string());
    }

    const MAX_SSE_LINE_BYTES: usize = 2 * 1024 * 1024;
    let mut byte_stream = resp.bytes_stream();
    let mut raw_buf = Vec::<u8>::new();
    let mut saw_done = false;
    let mut saw_finish_reason = false;

    loop {
        let next_chunk = tokio::select! {
            c = byte_stream.next() => c,
            _ = cancel_token.cancelled() => return Err("Cancelled".to_string()),
        };
        let Some(chunk_res) = next_chunk else {
            break;
        };
        let chunk = chunk_res.map_err(|e| format!("AI SSE read error: {e}"))?;
        raw_buf.extend_from_slice(&chunk);

        while let Some(nl_pos) = raw_buf.iter().position(|&b| b == b'\n') {
            let line_bytes: Vec<u8> = raw_buf.drain(..=nl_pos).collect();
            let line = String::from_utf8_lossy(&line_bytes);
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(data_part) = trimmed.strip_prefix("data:") {
                let data = data_part.trim();
                if data == "[DONE]" {
                    saw_done = true;
                    break;
                }
                if let Ok(val) = serde_json::from_str::<Value>(data) {
                    if emit_deltas_from_openai_chunk(&val, &delta_tx).await? {
                        saw_finish_reason = true;
                    }
                }
            }
        }
        if raw_buf.len() > MAX_SSE_LINE_BYTES {
            return Err(format!(
                "AI SSE stream exceeded maximum single-line size ({MAX_SSE_LINE_BYTES} bytes)"
            ));
        }
        if saw_done {
            break;
        }
    }

    if !saw_done && !raw_buf.is_empty() {
        let rem = String::from_utf8_lossy(&raw_buf);
        for line in rem.lines() {
            let trimmed = line.trim();
            if let Some(data_part) = trimmed.strip_prefix("data:") {
                let data = data_part.trim();
                if data == "[DONE]" {
                    saw_done = true;
                    break;
                }
                if let Ok(val) = serde_json::from_str::<Value>(data) {
                    if emit_deltas_from_openai_chunk(&val, &delta_tx).await? {
                        saw_finish_reason = true;
                    }
                }
            }
        }
    }

    if !saw_done && !saw_finish_reason {
        return Err(
            "AI stream ended unexpectedly before completion (missing [DONE] / finish_reason)"
                .to_string(),
        );
    }

    let _ = delta_tx.send(AiStreamDelta::Done).await;
    Ok(StreamInnerOutcome::Completed)
}

fn extract_sse_error_message(val: &Value) -> Option<String> {
    let err = val.get("error")?;
    if err.is_null() {
        return None;
    }
    if let Some(s) = err.as_str() {
        let t = s.trim();
        if !t.is_empty() {
            return Some(t.to_string());
        }
    }
    if let Some(msg) = err.get("message").and_then(|v| v.as_str()) {
        let t = msg.trim();
        if !t.is_empty() {
            return Some(t.to_string());
        }
    }
    Some(err.to_string())
}

async fn emit_deltas_from_openai_chunk(
    val: &Value,
    delta_tx: &mpsc::Sender<AiStreamDelta>,
) -> Result<bool, String> {
    if let Some(err_msg) = extract_sse_error_message(val) {
        return Err(format!("AI stream error: {err_msg}"));
    }
    let Some(choice) = val
        .get("choices")
        .and_then(|c| c.as_array())
        .and_then(|a| a.first())
    else {
        return Ok(false);
    };
    let finished = choice
        .get("finish_reason")
        .and_then(|v| v.as_str())
        .is_some_and(|s| !s.trim().is_empty());
    let delta = choice
        .get("delta")
        .or_else(|| choice.get("message"))
        .unwrap_or(&Value::Null);
    if !delta.is_object() {
        return Ok(finished);
    }

    if let Some(reasoning) = delta
        .get("reasoning_content")
        .or_else(|| delta.get("reasoning"))
        .and_then(|v| v.as_str())
    {
        if !reasoning.is_empty() {
            let _ = delta_tx.send(AiStreamDelta::Thinking(reasoning.to_string())).await;
        }
    }

    if let Some(content) = delta.get("content").and_then(|v| v.as_str()) {
        if !content.is_empty() {
            let _ = delta_tx.send(AiStreamDelta::Content(content.to_string())).await;
        }
    }

    if let Some(tool_calls) = delta.get("tool_calls").and_then(|v| v.as_array()) {
        for (fallback_idx, tc) in tool_calls.iter().enumerate() {
            let index = tc
                .get("index")
                .and_then(|v| v.as_u64())
                .map(|v| v as usize)
                .unwrap_or(fallback_idx);
            let id = tc
                .get("id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let func = tc.get("function").unwrap_or(&Value::Null);
            let name = func
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if !id.is_empty() || !name.is_empty() {
                let _ = delta_tx
                    .send(AiStreamDelta::ToolCallStart { index, id, name })
                    .await;
            }
            if let Some(args) = func.get("arguments").and_then(|v| v.as_str()) {
                if !args.is_empty() {
                    let _ = delta_tx
                        .send(AiStreamDelta::ToolCallArgs {
                            index,
                            arguments_delta: args.to_string(),
                        })
                        .await;
                }
            }
        }
    }
    Ok(finished)
}

fn is_embedding_model_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("embed")
        || lower.contains("bge-")
        || lower.contains("paraphrase-multilingual")
        || lower.contains("e5-")
        || lower.contains("gte-")
}

fn is_vision_model_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("vl")
        || lower.contains("llava")
        || lower.contains("vision")
        || lower.contains("minicpm-v")
}

fn classify_model_kind(name: &str, caps: Option<&Value>) -> String {
    if let Some(arr) = caps.and_then(|v| v.as_array()) {
        let cap_strs: Vec<String> = arr
            .iter()
            .filter_map(|x| x.as_str().map(|s| s.to_ascii_lowercase()))
            .collect();
        if cap_strs.iter().any(|s| s == "embedding") {
            return "embedding".to_string();
        }
        if cap_strs.iter().any(|s| s == "vision") {
            return "vision".to_string();
        }
    }
    if is_embedding_model_name(name) {
        "embedding".to_string()
    } else if is_vision_model_name(name) {
        "vision".to_string()
    } else {
        "llm".to_string()
    }
}

pub fn sanitize_prompt_xml_delimiters(input: &str) -> String {
    if !input.contains('<') {
        return input.to_string();
    }
    static XML_BOUNDARY_RE: OnceLock<Regex> = OnceLock::new();
    let re = XML_BOUNDARY_RE.get_or_init(|| {
        Regex::new(
            r"(?i)<(\s*/?\s*(?:email_data|attachments|threads_data|thread_context|projects_context|existing_projects|project_context|current_draft|user_instructions|compose_context)\b)",
        )
        .expect("valid prompt XML boundary regex")
    });
    re.replace_all(input, "&lt;$1").into_owned()
}

pub fn strip_think_tags(input: &str) -> String {
    if !input.contains('<') {
        return input.trim().to_string();
    }
    let mut out = input.to_string();
    for (open_tag, close_tag) in [("<think>", "</think>"), ("<thought>", "</thought>")] {
        loop {
            let lower = out.to_ascii_lowercase();
            let Some(start) = lower.find(open_tag) else {
                break;
            };
            let after_open = start + open_tag.len();
            if let Some(rel_end) = lower[after_open..].find(close_tag) {
                let end = after_open + rel_end + close_tag.len();
                out.replace_range(start..end, "");
            } else {
                out.truncate(start);
                break;
            }
        }
    }
    out.trim().to_string()
}

pub fn rescue_json_from_reasoning(reasoning: &str) -> Option<String> {
    let fence_re = Regex::new(r"(?is)```(?:json)?\s*(\{.*?\})\s*```").ok()?;
    if let Some(last_cap) = fence_re.captures_iter(reasoning).last() {
        if let Some(m) = last_cap.get(1) {
            return Some(m.as_str().trim().to_string());
        }
    }
    let blocks = extract_balanced_json_objects(reasoning);
    blocks.into_iter().rev().find(|candidate| {
        candidate.contains("\"classification\"")
            || candidate.contains("\"priority\"")
            || candidate.contains("\"summary\"")
            || serde_json::from_str::<Value>(candidate)
                .map(|v| v.is_object())
                .unwrap_or(false)
    })
}

pub fn extract_balanced_json_objects(text: &str) -> Vec<String> {
    let mut results = Vec::new();
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut start_idx = 0usize;
    let mut in_string = false;
    let mut escape = false;

    for (i, &b) in bytes.iter().enumerate() {
        if in_string {
            if escape {
                escape = false;
            } else if b == b'\\' {
                escape = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' => {
                if depth == 0 {
                    start_idx = i;
                }
                depth += 1;
            }
            b'}' if depth > 0 => {
                depth -= 1;
                if depth == 0 {
                    if let Ok(slice) = std::str::from_utf8(&bytes[start_idx..=i]) {
                        results.push(slice.to_string());
                    }
                }
            }
            _ => {}
        }
    }
    results
}

pub fn parse_llm_json_object(raw: &str) -> Option<Value> {
    let cleaned = strip_think_tags(raw);
    if cleaned.is_empty() {
        return None;
    }

    if let Ok(v) = serde_json::from_str::<Value>(&cleaned) {
        if v.is_object() {
            return Some(v);
        }
    }

    if let Ok(fence_re) = Regex::new(r"(?is)```(?:json)?\s*([\s\S]*?)\s*```") {
        let caps: Vec<_> = fence_re.captures_iter(&cleaned).collect();
        for cap in caps.into_iter().rev() {
            if let Some(m) = cap.get(1) {
                let sanitized = sanitize_json_candidate(m.as_str());
                if let Ok(v) = serde_json::from_str::<Value>(&sanitized) {
                    if v.is_object() {
                        return Some(v);
                    }
                }
            }
        }
    }

    for block in extract_balanced_json_objects(&cleaned).into_iter().rev() {
        let sanitized = sanitize_json_candidate(&block);
        if let Ok(v) = serde_json::from_str::<Value>(&sanitized) {
            if v.is_object() {
                return Some(v);
            }
        }
    }

    None
}

fn sanitize_json_candidate(raw: &str) -> String {
    let trailing_comma_re = Regex::new(r",\s*([}\]])").unwrap();
    let without_ctrl: String = raw
        .chars()
        .filter(|&c| c == '\n' || c == '\r' || c == '\t' || (c as u32) >= 0x20)
        .collect();
    trailing_comma_re
        .replace_all(&without_ctrl, "$1")
        .trim()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_provider_urls_handles_case_and_preserves_non_http_schemes() {
        assert_eq!(
            AiService::normalize_provider_urls(ProviderKind::Lmstudio, ""),
            (
                "http://127.0.0.1:1234".to_string(),
                "http://127.0.0.1:1234/v1".to_string()
            )
        );
        assert_eq!(
            AiService::normalize_provider_urls(ProviderKind::Ollama, "   "),
            (
                "http://127.0.0.1:11434".to_string(),
                "http://127.0.0.1:11434/v1".to_string()
            )
        );
        assert_eq!(
            AiService::normalize_provider_urls(ProviderKind::Ollama, "HTTP://localhost:11434/"),
            (
                "http://localhost:11434".to_string(),
                "http://localhost:11434/v1".to_string()
            )
        );
        assert_eq!(
            AiService::normalize_provider_urls(ProviderKind::Openai, "HTTPS://api.openai.com/v1/"),
            (
                "https://api.openai.com/v1".to_string(),
                "https://api.openai.com/v1".to_string()
            )
        );
        assert_eq!(
            AiService::normalize_provider_urls(ProviderKind::Ollama, "localhost:11434"),
            (
                "http://localhost:11434".to_string(),
                "http://localhost:11434/v1".to_string()
            )
        );
        let (file_native, _) =
            AiService::normalize_provider_urls(ProviderKind::Custom, "file:///etc/passwd");
        assert_eq!(file_native, "file:///etc/passwd");
        let (ftp_native, _) =
            AiService::normalize_provider_urls(ProviderKind::Ollama, "ftp://localhost:11434");
        assert_eq!(ftp_native, "ftp://localhost:11434");
    }

    #[test]
    fn lmstudio_unloaded_error_detection_and_localhost_ipv4_rewrite() {
        assert!(is_lmstudio_model_unloaded_error(
            400,
            r#"{"error":{"message":"No model loaded. Please load a model first.","code":"model_not_found"}}"#
        ));
        assert!(is_lmstudio_model_unloaded_error(
            404,
            r#"{"error":"Model google/gemma-4-e4b is not loaded"}"#
        ));
        assert!(is_lmstudio_model_unloaded_error(
            400,
            r#"{"error":"Model is unloaded."}"#
        ));
        assert!(!is_lmstudio_model_unloaded_error(
            500,
            r#"{"error":"Internal server error"}"#
        ));
        assert!(!is_lmstudio_model_unloaded_error(
            400,
            r#"{"error":"Invalid temperature value"}"#
        ));

        assert_eq!(
            rewrite_localhost_to_ipv4("http://localhost:1234/v1/chat/completions"),
            Some("http://127.0.0.1:1234/v1/chat/completions".to_string())
        );
        assert_eq!(
            rewrite_localhost_to_ipv4("http://LOCALHOST:11434/api/tags"),
            Some("http://127.0.0.1:11434/api/tags".to_string())
        );
        assert_eq!(
            rewrite_localhost_to_ipv4("http://127.0.0.1:1234/v1/chat/completions"),
            None
        );
        assert_eq!(
            rewrite_localhost_to_ipv4("http://198.51.100.42:1234/v1/chat/completions"),
            None
        );
    }

    #[tokio::test]
    async fn local_model_affinity_shares_same_model_in_parallel_and_serializes_cross_model_swaps() {
        let coord = LocalModelAffinityCoordinator::new();
        let cancel = CancellationToken::new();

        // 1. Acquire lease #1 for qwen on localhost:1234
        let lease1 = coord
            .acquire_if_local(
                ProviderKind::Lmstudio,
                "http://localhost:1234",
                "qwen3.5_v4@q8_0",
                TaskPriority::Normal,
                &cancel,
            )
            .await
            .unwrap();
        assert!(lease1.is_some());

        // 2. Lease #2 for SAME model (even via 127.0.0.1:1234 alias!) acquires immediately in parallel
        let lease2 = tokio::time::timeout(
            Duration::from_millis(50),
            coord.acquire_if_local(
                ProviderKind::Lmstudio,
                "http://127.0.0.1:1234",
                "qwen3.5_v4@q8_0",
                TaskPriority::Normal,
                &cancel,
            ),
        )
        .await
        .expect("same-model lease must acquire concurrently without blocking")
        .unwrap();
        assert!(lease2.is_some());

        // 3. Different model (gemma-4-e4b-it) on same local host MUST block while qwen is in-flight,
        //    and sticky affinity keeps queued qwen waiter ahead of cross-model swap at equal priority.
        let events = Arc::new(StdMutex::new(Vec::<&'static str>::new()));
        let coord_vis = coord.clone();
        let ev_vis = events.clone();
        let c_vis = cancel.clone();
        let h_vis = tokio::spawn(async move {
            let _l = coord_vis
                .acquire_if_local(
                    ProviderKind::Lmstudio,
                    "http://127.0.0.1:1234",
                    "gemma-4-e4b-it",
                    TaskPriority::Normal,
                    &c_vis,
                )
                .await
                .unwrap();
            ev_vis.lock().unwrap().push("vision");
        });
        tokio::time::sleep(Duration::from_millis(15)).await;
        assert!(events.lock().unwrap().is_empty());

        let coord_q3 = coord.clone();
        let ev_q3 = events.clone();
        let c_q3 = cancel.clone();
        let h_q3 = tokio::spawn(async move {
            let _l = coord_q3
                .acquire_if_local(
                    ProviderKind::Lmstudio,
                    "http://127.0.0.1:1234",
                    "qwen3.5_v4@q8_0",
                    TaskPriority::Normal,
                    &c_q3,
                )
                .await
                .unwrap();
            ev_q3.lock().unwrap().push("qwen_3");
        });
        tokio::time::sleep(Duration::from_millis(15)).await;

        drop(lease1);
        drop(lease2);
        h_q3.await.unwrap();
        h_vis.await.unwrap();

        assert_eq!(
            *events.lock().unwrap(),
            vec!["qwen_3", "vision"],
            "Sticky VRAM affinity must drain warm model before switching to a different model"
        );
    }
}
