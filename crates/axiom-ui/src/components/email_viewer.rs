use crate::api::{
    api_delete, api_download_blob, api_get, api_patch_json, api_post_json, format_tr_datetime,
};
use crate::components::ai_draft_bar::{AiDraftBar, DraftBarAction};
use crate::context::{read_ui_pref, use_auth, use_preferences, write_ui_pref};
use crate::i18n::use_i18n;
use crate::icons::{Icon, IconKind};
use axiom_shared::{
    render_outbound_preview_html, ActionItemDto, ActionKind, ArchiveEmailResponse, ComposeMode,
    ContactDto, ContactPolicy, CreateActionRequest, DraftMode, EmailAttachmentSummaryDto,
    EmailDetailDto, GenerateDraftRequest, GenerateDraftResponse, MarkReadRequest, MarkReadResponse,
    Priority, SaveDraftResponse, SaveProviderDraftRequest, SetSenderPolicyRequest,
    ThreadMessageSummaryDto, UpdateLocalDraftRequest, UpdateLocalDraftResponse, APP_REPOSITORY_URL,
};
use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use serde_json::{json, Value};
use wasm_bindgen_futures::spawn_local;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum HtmlViewMode {
    Adapted,
    OriginalLight,
    CleanText,
}

#[derive(Clone, Debug)]
pub struct ComposeLaunchPayload {
    pub mode: ComposeMode,
    pub email_id: Option<String>,
    pub account_id: Option<String>,
    pub to: String,
    pub cc: String,
    pub subject: String,
    pub body_markdown: String,
}

fn unblock_remote_images_client(html: &str) -> String {
    html.replace("data-blocked-src=\"", "src=\"")
}

fn wrap_light_srcdoc(html: &str) -> String {
    format!(
        "<!DOCTYPE html><html><head><meta charset=\"utf-8\"><style>html,body{{background:#ffffff;color:#111827;font-family:system-ui,-apple-system,sans-serif;line-height:1.55;margin:0;padding:14px;}}img{{max-width:100%;height:auto;}}a{{color:#2563eb;}}</style></head><body>{html}</body></html>"
    )
}

fn wrap_adapted_srcdoc(html: &str) -> String {
    format!(
        "<!DOCTYPE html><html><head><meta charset=\"utf-8\"></head><body>{html}</body></html>"
    )
}

fn priority_badge_class(prio: &str) -> &'static str {
    match prio {
        "high" => "badge badge-error",
        "medium" => "badge badge-warning",
        _ => "badge badge-muted",
    }
}

