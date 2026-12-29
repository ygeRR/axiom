use crate::services::ws::WsHub;
use axiom_shared::{
    ActiveTaskView, QueueLane, QueueMetricsView, QueueStatusReport, QueuedTaskView, TaskPriority,
};
use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

#[derive(Debug, thiserror::Error)]
pub enum QueueTaskError {
    #[error("Task cancelled by user or administrator: {0}")]
    Cancelled(String),
    #[error("Queue wait timed out after {0}ms")]
    WaitTimeout(u64),
    #[error("{0}")]
    Execution(String),
}

#[derive(Debug, Clone, Default)]
pub struct TaskUserContext {
    pub user_id: Option<String>,
    pub username: String,
}

type BoxStartFuture = std::pin::Pin<Box<dyn Future<Output = ()> + Send + 'static>>;
type BoxStartFn = dyn Fn() -> BoxStartFuture + Send + Sync + 'static;

#[derive(Clone)]
pub struct TaskStartHook(Arc<BoxStartFn>);

impl std::fmt::Debug for TaskStartHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TaskStartHook(..)")
    }
}

impl TaskStartHook {
    pub fn new<F, Fut>(f: F) -> Self
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        Self(Arc::new(move || Box::pin(f())))
    }

    pub async fn call(&self) {
        (self.0)().await;
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CancelOutcome {
    Cancelled {
        task_id: String,
        owner_user_id: Option<String>,
    },
    Forbidden,
    NotFound,
}

const WS_EMIT_MIN_INTERVAL_MS: u64 = 100;

fn lane_index(lane: QueueLane) -> usize {
    match lane {
        QueueLane::Generation => 0,
        QueueLane::Embedding => 1,
        QueueLane::OcrVision => 2,
    }
}

struct InternalTask {
    id: String,
    lane: QueueLane,
    task_type: String,
    priority: TaskPriority,
    seq: u64,
    description: String,
    user_id: Option<String>,
    username: String,
    created_at: u64,
    started_at: Option<u64>,
    cancel_token: CancellationToken,
    wakeup: Option<Arc<Notify>>,
}

struct QueueState {
    generation_concurrency: usize,
    embedding_concurrency: usize,
    ocr_vision_concurrency: usize,
    reserved_foreground_work: usize,
    next_seq: u64,
    queued: Vec<InternalTask>,
    active: Vec<InternalTask>,
    queued_by_lane: [usize; 3],
    active_by_lane: [usize; 3],
    cancelled_queued_meta: HashMap<String, (String, String)>,
    ws_last_emit_ms: HashMap<String, u64>,
    total_processed: u64,
    total_cancelled: u64,
    total_wait_time_ms: u64,
}

impl QueueState {
    fn concurrency_for(&self, lane: QueueLane) -> usize {
        match lane {
            QueueLane::Generation => self.generation_concurrency,
            QueueLane::Embedding => self.embedding_concurrency,
            QueueLane::OcrVision => self.ocr_vision_concurrency,
        }
    }

    fn push_queued(&mut self, task: InternalTask) {
        let idx = lane_index(task.lane);
        self.queued_by_lane[idx] = self.queued_by_lane[idx].saturating_add(1);
        self.queued.push(task);
    }

    fn remove_queued_by_id(&mut self, task_id: &str) -> Option<InternalTask> {
        let pos = self.queued.iter().position(|t| t.id == task_id)?;
        let task = self.queued.remove(pos);
        let idx = lane_index(task.lane);
        self.queued_by_lane[idx] = self.queued_by_lane[idx].saturating_sub(1);
        Some(task)
    }

    fn remove_active_by_id(&mut self, task_id: &str) -> Option<InternalTask> {
        let pos = self.active.iter().position(|t| t.id == task_id)?;
        let task = self.active.remove(pos);
        let idx = lane_index(task.lane);
        self.active_by_lane[idx] = self.active_by_lane[idx].saturating_sub(1);
        Some(task)
    }

    fn drain_queued(&mut self) -> Vec<InternalTask> {
        self.queued_by_lane = [0; 3];
        std::mem::take(&mut self.queued)
    }

    fn can_promote_task(&self, lane: QueueLane, priority: TaskPriority) -> bool {
        // Prevent single-GPU local model thrashing (unload/reload ping-pong):
        // Background RAG embedding tasks wait until all foreground Generation & OcrVision
        // pipeline work has completely drained so the chat/vision model stays resident in VRAM
        // for the entire batch and the embedding model loads once at the end (AGENTS.md §1).
        if lane == QueueLane::Embedding && priority == TaskPriority::Background {
            let foreground_busy = self.reserved_foreground_work > 0
                || self.active_by_lane[lane_index(QueueLane::Generation)] > 0
                || self.active_by_lane[lane_index(QueueLane::OcrVision)] > 0
                || self.queued_by_lane[lane_index(QueueLane::Generation)] > 0
                || self.queued_by_lane[lane_index(QueueLane::OcrVision)] > 0;
            return !foreground_busy;
        }
        true
    }

    /// Promotes eligible queued tasks into available lane slots in strict foreground-first order
    /// (`Generation`, `OcrVision`, then `Embedding`) and returns ONLY the exact per-task `Notify`
    /// handles to wake (eliminating `notify_waiters()` thundering herds, SYN-011).
    fn promote_ready_tasks(&mut self) -> (Vec<Arc<Notify>>, Vec<String>) {
        let mut wakeups: Vec<Arc<Notify>> = Vec::new();
        let mut promoted_users: Vec<String> = Vec::new();
        let now = now_epoch_ms();

        for lane in [
            QueueLane::Generation,
            QueueLane::OcrVision,
            QueueLane::Embedding,
        ] {
            let idx = lane_index(lane);
            let available = self
                .concurrency_for(lane)
                .saturating_sub(self.active_by_lane[idx]);
            if available == 0 || self.queued_by_lane[idx] == 0 {
                continue;
            }

            let mut candidates: Vec<(usize, u8, u64)> = self
                .queued
                .iter()
                .enumerate()
                .filter(|(_, t)| t.lane == lane && self.can_promote_task(t.lane, t.priority))
                .map(|(pos, t)| (pos, t.priority.rank(), t.seq))
                .collect();
            if candidates.is_empty() {
                continue;
            }
            candidates.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.2.cmp(&b.2)));

            let mut chosen_positions: Vec<usize> = candidates
                .into_iter()
                .take(available)
                .map(|(pos, _, _)| pos)
                .collect();
            // Remove highest indices first so earlier indices stay valid.
            chosen_positions.sort_unstable_by(|a, b| b.cmp(a));

            for pos in chosen_positions {
                let mut task = self.queued.remove(pos);
                self.queued_by_lane[idx] = self.queued_by_lane[idx].saturating_sub(1);
                let wait_ms = now.saturating_sub(task.created_at);
                task.started_at = Some(now);
                self.total_wait_time_ms = self.total_wait_time_ms.saturating_add(wait_ms);
                if let Some(w) = task.wakeup.take() {
                    wakeups.push(w);
                }
                if let Some(ref uid) = task.user_id {
                    if !promoted_users.contains(uid) {
                        promoted_users.push(uid.clone());
                    }
                }
                self.active.push(task);
                self.active_by_lane[idx] = self.active_by_lane[idx].saturating_add(1);
            }
        }

        (wakeups, promoted_users)
    }

    fn sort_lane_queued(&self, lane: QueueLane) -> Vec<&InternalTask> {
        let mut items: Vec<&InternalTask> = self.queued.iter().filter(|t| t.lane == lane).collect();
        items.sort_by(|a, b| {
            b.priority
                .rank()
                .cmp(&a.priority.rank())
                .then_with(|| a.seq.cmp(&b.seq))
        });
        items
    }

    fn build_status_report(&self, filter_user_id: Option<&str>, is_admin: bool) -> QueueStatusReport {
        let now = now_epoch_ms();
        let show_all = is_admin || filter_user_id.is_none();

        let matches_user = |t: &InternalTask| -> bool {
            if show_all {
                true
            } else {
                t.user_id.as_deref() == filter_user_id
            }
        };

        let map_active = |lane: QueueLane| -> Vec<ActiveTaskView> {
            self.active
                .iter()
                .filter(|t| t.lane == lane && matches_user(t))
                .map(|t| {
                    let s = t.started_at.unwrap_or(t.created_at);
                    ActiveTaskView {
                        id: t.id.clone(),
                        lane: t.lane,
                        task_type: t.task_type.clone(),
                        priority: t.priority,
                        description: t.description.clone(),
                        username: t.username.clone(),
                        started_at: s,
                        duration_ms: now.saturating_sub(s),
                    }
                })
                .collect()
        };

        let map_queued = |lane: QueueLane| -> Vec<QueuedTaskView> {
            self.sort_lane_queued(lane)
                .into_iter()
                .filter(|t| matches_user(t))
                .enumerate()
                .map(|(idx, t)| QueuedTaskView {
                    id: t.id.clone(),
                    lane: t.lane,
                    task_type: t.task_type.clone(),
                    priority: t.priority,
                    description: t.description.clone(),
                    username: t.username.clone(),
                    created_at: t.created_at,
                    wait_time_ms: now.saturating_sub(t.created_at),
                    position: idx + 1,
                })
                .collect()
        };

        let active_generations = map_active(QueueLane::Generation);
        let active_embeddings = map_active(QueueLane::Embedding);
        let active_ocr_vision = map_active(QueueLane::OcrVision);
        let queued_generations = map_queued(QueueLane::Generation);
        let queued_embeddings = map_queued(QueueLane::Embedding);
        let queued_ocr_vision = map_queued(QueueLane::OcrVision);

        let total_active =
            active_generations.len() + active_embeddings.len() + active_ocr_vision.len();
        let total_queued =
            queued_generations.len() + queued_embeddings.len() + queued_ocr_vision.len();

        let avg_wait_time_ms = self
            .total_wait_time_ms
            .checked_div(self.total_processed)
            .unwrap_or(0);

        QueueStatusReport {
            is_busy: total_active > 0 || total_queued > 0,
            total_active,
            total_queued,
            generation_concurrency: self.generation_concurrency,
            embedding_concurrency: self.embedding_concurrency,
            ocr_vision_concurrency: self.ocr_vision_concurrency,
            active_generations,
            active_embeddings,
            active_ocr_vision,
            queued_generations,
            queued_embeddings,
            queued_ocr_vision,
            metrics: QueueMetricsView {
                total_processed: self.total_processed,
                total_cancelled: self.total_cancelled,
                avg_wait_time_ms,
            },
        }
    }
}

