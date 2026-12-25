use crate::api::{
    api_delete, api_delete_json, api_get, api_patch_json, api_post_json, format_tr_datetime,
};
use crate::components::compose_drawer::ComposeDrawer;
use crate::components::email_viewer::{ComposeLaunchPayload, EmailViewer};
use crate::components::select::{CustomSelect, SelectOption};
use crate::context::{read_ui_pref, use_auth, use_ws, write_ui_pref};
use crate::i18n::use_i18n;
use crate::icons::{Icon, IconKind};
use axiom_shared::{
    ActionItemDto, ActionKind, ActionKindCountsDto, ActionStatus, ActionsListResponseDto,
    BulkActionResponse, BulkActionsIdsRequest, BulkActionsRequest, CreateActionRequest,
    CreateSlaReminderRequest, EmailAccountDto, Priority, SlaReminderDto, UpdateActionRequest,
};
use chrono::{DateTime, Duration as ChronoDuration, FixedOffset, Utc};
use leptos::ev::SubmitEvent;
use leptos::prelude::*;
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};
use std::str::FromStr;
use wasm_bindgen_futures::spawn_local;

fn trt_offset() -> FixedOffset {
    FixedOffset::east_opt(3 * 3600).unwrap()
}

fn extract_iso_date_trt(ts: &str) -> String {
    let trimmed = ts.trim();
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return dt
            .with_timezone(&trt_offset())
            .format("%Y-%m-%d")
            .to_string();
    }
    if trimmed.len() >= 10 && trimmed.as_bytes().get(4) == Some(&b'-') {
        return trimmed[..10].to_string();
    }
    "1970-01-01".to_string()
}

fn format_trt_datetime_local(ts: &str) -> Option<String> {
    let trimmed = ts.trim();
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Some(
            dt.with_timezone(&trt_offset())
                .format("%Y-%m-%dT%H:%M")
                .to_string(),
        );
    }
    trimmed.get(..16).map(ToString::to_string)
}

fn trt_datetime_local_to_utc_rfc3339(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return dt.with_timezone(&Utc).to_rfc3339();
    }
    if let Ok(ndt) = chrono::NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%dT%H:%M") {
        if let chrono::LocalResult::Single(dt) = ndt.and_local_timezone(trt_offset()) {
            return dt.with_timezone(&Utc).to_rfc3339();
        }
    }
    trimmed.to_string()
}

fn today_and_yesterday_trt() -> (String, String) {
    let now_trt = Utc::now().with_timezone(&trt_offset());
    let today = now_trt.format("%Y-%m-%d").to_string();
    let yesterday = (now_trt - ChronoDuration::days(1))
        .format("%Y-%m-%d")
        .to_string();
    (today, yesterday)
}

fn format_group_header(iso_date: &str, today: &str, yesterday: &str, i18n: &crate::i18n::I18nContext) -> String {
    if iso_date == today {
        i18n.t("actions.today")
    } else if iso_date == yesterday {
        i18n.t("actions.yesterday")
    } else if iso_date == "1970-01-01" {
        i18n.t("actions.unknown")
    } else if let Some((y, rest)) = iso_date.split_once('-') {
        if let Some((m, d)) = rest.split_once('-') {
            format!("{d}.{m}.{y}")
        } else {
            iso_date.to_string()
        }
    } else {
        iso_date.to_string()
    }
}

fn priority_badge_class(p: Priority) -> &'static str {
    match p {
        Priority::High => "badge badge-error",
        Priority::Medium => "badge badge-warning",
        Priority::Low => "badge badge-muted",
    }
}

fn encode_query_component(s: &str) -> String {
    js_sys::encode_uri_component(s)
        .as_string()
        .unwrap_or_else(|| s.to_string())
}

