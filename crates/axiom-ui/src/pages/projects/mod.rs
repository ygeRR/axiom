pub mod detail;
pub mod review;
pub mod skills;

use crate::api::{api_download_blob, api_get, api_post_json, api_put_json, format_tr_datetime};
use crate::context::{read_ui_pref, use_auth, use_ws, write_ui_pref};
use crate::i18n::{use_i18n, I18nContext};
use crate::icons::{Icon, IconKind};
use axiom_shared::projects::{
    CreateProjectRequest, DiscoverProjectsRequest, DiscoveryPreviewDto, DiscoveryStatusDto,
    LinkSource, MemoryFactType, ProjectLinkedEmailDto, ProjectReviewQueueDto, ProjectStatus,
    ProjectSummaryDto, ReviewStatus, SubtaskKind, SubtaskStatus,
};
use axiom_shared::{Priority, UserSettingsDto};
use detail::ProjectDetailPanel;
use leptos::ev::SubmitEvent;
use leptos::prelude::*;
use leptos_router::components::A;
use leptos_router::hooks::{use_navigate, use_params_map, use_query_map};
use review::ReviewQueuePanel;
use serde_json::{json, Value};
use wasm_bindgen::closure::Closure;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;

const PROJECTS_SPLIT_WIDTH_KEY: &str = "axiom_projects_split_width";
const PROJECTS_ACTIVE_TAB_KEY: &str = "axiom_projects_active_tab";
const PROJECTS_DISCOVER_DAYS_KEY: &str = "axiom_projects_discover_days";
const DEFAULT_PROJECTS_LEFT_WIDTH: f64 = 320.0;

pub(crate) const PROJECT_COLOR_PRESETS: &[&str] = &[
    "#6366f1", "#3b82f6", "#10b981", "#f59e0b", "#ef4444", "#ec4899", "#8b5cf6", "#14b8a6",
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum ProjectsTab {
    Active,
    Review,
    Archived,
}

pub(crate) fn project_status_label(i18n: I18nContext, status: ProjectStatus) -> String {
    match status {
        ProjectStatus::Suggested => i18n.t("projects.status.suggested"),
        ProjectStatus::Active => i18n.t("projects.status.active"),
        ProjectStatus::Paused => i18n.t("projects.status.paused"),
        ProjectStatus::Completed => i18n.t("projects.status.completed"),
        ProjectStatus::Archived => i18n.t("projects.status.archived"),
    }
}

pub(crate) fn project_status_badge_class(status: ProjectStatus) -> &'static str {
    match status {
        ProjectStatus::Suggested => "badge badge-warning",
        ProjectStatus::Active => "badge badge-accent",
        ProjectStatus::Paused => "badge badge-muted",
        ProjectStatus::Completed => "badge badge-success",
        ProjectStatus::Archived => "badge badge-muted",
    }
}

pub(crate) fn subtask_kind_label(i18n: I18nContext, kind: SubtaskKind) -> String {
    match kind {
        SubtaskKind::Deliverable => i18n.t("projects.kind.deliverable"),
        SubtaskKind::Workstream => i18n.t("projects.kind.workstream"),
    }
}

pub(crate) fn subtask_status_label(i18n: I18nContext, status: SubtaskStatus) -> String {
    match status {
        SubtaskStatus::Suggested => i18n.t("projects.subtaskStatus.suggested"),
        SubtaskStatus::Active => i18n.t("projects.subtaskStatus.active"),
        SubtaskStatus::Waiting => i18n.t("projects.subtaskStatus.waiting"),
        SubtaskStatus::Done => i18n.t("projects.subtaskStatus.done"),
        SubtaskStatus::Archived => i18n.t("projects.subtaskStatus.archived"),
    }
}

pub(crate) fn subtask_status_badge_class(status: SubtaskStatus) -> &'static str {
    match status {
        SubtaskStatus::Suggested => "badge badge-warning",
        SubtaskStatus::Active => "badge badge-accent",
        SubtaskStatus::Waiting => "badge badge-info",
        SubtaskStatus::Done => "badge badge-success",
        SubtaskStatus::Archived => "badge badge-muted",
    }
}

pub(crate) fn priority_label(i18n: I18nContext, prio: Priority) -> String {
    match prio {
        Priority::High => i18n.t("actions.priority.high"),
        Priority::Medium => i18n.t("actions.priority.medium"),
        Priority::Low => i18n.t("actions.priority.low"),
    }
}

pub(crate) fn priority_badge_class(prio: Priority) -> &'static str {
    match prio {
        Priority::High => "badge badge-error",
        Priority::Medium => "badge badge-warning",
        Priority::Low => "badge badge-muted",
    }
}

pub(crate) fn memory_fact_type_label(i18n: I18nContext, ft: MemoryFactType) -> String {
    match ft {
        MemoryFactType::RoutingPositive => i18n.t("projects.memoryType.routingPositive"),
        MemoryFactType::RoutingNegative => i18n.t("projects.memoryType.routingNegative"),
        MemoryFactType::Terminology => i18n.t("projects.memoryType.terminology"),
        MemoryFactType::Decision => i18n.t("projects.memoryType.decision"),
        MemoryFactType::StakeholderRule => i18n.t("projects.memoryType.stakeholderRule"),
        MemoryFactType::UserPreference => i18n.t("projects.memoryType.userPreference"),
    }
}

pub(crate) fn memory_source_label(i18n: I18nContext, created_from: &str) -> String {
    match created_from {
        "review_approve" => i18n.t("projects.memorySource.reviewApprove"),
        "review_move" => i18n.t("projects.memorySource.reviewMove"),
        "review_merge" => i18n.t("projects.memorySource.reviewMerge"),
        "review_reject" => i18n.t("projects.memorySource.reviewReject"),
        "review_rename" => i18n.t("projects.memorySource.reviewRename"),
        "chat" => i18n.t("projects.memorySource.chat"),
        _ => i18n.t("projects.memorySource.manual"),
    }
}

pub(crate) fn link_source_label(i18n: I18nContext, source: LinkSource) -> String {
    match source {
        LinkSource::AiAuto => i18n.t("projects.linkSource.aiAuto"),
        LinkSource::AiBootstrap => i18n.t("projects.linkSource.aiBootstrap"),
        LinkSource::User => i18n.t("projects.linkSource.user"),
    }
}

pub(crate) fn format_confidence_pct(conf: f64) -> String {
    let pct = (conf.clamp(0.0, 1.0) * 100.0).round() as i64;
    format!("{pct}%")
}

pub(crate) fn wrap_inline_email_srcdoc(html: &str) -> String {
    format!(
        "<!DOCTYPE html><html><head><meta charset=\"utf-8\"><style>html,body{{background:#ffffff;color:#111827;font-family:system-ui,-apple-system,sans-serif;font-size:13px;line-height:1.55;margin:0;padding:12px;}}img{{max-width:100%;height:auto;}}a{{color:#2563eb;}}</style></head><body>{html}</body></html>"
    )
}

