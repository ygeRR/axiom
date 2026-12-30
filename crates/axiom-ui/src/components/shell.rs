use crate::api::{api_get, api_post_empty, api_post_json};
use crate::context::{read_ui_pref, use_auth, use_preferences, use_ws, write_ui_pref};
use crate::i18n::use_i18n;
use crate::icons::{Icon, IconKind};
use axiom_shared::projects::ProjectReviewQueueDto;
use axiom_shared::{
    ChangePasswordRequest, LlmProviderDto, QueueStatusReport, ShutdownResponse, UpdateStatusDto,
};
use gloo_timers::future::TimeoutFuture;
use leptos::ev::SubmitEvent;
use leptos::prelude::*;
use leptos_router::components::A;
use leptos_router::hooks::use_location;
use serde_json::Value;
use wasm_bindgen_futures::spawn_local;

#[component]
pub fn ChangePasswordModal(
    is_open: RwSignal<bool>,
    #[prop(into)] username: Signal<String>,
) -> impl IntoView {
    let i18n = use_i18n();
    let old_password = RwSignal::new(String::new());
    let new_password = RwSignal::new(String::new());
    let error = RwSignal::new(String::new());
    let success = RwSignal::new(String::new());
    let loading = RwSignal::new(false);

    let reset_fields = move || {
        old_password.set(String::new());
        new_password.set(String::new());
        error.set(String::new());
        success.set(String::new());
        loading.set(false);
    };

    Effect::new(move |_| {
        let _ = is_open.get();
        reset_fields();
    });

    let close_modal = move |_| {
        reset_fields();
        is_open.set(false);
    };

    let on_submit = move |ev: SubmitEvent| {
        ev.prevent_default();
        if loading.get() {
            return;
        }
        loading.set(true);
        error.set(String::new());
        success.set(String::new());
        let old_p = old_password.get();
        let new_p = new_password.get();

        spawn_local(async move {
            let body = ChangePasswordRequest {
                old_password: old_p,
                new_password: new_p,
            };
            match api_post_json::<Value, _>("/auth/change-password", &body).await {
                Ok(_) => {
                    if success.try_get_untracked().is_some() {
                        success.set(i18n.t("shell.passwordUpdated"));
                    }
                    TimeoutFuture::new(1000).await;
                    if is_open.try_get_untracked().is_some() {
                        is_open.set(false);
                    }
                }
                Err(e) => {
                    if error.try_get_untracked().is_some() {
                        error.set(e);
                    }
                }
            }
            if loading.try_get_untracked().is_some() {
                loading.set(false);
            }
        });
    };

    crate::context::bind_escape_close(
        Signal::derive(move || is_open.get()),
        Callback::new(move |_| is_open.set(false)),
    );

    view! {
        <Show when=move || is_open.get()>
            <div class="modal-backdrop-resp" style="z-index: 9999;" on:click=move |_| is_open.set(false)>
                <div
                    class="modal-panel-resp glass-panel"
                    role="dialog"
                    aria-modal="true"
                    style="width: 390px;"
                    on:click=move |ev| ev.stop_propagation()
                >
                    <div class="modal-header-resp">
                        <h3 class="m-0 flex items-center gap-2">
                            <Icon kind=IconKind::Lock size=18 style="color: var(--accent-primary);" />
                            {tr!(i18n, "shell.changePassword")}
                        </h3>
                        <button
                            type="button"
                            class="btn btn-ghost"
                            aria-label=move || i18n.t("common.close")
                            on:click=close_modal
                        >
                            <Icon kind=IconKind::X size=18 />
                        </button>
                    </div>

                    <form on:submit=on_submit style="display: flex; flex-direction: column; flex: 1; min-height: 0;">
                        <div class="modal-body-resp flex-col gap-3">
                            <Show when=move || !error.get().is_empty()>
                                <div class="alert alert-error text-xs">{move || error.get()}</div>
                            </Show>
                            <Show when=move || !success.get().is_empty()>
                                <div class="alert alert-success text-xs">{move || success.get()}</div>
                            </Show>

                            <div>
                                <label class="input-label">{tr!(i18n, "login.username")}</label>
                                <input type="text" prop:value=move || username.get() disabled class="input-field" style="opacity: 0.7;" />
                            </div>
                            <div>
                                <label class="input-label">{tr!(i18n, "shell.currentPassword")}</label>
                                <input
                                    type="password"
                                    required
                                    prop:value=move || old_password.get()
                                    on:input=move |ev| old_password.set(event_target_value(&ev))
                                    class="input-field"
                                />
                            </div>
                            <div>
                                <label class="input-label">{tr!(i18n, "shell.newPassword")}</label>
                                <input
                                    type="password"
                                    required
                                    minlength="8"
                                    prop:value=move || new_password.get()
                                    on:input=move |ev| new_password.set(event_target_value(&ev))
                                    class="input-field"
                                />
                            </div>
                        </div>
                        <div class="modal-footer-resp">
                            <button type="button" on:click=close_modal class="btn btn-secondary text-xs rounded-full">
                                {tr!(i18n, "common.cancel")}
                            </button>
                            <button
                                type="submit"
                                disabled=move || { loading.get() || old_password.get().is_empty() || new_password.get().len() < 8 }
                                class="btn btn-primary text-xs rounded-full"
                            >
                                {move || if loading.get() { i18n.t("common.saving") } else { i18n.t("shell.updatePassword") }}
                            </button>
                        </div>
                    </form>
                </div>
            </div>
        </Show>
    }
}