pub fn setting_key_for_lane(lane: QueueLane) -> &'static str {
    match lane {
        QueueLane::Generation => "aiQueueGenerationConcurrency",
        QueueLane::Embedding => "aiQueueEmbeddingConcurrency",
        QueueLane::OcrVision => "aiQueueOcrVisionConcurrency",
    }
}

pub fn lane_for_setting_key(key: &str) -> Option<QueueLane> {
    match key {
        "aiQueueGenerationConcurrency" => Some(QueueLane::Generation),
        "aiQueueEmbeddingConcurrency" => Some(QueueLane::Embedding),
        "aiQueueOcrVisionConcurrency" => Some(QueueLane::OcrVision),
        _ => None,
    }
}

#[derive(Clone)]
pub struct AiQueueService {
    state: Arc<Mutex<QueueState>>,
    ws: Option<WsHub>,
}

impl Default for AiQueueService {
    fn default() -> Self {
        Self::new(None)
    }
}

impl AiQueueService {
    pub fn new(ws: Option<WsHub>) -> Self {
        Self {
            state: Arc::new(Mutex::new(QueueState {
                generation_concurrency: 2,
                embedding_concurrency: 2,
                ocr_vision_concurrency: 1,
                reserved_foreground_work: 0,
                next_seq: 0,
                queued: Vec::new(),
                active: Vec::new(),
                queued_by_lane: [0; 3],
                active_by_lane: [0; 3],
                cancelled_queued_meta: HashMap::new(),
                ws_last_emit_ms: HashMap::new(),
                total_processed: 0,
                total_cancelled: 0,
                total_wait_time_ms: 0,
            })),
            ws,
        }
    }

