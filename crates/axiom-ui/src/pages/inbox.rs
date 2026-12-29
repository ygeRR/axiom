use crate::api::{api_get, api_patch_json, api_post_empty, api_post_json, format_tr_datetime};
use crate::components::compose_drawer::ComposeDrawer;
use crate::components::email_viewer::{ComposeLaunchPayload, EmailViewer};
use crate::components::select::{CustomSelect, SelectOption};
use crate::context::{read_ui_pref, use_auth, use_preferences, use_ws, write_ui_pref};
use crate::i18n::use_i18n;
use crate::icons::{Icon, IconKind};
use axiom_shared::{
    ActionItemDto, ActionKind, ArchiveEmailResponse, BulkActionResponse, BulkEmailActionRequest,
    Classification, ComposeMode, ContactDto, ContactPolicy, CreateActionRequest, EmailAccountDto,
    EmailListItemDto, EmailListResponseDto, MarkReadRequest, MarkReadResponse, Priority,
    SetSenderPolicyRequest, SyncAccountResponse, ThreadDetailDto, ThreadListResponseDto,
    ThreadSummaryDto,
};
use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use serde_json::json;
use std::collections::HashSet;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;

const SPLIT_WIDTH_STORAGE_KEY: &str = "axiom_inbox_split_width";
const PAGE_LIMIT_STORAGE_KEY: &str = "axiom_inbox_page_limit";
const VIEW_MODE_STORAGE_KEY: &str = "axiom_inbox_view_mode";
const LIST_MODE_STORAGE_KEY: &str = "axiom_inbox_list_mode";
const ACTIVE_TAB_STORAGE_KEY: &str = "axiom_inbox_active_tab";
const SORT_MODE_STORAGE_KEY: &str = "axiom_inbox_sort_mode";
const FILTER_ACCOUNT_STORAGE_KEY: &str = "axiom_inbox_filter_account";
const DEFAULT_PAGE_LIMIT: usize = 25;
const PAGE_LIMIT_OPTIONS: &[usize] = &[25, 50, 100, 200];

