#[macro_use]
mod i18n;
mod api;
mod chat_ctx;
mod components;
mod context;
mod icons;
mod pages;

use api::api_get;
use axiom_shared::UserSettingsDto;
use components::ai_queue_modal::AiQueueModal;
use components::command_palette::CommandPalette;
use components::floating_chat::FloatingChatWidget;
use components::onboarding_wizard::OnboardingWizard;
use components::shell::{ChangePasswordModal, ShutdownConfirmModal, Sidebar};
use components::undo_send_toast::UndoSendToast;
use context::{
    provide_app_preferences, provide_auth_context, provide_chat_context, provide_undo_send_context,
    provide_ws_context, use_auth, use_preferences,
};
use gloo_timers::future::TimeoutFuture;
use i18n::{provide_i18n_context, use_i18n};
use icons::{Icon, IconKind};
use leptos::prelude::*;
use leptos_router::components::{Redirect, Route, Router, Routes, A};
use leptos_router::hooks::use_location;
use leptos_router::path;
use pages::chat::ChatPage;
use pages::dashboard::DashboardPage;
use pages::inbox::InboxPage;
use pages::login::LoginPage;
use pages::projects::ProjectsPage;
use pages::settings::SettingsPage;
use wasm_bindgen::JsValue;
use wasm_bindgen_futures::spawn_local;

#[derive(Clone, Debug)]
struct LiveEmailToastData {
    from: String,
    subject: String,
    summary: String,
    priority: String,
}

fn trigger_browser_notification(title: &str, body: &str) {
    let Some(win) = web_sys::window() else {
        return;
    };
    let Ok(notif_ctor) = js_sys::Reflect::get(&win, &JsValue::from_str("Notification")) else {
        return;
    };
    if notif_ctor.is_undefined() || notif_ctor.is_null() {
        return;
    }
    let perm = js_sys::Reflect::get(&notif_ctor, &JsValue::from_str("permission"))
        .ok()
        .and_then(|v| v.as_string())
        .unwrap_or_default();
    if perm != "granted" {
        return;
    }
    let Some(ctor_fn) = wasm_bindgen::JsCast::dyn_ref::<js_sys::Function>(&notif_ctor) else {
        return;
    };
    let opts = js_sys::Object::new();
    let _ = js_sys::Reflect::set(&opts, &JsValue::from_str("body"), &JsValue::from_str(body));
    let args = js_sys::Array::new();
    args.push(&JsValue::from_str(title));
    args.push(&opts.into());
    let _ = js_sys::Reflect::construct(ctor_fn, &args);
}