    fn wake_tasks(wakeups: Vec<Arc<Notify>>) {
        for w in wakeups {
            w.notify_one();
        }
    }

    pub fn get_status_for_user(&self, user_id: Option<&str>, is_admin: bool) -> QueueStatusReport {
        let guard = self.state.lock().expect("AiQueueService mutex poisoned");
        guard.build_status_report(user_id, is_admin)
    }

    pub fn get_status(&self) -> QueueStatusReport {
        self.get_status_for_user(None, true)
    }

    /// Reserves a foreground pipeline work token (covering pre-LLM DB/attachment prep, Vision OCR,
    /// LLM analysis, and auto-draft replies) so background RAG embedding tasks do not start
    /// mid-batch or during the brief async gap before tasks enqueue into `Generation`/`OcrVision`.
    pub fn reserve_foreground_work(&self) -> ForegroundWorkGuard {
        {
            let mut guard = self.state.lock().expect("AiQueueService mutex poisoned");
            guard.reserved_foreground_work = guard.reserved_foreground_work.saturating_add(1);
        }
        ForegroundWorkGuard {
            service: self.clone(),
            released: false,
        }
    }

    pub fn reserved_foreground_count(&self) -> usize {
        let guard = self.state.lock().expect("AiQueueService mutex poisoned");
        guard.reserved_foreground_work
    }

    pub fn set_concurrency(&self, lane: QueueLane, limit: usize) -> usize {
        let clamped = limit.clamp(1, 16);
        let mut affected_users: Vec<String> = Vec::new();
        let wakeups;
        {
            let mut guard = self.state.lock().expect("AiQueueService mutex poisoned");
            match lane {
                QueueLane::Generation => guard.generation_concurrency = clamped,
                QueueLane::Embedding => guard.embedding_concurrency = clamped,
                QueueLane::OcrVision => guard.ocr_vision_concurrency = clamped,
            }
            let (w, promoted_users) = guard.promote_ready_tasks();
            wakeups = w;
            for uid in guard
                .active
                .iter()
                .chain(guard.queued.iter())
                .filter_map(|t| t.user_id.clone())
                .chain(promoted_users)
            {
                if !affected_users.contains(&uid) {
                    affected_users.push(uid);
                }
            }
        }
        Self::wake_tasks(wakeups);
        for uid in affected_users {
            self.emit_ws_for_user(Some(&uid), true);
        }
        clamped
    }

