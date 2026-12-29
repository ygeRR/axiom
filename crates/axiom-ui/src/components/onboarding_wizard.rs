use crate::api::{api_get, api_put_json};
use crate::context::use_preferences;
use crate::i18n::use_i18n;
use crate::icons::{Icon, IconKind};
use axiom_shared::{HealthResponse, OnboardingStatusDto};
use leptos::prelude::*;
use leptos_router::components::A;
use serde_json::{json, Value};
use wasm_bindgen_futures::spawn_local;

#[component]
pub fn OnboardingWizard() -> impl IntoView {
    let i18n = use_i18n();
    let prefs = use_preferences();

    let status = RwSignal::new(OnboardingStatusDto::default());
    let active_step = RwSignal::new(1u8);
    let show_help = RwSignal::new(true);

    Effect::new(move |_| {
        let is_open = prefs.show_onboarding_modal.get();
        if is_open || !prefs.disable_onboarding.get() {
            spawn_local(async move {
                if let Ok(h) = api_get::<HealthResponse>("/health").await {
                    if status.try_get_untracked().is_some() {
                        status.set(h.onboarding);
                    }
                }
            });
        }
    });

    let remaining_count = move || {
        let s = status.get();
        let mut rem = 0;
        if !s.has_llm_provider {
            rem += 1;
        }
        if !s.has_email_account {
            rem += 1;
        }
        if !s.rag_ready {
            rem += 1;
        }
        if !s.has_notification_channel {
            rem += 1;
        }
        rem
    };

    let disable_forever = move |_| {
        prefs.disable_onboarding.set(true);
        prefs.show_onboarding_modal.set(false);
        spawn_local(async move {
            let _ = api_put_json::<Value, _>("/settings", &json!({ "disableOnboarding": true }))
                .await;
        });
    };

    let close_modal = move |_| {
        prefs.show_onboarding_modal.set(false);
    };

    crate::context::bind_escape_close(
        Signal::derive(move || prefs.show_onboarding_modal.get()),
        Callback::new(move |_| prefs.show_onboarding_modal.set(false)),
    );

    view! {
        <>
            <Show when=move || !prefs.disable_onboarding.get() && !prefs.show_onboarding_modal.get()>
                <button
                    type="button"
                    class="btn btn-primary"
                    on:click=move |_| prefs.show_onboarding_modal.set(true)
                    style="position: fixed; bottom: 1.25rem; right: 1.25rem; z-index: 900; border-radius: var(--radius-full); padding: 0.65rem 1.1rem; box-shadow: var(--shadow-lg);"
                >
                    {move || i18n.tf("onboarding.fabLabel", &[("count", &remaining_count().to_string())])}
                </button>
            </Show>

            <Show when=move || prefs.show_onboarding_modal.get()>
                <div class="modal-backdrop-resp" style="z-index: 9990;" on:click=move |_| prefs.show_onboarding_modal.set(false)>
                    <div
                        class="modal-panel-resp glass-panel"
                        role="dialog"
                        aria-modal="true"
                        style="width: 780px;"
                        on:click=move |ev| ev.stop_propagation()
                    >
                        <div class="modal-header-resp">
                            <div class="flex items-center gap-2">
                                <img
                                    src="/axiom-mark.png?v=2"
                                    alt="Axiom"
                                    style="width: 22px; height: 22px; border-radius: 5px; flex-shrink: 0; display: block;"
                                />
                                <h3 class="m-0">{tr!(i18n, "onboarding.title")}</h3>
                                <span class="badge badge-muted">
                                    {move || format!("{} {} {} 4", i18n.t("onboarding.step"), active_step.get(), i18n.t("onboarding.of"))}
                                </span>
                            </div>
                            <div class="flex items-center gap-2">
                                <button
                                    type="button"
                                    class="btn btn-ghost text-xs rounded-full"
                                    on:click=move |_| show_help.update(|v| *v = !*v)
                                >
                                    {tr!(i18n, "onboarding.help")}
                                </button>
                                <button
                                    type="button"
                                    class="btn btn-ghost"
                                    aria-label=move || i18n.t("common.close")
                                    on:click=close_modal
                                >
                                    <Icon kind=IconKind::X size=18 />
                                </button>
                            </div>
                        </div>

                        <div class="modal-body-resp flex-col gap-4">
                        <div class="pill-group">
                            <button
                                type="button"
                                class=move || if active_step.get() == 1 { "pill-btn active" } else { "pill-btn" }
                                on:click=move |_| active_step.set(1)
                            >
                                {"1. "} {tr!(i18n, "onboarding.steps.llmProvider")}
                            </button>
                            <button
                                type="button"
                                class=move || if active_step.get() == 2 { "pill-btn active" } else { "pill-btn" }
                                on:click=move |_| active_step.set(2)
                            >
                                {"2. "} {tr!(i18n, "onboarding.steps.emailAccount")}
                            </button>
                            <button
                                type="button"
                                class=move || if active_step.get() == 3 { "pill-btn active" } else { "pill-btn" }
                                on:click=move |_| active_step.set(3)
                            >
                                {"3. "} {tr!(i18n, "onboarding.steps.ragStatus")}
                            </button>
                            <button
                                type="button"
                                class=move || if active_step.get() == 4 { "pill-btn active" } else { "pill-btn" }
                                on:click=move |_| active_step.set(4)
                            >
                                {"4. "} {tr!(i18n, "onboarding.steps.notifications")}
                            </button>
                        </div>

                        <div style="display: grid; grid-template-columns: repeat(auto-fit, minmax(260px, 1fr)); gap: 1rem;">
                            <div class="glass-panel p-4" style="background: var(--bg-tertiary);">
                                {move || match active_step.get() {
                                    1 => view! {
                                        <div>
                                            <div class="flex items-center justify-between mb-2">
                                                <h3 class="m-0">{tr!(i18n, "onboarding.steps.llmProvider")}</h3>
                                                {move || if status.get().has_llm_provider {
                                                    view! { <span class="badge badge-success">{tr!(i18n, "common.done")}</span> }.into_any()
                                                } else {
                                                    view! { <span class="badge badge-warning">{tr!(i18n, "providers.noProviders")}</span> }.into_any()
                                                }}
                                            </div>
                                            <p class="text-secondary text-sm mb-3">
                                                {tr!(i18n, "onboarding.providerStubDesc")}
                                            </p>
                                            <div class="flex-col gap-2 mb-3">
                                                <div class="p-3" style="border: 1px solid var(--border-color); border-radius: var(--radius-md); background: var(--bg-card);">
                                                    <div class="font-semibold text-sm">{tr!(i18n, "providers.kindAgyCli")}</div>
                                                    <div class="text-xs text-muted mt-1">{tr!(i18n, "onboarding.providerOptAgyDesc")}</div>
                                                </div>
                                                <div class="p-3" style="border: 1px solid var(--border-color); border-radius: var(--radius-md); background: var(--bg-card);">
                                                    <div class="font-semibold text-sm">{"Ollama / LM Studio"}</div>
                                                    <div class="text-xs text-muted mt-1">{tr!(i18n, "onboarding.providerOptLocalDesc")}</div>
                                                </div>
                                                <div class="p-3" style="border: 1px solid var(--border-color); border-radius: var(--radius-md); background: var(--bg-card);">
                                                    <div class="font-semibold text-sm">{"OpenAI / Groq / Together"}</div>
                                                    <div class="text-xs text-muted mt-1">{tr!(i18n, "onboarding.providerOptCloudDesc")}</div>
                                                </div>
                                            </div>
                                            <A href="/settings?tab=ai" on:click=move |_| prefs.show_onboarding_modal.set(false) attr:class="btn btn-secondary text-xs rounded-full">
                                                {tr!(i18n, "onboarding.goToProviders")}
                                            </A>
                                        </div>
                                    }.into_any(),
                                    2 => view! {
                                        <div>
                                            <div class="flex items-center justify-between mb-2">
                                                <h3 class="m-0">{tr!(i18n, "onboarding.steps.emailAccount")}</h3>
                                                {move || if status.get().has_email_account {
                                                    view! { <span class="badge badge-success">{tr!(i18n, "common.done")}</span> }.into_any()
                                                } else {
                                                    view! { <span class="badge badge-warning">{tr!(i18n, "accounts.noAccounts")}</span> }.into_any()
                                                }}
                                            </div>
                                            <p class="text-secondary text-sm mb-3">
                                                {tr!(i18n, "onboarding.accountStubDesc")}
                                            </p>
                                            <A href="/accounts" on:click=move |_| prefs.show_onboarding_modal.set(false) attr:class="btn btn-secondary text-xs">
                                                {tr!(i18n, "onboarding.goToAccounts")}
                                            </A>
                                        </div>
                                    }.into_any(),
                                    3 => view! {
                                        <div>
                                            <div class="flex items-center justify-between mb-2">
                                                <h3 class="m-0">{tr!(i18n, "onboarding.steps.ragStatus")}</h3>
                                                {move || if status.get().rag_ready {
                                                    view! { <span class="badge badge-success">{tr!(i18n, "common.done")}</span> }.into_any()
                                                } else {
                                                    view! { <span class="badge badge-warning">{tr!(i18n, "common.loading")}</span> }.into_any()
                                                }}
                                            </div>
                                            <p class="text-secondary text-sm mb-3">
                                                {tr!(i18n, "onboarding.phase1Ready")}
                                            </p>
                                        </div>
                                    }.into_any(),
                                    _ => view! {
                                        <div>
                                            <div class="flex items-center justify-between mb-2">
                                                <h3 class="m-0">{tr!(i18n, "onboarding.steps.notifications")}</h3>
                                                {move || if status.get().has_notification_channel {
                                                    view! { <span class="badge badge-success">{tr!(i18n, "common.done")}</span> }.into_any()
                                                } else {
                                                    view! { <span class="badge badge-warning">{tr!(i18n, "channels.noChannels")}</span> }.into_any()
                                                }}
                                            </div>
                                            <p class="text-secondary text-sm mb-3">
                                                {tr!(i18n, "onboarding.channelReadyDesc")}
                                            </p>
                                            <A href="/settings?tab=notifications" on:click=move |_| prefs.show_onboarding_modal.set(false) attr:class="btn btn-secondary text-xs rounded-full">
                                                {tr!(i18n, "onboarding.goToSettings")}
                                            </A>
                                        </div>
                                    }.into_any(),
                                }}
                            </div>

                            <Show when=move || show_help.get()>
                                <div class="glass-panel p-4" style="background: var(--bg-secondary);">
                                    <h3 class="m-0 mb-2">{tr!(i18n, "onboarding.help")}</h3>
                                    <p class="text-xs text-secondary mb-2">
                                        {tr!(i18n, "onboarding.completeMessage")}
                                    </p>
                                    <p class="text-xs text-muted">
                                        {tr!(i18n, "onboarding.helpDesc")}
                                    </p>
                                </div>
                            </Show>
                        </div>

                        </div>

                        <div class="modal-footer-resp justify-between flex-wrap">
                            <button type="button" class="btn btn-ghost text-xs rounded-full" on:click=disable_forever>
                                {tr!(i18n, "onboarding.disableForever")}
                            </button>
                            <div class="flex items-center gap-2">
                                <button
                                    type="button"
                                    class="btn btn-secondary text-xs rounded-full"
                                    disabled=move || { active_step.get() <= 1 }
                                    on:click=move |_| active_step.update(|s| *s = (*s).saturating_sub(1).max(1))
                                >
                                    {tr!(i18n, "common.back")}
                                </button>
                                <button
                                    type="button"
                                    class="btn btn-secondary text-xs rounded-full"
                                    on:click=close_modal
                                >
                                    {tr!(i18n, "common.skip")}
                                </button>
                                <Show
                                    when=move || { active_step.get() < 4 }
                                    fallback=move || view! {
                                        <button type="button" class="btn btn-primary text-xs rounded-full" on:click=close_modal>
                                            {tr!(i18n, "common.done")}
                                        </button>
                                    }
                                >
                                    <button
                                        type="button"
                                        class="btn btn-primary text-xs rounded-full"
                                        on:click=move |_| active_step.update(|s| *s = (*s + 1).min(4))
                                    >
                                        {tr!(i18n, "common.next")}
                                    </button>
                                </Show>
                            </div>
                        </div>
                    </div>
                </div>
            </Show>
        </>
    }
}
