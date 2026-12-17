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
}

struct QueueState {
    generation_concurrency: usize,
    embedding_concurrency: usize,
    ocr_vision_concurrency: usize,
    reserved_foreground_work: usize,
    next_seq: u64,
    queued: Vec<InternalTask>,
    active: Vec<InternalTask>,
    cancelled_queued_meta: HashMap<String, (String, String)>,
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

    fn active_count(&self, lane: QueueLane) -> usize {
        self.active.iter().filter(|t| t.lane == lane).count()
    }

    fn can_promote_task(&self, lane: QueueLane, priority: TaskPriority) -> bool {
        // Prevent single-GPU local model thrashing (unload/reload ping-pong):
        // Background RAG embedding tasks wait until all foreground Generation & OcrVision
        // pipeline work has completely drained so the chat/vision model stays resident in VRAM
        // for the entire batch and the embedding model loads once at the end.
        if lane == QueueLane::Embedding && priority == TaskPriority::Background {
            let foreground_busy = self.reserved_foreground_work > 0
                || self.active_count(QueueLane::Generation) > 0
                || self.active_count(QueueLane::OcrVision) > 0
                || self
                    .queued
                    .iter()
                    .any(|t| matches!(t.lane, QueueLane::Generation | QueueLane::OcrVision));
            return !foreground_busy;
        }
        true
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
    notify: Arc<Notify>,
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
                cancelled_queued_meta: HashMap::new(),
                total_processed: 0,
                total_cancelled: 0,
                total_wait_time_ms: 0,
            })),
            notify: Arc::new(Notify::new()),
            ws,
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
        {
            let mut guard = self.state.lock().expect("AiQueueService mutex poisoned");
            match lane {
                QueueLane::Generation => guard.generation_concurrency = clamped,
                QueueLane::Embedding => guard.embedding_concurrency = clamped,
                QueueLane::OcrVision => guard.ocr_vision_concurrency = clamped,
            }
            for uid in guard
                .active
                .iter()
                .chain(guard.queued.iter())
                .filter_map(|t| t.user_id.clone())
            {
                if !affected_users.contains(&uid) {
                    affected_users.push(uid);
                }
            }
        }
        self.notify.notify_waiters();
        for uid in affected_users {
            self.emit_ws_for_user(Some(&uid));
        }
        clamped
    }

    fn emit_ws_for_user(&self, user_id: Option<&str>) {
        let Some(ref ws) = self.ws else {
            return;
        };
        let Some(uid) = user_id else {
            return;
        };
        let report = self.get_status_for_user(Some(uid), false);
        if let Ok(val) = serde_json::to_value(report) {
            ws.emit_ai_queue(uid, val);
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
        let mut notify_needed = false;
        let owner_uid: Option<String>;

        {
            let mut guard = self.state.lock().expect("AiQueueService mutex poisoned");

            if let Some(pos) = guard.queued.iter().position(|t| t.id == task_id) {
                if !is_admin && guard.queued[pos].user_id.as_deref() != Some(actor_user_id) {
                    return CancelOutcome::Forbidden;
                }
                let task = guard.queued.remove(pos);
                owner_uid = task.user_id.clone();
                task.cancel_token.cancel();
                guard.total_cancelled += 1;
                guard.cancelled_queued_meta.insert(
                    task_id.to_string(),
                    (actor_username.to_string(), reason.to_string()),
                );
                notify_needed = true;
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

        if notify_needed {
            self.notify.notify_waiters();
        }
        self.emit_ws_for_user(owner_uid.as_deref());
        if owner_uid.as_deref() != Some(actor_user_id) {
            self.emit_ws_for_user(Some(actor_user_id));
        }

        CancelOutcome::Cancelled {
            task_id: task_id.to_string(),
            owner_user_id: owner_uid,
        }
    }

    pub fn terminate_all(&self, actor_username: &str, reason: &str) -> usize {
        let mut affected_users: Vec<String> = Vec::new();
        let count;
        {
            let mut guard = self.state.lock().expect("AiQueueService mutex poisoned");
            let queued_count = guard.queued.len();
            let active_count = guard.active.len();
            count = queued_count + active_count;

            let drained = std::mem::take(&mut guard.queued);
            for t in drained {
                if let Some(uid) = t.user_id.clone() {
                    if !affected_users.contains(&uid) {
                        affected_users.push(uid);
                    }
                }
                t.cancel_token.cancel();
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

        self.notify.notify_waiters();
        for uid in affected_users {
            self.emit_ws_for_user(Some(&uid));
        }
        count
    }

    pub fn cancel_user_background_tasks(&self, user_id: &str, reason: &str) -> usize {
        let is_background_task = |task_type: &str| -> bool {
            !matches!(task_type, "chat_stream" | "provider_test")
        };

        let mut cancelled_count = 0usize;
        {
            let mut guard = self.state.lock().expect("AiQueueService mutex poisoned");

            let mut remaining_queued = Vec::with_capacity(guard.queued.len());
            for t in std::mem::take(&mut guard.queued) {
                if t.user_id.as_deref() == Some(user_id) && is_background_task(&t.task_type) {
                    t.cancel_token.cancel();
                    guard.total_cancelled += 1;
                    guard
                        .cancelled_queued_meta
                        .insert(t.id, (t.username, reason.to_string()));
                    cancelled_count += 1;
                } else {
                    remaining_queued.push(t);
                }
            }
            guard.queued = remaining_queued;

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
        }

        if cancelled_count > 0 {
            self.notify.notify_waiters();
            self.emit_ws_for_user(Some(user_id));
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
        let task_id = format!("aiq_{}", uuid::Uuid::new_v4().simple());
        let cancel_token = CancellationToken::new();
        let created_at = now_epoch_ms();
        let user_ctx = user_ctx.unwrap_or_else(|| TaskUserContext {
            user_id: None,
            username: "system".to_string(),
        });
        let owner_user_id = user_ctx.user_id.clone();

        {
            let mut guard = self.state.lock().expect("AiQueueService mutex poisoned");
            guard.next_seq = guard.next_seq.wrapping_add(1);
            let seq = guard.next_seq;
            guard.queued.push(InternalTask {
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
            });
        }

        let _drop_guard = TaskDropGuard {
            task_id: task_id.clone(),
            owner_user_id: owner_user_id.clone(),
            service: self.clone(),
        };

        self.notify.notify_waiters();
        self.emit_ws_for_user(owner_user_id.as_deref());

        let deadline = wait_timeout_ms.map(|ms| tokio::time::Instant::now() + Duration::from_millis(ms));

        // Wait until promoted to active (by priority rank + FIFO seq tie-break) or cancelled
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut guard = self.state.lock().expect("AiQueueService mutex poisoned");

                if cancel_token.is_cancelled() {
                    let meta = guard.cancelled_queued_meta.remove(&task_id);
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

                let pos_opt = guard.queued.iter().position(|t| t.id == task_id);
                if pos_opt.is_none() {
                    let meta = guard.cancelled_queued_meta.remove(&task_id);
                    let msg = meta
                        .map(|(by, r)| format!("Cancelled by {by}: {r}"))
                        .unwrap_or_else(|| "Task removed from queue".to_string());
                    return Err(QueueTaskError::Cancelled(msg));
                }

                let limit = guard.concurrency_for(lane);
                let active_in_lane = guard.active_count(lane);
                let available_slots = limit.saturating_sub(active_in_lane);

                if available_slots > 0 {
                    let sorted_ids: Vec<String> = guard
                        .sort_lane_queued(lane)
                        .into_iter()
                        .filter(|t| guard.can_promote_task(t.lane, t.priority))
                        .take(available_slots)
                        .map(|t| t.id.clone())
                        .collect();

                    if sorted_ids.iter().any(|id| id == &task_id) {
                        if let Some(idx) = guard.queued.iter().position(|t| t.id == task_id) {
                            let mut task = guard.queued.remove(idx);
                            let now = now_epoch_ms();
                            let wait_ms = now.saturating_sub(task.created_at);
                            task.started_at = Some(now);
                            guard.total_wait_time_ms = guard.total_wait_time_ms.saturating_add(wait_ms);
                            guard.active.push(task);
                            break;
                        }
                    }
                }
            }

            tokio::select! {
                _ = notified => {}
                _ = cancel_token.cancelled() => {}
                _ = async {
                    match deadline {
                        Some(d) => tokio::time::sleep_until(d).await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    if let Some(ms) = wait_timeout_ms {
                        let mut guard = self.state.lock().expect("AiQueueService mutex poisoned");
                        guard.queued.retain(|t| t.id != task_id);
                        guard.total_cancelled += 1;
                        drop(guard);
                        self.notify.notify_waiters();
                        self.emit_ws_for_user(owner_user_id.as_deref());
                        return Err(QueueTaskError::WaitTimeout(ms));
                    }
                }
            }
        }

        self.emit_ws_for_user(owner_user_id.as_deref());

        let child_token = cancel_token.child_token();
        let outcome = tokio::select! {
            biased;
            _ = cancel_token.cancelled() => None,
            res = async move {
                if let Some(hook) = on_start {
                    hook.call().await;
                }
                work(child_token).await
            } => {
                if cancel_token.is_cancelled() {
                    None
                } else {
                    Some(res)
                }
            }
        };

        {
            let mut guard = self.state.lock().expect("AiQueueService mutex poisoned");
            guard.active.retain(|t| t.id != task_id);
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
        }
        self.notify.notify_waiters();
        self.emit_ws_for_user(owner_user_id.as_deref());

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
        let mut should_notify = false;
        if let Ok(mut guard) = self.service.state.lock() {
            guard.reserved_foreground_work = guard.reserved_foreground_work.saturating_sub(1);
            if guard.reserved_foreground_work == 0 {
                should_notify = true;
            }
        }
        if should_notify {
            self.service.notify.notify_waiters();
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
        let mut removed = false;
        if let Ok(mut guard) = self.service.state.lock() {
            let before_q = guard.queued.len();
            guard.queued.retain(|t| t.id != self.task_id);
            let before_a = guard.active.len();
            guard.active.retain(|t| t.id != self.task_id);
            removed = guard.queued.len() != before_q || guard.active.len() != before_a;
            if removed {
                guard.total_cancelled += 1;
            }
            guard.cancelled_queued_meta.remove(&self.task_id);
        }
        if removed {
            self.service.notify.notify_waiters();
            self.service.emit_ws_for_user(self.owner_user_id.as_deref());
        }
    }
}

pub fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
