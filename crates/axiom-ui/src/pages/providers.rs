use crate::api::{api_delete, api_get, api_post_empty, api_post_json, api_put_json};
use crate::components::select::{CustomSelect, SelectOption};
use crate::context::{use_auth, WsContext};
use crate::i18n::use_i18n;
use crate::icons::{Icon, IconKind};
use axiom_shared::{
    default_apply_to_all_mailboxes_on_edit, format_thinking_effort_label, CreateProviderRequest,
    DiscoverModelsRequest, DiscoverModelsResponse, DiscoveredModelDto, EmailAccountDto,
    LlmProviderDto, ModelEffortDto, ModelEffortQueryRequest, ProviderHealthDto, ProviderKind,
    ProviderTestResultDto, QueueConcurrencyUpdateRequest, QueueConcurrencyUpdateResponse,
    QueueLane, QueueStatusReport, UpdateProviderRequest, UseDefaultEverywhereResponseDto,
};
use gloo_timers::future::TimeoutFuture;
use leptos::ev::SubmitEvent;
use leptos::prelude::*;
use serde_json::Value;
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use wasm_bindgen_futures::spawn_local;

fn default_url_for_kind(kind: ProviderKind) -> &'static str {
    match kind {
        ProviderKind::AgyCli => "agy",
        ProviderKind::Ollama => "http://127.0.0.1:11434/v1",
        ProviderKind::Lmstudio => "http://127.0.0.1:1234/v1",
        ProviderKind::Openai => "https://api.openai.com/v1",
        ProviderKind::Groq => "https://api.groq.com/openai/v1",
        ProviderKind::Together => "https://api.together.xyz/v1",
        ProviderKind::Custom => "http://localhost:8080/v1",
    }
}

fn provider_kind_badge_label(kind: ProviderKind) -> &'static str {
    match kind {
        ProviderKind::AgyCli => "agy-cli",
        other => other.as_str(),
    }
}