#[component]
fn AuthenticatedShell() -> impl IntoView {
    let auth = use_auth();
    let prefs = use_preferences();
    let i18n = use_i18n();
    let ws = provide_ws_context();
    let _undo = provide_undo_send_context();
    let _chat = provide_chat_context();

    let live_toast = RwSignal::new(Option::<LiveEmailToastData>::None);
    let toast_seq = RwSignal::new(0u64);

    Effect::new(move |_| {
        if let Some(cur_user) = auth.user.get() {
            let expected_uid = cur_user.id;
            spawn_local(async move {
                if let Ok(dto) = api_get::<UserSettingsDto>("/settings").await {
                    if auth
                        .user
                        .try_get_untracked()
                        .flatten()
                        .map(|u| u.id == expected_uid)
                        .unwrap_or(false)
                    {
                        prefs.sync_from_server(&dto, &i18n);
                    }
                }
            });
        }
    });

    // Listen for live incoming email notifications over WebSocket
    Effect::new(move |_| {
        if let Some(ev) = ws.last_event.get() {
            if ev.event == "notification:email" {
                let from = ev
                    .payload
                    .get("from")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let subject = ev
                    .payload
                    .get("subject")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let summary = ev
                    .payload
                    .get("summary")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let priority = ev
                    .payload
                    .get("priority")
                    .and_then(|v| v.as_str())
                    .unwrap_or("medium")
                    .to_string();

                let notif_title = if subject.trim().is_empty() {
                    format!("New Email — {from}")
                } else {
                    subject.clone()
                };
                let notif_body = if summary.trim().is_empty() {
                    from.clone()
                } else {
                    format!("{from}: {summary}")
                };
                trigger_browser_notification(&notif_title, &notif_body);

                let seq = toast_seq.get_untracked().wrapping_add(1);
                toast_seq.set(seq);
                live_toast.set(Some(LiveEmailToastData {
                    from,
                    subject,
                    summary,
                    priority,
                }));

                spawn_local(async move {
                    TimeoutFuture::new(7500).await;
                    if toast_seq.try_get_untracked() == Some(seq) {
                        let _ = live_toast.try_set(None);
                    }
                });
            }
        }
    });

    let change_pw_open = RwSignal::new(false);
    let shutdown_open = RwSignal::new(false);
    let ai_queue_open = RwSignal::new(false);
    let cmd_palette_open = RwSignal::new(false);

    let location = use_location();
    let is_split_route = move || matches!(location.pathname.get().as_str(), "/inbox" | "/chat");
    let current_username = Signal::derive(move || {
        auth.user
            .get()
            .map(|u| u.username)
            .unwrap_or_default()
    });

    view! {
        {move || {
            if auth.loading.get() {
                view! {
                    <div class="h-screen w-full flex items-center justify-center bg-primary">
                        {tr!(i18n, "common.loading")}
                    </div>
                }
                    .into_any()
            } else if auth.user.get().is_none() {
                view! { <LoginPage /> }.into_any()
            } else {
                view! {
                    <>
                        <ChangePasswordModal is_open=change_pw_open username=current_username />
                        <ShutdownConfirmModal is_open=shutdown_open />
                        <AiQueueModal is_open=ai_queue_open />
                        <CommandPalette open=cmd_palette_open />
                        <Sidebar
                            change_pw_open=change_pw_open
                            ai_queue_open=ai_queue_open
                            cmd_palette_open=cmd_palette_open
                        />
                        <main
                            class="app-main"
                            style="flex: 1; padding: 1rem 1rem 1rem 0; height: 100vh; overflow: hidden; min-width: 0;"
                        >
                            <div
                                class="glass-panel h-full main-content-panel"
                                style=move || {
                                    if is_split_route() {
                                        "padding: 1.25rem; overflow-y: hidden; display: flex; flex-direction: column;"
                                    } else {
                                        "padding: 1.75rem 2rem; overflow-y: auto; display: block;"
                                    }
                                }
                            >
                                <Routes fallback=|| view! { <Redirect path="/dashboard" /> }>
                                    <Route path=path!("/") view=DashboardPage />
                                    <Route path=path!("/dashboard") view=DashboardPage />
                                    <Route path=path!("/inbox") view=InboxPage />
                                    <Route path=path!("/projects") view=ProjectsPage />
                                    <Route path=path!("/projects/:id") view=ProjectsPage />
                                    <Route path=path!("/actions") view=|| view! { <Redirect path="/dashboard?view=tasks" /> } />
                                    <Route path=path!("/chat") view=ChatPage />
                                    <Route path=path!("/accounts") view=|| view! { <Redirect path="/settings?tab=mailboxes" /> } />
                                    <Route path=path!("/providers") view=|| view! { <Redirect path="/settings?tab=ai" /> } />
                                    <Route path=path!("/settings") view=move || view! { <SettingsPage shutdown_open=shutdown_open /> } />
                                    <Route path=path!("/login") view=|| view! { <Redirect path="/dashboard" /> } />
                                </Routes>
                            </div>
                        </main>

                        // Live Incoming Email Desktop Toast
                        <Show when=move || live_toast.get().is_some()>
                            {move || live_toast.get().map(|t| {
                                let prio_cls = match t.priority.as_str() {
                                    "high" => "badge badge-error",
                                    "medium" => "badge badge-warning",
                                    _ => "badge badge-accent",
                                };
                                view! {
                                    <div
                                        class="glass-panel p-4 flex-col gap-2 animate-fade-in"
                                        style="position: fixed; top: 1.1rem; right: 1.25rem; z-index: 10030; width: 360px; max-width: calc(100vw - 2rem); border-left: 3px solid var(--accent-primary); box-shadow: var(--shadow-lg);"
                                    >
                                        <div class="flex items-center justify-between gap-2">
                                            <div class="flex items-center gap-2 min-w-0">
                                                <Icon kind=IconKind::Bell size=15 style="color: var(--accent-primary); flex-shrink: 0;" />
                                                <span class="text-xs font-semibold truncate">{t.from}</span>
                                                <span class=prio_cls>{t.priority}</span>
                                            </div>
                                            <button type="button" class="btn btn-ghost btn-xs" on:click=move |_| live_toast.set(None)>
                                                <Icon kind=IconKind::X size=14 />
                                            </button>
                                        </div>
                                        <strong class="text-sm" style="color: var(--text-primary); word-break: break-word;">
                                            {t.subject}
                                        </strong>
                                        <p class="text-xs text-secondary m-0" style="line-height: 1.4;">
                                            {t.summary}
                                        </p>
                                        <div class="flex justify-end">
                                            <A
                                                href="/inbox"
                                                on:click=move |_| live_toast.set(None)
                                                attr:class="btn btn-primary btn-sm rounded-full text-xs"
                                            >
                                                {tr!(i18n, "myDay.openInbox")}
                                            </A>
                                        </div>
                                    </div>
                                }
                            })}
                        </Show>

                        <OnboardingWizard />
                        <FloatingChatWidget />
                        <UndoSendToast />
                    </>
                }
                    .into_any()
            }
        }}
    }
}

#[component]
pub fn App() -> impl IntoView {
    let _i18n = provide_i18n_context();
    let _prefs = provide_app_preferences();
    let _auth = provide_auth_context();

    view! {
        <Router>
            <div
                class="flex bg-primary h-screen app-layout"
                style="overflow: hidden; position: relative; width: 100%;"
            >
                <AuthenticatedShell />
            </div>
        </Router>
    }
}

fn main() {
    std::panic::set_hook(Box::new(|info| {
        web_sys::console::error_1(&wasm_bindgen::JsValue::from_str(&format!(
            "AXIOM WASM PANIC: {info}"
        )));
    }));
    leptos::mount::mount_to_body(App);
}
