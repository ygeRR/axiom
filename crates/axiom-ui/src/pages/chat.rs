use crate::api::{
    api_download_blob_auto, api_get, copy_text_to_clipboard, format_tr_datetime,
};
use crate::components::chat_markdown::{
    render_chat_markdown, split_inline_think_blocks, PhaseIndicator, ThinkAccordion, ToolCallBubble,
};
use crate::components::compose_drawer::ComposeDrawer;
use crate::components::email_viewer::{ComposeLaunchPayload, EmailViewer};
use crate::components::select::{CustomSelect, SelectOption};
use crate::context::{read_ui_pref, use_auth, use_chat, write_ui_pref};
use crate::i18n::use_i18n;
use crate::icons::{Icon, IconKind};
use axiom_shared::projects::{ProjectStatus, ProjectSummaryDto};
use axiom_shared::{
    ChatCitationDto, ChatMessageDto, ChatSearchResultDto, ChatSessionDto, EmailAccountDto,
};
use chrono::{DateTime, Duration as ChronoDuration, FixedOffset, Utc};
use leptos::prelude::*;
use leptos_router::components::A;
use leptos_router::hooks::use_query_map;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;
use web_sys::{HtmlTextAreaElement, KeyboardEvent};

#[derive(Clone, Copy, PartialEq, Eq)]
enum TemporalBucket {
    Pinned,
    Today,
    Yesterday,
    Last7Days,
    Older,
}

fn classify_session_bucket(sess: &ChatSessionDto) -> TemporalBucket {
    if sess.is_pinned {
        return TemporalBucket::Pinned;
    }
    let tr_offset = FixedOffset::east_opt(3 * 3600).unwrap();
    let now_tr = Utc::now().with_timezone(&tr_offset).date_naive();
    let updated_tr = DateTime::parse_from_rfc3339(&sess.updated_at)
        .map(|dt| dt.with_timezone(&tr_offset).date_naive())
        .unwrap_or(now_tr);

    if updated_tr >= now_tr {
        TemporalBucket::Today
    } else if updated_tr >= now_tr - ChronoDuration::days(1) {
        TemporalBucket::Yesterday
    } else if updated_tr >= now_tr - ChronoDuration::days(7) {
        TemporalBucket::Last7Days
    } else {
        TemporalBucket::Older
    }
}