#[component]
pub fn EmailViewer(
    selected_email_id: RwSignal<Option<String>>,
    on_mutated: Callback<()>,
    on_open_compose: Callback<ComposeLaunchPayload>,
) -> impl IntoView {
    let i18n = use_i18n();
    let auth = use_auth();
    let prefs = use_preferences();

    let initial_view_mode = match read_ui_pref("axiom_email_html_view_mode").as_deref() {
        Some("original_light") => HtmlViewMode::OriginalLight,
        Some("clean_text") => HtmlViewMode::CleanText,
        _ => HtmlViewMode::Adapted,
    };
    let initial_draft_tone = read_ui_pref("axiom_email_draft_tone")
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "professional".to_string());

    let detail = RwSignal::new(Option::<EmailDetailDto>::None);
    let loading = RwSignal::new(false);
    let error_msg = RwSignal::new(Option::<String>::None);
    let view_mode = RwSignal::new(initial_view_mode);
    let session_load_remote = RwSignal::new(false);
    let action_busy = RwSignal::new(false);
    let generating_draft = RwSignal::new(false);
    let saving_draft = RwSignal::new(false);
    let draft_panel_open = RwSignal::new(false);
    let draft_preview_mode = RwSignal::new(false);
    let draft_tone = RwSignal::new(initial_draft_tone);

    Effect::new(move |_| {
        write_ui_pref(
            "axiom_email_html_view_mode",
            match view_mode.get() {
                HtmlViewMode::Adapted => "adapted",
                HtmlViewMode::OriginalLight => "original_light",
                HtmlViewMode::CleanText => "clean_text",
            },
        );
    });
    Effect::new(move |_| {
        write_ui_pref("axiom_email_draft_tone", &draft_tone.get());
    });
    let draft_status = RwSignal::new(Option::<(bool, String)>::None);
    let draft_text = RwSignal::new(String::new());
    let undo_stack = RwSignal::new(Vec::<String>::new());
    let assist_success_nonce = RwSignal::new(0u64);
    let assist_focus_nonce = RwSignal::new(0u64);
    let last_saved_draft = RwSignal::new(String::new());
    let autosave_seq = RwSignal::new(0u64);
    let autosave_badge = RwSignal::new(false);
    let banner_msg = RwSignal::new(Option::<(bool, String)>::None);
    let confirm_delete = RwSignal::new(false);
    let reload_nonce = RwSignal::new(0u64);
    let request_gen = RwSignal::new(0u64);
    let last_loaded_email_id = RwSignal::new(Option::<String>::None);

    Effect::new(move |_| {
        let eid_opt = selected_email_id.get();
        let _nonce = reload_nonce.get();
        let theme = prefs.theme.get_untracked();
        let my_gen = request_gen.get_untracked().wrapping_add(1);
        request_gen.set(my_gen);
        session_load_remote.set(false);
        confirm_delete.set(false);
        banner_msg.set(None);
        draft_status.set(None);
        draft_preview_mode.set(false);
        undo_stack.set(Vec::new());
        autosave_badge.set(false);
        autosave_seq.update(|n| *n = n.wrapping_add(1));

        let Some(eid) = eid_opt else {
            detail.set(None);
            last_loaded_email_id.set(None);
            draft_text.set(String::new());
            last_saved_draft.set(String::new());
            draft_panel_open.set(false);
            loading.set(false);
            return;
        };

        let switched_email = last_loaded_email_id.get_untracked().as_deref() != Some(eid.as_str());
        loading.set(true);
        error_msg.set(None);
        spawn_local(async move {
            let res = api_get::<EmailDetailDto>(&format!("/emails/{eid}?theme={theme}")).await;
            let is_current = request_gen.try_get_untracked() == Some(my_gen)
                && selected_email_id.try_get_untracked().flatten().as_deref() == Some(eid.as_str());
            if !is_current {
                return;
            }
            match res {
                Ok(dto) => {
                    if detail.try_get_untracked().is_some() {
                        let initial_draft = dto.draft_reply.clone().unwrap_or_default();
                        let has_initial_draft = !initial_draft.trim().is_empty();
                        draft_text.set(initial_draft.clone());
                        last_saved_draft.set(initial_draft);
                        if switched_email {
                            draft_panel_open.set(has_initial_draft);
                            last_loaded_email_id.set(Some(eid.clone()));
                        }
                        detail.set(Some(dto));
                    }
                }
                Err(e) => {
                    if error_msg.try_get_untracked().is_some() {
                        error_msg.set(Some(e));
                    }
                }
            }
            if loading.try_get_untracked().is_some() {
                loading.set(false);
            }
        });
    });

    let toggle_read = move |_| {
        let Some(d) = detail.get_untracked() else {
            return;
        };
        let next = !d.is_read;
        action_busy.set(true);
        spawn_local(async move {
            match api_patch_json::<MarkReadResponse, _>(
                &format!("/emails/{}/read", d.id),
                &MarkReadRequest { is_read: next },
            )
            .await
            {
                Ok(_) => {
                    action_busy.set(false);
                    reload_nonce.update(|n| *n += 1);
                    on_mutated.run(());
                }
                Err(e) => {
                    action_busy.set(false);
                    banner_msg.set(Some((false, e)));
                }
            }
        });
    };

    let archive_current = move |_| {
        let Some(d) = detail.get_untracked() else {
            return;
        };
        let next = !d.is_archived;
        action_busy.set(true);
        spawn_local(async move {
            match api_post_json::<ArchiveEmailResponse, _>(
                &format!("/emails/{}/archive", d.id),
                &json!({ "archived": next }),
            )
            .await
            {
                Ok(_) => {
                    action_busy.set(false);
                    reload_nonce.update(|n| *n += 1);
                    on_mutated.run(());
                }
                Err(e) => {
                    action_busy.set(false);
                    banner_msg.set(Some((false, e)));
                }
            }
        });
    };

    let add_to_agenda = move |_| {
        let Some(d) = detail.get_untracked() else {
            return;
        };
        if action_busy.get_untracked() {
            return;
        }
        let title = if d.subject.trim().is_empty() {
            format!("Follow up: {}", d.from_address)
        } else {
            d.subject.clone()
        };
        let prio = d.priority.unwrap_or(Priority::Medium);
        let req = CreateActionRequest {
            title,
            details: d.ai_summary.clone(),
            kind: Some(ActionKind::Inbound),
            priority: Some(prio),
            deadline_at: Some(prefs.local_today_ymd()),
            account_id: Some(d.account_id),
            email_id: Some(d.id),
        };
        action_busy.set(true);
        spawn_local(async move {
            match api_post_json::<ActionItemDto, _>("/actions", &req).await {
                Ok(_) => {
                    action_busy.set(false);
                    banner_msg.set(Some((true, i18n.t("inbox.addedToAgenda"))));
                    reload_nonce.update(|n| *n += 1);
                    on_mutated.run(());
                }
                Err(e) => {
                    action_busy.set(false);
                    banner_msg.set(Some((false, e)));
                }
            }
        });
    };

    let set_sender_policy = move |next_policy: ContactPolicy, archive_existing: bool| {
        let Some(d) = detail.get_untracked() else {
            return;
        };
        if action_busy.get_untracked() {
            return;
        }
        let req = SetSenderPolicyRequest {
            email_address: d.from_address.clone(),
            display_name: if d.from_name.trim().is_empty() {
                None
            } else {
                Some(d.from_name.clone())
            },
            account_id: Some(d.account_id.clone()),
            policy: next_policy,
            archive_existing_unread: archive_existing,
        };
        action_busy.set(true);
        spawn_local(async move {
            match api_post_json::<ContactDto, _>("/contacts/policy-by-email", &req).await {
                Ok(c) => {
                    action_busy.set(false);
                    let msg = match c.policy {
                        ContactPolicy::Vip => i18n.t("inbox.markedVip"),
                        ContactPolicy::Ignored => i18n.t("inbox.senderMuted"),
                        _ => i18n.t("inbox.senderPolicyReset"),
                    };
                    banner_msg.set(Some((true, msg)));
                    reload_nonce.update(|n| *n += 1);
                    on_mutated.run(());
                }
                Err(e) => {
                    action_busy.set(false);
                    banner_msg.set(Some((false, e)));
                }
            }
        });
    };

    let delete_current = move |_| {
        let Some(d) = detail.get_untracked() else {
            return;
        };
        confirm_delete.set(false);
        action_busy.set(true);
        spawn_local(async move {
            match api_delete::<Value>(&format!("/emails/{}", d.id)).await {
                Ok(_) => {
                    action_busy.set(false);
                    selected_email_id.set(None);
                    on_mutated.run(());
                }
                Err(e) => {
                    action_busy.set(false);
                    banner_msg.set(Some((false, e)));
                }
            }
        });
    };

    crate::context::bind_escape_close(
        Signal::derive(move || confirm_delete.get()),
        Callback::new(move |_| confirm_delete.set(false)),
    );

    let open_draft_panel = move |_| {
        if detail.get_untracked().is_none() {
            return;
        }
        draft_panel_open.set(true);
        draft_preview_mode.set(false);
        draft_status.set(None);
        banner_msg.set(None);
        assist_focus_nonce.update(|n| *n = n.wrapping_add(1));

        if let Some(doc) = web_sys::window().and_then(|w| w.document()) {
            if let Ok(Some(el)) = doc.query_selector(".email-viewer-scroll") {
                el.set_scroll_top(0);
            }
        }
    };

    let schedule_local_autosave = move |new_body: String| {
        let Some(d) = detail.get_untracked() else {
            return;
        };
        let target_eid = d.id;
        autosave_badge.set(false);
        let my_seq = autosave_seq.get_untracked().wrapping_add(1);
        autosave_seq.set(my_seq);
        spawn_local(async move {
            TimeoutFuture::new(1200).await;
            if autosave_seq.try_get_untracked() != Some(my_seq)
                || generating_draft.try_get_untracked() == Some(true)
            {
                return;
            }
            let still_same_email = selected_email_id
                .try_get_untracked()
                .flatten()
                .as_deref()
                == Some(target_eid.as_str());
            if !still_same_email {
                return;
            }
            if last_saved_draft.try_get_untracked().as_deref() == Some(new_body.as_str()) {
                return;
            }
            let prev_had = last_saved_draft
                .try_get_untracked()
                .is_some_and(|s| !s.trim().is_empty());
            if let Ok(res) = api_patch_json::<UpdateLocalDraftResponse, _>(
                &format!("/emails/{target_eid}/draft"),
                &UpdateLocalDraftRequest {
                    body_markdown: new_body.clone(),
                },
            )
            .await
            {
                if autosave_seq.try_get_untracked() == Some(my_seq)
                    && selected_email_id
                        .try_get_untracked()
                        .flatten()
                        .as_deref()
                        == Some(target_eid.as_str())
                {
                    if last_saved_draft.try_get_untracked().is_some() {
                        last_saved_draft.set(new_body.clone());
                    }
                    if autosave_badge.try_get_untracked().is_some() {
                        autosave_badge.set(true);
                    }
                    detail.update(|opt| {
                        if let Some(cur) = opt {
                            if cur.id == target_eid {
                                cur.draft_reply = if res.has_draft { Some(new_body) } else { None };
                            }
                        }
                    });
                    if prev_had != res.has_draft {
                        on_mutated.run(());
                    }
                }
            }
        });
    };

    let run_ai_draft = Callback::new(move |action: DraftBarAction| {
        let Some(d) = detail.get_untracked() else {
            return;
        };
        if generating_draft.get_untracked() {
            return;
        }
        let target_eid = d.id.clone();
        let tone_sel = draft_tone.get_untracked();
        let existing = draft_text.get_untracked();
        let current_draft = if action.regenerate || existing.trim().is_empty() {
            None
        } else {
            Some(existing.clone())
        };
        let instructions = (!action.instructions.trim().is_empty())
            .then(|| action.instructions.trim().to_string());

        draft_panel_open.set(true);
        generating_draft.set(true);
        draft_status.set(None);
        banner_msg.set(None);
        autosave_badge.set(false);

        spawn_local(async move {
            match api_post_json::<GenerateDraftResponse, _>(
                "/compose/draft",
                &GenerateDraftRequest {
                    email_id: target_eid.clone(),
                    tone: Some(tone_sel),
                    instructions,
                    current_draft,
                    mode: Some(DraftMode::Reply),
                },
            )
            .await
            {
                Ok(res) => {
                    let still_same_email = selected_email_id
                        .try_get_untracked()
                        .flatten()
                        .as_deref()
                        == Some(target_eid.as_str());
                    if still_same_email && draft_text.try_get_untracked().is_some() {
                        let had_before = last_saved_draft
                            .try_get_untracked()
                            .is_some_and(|s| !s.trim().is_empty());
                        if !existing.trim().is_empty() && existing != res.draft {
                            undo_stack.update(|stack| {
                                if stack.len() >= 10 {
                                    stack.remove(0);
                                }
                                stack.push(existing);
                            });
                        }
                        draft_text.set(res.draft.clone());
                        last_saved_draft.set(res.draft.clone());
                        autosave_seq.update(|n| *n = n.wrapping_add(1));
                        assist_success_nonce.update(|n| *n = n.wrapping_add(1));
                        draft_panel_open.set(true);
                        draft_status.set(Some((true, i18n.t("emailDetail.draftGenerated"))));
                        detail.update(|opt| {
                            if let Some(cur) = opt {
                                if cur.id == target_eid {
                                    cur.draft_reply = Some(res.draft);
                                }
                            }
                        });
                        if !had_before {
                            on_mutated.run(());
                        }
                    }
                }
                Err(e) => {
                    if draft_status.try_get_untracked().is_some() {
                        draft_panel_open.set(true);
                        draft_status.set(Some((false, e)));
                    }
                }
            }
            if generating_draft.try_get_untracked().is_some() {
                generating_draft.set(false);
            }
        });
    });

    let undo_ai_draft = Callback::new(move |_: ()| {
        if let Some(prev) = undo_stack.try_update(|stack| stack.pop()).flatten() {
            draft_text.set(prev.clone());
            schedule_local_autosave(prev);
        }
    });

    let save_provider_draft = move |_| {
        let Some(d) = detail.get_untracked() else {
            return;
        };
        let body = draft_text.get_untracked();
        if body.trim().is_empty() || saving_draft.get_untracked() {
            return;
        }
        let target_eid = d.id.clone();
        saving_draft.set(true);
        draft_status.set(None);
        banner_msg.set(None);
        spawn_local(async move {
            match api_post_json::<SaveDraftResponse, _>(
                &format!("/compose/save-provider-draft/{target_eid}"),
                &SaveProviderDraftRequest {
                    body_markdown: Some(body.clone()),
                    body: None,
                    reply_all: false,
                },
            )
            .await
            {
                Ok(_) => {
                    if draft_status.try_get_untracked().is_some() {
                        draft_status.set(Some((true, i18n.t("emailDetail.draftSaved"))));
                        last_saved_draft.set(body.clone());
                        autosave_badge.set(false);
                        detail.update(|opt| {
                            if let Some(cur) = opt {
                                if cur.id == target_eid {
                                    cur.draft_reply = Some(body);
                                }
                            }
                        });
                    }
                    on_mutated.run(());
                }
                Err(e) => {
                    if draft_status.try_get_untracked().is_some() {
                        draft_status.set(Some((false, e)));
                    }
                }
            }
            if saving_draft.try_get_untracked().is_some() {
                saving_draft.set(false);
            }
        });
    };

    let download_all = move |_| {
        let Some(d) = detail.get_untracked() else {
            return;
        };
        let eid = d.id.clone();
        spawn_local(async move {
            if let Err(e) =
                api_download_blob(&format!("/emails/{eid}/attachments/download-all"), "attachments.zip")
                    .await
            {
                banner_msg.set(Some((false, e)));
            }
        });
    };

    let trigger_reply = move |reply_all: bool| {
        let Some(d) = detail.get_untracked() else {
            return;
        };
        let cc_joined = if reply_all {
            d.to.iter()
                .chain(d.cc.iter())
                .map(|a| a.address.clone())
                .collect::<Vec<_>>()
                .join(", ")
        } else {
            String::new()
        };
        let reply_target = d
            .reply_to
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| d.from_address.clone());
        on_open_compose.run(ComposeLaunchPayload {
            mode: if reply_all {
                ComposeMode::ReplyAll
            } else {
                ComposeMode::Reply
            },
            email_id: Some(d.id),
            account_id: Some(d.account_id),
            to: reply_target,
            cc: cc_joined,
            subject: if d.subject.to_ascii_lowercase().starts_with("re:") {
                d.subject
            } else {
                format!("Re: {}", d.subject)
            },
            body_markdown: draft_text.get_untracked(),
        });
    };

    let trigger_forward = move |_| {
        let Some(d) = detail.get_untracked() else {
            return;
        };
        on_open_compose.run(ComposeLaunchPayload {
            mode: ComposeMode::Forward,
            email_id: Some(d.id),
            account_id: Some(d.account_id),
            to: String::new(),
            cc: String::new(),
            subject: if d.subject.to_ascii_lowercase().starts_with("fwd:") {
                d.subject
            } else {
                format!("Fwd: {}", d.subject)
            },
            body_markdown: String::new(),
        });
    };

    view! {
        <div class="email-viewer-root">
            {move || {
                if selected_email_id.get().is_none() {
                    return view! {
                        <div class="empty-state-center">
                            <Icon kind=IconKind::Mail size=40 style="color: var(--text-muted); opacity: 0.5;" />
                            <h3 class="mt-3 mb-1">{tr!(i18n, "inbox.selectEmail")}</h3>
                            <p class="text-sm text-secondary m-0">{tr!(i18n, "inbox.selectEmailHint")}</p>
                        </div>
                    }.into_any();
                }

                if loading.get() && detail.get().is_none() {
                    return view! {
                        <div class="p-6 text-secondary">{tr!(i18n, "emailDetail.loadingEmail")}</div>
                    }.into_any();
                }

                if let Some(err) = error_msg.get() {
                    return view! {
                        <div class="alert alert-error m-4">{err}</div>
                    }.into_any();
                }

                let Some(d) = detail.get() else {
                    return view! { <div /> }.into_any();
                };

                let show_remote_banner = d.has_remote_images
                    && !d.allow_remote_images_for_sender
                    && !session_load_remote.get();
                let load_remote_now = d.allow_remote_images_for_sender || session_load_remote.get();

                let raw_sanitized = d.body_html_sanitized.clone().unwrap_or_default();
                let raw_adapted = d
                    .body_html_adapted
                    .clone()
                    .unwrap_or_else(|| raw_sanitized.clone());

                let effective_light = if load_remote_now {
                    unblock_remote_images_client(&raw_sanitized)
                } else {
                    raw_sanitized.clone()
                };
                let effective_adapted = if load_remote_now {
                    unblock_remote_images_client(&raw_adapted)
                } else {
                    raw_adapted
                };

                let has_html = !raw_sanitized.trim().is_empty();
                let can_write = auth.can_write();
                let eid_for_atts = d.id.clone();
                let attachments = d.attachments.clone();
                let actions = d.actions.clone();
                let thread_msgs: Vec<ThreadMessageSummaryDto> = d.thread.clone();
                let labels = d.labels.clone();

                view! {
                    <div class="email-viewer-scroll">
                        <Show when=move || banner_msg.get().is_some()>
                            {move || banner_msg.get().map(|(ok, msg)| view! {
                                <div class=if ok { "alert alert-success mb-3" } else { "alert alert-error mb-3" }>
                                    {msg}
                                </div>
                            })}
                        </Show>

                        // Header & Action Toolbar
                        <div class="email-detail-header">
                            <div class="flex-col gap-1">
                                <h2 class="m-0 text-lg font-bold" style="word-break: break-word; line-height: 1.35;">
                                    {if d.subject.trim().is_empty() { i18n.t("inbox.noSubject") } else { d.subject.clone() }}
                                </h2>
                                <div class="text-xs text-secondary mt-1 flex items-center gap-2 flex-wrap">
                                    <span class="font-semibold text-primary">
                                        {if d.from_name.trim().is_empty() { d.from_address.clone() } else { format!("{} <{}>", d.from_name, d.from_address) }}
                                    </span>
                                    <span>"·"</span>
                                    <span>{format_tr_datetime(&d.received_at)}</span>
                                    <span class="badge badge-muted">{d.folder_name.clone()}</span>
                                    {(can_write && !d.is_sent_by_me).then(|| {
                                        let is_vip = d.sender_policy == Some(ContactPolicy::Vip);
                                        let is_muted = d.sender_policy == Some(ContactPolicy::Ignored);
                                        let vip_target = if is_vip { ContactPolicy::Normal } else { ContactPolicy::Vip };
                                        let mute_target = if is_muted { ContactPolicy::Normal } else { ContactPolicy::Ignored };
                                        view! {
                                            <>
                                                <button
                                                    type="button"
                                                    class=if is_vip { "btn btn-primary btn-xs rounded-full" } else { "btn btn-secondary btn-xs rounded-full" }
                                                    disabled=move || action_busy.get()
                                                    on:click=move |_| set_sender_policy(vip_target, false)
                                                >
                                                    {tr!(i18n, "inbox.vipPill")}
                                                </button>
                                                <button
                                                    type="button"
                                                    class=if is_muted { "btn btn-outline-danger btn-xs rounded-full" } else { "btn btn-ghost btn-xs rounded-full" }
                                                    disabled=move || action_busy.get()
                                                    on:click=move |_| set_sender_policy(mute_target, !is_muted)
                                                >
                                                    {if is_muted {
                                                        i18n.t("inbox.mutedPill")
                                                    } else {
                                                        i18n.t("inbox.muteSenderPill")
                                                    }}
                                                </button>
                                            </>
                                        }
                                    })}
                                </div>
                                {(!d.to.is_empty()).then(|| view! {
                                    <div class="text-xs text-muted">
                                        {tr!(i18n, "emailDetail.to")} ": "
                                        {d.to.iter().map(|a| a.address.clone()).collect::<Vec<_>>().join(", ")}
                                    </div>
                                })}
                            </div>

                            // Classification / Priority / Labels Badges + Action Toolbar
                            <div class="flex items-center justify-between gap-2 flex-wrap mt-3 pt-2" style="border-top: 1px solid var(--border-light);">
                                <div class="flex items-center gap-2 flex-wrap">
                                    {d.classification.map(|c| view! {
                                        <span class="badge badge-accent text-xs">{c.as_str().to_string()}</span>
                                    })}
                                    {d.priority.map(|p| view! {
                                        <span class=priority_badge_class(p.as_str())>{p.as_str().to_string()}</span>
                                    })}
                                    {d.sentiment.map(|s| view! {
                                        <span class="badge badge-muted text-xs">{s.as_str().to_string()}</span>
                                    })}
                                    {labels.into_iter().map(|lbl| view! {
                                        <span class="badge badge-success text-xs">{lbl}</span>
                                    }).collect_view()}
                                </div>

                                <div class="flex items-center gap-1 flex-wrap">
                                    {(can_write).then(|| view! {
                                        <button
                                            type="button"
                                            class="btn btn-primary btn-sm rounded-full text-xs"
                                            disabled=move || generating_draft.get()
                                            on:click=open_draft_panel
                                        >
                                            {move || if generating_draft.get() {
                                                i18n.t("emailDetail.generatingDraft")
                                            } else {
                                                i18n.t("inbox.generateDraft")
                                            }}
                                        </button>
                                        <button type="button" class="btn btn-secondary btn-sm rounded-full text-xs" on:click=move |_| trigger_reply(false)>
                                            {tr!(i18n, "emailDetail.reply")}
                                        </button>
                                        <button type="button" class="btn btn-secondary btn-sm rounded-full text-xs" on:click=move |_| trigger_reply(true)>
                                            {tr!(i18n, "emailDetail.replyAllFull")}
                                        </button>
                                        <button type="button" class="btn btn-secondary btn-sm rounded-full text-xs" on:click=trigger_forward>
                                            {tr!(i18n, "emailDetail.forward")}
                                        </button>
                                        <button
                                            type="button"
                                            class="btn btn-secondary btn-sm rounded-full text-xs"
                                            disabled=move || action_busy.get()
                                            on:click=add_to_agenda
                                        >
                                            {tr!(i18n, "inbox.addToAgenda")}
                                        </button>
                                        <button type="button" class="btn btn-ghost btn-sm rounded-full text-xs" disabled=move || action_busy.get() on:click=toggle_read>
                                            {if d.is_read { i18n.t("emailDetail.markUnread") } else { i18n.t("emailDetail.markRead") }}
                                        </button>
                                        <button type="button" class="btn btn-ghost btn-sm rounded-full text-xs" disabled=move || action_busy.get() on:click=archive_current>
                                            {if d.is_archived { i18n.t("inbox.unarchive") } else { i18n.t("emailDetail.archive") }}
                                        </button>
                                        <button
                                            type="button"
                                            class="btn btn-outline-danger btn-sm rounded-full text-xs"
                                            title=move || i18n.t("common.delete")
                                            aria-label=move || i18n.t("common.delete")
                                            disabled=move || action_busy.get()
                                            on:click=move |_| confirm_delete.set(true)
                                        >
                                            <Icon kind=IconKind::Trash size=14 />
                                        </button>
                                        <Show when=move || confirm_delete.get()>
                                            <div class="modal-backdrop-resp" on:click=move |_| confirm_delete.set(false)>
                                                <div
                                                    class="modal-panel-resp glass-panel"
                                                    role="dialog"
                                                    aria-modal="true"
                                                    style="width: 440px; max-width: 95vw; border-color: color-mix(in srgb, var(--error) 45%, var(--border-color));"
                                                    on:click=move |ev| ev.stop_propagation()
                                                >
                                                    <div class="modal-header-resp">
                                                        <h3 class="m-0" style="color: var(--error);">{tr!(i18n, "common.delete")}</h3>
                                                        <button
                                                            type="button"
                                                            class="btn btn-ghost btn-sm"
                                                            aria-label=move || i18n.t("common.close")
                                                            on:click=move |_| confirm_delete.set(false)
                                                        >
                                                            <Icon kind=IconKind::X size=16 />
                                                        </button>
                                                    </div>
                                                    <div class="modal-body-resp flex-col gap-3" style="padding: 1.25rem;">
                                                        <p class="text-sm text-secondary m-0">
                                                            {tr!(i18n, "inbox.confirmDelete")}
                                                        </p>
                                                    </div>
                                                    <div class="modal-footer-resp">
                                                        <button
                                                            type="button"
                                                            class="btn btn-secondary btn-sm rounded-full"
                                                            disabled=move || action_busy.get()
                                                            on:click=move |_| confirm_delete.set(false)
                                                        >
                                                            {tr!(i18n, "common.cancel")}
                                                        </button>
                                                        <button
                                                            type="button"
                                                            class="btn btn-danger btn-sm rounded-full"
                                                            disabled=move || action_busy.get()
                                                            on:click=delete_current
                                                        >
                                                            {tr!(i18n, "common.delete")}
                                                        </button>
                                                    </div>
                                                </div>
                                            </div>
                                        </Show>
                                    })}
                                </div>
                            </div>
                        </div>

                        // Prominent AI Draft Reply Panel (immediately visible right below header)
                        {(can_write).then(|| view! {
                            <Show when=move || draft_panel_open.get() || generating_draft.get()>
                                <div class="glass-panel p-3 mb-3" style="background: var(--bg-tertiary); border-color: var(--accent-primary);">
                                    <div class="flex items-center justify-between gap-2 flex-wrap mb-2">
                                        <div class="flex items-center gap-2 flex-wrap">
                                            <span class="text-xs font-semibold flex items-center gap-1">
                                                <Icon kind=IconKind::Sparkles size=14 style="color: var(--accent-primary);" />
                                                {tr!(i18n, "emailDetail.draftReply")}
                                            </span>
                                            <div class="flex items-center gap-1">
                                                <button
                                                    type="button"
                                                    class=move || if !draft_preview_mode.get() { "btn btn-primary btn-xs rounded-full text-xs" } else { "btn btn-ghost btn-xs rounded-full text-xs" }
                                                    on:click=move |_| draft_preview_mode.set(false)
                                                >
                                                    {tr!(i18n, "compose.tabEdit")}
                                                </button>
                                                <button
                                                    type="button"
                                                    class=move || if draft_preview_mode.get() { "btn btn-primary btn-xs rounded-full text-xs" } else { "btn btn-ghost btn-xs rounded-full text-xs" }
                                                    on:click=move |_| draft_preview_mode.set(true)
                                                >
                                                    {tr!(i18n, "compose.tabOutlookPreview")}
                                                </button>
                                            </div>
                                            <Show when=move || autosave_badge.get()>
                                                <span class="badge badge-muted text-xs">
                                                    {tr!(i18n, "draftAssist.autoSaved")}
                                                </span>
                                            </Show>
                                        </div>
                                        <button
                                            type="button"
                                            class="btn btn-ghost btn-sm rounded-full text-xs"
                                            aria-label=move || i18n.t("common.close")
                                            disabled=move || generating_draft.get()
                                            on:click=move |_| draft_panel_open.set(false)
                                        >
                                            <Icon kind=IconKind::X size=13 />
                                        </button>
                                    </div>

                                    <div class="mb-2">
                                        <AiDraftBar
                                            has_draft=Signal::derive(move || !draft_text.get().trim().is_empty())
                                            busy=Signal::derive(move || generating_draft.get())
                                            tone=draft_tone
                                            can_undo=Signal::derive(move || !undo_stack.get().is_empty())
                                            success_nonce=Signal::derive(move || assist_success_nonce.get())
                                            autofocus_nonce=Signal::derive(move || assist_focus_nonce.get())
                                            on_submit=run_ai_draft
                                            on_undo=undo_ai_draft
                                        />
                                    </div>

                                    <Show when=move || draft_status.get().is_some()>
                                        {move || draft_status.get().map(|(ok, msg)| view! {
                                            <div
                                                class="p-2 text-xs mb-2"
                                                style=if ok {
                                                    "background: var(--success-glow); color: var(--success); border-radius: var(--radius-sm);"
                                                } else {
                                                    "background: var(--error-glow); color: var(--error); border-radius: var(--radius-sm);"
                                                }
                                            >
                                                {msg}
                                            </div>
                                        })}
                                    </Show>

                                    <Show
                                        when=move || draft_preview_mode.get()
                                        fallback=move || view! {
                                            <div>
                                                <textarea
                                                    class="input-field"
                                                    rows="6"
                                                    disabled=move || generating_draft.get()
                                                    placeholder=move || {
                                                        if generating_draft.get() {
                                                            i18n.t("emailDetail.generatingDraft")
                                                        } else {
                                                            i18n.t("emailDetail.composePlaceholder")
                                                        }
                                                    }
                                                    prop:value=move || draft_text.get()
                                                    on:input=move |ev| {
                                                        let val = event_target_value(&ev);
                                                        draft_text.set(val.clone());
                                                        schedule_local_autosave(val);
                                                    }
                                                />
                                                <Show when=move || prefs.enable_sent_via_axiom.get()>
                                                    <div
                                                        class="flex items-center justify-between gap-2 px-3 py-1.5 text-xs flex-wrap"
                                                        style="margin-top: 4px; background: var(--bg-secondary); border: 1px dashed var(--border-color); border-radius: var(--radius-sm); font-size: 11px; color: var(--text-muted);"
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
                                            style="background: #ffffff; color: #111827; border: 1px solid var(--border-color); border-radius: var(--radius-sm); padding: 12px 14px; min-height: 132px; font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Calibri, sans-serif; font-size: 14px; line-height: 1.5; overflow-wrap: anywhere;"
                                        >
                                            <Show when=move || draft_text.get().trim().is_empty()>
                                                <div style="color: #9ca3af; font-style: italic; font-size: 13px;">
                                                    {tr!(i18n, "compose.outlookPreviewEmpty")}
                                                </div>
                                            </Show>
                                            <div
                                                inner_html=move || render_outbound_preview_html(
                                                    &draft_text.get(),
                                                    prefs.enable_sent_via_axiom.get(),
                                                )
                                            />
                                        </div>
                                    </Show>

                                    <div class="flex items-center justify-between gap-2 mt-2 flex-wrap">
                                        <span class="text-xs text-muted">
                                            {tr!(i18n, "compose.quotedIncludedHint")}
                                        </span>
                                        <div class="flex items-center gap-2 flex-wrap">
                                            <button
                                                type="button"
                                                class="btn btn-secondary btn-sm rounded-full text-xs"
                                                disabled=move || saving_draft.get() || generating_draft.get() || draft_text.get().trim().is_empty()
                                                on:click=save_provider_draft
                                            >
                                                {move || if saving_draft.get() {
                                                    i18n.t("common.saving")
                                                } else {
                                                    i18n.t("emailDetail.saveToDrafts")
                                                }}
                                            </button>
                                            <button
                                                type="button"
                                                class="btn btn-primary btn-sm rounded-full text-xs"
                                                disabled=move || generating_draft.get() || draft_text.get().trim().is_empty()
                                                on:click=move |_| trigger_reply(false)
                                            >
                                                {tr!(i18n, "emailDetail.openInReply")}
                                            </button>
                                        </div>
                                    </div>
                                </div>
                            </Show>
                        })}

                        // AI Summary & Action Items Card
                        {(d.ai_summary.is_some() || !actions.is_empty() || d.analysis_status == "processing").then(|| view! {
                            <div class="glass-panel p-3 mb-3" style="background: var(--bg-tertiary);">
                                <div class="flex items-center justify-between gap-2 mb-1">
                                    <span class="text-xs font-semibold flex items-center gap-1">
                                        <Icon kind=IconKind::Sparkles size=14 style="color: var(--accent-primary);" />
                                        {tr!(i18n, "emailDetail.aiAnalysis")}
                                    </span>
                                    <span class="badge badge-muted text-xs">{d.analysis_status.clone()}</span>
                                </div>
                                {d.ai_summary.clone().map(|sum| view! {
                                    <p class="text-sm text-secondary m-0 mb-2">{sum}</p>
                                })}
                                {(!actions.is_empty()).then(|| view! {
                                    <div class="text-xs font-semibold mt-2 mb-1">{tr!(i18n, "emailDetail.actionItems")}</div>
                                    <ul class="m-0 pl-4 text-xs text-secondary">
                                        {actions.iter().map(|a| view! {
                                            <li>
                                                <span class="font-medium text-primary">{a.title.clone()}</span>
                                                {a.deadline_at.as_ref().map(|dl| view! {
                                                    <span class="text-muted ml-2">{format!("({dl})")}</span>
                                                })}
                                            </li>
                                        }).collect_view()}
                                    </ul>
                                })}
                            </div>
                        })}

                        // 3-Way Viewer Toggle + Remote Image Banner
                        <div class="flex items-center justify-between gap-2 flex-wrap mb-2">
                            <div class="pill-group">
                                <button
                                    type="button"
                                    class=move || if view_mode.get() == HtmlViewMode::Adapted { "pill-btn active" } else { "pill-btn" }
                                    on:click=move |_| view_mode.set(HtmlViewMode::Adapted)
                                >
                                    {tr!(i18n, "inbox.viewAdapted")}
                                </button>
                                <button
                                    type="button"
                                    class=move || if view_mode.get() == HtmlViewMode::OriginalLight { "pill-btn active" } else { "pill-btn" }
                                    on:click=move |_| view_mode.set(HtmlViewMode::OriginalLight)
                                >
                                    {tr!(i18n, "inbox.viewOriginalHtml")}
                                </button>
                                <button
                                    type="button"
                                    class=move || if view_mode.get() == HtmlViewMode::CleanText { "pill-btn active" } else { "pill-btn" }
                                    on:click=move |_| view_mode.set(HtmlViewMode::CleanText)
                                >
                                    {tr!(i18n, "inbox.viewCleanText")}
                                </button>
                            </div>
                        </div>

                        {(show_remote_banner && has_html).then(|| view! {
                            <div class="remote-img-banner mb-2">
                                <div class="flex items-center gap-2 text-xs">
                                    <Icon kind=IconKind::Image size=15 style="color: var(--warning);" />
                                    <span>{tr!(i18n, "inbox.remoteImagesBlocked")}</span>
                                </div>
                                <div class="flex items-center gap-2">
                                    <button
                                        type="button"
                                        class="btn btn-secondary text-xs rounded-full"
                                        on:click=move |_| session_load_remote.set(true)
                                    >
                                        {tr!(i18n, "inbox.loadRemoteImages")}
                                    </button>
                                </div>
                            </div>
                        })}

                        // Body Renderer: Scriptless Sandboxed Iframe (NO allow-scripts, NO allow-same-origin!)
                        <div class="email-body-container mb-3">
                            {move || match view_mode.get() {
                                HtmlViewMode::Adapted if has_html => view! {
                                    <iframe
                                        class="email-iframe"
                                        sandbox="allow-popups allow-popups-to-escape-sandbox"
                                        srcdoc=wrap_adapted_srcdoc(&effective_adapted)
                                    />
                                }.into_any(),
                                HtmlViewMode::OriginalLight if has_html => view! {
                                    <iframe
                                        class="email-iframe email-iframe-light"
                                        sandbox="allow-popups allow-popups-to-escape-sandbox"
                                        srcdoc=wrap_light_srcdoc(&effective_light)
                                    />
                                }.into_any(),
                                _ => view! {
                                    <pre class="email-clean-text">
                                        {if d.body_text_clean.trim().is_empty() {
                                            i18n.t("emailDetail.noContent")
                                        } else {
                                            d.body_text_clean.clone()
                                        }}
                                    </pre>
                                }.into_any(),
                            }}
                        </div>

                        // Attachments Section
                        {(!attachments.is_empty()).then(|| view! {
                            <div class="glass-panel p-3 mb-3" style="background: var(--bg-tertiary);">
                                <div class="flex items-center justify-between mb-2">
                                    <span class="text-xs font-semibold flex items-center gap-1">
                                        <Icon kind=IconKind::Paperclip size=14 />
                                        {tr!(i18n, "emailDetail.attachments")}
                                        {format!(" ({})", attachments.len())}
                                    </span>
                                    <button type="button" class="btn btn-secondary text-xs" on:click=download_all>
                                        {tr!(i18n, "emailDetail.downloadAll")}
                                    </button>
                                </div>
                                <div class="flex-col gap-2">
                                    {attachments.iter().map(|att: &EmailAttachmentSummaryDto| {
                                        let eid_dl = eid_for_atts.clone();
                                        let aid_dl = att.id.clone();
                                        let fname_dl = att.original_filename.clone();
                                        view! {
                                            <div class="attachment-row">
                                                <div style="min-width: 0; flex: 1;">
                                                    <div class="text-sm font-medium truncate">{att.original_filename.clone()}</div>
                                                    <div class="text-xs text-muted">
                                                        {format!("{} · {} KB", att.mime_type, (att.byte_size / 1024).max(1))}
                                                    </div>
                                                </div>
                                                <div class="flex items-center gap-1">
                                                    <button
                                                        type="button"
                                                        class="btn btn-secondary text-xs rounded-full"
                                                        on:click=move |_| {
                                                            let path = format!("/emails/{eid_dl}/attachments/{aid_dl}/download");
                                                            let fname = fname_dl.clone();
                                                            spawn_local(async move {
                                                                let _ = api_download_blob(&path, &fname).await;
                                                            });
                                                        }
                                                    >
                                                        {tr!(i18n, "emailDetail.download")}
                                                    </button>
                                                </div>
                                            </div>
                                        }
                                    }).collect_view()}
                                </div>
                            </div>
                        })}

                        // Thread History Collapse
                        {(thread_msgs.len() > 1).then(|| view! {
                            <div class="glass-panel p-3" style="background: var(--bg-secondary);">
                                <div class="text-xs font-semibold mb-2">
                                    {i18n.tf("inbox.threadMessagesCount", &[("count", &thread_msgs.len().to_string())])}
                                </div>
                                <div class="flex-col gap-2">
                                    {thread_msgs.iter().map(|tm| {
                                        let tid_click = tm.id.clone();
                                        let is_cur = tm.id == d.id;
                                        view! {
                                            <div
                                                class=if is_cur { "thread-msg-card active" } else { "thread-msg-card" }
                                                on:click=move |_| selected_email_id.set(Some(tid_click.clone()))
                                            >
                                                <div class="flex items-center justify-between text-xs">
                                                    <span class="font-semibold">{tm.from_name.clone()}</span>
                                                    <span class="text-muted">{format_tr_datetime(&tm.received_at)}</span>
                                                </div>
                                                <div class="text-xs text-secondary mt-1 truncate">{tm.snippet.clone()}</div>
                                            </div>
                                        }
                                    }).collect_view()}
                                </div>
                            </div>
                        })}
                    </div>
                }.into_any()
            }}
        </div>
    }
}
