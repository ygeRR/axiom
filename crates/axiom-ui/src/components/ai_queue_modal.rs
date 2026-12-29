use crate::api::{api_get, api_post_json};
use crate::context::{use_auth, use_ws};
use crate::i18n::use_i18n;
use crate::icons::{Icon, IconKind};
use axiom_shared::{
    ActiveTaskView, CancelQueueTaskRequest, CancelQueueTaskResponse,
    QueueConcurrencyUpdateRequest, QueueConcurrencyUpdateResponse, QueueLane, QueueStatusReport,
    QueuedTaskView, TaskPriority,
};
use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use wasm_bindgen_futures::spawn_local;

fn format_duration_ms(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        let secs = ms / 1000;
        format!("{}m {}s", secs / 60, secs % 60)
    }
}

fn priority_badge_class(p: TaskPriority) -> &'static str {
    match p {
        TaskPriority::High => "badge badge-error",
        TaskPriority::Normal => "badge badge-accent",
        TaskPriority::Background => "badge badge-muted",
    }
}

#[component]
pub fn AiQueueModal(
    is_open: RwSignal<bool>,
    #[prop(optional)] on_queue_changed: Option<Callback<()>>,
) -> impl IntoView {
    let auth = use_auth();
    let ws = use_ws();
    let i18n = use_i18n();

    let report = RwSignal::new(QueueStatusReport::default());
    let updating_lane = RwSignal::new(Option::<QueueLane>::None);
    let confirm_task_id = RwSignal::new(Option::<String>::None);
    let cancel_reason = RwSignal::new(String::new());
    let cancelling_id = RwSignal::new(Option::<String>::None);
    let error_msg = RwSignal::new(String::new());

    let poll_gen = Arc::new(AtomicU64::new(0));
    let poll_gen_cleanup = poll_gen.clone();
    on_cleanup(move || {
        poll_gen_cleanup.fetch_add(1, Ordering::SeqCst);
    });

    // Listen for live WebSocket `ai:queue` events
    Effect::new(move |_| {
        if let Some(env) = ws.last_event.get() {
            if env.event == "ai:queue" {
                if let Ok(parsed) = serde_json::from_value::<QueueStatusReport>(env.payload) {
                    if report.try_get_untracked().is_some() {
                        report.set(parsed);
                    }
                }
            }
        }
    });

    // Poll `/api/ai/queue` every 3s while modal is open
    let poll_gen_effect = poll_gen.clone();
    Effect::new(move |_| {
        let open = is_open.get();
        let my_gen = poll_gen_effect.fetch_add(1, Ordering::SeqCst) + 1;
        if !open {
            confirm_task_id.set(None);
            cancel_reason.set(String::new());
            error_msg.set(String::new());
            return;
        }
        let gen_ref = poll_gen_effect.clone();
        spawn_local(async move {
            loop {
                if gen_ref.load(Ordering::SeqCst) != my_gen {
                    break;
                }
                if let Ok(r) = api_get::<QueueStatusReport>("/ai/queue").await {
                    if gen_ref.load(Ordering::SeqCst) == my_gen
                        && report.try_get_untracked().is_some()
                    {
                        report.set(r);
                    }
                }
                TimeoutFuture::new(3000).await;
            }
        });
    });

    let perform_cancel = move |task_id: String| {
        if cancelling_id.get().is_some() || !auth.can_write() {
            return;
        }
        cancelling_id.set(Some(task_id.clone()));
        error_msg.set(String::new());
        let reason_txt = cancel_reason.get().trim().to_string();
        let cb = on_queue_changed;

        spawn_local(async move {
            let req = CancelQueueTaskRequest {
                reason: if reason_txt.is_empty() {
                    None
                } else {
                    Some(reason_txt)
                },
            };
            match api_post_json::<CancelQueueTaskResponse, _>(
                &format!("/ai/queue/{task_id}/cancel"),
                &req,
            )
            .await
            {
                Ok(_) => {
                    if confirm_task_id.try_get_untracked().is_some() {
                        confirm_task_id.set(None);
                        cancel_reason.set(String::new());
                    }
                    if let Ok(fresh) = api_get::<QueueStatusReport>("/ai/queue").await {
                        if report.try_get_untracked().is_some() {
                            report.set(fresh);
                        }
                    }
                    if let Some(c) = cb {
                        c.run(());
                    }
                }
                Err(e) => {
                    if error_msg.try_get_untracked().is_some() {
                        error_msg.set(e);
                    }
                }
            }
            if cancelling_id.try_get_untracked().is_some() {
                cancelling_id.set(None);
            }
        });
    };

    let update_lane_limit = move |lane: QueueLane, next_limit: usize| {
        if updating_lane.get().is_some() || !auth.is_admin() {
            return;
        }
        let clamped = next_limit.clamp(1, 16);
        updating_lane.set(Some(lane));
        error_msg.set(String::new());
        let cb = on_queue_changed;

        spawn_local(async move {
            let req = QueueConcurrencyUpdateRequest {
                lane,
                limit: clamped,
            };
            match api_post_json::<QueueConcurrencyUpdateResponse, _>("/ai/queue/concurrency", &req)
                .await
            {
                Ok(res) => {
                    if report.try_get_untracked().is_some() {
                        report.update(|r| {
                            r.generation_concurrency = res.generation_concurrency;
                            r.embedding_concurrency = res.embedding_concurrency;
                            r.ocr_vision_concurrency = res.ocr_vision_concurrency;
                        });
                    }
                    if let Ok(fresh) = api_get::<QueueStatusReport>("/ai/queue").await {
                        if report.try_get_untracked().is_some() {
                            report.set(fresh);
                        }
                    }
                    if let Some(c) = cb {
                        c.run(());
                    }
                }
                Err(e) => {
                    if error_msg.try_get_untracked().is_some() {
                        error_msg.set(e);
                    }
                }
            }
            if updating_lane.try_get_untracked().is_some() {
                updating_lane.set(None);
            }
        });
    };

    let render_lane = move |lane: QueueLane,
                            title_key: &'static str,
                            lane_limit: usize,
                            active: Vec<ActiveTaskView>,
                            queued: Vec<QueuedTaskView>| {
        let active_len = active.len();
        let queued_len = queued.len();
        let has_active = !active.is_empty();
        let has_queued = !queued.is_empty();
        let dec_limit = lane_limit.saturating_sub(1).max(1);
        let inc_limit = (lane_limit + 1).min(16);
        view! {
            <div class="glass-panel p-3" style="background: var(--bg-tertiary);">
                <div class="flex items-center justify-between gap-2 flex-wrap mb-2">
                    <div class="font-semibold text-sm flex items-center gap-2">
                        <Icon kind=IconKind::Cpu size=15 style="color: var(--accent-primary);" />
                        {tr!(i18n, title_key)}
                    </div>
                    <div class="flex items-center gap-1">
                        <span class={if active_len > 0 { "badge badge-accent" } else { "badge badge-muted" }}>
                            {format!("{active_len} / {lane_limit}")}
                        </span>
                        <Show when=move || { queued_len > 0 }>
                            <span class="badge badge-muted">
                                {i18n.tf("aiQueue.queuedBadge", &[("count", &queued_len.to_string())])}
                            </span>
                        </Show>
                        <Show
                            when=move || auth.is_admin()
                            fallback=move || view! {
                                <span class="badge badge-muted">
                                    {i18n.tf("aiQueue.maxParallelBadge", &[("limit", &lane_limit.to_string())])}
                                </span>
                            }
                        >
                            <div
                                class="inline-flex items-center gap-1 ml-1"
                                style="background: var(--bg-secondary); border: 1px solid var(--border-color); border-radius: var(--radius-full); padding: 1px 4px;"
                            >
                                <button
                                    type="button"
                                    class="btn btn-ghost text-xs"
                                    style="padding: 1px 6px; min-height: 20px; line-height: 1;"
                                    title=move || i18n.t("aiQueue.decreaseLimit")
                                    disabled={move || updating_lane.get().is_some() || lane_limit <= 1}
                                    on:click=move |_| update_lane_limit(lane, dec_limit)
                                >
                                    {"−"}
                                </button>
                                <span class="text-xs font-mono font-semibold px-1">
                                    {lane_limit}
                                </span>
                                <button
                                    type="button"
                                    class="btn btn-ghost text-xs"
                                    style="padding: 1px 6px; min-height: 20px; line-height: 1;"
                                    title=move || i18n.t("aiQueue.increaseLimit")
                                    disabled={move || updating_lane.get().is_some() || lane_limit >= 16}
                                    on:click=move |_| update_lane_limit(lane, inc_limit)
                                >
                                    {"+"}
                                </button>
                            </div>
                        </Show>
                    </div>
                </div>

                <Show
                    when=move || has_active
                    fallback=move || view! {
                        <div class="text-xs text-muted mb-2">{tr!(i18n, "aiQueue.noActive")}</div>
                    }
                >
                    <div class="flex-col gap-2 mb-2">
                        {active.iter().map(|t| {
                            let tid = StoredValue::new(t.id.clone());
                            let p_cls = priority_badge_class(t.priority);
                            let p_lbl = t.priority.as_str().to_uppercase();
                            let desc = t.description.clone();
                            let uname = t.username.clone();
                            let dur = format_duration_ms(t.duration_ms);
                            view! {
                                <div class="p-2 flex items-center justify-between gap-2 flex-wrap" style="background: var(--bg-card); border-radius: var(--radius-sm); border: 1px solid var(--accent-primary);">
                                    <div class="flex-col gap-1" style="min-width: 0; flex: 1;">
                                        <div class="flex items-center gap-2 flex-wrap">
                                            <span class=p_cls>{p_lbl}</span>
                                            <span class="font-semibold text-xs">{desc}</span>
                                        </div>
                                        <div class="text-xs text-muted">
                                            {format!("{uname} · {dur}")}
                                        </div>
                                    </div>
                                    <Show when=move || auth.can_write()>
                                        <button
                                            type="button"
                                            class="btn btn-outline-danger text-xs"
                                            on:click=move |_| confirm_task_id.set(Some(tid.get_value()))
                                        >
                                            {tr!(i18n, "aiQueue.cancelTask")}
                                        </button>
                                    </Show>
                                </div>
                            }
                        }).collect_view()}
                    </div>
                </Show>

                <Show
                    when=move || has_queued
                    fallback=move || view! {
                        <div class="text-xs text-muted">{tr!(i18n, "aiQueue.noQueued")}</div>
                    }
                >
                    <div class="touch-scroll-x">
                        <table class="data-table">
                            <thead>
                                <tr>
                                    <th>{tr!(i18n, "aiQueue.colPos")}</th>
                                    <th>{tr!(i18n, "aiQueue.colPriority")}</th>
                                    <th>{tr!(i18n, "aiQueue.colTask")}</th>
                                    <th>{tr!(i18n, "aiQueue.colUser")}</th>
                                    <th>{tr!(i18n, "aiQueue.colWait")}</th>
                                    <th>{tr!(i18n, "aiQueue.colAction")}</th>
                                </tr>
                            </thead>
                            <tbody>
                                {queued.iter().map(|q| {
                                    let qid = StoredValue::new(q.id.clone());
                                    let p_cls = priority_badge_class(q.priority);
                                    let p_lbl = q.priority.as_str().to_uppercase();
                                    let wait = format_duration_ms(q.wait_time_ms);
                                    view! {
                                        <tr>
                                            <td>{format!("#{}", q.position)}</td>
                                            <td><span class=p_cls>{p_lbl}</span></td>
                                            <td class="text-xs">{q.description.clone()}</td>
                                            <td class="text-xs text-muted">{q.username.clone()}</td>
                                            <td class="text-xs font-mono">{wait}</td>
                                            <td>
                                                <Show when=move || auth.can_write()>
                                                    <button
                                                        type="button"
                                                        class="btn btn-outline-danger text-xs"
                                                        on:click=move |_| confirm_task_id.set(Some(qid.get_value()))
                                                    >
                                                        {tr!(i18n, "aiQueue.cancelTask")}
                                                    </button>
                                                </Show>
                                            </td>
                                        </tr>
                                    }
                                }).collect_view()}
                            </tbody>
                        </table>
                    </div>
                </Show>
            </div>
        }
    };

    crate::context::bind_escape_close(
        Signal::derive(move || is_open.get()),
        Callback::new(move |_| is_open.set(false)),
    );

    view! {
        <Show when=move || is_open.get()>
            <div class="modal-backdrop-resp" on:click=move |_| is_open.set(false)>
                <div
                    class="glass-panel modal-panel-resp"
                    role="dialog"
                    aria-modal="true"
                    style="width: 820px;"
                    on:click=move |ev| ev.stop_propagation()
                >
                    <div class="modal-header-resp">
                        <div>
                            <h3 class="m-0 flex items-center gap-2">
                                <Icon kind=IconKind::Cpu size=19 style="color: var(--accent-primary);" />
                                {tr!(i18n, "shell.aiQueueTitle")}
                            </h3>
                            <p class="text-xs text-secondary m-0 mt-1">{tr!(i18n, "aiQueue.subtitle")}</p>
                        </div>
                        <button
                            type="button"
                            class="btn btn-ghost"
                            aria-label=move || i18n.t("common.close")
                            on:click=move |_| is_open.set(false)
                        >
                            <Icon kind=IconKind::X size=18 />
                        </button>
                    </div>

                    <div class="modal-body-resp flex-col gap-3">
                        <Show when=move || !error_msg.get().is_empty()>
                            <div class="alert alert-error text-xs">
                                {move || error_msg.get()}
                            </div>
                        </Show>

                        // KPI Bar
                        <div style="display: grid; grid-template-columns: repeat(auto-fit, minmax(150px, 1fr)); gap: 0.6rem;">
                            <div class="glass-panel p-3" style="background: var(--bg-tertiary);">
                                <div class="text-xs text-muted">{tr!(i18n, "aiQueue.activeExecutions")}</div>
                                <div class="font-bold text-lg">{move || report.get().total_active}</div>
                            </div>
                            <div class="glass-panel p-3" style="background: var(--bg-tertiary);">
                                <div class="text-xs text-muted">{tr!(i18n, "aiQueue.pendingInQueue")}</div>
                                <div class="font-bold text-lg">{move || report.get().total_queued}</div>
                            </div>
                            <div class="glass-panel p-3" style="background: var(--bg-tertiary);">
                                <div class="text-xs text-muted">{tr!(i18n, "aiQueue.completedTasks")}</div>
                                <div class="font-bold text-lg">{move || report.get().metrics.total_processed}</div>
                            </div>
                            <div class="glass-panel p-3" style="background: var(--bg-tertiary);">
                                <div class="text-xs text-muted">{tr!(i18n, "aiQueue.avgWaitLabel")}</div>
                                <div class="font-bold text-lg">{move || format_duration_ms(report.get().metrics.avg_wait_time_ms)}</div>
                            </div>
                        </div>

                        // Inline Cancel Confirmation
                        <Show when=move || confirm_task_id.get().is_some()>
                            {move || confirm_task_id.get().map(|tid| {
                                let tid_exec = tid.clone();
                                view! {
                                    <div class="glass-panel p-3" style="border-color: var(--error); background: var(--error-glow);">
                                        <div class="font-semibold text-xs mb-1">{tr!(i18n, "aiQueue.confirmCancelTitle")}</div>
                                        <p class="text-xs text-secondary m-0 mb-2">{tr!(i18n, "aiQueue.confirmCancelDesc")}</p>
                                        <div class="flex items-center gap-2 flex-wrap">
                                            <input
                                                type="text"
                                                class="input-field"
                                                style="flex: 1; min-width: 180px;"
                                                placeholder=move || i18n.t("aiQueue.reasonPlaceholder")
                                                prop:value=move || cancel_reason.get()
                                                on:input=move |ev| cancel_reason.set(event_target_value(&ev))
                                            />
                                            <button
                                                type="button"
                                                class="btn btn-secondary text-xs"
                                                on:click=move |_| confirm_task_id.set(None)
                                            >
                                                {tr!(i18n, "common.cancel")}
                                            </button>
                                            <button
                                                type="button"
                                                class="btn btn-outline-danger text-xs"
                                                disabled=move || cancelling_id.get().is_some()
                                                on:click=move |_| perform_cancel(tid_exec.clone())
                                            >
                                                {move || if cancelling_id.get().is_some() { i18n.t("aiQueue.cancelling") } else { i18n.t("common.confirm") }}
                                            </button>
                                        </div>
                                    </div>
                                }
                            })}
                        </Show>

                        // 3 Lanes
                        {move || {
                            let r = report.get();
                            view! {
                                <div class="lane-grid">
                                    {render_lane(
                                        QueueLane::Generation,
                                        "aiQueue.laneGeneration",
                                        r.generation_concurrency,
                                        r.active_generations,
                                        r.queued_generations,
                                    )}
                                    {render_lane(
                                        QueueLane::Embedding,
                                        "aiQueue.laneEmbedding",
                                        r.embedding_concurrency,
                                        r.active_embeddings,
                                        r.queued_embeddings,
                                    )}
                                    {render_lane(
                                        QueueLane::OcrVision,
                                        "aiQueue.laneOcrVision",
                                        r.ocr_vision_concurrency,
                                        r.active_ocr_vision,
                                        r.queued_ocr_vision,
                                    )}
                                </div>
                            }
                        }}

                        <Show when=move || auth.is_admin()>
                            <div class="text-xs text-muted flex items-center gap-2">
                                <Icon kind=IconKind::Info size=13 style="color: var(--accent-primary); flex-shrink: 0;" />
                                <span>{tr!(i18n, "aiQueue.lmStudioParallelHint")}</span>
                            </div>
                        </Show>
                    </div>

                    <div class="modal-footer-resp" style="justify-content: space-between;">
                        <span class="text-xs text-muted">
                            {move || if ws.connected.get() { i18n.t("aiQueue.footerLiveWs") } else { i18n.t("aiQueue.footerPolling") }}
                        </span>
                        <button type="button" class="btn btn-secondary text-xs rounded-full" on:click=move |_| is_open.set(false)>
                            {tr!(i18n, "common.close")}
                        </button>
                    </div>
                </div>
            </div>
        </Show>
    }
}