#[component]
pub fn ProvidersPage(#[prop(default = false)] embedded: bool) -> impl IntoView {
    let auth = use_auth();
    let ws_opt = use_context::<WsContext>();
    let i18n = use_i18n();

    let providers = RwSignal::new(Vec::<LlmProviderDto>::new());
    let mailboxes = RwSignal::new(Vec::<EmailAccountDto>::new());
    let queue_report = RwSignal::new(QueueStatusReport::default());
    let updating_queue_lane = RwSignal::new(Option::<QueueLane>::None);
    let resetting_overrides = RwSignal::new(false);
    let loading = RwSignal::new(true);
    let health_map = RwSignal::new(HashMap::<String, ProviderHealthDto>::new());
    let health_checking = RwSignal::new(false);

    let banner_msg = RwSignal::new(String::new());
    let error_msg = RwSignal::new(String::new());

    // Form Modal State
    let form_open = RwSignal::new(false);
    let editing_id = RwSignal::new(Option::<String>::None);
    let editing_saved_url = RwSignal::new(String::new());
    let f_name = RwSignal::new(String::new());
    let f_kind = RwSignal::new(ProviderKind::Ollama);
    let f_base_url = RwSignal::new(default_url_for_kind(ProviderKind::Ollama).to_string());
    let f_url_customized = RwSignal::new(false);
    let f_api_key = RwSignal::new(String::new());
    let f_clear_api_key = RwSignal::new(false);
    let f_has_existing_key = RwSignal::new(false);
    let f_api_key_preview = RwSignal::new(Option::<String>::None);
    let f_chat_model = RwSignal::new(String::new());
    let f_vision_model = RwSignal::new(String::new());
    let f_embedding_model = RwSignal::new(String::new());
    let f_thinking_effort = RwSignal::new(String::new());
    let f_is_default = RwSignal::new(false);
    let f_is_embedding_default = RwSignal::new(false);
    let f_apply_to_all_mailboxes = RwSignal::new(true);
    let f_temperature = RwSignal::new("0.2".to_string());
    let f_timeout_secs = RwSignal::new("120".to_string());
    let f_max_retries = RwSignal::new("2".to_string());
    let f_manual_models = RwSignal::new(false);
    let show_advanced_tuning = RwSignal::new(false);
    let saving = RwSignal::new(false);

    // Discovery & Live Effort State
    let discovered = RwSignal::new(DiscoverModelsResponse::default());
    let discovering = RwSignal::new(false);
    let discover_error = RwSignal::new(String::new());
    let discover_gen = Arc::new(AtomicU64::new(0));

    let manual_effort_info = RwSignal::new(Option::<ModelEffortDto>::None);
    let probing_effort = RwSignal::new(false);
    let effort_gen = Arc::new(AtomicU64::new(0));

    // Card Actions State
    let testing_id = RwSignal::new(Option::<String>::None);
    let test_result = RwSignal::new(Option::<(String, ProviderTestResultDto)>::None);
    let models_modal = RwSignal::new(Option::<(String, Vec<DiscoveredModelDto>)>::None);

    let health_gen = Arc::new(AtomicU64::new(0));
    let health_gen_cleanup = health_gen.clone();
    let discover_gen_cleanup = discover_gen.clone();
    let effort_gen_cleanup = effort_gen.clone();

    on_cleanup(move || {
        health_gen_cleanup.fetch_add(1, Ordering::SeqCst);
        discover_gen_cleanup.fetch_add(1, Ordering::SeqCst);
        effort_gen_cleanup.fetch_add(1, Ordering::SeqCst);
    });

    let refresh_health = move || {
        if health_checking.get_untracked() {
            return;
        }
        health_checking.set(true);
        spawn_local(async move {
            if let Ok(list) = api_get::<Vec<ProviderHealthDto>>("/providers/health").await {
                if health_map.try_get_untracked().is_some() {
                    let map = list.into_iter().map(|h| (h.id.clone(), h)).collect();
                    health_map.set(map);
                }
            }
            if health_checking.try_get_untracked().is_some() {
                health_checking.set(false);
            }
        });
    };

    if let Some(ws) = ws_opt {
        Effect::new(move |_| {
            if let Some(env) = ws.last_event.get() {
                if env.event == "ai:queue" {
                    if let Ok(parsed) = serde_json::from_value::<QueueStatusReport>(env.payload) {
                        if queue_report.try_get_untracked().is_some() {
                            queue_report.set(parsed);
                        }
                    }
                }
            }
        });
    }

    let update_queue_concurrency = move |lane: QueueLane, next_limit: usize| {
        if updating_queue_lane.get().is_some() || !auth.is_admin() {
            return;
        }
        let clamped = next_limit.clamp(1, 16);
        updating_queue_lane.set(Some(lane));
        error_msg.set(String::new());
        spawn_local(async move {
            let req = QueueConcurrencyUpdateRequest {
                lane,
                limit: clamped,
            };
            match api_post_json::<QueueConcurrencyUpdateResponse, _>("/ai/queue/concurrency", &req)
                .await
            {
                Ok(res) => {
                    if queue_report.try_get_untracked().is_some() {
                        queue_report.update(|r| {
                            r.generation_concurrency = res.generation_concurrency;
                            r.embedding_concurrency = res.embedding_concurrency;
                            r.ocr_vision_concurrency = res.ocr_vision_concurrency;
                        });
                    }
                }
                Err(e) => {
                    if error_msg.try_get_untracked().is_some() {
                        error_msg.set(e);
                    }
                }
            }
            if updating_queue_lane.try_get_untracked().is_some() {
                updating_queue_lane.set(None);
            }
        });
    };

    let load_providers = move || {
        spawn_local(async move {
            if let Ok(qr) = api_get::<QueueStatusReport>("/ai/queue").await {
                if queue_report.try_get_untracked().is_some() {
                    queue_report.set(qr);
                }
            }
            if let Ok(accts) = api_get::<Vec<EmailAccountDto>>("/accounts").await {
                if mailboxes.try_get_untracked().is_some() {
                    mailboxes.set(accts);
                }
            }
            match api_get::<Vec<LlmProviderDto>>("/providers").await {
                Ok(list) => {
                    if providers.try_get_untracked().is_some() {
                        providers.set(list);
                        loading.set(false);
                    }
                    refresh_health();
                }
                Err(e) => {
                    if error_msg.try_get_untracked().is_some() {
                        error_msg.set(e);
                        loading.set(false);
                    }
                }
            }
        });
    };

    let overridden_mailbox_count = Signal::derive(move || {
        let default_pid = providers
            .get()
            .into_iter()
            .find(|p| p.is_default)
            .map(|p| p.id);
        mailboxes
            .get()
            .into_iter()
            .filter(|a| {
                a.llm_provider_id
                    .as_ref()
                    .map(|s| !s.trim().is_empty())
                    .unwrap_or(false)
                    && a.llm_provider_id != default_pid
            })
            .count()
    });

    let reconcile_selected_effort = move |adjustable: bool, available: &[String]| {
        let cur = f_thinking_effort.get_untracked();
        if cur.is_empty() {
            return;
        }
        if !adjustable || (!available.is_empty() && !available.iter().any(|a| a == &cur)) {
            f_thinking_effort.set(String::new());
        }
    };

    let run_probe_effort = Callback::new(move |(executable, model): (String, String)| {
        let model_trimmed = model.trim().to_string();
        if !auth.can_write() || model_trimmed.is_empty() {
            manual_effort_info.set(None);
            probing_effort.set(false);
            return;
        }
        if let Some(found) = discovered
            .get_untracked()
            .models
            .iter()
            .find(|m| m.id == model_trimmed)
        {
            reconcile_selected_effort(found.effort_adjustable, &found.available_efforts);
            manual_effort_info.set(None);
            probing_effort.set(false);
            return;
        }

        let gen_id = effort_gen.fetch_add(1, Ordering::SeqCst) + 1;
        let gen_ref = effort_gen.clone();
        probing_effort.set(true);

        spawn_local(async move {
            TimeoutFuture::new(350).await;
            if gen_ref.load(Ordering::SeqCst) != gen_id {
                return;
            }
            let req = ModelEffortQueryRequest {
                executable: if executable.trim().is_empty() {
                    None
                } else {
                    Some(executable.trim().to_string())
                },
                model: model_trimmed,
            };
            if let Ok(info) = api_post_json::<ModelEffortDto, _>("/providers/model-effort", &req).await {
                if gen_ref.load(Ordering::SeqCst) == gen_id
                    && manual_effort_info.try_get_untracked().is_some()
                {
                    reconcile_selected_effort(info.adjustable, &info.available);
                    manual_effort_info.set(Some(info));
                }
            }
            if gen_ref.load(Ordering::SeqCst) == gen_id
                && probing_effort.try_get_untracked().is_some()
            {
                probing_effort.set(false);
            }
        });
    });

    let run_discover =
        Callback::new(move |(base_url, kind, api_key): (String, ProviderKind, String)| {
            let effective_url = if kind == ProviderKind::AgyCli && base_url.trim().is_empty() {
                "agy".to_string()
            } else {
                base_url
            };
            if !auth.can_write() || effective_url.trim().is_empty() {
                return;
            }
            let gen_id = discover_gen.fetch_add(1, Ordering::SeqCst) + 1;
            let gen_ref = discover_gen.clone();
            discovering.set(true);
            discover_error.set(String::new());

            spawn_local(async move {
                TimeoutFuture::new(300).await;
                if gen_ref.load(Ordering::SeqCst) != gen_id {
                    return;
                }
                let use_stored_provider_endpoint = editing_id.get_untracked().filter(|_| {
                    kind != ProviderKind::AgyCli
                        && api_key.trim().is_empty()
                        && !f_clear_api_key.get_untracked()
                        && effective_url.trim() == editing_saved_url.get_untracked().trim()
                });
                let result = if let Some(pid) = use_stored_provider_endpoint {
                    api_get::<DiscoverModelsResponse>(&format!("/providers/{pid}/models")).await
                } else {
                    let req = DiscoverModelsRequest {
                        base_url: effective_url,
                        provider_kind: Some(kind),
                        api_key: if api_key.trim().is_empty() {
                            None
                        } else {
                            Some(api_key)
                        },
                    };
                    api_post_json::<DiscoverModelsResponse, _>("/providers/discover-models", &req)
                        .await
                };
                match result {
                    Ok(resp) => {
                        if gen_ref.load(Ordering::SeqCst) == gen_id
                            && discovered.try_get_untracked().is_some()
                        {
                            if kind == ProviderKind::AgyCli {
                                let cur_chat = f_chat_model.get_untracked();
                                if cur_chat.trim().is_empty() {
                                    if let Some(first) = resp.models.first() {
                                        f_chat_model.set(first.id.clone());
                                        reconcile_selected_effort(
                                            first.effort_adjustable,
                                            &first.available_efforts,
                                        );
                                    }
                                } else if let Some(matched) =
                                    resp.models.iter().find(|m| m.id == cur_chat.trim())
                                {
                                    reconcile_selected_effort(
                                        matched.effort_adjustable,
                                        &matched.available_efforts,
                                    );
                                }
                            }
                            discovered.set(resp);
                            discover_error.set(String::new());
                        }
                    }
                    Err(e) => {
                        if gen_ref.load(Ordering::SeqCst) == gen_id
                            && discover_error.try_get_untracked().is_some()
                        {
                            discover_error.set(e);
                        }
                    }
                }
                if gen_ref.load(Ordering::SeqCst) == gen_id
                    && discovering.try_get_untracked().is_some()
                {
                    discovering.set(false);
                }
            });
        });

    // Mount load + 30s health poll
    let health_gen_loop = health_gen.clone();
    Effect::new(move |_| {
        load_providers();

        let my_gen = health_gen_loop.fetch_add(1, Ordering::SeqCst) + 1;
        let gen_ref = health_gen_loop.clone();
        spawn_local(async move {
            loop {
                TimeoutFuture::new(30_000).await;
                if gen_ref.load(Ordering::SeqCst) != my_gen {
                    break;
                }
                refresh_health();
            }
        });
    });

    let open_create_modal = Callback::new(move |_| {
        editing_id.set(None);
        editing_saved_url.set(String::new());
        f_name.set(String::new());
        f_kind.set(ProviderKind::Ollama);
        f_base_url.set(default_url_for_kind(ProviderKind::Ollama).to_string());
        f_url_customized.set(false);
        f_api_key.set(String::new());
        f_clear_api_key.set(false);
        f_has_existing_key.set(false);
        f_api_key_preview.set(None);
        f_chat_model.set(String::new());
        f_vision_model.set(String::new());
        f_embedding_model.set(String::new());
        f_thinking_effort.set(String::new());
        let has_chat_provider = providers
            .get_untracked()
            .iter()
            .any(|p| !p.chat_model.trim().is_empty());
        f_is_default.set(!has_chat_provider);
        f_is_embedding_default.set(false);
        f_apply_to_all_mailboxes.set(true);
        f_temperature.set("0.2".to_string());
        f_timeout_secs.set("120".to_string());
        f_max_retries.set("2".to_string());
        f_manual_models.set(false);
        show_advanced_tuning.set(false);
        discovered.set(DiscoverModelsResponse::default());
        discover_error.set(String::new());
        manual_effort_info.set(None);
        probing_effort.set(false);
        form_open.set(true);
        run_discover.run((
            default_url_for_kind(ProviderKind::Ollama).to_string(),
            ProviderKind::Ollama,
            String::new(),
        ));
    });

    let open_edit_modal = Callback::new(move |p: LlmProviderDto| {
        editing_id.set(Some(p.id.clone()));
        editing_saved_url.set(p.base_url.clone());
        f_name.set(p.name.clone());
        f_kind.set(p.provider_kind);
        f_base_url.set(p.base_url.clone());
        f_url_customized.set(true);
        f_api_key.set(String::new());
        f_clear_api_key.set(false);
        f_has_existing_key.set(p.has_api_key);
        f_api_key_preview.set(p.api_key_preview.clone());
        f_chat_model.set(p.chat_model.clone());
        f_vision_model.set(p.vision_model.clone().unwrap_or_default());
        f_embedding_model.set(p.embedding_model.clone().unwrap_or_default());
        f_thinking_effort.set(p.thinking_effort.clone().unwrap_or_default());
        f_is_default.set(p.is_default);
        f_is_embedding_default.set(p.is_embedding_default);
        f_apply_to_all_mailboxes.set(default_apply_to_all_mailboxes_on_edit(
            p.is_default,
            overridden_mailbox_count.get_untracked(),
        ));
        f_temperature.set(format!("{:.2}", p.temperature));
        f_timeout_secs.set(p.timeout_secs.to_string());
        f_max_retries.set(p.max_retries.to_string());
        f_manual_models.set(false);
        let has_custom_tuning = (p.temperature - 0.2).abs() > 0.001
            || p.timeout_secs != 120
            || p.max_retries != 2
            || p.vision_model
                .as_deref()
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false)
            || p.embedding_model
                .as_deref()
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false);
        show_advanced_tuning.set(has_custom_tuning);
        discovered.set(DiscoverModelsResponse::default());
        discover_error.set(String::new());
        manual_effort_info.set(None);
        probing_effort.set(false);
        form_open.set(true);
        run_discover.run((p.base_url.clone(), p.provider_kind, String::new()));
        if p.provider_kind == ProviderKind::AgyCli {
            run_probe_effort.run((p.base_url.clone(), p.chat_model.clone()));
        }
    });

    let on_save_provider = move |ev: SubmitEvent| {
        ev.prevent_default();
        if saving.get() || !auth.can_write() {
            return;
        }
        saving.set(true);
        error_msg.set(String::new());
        banner_msg.set(String::new());

        let edit_id = editing_id.get();
        let name = f_name.get().trim().to_string();
        let kind = f_kind.get();
        let raw_base = f_base_url.get().trim().to_string();
        let base_url = if kind == ProviderKind::AgyCli && raw_base.is_empty() {
            "agy".to_string()
        } else {
            raw_base
        };
        let api_key_raw = if kind == ProviderKind::AgyCli {
            String::new()
        } else {
            f_api_key.get().trim().to_string()
        };
        let clear_key = f_clear_api_key.get() || kind == ProviderKind::AgyCli;
        let chat_model = f_chat_model.get().trim().to_string();
        let vision_model = if kind == ProviderKind::AgyCli {
            String::new()
        } else {
            f_vision_model.get().trim().to_string()
        };
        let embedding_model = if kind == ProviderKind::AgyCli {
            String::new()
        } else {
            f_embedding_model.get().trim().to_string()
        };
        let thinking_effort = if kind == ProviderKind::AgyCli {
            f_thinking_effort.get().trim().to_string()
        } else {
            String::new()
        };
        let is_default = !chat_model.is_empty() && f_is_default.get();
        let is_embedding_default =
            kind != ProviderKind::AgyCli && !embedding_model.is_empty() && f_is_embedding_default.get();
        let apply_to_all_mailboxes = if is_default {
            Some(f_apply_to_all_mailboxes.get())
        } else {
            None
        };
        let temp = f_temperature.get().parse::<f64>().unwrap_or(0.2);
        let timeout_secs = f_timeout_secs.get().parse::<u32>().unwrap_or(120);
        let max_retries = f_max_retries.get().parse::<u32>().unwrap_or(2);

        spawn_local(async move {
            let res: Result<LlmProviderDto, String> = if let Some(id) = edit_id {
                let req = UpdateProviderRequest {
                    name: Some(name),
                    provider_kind: Some(kind),
                    base_url: Some(base_url),
                    api_key: if api_key_raw.is_empty() {
                        None
                    } else {
                        Some(api_key_raw)
                    },
                    clear_api_key: if clear_key { Some(true) } else { None },
                    chat_model: Some(chat_model),
                    vision_model: Some(vision_model),
                    embedding_model: Some(embedding_model),
                    thinking_effort: Some(thinking_effort),
                    is_default: Some(is_default),
                    is_embedding_default: Some(is_embedding_default),
                    apply_to_all_mailboxes,
                    temperature: Some(temp),
                    timeout_secs: Some(timeout_secs),
                    max_retries: Some(max_retries),
                };
                api_put_json(&format!("/providers/{id}"), &req).await
            } else {
                let req = CreateProviderRequest {
                    name,
                    provider_kind: kind,
                    base_url,
                    api_key: if api_key_raw.is_empty() {
                        None
                    } else {
                        Some(api_key_raw)
                    },
                    chat_model,
                    vision_model: if vision_model.is_empty() {
                        None
                    } else {
                        Some(vision_model)
                    },
                    embedding_model: if embedding_model.is_empty() {
                        None
                    } else {
                        Some(embedding_model)
                    },
                    thinking_effort: if thinking_effort.is_empty() {
                        None
                    } else {
                        Some(thinking_effort)
                    },
                    is_default,
                    is_embedding_default: if is_embedding_default { Some(true) } else { None },
                    apply_to_all_mailboxes,
                    temperature: Some(temp),
                    timeout_secs: Some(timeout_secs),
                    max_retries: Some(max_retries),
                };
                api_post_json("/providers", &req).await
            };

            match res {
                Ok(_) => {
                    if form_open.try_get_untracked().is_some() {
                        form_open.set(false);
                        banner_msg.set(i18n.t("providers.savedMsg"));
                    }
                    load_providers();
                }
                Err(e) => {
                    if error_msg.try_get_untracked().is_some() {
                        error_msg.set(e);
                    }
                }
            }
            if saving.try_get_untracked().is_some() {
                saving.set(false);
            }
        });
    };

    view! {
        <div class="animate-fade-in flex-col gap-4" style="width: 100%;">
            <div class="flex items-start justify-between flex-wrap gap-3">
                <div>
                    {if embedded {
                        view! { <h3 class="m-0">{tr!(i18n, "providers.title")}</h3> }.into_any()
                    } else {
                        view! { <h1 class="m-0">{tr!(i18n, "providers.title")}</h1> }.into_any()
                    }}
                    <p class="text-muted m-0 mt-1 text-sm">{tr!(i18n, "providers.subtitle")}</p>
                </div>
                <div class="flex items-center gap-2">
                    <button
                        type="button"
                        class="btn btn-secondary btn-sm rounded-full"
                        disabled=move || health_checking.get()
                        on:click=move |_| refresh_health()
                    >
                        <Icon
                            kind=IconKind::RefreshCw
                            size=14
                            class=if health_checking.get() { "animate-spin" } else { "" }
                        />
                        {tr!(i18n, "providers.healthCheck")}
                    </button>
                    <Show when=move || auth.can_write()>
                        <button type="button" class="btn btn-primary btn-sm rounded-full" on:click=move |_| open_create_modal.run(())>
                            <Icon kind=IconKind::Plus size=14 />
                            {tr!(i18n, "providers.addProvider")}
                        </button>
                    </Show>
                </div>
            </div>

            <Show when=move || !banner_msg.get().is_empty()>
                <div class="alert alert-success">
                    {move || banner_msg.get()}
                </div>
            </Show>
            <Show when=move || !error_msg.get().is_empty()>
                <div class="alert alert-error">
                    {move || error_msg.get()}
                </div>
            </Show>
            <Show when=move || { auth.can_write() && overridden_mailbox_count.get() > 0 }>
                <div
                    class="flex items-center justify-between gap-3 flex-wrap p-3 text-xs"
                    style="background: rgba(245, 158, 11, 0.12); border: 1px solid rgba(245, 158, 11, 0.35); border-radius: var(--radius-md); color: var(--text-primary);"
                >
                    <span>
                        {move || {
                            i18n.tf("providers.overrideBanner", &[("count", &overridden_mailbox_count.get().to_string())])
                        }}
                    </span>
                    <button
                        type="button"
                        class="btn btn-primary btn-xs rounded-full"
                        disabled=move || resetting_overrides.get()
                        on:click=move |_| {
                            resetting_overrides.set(true);
                            error_msg.set(String::new());
                            spawn_local(async move {
                                match api_post_empty::<UseDefaultEverywhereResponseDto>(
                                    "/providers/use-default-everywhere",
                                )
                                .await
                                {
                                    Ok(res) => {
                                        if banner_msg.try_get_untracked().is_some() {
                                            banner_msg.set(i18n.tf("providers.useDefaultApplied", &[("count", &res.cleared_accounts.to_string())]));
                                        }
                                        load_providers();
                                    }
                                    Err(e) => {
                                        if error_msg.try_get_untracked().is_some() {
                                            error_msg.set(e);
                                        }
                                    }
                                }
                                if resetting_overrides.try_get_untracked().is_some() {
                                    resetting_overrides.set(false);
                                }
                            });
                        }
                    >
                        {tr!(i18n, "providers.useDefaultEverywhereBtn")}
                    </button>
                </div>
            </Show>

            <Show when=move || !providers.get().is_empty()>
                {move || {
                    let list = providers.get();
                    let active_ai = list
                        .iter()
                        .find(|p| p.is_default && !p.chat_model.trim().is_empty())
                        .or_else(|| list.iter().find(|p| !p.chat_model.trim().is_empty()));
                    let active_emb = list
                        .iter()
                        .find(|p| p.is_embedding_default && p.embedding_model.is_some())
                        .or_else(|| {
                            active_ai.filter(|p| {
                                p.provider_kind != ProviderKind::AgyCli
                                    && p.embedding_model.is_some()
                            })
                        })
                        .or_else(|| {
                            list.iter().find(|p| {
                                p.provider_kind != ProviderKind::AgyCli
                                    && p.embedding_model.is_some()
                            })
                        });
                    let ai_text = active_ai
                        .map(|p| format!("{} ({})", p.name, p.chat_model))
                        .unwrap_or_else(|| "—".to_string());
                    let emb_text = active_emb
                        .map(|p| {
                            format!(
                                "{} ({})",
                                p.name,
                                p.embedding_model.as_deref().unwrap_or("—")
                            )
                        })
                        .unwrap_or_else(|| i18n.t("providers.embeddingLexicalFallback"));
                    view! {
                        <div
                            class="p-3 flex items-center justify-between gap-3 flex-wrap text-xs"
                            style="background: var(--bg-tertiary); border: 1px solid var(--border-color); border-radius: var(--radius-md);"
                        >
                            <div class="flex items-center gap-2 flex-wrap">
                                <span class="badge badge-accent">{tr!(i18n, "providers.activeAiRole")}</span>
                                <span class="font-mono font-semibold">{ai_text}</span>
                            </div>
                            <div class="flex items-center gap-2 flex-wrap">
                                <span class="badge badge-success">{tr!(i18n, "providers.activeEmbeddingRole")}</span>
                                <span class="font-mono">{emb_text}</span>
                            </div>
                        </div>
                    }
                }}
            </Show>

            <Show
                when=move || !loading.get()
                fallback=move || view! { <div class="text-sm text-muted p-4">{tr!(i18n, "common.loading")}</div> }
            >
                <Show
                    when=move || !providers.get().is_empty()
                    fallback=move || view! {
                        <div class="glass-panel p-6 text-center" style="background: var(--bg-tertiary);">
                            <Icon kind=IconKind::Cpu size=32 style="color: var(--text-muted); margin-bottom: 0.5rem;" />
                            <p class="text-secondary text-sm m-0 mb-3">{tr!(i18n, "providers.noProviders")}</p>
                            <Show when=move || auth.can_write()>
                                <button type="button" class="btn btn-primary text-xs" on:click=move |_| open_create_modal.run(())>
                                    <Icon kind=IconKind::Plus size=14 />
                                    {tr!(i18n, "providers.addProvider")}
                                </button>
                            </Show>
                        </div>
                    }
                >
                    <div class="provider-card-grid">
                        <For
                            each=move || providers.get()
                            key=|p| p.id.clone()
                            children=move |p: LlmProviderDto| {
                                let pid = p.id.clone();
                                let pid_health = p.id.clone();
                                let pid_test = p.id.clone();
                                let pid_models = p.id.clone();
                                let pid_default = p.id.clone();
                                let pid_emb_default = p.id.clone();
                                let pid_del = p.id.clone();
                                let pname_models = p.name.clone();
                                let pname_del = p.name.clone();
                                let p_for_edit = p.clone();
                                let p_for_default = p.clone();
                                let p_for_emb_default = p.clone();
                                let is_cli = p.provider_kind == ProviderKind::AgyCli;
                                let chat_display = if p.chat_model.trim().is_empty() {
                                    "—".to_string()
                                } else {
                                    p.chat_model.clone()
                                };
                                let effort_display = p
                                    .thinking_effort
                                    .as_deref()
                                    .map(format_thinking_effort_label)
                                    .unwrap_or_else(|| i18n.t("providers.effortDefault"));

                                view! {
                                    <div
                                        class="glass-panel p-5 flex-col gap-3"
                                        style=move || {
                                            let border = match health_map.get().get(&pid_health) {
                                                Some(h) if h.reachable => "var(--success)",
                                                Some(_) => "var(--error)",
                                                None => "var(--border-color)",
                                            };
                                            format!("background: var(--bg-card); border-color: {border};")
                                        }
                                    >
                                        <div class="flex items-start justify-between gap-2">
                                            <div>
                                                <div class="flex items-center gap-2 flex-wrap">
                                                    <span class="font-bold text-base">{p.name.clone()}</span>
                                                    <span class="badge badge-muted">{provider_kind_badge_label(p.provider_kind)}</span>
                                                    <Show when=move || p.is_default>
                                                        <span class="badge badge-accent">{tr!(i18n, "providers.default")}</span>
                                                    </Show>
                                                    <Show when=move || p.is_embedding_default>
                                                        <span class="badge badge-success">{tr!(i18n, "providers.embeddingDefaultBadge")}</span>
                                                    </Show>
                                                </div>
                                                <div class="text-xs text-muted mt-1 font-mono" style="word-break: break-all;">{p.base_url.clone()}</div>
                                            </div>
                                            {move || {
                                                match health_map.get().get(&pid) {
                                                    Some(h) if h.reachable => view! {
                                                        <span class="badge badge-success">
                                                            {match h.latency_ms {
                                                                Some(ms) => format!("{} ({ms}ms)", i18n.t("providers.healthOnline")),
                                                                None => i18n.t("providers.healthOnline"),
                                                            }}
                                                        </span>
                                                    }.into_any(),
                                                    Some(h) => view! {
                                                        <span class="badge badge-error" title=h.error.clone().unwrap_or_default()>
                                                            {tr!(i18n, "providers.healthOffline")}
                                                        </span>
                                                    }.into_any(),
                                                    None => view! {
                                                        <span class="badge badge-muted">{tr!(i18n, "providers.healthChecking")}</span>
                                                    }.into_any(),
                                                }
                                            }}
                                        </div>

                                        <div class="flex-col gap-1 text-xs">
                                            <div class="flex justify-between gap-2">
                                                <span class="text-muted">{tr!(i18n, "providers.chatModel")}:</span>
                                                <span class="font-mono font-semibold">{chat_display}</span>
                                            </div>
                                            {if is_cli {
                                                let eff_txt = effort_display.clone();
                                                view! {
                                                    <>
                                                        <div class="flex justify-between gap-2">
                                                            <span class="text-muted">{tr!(i18n, "providers.thinkingEffort")}:</span>
                                                            <span class="font-mono">{eff_txt}</span>
                                                        </div>
                                                        <div class="flex justify-between gap-2">
                                                            <span class="text-muted">{tr!(i18n, "providers.authLabel")}:</span>
                                                            <span class="font-mono">{tr!(i18n, "providers.cliSessionAuth")}</span>
                                                        </div>
                                                    </>
                                                }.into_any()
                                            } else {
                                                let vis_txt = p.vision_model.clone().unwrap_or_else(|| "—".to_string());
                                                let emb_txt = p.embedding_model.clone().unwrap_or_else(|| "—".to_string());
                                                let key_txt = p.api_key_preview.clone().unwrap_or_else(|| i18n.t("providers.noApiKey"));
                                                view! {
                                                    <>
                                                        <div class="flex justify-between gap-2">
                                                            <span class="text-muted">{tr!(i18n, "providers.visionModel")}:</span>
                                                            <span class="font-mono">{vis_txt}</span>
                                                        </div>
                                                        <div class="flex justify-between gap-2">
                                                            <span class="text-muted">{tr!(i18n, "providers.embeddingModel")}:</span>
                                                            <span class="font-mono">{emb_txt}</span>
                                                        </div>
                                                        <div class="flex justify-between gap-2">
                                                            <span class="text-muted">{tr!(i18n, "providers.apiKey")}:</span>
                                                            <span class="font-mono">{key_txt}</span>
                                                        </div>
                                                    </>
                                                }.into_any()
                                            }}
                                        </div>

                                        <Show when=move || test_result.get().as_ref().map(|(id, _)| id == &pid_test).unwrap_or(false)>
                                            {move || test_result.get().map(|(_, res)| {
                                                if res.success {
                                                    view! {
                                                        <div class="p-2 text-xs" style="background: var(--success-glow); color: var(--success); border-radius: var(--radius-sm);">
                                                            {i18n.tf("providers.testSuccess", &[("ms", &res.latency_ms.to_string())])}
                                                            {res.response.map(|r| format!(" — {r}")).unwrap_or_default()}
                                                        </div>
                                                    }.into_any()
                                                } else {
                                                    view! {
                                                        <div class="p-2 text-xs" style="background: var(--error-glow); color: var(--error); border-radius: var(--radius-sm);">
                                                            {tr!(i18n, "providers.testFailed")}{": "}{res.error.unwrap_or_default()}
                                                        </div>
                                                    }.into_any()
                                                }
                                            })}
                                        </Show>

                                        <div class="flex items-center gap-2 flex-wrap mt-auto pt-2" style="border-top: 1px solid var(--border-light);">
                                            <Show when=move || auth.can_write()>
                                                {
                                                    let pid_btn = p.id.clone();
                                                    let pid_btn_click = p.id.clone();
                                                    view! {
                                                        <button
                                                            type="button"
                                                            class="btn btn-secondary text-xs"
                                                            disabled=move || testing_id.get().as_deref() == Some(pid_btn.as_str())
                                                            on:click=move |_| {
                                                                let tid = pid_btn_click.clone();
                                                                testing_id.set(Some(tid.clone()));
                                                                spawn_local(async move {
                                                                    if let Ok(r) = api_post_empty::<ProviderTestResultDto>(&format!("/providers/{tid}/test")).await {
                                                                        if test_result.try_get_untracked().is_some() {
                                                                            test_result.set(Some((tid, r)));
                                                                        }
                                                                    }
                                                                    if testing_id.try_get_untracked().is_some() {
                                                                        testing_id.set(None);
                                                                    }
                                                                });
                                                            }
                                                        >
                                                            <Icon kind=IconKind::Play size=12 />
                                                            {tr!(i18n, "providers.testBtn")}
                                                        </button>
                                                    }
                                                }
                                            </Show>
                                            <button
                                                type="button"
                                                class="btn btn-secondary text-xs"
                                                on:click=move |_| {
                                                    let mid = pid_models.clone();
                                                    let mname = pname_models.clone();
                                                    spawn_local(async move {
                                                        match api_get::<DiscoverModelsResponse>(&format!("/providers/{mid}/models")).await {
                                                            Ok(resp) => {
                                                                if models_modal.try_get_untracked().is_some() {
                                                                    models_modal.set(Some((mname, resp.models)));
                                                                }
                                                            }
                                                            Err(e) => {
                                                                if error_msg.try_get_untracked().is_some() {
                                                                    error_msg.set(e);
                                                                }
                                                            }
                                                        }
                                                    });
                                                }
                                            >
                                                <Icon kind=IconKind::List size=12 />
                                                {tr!(i18n, "providers.viewModels")}
                                            </button>
                                            <Show when=move || auth.can_write() && !p_for_default.is_default && !p_for_default.chat_model.trim().is_empty()>
                                                {
                                                    let pid_def_c = pid_default.clone();
                                                    view! {
                                                        <button
                                                            type="button"
                                                            class="btn btn-secondary text-xs"
                                                            on:click=move |_| {
                                                                let did = pid_def_c.clone();
                                                                spawn_local(async move {
                                                                    let req = UpdateProviderRequest {
                                                                        is_default: Some(true),
                                                                        apply_to_all_mailboxes: Some(true),
                                                                        ..Default::default()
                                                                    };
                                                                    if api_put_json::<LlmProviderDto, _>(&format!("/providers/{did}"), &req).await.is_ok() {
                                                                        load_providers();
                                                                    }
                                                                });
                                                            }
                                                        >
                                                            {tr!(i18n, "providers.setDefault")}
                                                        </button>
                                                    }
                                                }
                                            </Show>
                                            <Show when=move || {
                                                auth.can_write()
                                                    && p_for_emb_default.provider_kind != ProviderKind::AgyCli
                                                    && p_for_emb_default.embedding_model.is_some()
                                                    && !p_for_emb_default.is_embedding_default
                                            }>
                                                {
                                                    let pid_emb_c = pid_emb_default.clone();
                                                    view! {
                                                        <button
                                                            type="button"
                                                            class="btn btn-secondary text-xs"
                                                            on:click=move |_| {
                                                                let eid = pid_emb_c.clone();
                                                                spawn_local(async move {
                                                                    let req = UpdateProviderRequest {
                                                                        is_embedding_default: Some(true),
                                                                        ..Default::default()
                                                                    };
                                                                    if api_put_json::<LlmProviderDto, _>(&format!("/providers/{eid}"), &req).await.is_ok() {
                                                                        load_providers();
                                                                    }
                                                                });
                                                            }
                                                        >
                                                            {tr!(i18n, "providers.setEmbeddingDefault")}
                                                        </button>
                                                    }
                                                }
                                            </Show>
                                            <Show when=move || auth.can_write()>
                                                {
                                                    let p_edit_c = p_for_edit.clone();
                                                    let pid_del_c = pid_del.clone();
                                                    let pname_del_c = pname_del.clone();
                                                    view! {
                                                        <>
                                                            <button
                                                                type="button"
                                                                class="btn btn-secondary text-xs"
                                                                on:click=move |_| open_edit_modal.run(p_edit_c.clone())
                                                            >
                                                                <Icon kind=IconKind::Edit size=12 />
                                                                {tr!(i18n, "common.edit")}
                                                            </button>
                                                            <button
                                                                type="button"
                                                                class="btn btn-outline-danger text-xs"
                                                                on:click=move |_| {
                                                                    let msg = i18n.tf("providers.confirmDelete", &[("name", &pname_del_c)]);
                                                                    let ok = web_sys::window()
                                                                        .and_then(|w| w.confirm_with_message(&msg).ok())
                                                                        .unwrap_or(false);
                                                                    if ok {
                                                                        let del_id = pid_del_c.clone();
                                                                        spawn_local(async move {
                                                                            match api_delete::<Value>(&format!("/providers/{del_id}")).await {
                                                                                Ok(_) => {
                                                                                    if banner_msg.try_get_untracked().is_some() {
                                                                                        banner_msg.set(i18n.t("providers.deletedMsg"));
                                                                                    }
                                                                                    load_providers();
                                                                                }
                                                                                Err(e) => {
                                                                                    if error_msg.try_get_untracked().is_some() {
                                                                                        error_msg.set(e);
                                                                                    }
                                                                                }
                                                                            }
                                                                        });
                                                                    }
                                                                }
                                                            >
                                                                <Icon kind=IconKind::Trash size=12 />
                                                            </button>
                                                        </>
                                                    }
                                                }
                                            </Show>
                                        </div>
                                    </div>
                                }
                            }
                        />
                    </div>
                </Show>
            </Show>

            // Max Parallel AI Tasks (Queue Concurrency Controls)
            <div class="glass-panel p-4 flex-col gap-3">
                <div>
                    <div class="font-semibold text-sm flex items-center gap-2">
                        <Icon kind=IconKind::Sliders size=16 style="color: var(--accent-primary);" />
                        {tr!(i18n, "providers.parallelTitle")}
                    </div>
                    <p class="text-xs text-muted m-0 mt-1">
                        {tr!(i18n, "providers.parallelSubtitle")}
                    </p>
                </div>

                {move || {
                    let qr = queue_report.get();
                    let lanes = [
                        (
                            QueueLane::Generation,
                            i18n.t("providers.parallelGenerationLabel"),
                            i18n.t("providers.parallelGenerationDesc"),
                            qr.generation_concurrency,
                        ),
                        (
                            QueueLane::Embedding,
                            i18n.t("providers.parallelEmbeddingLabel"),
                            i18n.t("providers.parallelEmbeddingDesc"),
                            qr.embedding_concurrency,
                        ),
                        (
                            QueueLane::OcrVision,
                            i18n.t("providers.parallelVisionLabel"),
                            i18n.t("providers.parallelVisionDesc"),
                            qr.ocr_vision_concurrency,
                        ),
                    ];
                    view! {
                        <div style="display: grid; grid-template-columns: repeat(auto-fit, minmax(220px, 1fr)); gap: 0.75rem;">
                            {lanes
                                .into_iter()
                                .map(|(lane, label_text, desc_text, limit)| {
                                    let dec_limit = limit.saturating_sub(1).max(1);
                                    let inc_limit = (limit + 1).min(16);
                                    view! {
                                        <div
                                            class="p-3 flex items-center justify-between gap-3"
                                            style="background: var(--bg-tertiary); border: 1px solid var(--border-color); border-radius: var(--radius-md);"
                                        >
                                            <div class="flex-col gap-1 min-w-0">
                                                <div class="font-semibold text-xs">{label_text}</div>
                                                <div class="text-xs text-muted">{desc_text}</div>
                                            </div>
                                            <Show
                                                when=move || auth.is_admin()
                                                fallback=move || view! {
                                                    <span class="badge badge-accent font-mono">
                                                        {i18n.tf("aiQueue.maxParallelBadge", &[("limit", &limit.to_string())])}
                                                    </span>
                                                }
                                            >
                                                <div
                                                    class="inline-flex items-center gap-1 shrink-0"
                                                    style="background: var(--bg-secondary); border: 1px solid var(--border-color); border-radius: var(--radius-full); padding: 2px 6px;"
                                                >
                                                    <button
                                                        type="button"
                                                        class="btn btn-ghost text-xs"
                                                        style="padding: 2px 8px; min-height: 24px; line-height: 1;"
                                                        title=move || i18n.t("aiQueue.decreaseLimit")
                                                        disabled={move || updating_queue_lane.get().is_some() || limit <= 1}
                                                        on:click=move |_| update_queue_concurrency(lane, dec_limit)
                                                    >
                                                        {"−"}
                                                    </button>
                                                    <span class="text-sm font-mono font-bold px-2">
                                                        {limit}
                                                    </span>
                                                    <button
                                                        type="button"
                                                        class="btn btn-ghost text-xs"
                                                        style="padding: 2px 8px; min-height: 24px; line-height: 1;"
                                                        title=move || i18n.t("aiQueue.increaseLimit")
                                                        disabled={move || updating_queue_lane.get().is_some() || limit >= 16}
                                                        on:click=move |_| update_queue_concurrency(lane, inc_limit)
                                                    >
                                                        {"+"}
                                                    </button>
                                                </div>
                                            </Show>
                                        </div>
                                    }
                                })
                                .collect_view()}
                        </div>
                    }
                }}

                <div class="text-xs text-muted flex items-center gap-2">
                    <Icon kind=IconKind::Info size=13 style="color: var(--accent-primary); flex-shrink: 0;" />
                    <span>{tr!(i18n, "providers.parallelLocalHint")}</span>
                </div>
            </div>

            // Provider Models Modal
            <Show when=move || models_modal.get().is_some()>
                <div class="modal-backdrop-resp">
                    <div class="glass-panel modal-panel-resp" style="width: 580px;">
                        <div class="modal-header-resp">
                            <h3 class="m-0">
                                {move || models_modal.get().map(|(n, _)| format!("{} — {n}", i18n.t("providers.modelsTitle"))).unwrap_or_default()}
                            </h3>
                            <button type="button" class="btn btn-ghost" on:click=move |_| models_modal.set(None)>
                                <Icon kind=IconKind::X size=18 />
                            </button>
                        </div>
                        <div class="modal-body-resp">
                            <div class="flex-col gap-2">
                                {move || models_modal.get().map(|(_, list)| {
                                    list.into_iter().map(|m| {
                                        let has_efforts = m.effort_adjustable && !m.available_efforts.is_empty();
                                        let is_fixed_cli = !m.effort_adjustable && m.display_name.is_some();
                                        let effort_summary = if has_efforts {
                                            Some(
                                                m.available_efforts
                                                    .iter()
                                                    .map(|e| format_thinking_effort_label(e))
                                                    .collect::<Vec<_>>()
                                                    .join(" · "),
                                            )
                                        } else {
                                            None
                                        };
                                        view! {
                                            <div class="flex items-center justify-between gap-2 p-2" style="background: var(--bg-tertiary); border-radius: var(--radius-sm);">
                                                <div class="flex-col" style="min-width: 0;">
                                                    {m.display_name.clone().map(|dn| view! {
                                                        <span class="text-xs font-semibold">{dn}</span>
                                                    })}
                                                    <span class="font-mono text-xs text-muted">{m.id}</span>
                                                </div>
                                                <div class="flex items-center gap-2 flex-wrap justify-end">
                                                    {effort_summary.map(|eff| view! {
                                                        <span class="badge badge-accent">{eff}</span>
                                                    })}
                                                    {is_fixed_cli.then(|| view! {
                                                        <span class="badge badge-muted">{tr!(i18n, "providers.effortFixed")}</span>
                                                    })}
                                                    <span class="badge badge-muted">{m.kind}</span>
                                                    <Show when=move || m.loaded>
                                                        <span class="badge badge-success">{tr!(i18n, "providers.modelLoaded")}</span>
                                                    </Show>
                                                </div>
                                            </div>
                                        }
                                    }).collect_view()
                                })}
                            </div>
                        </div>
                    </div>
                </div>
            </Show>

            // Add / Edit Provider Modal
            <Show when=move || form_open.get()>
                <div class="modal-backdrop-resp">
                    <div class="glass-panel modal-panel-resp" style="width: 760px;">
                        <div class="modal-header-resp">
                            <h3 class="m-0">
                                {move || if editing_id.get().is_some() { i18n.t("providers.editProvider") } else { i18n.t("providers.addProvider") }}
                            </h3>
                            <button
                                type="button"
                                class="btn btn-ghost"
                                on:click=move |_| form_open.set(false)
                            >
                                <Icon kind=IconKind::X size=18 />
                            </button>
                        </div>

                        <form
                            on:submit=on_save_provider
                            style="display: flex; flex-direction: column; flex: 1; min-height: 0; overflow: hidden;"
                        >
                            <div class="modal-body-resp flex-col gap-4">
                            <div style="display: grid; grid-template-columns: repeat(auto-fit, minmax(220px, 1fr)); gap: 0.75rem;">
                                <div>
                                    <label class="input-label">{tr!(i18n, "providers.nameLabel")}</label>
                                    <input
                                        type="text"
                                        required
                                        class="input-field"
                                        placeholder=move || {
                                            if f_kind.get() == ProviderKind::AgyCli {
                                                "Antigravity CLI".to_string()
                                            } else {
                                                "Local Ollama".to_string()
                                            }
                                        }
                                        prop:value=move || f_name.get()
                                        on:input=move |ev| f_name.set(event_target_value(&ev))
                                    />
                                </div>
                                <div>
                                    <label class="input-label">{tr!(i18n, "providers.kind")}</label>
                                    <CustomSelect
                                        icon=IconKind::Cpu
                                        options=Signal::derive(move || {
                                            vec![
                                                SelectOption::new("agy_cli", i18n.t("providers.kindAgyCli")),
                                                SelectOption::new("ollama", "Ollama"),
                                                SelectOption::new("lmstudio", "LM Studio"),
                                                SelectOption::new("openai", "OpenAI"),
                                                SelectOption::new("groq", "Groq"),
                                                SelectOption::new("together", "Together AI"),
                                                SelectOption::new("custom", "Custom OpenAI-Compatible"),
                                            ]
                                        })
                                        value=Signal::derive(move || f_kind.get().as_str().to_string())
                                        on_change=Callback::new(move |val: String| {
                                            if let Ok(k) = ProviderKind::from_str(&val) {
                                                let prev_kind = f_kind.get_untracked();
                                                f_kind.set(k);
                                                discovered.set(DiscoverModelsResponse::default());
                                                discover_error.set(String::new());
                                                manual_effort_info.set(None);
                                                f_thinking_effort.set(String::new());

                                                let cur_url = f_base_url.get_untracked();
                                                let switched_cli_mode =
                                                    prev_kind.is_cli() != k.is_cli();

                                                if switched_cli_mode
                                                    || (editing_id.get_untracked().is_none()
                                                        && !f_url_customized.get_untracked())
                                                {
                                                    let def_url = default_url_for_kind(k).to_string();
                                                    f_base_url.set(def_url.clone());
                                                    f_url_customized.set(false);
                                                    if k == ProviderKind::AgyCli {
                                                        if f_name.get_untracked().trim().is_empty() {
                                                            f_name.set("Antigravity CLI".to_string());
                                                        }
                                                        f_chat_model.set(String::new());
                                                    }
                                                    run_discover.run((
                                                        def_url,
                                                        k,
                                                        f_api_key.get_untracked(),
                                                    ));
                                                } else {
                                                    run_discover.run((
                                                        cur_url,
                                                        k,
                                                        f_api_key.get_untracked(),
                                                    ));
                                                }
                                            }
                                        })
                                    />
                                </div>
                            </div>

                            <div>
                                <div class="flex items-center justify-between mb-1">
                                    <label class="input-label m-0">
                                        {move || if f_kind.get() == ProviderKind::AgyCli {
                                            i18n.t("providers.cliExecutable")
                                        } else {
                                            i18n.t("providers.baseUrl")
                                        }}
                                    </label>
                                    <button
                                        type="button"
                                        class="btn btn-secondary text-xs"
                                        disabled=move || discovering.get()
                                        on:click=move |_| run_discover.run((f_base_url.get(), f_kind.get(), f_api_key.get()))
                                    >
                                        <Icon
                                            kind=IconKind::RefreshCw
                                            size=12
                                            class=if discovering.get() { "animate-spin" } else { "" }
                                        />
                                        {move || if discovering.get() { i18n.t("providers.discovering") } else { i18n.t("providers.discoverModels") }}
                                    </button>
                                </div>
                                {move || if f_kind.get() == ProviderKind::AgyCli {
                                    view! {
                                        <input
                                            type="text"
                                            required
                                            class="input-field font-mono"
                                            placeholder=move || i18n.t("providers.cliExecutablePlaceholder")
                                            prop:value=move || f_base_url.get()
                                            on:input=move |ev| {
                                                let val = event_target_value(&ev);
                                                f_url_customized.set(true);
                                                f_base_url.set(val.clone());
                                                run_discover.run((val, ProviderKind::AgyCli, String::new()));
                                            }
                                        />
                                    }.into_any()
                                } else {
                                    view! {
                                        <input
                                            type="url"
                                            required
                                            class="input-field"
                                            prop:value=move || f_base_url.get()
                                            on:input=move |ev| {
                                                let val = event_target_value(&ev);
                                                f_url_customized.set(true);
                                                f_base_url.set(val.clone());
                                                run_discover.run((val, f_kind.get_untracked(), f_api_key.get_untracked()));
                                            }
                                        />
                                    }.into_any()
                                }}
                                <Show when=move || matches!(f_kind.get(), ProviderKind::Lmstudio | ProviderKind::Ollama)>
                                    <div class="text-xs text-muted mt-1">
                                        {tr!(i18n, "providers.localServerHint")}
                                    </div>
                                </Show>
                                <Show when=move || !discovered.get().models.is_empty()>
                                    <div class="text-xs mt-1" style="color: var(--success);">
                                        {move || i18n.tf("providers.discoverSuccess", &[("count", &discovered.get().models.len().to_string())])}
                                    </div>
                                </Show>
                                <Show when=move || !discover_error.get().is_empty()>
                                    <div class="text-xs mt-1" style="color: var(--warning);">
                                        {move || discover_error.get()}
                                    </div>
                                </Show>
                            </div>

                            {move || if f_kind.get() == ProviderKind::AgyCli {
                                view! {
                                    <div class="p-3 text-xs text-secondary" style="background: var(--bg-tertiary); border: 1px solid var(--border-color); border-radius: var(--radius-md);">
                                        {tr!(i18n, "providers.cliAuthHint")}
                                    </div>
                                }.into_any()
                            } else {
                                view! {
                                    <div>
                                        <label class="input-label">{tr!(i18n, "providers.apiKeyOptional")}</label>
                                        <input
                                            type="password"
                                            class="input-field"
                                            placeholder=move || {
                                                if let Some(prev) = f_api_key_preview.get() {
                                                    i18n.tf("providers.apiKeyMasked", &[("preview", &prev)])
                                                } else {
                                                    i18n.t("providers.apiKeyKeepBlank")
                                                }
                                            }
                                            prop:value=move || f_api_key.get()
                                            on:input=move |ev| {
                                                let v = event_target_value(&ev);
                                                f_api_key.set(v.clone());
                                                if !v.trim().is_empty() {
                                                    f_clear_api_key.set(false);
                                                }
                                            }
                                        />
                                        <Show when=move || f_has_existing_key.get()>
                                            <label class="flex items-center gap-2 text-xs text-secondary mt-1">
                                                <input
                                                    type="checkbox"
                                                    prop:checked=move || f_clear_api_key.get()
                                                    on:change=move |ev| f_clear_api_key.set(event_target_checked(&ev))
                                                />
                                                {tr!(i18n, "providers.clearApiKey")}
                                            </label>
                                        </Show>
                                    </div>
                                }.into_any()
                            }}

                            <div class="flex items-center justify-between">
                                <span class="text-xs text-muted">{tr!(i18n, "providers.manualModelHint")}</span>
                                <label class="flex items-center gap-1 text-xs text-secondary">
                                    <input
                                        type="checkbox"
                                        prop:checked=move || f_manual_models.get()
                                        on:change=move |ev| f_manual_models.set(event_target_checked(&ev))
                                    />
                                    {tr!(i18n, "providers.manualEntry")}
                                </label>
                            </div>

                            {move || if f_kind.get() == ProviderKind::AgyCli {
                                view! {
                                    <div style="display: grid; grid-template-columns: repeat(auto-fit, minmax(240px, 1fr)); gap: 0.75rem;">
                                        <div>
                                            <label class="input-label">{tr!(i18n, "providers.chatModel")}</label>
                                            {move || {
                                                let disc_models = discovered.get().models;
                                                if !f_manual_models.get() && !disc_models.is_empty() {
                                                    let models_for_opts = disc_models.clone();
                                                    let models_for_change = disc_models;
                                                    view! {
                                                        <CustomSelect
                                                            placeholder=Signal::derive(move || i18n.t("providers.selectModel"))
                                                            options=Signal::derive(move || {
                                                                let mut v = vec![SelectOption::new("", i18n.t("providers.selectModel"))];
                                                                for m in &models_for_opts {
                                                                    let label = match &m.display_name {
                                                                        Some(dn) if !dn.trim().is_empty() => format!("{dn} — {}", m.id),
                                                                        _ => m.id.clone(),
                                                                    };
                                                                    v.push(SelectOption::new(m.id.clone(), label));
                                                                }
                                                                v
                                                            })
                                                            value=f_chat_model
                                                            on_change=Callback::new(move |v: String| {
                                                                f_chat_model.set(v.clone());
                                                                if let Some(m) = models_for_change.iter().find(|m| m.id == v) {
                                                                    reconcile_selected_effort(m.effort_adjustable, &m.available_efforts);
                                                                } else if !v.trim().is_empty() {
                                                                    run_probe_effort.run((f_base_url.get_untracked(), v));
                                                                }
                                                            })
                                                        />
                                                    }.into_any()
                                                } else {
                                                    view! {
                                                        <input
                                                            type="text"
                                                            required
                                                            class="input-field font-mono"
                                                            placeholder=move || i18n.t("providers.selectModel")
                                                            prop:value=move || f_chat_model.get()
                                                            on:input=move |ev| {
                                                                let v = event_target_value(&ev);
                                                                f_chat_model.set(v.clone());
                                                                run_probe_effort.run((f_base_url.get_untracked(), v));
                                                            }
                                                        />
                                                    }.into_any()
                                                }
                                            }}
                                        </div>

                                        <div>
                                            <label class="input-label">{tr!(i18n, "providers.thinkingEffort")}</label>
                                            {move || {
                                                let selected_model = f_chat_model.get().trim().to_string();
                                                let disc = discovered.get();
                                                let capability: Option<(bool, Option<String>, Vec<String>)> = disc
                                                    .models
                                                    .iter()
                                                    .find(|m| m.id == selected_model)
                                                    .map(|m| {
                                                        (
                                                            m.effort_adjustable,
                                                            m.default_effort.clone(),
                                                            m.available_efforts.clone(),
                                                        )
                                                    })
                                                    .or_else(|| {
                                                        manual_effort_info
                                                            .get()
                                                            .filter(|info| info.model == selected_model)
                                                            .map(|info| {
                                                                (info.adjustable, info.current, info.available)
                                                            })
                                                    });

                                                match capability {
                                                    Some((true, default_tier, avail)) if !avail.is_empty() => {
                                                        let def_label = match default_tier {
                                                            Some(ref t) if !t.is_empty() => i18n.tf(
                                                                "providers.effortDefaultWithTier",
                                                                &[("tier", &format_thinking_effort_label(t))],
                                                            ),
                                                            _ => i18n.t("providers.effortDefault"),
                                                        };
                                                        view! {
                                                            <CustomSelect
                                                                align_right=true
                                                                options=Signal::derive(move || {
                                                                    let mut opts = vec![SelectOption::new("", def_label.clone())];
                                                                    for tier in &avail {
                                                                        opts.push(SelectOption::new(
                                                                            tier.clone(),
                                                                            format_thinking_effort_label(tier),
                                                                        ));
                                                                    }
                                                                    opts
                                                                })
                                                                value=f_thinking_effort
                                                                on_change=Callback::new(move |v: String| f_thinking_effort.set(v))
                                                            />
                                                        }.into_any()
                                                    }
                                                    Some((false, _, _)) => view! {
                                                        <input
                                                            type="text"
                                                            disabled
                                                            class="input-field text-muted"
                                                            prop:value=move || i18n.t("providers.effortFixed")
                                                        />
                                                    }.into_any(),
                                                    _ => view! {
                                                        <input
                                                            type="text"
                                                            disabled
                                                            class="input-field text-muted"
                                                            prop:value=move || {
                                                                if discovering.get() || probing_effort.get() {
                                                                    i18n.t("providers.effortChecking")
                                                                } else {
                                                                    i18n.t("providers.selectModel")
                                                                }
                                                            }
                                                        />
                                                    }.into_any(),
                                                }
                                            }}
                                        </div>
                                    </div>
                                }.into_any()
                            } else {
                                view! {
                                    <div class="flex-col gap-2">
                                        <div style="display: grid; grid-template-columns: repeat(auto-fit, minmax(220px, 1fr)); gap: 0.75rem;">
                                            <div>
                                                <label class="input-label">{tr!(i18n, "providers.chatModel")}</label>
                                                {move || {
                                                    let llm_opts = discovered.get().llm_models;
                                                    if !f_manual_models.get() && !llm_opts.is_empty() {
                                                        view! {
                                                            <CustomSelect
                                                                placeholder=Signal::derive(move || i18n.t("providers.selectModel"))
                                                                options=Signal::derive({
                                                                    let list = llm_opts.clone();
                                                                    move || {
                                                                        let mut v = vec![SelectOption::new("", "—")];
                                                                        for m in &list {
                                                                            v.push(SelectOption::new(m.clone(), m.clone()));
                                                                        }
                                                                        v
                                                                    }
                                                                })
                                                                value=f_chat_model
                                                                on_change=Callback::new(move |v: String| {
                                                                    if v.trim().is_empty() {
                                                                        f_is_default.set(false);
                                                                    }
                                                                    f_chat_model.set(v);
                                                                })
                                                            />
                                                        }.into_any()
                                                    } else {
                                                        view! {
                                                            <input
                                                                type="text"
                                                                class="input-field"
                                                                placeholder="qwen2.5:14b"
                                                                prop:value=move || f_chat_model.get()
                                                                on:input=move |ev| {
                                                                    let v = event_target_value(&ev);
                                                                    if v.trim().is_empty() {
                                                                        f_is_default.set(false);
                                                                    }
                                                                    f_chat_model.set(v);
                                                                }
                                                            />
                                                        }.into_any()
                                                    }
                                                }}
                                            </div>
                                            <div>
                                                <label class="input-label">{tr!(i18n, "providers.embeddingModel")}</label>
                                                {move || {
                                                    let emb_opts = discovered.get().embedding_models;
                                                    if !f_manual_models.get() && !emb_opts.is_empty() {
                                                        view! {
                                                            <CustomSelect
                                                                align_right=true
                                                                options=Signal::derive({
                                                                    let list = emb_opts.clone();
                                                                    move || {
                                                                        let mut v = vec![SelectOption::new("", "—")];
                                                                        for m in &list {
                                                                            v.push(SelectOption::new(m.clone(), m.clone()));
                                                                        }
                                                                        v
                                                                    }
                                                                })
                                                                value=f_embedding_model
                                                                on_change=Callback::new(move |v: String| {
                                                                    if v.trim().is_empty() {
                                                                        f_is_embedding_default.set(false);
                                                                    }
                                                                    f_embedding_model.set(v);
                                                                })
                                                            />
                                                        }.into_any()
                                                    } else {
                                                        view! {
                                                            <input
                                                                type="text"
                                                                class="input-field"
                                                                placeholder="text-embedding-nomic-embed-text-v1.5"
                                                                prop:value=move || f_embedding_model.get()
                                                                on:input=move |ev| {
                                                                    let v = event_target_value(&ev);
                                                                    if v.trim().is_empty() {
                                                                        f_is_embedding_default.set(false);
                                                                    }
                                                                    f_embedding_model.set(v);
                                                                }
                                                            />
                                                        }.into_any()
                                                    }
                                                }}
                                            </div>
                                        </div>
                                        <div class="text-xs text-muted">{tr!(i18n, "providers.embeddingOnlyHint")}</div>
                                    </div>
                                }.into_any()
                            }}

                            <div>
                                <button
                                    type="button"
                                    class="btn btn-secondary btn-xs rounded-full"
                                    on:click=move |_| show_advanced_tuning.update(|v| *v = !*v)
                                >
                                    <Icon
                                        kind=if show_advanced_tuning.get() { IconKind::ChevronDown } else { IconKind::ChevronRight }
                                        size=13
                                    />
                                    {tr!(i18n, "settings.advancedOptions")}
                                </button>
                            </div>

                            <Show when=move || show_advanced_tuning.get()>
                                <div
                                    class="p-3 flex-col gap-3"
                                    style="border-radius: var(--radius-md); background: var(--bg-tertiary); border: 1px solid var(--border-color);"
                                >
                                    <Show when=move || { f_kind.get() != ProviderKind::AgyCli }>
                                        <div style="display: grid; grid-template-columns: repeat(auto-fit, minmax(200px, 1fr)); gap: 0.75rem;">
                                            <div>
                                                <label class="input-label">{tr!(i18n, "providers.visionModel")}</label>
                                                {move || {
                                                    let vis_opts = discovered.get().vision_models;
                                                    if !f_manual_models.get() && !vis_opts.is_empty() {
                                                        view! {
                                                            <CustomSelect
                                                                options=Signal::derive({
                                                                    let list = vis_opts.clone();
                                                                    move || {
                                                                        let mut v = vec![SelectOption::new("", "—")];
                                                                        for m in &list {
                                                                            v.push(SelectOption::new(m.clone(), m.clone()));
                                                                        }
                                                                        v
                                                                    }
                                                                })
                                                                value=f_vision_model
                                                                on_change=Callback::new(move |v: String| f_vision_model.set(v))
                                                            />
                                                        }.into_any()
                                                    } else {
                                                        view! {
                                                            <input
                                                                type="text"
                                                                class="input-field"
                                                                placeholder="qwen2.5vl:7b"
                                                                prop:value=move || f_vision_model.get()
                                                                on:input=move |ev| f_vision_model.set(event_target_value(&ev))
                                                            />
                                                        }.into_any()
                                                    }
                                                }}
                                            </div>
                                        </div>
                                    </Show>

                                    <div style="display: grid; grid-template-columns: repeat(auto-fit, minmax(140px, 1fr)); gap: 0.75rem;">
                                        <div>
                                            <label class="input-label">{tr!(i18n, "providers.temperature")}</label>
                                            <input
                                                type="number"
                                                step="0.05"
                                                min="0"
                                                max="2"
                                                class="input-field"
                                                prop:value=move || f_temperature.get()
                                                on:input=move |ev| f_temperature.set(event_target_value(&ev))
                                            />
                                        </div>
                                        <div>
                                            <label class="input-label">{tr!(i18n, "providers.timeoutSecs")}</label>
                                            <input
                                                type="number"
                                                min="5"
                                                max="3600"
                                                class="input-field"
                                                prop:value=move || f_timeout_secs.get()
                                                on:input=move |ev| f_timeout_secs.set(event_target_value(&ev))
                                            />
                                        </div>
                                        <div>
                                            <label class="input-label">{tr!(i18n, "providers.maxRetries")}</label>
                                            <input
                                                type="number"
                                                min="0"
                                                max="10"
                                                class="input-field"
                                                prop:value=move || f_max_retries.get()
                                                on:input=move |ev| f_max_retries.set(event_target_value(&ev))
                                            />
                                        </div>
                                    </div>
                                </div>
                            </Show>

                            <div class="flex-col gap-2">
                                <label class="flex items-center gap-2 text-sm">
                                    <input
                                        type="checkbox"
                                        disabled=move || f_chat_model.get().trim().is_empty()
                                        prop:checked=move || f_is_default.get() && !f_chat_model.get().trim().is_empty()
                                        on:change=move |ev| {
                                            let checked = event_target_checked(&ev);
                                            let was_checked = f_is_default.get_untracked();
                                            f_is_default.set(checked);
                                            if !was_checked && checked {
                                                f_apply_to_all_mailboxes.set(true);
                                            }
                                        }
                                    />
                                    {tr!(i18n, "providers.setDefault")}
                                </label>
                                <Show when=move || f_is_default.get() && !f_chat_model.get().trim().is_empty()>
                                    <label class="flex items-center gap-2 text-xs text-secondary" style="padding-left: 1.5rem;">
                                        <input
                                            type="checkbox"
                                            prop:checked=move || f_apply_to_all_mailboxes.get()
                                            on:change=move |ev| f_apply_to_all_mailboxes.set(event_target_checked(&ev))
                                        />
                                        {tr!(i18n, "providers.applyToAllMailboxes")}
                                    </label>
                                </Show>
                                <Show when=move || f_kind.get() != ProviderKind::AgyCli>
                                    <label class="flex items-center gap-2 text-sm">
                                        <input
                                            type="checkbox"
                                            disabled=move || f_embedding_model.get().trim().is_empty()
                                            prop:checked=move || f_is_embedding_default.get() && !f_embedding_model.get().trim().is_empty()
                                            on:change=move |ev| f_is_embedding_default.set(event_target_checked(&ev))
                                        />
                                        {tr!(i18n, "providers.useAsEmbeddingProvider")}
                                    </label>
                                </Show>
                            </div>
                            </div>

                            <div class="modal-footer-resp">
                                <button
                                    type="button"
                                    class="btn btn-secondary text-xs rounded-full"
                                    on:click=move |_| form_open.set(false)
                                >
                                    {tr!(i18n, "common.cancel")}
                                </button>
                                <button type="submit" class="btn btn-primary text-xs rounded-full" disabled=move || saving.get()>
                                    {move || if saving.get() { i18n.t("common.saving") } else { i18n.t("common.save") }}
                                </button>
                            </div>
                        </form>
                    </div>
                </div>
            </Show>
        </div>
    }
}