    fn emit_ws_for_user(&self, user_id: Option<&str>, force: bool) {
        let Some(ref ws) = self.ws else {
            return;
        };
        let Some(uid) = user_id else {
            return;
        };
        let report_opt = {
            let mut guard = self.state.lock().expect("AiQueueService mutex poisoned");
            let report = guard.build_status_report(Some(uid), false);
            let is_idle = report.total_active == 0 && report.total_queued == 0;
            let now = now_epoch_ms();
            if !force && !is_idle {
                if let Some(&last_ms) = guard.ws_last_emit_ms.get(uid) {
                    if now.saturating_sub(last_ms) < WS_EMIT_MIN_INTERVAL_MS {
                        return;
                    }
                }
            }
            if is_idle {
                guard.ws_last_emit_ms.remove(uid);
            } else {
                guard.ws_last_emit_ms.insert(uid.to_string(), now);
                if guard.ws_last_emit_ms.len() > 256 {
                    guard
                        .ws_last_emit_ms
                        .retain(|_, &mut ts| now.saturating_sub(ts) < 60_000);
                }
            }
            Some(report)
        };
        if let Some(report) = report_opt {
            if let Ok(val) = serde_json::to_value(report) {
                ws.emit_ai_queue(uid, val);
            }
        }
    }

    pub fn cancel_task_authorized(
        &self,
        task_id: &str,
        actor_user_id: &str,
        actor_username: &str,
        is_admin: bool,
        reason: &str,
    ) -> CancelOutcome {
        let mut wakeups: Vec<Arc<Notify>> = Vec::new();
        let mut promoted_users: Vec<String> = Vec::new();
        let owner_uid: Option<String>;

        {
            let mut guard = self.state.lock().expect("AiQueueService mutex poisoned");

            if let Some(pos) = guard.queued.iter().position(|t| t.id == task_id) {
                if !is_admin && guard.queued[pos].user_id.as_deref() != Some(actor_user_id) {
                    return CancelOutcome::Forbidden;
                }
                let task = guard
                    .remove_queued_by_id(task_id)
                    .expect("task present at found position");
                owner_uid = task.user_id.clone();
                task.cancel_token.cancel();
                if let Some(w) = task.wakeup {
                    wakeups.push(w);
                }
                guard.total_cancelled += 1;
                guard.cancelled_queued_meta.insert(
                    task_id.to_string(),
                    (actor_username.to_string(), reason.to_string()),
                );
                let (w, pu) = guard.promote_ready_tasks();
                wakeups.extend(w);
                promoted_users = pu;
            } else if let Some(task) = guard.active.iter().find(|t| t.id == task_id) {
                if !is_admin && task.user_id.as_deref() != Some(actor_user_id) {
                    return CancelOutcome::Forbidden;
                }
                owner_uid = task.user_id.clone();
                task.cancel_token.cancel();
                guard.cancelled_queued_meta.insert(
                    task_id.to_string(),
                    (actor_username.to_string(), reason.to_string()),
                );
            } else {
                return CancelOutcome::NotFound;
            }
        }

        Self::wake_tasks(wakeups);
        self.emit_ws_for_user(owner_uid.as_deref(), true);
        if owner_uid.as_deref() != Some(actor_user_id) {
            self.emit_ws_for_user(Some(actor_user_id), true);
        }
        for uid in promoted_users {
            if owner_uid.as_deref() != Some(uid.as_str()) && uid != actor_user_id {
                self.emit_ws_for_user(Some(&uid), false);
            }
        }

        CancelOutcome::Cancelled {
            task_id: task_id.to_string(),
            owner_user_id: owner_uid,
        }
    }

    pub fn terminate_all(&self, actor_username: &str, reason: &str) -> usize {
        let mut affected_users: Vec<String> = Vec::new();
        let mut wakeups: Vec<Arc<Notify>> = Vec::new();
        let count;
        {
            let mut guard = self.state.lock().expect("AiQueueService mutex poisoned");
            let queued_count = guard.queued.len();
            let active_count = guard.active.len();
            count = queued_count + active_count;

            let drained = guard.drain_queued();
            for t in drained {
                if let Some(uid) = t.user_id.clone() {
                    if !affected_users.contains(&uid) {
                        affected_users.push(uid);
                    }
                }
                t.cancel_token.cancel();
                if let Some(w) = t.wakeup {
                    wakeups.push(w);
                }
                guard.total_cancelled += 1;
                guard
                    .cancelled_queued_meta
                    .insert(t.id, (actor_username.to_string(), reason.to_string()));
            }

            let active_ids_users: Vec<(String, Option<String>, CancellationToken)> = guard
                .active
                .iter()
                .map(|t| (t.id.clone(), t.user_id.clone(), t.cancel_token.clone()))
                .collect();
            for (tid, uid_opt, tok) in active_ids_users {
                if let Some(uid) = uid_opt {
                    if !affected_users.contains(&uid) {
                        affected_users.push(uid);
                    }
                }
                tok.cancel();
                guard
                    .cancelled_queued_meta
                    .insert(tid, (actor_username.to_string(), reason.to_string()));
            }
        }

        Self::wake_tasks(wakeups);
        for uid in affected_users {
            self.emit_ws_for_user(Some(&uid), true);
        }
        count
    }

