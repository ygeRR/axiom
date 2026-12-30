use crate::api::{
    api_delete, api_get, api_post_download_blob_auto, api_post_form_data, api_post_json,
    api_put_json, clear_tokens, format_tr_datetime,
};
use crate::components::select::{CustomSelect, SelectOption};
use crate::context::{read_ui_pref, use_auth, use_preferences, write_ui_pref};
use crate::i18n::use_i18n;
use crate::icons::{Icon, IconKind};
use crate::pages::accounts::AccountsPage;
use crate::pages::providers::ProvidersPage;
use axiom_shared::{
    app_version_tag, AiTone, ApplyUpdateRequest, ApplyUpdateResponse, AuditLogEntry,
    AuditLogsResponse, ChannelKind, ChannelTestResultDto, CreateChannelRequest, DailyPlanDto,
    ExportBackupRequest, GenerateDailyPlanRequest, ImportBackupResponseDto,
    NotificationChannelDto, ReindexRequest, ReindexResponseDto, RequeueResponseDto,
    UpdateChannelRequest, UpdateStatusDto, UserSettingsDto, VersionResponse, APP_LICENSE,
    APP_LICENSE_NAME, APP_LICENSE_URL, APP_REPOSITORY_URL,
};
use gloo_timers::future::TimeoutFuture;
use leptos::ev::SubmitEvent;
use leptos::prelude::*;
use leptos_router::hooks::use_query_map;
use serde_json::{json, Value};
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::{spawn_local, JsFuture};

#[derive(Clone, Copy, PartialEq, Eq)]
enum SettingsTab {
    Appearance,
    Mailboxes,
    AiModels,
    Notifications,
    Maintenance,
    SystemLogs,
    About,
}

fn read_browser_notification_permission() -> String {
    let Some(win) = web_sys::window() else {
        return "unsupported".to_string();
    };
    let Ok(notif_ctor) = js_sys::Reflect::get(&win, &JsValue::from_str("Notification")) else {
        return "unsupported".to_string();
    };
    if notif_ctor.is_undefined() || notif_ctor.is_null() {
        return "unsupported".to_string();
    }
    js_sys::Reflect::get(&notif_ctor, &JsValue::from_str("permission"))
        .ok()
        .and_then(|v| v.as_string())
        .unwrap_or_else(|| "default".to_string())
}

