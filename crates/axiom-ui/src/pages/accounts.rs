use crate::api::{api_get, api_post_empty, api_post_json, api_put_json, format_tr_datetime};
use crate::components::folder_selector_modal::FolderSelectorModal;
use crate::components::select::{CustomSelect, SelectOption};
use crate::context::use_auth;
use crate::i18n::use_i18n;
use crate::icons::{Icon, IconKind};
use axiom_shared::{
    AccountTestResultDto, AccountType, CreateAccountRequest, EmailAccountDto, GmailAuthUrlRequest,
    GmailAuthUrlResponse, GmailExchangeRequest, GmailExchangeResponse, LlmProviderDto,
    MicrosoftDeviceCodeRequest, MicrosoftDeviceCodeResponse, MicrosoftPollRequest,
    MicrosoftPollResponse, OwaLoginRequest, OwaLoginResponse, SyncAccountResponse,
    TestAccountCredentialsRequest, UpdateAccountRequest,
};
use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use serde_json::json;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use wasm_bindgen_futures::spawn_local;

#[component]
pub fn AccountsPage(#[prop(default = false)] embedded: bool) -> impl IntoView {
    let i18n = use_i18n();
    let auth = use_auth();

    let accounts = RwSignal::new(Vec::<EmailAccountDto>::new());
    let providers = RwSignal::new(Vec::<LlmProviderDto>::new());
    let loading = RwSignal::new(true);
    let banner = RwSignal::new(Option::<(bool, String)>::None);
    let syncing_id = RwSignal::new(Option::<String>::None);
    let owa_logging_in_id = RwSignal::new(Option::<String>::None);
    let folder_modal_account = RwSignal::new(Option::<EmailAccountDto>::None);

    // Add / Edit form modal state
    let form_open = RwSignal::new(false);
    let edit_id = RwSignal::new(Option::<String>::None);
    let form_type = RwSignal::new(AccountType::Imap);
    let email_addr = RwSignal::new(String::new());
    let display_name = RwSignal::new(String::new());
    let imap_host = RwSignal::new(String::new());
    let imap_port = RwSignal::new("993".to_string());
    let imap_user = RwSignal::new(String::new());
    let imap_pass = RwSignal::new(String::new());
    let imap_tls = RwSignal::new(true);
    let smtp_host = RwSignal::new(String::new());
    let smtp_port = RwSignal::new("587".to_string());
    let smtp_user = RwSignal::new(String::new());
    let smtp_pass = RwSignal::new(String::new());
    let smtp_tls = RwSignal::new(true);
    let owa_url = RwSignal::new("https://outlook.office.com/mail/".to_string());
    let initial_sync_days = RwSignal::new(30u32);
    let poll_interval_secs = RwSignal::new(60u32);
    let two_way_sync = RwSignal::new(false);
    let auto_draft_replies = RwSignal::new(false);
    let custom_prompt = RwSignal::new(String::new());
    let llm_provider_id = RwSignal::new(String::new());
    let testing_creds = RwSignal::new(false);
    let saving_form = RwSignal::new(false);
    let show_advanced = RwSignal::new(false);
    let form_status = RwSignal::new(Option::<(bool, String)>::None);

    // MS Device Code flow state
    let ms_modal_open = RwSignal::new(false);
    let ms_device_code = RwSignal::new(Option::<MicrosoftDeviceCodeResponse>::None);
    let ms_polling = RwSignal::new(false);
    let ms_cancel = StoredValue::new_local(Arc::new(AtomicBool::new(false)));

    on_cleanup(move || {
        ms_cancel.get_value().store(true, Ordering::SeqCst);
    });

    // Gmail OAuth modal state
    let gmail_modal_open = RwSignal::new(false);
    let gmail_auth_url = RwSignal::new(Option::<String>::None);
    let gmail_state = RwSignal::new(Option::<String>::None);
    let gmail_code = RwSignal::new(String::new());
    let gmail_client_id = RwSignal::new(String::new());
    let gmail_client_secret = RwSignal::new(String::new());
    let gmail_busy = RwSignal::new(false);

    let reload_data = Callback::new(move |_: ()| {
        loading.set(true);
        spawn_local(async move {
            if let Ok(list) = api_get::<Vec<EmailAccountDto>>("/accounts").await {
                if accounts.try_get_untracked().is_some() {
                    accounts.set(list);
                }
            }
            if let Ok(provs) = api_get::<Vec<LlmProviderDto>>("/providers").await {
                if providers.try_get_untracked().is_some() {
                    providers.set(provs);
                }
            }
            if loading.try_get_untracked().is_some() {
                loading.set(false);
            }
        });
    });

    Effect::new(move |_| {
        reload_data.run(());
    });

    let open_new_form = move |_| {
        edit_id.set(None);
        form_type.set(AccountType::OwaCdp);
        email_addr.set(String::new());
        display_name.set(String::new());
        imap_host.set(String::new());
        imap_port.set("993".to_string());
        imap_user.set(String::new());
        imap_pass.set(String::new());
        imap_tls.set(true);
        smtp_host.set(String::new());
        smtp_port.set("587".to_string());
        smtp_user.set(String::new());
        smtp_pass.set(String::new());
        smtp_tls.set(true);
        owa_url.set("https://outlook.office.com/mail/".to_string());
        initial_sync_days.set(30);
        poll_interval_secs.set(60);
        two_way_sync.set(false);
        auto_draft_replies.set(false);
        custom_prompt.set(String::new());
        llm_provider_id.set(String::new());
        show_advanced.set(false);
        form_status.set(None);
        form_open.set(true);
    };

    let open_edit_form = move |acct: EmailAccountDto| {
        edit_id.set(Some(acct.id.clone()));
        form_type.set(acct.provider_type);
        email_addr.set(acct.email_address.clone());
        display_name.set(acct.display_name.clone());
        imap_host.set(String::new());
        imap_port.set("993".to_string());
        imap_user.set(String::new());
        imap_pass.set(String::new());
        imap_tls.set(true);
        smtp_host.set(String::new());
        smtp_port.set("587".to_string());
        smtp_user.set(String::new());
        smtp_pass.set(String::new());
        smtp_tls.set(true);
        owa_url.set(String::new());
        initial_sync_days.set(acct.initial_sync_days);
        poll_interval_secs.set(acct.poll_interval_secs);
        two_way_sync.set(acct.two_way_sync);
        auto_draft_replies.set(acct.auto_draft_replies);
        let has_custom_prompt = acct
            .custom_prompt
            .as_deref()
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false);
        let has_llm_override = acct
            .llm_provider_id
            .as_deref()
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false);
        custom_prompt.set(acct.custom_prompt.unwrap_or_default());
        llm_provider_id.set(acct.llm_provider_id.unwrap_or_default());
        show_advanced.set(has_llm_override || has_custom_prompt);
        form_status.set(None);
        form_open.set(true);
    };

    let build_creds_json = move || -> (serde_json::Value, Option<serde_json::Value>) {
        let is_edit = edit_id.get_untracked().is_some();
        match form_type.get_untracked() {
            AccountType::Imap => {
                let host = imap_host.get_untracked().trim().to_string();
                let user = imap_user.get_untracked().trim().to_string();
                let pass = imap_pass.get_untracked();
                let mut creds = serde_json::Map::new();
                if !is_edit || !host.is_empty() {
                    creds.insert("host".to_string(), json!(host));
                }
                if !is_edit || !user.is_empty() {
                    creds.insert("username".to_string(), json!(user));
                }
                if !pass.trim().is_empty() {
                    creds.insert("password".to_string(), json!(pass));
                }
                if !is_edit || !host.is_empty() || !user.is_empty() || !pass.trim().is_empty() {
                    creds.insert(
                        "port".to_string(),
                        json!(imap_port.get_untracked().trim().parse::<u16>().unwrap_or(993)),
                    );
                    creds.insert("tls".to_string(), json!(imap_tls.get_untracked()));
                }

                let sh = smtp_host.get_untracked().trim().to_string();
                let su = smtp_user.get_untracked().trim().to_string();
                let sp = smtp_pass.get_untracked();
                let smtp = if !sh.is_empty()
                    || (is_edit && (!su.is_empty() || !sp.trim().is_empty()))
                {
                    let mut s = serde_json::Map::new();
                    if !is_edit || !sh.is_empty() {
                        s.insert("host".to_string(), json!(sh));
                    }
                    if !is_edit || !su.is_empty() {
                        s.insert("username".to_string(), json!(su));
                    }
                    if !sp.trim().is_empty() {
                        s.insert("password".to_string(), json!(sp));
                    }
                    if !is_edit || !sh.is_empty() {
                        s.insert(
                            "port".to_string(),
                            json!(smtp_port.get_untracked().trim().parse::<u16>().unwrap_or(587)),
                        );
                        s.insert("tls".to_string(), json!(smtp_tls.get_untracked()));
                    }
                    Some(serde_json::Value::Object(s))
                } else {
                    None
                };
                (serde_json::Value::Object(creds), smtp)
            }
            AccountType::OwaCdp => {
                let mut creds = serde_json::Map::new();
                let url = owa_url.get_untracked().trim().to_string();
                if !is_edit || !url.is_empty() {
                    creds.insert("owaUrl".to_string(), json!(url));
                }
                (serde_json::Value::Object(creds), None)
            }
            _ => (json!({}), None),
        }
    };

    let run_test_creds = move |_| {
        let (creds, smtp) = build_creds_json();
        let req = TestAccountCredentialsRequest {
            provider_type: form_type.get_untracked(),
            email_address: Some(email_addr.get_untracked()),
            display_name: Some(display_name.get_untracked()),
            credentials: creds,
            smtp_config: smtp,
        };
        testing_creds.set(true);
        form_status.set(None);
        spawn_local(async move {
            match api_post_json::<AccountTestResultDto, _>("/accounts/test-credentials", &req)
                .await
            {
                Ok(r) => form_status.set(Some((r.success, r.message))),
                Err(e) => form_status.set(Some((false, e))),
            }
            testing_creds.set(false);
        });
    };

    let submit_form = move |_| {
        let (creds, smtp) = build_creds_json();
        let eid_opt = edit_id.get_untracked();
        saving_form.set(true);
        form_status.set(None);

        let llm_raw = llm_provider_id.get_untracked();
        let prompt_raw = custom_prompt.get_untracked();

        if let Some(id) = eid_opt {
            let creds_opt = if creds.as_object().map(|m| m.is_empty()).unwrap_or(false) {
                None
            } else {
                Some(creds)
            };
            let llm_edit = if llm_raw.trim().is_empty() {
                Some(String::new())
            } else {
                Some(llm_raw)
            };
            let prompt_edit = if prompt_raw.trim().is_empty() {
                Some(String::new())
            } else {
                Some(prompt_raw)
            };
            let req = UpdateAccountRequest {
                display_name: Some(display_name.get_untracked()),
                email_address: Some(email_addr.get_untracked()),
                credentials: creds_opt,
                smtp_config: smtp,
                initial_sync_days: Some(initial_sync_days.get_untracked()),
                poll_interval_secs: Some(poll_interval_secs.get_untracked()),
                two_way_sync: Some(two_way_sync.get_untracked()),
                auto_draft_replies: Some(auto_draft_replies.get_untracked()),
                custom_prompt: prompt_edit,
                llm_provider_id: llm_edit,
                ..Default::default()
            };
            spawn_local(async move {
                match api_put_json::<EmailAccountDto, _>(&format!("/accounts/{id}"), &req).await {
                    Ok(_) => {
                        saving_form.set(false);
                        form_open.set(false);
                        reload_data.run(());
                    }
                    Err(e) => {
                        saving_form.set(false);
                        form_status.set(Some((false, e)));
                    }
                }
            });
        } else {
            let llm_id = if llm_raw.trim().is_empty() {
                None
            } else {
                Some(llm_raw)
            };
            let c_prompt = if prompt_raw.trim().is_empty() {
                None
            } else {
                Some(prompt_raw)
            };
            let req = CreateAccountRequest {
                provider_type: form_type.get_untracked(),
                email_address: email_addr.get_untracked(),
                display_name: Some(display_name.get_untracked()),
                credentials: creds,
                smtp_config: smtp,
                selected_folders: Some(vec!["INBOX".to_string()]),
                initial_sync_days: Some(initial_sync_days.get_untracked()),
                poll_interval_secs: Some(poll_interval_secs.get_untracked()),
                two_way_sync: Some(two_way_sync.get_untracked()),
                auto_draft_replies: Some(auto_draft_replies.get_untracked()),
                custom_prompt: c_prompt,
                llm_provider_id: llm_id,
                is_enabled: Some(true),
            };
            spawn_local(async move {
                match api_post_json::<EmailAccountDto, _>("/accounts", &req).await {
                    Ok(_) => {
                        saving_form.set(false);
                        form_open.set(false);
                        reload_data.run(());
                    }
                    Err(e) => {
                        saving_form.set(false);
                        form_status.set(Some((false, e)));
                    }
                }
            });
        }
    };

    let start_ms_device_flow = move |_| {
        let cancel_flag = Arc::new(AtomicBool::new(false));
        ms_cancel.set_value(cancel_flag.clone());
        ms_device_code.set(None);
        ms_polling.set(true);
        ms_modal_open.set(true);
        banner.set(None);

        spawn_local(async move {
            match api_post_json::<MicrosoftDeviceCodeResponse, _>(
                "/accounts/auth/microsoft-device-code",
                &MicrosoftDeviceCodeRequest::default(),
            )
            .await
            {
                Ok(dc) => {
                    let code = dc.device_code.clone();
                    let interval_ms = (dc.interval.max(3) * 1000) as u32;
                    ms_device_code.set(Some(dc));

                    loop {
                        TimeoutFuture::new(interval_ms).await;
                        if cancel_flag.load(Ordering::SeqCst)
                            || ms_modal_open.try_get_untracked() != Some(true)
                        {
                            break;
                        }
                        match api_post_json::<MicrosoftPollResponse, _>(
                            "/accounts/auth/microsoft-poll",
                            &MicrosoftPollRequest {
                                device_code: code.clone(),
                                ..Default::default()
                            },
                        )
                        .await
                        {
                            Ok(resp) if resp.status == "success" => {
                                ms_polling.set(false);
                                ms_modal_open.set(false);
                                banner.set(Some((true, i18n.t("accounts.msSuccess"))));
                                reload_data.run(());
                                break;
                            }
                            Ok(_) => continue,
                            Err(e) => {
                                ms_polling.set(false);
                                banner.set(Some((false, e)));
                                break;
                            }
                        }
                    }
                }
                Err(e) => {
                    ms_polling.set(false);
                    ms_modal_open.set(false);
                    banner.set(Some((false, e)));
                }
            }
        });
    };

    let start_gmail_flow = move |_| {
        gmail_auth_url.set(None);
        gmail_state.set(None);
        gmail_code.set(String::new());
        gmail_modal_open.set(true);
        gmail_busy.set(true);
        let req = GmailAuthUrlRequest {
            client_id: {
                let s = gmail_client_id.get_untracked();
                if s.trim().is_empty() { None } else { Some(s) }
            },
            client_secret: {
                let s = gmail_client_secret.get_untracked();
                if s.trim().is_empty() { None } else { Some(s) }
            },
            ..Default::default()
        };
        spawn_local(async move {
            match api_post_json::<GmailAuthUrlResponse, _>("/accounts/auth/gmail-url", &req).await
            {
                Ok(res) => {
                    gmail_auth_url.set(Some(res.auth_url));
                    gmail_state.set(Some(res.state));
                }
                Err(e) => banner.set(Some((false, e))),
            }
            gmail_busy.set(false);
        });
    };

    let submit_gmail_code = move |_| {
        let code = gmail_code.get_untracked();
        if code.trim().is_empty() {
            return;
        }
        gmail_busy.set(true);
        let req = GmailExchangeRequest {
            code,
            state: gmail_state.get_untracked(),
            client_id: {
                let s = gmail_client_id.get_untracked();
                if s.trim().is_empty() { None } else { Some(s) }
            },
            client_secret: {
                let s = gmail_client_secret.get_untracked();
                if s.trim().is_empty() { None } else { Some(s) }
            },
            ..Default::default()
        };
        spawn_local(async move {
            match api_post_json::<GmailExchangeResponse, _>("/accounts/auth/gmail-exchange", &req)
                .await
            {
                Ok(_) => {
                    gmail_modal_open.set(false);
                    banner.set(Some((true, i18n.t("accounts.gmailSuccess"))));
                    reload_data.run(());
                }
                Err(e) => banner.set(Some((false, e))),
            }
            gmail_busy.set(false);
        });
    };

    crate::context::bind_escape_close(
        Signal::derive(move || form_open.get() || ms_modal_open.get() || gmail_modal_open.get()),
        Callback::new(move |_| {
            if ms_modal_open.get_untracked() {
                ms_cancel.get_value().store(true, Ordering::SeqCst);
                ms_modal_open.set(false);
            }
            form_open.set(false);
            gmail_modal_open.set(false);
        }),
    );

    view! {
        <div class="animate-fade-in flex-col gap-4" style="width: 100%;">
            <div class="flex items-start justify-between gap-3 flex-wrap">
                <div>
                    {if embedded {
                        view! { <h3 class="m-0">{tr!(i18n, "accounts.title")}</h3> }.into_any()
                    } else {
                        view! { <h1 class="m-0">{tr!(i18n, "accounts.title")}</h1> }.into_any()
                    }}
                    <p class="text-muted m-0 mt-1 text-sm">{tr!(i18n, "accounts.subtitle")}</p>
                </div>
                <Show when=move || auth.can_write()>
                    <div class="flex items-center gap-2 flex-wrap">
                        <button type="button" class="btn btn-secondary btn-sm rounded-full" on:click=start_ms_device_flow>
                            {tr!(i18n, "accounts.loginMs")}
                        </button>
                        <button type="button" class="btn btn-secondary btn-sm rounded-full" on:click=start_gmail_flow>
                            {tr!(i18n, "accounts.loginGmail")}
                        </button>
                        <button type="button" class="btn btn-primary btn-sm rounded-full" on:click=open_new_form>
                            {tr!(i18n, "accounts.addAccount")}
                        </button>
                    </div>
                </Show>
            </div>

            <Show when=move || banner.get().is_some()>
                {move || banner.get().map(|(ok, msg)| view! {
                    <div class=if ok { "alert alert-success" } else { "alert alert-error" }>
                        {msg}
                    </div>
                })}
            </Show>

            {move || if loading.get() {
                view! { <div class="glass-panel p-6 text-center text-muted">{tr!(i18n, "common.loading")}</div> }.into_any()
            } else if accounts.get().is_empty() {
                view! {
                    <div class="glass-panel p-6 text-center text-secondary">
                        {tr!(i18n, "accounts.noAccounts")}
                    </div>
                }.into_any()
            } else {
                view! {
                    <div class="provider-card-grid">
                        {accounts.get().into_iter().map(|acct| {
                            let acct_folders = acct.clone();
                            let acct_edit = acct.clone();
                            let aid_sync = acct.id.clone();
                            let aid_owa = acct.id.clone();
                            let aid_owa_dis = acct.id.clone();
                            let aid_owa_lbl = acct.id.clone();
                            let aid_reset_ai = acct.id.clone();
                            let override_pid = acct
                                .llm_provider_id
                                .clone()
                                .filter(|s| !s.trim().is_empty());
                            let is_owa = acct.provider_type == AccountType::OwaCdp;
                            let is_syncing = move || syncing_id.get().as_deref() == Some(&acct.id);

                            view! {
                                <div class="glass-panel p-5 flex-col gap-3">
                                    <div class="flex items-start justify-between gap-2">
                                        <div style="min-width: 0;">
                                            <div class="font-semibold truncate">{acct.display_name.clone()}</div>
                                            <div class="text-xs text-secondary truncate">{acct.email_address.clone()}</div>
                                        </div>
                                        <span class=if acct.is_enabled { "badge badge-success text-xs" } else { "badge badge-muted text-xs" }>
                                            {if acct.is_enabled { i18n.t("accounts.status.enabled") } else { i18n.t("accounts.status.disabled") }}
                                        </span>
                                    </div>

                                    <div class="flex items-center gap-2 flex-wrap text-xs">
                                        <span class="badge badge-accent">{acct.provider_type.as_str().to_string()}</span>
                                        <span class="badge badge-muted">
                                            {if acct.two_way_sync { i18n.t("accounts.twoWayOn") } else { i18n.t("accounts.twoWayOff") }}
                                        </span>
                                        {match override_pid {
                                            None => view! {
                                                <span class="badge badge-muted">{tr!(i18n, "accounts.aiUsingDefault")}</span>
                                            }.into_any(),
                                            Some(pid) => {
                                                let pid_lookup = pid.clone();
                                                let override_name = move || {
                                                    providers
                                                        .get()
                                                        .into_iter()
                                                        .find(|p| p.id == pid_lookup)
                                                        .map(|p| p.name)
                                                        .unwrap_or_else(|| pid_lookup.clone())
                                                };
                                                view! {
                                                    <span
                                                        class="badge"
                                                        style="background: rgba(245, 158, 11, 0.16); color: var(--warning); border: 1px solid rgba(245, 158, 11, 0.35); display: inline-flex; align-items: center; gap: 0.35rem;"
                                                    >
                                                        {move || i18n.tf("accounts.aiOverrideBadge", &[("name", &override_name())])}
                                                        {(auth.can_write()).then(|| {
                                                            let reset_id = aid_reset_ai.clone();
                                                            view! {
                                                                <button
                                                                    type="button"
                                                                    title=move || i18n.t("accounts.resetToDefaultAi")
                                                                    aria-label=move || i18n.t("accounts.resetToDefaultAi")
                                                                    style="background: transparent; border: none; color: inherit; cursor: pointer; padding: 0 0.15rem; font-weight: 700; line-height: 1;"
                                                                    on:click=move |_| {
                                                                        let id = reset_id.clone();
                                                                        banner.set(None);
                                                                        spawn_local(async move {
                                                                            let req = UpdateAccountRequest {
                                                                                llm_provider_id: Some(String::new()),
                                                                                ..Default::default()
                                                                            };
                                                                            match api_put_json::<EmailAccountDto, _>(&format!("/accounts/{id}"), &req).await {
                                                                                Ok(_) => reload_data.run(()),
                                                                                Err(e) => banner.set(Some((false, e))),
                                                                            }
                                                                        });
                                                                    }
                                                                >
                                                                    "×"
                                                                </button>
                                                            }
                                                        })}
                                                    </span>
                                                }.into_any()
                                            }
                                        }}
                                        <span class="text-muted">
                                            {format!("{} · {}d", acct.selected_folders.join(", "), acct.initial_sync_days)}
                                        </span>
                                    </div>

                                    <div class="text-xs text-muted">
                                        {tr!(i18n, "accounts.lastSync")} ": "
                                        {acct.last_sync_at.as_deref().map(format_tr_datetime).unwrap_or_else(|| i18n.t("accounts.never"))}
                                    </div>

                                    {acct.last_error.clone().map(|e| view! {
                                        <div class="alert alert-error text-xs" style="padding: 0.5rem 0.7rem; word-break: break-word;">
                                            {e}
                                        </div>
                                    })}

                                    {(auth.can_write()).then(|| view! {
                                        <div class="flex items-center gap-2 flex-wrap mt-auto pt-2" style="border-top: 1px solid var(--border-light);">
                                            <button
                                                type="button"
                                                class="btn btn-primary text-xs"
                                                disabled=is_syncing
                                                on:click=move |_| {
                                                    let id = aid_sync.clone();
                                                    syncing_id.set(Some(id.clone()));
                                                    banner.set(None);
                                                    spawn_local(async move {
                                                        match api_post_empty::<SyncAccountResponse>(&format!("/accounts/{id}/sync")).await {
                                                            Ok(res) => banner.set(Some((true, res.message))),
                                                            Err(e) => banner.set(Some((false, e))),
                                                        }
                                                        syncing_id.set(None);
                                                        reload_data.run(());
                                                    });
                                                }
                                            >
                                                {tr!(i18n, "accounts.syncNow")}
                                            </button>
                                            <button
                                                type="button"
                                                class="btn btn-secondary text-xs"
                                                on:click=move |_| folder_modal_account.set(Some(acct_folders.clone()))
                                            >
                                                {tr!(i18n, "accounts.foldersBtn")}
                                            </button>
                                            {(is_owa).then(|| view! {
                                                <button
                                                    type="button"
                                                    class="btn btn-secondary text-xs"
                                                    disabled=move || owa_logging_in_id.get().as_deref() == Some(&aid_owa_dis)
                                                    on:click=move |_| {
                                                        let id = aid_owa.clone();
                                                        owa_logging_in_id.set(Some(id.clone()));
                                                        banner.set(Some((true, i18n.t("accounts.owaLoginWaiting"))));
                                                        spawn_local(async move {
                                                            match api_post_json::<OwaLoginResponse, _>(&format!("/accounts/{id}/owa-login"), &OwaLoginRequest::default()).await {
                                                                Ok(res) => banner.set(Some((res.success, res.message))),
                                                                Err(e) => banner.set(Some((false, e))),
                                                            }
                                                            owa_logging_in_id.set(None);
                                                            reload_data.run(());
                                                        });
                                                    }
                                                >
                                                    {move || if owa_logging_in_id.get().as_deref() == Some(&aid_owa_lbl) { i18n.t("accounts.owaLoginWaiting") } else { i18n.t("accounts.owaLoginBtn") }}
                                                </button>
                                            })}
                                            <button
                                                type="button"
                                                class="btn btn-secondary text-xs"
                                                on:click=move |_| open_edit_form(acct_edit.clone())
                                            >
                                                {tr!(i18n, "common.edit")}
                                            </button>
                                        </div>
                                    })}
                                </div>
                            }
                        }).collect_view()}
                    </div>
                }.into_any()
            }}

            <FolderSelectorModal account=folder_modal_account on_saved=reload_data />

            // Add / Edit Account Modal
            <Show when=move || form_open.get()>
                <div class="modal-backdrop-resp" on:click=move |_| form_open.set(false)>
                    <div class="modal-panel-resp glass-panel" role="dialog" aria-modal="true" style="max-width: 680px; width: 96vw;" on:click=move |ev| ev.stop_propagation()>
                        <div class="modal-header-resp">
                            <h3 class="m-0">
                                {move || if edit_id.get().is_some() { i18n.t("common.edit") } else { i18n.t("accounts.addAccount") }}
                            </h3>
                            <button type="button" class="btn btn-ghost" aria-label=move || i18n.t("common.close") on:click=move |_| form_open.set(false)>
                                <Icon kind=IconKind::X size=18 />
                            </button>
                        </div>

                        <div class="modal-body-resp flex-col gap-3">
                            <Show when=move || form_status.get().is_some()>
                                {move || form_status.get().map(|(ok, msg)| view! {
                                    <div class=if ok { "alert alert-success" } else { "alert alert-error" }>
                                        {msg}
                                    </div>
                                })}
                            </Show>

                            <Show when=move || edit_id.get().is_none()>
                                <div>
                                    <label class="input-label">{tr!(i18n, "accounts.type")}</label>
                                    <div class="pill-group">
                                        <button
                                            type="button"
                                            class=move || if form_type.get() == AccountType::OwaCdp { "pill-btn active" } else { "pill-btn" }
                                            on:click=move |_| form_type.set(AccountType::OwaCdp)
                                        >
                                            {tr!(i18n, "accounts.playwright")}
                                        </button>
                                        <button
                                            type="button"
                                            class=move || if form_type.get() == AccountType::Imap { "pill-btn active" } else { "pill-btn" }
                                            on:click=move |_| form_type.set(AccountType::Imap)
                                        >
                                            {tr!(i18n, "accounts.imap")}
                                        </button>
                                    </div>
                                </div>
                            </Show>

                            <div class="grid-2col">
                                <div>
                                    <label class="input-label">{tr!(i18n, "accounts.emailAddress")}</label>
                                    <input
                                        type="email"
                                        class="input-field"
                                        prop:value=move || email_addr.get()
                                        on:input=move |ev| email_addr.set(event_target_value(&ev))
                                    />
                                </div>
                                <div>
                                    <label class="input-label">{tr!(i18n, "accounts.displayName")}</label>
                                    <input
                                        type="text"
                                        class="input-field"
                                        prop:value=move || display_name.get()
                                        on:input=move |ev| display_name.set(event_target_value(&ev))
                                    />
                                </div>
                            </div>

                            <Show when=move || form_type.get() == AccountType::Imap>
                                <div class="grid-2col">
                                    <div>
                                        <label class="input-label">{tr!(i18n, "accounts.imapHost")}</label>
                                        <input type="text" class="input-field" placeholder="imap.example.com" prop:value=move || imap_host.get() on:input=move |ev| imap_host.set(event_target_value(&ev)) />
                                    </div>
                                    <div>
                                        <label class="input-label">{tr!(i18n, "accounts.port")}</label>
                                        <input type="text" class="input-field" prop:value=move || imap_port.get() on:input=move |ev| imap_port.set(event_target_value(&ev)) />
                                    </div>
                                    <div>
                                        <label class="input-label">{tr!(i18n, "accounts.username")}</label>
                                        <input type="text" class="input-field" prop:value=move || imap_user.get() on:input=move |ev| imap_user.set(event_target_value(&ev)) />
                                    </div>
                                    <div>
                                        <label class="input-label">{tr!(i18n, "accounts.password")}</label>
                                        <input
                                            type="password"
                                            class="input-field"
                                            placeholder=move || if edit_id.get().is_some() { i18n.t("accounts.keepCurrentBlank") } else { String::new() }
                                            prop:value=move || imap_pass.get()
                                            on:input=move |ev| imap_pass.set(event_target_value(&ev))
                                        />
                                    </div>
                                </div>
                                <label class="flex items-center gap-2 text-sm cursor-pointer">
                                    <input type="checkbox" prop:checked=move || imap_tls.get() on:change=move |ev| imap_tls.set(event_target_checked(&ev)) />
                                    {tr!(i18n, "accounts.useTls")}
                                </label>

                                <div class="text-xs font-semibold mt-2">{tr!(i18n, "accounts.smtpSettings")}</div>
                                <div class="grid-2col">
                                    <div>
                                        <label class="input-label">{tr!(i18n, "accounts.smtpHost")}</label>
                                        <input type="text" class="input-field" placeholder="smtp.example.com" prop:value=move || smtp_host.get() on:input=move |ev| smtp_host.set(event_target_value(&ev)) />
                                    </div>
                                    <div>
                                        <label class="input-label">{tr!(i18n, "accounts.port")}</label>
                                        <input type="text" class="input-field" prop:value=move || smtp_port.get() on:input=move |ev| smtp_port.set(event_target_value(&ev)) />
                                    </div>
                                    <div>
                                        <label class="input-label">{tr!(i18n, "accounts.username")}</label>
                                        <input type="text" class="input-field" prop:value=move || smtp_user.get() on:input=move |ev| smtp_user.set(event_target_value(&ev)) />
                                    </div>
                                    <div>
                                        <label class="input-label">{tr!(i18n, "accounts.password")}</label>
                                        <input type="password" class="input-field" prop:value=move || smtp_pass.get() on:input=move |ev| smtp_pass.set(event_target_value(&ev)) />
                                    </div>
                                </div>
                                <label class="flex items-center gap-2 text-sm cursor-pointer">
                                    <input type="checkbox" prop:checked=move || smtp_tls.get() on:change=move |ev| smtp_tls.set(event_target_checked(&ev)) />
                                    {tr!(i18n, "accounts.useSmtpTls")}
                                </label>
                            </Show>

                            <Show when=move || form_type.get() == AccountType::OwaCdp>
                                <div>
                                    <label class="input-label">{tr!(i18n, "accounts.owaUrlLabel")}</label>
                                    <input
                                        type="text"
                                        class="input-field"
                                        placeholder="https://outlook.office.com/mail/"
                                        prop:value=move || owa_url.get()
                                        on:input=move |ev| owa_url.set(event_target_value(&ev))
                                    />
                                    <div class="text-xs text-muted mt-1">{tr!(i18n, "accounts.playwrightDesc")}</div>
                                </div>
                            </Show>

                            <label class="flex items-center gap-2 text-sm cursor-pointer">
                                <input type="checkbox" prop:checked=move || two_way_sync.get() on:change=move |ev| two_way_sync.set(event_target_checked(&ev)) />
                                {tr!(i18n, "accounts.twoWaySync")}
                            </label>
                            <label class="flex items-center gap-2 text-sm cursor-pointer">
                                <input type="checkbox" prop:checked=move || auto_draft_replies.get() on:change=move |ev| auto_draft_replies.set(event_target_checked(&ev)) />
                                {tr!(i18n, "accounts.autoDraftReplies")}
                            </label>

                            <div>
                                <button
                                    type="button"
                                    class="btn btn-ghost btn-sm text-xs"
                                    on:click=move |_| show_advanced.update(|v| *v = !*v)
                                >
                                    {tr!(i18n, "accounts.advancedOptions")}
                                </button>
                                <Show when=move || show_advanced.get()>
                                    <div class="grid-2col mt-2 p-3" style="border-radius: var(--radius-md); background: var(--bg-tertiary); border: 1px solid var(--border-color);">
                                        <div>
                                            <label class="input-label">{tr!(i18n, "accounts.llmProviderOptional")}</label>
                                            <CustomSelect
                                                icon=IconKind::Cpu
                                                options=Signal::derive(move || {
                                                    let mut opts = vec![SelectOption::new("", i18n.t("accounts.useDefaultProvider"))];
                                                    for p in providers.get() {
                                                        if !p.chat_model.trim().is_empty() {
                                                            opts.push(SelectOption::new(p.id, p.name));
                                                        }
                                                    }
                                                    opts
                                                })
                                                value=llm_provider_id
                                                on_change=Callback::new(move |v: String| llm_provider_id.set(v))
                                            />
                                        </div>
                                        <div>
                                            <label class="input-label">{tr!(i18n, "settings.pollIntervalSecs")}</label>
                                            <input
                                                type="number"
                                                min="15"
                                                class="input-field"
                                                prop:value=move || poll_interval_secs.get().to_string()
                                                on:input=move |ev| {
                                                    if let Ok(v) = event_target_value(&ev).parse::<u32>() {
                                                        poll_interval_secs.set(v);
                                                    }
                                                }
                                            />
                                        </div>
                                    </div>
                                </Show>
                            </div>
                        </div>

                        <div class="modal-footer-resp justify-between">
                            <button
                                type="button"
                                class="btn btn-secondary text-xs"
                                disabled=move || testing_creds.get()
                                on:click=run_test_creds
                            >
                                {move || {
                                    let is_owa_form = form_type.get() == AccountType::OwaCdp;
                                    if testing_creds.get() {
                                        if is_owa_form {
                                            i18n.t("accounts.owaLoginWaiting")
                                        } else {
                                            i18n.t("accounts.testing")
                                        }
                                    } else if is_owa_form {
                                        i18n.t("accounts.owaOpenSignInBtn")
                                    } else {
                                        i18n.t("accounts.testConnection")
                                    }
                                }}
                            </button>
                            <div class="flex items-center gap-2">
                                <button type="button" class="btn btn-secondary text-xs rounded-full" on:click=move |_| form_open.set(false)>
                                    {tr!(i18n, "common.cancel")}
                                </button>
                                <button type="button" class="btn btn-primary text-xs rounded-full" disabled=move || saving_form.get() on:click=submit_form>
                                    {move || if saving_form.get() { i18n.t("common.saving") } else { i18n.t("accounts.saveAccount") }}
                                </button>
                            </div>
                        </div>
                    </div>
                </div>
            </Show>

            // Microsoft Device Code Modal
            <Show when=move || ms_modal_open.get()>
                <div
                    class="modal-backdrop-resp"
                    on:click=move |_| {
                        ms_cancel.get_value().store(true, Ordering::SeqCst);
                        ms_modal_open.set(false);
                    }
                >
                    <div class="modal-panel-resp glass-panel" role="dialog" aria-modal="true" style="max-width: 480px; width: 94vw;" on:click=move |ev| ev.stop_propagation()>
                        <div class="modal-header-resp">
                            <h3 class="m-0">{tr!(i18n, "accounts.msGraphAuth")}</h3>
                            <button
                                type="button"
                                class="btn btn-ghost"
                                aria-label=move || i18n.t("common.close")
                                on:click=move |_| {
                                    ms_cancel.get_value().store(true, Ordering::SeqCst);
                                    ms_modal_open.set(false);
                                }
                            >
                                <Icon kind=IconKind::X size=18 />
                            </button>
                        </div>
                        <div class="modal-body-resp flex-col gap-3">
                            <p class="text-sm text-secondary m-0">{tr!(i18n, "accounts.msGraphDesc")}</p>
                            {move || match ms_device_code.get() {
                                Some(dc) => view! {
                                    <div class="glass-panel p-4 text-center" style="background: var(--bg-tertiary);">
                                        <div class="text-xs text-muted mb-1">{tr!(i18n, "accounts.deviceCodeLabel")}</div>
                                        <div class="text-2xl font-bold mb-3" style="letter-spacing: 0.14em; color: var(--accent-primary);">
                                            {dc.user_code.clone()}
                                        </div>
                                        <a href=dc.verification_uri.clone() target="_blank" rel="noopener noreferrer" class="btn btn-primary text-xs">
                                            <Icon kind=IconKind::ExternalLink size=14 />
                                            {dc.verification_uri.clone()}
                                        </a>
                                        <div class="text-xs text-muted mt-3">{tr!(i18n, "accounts.waitingMs")}</div>
                                    </div>
                                }.into_any(),
                                None => view! {
                                    <div class="text-sm text-secondary">{tr!(i18n, "common.loading")}</div>
                                }.into_any(),
                            }}
                        </div>
                    </div>
                </div>
            </Show>

            // Gmail OAuth2 Modal
            <Show when=move || gmail_modal_open.get()>
                <div class="modal-backdrop-resp" on:click=move |_| gmail_modal_open.set(false)>
                    <div class="modal-panel-resp glass-panel" role="dialog" aria-modal="true" style="max-width: 520px; width: 94vw;" on:click=move |ev| ev.stop_propagation()>
                        <div class="modal-header-resp">
                            <h3 class="m-0">{tr!(i18n, "accounts.gmailAuthTitle")}</h3>
                            <button type="button" class="btn btn-ghost" aria-label=move || i18n.t("common.close") on:click=move |_| gmail_modal_open.set(false)>
                                <Icon kind=IconKind::X size=18 />
                            </button>
                        </div>
                        <div class="modal-body-resp flex-col gap-3">
                            <p class="text-sm text-secondary m-0">{tr!(i18n, "accounts.gmailAuthDesc")}</p>
                            {move || gmail_auth_url.get().map(|url| view! {
                                <a href=url target="_blank" rel="noopener noreferrer" class="btn btn-secondary text-xs">
                                    <Icon kind=IconKind::ExternalLink size=14 />
                                    {tr!(i18n, "accounts.gmailOpenConsent")}
                                </a>
                            })}
                            <div class="grid-2col">
                                <div>
                                    <label class="input-label">{tr!(i18n, "accounts.gmailClientId")}</label>
                                    <input type="text" class="input-field" prop:value=move || gmail_client_id.get() on:input=move |ev| gmail_client_id.set(event_target_value(&ev)) />
                                </div>
                                <div>
                                    <label class="input-label">{tr!(i18n, "accounts.gmailClientSecret")}</label>
                                    <input type="password" class="input-field" prop:value=move || gmail_client_secret.get() on:input=move |ev| gmail_client_secret.set(event_target_value(&ev)) />
                                </div>
                            </div>
                            <div>
                                <label class="input-label">{tr!(i18n, "accounts.gmailCodeLabel")}</label>
                                <input
                                    type="text"
                                    class="input-field"
                                    placeholder="4/0A..."
                                    prop:value=move || gmail_code.get()
                                    on:input=move |ev| gmail_code.set(event_target_value(&ev))
                                />
                            </div>
                        </div>
                        <div class="modal-footer-resp">
                            <button type="button" class="btn btn-secondary text-xs rounded-full" on:click=move |_| gmail_modal_open.set(false)>
                                {tr!(i18n, "common.cancel")}
                            </button>
                            <button type="button" class="btn btn-primary text-xs rounded-full" disabled=move || gmail_busy.get() on:click=submit_gmail_code>
                                {tr!(i18n, "accounts.gmailExchangeBtn")}
                            </button>
                        </div>
                    </div>
                </div>
            </Show>
        </div>
    }
}
