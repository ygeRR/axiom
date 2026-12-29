use crate::api::{api_get, api_patch_json, api_post_json, format_tr_datetime};
use crate::components::ai_draft_bar::{AiDraftBar, DraftBarAction};
use crate::components::email_viewer::ComposeLaunchPayload;
use crate::components::select::{CustomSelect, SelectOption};
use crate::context::{use_preferences, use_undo_send};
use crate::i18n::use_i18n;
use crate::icons::{Icon, IconKind};
use axiom_shared::{
    render_outbound_preview_html, ComposeForwardRequest, ComposeMode, ComposeQueuedResponse,
    ComposeReplyRequest, ComposeSendRequest, DraftMode, EmailAccountDto, EmailDetailDto,
    GenerateDraftRequest, GenerateDraftResponse, GenerateNewDraftRequest, GenerateNewDraftResponse,
    OutboundAttachmentInput, RecipientDto, SaveDraftResponse, SaveNewDraftRequest,
    SaveProviderDraftRequest, UpdateLocalDraftRequest, UpdateLocalDraftResponse,
    APP_REPOSITORY_URL,
};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use gloo_timers::future::TimeoutFuture;
use js_sys::{ArrayBuffer, Uint8Array};
use leptos::prelude::*;
use serde::{Deserialize, Serialize};
use wasm_bindgen::closure::Closure;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::{spawn_local, JsFuture};

const DRAFT_STORAGE_KEY: &str = "axiom_compose_autosave";
const FORWARD_DRAFT_STORAGE_PREFIX: &str = "axiom_forward_draft_";

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct SavedComposeDraft {
    #[serde(default)]
    account_id: String,
    #[serde(default)]
    to: String,
    #[serde(default)]
    cc: String,
    #[serde(default)]
    bcc: String,
    #[serde(default)]
    subject: String,
    #[serde(default)]
    body_md: String,
}

fn load_saved_send_draft() -> Option<SavedComposeDraft> {
    let raw = web_sys::window()
        .and_then(|w| w.local_storage().ok().flatten())
        .and_then(|ls| ls.get_item(DRAFT_STORAGE_KEY).ok().flatten())?;
    if raw.trim().is_empty() {
        return None;
    }
    if let Ok(parsed) = serde_json::from_str::<SavedComposeDraft>(&raw) {
        Some(parsed)
    } else {
        // Backward compatibility with legacy plain-text body autosave
        Some(SavedComposeDraft {
            body_md: raw,
            ..Default::default()
        })
    }
}

fn clear_saved_send_draft() {
    if let Some(ls) = web_sys::window().and_then(|w| w.local_storage().ok().flatten()) {
        let _ = ls.remove_item(DRAFT_STORAGE_KEY);
    }
}

fn forward_draft_key(email_id: &str) -> String {
    format!("{FORWARD_DRAFT_STORAGE_PREFIX}{email_id}")
}

fn load_saved_forward_draft(email_id: &str) -> Option<String> {
    web_sys::window()
        .and_then(|w| w.local_storage().ok().flatten())
        .and_then(|ls| ls.get_item(&forward_draft_key(email_id)).ok().flatten())
        .filter(|s| !s.is_empty())
}

