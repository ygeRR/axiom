use crate::api::api_post_json;
use crate::components::select::{CustomSelect, SelectOption};
use crate::context::{use_auth, use_preferences};
use crate::i18n::use_i18n;
use crate::icons::{Icon, IconKind};
use axiom_shared::{AuthResponse, LoginRequest, SetupRequest};
use leptos::ev::SubmitEvent;
use leptos::prelude::*;
use leptos_router::hooks::use_navigate;
use wasm_bindgen_futures::spawn_local;

#[component]
pub fn LoginPage() -> impl IntoView {
    let auth = use_auth();
    let prefs = use_preferences();
    let i18n = use_i18n();
    let navigate = use_navigate();

    let username = RwSignal::new(String::new());
    let display_name = RwSignal::new(String::new());
    let password = RwSignal::new(String::new());
    let confirm_password = RwSignal::new(String::new());
    let show_password = RwSignal::new(false);
    let error = RwSignal::new(String::new());
    let submitting = RwSignal::new(false);

    let on_submit = move |ev: SubmitEvent| {
        ev.prevent_default();
        if submitting.get() {
            return;
        }
        let u = username.get().trim().to_string();
        let p = password.get();
        if u.is_empty() || p.is_empty() {
            error.set(i18n.t("login.errMissingCredentials"));
            return;
        }

        let is_setup = auth.needs_setup.get();
        if is_setup && p != confirm_password.get() {
            error.set(i18n.t("login.passwordMismatch"));
            return;
        }

        submitting.set(true);
        error.set(String::new());
        let dname = display_name.get().trim().to_string();
        let nav = navigate.clone();

        spawn_local(async move {
            let res = if is_setup {
                let payload = SetupRequest {
                    username: u,
                    display_name: if dname.is_empty() { None } else { Some(dname) },
                    password: p,
                };
                api_post_json::<AuthResponse, _>("/auth/setup", &payload).await
            } else {
                let payload = LoginRequest {
                    username: u,
                    password: p,
                };
                api_post_json::<AuthResponse, _>("/auth/login", &payload).await
            };

            match res {
                Ok(resp) => {
                    if is_setup {
                        auth.complete_setup(resp);
                        prefs.show_onboarding_modal.set(true);
                    } else {
                        auth.set_logged_in(resp);
                    }
                    if let Some(loc) = web_sys::window().map(|w| w.location()) {
                        if loc.pathname().unwrap_or_default() == "/login" {
                            nav("/", Default::default());
                        }
                    }
                }
                Err(err) => {
                    error.set(if err.is_empty() {
                        i18n.t("login.errFailed")
                    } else {
                        err
                    });
                }
            }
            if submitting.try_get_untracked().is_some() {
                submitting.set(false);
            }
        });
    };

    view! {
        <div class="bg-primary" style="display: flex; align-items: center; justify-content: center; width: 100%; min-height: 100vh; padding: 1.5rem;">
            <div class="glass-panel p-6" style="width: 100%; max-width: 420px; border-radius: var(--radius-xl);">
                <div class="flex justify-end mb-3">
                    <CustomSelect
                        icon=IconKind::Globe
                        compact=true
                        pill=true
                        inline_auto=true
                        align_right=true
                        options=Signal::derive(move || {
                            i18n.languages
                                .get()
                                .into_iter()
                                .map(|opt| SelectOption::new(opt.code, opt.native_name))
                                .collect()
                        })
                        value=Signal::derive(move || i18n.lang.get())
                        on_change=Callback::new(move |code: String| i18n.set_language(&code))
                    />
                </div>

                <div style="text-align: center; margin-bottom: 1.5rem;">
                    <div class="axiom-brand-logo mb-3" style="height: 66px;">
                        <img src="/axiom-logo-light.png?v=3" alt="Axiom" class="axiom-logo-light" />
                        <img src="/axiom-logo-dark.png?v=3" alt="Axiom" class="axiom-logo-dark" />
                    </div>
                    <h1 class="m-0 mb-1" style="font-size: 1.25rem;">
                        {move || if auth.needs_setup.get() { i18n.t("login.setupTitle") } else { i18n.t("login.signIn") }}
                    </h1>
                    <p class="text-secondary text-sm m-0">
                        {move || if auth.needs_setup.get() { i18n.t("login.setupSubtitle") } else { i18n.t("login.signInSubtitle") }}
                    </p>
                </div>

                <Show when=move || !error.get().is_empty()>
                    <div class="mb-4 p-3" role="alert" style="border-radius: var(--radius-md); background: var(--error-glow); border: 1px solid var(--error);">
                        <div class="text-xs text-center font-medium" style="color: var(--error);">
                            {move || error.get()}
                        </div>
                    </div>
                </Show>

                <form on:submit=on_submit class="flex-col gap-3">
                    <div>
                        <label class="input-label" for="login-username">{tr!(i18n, "login.username")}</label>
                        <div class="relative flex items-center">
                            <span style="position: absolute; left: 0.85rem; color: var(--text-muted); display: flex; pointer-events: none;">
                                <Icon kind=IconKind::User size=16 />
                            </span>
                            <input
                                id="login-username"
                                type="text"
                                autocomplete="username"
                                required
                                placeholder=tr!(i18n, "login.usernamePlaceholder")
                                prop:value=move || username.get()
                                on:input=move |ev| username.set(event_target_value(&ev))
                                class="input-field"
                                style="padding-left: 2.4rem;"
                            />
                        </div>
                    </div>

                    <Show when=move || auth.needs_setup.get()>
                        <div>
                            <label class="input-label" for="login-display-name">{tr!(i18n, "login.displayName")}</label>
                            <input
                                id="login-display-name"
                                type="text"
                                autocomplete="name"
                                placeholder=tr!(i18n, "login.displayNamePlaceholder")
                                prop:value=move || display_name.get()
                                on:input=move |ev| display_name.set(event_target_value(&ev))
                                class="input-field"
                            />
                        </div>
                    </Show>

                    <div>
                        <label class="input-label" for="login-password">{tr!(i18n, "login.password")}</label>
                        <div class="relative flex items-center">
                            <span style="position: absolute; left: 0.85rem; color: var(--text-muted); display: flex; pointer-events: none;">
                                <Icon kind=IconKind::Lock size=16 />
                            </span>
                            <input
                                id="login-password"
                                type=move || if show_password.get() { "text" } else { "password" }
                                autocomplete=move || if auth.needs_setup.get() { "new-password" } else { "current-password" }
                                required
                                minlength="8"
                                placeholder=tr!(i18n, "login.passwordPlaceholder")
                                prop:value=move || password.get()
                                on:input=move |ev| password.set(event_target_value(&ev))
                                class="input-field"
                                style="padding-left: 2.4rem; padding-right: 2.5rem;"
                            />
                            <button
                                type="button"
                                on:click=move |_| show_password.update(|v| *v = !*v)
                                title=tr!(i18n, "login.togglePassword")
                                aria-label=tr!(i18n, "login.togglePassword")
                                aria-pressed=move || if show_password.get() { "true" } else { "false" }
                                style="position: absolute; right: 0.75rem; background: transparent; border: none; color: var(--text-muted); cursor: pointer; display: flex;"
                            >
                                {move || if show_password.get() {
                                    view! { <Icon kind=IconKind::Eye size=16 /> }.into_any()
                                } else {
                                    view! { <Icon kind=IconKind::EyeOff size=16 /> }.into_any()
                                }}
                            </button>
                        </div>
                    </div>

                    <Show when=move || auth.needs_setup.get()>
                        <div>
                            <label class="input-label" for="login-confirm-password">{tr!(i18n, "login.confirmPassword")}</label>
                            <input
                                id="login-confirm-password"
                                type=move || if show_password.get() { "text" } else { "password" }
                                autocomplete="new-password"
                                required
                                minlength="8"
                                placeholder=tr!(i18n, "login.passwordPlaceholder")
                                prop:value=move || confirm_password.get()
                                on:input=move |ev| confirm_password.set(event_target_value(&ev))
                                class="input-field"
                            />
                        </div>
                    </Show>

                    <button
                        type="submit"
                        disabled=move || submitting.get()
                        class="btn btn-primary w-full mt-2"
                        style="padding: 0.75rem; font-weight: 700;"
                    >
                        {move || {
                            if submitting.get() {
                                if auth.needs_setup.get() {
                                    i18n.t("login.creatingAdmin")
                                } else {
                                    i18n.t("login.signingIn")
                                }
                            } else if auth.needs_setup.get() {
                                i18n.t("login.createAccountButton")
                            } else {
                                i18n.t("login.signInButton")
                            }
                        }}
                    </button>
                </form>

                <Show when=move || auth.needs_setup.get()>
                    <p class="text-xs text-muted text-center mt-4 mb-0">
                        {tr!(i18n, "login.firstRunHint")}
                    </p>
                </Show>
            </div>
        </div>
    }
}