#[component]
pub fn ShutdownConfirmModal(is_open: RwSignal<bool>) -> impl IntoView {
    let i18n = use_i18n();
    let loading = RwSignal::new(false);
    let stopped = RwSignal::new(false);
    let error = RwSignal::new(String::new());

    let confirm_shutdown = move |_| {
        if loading.get() {
            return;
        }
        loading.set(true);
        error.set(String::new());
        spawn_local(async move {
            match api_post_empty::<ShutdownResponse>("/system/shutdown").await {
                Ok(_) => {
                    if stopped.try_get_untracked().is_some() {
                        stopped.set(true);
                    }
                }
                Err(e) => {
                    if error.try_get_untracked().is_some() {
                        error.set(e);
                    }
                }
            }
            if loading.try_get_untracked().is_some() {
                loading.set(false);
            }
        });
    };

    crate::context::bind_escape_close(
        Signal::derive(move || is_open.get()),
        Callback::new(move |_| is_open.set(false)),
    );

    view! {
        <Show when=move || is_open.get()>
            <div class="modal-backdrop-resp" style="z-index: 9999;" on:click=move |_| is_open.set(false)>
                <div
                    class="modal-panel-resp glass-panel"
                    role="dialog"
                    aria-modal="true"
                    style="width: 440px; border-color: color-mix(in srgb, var(--error) 45%, var(--border-color));"
                    on:click=move |ev| ev.stop_propagation()
                >
                    <Show
                        when=move || stopped.get()
                        fallback=move || view! {
                            <>
                                <div class="modal-header-resp">
                                    <h3 class="m-0 flex items-center gap-2" style="color: var(--error);">
                                        <Icon kind=IconKind::Power size=19 style="color: var(--error);" />
                                        {tr!(i18n, "shell.shutdownConfirmTitle")}
                                    </h3>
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
                                    <p class="text-secondary text-sm m-0">
                                        {tr!(i18n, "shell.shutdownConfirmDesc")}
                                    </p>
                                    <Show when=move || !error.get().is_empty()>
                                        <div class="alert alert-error text-xs">{move || error.get()}</div>
                                    </Show>
                                </div>
                                <div class="modal-footer-resp">
                                    <button type="button" class="btn btn-secondary text-xs rounded-full" on:click=move |_| is_open.set(false)>
                                        {tr!(i18n, "common.cancel")}
                                    </button>
                                    <button
                                        type="button"
                                        class="btn btn-danger text-xs rounded-full"
                                        disabled=move || loading.get()
                                        on:click=confirm_shutdown
                                    >
                                        {move || if loading.get() { i18n.t("shell.stoppingServer") } else { i18n.t("shell.shutdownBtn") }}
                                    </button>
                                </div>
                            </>
                        }
                    >
                        <div class="modal-body-resp" style="text-align: center; padding: 1.75rem 1.5rem;">
                            <Icon kind=IconKind::CheckCircle size=36 style="color: var(--success); margin-bottom: 0.5rem;" />
                            <h3 class="m-0 mb-2">{tr!(i18n, "shell.serverStoppedTitle")}</h3>
                            <p class="text-secondary text-sm mb-4">{tr!(i18n, "shell.serverStoppedDesc")}</p>
                            <button type="button" class="btn btn-secondary text-xs rounded-full" on:click=move |_| is_open.set(false)>
                                {tr!(i18n, "common.close")}
                            </button>
                        </div>
                    </Show>
                </div>
            </div>
        </Show>
    }
}

