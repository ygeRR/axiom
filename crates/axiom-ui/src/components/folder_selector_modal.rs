use crate::api::{api_delete, api_get, api_post_empty, api_put_json};
use crate::i18n::use_i18n;
use crate::icons::{Icon, IconKind};
use axiom_shared::{AccountTestResultDto, EmailAccountDto, MailFolderDto, UpdateAccountRequest};
use leptos::prelude::*;
use serde_json::Value;
use wasm_bindgen_futures::spawn_local;

#[component]
pub fn FolderSelectorModal(
    account: RwSignal<Option<EmailAccountDto>>,
    on_saved: Callback<()>,
) -> impl IntoView {
    let i18n = use_i18n();

    let folders = RwSignal::new(Vec::<MailFolderDto>::new());
    let selected = RwSignal::new(Vec::<String>::new());
    let sync_days = RwSignal::new(30u32);
    let two_way_sync = RwSignal::new(false);
    let auto_draft_replies = RwSignal::new(false);
    let loading_folders = RwSignal::new(false);
    let saving = RwSignal::new(false);
    let testing = RwSignal::new(false);
    let confirm_delete = RwSignal::new(false);
    let status_msg = RwSignal::new(Option::<(bool, String)>::None);

    Effect::new(move |_| {
        if let Some(acct) = account.get() {
            selected.set(acct.selected_folders.clone());
            sync_days.set(acct.initial_sync_days);
            two_way_sync.set(acct.two_way_sync);
            auto_draft_replies.set(acct.auto_draft_replies);
            confirm_delete.set(false);
            status_msg.set(None);
            loading_folders.set(true);
            let aid = acct.id.clone();
            spawn_local(async move {
                match api_get::<Vec<MailFolderDto>>(&format!("/accounts/{aid}/folders")).await {
                    Ok(list) => {
                        if folders.try_get_untracked().is_some() {
                            folders.set(list);
                        }
                    }
                    Err(e) => {
                        if status_msg.try_get_untracked().is_some() {
                            status_msg.set(Some((false, e)));
                        }
                    }
                }
                if loading_folders.try_get_untracked().is_some() {
                    loading_folders.set(false);
                }
            });
        }
    });

    let toggle_folder = move |name: String| {
        selected.update(|list| {
            if let Some(pos) = list.iter().position(|x| x == &name) {
                if list.len() > 1 {
                    list.remove(pos);
                }
            } else {
                list.push(name);
            }
        });
    };

    let run_test = move |_| {
        let Some(acct) = account.get_untracked() else {
            return;
        };
        testing.set(true);
        status_msg.set(None);
        spawn_local(async move {
            match api_post_empty::<AccountTestResultDto>(&format!("/accounts/{}/test", acct.id))
                .await
            {
                Ok(res) => status_msg.set(Some((res.success, res.message))),
                Err(e) => status_msg.set(Some((false, e))),
            }
            testing.set(false);
        });
    };

    let save_changes = move |_| {
        let Some(acct) = account.get_untracked() else {
            return;
        };
        saving.set(true);
        status_msg.set(None);
        let req = UpdateAccountRequest {
            selected_folders: Some(selected.get_untracked()),
            initial_sync_days: Some(sync_days.get_untracked().clamp(1, 3650)),
            two_way_sync: Some(two_way_sync.get_untracked()),
            auto_draft_replies: Some(auto_draft_replies.get_untracked()),
            ..Default::default()
        };
        spawn_local(async move {
            match api_put_json::<EmailAccountDto, _>(&format!("/accounts/{}", acct.id), &req).await
            {
                Ok(_) => {
                    saving.set(false);
                    account.set(None);
                    on_saved.run(());
                }
                Err(e) => {
                    saving.set(false);
                    status_msg.set(Some((false, e)));
                }
            }
        });
    };

    let delete_acct = move |_| {
        let Some(acct) = account.get_untracked() else {
            return;
        };
        saving.set(true);
        spawn_local(async move {
            match api_delete::<Value>(&format!("/accounts/{}", acct.id)).await {
                Ok(_) => {
                    saving.set(false);
                    account.set(None);
                    on_saved.run(());
                }
                Err(e) => {
                    saving.set(false);
                    status_msg.set(Some((false, e)));
                }
            }
        });
    };

    crate::context::bind_escape_close(
        Signal::derive(move || account.get().is_some()),
        Callback::new(move |_| account.set(None)),
    );

    view! {
        <Show when=move || account.get().is_some()>
            <div class="modal-backdrop-resp" on:click=move |_| account.set(None)>
                <div
                    class="modal-panel-resp glass-panel"
                    role="dialog"
                    aria-modal="true"
                    style="max-width: 640px; width: 95vw;"
                    on:click=move |ev| ev.stop_propagation()
                >
                    <div class="modal-header-resp">
                        <div class="flex items-center gap-2">
                            <Icon kind=IconKind::Folder size=18 style="color: var(--accent-primary);" />
                            <h3 class="m-0">
                                {move || account.get().map(|a| a.display_name).unwrap_or_default()}
                                {" — "}
                                {tr!(i18n, "accounts.folderSelectorTitle")}
                            </h3>
                        </div>
                        <button
                            type="button"
                            class="btn btn-ghost"
                            aria-label=move || i18n.t("common.close")
                            on:click=move |_| account.set(None)
                        >
                            <Icon kind=IconKind::X size=18 />
                        </button>
                    </div>

                    <div class="modal-body-resp flex-col gap-4">
                        <Show when=move || status_msg.get().is_some()>
                            {move || status_msg.get().map(|(ok, msg)| view! {
                                <div class=if ok { "alert alert-success" } else { "alert alert-error" }>
                                    {msg}
                                </div>
                            })}
                        </Show>

                        <div>
                            <div class="flex items-center justify-between mb-2">
                                <span class="font-semibold text-sm">{tr!(i18n, "accounts.selectFolders")}</span>
                                <button
                                    type="button"
                                    class="btn btn-secondary text-xs"
                                    disabled=move || testing.get()
                                    on:click=run_test
                                >
                                    {move || if testing.get() { i18n.t("accounts.testing") } else { i18n.t("accounts.testConnection") }}
                                </button>
                            </div>
                            {move || if loading_folders.get() {
                                view! { <div class="text-sm text-secondary">{tr!(i18n, "common.loading")}</div> }.into_any()
                            } else {
                                view! {
                                    <div class="folder-checkbox-grid">
                                        {folders.get().into_iter().map(|f| {
                                            let fname = f.name.clone();
                                            let fname_click = f.name.clone();
                                            let is_checked = move || selected.get().iter().any(|s| s == &fname);
                                            view! {
                                                <label class="folder-checkbox-item">
                                                    <input
                                                        type="checkbox"
                                                        prop:checked=is_checked
                                                        on:change=move |_| toggle_folder(fname_click.clone())
                                                    />
                                                    <span class="text-sm">{f.display_name}</span>
                                                    {f.unread_count.map(|u| view! {
                                                        <span class="badge badge-muted text-xs">{u}</span>
                                                    })}
                                                </label>
                                            }
                                        }).collect_view()}
                                    </div>
                                }.into_any()
                            }}
                        </div>

                        <div>
                            <div class="flex items-center justify-between mb-1">
                                <span class="font-semibold text-sm">{tr!(i18n, "accounts.initialSyncWindow")}</span>
                                <span class="badge badge-accent text-xs">{move || format!("{} d", sync_days.get())}</span>
                            </div>
                            <div class="pill-group mb-2">
                                {[2u32, 7, 14, 30, 60, 90].into_iter().map(|d| view! {
                                    <button
                                        type="button"
                                        class=move || if sync_days.get() == d { "pill-btn active" } else { "pill-btn" }
                                        on:click=move |_| sync_days.set(d)
                                    >
                                        {format!("{d}d")}
                                    </button>
                                }).collect_view()}
                            </div>
                            <input
                                type="range"
                                min="2"
                                max="365"
                                prop:value=move || sync_days.get().to_string()
                                on:input=move |ev| {
                                    if let Ok(v) = event_target_value(&ev).parse::<u32>() {
                                        sync_days.set(v);
                                    }
                                }
                                style="width: 100%;"
                            />
                            <div class="text-xs text-muted mt-1">{tr!(i18n, "accounts.syncWindowHint")}</div>
                        </div>

                        <div class="flex-col gap-2">
                            <label class="flex items-center gap-2 cursor-pointer">
                                <input
                                    type="checkbox"
                                    prop:checked=move || two_way_sync.get()
                                    on:change=move |ev| two_way_sync.set(event_target_checked(&ev))
                                />
                                <span class="text-sm font-medium">{tr!(i18n, "accounts.twoWaySync")}</span>
                            </label>
                            <p class="text-xs text-muted m-0">{tr!(i18n, "accounts.twoWaySyncHint")}</p>

                            <label class="flex items-center gap-2 cursor-pointer mt-2">
                                <input
                                    type="checkbox"
                                    prop:checked=move || auto_draft_replies.get()
                                    on:change=move |ev| auto_draft_replies.set(event_target_checked(&ev))
                                />
                                <span class="text-sm font-medium">{tr!(i18n, "accounts.autoDraftReplies")}</span>
                            </label>
                        </div>
                    </div>

                    <div class="modal-footer-resp justify-between">
                        <div>
                            <Show
                                when=move || confirm_delete.get()
                                fallback=move || view! {
                                    <button
                                        type="button"
                                        class="btn btn-outline-danger text-xs"
                                        on:click=move |_| confirm_delete.set(true)
                                    >
                                        {tr!(i18n, "common.delete")}
                                    </button>
                                }
                            >
                                <div class="flex items-center gap-2">
                                    <button
                                        type="button"
                                        class="btn btn-outline-danger text-xs"
                                        disabled=move || saving.get()
                                        on:click=delete_acct
                                    >
                                        {tr!(i18n, "common.confirmDelete")}
                                    </button>
                                    <button
                                        type="button"
                                        class="btn btn-ghost text-xs"
                                        on:click=move |_| confirm_delete.set(false)
                                    >
                                        {tr!(i18n, "common.cancel")}
                                    </button>
                                </div>
                            </Show>
                        </div>
                        <div class="flex items-center gap-2">
                            <button type="button" class="btn btn-ghost" on:click=move |_| account.set(None)>
                                {tr!(i18n, "common.cancel")}
                            </button>
                            <button
                                type="button"
                                class="btn btn-primary"
                                disabled=move || saving.get()
                                on:click=save_changes
                            >
                                {move || if saving.get() { i18n.t("common.saving") } else { i18n.t("common.save") }}
                            </button>
                        </div>
                    </div>
                </div>
            </div>
        </Show>
    }
}