#[component]
pub fn SettingsPage(shutdown_open: RwSignal<bool>) -> impl IntoView {
    let auth = use_auth();
    let prefs = use_preferences();
    let i18n = use_i18n();
    let query_map = use_query_map();

    let initial_settings_tab = match read_ui_pref("axiom_settings_active_tab").as_deref() {
        Some("mailboxes") => SettingsTab::Mailboxes,
        Some("ai") => SettingsTab::AiModels,
        Some("notifications") => SettingsTab::Notifications,
        Some("maintenance") => SettingsTab::Maintenance,
        Some("logs") => SettingsTab::SystemLogs,
        Some("about") => SettingsTab::About,
        _ => SettingsTab::Appearance,
    };
    let active_tab = RwSignal::new(initial_settings_tab);

    Effect::new(move |_| {
        write_ui_pref(
            "axiom_settings_active_tab",
            match active_tab.get() {
                SettingsTab::Appearance => "appearance",
                SettingsTab::Mailboxes => "mailboxes",
                SettingsTab::AiModels => "ai",
                SettingsTab::Notifications => "notifications",
                SettingsTab::Maintenance => "maintenance",
                SettingsTab::SystemLogs => "logs",
                SettingsTab::About => "about",
            },
        );
    });

    // General Settings State
    let settings = RwSignal::new(UserSettingsDto::default());
    let settings_saving = RwSignal::new(false);
    let settings_msg = RwSignal::new(String::new());
    let settings_err = RwSignal::new(String::new());
    let browser_perm = RwSignal::new(read_browser_notification_permission());
    let sending_test_plan = RwSignal::new(false);

    // Telegram Channel State
    let channels = RwSignal::new(Vec::<NotificationChannelDto>::new());
    let ch_modal_open = RwSignal::new(false);
    let ch_editing_id = RwSignal::new(Option::<String>::None);
    let ch_name = RwSignal::new("Telegram Assistant".to_string());
    let ch_bot_token = RwSignal::new(String::new());
    let ch_chat_ids = RwSignal::new(String::new());
    let ch_enabled = RwSignal::new(true);
    let ch_busy = RwSignal::new(false);
    let ch_testing_id = RwSignal::new(Option::<String>::None);
    let ch_msg = RwSignal::new(String::new());
    let ch_err = RwSignal::new(String::new());

    // Maintenance State
    let maint_busy = RwSignal::new(false);
    let maint_msg = RwSignal::new(String::new());
    let maint_err = RwSignal::new(String::new());
    let confirm_full_reset = RwSignal::new(false);

    // Software Update (GitHub) State (Maintenance + About)
    let update_status = RwSignal::new(Option::<UpdateStatusDto>::None);
    let update_checking = RwSignal::new(false);
    let confirm_system_update = RwSignal::new(false);
    let update_applying = RwSignal::new(false);
    let update_err = RwSignal::new(String::new());

    // Workspace Backup & Restore State (Maintenance)
    let backup_include_attachments = RwSignal::new(true);
    let backup_encrypt_enabled = RwSignal::new(false);
    let backup_export_passphrase = RwSignal::new(String::new());
    let backup_export_passphrase_confirm = RwSignal::new(String::new());
    let backup_exporting = RwSignal::new(false);

    let backup_file_input_ref = NodeRef::<leptos::html::Input>::new();
    let backup_selected_name = RwSignal::new(String::new());
    let backup_import_encrypted = RwSignal::new(false);
    let backup_import_passphrase = RwSignal::new(String::new());
    let confirm_backup_import = RwSignal::new(false);
    let backup_importing = RwSignal::new(false);

    // System Logs State
    let audit_logs = RwSignal::new(Vec::<AuditLogEntry>::new());
    let logs_loading = RwSignal::new(false);
    let logs_search = RwSignal::new(String::new());

    // About State
    let version_info = RwSignal::new(Option::<VersionResponse>::None);

    let load_settings = move || {
        spawn_local(async move {
            if let Ok(dto) = api_get::<UserSettingsDto>("/settings").await {
                if settings.try_get_untracked().is_some() {
                    settings.set(dto.clone());
                    prefs.sync_from_server(&dto, &i18n);
                }
            }
        });
    };

    let load_channels = move || {
        spawn_local(async move {
            if let Ok(list) = api_get::<Vec<NotificationChannelDto>>("/channels").await {
                if channels.try_get_untracked().is_some() {
                    let tg_only: Vec<NotificationChannelDto> = list
                        .into_iter()
                        .filter(|c| c.kind == ChannelKind::Telegram)
                        .collect();
                    channels.set(tg_only);
                }
            }
        });
    };

    let load_update_status = move |force: bool| {
        if !auth.is_admin() || update_checking.get_untracked() {
            return;
        }
        update_checking.set(true);
        update_err.set(String::new());
        let upd_tag_sig = prefs.update_available_tag;
        spawn_local(async move {
            let endpoint = if force {
                "/system/update?force=true"
            } else {
                "/system/update"
            };
            match api_get::<UpdateStatusDto>(endpoint).await {
                Ok(dto) => {
                    if upd_tag_sig.try_get_untracked().is_some() {
                        upd_tag_sig.set(if dto.update_available {
                            dto.latest_tag.clone()
                        } else {
                            None
                        });
                    }
                    if let Some(ref cerr) = dto.check_error {
                        if update_err.try_get_untracked().is_some() {
                            update_err.set(cerr.clone());
                        }
                    }
                    if update_status.try_get_untracked().is_some() {
                        update_status.set(Some(dto));
                    }
                }
                Err(e) => {
                    if update_err.try_get_untracked().is_some() {
                        update_err.set(e);
                    }
                }
            }
            if update_checking.try_get_untracked().is_some() {
                update_checking.set(false);
            }
        });
    };

    let load_logs = move || {
        logs_loading.set(true);
        spawn_local(async move {
            if let Ok(resp) = api_get::<AuditLogsResponse>("/audit/logs?limit=150").await {
                if audit_logs.try_get_untracked().is_some() {
                    audit_logs.set(resp.logs);
                }
            }
            if logs_loading.try_get_untracked().is_some() {
                logs_loading.set(false);
            }
        });
    };

    Effect::new(move |_| {
        let qm = query_map.get();
        if let Some(t) = qm.get("tab") {
            match t.as_str() {
                "appearance" => active_tab.set(SettingsTab::Appearance),
                "mailboxes" | "accounts" => active_tab.set(SettingsTab::Mailboxes),
                "ai" | "providers" | "models" => active_tab.set(SettingsTab::AiModels),
                "notifications" | "channels" => active_tab.set(SettingsTab::Notifications),
                "maintenance" | "system" | "preferences" => {
                    active_tab.set(SettingsTab::Maintenance)
                }
                "logs" | "audit" => {
                    active_tab.set(SettingsTab::SystemLogs);
                    load_logs();
                }
                "about" | "info" => active_tab.set(SettingsTab::About),
                _ => {}
            }
        } else if active_tab.get_untracked() == SettingsTab::SystemLogs {
            load_logs();
        }
        load_settings();
        load_channels();
        if auth.is_admin() {
            load_update_status(false);
        }
        spawn_local(async move {
            if let Ok(v) = api_get::<VersionResponse>("/version").await {
                if version_info.try_get_untracked().is_some() {
                    version_info.set(Some(v));
                }
            }
        });
    });

    let save_settings_patch = move |patch: Value, show_banner: bool| {
        if show_banner {
            settings_saving.set(true);
            settings_msg.set(String::new());
            settings_err.set(String::new());
        }
        spawn_local(async move {
            match api_put_json::<UserSettingsDto, _>("/settings", &patch).await {
                Ok(saved) => {
                    if settings.try_get_untracked().is_some() {
                        settings.set(saved.clone());
                        prefs.sync_from_server(&saved, &i18n);
                        if show_banner {
                            settings_msg.set(i18n.t("settings.savedBanner"));
                        }
                    }
                }
                Err(e) => {
                    if settings_err.try_get_untracked().is_some() {
                        settings_err.set(e);
                    }
                }
            }
            if show_banner && settings_saving.try_get_untracked().is_some() {
                settings_saving.set(false);
            }
        });
    };

    let save_full_settings = move |ev: SubmitEvent| {
        ev.prevent_default();
        if settings_saving.get() {
            return;
        }
        let dto = settings.get();
        if let Ok(val) = serde_json::to_value(&dto) {
            save_settings_patch(val, true);
        }
    };

    let select_theme = move |theme_id: &'static str| {
        prefs.set_theme(theme_id);
        settings.update(|s| s.theme = theme_id.to_string());
        save_settings_patch(json!({ "theme": theme_id }), false);
    };

    let select_lang = move |code: String| {
        i18n.set_language(&code);
        settings.update(|s| s.language = code.clone());
        save_settings_patch(json!({ "language": code }), false);
    };

    let toggle_chat_bubble = move |_| {
        let next = !prefs.enable_chat_bubble.get();
        prefs.enable_chat_bubble.set(next);
        settings.update(|s| s.enable_chat_bubble = next);
        save_settings_patch(json!({ "enableChatBubble": next }), false);
    };

    let toggle_onboarding_fab = move |_| {
        let next_disable = !prefs.disable_onboarding.get();
        prefs.disable_onboarding.set(next_disable);
        settings.update(|s| s.disable_onboarding = next_disable);
        save_settings_patch(json!({ "disableOnboarding": next_disable }), false);
    };

    let toggle_sent_via_axiom = move |_| {
        let next = !prefs.enable_sent_via_axiom.get();
        prefs.enable_sent_via_axiom.set(next);
        settings.update(|s| s.enable_sent_via_axiom = next);
        save_settings_patch(json!({ "enableSentViaAxiom": next }), false);
    };

    let toggle_desktop_notifs = move |_| {
        let next = !settings.get().enable_desktop_notifications;
        settings.update(|s| s.enable_desktop_notifications = next);
        save_settings_patch(json!({ "enableDesktopNotifications": next }), false);
    };

    let toggle_mute_marketing = move |_| {
        let next = !settings.get().mute_marketing_notifications;
        settings.update(|s| s.mute_marketing_notifications = next);
        save_settings_patch(json!({ "muteMarketingNotifications": next }), false);
    };

    let toggle_evening_wrapup = move |_| {
        let next = !settings.get().enable_evening_wrapup;
        settings.update(|s| s.enable_evening_wrapup = next);
        save_settings_patch(json!({ "enableEveningWrapup": next }), false);
    };

    let request_browser_permission = move |_| {
        let Some(win) = web_sys::window() else {
            return;
        };
        let Ok(notif_ctor) = js_sys::Reflect::get(&win, &JsValue::from_str("Notification")) else {
            return;
        };
        let Ok(req_fn_val) =
            js_sys::Reflect::get(&notif_ctor, &JsValue::from_str("requestPermission"))
        else {
            return;
        };
        let Some(req_fn) = req_fn_val.dyn_ref::<js_sys::Function>().cloned() else {
            return;
        };
        if let Ok(promise_val) = req_fn.call0(&notif_ctor) {
            let promise = js_sys::Promise::from(promise_val);
            spawn_local(async move {
                let _ = JsFuture::from(promise).await;
                if browser_perm.try_get_untracked().is_some() {
                    browser_perm.set(read_browser_notification_permission());
                }
            });
        }
    };

    let send_briefing_now = move |_| {
        if sending_test_plan.get() {
            return;
        }
        sending_test_plan.set(true);
        settings_msg.set(String::new());
        settings_err.set(String::new());
        spawn_local(async move {
            let req = GenerateDailyPlanRequest {
                force_regenerate: true,
                send_notification: true,
            };
            match api_post_json::<DailyPlanDto, _>("/my-day/plan", &req).await {
                Ok(_) => {
                    if settings_msg.try_get_untracked().is_some() {
                        settings_msg.set(i18n.t("myDay.planSentTelegram"));
                    }
                }
                Err(e) => {
                    if settings_err.try_get_untracked().is_some() {
                        settings_err.set(e);
                    }
                }
            }
            if sending_test_plan.try_get_untracked().is_some() {
                sending_test_plan.set(false);
            }
        });
    };

    let save_telegram_channel = move |ev: SubmitEvent| {
        ev.prevent_default();
        if ch_busy.get() {
            return;
        }
        let name = {
            let n = ch_name.get().trim().to_string();
            if n.is_empty() {
                "Telegram Assistant".to_string()
            } else {
                n
            }
        };
        let token = ch_bot_token.get().trim().to_string();
        let chat_ids: Vec<i64> = ch_chat_ids
            .get()
            .split([',', ';', ' ', '\n', '\t'])
            .filter_map(|p| p.trim().parse::<i64>().ok())
            .collect();
        let enabled = ch_enabled.get();
        let editing = ch_editing_id.get();

        if editing.is_none() && token.is_empty() {
            ch_err.set(i18n.t("channels.botTokenRequired"));
            return;
        }
        if chat_ids.is_empty() {
            ch_err.set(i18n.t("channels.chatIdRequired"));
            return;
        }

        ch_busy.set(true);
        ch_msg.set(String::new());
        ch_err.set(String::new());

        spawn_local(async move {
            let res = if let Some(cid) = editing {
                let cfg_opt = if token.is_empty() {
                    None
                } else {
                    Some(json!({
                        "botToken": token,
                        "authorizedChatIds": chat_ids,
                    }))
                };
                api_put_json::<NotificationChannelDto, _>(
                    &format!("/channels/{cid}"),
                    &UpdateChannelRequest {
                        name: Some(name),
                        config: cfg_opt,
                        is_enabled: Some(enabled),
                    },
                )
                .await
            } else {
                api_post_json::<NotificationChannelDto, _>(
                    "/channels",
                    &CreateChannelRequest {
                        kind: ChannelKind::Telegram,
                        name,
                        config: json!({
                            "botToken": token,
                            "authorizedChatIds": chat_ids,
                        }),
                        is_enabled: Some(enabled),
                    },
                )
                .await
            };

            ch_busy.set(false);
            match res {
                Ok(_) => {
                    ch_modal_open.set(false);
                    ch_editing_id.set(None);
                    ch_name.set("Telegram Assistant".to_string());
                    ch_bot_token.set(String::new());
                    ch_chat_ids.set(String::new());
                    ch_msg.set(i18n.t("channels.savedMsg"));
                    load_channels();
                }
                Err(e) => ch_err.set(e),
            }
        });
    };

    let run_requeue_jobs = move |_| {
        if maint_busy.get() {
            return;
        }
        maint_busy.set(true);
        maint_msg.set(String::new());
        maint_err.set(String::new());
        spawn_local(async move {
            match api_post_json::<RequeueResponseDto, _>("/emails/requeue-pending", &json!({}))
                .await
            {
                Ok(res) => {
                    maint_msg.set(i18n.tf(
                        "dashboard.requeueResult",
                        &[
                            ("queued", &res.queued.to_string()),
                            ("emb", &res.embedding_queued.to_string()),
                        ],
                    ));
                }
                Err(e) => maint_err.set(e),
            }
            maint_busy.set(false);
        });
    };

    let run_reindex_rag = move |_| {
        if maint_busy.get() {
            return;
        }
        maint_busy.set(true);
        maint_msg.set(String::new());
        maint_err.set(String::new());
        spawn_local(async move {
            let req = ReindexRequest {
                mode: Some("rag".to_string()),
                account_id: None,
            };
            match api_post_json::<ReindexResponseDto, _>("/emails/reindex", &req).await {
                Ok(res) => {
                    maint_msg.set(i18n.tf(
                        "dashboard.reindexResult",
                        &[
                            ("emails", &res.reindexed_emails.to_string()),
                            ("chunks", &res.reindexed_chunks.to_string()),
                        ],
                    ));
                }
                Err(e) => maint_err.set(e),
            }
            maint_busy.set(false);
        });
    };

    let run_full_mail_reset = move |_| {
        if maint_busy.get() {
            return;
        }
        maint_busy.set(true);
        confirm_full_reset.set(false);
        maint_msg.set(String::new());
        maint_err.set(String::new());
        spawn_local(async move {
            let req = ReindexRequest {
                mode: Some("full".to_string()),
                account_id: None,
            };
            match api_post_json::<ReindexResponseDto, _>("/emails/reindex", &req).await {
                Ok(_) => maint_msg.set(i18n.t("settings.mailResetSuccess")),
                Err(e) => maint_err.set(e),
            }
            maint_busy.set(false);
        });
    };

    let run_system_update = move |_| {
        if update_applying.get_untracked() {
            return;
        }
        maint_msg.set(String::new());
        maint_err.set(String::new());
        update_err.set(String::new());

        let cur = update_status.get_untracked();
        let expected_tag = cur.as_ref().and_then(|s| s.latest_tag.clone());
        let force_busy = cur.as_ref().map(|s| s.ai_busy_tasks > 0).unwrap_or(false);
        let req = ApplyUpdateRequest {
            expected_tag,
            force_while_busy: force_busy,
        };

        update_applying.set(true);
        let upd_tag_sig = prefs.update_available_tag;
        spawn_local(async move {
            match api_post_json::<ApplyUpdateResponse, _>("/system/update/apply", &req).await {
                Ok(res) => {
                    if upd_tag_sig.try_get_untracked().is_some() {
                        upd_tag_sig.set(None);
                    }
                    if confirm_system_update.try_get_untracked().is_some() {
                        confirm_system_update.set(false);
                    }
                    if maint_msg.try_get_untracked().is_some() {
                        maint_msg.set(i18n.tf(
                            "settings.updateSuccessRestarting",
                            &[("tag", &res.installed_tag)],
                        ));
                    }
                    if res.restart_initiated {
                        TimeoutFuture::new(1600).await;
                        for _ in 0..36 {
                            if api_get::<Value>("/health").await.is_ok() {
                                if let Some(win) = web_sys::window() {
                                    let _ = win.location().reload();
                                }
                                return;
                            }
                            TimeoutFuture::new(600).await;
                        }
                    }
                    if update_applying.try_get_untracked().is_some() {
                        update_applying.set(false);
                    }
                }
                Err(e) => {
                    if update_err.try_get_untracked().is_some() {
                        update_err.set(e.clone());
                    }
                    if maint_err.try_get_untracked().is_some() {
                        maint_err.set(e);
                    }
                    if update_applying.try_get_untracked().is_some() {
                        update_applying.set(false);
                    }
                }
            }
        });
    };

    let run_backup_export = move |_| {
        if backup_exporting.get_untracked() || backup_importing.get_untracked() {
            return;
        }
        maint_msg.set(String::new());
        maint_err.set(String::new());

        let encrypt = backup_encrypt_enabled.get_untracked();
        let passphrase = if encrypt {
            let pw = backup_export_passphrase.get_untracked();
            let pw_confirm = backup_export_passphrase_confirm.get_untracked();
            if pw.chars().count() < 8 {
                maint_err.set(i18n.t("settings.passwordMinLengthErr"));
                return;
            }
            if pw != pw_confirm {
                maint_err.set(i18n.t("settings.backupPassphraseMismatch"));
                return;
            }
            Some(pw)
        } else {
            None
        };

        let req = ExportBackupRequest {
            include_attachments: backup_include_attachments.get_untracked(),
            encrypt_with_passphrase: encrypt,
            passphrase,
        };

        backup_exporting.set(true);
        spawn_local(async move {
            match api_post_download_blob_auto("/backup/export", &req, "axiom-backup.zip").await {
                Ok(filename) => {
                    maint_msg.set(i18n.tf("settings.backupExportSuccess", &[("file", &filename)]));
                    backup_export_passphrase.set(String::new());
                    backup_export_passphrase_confirm.set(String::new());
                }
                Err(e) => maint_err.set(e),
            }
            if backup_exporting.try_get_untracked().is_some() {
                backup_exporting.set(false);
            }
        });
    };

    let run_backup_import = move |_| {
        if backup_importing.get_untracked() || backup_exporting.get_untracked() {
            return;
        }
        maint_msg.set(String::new());
        maint_err.set(String::new());

        let Some(input_el) = backup_file_input_ref.get_untracked() else {
            maint_err.set(i18n.t("settings.backupSelectFileErr"));
            return;
        };
        let Some(file) = input_el.files().and_then(|fl| fl.get(0)) else {
            maint_err.set(i18n.t("settings.backupSelectFileErr"));
            return;
        };

        let fd = match web_sys::FormData::new() {
            Ok(f) => f,
            Err(e) => {
                maint_err.set(format!("FormData error: {e:?}"));
                return;
            }
        };
        if let Err(e) = fd.append_with_blob_and_filename("file", &file, &file.name()) {
            maint_err.set(format!("Failed attaching file: {e:?}"));
            return;
        }
        if backup_import_encrypted.get_untracked() {
            let pw = backup_import_passphrase.get_untracked();
            if pw.trim().is_empty() {
                maint_err.set(i18n.t("settings.backupImportPassphraseRequired"));
                return;
            }
            let _ = fd.append_with_str("passphrase", &pw);
        }

        confirm_backup_import.set(false);
        backup_importing.set(true);
        spawn_local(async move {
            match api_post_form_data::<ImportBackupResponseDto>("/backup/import", &fd).await {
                Ok(res) => {
                    maint_msg.set(i18n.tf(
                        "settings.backupImportSuccessRestarting",
                        &[
                            ("emails", &res.stats.emails.to_string()),
                            ("projects", &res.stats.projects.to_string()),
                        ],
                    ));
                    backup_import_passphrase.set(String::new());
                    clear_tokens();

                    if res.restart_initiated {
                        TimeoutFuture::new(1600).await;
                        for _ in 0..24 {
                            if api_get::<Value>("/health").await.is_ok() {
                                if let Some(win) = web_sys::window() {
                                    let _ = win.location().set_href("/login");
                                }
                                return;
                            }
                            TimeoutFuture::new(500).await;
                        }
                    }
                    if backup_importing.try_get_untracked().is_some() {
                        backup_importing.set(false);
                    }
                }
                Err(e) => {
                    let lower = e.to_ascii_lowercase();
                    if lower.contains("encrypted") || lower.contains("passphrase") {
                        backup_import_encrypted.set(true);
                    }
                    maint_err.set(e);
                    if backup_importing.try_get_untracked().is_some() {
                        backup_importing.set(false);
                    }
                }
            }
        });
    };

    // Criterion self-previewing theme cards
    let theme_cards: [(
        &'static str,
        &'static str,
        &'static str,
        &'static str,
        &'static str,
        &'static str,
        &'static str,
    ); 5] = [
        (
            "light",
            "settings.themeLight",
            "settings.themeLightDesc",
            "#ffffff",
            "#242424",
            "rgba(36,36,36,0.72)",
            "sun",
        ),
        (
            "dark",
            "settings.themeDark",
            "settings.themeDarkDesc",
            "#1f1f1f",
            "#f5f5f5",
            "rgba(245,245,245,0.72)",
            "moon",
        ),
        (
            "solarized-light",
            "settings.themeSolarizedLight",
            "settings.themeSolarizedLightDesc",
            "#fdf6e3",
            "#073642",
            "rgba(7,54,66,0.75)",
            "sun",
        ),
        (
            "solarized-dark",
            "settings.themeSolarizedDark",
            "settings.themeSolarizedDarkDesc",
            "#002b36",
            "#93a1a1",
            "rgba(147,161,161,0.82)",
            "moon",
        ),
        (
            "colorful",
            "settings.themeColorful",
            "settings.themeColorfulDesc",
            "#faf9f8",
            "#0078d4",
            "rgba(50,49,48,0.76)",
            "palette",
        ),
    ];

    crate::context::bind_escape_close(
        Signal::derive(move || {
            confirm_full_reset.get() || ch_modal_open.get() || confirm_system_update.get()
        }),
        Callback::new(move |_| {
            confirm_full_reset.set(false);
            ch_modal_open.set(false);
            if !update_applying.get_untracked() {
                confirm_system_update.set(false);
            }
        }),
    );

    view! {
        <div class="animate-fade-in flex-col gap-4" style="width: 100%; padding-bottom: 2rem;">
            <div>
                <h1 class="m-0">{tr!(i18n, "settings.title")}</h1>
                <p class="text-muted m-0 mt-1">{tr!(i18n, "settings.subtitle")}</p>
            </div>

            // Criterion Left-Aligned Sub-Navigation Pill Tabs
            <div class="pill-group" style="width: fit-content; max-width: 100%; flex-wrap: wrap;">
                <button
                    type="button"
                    class=move || if active_tab.get() == SettingsTab::Appearance { "pill-btn active" } else { "pill-btn" }
                    on:click=move |_| active_tab.set(SettingsTab::Appearance)
                >
                    {tr!(i18n, "settings.tabAppearance")}
                </button>
                <button
                    type="button"
                    class=move || if active_tab.get() == SettingsTab::Mailboxes { "pill-btn active" } else { "pill-btn" }
                    on:click=move |_| active_tab.set(SettingsTab::Mailboxes)
                >
                    {tr!(i18n, "settings.tabMailboxes")}
                </button>
                <button
                    type="button"
                    class=move || if active_tab.get() == SettingsTab::AiModels { "pill-btn active" } else { "pill-btn" }
                    on:click=move |_| active_tab.set(SettingsTab::AiModels)
                >
                    {tr!(i18n, "settings.tabAiModels")}
                </button>
                <button
                    type="button"
                    class=move || if active_tab.get() == SettingsTab::Notifications { "pill-btn active" } else { "pill-btn" }
                    on:click=move |_| {
                        browser_perm.set(read_browser_notification_permission());
                        active_tab.set(SettingsTab::Notifications);
                    }
                >
                    {tr!(i18n, "settings.tabNotifications")}
                </button>
                <button
                    type="button"
                    class=move || if active_tab.get() == SettingsTab::Maintenance { "pill-btn active" } else { "pill-btn" }
                    on:click=move |_| active_tab.set(SettingsTab::Maintenance)
                >
                    {tr!(i18n, "settings.tabMaintenance")}
                </button>
                <button
                    type="button"
                    class=move || if active_tab.get() == SettingsTab::SystemLogs { "pill-btn active" } else { "pill-btn" }
                    on:click=move |_| {
                        active_tab.set(SettingsTab::SystemLogs);
                        load_logs();
                    }
                >
                    {tr!(i18n, "settings.tabLogs")}
                </button>
                <button
                    type="button"
                    class=move || if active_tab.get() == SettingsTab::About { "pill-btn active" } else { "pill-btn" }
                    on:click=move |_| active_tab.set(SettingsTab::About)
                >
                    {tr!(i18n, "settings.tabAbout")}
                </button>
            </div>

            {move || match active_tab.get() {
                SettingsTab::Appearance => {
                    let cur_theme = prefs.theme.get();
                    view! {
                        <div class="flex-col gap-4">
                            <div class="glass-panel p-6">
                                <h3 style="margin: 0 0 0.9rem 0;">{tr!(i18n, "settings.themePaletteTitle")}</h3>
                                <div style="display: grid; grid-template-columns: repeat(auto-fit, minmax(215px, 1fr)); gap: 1rem;">
                                    {theme_cards.into_iter().map(|(tid, title_k, desc_k, bg, fg, muted_fg, icon_mode)| {
                                        let is_sel = cur_theme == tid;
                                        let border_col = if is_sel {
                                            "var(--accent-primary)"
                                        } else {
                                            "rgba(128, 128, 128, 0.32)"
                                        };
                                        let shadow = if is_sel {
                                            "0 0 0 3px var(--accent-glow)"
                                        } else {
                                            "none"
                                        };
                                        view! {
                                            <button
                                                type="button"
                                                on:click=move |_| select_theme(tid)
                                                style=format!(
                                                    "padding: 1rem; border-radius: var(--radius-md); cursor: pointer; background: {bg}; color: {fg}; border: 2px solid {border_col}; box-shadow: {shadow}; display: flex; flex-direction: column; gap: 0.55rem; text-align: left; font-family: inherit; transition: transform 0.15s ease, border-color 0.15s ease;"
                                                )
                                            >
                                                <div class="flex items-center justify-between gap-2 w-full">
                                                    <div class="flex items-center gap-2">
                                                        {match icon_mode {
                                                            "sun" => view! {
                                                                <svg width="17" height="17" viewBox="0 0 24 24" fill="none" stroke=fg stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
                                                                    <circle cx="12" cy="12" r="5" />
                                                                    <line x1="12" y1="1" x2="12" y2="3" />
                                                                    <line x1="12" y1="21" x2="12" y2="23" />
                                                                    <line x1="4.22" y1="4.22" x2="5.64" y2="5.64" />
                                                                    <line x1="18.36" y1="18.36" x2="19.78" y2="19.78" />
                                                                    <line x1="1" y1="12" x2="3" y2="12" />
                                                                    <line x1="21" y1="12" x2="23" y2="12" />
                                                                    <line x1="4.22" y1="19.78" x2="5.64" y2="18.36" />
                                                                    <line x1="18.36" y1="5.64" x2="19.78" y2="4.22" />
                                                                </svg>
                                                            }.into_any(),
                                                            "moon" => view! {
                                                                <svg width="17" height="17" viewBox="0 0 24 24" fill="none" stroke=fg stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
                                                                    <path d="M21 12.79A9 9 0 1 1 11.21 3 7 7 0 0 0 21 12.79z" />
                                                                </svg>
                                                            }.into_any(),
                                                            _ => view! {
                                                                <Icon kind=IconKind::Palette size=17 style=format!("color: {fg};") />
                                                            }.into_any(),
                                                        }}
                                                        <strong style=format!("color: {fg}; font-size: 0.92rem;")>
                                                            {move || i18n.t(title_k)}
                                                        </strong>
                                                    </div>
                                                    {if is_sel {
                                                        view! {
                                                            <Icon kind=IconKind::CheckCircle size=18 style="color: var(--accent-primary); flex-shrink: 0;" />
                                                        }.into_any()
                                                    } else {
                                                        view! {
                                                            <span style=format!("width: 18px; height: 18px; border-radius: 50%; background: {bg}; border: 2px solid {fg}; display: inline-block; opacity: 0.55; flex-shrink: 0;") />
                                                        }.into_any()
                                                    }}
                                                </div>
                                                <p class="m-0" style=format!("font-size: 0.78rem; line-height: 1.45; color: {muted_fg};")>
                                                    {move || i18n.t(desc_k)}
                                                </p>
                                            </button>
                                        }
                                    }).collect_view()}
                                </div>
                            </div>

                            // Criterion Language & Localization Card
                            <div class="glass-panel p-6 flex-col gap-3">
                                <div class="flex items-center justify-between flex-wrap gap-3">
                                    <div>
                                        <div class="flex items-center gap-2">
                                            <Icon kind=IconKind::Globe size=18 style="color: var(--accent-primary);" />
                                            <h3 class="m-0" style="font-size: 1.05rem;">{tr!(i18n, "settings.langTitle")}</h3>
                                            <span class="badge badge-muted text-xs">{tr!(i18n, "settings.langBuiltinPack")}</span>
                                        </div>
                                        <p class="text-secondary text-sm m-0 mt-1">{tr!(i18n, "settings.langDesc")}</p>
                                    </div>
                                    <div class="flex items-center gap-2">
                                        <CustomSelect
                                            icon=IconKind::Globe
                                            style="min-width: 200px;"
                                            options=Signal::derive(move || {
                                                let list = i18n.languages.get();
                                                if list.is_empty() {
                                                    vec![
                                                        SelectOption::new("en", "English"),
                                                        SelectOption::new("tr", "Türkçe"),
                                                    ]
                                                } else {
                                                    list.into_iter()
                                                        .map(|l| SelectOption::new(l.code, format!("{} ({})", l.native_name, l.name)))
                                                        .collect()
                                                }
                                            })
                                            value=Signal::derive(move || i18n.lang.get())
                                            on_change=Callback::new(select_lang)
                                        />
                                        <button
                                            type="button"
                                            class="btn btn-secondary btn-sm rounded-full"
                                            on:click=move |_| i18n.refresh_languages()
                                        >
                                            {tr!(i18n, "settings.langReload")}
                                        </button>
                                    </div>
                                </div>
                            </div>

                            // Floating AI Chat Bubble & Setup Guide Toggle Cards
                            <div style="display: grid; grid-template-columns: repeat(auto-fit, minmax(300px, 1fr)); gap: 1rem;">
                                <div class="glass-panel p-5 flex items-center justify-between gap-3">
                                    <div>
                                        <div class="font-semibold text-sm flex items-center gap-2">
                                            <Icon kind=IconKind::MessageSquare size=16 style="color: var(--accent-primary);" />
                                            {tr!(i18n, "settings.chatBubbleTitle")}
                                        </div>
                                        <p class="text-xs text-secondary m-0 mt-1">{tr!(i18n, "settings.chatBubbleDesc")}</p>
                                    </div>
                                    <button
                                        type="button"
                                        class=move || if prefs.enable_chat_bubble.get() { "btn btn-primary btn-sm rounded-full" } else { "btn btn-secondary btn-sm rounded-full" }
                                        on:click=toggle_chat_bubble
                                    >
                                        {move || if prefs.enable_chat_bubble.get() { i18n.t("common.enabled") } else { i18n.t("common.disabled") }}
                                    </button>
                                </div>

                                <div class="glass-panel p-5 flex items-center justify-between gap-3">
                                    <div>
                                        <div class="font-semibold text-sm flex items-center gap-2">
                                            <Icon kind=IconKind::Sparkles size=16 style="color: var(--accent-primary);" />
                                            {tr!(i18n, "settings.onboardingGuideTitle")}
                                        </div>
                                        <p class="text-xs text-secondary m-0 mt-1">{tr!(i18n, "settings.onboardingGuideDesc")}</p>
                                    </div>
                                    <div class="flex items-center gap-2">
                                        <button
                                            type="button"
                                            class="btn btn-ghost btn-sm text-xs"
                                            on:click=move |_| prefs.show_onboarding_modal.set(true)
                                        >
                                            {tr!(i18n, "onboarding.openBtn")}
                                        </button>
                                        <button
                                            type="button"
                                            class=move || if !prefs.disable_onboarding.get() { "btn btn-primary btn-sm rounded-full" } else { "btn btn-secondary btn-sm rounded-full" }
                                            on:click=toggle_onboarding_fab
                                        >
                                            {move || if !prefs.disable_onboarding.get() { i18n.t("common.enabled") } else { i18n.t("common.disabled") }}
                                        </button>
                                    </div>
                                </div>

                                <div class="glass-panel p-5 flex items-center justify-between gap-3">
                                    <div>
                                        <div class="font-semibold text-sm flex items-center gap-2">
                                            <Icon kind=IconKind::Mail size=16 style="color: var(--accent-primary);" />
                                            {tr!(i18n, "settings.sentViaAxiomTitle")}
                                        </div>
                                        <p class="text-xs text-secondary m-0 mt-1">{tr!(i18n, "settings.sentViaAxiomDesc")}</p>
                                        <div class="text-xs text-muted mt-2" style="font-size: 11px;">
                                            "Sent via "
                                            <a
                                                href=APP_REPOSITORY_URL
                                                target="_blank"
                                                rel="noopener noreferrer"
                                                style="color: var(--text-secondary); text-decoration: underline;"
                                            >
                                                "Axiom"
                                            </a>
                                        </div>
                                    </div>
                                    <button
                                        type="button"
                                        class=move || if prefs.enable_sent_via_axiom.get() { "btn btn-primary btn-sm rounded-full" } else { "btn btn-secondary btn-sm rounded-full" }
                                        on:click=toggle_sent_via_axiom
                                    >
                                        {move || if prefs.enable_sent_via_axiom.get() { i18n.t("common.enabled") } else { i18n.t("common.disabled") }}
                                    </button>
                                </div>
                            </div>
                        </div>
                    }.into_any()
                }

                SettingsTab::Mailboxes => view! {
                    <div class="glass-panel p-6">
                        <AccountsPage embedded=true />
                    </div>
                }.into_any(),

                SettingsTab::AiModels => view! {
                    <div class="glass-panel p-6">
                        <ProvidersPage embedded=true />
                    </div>
                }.into_any(),

                SettingsTab::Notifications => view! {
                    <div class="flex-col gap-4">
                        <Show when=move || !settings_msg.get().is_empty()>
                            <div class="alert alert-success">{move || settings_msg.get()}</div>
                        </Show>
                        <Show when=move || !settings_err.get().is_empty()>
                            <div class="alert alert-error">{move || settings_err.get()}</div>
                        </Show>

                        // Incoming Email & Daily Briefing Policy Card
                        <form class="glass-panel p-6 flex-col gap-4" on:submit=save_full_settings>
                            <div class="flex items-center justify-between flex-wrap gap-2">
                                <div>
                                    <h3 class="m-0 flex items-center gap-2">
                                        <Icon kind=IconKind::Bell size=18 style="color: var(--accent-primary);" />
                                        {tr!(i18n, "settings.notifRulesTitle")}
                                    </h3>
                                    <p class="text-xs text-secondary m-0 mt-1">
                                        {tr!(i18n, "settings.notifRulesDesc")}
                                    </p>
                                </div>
                                <button
                                    type="button"
                                    class="btn btn-secondary btn-sm rounded-full"
                                    disabled=move || sending_test_plan.get()
                                    on:click=send_briefing_now
                                >
                                    {move || if sending_test_plan.get() {
                                        i18n.t("myDay.planningBusy")
                                    } else {
                                        i18n.t("settings.sendBriefingNow")
                                    }}
                                </button>
                            </div>

                            <div style="display: grid; grid-template-columns: repeat(auto-fit, minmax(280px, 1fr)); gap: 0.9rem;">
                                <div class="p-4 flex items-center justify-between gap-3" style="border-radius: var(--radius-md); background: var(--bg-tertiary); border: 1px solid var(--border-color);">
                                    <div>
                                        <div class="font-semibold text-sm">{tr!(i18n, "settings.desktopNotifTitle")}</div>
                                        <p class="text-xs text-secondary m-0 mt-1">{tr!(i18n, "settings.desktopNotifDesc")}</p>
                                        <div class="flex items-center gap-2 mt-2">
                                            <span class="badge badge-muted text-xs font-mono">
                                                {move || format!("{}: {}", i18n.t("settings.browserPermission"), browser_perm.get())}
                                            </span>
                                            <Show when=move || { browser_perm.get() == "default" }>
                                                <button
                                                    type="button"
                                                    class="btn btn-secondary btn-sm text-xs rounded-full"
                                                    on:click=request_browser_permission
                                                >
                                                    {tr!(i18n, "settings.allowBrowserBtn")}
                                                </button>
                                            </Show>
                                        </div>
                                    </div>
                                    <button
                                        type="button"
                                        class=move || if settings.get().enable_desktop_notifications { "btn btn-primary btn-sm rounded-full" } else { "btn btn-secondary btn-sm rounded-full" }
                                        on:click=toggle_desktop_notifs
                                    >
                                        {move || if settings.get().enable_desktop_notifications { i18n.t("common.enabled") } else { i18n.t("common.disabled") }}
                                    </button>
                                </div>

                                <div class="p-4 flex items-center justify-between gap-3" style="border-radius: var(--radius-md); background: var(--bg-tertiary); border: 1px solid var(--border-color);">
                                    <div>
                                        <div class="font-semibold text-sm">{tr!(i18n, "settings.muteMarketingTitle")}</div>
                                        <p class="text-xs text-secondary m-0 mt-1">{tr!(i18n, "settings.muteMarketingDesc")}</p>
                                    </div>
                                    <button
                                        type="button"
                                        class=move || if settings.get().mute_marketing_notifications { "btn btn-primary btn-sm rounded-full" } else { "btn btn-secondary btn-sm rounded-full" }
                                        on:click=toggle_mute_marketing
                                    >
                                        {move || if settings.get().mute_marketing_notifications { i18n.t("common.enabled") } else { i18n.t("common.disabled") }}
                                    </button>
                                </div>

                                <div class="p-4 flex items-center justify-between gap-3" style="border-radius: var(--radius-md); background: var(--bg-tertiary); border: 1px solid var(--border-color);">
                                    <div>
                                        <div class="font-semibold text-sm">{tr!(i18n, "settings.eveningWrapupTitle")}</div>
                                        <p class="text-xs text-secondary m-0 mt-1">{tr!(i18n, "settings.eveningWrapupDesc")}</p>
                                    </div>
                                    <button
                                        type="button"
                                        class=move || if settings.get().enable_evening_wrapup { "btn btn-primary btn-sm rounded-full" } else { "btn btn-secondary btn-sm rounded-full" }
                                        on:click=toggle_evening_wrapup
                                    >
                                        {move || if settings.get().enable_evening_wrapup { i18n.t("common.enabled") } else { i18n.t("common.disabled") }}
                                    </button>
                                </div>
                            </div>

                            <div style="display: grid; grid-template-columns: repeat(auto-fit, minmax(200px, 1fr)); gap: 1rem;">
                                <div>
                                    <label class="input-label">{tr!(i18n, "settings.localTimezone")}</label>
                                    <CustomSelect
                                        icon=IconKind::Clock
                                        options=Signal::derive(move || vec![
                                            SelectOption::new("180", "UTC+03:00 (Türkiye / TRT)"),
                                            SelectOption::new("120", "UTC+02:00 (EET)"),
                                            SelectOption::new("60", "UTC+01:00 (CET)"),
                                            SelectOption::new("0", "UTC+00:00 (UTC / GMT)"),
                                            SelectOption::new("240", "UTC+04:00"),
                                            SelectOption::new("-300", "UTC-05:00 (EST)"),
                                            SelectOption::new("-480", "UTC-08:00 (PST)"),
                                        ])
                                        value=Signal::derive(move || settings.get().timezone_offset_minutes.to_string())
                                        on_change=Callback::new(move |v: String| {
                                            if let Ok(mins) = v.parse::<i32>() {
                                                settings.update(|s| s.timezone_offset_minutes = mins);
                                            }
                                        })
                                    />
                                </div>

                                <div>
                                    <label class="input-label">{tr!(i18n, "settings.quietHoursStart")}</label>
                                    <CustomSelect
                                        icon=IconKind::Clock
                                        options=Signal::derive(move || {
                                            (0u8..=23)
                                                .map(|h| SelectOption::new(h.to_string(), format!("{h:02}:00")))
                                                .collect()
                                        })
                                        value=Signal::derive(move || settings.get().quiet_hours_start.to_string())
                                        on_change=Callback::new(move |v: String| {
                                            if let Ok(h) = v.parse::<u8>() {
                                                settings.update(|s| s.quiet_hours_start = h.min(23));
                                            }
                                        })
                                    />
                                </div>

                                <div>
                                    <label class="input-label">{tr!(i18n, "settings.quietHoursEnd")}</label>
                                    <CustomSelect
                                        icon=IconKind::Clock
                                        options=Signal::derive(move || {
                                            (0u8..=23)
                                                .map(|h| SelectOption::new(h.to_string(), format!("{h:02}:00")))
                                                .collect()
                                        })
                                        value=Signal::derive(move || settings.get().quiet_hours_end.to_string())
                                        on_change=Callback::new(move |v: String| {
                                            if let Ok(h) = v.parse::<u8>() {
                                                settings.update(|s| s.quiet_hours_end = h.min(23));
                                            }
                                        })
                                    />
                                </div>

                                <div>
                                    <label class="input-label">{tr!(i18n, "settings.morningBriefingTime")}</label>
                                    <CustomSelect
                                        icon=IconKind::Calendar
                                        options=Signal::derive(move || vec![
                                            SelectOption::new("0 8 * * *", "08:00"),
                                            SelectOption::new("30 8 * * *", "08:30"),
                                            SelectOption::new("0 9 * * *", "09:00"),
                                            SelectOption::new("off", i18n.t("common.disabled")),
                                        ])
                                        value=Signal::derive(move || settings.get().digest_schedule)
                                        on_change=Callback::new(move |v: String| {
                                            settings.update(|s| s.digest_schedule = v);
                                        })
                                    />
                                </div>

                                <div>
                                    <label class="input-label">{tr!(i18n, "settings.eveningWrapupHour")}</label>
                                    <CustomSelect
                                        icon=IconKind::Clock
                                        options=Signal::derive(move || vec![
                                            SelectOption::new("17", "17:00"),
                                            SelectOption::new("18", "18:00"),
                                            SelectOption::new("19", "19:00"),
                                            SelectOption::new("20", "20:00"),
                                            SelectOption::new("21", "21:00"),
                                        ])
                                        value=Signal::derive(move || settings.get().evening_wrapup_hour.to_string())
                                        on_change=Callback::new(move |v: String| {
                                            if let Ok(h) = v.parse::<u8>() {
                                                settings.update(|s| s.evening_wrapup_hour = h.min(23));
                                            }
                                        })
                                    />
                                </div>
                            </div>

                            <div class="flex justify-end">
                                <button
                                    type="submit"
                                    class="btn btn-primary btn-sm rounded-full"
                                    disabled=move || settings_saving.get()
                                >
                                    {move || if settings_saving.get() { i18n.t("common.saving") } else { i18n.t("common.save") }}
                                </button>
                            </div>
                        </form>

                        // Telegram Personal Assistant Bot Setup Card
                        <div class="glass-panel p-6 flex-col gap-4">
                            <div class="flex items-start justify-between gap-3 flex-wrap">
                                <div>
                                    <h3 class="m-0 flex items-center gap-2">
                                        <Icon kind=IconKind::Send size=18 style="color: var(--accent-primary);" />
                                        {tr!(i18n, "settings.telegramCardTitle")}
                                    </h3>
                                    <p class="text-xs text-secondary m-0 mt-1">
                                        {tr!(i18n, "settings.telegramCardDesc")}
                                    </p>
                                </div>
                                <Show when=move || auth.can_write()>
                                    <button
                                        type="button"
                                        class="btn btn-primary btn-sm rounded-full text-xs"
                                        on:click=move |_| {
                                            ch_editing_id.set(None);
                                            ch_name.set("Telegram Assistant".to_string());
                                            ch_bot_token.set(String::new());
                                            ch_chat_ids.set(String::new());
                                            ch_enabled.set(true);
                                            ch_err.set(String::new());
                                            ch_modal_open.set(true);
                                        }
                                    >
                                        {tr!(i18n, "settings.connectTelegramBtn")}
                                    </button>
                                </Show>
                            </div>

                            <Show when=move || !ch_msg.get().is_empty()>
                                <div class="alert alert-success">{move || ch_msg.get()}</div>
                            </Show>
                            <Show when=move || !ch_err.get().is_empty()>
                                <div class="alert alert-error">{move || ch_err.get()}</div>
                            </Show>

                            // Existing Telegram Bot List
                            <Show when=move || !channels.get().is_empty()>
                                <div class="flex-col gap-2">
                                    {move || channels.get().into_iter().map(|ch| {
                                        let cid_test = ch.id.clone();
                                        let cid_test_dis = ch.id.clone();
                                        let cid_del = ch.id.clone();
                                        let ch_edit = ch.clone();
                                        let chat_ids_preview = ch
                                            .config_summary
                                            .get("authorizedChatIds")
                                            .map(|v| v.to_string())
                                            .unwrap_or_else(|| "[]".to_string());

                                        view! {
                                            <div
                                                class="p-4 flex items-center justify-between gap-3 flex-wrap"
                                                style="border-radius: var(--radius-md); background: var(--bg-tertiary); border: 1px solid var(--border-color);"
                                            >
                                                <div class="flex-col gap-1">
                                                    <div class="flex items-center gap-2">
                                                        <strong class="text-sm">{ch.name}</strong>
                                                        {if ch.is_enabled {
                                                            view! { <span class="badge badge-success">{tr!(i18n, "common.enabled")}</span> }.into_any()
                                                        } else {
                                                            view! { <span class="badge badge-muted">{tr!(i18n, "common.disabled")}</span> }.into_any()
                                                        }}
                                                    </div>
                                                    <span class="text-xs text-muted font-mono">
                                                        {format!("Chat IDs: {chat_ids_preview}")}
                                                    </span>
                                                    {ch.last_error.filter(|e| !e.trim().is_empty()).map(|err| view! {
                                                        <span class="text-xs" style="color: var(--error);">{err}</span>
                                                    })}
                                                </div>

                                                <div class="flex items-center gap-2">
                                                    <button
                                                        type="button"
                                                        class="btn btn-secondary btn-sm rounded-full text-xs"
                                                        disabled=move || ch_testing_id.get().as_deref() == Some(&cid_test_dis)
                                                        on:click=move |_| {
                                                            let id = cid_test.clone();
                                                            ch_testing_id.set(Some(id.clone()));
                                                            ch_msg.set(String::new());
                                                            ch_err.set(String::new());
                                                            spawn_local(async move {
                                                                match api_post_json::<ChannelTestResultDto, _>(&format!("/channels/{id}/test"), &json!({})).await {
                                                                    Ok(res) if res.success => ch_msg.set(res.message),
                                                                    Ok(res) => ch_err.set(res.error.unwrap_or(res.message)),
                                                                    Err(e) => ch_err.set(e),
                                                                }
                                                                ch_testing_id.set(None);
                                                                load_channels();
                                                            });
                                                        }
                                                    >
                                                        {tr!(i18n, "channels.testBtn")}
                                                    </button>
                                                    <button
                                                        type="button"
                                                        class="btn btn-secondary btn-sm text-xs"
                                                        on:click=move |_| {
                                                            let ids_csv = ch_edit
                                                                .config_summary
                                                                .get("authorizedChatIds")
                                                                .and_then(|v| v.as_array())
                                                                .map(|arr| {
                                                                    arr.iter()
                                                                        .filter_map(|x| x.as_i64().map(|n| n.to_string()))
                                                                        .collect::<Vec<_>>()
                                                                        .join(", ")
                                                                })
                                                                .unwrap_or_default();
                                                            ch_editing_id.set(Some(ch_edit.id.clone()));
                                                            ch_name.set(ch_edit.name.clone());
                                                            ch_bot_token.set(String::new());
                                                            ch_chat_ids.set(ids_csv);
                                                            ch_enabled.set(ch_edit.is_enabled);
                                                            ch_err.set(String::new());
                                                            ch_modal_open.set(true);
                                                        }
                                                    >
                                                        {tr!(i18n, "common.edit")}
                                                    </button>
                                                    <button
                                                        type="button"
                                                        class="btn btn-outline-danger btn-sm text-xs"
                                                        on:click=move |_| {
                                                            let id = cid_del.clone();
                                                            spawn_local(async move {
                                                                if api_delete::<Value>(&format!("/channels/{id}")).await.is_ok() {
                                                                    load_channels();
                                                                }
                                                            });
                                                        }
                                                    >
                                                        <Icon kind=IconKind::Trash size=13 />
                                                    </button>
                                                </div>
                                            </div>
                                        }
                                    }).collect_view()}
                                </div>
                            </Show>

                            // Add / Edit Telegram Channel Modal
                            <Show when=move || ch_modal_open.get() && auth.can_write()>
                                <div class="modal-backdrop-resp" on:click=move |_| ch_modal_open.set(false)>
                                    <div
                                        class="modal-panel-resp glass-panel"
                                        role="dialog"
                                        aria-modal="true"
                                        style="width: 520px; max-width: 95vw;"
                                        on:click=move |ev| ev.stop_propagation()
                                    >
                                        <div class="modal-header-resp">
                                            <h3 class="m-0">
                                                {move || if ch_editing_id.get().is_some() {
                                                    i18n.t("common.edit")
                                                } else {
                                                    i18n.t("settings.connectTelegramBtn")
                                                }}
                                            </h3>
                                            <button
                                                type="button"
                                                class="btn btn-ghost btn-sm"
                                                aria-label=move || i18n.t("common.close")
                                                on:click=move |_| ch_modal_open.set(false)
                                            >
                                                <Icon kind=IconKind::X size=16 />
                                            </button>
                                        </div>
                                        <form class="modal-body-resp flex-col gap-3" style="padding: 1.25rem;" on:submit=save_telegram_channel>
                                            <Show when=move || !ch_err.get().is_empty()>
                                                <div class="alert alert-error text-xs">{move || ch_err.get()}</div>
                                            </Show>
                                            <div>
                                                <label class="input-label">{tr!(i18n, "channels.nameLabel")}</label>
                                                <input
                                                    type="text"
                                                    class="input-field"
                                                    prop:value=move || ch_name.get()
                                                    on:input=move |ev| ch_name.set(event_target_value(&ev))
                                                />
                                            </div>
                                            <div>
                                                <label class="input-label">{tr!(i18n, "channels.botTokenLabel")}</label>
                                                <input
                                                    type="password"
                                                    class="input-field"
                                                    placeholder=move || if ch_editing_id.get().is_some() {
                                                        i18n.t("accounts.keepCurrentBlank")
                                                    } else {
                                                        "123456789:ABCdef...".to_string()
                                                    }
                                                    prop:value=move || ch_bot_token.get()
                                                    on:input=move |ev| ch_bot_token.set(event_target_value(&ev))
                                                />
                                            </div>
                                            <div>
                                                <label class="input-label">{tr!(i18n, "channels.authorizedChatIds")}</label>
                                                <input
                                                    type="text"
                                                    class="input-field"
                                                    placeholder="123456789"
                                                    prop:value=move || ch_chat_ids.get()
                                                    on:input=move |ev| ch_chat_ids.set(event_target_value(&ev))
                                                />
                                            </div>
                                            <label class="flex items-center gap-2 text-xs text-secondary cursor-pointer">
                                                <input
                                                    type="checkbox"
                                                    prop:checked=move || ch_enabled.get()
                                                    on:change=move |ev| ch_enabled.set(event_target_checked(&ev))
                                                />
                                                {tr!(i18n, "common.enabled")}
                                            </label>
                                            <div class="flex items-center justify-end gap-2 pt-2">
                                                <button
                                                    type="button"
                                                    class="btn btn-secondary btn-sm rounded-full text-xs"
                                                    on:click=move |_| ch_modal_open.set(false)
                                                >
                                                    {tr!(i18n, "common.cancel")}
                                                </button>
                                                <button
                                                    type="submit"
                                                    class="btn btn-primary btn-sm rounded-full text-xs"
                                                    disabled=move || ch_busy.get()
                                                >
                                                    {move || if ch_editing_id.get().is_some() {
                                                        i18n.t("common.save")
                                                    } else {
                                                        i18n.t("settings.connectTelegramBtn")
                                                    }}
                                                </button>
                                            </div>
                                        </form>
                                    </div>
                                </div>
                            </Show>
                        </div>
                    </div>
                }.into_any(),

                SettingsTab::Maintenance => view! {
                    <div class="flex-col gap-4">
                        <Show when=move || !maint_msg.get().is_empty()>
                            <div class="alert alert-success">{move || maint_msg.get()}</div>
                        </Show>
                        <Show when=move || !maint_err.get().is_empty()>
                            <div class="alert alert-error">{move || maint_err.get()}</div>
                        </Show>
                        <Show when=move || !settings_msg.get().is_empty()>
                            <div class="alert alert-success">{move || settings_msg.get()}</div>
                        </Show>

                        // Reply & Outbound Defaults
                        <form class="glass-panel p-6 flex-col gap-3" on:submit=save_full_settings>
                            <h3 class="m-0">{tr!(i18n, "settings.replyDefaultsTitle")}</h3>
                            <div class="grid-2col">
                                <div>
                                    <label class="input-label">{tr!(i18n, "settings.defaultTone")}</label>
                                    <CustomSelect
                                        options=Signal::derive(move || vec![
                                            SelectOption::new("professional", i18n.t("settings.tone.professional")),
                                            SelectOption::new("friendly", i18n.t("settings.tone.friendly")),
                                            SelectOption::new("brief", i18n.t("settings.tone.brief")),
                                            SelectOption::new("detailed", i18n.t("settings.tone.detailed")),
                                        ])
                                        value=Signal::derive(move || settings.get().default_tone.as_str().to_string())
                                        on_change=Callback::new(move |v: String| {
                                            let tone = match v.as_str() {
                                                "friendly" => AiTone::Friendly,
                                                "brief" => AiTone::Brief,
                                                "detailed" => AiTone::Detailed,
                                                _ => AiTone::Professional,
                                            };
                                            settings.update(|s| s.default_tone = tone);
                                        })
                                    />
                                </div>
                                <div>
                                    <label class="input-label">{tr!(i18n, "settings.undoSendSeconds")}</label>
                                    <input
                                        type="number"
                                        min="0"
                                        max="60"
                                        class="input-field"
                                        prop:value=move || settings.get().undo_send_seconds.to_string()
                                        on:input=move |ev| {
                                            if let Ok(sec) = event_target_value(&ev).parse::<u32>() {
                                                settings.update(|s| s.undo_send_seconds = sec.min(60));
                                            }
                                        }
                                    />
                                </div>
                            </div>
                            <div class="flex justify-end">
                                <button type="submit" class="btn btn-primary btn-sm rounded-full" disabled=move || settings_saving.get()>
                                    {tr!(i18n, "common.save")}
                                </button>
                            </div>
                        </form>

                        // AI Pipeline & RAG Index Maintenance
                        <div class="glass-panel p-6 flex-col gap-3">
                            <h3 class="m-0">{tr!(i18n, "settings.pipelineMaintTitle")}</h3>
                            <p class="text-xs text-secondary m-0">{tr!(i18n, "settings.pipelineMaintDesc")}</p>
                            <div class="flex items-center gap-2 flex-wrap">
                                <button
                                    type="button"
                                    class="btn btn-primary btn-sm rounded-full"
                                    disabled=move || maint_busy.get()
                                    on:click=run_requeue_jobs
                                >
                                    {tr!(i18n, "dashboard.requeuePending")}
                                </button>
                                <button
                                    type="button"
                                    class="btn btn-secondary btn-sm rounded-full"
                                    disabled=move || maint_busy.get()
                                    on:click=run_reindex_rag
                                >
                                    {tr!(i18n, "dashboard.reindexRag")}
                                </button>
                                <button
                                    type="button"
                                    class="btn btn-outline-danger btn-sm rounded-full"
                                    disabled=move || maint_busy.get()
                                    on:click=move |_| confirm_full_reset.set(true)
                                >
                                    {tr!(i18n, "dashboard.fullReset")}
                                </button>
                            </div>

                            <Show when=move || confirm_full_reset.get()>
                                <div
                                    class="modal-backdrop-resp"
                                    on:click=move |_| confirm_full_reset.set(false)
                                    on:keydown=move |ev: web_sys::KeyboardEvent| {
                                        if ev.key() == "Escape" {
                                            confirm_full_reset.set(false);
                                        }
                                    }
                                >
                                    <div
                                        class="modal-panel-resp glass-panel"
                                        role="dialog"
                                        aria-modal="true"
                                        style="width: 460px; max-width: 95vw; border-color: color-mix(in srgb, var(--error) 45%, var(--border-color));"
                                        on:click=move |ev| ev.stop_propagation()
                                    >
                                        <div class="modal-header-resp">
                                            <h3 class="m-0" style="color: var(--error);">{tr!(i18n, "dashboard.fullReset")}</h3>
                                            <button
                                                type="button"
                                                class="btn btn-ghost btn-sm"
                                                aria-label=move || i18n.t("common.close")
                                                on:click=move |_| confirm_full_reset.set(false)
                                            >
                                                <Icon kind=IconKind::X size=16 />
                                            </button>
                                        </div>
                                        <div class="modal-body-resp flex-col gap-3" style="padding: 1.25rem;">
                                            <p class="text-sm text-secondary m-0">
                                                {tr!(i18n, "dashboard.fullResetConfirm")}
                                            </p>
                                        </div>
                                        <div class="modal-footer-resp">
                                            <button
                                                type="button"
                                                class="btn btn-secondary btn-sm rounded-full"
                                                disabled=move || maint_busy.get()
                                                on:click=move |_| confirm_full_reset.set(false)
                                            >
                                                {tr!(i18n, "common.cancel")}
                                            </button>
                                            <button
                                                type="button"
                                                class="btn btn-danger btn-sm rounded-full"
                                                disabled=move || maint_busy.get()
                                                on:click=run_full_mail_reset
                                            >
                                                {tr!(i18n, "dashboard.fullResetBtn")}
                                            </button>
                                        </div>
                                    </div>
                                </div>
                            </Show>
                        </div>

                        // Software Updates from GitHub Card (Admin Maintenance)
                        <Show when=move || auth.is_admin()>
                            <div class="glass-panel p-6 flex-col gap-4">
                                <div class="flex items-start justify-between flex-wrap gap-3">
                                    <div style="max-width: 680px;">
                                        <h3 class="m-0">{tr!(i18n, "settings.updateTitle")}</h3>
                                        <p class="text-xs text-secondary m-0 mt-1">
                                            {tr!(i18n, "settings.updateDesc")}
                                        </p>
                                    </div>
                                    <div class="flex items-center gap-2 flex-wrap">
                                        <button
                                            type="button"
                                            class="btn btn-secondary btn-sm rounded-full"
                                            disabled=move || update_checking.get() || update_applying.get()
                                            on:click=move |_| load_update_status(true)
                                        >
                                            {move || if update_checking.get() {
                                                i18n.t("settings.updateCheckingBtn")
                                            } else {
                                                i18n.t("settings.updateCheckBtn")
                                            }}
                                        </button>
                                        <Show when=move || {
                                            update_status
                                                .get()
                                                .map(|s| s.update_available && s.can_self_update)
                                                .unwrap_or(false)
                                        }>
                                            <button
                                                type="button"
                                                class="btn btn-primary btn-sm rounded-full"
                                                disabled=move || update_applying.get() || update_checking.get()
                                                on:click=move |_| confirm_system_update.set(true)
                                            >
                                                {move || if update_applying.get() {
                                                    i18n.t("settings.updateApplyingBtn")
                                                } else {
                                                    i18n.t("settings.updateApplyBtn")
                                                }}
                                            </button>
                                        </Show>
                                    </div>
                                </div>

                                <Show when=move || !update_err.get().is_empty()>
                                    <div class="alert alert-error text-xs">{move || update_err.get()}</div>
                                </Show>

                                {move || {
                                    let Some(st) = update_status.get() else {
                                        return view! {
                                            <div
                                                class="p-3 text-xs text-muted"
                                                style="border-radius: var(--radius-md); background: var(--bg-tertiary); border: 1px solid var(--border-light);"
                                            >
                                                {tr!(i18n, "settings.updateCheckingBtn")}
                                            </div>
                                        }.into_any();
                                    };

                                    let cur_short_sha = st
                                        .current_exe_sha256
                                        .as_deref()
                                        .map(|h| h.chars().take(12).collect::<String>());
                                    let exp_short_sha = st
                                        .expected_sha256
                                        .as_deref()
                                        .map(|h| h.chars().take(12).collect::<String>());
                                    let latest_tag_display = st
                                        .latest_tag
                                        .clone()
                                        .unwrap_or_else(|| "—".to_string());
                                    let size_label = st.asset_size_bytes.map(|b| {
                                        format!("{:.1} MiB", (b as f64) / (1024.0 * 1024.0))
                                    });
                                    let checked_fmt = st
                                        .checked_at
                                        .as_deref()
                                        .map(format_tr_datetime);
                                    let status_badge = if st.update_available {
                                        let lbl = i18n.tf(
                                            "settings.updateAvailableBadge",
                                            &[("tag", &latest_tag_display)],
                                        );
                                        view! { <span class="badge badge-accent font-mono">{lbl}</span> }.into_any()
                                    } else {
                                        view! {
                                            <span class="badge badge-muted font-mono" style="color: var(--success);">
                                                {tr!(i18n, "settings.updateUpToDateBadge")}
                                            </span>
                                        }.into_any()
                                    };

                                    view! {
                                        <div
                                            class="p-4 flex-col gap-3"
                                            style="border-radius: var(--radius-md); background: var(--bg-tertiary); border: 1px solid var(--border-light);"
                                        >
                                            <div class="flex items-center justify-between flex-wrap gap-2">
                                                <div class="flex items-center gap-2 flex-wrap">
                                                    {status_badge}
                                                    {checked_fmt.map(|t| {
                                                        let txt = i18n.tf("settings.updateCheckedAtLabel", &[("time", &t)]);
                                                        view! { <span class="text-xs text-muted">{txt}</span> }
                                                    })}
                                                </div>
                                                {st.release_url.clone().map(|url| view! {
                                                    <a
                                                        href=url
                                                        target="_blank"
                                                        rel="noopener noreferrer"
                                                        class="text-xs font-semibold"
                                                        style="color: var(--accent-primary); text-decoration: none;"
                                                    >
                                                        {tr!(i18n, "settings.updateViewReleaseLink")}
                                                    </a>
                                                })}
                                            </div>

                                            <div style="display: grid; grid-template-columns: repeat(auto-fit, minmax(190px, 1fr)); gap: 0.75rem;">
                                                <div>
                                                    <div class="text-xs text-muted">{tr!(i18n, "settings.updateCurrentLabel")}</div>
                                                    <div class="font-mono text-sm font-semibold">{st.current_version.clone()}</div>
                                                    {cur_short_sha.map(|s| view! {
                                                        <div class="text-xs text-muted font-mono">{format!("sha256:{s}")}</div>
                                                    })}
                                                </div>
                                                <div>
                                                    <div class="text-xs text-muted">{tr!(i18n, "settings.updateLatestLabel")}</div>
                                                    <div class="font-mono text-sm font-semibold">{latest_tag_display.clone()}</div>
                                                    {exp_short_sha.map(|s| view! {
                                                        <div class="text-xs text-muted font-mono">{format!("sha256:{s}")}</div>
                                                    })}
                                                </div>
                                                {st.asset_name.clone().map(|aname| {
                                                    let aname_title = aname.clone();
                                                    view! {
                                                        <div>
                                                            <div class="text-xs text-muted">{tr!(i18n, "settings.updateAssetLabel")}</div>
                                                            <div class="font-mono text-xs truncate" title=aname_title>{aname}</div>
                                                            {size_label.map(|sz| view! {
                                                                <div class="text-xs text-muted font-mono">{sz}</div>
                                                            })}
                                                        </div>
                                                    }
                                                })}
                                            </div>

                                            {st.cannot_update_reason.clone().map(|reason| view! {
                                                <p class="text-xs text-muted m-0">{reason}</p>
                                            })}

                                            {st.release_notes.clone().filter(|n| st.update_available && !n.trim().is_empty()).map(|notes| view! {
                                                <div class="flex-col gap-1 pt-1" style="border-top: 1px solid var(--border-color);">
                                                    <div class="text-xs font-semibold text-secondary">
                                                        {tr!(i18n, "settings.updateReleaseNotesLabel")}
                                                    </div>
                                                    <pre
                                                        class="text-xs text-secondary font-mono m-0 p-3"
                                                        style="max-height: 180px; overflow-y: auto; white-space: pre-wrap; word-break: break-word; border-radius: var(--radius-sm); background: var(--bg-secondary); border: 1px solid var(--border-color);"
                                                    >
                                                        {notes}
                                                    </pre>
                                                </div>
                                            })}
                                        </div>
                                    }.into_any()
                                }}

                                <Show when=move || confirm_system_update.get()>
                                    <div
                                        class="modal-backdrop-resp"
                                        on:click=move |_| {
                                            if !update_applying.get_untracked() {
                                                confirm_system_update.set(false);
                                            }
                                        }
                                    >
                                        <div
                                            class="modal-panel-resp glass-panel"
                                            role="dialog"
                                            aria-modal="true"
                                            style="width: 500px; max-width: 95vw;"
                                            on:click=move |ev| ev.stop_propagation()
                                        >
                                            <div class="modal-header-resp">
                                                <h3 class="m-0">
                                                    {move || {
                                                        let tag = update_status
                                                            .get()
                                                            .and_then(|s| s.latest_tag)
                                                            .unwrap_or_else(app_version_tag);
                                                        i18n.tf("settings.updateConfirmTitle", &[("tag", &tag)])
                                                    }}
                                                </h3>
                                                <button
                                                    type="button"
                                                    class="btn btn-ghost btn-sm"
                                                    aria-label=move || i18n.t("common.close")
                                                    disabled=move || update_applying.get()
                                                    on:click=move |_| confirm_system_update.set(false)
                                                >
                                                    <Icon kind=IconKind::X size=16 />
                                                </button>
                                            </div>
                                            <div class="modal-body-resp flex-col gap-3" style="padding: 1.25rem;">
                                                <p class="text-sm text-secondary m-0">
                                                    {tr!(i18n, "settings.updateConfirmDesc")}
                                                </p>
                                                {move || {
                                                    let busy = update_status
                                                        .get()
                                                        .map(|s| s.ai_busy_tasks)
                                                        .unwrap_or(0);
                                                    if busy > 0 {
                                                        let msg = i18n.tf(
                                                            "settings.updateBusyWarning",
                                                            &[("count", &busy.to_string())],
                                                        );
                                                        Some(view! {
                                                            <div class="alert alert-error text-xs m-0">{msg}</div>
                                                        })
                                                    } else {
                                                        None
                                                    }
                                                }}
                                                <Show when=move || update_applying.get()>
                                                    <div class="text-xs font-mono" style="color: var(--accent-primary);">
                                                        {tr!(i18n, "settings.updateApplyingProgress")}
                                                    </div>
                                                </Show>
                                            </div>
                                            <div class="modal-footer-resp">
                                                <button
                                                    type="button"
                                                    class="btn btn-secondary btn-sm rounded-full"
                                                    disabled=move || update_applying.get()
                                                    on:click=move |_| confirm_system_update.set(false)
                                                >
                                                    {tr!(i18n, "common.cancel")}
                                                </button>
                                                <button
                                                    type="button"
                                                    class="btn btn-primary btn-sm rounded-full"
                                                    disabled=move || update_applying.get()
                                                    on:click=run_system_update
                                                >
                                                    {move || if update_applying.get() {
                                                        i18n.t("settings.updateApplyingBtn")
                                                    } else {
                                                        i18n.t("settings.updateConfirmBtn")
                                                    }}
                                                </button>
                                            </div>
                                        </div>
                                    </div>
                                </Show>
                            </div>
                        </Show>

                        // Workspace Backup & Restore Card (Admin Maintenance)
                        <Show when=move || auth.is_admin()>
                            <div class="glass-panel p-6 flex-col gap-4">
                                <div>
                                    <h3 class="m-0 flex items-center gap-2">
                                        <Icon kind=IconKind::Archive size=17 style="color: var(--accent-primary);" />
                                        {tr!(i18n, "settings.backupTitle")}
                                    </h3>
                                    <p class="text-xs text-secondary m-0 mt-1">
                                        {tr!(i18n, "settings.backupDesc")}
                                    </p>
                                </div>

                                <div class="grid-2col">
                                    // Export Column
                                    <div
                                        class="p-4 flex-col gap-3"
                                        style="border-radius: var(--radius-md); background: var(--bg-tertiary); border: 1px solid var(--border-light);"
                                    >
                                        <div class="font-semibold text-sm flex items-center gap-2">
                                            <Icon kind=IconKind::Download size=14 style="color: var(--accent-primary);" />
                                            {tr!(i18n, "settings.backupExportHeading")}
                                        </div>

                                        <label class="flex items-center gap-2 text-xs cursor-pointer">
                                            <input
                                                type="checkbox"
                                                prop:checked=move || backup_include_attachments.get()
                                                on:change=move |ev| backup_include_attachments.set(event_target_checked(&ev))
                                            />
                                            <span>{tr!(i18n, "settings.backupIncludeAttachments")}</span>
                                        </label>

                                        <label class="flex items-center gap-2 text-xs cursor-pointer">
                                            <input
                                                type="checkbox"
                                                prop:checked=move || backup_encrypt_enabled.get()
                                                on:change=move |ev| {
                                                    let checked = event_target_checked(&ev);
                                                    backup_encrypt_enabled.set(checked);
                                                    if !checked {
                                                        backup_export_passphrase.set(String::new());
                                                        backup_export_passphrase_confirm.set(String::new());
                                                    }
                                                }
                                            />
                                            <span>{tr!(i18n, "settings.backupEncryptCheckbox")}</span>
                                        </label>

                                        <Show
                                            when=move || backup_encrypt_enabled.get()
                                            fallback=move || view! {
                                                <p class="text-xs text-muted m-0">
                                                    {tr!(i18n, "settings.backupPlainKeyHint")}
                                                </p>
                                            }
                                        >
                                            <div class="flex-col gap-2">
                                                <input
                                                    type="password"
                                                    class="input-field"
                                                    placeholder=move || i18n.t("settings.backupPassphrasePlaceholder")
                                                    prop:value=move || backup_export_passphrase.get()
                                                    on:input=move |ev| backup_export_passphrase.set(event_target_value(&ev))
                                                />
                                                <input
                                                    type="password"
                                                    class="input-field"
                                                    placeholder=move || i18n.t("settings.backupPassphraseConfirmPlaceholder")
                                                    prop:value=move || backup_export_passphrase_confirm.get()
                                                    on:input=move |ev| backup_export_passphrase_confirm.set(event_target_value(&ev))
                                                />
                                            </div>
                                        </Show>

                                        <div class="flex justify-start pt-1">
                                            <button
                                                type="button"
                                                class="btn btn-primary btn-sm rounded-full"
                                                disabled=move || backup_exporting.get() || backup_importing.get()
                                                on:click=run_backup_export
                                            >
                                                {move || if backup_exporting.get() {
                                                    i18n.t("settings.backupExportingBtn")
                                                } else {
                                                    i18n.t("settings.backupExportBtn")
                                                }}
                                            </button>
                                        </div>
                                    </div>

                                    // Import Column
                                    <div
                                        class="p-4 flex-col gap-3"
                                        style="border-radius: var(--radius-md); background: var(--bg-tertiary); border: 1px solid var(--border-light);"
                                    >
                                        <div class="font-semibold text-sm flex items-center gap-2">
                                            <Icon kind=IconKind::Database size=14 style="color: var(--accent-primary);" />
                                            {tr!(i18n, "settings.backupImportHeading")}
                                        </div>

                                        <div>
                                            <input
                                                node_ref=backup_file_input_ref
                                                type="file"
                                                accept=".zip,application/zip"
                                                class="input-field text-xs"
                                                disabled=move || backup_importing.get() || backup_exporting.get()
                                                on:change=move |_| {
                                                    confirm_backup_import.set(false);
                                                    let fname = backup_file_input_ref
                                                        .get_untracked()
                                                        .and_then(|el| el.files())
                                                        .and_then(|fl| fl.get(0))
                                                        .map(|f| f.name())
                                                        .unwrap_or_default();
                                                    backup_selected_name.set(fname);
                                                }
                                            />
                                        </div>

                                        <label class="flex items-center gap-2 text-xs cursor-pointer">
                                            <input
                                                type="checkbox"
                                                prop:checked=move || backup_import_encrypted.get()
                                                on:change=move |ev| {
                                                    let checked = event_target_checked(&ev);
                                                    backup_import_encrypted.set(checked);
                                                    if !checked {
                                                        backup_import_passphrase.set(String::new());
                                                    }
                                                }
                                            />
                                            <span>{tr!(i18n, "settings.backupImportEncryptedCheckbox")}</span>
                                        </label>

                                        <Show when=move || backup_import_encrypted.get()>
                                            <input
                                                type="password"
                                                class="input-field"
                                                placeholder=move || i18n.t("settings.backupImportPassphrasePlaceholder")
                                                prop:value=move || backup_import_passphrase.get()
                                                on:input=move |ev| backup_import_passphrase.set(event_target_value(&ev))
                                            />
                                        </Show>

                                        <p class="text-xs text-muted m-0">
                                            {tr!(i18n, "settings.backupImportSafetyHint")}
                                        </p>

                                        <div class="flex items-center gap-2 flex-wrap pt-1">
                                            <Show
                                                when=move || confirm_backup_import.get()
                                                fallback=move || view! {
                                                    <button
                                                        type="button"
                                                        class="btn btn-secondary btn-sm rounded-full"
                                                        disabled=move || {
                                                            backup_importing.get()
                                                                || backup_exporting.get()
                                                                || backup_selected_name.get().trim().is_empty()
                                                        }
                                                        on:click=move |_| confirm_backup_import.set(true)
                                                    >
                                                        {move || if backup_importing.get() {
                                                            i18n.t("settings.backupImportingBtn")
                                                        } else {
                                                            i18n.t("settings.backupImportBtn")
                                                        }}
                                                    </button>
                                                }
                                            >
                                                <button
                                                    type="button"
                                                    class="btn btn-primary btn-sm rounded-full"
                                                    disabled=move || backup_importing.get()
                                                    on:click=run_backup_import
                                                >
                                                    {tr!(i18n, "settings.backupImportConfirmBtn")}
                                                </button>
                                                <button
                                                    type="button"
                                                    class="btn btn-ghost btn-sm rounded-full"
                                                    disabled=move || backup_importing.get()
                                                    on:click=move |_| confirm_backup_import.set(false)
                                                >
                                                    {tr!(i18n, "common.cancel")}
                                                </button>
                                            </Show>
                                        </div>
                                    </div>
                                </div>
                            </div>
                        </Show>

                        // Stop Server Process Card (Criterion Parity)
                        <Show when=move || auth.is_admin()>
                            <div class="glass-panel p-6 flex items-center justify-between flex-wrap gap-3" style="border-color: color-mix(in srgb, var(--error) 35%, var(--border-color));">
                                <div>
                                    <h3 class="m-0 flex items-center gap-2" style="color: var(--error);">
                                        <Icon kind=IconKind::Power size=17 style="color: var(--error);" />
                                        {tr!(i18n, "settings.stopServerTitle")}
                                    </h3>
                                    <p class="text-xs text-secondary m-0 mt-1">{tr!(i18n, "settings.stopServerDesc")}</p>
                                </div>
                                <button
                                    type="button"
                                    class="btn btn-outline-danger btn-sm rounded-full"
                                    on:click=move |_| shutdown_open.set(true)
                                >
                                    {tr!(i18n, "settings.stopServerBtn")}
                                </button>
                            </div>
                        </Show>
                    </div>
                }.into_any(),

                SettingsTab::SystemLogs => view! {
                    <div class="glass-panel p-6 flex-col gap-3">
                        <div class="flex items-center justify-between flex-wrap gap-2">
                            <div class="flex items-center gap-2">
                                <Icon kind=IconKind::Activity size=18 style="color: var(--accent-primary);" />
                                <h3 class="m-0">{tr!(i18n, "settings.logsAuditTrail")}</h3>
                                <span class="badge badge-muted font-mono">
                                    {move || audit_logs.get().len()}
                                </span>
                            </div>
                            <div class="flex items-center gap-2">
                                <div class="input-with-icon" style="min-width: 240px;">
                                    <Icon kind=IconKind::Search size=14 />
                                    <input
                                        type="text"
                                        class="form-input"
                                        placeholder=move || i18n.t("settings.logsSearchPlaceholder")
                                        prop:value=move || logs_search.get()
                                        on:input=move |ev| logs_search.set(event_target_value(&ev))
                                    />
                                </div>
                                <button
                                    type="button"
                                    class="btn btn-secondary btn-sm rounded-full"
                                    disabled=move || logs_loading.get()
                                    on:click=move |_| load_logs()
                                >
                                    {tr!(i18n, "common.refresh")}
                                </button>
                            </div>
                        </div>

                        <div class="flex-col gap-2" style="max-height: 540px; overflow-y: auto;">
                            {move || {
                                let needle = logs_search.get().trim().to_ascii_lowercase();
                                let filtered: Vec<AuditLogEntry> = audit_logs
                                    .get()
                                    .into_iter()
                                    .filter(|e| {
                                        if needle.is_empty() {
                                            return true;
                                        }
                                        e.action.to_ascii_lowercase().contains(&needle)
                                            || e.entity_type.to_ascii_lowercase().contains(&needle)
                                            || e.details.to_string().to_ascii_lowercase().contains(&needle)
                                    })
                                    .collect();

                                if filtered.is_empty() {
                                    view! {
                                        <p class="text-sm text-muted text-center py-6 m-0">
                                            {tr!(i18n, "audit.noLogs")}
                                        </p>
                                    }.into_any()
                                } else {
                                    view! {
                                        <>
                                            {filtered.into_iter().map(|entry| {
                                                let ts = format_tr_datetime(&entry.created_at);
                                                let det = entry.details.to_string();
                                                view! {
                                                    <div
                                                        class="p-3 flex items-start justify-between gap-3"
                                                        style="border-radius: var(--radius-md); background: var(--bg-tertiary); border: 1px solid var(--border-color);"
                                                    >
                                                        <div class="flex-col gap-1 min-w-0">
                                                            <div class="flex items-center gap-2 flex-wrap">
                                                                <span class="badge badge-accent font-mono text-xs">{entry.action}</span>
                                                                <span class="badge badge-muted text-xs">{entry.entity_type}</span>
                                                            </div>
                                                            <span class="text-xs text-secondary font-mono" style="word-break: break-all;">
                                                                {det}
                                                            </span>
                                                        </div>
                                                        <span class="text-xs text-muted flex-shrink-0">{ts}</span>
                                                    </div>
                                                }
                                            }).collect_view()}
                                        </>
                                    }.into_any()
                                }
                            }}
                        </div>
                    </div>
                }.into_any(),

                // ── 1:1 Criterion About Tab ────────────────────────────────────────
                SettingsTab::About => {
                    let ver_tag = version_info
                        .get()
                        .map(|v| v.version)
                        .unwrap_or_else(app_version_tag);
                    let repo_url = version_info
                        .get()
                        .map(|v| v.repository)
                        .unwrap_or_else(|| APP_REPOSITORY_URL.to_string());
                    let repo_short = repo_url
                        .trim_start_matches("https://")
                        .trim_start_matches("http://")
                        .to_string();
                    let repo_slug = repo_short
                        .strip_prefix("github.com/")
                        .unwrap_or(&repo_short)
                        .to_string();
                    let license_short = APP_LICENSE_URL
                        .trim_start_matches("https://")
                        .trim_start_matches("http://")
                        .trim_start_matches("www.")
                        .to_string();

                    view! {
                        <div class="flex-col gap-4">
                            <div class="glass-panel p-6 flex-col items-center text-center gap-4">
                                <div class="axiom-brand-logo mt-1" style="height: 76px;">
                                    <img src="/axiom-logo-light.png?v=3" alt="Axiom" class="axiom-logo-light" />
                                    <img src="/axiom-logo-dark.png?v=3" alt="Axiom" class="axiom-logo-dark" />
                                </div>
                                <div class="flex items-center justify-center gap-2 flex-wrap">
                                    <span class="badge badge-muted font-mono">
                                        {i18n.tf("settings.versionBadge", &[("version", &ver_tag)])}
                                    </span>
                                    <Show when=move || auth.is_admin()>
                                        {move || {
                                            if let Some(tag) = prefs.update_available_tag.get() {
                                                let lbl = i18n.tf("settings.updateOpenMaintenanceBtn", &[("tag", &tag)]);
                                                view! {
                                                    <button
                                                        type="button"
                                                        class="btn btn-primary btn-sm rounded-full"
                                                        on:click=move |_| active_tab.set(SettingsTab::Maintenance)
                                                    >
                                                        {lbl}
                                                    </button>
                                                }.into_any()
                                            } else {
                                                view! {
                                                    <button
                                                        type="button"
                                                        class="btn btn-secondary btn-sm rounded-full"
                                                        disabled=move || update_checking.get()
                                                        on:click=move |_| load_update_status(true)
                                                    >
                                                        {move || if update_checking.get() {
                                                            i18n.t("settings.updateCheckingBtn")
                                                        } else {
                                                            i18n.t("settings.updateCheckBtn")
                                                        }}
                                                    </button>
                                                }.into_any()
                                            }
                                        }}
                                    </Show>
                                </div>
                                <p class="text-secondary text-sm m-0" style="max-width: 560px; line-height: 1.55;">
                                    {tr!(i18n, "settings.aboutDescription")}
                                </p>

                                <div
                                    style="display: grid; grid-template-columns: repeat(auto-fit, minmax(210px, 1fr)); gap: 0.9rem; width: 100%; max-width: 780px; margin-top: 0.5rem; text-align: left;"
                                >
                                    <div class="p-4" style="border-radius: var(--radius-md); background: var(--bg-glass-hover); border: 1px solid var(--border-color);">
                                        <div class="text-xs text-muted mb-1">{tr!(i18n, "settings.maintainer")}</div>
                                        <a
                                            href="https://yigiterzin.com"
                                            target="_blank"
                                            rel="noopener noreferrer"
                                            class="font-semibold text-sm flex items-center gap-1"
                                            style="color: var(--accent-primary); text-decoration: none;"
                                        >
                                            <span>{"Yigit Erzin"}</span>
                                            <Icon kind=IconKind::ExternalLink size=13 />
                                        </a>
                                        <div class="text-xs text-muted mt-1 font-mono">{"yigiterzin.com"}</div>
                                    </div>

                                    <div class="p-4" style="border-radius: var(--radius-md); background: var(--bg-glass-hover); border: 1px solid var(--border-color);">
                                        <div class="text-xs text-muted mb-1">{tr!(i18n, "settings.githubRepo")}</div>
                                        <a
                                            href=repo_url
                                            target="_blank"
                                            rel="noopener noreferrer"
                                            class="font-semibold text-sm flex items-center gap-1"
                                            style="color: var(--accent-primary); text-decoration: none;"
                                        >
                                            <span>{repo_slug}</span>
                                            <Icon kind=IconKind::ExternalLink size=13 />
                                        </a>
                                        <div class="text-xs text-muted mt-1 font-mono">{repo_short}</div>
                                    </div>

                                    <div class="p-4" style="border-radius: var(--radius-md); background: var(--bg-glass-hover); border: 1px solid var(--border-color);">
                                        <div class="text-xs text-muted mb-1">{tr!(i18n, "settings.runtimeStack")}</div>
                                        <div class="font-semibold text-sm">{"100% Pure Rust + WASM"}</div>
                                        <div class="text-xs text-muted mt-1 font-mono">{"Axum + Leptos CSR + SQLite WAL"}</div>
                                    </div>
                                </div>
                            </div>

                            <div class="glass-panel p-6 flex-col gap-3">
                                <div class="flex items-center justify-between flex-wrap gap-2">
                                    <h3 class="m-0 flex items-center gap-2">
                                        <Icon kind=IconKind::ShieldCheck size=18 style="color: var(--accent-primary);" />
                                        {tr!(i18n, "settings.licenseSectionTitle")}
                                    </h3>
                                    <span class="badge badge-muted font-mono">{format!("SPDX: {APP_LICENSE}")}</span>
                                </div>

                                <div style="border-top: 1px solid var(--border-color); padding-top: 0.85rem;">
                                    <div class="flex items-center justify-between flex-wrap gap-2 mb-2">
                                        <div>
                                            <div class="text-xs text-muted">{tr!(i18n, "settings.licenseLabel")}</div>
                                            <a
                                                href=APP_LICENSE_URL
                                                target="_blank"
                                                rel="noopener noreferrer"
                                                class="font-semibold text-sm flex items-center gap-1"
                                                style="color: var(--accent-primary); text-decoration: none;"
                                            >
                                                <span>{format!("{APP_LICENSE_NAME} (SPDX: {APP_LICENSE})")}</span>
                                                <Icon kind=IconKind::ExternalLink size=13 />
                                            </a>
                                        </div>
                                        <span class="text-xs text-muted font-mono">{license_short}</span>
                                    </div>
                                    <p class="text-secondary text-xs m-0" style="line-height: 1.55;">
                                        {tr!(i18n, "settings.licenseNoticeLine1")}
                                        {" "}
                                        {tr!(i18n, "settings.licenseNoticeLine2")}
                                    </p>
                                </div>
                            </div>
                        </div>
                    }.into_any()
                }
            }}
        </div>
    }
}