/// Shared inline expandable linked email preview (summary, full body, clickable attachments, inbox link).
#[component]
pub(crate) fn InlineEmailPreviewBody(
    email: ProjectLinkedEmailDto,
    #[prop(optional)] on_open_full_modal: Option<Callback<String>>,
) -> impl IntoView {
    let i18n = use_i18n();
    let show_html = RwSignal::new(
        email
            .body_html_sanitized
            .as_deref()
            .map(|h| !h.trim().is_empty())
            .unwrap_or(false),
    );
    let expanded_att_id = RwSignal::new(Option::<String>::None);
    let dl_error = RwSignal::new(Option::<String>::None);

    let has_html = email
        .body_html_sanitized
        .as_deref()
        .map(|h| !h.trim().is_empty())
        .unwrap_or(false);
    let html_doc = email
        .body_html_sanitized
        .as_deref()
        .map(wrap_inline_email_srcdoc)
        .unwrap_or_default();
    let plain_text = if !email.body_plain.trim().is_empty() {
        email.body_plain.clone()
    } else if !email.snippet.trim().is_empty() {
        email.snippet.clone()
    } else {
        i18n.t("emailDetail.noContent")
    };
    let ai_summary = email
        .ai_summary
        .clone()
        .filter(|s| !s.trim().is_empty());
    let rationale = email.rationale.trim().to_string();
    let email_id_for_link = email.email_id.clone();
    let email_id_for_modal = email.email_id.clone();
    let attachments = email.attachments.clone();

    view! {
        <div
            class="flex-col gap-2 pt-2 mt-2"
            style="border-top: 1px solid var(--border-light);"
        >
            {(!rationale.is_empty()).then(|| view! {
                <div class="text-xs text-muted flex items-center gap-2 flex-wrap">
                    <Icon kind=IconKind::Info size=12 />
                    <span>{rationale}</span>
                    {if email.review_status == ReviewStatus::NeedsReview {
                        view! {
                            <span class="badge badge-warning">
                                {format_confidence_pct(email.confidence)}
                            </span>
                        }.into_any()
                    } else {
                        view! { <span /> }.into_any()
                    }}
                </div>
            })}

            {ai_summary.map(|sum| view! {
                <div
                    class="p-2 text-xs"
                    style="border-radius: var(--radius-sm); background: color-mix(in srgb, var(--accent-primary) 8%, var(--bg-secondary)); border-left: 2px solid var(--accent-primary); line-height: 1.5;"
                >
                    <div class="font-semibold mb-1 flex items-center gap-1" style="color: var(--accent-primary);">
                        <Icon kind=IconKind::Sparkles size=12 />
                        {tr!(i18n, "emailDetail.summary")}
                    </div>
                    <div class="text-secondary">{sum}</div>
                </div>
            })}

            <div class="flex items-center justify-between gap-2 flex-wrap">
                <div class="flex items-center gap-2">
                    {has_html.then(|| view! {
                        <div class="pill-group">
                            <button
                                type="button"
                                class=move || if show_html.get() { "pill-btn active" } else { "pill-btn" }
                                on:click=move |_| show_html.set(true)
                            >
                                {tr!(i18n, "emailDetail.rich")}
                            </button>
                            <button
                                type="button"
                                class=move || if !show_html.get() { "pill-btn active" } else { "pill-btn" }
                                on:click=move |_| show_html.set(false)
                            >
                                {tr!(i18n, "emailDetail.plain")}
                            </button>
                        </div>
                    })}
                </div>
                <div class="flex items-center gap-2">
                    {on_open_full_modal.map(|cb| {
                        let eid_c = email_id_for_modal.clone();
                        view! {
                            <button
                                type="button"
                                class="btn btn-secondary btn-xs rounded-full"
                                on:click=move |_| cb.run(eid_c.clone())
                            >
                                <Icon kind=IconKind::Eye size=12 />
                                {tr!(i18n, "actions.viewEmail")}
                            </button>
                        }
                    })}
                    <A
                        href=format!("/inbox?email={email_id_for_link}")
                        attr:class="btn btn-ghost btn-xs rounded-full"
                    >
                        <Icon kind=IconKind::ExternalLink size=12 />
                        {tr!(i18n, "projects.openInInbox")}
                    </A>
                </div>
            </div>

            {move || {
                if has_html && show_html.get() {
                    view! {
                        <iframe
                            class="w-full"
                            style="min-height: 200px; max-height: 360px; border: 1px solid var(--border-color); border-radius: var(--radius-sm); background: #ffffff;"
                            sandbox="allow-popups allow-popups-to-escape-sandbox"
                            srcdoc=html_doc.clone()
                        />
                    }.into_any()
                } else {
                    view! {
                        <pre
                            class="m-0 p-3 text-xs text-secondary"
                            style="white-space: pre-wrap; word-break: break-word; max-height: 320px; overflow-y: auto; border-radius: var(--radius-sm); background: var(--bg-secondary); border: 1px solid var(--border-color); font-family: inherit; line-height: 1.5;"
                        >
                            {plain_text.clone()}
                        </pre>
                    }.into_any()
                }
            }}

            <Show when=move || dl_error.get().is_some()>
                <div class="alert alert-error text-xs">
                    {move || dl_error.get().unwrap_or_default()}
                </div>
            </Show>

            {(!attachments.is_empty()).then(|| view! {
                <div class="flex-col gap-1 pt-1">
                    <div class="text-xs font-semibold text-secondary flex items-center gap-1">
                        <Icon kind=IconKind::Paperclip size=12 />
                        {tr!(i18n, "emailDetail.attachments")}
                        {format!(" ({})", attachments.len())}
                    </div>
                    <div class="flex-col gap-1">
                        {attachments.into_iter().map(|att| {
                            let att_id = att.id.clone();
                            let att_id_chk = att.id.clone();
                            let att_id_btn = att.id.clone();
                            let att_email_id = att.email_id.clone();
                            let att_name = att.original_filename.clone();
                            let att_name_dl = att.original_filename.clone();
                            let kb = (att.byte_size / 1024).max(1);
                            let has_text = att
                                .ai_summary
                                .as_deref()
                                .map(|s| !s.trim().is_empty())
                                .unwrap_or(false)
                                || att
                                    .ocr_text
                                    .as_deref()
                                    .map(|s| !s.trim().is_empty())
                                    .unwrap_or(false);
                            let att_summary = StoredValue::new(
                                att.ai_summary.clone().filter(|s| !s.trim().is_empty()),
                            );
                            let att_ocr = StoredValue::new(
                                att.ocr_text.clone().filter(|s| !s.trim().is_empty()),
                            );

                            view! {
                                <div
                                    class="p-2 flex-col gap-1"
                                    style="border-radius: var(--radius-sm); background: var(--bg-secondary); border: 1px solid var(--border-color);"
                                >
                                    <div class="flex items-center justify-between gap-2 flex-wrap">
                                        <button
                                            type="button"
                                            class="btn btn-ghost btn-xs flex items-center gap-2 min-w-0"
                                            style="padding: 2px 6px; text-align: left; max-width: 100%;"
                                            on:click=move |_| {
                                                let path = format!(
                                                    "/emails/{att_email_id}/attachments/{att_id}/download"
                                                );
                                                let fname = att_name_dl.clone();
                                                dl_error.set(None);
                                                spawn_local(async move {
                                                    if let Err(e) = api_download_blob(&path, &fname).await {
                                                        if dl_error.try_get_untracked().is_some() {
                                                            dl_error.set(Some(e));
                                                        }
                                                    }
                                                });
                                            }
                                        >
                                            <Icon kind=IconKind::Download size=12 style="color: var(--accent-primary); flex-shrink: 0;" />
                                            <span class="text-xs font-medium truncate">{att_name}</span>
                                            <span class="text-xs text-muted flex-shrink-0">
                                                {format!("({kb} KB)")}
                                            </span>
                                        </button>
                                        {has_text.then(|| view! {
                                            <button
                                                type="button"
                                                class="btn btn-secondary btn-xs rounded-full"
                                                on:click=move |_| {
                                                    if expanded_att_id.get_untracked().as_deref()
                                                        == Some(att_id_btn.as_str())
                                                    {
                                                        expanded_att_id.set(None);
                                                    } else {
                                                        expanded_att_id.set(Some(att_id_btn.clone()));
                                                    }
                                                }
                                            >
                                                <Icon kind=IconKind::FileText size=11 />
                                                {tr!(i18n, "emailDetail.attachmentInsights")}
                                            </button>
                                        })}
                                    </div>
                                    <Show when=move || expanded_att_id.get().as_deref() == Some(att_id_chk.as_str())>
                                        <div class="flex-col gap-1 pt-1 text-xs text-secondary">
                                            {att_summary.get_value().map(|s| view! {
                                                <p class="m-0" style="line-height: 1.45;">{s}</p>
                                            })}
                                            {att_ocr.get_value().map(|txt| view! {
                                                <pre
                                                    class="m-0 p-2 text-xs text-muted"
                                                    style="white-space: pre-wrap; max-height: 180px; overflow-y: auto; border-radius: var(--radius-sm); background: var(--bg-tertiary);"
                                                >
                                                    {txt}
                                                </pre>
                                            })}
                                        </div>
                                    </Show>
                                </div>
                            }
                        }).collect_view()}
                    </div>
                </div>
            })}
        </div>
    }
}