#[component]
pub fn ChatPage() -> impl IntoView {
    let i18n = use_i18n();
    let auth = use_auth();
    let chat = use_chat();
    let query_map = use_query_map();

    let accounts = RwSignal::new(Vec::<EmailAccountDto>::new());
    let projects = RwSignal::new(Vec::<ProjectSummaryDto>::new());
    let projects_loaded = RwSignal::new(false);
    let handled_project_query = RwSignal::new(Option::<String>::None);
    let search_query = RwSignal::new(String::new());
    let server_search_results = RwSignal::new(Vec::<ChatSearchResultDto>::new());
    let sidebar_open = RwSignal::new(
        read_ui_pref("axiom_chat_sidebar_open").as_deref() != Some("false"),
    );
    Effect::new(move |_| {
        write_ui_pref(
            "axiom_chat_sidebar_open",
            if sidebar_open.get() { "true" } else { "false" },
        );
    });
    let editing_session_id = RwSignal::new(Option::<String>::None);
    let editing_session_title = RwSignal::new(String::new());
    let confirm_delete_sid = RwSignal::new(Option::<String>::None);
    let confirm_truncate_idx = RwSignal::new(Option::<usize>::None);
    let export_menu_open = RwSignal::new(false);
    let composer_text = RwSignal::new(String::new());
    let editing_msg_id = RwSignal::new(Option::<String>::None);
    let editing_msg_text = RwSignal::new(String::new());
    let split_email_id = RwSignal::new(Option::<String>::None);
    let compose_launch = RwSignal::new(Option::<ComposeLaunchPayload>::None);
    let messages_end_ref = NodeRef::<leptos::html::Div>::new();

    Effect::new(move |_| {
        chat.load_sessions();
        spawn_local(async move {
            if let Ok(accts) = api_get::<Vec<EmailAccountDto>>("/accounts").await {
                if accounts.try_get_untracked().is_some() {
                    accounts.set(accts);
                }
            }
            if let Ok(projs) = api_get::<Vec<ProjectSummaryDto>>("/projects").await {
                if projects.try_get_untracked().is_some() {
                    projects.set(projs);
                }
            }
            if projects_loaded.try_get_untracked().is_some() {
                projects_loaded.set(true);
            }
        });
    });

    // Handle /chat?project=<id> deep-link: select existing Project-scoped session or create one
    Effect::new(move |_| {
        let qm = query_map.get();
        let target_pid = qm
            .get("project")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let Some(pid) = target_pid else {
            handled_project_query.set(None);
            return;
        };

        if !chat.sessions_loaded.get() || !projects_loaded.get() {
            return;
        }
        if handled_project_query.get_untracked().as_deref() == Some(pid.as_str()) {
            return;
        }
        handled_project_query.set(Some(pid.clone()));
        chat.new_session_account_scope.set(None);
        chat.new_session_project_scope.set(Some(pid.clone()));

        if let Some(existing) = chat
            .sessions
            .get_untracked()
            .into_iter()
            .find(|s| s.project_scope_id.as_deref() == Some(pid.as_str()))
        {
            chat.select_session(existing.id);
        } else if auth.can_write() {
            let title = projects
                .get_untracked()
                .into_iter()
                .find(|p| p.id == pid)
                .map(|p| p.name);
            chat.create_new_session_scoped(title, None, Some(pid));
        }
    });

    // Auto-select first session if none selected (unless a ?project=<id> deep-link is active)
    Effect::new(move |_| {
        let qm = query_map.get();
        let has_proj_param = qm
            .get("project")
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false);
        if has_proj_param {
            return;
        }
        let list = chat.sessions.get();
        if chat.active_session_id.get().is_none() {
            if let Some(first) = list.first() {
                chat.select_session(first.id.clone());
            }
        }
    });

    // Auto-scroll to bottom when messages update
    Effect::new(move |_| {
        let _msgs = chat.messages.get();
        if let Some(el) = messages_end_ref.get() {
            el.scroll_into_view();
        }
    });

    // Deep message search when query >= 2 chars
    Effect::new(move |_| {
        let q = search_query.get();
        let trimmed = q.trim().to_string();
        if trimmed.chars().count() < 2 {
            server_search_results.set(Vec::new());
            return;
        }
        spawn_local(async move {
            let encoded = js_sys::encode_uri_component(&trimmed);
            if let Ok(hits) = api_get::<Vec<ChatSearchResultDto>>(&format!("/chat/search?q={encoded}")).await {
                if search_query.try_get_untracked().map(|s| s.trim() == trimmed).unwrap_or(false) {
                    server_search_results.set(hits);
                }
            }
        });
    });

    // Keyboard shortcuts: Ctrl+Shift+N -> new chat, Esc -> close preview / menus
    let on_keydown_listener = StoredValue::new_local(Option::<Closure<dyn FnMut(KeyboardEvent)>>::None);
    Effect::new(move |_| {
        let can_write = auth.can_write();
        let cb = Closure::<dyn FnMut(KeyboardEvent)>::new(move |ev: KeyboardEvent| {
            if ev.ctrl_key() && ev.shift_key() && ev.key().eq_ignore_ascii_case("n") {
                if can_write {
                    ev.prevent_default();
                    chat.create_new_session(None, None);
                }
            } else if ev.key() == "Escape" {
                export_menu_open.set(false);
                confirm_delete_sid.set(None);
                confirm_truncate_idx.set(None);
                if split_email_id.get_untracked().is_some() {
                    split_email_id.set(None);
                }
            }
        });
        if let Some(win) = web_sys::window() {
            let _ = win.add_event_listener_with_callback("keydown", cb.as_ref().unchecked_ref());
        }
        on_keydown_listener.set_value(Some(cb));
    });
    on_cleanup(move || {
        on_keydown_listener.with_value(|opt| {
            if let Some(cb) = opt.as_ref() {
                if let Some(win) = web_sys::window() {
                    let _ = win.remove_event_listener_with_callback("keydown", cb.as_ref().unchecked_ref());
                }
            }
        });
    });

    let active_session = Signal::derive(move || {
        let aid = chat.active_session_id.get()?;
        chat.sessions.get().into_iter().find(|s| s.id == aid)
    });

    let trigger_export = move |sid: String, fmt: &'static str| {
        export_menu_open.set(false);
        spawn_local(async move {
            match api_download_blob_auto(&format!("/chat/{sid}/export/{fmt}"), &format!("chat.{fmt}")).await {
                Ok(fname) => chat.document_toast.set(Some(fname)),
                Err(e) => chat.error_msg.set(Some(e)),
            }
        });
    };

    let submit_composer = move || {
        let text = composer_text.get_untracked();
        if text.trim().is_empty() || chat.sending.get_untracked() || !auth.can_write() {
            return;
        }
        composer_text.set(String::new());
        chat.send_message(text);
    };

    let on_composer_keydown = move |ev: KeyboardEvent| {
        if ev.key() == "Enter" && !ev.shift_key() {
            ev.prevent_default();
            submit_composer();
        }
    };

    let open_citation = Callback::new(move |cit: ChatCitationDto| {
        split_email_id.set(Some(cit.email_id));
    });

    crate::context::bind_escape_close(
        Signal::derive(move || {
            editing_session_id.get().is_some() || editing_msg_id.get().is_some()
        }),
        Callback::new(move |_| {
            editing_session_id.set(None);
            editing_msg_id.set(None);
        }),
    );

    view! {
        <div class="chat-page-root">
            // Left Session Sidebar
            <aside class=move || if sidebar_open.get() { "chat-sidebar open" } else { "chat-sidebar collapsed" }>
                <div class="chat-sidebar-header">
                    <div class="flex items-center justify-between gap-2">
                        <div class="flex items-center gap-2">
                            <Icon kind=IconKind::Bot size=18 style="color: var(--accent-primary);" />
                            <h2 class="m-0 text-base font-semibold">{tr!(i18n, "chat.conversations")}</h2>
                        </div>
                        <Show when=move || auth.can_write()>
                            <button
                                type="button"
                                class="btn btn-primary btn-xs"
                                on:click=move |_| chat.create_new_session(None, None)
                                title=move || i18n.t("chat.newConversation")
                            >
                                {tr!(i18n, "chat.newConversation")}
                            </button>
                        </Show>
                    </div>

                    <div class="chat-search-box">
                        <Icon kind=IconKind::Search size=14 style="color: var(--text-muted);" />
                        <input
                            type="text"
                            class="chat-search-input"
                            placeholder=move || i18n.t("chat.searchPlaceholder")
                            prop:value=move || search_query.get()
                            on:input=move |ev| search_query.set(event_target_value(&ev))
                        />
                        <Show when=move || !search_query.get().is_empty()>
                            <button
                                type="button"
                                class="btn btn-ghost btn-xs"
                                on:click=move |_| search_query.set(String::new())
                            >
                                <Icon kind=IconKind::X size=12 />
                            </button>
                        </Show>
                    </div>

                    <div class="chat-scope-picker">
                        <label class="text-xs text-muted">{tr!(i18n, "chat.scopeLabel")}</label>
                        <CustomSelect
                            compact=true
                            icon=IconKind::Filter
                            options=Signal::derive(move || {
                                let mut opts = vec![SelectOption::new("", i18n.t("chat.scopeAllMail"))];
                                let acct_badge = i18n.t("chat.scopeBadgeAccount");
                                for a in accounts.get() {
                                    opts.push(SelectOption::with_badge(
                                        format!("acct:{}", a.id),
                                        format!("{} ({})", a.display_name, a.email_address),
                                        acct_badge.clone(),
                                    ));
                                }
                                let proj_badge = i18n.t("chat.scopeBadgeProject");
                                for p in projects
                                    .get()
                                    .into_iter()
                                    .filter(|p| p.status != ProjectStatus::Archived)
                                {
                                    opts.push(SelectOption::with_badge(
                                        format!("proj:{}", p.id),
                                        p.name,
                                        proj_badge.clone(),
                                    ));
                                }
                                opts
                            })
                            value=Signal::derive(move || {
                                if let Some(sess) = active_session.get() {
                                    if let Some(pid) = sess.project_scope_id {
                                        return format!("proj:{pid}");
                                    }
                                    if let Some(aid) = sess.account_scope_id {
                                        return format!("acct:{aid}");
                                    }
                                    return String::new();
                                }
                                if let Some(pid) = chat.new_session_project_scope.get() {
                                    return format!("proj:{pid}");
                                }
                                if let Some(aid) = chat.new_session_account_scope.get() {
                                    return format!("acct:{aid}");
                                }
                                String::new()
                            })
                            on_change=Callback::new(move |val: String| {
                                let (next_acct, next_proj) = if let Some(pid) = val.strip_prefix("proj:") {
                                    (None, Some(pid.to_string()))
                                } else if let Some(aid) = val.strip_prefix("acct:") {
                                    (Some(aid.to_string()), None)
                                } else {
                                    (None, None)
                                };
                                chat.new_session_account_scope.set(next_acct.clone());
                                chat.new_session_project_scope.set(next_proj.clone());
                                if let Some(sid) = chat.active_session_id.get_untracked() {
                                    if auth.can_write() {
                                        chat.update_session_scopes(sid, next_acct, next_proj);
                                    }
                                }
                            })
                        />
                    </div>
                </div>

                <div class="chat-sidebar-list">
                    {move || {
                        let q = search_query.get().trim().to_ascii_lowercase();
                        let sessions = chat.sessions.get();

                        if !q.is_empty() {
                            let server_hits = server_search_results.get();
                            let local_hits: Vec<ChatSessionDto> = sessions
                                .into_iter()
                                .filter(|s| s.title.to_ascii_lowercase().contains(&q))
                                .collect();
                            if local_hits.is_empty() && server_hits.is_empty() {
                                return view! {
                                    <div class="p-4 text-xs text-muted text-center">
                                        {tr!(i18n, "chat.noSearchMatches")}
                                    </div>
                                }.into_any();
                            }
                            return view! {
                                <div class="flex flex-col gap-1">
                                    {local_hits.into_iter().map(|s| {
                                        render_session_row(
                                            s,
                                            chat,
                                            projects,
                                            auth.can_write(),
                                            editing_session_id,
                                            editing_session_title,
                                            confirm_delete_sid,
                                            i18n,
                                        )
                                    }).collect_view()}
                                    {server_hits.into_iter().map(|hit| {
                                        let sid = hit.session_id.clone();
                                        let preview = hit.matches.first().map(|m| m.preview.clone()).unwrap_or_default();
                                        view! {
                                            <button
                                                type="button"
                                                class="chat-session-item"
                                                on:click=move |_| chat.select_session(sid.clone())
                                            >
                                                <div class="chat-session-title">{hit.title}</div>
                                                <div class="chat-session-preview">{preview}</div>
                                            </button>
                                        }
                                    }).collect_view()}
                                </div>
                            }.into_any();
                        }

                        if sessions.is_empty() {
                            return view! {
                                <div class="p-4 text-xs text-muted text-center">
                                    {tr!(i18n, "chat.noConversations")}
                                </div>
                            }.into_any();
                        }

                        let buckets = [
                            (TemporalBucket::Pinned, "chat.groupPinned"),
                            (TemporalBucket::Today, "chat.groupToday"),
                            (TemporalBucket::Yesterday, "chat.groupYesterday"),
                            (TemporalBucket::Last7Days, "chat.groupLast7Days"),
                            (TemporalBucket::Older, "chat.groupOlder"),
                        ];
                        buckets.into_iter().map(|(bucket, key)| {
                            let group_items: Vec<ChatSessionDto> = sessions
                                .iter()
                                .filter(|s| classify_session_bucket(s) == bucket)
                                .cloned()
                                .collect();
                            if group_items.is_empty() {
                                view! { <span></span> }.into_any()
                            } else {
                                view! {
                                    <div class="chat-temporal-group">
                                        <div class="chat-temporal-label">{tr!(i18n, key)}</div>
                                        {group_items.into_iter().map(|s| {
                                            render_session_row(
                                                s,
                                                chat,
                                                projects,
                                                auth.can_write(),
                                                editing_session_id,
                                                editing_session_title,
                                                confirm_delete_sid,
                                                i18n,
                                            )
                                        }).collect_view()}
                                    </div>
                                }.into_any()
                            }
                        }).collect_view().into_any()
                    }}
                </div>
            </aside>

            // Center Thread Column
            <section class="chat-thread-col">
                <header class="chat-thread-header">
                    <div class="flex items-center gap-2 min-w-0">
                        <button
                            type="button"
                            class="btn btn-ghost btn-xs"
                            on:click=move |_| sidebar_open.update(|v| *v = !*v)
                            title=move || i18n.t("chat.conversations")
                        >
                            <Icon kind=IconKind::Menu size=16 />
                        </button>
                        <h3 class="m-0 text-base font-semibold truncate">
                            {move || active_session.get().map(|s| s.title).unwrap_or_else(|| i18n.t("chat.newConversation"))}
                        </h3>
                        {move || {
                            let scope_id = active_session.get().and_then(|s| s.account_scope_id)?;
                            let acct_label = accounts
                                .get()
                                .into_iter()
                                .find(|a| a.id == scope_id)
                                .map(|a| a.email_address)
                                .unwrap_or(scope_id);
                            Some(view! {
                                <span class="badge badge-info text-xs">{acct_label}</span>
                            })
                        }}
                        {move || {
                            let proj_id = active_session.get().and_then(|s| s.project_scope_id)?;
                            let proj_name = projects
                                .get()
                                .into_iter()
                                .find(|p| p.id == proj_id)
                                .map(|p| p.name)
                                .unwrap_or_else(|| i18n.t("chat.scopeBadgeProject"));
                            Some(view! {
                                <A
                                    href=format!("/projects/{proj_id}")
                                    attr:class="badge badge-accent text-xs flex items-center gap-1"
                                    attr:style="text-decoration: none;"
                                >
                                    <span>{proj_name}</span>
                                </A>
                            })
                        }}
                    </div>

                    <div class="flex items-center gap-2" style="position: relative;">
                        <Show when=move || active_session.get().is_some()>
                            <button
                                type="button"
                                class="btn btn-ghost btn-xs"
                                on:click=move |_| export_menu_open.update(|v| *v = !*v)
                            >
                                {tr!(i18n, "chat.export")}
                            </button>
                        </Show>
                        <Show when=move || export_menu_open.get()>
                            <div class="chat-export-dropdown">
                                {move || {
                                    let Some(sid) = chat.active_session_id.get() else {
                                        return view! { <span></span> }.into_any();
                                    };
                                    let items = [
                                        ("pdf", "chat.exportPdf"),
                                        ("docx", "chat.exportDocx"),
                                        ("md", "chat.exportMd"),
                                        ("html", "chat.exportHtml"),
                                        ("json", "chat.exportJson"),
                                    ];
                                    items.into_iter().map(|(fmt, key)| {
                                        let sid_c = sid.clone();
                                        view! {
                                            <button
                                                type="button"
                                                class="chat-export-option"
                                                on:click=move |_| trigger_export(sid_c.clone(), fmt)
                                            >
                                                {tr!(i18n, key)}
                                            </button>
                                        }
                                    }).collect_view().into_any()
                                }}
                            </div>
                        </Show>
                    </div>
                </header>

                <Show when=move || chat.error_msg.get().is_some()>
                    <div class="alert alert-error mx-4 mt-2 flex items-center justify-between">
                        <span class="text-xs">{move || chat.error_msg.get().unwrap_or_default()}</span>
                        <button type="button" class="btn btn-ghost btn-xs" on:click=move |_| chat.error_msg.set(None)>
                            <Icon kind=IconKind::X size=12 />
                        </button>
                    </div>
                </Show>

                <Show when=move || chat.document_toast.get().is_some()>
                    <div class="alert alert-success mx-4 mt-2 flex items-center justify-between">
                        <span class="text-xs">
                            {move || i18n.tf("chat.documentReady", &[("title", &chat.document_toast.get().unwrap_or_default())])}
                        </span>
                        <button type="button" class="btn btn-ghost btn-xs" on:click=move |_| chat.document_toast.set(None)>
                            <Icon kind=IconKind::X size=12 />
                        </button>
                    </div>
                </Show>

                <div class="chat-messages-scroll">
                    {move || {
                        let msgs = chat.messages.get();
                        if msgs.is_empty() {
                            return view! {
                                <div class="chat-empty-state">
                                    <Icon kind=IconKind::Bot size=40 style="color: var(--accent-primary); opacity: 0.7;" />
                                    <h3 class="mt-3 mb-1">{tr!(i18n, "chat.noMessages")}</h3>
                                    <p class="text-sm text-muted">{tr!(i18n, "chat.floatingSubtitle")}</p>
                                </div>
                            }.into_any();
                        }

                        msgs.into_iter().enumerate().map(|(idx, msg)| {
                            render_message_bubble(
                                idx,
                                msg,
                                chat,
                                auth.can_write(),
                                editing_msg_id,
                                editing_msg_text,
                                confirm_truncate_idx,
                                open_citation,
                                i18n,
                            )
                        }).collect_view().into_any()
                    }}
                    <div node_ref=messages_end_ref></div>
                </div>

                // Composer + Quick Action Chips
                <footer class="chat-composer-wrap">
                    <Show when=move || !chat.sending.get() && auth.can_write()>
                        <div class="chat-quick-chips">
                            {[
                                "chat.chipSummarizeUnread",
                                "chat.chipUrgentTasks",
                                "chat.chipInvoices",
                                "chat.chipDecline",
                            ].into_iter().map(|key| {
                                view! {
                                    <button
                                        type="button"
                                        class="chat-chip-btn"
                                        on:click=move |_| chat.send_message(i18n.t(key))
                                    >
                                        <span>{tr!(i18n, key)}</span>
                                    </button>
                                }
                            }).collect_view()}
                        </div>
                    </Show>

                    <div class="chat-composer-box">
                        <textarea
                            class="chat-composer-textarea"
                            rows=2
                            placeholder=move || i18n.t("chat.placeholder")
                            prop:value=move || composer_text.get()
                            disabled=move || !auth.can_write()
                            on:input=move |ev| {
                                let val = event_target_value(&ev);
                                composer_text.set(val);
                                if let Some(t) = ev.target().and_then(|t| t.dyn_into::<HtmlTextAreaElement>().ok()) {
                                    let _ = web_sys::HtmlElement::style(&t).set_property("height", "auto");
                                    let h = (t.scroll_height()).clamp(44, 180);
                                    let _ = web_sys::HtmlElement::style(&t).set_property("height", &format!("{h}px"));
                                }
                            }
                            on:keydown=on_composer_keydown
                        />
                        {move || if chat.sending.get() {
                            let mid = chat.streaming_msg_id.get().unwrap_or_default();
                            view! {
                                <button
                                    type="button"
                                    class="btn btn-danger"
                                    on:click=move |_| {
                                        if !mid.is_empty() {
                                            chat.stop_generation(mid.clone());
                                        }
                                    }
                                >
                                    {tr!(i18n, "chat.stop")}
                                </button>
                            }.into_any()
                        } else {
                            view! {
                                <button
                                    type="button"
                                    class="btn btn-primary"
                                    disabled=move || composer_text.get().trim().is_empty() || !auth.can_write()
                                    on:click=move |_| submit_composer()
                                >
                                    {tr!(i18n, "chat.send")}
                                </button>
                            }.into_any()
                        }}
                    </div>
                </footer>
            </section>

            // Right Citation Preview Split-Pane
            <Show when=move || split_email_id.get().is_some()>
                <aside class="chat-citation-pane">
                    <div class="chat-citation-pane-header">
                        <div class="flex items-center gap-2">
                            <Icon kind=IconKind::Mail size=15 style="color: var(--accent-primary);" />
                            <span class="font-semibold text-sm">{tr!(i18n, "chat.sourcePreview")}</span>
                        </div>
                        <div class="flex items-center gap-1">
                            <button
                                type="button"
                                class="btn btn-ghost btn-xs"
                                on:click=move |_| {
                                    split_email_id.set(None);
                                }
                            >
                                <Icon kind=IconKind::X size=15 />
                            </button>
                        </div>
                    </div>
                    <div class="chat-citation-pane-body">
                        <EmailViewer
                            selected_email_id=split_email_id
                            on_mutated=Callback::new(|_| {})
                            on_open_compose=Callback::new(move |payload| compose_launch.set(Some(payload)))
                        />
                    </div>
                </aside>
            </Show>

            // Rename Conversation Modal
            <Show when=move || editing_session_id.get().is_some()>
                <div class="modal-backdrop-resp" on:click=move |_| editing_session_id.set(None)>
                    <div class="modal-panel-resp glass-panel" role="dialog" aria-modal="true" style="width: 440px; max-width: 95vw;" on:click=move |ev| ev.stop_propagation()>
                        <div class="modal-header-resp">
                            <h3 class="m-0">{tr!(i18n, "chat.rename")}</h3>
                            <button type="button" class="btn btn-ghost btn-sm" aria-label=move || i18n.t("common.close") on:click=move |_| editing_session_id.set(None)>
                                <Icon kind=IconKind::X size=16 />
                            </button>
                        </div>
                        <div class="modal-body-resp flex-col gap-3" style="padding: 1.25rem;">
                            <input
                                type="text"
                                class="form-input"
                                prop:value=move || editing_session_title.get()
                                on:input=move |ev| editing_session_title.set(event_target_value(&ev))
                                on:keydown=move |ev: KeyboardEvent| {
                                    if ev.key() == "Enter" {
                                        if let Some(sid) = editing_session_id.get_untracked() {
                                            chat.rename_session(sid, editing_session_title.get_untracked());
                                            editing_session_id.set(None);
                                        }
                                    } else if ev.key() == "Escape" {
                                        editing_session_id.set(None);
                                    }
                                }
                            />
                            <div class="flex items-center justify-end gap-2 pt-2">
                                <button type="button" class="btn btn-ghost btn-sm rounded-full" on:click=move |_| editing_session_id.set(None)>
                                    {tr!(i18n, "common.cancel")}
                                </button>
                                <button
                                    type="button"
                                    class="btn btn-primary btn-sm rounded-full"
                                    on:click=move |_| {
                                        if let Some(sid) = editing_session_id.get_untracked() {
                                            chat.rename_session(sid, editing_session_title.get_untracked());
                                            editing_session_id.set(None);
                                        }
                                    }
                                >
                                    {tr!(i18n, "common.save")}
                                </button>
                            </div>
                        </div>
                    </div>
                </div>
            </Show>

            // Edit Message Modal
            <Show when=move || editing_msg_id.get().is_some()>
                <div class="modal-backdrop-resp" on:click=move |_| editing_msg_id.set(None)>
                    <div class="modal-panel-resp glass-panel" role="dialog" aria-modal="true" style="width: 520px; max-width: 95vw;" on:click=move |ev| ev.stop_propagation()>
                        <div class="modal-header-resp">
                            <h3 class="m-0">{tr!(i18n, "chat.editMessage")}</h3>
                            <button type="button" class="btn btn-ghost btn-sm" aria-label=move || i18n.t("common.close") on:click=move |_| editing_msg_id.set(None)>
                                <Icon kind=IconKind::X size=16 />
                            </button>
                        </div>
                        <div class="modal-body-resp flex-col gap-3" style="padding: 1.25rem;">
                            <textarea
                                class="form-input text-sm"
                                rows="5"
                                prop:value=move || editing_msg_text.get()
                                on:input=move |ev| editing_msg_text.set(event_target_value(&ev))
                            />
                            <div class="flex items-center justify-end gap-2 pt-2">
                                <button type="button" class="btn btn-ghost btn-sm rounded-full" on:click=move |_| editing_msg_id.set(None)>
                                    {tr!(i18n, "common.cancel")}
                                </button>
                                <button
                                    type="button"
                                    class="btn btn-primary btn-sm rounded-full"
                                    on:click=move |_| {
                                        if let Some(mid) = editing_msg_id.get_untracked() {
                                            chat.edit_message(mid, editing_msg_text.get_untracked());
                                            editing_msg_id.set(None);
                                        }
                                    }
                                >
                                    {tr!(i18n, "common.save")}
                                </button>
                            </div>
                        </div>
                    </div>
                </div>
            </Show>

            <ComposeDrawer launch=compose_launch />
        </div>
    }
}