#[component]
pub fn Sidebar(
    change_pw_open: RwSignal<bool>,
    ai_queue_open: RwSignal<bool>,
    cmd_palette_open: RwSignal<bool>,
) -> impl IntoView {
    let auth = use_auth();
    let prefs = use_preferences();
    let i18n = use_i18n();
    let ws = use_ws();
    let location = use_location();

    let collapsed = RwSignal::new(read_ui_pref("axiom_sidebar_collapsed").as_deref() == Some("true"));
    Effect::new(move |_| {
        write_ui_pref(
            "axiom_sidebar_collapsed",
            if collapsed.get() { "true" } else { "false" },
        );
    });
    let mobile_open = RwSignal::new(false);
    let queue_summary = RwSignal::new((0usize, 0usize));
    let project_review_count = RwSignal::new(0i64);
    let default_provider_summary = RwSignal::new(Option::<String>::None);
    let providers_loaded = RwSignal::new(false);

    // Auto-close mobile navigation drawer whenever the route changes
    Effect::new(move |_| {
        let _ = location.pathname.get();
        mobile_open.set(false);
    });

    let alive = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let alive_cleanup = alive.clone();
    on_cleanup(move || {
        alive_cleanup.store(false, std::sync::atomic::Ordering::SeqCst);
    });

    let fetch_default_provider = {
        let alive_ref = alive.clone();
        move || {
            let alive_inner = alive_ref.clone();
            spawn_local(async move {
                if let Ok(list) = api_get::<Vec<LlmProviderDto>>("/providers").await {
                    if alive_inner.load(std::sync::atomic::Ordering::SeqCst)
                        && default_provider_summary.try_get_untracked().is_some()
                    {
                        let chosen = list.iter().find(|p| p.is_default).or_else(|| list.first());
                        let summary = chosen.map(|p| format!("{} · {}", p.name, p.chat_model));
                        default_provider_summary.set(summary);
                        if providers_loaded.try_get_untracked().is_some() {
                            providers_loaded.set(true);
                        }
                    }
                }
            });
        }
    };

    Effect::new(move |_| {
        if let Some(env) = ws.last_event.get() {
            if env.event == "ai:queue" {
                if let Ok(r) = serde_json::from_value::<QueueStatusReport>(env.payload) {
                    if queue_summary.try_get_untracked().is_some() {
                        queue_summary.set((r.total_active, r.total_queued));
                    }
                }
            } else if env.event == "project:updated" {
                if let Some(cnt) = env.payload.get("needsReviewCount").and_then(|v| v.as_i64()) {
                    if project_review_count.try_get_untracked().is_some() {
                        project_review_count.set(cnt.max(0));
                    }
                } else {
                    spawn_local(async move {
                        if let Ok(q) =
                            api_get::<ProjectReviewQueueDto>("/projects/review-queue").await
                        {
                            if project_review_count.try_get_untracked().is_some() {
                                project_review_count.set(q.total_count.max(0));
                            }
                        }
                    });
                }
            }
        }
    });

    Effect::new({
        let fetch_provider = fetch_default_provider.clone();
        let update_checked_user = RwSignal::new(Option::<String>::None);
        move |_| {
            let _ = location.pathname.get();
            if let Some(u) = auth.user.get() {
                fetch_provider();
                let is_admin = u.role == axiom_shared::UserRole::Admin;
                let uid = u.id.clone();
                let should_check_update =
                    is_admin && update_checked_user.get_untracked().as_deref() != Some(uid.as_str());
                if should_check_update {
                    update_checked_user.set(Some(uid));
                    let upd_sig = prefs.update_available_tag;
                    spawn_local(async move {
                        if let Ok(st) = api_get::<UpdateStatusDto>("/system/update").await {
                            if upd_sig.try_get_untracked().is_some() {
                                upd_sig.set(if st.update_available {
                                    st.latest_tag
                                } else {
                                    None
                                });
                            }
                        }
                    });
                } else if !is_admin {
                    prefs.update_available_tag.set(None);
                }
                spawn_local(async move {
                    if let Ok(r) = api_get::<QueueStatusReport>("/ai/queue").await {
                        if queue_summary.try_get_untracked().is_some() {
                            queue_summary.set((r.total_active, r.total_queued));
                        }
                    }
                    if let Ok(q) =
                        api_get::<ProjectReviewQueueDto>("/projects/review-queue").await
                    {
                        if project_review_count.try_get_untracked().is_some() {
                            project_review_count.set(q.total_count.max(0));
                        }
                    }
                });
            } else {
                update_checked_user.set(None);
                prefs.update_available_tag.set(None);
                queue_summary.set((0, 0));
                project_review_count.set(0);
                default_provider_summary.set(None);
                providers_loaded.set(false);
            }
        }
    });

    // Lightweight periodic refresh of default provider label while on /providers so edits reflect immediately
    Effect::new(move |_| {
        let alive_loop = alive.clone();
        spawn_local(async move {
            while alive_loop.load(std::sync::atomic::Ordering::SeqCst) {
                TimeoutFuture::new(8000).await;
                if !alive_loop.load(std::sync::atomic::Ordering::SeqCst) {
                    break;
                }
                if auth.user.try_get_untracked().flatten().is_some() {
                    if let Ok(list) = api_get::<Vec<LlmProviderDto>>("/providers").await {
                        if alive_loop.load(std::sync::atomic::Ordering::SeqCst)
                            && default_provider_summary.try_get_untracked().is_some()
                        {
                            let chosen = list.iter().find(|p| p.is_default).or_else(|| list.first());
                            let summary = chosen.map(|p| format!("{} · {}", p.name, p.chat_model));
                            default_provider_summary.set(summary);
                            if providers_loaded.try_get_untracked().is_some() {
                                providers_loaded.set(true);
                            }
                        }
                    }
                }
            }
        });
    });

    let is_collapsed_rail = move || collapsed.get() && !mobile_open.get();

    let current_page_title = move || {
        let p = location.pathname.get();
        if p == "/" || p == "/dashboard" {
            i18n.t("nav.myDay")
        } else if p == "/inbox" {
            i18n.t("nav.inbox")
        } else if p == "/projects" || p.starts_with("/projects/") {
            i18n.t("nav.projects")
        } else if p == "/chat" {
            i18n.t("nav.chat")
        } else if p == "/settings" {
            i18n.t("nav.settings")
        } else {
            "Axiom".to_string()
        }
    };

    let close_mobile = move |_| mobile_open.set(false);

    view! {
        <>
            <header class="mobile-topbar">
                <div class="flex items-center gap-2" style="min-width: 0; flex: 1;">
                    <button
                        type="button"
                        class="btn btn-ghost"
                        aria-label=tr!(i18n, "shell.toggleNavMenu")
                        style="width: 40px; height: 40px; padding: 0; border-radius: var(--radius-md); border: 1px solid var(--border-color); background: var(--bg-tertiary); flex-shrink: 0;"
                        on:click=move |_| mobile_open.update(|v| *v = !*v)
                    >
                        <Icon kind=IconKind::Menu size=20 />
                    </button>
                    <div style="min-width: 0; display: flex; align-items: center; gap: 0.55rem;">
                        <img
                            src="/axiom-mark.png?v=2"
                            alt="Axiom"
                            style="width: 24px; height: 24px; border-radius: 6px; flex-shrink: 0; display: block;"
                        />
                        <div style="min-width: 0; display: flex; flex-direction: column; line-height: 1.2;">
                            <span
                                class="font-bold truncate"
                                style="font-size: 0.95rem; color: var(--text-primary);"
                            >
                                {current_page_title}
                            </span>
                            <span class="truncate font-mono" style="font-size: 0.66rem; color: var(--text-muted);">
                                {move || prefs.app_version.get()}
                            </span>
                        </div>
                    </div>
                </div>

                {move || {
                    let (a, q) = queue_summary.get();
                    let has_provider = !providers_loaded.get() || default_provider_summary.get().is_some();
                    let (short_lbl, dot_col) = if !has_provider {
                        (i18n.t("shell.aiOffline"), "var(--error)")
                    } else if q > 0 {
                        (i18n.tf("shell.aiQueuedShort", &[("queued", &q.to_string())]), "var(--warning)")
                    } else if a > 0 {
                        (i18n.tf("shell.aiActiveShort", &[("active", &a.to_string())]), "var(--accent-primary)")
                    } else {
                        (i18n.t("shell.aiReadyShort"), "var(--success)")
                    };
                    view! {
                        <button
                            type="button"
                            class="btn btn-secondary rounded-full"
                            title=tr!(i18n, "shell.aiQueueTitle")
                            style="padding: 5px 10px; font-size: 0.72rem; border: 1px solid var(--border-color); background: var(--bg-tertiary); flex-shrink: 0; gap: 6px;"
                            on:click=move |_| {
                                mobile_open.set(false);
                                ai_queue_open.set(true);
                            }
                        >
                            <span style=format!("width: 7px; height: 7px; border-radius: 50%; background: {dot_col}; box-shadow: 0 0 6px {dot_col}; flex-shrink: 0;") />
                            <span>{short_lbl}</span>
                        </button>
                    }
                }}
            </header>

            <Show when=move || mobile_open.get()>
                <div class="mobile-nav-backdrop" on:click=close_mobile></div>
            </Show>

            <aside class=move || {
                match (is_collapsed_rail(), mobile_open.get()) {
                    (true, true) => "glass-panel app-sidebar collapsed mobile-open",
                    (true, false) => "glass-panel app-sidebar collapsed",
                    (false, true) => "glass-panel app-sidebar mobile-open",
                    (false, false) => "glass-panel app-sidebar",
                }
            }>
                <div class="sidebar-brand flex items-center justify-between px-4 mb-4 w-full" style="gap: 0.5rem;">
                    <Show
                        when=move || !is_collapsed_rail()
                        fallback=move || view! {
                            <div style="flex: 1; display: flex; justify-content: center;">
                                <img
                                    src="/axiom-mark.png?v=2"
                                    alt="Axiom"
                                    style="width: 30px; height: 30px; border-radius: 7px; display: block;"
                                />
                            </div>
                        }
                    >
                        <div style="flex: 1; display: flex; flex-direction: column; align-items: center; gap: 0.25rem; min-width: 0;">
                            <div class="axiom-brand-logo" style="height: 44px;">
                                <img src="/axiom-logo-light.png?v=3" alt="Axiom" class="axiom-logo-light" />
                                <img src="/axiom-logo-dark.png?v=3" alt="Axiom" class="axiom-logo-dark" />
                            </div>
                            <span class="text-muted font-mono" style="font-size: 0.7rem; line-height: 1; letter-spacing: 0.01em;">
                                {move || prefs.app_version.get()}
                            </span>
                            <Show when=move || auth.is_admin() && prefs.update_available_tag.get().is_some()>
                                {move || {
                                    let tag = prefs.update_available_tag.get().unwrap_or_default();
                                    let label = i18n.tf("shell.updateAvailableBadge", &[("tag", &tag)]);
                                    view! {
                                        <A
                                            href="/settings?tab=maintenance"
                                            attr:class="badge badge-accent font-mono"
                                            attr:style="font-size: 0.66rem; padding: 2px 8px; text-decoration: none; margin-top: 2px; max-width: 100%; overflow: hidden; text-overflow: ellipsis; white-space: nowrap;"
                                        >
                                            {label}
                                        </A>
                                    }
                                }}
                            </Show>
                        </div>
                    </Show>
                    <button
                        type="button"
                        class="btn btn-ghost mobile-only-close"
                        aria-label="Close navigation menu"
                        style="width: 34px; height: 34px; padding: 0; border-radius: var(--radius-md); flex-shrink: 0;"
                        on:click=close_mobile
                    >
                        <Icon kind=IconKind::X size=18 />
                    </button>
                </div>

                <nav class="flex-col gap-1 px-4" style="flex: 1; min-height: 0; overflow-y: auto;">
                    {move || {
                        let cur_path = location.pathname.get();
                        let rail = is_collapsed_rail();
                        let rev_cnt = project_review_count.get();

                        let items = vec![
                            ("/dashboard", IconKind::Dashboard, i18n.t("nav.myDay")),
                            ("/inbox", IconKind::Inbox, i18n.t("nav.inbox")),
                            ("/projects", IconKind::Folder, i18n.t("nav.projects")),
                            ("/chat", IconKind::MessageSquare, i18n.t("nav.chat")),
                            ("/settings", IconKind::Settings, i18n.t("nav.settings")),
                        ];

                        items
                            .into_iter()
                            .map(|(path, icon, label)| {
                                let title_attr = label.clone();
                                let active = cur_path == path
                                    || (path == "/dashboard" && cur_path == "/")
                                    || (path == "/projects" && cur_path.starts_with("/projects/"));
                                let cls = if active { "nav-link active" } else { "nav-link" };
                                let badge_cnt = if path == "/projects" && rev_cnt > 0 {
                                    Some(rev_cnt)
                                } else {
                                    None
                                };

                                view! {
                                    <A
                                        href=path
                                        attr:title=title_attr
                                        attr:class=cls
                                        attr:style="position: relative;"
                                        on:click=move |_| mobile_open.set(false)
                                    >
                                        <Icon kind=icon size=18 />
                                        {if !rail {
                                            view! {
                                                <>
                                                    <span class="truncate" style="flex: 1;">{label}</span>
                                                    {badge_cnt.map(|n| view! {
                                                        <span class="badge badge-warning" style="font-size: 0.7rem; padding: 1px 6px;">
                                                            {n}
                                                        </span>
                                                    })}
                                                </>
                                            }.into_any()
                                        } else if let Some(n) = badge_cnt {
                                            view! {
                                                <span
                                                    style="position: absolute; top: 4px; right: 4px; min-width: 16px; height: 16px; border-radius: 999px; background: var(--warning); color: #111827; font-size: 0.65rem; font-weight: 700; display: inline-flex; align-items: center; justify-content: center; padding: 0 4px;"
                                                >
                                                    {n}
                                                </span>
                                            }.into_any()
                                        } else {
                                            view! { <span /> }.into_any()
                                        }}
                                    </A>
                                }
                            })
                            .collect_view()
                    }}
                </nav>

                <div
                    class=move || {
                        if is_collapsed_rail() {
                            "mt-auto flex-col gap-3 items-center"
                        } else {
                            "mt-auto flex-col gap-3"
                        }
                    }
                    style=move || {
                        if is_collapsed_rail() {
                            "padding: 0.75rem 0.5rem 0 0.5rem;"
                        } else {
                            "padding: 0.75rem 1.25rem 0 1.25rem;"
                        }
                    }
                >
                    <button
                        type="button"
                        class="sidebar-toggle-btn"
                        title=tr!(i18n, "cmdPalette.triggerHint")
                        on:click=move |_| {
                            mobile_open.set(false);
                            cmd_palette_open.set(true);
                        }
                    >
                        <Icon kind=IconKind::Search size=15 style="flex-shrink: 0;" />
                        <Show when=move || !is_collapsed_rail()>
                            <span class="truncate" style="flex: 1; text-align: left;">
                                {tr!(i18n, "cmdPalette.triggerLabel")}
                            </span>
                            <kbd
                                class="font-mono"
                                style="font-size: 0.68rem; padding: 1px 6px; border-radius: 5px; background: var(--bg-secondary); border: 1px solid var(--border-color); color: var(--text-muted);"
                            >
                                {"Ctrl+K"}
                            </kbd>
                        </Show>
                    </button>

                    <button
                        type="button"
                        class="sidebar-toggle-btn desktop-only-collapse"
                        title=tr!(i18n, "shell.toggleNavMenu")
                        on:click=move |_| collapsed.update(|v| *v = !*v)
                    >
                        <Icon kind=IconKind::Menu size=16 style="flex-shrink: 0;" />
                        <Show when=move || !is_collapsed_rail()>
                            <span class="truncate">{tr!(i18n, "shell.toggleNavMenu")}</span>
                        </Show>
                    </button>

                    {move || {
                        if let Some(u) = auth.user.get() {
                            let rail = is_collapsed_rail();
                            let role_label = i18n.display_role(u.role.as_str());
                            let badge_cls = if u.role.as_str() == "admin" {
                                "sidebar-role-badge is-admin"
                            } else {
                                "sidebar-role-badge"
                            };

                            view! {
                                <div class="sidebar-user-card">
                                    {if !rail {
                                        view! {
                                            <>
                                                <div class="flex items-center justify-between gap-2 mb-1 w-full">
                                                    <p
                                                        class="text-xs font-semibold m-0 truncate"
                                                        style="color: var(--text-primary);"
                                                    >
                                                        {tr!(i18n, "shell.userPrefix")}{" "}
                                                        <span style="color: var(--accent-primary);">{u.username.clone()}</span>
                                                    </p>
                                                    <span class=badge_cls>{role_label}</span>
                                                </div>
                                                <div class="flex items-center gap-3 mt-2 w-full justify-start">
                                                    <button
                                                        type="button"
                                                        class="text-xs flex items-center gap-1"
                                                        style="color: var(--accent-primary); background: transparent; border: none; cursor: pointer; padding: 0; font-family: inherit;"
                                                        on:click=move |_| {
                                                            mobile_open.set(false);
                                                            change_pw_open.set(true);
                                                        }
                                                    >
                                                        <span>{tr!(i18n, "shell.changePassShort")}</span>
                                                    </button>
                                                    <button
                                                        type="button"
                                                        class="text-xs"
                                                        style="color: var(--error); background: transparent; border: none; cursor: pointer; padding: 0; font-family: inherit;"
                                                        on:click=move |_| {
                                                            mobile_open.set(false);
                                                            auth.logout();
                                                        }
                                                    >
                                                        {tr!(i18n, "shell.logOut")}
                                                    </button>
                                                </div>
                                            </>
                                        }
                                            .into_any()
                                    } else {
                                        view! {
                                            <div class="flex-col items-center gap-3 w-full py-1">
                                                <button
                                                    type="button"
                                                    title=tr!(i18n, "shell.changePassword")
                                                    style="color: var(--accent-primary); background: transparent; border: none; cursor: pointer; padding: 0;"
                                                    on:click=move |_| {
                                                        mobile_open.set(false);
                                                        change_pw_open.set(true);
                                                    }
                                                >
                                                    <Icon kind=IconKind::Lock size=18 />
                                                </button>
                                                <button
                                                    type="button"
                                                    title=tr!(i18n, "shell.logOut")
                                                    style="color: var(--error); background: transparent; border: none; cursor: pointer; padding: 0;"
                                                    on:click=move |_| {
                                                        mobile_open.set(false);
                                                        auth.logout();
                                                    }
                                                >
                                                    <Icon kind=IconKind::Power size=18 />
                                                </button>
                                            </div>
                                        }
                                            .into_any()
                                    }}
                                </div>
                            }
                                .into_any()
                        } else {
                            view! { <span /> }.into_any()
                        }
                    }}

                    {move || {
                        let (a, q) = queue_summary.get();
                        let provider_opt = default_provider_summary.get();
                        let loaded = providers_loaded.get();
                        let has_provider = !loaded || provider_opt.is_some();

                        let (status_txt, dot_color) = if !has_provider {
                            (i18n.t("shell.aiStatusOffline"), "var(--error)")
                        } else if q > 0 {
                            (
                                i18n.tf(
                                    "shell.aiStatusBusy",
                                    &[("active", &a.to_string()), ("queued", &q.to_string())],
                                ),
                                "var(--warning)",
                            )
                        } else if a > 0 {
                            (
                                i18n.tf("shell.aiStatusWorking", &[("active", &a.to_string())]),
                                "var(--accent-primary)",
                            )
                        } else {
                            (i18n.t("shell.aiStatusAvailable"), "var(--success)")
                        };

                        let queue_heading = i18n.tf("shell.aiQueueLabel", &[("status", &status_txt)]);
                        let subtitle_txt = match provider_opt {
                            Some(summary) => summary,
                            None if loaded => i18n.t("shell.noAiProvider"),
                            None => i18n.t("common.loading"),
                        };

                        let rail = is_collapsed_rail();
                        let collapsed_tip = format!("{queue_heading} — {subtitle_txt}");

                        view! {
                            <button
                                type="button"
                                class="sidebar-queue-card"
                                title=tr!(i18n, "shell.aiQueueTooltip")
                                on:click=move |_| {
                                    mobile_open.set(false);
                                    ai_queue_open.set(true);
                                }
                            >
                                {if !rail {
                                    view! {
                                        <div class="w-full min-w-0">
                                            <div class="flex items-center gap-2 mb-1">
                                                <span
                                                    style=format!("width: 8px; height: 8px; border-radius: 50%; background: {dot_color}; box-shadow: 0 0 8px {dot_color}; flex-shrink: 0;")
                                                />
                                                <span
                                                    class="text-xs font-semibold truncate"
                                                    style="color: var(--text-primary);"
                                                >
                                                    {queue_heading}
                                                </span>
                                            </div>
                                            <p
                                                class="text-xs text-muted m-0 truncate"
                                                style="font-size: 0.78rem;"
                                            >
                                                {subtitle_txt}
                                            </p>
                                        </div>
                                    }
                                        .into_any()
                                } else {
                                    view! {
                                        <span
                                            title=collapsed_tip
                                            style=format!("width: 12px; height: 12px; border-radius: 50%; background: {dot_color}; box-shadow: 0 0 8px {dot_color}; display: inline-block;")
                                        />
                                    }
                                        .into_any()
                                }}
                            </button>
                        }
                    }}
                </div>
            </aside>
        </>
    }
}
