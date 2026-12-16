use crate::api::{api_get, api_patch_json, api_post_empty, api_post_json, format_tr_datetime};
use crate::components::compose_drawer::ComposeDrawer;
use crate::components::email_viewer::{ComposeLaunchPayload, EmailViewer};
use crate::components::select::{CustomSelect, SelectOption};
use crate::context::{use_auth, use_preferences, use_ws};
use crate::i18n::use_i18n;
use crate::icons::{Icon, IconKind};
use crate::pages::actions::ActionsPage;
use axiom_shared::{
    ActionItemDto, ActionKind, ActionStatus, CalendarEventDto, ComposeMode, CreateActionRequest,
    DailyPlanDto, EmailDetailDto, GenerateDailyPlanRequest, MarkReadRequest, MarkReadResponse,
    MyDayResponseDto, Priority, RequeueResponseDto, SyncAccountResponse, UpdateActionRequest,
};
use leptos::ev::SubmitEvent;
use leptos::prelude::*;
use leptos_router::components::A;
use leptos_router::hooks::use_query_map;
use serde_json::json;
use std::collections::HashSet;
use std::str::FromStr;
use wasm_bindgen_futures::spawn_local;

#[derive(Clone, Copy, PartialEq, Eq)]
enum MyDayView {
    Agenda,
    AllTasks,
}

fn priority_badge_class(p: Priority) -> &'static str {
    match p {
        Priority::High => "badge badge-error",
        Priority::Medium => "badge badge-warning",
        Priority::Low => "badge badge-muted",
    }
}