#[allow(clippy::too_many_arguments)]
fn render_session_row(
    s: ChatSessionDto,
    chat: crate::chat_ctx::ChatContext,
    projects: RwSignal<Vec<ProjectSummaryDto>>,
    can_write: bool,
    editing_session_id: RwSignal<Option<String>>,
    editing_session_title: RwSignal<String>,
    confirm_delete_sid: RwSignal<Option<String>>,
    i18n: crate::i18n::I18nContext,
) -> AnyView {
    let sid = s.id.clone();
    let sid_sel = sid.clone();
    let sid_edit = sid.clone();
    let sid_pin = sid.clone();
    let sid_del = sid.clone();
    let title_orig = s.title.clone();
    let title_for_edit = s.title.clone();
    let is_pinned = s.is_pinned;
    let project_scope_id = StoredValue::new(s.project_scope_id.clone());
    let preview = s
        .last_message
        .as_ref()
        .map(|m| m.preview.clone())
        .unwrap_or_else(|| i18n.t("chat.emptyPreview"));

    view! {
        <div class=move || {
            let active = chat.active_session_id.get().as_deref() == Some(sid.as_str());
            if active { "chat-session-row active" } else { "chat-session-row" }
        }>
            {move || if confirm_delete_sid.get().as_deref() == Some(sid_del.as_str()) {
                let s_yes = sid_del.clone();
                view! {
                    <div class="flex flex-col gap-1 p-2 text-xs">
                        <span>{tr!(i18n, "chat.confirmDelete")}</span>
                        <div class="flex items-center gap-2">
                            <button
                                type="button"
                                class="btn btn-danger btn-xs"
                                on:click=move |_| {
                                    chat.delete_session(s_yes.clone());
                                    confirm_delete_sid.set(None);
                                }
                            >
                                {tr!(i18n, "common.delete")}
                            </button>
                            <button
                                type="button"
                                class="btn btn-ghost btn-xs"
                                on:click=move |_| confirm_delete_sid.set(None)
                            >
                                {tr!(i18n, "common.cancel")}
                            </button>
                        </div>
                    </div>
                }.into_any()
            } else {
                let s_click = sid_sel.clone();
                let s_ren = sid_edit.clone();
                let s_p = sid_pin.clone();
                let s_d = sid_del.clone();
                let t_ed = title_for_edit.clone();
                view! {
                    <div class="chat-session-main">
                        <button
                            type="button"
                            class="chat-session-btn"
                            on:click=move |_| chat.select_session(s_click.clone())
                        >
                            <div class="chat-session-title">
                                {if is_pinned {
                                    view! { <Icon kind=IconKind::Pin size=12 style="color: var(--accent-primary); flex-shrink: 0;" /> }.into_any()
                                } else {
                                    view! { <span></span> }.into_any()
                                }}
                                <span class="truncate">{title_orig.clone()}</span>
                            </div>
                            {move || {
                                let pid = project_scope_id.get_value()?;
                                let pname = projects
                                    .get()
                                    .into_iter()
                                    .find(|p| p.id == pid)
                                    .map(|p| p.name)
                                    .unwrap_or_else(|| i18n.t("chat.scopeBadgeProject"));
                                Some(view! {
                                    <div class="mt-0.5">
                                        <span class="badge badge-accent inline-flex items-center gap-1" style="font-size: 0.65rem; max-width: 100%;">
                                            <Icon kind=IconKind::Folder size=10 />
                                            <span class="truncate">{pname}</span>
                                        </span>
                                    </div>
                                })
                            }}
                            <div class="chat-session-preview">{preview.clone()}</div>
                        </button>
                        {if can_write {
                            view! {
                                <div class="chat-session-actions">
                                    <button
                                        type="button"
                                        class="btn btn-ghost btn-xs"
                                        title=move || if is_pinned { i18n.t("chat.unpin") } else { i18n.t("chat.pin") }
                                        on:click=move |_| chat.toggle_pin_session(s_p.clone(), !is_pinned)
                                    >
                                        <Icon kind=IconKind::Pin size=12 />
                                    </button>
                                    <button
                                        type="button"
                                        class="btn btn-ghost btn-xs"
                                        title=move || i18n.t("chat.rename")
                                        on:click=move |_| {
                                            editing_session_title.set(t_ed.clone());
                                            editing_session_id.set(Some(s_ren.clone()));
                                        }
                                    >
                                        <Icon kind=IconKind::Edit size=12 />
                                    </button>
                                    <button
                                        type="button"
                                        class="btn btn-ghost btn-xs"
                                        title=move || i18n.t("common.delete")
                                        on:click=move |_| confirm_delete_sid.set(Some(s_d.clone()))
                                    >
                                        <Icon kind=IconKind::Trash size=12 />
                                    </button>
                                </div>
                            }.into_any()
                        } else {
                            view! { <span></span> }.into_any()
                        }}
                    </div>
                }.into_any()
            }}
        </div>
    }
    .into_any()
}