fn scroll_inbox_list_to_top() {
    if let Some(doc) = web_sys::window().and_then(|w| w.document()) {
        if let Ok(Some(el)) = doc.query_selector(".inbox-list-scroll") {
            el.set_scroll_top(0);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ViewMode {
    Split,
    Page,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ListMode {
    Threaded,
    Flat,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum InboxTab {
    Priority,
    Unread,
    All,
    Sent,
    Drafts,
}

fn is_bundled_noise_class(cls: Option<Classification>) -> bool {
    matches!(
        cls,
        Some(Classification::Marketing | Classification::Newsletter)
    )
}

#[component]
pub fn InboxPage() -> impl IntoView {
    let i18n = use_i18n();
    let auth = use_auth();
    let prefs = use_preferences();
    let ws = use_ws();

    let initial_view_mode = match read_ui_pref(VIEW_MODE_STORAGE_KEY).as_deref() {
        Some("page") => ViewMode::Page,
        _ => ViewMode::Split,
    };
    let initial_list_mode = match read_ui_pref(LIST_MODE_STORAGE_KEY).as_deref() {
        Some("flat") => ListMode::Flat,
        _ => ListMode::Threaded,
    };
    let initial_tab = match read_ui_pref(ACTIVE_TAB_STORAGE_KEY).as_deref() {
        Some("unread") => InboxTab::Unread,
        Some("all") => InboxTab::All,
        Some("sent") => InboxTab::Sent,
        Some("drafts") => InboxTab::Drafts,
        _ => InboxTab::Priority,
    };
    let initial_sort = match read_ui_pref(SORT_MODE_STORAGE_KEY).as_deref() {
        Some(s @ ("newest" | "oldest" | "smart" | "unread")) => s.to_string(),
        _ => "newest".to_string(),
    };
    let initial_filter_account = read_ui_pref(FILTER_ACCOUNT_STORAGE_KEY).unwrap_or_default();

    let view_mode = RwSignal::new(initial_view_mode);
    let list_mode = RwSignal::new(initial_list_mode);
    let active_tab = RwSignal::new(initial_tab);
    let view_menu_open = RwSignal::new(false);
    let muted_bundle_open = RwSignal::new(false);

    let accounts = RwSignal::new(Vec::<EmailAccountDto>::new());
    let emails = RwSignal::new(Vec::<EmailListItemDto>::new());
    let threads = RwSignal::new(Vec::<ThreadSummaryDto>::new());
    let total_items = RwSignal::new(0i64);
    let oldest_email_at = RwSignal::new(Option::<String>::None);
    let current_page = RwSignal::new(0usize);
    let saved_page_limit = read_ui_pref(PAGE_LIMIT_STORAGE_KEY)
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|n| PAGE_LIMIT_OPTIONS.contains(n))
        .unwrap_or(DEFAULT_PAGE_LIMIT);
    let page_limit = RwSignal::new(saved_page_limit);

    let filter_account = RwSignal::new(initial_filter_account);
    let sort_mode = RwSignal::new(initial_sort);
    let search_input = RwSignal::new(String::new());
    let search_applied = RwSignal::new(String::new());
    let search_debounce_seq = RwSignal::new(0u64);

    let selected_email_id = RwSignal::new(Option::<String>::None);
    let selected_thread_id = RwSignal::new(Option::<String>::None);
    let checked_ids = RwSignal::new(HashSet::<String>::new());

    let loading = RwSignal::new(true);
    let syncing = RwSignal::new(false);
    let shortcuts_open = RwSignal::new(false);
    let compose_launch = RwSignal::new(Option::<ComposeLaunchPayload>::None);
    let confirm_bulk_delete = RwSignal::new(false);
    let triage_banner = RwSignal::new(Option::<(bool, String)>::None);
    let banner_seq = RwSignal::new(0u64);
    let refresh_nonce = RwSignal::new(0u64);

    // Resizable split-pane width (right-hand EmailViewer width)
    let saved_w = web_sys::window()
        .and_then(|w| w.local_storage().ok().flatten())
        .and_then(|ls| ls.get_item(SPLIT_WIDTH_STORAGE_KEY).ok().flatten())
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(560.0);
    let split_width = RwSignal::new(saved_w);
    let dragging = RwSignal::new(false);
    let drag_start_x = RwSignal::new(0.0_f64);
    let drag_start_w = RwSignal::new(saved_w);

    let show_triage_toast = move |ok: bool, msg: String| {
        let seq = banner_seq.get_untracked().wrapping_add(1);
        banner_seq.set(seq);
        triage_banner.set(Some((ok, msg)));
        spawn_local(async move {
            TimeoutFuture::new(3500).await;
            if banner_seq.try_get_untracked() == Some(seq) {
                let _ = triage_banner.try_set(None);
            }
        });
    };

    // Persist Inbox view, grouping, tab, sort, and account preferences across sessions
    Effect::new(move |_| {
        write_ui_pref(
            VIEW_MODE_STORAGE_KEY,
            match view_mode.get() {
                ViewMode::Split => "split",
                ViewMode::Page => "page",
            },
        );
    });
    Effect::new(move |_| {
        write_ui_pref(
            LIST_MODE_STORAGE_KEY,
            match list_mode.get() {
                ListMode::Threaded => "threaded",
                ListMode::Flat => "flat",
            },
        );
    });
    Effect::new(move |_| {
        write_ui_pref(
            ACTIVE_TAB_STORAGE_KEY,
            match active_tab.get() {
                InboxTab::Priority => "priority",
                InboxTab::Unread => "unread",
                InboxTab::All => "all",
                InboxTab::Sent => "sent",
                InboxTab::Drafts => "drafts",
            },
        );
    });
    Effect::new(move |_| {
        write_ui_pref(SORT_MODE_STORAGE_KEY, &sort_mode.get());
    });
    Effect::new(move |_| {
        write_ui_pref(FILTER_ACCOUNT_STORAGE_KEY, &filter_account.get());
    });

    Effect::new(move |_| {
        spawn_local(async move {
            if let Ok(accts) = api_get::<Vec<EmailAccountDto>>("/accounts").await {
                if accounts.try_get_untracked().is_some() {
                    let saved_aid = filter_account.get_untracked();
                    if !saved_aid.is_empty() && !accts.iter().any(|a| a.id == saved_aid) {
                        filter_account.set(String::new());
                    }
                    accounts.set(accts);
                }
            }
        });
    });

    // Live 250ms debounced search
    Effect::new(move |_| {
        let val = search_input.get();
        let seq = search_debounce_seq.get_untracked().wrapping_add(1);
        search_debounce_seq.set(seq);
        spawn_local(async move {
            TimeoutFuture::new(250).await;
            if search_debounce_seq.try_get_untracked() == Some(seq)
                && search_applied.try_get_untracked().as_deref() != Some(val.as_str())
            {
                let _ = search_applied.try_set(val);
                let _ = current_page.try_set(0);
            }
        });
    });

    let trigger_reload = Callback::new(move |_: ()| {
        refresh_nonce.update(|n| *n += 1);
    });

    // Fetch emails or threads whenever tab/filters/page/mode/refresh_nonce change
    let list_gen = RwSignal::new(0u64);
    let fetch_error = RwSignal::new(Option::<String>::None);
    Effect::new(move |_| {
        let _nonce = refresh_nonce.get();
        let mode = list_mode.get();
        let tab = active_tab.get();
        let page = current_page.get();
        let limit = page_limit.get();
        let aid = filter_account.get();
        let sort = sort_mode.get();
        let q = search_applied.get();
        let offset = page * limit;
        let my_gen = list_gen.get_untracked().wrapping_add(1);
        list_gen.set(my_gen);

        loading.set(true);
        fetch_error.set(None);
        spawn_local(async move {
            let mut qs = format!("limit={limit}&offset={offset}&sort={sort}");
            if !aid.is_empty() {
                qs.push_str(&format!("&accountId={}", js_sys::encode_uri_component(&aid)));
            }
            match tab {
                InboxTab::Priority => {
                    qs.push_str("&isArchived=false&excludeSent=true");
                }
                InboxTab::Unread => {
                    qs.push_str("&isArchived=false&isRead=false&excludeSent=true");
                }
                InboxTab::All => {}
                InboxTab::Sent => {
                    qs.push_str("&folderName=Sent");
                }
                InboxTab::Drafts => {
                    qs.push_str("&folderName=Drafts");
                }
            }
            if !q.trim().is_empty() {
                qs.push_str(&format!(
                    "&search={}",
                    js_sys::encode_uri_component(q.trim())
                ));
            }

            match mode {
                ListMode::Flat => {
                    match api_get::<EmailListResponseDto>(&format!("/emails?{qs}")).await {
                        Ok(res) => {
                            if list_gen.try_get_untracked() == Some(my_gen)
                                && emails.try_get_untracked().is_some()
                            {
                                total_items.set(res.total);
                                oldest_email_at.set(res.oldest_email_at);
                                emails.set(res.emails);
                                fetch_error.set(None);
                            }
                        }
                        Err(e) => {
                            if list_gen.try_get_untracked() == Some(my_gen)
                                && fetch_error.try_get_untracked().is_some()
                            {
                                fetch_error.set(Some(e));
                            }
                        }
                    }
                }
                ListMode::Threaded => {
                    match api_get::<ThreadListResponseDto>(&format!("/threads?{qs}")).await {
                        Ok(res) => {
                            if list_gen.try_get_untracked() == Some(my_gen)
                                && threads.try_get_untracked().is_some()
                            {
                                total_items.set(res.total);
                                threads.set(res.threads);
                                fetch_error.set(None);
                            }
                        }
                        Err(e) => {
                            if list_gen.try_get_untracked() == Some(my_gen)
                                && fetch_error.try_get_untracked().is_some()
                            {
                                fetch_error.set(Some(e));
                            }
                        }
                    }
                }
            }
            if list_gen.try_get_untracked() == Some(my_gen)
                && loading.try_get_untracked().is_some()
            {
                loading.set(false);
            }
        });
    });

    // WS auto-refresh when on page 0
    Effect::new(move |_| {
        if let Some(env) = ws.last_event.get() {
            if matches!(
                env.event.as_str(),
                "email:synced" | "email:analyzed" | "email:updated" | "sync:complete"
            ) && current_page.get_untracked() == 0
            {
                refresh_nonce.update(|n| *n += 1);
            }
        }
    });

    // Split divider mouse drag (right detail pane width => start_w - delta)
    Effect::new(move |_| {
        if !dragging.get() {
            return;
        }
        let Some(win) = web_sys::window() else {
            return;
        };
        let move_cb =
            Closure::<dyn FnMut(web_sys::MouseEvent)>::new(move |ev: web_sys::MouseEvent| {
                let delta = ev.client_x() as f64 - drag_start_x.get_untracked();
                let win_w = web_sys::window()
                    .and_then(|w| w.inner_width().ok())
                    .and_then(|v| v.as_f64())
                    .unwrap_or(1400.0);
                let max_w = (win_w * 0.75).max(420.0);
                let next_w = (drag_start_w.get_untracked() - delta).clamp(350.0, max_w);
                split_width.set(next_w);
                if let Some(ls) = web_sys::window().and_then(|w| w.local_storage().ok().flatten()) {
                    let _ = ls.set_item(SPLIT_WIDTH_STORAGE_KEY, &format!("{next_w:.0}"));
                }
            });
        let up_cb = Closure::<dyn FnMut(web_sys::MouseEvent)>::new(move |_| {
            dragging.set(false);
        });
        let _ = win.add_event_listener_with_callback("mousemove", move_cb.as_ref().unchecked_ref());
        let _ = win.add_event_listener_with_callback("mouseup", up_cb.as_ref().unchecked_ref());
        let move_fn = move_cb.into_js_value();
        let up_fn = up_cb.into_js_value();
        on_cleanup(move || {
            if let Some(w) = web_sys::window() {
                let _ = w.remove_event_listener_with_callback("mousemove", move_fn.unchecked_ref());
                let _ = w.remove_event_listener_with_callback("mouseup", up_fn.unchecked_ref());
            }
        });
    });

    let open_thread = move |tid: String, hint_email_id: Option<String>| {
        selected_thread_id.set(Some(tid.clone()));
        if let Some(eid) = hint_email_id {
            selected_email_id.set(Some(eid));
            return;
        }
        spawn_local(async move {
            if let Ok(td) = api_get::<ThreadDetailDto>(&format!("/threads/{tid}")).await {
                if selected_thread_id
                    .try_get_untracked()
                    .flatten()
                    .as_deref()
                    != Some(tid.as_str())
                {
                    return;
                }
                if let Some(latest) = td.messages.last() {
                    if selected_email_id.try_get_untracked().is_some() {
                        selected_email_id.set(Some(latest.id.clone()));
                    }
                }
            }
        });
    };

    // Row quick-action handlers (surface errors visibly via triage_banner, SYN-017)
    let row_toggle_read = move |eid: String, currently_read: bool| {
        spawn_local(async move {
            match api_patch_json::<MarkReadResponse, _>(
                &format!("/emails/{eid}/read"),
                &MarkReadRequest {
                    is_read: !currently_read,
                },
            )
            .await
            {
                Ok(_) => refresh_nonce.update(|n| *n += 1),
                Err(e) => show_triage_toast(false, e),
            }
        });
    };

    let row_archive = move |eid: String, currently_archived: bool| {
        spawn_local(async move {
            match api_post_json::<ArchiveEmailResponse, _>(
                &format!("/emails/{eid}/archive"),
                &json!({ "archived": !currently_archived }),
            )
            .await
            {
                Ok(_) => refresh_nonce.update(|n| *n += 1),
                Err(e) => show_triage_toast(false, e),
            }
        });
    };

    let thread_toggle_read = move |tid: String, currently_read: bool| {
        spawn_local(async move {
            match api_patch_json::<MarkReadResponse, _>(
                &format!("/threads/{tid}/read"),
                &MarkReadRequest {
                    is_read: !currently_read,
                },
            )
            .await
            {
                Ok(_) => refresh_nonce.update(|n| *n += 1),
                Err(e) => show_triage_toast(false, e),
            }
        });
    };

    let thread_archive = move |tid: String, currently_archived: bool| {
        spawn_local(async move {
            match api_post_json::<ArchiveEmailResponse, _>(
                &format!("/threads/{tid}/archive"),
                &json!({ "archived": !currently_archived }),
            )
            .await
            {
                Ok(_) => refresh_nonce.update(|n| *n += 1),
                Err(e) => show_triage_toast(false, e),
            }
        });
    };

    let scroll_active_row_into_view = move || {
        spawn_local(async move {
            TimeoutFuture::new(0).await;
            if let Some(doc) = web_sys::window().and_then(|w| w.document()) {
                if let Ok(Some(el)) = doc.query_selector(".inbox-list-scroll .email-item.active") {
                    el.scroll_into_view_with_bool(false);
                }
            }
        });
    };

    let row_add_to_agenda =
        move |eid: String, account_id: String, subject: String, prio: Priority| {
            let title = if subject.trim().is_empty() {
                i18n.t("inbox.noSubject")
            } else {
                subject
            };
            let req = CreateActionRequest {
                title,
                details: None,
                kind: Some(ActionKind::Inbound),
                priority: Some(prio),
                deadline_at: Some(prefs.local_today_ymd()),
                account_id: Some(account_id),
                email_id: Some(eid),
            };
            spawn_local(async move {
                match api_post_json::<ActionItemDto, _>("/actions", &req).await {
                    Ok(_) => show_triage_toast(true, i18n.t("inbox.addedToAgenda")),
                    Err(e) => show_triage_toast(false, e),
                }
            });
        };

    let row_mark_vip = move |from_address: String, from_name: Option<String>| {
        if from_address.trim().is_empty() {
            return;
        }
        let req = SetSenderPolicyRequest {
            email_address: from_address,
            display_name: from_name.filter(|s| !s.trim().is_empty()),
            account_id: None,
            policy: ContactPolicy::Vip,
            archive_existing_unread: false,
        };
        spawn_local(async move {
            match api_post_json::<ContactDto, _>("/contacts/policy-by-email", &req).await {
                Ok(_) => show_triage_toast(true, i18n.t("inbox.markedVip")),
                Err(e) => show_triage_toast(false, e),
            }
        });
    };

    // Keyboard navigation shortcuts (`j`/`k`/`ArrowDown`/`ArrowUp`/`Enter`/`c`/`/`/`?`/`Esc`)
    Effect::new(move |_| {
        let Some(win) = web_sys::window() else {
            return;
        };
        let key_cb = Closure::<dyn FnMut(web_sys::KeyboardEvent)>::new(
            move |ev: web_sys::KeyboardEvent| {
                if ev.ctrl_key() || ev.meta_key() {
                    return;
                }
                if compose_launch.get_untracked().is_some() {
                    // ComposeDrawer handles Escape itself so dirty drafts trigger confirmation.
                    return;
                }
                if confirm_bulk_delete.get_untracked() {
                    if ev.key() == "Escape" {
                        confirm_bulk_delete.set(false);
                    }
                    return;
                }
                if shortcuts_open.get_untracked() {
                    if ev.key() == "Escape" {
                        shortcuts_open.set(false);
                    }
                    return;
                }
                if view_menu_open.get_untracked() && ev.key() == "Escape" {
                    view_menu_open.set(false);
                    return;
                }
                if let Some(doc) = web_sys::window().and_then(|w| w.document()) {
                    if doc
                        .query_selector(
                            ".cmd-palette-backdrop, .compose-backdrop, .modal-backdrop-resp",
                        )
                        .ok()
                        .flatten()
                        .is_some()
                    {
                        return;
                    }
                }

                if let Some(target) = ev.target() {
                    if let Ok(el) = target.dyn_into::<web_sys::Element>() {
                        let tag = el.tag_name().to_ascii_uppercase();
                        if matches!(tag.as_str(), "INPUT" | "TEXTAREA" | "SELECT") {
                            if ev.key() == "Escape" {
                                if let Ok(he) = el.dyn_into::<web_sys::HtmlElement>() {
                                    let _ = he.blur();
                                }
                            }
                            return;
                        }
                    }
                }

                match ev.key().as_str() {
                    "c" => {
                        if auth.can_write() {
                            ev.prevent_default();
                            compose_launch.set(Some(ComposeLaunchPayload {
                                mode: ComposeMode::Send,
                                email_id: None,
                                account_id: None,
                                to: String::new(),
                                cc: String::new(),
                                subject: String::new(),
                                body_markdown: String::new(),
                            }));
                        }
                    }
                    "/" => {
                        ev.prevent_default();
                        if let Some(doc) = web_sys::window().and_then(|w| w.document()) {
                            if let Ok(Some(el)) = doc.query_selector("#inbox-search-input") {
                                if let Ok(he) = el.dyn_into::<web_sys::HtmlElement>() {
                                    let _ = he.focus();
                                }
                            }
                        }
                    }
                    "?" => {
                        ev.prevent_default();
                        shortcuts_open.update(|v| *v = !*v);
                    }
                    "Escape" => {
                        selected_email_id.set(None);
                        selected_thread_id.set(None);
                    }
                    "j" | "ArrowDown" => {
                        ev.prevent_default();
                        let is_prio = active_tab.get_untracked() == InboxTab::Priority;
                        let show_bundled = muted_bundle_open.get_untracked();
                        if list_mode.get_untracked() == ListMode::Flat {
                            let raw = emails.get_untracked();
                            let list: Vec<EmailListItemDto> = if is_prio {
                                let (mut pri, mut bnd) = (Vec::new(), Vec::new());
                                for e in raw {
                                    if e.classification == Some(Classification::Spam) {
                                        continue;
                                    }
                                    if is_bundled_noise_class(e.classification) {
                                        bnd.push(e);
                                    } else {
                                        pri.push(e);
                                    }
                                }
                                if show_bundled {
                                    pri.extend(bnd);
                                }
                                pri
                            } else {
                                raw
                            };
                            if !list.is_empty() {
                                let cur = selected_email_id.get_untracked();
                                let idx = cur
                                    .as_deref()
                                    .and_then(|id| list.iter().position(|e| e.id == id))
                                    .map(|i| (i + 1).min(list.len() - 1))
                                    .unwrap_or(0);
                                selected_email_id.set(Some(list[idx].id.clone()));
                                scroll_active_row_into_view();
                            }
                        } else {
                            let raw = threads.get_untracked();
                            let list: Vec<ThreadSummaryDto> = if is_prio {
                                let (mut pri, mut bnd) = (Vec::new(), Vec::new());
                                for t in raw {
                                    if t.latest_classification == Some(Classification::Spam) {
                                        continue;
                                    }
                                    if is_bundled_noise_class(t.latest_classification) {
                                        bnd.push(t);
                                    } else {
                                        pri.push(t);
                                    }
                                }
                                if show_bundled {
                                    pri.extend(bnd);
                                }
                                pri
                            } else {
                                raw
                            };
                            if !list.is_empty() {
                                let cur = selected_thread_id.get_untracked();
                                let idx = cur
                                    .as_deref()
                                    .and_then(|id| list.iter().position(|t| t.thread_id == id))
                                    .map(|i| (i + 1).min(list.len() - 1))
                                    .unwrap_or(0);
                                open_thread(
                                    list[idx].thread_id.clone(),
                                    list[idx].latest_email_id.clone(),
                                );
                                scroll_active_row_into_view();
                            }
                        }
                    }
                    "k" | "ArrowUp" => {
                        ev.prevent_default();
                        let is_prio = active_tab.get_untracked() == InboxTab::Priority;
                        let show_bundled = muted_bundle_open.get_untracked();
                        if list_mode.get_untracked() == ListMode::Flat {
                            let raw = emails.get_untracked();
                            let list: Vec<EmailListItemDto> = if is_prio {
                                let (mut pri, mut bnd) = (Vec::new(), Vec::new());
                                for e in raw {
                                    if e.classification == Some(Classification::Spam) {
                                        continue;
                                    }
                                    if is_bundled_noise_class(e.classification) {
                                        bnd.push(e);
                                    } else {
                                        pri.push(e);
                                    }
                                }
                                if show_bundled {
                                    pri.extend(bnd);
                                }
                                pri
                            } else {
                                raw
                            };
                            if !list.is_empty() {
                                let cur = selected_email_id.get_untracked();
                                let idx = cur
                                    .as_deref()
                                    .and_then(|id| list.iter().position(|e| e.id == id))
                                    .map(|i| i.saturating_sub(1))
                                    .unwrap_or(0);
                                selected_email_id.set(Some(list[idx].id.clone()));
                                scroll_active_row_into_view();
                            }
                        } else {
                            let raw = threads.get_untracked();
                            let list: Vec<ThreadSummaryDto> = if is_prio {
                                let (mut pri, mut bnd) = (Vec::new(), Vec::new());
                                for t in raw {
                                    if t.latest_classification == Some(Classification::Spam) {
                                        continue;
                                    }
                                    if is_bundled_noise_class(t.latest_classification) {
                                        bnd.push(t);
                                    } else {
                                        pri.push(t);
                                    }
                                }
                                if show_bundled {
                                    pri.extend(bnd);
                                }
                                pri
                            } else {
                                raw
                            };
                            if !list.is_empty() {
                                let cur = selected_thread_id.get_untracked();
                                let idx = cur
                                    .as_deref()
                                    .and_then(|id| list.iter().position(|t| t.thread_id == id))
                                    .map(|i| i.saturating_sub(1))
                                    .unwrap_or(0);
                                open_thread(
                                    list[idx].thread_id.clone(),
                                    list[idx].latest_email_id.clone(),
                                );
                                scroll_active_row_into_view();
                            }
                        }
                    }
                    "Enter" => {
                        let is_interactive = ev
                            .target()
                            .and_then(|t| t.dyn_into::<web_sys::Element>().ok())
                            .map(|el| {
                                matches!(
                                    el.tag_name().to_ascii_uppercase().as_str(),
                                    "BUTTON" | "A"
                                )
                            })
                            .unwrap_or(false);
                        if !is_interactive {
                            if list_mode.get_untracked() == ListMode::Flat {
                                if selected_email_id.get_untracked().is_none() {
                                    if let Some(first) = emails.get_untracked().first() {
                                        selected_email_id.set(Some(first.id.clone()));
                                    }
                                }
                            } else {
                                let target_opt = selected_thread_id
                                    .get_untracked()
                                    .map(|tid| (tid, None))
                                    .or_else(|| {
                                        threads.get_untracked().first().map(|t| {
                                            (t.thread_id.clone(), t.latest_email_id.clone())
                                        })
                                    });
                                if let Some((tid, hint)) = target_opt {
                                    open_thread(tid, hint);
                                }
                            }
                            if selected_email_id.get_untracked().is_some()
                                || selected_thread_id.get_untracked().is_some()
                            {
                                ev.prevent_default();
                                if let Some(doc) = web_sys::window().and_then(|w| w.document()) {
                                    if let Ok(Some(el)) = doc.query_selector(".inbox-detail-pane") {
                                        if let Ok(he) = el.dyn_into::<web_sys::HtmlElement>() {
                                            let _ = he.focus();
                                        }
                                    }
                                }
                            }
                        }
                    }
                    _ => {}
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

    let sync_all_now = move |_| {
        syncing.set(true);
        let accts = accounts.get_untracked();
        spawn_local(async move {
            let mut errs: Vec<String> = Vec::new();
            for a in accts {
                if a.is_enabled {
                    if let Err(e) = api_post_empty::<SyncAccountResponse>(&format!(
                        "/accounts/{}/sync",
                        a.id
                    ))
                    .await
                    {
                        errs.push(format!("{}: {e}", a.display_name));
                    }
                }
            }
            if syncing.try_get_untracked().is_some() {
                syncing.set(false);
            }
            if !errs.is_empty() {
                show_triage_toast(false, errs.join(" · "));
            }
            refresh_nonce.update(|n| *n += 1);
        });
    };

    let run_bulk = move |action: &'static str| {
        let ids: Vec<String> = checked_ids.get_untracked().into_iter().collect();
        if ids.is_empty() {
            return;
        }
        confirm_bulk_delete.set(false);
        spawn_local(async move {
            match api_patch_json::<BulkActionResponse, _>(
                "/emails/bulk",
                &BulkEmailActionRequest {
                    ids,
                    action: action.to_string(),
                },
            )
            .await
            {
                Ok(_) => {
                    if checked_ids.try_get_untracked().is_some() {
                        checked_ids.set(HashSet::new());
                    }
                    refresh_nonce.update(|n| *n += 1);
                }
                Err(e) => {
                    show_triage_toast(false, e);
                }
            }
        });
    };

    let last_sync_display = move || {
        accounts
            .get()
            .into_iter()
            .filter_map(|a| a.last_sync_at)
            .max()
            .map(|s| format_tr_datetime(&s))
            .unwrap_or_else(|| i18n.t("inbox.never"))
    };

    let switch_tab = move |tab: InboxTab| {
        active_tab.set(tab);
        current_page.set(0);
        checked_ids.set(HashSet::new());
        muted_bundle_open.set(false);
    };

    let render_flat_email_row = move |em: EmailListItemDto| {
        let eid = em.id.clone();
        let eid_chk = em.id.clone();
        let eid_sel = em.id.clone();
        let eid_chk_tog = em.id.clone();
        let eid_read = em.id.clone();
        let eid_arch = em.id.clone();
        let eid_agenda = em.id.clone();
        let aid_agenda = em.account_id.clone();
        let subj_agenda = em.subject.clone();
        let prio_agenda = em.priority.unwrap_or(Priority::Medium);
        let vip_addr = em.from_address.clone();
        let vip_name = Some(em.from_name.clone());
        let is_read = em.is_read;
        let is_archived = em.is_archived;
        let is_sent = em.is_sent_by_me;

        let is_sel = Signal::derive(move || selected_email_id.get().as_deref() == Some(&eid_sel));
        let is_chk = move || checked_ids.get().contains(&eid_chk);
        let eid_key = eid.clone();

        view! {
            <div
                tabindex="0"
                role="option"
                aria-selected=move || if is_sel.get() { "true" } else { "false" }
                class=move || {
                    let mut cls = "email-item".to_string();
                    if is_sel.get() { cls.push_str(" active"); }
                    if !is_read { cls.push_str(" unread"); }
                    cls
                }
                on:click=move |_| selected_email_id.set(Some(eid.clone()))
                on:keydown=move |ev: web_sys::KeyboardEvent| {
                    if matches!(ev.key().as_str(), "Enter" | " ") {
                        let is_child_ctrl = ev
                            .target()
                            .and_then(|t| t.dyn_into::<web_sys::Element>().ok())
                            .map(|el| matches!(el.tag_name().to_ascii_uppercase().as_str(), "BUTTON" | "INPUT" | "A"))
                            .unwrap_or(false);
                        if !is_child_ctrl {
                            ev.prevent_default();
                            selected_email_id.set(Some(eid_key.clone()));
                        }
                    }
                }
            >
                <div class="flex items-start gap-2">
                    <input
                        type="checkbox"
                        aria-label=move || i18n.t("inbox.selectRowLabel")
                        prop:checked=is_chk
                        on:click=move |ev| ev.stop_propagation()
                        on:change=move |_| {
                            checked_ids.update(|set| {
                                if !set.remove(&eid_chk_tog) {
                                    set.insert(eid_chk_tog.clone());
                                }
                            });
                        }
                    />
                    <div style="min-width: 0; flex: 1;">
                        <div class="flex items-center justify-between gap-2">
                            <span class="text-sm font-semibold truncate">
                                {if em.from_name.trim().is_empty() { em.from_address.clone() } else { em.from_name.clone() }}
                            </span>
                            <div class="flex items-center gap-1" style="flex-shrink: 0;">
                                <Show when=move || auth.can_write()>
                                    {
                                        let r_id = eid_read.clone();
                                        let a_id = eid_arch.clone();
                                        let ag_eid = eid_agenda.clone();
                                        let ag_aid = aid_agenda.clone();
                                        let ag_subj = subj_agenda.clone();
                                        let v_addr = vip_addr.clone();
                                        let v_name = vip_name.clone();
                                        view! {
                                            <div class="inbox-row-actions">
                                                <button
                                                    type="button"
                                                    class="inbox-row-action-btn"
                                                    title=move || if is_read { i18n.t("inbox.markUnread") } else { i18n.t("inbox.markRead") }
                                                    aria-label=move || if is_read { i18n.t("inbox.markUnread") } else { i18n.t("inbox.markRead") }
                                                    on:click=move |ev| {
                                                        ev.stop_propagation();
                                                        row_toggle_read(r_id.clone(), is_read);
                                                    }
                                                >
                                                    <Icon kind=if is_read { IconKind::Mail } else { IconKind::Check } size=12 />
                                                </button>
                                                <button
                                                    type="button"
                                                    class="inbox-row-action-btn"
                                                    title=move || i18n.t("inbox.archive")
                                                    aria-label=move || i18n.t("inbox.archive")
                                                    on:click=move |ev| {
                                                        ev.stop_propagation();
                                                        row_archive(a_id.clone(), is_archived);
                                                    }
                                                >
                                                    <Icon kind=IconKind::Archive size=12 />
                                                </button>
                                                <button
                                                    type="button"
                                                    class="inbox-row-action-btn"
                                                    title=move || i18n.t("inbox.addToAgenda")
                                                    aria-label=move || i18n.t("inbox.addToAgenda")
                                                    on:click=move |ev| {
                                                        ev.stop_propagation();
                                                        row_add_to_agenda(ag_eid.clone(), ag_aid.clone(), ag_subj.clone(), prio_agenda);
                                                    }
                                                >
                                                    <Icon kind=IconKind::Calendar size=12 />
                                                </button>
                                                {(!is_sent).then(|| view! {
                                                    <button
                                                        type="button"
                                                        class="inbox-row-action-btn"
                                                        title=move || i18n.t("inbox.vipPill")
                                                        aria-label=move || i18n.t("inbox.vipPill")
                                                        on:click=move |ev| {
                                                            ev.stop_propagation();
                                                            row_mark_vip(v_addr.clone(), v_name.clone());
                                                        }
                                                    >
                                                        <Icon kind=IconKind::Star size=12 />
                                                    </button>
                                                })}
                                            </div>
                                        }
                                    }
                                </Show>
                                <span class="text-xs text-muted">
                                    {format_tr_datetime(&em.received_at)}
                                </span>
                            </div>
                        </div>
                        <div class="text-sm truncate">{em.subject.clone()}</div>
                        <div class="text-xs text-secondary truncate">
                            {em.ai_summary
                                .clone()
                                .filter(|s| !s.trim().is_empty())
                                .unwrap_or_else(|| em.snippet.clone())}
                        </div>
                        <div class="flex items-center gap-1 mt-1 flex-wrap">
                            {em.priority.filter(|p| *p == Priority::High).map(|p| view! {
                                <span class="badge badge-error text-xs">{p.as_str().to_string()}</span>
                            })}
                            {em.has_draft.then(|| view! { <span class="badge badge-success text-xs">{tr!(i18n, "inbox.draftBadge")}</span> })}
                            {if em.has_attachments { Some(view! { <Icon kind=IconKind::Paperclip size=12 /> }) } else { None }}
                        </div>
                    </div>
                </div>
            </div>
        }
    };

    let render_thread_row = move |th: ThreadSummaryDto| {
        let tid = th.thread_id.clone();
        let tid_sel = th.thread_id.clone();
        let tid_actions = th.thread_id.clone();
        let latest_eid = th.latest_email_id.clone();
        let latest_eid_open = latest_eid.clone();
        let latest_from = th.latest_from_address.clone();
        let latest_name = th.latest_from_name.clone();
        let subj_agenda = th.subject.clone();
        let aid_agenda = th.account_id.clone();
        let prio_agenda = th.max_priority;
        let has_unread = th.has_unread;
        let is_archived = th.is_archived;

        let is_sel = Signal::derive(move || selected_thread_id.get().as_deref() == Some(&tid_sel));
        let tid_key = tid.clone();
        let latest_eid_key = latest_eid_open.clone();

        view! {
            <div
                tabindex="0"
                role="option"
                aria-selected=move || if is_sel.get() { "true" } else { "false" }
                class=move || {
                    let mut cls = "email-item".to_string();
                    if is_sel.get() { cls.push_str(" active"); }
                    if has_unread { cls.push_str(" unread"); }
                    cls
                }
                on:click=move |_| open_thread(tid.clone(), latest_eid_open.clone())
                on:keydown=move |ev: web_sys::KeyboardEvent| {
                    if matches!(ev.key().as_str(), "Enter" | " ") {
                        let is_child_ctrl = ev
                            .target()
                            .and_then(|t| t.dyn_into::<web_sys::Element>().ok())
                            .map(|el| matches!(el.tag_name().to_ascii_uppercase().as_str(), "BUTTON" | "INPUT" | "A"))
                            .unwrap_or(false);
                        if !is_child_ctrl {
                            ev.prevent_default();
                            open_thread(tid_key.clone(), latest_eid_key.clone());
                        }
                    }
                }
            >
                <div class="flex items-center justify-between gap-2">
                    <span class="text-sm font-semibold truncate">
                        {th.participants.join(", ")}
                    </span>
                    <div class="flex items-center gap-1" style="flex-shrink: 0;">
                        <Show when=move || auth.can_write()>
                            {
                                let th_r_tid = tid_actions.clone();
                                let th_a_tid = tid_actions.clone();
                                let le_opt = latest_eid.clone();
                                let lf_opt = latest_from.clone();
                                let ln_opt = latest_name.clone();
                                let ag_subj = subj_agenda.clone();
                                let ag_aid = aid_agenda.clone();
                                view! {
                                    <div class="inbox-row-actions">
                                        <button
                                            type="button"
                                            class="inbox-row-action-btn"
                                            title=move || if has_unread { i18n.t("inbox.markRead") } else { i18n.t("inbox.markUnread") }
                                            aria-label=move || if has_unread { i18n.t("inbox.markRead") } else { i18n.t("inbox.markUnread") }
                                            on:click=move |ev| {
                                                ev.stop_propagation();
                                                thread_toggle_read(th_r_tid.clone(), !has_unread);
                                            }
                                        >
                                            <Icon kind=if has_unread { IconKind::Check } else { IconKind::Mail } size=12 />
                                        </button>
                                        <button
                                            type="button"
                                            class="inbox-row-action-btn"
                                            title=move || i18n.t("inbox.archive")
                                            aria-label=move || i18n.t("inbox.archive")
                                            on:click=move |ev| {
                                                ev.stop_propagation();
                                                thread_archive(th_a_tid.clone(), is_archived);
                                            }
                                        >
                                            <Icon kind=IconKind::Archive size=12 />
                                        </button>
                                        {le_opt.map(|ag_id| {
                                            let ag_s = ag_subj.clone();
                                            let ag_a = ag_aid.clone();
                                            view! {
                                                <button
                                                    type="button"
                                                    class="inbox-row-action-btn"
                                                    title=move || i18n.t("inbox.addToAgenda")
                                                    aria-label=move || i18n.t("inbox.addToAgenda")
                                                    on:click=move |ev| {
                                                        ev.stop_propagation();
                                                        row_add_to_agenda(ag_id.clone(), ag_a.clone(), ag_s.clone(), prio_agenda);
                                                    }
                                                >
                                                    <Icon kind=IconKind::Calendar size=12 />
                                                </button>
                                            }
                                        })}
                                        {lf_opt.filter(|s| !s.trim().is_empty()).map(|addr| {
                                            let nm = ln_opt.clone();
                                            view! {
                                                <button
                                                    type="button"
                                                    class="inbox-row-action-btn"
                                                    title=move || i18n.t("inbox.vipPill")
                                                    aria-label=move || i18n.t("inbox.vipPill")
                                                    on:click=move |ev| {
                                                        ev.stop_propagation();
                                                        row_mark_vip(addr.clone(), nm.clone());
                                                    }
                                                >
                                                    <Icon kind=IconKind::Star size=12 />
                                                </button>
                                            }
                                        })}
                                    </div>
                                }
                            }
                        </Show>
                        {if th.message_count > 1 {
                            view! { <span class="badge badge-muted text-xs">{th.message_count}</span> }.into_any()
                        } else {
                            view! { <span /> }.into_any()
                        }}
                    </div>
                </div>
                <div class="text-sm truncate">{th.subject.clone()}</div>
                <div class="text-xs text-secondary truncate">{th.snippet.clone()}</div>
                <div class="flex items-center justify-between text-xs text-muted mt-1">
                    <span>{format_tr_datetime(&th.latest_received_at)}</span>
                    <div class="flex items-center gap-1">
                        {(th.max_priority == Priority::High).then(|| view! {
                            <span class="badge badge-error text-xs">{"high"}</span>
                        })}
                        {th.has_draft.then(|| view! { <span class="badge badge-success text-xs">{tr!(i18n, "inbox.draftBadge")}</span> })}
                        {if th.has_attachments { Some(view! { <Icon kind=IconKind::Paperclip size=12 /> }) } else { None }}
                    </div>
                </div>
            </div>
        }
    };

    view! {
        <div class="flex-col gap-3 h-full" style="min-height: 0;">
            // Single Calm Top Pill Bar + Live Search + Conditional Multi-Account Filter + ⋯ View Menu + Compose
            <div class="flex items-center justify-between gap-2 flex-wrap">
                <div class="pill-group" style="flex-wrap: wrap;">
                    <button
                        type="button"
                        class=move || if active_tab.get() == InboxTab::Priority { "pill-btn active" } else { "pill-btn" }
                        on:click=move |_| switch_tab(InboxTab::Priority)
                    >
                        {tr!(i18n, "inbox.tabPriority")}
                    </button>
                    <button
                        type="button"
                        class=move || if active_tab.get() == InboxTab::Unread { "pill-btn active" } else { "pill-btn" }
                        on:click=move |_| switch_tab(InboxTab::Unread)
                    >
                        {tr!(i18n, "inbox.tabUnread")}
                    </button>
                    <button
                        type="button"
                        class=move || if active_tab.get() == InboxTab::All { "pill-btn active" } else { "pill-btn" }
                        on:click=move |_| switch_tab(InboxTab::All)
                    >
                        {tr!(i18n, "inbox.tabAll")}
                    </button>
                    <button
                        type="button"
                        class=move || if active_tab.get() == InboxTab::Sent { "pill-btn active" } else { "pill-btn" }
                        on:click=move |_| switch_tab(InboxTab::Sent)
                    >
                        {tr!(i18n, "inbox.tabSent")}
                    </button>
                    <button
                        type="button"
                        class=move || if active_tab.get() == InboxTab::Drafts { "pill-btn active" } else { "pill-btn" }
                        on:click=move |_| switch_tab(InboxTab::Drafts)
                    >
                        {tr!(i18n, "inbox.tabDrafts")}
                    </button>
                </div>

                <div class="flex items-center gap-2 flex-wrap" style="flex: 1; justify-content: flex-end; min-width: 260px;">
                    <div class="input-with-icon" style="flex: 1; max-width: 320px; min-width: 170px; position: relative;">
                        <Icon kind=IconKind::Search size=14 />
                        <input
                            id="inbox-search-input"
                            type="text"
                            class="input-field"
                            style="padding-right: 1.9rem;"
                            placeholder=move || i18n.t("inbox.searchPlaceholder")
                            prop:value=move || search_input.get()
                            on:input=move |ev| search_input.set(event_target_value(&ev))
                            on:keydown=move |ev: web_sys::KeyboardEvent| {
                                if ev.key() == "Enter" {
                                    search_applied.set(search_input.get_untracked());
                                    current_page.set(0);
                                }
                            }
                        />
                        <Show when=move || !search_input.get().is_empty()>
                            <button
                                type="button"
                                class="btn-ghost"
                                style="position: absolute; right: 6px; top: 50%; transform: translateY(-50%); background: transparent; border: none; padding: 2px; cursor: pointer; color: var(--text-muted);"
                                on:click=move |_| {
                                    search_input.set(String::new());
                                    search_applied.set(String::new());
                                    current_page.set(0);
                                }
                            >
                                <Icon kind=IconKind::X size=13 />
                            </button>
                        </Show>
                    </div>

                    // Conditional account filter (hidden when user only has 0 or 1 connected mailbox)
                    <Show when=move || { accounts.get().len() > 1 }>
                        <CustomSelect
                            compact=true
                            icon=IconKind::Mail
                            style="width: 175px;"
                            options=Signal::derive(move || {
                                let mut opts = vec![SelectOption::new("", i18n.t("common.all"))];
                                for a in accounts.get() {
                                    opts.push(SelectOption::new(a.id, a.email_address));
                                }
                                opts
                            })
                            value=filter_account
                            on_change=Callback::new(move |v: String| {
                                filter_account.set(v);
                                current_page.set(0);
                            })
                        />
                    </Show>

                    // Compact ⋯ View Options Popover
                    <div style="position: relative;">
                        <button
                            type="button"
                            class="btn btn-secondary btn-sm rounded-full"
                            title=tr!(i18n, "inbox.viewOptions")
                            on:click=move |_| view_menu_open.update(|v| *v = !*v)
                        >
                            <Icon kind=IconKind::Sliders size=14 />
                        </button>

                        <Show when=move || view_menu_open.get()>
                            <div class="inbox-view-backdrop" on:click=move |_| view_menu_open.set(false) />
                            <div class="inbox-view-popover">
                                <div class="flex-col gap-1">
                                    <span class="text-xs text-muted font-semibold">{tr!(i18n, "inbox.layoutLabel")}</span>
                                    <div class="pill-group w-full">
                                        <button
                                            type="button"
                                            style="flex: 1; justify-content: center;"
                                            class=move || if view_mode.get() == ViewMode::Split { "pill-btn active" } else { "pill-btn" }
                                            on:click=move |_| view_mode.set(ViewMode::Split)
                                        >
                                            {tr!(i18n, "inbox.view.split")}
                                        </button>
                                        <button
                                            type="button"
                                            style="flex: 1; justify-content: center;"
                                            class=move || if view_mode.get() == ViewMode::Page { "pill-btn active" } else { "pill-btn" }
                                            on:click=move |_| view_mode.set(ViewMode::Page)
                                        >
                                            {tr!(i18n, "inbox.view.page")}
                                        </button>
                                    </div>
                                </div>

                                <div class="flex-col gap-1">
                                    <span class="text-xs text-muted font-semibold">{tr!(i18n, "inbox.groupingLabel")}</span>
                                    <div class="pill-group w-full">
                                        <button
                                            type="button"
                                            style="flex: 1; justify-content: center;"
                                            class=move || if list_mode.get() == ListMode::Threaded { "pill-btn active" } else { "pill-btn" }
                                            on:click=move |_| {
                                                list_mode.set(ListMode::Threaded);
                                                current_page.set(0);
                                                checked_ids.set(HashSet::new());
                                            }
                                        >
                                            {tr!(i18n, "inbox.view.threaded")}
                                        </button>
                                        <button
                                            type="button"
                                            style="flex: 1; justify-content: center;"
                                            class=move || if list_mode.get() == ListMode::Flat { "pill-btn active" } else { "pill-btn" }
                                            on:click=move |_| {
                                                list_mode.set(ListMode::Flat);
                                                current_page.set(0);
                                                checked_ids.set(HashSet::new());
                                            }
                                        >
                                            {tr!(i18n, "inbox.view.flat")}
                                        </button>
                                    </div>
                                </div>

                                <div class="flex-col gap-1">
                                    <span class="text-xs text-muted font-semibold">{tr!(i18n, "inbox.sortLabel")}</span>
                                    <CustomSelect
                                        compact=true
                                        options=Signal::derive(move || {
                                            vec![
                                                SelectOption::new("newest", i18n.t("inbox.sort.newest")),
                                                SelectOption::new("oldest", i18n.t("inbox.sort.oldest")),
                                                SelectOption::new("smart", i18n.t("inbox.sort.smart")),
                                                SelectOption::new("unread", i18n.t("inbox.sort.unread")),
                                            ]
                                        })
                                        value=sort_mode
                                        on_change=Callback::new(move |v: String| {
                                            sort_mode.set(v);
                                            current_page.set(0);
                                        })
                                    />
                                </div>

                                <div
                                    class="flex items-center justify-between gap-2 pt-2"
                                    style="border-top: 1px solid var(--border-light);"
                                >
                                    <span class="text-xs text-muted truncate">
                                        {tr!(i18n, "inbox.lastSync")} ": " {last_sync_display}
                                    </span>
                                    <div class="flex items-center gap-1">
                                        <Show when=move || auth.can_write()>
                                            <button
                                                type="button"
                                                class="btn btn-secondary btn-xs rounded-full"
                                                disabled=move || syncing.get()
                                                on:click=sync_all_now
                                            >
                                                {move || if syncing.get() { i18n.t("inbox.syncing") } else { i18n.t("inbox.syncNow") }}
                                            </button>
                                        </Show>
                                        <button
                                            type="button"
                                            class="btn btn-ghost btn-xs rounded-full"
                                            title=tr!(i18n, "inbox.shortcutsTitle")
                                            on:click=move |_| {
                                                view_menu_open.set(false);
                                                shortcuts_open.set(true);
                                            }
                                        >
                                            <Icon kind=IconKind::HelpCircle size=14 />
                                        </button>
                                    </div>
                                </div>
                            </div>
                        </Show>
                    </div>

                    <Show when=move || auth.can_write()>
                        <button
                            type="button"
                            class="btn btn-primary btn-sm rounded-full"
                            on:click=move |_| {
                                compose_launch.set(Some(ComposeLaunchPayload {
                                    mode: ComposeMode::Send,
                                    email_id: None,
                                    account_id: None,
                                    to: String::new(),
                                    cc: String::new(),
                                    subject: String::new(),
                                    body_markdown: String::new(),
                                }));
                            }
                        >
                            {tr!(i18n, "inbox.compose")}
                        </button>
                    </Show>
                </div>
            </div>

            <Show when=move || triage_banner.get().is_some()>
                {move || triage_banner.get().map(|(ok, msg)| view! {
                    <div
                        class=if ok { "alert alert-success py-2 text-xs" } else { "alert alert-error py-2 text-xs" }
                        role=if ok { "status" } else { "alert" }
                    >
                        {msg}
                    </div>
                })}
            </Show>

            // Bulk Action Bar (Flat mode)
            <Show when=move || !checked_ids.get().is_empty() && auth.can_write()>
                <div class="bulk-action-bar">
                    <span class="text-xs font-semibold">
                        {move || i18n.tf("inbox.selected", &[("count", &checked_ids.get().len().to_string())])}
                    </span>
                    <div class="flex items-center gap-2 flex-wrap">
                        <button type="button" class="btn btn-secondary text-xs" on:click=move |_| run_bulk("read")>
                            {tr!(i18n, "inbox.markRead")}
                        </button>
                        <button type="button" class="btn btn-secondary text-xs" on:click=move |_| run_bulk("unread")>
                            {tr!(i18n, "inbox.markUnread")}
                        </button>
                        <button type="button" class="btn btn-secondary text-xs" on:click=move |_| run_bulk("archive")>
                            {tr!(i18n, "inbox.archive")}
                        </button>
                        <button type="button" class="btn btn-outline-danger text-xs" on:click=move |_| confirm_bulk_delete.set(true)>
                            {tr!(i18n, "inbox.deleteSelected")}
                        </button>
                        <button type="button" class="btn btn-ghost text-xs" on:click=move |_| checked_ids.set(HashSet::new())>
                            {tr!(i18n, "inbox.deselectAll")}
                        </button>
                    </div>
                </div>
            </Show>

            // Bulk Delete Confirmation Modal (SYN-016)
            <Show when=move || confirm_bulk_delete.get()>
                <div class="modal-backdrop-resp" on:click=move |_| confirm_bulk_delete.set(false)>
                    <div
                        class="modal-panel-resp glass-panel"
                        role="dialog"
                        aria-modal="true"
                        style="width: 440px; max-width: 95vw; border-color: color-mix(in srgb, var(--error) 45%, var(--border-color));"
                        on:click=move |ev| ev.stop_propagation()
                    >
                        <div class="modal-header-resp">
                            <h3 class="m-0" style="color: var(--error);">{tr!(i18n, "inbox.deleteSelected")}</h3>
                            <button
                                type="button"
                                class="btn btn-ghost btn-sm"
                                aria-label=move || i18n.t("common.close")
                                on:click=move |_| confirm_bulk_delete.set(false)
                            >
                                <Icon kind=IconKind::X size=16 />
                            </button>
                        </div>
                        <div class="modal-body-resp flex-col gap-3" style="padding: 1.25rem;">
                            <p class="text-sm text-secondary m-0">
                                {move || i18n.tf("inbox.confirmBulkDelete", &[("count", &checked_ids.get().len().to_string())])}
                            </p>
                        </div>
                        <div class="modal-footer-resp">
                            <button
                                type="button"
                                class="btn btn-secondary btn-sm rounded-full"
                                on:click=move |_| confirm_bulk_delete.set(false)
                            >
                                {tr!(i18n, "common.cancel")}
                            </button>
                            <button
                                type="button"
                                class="btn btn-danger btn-sm rounded-full"
                                on:click=move |_| run_bulk("delete")
                            >
                                {tr!(i18n, "common.delete")}
                            </button>
                        </div>
                    </div>
                </div>
            </Show>

            // Main Split or Page Content
            <div class="inbox-split">
                <Show when=move || view_mode.get() == ViewMode::Split || selected_email_id.get().is_none()>
                    <div class="inbox-list-pane">
                        <Show when=move || list_mode.get() == ListMode::Flat && !emails.get().is_empty()>
                            <div class="flex items-center justify-between px-3 py-2" style="border-bottom: 1px solid var(--border-light);">
                                <button
                                    type="button"
                                    class="btn btn-ghost text-xs"
                                    on:click=move |_| {
                                        let all_ids: HashSet<String> = emails.get_untracked().into_iter().map(|e| e.id).collect();
                                        if checked_ids.get_untracked().len() == all_ids.len() {
                                            checked_ids.set(HashSet::new());
                                        } else {
                                            checked_ids.set(all_ids);
                                        }
                                    }
                                >
                                    {tr!(i18n, "inbox.selectAll")}
                                </button>
                                <span class="text-xs text-muted">{move || format!("{} total", total_items.get())}</span>
                            </div>
                        </Show>

                        <div class="inbox-list-scroll" role="listbox" aria-label=move || i18n.t("nav.inbox")>
                            <Show when=move || fetch_error.get().is_some()>
                                {move || fetch_error.get().map(|err| view! {
                                    <div class="p-4" role="alert">
                                        <div class="alert alert-error flex-col gap-2">
                                            <div class="font-semibold text-xs">{tr!(i18n, "inbox.loadErrorTitle")}</div>
                                            <div class="text-xs">{err}</div>
                                            <div>
                                                <button
                                                    type="button"
                                                    class="btn btn-secondary btn-xs rounded-full"
                                                    on:click=move |_| refresh_nonce.update(|n| *n += 1)
                                                >
                                                    {tr!(i18n, "common.retry")}
                                                </button>
                                            </div>
                                        </div>
                                    </div>
                                })}
                            </Show>
                            {move || {
                                if loading.get() && emails.get().is_empty() && threads.get().is_empty() {
                                    return view! { <div class="p-4 text-secondary">{tr!(i18n, "common.loading")}</div> }.into_any();
                                }

                                let has_fetch_error = fetch_error.get().is_some();
                                let is_priority_tab = active_tab.get() == InboxTab::Priority;

                                match list_mode.get() {
                                    ListMode::Flat => {
                                        let list = emails.get();
                                        if list.is_empty() {
                                            if has_fetch_error {
                                                return view! { <span /> }.into_any();
                                            }
                                            return view! {
                                                <div class="p-6 text-center text-secondary">
                                                    <div class="font-semibold mb-1">{tr!(i18n, "inbox.noEmails")}</div>
                                                    <div class="text-xs text-muted">{tr!(i18n, "inbox.noEmailsDescription")}</div>
                                                </div>
                                            }.into_any();
                                        }

                                        if is_priority_tab {
                                            let mut primary = Vec::new();
                                            let mut bundled = Vec::new();
                                            for em in list {
                                                if em.classification == Some(Classification::Spam) {
                                                    continue;
                                                }
                                                if is_bundled_noise_class(em.classification) {
                                                    bundled.push(em);
                                                } else {
                                                    primary.push(em);
                                                }
                                            }
                                            let bundle_cnt = bundled.len();
                                            view! {
                                                <>
                                                    {if primary.is_empty() && bundle_cnt > 0 {
                                                        view! {
                                                            <div class="p-4 text-center text-xs text-muted">
                                                                {tr!(i18n, "inbox.priorityCleanHint")}
                                                            </div>
                                                        }.into_any()
                                                    } else {
                                                        primary.into_iter().map(render_flat_email_row).collect_view().into_any()
                                                    }}

                                                    {(bundle_cnt > 0).then(|| {
                                                        let bundled_items = bundled;
                                                        view! {
                                                            <div class="muted-bundle-strip">
                                                                <button
                                                                    type="button"
                                                                    class="muted-bundle-header"
                                                                    on:click=move |_| muted_bundle_open.update(|v| *v = !*v)
                                                                >
                                                                    <span class="flex items-center gap-2">
                                                                        <Icon
                                                                            kind=if muted_bundle_open.get() { IconKind::ChevronDown } else { IconKind::ChevronRight }
                                                                            size=14
                                                                        />
                                                                        {i18n.tf("inbox.marketingBundle", &[("count", &bundle_cnt.to_string())])}
                                                                    </span>
                                                                    <span class="badge badge-muted text-xs">{bundle_cnt}</span>
                                                                </button>
                                                                <Show when=move || muted_bundle_open.get()>
                                                                    <div class="muted-bundle-body">
                                                                        {bundled_items.clone().into_iter().map(render_flat_email_row).collect_view()}
                                                                    </div>
                                                                </Show>
                                                            </div>
                                                        }
                                                    })}
                                                </>
                                            }.into_any()
                                        } else {
                                            list.into_iter().map(render_flat_email_row).collect_view().into_any()
                                        }
                                    }
                                    ListMode::Threaded => {
                                        let list = threads.get();
                                        if list.is_empty() {
                                            if has_fetch_error {
                                                return view! { <span /> }.into_any();
                                            }
                                            return view! {
                                                <div class="p-6 text-center text-secondary">
                                                    <div class="font-semibold mb-1">{tr!(i18n, "inbox.noThreads")}</div>
                                                    <div class="text-xs text-muted">{tr!(i18n, "inbox.noThreadsDescription")}</div>
                                                </div>
                                            }.into_any();
                                        }

                                        if is_priority_tab {
                                            let mut primary = Vec::new();
                                            let mut bundled = Vec::new();
                                            for th in list {
                                                if th.latest_classification == Some(Classification::Spam) {
                                                    continue;
                                                }
                                                if is_bundled_noise_class(th.latest_classification) {
                                                    bundled.push(th);
                                                } else {
                                                    primary.push(th);
                                                }
                                            }
                                            let bundle_cnt = bundled.len();
                                            view! {
                                                <>
                                                    {if primary.is_empty() && bundle_cnt > 0 {
                                                        view! {
                                                            <div class="p-4 text-center text-xs text-muted">
                                                                {tr!(i18n, "inbox.priorityCleanHint")}
                                                            </div>
                                                        }.into_any()
                                                    } else {
                                                        primary.into_iter().map(render_thread_row).collect_view().into_any()
                                                    }}

                                                    {(bundle_cnt > 0).then(|| {
                                                        let bundled_threads = bundled;
                                                        view! {
                                                            <div class="muted-bundle-strip">
                                                                <button
                                                                    type="button"
                                                                    class="muted-bundle-header"
                                                                    on:click=move |_| muted_bundle_open.update(|v| *v = !*v)
                                                                >
                                                                    <span class="flex items-center gap-2">
                                                                        <Icon
                                                                            kind=if muted_bundle_open.get() { IconKind::ChevronDown } else { IconKind::ChevronRight }
                                                                            size=14
                                                                        />
                                                                        {i18n.tf("inbox.marketingBundle", &[("count", &bundle_cnt.to_string())])}
                                                                    </span>
                                                                    <span class="badge badge-muted text-xs">{bundle_cnt}</span>
                                                                </button>
                                                                <Show when=move || muted_bundle_open.get()>
                                                                    <div class="muted-bundle-body">
                                                                        {bundled_threads.clone().into_iter().map(render_thread_row).collect_view()}
                                                                    </div>
                                                                </Show>
                                                            </div>
                                                        }
                                                    })}
                                                </>
                                            }.into_any()
                                        } else {
                                            list.into_iter().map(render_thread_row).collect_view().into_any()
                                        }
                                    }
                                }
                            }}
                        </div>

                        // Pagination Footer
                        <div class="inbox-pagination">
                            <div class="flex items-center gap-1" title=move || i18n.t("inbox.perPageLabel")>
                                <CustomSelect
                                    compact=true
                                    inline_auto=true
                                    options=Signal::derive(move || {
                                        PAGE_LIMIT_OPTIONS
                                            .iter()
                                            .map(|n| {
                                                let s = n.to_string();
                                                SelectOption::new(
                                                    s.clone(),
                                                    i18n.tf("inbox.perPageOption", &[("count", &s)]),
                                                )
                                            })
                                            .collect::<Vec<_>>()
                                    })
                                    value=Signal::derive(move || page_limit.get().to_string())
                                    on_change=Callback::new(move |val: String| {
                                        if let Ok(parsed) = val.parse::<usize>() {
                                            if PAGE_LIMIT_OPTIONS.contains(&parsed) {
                                                page_limit.set(parsed);
                                                current_page.set(0);
                                                if let Some(ls) = web_sys::window()
                                                    .and_then(|w| w.local_storage().ok().flatten())
                                                {
                                                    let _ = ls.set_item(
                                                        PAGE_LIMIT_STORAGE_KEY,
                                                        &parsed.to_string(),
                                                    );
                                                }
                                                scroll_inbox_list_to_top();
                                            }
                                        }
                                    })
                                />
                            </div>
                            <div class="flex items-center gap-1">
                                <button
                                    type="button"
                                    class="btn btn-ghost text-xs"
                                    disabled=move || { current_page.get() == 0 }
                                    on:click=move |_| {
                                        current_page.update(|p| *p = p.saturating_sub(1));
                                        scroll_inbox_list_to_top();
                                    }
                                >
                                    {tr!(i18n, "inbox.prev")}
                                </button>
                                <span class="text-xs text-muted">
                                    {move || {
                                        let limit = page_limit.get().max(1);
                                        let pages = (total_items.get().max(1) as usize).div_ceil(limit);
                                        format!("{} {} {} {}", i18n.t("inbox.page"), current_page.get() + 1, i18n.t("inbox.of"), pages.max(1))
                                    }}
                                </span>
                                <button
                                    type="button"
                                    class="btn btn-ghost text-xs"
                                    disabled=move || {
                                        let limit = page_limit.get().max(1);
                                        ((current_page.get() + 1) * limit) as i64 >= total_items.get()
                                    }
                                    on:click=move |_| {
                                        current_page.update(|p| *p += 1);
                                        scroll_inbox_list_to_top();
                                    }
                                >
                                    {tr!(i18n, "common.next")}
                                </button>
                            </div>
                        </div>
                    </div>
                </Show>

                <Show when=move || view_mode.get() == ViewMode::Split>
                    <div
                        class="resize-divider"
                        on:mousedown=move |ev: web_sys::MouseEvent| {
                            ev.prevent_default();
                            drag_start_x.set(ev.client_x() as f64);
                            drag_start_w.set(split_width.get_untracked());
                            dragging.set(true);
                        }
                    />
                </Show>

                <Show when=move || view_mode.get() == ViewMode::Split || selected_email_id.get().is_some()>
                    <div
                        class="inbox-detail-pane"
                        tabindex="-1"
                        style=move || {
                            if view_mode.get() == ViewMode::Split {
                                format!("width: {}px;", split_width.get())
                            } else {
                                "flex: 1; width: 100%;".to_string()
                            }
                        }
                    >
                        <Show when=move || view_mode.get() == ViewMode::Page && selected_email_id.get().is_some()>
                            <div class="mb-2">
                                <button
                                    type="button"
                                    class="btn btn-ghost text-xs"
                                    on:click=move |_| {
                                        selected_email_id.set(None);
                                        selected_thread_id.set(None);
                                    }
                                >
                                    {tr!(i18n, "common.back")}
                                </button>
                            </div>
                        </Show>
                        <EmailViewer
                            selected_email_id=selected_email_id
                            on_mutated=trigger_reload
                            on_open_compose=Callback::new(move |p| compose_launch.set(Some(p)))
                        />
                    </div>
                </Show>
            </div>

            <ComposeDrawer launch=compose_launch />

            // Keyboard Shortcuts Modal
            <Show when=move || shortcuts_open.get()>
                <div class="modal-backdrop-resp" on:click=move |_| shortcuts_open.set(false)>
                    <div
                        class="modal-panel-resp glass-panel"
                        role="dialog"
                        aria-modal="true"
                        style="max-width: 440px; width: 92vw;"
                        on:click=move |ev| ev.stop_propagation()
                    >
                        <div class="modal-header-resp">
                            <h3 class="m-0">{tr!(i18n, "inbox.shortcutsTitle")}</h3>
                            <button
                                type="button"
                                class="btn btn-ghost"
                                aria-label=move || i18n.t("common.close")
                                on:click=move |_| shortcuts_open.set(false)
                            >
                                <Icon kind=IconKind::X size=18 />
                            </button>
                        </div>
                        <div class="modal-body-resp flex-col gap-2 text-sm">
                            <div class="flex justify-between"><code>"Ctrl + K"</code><span>{tr!(i18n, "cmdPalette.triggerLabel")}</span></div>
                            <div class="flex justify-between"><code>"j / ↓"</code><span>{tr!(i18n, "inbox.shortcutNext")}</span></div>
                            <div class="flex justify-between"><code>"k / ↑"</code><span>{tr!(i18n, "inbox.shortcutPrev")}</span></div>
                            <div class="flex justify-between"><code>"c"</code><span>{tr!(i18n, "inbox.compose")}</span></div>
                            <div class="flex justify-between"><code>"/"</code><span>{tr!(i18n, "inbox.searchAction")}</span></div>
                            <div class="flex justify-between"><code>"?"</code><span>{tr!(i18n, "inbox.shortcutsTitle")}</span></div>
                            <div class="flex justify-between"><code>"Esc"</code><span>{tr!(i18n, "common.close")}</span></div>
                        </div>
                    </div>
                </div>
            </Show>
        </div>
    }
}