#[component]
pub fn ProjectsPage() -> impl IntoView {
    let auth = use_auth();
    let ws = use_ws();
    let i18n = use_i18n();
    let params = use_params_map();
    let query_map = use_query_map();
    let navigate = use_navigate();

    let initial_tab = match read_ui_pref(PROJECTS_ACTIVE_TAB_KEY).as_deref() {
        Some("review") => ProjectsTab::Review,
        Some("archived") => ProjectsTab::Archived,
        _ => ProjectsTab::Active,
    };
    let initial_discover_days = match read_ui_pref(PROJECTS_DISCOVER_DAYS_KEY).as_deref() {
        Some("30") => Some(30u32),
        Some("90") => Some(90u32),
        Some("all") => None,
        _ => Some(60u32),
    };
    let saved_left_w = read_ui_pref(PROJECTS_SPLIT_WIDTH_KEY)
        .and_then(|s| s.parse::<f64>().ok())
        .map(|w| w.clamp(220.0, 640.0))
        .unwrap_or(DEFAULT_PROJECTS_LEFT_WIDTH);

    let active_tab = RwSignal::new(initial_tab);
    let projects = RwSignal::new(Vec::<ProjectSummaryDto>::new());
    let review_queue = RwSignal::new(ProjectReviewQueueDto::default());
    let selected_project_id = RwSignal::new(Option::<String>::None);
    let loading = RwSignal::new(true);
    let search_q = RwSignal::new(String::new());

    let left_pane_width = RwSignal::new(saved_left_w);
    let dragging_split = RwSignal::new(false);
    let drag_start_x = RwSignal::new(0.0_f64);
    let drag_start_w = RwSignal::new(saved_left_w);

    let auto_learn_enabled = RwSignal::new(false);
    let auto_learn_loaded = RwSignal::new(false);
    let auto_learn_saving = RwSignal::new(false);

    let discovery_status = RwSignal::new(DiscoveryStatusDto::default());
    let discover_modal_open = RwSignal::new(false);
    let discover_days = RwSignal::new(initial_discover_days);

    // Persist Projects tab and discovery window preferences across sessions
    Effect::new(move |_| {
        write_ui_pref(
            PROJECTS_ACTIVE_TAB_KEY,
            match active_tab.get() {
                ProjectsTab::Active => "active",
                ProjectsTab::Review => "review",
                ProjectsTab::Archived => "archived",
            },
        );
    });
    Effect::new(move |_| {
        let val = match discover_days.get() {
            Some(d) => d.to_string(),
            None => "all".to_string(),
        };
        write_ui_pref(PROJECTS_DISCOVER_DAYS_KEY, &val);
    });

    // Resizable left project pane drag handler
    Effect::new(move |_| {
        if !dragging_split.get() {
            return;
        }
        let Some(win) = web_sys::window() else {
            return;
        };
        let move_cb =
            Closure::<dyn FnMut(web_sys::MouseEvent)>::new(move |ev: web_sys::MouseEvent| {
                let delta = ev.client_x() as f64 - drag_start_x.get_untracked();
                let win_w = web_sys::window()
                    .and_then(|w| w.inner_width().ok())
                    .and_then(|v| v.as_f64())
                    .unwrap_or(1400.0);
                let max_w = (win_w * 0.55).clamp(320.0, 640.0);
                let next_w = (drag_start_w.get_untracked() + delta).clamp(220.0, max_w);
                left_pane_width.set(next_w);
                write_ui_pref(PROJECTS_SPLIT_WIDTH_KEY, &format!("{next_w:.0}"));
            });
        let up_cb = Closure::<dyn FnMut(web_sys::MouseEvent)>::new(move |_| {
            dragging_split.set(false);
        });
        let _ = win.add_event_listener_with_callback("mousemove", move_cb.as_ref().unchecked_ref());
        let _ = win.add_event_listener_with_callback("mouseup", up_cb.as_ref().unchecked_ref());
        let move_fn = move_cb.into_js_value();
        let up_fn = up_cb.into_js_value();
        on_cleanup(move || {
            if let Some(w) = web_sys::window() {
                let _ = w.remove_event_listener_with_callback("mousemove", move_fn.unchecked_ref());
                let _ = w.remove_event_listener_with_callback("mouseup", up_fn.unchecked_ref());
            }
        });
    });
    let discover_include_skipped = RwSignal::new(false);
    let discovery_preview = RwSignal::new(Option::<DiscoveryPreviewDto>::None);
    let preview_loading = RwSignal::new(false);
    let preview_gen = RwSignal::new(0u64);
    let discover_starting = RwSignal::new(false);

    let new_modal_open = RwSignal::new(false);
    let np_name = RwSignal::new(String::new());
    let np_desc = RwSignal::new(String::new());
    let np_brief = RwSignal::new(String::new());
    let np_color = RwSignal::new("#6366f1".to_string());
    let np_saving = RwSignal::new(false);

    let banner_msg = RwSignal::new(Option::<String>::None);
    let error_msg = RwSignal::new(Option::<String>::None);
    let reload_seq = RwSignal::new(0u64);
    let trigger_reload = move || reload_seq.update(|v| *v = v.wrapping_add(1));

    let resolve_tab_for_project = move |pid: &str| {
        match projects
            .get_untracked()
            .iter()
            .find(|p| p.id == pid)
            .map(|p| p.status)
        {
            Some(ProjectStatus::Archived) => ProjectsTab::Archived,
            Some(_) => ProjectsTab::Active,
            None => {
                if active_tab.get_untracked() == ProjectsTab::Archived {
                    ProjectsTab::Archived
                } else {
                    ProjectsTab::Active
                }
            }
        }
    };

    // Sync route :id param and ?tab= query param
    Effect::new(move |_| {
        let pm = params.get();
        if let Some(pid) = pm.get("id").filter(|s| !s.trim().is_empty()) {
            let target_tab = resolve_tab_for_project(&pid);
            selected_project_id.set(Some(pid));
            active_tab.set(target_tab);
        }
    });

    Effect::new(move |_| {
        let qm = query_map.get();
        match qm.get("tab").as_deref() {
            Some("review") => active_tab.set(ProjectsTab::Review),
            Some("archived") => active_tab.set(ProjectsTab::Archived),
            Some("active") => active_tab.set(ProjectsTab::Active),
            _ => {}
        }
    });

    // Initial settings & discovery status load
    Effect::new(move |_| {
        spawn_local(async move {
            if let Ok(settings) = api_get::<UserSettingsDto>("/settings").await {
                if auto_learn_enabled.try_get_untracked().is_some() {
                    auto_learn_enabled.set(settings.enable_projects_auto_learn);
                    auto_learn_loaded.set(true);
                }
            }
            if let Ok(st) = api_get::<DiscoveryStatusDto>("/projects/discover/status").await {
                if discovery_status.try_get_untracked().is_some() {
                    discovery_status.set(st);
                }
            }
        });
    });

    // Fetch projects list + review queue whenever reload_seq changes
    Effect::new(move |_| {
        let _seq = reload_seq.get();
        loading.set(true);
        spawn_local(async move {
            let list_res = api_get::<Vec<ProjectSummaryDto>>("/projects?includeArchived=true").await;
            let rev_res = api_get::<ProjectReviewQueueDto>("/projects/review-queue").await;

            match list_res {
                Ok(list) => {
                    if projects.try_get_untracked().is_some() {
                        let was_empty = projects.get_untracked().is_empty();
                        let cur_sel = selected_project_id.get_untracked();
                        let selected_match = cur_sel
                            .as_deref()
                            .and_then(|id| list.iter().find(|p| p.id == id));
                        if let Some(matched) = selected_match {
                            if was_empty
                                && matched.status == ProjectStatus::Archived
                                && active_tab.get_untracked() != ProjectsTab::Review
                            {
                                active_tab.set(ProjectsTab::Archived);
                            }
                        } else {
                            let tab = active_tab.get_untracked();
                            let next = list
                                .iter()
                                .find(|p| match tab {
                                    ProjectsTab::Archived => p.status == ProjectStatus::Archived,
                                    _ => p.status != ProjectStatus::Archived,
                                })
                                .map(|p| p.id.clone());
                            selected_project_id.set(next);
                        }
                        projects.set(list);
                    }
                }
                Err(e) => {
                    if error_msg.try_get_untracked().is_some() {
                        error_msg.set(Some(e));
                    }
                }
            }

            if let Ok(q) = rev_res {
                if review_queue.try_get_untracked().is_some() {
                    review_queue.set(q);
                }
            }

            if loading.try_get_untracked().is_some() {
                loading.set(false);
            }
        });
    });

    // Live WebSocket updates for project changes & discovery progress
    Effect::new(move |_| {
        if let Some(ev) = ws.last_event.get() {
            if ev.event == "project:updated" {
                trigger_reload();
            } else if ev.event == "project:discovery_progress" {
                if let Ok(st) = serde_json::from_value::<DiscoveryStatusDto>(ev.payload) {
                    let finished = !st.running && st.finished_at.is_some();
                    if discovery_status.try_get_untracked().is_some() {
                        discovery_status.set(st);
                    }
                    if finished {
                        trigger_reload();
                    }
                }
            }
        }
    });

    let toggle_auto_learn = move |_| {
        if !auth.can_write() || auto_learn_saving.get() {
            return;
        }
        let next_val = !auto_learn_enabled.get_untracked();
        auto_learn_saving.set(true);
        error_msg.set(None);
        banner_msg.set(None);
        spawn_local(async move {
            match api_put_json::<Value, _>(
                "/settings",
                &json!({ "enableProjectsAutoLearn": next_val }),
            )
            .await
            {
                Ok(_) => {
                    if auto_learn_enabled.try_get_untracked().is_some() {
                        auto_learn_enabled.set(next_val);
                        auto_learn_saving.set(false);
                        banner_msg.set(Some(if next_val {
                            i18n.t("projects.autoLearnEnabledToast")
                        } else {
                            i18n.t("projects.autoLearnDisabledToast")
                        }));
                    }
                }
                Err(e) => {
                    if auto_learn_saving.try_get_untracked().is_some() {
                        auto_learn_saving.set(false);
                        error_msg.set(Some(e));
                    }
                }
            }
        });
    };

    // Refresh live Discovery email coverage preview whenever modal opens, window/toggle changes, or projects reload
    Effect::new(move |_| {
        let open = discover_modal_open.get();
        let days = discover_days.get();
        let include_skipped = discover_include_skipped.get();
        let _seq = reload_seq.get();
        if !open {
            return;
        }
        let my_gen = preview_gen.get_untracked().wrapping_add(1);
        preview_gen.set(my_gen);
        preview_loading.set(true);
        spawn_local(async move {
            let url = match days {
                Some(d) => format!(
                    "/projects/discover/preview?days={d}&allMail=false&includePreviouslySkipped={include_skipped}"
                ),
                None => format!(
                    "/projects/discover/preview?allMail=true&includePreviouslySkipped={include_skipped}"
                ),
            };
            match api_get::<DiscoveryPreviewDto>(&url).await {
                Ok(prev) => {
                    if preview_gen.try_get_untracked() == Some(my_gen)
                        && discovery_preview.try_get_untracked().is_some()
                    {
                        discovery_preview.set(Some(prev));
                    }
                }
                Err(e) => {
                    if preview_gen.try_get_untracked() == Some(my_gen)
                        && error_msg.try_get_untracked().is_some()
                    {
                        error_msg.set(Some(e));
                    }
                }
            }
            if preview_gen.try_get_untracked() == Some(my_gen)
                && preview_loading.try_get_untracked().is_some()
            {
                preview_loading.set(false);
            }
        });
    });

    let start_discovery = move |_| {
        if !auth.can_write() || discover_starting.get() || discovery_status.get().running {
            return;
        }
        if discovery_preview
            .get_untracked()
            .is_some_and(|p| p.eligible_emails == 0)
        {
            return;
        }
        let days = discover_days.get_untracked();
        let include_skipped = discover_include_skipped.get_untracked();
        discover_starting.set(true);
        error_msg.set(None);
        banner_msg.set(None);
        spawn_local(async move {
            let req = DiscoverProjectsRequest {
                days,
                all_mail: days.is_none(),
                include_previously_skipped: include_skipped,
                max_threads: None,
                account_id: None,
            };
            match api_post_json::<DiscoveryStatusDto, _>("/projects/discover", &req).await {
                Ok(st) => {
                    if discover_starting.try_get_untracked().is_some() {
                        discover_starting.set(false);
                        discovery_status.set(st);
                        banner_msg.set(Some(i18n.t("projects.discoveryStarted")));
                    }
                }
                Err(e) => {
                    if discover_starting.try_get_untracked().is_some() {
                        discover_starting.set(false);
                        error_msg.set(Some(e));
                    }
                }
            }
        });
    };

    let nav_for_create = navigate.clone();
    let on_create_project = Callback::new(move |ev: SubmitEvent| {
        ev.prevent_default();
        if !auth.can_write() || np_saving.get() {
            return;
        }
        let name = np_name.get().trim().to_string();
        if name.is_empty() {
            return;
        }
        let desc = np_desc.get().trim().to_string();
        let brief = np_brief.get().trim().to_string();
        let color = np_color.get().trim().to_string();

        np_saving.set(true);
        error_msg.set(None);
        banner_msg.set(None);
        let nav = nav_for_create.clone();
        spawn_local(async move {
            let req = CreateProjectRequest {
                name,
                description: if desc.is_empty() { None } else { Some(desc) },
                living_brief: if brief.is_empty() { None } else { Some(brief) },
                color: if color.is_empty() { None } else { Some(color) },
            };
            match api_post_json::<ProjectSummaryDto, _>("/projects", &req).await {
                Ok(created) => {
                    if np_saving.try_get_untracked().is_some() {
                        np_saving.set(false);
                        new_modal_open.set(false);
                        np_name.set(String::new());
                        np_desc.set(String::new());
                        np_brief.set(String::new());
                        np_color.set("#6366f1".to_string());
                        selected_project_id.set(Some(created.id.clone()));
                        active_tab.set(ProjectsTab::Active);
                        banner_msg.set(Some(i18n.t("projects.createdToast")));
                        nav(&format!("/projects/{}", created.id), Default::default());
                        trigger_reload();
                    }
                }
                Err(e) => {
                    if np_saving.try_get_untracked().is_some() {
                        np_saving.set(false);
                        error_msg.set(Some(e));
                    }
                }
            }
        });
    });

    let on_mutated = Callback::new(move |msg: Option<String>| {
        if let Some(m) = msg {
            banner_msg.set(Some(m));
        }
        error_msg.set(None);
        trigger_reload();
    });

    let nav_for_del = navigate.clone();
    let on_project_deleted = Callback::new(move |_: ()| {
        selected_project_id.set(None);
        banner_msg.set(Some(i18n.t("projects.deletedToast")));
        nav_for_del("/projects", Default::default());
        trigger_reload();
    });

    let nav_for_select = navigate.clone();
    let on_select_project = Callback::new(move |pid: String| {
        let target_tab = resolve_tab_for_project(&pid);
        selected_project_id.set(Some(pid.clone()));
        active_tab.set(target_tab);
        nav_for_select(&format!("/projects/{pid}"), Default::default());
    });

    let active_count = Signal::derive(move || {
        projects
            .get()
            .iter()
            .filter(|p| p.status != ProjectStatus::Archived)
            .count()
    });
    let archived_count = Signal::derive(move || {
        projects
            .get()
            .iter()
            .filter(|p| p.status == ProjectStatus::Archived)
            .count()
    });
    let review_count = Signal::derive(move || review_queue.get().total_count.max(0));

    view! {
        <div class="animate-fade-in flex-col gap-4" style="width: 100%; padding-bottom: 2rem;">
            // Top Header & Toolbar
            <div class="flex items-start justify-between flex-wrap gap-3">
                <div class="flex-col gap-1">
                    <div class="flex items-center gap-2 flex-wrap">
                        <h1 class="m-0">{tr!(i18n, "projects.title")}</h1>
                    </div>
                    <p class="text-xs text-secondary m-0">{tr!(i18n, "projects.subtitle")}</p>
                </div>

                <div class="flex items-center gap-2 flex-wrap">
                    // Auto-Learn ON/OFF Toggle
                    <Show
                        when=move || auth.can_write()
                        fallback=move || view! {
                            <span class=move || if auto_learn_enabled.get() { "badge badge-success" } else { "badge badge-muted" }>
                                {move || if auto_learn_enabled.get() {
                                    i18n.t("projects.autoLearnOn")
                                } else {
                                    i18n.t("projects.autoLearnOff")
                                }}
                            </span>
                        }
                    >
                        <button
                            type="button"
                            class=move || if auto_learn_enabled.get() {
                                "btn btn-secondary btn-sm rounded-full"
                            } else {
                                "btn btn-ghost btn-sm rounded-full"
                            }
                            style=move || if auto_learn_enabled.get() {
                                "border: 1px solid color-mix(in srgb, var(--success) 50%, var(--border-color));"
                            } else {
                                "border: 1px solid var(--border-color);"
                            }
                            disabled=move || auto_learn_saving.get() || !auto_learn_loaded.get()
                            on:click=toggle_auto_learn
                        >
                            <span
                                style=move || if auto_learn_enabled.get() {
                                    "width: 8px; height: 8px; border-radius: 50%; background: var(--success); display: inline-block;"
                                } else {
                                    "width: 8px; height: 8px; border-radius: 50%; background: var(--text-muted); display: inline-block;"
                                }
                            />
                            {move || if auto_learn_enabled.get() {
                                i18n.t("projects.autoLearnOn")
                            } else {
                                i18n.t("projects.autoLearnOff")
                            }}
                        </button>
                    </Show>

                    // Discover from Mail
                    <Show when=move || auth.can_write()>
                        <button
                            type="button"
                            class="btn btn-secondary btn-sm rounded-full"
                            on:click=move |_| {
                                discover_include_skipped.set(false);
                                discover_modal_open.set(true);
                            }
                        >
                            <Icon
                                kind=IconKind::Sparkles
                                size=14
                                style="color: var(--accent-primary);"
                            />
                            {move || if discovery_status.get().running {
                                i18n.t("projects.discoveringBtn")
                            } else {
                                i18n.t("projects.discoverBtn")
                            }}
                        </button>

                        <button
                            type="button"
                            class="btn btn-primary btn-sm rounded-full"
                            on:click=move |_| new_modal_open.set(true)
                        >
                            <Icon kind=IconKind::Plus size=14 />
                            {tr!(i18n, "projects.newProjectBtn")}
                        </button>
                    </Show>
                </div>
            </div>

            // Feedback Alerts
            <Show when=move || banner_msg.get().is_some()>
                <div class="alert alert-success flex items-center justify-between gap-2">
                    <span>{move || banner_msg.get().unwrap_or_default()}</span>
                    <button type="button" class="btn btn-ghost btn-xs" on:click=move |_| banner_msg.set(None)>
                        <Icon kind=IconKind::X size=13 />
                    </button>
                </div>
            </Show>
            <Show when=move || error_msg.get().is_some()>
                <div class="alert alert-error flex items-center justify-between gap-2">
                    <span>{move || error_msg.get().unwrap_or_default()}</span>
                    <button type="button" class="btn btn-ghost btn-xs" on:click=move |_| error_msg.set(None)>
                        <Icon kind=IconKind::X size=13 />
                    </button>
                </div>
            </Show>

            // Live Discovery Progress Banner
            <Show when=move || discovery_status.get().running>
                {move || {
                    let st = discovery_status.get();
                    let (done_cnt, total_cnt) = if st.total_emails > 0 {
                        (st.processed_emails, st.total_emails)
                    } else {
                        (st.processed_threads, st.total_threads)
                    };
                    let pct = (done_cnt * 100)
                        .checked_div(total_cnt)
                        .unwrap_or(0)
                        .min(100);
                    view! {
                        <div
                            class="glass-panel p-3 flex-col gap-2"
                            style="border-left: 3px solid var(--accent-primary);"
                        >
                            <div class="flex items-center justify-between gap-2 flex-wrap text-xs">
                                <span class="font-semibold flex items-center gap-2">
                                    <Icon kind=IconKind::Sparkles size=14 style="color: var(--accent-primary);" />
                                    {tr!(i18n, "projects.discoveryRunningTitle")}
                                </span>
                                <span class="text-muted">
                                    {i18n.tf("projects.discoveryProgressEmails", &[
                                        ("processed", &st.processed_emails.to_string()),
                                        ("total", &st.total_emails.to_string()),
                                        ("projects", &st.discovered_projects.to_string()),
                                        ("subtasks", &st.discovered_subtasks.to_string()),
                                    ])}
                                </span>
                            </div>
                            <div style="height: 6px; border-radius: 999px; background: var(--bg-tertiary); overflow: hidden;">
                                <div style=format!("height: 100%; width: {pct}%; background: var(--accent-primary); transition: width 0.25s ease;") />
                            </div>
                        </div>
                    }
                }}
            </Show>

            // Opt-in Onboarding Callout when empty and auto-learn is OFF
            <Show when=move || {
                auto_learn_loaded.get()
                    && !auto_learn_enabled.get()
                    && !loading.get()
                    && projects.get().is_empty()
            }>
                <div
                    class="glass-panel p-5 flex items-center justify-between gap-4 flex-wrap"
                    style="border: 1px dashed var(--accent-primary); background: color-mix(in srgb, var(--accent-primary) 6%, var(--bg-tertiary));"
                >
                    <div class="flex-col gap-1" style="flex: 1; min-width: 240px;">
                        <strong class="text-sm" style="color: var(--text-primary);">
                            {tr!(i18n, "projects.optInTitle")}
                        </strong>
                        <p class="text-xs text-secondary m-0" style="line-height: 1.5;">
                            {tr!(i18n, "projects.optInDesc")}
                        </p>
                    </div>
                    <Show when=move || auth.can_write()>
                        <div class="flex items-center gap-2 flex-wrap">
                            <button
                                type="button"
                                class="btn btn-primary btn-sm rounded-full"
                                on:click=toggle_auto_learn
                            >
                                <Icon kind=IconKind::Brain size=14 />
                                {tr!(i18n, "projects.enableAutoLearnBtn")}
                            </button>
                            <button
                                type="button"
                                class="btn btn-secondary btn-sm rounded-full"
                                on:click=move |_| {
                                    discover_include_skipped.set(false);
                                    discover_modal_open.set(true);
                                }
                            >
                                <Icon kind=IconKind::Sparkles size=14 />
                                {tr!(i18n, "projects.discoverBtn")}
                            </button>
                        </div>
                    </Show>
                </div>
            </Show>

            // Main Tabs Bar: Active Projects | Needs Review (N) | Archived
            <div class="flex items-center justify-between gap-2 flex-wrap">
                <div class="pill-group">
                    <button
                        type="button"
                        class=move || if active_tab.get() == ProjectsTab::Active { "pill-btn active" } else { "pill-btn" }
                        on:click=move |_| active_tab.set(ProjectsTab::Active)
                    >
                        <Icon kind=IconKind::Folder size=13 />
                        {tr!(i18n, "projects.tabActive")}
                        <span class="badge badge-muted">{move || active_count.get()}</span>
                    </button>
                    <button
                        type="button"
                        class=move || if active_tab.get() == ProjectsTab::Review { "pill-btn active" } else { "pill-btn" }
                        on:click=move |_| active_tab.set(ProjectsTab::Review)
                    >
                        <Icon kind=IconKind::ShieldAlert size=13 />
                        {tr!(i18n, "projects.tabNeedsReview")}
                        <span class=move || {
                            if review_count.get() > 0 {
                                "badge badge-warning"
                            } else {
                                "badge badge-muted"
                            }
                        }>
                            {move || review_count.get()}
                        </span>
                    </button>
                    <button
                        type="button"
                        class=move || if active_tab.get() == ProjectsTab::Archived { "pill-btn active" } else { "pill-btn" }
                        on:click=move |_| active_tab.set(ProjectsTab::Archived)
                    >
                        <Icon kind=IconKind::Archive size=13 />
                        {tr!(i18n, "projects.tabArchived")}
                        <span class="badge badge-muted">{move || archived_count.get()}</span>
                    </button>
                </div>
            </div>

            // Tab Content
            {move || match active_tab.get() {
                ProjectsTab::Review => view! {
                    <ReviewQueuePanel
                        queue=review_queue
                        all_projects=projects
                        on_mutated=on_mutated
                        on_open_project=on_select_project
                    />
                }.into_any(),

                ProjectsTab::Active | ProjectsTab::Archived => {
                    let is_archived_tab = active_tab.get() == ProjectsTab::Archived;
                    view! {
                        <div
                            class="projects-split"
                            style=move || if dragging_split.get() { "user-select: none; cursor: col-resize;" } else { "" }
                        >
                            // Left Sticky Resizable Split-Pane: Project List
                            <div
                                class="glass-panel p-4 flex-col gap-3 projects-left-pane"
                                style=move || {
                                    let w = left_pane_width.get();
                                    format!("width: {w:.0}px; flex: 0 0 {w:.0}px;")
                                }
                            >
                                <div class="input-with-icon">
                                    <Icon kind=IconKind::Search size=14 />
                                    <input
                                        type="text"
                                        class="form-input"
                                        placeholder=move || i18n.t("projects.searchPlaceholder")
                                        prop:value=move || search_q.get()
                                        on:input=move |ev| search_q.set(event_target_value(&ev))
                                    />
                                </div>

                                {move || {
                                    if loading.get() && projects.get().is_empty() {
                                        return view! {
                                            <p class="text-xs text-muted m-0 py-3">
                                                {tr!(i18n, "common.loading")}
                                            </p>
                                        }.into_any();
                                    }

                                    let q = search_q.get().trim().to_ascii_lowercase();
                                    let visible: Vec<ProjectSummaryDto> = projects
                                        .get()
                                        .into_iter()
                                        .filter(|p| {
                                            let matches_tab = if is_archived_tab {
                                                p.status == ProjectStatus::Archived
                                            } else {
                                                p.status != ProjectStatus::Archived
                                            };
                                            if !matches_tab {
                                                return false;
                                            }
                                            if q.is_empty() {
                                                true
                                            } else {
                                                p.name.to_ascii_lowercase().contains(&q)
                                                    || p.description.to_ascii_lowercase().contains(&q)
                                            }
                                        })
                                        .collect();

                                    if visible.is_empty() {
                                        return view! {
                                            <div class="py-5 text-center text-xs text-muted">
                                                {if is_archived_tab {
                                                    i18n.t("projects.emptyArchived")
                                                } else {
                                                    i18n.t("projects.emptyActive")
                                                }}
                                            </div>
                                        }.into_any();
                                    }

                                    let cur_id = selected_project_id.get();
                                    view! {
                                        <div class="flex-col gap-2 projects-left-scroll">
                                            {visible.into_iter().map(|proj| {
                                                let pid = proj.id.clone();
                                                let is_sel = cur_id.as_deref() == Some(proj.id.as_str());
                                                let st_lbl = project_status_label(i18n, proj.status);
                                                let st_cls = project_status_badge_class(proj.status);
                                                let color = proj.color.clone();
                                                let act_ts = format_tr_datetime(&proj.last_activity_at);

                                                view! {
                                                    <button
                                                        type="button"
                                                        class="w-full text-left p-3 flex-col gap-1"
                                                        style=if is_sel {
                                                            "border-radius: var(--radius-md); background: color-mix(in srgb, var(--accent-primary) 12%, var(--bg-tertiary)); border: 1px solid var(--accent-primary); cursor: pointer; font-family: inherit;"
                                                        } else {
                                                            "border-radius: var(--radius-md); background: var(--bg-tertiary); border: 1px solid var(--border-color); cursor: pointer; font-family: inherit;"
                                                        }
                                                        on:click=move |_| on_select_project.run(pid.clone())
                                                    >
                                                        <div class="flex items-center justify-between gap-2">
                                                            <div class="flex items-center gap-2 min-w-0">
                                                                <span
                                                                    style=format!("width: 10px; height: 10px; border-radius: 50%; background: {color}; flex-shrink: 0;")
                                                                />
                                                                <strong class="text-sm truncate" style="color: var(--text-primary);">
                                                                    {proj.name}
                                                                </strong>
                                                            </div>
                                                            {(proj.needs_review_count > 0).then(|| view! {
                                                                <span class="badge badge-warning flex-shrink-0" style="font-size: 0.68rem;">
                                                                    {i18n.tf("projects.needsReviewShort", &[("count", &proj.needs_review_count.to_string())])}
                                                                </span>
                                                            })}
                                                        </div>

                                                        <div class="flex items-center gap-2 flex-wrap mt-1">
                                                            {(proj.status != ProjectStatus::Active).then(|| view! {
                                                                <span class=st_cls style="font-size: 0.68rem;">{st_lbl}</span>
                                                            })}
                                                            <span class="text-xs text-muted">
                                                                {i18n.tf("projects.cardCounts", &[
                                                                    ("subtasks", &proj.subtask_count.to_string()),
                                                                    ("emails", &proj.email_count.to_string()),
                                                                ])}
                                                            </span>
                                                            {(proj.overdue_subtask_count > 0).then(|| view! {
                                                                <span class="badge badge-error" style="font-size: 0.68rem;">
                                                                    {i18n.tf("projects.overdueCount", &[("count", &proj.overdue_subtask_count.to_string())])}
                                                                </span>
                                                            })}
                                                        </div>

                                                        <span class="text-xs text-muted truncate" style="font-size: 0.7rem;">
                                                            {act_ts}
                                                        </span>
                                                    </button>
                                                }
                                            }).collect_view()}
                                        </div>
                                    }.into_any()
                                }}
                            </div>

                            // Draggable Resize Handle
                            <div
                                class=move || if dragging_split.get() {
                                    "projects-resize-divider dragging"
                                } else {
                                    "projects-resize-divider"
                                }
                                title=move || i18n.t("projects.resizePaneHint")
                                on:mousedown=move |ev: web_sys::MouseEvent| {
                                    ev.prevent_default();
                                    drag_start_x.set(ev.client_x() as f64);
                                    drag_start_w.set(left_pane_width.get_untracked());
                                    dragging_split.set(true);
                                }
                                on:dblclick=move |_| {
                                    left_pane_width.set(DEFAULT_PROJECTS_LEFT_WIDTH);
                                    write_ui_pref(
                                        PROJECTS_SPLIT_WIDTH_KEY,
                                        &format!("{DEFAULT_PROJECTS_LEFT_WIDTH:.0}"),
                                    );
                                }
                            />

                            // Right Split-Pane: Project Detail
                            <div class="projects-right-pane">
                                <ProjectDetailPanel
                                    project_id=selected_project_id
                                    all_projects=projects
                                    reload_seq=reload_seq
                                    on_mutated=on_mutated
                                    on_deleted=on_project_deleted
                                    on_select_project=on_select_project
                                />
                            </div>
                        </div>
                    }.into_any()
                }
            }}

            // Discover from Mail Modal
            <Show when=move || discover_modal_open.get()>
                <div class="modal-backdrop-resp" on:click=move |_| discover_modal_open.set(false)>
                    <div
                        class="modal-panel-resp glass-panel"
                        style="width: 580px; max-width: 95vw;"
                        on:click=move |ev| ev.stop_propagation()
                    >
                        <div class="modal-header-resp">
                            <h3 class="m-0 flex items-center gap-2">
                                <Icon kind=IconKind::Sparkles size=17 style="color: var(--accent-primary);" />
                                {tr!(i18n, "projects.discoverModalTitle")}
                            </h3>
                            <button type="button" class="btn btn-ghost btn-sm" on:click=move |_| discover_modal_open.set(false)>
                                <Icon kind=IconKind::X size=16 />
                            </button>
                        </div>

                        <div class="modal-body-resp flex-col gap-4" style="padding: 1.25rem;">
                            <p class="text-xs text-secondary m-0" style="line-height: 1.55;">
                                {tr!(i18n, "projects.discoverModalDesc")}
                            </p>

                            <div class="flex-col gap-2">
                                <label class="text-xs font-semibold text-secondary">
                                    {tr!(i18n, "projects.discoverWindowLabel")}
                                </label>
                                <div class="pill-group" style="width: fit-content; flex-wrap: wrap;">
                                    <button
                                        type="button"
                                        class=move || if discover_days.get() == Some(30) { "pill-btn active" } else { "pill-btn" }
                                        on:click=move |_| discover_days.set(Some(30))
                                    >
                                        {tr!(i18n, "accounts.last30Days")}
                                    </button>
                                    <button
                                        type="button"
                                        class=move || if discover_days.get() == Some(60) { "pill-btn active" } else { "pill-btn" }
                                        on:click=move |_| discover_days.set(Some(60))
                                    >
                                        {tr!(i18n, "accounts.last60Days")}
                                    </button>
                                    <button
                                        type="button"
                                        class=move || if discover_days.get() == Some(90) { "pill-btn active" } else { "pill-btn" }
                                        on:click=move |_| discover_days.set(Some(90))
                                    >
                                        {tr!(i18n, "accounts.last90Days")}
                                    </button>
                                    <button
                                        type="button"
                                        class=move || if discover_days.get().is_none() { "pill-btn active" } else { "pill-btn" }
                                        on:click=move |_| discover_days.set(None)
                                    >
                                        {tr!(i18n, "projects.discoverAllMail")}
                                    </button>
                                </div>
                            </div>

                            // Live Email Coverage Breakdown
                            {move || {
                                let is_loading = preview_loading.get();
                                match discovery_preview.get() {
                                    None => view! {
                                        <div
                                            class="p-3 text-xs text-muted"
                                            style="border-radius: var(--radius-md); background: var(--bg-tertiary); border: 1px solid var(--border-color);"
                                        >
                                            {tr!(i18n, "projects.discoverPreviewLoading")}
                                        </div>
                                    }.into_any(),
                                    Some(prev) => {
                                        let inc_skipped = discover_include_skipped.get();
                                        let running_now = discovery_status.get().running;
                                        let opacity_style = if is_loading { "opacity: 0.65; transition: opacity 0.15s ease;" } else { "transition: opacity 0.15s ease;" };
                                        let pending_style = if prev.pending_analysis_emails > 0 { "color: var(--warning);" } else { "" };
                                        view! {
                                            <div
                                                class="p-3 flex-col gap-2"
                                                style=format!("border-radius: var(--radius-md); background: var(--bg-tertiary); border: 1px solid var(--border-color); {opacity_style}")
                                            >
                                                <div class="flex items-center justify-between gap-2 flex-wrap">
                                                    <span class="text-xs font-semibold" style="color: var(--text-primary);">
                                                        {tr!(i18n, "projects.discoverPreviewTitle")}
                                                    </span>
                                                    <span class="badge badge-muted text-xs">
                                                        {i18n.tf("projects.discoverPreviewTotal", &[
                                                            ("total", &prev.total_emails_in_window.to_string()),
                                                        ])}
                                                    </span>
                                                </div>

                                                <div
                                                    class="flex items-center justify-between gap-2 flex-wrap p-2 text-xs"
                                                    style="border-radius: var(--radius-sm); background: color-mix(in srgb, var(--accent-primary) 10%, var(--bg-secondary)); border: 1px solid color-mix(in srgb, var(--accent-primary) 28%, transparent);"
                                                >
                                                    <span class="font-semibold" style="color: var(--text-primary);">
                                                        {tr!(i18n, "projects.discoverPreviewReady")}
                                                    </span>
                                                    <span class="font-semibold" style="color: var(--accent-primary);">
                                                        {i18n.tf("projects.discoverPreviewReadyCount", &[
                                                            ("emails", &prev.eligible_emails.to_string()),
                                                            ("threads", &prev.eligible_threads.to_string()),
                                                        ])}
                                                    </span>
                                                </div>

                                                <div class="flex-col gap-1 text-xs" style="padding: 0 0.15rem;">
                                                    <div class="flex items-center justify-between gap-2">
                                                        <span class="text-secondary">{tr!(i18n, "projects.discoverPreviewLinked")}</span>
                                                        <span class="font-semibold">{prev.already_linked_emails}</span>
                                                    </div>
                                                    <div class="flex items-center justify-between gap-2">
                                                        <span class="text-secondary flex items-center gap-1">
                                                            {tr!(i18n, "projects.discoverPreviewSkipped")}
                                                            {(inc_skipped && prev.previously_skipped_emails > 0).then(|| view! {
                                                                <span class="badge badge-accent text-xs">{tr!(i18n, "projects.discoverIncludedBadge")}</span>
                                                            })}
                                                        </span>
                                                        <span class="font-semibold">{prev.previously_skipped_emails}</span>
                                                    </div>
                                                    <div class="flex items-center justify-between gap-2">
                                                        <span class="text-secondary">{tr!(i18n, "projects.discoverPreviewDismissed")}</span>
                                                        <span class="font-semibold">{prev.dismissed_or_archived_emails}</span>
                                                    </div>
                                                    <div class="flex items-center justify-between gap-2">
                                                        <span class="text-secondary">{tr!(i18n, "projects.discoverPreviewNoise")}</span>
                                                        <span class="font-semibold">{prev.excluded_noise_emails}</span>
                                                    </div>
                                                    <div class="flex items-center justify-between gap-2">
                                                        <span
                                                            class="text-secondary"
                                                            style=pending_style
                                                        >
                                                            {tr!(i18n, "projects.discoverPreviewPendingAi")}
                                                        </span>
                                                        <span
                                                            class="font-semibold"
                                                            style=pending_style
                                                        >
                                                            {prev.pending_analysis_emails}
                                                        </span>
                                                    </div>
                                                </div>

                                                {(prev.previously_skipped_emails > 0).then(|| view! {
                                                    <label
                                                        class="flex items-center gap-2 text-xs pt-2"
                                                        style="border-top: 1px solid var(--border-light); cursor: pointer; color: var(--text-secondary);"
                                                    >
                                                        <input
                                                            type="checkbox"
                                                            prop:checked=move || discover_include_skipped.get()
                                                            on:change=move |_| discover_include_skipped.update(|v| *v = !*v)
                                                        />
                                                        <span>
                                                            {i18n.tf("projects.discoverRecheckSkippedLabel", &[
                                                                ("count", &prev.previously_skipped_emails.to_string()),
                                                            ])}
                                                        </span>
                                                    </label>
                                                })}

                                                {(!running_now && prev.eligible_emails == 0).then(|| view! {
                                                    <div
                                                        class="p-2 text-xs"
                                                        style="border-radius: var(--radius-sm); background: color-mix(in srgb, var(--success) 12%, transparent); border: 1px solid color-mix(in srgb, var(--success) 30%, transparent); color: var(--text-primary);"
                                                    >
                                                        {if prev.total_emails_in_window > 0 {
                                                            i18n.tf("projects.discoverAllAccountedFor", &[
                                                                ("total", &prev.total_emails_in_window.to_string()),
                                                            ])
                                                        } else {
                                                            i18n.t("projects.discoverNoEmailsInWindow")
                                                        }}
                                                    </div>
                                                })}
                                            </div>
                                        }.into_any()
                                    }
                                }
                            }}

                            {move || {
                                let st = discovery_status.get();
                                if st.running {
                                    let (done_cnt, total_cnt) = if st.total_emails > 0 {
                                        (st.processed_emails, st.total_emails)
                                    } else {
                                        (st.processed_threads, st.total_threads)
                                    };
                                    let pct = (done_cnt * 100)
                                        .checked_div(total_cnt)
                                        .unwrap_or(0)
                                        .min(100);
                                    view! {
                                        <div class="p-3 flex-col gap-2" style="border-radius: var(--radius-md); background: var(--bg-tertiary); border: 1px solid var(--border-color);">
                                            <div class="flex items-center justify-between text-xs">
                                                <span class="font-semibold">{tr!(i18n, "projects.discoveryRunningTitle")}</span>
                                                <span class="text-muted">{format!("{pct}%")}</span>
                                            </div>
                                            <div style="height: 8px; border-radius: 999px; background: var(--bg-secondary); overflow: hidden;">
                                                <div style=format!("height: 100%; width: {pct}%; background: var(--accent-primary); transition: width 0.25s ease;") />
                                            </div>
                                            <div class="text-xs text-secondary">
                                                {i18n.tf("projects.discoveryProgressEmails", &[
                                                    ("processed", &st.processed_emails.to_string()),
                                                    ("total", &st.total_emails.to_string()),
                                                    ("projects", &st.discovered_projects.to_string()),
                                                    ("subtasks", &st.discovered_subtasks.to_string()),
                                                ])}
                                            </div>
                                        </div>
                                    }.into_any()
                                } else if let Some(err) = st.error {
                                    view! {
                                        <div class="alert alert-error text-xs">{err}</div>
                                    }.into_any()
                                } else if st.finished_at.is_some() {
                                    let has_staged = st.discovered_projects > 0
                                        || st.discovered_subtasks > 0
                                        || st.linked_emails > 0;
                                    view! {
                                        <div class="alert alert-success text-xs flex items-center justify-between gap-2 flex-wrap">
                                            <span>
                                                {if st.total_emails == 0 {
                                                    i18n.tf("projects.discoverAllAccountedFor", &[
                                                        ("total", &st.total_emails_in_window.to_string()),
                                                    ])
                                                } else {
                                                    i18n.tf("projects.discoveryCompleteEmailsSummary", &[
                                                        ("processed", &st.processed_emails.to_string()),
                                                        ("linked", &st.linked_emails.to_string()),
                                                        ("projects", &st.discovered_projects.to_string()),
                                                        ("subtasks", &st.discovered_subtasks.to_string()),
                                                        ("noProject", &st.no_project_emails.to_string()),
                                                    ])
                                                }}
                                            </span>
                                            {has_staged.then(|| view! {
                                                <button
                                                    type="button"
                                                    class="btn btn-primary btn-xs rounded-full"
                                                    on:click=move |_| {
                                                        discover_modal_open.set(false);
                                                        active_tab.set(ProjectsTab::Review);
                                                    }
                                                >
                                                    {tr!(i18n, "projects.openReviewQueueBtn")}
                                                </button>
                                            })}
                                        </div>
                                    }.into_any()
                                } else {
                                    view! { <span /> }.into_any()
                                }
                            }}

                            <div class="flex items-center justify-end gap-2 pt-2">
                                <button
                                    type="button"
                                    class="btn btn-ghost btn-sm rounded-full"
                                    on:click=move |_| discover_modal_open.set(false)
                                >
                                    {tr!(i18n, "common.close")}
                                </button>
                                <Show when=move || auth.can_write()>
                                    <button
                                        type="button"
                                        class="btn btn-primary btn-sm rounded-full"
                                        disabled=move || {
                                            discover_starting.get()
                                                || discovery_status.get().running
                                                || preview_loading.get()
                                                || discovery_preview.get().is_some_and(|p| p.eligible_emails == 0)
                                        }
                                        on:click=start_discovery
                                    >
                                        <Icon kind=IconKind::Sparkles size=14 />
                                        {move || if discovery_status.get().running || discover_starting.get() {
                                            i18n.t("projects.discoveringBtn")
                                        } else {
                                            i18n.t("projects.startDiscoveryBtn")
                                        }}
                                    </button>
                                </Show>
                            </div>
                        </div>
                    </div>
                </div>
            </Show>

            // + New Project Modal
            <Show when=move || new_modal_open.get()>
                <div class="modal-backdrop-resp" on:click=move |_| new_modal_open.set(false)>
                    <div
                        class="modal-panel-resp glass-panel"
                        style="width: 520px; max-width: 95vw;"
                        on:click=move |ev| ev.stop_propagation()
                    >
                        <div class="modal-header-resp">
                            <h3 class="m-0">{tr!(i18n, "projects.newProjectTitle")}</h3>
                            <button type="button" class="btn btn-ghost btn-sm" on:click=move |_| new_modal_open.set(false)>
                                <Icon kind=IconKind::X size=16 />
                            </button>
                        </div>

                        <form class="modal-body-resp flex-col gap-3" style="padding: 1.25rem;" on:submit=move |ev| on_create_project.run(ev)>
                            <div class="flex-col gap-1">
                                <label class="text-xs font-semibold text-secondary">
                                    {tr!(i18n, "projects.fieldName")}
                                </label>
                                <input
                                    type="text"
                                    class="form-input"
                                    required=true
                                    placeholder=move || i18n.t("projects.fieldNamePlaceholder")
                                    prop:value=move || np_name.get()
                                    on:input=move |ev| np_name.set(event_target_value(&ev))
                                />
                            </div>

                            <div class="flex-col gap-1">
                                <label class="text-xs font-semibold text-secondary">
                                    {tr!(i18n, "projects.fieldDescription")}
                                </label>
                                <input
                                    type="text"
                                    class="form-input"
                                    placeholder=move || i18n.t("projects.fieldDescriptionPlaceholder")
                                    prop:value=move || np_desc.get()
                                    on:input=move |ev| np_desc.set(event_target_value(&ev))
                                />
                            </div>

                            <div class="flex-col gap-1">
                                <label class="text-xs font-semibold text-secondary">
                                    {tr!(i18n, "projects.livingBriefTitle")}
                                </label>
                                <textarea
                                    class="form-input"
                                    rows="3"
                                    placeholder=move || i18n.t("projects.livingBriefPlaceholder")
                                    prop:value=move || np_brief.get()
                                    on:input=move |ev| np_brief.set(event_target_value(&ev))
                                />
                            </div>

                            <div class="flex-col gap-1">
                                <label class="text-xs font-semibold text-secondary">
                                    {tr!(i18n, "projects.fieldColor")}
                                </label>
                                <div class="flex items-center gap-2 flex-wrap">
                                    {PROJECT_COLOR_PRESETS.iter().map(|&hex| {
                                        let h = hex.to_string();
                                        let h_cmp = h.clone();
                                        view! {
                                            <button
                                                type="button"
                                                style=move || format!(
                                                    "width: 24px; height: 24px; border-radius: 999px; background: {hex}; border: {}; cursor: pointer;",
                                                    if np_color.get() == h_cmp { "2px solid var(--text-primary)" } else { "2px solid transparent" }
                                                )
                                                on:click=move |_| np_color.set(h.clone())
                                            />
                                        }
                                    }).collect_view()}
                                </div>
                            </div>

                            <div class="flex items-center justify-end gap-2 pt-2">
                                <button
                                    type="button"
                                    class="btn btn-ghost btn-sm rounded-full"
                                    on:click=move |_| new_modal_open.set(false)
                                >
                                    {tr!(i18n, "common.cancel")}
                                </button>
                                <button
                                    type="submit"
                                    class="btn btn-primary btn-sm rounded-full"
                                    disabled=move || np_saving.get() || np_name.get().trim().is_empty()
                                >
                                    <Icon kind=IconKind::Plus size=14 />
                                    {move || if np_saving.get() {
                                        i18n.t("common.saving")
                                    } else {
                                        i18n.t("projects.createProjectSubmit")
                                    }}
                                </button>
                            </div>
                        </form>
                    </div>
                </div>
            </Show>
        </div>
    }
}