#[component]
pub fn ActionsPage(#[prop(default = false)] embedded: bool) -> impl IntoView {
    let auth = use_auth();
    let ws = use_ws();
    let i18n = use_i18n();

    let actions = RwSignal::new(Vec::<ActionItemDto>::new());
    let counts = RwSignal::new(ActionKindCountsDto::default());
    let accounts = RwSignal::new(Vec::<EmailAccountDto>::new());
    let loading = RwSignal::new(true);
    let error_msg = RwSignal::new(Option::<String>::None);

    let initial_kind = match read_ui_pref("axiom_actions_kind").as_deref() {
        Some("commitment") => ActionKind::Commitment,
        Some("follow_up") => ActionKind::FollowUp,
        _ => ActionKind::Inbound,
    };
    let initial_status = match read_ui_pref("axiom_actions_status").as_deref() {
        Some(s @ ("todo" | "done" | "snoozed" | "all")) => s.to_string(),
        _ => "todo".to_string(),
    };
    let initial_account = read_ui_pref("axiom_actions_account").unwrap_or_default();

    let active_kind = RwSignal::new(initial_kind);
    let status_filter = RwSignal::new(initial_status);
    let account_filter = RwSignal::new(initial_account);

    Effect::new(move |_| {
        write_ui_pref("axiom_actions_kind", active_kind.get().as_str());
    });
    Effect::new(move |_| {
        write_ui_pref("axiom_actions_status", &status_filter.get());
    });
    Effect::new(move |_| {
        write_ui_pref("axiom_actions_account", &account_filter.get());
    });
    let search_input = RwSignal::new(String::new());

    let selected_ids = RwSignal::new(HashSet::<String>::new());
    let collapsed_iso_dates = RwSignal::new(HashSet::<String>::new());
    let collapse_initialized = RwSignal::new(false);

    // Inline editing
    let editing_id = RwSignal::new(Option::<String>::None);
    let edit_title = RwSignal::new(String::new());
    let edit_details = RwSignal::new(String::new());
    let edit_priority = RwSignal::new("medium".to_string());
    let edit_deadline = RwSignal::new(String::new());

    // SLA modal
    let sla_target = RwSignal::new(Option::<ActionItemDto>::None);
    let sla_remind_at = RwSignal::new(String::new());
    let sla_escalated = RwSignal::new(false);
    let sla_saving = RwSignal::new(false);

    // Email preview + compose
    let preview_email_id = RwSignal::new(Option::<String>::None);
    let compose_launch = RwSignal::new(Option::<ComposeLaunchPayload>::None);

    // Quick "+ Add Task" state
    let new_task_title = RwSignal::new(String::new());
    let new_task_prio = RwSignal::new("medium".to_string());
    let new_task_deadline = RwSignal::new(String::new());
    let adding_task = RwSignal::new(false);

    let reload_seq = RwSignal::new(0u64);
    let trigger_reload = move || reload_seq.update(|v| *v += 1);

    let on_add_manual_task = move |ev: SubmitEvent| {
        ev.prevent_default();
        if adding_task.get() {
            return;
        }
        let title = new_task_title.get().trim().to_string();
        if title.is_empty() {
            return;
        }
        let prio = Priority::from_str(&new_task_prio.get()).unwrap_or(Priority::Medium);
        let dl = new_task_deadline.get().trim().to_string();
        let kind = active_kind.get();
        adding_task.set(true);
        error_msg.set(None);

        spawn_local(async move {
            let req = CreateActionRequest {
                title,
                details: None,
                kind: Some(kind),
                priority: Some(prio),
                deadline_at: if dl.is_empty() { None } else { Some(dl) },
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

    // Load accounts once
    Effect::new(move |_| {
        spawn_local(async move {
            if let Ok(list) = api_get::<Vec<EmailAccountDto>>("/accounts").await {
                if accounts.try_get_untracked().is_some() {
                    let saved = account_filter.get_untracked();
                    if !saved.is_empty() && !list.iter().any(|a| a.id == saved) {
                        account_filter.set(String::new());
                    }
                    accounts.set(list);
                }
            }
        });
    });

    // Load actions whenever filters or reload_seq change
    let actions_gen = RwSignal::new(0u64);
    Effect::new(move |_| {
        let _seq = reload_seq.get();
        let kind = active_kind.get();
        let status = status_filter.get();
        let acct = account_filter.get();
        let search = search_input.get();
        let my_gen = actions_gen.get_untracked().wrapping_add(1);
        actions_gen.set(my_gen);

        loading.set(true);
        error_msg.set(None);
        spawn_local(async move {
            let mut params = vec![
                format!("kind={}", kind.as_str()),
                format!("status={}", encode_query_component(&status)),
                "limit=300".to_string(),
            ];
            if !acct.trim().is_empty() {
                params.push(format!("accountId={}", encode_query_component(&acct)));
            }
            if !search.trim().is_empty() {
                params.push(format!("search={}", encode_query_component(search.trim())));
            }
            let path = format!("/actions?{}", params.join("&"));
            let res = api_get::<ActionsListResponseDto>(&path).await;
            if actions_gen.try_get_untracked() != Some(my_gen) {
                return;
            }
            match res {
                Ok(resp) => {
                    if actions.try_get_untracked().is_none() {
                        return;
                    }
                    if !collapse_initialized.get_untracked() {
                        let (today, _) = today_and_yesterday_trt();
                        let mut initial_collapsed = HashSet::new();
                        for item in &resp.actions {
                            let ts = item
                                .email_received_at
                                .as_deref()
                                .unwrap_or(&item.created_at);
                            let iso_d = extract_iso_date_trt(ts);
                            if iso_d != today {
                                initial_collapsed.insert(iso_d);
                            }
                        }
                        collapsed_iso_dates.set(initial_collapsed);
                        collapse_initialized.set(true);
                    }
                    counts.set(resp.counts);
                    actions.set(resp.actions);
                    loading.set(false);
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

    // Live WebSocket updates
    Effect::new(move |_| {
        if let Some(ev) = ws.last_event.get() {
            if matches!(
                ev.event.as_str(),
                "actions:updated" | "email:analyzed" | "sla:reminder"
            ) {
                trigger_reload();
            }
        }
    });

    let grouped_actions = Memo::new(move |_| {
        let mut map: BTreeMap<String, Vec<ActionItemDto>> = BTreeMap::new();
        for item in actions.get() {
            let ts = item
                .email_received_at
                .as_deref()
                .unwrap_or(&item.created_at);
            let iso = extract_iso_date_trt(ts);
            map.entry(iso).or_default().push(item);
        }
        map.into_iter().rev().collect::<Vec<(String, Vec<ActionItemDto>)>>()
    });

    let all_visible_selected = move || {
        let list = actions.get();
        let sel = selected_ids.get();
        !list.is_empty() && list.iter().all(|a| sel.contains(&a.id))
    };

    let toggle_select_all = move |_| {
        let list = actions.get_untracked();
        if all_visible_selected() {
            selected_ids.set(HashSet::new());
        } else {
            selected_ids.set(list.into_iter().map(|a| a.id).collect());
        }
    };

    let run_bulk_action = move |op: &'static str| {
        let ids: Vec<String> = selected_ids.get_untracked().into_iter().collect();
        if ids.is_empty() {
            return;
        }
        spawn_local(async move {
            let res = if op == "delete" {
                api_delete_json::<BulkActionResponse, _>(
                    "/actions/bulk",
                    &BulkActionsIdsRequest { ids },
                )
                .await
            } else {
                api_patch_json::<BulkActionResponse, _>(
                    "/actions/bulk",
                    &BulkActionsRequest {
                        ids,
                        action: Some(op.to_string()),
                        status: None,
                        snooze_until: None,
                    },
                )
                .await
            };
            match res {
                Ok(_) => {
                    selected_ids.set(HashSet::new());
                    trigger_reload();
                }
                Err(e) => error_msg.set(Some(e)),
            }
        });
    };

    let total_visible_count = move || {
        let c = counts.get();
        c.inbound + c.commitment + c.follow_up
    };

    view! {
        <div class="animate-fade-in flex-col gap-4" style="width: 100%; padding-bottom: 4rem;">
            <div class="flex items-center justify-between flex-wrap gap-3">
                <div class="flex items-center gap-3">
                    <Show when=move || !actions.get().is_empty() && auth.can_write()>
                        <input
                            type="checkbox"
                            title=move || i18n.t("actions.selectAll")
                            prop:checked=all_visible_selected
                            on:change=toggle_select_all
                        />
                    </Show>
                    <Show when=move || !embedded>
                        <div>
                            <h1 class="m-0">
                                {move || i18n.tf("actions.titleWithCount", &[("count", &total_visible_count().to_string())])}
                            </h1>
                            <p class="text-muted m-0 mt-1">{tr!(i18n, "actions.extracted")}</p>
                        </div>
                    </Show>
                </div>

                <div class="flex items-center gap-2 flex-wrap">
                    <div class="input-with-icon" style="min-width: 210px;">
                        <Icon kind=IconKind::Search size=15 />
                        <input
                            type="text"
                            class="form-input"
                            placeholder=move || i18n.t("actions.searchPlaceholder")
                            prop:value=move || search_input.get()
                            on:input=move |ev| search_input.set(event_target_value(&ev))
                        />
                    </div>
                    <CustomSelect
                        compact=true
                        icon=IconKind::Mail
                        style="width: 185px;"
                        options=Signal::derive(move || {
                            let mut opts = vec![SelectOption::new("", i18n.t("actions.allAccounts"))];
                            for acc in accounts.get() {
                                let label = if acc.display_name.trim().is_empty() {
                                    acc.email_address
                                } else {
                                    format!("{} ({})", acc.display_name, acc.email_address)
                                };
                                opts.push(SelectOption::new(acc.id, label));
                            }
                            opts
                        })
                        value=account_filter
                        on_change=Callback::new(move |v: String| account_filter.set(v))
                    />
                    <CustomSelect
                        compact=true
                        icon=IconKind::Filter
                        style="width: 145px;"
                        options=Signal::derive(move || {
                            vec![
                                SelectOption::new("todo", i18n.t("actions.filter.todo")),
                                SelectOption::new("done", i18n.t("actions.filter.done")),
                                SelectOption::new("snoozed", i18n.t("actions.filter.snoozed")),
                                SelectOption::new("all", i18n.t("actions.filter.all")),
                            ]
                        })
                        value=status_filter
                        on_change=Callback::new(move |v: String| status_filter.set(v))
                    />
                    <button type="button" class="btn btn-secondary btn-sm rounded-full" on:click=move |_| trigger_reload()>
                        <Icon kind=IconKind::RefreshCw size=14 />
                        {tr!(i18n, "common.refresh")}
                    </button>
                </div>
            </div>

            <div class="flex items-center justify-between flex-wrap gap-2">
                <div class="actions-tabs pill-group">
                    <button
                        type="button"
                        class=move || if active_kind.get() == ActionKind::Inbound { "pill-btn active" } else { "pill-btn" }
                        on:click=move |_| {
                            selected_ids.set(HashSet::new());
                            active_kind.set(ActionKind::Inbound);
                        }
                    >
                        {tr!(i18n, "actions.inbound")}
                        <span class="badge badge-muted ml-1">{move || counts.get().inbound}</span>
                    </button>
                    <button
                        type="button"
                        class=move || if active_kind.get() == ActionKind::Commitment { "pill-btn active" } else { "pill-btn" }
                        on:click=move |_| {
                            selected_ids.set(HashSet::new());
                            active_kind.set(ActionKind::Commitment);
                        }
                    >
                        {tr!(i18n, "actions.commitments")}
                        <span class="badge badge-muted ml-1">{move || counts.get().commitment}</span>
                    </button>
                    <button
                        type="button"
                        class=move || if active_kind.get() == ActionKind::FollowUp { "pill-btn active" } else { "pill-btn" }
                        on:click=move |_| {
                            selected_ids.set(HashSet::new());
                            active_kind.set(ActionKind::FollowUp);
                        }
                    >
                        {tr!(i18n, "actions.followUps")}
                        <span class="badge badge-muted ml-1">{move || counts.get().follow_up}</span>
                    </button>
                </div>

                <div class="flex items-center gap-2">
                    <Show when=move || { counts.get().overdue > 0 }>
                        <span class="badge badge-error">
                            {move || format!("{} {}", counts.get().overdue, i18n.t("actions.overdue"))}
                        </span>
                    </Show>
                    <button
                        type="button"
                        class="btn btn-ghost btn-sm"
                        on:click=move |_| collapsed_iso_dates.set(HashSet::new())
                    >
                        {tr!(i18n, "actions.expandAll")}
                    </button>
                    <button
                        type="button"
                        class="btn btn-ghost btn-sm"
                        on:click=move |_| {
                            let all_keys: HashSet<String> = grouped_actions
                                .get_untracked()
                                .into_iter()
                                .map(|(d, _)| d)
                                .collect();
                            collapsed_iso_dates.set(all_keys);
                        }
                    >
                        {tr!(i18n, "actions.collapseAll")}
                    </button>
                </div>
            </div>

            <Show when=move || auth.can_write()>
                <form class="glass-panel p-4 flex items-center gap-2 flex-wrap" on:submit=on_add_manual_task>
                    <div class="input-with-icon" style="flex: 1; min-width: 240px;">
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
                        style="width: 140px;"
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
                        style="width: 155px; height: 34px; padding: 0.25rem 0.6rem;"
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

            <Show when=move || error_msg.get().is_some()>
                <div class="alert alert-error">
                    {move || error_msg.get().unwrap_or_default()}
                </div>
            </Show>

            <Show when=move || loading.get() && actions.get().is_empty()>
                <div class="glass-panel p-6 text-center text-muted">
                    {tr!(i18n, "common.loading")}
                </div>
            </Show>

            <Show when=move || !loading.get() && actions.get().is_empty()>
                <div class="glass-panel p-8 text-center">
                    <Icon kind=IconKind::CheckSquare size=32 style="color: var(--text-muted); margin-bottom: 0.5rem;" />
                    <h3 class="m-0 mb-1">
                        {move || if active_kind.get() == ActionKind::Inbound {
                            i18n.t("actions.noActions")
                        } else {
                            i18n.t("actions.noSentActions")
                        }}
                    </h3>
                    <p class="text-secondary text-sm m-0">
                        {move || if active_kind.get() == ActionKind::Inbound {
                            i18n.t("actions.extracted")
                        } else {
                            i18n.t("actions.noSentActionsDesc")
                        }}
                    </p>
                </div>
            </Show>

            <div class="flex-col gap-3">
                {move || {
                    let (today, yesterday) = today_and_yesterday_trt();
                    let now_utc = StoredValue::new(Utc::now().to_rfc3339());
                    let can_write = auth.can_write();

                    grouped_actions.get().into_iter().map(|(iso_date, items)| {
                        let iso_for_header = iso_date.clone();
                        let iso_for_check = iso_date.clone();
                        let iso_for_toggle = iso_date.clone();
                        let iso_for_grp_sel = iso_date.clone();
                        let header_label = format_group_header(&iso_date, &today, &yesterday, &i18n);
                        let item_count = items.len();
                        let grp_ids: Vec<String> = items.iter().map(|a| a.id.clone()).collect();
                        let grp_ids_checked = StoredValue::new(grp_ids.clone());
                        let items_sv = StoredValue::new(items);

                        view! {
                            <div class="glass-panel" style="overflow: hidden;">
                                <div class="actions-group-header">
                                    <div class="flex items-center gap-2">
                                        <Show when=move || can_write>
                                            <input
                                                type="checkbox"
                                                prop:checked=move || {
                                                    let sel = selected_ids.get();
                                                    grp_ids_checked.with_value(|ids_c| {
                                                        !ids_c.is_empty() && ids_c.iter().all(|id| sel.contains(id))
                                                    })
                                                }
                                                on:change=move |_| {
                                                    grp_ids_checked.with_value(|ids_c| {
                                                        selected_ids.update(|sel| {
                                                            let all_in = ids_c.iter().all(|id| sel.contains(id));
                                                            if all_in {
                                                                for id in ids_c {
                                                                    sel.remove(id);
                                                                }
                                                            } else {
                                                                for id in ids_c {
                                                                    sel.insert(id.clone());
                                                                }
                                                            }
                                                        });
                                                    });
                                                }
                                            />
                                        </Show>
                                        <button
                                            type="button"
                                            class="btn btn-ghost btn-sm flex items-center gap-2"
                                            on:click=move |_| {
                                                collapsed_iso_dates.update(|set| {
                                                    if set.contains(&iso_for_toggle) {
                                                        set.remove(&iso_for_toggle);
                                                    } else {
                                                        set.insert(iso_for_toggle.clone());
                                                    }
                                                });
                                            }
                                        >
                                            {move || if collapsed_iso_dates.get().contains(&iso_for_check) {
                                                view! { <Icon kind=IconKind::ChevronRight size=15 /> }.into_any()
                                            } else {
                                                view! { <Icon kind=IconKind::ChevronDown size=15 /> }.into_any()
                                            }}
                                            <strong>{header_label}</strong>
                                            <span class="text-xs text-muted">{format!("({iso_for_header})")}</span>
                                            <span class="badge badge-muted">{item_count}</span>
                                        </button>
                                    </div>
                                </div>

                                <Show when=move || !collapsed_iso_dates.get().contains(&iso_for_grp_sel)>
                                    <div class="flex-col" style="border-top: 1px solid var(--border-light);">
                                        {items_sv.get_value().into_iter().map(|item| {
                                            let id = StoredValue::new(item.id.clone());
                                            let id_edit_check = item.id.clone();
                                            let id_save = item.id.clone();

                                            let is_overdue = item.status == ActionStatus::Todo
                                                && now_utc.with_value(|now| {
                                                    item.deadline_at.as_deref().map(|d| d < now.as_str()).unwrap_or(false)
                                                });
                                            let dot_class = if item.status == ActionStatus::Done {
                                                "action-status-dot done"
                                            } else if is_overdue {
                                                "action-status-dot overdue"
                                            } else if item.status == ActionStatus::Snoozed {
                                                "action-status-dot snoozed"
                                            } else {
                                                "action-status-dot todo"
                                            };

                                            let source_email_id = if item.source_type == "email" && !item.source_id.is_empty() {
                                                Some(item.source_id.clone())
                                            } else {
                                                None
                                            };

                                            let item_for_edit = StoredValue::new(item.clone());
                                            let item_for_sla = StoredValue::new(item.clone());
                                            let cur_done = item.status == ActionStatus::Done;

                                            view! {
                                                <div class="action-card">
                                                    <div class="flex items-start justify-between gap-3 flex-wrap">
                                                        <div class="flex items-start gap-3" style="flex: 1; min-width: 240px;">
                                                            <Show when=move || can_write>
                                                                <input
                                                                    type="checkbox"
                                                                    style="margin-top: 0.25rem;"
                                                                    prop:checked=move || selected_ids.get().contains(&id.get_value())
                                                                    on:change=move |_| {
                                                                        let id_v = id.get_value();
                                                                        selected_ids.update(|set| {
                                                                            if set.contains(&id_v) {
                                                                                set.remove(&id_v);
                                                                            } else {
                                                                                set.insert(id_v);
                                                                            }
                                                                        });
                                                                    }
                                                                />
                                                            </Show>
                                                            <span class=dot_class style="margin-top: 0.45rem;" />
                                                            <div style="flex: 1; min-width: 0;">
                                                                {move || {
                                                                    if editing_id.get().as_deref() == Some(id_edit_check.as_str()) {
                                                                        let id_save_btn = id_save.clone();
                                                                        view! {
                                                                            <div class="flex-col gap-2">
                                                                                <input
                                                                                    type="text"
                                                                                    class="form-input"
                                                                                    prop:value=move || edit_title.get()
                                                                                    on:input=move |ev| edit_title.set(event_target_value(&ev))
                                                                                />
                                                                                <input
                                                                                    type="text"
                                                                                    class="form-input text-xs"
                                                                                    placeholder=move || i18n.t("actions.detailsPlaceholder")
                                                                                    prop:value=move || edit_details.get()
                                                                                    on:input=move |ev| edit_details.set(event_target_value(&ev))
                                                                                />
                                                                                <div class="flex items-center gap-2 flex-wrap">
                                                                                    <CustomSelect
                                                                                        compact=true
                                                                                        style="width: 135px;"
                                                                                        options=Signal::derive(move || {
                                                                                            vec![
                                                                                                SelectOption::new("high", i18n.t("actions.priority.high")),
                                                                                                SelectOption::new("medium", i18n.t("actions.priority.medium")),
                                                                                                SelectOption::new("low", i18n.t("actions.priority.low")),
                                                                                            ]
                                                                                        })
                                                                                        value=edit_priority
                                                                                        on_change=Callback::new(move |v: String| edit_priority.set(v))
                                                                                    />
                                                                                    <input
                                                                                        type="date"
                                                                                        class="form-input text-xs"
                                                                                        prop:value=move || edit_deadline.get()
                                                                                        on:input=move |ev| edit_deadline.set(event_target_value(&ev))
                                                                                    />
                                                                                    <button
                                                                                        type="button"
                                                                                        class="btn btn-primary btn-sm"
                                                                                        on:click=move |_| {
                                                                                            let id_u = id_save_btn.clone();
                                                                                            let t = edit_title.get_untracked();
                                                                                            let d = edit_details.get_untracked();
                                                                                            let p_str = edit_priority.get_untracked();
                                                                                            let dl_str = edit_deadline.get_untracked();
                                                                                            let prio = p_str.parse::<Priority>().ok();
                                                                                            let dl_opt = if dl_str.trim().is_empty() {
                                                                                                Some(None)
                                                                                            } else {
                                                                                                Some(Some(dl_str.trim().to_string()))
                                                                                            };
                                                                                            spawn_local(async move {
                                                                                                match api_patch_json::<ActionItemDto, _>(
                                                                                                    &format!("/actions/{id_u}"),
                                                                                                    &UpdateActionRequest {
                                                                                                        title: Some(t),
                                                                                                        details: Some(d),
                                                                                                        assignee: None,
                                                                                                        priority: prio,
                                                                                                        status: None,
                                                                                                        snooze_until: None,
                                                                                                        deadline_at: dl_opt,
                                                                                                    },
                                                                                                ).await {
                                                                                                    Ok(_) => {
                                                                                                        editing_id.set(None);
                                                                                                        trigger_reload();
                                                                                                    }
                                                                                                    Err(e) => error_msg.set(Some(e)),
                                                                                                }
                                                                                            });
                                                                                        }
                                                                                    >
                                                                                        {tr!(i18n, "actions.saveTask")}
                                                                                    </button>
                                                                                    <button
                                                                                        type="button"
                                                                                        class="btn btn-ghost btn-sm"
                                                                                        on:click=move |_| editing_id.set(None)
                                                                                    >
                                                                                        {tr!(i18n, "actions.cancelEdit")}
                                                                                    </button>
                                                                                </div>
                                                                            </div>
                                                                        }.into_any()
                                                                    } else {
                                                                        let prio_label_key = match item.priority {
                                                                            Priority::High => "actions.priority.high",
                                                                            Priority::Medium => "actions.priority.medium",
                                                                            Priority::Low => "actions.priority.low",
                                                                        };
                                                                        let context_line = if item.is_sent_by_me || item.kind != ActionKind::Inbound {
                                                                            format!(
                                                                                "{}: {}",
                                                                                i18n.t("actions.sentTo"),
                                                                                item.to_summary.as_deref().or(item.assignee.as_deref()).unwrap_or("-")
                                                                            )
                                                                        } else {
                                                                            format!(
                                                                                "{}: {}",
                                                                                i18n.t("actions.from"),
                                                                                item.from_name.as_deref().filter(|s| !s.is_empty()).or(item.from_address.as_deref()).unwrap_or("-")
                                                                            )
                                                                        };

                                                                        view! {
                                                                            <div>
                                                                                <div class="flex items-center gap-2 flex-wrap">
                                                                                    <span class=priority_badge_class(item.priority)>
                                                                                        {tr!(i18n, prio_label_key)}
                                                                                    </span>
                                                                                    <span
                                                                                        class="font-semibold"
                                                                                        style=if item.status == ActionStatus::Done { "text-decoration: line-through; opacity: 0.7;" } else { "" }
                                                                                    >
                                                                                        {item.title.clone()}
                                                                                    </span>
                                                                                </div>
                                                                                {item.details.as_ref().map(|d| view! {
                                                                                    <p class="text-xs text-secondary m-0 mt-1">{d.clone()}</p>
                                                                                })}
                                                                                <div class="text-xs text-muted mt-1 flex items-center gap-3 flex-wrap">
                                                                                    <span>{context_line}</span>
                                                                                    {item.email_subject.as_ref().map(|s| view! {
                                                                                        <span>{format!("· {s}")}</span>
                                                                                    })}
                                                                                    <span>
                                                                                        {i18n.t("actions.deadline")}{" "}
                                                                                        {item.deadline_at.as_deref().map(format_tr_datetime).unwrap_or_else(|| i18n.t("actions.noDeadline"))}
                                                                                    </span>
                                                                                    {if !item.sla_reminders.is_empty() {
                                                                                        let fired_cnt = item.sla_reminders.iter().filter(|r| r.fired_at.is_some()).count();
                                                                                        let pending_cnt = item.sla_reminders.len() - fired_cnt;
                                                                                        view! {
                                                                                            <span class="badge badge-accent">
                                                                                                {format!("SLA: {pending_cnt} {} / {fired_cnt} {}", i18n.t("actions.slaPending"), i18n.t("actions.slaFired"))}
                                                                                            </span>
                                                                                        }.into_any()
                                                                                    } else {
                                                                                        view! { <span /> }.into_any()
                                                                                    }}
                                                                                </div>
                                                                            </div>
                                                                        }.into_any()
                                                                    }
                                                                }}
                                                            </div>
                                                        </div>

                                                        <div class="flex items-center gap-1 flex-wrap">
                                                            {source_email_id.map(|eid| view! {
                                                                <button
                                                                    type="button"
                                                                    class="btn btn-ghost btn-sm"
                                                                    title=move || i18n.t("actions.viewEmail")
                                                                    on:click=move |_| preview_email_id.set(Some(eid.clone()))
                                                                >
                                                                    <Icon kind=IconKind::Eye size=15 />
                                                                </button>
                                                            })}
                                                            <Show when=move || can_write>
                                                                <button
                                                                    type="button"
                                                                    class="btn btn-ghost btn-sm"
                                                                    title=move || i18n.t("actions.editTask")
                                                                    on:click=move |_| {
                                                                        let it = item_for_edit.get_value();
                                                                        editing_id.set(Some(it.id.clone()));
                                                                        edit_title.set(it.title.clone());
                                                                        edit_details.set(it.details.clone().unwrap_or_default());
                                                                        edit_priority.set(it.priority.as_str().to_string());
                                                                        edit_deadline.set(
                                                                            it.deadline_at
                                                                                .as_deref()
                                                                                .map(extract_iso_date_trt)
                                                                                .filter(|d| d != "1970-01-01")
                                                                                .unwrap_or_default(),
                                                                        );
                                                                    }
                                                                >
                                                                    <Icon kind=IconKind::Edit size=14 />
                                                                </button>
                                                                <button
                                                                    type="button"
                                                                    class="btn btn-ghost btn-sm"
                                                                    title=move || i18n.t("actions.setSlaBtn")
                                                                    on:click=move |_| {
                                                                        let it = item_for_sla.get_value();
                                                                        let default_ts = it.deadline_at
                                                                            .as_deref()
                                                                            .and_then(format_trt_datetime_local)
                                                                            .unwrap_or_else(|| {
                                                                                (Utc::now() + ChronoDuration::hours(24))
                                                                                    .with_timezone(&trt_offset())
                                                                                    .format("%Y-%m-%dT%H:%M")
                                                                                    .to_string()
                                                                            });
                                                                        sla_remind_at.set(default_ts);
                                                                        sla_escalated.set(false);
                                                                        sla_target.set(Some(it));
                                                                    }
                                                                >
                                                                    <Icon kind=IconKind::Clock size=14 />
                                                                </button>
                                                                <button
                                                                    type="button"
                                                                    class="btn btn-secondary btn-sm"
                                                                    on:click=move |_| {
                                                                        let id_u = id.get_value();
                                                                        let target_status = if cur_done { ActionStatus::Todo } else { ActionStatus::Done };
                                                                        spawn_local(async move {
                                                                            match api_patch_json::<ActionItemDto, _>(
                                                                                &format!("/actions/{id_u}"),
                                                                                &UpdateActionRequest {
                                                                                    status: Some(target_status),
                                                                                    ..Default::default()
                                                                                },
                                                                            ).await {
                                                                                Ok(_) => trigger_reload(),
                                                                                Err(e) => error_msg.set(Some(e)),
                                                                            }
                                                                        });
                                                                    }
                                                                >
                                                                    {if cur_done {
                                                                        i18n.t("actions.reopen")
                                                                    } else {
                                                                        i18n.t("actions.markDone")
                                                                    }}
                                                                </button>
                                                                <Show when=move || !cur_done>
                                                                    <button
                                                                        type="button"
                                                                        class="btn btn-ghost btn-sm"
                                                                        on:click=move |_| {
                                                                            let id_u = id.get_value();
                                                                            spawn_local(async move {
                                                                                match api_patch_json::<ActionItemDto, _>(
                                                                                    &format!("/actions/{id_u}"),
                                                                                    &UpdateActionRequest {
                                                                                        status: Some(ActionStatus::Snoozed),
                                                                                        ..Default::default()
                                                                                    },
                                                                                ).await {
                                                                                    Ok(_) => trigger_reload(),
                                                                                    Err(e) => error_msg.set(Some(e)),
                                                                                }
                                                                            });
                                                                        }
                                                                    >
                                                                        {tr!(i18n, "actions.snooze")}
                                                                    </button>
                                                                </Show>
                                                                <button
                                                                    type="button"
                                                                    class="btn btn-ghost btn-sm text-error"
                                                                    on:click=move |_| {
                                                                        let id_u = id.get_value();
                                                                        spawn_local(async move {
                                                                            match api_delete::<Value>(&format!("/actions/{id_u}")).await {
                                                                                Ok(_) => trigger_reload(),
                                                                                Err(e) => error_msg.set(Some(e)),
                                                                            }
                                                                        });
                                                                    }
                                                                >
                                                                    <Icon kind=IconKind::Trash size=14 />
                                                                </button>
                                                            </Show>
                                                        </div>
                                                    </div>
                                                </div>
                                            }
                                        }).collect_view()}
                                    </div>
                                </Show>
                            </div>
                        }
                    }).collect_view()
                }}
            </div>

            // Floating Bulk Action Bar
            <Show when=move || !selected_ids.get().is_empty() && auth.can_write()>
                <div class="actions-bulk-bar glass-panel">
                    <span class="font-semibold text-sm">
                        {move || i18n.tf("actions.selectedCount", &[("count", &selected_ids.get().len().to_string())])}
                    </span>
                    <div class="flex items-center gap-2 flex-wrap">
                        <button type="button" class="btn btn-primary btn-sm" on:click=move |_| run_bulk_action("done")>
                            {tr!(i18n, "actions.markDone")}
                        </button>
                        <button type="button" class="btn btn-secondary btn-sm" on:click=move |_| run_bulk_action("todo")>
                            {tr!(i18n, "actions.reopen")}
                        </button>
                        <button type="button" class="btn btn-secondary btn-sm" on:click=move |_| run_bulk_action("snoozed")>
                            {tr!(i18n, "actions.snooze")}
                        </button>
                        <button type="button" class="btn btn-outline-danger btn-sm" on:click=move |_| run_bulk_action("delete")>
                            {tr!(i18n, "actions.deleteSelected")}
                        </button>
                        <button type="button" class="btn btn-ghost btn-sm" on:click=move |_| selected_ids.set(HashSet::new())>
                            {tr!(i18n, "common.cancel")}
                        </button>
                    </div>
                </div>
            </Show>

            // SLA Reminder Modal
            <Show when=move || sla_target.get().is_some()>
                <div class="modal-backdrop-resp">
                    <div class="modal-panel-resp glass-panel" style="width: 440px; max-width: 95vw;">
                        <div class="modal-header-resp">
                            <h3 class="m-0">{tr!(i18n, "actions.slaModalTitle")}</h3>
                            <button type="button" class="btn btn-ghost btn-sm" on:click=move |_| sla_target.set(None)>
                                <Icon kind=IconKind::X size=16 />
                            </button>
                        </div>
                        <div class="modal-body-resp flex-col gap-3">
                            <p class="text-sm text-secondary m-0">
                                {move || sla_target.get().map(|a| a.title).unwrap_or_default()}
                            </p>
                            <div>
                                <label class="form-label">{tr!(i18n, "actions.slaRemindAt")}</label>
                                <input
                                    type="datetime-local"
                                    class="form-input"
                                    prop:value=move || sla_remind_at.get()
                                    on:input=move |ev| sla_remind_at.set(event_target_value(&ev))
                                />
                            </div>
                            <label class="flex items-center gap-2 text-sm cursor-pointer">
                                <input
                                    type="checkbox"
                                    prop:checked=move || sla_escalated.get()
                                    on:change=move |ev| sla_escalated.set(event_target_checked(&ev))
                                />
                                <span>{tr!(i18n, "actions.slaEscalate")}</span>
                            </label>
                        </div>
                        <div class="modal-footer-resp">
                            <button type="button" class="btn btn-secondary text-xs rounded-full" on:click=move |_| sla_target.set(None)>
                                {tr!(i18n, "common.cancel")}
                            </button>
                            <button
                                type="button"
                                class="btn btn-primary text-xs rounded-full"
                                disabled=move || sla_saving.get()
                                on:click=move |_| {
                                    let Some(target) = sla_target.get_untracked() else { return; };
                                    let remind_raw = trt_datetime_local_to_utc_rfc3339(&sla_remind_at.get_untracked());
                                    let esc = sla_escalated.get_untracked();
                                    sla_saving.set(true);
                                    spawn_local(async move {
                                        match api_post_json::<SlaReminderDto, _>(
                                            &format!("/actions/{}/sla", target.id),
                                            &CreateSlaReminderRequest {
                                                remind_at: remind_raw,
                                                escalated: Some(esc),
                                            },
                                        ).await {
                                            Ok(_) => {
                                                sla_saving.set(false);
                                                sla_target.set(None);
                                                trigger_reload();
                                            }
                                            Err(e) => {
                                                sla_saving.set(false);
                                                error_msg.set(Some(e));
                                            }
                                        }
                                    });
                                }
                            >
                                {tr!(i18n, "actions.slaScheduled")}
                            </button>
                        </div>
                    </div>
                </div>
            </Show>

            // Email Preview Modal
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