fn clear_saved_forward_draft(email_id: &str) {
    if let Some(ls) = web_sys::window().and_then(|w| w.local_storage().ok().flatten()) {
        let _ = ls.remove_item(&forward_draft_key(email_id));
    }
}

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
    let generating_draft = RwSignal::new(false);
    let draft_tone = RwSignal::new("professional".to_string());
    let undo_stack = RwSignal::new(Vec::<String>::new());
    let assist_success_nonce = RwSignal::new(0u64);
    let draft_gen = RwSignal::new(0u64);
    let last_saved_reply = RwSignal::new(String::new());
    let autosave_seq = RwSignal::new(0u64);
    let autosave_badge = RwSignal::new(false);
    let err_msg = RwSignal::new(Option::<String>::None);
    let info_msg = RwSignal::new(Option::<String>::None);
    let orig_email = RwSignal::new(Option::<EmailDetailDto>::None);
    let quote_expanded = RwSignal::new(true);
    let preview_mode = RwSignal::new(false);
    let confirm_discard = RwSignal::new(false);

    let is_draft_dirty = move || -> bool {
        let Some(payload) = launch.get_untracked() else {
            return false;
        };
        if !attachments.get_untracked().is_empty() {
            return true;
        }
        let body = body_md.get_untracked();
        match payload.mode {
            ComposeMode::Send => {
                !to_str.get_untracked().trim().is_empty()
                    || !cc_str.get_untracked().trim().is_empty()
                    || !bcc_str.get_untracked().trim().is_empty()
                    || !subject.get_untracked().trim().is_empty()
                    || !body.trim().is_empty()
            }
            ComposeMode::Reply | ComposeMode::ReplyAll => {
                body != last_saved_reply.get_untracked()
            }
            ComposeMode::Forward => {
                !to_str.get_untracked().trim().is_empty()
                    || !cc_str.get_untracked().trim().is_empty()
                    || !bcc_str.get_untracked().trim().is_empty()
                    || !body.trim().is_empty()
            }
        }
    };

    let request_close = move || {
        if is_draft_dirty() {
            confirm_discard.set(true);
        } else {
            confirm_discard.set(false);
            launch.set(None);
        }
    };

    let discard_and_close = move || {
        if let Some(payload) = launch.get_untracked() {
            match payload.mode {
                ComposeMode::Send => clear_saved_send_draft(),
                ComposeMode::Forward => {
                    if let Some(ref eid) = payload.email_id {
                        clear_saved_forward_draft(eid);
                    }
                }
                _ => {}
            }
        }
        confirm_discard.set(false);
        attachments.set(Vec::new());
        launch.set(None);
    };

    // Handle Escape inside ComposeDrawer so dirty drafts always trigger confirmation (SYN-039).
    Effect::new(move |_| {
        let Some(win) = web_sys::window() else {
            return;
        };
        let key_cb = Closure::<dyn FnMut(web_sys::KeyboardEvent)>::new(
            move |ev: web_sys::KeyboardEvent| {
                if ev.key() == "Escape" && launch.get_untracked().is_some() {
                    ev.prevent_default();
                    ev.stop_propagation();
                    if confirm_discard.get_untracked() {
                        confirm_discard.set(false);
                    } else {
                        request_close();
                    }
                }
            },
        );
        let _ = win.add_event_listener_with_callback("keydown", key_cb.as_ref().unchecked_ref());
        let key_fn = key_cb.into_js_value();
        on_cleanup(move || {
            if let Some(w) = web_sys::window() {
                let _ = w.remove_event_listener_with_callback("keydown", key_fn.unchecked_ref());
            }
        });
    });

    Effect::new(move |_| {
        if let Some(payload) = launch.get() {
            err_msg.set(None);
            info_msg.set(None);
            confirm_discard.set(false);
            attachments.set(Vec::new());
            orig_email.set(None);
            quote_expanded.set(true);
            preview_mode.set(false);
            generating_draft.set(false);
            undo_stack.set(Vec::new());
            autosave_badge.set(false);
            draft_gen.update(|n| *n = n.wrapping_add(1));
            autosave_seq.update(|n| *n = n.wrapping_add(1));
            to_str.set(payload.to.clone());
            cc_str.set(payload.cc.clone());
            bcc_str.set(String::new());
            subject.set(payload.subject.clone());

            let initial_body_empty = payload.body_markdown.is_empty();
            let mut preset_aid = payload.account_id.clone().unwrap_or_default();
            if payload.mode == ComposeMode::Send
                && initial_body_empty
                && payload.to.trim().is_empty()
                && payload.cc.trim().is_empty()
                && payload.subject.trim().is_empty()
            {
                if let Some(saved) = load_saved_send_draft() {
                    if preset_aid.is_empty() && !saved.account_id.is_empty() {
                        preset_aid = saved.account_id;
                    }
                    to_str.set(saved.to);
                    cc_str.set(saved.cc);
                    bcc_str.set(saved.bcc);
                    subject.set(saved.subject);
                    body_md.set(saved.body_md);
                } else {
                    body_md.set(String::new());
                }
                last_saved_reply.set(String::new());
            } else if payload.mode == ComposeMode::Forward && initial_body_empty {
                let saved = payload
                    .email_id
                    .as_deref()
                    .and_then(load_saved_forward_draft)
                    .unwrap_or_default();
                body_md.set(saved);
                last_saved_reply.set(String::new());
            } else {
                body_md.set(payload.body_markdown.clone());
                last_saved_reply.set(payload.body_markdown.clone());
            }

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
                                            last_saved_reply.set(existing_draft.clone());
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

    // Auto-save full Send draft JSON and Forward body draft to localStorage (SYN-039)
    Effect::new(move |_| {
        let payload_opt = launch.get();
        let aid = account_id.get();
        let to = to_str.get();
        let cc = cc_str.get();
        let bcc = bcc_str.get();
        let subj = subject.get();
        let body = body_md.get();
        let Some(payload) = payload_opt else {
            return;
        };
        if let Some(ls) = web_sys::window().and_then(|w| w.local_storage().ok().flatten()) {
            match payload.mode {
                ComposeMode::Send => {
                    if to.trim().is_empty()
                        && cc.trim().is_empty()
                        && bcc.trim().is_empty()
                        && subj.trim().is_empty()
                        && body.trim().is_empty()
                    {
                        let _ = ls.remove_item(DRAFT_STORAGE_KEY);
                    } else if let Ok(json_str) = serde_json::to_string(&SavedComposeDraft {
                        account_id: aid,
                        to,
                        cc,
                        bcc,
                        subject: subj,
                        body_md: body,
                    }) {
                        let _ = ls.set_item(DRAFT_STORAGE_KEY, &json_str);
                    }
                }
                ComposeMode::Forward => {
                    if let Some(ref eid) = payload.email_id {
                        let key = forward_draft_key(eid);
                        if body.trim().is_empty() {
                            let _ = ls.remove_item(&key);
                        } else {
                            let _ = ls.set_item(&key, &body);
                        }
                    }
                }
                _ => {}
            }
        }
    });

    // Debounced local DB auto-save for Reply / ReplyAll modes (never pushes to Outlook)
    let schedule_reply_autosave = move |new_body: String| {
        let Some(payload) = launch.get_untracked() else {
            return;
        };
        if !matches!(payload.mode, ComposeMode::Reply | ComposeMode::ReplyAll) {
            return;
        }
        let Some(target_eid) = payload.email_id.filter(|s| !s.trim().is_empty()) else {
            return;
        };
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
            let still_same = launch
                .try_get_untracked()
                .flatten()
                .and_then(|p| p.email_id)
                .as_deref()
                == Some(target_eid.as_str());
            if !still_same {
                return;
            }
            if last_saved_reply.try_get_untracked().as_deref() == Some(new_body.as_str()) {
                return;
            }
            if api_patch_json::<UpdateLocalDraftResponse, _>(
                &format!("/emails/{target_eid}/draft"),
                &UpdateLocalDraftRequest {
                    body_markdown: new_body.clone(),
                },
            )
            .await
            .is_ok()
                && autosave_seq.try_get_untracked() == Some(my_seq)
            {
                if last_saved_reply.try_get_untracked().is_some() {
                    last_saved_reply.set(new_body);
                }
                if autosave_badge.try_get_untracked().is_some() {
                    autosave_badge.set(true);
                }
            }
        });
    };

    let run_compose_ai = Callback::new(move |action: DraftBarAction| {
        let Some(payload) = launch.get_untracked() else {
            return;
        };
        if generating_draft.get_untracked() || sending.get_untracked() {
            return;
        }
        let existing = body_md.get_untracked();
        let tone_sel = draft_tone.get_untracked();
        let current_draft = if action.regenerate || existing.trim().is_empty() {
            None
        } else {
            Some(existing.clone())
        };
        let instructions = (!action.instructions.trim().is_empty())
            .then(|| action.instructions.trim().to_string());

        let my_gen = draft_gen.get_untracked().wrapping_add(1);
        draft_gen.set(my_gen);
        generating_draft.set(true);
        err_msg.set(None);
        info_msg.set(None);
        autosave_badge.set(false);

        match (payload.mode, payload.email_id.filter(|s| !s.trim().is_empty())) {
            (ComposeMode::Reply | ComposeMode::ReplyAll | ComposeMode::Forward, Some(target_eid)) => {
                let draft_mode = match payload.mode {
                    ComposeMode::ReplyAll => DraftMode::ReplyAll,
                    ComposeMode::Forward => DraftMode::Forward,
                    _ => DraftMode::Reply,
                };
                spawn_local(async move {
                    match api_post_json::<GenerateDraftResponse, _>(
                        "/compose/draft",
                        &GenerateDraftRequest {
                            email_id: target_eid,
                            tone: Some(tone_sel),
                            instructions,
                            current_draft,
                            mode: Some(draft_mode),
                        },
                    )
                    .await
                    {
                        Ok(res) => {
                            if draft_gen.try_get_untracked() == Some(my_gen)
                                && body_md.try_get_untracked().is_some()
                            {
                                if !existing.trim().is_empty() && existing != res.draft {
                                    undo_stack.update(|stack| {
                                        if stack.len() >= 10 {
                                            stack.remove(0);
                                        }
                                        stack.push(existing);
                                    });
                                }
                                body_md.set(res.draft.clone());
                                if draft_mode != DraftMode::Forward {
                                    last_saved_reply.set(res.draft);
                                    autosave_seq.update(|n| *n = n.wrapping_add(1));
                                }
                                assist_success_nonce.update(|n| *n = n.wrapping_add(1));
                                info_msg.set(Some(i18n.t("emailDetail.draftGenerated")));
                            }
                        }
                        Err(e) => {
                            if draft_gen.try_get_untracked() == Some(my_gen)
                                && err_msg.try_get_untracked().is_some()
                            {
                                err_msg.set(Some(e));
                            }
                        }
                    }
                    if draft_gen.try_get_untracked() == Some(my_gen)
                        && generating_draft.try_get_untracked().is_some()
                    {
                        generating_draft.set(false);
                    }
                });
            }
            _ => {
                let aid = account_id.get_untracked();
                let to = parse_recipient_list(&to_str.get_untracked());
                let cc = parse_recipient_list(&cc_str.get_untracked());
                let cur_subject = subject.get_untracked();
                spawn_local(async move {
                    match api_post_json::<GenerateNewDraftResponse, _>(
                        "/compose/draft-new",
                        &GenerateNewDraftRequest {
                            account_id: aid,
                            to,
                            cc,
                            subject: cur_subject,
                            tone: Some(tone_sel),
                            instructions,
                            current_draft,
                        },
                    )
                    .await
                    {
                        Ok(res) => {
                            if draft_gen.try_get_untracked() == Some(my_gen)
                                && body_md.try_get_untracked().is_some()
                            {
                                if !existing.trim().is_empty() && existing != res.draft {
                                    undo_stack.update(|stack| {
                                        if stack.len() >= 10 {
                                            stack.remove(0);
                                        }
                                        stack.push(existing);
                                    });
                                }
                                body_md.set(res.draft);
                                let mut filled_subject = false;
                                if subject.get_untracked().trim().is_empty() {
                                    if let Some(suggested_subj) = res.subject {
                                        if !suggested_subj.trim().is_empty() {
                                            subject.set(suggested_subj);
                                            filled_subject = true;
                                        }
                                    }
                                }
                                assist_success_nonce.update(|n| *n = n.wrapping_add(1));
                                info_msg.set(Some(if filled_subject {
                                    i18n.t("draftAssist.subjectSuggested")
                                } else {
                                    i18n.t("emailDetail.draftGenerated")
                                }));
                            }
                        }
                        Err(e) => {
                            if draft_gen.try_get_untracked() == Some(my_gen)
                                && err_msg.try_get_untracked().is_some()
                            {
                                err_msg.set(Some(e));
                            }
                        }
                    }
                    if draft_gen.try_get_untracked() == Some(my_gen)
                        && generating_draft.try_get_untracked().is_some()
                    {
                        generating_draft.set(false);
                    }
                });
            }
        }
    });

    let undo_compose_draft = Callback::new(move |_: ()| {
        if let Some(prev) = undo_stack.try_update(|stack| stack.pop()).flatten() {
            body_md.set(prev.clone());
            schedule_reply_autosave(prev);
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
                    let eid = payload.email_id.as_deref().unwrap_or_default();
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
                    let eid = payload.email_id.as_deref().unwrap_or_default();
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
                        clear_saved_send_draft();
                    } else if payload.mode == ComposeMode::Forward {
                        if let Some(ref eid) = payload.email_id {
                            clear_saved_forward_draft(eid);
                        }
                    }
                    undo_ctx.push_queued(&queued, &subj);
                    confirm_discard.set(false);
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
                Ok(_) => {
                    if matches!(payload.mode, ComposeMode::Reply | ComposeMode::ReplyAll)
                        && last_saved_reply.try_get_untracked().is_some()
                    {
                        last_saved_reply.set(body_md.get_untracked());
                        autosave_badge.set(false);
                    }
                    info_msg.set(Some(i18n.t("emailDetail.draftSaved")));
                }
                Err(e) => err_msg.set(Some(e)),
            }
        });
    };

    view! {
        <Show when=move || launch.get().is_some()>
            <div class="compose-backdrop" on:click=move |_| request_close()>
                <div
                    class="compose-drawer glass-panel"
                    role="dialog"
                    aria-modal="true"
                    on:click=move |ev| ev.stop_propagation()
                >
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
                        <button
                            type="button"
                            class="btn btn-ghost"
                            aria-label=move || i18n.t("common.close")
                            on:click=move |_| request_close()
                        >
                            <Icon kind=IconKind::X size=18 />
                        </button>
                    </div>

                    <div class="modal-body-resp flex-col gap-3">
                        <Show when=move || confirm_discard.get()>
                            <div class="alert alert-warning flex items-center justify-between gap-2 flex-wrap" role="alert">
                                <span class="text-xs font-medium">{tr!(i18n, "compose.unsavedDiscardPrompt")}</span>
                                <div class="flex items-center gap-2">
                                    <button
                                        type="button"
                                        class="btn btn-secondary btn-xs rounded-full"
                                        on:click=move |_| confirm_discard.set(false)
                                    >
                                        {tr!(i18n, "compose.keepEditingBtn")}
                                    </button>
                                    <button
                                        type="button"
                                        class="btn btn-danger btn-xs rounded-full"
                                        on:click=move |_| discard_and_close()
                                    >
                                        {tr!(i18n, "compose.discardBtn")}
                                    </button>
                                </div>
                            </div>
                        </Show>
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
                            <div class="flex items-center justify-between gap-2 mb-2 flex-wrap">
                                <div class="flex items-center gap-2">
                                    <label class="input-label m-0">{tr!(i18n, "compose.bodyMarkdown")}</label>
                                    <Show when=move || autosave_badge.get()>
                                        <span class="badge badge-muted text-xs">
                                            {tr!(i18n, "draftAssist.autoSaved")}
                                        </span>
                                    </Show>
                                </div>
                                <div class="flex items-center gap-1">
                                    <button
                                        type="button"
                                        class=move || if !preview_mode.get() { "btn btn-primary btn-xs rounded-full text-xs" } else { "btn btn-ghost btn-xs rounded-full text-xs" }
                                        on:click=move |_| preview_mode.set(false)
                                    >
                                        {tr!(i18n, "compose.tabEdit")}
                                    </button>
                                    <button
                                        type="button"
                                        class=move || if preview_mode.get() { "btn btn-primary btn-xs rounded-full text-xs" } else { "btn btn-ghost btn-xs rounded-full text-xs" }
                                        on:click=move |_| preview_mode.set(true)
                                    >
                                        {tr!(i18n, "compose.tabOutlookPreview")}
                                    </button>
                                </div>
                            </div>

                            <div class="mb-2">
                                <AiDraftBar
                                    has_draft=Signal::derive(move || !body_md.get().trim().is_empty())
                                    busy=Signal::derive(move || generating_draft.get())
                                    tone=draft_tone
                                    can_undo=Signal::derive(move || !undo_stack.get().is_empty())
                                    success_nonce=Signal::derive(move || assist_success_nonce.get())
                                    on_submit=run_compose_ai
                                    on_undo=undo_compose_draft
                                />
                            </div>

                            <Show
                                when=move || preview_mode.get()
                                fallback=move || view! {
                                    <div>
                                        <textarea
                                            class="input-field"
                                            rows="8"
                                            disabled=move || generating_draft.get()
                                            placeholder=move || i18n.t("inbox.composeBody")
                                            prop:value=move || body_md.get()
                                            on:input=move |ev| {
                                                let val = event_target_value(&ev);
                                                body_md.set(val.clone());
                                                schedule_reply_autosave(val);
                                            }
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
                            {tr!(i18n, "emailDetail.saveToDrafts")}
                        </button>
                        <div class="flex items-center gap-2">
                            <button type="button" class="btn btn-ghost btn-sm rounded-full" on:click=move |_| request_close()>
                                {tr!(i18n, "common.cancel")}
                            </button>
                            <button
                                type="button"
                                class="btn btn-primary btn-sm rounded-full"
                                disabled=move || sending.get()
                                on:click=submit_send
                            >
                                {move || if sending.get() { i18n.t("inbox.composeSending") } else { i18n.t("inbox.composeSend") }}
                            </button>
                        </div>
                    </div>
                </div>
            </div>
        </Show>
    }
}
