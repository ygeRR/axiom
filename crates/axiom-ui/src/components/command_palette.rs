use crate::api::{api_get, api_patch_json, api_post_empty, api_post_json};
use crate::components::compose_drawer::ComposeDrawer;
use crate::components::email_viewer::{ComposeLaunchPayload, EmailViewer};
use crate::context::{use_auth, use_preferences};
use crate::i18n::use_i18n;
use crate::icons::{Icon, IconKind};
use axiom_shared::{
    ActionItemDto, ActionKind, ActionStatus, ActionsListResponseDto, ComposeMode,
    CreateActionRequest, DailyPlanDto, EmailAccountDto, EmailListItemDto, EmailListResponseDto,
    GenerateDailyPlanRequest, Priority, SyncAccountResponse, UpdateActionRequest,
};
use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use leptos_router::hooks::use_navigate;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;

#[derive(Clone)]
enum PaletteAction {
    AddTask(String),
    PlanDay,
    SyncMail,
    ComposeEmail,
    Navigate(&'static str),
    OpenEmail(String),
    CompleteTask(String),
}

#[derive(Clone)]
struct PaletteEntry {
    section: String,
    icon: IconKind,
    label: String,
    sublabel: Option<String>,
    badge: Option<String>,
    action: PaletteAction,
}

#[component]
pub fn CommandPalette(open: RwSignal<bool>) -> impl IntoView {
    let i18n = use_i18n();
    let auth = use_auth();
    let prefs = use_preferences();
    let navigate = use_navigate();

    let query = RwSignal::new(String::new());
    let selected_idx = RwSignal::new(0usize);
    let email_results = RwSignal::new(Vec::<EmailListItemDto>::new());
    let action_results = RwSignal::new(Vec::<ActionItemDto>::new());
    let searching = RwSignal::new(false);
    let search_seq = RwSignal::new(0u64);

    let global_compose = RwSignal::new(Option::<ComposeLaunchPayload>::None);
    let global_preview_email = RwSignal::new(Option::<String>::None);
    let feedback_toast = RwSignal::new(Option::<(bool, String)>::None);
    let toast_seq = RwSignal::new(0u64);

    let show_feedback = move |ok: bool, msg: String| {
        let seq = toast_seq.get_untracked().wrapping_add(1);
        toast_seq.set(seq);
        feedback_toast.set(Some((ok, msg)));
        let dur = if ok { 3200 } else { 5200 };
        spawn_local(async move {
            TimeoutFuture::new(dur).await;
            if toast_seq.try_get_untracked() == Some(seq) {
                let _ = feedback_toast.try_set(None);
            }
        });
    };

    let scroll_selected_into_view = move || {
        spawn_local(async move {
            TimeoutFuture::new(0).await;
            if let Some(doc) = web_sys::window().and_then(|w| w.document()) {
                if let Ok(Some(el)) = doc.query_selector(".cmd-palette-row.selected") {
                    el.scroll_into_view_with_bool(false);
                }
            }
        });
    };

    // Global Ctrl+K / Cmd+K shortcut listener
    Effect::new(move |_| {
        let Some(win) = web_sys::window() else {
            return;
        };
        let key_cb = Closure::<dyn FnMut(web_sys::KeyboardEvent)>::new(
            move |ev: web_sys::KeyboardEvent| {
                let is_mod = ev.ctrl_key() || ev.meta_key();
                if is_mod && ev.key().eq_ignore_ascii_case("k") {
                    ev.prevent_default();
                    ev.stop_propagation();
                    open.update(|v| *v = !*v);
                    return;
                }
                if ev.key() == "Escape" {
                    if open.get_untracked() {
                        ev.prevent_default();
                        ev.stop_propagation();
                        open.set(false);
                    } else if global_preview_email.get_untracked().is_some()
                        && global_compose.get_untracked().is_none()
                    {
                        ev.prevent_default();
                        ev.stop_propagation();
                        global_preview_email.set(None);
                    }
                }
            },
        );
        let _ = win.add_event_listener_with_callback("keydown", key_cb.as_ref().unchecked_ref());
        let key_fn = key_cb.into_js_value();
        on_cleanup(move || {
            if let Some(w) = web_sys::window() {
                let _ = w.remove_event_listener_with_callback("keydown", key_fn.unchecked_ref());
            }
        });
    });

    // Reset & focus search input when opened
    Effect::new(move |_| {
        if open.get() {
            query.set(String::new());
            selected_idx.set(0);
            email_results.set(Vec::new());
            action_results.set(Vec::new());
            searching.set(false);
            spawn_local(async move {
                TimeoutFuture::new(25).await;
                if let Some(doc) = web_sys::window().and_then(|w| w.document()) {
                    if let Ok(Some(el)) = doc.query_selector("#axiom-cmd-palette-input") {
                        if let Ok(he) = el.dyn_into::<web_sys::HtmlElement>() {
                            let _ = he.focus();
                        }
                    }
                }
            });
        }
    });

    // Debounced live search across emails & open tasks when query >= 2 chars
    Effect::new(move |_| {
        let q = query.get();
        selected_idx.set(0);
        let trimmed = q.trim().to_string();
        let seq = search_seq.get_untracked().wrapping_add(1);
        search_seq.set(seq);

        if trimmed.chars().count() < 2 {
            email_results.set(Vec::new());
            action_results.set(Vec::new());
            searching.set(false);
            return;
        }

        searching.set(true);
        spawn_local(async move {
            TimeoutFuture::new(200).await;
            if search_seq.try_get_untracked() != Some(seq) {
                return;
            }
            let enc = js_sys::encode_uri_component(&trimmed);
            let em_url = format!("/emails?limit=5&search={enc}");
            let act_url = format!("/actions?status=todo&limit=4&search={enc}");

            if let Ok(em_res) = api_get::<EmailListResponseDto>(&em_url).await {
                if search_seq.try_get_untracked() == Some(seq)
                    && email_results.try_get_untracked().is_some()
                {
                    email_results.set(em_res.emails);
                }
            }
            if let Ok(act_res) = api_get::<ActionsListResponseDto>(&act_url).await {
                if search_seq.try_get_untracked() == Some(seq)
                    && action_results.try_get_untracked().is_some()
                {
                    action_results.set(act_res.actions);
                }
            }
            if search_seq.try_get_untracked() == Some(seq)
                && searching.try_get_untracked().is_some()
            {
                searching.set(false);
            }
        });
    });

    let build_entries = move || -> Vec<PaletteEntry> {
        let q = query.get();
        let q_trim = q.trim();
        let q_lower = q_trim.to_ascii_lowercase();
        let can_write = auth.can_write();
        let mut out = Vec::new();

        let sec_quick = i18n.t("cmdPalette.sectionActions");
        let sec_nav = i18n.t("cmdPalette.sectionNav");
        let sec_emails = i18n.t("cmdPalette.sectionEmails");
        let sec_tasks = i18n.t("cmdPalette.sectionTasks");

        if can_write && !q_trim.is_empty() {
            out.push(PaletteEntry {
                section: sec_quick.clone(),
                icon: IconKind::Plus,
                label: i18n.tf("cmdPalette.quickAddTask", &[("title", q_trim)]),
                sublabel: Some(prefs.local_today_ymd()),
                badge: Some("Enter".to_string()),
                action: PaletteAction::AddTask(q_trim.to_string()),
            });
        }

        if can_write {
            let quick_cmds = [
                (
                    IconKind::Sparkles,
                    i18n.t("myDay.planMyDayBtn"),
                    Some(i18n.t("cmdPalette.planDesc")),
                    PaletteAction::PlanDay,
                ),
                (
                    IconKind::RefreshCw,
                    i18n.t("myDay.syncMail"),
                    Some(i18n.t("cmdPalette.syncDesc")),
                    PaletteAction::SyncMail,
                ),
                (
                    IconKind::PenSquare,
                    i18n.t("inbox.compose"),
                    Some(i18n.t("cmdPalette.composeDesc")),
                    PaletteAction::ComposeEmail,
                ),
            ];
            for (icon, lbl, sub, act) in quick_cmds {
                if q_lower.is_empty() || lbl.to_ascii_lowercase().contains(&q_lower) {
                    out.push(PaletteEntry {
                        section: sec_quick.clone(),
                        icon,
                        label: lbl,
                        sublabel: sub,
                        badge: None,
                        action: act,
                    });
                }
            }
        }

        let nav_targets: &[(IconKind, String, &'static str)] = &[
            (
                IconKind::Calendar,
                format!("{} — {}", i18n.t("nav.myDay"), i18n.t("myDay.tabAgenda")),
                "/dashboard",
            ),
            (
                IconKind::CheckSquare,
                format!("{} — {}", i18n.t("nav.myDay"), i18n.t("myDay.tabAllTasks")),
                "/dashboard?view=tasks",
            ),
            (IconKind::Inbox, i18n.t("nav.inbox"), "/inbox"),
            (IconKind::Folder, i18n.t("nav.projects"), "/projects"),
            (IconKind::MessageSquare, i18n.t("nav.chat"), "/chat"),
            (
                IconKind::Mail,
                format!("{} → {}", i18n.t("nav.settings"), i18n.t("settings.tabMailboxes")),
                "/settings?tab=mailboxes",
            ),
            (
                IconKind::Cpu,
                format!("{} → {}", i18n.t("nav.settings"), i18n.t("settings.tabAiModels")),
                "/settings?tab=ai",
            ),
            (
                IconKind::Bell,
                format!("{} → {}", i18n.t("nav.settings"), i18n.t("settings.tabNotifications")),
                "/settings?tab=notifications",
            ),
        ];

        for (icon, lbl, path) in nav_targets {
            if q_lower.is_empty()
                || lbl.to_ascii_lowercase().contains(&q_lower)
                || path.to_ascii_lowercase().contains(&q_lower)
            {
                out.push(PaletteEntry {
                    section: sec_nav.clone(),
                    icon: *icon,
                    label: lbl.clone(),
                    sublabel: None,
                    badge: Some("→".to_string()),
                    action: PaletteAction::Navigate(path),
                });
            }
        }

        for em in email_results.get() {
            let sender = if em.from_name.trim().is_empty() {
                em.from_address
            } else {
                em.from_name
            };
            let subj = if em.subject.trim().is_empty() {
                i18n.t("inbox.noSubject")
            } else {
                em.subject
            };
            out.push(PaletteEntry {
                section: sec_emails.clone(),
                icon: IconKind::Mail,
                label: subj,
                sublabel: Some(sender),
                badge: None,
                action: PaletteAction::OpenEmail(em.id),
            });
        }

        for act in action_results.get() {
            out.push(PaletteEntry {
                section: sec_tasks.clone(),
                icon: IconKind::CheckSquare,
                label: act.title,
                sublabel: act.deadline_at,
                badge: if can_write {
                    Some(format!("✓ {}", i18n.t("actions.done")))
                } else {
                    None
                },
                action: if can_write {
                    PaletteAction::CompleteTask(act.id)
                } else {
                    PaletteAction::Navigate("/dashboard?view=tasks")
                },
            });
        }

        out
    };

    let execute_action = Callback::new(move |act: PaletteAction| {
        open.set(false);
        match act {
            PaletteAction::AddTask(title) => {
                let req = CreateActionRequest {
                    title,
                    details: None,
                    kind: Some(ActionKind::Inbound),
                    priority: Some(Priority::Medium),
                    deadline_at: Some(prefs.local_today_ymd()),
                    account_id: None,
                    email_id: None,
                };
                spawn_local(async move {
                    match api_post_json::<ActionItemDto, _>("/actions", &req).await {
                        Ok(_) => show_feedback(true, i18n.t("inbox.addedToAgenda")),
                        Err(e) => show_feedback(false, e),
                    }
                });
            }
            PaletteAction::PlanDay => {
                navigate("/dashboard", Default::default());
                spawn_local(async move {
                    let req = GenerateDailyPlanRequest {
                        force_regenerate: true,
                        send_notification: false,
                    };
                    match api_post_json::<DailyPlanDto, _>("/my-day/plan", &req).await {
                        Ok(_) => show_feedback(true, i18n.t("myDay.planReadyBanner")),
                        Err(e) => show_feedback(false, e),
                    }
                });
            }
            PaletteAction::SyncMail => {
                spawn_local(async move {
                    let mut synced = 0u32;
                    let mut errors: Vec<String> = Vec::new();
                    match api_get::<Vec<EmailAccountDto>>("/accounts").await {
                        Ok(accts) => {
                            for a in accts.into_iter().filter(|a| a.is_enabled) {
                                match api_post_empty::<SyncAccountResponse>(&format!(
                                    "/accounts/{}/sync",
                                    a.id
                                ))
                                .await
                                {
                                    Ok(r) => synced += r.synced_count,
                                    Err(e) => errors.push(format!("{}: {e}", a.display_name)),
                                }
                            }
                            if errors.is_empty() {
                                show_feedback(
                                    true,
                                    i18n.tf("myDay.syncedBanner", &[("count", &synced.to_string())]),
                                );
                            } else {
                                show_feedback(false, errors.join(" · "));
                            }
                        }
                        Err(e) => show_feedback(false, e),
                    }
                });
            }
            PaletteAction::ComposeEmail => {
                global_compose.set(Some(ComposeLaunchPayload {
                    mode: ComposeMode::Send,
                    email_id: None,
                    account_id: None,
                    to: String::new(),
                    cc: String::new(),
                    subject: String::new(),
                    body_markdown: String::new(),
                }));
            }
            PaletteAction::Navigate(path) => {
                navigate(path, Default::default());
            }
            PaletteAction::OpenEmail(eid) => {
                global_preview_email.set(Some(eid));
            }
            PaletteAction::CompleteTask(aid) => {
                spawn_local(async move {
                    match api_patch_json::<ActionItemDto, _>(
                        &format!("/actions/{aid}"),
                        &UpdateActionRequest {
                            status: Some(ActionStatus::Done),
                            ..Default::default()
                        },
                    )
                    .await
                    {
                        Ok(_) => show_feedback(true, i18n.t("cmdPalette.taskCompletedToast")),
                        Err(e) => show_feedback(false, e),
                    }
                });
            }
        }
    });

    let on_input_keydown = move |ev: web_sys::KeyboardEvent| {
        let entries = build_entries();
        if entries.is_empty() {
            return;
        }
        match ev.key().as_str() {
            "ArrowDown" => {
                ev.prevent_default();
                let next = (selected_idx.get_untracked() + 1) % entries.len();
                selected_idx.set(next);
                scroll_selected_into_view();
            }
            "ArrowUp" => {
                ev.prevent_default();
                let cur = selected_idx.get_untracked();
                let prev = if cur == 0 { entries.len() - 1 } else { cur - 1 };
                selected_idx.set(prev);
                scroll_selected_into_view();
            }
            "Enter" => {
                ev.prevent_default();
                let idx = selected_idx.get_untracked().min(entries.len() - 1);
                execute_action.run(entries[idx].action.clone());
            }
            _ => {}
        }
    };

    view! {
        <>
            <Show when=move || open.get()>
                <div
                    class="cmd-palette-backdrop"
                    on:click=move |_| open.set(false)
                >
                    <div
                        class="cmd-palette-panel glass-panel animate-fade-in"
                        role="dialog"
                        aria-modal="true"
                        aria-label=move || i18n.t("cmdPalette.triggerLabel")
                        on:click=move |ev| ev.stop_propagation()
                    >
                        <div class="cmd-palette-input-row">
                            <Icon kind=IconKind::Search size=17 style="color: var(--accent-primary); flex-shrink: 0;" />
                            <input
                                id="axiom-cmd-palette-input"
                                type="text"
                                role="combobox"
                                aria-expanded="true"
                                aria-controls="axiom-cmd-palette-listbox"
                                aria-autocomplete="list"
                                aria-activedescendant=move || format!("axiom-cmd-opt-{}", selected_idx.get())
                                class="cmd-palette-input"
                                placeholder=move || i18n.t("cmdPalette.placeholder")
                                prop:value=move || query.get()
                                on:input=move |ev| query.set(event_target_value(&ev))
                                on:keydown=on_input_keydown
                            />
                            <Show when=move || searching.get()>
                                <span class="text-xs text-muted">{tr!(i18n, "common.loading")}</span>
                            </Show>
                            <kbd class="cmd-palette-kbd">{"Esc"}</kbd>
                        </div>

                        <div id="axiom-cmd-palette-listbox" class="cmd-palette-list" role="listbox">
                            {move || {
                                let entries = build_entries();
                                if entries.is_empty() {
                                    return view! {
                                        <div class="p-6 text-center text-sm text-muted">
                                            {tr!(i18n, "cmdPalette.noResults")}
                                        </div>
                                    }
                                        .into_any();
                                }

                                let cur_sel = selected_idx.get().min(entries.len().saturating_sub(1));
                                let mut last_sec = String::new();
                                let mut nodes = Vec::new();

                                for (idx, item) in entries.into_iter().enumerate() {
                                    if item.section != last_sec {
                                        last_sec = item.section.clone();
                                        nodes.push(
                                            view! {
                                                <div class="cmd-palette-section">{item.section}</div>
                                            }
                                                .into_any(),
                                        );
                                    }
                                    let is_active = idx == cur_sel;
                                    let act = item.action;
                                    nodes.push(
                                        view! {
                                            <button
                                                id=format!("axiom-cmd-opt-{idx}")
                                                type="button"
                                                role="option"
                                                aria-selected=if is_active { "true" } else { "false" }
                                                class=if is_active {
                                                    "cmd-palette-row selected"
                                                } else {
                                                    "cmd-palette-row"
                                                }
                                                on:mouseenter=move |_| selected_idx.set(idx)
                                                on:click=move |_| execute_action.run(act.clone())
                                            >
                                                <div class="flex items-center gap-2 min-w-0" style="flex: 1;">
                                                    <Icon kind=item.icon size=15 style="color: var(--accent-primary); flex-shrink: 0;" />
                                                    <span class="text-sm font-medium truncate">{item.label}</span>
                                                    {item.sublabel.map(|sub| view! {
                                                        <span class="text-xs text-muted truncate">{"· "}{sub}</span>
                                                    })}
                                                </div>
                                                {item.badge.map(|b| view! {
                                                    <span class="badge badge-muted text-xs" style="flex-shrink: 0;">{b}</span>
                                                })}
                                            </button>
                                        }
                                            .into_any(),
                                    );
                                }

                                nodes.collect_view().into_any()
                            }}
                        </div>
                    </div>
                </div>
            </Show>

            // Global Email Preview Modal (opened from Ctrl+K search results on any page)
            <Show when=move || global_preview_email.get().is_some()>
                <div class="modal-backdrop-resp" on:click=move |_| global_preview_email.set(None)>
                    <div
                        class="modal-panel-resp glass-panel"
                        role="dialog"
                        aria-modal="true"
                        style="width: 920px; max-width: 96vw; height: 86vh;"
                        on:click=move |ev| ev.stop_propagation()
                    >
                        <div class="modal-header-resp">
                            <h3 class="m-0">{tr!(i18n, "actions.viewEmail")}</h3>
                            <button
                                type="button"
                                class="btn btn-ghost btn-sm"
                                aria-label=move || i18n.t("common.close")
                                on:click=move |_| global_preview_email.set(None)
                            >
                                <Icon kind=IconKind::X size=16 />
                            </button>
                        </div>
                        <div class="modal-body-resp" style="padding: 1rem;">
                            <EmailViewer
                                selected_email_id=global_preview_email
                                on_mutated=Callback::new(move |_| {})
                                on_open_compose=Callback::new(move |payload| global_compose.set(Some(payload)))
                            />
                        </div>
                    </div>
                </div>
            </Show>

            <ComposeDrawer launch=global_compose />

            <Show when=move || feedback_toast.get().is_some()>
                {move || feedback_toast.get().map(|(ok, msg)| view! {
                    <div
                        class="glass-panel px-4 py-2 text-xs font-semibold animate-fade-in"
                        role=if ok { "status" } else { "alert" }
                        style=if ok {
                            "position: fixed; bottom: 1.25rem; left: 50%; transform: translateX(-50%); z-index: 10030; border-left: 3px solid var(--accent-primary); box-shadow: var(--shadow-lg);"
                        } else {
                            "position: fixed; bottom: 1.25rem; left: 50%; transform: translateX(-50%); z-index: 10030; border-left: 3px solid var(--error); color: var(--error); box-shadow: var(--shadow-lg);"
                        }
                    >
                        {msg}
                    </div>
                })}
            </Show>
        </>
    }
}