    pub fn cancel_user_background_tasks(&self, user_id: &str, reason: &str) -> usize {
        let is_background_task = |task_type: &str| -> bool {
            !matches!(task_type, "chat_stream" | "provider_test")
        };

        let mut cancelled_count = 0usize;
        let mut wakeups: Vec<Arc<Notify>> = Vec::new();
        let mut promoted_users: Vec<String> = Vec::new();
        {
            let mut guard = self.state.lock().expect("AiQueueService mutex poisoned");

            let old_queued = guard.drain_queued();
            for t in old_queued {
                if t.user_id.as_deref() == Some(user_id) && is_background_task(&t.task_type) {
                    t.cancel_token.cancel();
                    if let Some(w) = t.wakeup {
                        wakeups.push(w);
                    }
                    guard.total_cancelled += 1;
                    guard
                        .cancelled_queued_meta
                        .insert(t.id, (t.username, reason.to_string()));
                    cancelled_count += 1;
                } else {
                    guard.push_queued(t);
                }
            }

            let active_to_cancel: Vec<(String, String, CancellationToken)> = guard
                .active
                .iter()
                .filter(|t| {
                    t.user_id.as_deref() == Some(user_id) && is_background_task(&t.task_type)
                })
                .map(|t| (t.id.clone(), t.username.clone(), t.cancel_token.clone()))
                .collect();

            for (tid, uname, tok) in active_to_cancel {
                tok.cancel();
                guard
                    .cancelled_queued_meta
                    .insert(tid, (uname, reason.to_string()));
                cancelled_count += 1;
            }

            if cancelled_count > 0 {
                let (w, pu) = guard.promote_ready_tasks();
                wakeups.extend(w);
                promoted_users = pu;
            }
        }

        if cancelled_count > 0 {
            Self::wake_tasks(wakeups);
            self.emit_ws_for_user(Some(user_id), true);
            for uid in promoted_users {
                if uid != user_id {
                    self.emit_ws_for_user(Some(&uid), false);
                }
            }
        }
        cancelled_count
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn run_task<F, Fut, T>(
        &self,
        lane: QueueLane,
        priority: TaskPriority,
        task_type: impl Into<String>,
        description: impl Into<String>,
        user_ctx: Option<TaskUserContext>,
        wait_timeout_ms: Option<u64>,
        work: F,
    ) -> Result<T, QueueTaskError>
    where
        F: FnOnce(CancellationToken) -> Fut,
        Fut: Future<Output = Result<T, String>>,
    {
        self.run_task_with_on_start(
            lane,
            priority,
            task_type,
            description,
            user_ctx,
            wait_timeout_ms,
            None,
            work,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn run_task_with_cancel<F, Fut, T>(
        &self,
        lane: QueueLane,
        priority: TaskPriority,
        task_type: impl Into<String>,
        description: impl Into<String>,
        user_ctx: Option<TaskUserContext>,
        wait_timeout_ms: Option<u64>,
        external_cancel: CancellationToken,
        work: F,
    ) -> Result<T, QueueTaskError>
    where
        F: FnOnce(CancellationToken) -> Fut,
        Fut: Future<Output = Result<T, String>>,
    {
        self.run_task_inner(
            lane,
            priority,
            task_type,
            description,
            user_ctx,
            wait_timeout_ms,
            None,
            Some(external_cancel),
            work,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn run_task_with_on_start<F, Fut, T>(
        &self,
        lane: QueueLane,
        priority: TaskPriority,
        task_type: impl Into<String>,
        description: impl Into<String>,
        user_ctx: Option<TaskUserContext>,
        wait_timeout_ms: Option<u64>,
        on_start: Option<TaskStartHook>,
        work: F,
    ) -> Result<T, QueueTaskError>
    where
        F: FnOnce(CancellationToken) -> Fut,
        Fut: Future<Output = Result<T, String>>,
    {
        self.run_task_inner(
            lane,
            priority,
            task_type,
            description,
            user_ctx,
            wait_timeout_ms,
            on_start,
            None,
            work,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_task_inner<F, Fut, T>(
        &self,
        lane: QueueLane,
        priority: TaskPriority,
        task_type: impl Into<String>,
        description: impl Into<String>,
        user_ctx: Option<TaskUserContext>,
        wait_timeout_ms: Option<u64>,
        on_start: Option<TaskStartHook>,
        external_cancel: Option<CancellationToken>,
        work: F,
    ) -> Result<T, QueueTaskError>
    where
        F: FnOnce(CancellationToken) -> Fut,
        Fut: Future<Output = Result<T, String>>,
    {
        if external_cancel
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
        {
            return Err(QueueTaskError::Cancelled(
                "Cancelled by caller before queuing".to_string(),
            ));
        }

        let task_id = format!("aiq_{}", uuid::Uuid::new_v4().simple());
        let cancel_token = CancellationToken::new();
        let wakeup = Arc::new(Notify::new());
        let created_at = now_epoch_ms();
        let user_ctx = user_ctx.unwrap_or_else(|| TaskUserContext {
            user_id: None,
            username: "system".to_string(),
        });
        let owner_user_id = user_ctx.user_id.clone();

        let (already_active, initial_wakeups, initial_promoted_users) = {
            let mut guard = self.state.lock().expect("AiQueueService mutex poisoned");
            guard.next_seq = guard.next_seq.wrapping_add(1);
            let seq = guard.next_seq;
            guard.push_queued(InternalTask {
                id: task_id.clone(),
                lane,
                task_type: task_type.into(),
                priority,
                seq,
                description: description.into(),
                user_id: owner_user_id.clone(),
                username: user_ctx.username,
                created_at,
                started_at: None,
                cancel_token: cancel_token.clone(),
                wakeup: Some(Arc::clone(&wakeup)),
            });
            let (w, pu) = guard.promote_ready_tasks();
            let active_now = guard.active.iter().any(|t| t.id == task_id);
            (active_now, w, pu)
        };

        let _drop_guard = TaskDropGuard {
            task_id: task_id.clone(),
            owner_user_id: owner_user_id.clone(),
            service: self.clone(),
        };

        Self::wake_tasks(initial_wakeups);
        self.emit_ws_for_user(owner_user_id.as_deref(), false);
        for uid in initial_promoted_users {
            if owner_user_id.as_deref() != Some(uid.as_str()) {
                self.emit_ws_for_user(Some(&uid), false);
            }
        }

        let deadline =
            wait_timeout_ms.map(|ms| tokio::time::Instant::now() + Duration::from_millis(ms));

        // Wait until centralized `promote_ready_tasks` moves this task into `active` and wakes
        // its dedicated `Notify` handle, or until cancelled / timed out.
        if !already_active {
            loop {
                let notified = wakeup.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                {
                    let mut guard = self.state.lock().expect("AiQueueService mutex poisoned");

                    if guard.active.iter().any(|t| t.id == task_id) {
                        break;
                    }

                    if external_cancel
                        .as_ref()
                        .is_some_and(CancellationToken::is_cancelled)
                    {
                        if guard.remove_queued_by_id(&task_id).is_some() {
                            guard.total_cancelled += 1;
                        }
                        guard.cancelled_queued_meta.remove(&task_id);
                        let (w, pu) = guard.promote_ready_tasks();
                        drop(guard);
                        Self::wake_tasks(w);
                        self.emit_ws_for_user(owner_user_id.as_deref(), false);
                        for uid in pu {
                            if owner_user_id.as_deref() != Some(uid.as_str()) {
                                self.emit_ws_for_user(Some(&uid), false);
                            }
                        }
                        return Err(QueueTaskError::Cancelled(
                            "Cancelled by caller while queued".to_string(),
                        ));
                    }

                    if cancel_token.is_cancelled() {
                        if guard.remove_queued_by_id(&task_id).is_some() {
                            guard.total_cancelled += 1;
                        }
                        let meta = guard.cancelled_queued_meta.remove(&task_id);
                        let (w, pu) = guard.promote_ready_tasks();
                        drop(guard);
                        Self::wake_tasks(w);
                        for uid in pu {
                            self.emit_ws_for_user(Some(&uid), false);
                        }
                        let msg = meta
                            .map(|(by, r)| {
                                if r.is_empty() {
                                    format!("Cancelled by {by}")
                                } else {
                                    format!("Cancelled by {by}: {r}")
                                }
                            })
                            .unwrap_or_else(|| "Task cancelled while queued".to_string());
                        return Err(QueueTaskError::Cancelled(msg));
                    }

                    if !guard.queued.iter().any(|t| t.id == task_id) {
                        let meta = guard.cancelled_queued_meta.remove(&task_id);
                        let msg = meta
                            .map(|(by, r)| format!("Cancelled by {by}: {r}"))
                            .unwrap_or_else(|| "Task removed from queue".to_string());
                        return Err(QueueTaskError::Cancelled(msg));
                    }
                }

                tokio::select! {
                    _ = notified => {}
                    _ = cancel_token.cancelled() => {}
                    _ = async {
                        match &external_cancel {
                            Some(tok) => tok.cancelled().await,
                            None => std::future::pending::<()>().await,
                        }
                    } => {}
                    _ = async {
                        match deadline {
                            Some(d) => tokio::time::sleep_until(d).await,
                            None => std::future::pending::<()>().await,
                        }
                    } => {
                        if let Some(ms) = wait_timeout_ms {
                            let (promoted_in_race, wakeups, promoted_users) = {
                                let mut guard =
                                    self.state.lock().expect("AiQueueService mutex poisoned");
                                if guard.active.iter().any(|t| t.id == task_id) {
                                    (true, Vec::new(), Vec::new())
                                } else {
                                    if guard.remove_queued_by_id(&task_id).is_some() {
                                        guard.total_cancelled += 1;
                                    }
                                    let (w, pu) = guard.promote_ready_tasks();
                                    (false, w, pu)
                                }
                            };
                            if promoted_in_race {
                                break;
                            }
                            Self::wake_tasks(wakeups);
                            self.emit_ws_for_user(owner_user_id.as_deref(), false);
                            for uid in promoted_users {
                                if owner_user_id.as_deref() != Some(uid.as_str()) {
                                    self.emit_ws_for_user(Some(&uid), false);
                                }
                            }
                            return Err(QueueTaskError::WaitTimeout(ms));
                        }
                    }
                }
            }
            self.emit_ws_for_user(owner_user_id.as_deref(), false);
        }

        let child_token = cancel_token.child_token();
        let child_token_for_cancel = child_token.clone();
        let ext_bridge = external_cancel.as_ref().map(|ext| {
            let ext_c = ext.clone();
            let child_c = child_token.clone();
            tokio::spawn(async move {
                ext_c.cancelled().await;
                child_c.cancel();
            })
        });
        let outcome = tokio::select! {
            biased;
            _ = cancel_token.cancelled() => None,
            _ = async {
                match &external_cancel {
                    Some(tok) => tok.cancelled().await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                child_token_for_cancel.cancel();
                None
            }
            res = async move {
                if let Some(hook) = on_start {
                    hook.call().await;
                }
                work(child_token).await
            } => {
                if cancel_token.is_cancelled()
                    || external_cancel
                        .as_ref()
                        .is_some_and(CancellationToken::is_cancelled)
                {
                    None
                } else {
                    Some(res)
                }
            }
        };
        if let Some(h) = ext_bridge {
            h.abort();
        }

        let (wakeups, promoted_users) = {
            let mut guard = self.state.lock().expect("AiQueueService mutex poisoned");
            let _ = guard.remove_active_by_id(&task_id);
            let meta = guard.cancelled_queued_meta.remove(&task_id);
            match &outcome {
                Some(_) => {
                    guard.total_processed += 1;
                }
                None => {
                    guard.total_cancelled += 1;
                    drop(meta);
                }
            }
            guard.promote_ready_tasks()
        };
        Self::wake_tasks(wakeups);
        self.emit_ws_for_user(owner_user_id.as_deref(), false);
        for uid in promoted_users {
            if owner_user_id.as_deref() != Some(uid.as_str()) {
                self.emit_ws_for_user(Some(&uid), false);
            }
        }

        match outcome {
            Some(Ok(val)) => Ok(val),
            Some(Err(err_msg)) => Err(QueueTaskError::Execution(err_msg)),
            None => Err(QueueTaskError::Cancelled(
                "Cancelled during execution".to_string(),
            )),
        }
    }
}

pub struct ForegroundWorkGuard {
    service: AiQueueService,
    released: bool,
}

impl ForegroundWorkGuard {
    pub fn release(mut self) {
        self.release_inner();
    }

    fn release_inner(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        let (wakeups, promoted_users) = if let Ok(mut guard) = self.service.state.lock() {
            guard.reserved_foreground_work = guard.reserved_foreground_work.saturating_sub(1);
            if guard.reserved_foreground_work == 0 {
                guard.promote_ready_tasks()
            } else {
                (Vec::new(), Vec::new())
            }
        } else {
            (Vec::new(), Vec::new())
        };
        AiQueueService::wake_tasks(wakeups);
        for uid in promoted_users {
            self.service.emit_ws_for_user(Some(&uid), false);
        }
    }
}

impl Drop for ForegroundWorkGuard {
    fn drop(&mut self) {
        self.release_inner();
    }
}

struct TaskDropGuard {
    task_id: String,
    owner_user_id: Option<String>,
    service: AiQueueService,
}

impl Drop for TaskDropGuard {
    fn drop(&mut self) {
        let (removed, wakeups, promoted_users) = if let Ok(mut guard) = self.service.state.lock() {
            let removed_q = guard.remove_queued_by_id(&self.task_id).is_some();
            let removed_a = guard.remove_active_by_id(&self.task_id).is_some();
            let removed = removed_q || removed_a;
            if removed {
                guard.total_cancelled += 1;
            }
            guard.cancelled_queued_meta.remove(&self.task_id);
            if removed {
                let (w, pu) = guard.promote_ready_tasks();
                (true, w, pu)
            } else {
                (false, Vec::new(), Vec::new())
            }
        } else {
            (false, Vec::new(), Vec::new())
        };
        if removed {
            AiQueueService::wake_tasks(wakeups);
            self.service
                .emit_ws_for_user(self.owner_user_id.as_deref(), false);
            for uid in promoted_users {
                if self.owner_user_id.as_deref() != Some(uid.as_str()) {
                    self.service.emit_ws_for_user(Some(&uid), false);
                }
            }
        }
    }
}

pub fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[tokio::test]
    async fn foreground_guard_blocks_background_embeddings_but_allows_high_priority_embeddings() {
        let queue = AiQueueService::new(None);
        let fg_guard = queue.reserve_foreground_work();

        let bg_started = Arc::new(AtomicBool::new(false));
        let bg_started_c = Arc::clone(&bg_started);
        let q_bg = queue.clone();
        let bg_handle = tokio::spawn(async move {
            q_bg.run_task(
                QueueLane::Embedding,
                TaskPriority::Background,
                "rag_index",
                "bg",
                None,
                Some(5_000),
                move |_| async move {
                    bg_started_c.store(true, Ordering::SeqCst);
                    Ok("bg-done")
                },
            )
            .await
        });

        // Give scheduler a moment — background embedding MUST remain queued while fg_guard is held
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(
            !bg_started.load(Ordering::SeqCst),
            "Background embedding must not start while foreground work is reserved"
        );

        // High-priority interactive embedding MUST still run immediately
        let hi_res = queue
            .run_task(
                QueueLane::Embedding,
                TaskPriority::High,
                "chat_rag",
                "hi",
                None,
                Some(1_000),
                |_| async move { Ok("hi-done") },
            )
            .await
            .expect("high-priority embedding should run");
        assert_eq!(hi_res, "hi-done");
        assert!(
            !bg_started.load(Ordering::SeqCst),
            "Background embedding must still wait after high-priority finishes while fg_guard held"
        );

        // Releasing foreground guard must promote the waiting background embedding via targeted wakeup
        fg_guard.release();
        let bg_res = bg_handle
            .await
            .expect("join")
            .expect("bg embedding should complete after fg_guard release");
        assert_eq!(bg_res, "bg-done");
        assert!(bg_started.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn targeted_promotion_respects_priority_and_fifo_order() {
        let queue = AiQueueService::new(None);
        queue.set_concurrency(QueueLane::Generation, 1);

        let release_first = Arc::new(Notify::new());
        let first_started = Arc::new(Notify::new());
        let r1 = Arc::clone(&release_first);
        let s1 = Arc::clone(&first_started);
        let q1 = queue.clone();
        let h1 = tokio::spawn(async move {
            q1.run_task(
                QueueLane::Generation,
                TaskPriority::Normal,
                "analysis",
                "first",
                None,
                Some(5_000),
                move |_| async move {
                    s1.notify_one();
                    r1.notified().await;
                    Ok(())
                },
            )
            .await
        });
        first_started.notified().await;

        let order = Arc::new(Mutex::new(Vec::<&'static str>::new()));

        let spawn_waiter = |label: &'static str, prio: TaskPriority| {
            let q = queue.clone();
            let ord = Arc::clone(&order);
            tokio::spawn(async move {
                q.run_task(
                    QueueLane::Generation,
                    prio,
                    "analysis",
                    label,
                    None,
                    Some(5_000),
                    move |_| async move {
                        ord.lock().unwrap().push(label);
                        Ok(())
                    },
                )
                .await
            })
        };

        let h_norm1 = spawn_waiter("norm1", TaskPriority::Normal);
        tokio::time::sleep(Duration::from_millis(10)).await;
        let h_norm2 = spawn_waiter("norm2", TaskPriority::Normal);
        tokio::time::sleep(Duration::from_millis(10)).await;
        let h_high = spawn_waiter("high", TaskPriority::High);
        tokio::time::sleep(Duration::from_millis(20)).await;

        release_first.notify_one();
        h1.await.unwrap().unwrap();
        h_high.await.unwrap().unwrap();
        h_norm1.await.unwrap().unwrap();
        h_norm2.await.unwrap().unwrap();

        assert_eq!(*order.lock().unwrap(), vec!["high", "norm1", "norm2"]);
    }
}
