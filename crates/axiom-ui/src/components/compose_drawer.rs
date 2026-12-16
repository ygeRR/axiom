use crate::api::{api_get, api_post_json, format_tr_datetime};
use crate::components::email_viewer::ComposeLaunchPayload;
use crate::components::select::{CustomSelect, SelectOption};
use crate::context::{use_preferences, use_undo_send};
use crate::i18n::use_i18n;
use crate::icons::{Icon, IconKind};
use axiom_shared::{
    render_outbound_preview_html, ComposeForwardRequest, ComposeMode, ComposeQueuedResponse,
    ComposeReplyRequest, ComposeSendRequest, EmailAccountDto, EmailDetailDto,
    OutboundAttachmentInput, RecipientDto, SaveDraftResponse, SaveNewDraftRequest,
    SaveProviderDraftRequest, APP_REPOSITORY_URL,
};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use js_sys::{ArrayBuffer, Uint8Array};
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::{spawn_local, JsFuture};

const DRAFT_STORAGE_KEY: &str = "axiom_compose_autosave";

fn parse_recipient_list(raw: &str) -> Vec<RecipientDto> {
    raw.split([',', ';'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|entry| {
            if let (Some(lt), Some(gt)) = (entry.find('<'), entry.rfind('>')) {
                if lt < gt {
                    let name = entry[..lt].trim().trim_matches('"').to_string();
                    let addr = entry[lt + 1..gt].trim().to_string();
                    return RecipientDto {
                        name: if name.is_empty() { None } else { Some(name) },
                        address: addr,
                    };
                }
            }
            RecipientDto {
                name: None,
                address: entry.to_string(),
            }
        })
        .collect()
}

#[component]
pub fn ComposeDrawer(launch: RwSignal<Option<ComposeLaunchPayload>>) -> impl IntoView {
    let i18n = use_i18n();
    let prefs = use_preferences();
    let undo_ctx = use_undo_send();

    let accounts = RwSignal::new(Vec::<EmailAccountDto>::new());
    let account_id = RwSignal::new(String::new());
    let to_str = RwSignal::new(String::new());
    let cc_str = RwSignal::new(String::new());
    let bcc_str = RwSignal::new(String::new());
    let subject = RwSignal::new(String::new());
    let body_md = RwSignal::new(String::new());
    let attachments = RwSignal::new(Vec::<OutboundAttachmentInput>::new());
    let sending = RwSignal::new(false);
    let err_msg = RwSignal::new(Option::<String>::None);
    let info_msg = RwSignal::new(Option::<String>::None);
    let orig_email = RwSignal::new(Option::<EmailDetailDto>::None);
    let quote_expanded = RwSignal::new(true);
    let preview_mode = RwSignal::new(false);

    Effect::new(move |_| {
        if let Some(payload) = launch.get() {
            err_msg.set(None);
            info_msg.set(None);
            attachments.set(Vec::new());
            orig_email.set(None);
            quote_expanded.set(true);
            preview_mode.set(false);
            to_str.set(payload.to.clone());
            cc_str.set(payload.cc.clone());
            bcc_str.set(String::new());
            subject.set(payload.subject.clone());

            let initial_body_empty = payload.body_markdown.is_empty();
            if payload.mode == ComposeMode::Send && initial_body_empty {
                let saved = web_sys::window()
                    .and_then(|w| w.local_storage().ok().flatten())
                    .and_then(|ls| ls.get_item(DRAFT_STORAGE_KEY).ok().flatten())
                    .unwrap_or_default();
                body_md.set(saved);
            } else {
                body_md.set(payload.body_markdown.clone());
            }

            let preset_aid = payload.account_id.clone().unwrap_or_default();
            account_id.set(preset_aid.clone());
            let target_eid = payload.email_id.clone();
            let launch_mode = payload.mode;

            spawn_local(async move {
                if let Ok(accts) = api_get::<Vec<EmailAccountDto>>("/accounts").await {
                    if account_id.get_untracked().is_empty() {
                        if let Some(first) = accts.first() {
                            account_id.set(first.id.clone());
                        }
                    }
                    if accounts.try_get_untracked().is_some() {
                        accounts.set(accts);
                    }
                }
                if let Some(eid) = target_eid.filter(|s| !s.trim().is_empty()) {
                    if let Ok(detail) = api_get::<EmailDetailDto>(&format!("/emails/{eid}")).await {
                        let still_same = launch
                            .try_get_untracked()
                            .flatten()
                            .and_then(|p| p.email_id)
                            .as_deref()
                            == Some(eid.as_str());
                        if still_same && orig_email.try_get_untracked().is_some() {
                            if matches!(launch_mode, ComposeMode::Reply | ComposeMode::ReplyAll) {
                                if to_str.get_untracked().trim().is_empty() {
                                    let target = detail
                                        .reply_to
                                        .clone()
                                        .filter(|s| !s.trim().is_empty())
                                        .unwrap_or_else(|| detail.from_address.clone());
                                    to_str.set(target);
                                }
                                if initial_body_empty && body_md.get_untracked().trim().is_empty() {
                                    if let Some(ref existing_draft) = detail.draft_reply {
                                        if !existing_draft.trim().is_empty() {
                                            body_md.set(existing_draft.clone());
                                        }
                                    }
                                }
                            }
                            orig_email.set(Some(detail));
                        }
                    }
                }
            });
        }
    });

    // Auto-save new compose body to localStorage
    Effect::new(move |_| {
        let is_new = launch
            .get()
            .map(|p| p.mode == ComposeMode::Send)
            .unwrap_or(false);
        let body = body_md.get();
        if is_new {
            if let Some(ls) = web_sys::window().and_then(|w| w.local_storage().ok().flatten()) {
                let _ = ls.set_item(DRAFT_STORAGE_KEY, &body);
            }
        }
    });

    let on_file_pick = move |ev: leptos::ev::Event| {
        let Ok(input) = ev
            .target()
            .unwrap()
            .dyn_into::<web_sys::HtmlInputElement>()
        else {
            return;
        };
        let Some(files) = input.files() else {
            return;
        };
        for i in 0..files.length() {
            if let Some(file) = files.get(i) {
                let fname = file.name();
                let mime = file.type_();
                spawn_local(async move {
                    if let Ok(ab_js) = JsFuture::from(file.array_buffer()).await {
                        if let Ok(ab) = ab_js.dyn_into::<ArrayBuffer>() {
                            let arr = Uint8Array::new(&ab);
                            let mut bytes = vec![0u8; arr.length() as usize];
                            arr.copy_to(&mut bytes);
                            let b64 = B64.encode(&bytes);
                            if attachments.try_get_untracked().is_some() {
                                attachments.update(|list| {
                                    list.push(OutboundAttachmentInput {
                                        filename: fname,
                                        mime_type: if mime.is_empty() {
                                            None
                                        } else {
                                            Some(mime)
                                        },
                                        content_base64: b64,
                                    });
                                });
                            }
                        }
                    }
                });
            }
        }
    };

    let submit_send = move |_| {
        let Some(payload) = launch.get_untracked() else {
            return;
        };
        err_msg.set(None);
        info_msg.set(None);
        sending.set(true);

        let aid = account_id.get_untracked();
        let to = parse_recipient_list(&to_str.get_untracked());
        let cc = parse_recipient_list(&cc_str.get_untracked());
        let bcc = parse_recipient_list(&bcc_str.get_untracked());
        let subj = subject.get_untracked();
        let body = body_md.get_untracked();
        let atts = attachments.get_untracked();

        spawn_local(async move {
            let res = match payload.mode {
                ComposeMode::Send => {
                    api_post_json::<ComposeQueuedResponse, _>(
                        "/compose/send",
                        &ComposeSendRequest {
                            account_id: aid,
                            to,
                            cc,
                            bcc,
                            subject: subj.clone(),
                            body_markdown: body,
                            body_html: None,
                            attachments: atts,
                        },
                    )
                    .await
                }
                ComposeMode::Reply | ComposeMode::ReplyAll => {
                    let eid = payload.email_id.unwrap_or_default();
                    api_post_json::<ComposeQueuedResponse, _>(
                        &format!("/compose/reply/{eid}"),
                        &ComposeReplyRequest {
                            body_markdown: body,
                            body_html: None,
                            reply_all: payload.mode == ComposeMode::ReplyAll,
                            attachments: atts,
                        },
                    )
                    .await
                }
                ComposeMode::Forward => {
                    let eid = payload.email_id.unwrap_or_default();
                    api_post_json::<ComposeQueuedResponse, _>(
                        &format!("/compose/forward/{eid}"),
                        &ComposeForwardRequest {
                            to,
                            cc,
                            bcc,
                            body_markdown: body,
                            body_html: None,
                            attachments: atts,
                        },
                    )
                    .await
                }
            };

            sending.set(false);
            match res {
                Ok(queued) => {
                    if payload.mode == ComposeMode::Send {
                        if let Some(ls) =
                            web_sys::window().and_then(|w| w.local_storage().ok().flatten())
                        {
                            let _ = ls.remove_item(DRAFT_STORAGE_KEY);
                        }
                    }
                    undo_ctx.push_queued(&queued, &subj);
                    launch.set(None);
                }
                Err(e) => err_msg.set(Some(e)),
            }
        });
    };

    let save_draft = move |_| {
        let Some(payload) = launch.get_untracked() else {
            return;
        };
        err_msg.set(None);
        info_msg.set(None);
        sending.set(true);

        let aid = account_id.get_untracked();
        let to = parse_recipient_list(&to_str.get_untracked());
        let cc = parse_recipient_list(&cc_str.get_untracked());
        let subj = subject.get_untracked();
        let body = body_md.get_untracked();

        spawn_local(async move {
            let res = match (payload.mode, payload.email_id) {
                (ComposeMode::Reply | ComposeMode::ReplyAll, Some(eid)) => {
                    api_post_json::<SaveDraftResponse, _>(
                        &format!("/compose/save-provider-draft/{eid}"),
                        &SaveProviderDraftRequest {
                            body_markdown: Some(body),
                            body: None,
                            reply_all: payload.mode == ComposeMode::ReplyAll,
                        },
                    )
                    .await
                }
                _ => {
                    api_post_json::<SaveDraftResponse, _>(
                        "/compose/save-new-draft",
                        &SaveNewDraftRequest {
                            account_id: aid,
                            to,
                            cc,
                            subject: subj,
                            body_markdown: Some(body),
                            body: None,
                        },
                    )
                    .await
                }
            };
            sending.set(false);
            match res {
                Ok(_) => info_msg.set(Some(i18n.t("emailDetail.draftSaved"))),
                Err(e) => err_msg.set(Some(e)),
            }
        });
    };

    view! {
        <Show when=move || launch.get().is_some()>
            <div class="compose-backdrop">
                <div class="compose-drawer glass-panel">
                    <div class="modal-header-resp">
                        <div class="flex items-center gap-2">
                            <Icon kind=IconKind::PenSquare size=18 style="color: var(--accent-primary);" />
                            <h3 class="m-0">
                                {move || match launch.get().map(|p| p.mode) {
                                    Some(ComposeMode::Reply) => i18n.t("emailDetail.reply"),
                                    Some(ComposeMode::ReplyAll) => i18n.t("emailDetail.replyAllFull"),
                                    Some(ComposeMode::Forward) => i18n.t("emailDetail.forward"),
                                    _ => i18n.t("inbox.composeTitle"),
                                }}
                            </h3>
                        </div>
                        <button type="button" class="btn btn-ghost" on:click=move |_| launch.set(None)>
                            <Icon kind=IconKind::X size=18 />
                        </button>
                    </div>

                    <div class="modal-body-resp flex-col gap-3">
                        <Show when=move || err_msg.get().is_some()>
                            <div class="alert alert-error">
                                {move || err_msg.get().unwrap_or_default()}
                            </div>
                        </Show>
                        <Show when=move || info_msg.get().is_some()>
                            <div class="alert alert-success">
                                {move || info_msg.get().unwrap_or_default()}
                            </div>
                        </Show>

                        <Show when=move || launch.get().map(|p| p.mode == ComposeMode::Send).unwrap_or(false)>
                            <div>
                                <label class="input-label">{tr!(i18n, "compose.fromAccount")}</label>
                                <CustomSelect
                                    icon=IconKind::Mail
                                    options=Signal::derive(move || {
                                        accounts
                                            .get()
                                            .into_iter()
                                            .map(|a| {
                                                SelectOption::new(
                                                    a.id,
                                                    format!("{} <{}>", a.display_name, a.email_address),
                                                )
                                            })
                                            .collect()
                                    })
                                    value=account_id
                                    on_change=Callback::new(move |v: String| account_id.set(v))
                                />
                            </div>
                        </Show>

                        <Show when=move || matches!(launch.get().map(|p| p.mode), Some(ComposeMode::Reply | ComposeMode::ReplyAll))>
                            <div
                                class="text-xs text-secondary flex items-center gap-2 flex-wrap p-2"
                                style="background: var(--bg-tertiary); border: 1px solid var(--border-light); border-radius: var(--radius-sm);"
                            >
                                <span class="font-semibold text-primary">
                                    {tr!(i18n, "compose.replyingTo")} ": "
                                </span>
                                <span>
                                    {move || {
                                        if let Some(orig) = orig_email.get() {
                                            let target = to_str.get();
                                            let addr = if target.trim().is_empty() {
                                                orig.from_address.clone()
                                            } else {
                                                target
                                            };
                                            if !orig.from_name.trim().is_empty()
                                                && !orig.from_name.eq_ignore_ascii_case(&addr)
                                                && addr.eq_ignore_ascii_case(&orig.from_address)
                                            {
                                                format!("{} <{}>", orig.from_name, addr)
                                            } else {
                                                addr
                                            }
                                        } else {
                                            to_str.get()
                                        }
                                    }}
                                </span>
                                {move || {
                                    let cc = cc_str.get();
                                    (!cc.trim().is_empty()).then(|| view! {
                                        <span class="text-muted">
                                            " · " {tr!(i18n, "inbox.composeCc")} ": " {cc}
                                        </span>
                                    })
                                }}
                            </div>
                        </Show>

                        <Show when=move || !matches!(launch.get().map(|p| p.mode), Some(ComposeMode::Reply | ComposeMode::ReplyAll))>
                            <div>
                                <label class="input-label">{tr!(i18n, "inbox.composeTo")}</label>
                                <input
                                    type="text"
                                    class="input-field"
                                    prop:value=move || to_str.get()
                                    on:input=move |ev| to_str.set(event_target_value(&ev))
                                />
                            </div>
                            <div class="grid-2col">
                                <div>
                                    <label class="input-label">{tr!(i18n, "inbox.composeCc")}</label>
                                    <input
                                        type="text"
                                        class="input-field"
                                        prop:value=move || cc_str.get()
                                        on:input=move |ev| cc_str.set(event_target_value(&ev))
                                    />
                                </div>
                                <div>
                                    <label class="input-label">{tr!(i18n, "compose.bcc")}</label>
                                    <input
                                        type="text"
                                        class="input-field"
                                        prop:value=move || bcc_str.get()
                                        on:input=move |ev| bcc_str.set(event_target_value(&ev))
                                    />
                                </div>
                            </div>
                        </Show>

                        <div>
                            <label class="input-label">{tr!(i18n, "inbox.composeSubject")}</label>
                            <input
                                type="text"
                                class="input-field"
                                prop:value=move || subject.get()
                                on:input=move |ev| subject.set(event_target_value(&ev))
                            />
                        </div>

                        <div>
                            <div class="flex items-center justify-between gap-2 mb-1">
                                <label class="input-label m-0">{tr!(i18n, "compose.bodyMarkdown")}</label>
                                <div class="flex items-center gap-1">
                                    <button
                                        type="button"
                                        class=move || if !preview_mode.get() { "btn btn-primary btn-xs rounded-full text-xs" } else { "btn btn-ghost btn-xs rounded-full text-xs" }
                                        on:click=move |_| preview_mode.set(false)
                                    >
                                        <Icon kind=IconKind::Edit size=11 />
                                        {tr!(i18n, "compose.tabEdit")}
                                    </button>
                                    <button
                                        type="button"
                                        class=move || if preview_mode.get() { "btn btn-primary btn-xs rounded-full text-xs" } else { "btn btn-ghost btn-xs rounded-full text-xs" }
                                        on:click=move |_| preview_mode.set(true)
                                    >
                                        <Icon kind=IconKind::Eye size=11 />
                                        {tr!(i18n, "compose.tabOutlookPreview")}
                                    </button>
                                </div>
                            </div>
                            <Show
                                when=move || preview_mode.get()
                                fallback=move || view! {
                                    <div>
                                        <textarea
                                            class="input-field"
                                            rows="8"
                                            placeholder=move || i18n.t("inbox.composeBody")
                                            prop:value=move || body_md.get()
                                            on:input=move |ev| body_md.set(event_target_value(&ev))
                                        />
                                        <Show when=move || prefs.enable_sent_via_axiom.get()>
                                            <div
                                                class="flex items-center justify-between gap-2 px-3 py-1.5 text-xs flex-wrap"
                                                style="margin-top: 4px; background: var(--bg-tertiary); border: 1px dashed var(--border-color); border-radius: var(--radius-sm); font-size: 11px; color: var(--text-muted);"
                                            >
                                                <span>
                                                    "Sent via "
                                                    <a
                                                        href=APP_REPOSITORY_URL
                                                        target="_blank"
                                                        rel="noopener noreferrer"
                                                        style="color: var(--text-secondary); text-decoration: underline;"
                                                    >
                                                        "Axiom"
                                                    </a>
                                                </span>
                                                <span style="opacity: 0.78;">{tr!(i18n, "compose.footerIncludedNote")}</span>
                                            </div>
                                        </Show>
                                    </div>
                                }
                            >
                                <div
                                    style="background: #ffffff; color: #111827; border: 1px solid var(--border-color); border-radius: var(--radius-sm); padding: 12px 14px; min-height: 168px; font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Calibri, sans-serif; font-size: 14px; line-height: 1.5; overflow-wrap: anywhere;"
                                >
                                    <Show when=move || body_md.get().trim().is_empty()>
                                        <div style="color: #9ca3af; font-style: italic; font-size: 13px;">
                                            {tr!(i18n, "compose.outlookPreviewEmpty")}
                                        </div>
                                    </Show>
                                    <div
                                        inner_html=move || render_outbound_preview_html(
                                            &body_md.get(),
                                            prefs.enable_sent_via_axiom.get(),
                                        )
                                    />
                                </div>
                            </Show>
                        </div>

                        <Show when=move || {
                            orig_email.get().is_some()
                                && matches!(
                                    launch.get().map(|p| p.mode),
                                    Some(ComposeMode::Reply | ComposeMode::ReplyAll | ComposeMode::Forward)
                                )
                        }>
                            <div
                                class="p-2"
                                style="background: var(--bg-tertiary); border: 1px solid var(--border-light); border-radius: var(--radius-sm);"
                            >
                                <button
                                    type="button"
                                    class="btn btn-ghost btn-xs w-full flex items-center justify-between text-xs"
                                    on:click=move |_| quote_expanded.update(|v| *v = !*v)
                                >
                                    <span class="flex items-center gap-1 font-medium text-secondary">
                                        <Icon kind=IconKind::Reply size=12 />
                                        {tr!(i18n, "compose.quotedOriginal")}
                                    </span>
                                    <span class="text-muted">
                                        {move || if quote_expanded.get() { "▾" } else { "▸" }}
                                    </span>
                                </button>
                                <Show when=move || quote_expanded.get()>
                                    {move || orig_email.get().map(|orig| {
                                        let sender = if orig.from_name.trim().is_empty()
                                            || orig.from_name.eq_ignore_ascii_case(&orig.from_address)
                                        {
                                            orig.from_address.clone()
                                        } else {
                                            format!("{} <{}>", orig.from_name, orig.from_address)
                                        };
                                        let date_str = format_tr_datetime(&orig.received_at);
                                        let header = i18n
                                            .t("compose.quotedHeader")
                                            .replace("{date}", &date_str)
                                            .replace("{sender}", &sender);
                                        let quoted_body = if !orig.body_text_clean.trim().is_empty() {
                                            orig.body_text_clean.clone()
                                        } else {
                                            orig.body_plain.clone()
                                        };
                                        view! {
                                            <div
                                                class="mt-2 pl-3 text-xs text-secondary"
                                                style="border-left: 2px solid var(--accent-primary); max-height: 150px; overflow-y: auto; white-space: pre-wrap; word-break: break-word;"
                                            >
                                                <div class="text-muted mb-1 font-medium">{header}</div>
                                                <div>{quoted_body}</div>
                                            </div>
                                        }
                                    })}
                                </Show>
                            </div>
                        </Show>

                        <div class="flex items-center justify-between gap-2 flex-wrap">
                            <label class="btn btn-secondary btn-sm rounded-full text-xs cursor-pointer">
                                <Icon kind=IconKind::Paperclip size=14 />
                                {tr!(i18n, "compose.attachFiles")}
                                <input type="file" multiple style="display: none;" on:change=on_file_pick />
                            </label>
                            <div class="flex items-center gap-1 flex-wrap">
                                {move || attachments.get().into_iter().enumerate().map(|(idx, att)| view! {
                                    <span class="badge badge-muted text-xs flex items-center gap-1">
                                        {att.filename}
                                        <button
                                            type="button"
                                            class="btn-inline-x"
                                            on:click=move |_| attachments.update(|list| {
                                                if idx < list.len() { list.remove(idx); }
                                            })
                                        >
                                            "×"
                                        </button>
                                    </span>
                                }).collect_view()}
                            </div>
                        </div>
                    </div>

                    <div class="modal-footer-resp justify-between">
                        <button
                            type="button"
                            class="btn btn-secondary btn-sm rounded-full text-xs"
                            disabled=move || sending.get()
                            on:click=save_draft
                        >
                            <Icon kind=IconKind::Save size=14 />
                            {tr!(i18n, "emailDetail.saveToDrafts")}
                        </button>
                        <div class="flex items-center gap-2">
                            <button type="button" class="btn btn-ghost btn-sm rounded-full" on:click=move |_| launch.set(None)>
                                {tr!(i18n, "common.cancel")}
                            </button>
                            <button
                                type="button"
                                class="btn btn-primary btn-sm rounded-full"
                                disabled=move || sending.get()
                                on:click=submit_send
                            >
                                <Icon kind=IconKind::Send size=15 />
                                {move || if sending.get() { i18n.t("inbox.composeSending") } else { i18n.t("inbox.composeSend") }}
                            </button>
                        </div>
                    </div>
                </div>
            </div>
        </Show>
    }
}