#[component]
pub fn DashboardPage() -> impl IntoView {
    let auth = use_auth();
    let prefs = use_preferences();
    let ws = use_ws();
    let i18n = use_i18n();
    let query_map = use_query_map();

    let active_view = RwSignal::new(MyDayView::Agenda);
    let waiting_open = RwSignal::new(false);
    let opening_reply_id = RwSignal::new(Option::<String>::None);

    let data = RwSignal::new(Option::<MyDayResponseDto>::None);
    let loading = RwSignal::new(true);
    let planning_busy = RwSignal::new(false);
    let syncing_busy = RwSignal::new(false);
    let requeue_busy = RwSignal::new(false);
    let banner_msg = RwSignal::new(Option::<String>::None);
    let error_msg = RwSignal::new(Option::<String>::None);

    // Quick "+ Add Task" bar state
    let new_task_title = RwSignal::new(String::new());
    let new_task_prio = RwSignal::new("medium".to_string());
    let new_task_deadline = RwSignal::new(String::new());
    let adding_task = RwSignal::new(false);

    // Inline Email Preview & Compose Drawer
    let preview_email_id = RwSignal::new(Option::<String>::None);
    let compose_launch = RwSignal::new(Option::<ComposeLaunchPayload>::None);

    Effect::new(move |_| {
        let qm = query_map.get();
        if matches!(qm.get("view").as_deref(), Some("tasks" | "actions")) {
            active_view.set(MyDayView::AllTasks);
        } else if qm.get("view").is_some() {
            active_view.set(MyDayView::Agenda);
        }
    });

    let reload_seq = RwSignal::new(0u64);
    let trigger_reload = move || reload_seq.update(|v| *v += 1);

    Effect::new(move |_| {
        let _seq = reload_seq.get();
        loading.set(true);
        spawn_local(async move {
            match api_get::<MyDayResponseDto>("/my-day").await {
                Ok(dto) => {
                    if data.try_get_untracked().is_some() {
                        data.set(Some(dto));
                        loading.set(false);
                    }
                }
                Err(e) => {
                    if error_msg.try_get_untracked().is_some() {
                        error_msg.set(Some(e));
                        loading.set(false);
                    }
                }
            }
        });
    });

    // Live WebSocket refresh
    Effect::new(move |_| {
        if let Some(ev) = ws.last_event.get() {
            if matches!(
                ev.event.as_str(),
                "email:analyzed"
                    | "email:updated"
                    | "email:deleted"
                    | "sync:complete"
                    | "actions:updated"
                    | "sla:reminder"
            ) {
                trigger_reload();
            }
        }
    });

    let run_plan_my_day = move |send_to_telegram: bool| {
        if planning_busy.get() {
            return;
        }
        planning_busy.set(true);
        banner_msg.set(None);
        error_msg.set(None);
        spawn_local(async move {
            let req = GenerateDailyPlanRequest {
                force_regenerate: !send_to_telegram
                    || data
                        .get_untracked()
                        .and_then(|d| d.daily_plan)
                        .is_none(),
                send_notification: send_to_telegram,
            };
            match api_post_json::<DailyPlanDto, _>("/my-day/plan", &req).await {
                Ok(plan) => {
                    planning_busy.set(false);
                    if let Some(mut cur) = data.get_untracked() {
                        cur.daily_plan = Some(plan);
                        data.set(Some(cur));
                    } else {
                        trigger_reload();
                    }
                    if send_to_telegram {
                        banner_msg.set(Some(i18n.t("myDay.planSentTelegram")));
                    } else {
                        banner_msg.set(Some(i18n.t("myDay.planReadyBanner")));
                    }
                }
                Err(e) => {
                    planning_busy.set(false);
                    error_msg.set(Some(e));
                }
            }
        });
    };

    let sync_all_accounts = move |_| {
        if syncing_busy.get() {
            return;
        }
        let accts = data
            .get_untracked()
            .map(|d| d.accounts)
            .unwrap_or_default();
        let enabled_ids: Vec<String> = accts
            .into_iter()
            .filter(|a| a.is_enabled)
            .map(|a| a.id)
            .collect();
        if enabled_ids.is_empty() {
            return;
        }
        syncing_busy.set(true);
        banner_msg.set(None);
        error_msg.set(None);
        spawn_local(async move {
            let mut total_new = 0u32;
            for aid in enabled_ids {
                if let Ok(res) =
                    api_post_empty::<SyncAccountResponse>(&format!("/accounts/{aid}/sync")).await
                {
                    total_new += res.synced_count;
                }
            }
            syncing_busy.set(false);
            banner_msg.set(Some(
                i18n.tf("myDay.syncedBanner", &[("count", &total_new.to_string())]),
            ));
            trigger_reload();
        });
    };

    let run_requeue = move |_| {
        if requeue_busy.get() {
            return;
        }
        requeue_busy.set(true);
        error_msg.set(None);
        spawn_local(async move {
            match api_post_json::<RequeueResponseDto, _>("/emails/requeue-pending", &json!({}))
                .await
            {
                Ok(res) => {
                    requeue_busy.set(false);
                    banner_msg.set(Some(i18n.tf(
                        "dashboard.requeueResult",
                        &[
                            ("queued", &res.queued.to_string()),
                            ("emb", &res.embedding_queued.to_string()),
                        ],
                    )));
                    trigger_reload();
                }
                Err(e) => {
                    requeue_busy.set(false);
                    error_msg.set(Some(e));
                }
            }
        });
    };

    let on_add_task = move |ev: SubmitEvent| {
        ev.prevent_default();
        if adding_task.get() {
            return;
        }
        let title = new_task_title.get().trim().to_string();
        if title.is_empty() {
            return;
        }
        let prio = Priority::from_str(&new_task_prio.get()).unwrap_or(Priority::Medium);
        let dl_raw = new_task_deadline.get().trim().to_string();
        let dl_opt = if dl_raw.is_empty() {
            Some(prefs.local_today_ymd())
        } else {
            Some(dl_raw)
        };
        adding_task.set(true);
        error_msg.set(None);

        spawn_local(async move {
            let req = CreateActionRequest {
                title,
                details: None,
                kind: Some(ActionKind::Inbound),
                priority: Some(prio),
                deadline_at: dl_opt,
                account_id: None,
                email_id: None,
            };
            match api_post_json::<ActionItemDto, _>("/actions", &req).await {
                Ok(_) => {
                    adding_task.set(false);
                    new_task_title.set(String::new());
                    new_task_deadline.set(String::new());
                    trigger_reload();
                }
                Err(e) => {
                    adding_task.set(false);
                    error_msg.set(Some(e));
                }
            }
        });
    };

    let complete_action = move |action_id: String| {
        spawn_local(async move {
            let _ = api_patch_json::<ActionItemDto, _>(
                &format!("/actions/{action_id}"),
                &UpdateActionRequest {
                    status: Some(ActionStatus::Done),
                    ..Default::default()
                },
            )
            .await;
            trigger_reload();
        });
    };

    let snooze_action = move |action_id: String| {
        spawn_local(async move {
            let _ = api_patch_json::<ActionItemDto, _>(
                &format!("/actions/{action_id}"),
                &UpdateActionRequest {
                    status: Some(ActionStatus::Snoozed),
                    ..Default::default()
                },
            )
            .await;
            trigger_reload();
        });
    };

    let mark_email_read = move |email_id: String| {
        spawn_local(async move {
            let _ = api_patch_json::<MarkReadResponse, _>(
                &format!("/emails/{email_id}/read"),
                &MarkReadRequest { is_read: true },
            )
            .await;
            trigger_reload();
        });
    };

    let open_quick_reply_compose = move |email_id: String| {
        if opening_reply_id.get_untracked().is_some() {
            return;
        }
        opening_reply_id.set(Some(email_id.clone()));
        spawn_local(async move {
            match api_get::<EmailDetailDto>(&format!("/emails/{email_id}")).await {
                Ok(detail) => {
                    let to = detail
                        .reply_to
                        .clone()
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or_else(|| detail.from_address.clone());
                    let subject = if detail.subject.trim().to_ascii_lowercase().starts_with("re:") {
                        detail.subject.clone()
                    } else {
                        format!("Re: {}", detail.subject)
                    };
                    let body_markdown = detail.draft_reply.unwrap_or_default();
                    compose_launch.set(Some(ComposeLaunchPayload {
                        mode: ComposeMode::Reply,
                        email_id: Some(detail.id),
                        account_id: Some(detail.account_id),
                        to,
                        cc: String::new(),
                        subject,
                        body_markdown,
                    }));
                }
                Err(e) => {
                    error_msg.set(Some(e));
                }
            }
            if opening_reply_id.try_get_untracked().is_some() {
                opening_reply_id.set(None);
            }
        });
    };

    let render_meeting_row = move |ev: CalendarEventDto| {
        let eid = ev.email_id.clone();
        let time_badge = if ev.all_day {
            i18n.t("myDay.allDay")
        } else {
            let start_hm = prefs.format_local_hm(&ev.start_at);
            match ev.end_at.as_deref() {
                Some(end_iso) => format!("{start_hm} – {}", prefs.format_local_hm(end_iso)),
                None => start_hm,
            }
        };
        let meta_line: Option<String> = match (ev.location.as_deref(), ev.organizer.as_deref()) {
            (Some(loc), Some(org)) => Some(format!("{loc} · {org}")),
            (Some(loc), None) => Some(loc.to_string()),
            (None, Some(org)) => Some(org.to_string()),
            (None, None) => None,
        };

        view! {
            <div
                class="flex items-start justify-between gap-3 p-3"
                style="border-radius: var(--radius-md); background: color-mix(in srgb, var(--accent-primary) 8%, var(--bg-tertiary)); border: 1px solid color-mix(in srgb, var(--accent-primary) 30%, var(--border-color)); border-left: 3px solid var(--accent-primary);"
            >
                <div class="flex-col gap-1" style="min-width: 0; flex: 1;">
                    <div class="flex items-center gap-2 flex-wrap">
                        <span class="badge badge-accent flex items-center gap-1">
                            <Icon kind=IconKind::Calendar size=12 />
                            {time_badge}
                        </span>
                        <span class="badge badge-muted">{tr!(i18n, "myDay.meetingBadge")}</span>
                    </div>
                    <span class="font-semibold text-sm" style="color: var(--text-primary); word-break: break-word;">
                        {ev.title}
                    </span>
                    {if let Some(meta) = meta_line {
                        view! {
                            <span class="text-xs text-secondary truncate">{meta}</span>
                        }.into_any()
                    } else {
                        view! { <span /> }.into_any()
                    }}
                </div>
                <div class="flex items-center gap-1 flex-shrink-0">
                    <button
                        type="button"
                        class="btn btn-secondary btn-sm rounded-full text-xs"
                        on:click=move |_| preview_email_id.set(Some(eid.clone()))
                    >
                        <Icon kind=IconKind::Mail size=13 />
                        {tr!(i18n, "myDay.viewInvite")}
                    </button>
                </div>
            </div>
        }
    };

    let render_action_row = move |item: ActionItemDto, is_overdue: bool| {
        let aid_done = StoredValue::new(item.id.clone());
        let aid_snooze = StoredValue::new(item.id.clone());
        let src_email_id = if item.source_type == "email" {
            Some(item.source_id.clone())
        } else {
            None
        };
        let prio_cls = priority_badge_class(item.priority);
        let prio_lbl = match item.priority {
            Priority::High => i18n.t("actions.priority.high"),
            Priority::Medium => i18n.t("actions.priority.medium"),
            Priority::Low => i18n.t("actions.priority.low"),
        };
        let sender_or_subj = item
            .email_subject
            .clone()
            .or_else(|| item.from_name.clone())
            .or_else(|| item.from_address.clone());
        let dl_display = item.deadline_at.as_deref().map(format_tr_datetime);

        view! {
            <div
                class="flex items-start justify-between gap-3 p-3"
                style=if is_overdue {
                    "border-radius: var(--radius-md); background: color-mix(in srgb, var(--error) 7%, var(--bg-tertiary)); border: 1px solid color-mix(in srgb, var(--error) 35%, var(--border-color));"
                } else {
                    "border-radius: var(--radius-md); background: var(--bg-tertiary); border: 1px solid var(--border-color);"
                }
            >
                <div class="flex-col gap-1" style="min-width: 0; flex: 1;">
                    <div class="flex items-center gap-2 flex-wrap">
                        <span class=prio_cls>{prio_lbl}</span>
                        {if is_overdue {
                            view! { <span class="badge badge-error">{tr!(i18n, "actions.overdue")}</span> }.into_any()
                        } else {
                            view! { <span /> }.into_any()
                        }}
                        {if let Some(dl_txt) = dl_display {
                            view! {
                                <span class="text-xs text-muted flex items-center gap-1">
                                    <Icon kind=IconKind::Clock size=12 />
                                    {dl_txt}
                                </span>
                            }.into_any()
                        } else {
                            view! { <span /> }.into_any()
                        }}
                    </div>
                    <span class="font-semibold text-sm" style="color: var(--text-primary); word-break: break-word;">
                        {item.title}
                    </span>
                    {if let Some(subj) = sender_or_subj {
                        view! {
                            <span class="text-xs text-muted truncate">
                                {subj}
                            </span>
                        }.into_any()
                    } else {
                        view! { <span /> }.into_any()
                    }}
                </div>
                <div class="flex items-center gap-1 flex-shrink-0">
                    {if let Some(eid) = src_email_id {
                        view! {
                            <button
                                type="button"
                                class="btn btn-ghost btn-sm"
                                title=move || i18n.t("actions.viewEmail")
                                on:click=move |_| preview_email_id.set(Some(eid.clone()))
                            >
                                <Icon kind=IconKind::Mail size=14 />
                            </button>
                        }.into_any()
                    } else {
                        view! { <span /> }.into_any()
                    }}
                    <Show when=move || auth.can_write()>
                        <button
                            type="button"
                            class="btn btn-secondary btn-sm rounded-full"
                            title=move || i18n.t("actions.snooze")
                            on:click=move |_| snooze_action(aid_snooze.get_value())
                        >
                            <Icon kind=IconKind::Clock size=13 />
                        </button>
                        <button
                            type="button"
                            class="btn btn-primary btn-sm rounded-full"
                            on:click=move |_| complete_action(aid_done.get_value())
                        >
                            <Icon kind=IconKind::Check size=13 />
                            {tr!(i18n, "actions.done")}
                        </button>
                    </Show>
                </div>
            </div>
        }
    };

    view! {
        <div class="animate-fade-in flex-col gap-4" style="width: 100%; padding-bottom: 2rem;">
            // Top Header + Pill Switch (Today's Agenda | All Tasks & Follow-Ups) + Action Toolbar
            <div class="flex items-start justify-between flex-wrap gap-3">
                <div class="flex-col gap-2">
                    <div class="flex items-center gap-2 flex-wrap">
                        <h1 class="m-0">{tr!(i18n, "myDay.title")}</h1>
                        {move || {
                            data.get().map(|d| view! {
                                <span class="badge badge-muted font-mono">{d.local_date}</span>
                            })
                        }}
                    </div>
                    <div class="pill-group" style="width: fit-content;">
                        <button
                            type="button"
                            class=move || if active_view.get() == MyDayView::Agenda { "pill-btn active" } else { "pill-btn" }
                            on:click=move |_| active_view.set(MyDayView::Agenda)
                        >
                            <Icon kind=IconKind::Calendar size=13 />
                            {tr!(i18n, "myDay.tabAgenda")}
                        </button>
                        <button
                            type="button"
                            class=move || if active_view.get() == MyDayView::AllTasks { "pill-btn active" } else { "pill-btn" }
                            on:click=move |_| active_view.set(MyDayView::AllTasks)
                        >
                            <Icon kind=IconKind::CheckSquare size=13 />
                            {tr!(i18n, "myDay.tabAllTasks")}
                        </button>
                    </div>
                </div>

                <Show when=move || { active_view.get() == MyDayView::Agenda }>
                    <div class="flex items-center gap-2 flex-wrap">
                        <Show when=move || {
                            data.get()
                                .map(|d| d.pending_analysis_count > 0 || d.failed_analysis_count > 0)
                                .unwrap_or(false)
                        }>
                            <button
                                type="button"
                                class="btn btn-secondary btn-sm rounded-full"
                                disabled=move || requeue_busy.get()
                                on:click=run_requeue
                            >
                                <Icon kind=IconKind::Zap size=14 style="color: var(--warning);" />
                                {move || {
                                    let (p, f) = data
                                        .get()
                                        .map(|d| (d.pending_analysis_count, d.failed_analysis_count))
                                        .unwrap_or((0, 0));
                                    i18n.tf(
                                        "myDay.pendingAiJobs",
                                        &[("count", &(p + f).to_string())],
                                    )
                                }}
                            </button>
                        </Show>

                        <Show when=move || {
                            data.get()
                                .map(|d| d.accounts.iter().any(|a| a.is_enabled))
                                .unwrap_or(false)
                        }>
                            <button
                                type="button"
                                class="btn btn-secondary btn-sm rounded-full"
                                disabled=move || syncing_busy.get()
                                on:click=sync_all_accounts
                            >
                                <Icon kind=IconKind::RefreshCw size=14 />
                                {move || if syncing_busy.get() {
                                    i18n.t("accounts.syncing")
                                } else {
                                    i18n.t("myDay.syncMail")
                                }}
                            </button>
                        </Show>

                        <Show when=move || {
                            data.get().and_then(|d| d.daily_plan).is_some()
                        }>
                            <button
                                type="button"
                                class="btn btn-secondary btn-sm rounded-full"
                                disabled=move || planning_busy.get()
                                on:click=move |_| run_plan_my_day(true)
                            >
                                <Icon kind=IconKind::Send size=14 />
                                {tr!(i18n, "myDay.sendToTelegram")}
                            </button>
                        </Show>

                        <Show when=move || auth.can_write()>
                            <button
                                type="button"
                                class="btn btn-primary btn-sm rounded-full"
                                disabled=move || planning_busy.get()
                                on:click=move |_| run_plan_my_day(false)
                            >
                                <Icon kind=IconKind::Sparkles size=14 />
                                {move || if planning_busy.get() {
                                    i18n.t("myDay.planningBusy")
                                } else if data.get().and_then(|d| d.daily_plan).is_some() {
                                    i18n.t("myDay.refreshPlan")
                                } else {
                                    i18n.t("myDay.planMyDayBtn")
                                }}
                            </button>
                        </Show>
                    </div>
                </Show>
            </div>

            <Show when=move || banner_msg.get().is_some()>
                <div class="alert alert-success">
                    {move || banner_msg.get().unwrap_or_default()}
                </div>
            </Show>
            <Show when=move || error_msg.get().is_some()>
                <div class="alert alert-error">
                    {move || error_msg.get().unwrap_or_default()}
                </div>
            </Show>

            // Conditional Mailbox Sync-Error Banner (only visible when an enabled mailbox has an error)
            {move || {
                let failing_accts: Vec<(String, String)> = data
                    .get()
                    .map(|d| {
                        d.accounts
                            .into_iter()
                            .filter(|a| a.is_enabled)
                            .filter_map(|a| {
                                a.last_error
                                    .filter(|e| !e.trim().is_empty())
                                    .map(|e| (a.email_address, e))
                            })
                            .collect()
                    })
                    .unwrap_or_default();

                if !failing_accts.is_empty() {
                    let (first_email, first_err) = &failing_accts[0];
                    view! {
                        <div
                            class="flex items-center justify-between gap-3 p-3 flex-wrap"
                            style="border-radius: var(--radius-md); background: color-mix(in srgb, var(--warning) 10%, var(--bg-tertiary)); border: 1px solid color-mix(in srgb, var(--warning) 35%, var(--border-color));"
                        >
                            <div class="flex items-center gap-2 min-w-0">
                                <Icon kind=IconKind::AlertTriangle size=16 style="color: var(--warning); flex-shrink: 0;" />
                                <span class="text-xs truncate">
                                    <strong>{first_email.clone()}</strong>
                                    {": "}
                                    {first_err.clone()}
                                </span>
                            </div>
                            <A href="/settings?tab=mailboxes" attr:class="btn btn-secondary btn-xs rounded-full">
                                {tr!(i18n, "myDay.fixMailboxLink")}
                            </A>
                        </div>
                    }.into_any()
                } else if !loading.get() && data.get().map(|d| d.accounts.is_empty()).unwrap_or(false) {
                    view! {
                        <div
                            class="flex items-center justify-between gap-3 p-3 flex-wrap"
                            style="border-radius: var(--radius-md); background: var(--bg-tertiary); border: 1px dashed var(--border-color);"
                        >
                            <span class="text-sm text-secondary">{tr!(i18n, "myDay.noAccountsHint")}</span>
                            <A href="/settings?tab=mailboxes" attr:class="btn btn-primary btn-sm rounded-full">
                                {tr!(i18n, "accounts.addAccount")}
                            </A>
                        </div>
                    }.into_any()
                } else {
                    view! { <span /> }.into_any()
                }
            }}

            {move || match active_view.get() {
                MyDayView::AllTasks => view! {
                    <ActionsPage embedded=true />
                }.into_any(),

                MyDayView::Agenda => view! {
                    <div style="display: flex; flex-wrap: wrap; gap: 1.1rem; align-items: flex-start;">
                        // LEFT COLUMN (60%): Today's Agenda + Quick Add + Collapsible Waiting On Others
                        <div class="flex-col gap-3" style="flex: 1.45; min-width: min(100%, 360px);">
                            <div class="glass-panel p-5 flex-col gap-4">
                                <div class="flex items-center justify-between flex-wrap gap-2">
                                    <div class="flex items-center gap-2">
                                        <Icon kind=IconKind::Calendar size=18 style="color: var(--accent-primary);" />
                                        <h3 class="m-0">{tr!(i18n, "myDay.agendaTitle")}</h3>
                                    </div>
                                    {move || {
                                        data.get().and_then(|d| d.daily_plan).map(|plan| {
                                            let ts = format_tr_datetime(&plan.generated_at);
                                            view! {
                                                <span class="text-xs text-muted">
                                                    {i18n.tf("myDay.planGeneratedAt", &[("time", &ts)])}
                                                </span>
                                            }
                                        })
                                    }}
                                </div>

                                // Executive Summary Callout (or compact Plan Day prompt)
                                {move || match data.get().and_then(|d| d.daily_plan) {
                                    Some(plan) => view! {
                                        <div
                                            style="padding: 0.85rem 1rem; border-radius: var(--radius-md); background: var(--bg-glass-hover); border-left: 3px solid var(--accent-primary); font-size: 0.9rem; line-height: 1.55; color: var(--text-primary);"
                                        >
                                            {plan.executive_summary}
                                        </div>
                                    }.into_any(),
                                    None => view! {
                                        <div
                                            class="flex items-center justify-between flex-wrap gap-3 p-3"
                                            style="border-radius: var(--radius-md); background: var(--bg-tertiary); border: 1px dashed var(--border-color);"
                                        >
                                            <p class="text-xs text-secondary m-0" style="flex: 1; min-width: 180px;">
                                                {tr!(i18n, "myDay.aiPlanEmptyDesc")}
                                            </p>
                                            <Show when=move || auth.can_write()>
                                                <button
                                                    type="button"
                                                    class="btn btn-primary btn-xs rounded-full"
                                                    disabled=move || planning_busy.get()
                                                    on:click=move |_| run_plan_my_day(false)
                                                >
                                                    <Icon kind=IconKind::Sparkles size=13 />
                                                    {tr!(i18n, "myDay.planMyDayBtn")}
                                                </button>
                                            </Show>
                                        </div>
                                    }.into_any(),
                                }}

                                // Blended Chronological Agenda Stream: Overdue -> .ics Meetings -> AI Top Focus -> Remaining Focus Tasks
                                {move || {
                                    if loading.get() && data.get().is_none() {
                                        return view! {
                                            <p class="text-sm text-muted m-0">{tr!(i18n, "common.loading")}</p>
                                        }.into_any();
                                    }

                                    let Some(dto) = data.get() else {
                                        return view! { <span /> }.into_any();
                                    };

                                    let overdue = dto.overdue_actions;
                                    let meetings = dto.today_meetings;
                                    let plan_blocks = dto
                                        .daily_plan
                                        .map(|p| p.top_focus)
                                        .unwrap_or_default();
                                    let scheduled_aids: HashSet<String> = plan_blocks
                                        .iter()
                                        .filter_map(|b| b.action_id.clone())
                                        .collect();
                                    let unscheduled_focus: Vec<ActionItemDto> = dto
                                        .focus_today_actions
                                        .into_iter()
                                        .filter(|a| !scheduled_aids.contains(&a.id))
                                        .take(12)
                                        .collect();

                                    if overdue.is_empty()
                                        && meetings.is_empty()
                                        && plan_blocks.is_empty()
                                        && unscheduled_focus.is_empty()
                                    {
                                        return view! {
                                            <div class="py-4 text-center">
                                                <p class="text-sm text-secondary m-0">{tr!(i18n, "myDay.agendaAllClear")}</p>
                                            </div>
                                        }.into_any();
                                    }

                                    view! {
                                        <div class="flex-col gap-2">
                                            {overdue
                                                .into_iter()
                                                .map(|item| render_action_row(item, true))
                                                .collect_view()}

                                            {meetings
                                                .into_iter()
                                                .map(render_meeting_row)
                                                .collect_view()}

                                            {plan_blocks
                                                .into_iter()
                                                .enumerate()
                                                .map(|(idx, b)| {
                                                    let p_cls = priority_badge_class(b.priority);
                                                    let act_id = b.action_id.clone();
                                                    let em_id = b.email_id.clone();
                                                    view! {
                                                        <div
                                                            class="flex items-start justify-between gap-3 p-3"
                                                            style="border-radius: var(--radius-md); background: var(--bg-tertiary); border: 1px solid var(--border-color);"
                                                        >
                                                            <div class="flex-col gap-1" style="min-width: 0; flex: 1;">
                                                                <div class="flex items-center gap-2 flex-wrap">
                                                                    <span class="badge badge-accent">
                                                                        {format!("{}. {}", idx + 1, b.time_label)}
                                                                    </span>
                                                                    <span class=p_cls>{b.priority.as_str()}</span>
                                                                </div>
                                                                <strong class="text-sm" style="color: var(--text-primary); word-break: break-word;">
                                                                    {b.title}
                                                                </strong>
                                                                <p class="text-xs text-secondary m-0" style="line-height: 1.45;">
                                                                    {b.rationale}
                                                                </p>
                                                            </div>
                                                            <div class="flex items-center gap-1 flex-shrink-0">
                                                                {if let Some(eid) = em_id {
                                                                    view! {
                                                                        <button
                                                                            type="button"
                                                                            class="btn btn-ghost btn-sm"
                                                                            title=move || i18n.t("actions.viewEmail")
                                                                            on:click=move |_| preview_email_id.set(Some(eid.clone()))
                                                                        >
                                                                            <Icon kind=IconKind::Mail size=14 />
                                                                        </button>
                                                                    }.into_any()
                                                                } else {
                                                                    view! { <span /> }.into_any()
                                                                }}
                                                                <Show when=move || auth.can_write()>
                                                                    {if let Some(aid) = act_id.clone() {
                                                                        view! {
                                                                            <button
                                                                                type="button"
                                                                                class="btn btn-primary btn-sm rounded-full text-xs"
                                                                                on:click=move |_| complete_action(aid.clone())
                                                                            >
                                                                                <Icon kind=IconKind::Check size=12 />
                                                                                {tr!(i18n, "actions.done")}
                                                                            </button>
                                                                        }.into_any()
                                                                    } else {
                                                                        view! { <span /> }.into_any()
                                                                    }}
                                                                </Show>
                                                            </div>
                                                        </div>
                                                    }
                                                })
                                                .collect_view()}

                                            {unscheduled_focus
                                                .into_iter()
                                                .map(|item| render_action_row(item, false))
                                                .collect_view()}
                                        </div>
                                    }.into_any()
                                }}

                                // Slim "+ Quick add task..." inline form inside Agenda card
                                <Show when=move || auth.can_write()>
                                    <form
                                        class="flex items-center gap-2 flex-wrap pt-3"
                                        style="border-top: 1px solid var(--border-light);"
                                        on:submit=on_add_task
                                    >
                                        <div class="input-with-icon" style="flex: 1; min-width: 200px;">
                                            <Icon kind=IconKind::Plus size=15 />
                                            <input
                                                type="text"
                                                class="form-input"
                                                placeholder=move || i18n.t("myDay.quickAddPlaceholder")
                                                prop:value=move || new_task_title.get()
                                                on:input=move |ev| new_task_title.set(event_target_value(&ev))
                                            />
                                        </div>
                                        <CustomSelect
                                            compact=true
                                            style="width: 125px;"
                                            options=Signal::derive(move || vec![
                                                SelectOption::new("high", i18n.t("actions.priority.high")),
                                                SelectOption::new("medium", i18n.t("actions.priority.medium")),
                                                SelectOption::new("low", i18n.t("actions.priority.low")),
                                            ])
                                            value=new_task_prio
                                            on_change=Callback::new(move |v: String| new_task_prio.set(v))
                                        />
                                        <input
                                            type="date"
                                            class="form-input"
                                            style="width: 145px; height: 34px; padding: 0.2rem 0.55rem;"
                                            title=move || i18n.t("actions.deadline")
                                            prop:value=move || new_task_deadline.get()
                                            on:input=move |ev| new_task_deadline.set(event_target_value(&ev))
                                        />
                                        <button
                                            type="submit"
                                            class="btn btn-primary btn-sm rounded-full"
                                            disabled=move || { adding_task.get() || new_task_title.get().trim().is_empty() }
                                        >
                                            <Icon kind=IconKind::Plus size=14 />
                                            {tr!(i18n, "myDay.addTaskBtn")}
                                        </button>
                                    </form>
                                </Show>
                            </div>

                            // Quiet Collapsible "Waiting On Others (N)" disclosure strip
                            <Show when=move || {
                                data.get().map(|d| !d.waiting_follow_ups.is_empty()).unwrap_or(false)
                            }>
                                <div class="glass-panel p-4 flex-col gap-3">
                                    <button
                                        type="button"
                                        class="flex items-center justify-between w-full btn-ghost"
                                        style="background: transparent; border: none; padding: 0; cursor: pointer; text-align: left; color: var(--text-primary);"
                                        on:click=move |_| waiting_open.update(|v| *v = !*v)
                                    >
                                        <span class="flex items-center gap-2 font-semibold text-sm">
                                            <Icon
                                                kind=if waiting_open.get() { IconKind::ChevronDown } else { IconKind::ChevronRight }
                                                size=15
                                                style="color: var(--text-muted);"
                                            />
                                            <Icon kind=IconKind::Clock size=15 style="color: var(--warning);" />
                                            {tr!(i18n, "myDay.followUpsTitle")}
                                        </span>
                                        <span class="badge badge-muted">
                                            {move || data.get().map(|d| d.waiting_follow_ups.len()).unwrap_or(0)}
                                        </span>
                                    </button>

                                    <Show when=move || waiting_open.get()>
                                        <div class="flex-col gap-2 pt-1">
                                            {move || {
                                                data.get()
                                                    .map(|d| d.waiting_follow_ups)
                                                    .unwrap_or_default()
                                                    .into_iter()
                                                    .take(10)
                                                    .map(|item| render_action_row(item, false))
                                                    .collect_view()
                                            }}
                                        </div>
                                    </Show>
                                </div>
                            </Show>
                        </div>

                        // RIGHT RAIL (40%): Needs Reply (1-click ComposeDrawer launch + secondary View & Mark Read)
                        <div class="flex-col gap-3" style="flex: 1; min-width: min(100%, 300px);">
                            <div class="glass-panel p-5 flex-col gap-3">
                                <div class="flex items-center justify-between gap-2">
                                    <div class="flex items-center gap-2">
                                        <Icon kind=IconKind::Reply size=17 style="color: var(--accent-primary);" />
                                        <h3 class="m-0">{tr!(i18n, "myDay.quickRepliesTitle")}</h3>
                                        {move || {
                                            let unread = data.get().map(|d| d.unread_count).unwrap_or(0);
                                            if unread > 0 {
                                                view! { <span class="badge badge-muted">{unread}</span> }.into_any()
                                            } else {
                                                view! { <span /> }.into_any()
                                            }
                                        }}
                                    </div>
                                    <A href="/inbox" attr:class="text-xs" attr:style="color: var(--accent-primary); text-decoration: none;">
                                        {tr!(i18n, "myDay.openInbox")}
                                    </A>
                                </div>

                                {move || {
                                    let emails = data.get().map(|d| d.quick_reply_emails).unwrap_or_default();
                                    if emails.is_empty() {
                                        view! {
                                            <p class="text-sm text-muted m-0 py-3">
                                                {tr!(i18n, "myDay.noQuickReplies")}
                                            </p>
                                        }.into_any()
                                    } else {
                                        view! {
                                            <div class="flex-col gap-2">
                                                {emails.into_iter().map(|em| {
                                                    let eid_reply = em.id.clone();
                                                    let eid_reply_chk = em.id.clone();
                                                    let eid_view = em.id.clone();
                                                    let eid_read = StoredValue::new(em.id.clone());
                                                    let has_draft = em.has_draft;
                                                    let sender = if em.from_name.trim().is_empty() {
                                                        em.from_address.clone()
                                                    } else {
                                                        em.from_name.clone()
                                                    };
                                                    let summary = em
                                                        .ai_summary
                                                        .clone()
                                                        .filter(|s| !s.trim().is_empty())
                                                        .unwrap_or_else(|| em.snippet.clone());
                                                    let prio = em.priority.unwrap_or(Priority::Medium);
                                                    let p_cls = priority_badge_class(prio);
                                                    let rec_str = format_tr_datetime(&em.received_at);

                                                    view! {
                                                        <div
                                                            class="p-3 flex-col gap-2"
                                                            style="border-radius: var(--radius-md); background: var(--bg-tertiary); border: 1px solid var(--border-color);"
                                                        >
                                                            <div class="flex items-center justify-between gap-2 flex-wrap">
                                                                <div class="flex items-center gap-2 min-w-0">
                                                                    <span class=p_cls>{prio.as_str()}</span>
                                                                    <strong class="text-xs truncate">{sender}</strong>
                                                                    {if has_draft {
                                                                        view! { <span class="badge badge-accent">{tr!(i18n, "inbox.draftReady")}</span> }.into_any()
                                                                    } else {
                                                                        view! { <span /> }.into_any()
                                                                    }}
                                                                </div>
                                                                <span class="text-xs text-muted">{rec_str}</span>
                                                            </div>
                                                            <div class="font-semibold text-sm" style="color: var(--text-primary); word-break: break-word;">
                                                                {em.subject}
                                                            </div>
                                                            <p class="text-xs text-secondary m-0" style="line-height: 1.45;">
                                                                {summary}
                                                            </p>
                                                            <div class="flex items-center gap-2 pt-1 flex-wrap">
                                                                <Show
                                                                    when=move || auth.can_write()
                                                                    fallback={
                                                                        let eid_fb = eid_view.clone();
                                                                        move || view! {
                                                                            <button
                                                                                type="button"
                                                                                class="btn btn-secondary btn-sm rounded-full text-xs"
                                                                                on:click={
                                                                                    let eid_c = eid_fb.clone();
                                                                                    move |_| preview_email_id.set(Some(eid_c.clone()))
                                                                                }
                                                                            >
                                                                                <Icon kind=IconKind::Eye size=12 />
                                                                                {tr!(i18n, "actions.viewEmail")}
                                                                            </button>
                                                                        }
                                                                    }
                                                                >
                                                                    {
                                                                        let eid_r = eid_reply.clone();
                                                                        let eid_rc = eid_reply_chk.clone();
                                                                        let eid_v = eid_view.clone();
                                                                        view! {
                                                                            <>
                                                                                <button
                                                                                    type="button"
                                                                                    class="btn btn-primary btn-sm rounded-full text-xs"
                                                                                    disabled=move || { opening_reply_id.get().as_deref() == Some(eid_rc.as_str()) }
                                                                                    on:click=move |_| open_quick_reply_compose(eid_r.clone())
                                                                                >
                                                                                    <Icon kind=IconKind::Reply size=12 />
                                                                                    {move || if has_draft {
                                                                                        i18n.t("myDay.openDraftBtn")
                                                                                    } else {
                                                                                        i18n.t("emailDetail.reply")
                                                                                    }}
                                                                                </button>
                                                                                <button
                                                                                    type="button"
                                                                                    class="btn btn-ghost btn-sm rounded-full text-xs"
                                                                                    on:click=move |_| preview_email_id.set(Some(eid_v.clone()))
                                                                                >
                                                                                    <Icon kind=IconKind::Eye size=12 />
                                                                                    {tr!(i18n, "common.view")}
                                                                                </button>
                                                                                <button
                                                                                    type="button"
                                                                                    class="btn btn-secondary btn-sm rounded-full text-xs"
                                                                                    on:click=move |_| mark_email_read(eid_read.get_value())
                                                                                >
                                                                                    <Icon kind=IconKind::Check size=12 />
                                                                                    {tr!(i18n, "inbox.markRead")}
                                                                                </button>
                                                                            </>
                                                                        }
                                                                    }
                                                                </Show>
                                                            </div>
                                                        </div>
                                                    }
                                                }).collect_view()}
                                            </div>
                                        }.into_any()
                                    }
                                }}
                            </div>
                        </div>
                    </div>
                }.into_any(),
            }}

            // Inline Email Preview Modal
            <Show when=move || preview_email_id.get().is_some()>
                <div class="modal-backdrop-resp">
                    <div class="modal-panel-resp glass-panel" style="width: 920px; max-width: 96vw; height: 86vh;">
                        <div class="modal-header-resp">
                            <h3 class="m-0">{tr!(i18n, "actions.viewEmail")}</h3>
                            <button type="button" class="btn btn-ghost btn-sm" on:click=move |_| preview_email_id.set(None)>
                                <Icon kind=IconKind::X size=16 />
                            </button>
                        </div>
                        <div class="modal-body-resp" style="padding: 1rem;">
                            <EmailViewer
                                selected_email_id=preview_email_id
                                on_mutated=Callback::new(move |_| trigger_reload())
                                on_open_compose=Callback::new(move |payload| compose_launch.set(Some(payload)))
                            />
                        </div>
                    </div>
                </div>
            </Show>

            <ComposeDrawer launch=compose_launch />
        </div>
    }
}