#[allow(clippy::too_many_arguments)]
fn render_message_bubble(
    idx: usize,
    msg: ChatMessageDto,
    chat: crate::chat_ctx::ChatContext,
    can_write: bool,
    editing_msg_id: RwSignal<Option<String>>,
    editing_msg_text: RwSignal<String>,
    confirm_truncate_idx: RwSignal<Option<usize>>,
    on_open_citation: Callback<ChatCitationDto>,
    i18n: crate::i18n::I18nContext,
) -> AnyView {
    let is_user = msg.role == "user";
    let is_generating = msg.status == "generating";
    let mid = msg.id.clone();
    let mid_regen = mid.clone();
    let mid_pin = mid.clone();
    let mid_del = mid.clone();
    let mid_branch = mid.clone();
    let mid_stop = mid.clone();
    let content_for_copy = msg.content.clone();
    let content_for_edit = msg.content.clone();

    let (inline_thinks, clean_content) = split_inline_think_blocks(&msg.content);
    let mut combined_think = msg.thinking_content.clone().unwrap_or_default();
    for t in inline_thinks {
        if !combined_think.contains(&t) {
            if !combined_think.is_empty() {
                combined_think.push_str("\n\n");
            }
            combined_think.push_str(&t);
        }
    }

    let citations_open = RwSignal::new(false);
    let cit_count = msg.citations.len();
    let citations_list = msg.citations.clone();

    view! {
        <div class=move || {
            let base = if is_user { "chat-msg-row user" } else { "chat-msg-row assistant" };
            if msg.is_pinned { format!("{base} pinned") } else { base.to_string() }
        }>
            <div class="chat-msg-card">
                <div class="chat-msg-meta">
                    <span class="font-semibold text-xs">
                        {if is_user { "You" } else { "Axiom" }}
                    </span>
                    <span class="text-xs text-muted">{format_tr_datetime(&msg.created_at)}</span>
                    {if msg.is_pinned {
                        view! { <span class="badge badge-info text-xs">{tr!(i18n, "chat.pinned")}</span> }.into_any()
                    } else {
                        view! { <span></span> }.into_any()
                    }}
                </div>

                {if !combined_think.trim().is_empty() {
                    view! { <ThinkAccordion content=combined_think initially_open=is_generating /> }.into_any()
                } else {
                    view! { <span></span> }.into_any()
                }}

                {if !msg.tool_calls.is_empty() {
                    view! {
                        <div class="chat-tool-list">
                            {msg.tool_calls.iter().cloned().map(|tc| view! { <ToolCallBubble tc=tc /> }).collect_view()}
                        </div>
                    }.into_any()
                } else {
                    view! { <span></span> }.into_any()
                }}

                {if is_generating && clean_content.trim().is_empty() {
                    view! { <PhaseIndicator phase=chat.phase /> }.into_any()
                } else {
                    view! { <span></span> }.into_any()
                }}

                {if is_user {
                    view! { <div class="chat-user-text">{clean_content.clone()}</div> }.into_any()
                } else {
                    view! { <div class="chat-md-body">{render_chat_markdown(&clean_content)}</div> }.into_any()
                }}

                {if cit_count > 0 {
                    let stored_cits = StoredValue::new_local(citations_list);
                    view! {
                        <div class="chat-citations-box">
                            <button
                                type="button"
                                class="chat-citations-toggle"
                                on:click=move |_| citations_open.update(|v| *v = !*v)
                            >
                                <span>{move || i18n.tf("chat.sourceDocuments", &[("count", &cit_count.to_string())])}</span>
                                {move || if citations_open.get() {
                                    view! { <Icon kind=IconKind::ChevronUp size=13 /> }.into_any()
                                } else {
                                    view! { <Icon kind=IconKind::ChevronDown size=13 /> }.into_any()
                                }}
                            </button>
                            <Show when=move || citations_open.get()>
                                <div class="chat-citations-list">
                                    {stored_cits.get_value().into_iter().map(|cit| {
                                        let cit_click = cit.clone();
                                        let score_pct = format!("{:.0}%", cit.relevance_score.clamp(0.0, 100.0));
                                        view! {
                                            <button
                                                type="button"
                                                class="chat-citation-chip"
                                                on:click=move |_| on_open_citation.run(cit_click.clone())
                                            >
                                                <div class="flex items-center justify-between gap-2 w-full">
                                                    <span class="font-medium truncate">{cit.subject}</span>
                                                    <span class="badge badge-muted text-xs">{score_pct}</span>
                                                </div>
                                                <div class="text-xs text-muted truncate">{format!("{} · {}", cit.sender, cit.received_at)}</div>
                                            </button>
                                        }
                                    }).collect_view()}
                                </div>
                            </Show>
                        </div>
                    }.into_any()
                } else {
                    view! { <span></span> }.into_any()
                }}

                <div class="chat-msg-actions">
                    <button
                        type="button"
                        class="btn btn-ghost btn-xs"
                        title=move || i18n.t("chat.copyMessage")
                        on:click=move |_| copy_text_to_clipboard(&content_for_copy)
                    >
                        <Icon kind=IconKind::Copy size=12 />
                    </button>

                    {if is_generating && can_write {
                        view! {
                            <button
                                type="button"
                                class="btn btn-danger btn-xs"
                                on:click=move |_| chat.stop_generation(mid_stop.clone())
                            >
                                {tr!(i18n, "chat.stop")}
                            </button>
                        }.into_any()
                    } else if !is_generating && can_write {
                        view! {
                            <>
                                <button
                                    type="button"
                                    class="btn btn-ghost btn-xs"
                                    title=move || if msg.is_pinned { i18n.t("chat.unpin") } else { i18n.t("chat.pin") }
                                    on:click=move |_| chat.toggle_pin_message(mid_pin.clone())
                                >
                                    <Icon kind=IconKind::Pin size=12 />
                                </button>
                                {if is_user {
                                    let mid_e = mid.clone();
                                    let c_e = content_for_edit.clone();
                                    view! {
                                        <button
                                            type="button"
                                            class="btn btn-ghost btn-xs"
                                            title=move || i18n.t("chat.editMessage")
                                            on:click=move |_| {
                                                editing_msg_text.set(c_e.clone());
                                                editing_msg_id.set(Some(mid_e.clone()));
                                            }
                                        >
                                            <Icon kind=IconKind::Edit size=12 />
                                        </button>
                                    }.into_any()
                                } else {
                                    view! { <span></span> }.into_any()
                                }}
                                <button
                                    type="button"
                                    class="btn btn-ghost btn-xs"
                                    title=move || i18n.t("chat.regenerate")
                                    on:click=move |_| chat.regenerate_message(mid_regen.clone())
                                >
                                    <Icon kind=IconKind::RefreshCw size=12 />
                                </button>
                                <button
                                    type="button"
                                    class="btn btn-ghost btn-xs"
                                    title=move || i18n.t("chat.branch")
                                    on:click=move |_| chat.branch_from_message(mid_branch.clone(), i18n.t("chat.branchCreated"))
                                >
                                    <Icon kind=IconKind::GitBranch size=12 />
                                </button>
                                <button
                                    type="button"
                                    class="btn btn-ghost btn-xs"
                                    title=move || i18n.t("chat.truncateHere")
                                    on:click=move |_| confirm_truncate_idx.set(Some(idx))
                                >
                                    <Icon kind=IconKind::Scissors size=12 />
                                </button>
                                <button
                                    type="button"
                                    class="btn btn-ghost btn-xs"
                                    title=move || i18n.t("chat.deleteMessage")
                                    on:click=move |_| chat.delete_message(mid_del.clone())
                                >
                                    <Icon kind=IconKind::Trash size=12 />
                                </button>
                            </>
                        }.into_any()
                    } else {
                        view! { <span></span> }.into_any()
                    }}
                </div>

                <Show when=move || confirm_truncate_idx.get() == Some(idx)>
                    <div class="flex items-center gap-2 mt-2 text-xs">
                        <span>{tr!(i18n, "chat.confirmTruncate")}</span>
                        <button
                            type="button"
                            class="btn btn-danger btn-xs"
                            on:click=move |_| {
                                chat.truncate_from(idx);
                                confirm_truncate_idx.set(None);
                            }
                        >
                            {tr!(i18n, "common.confirm")}
                        </button>
                        <button
                            type="button"
                            class="btn btn-ghost btn-xs"
                            on:click=move |_| confirm_truncate_idx.set(None)
                        >
                            {tr!(i18n, "common.cancel")}
                        </button>
                    </div>
                </Show>
            </div>
        </div>
    }
    .into_any()
}
