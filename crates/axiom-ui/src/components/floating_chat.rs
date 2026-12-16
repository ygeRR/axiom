use crate::api::{api_download_blob_auto, api_get};
use crate::components::chat_markdown::{
    render_chat_markdown, split_inline_think_blocks, PhaseIndicator, ThinkAccordion, ToolCallBubble,
};
use crate::components::select::{CustomSelect, SelectOption};
use crate::context::{use_auth, use_chat, use_preferences};
use crate::i18n::use_i18n;
use crate::icons::{Icon, IconKind};
use axiom_shared::EmailAccountDto;
use leptos::prelude::*;
use leptos_router::hooks::{use_location, use_navigate};
use wasm_bindgen_futures::spawn_local;
use web_sys::KeyboardEvent;

#[component]
pub fn FloatingChatWidget() -> impl IntoView {
    let i18n = use_i18n();
    let auth = use_auth();
    let prefs = use_preferences();
    let chat = use_chat();
    let location = use_location();
    let navigate = use_navigate();

    let is_open = RwSignal::new(false);
    let input_text = RwSignal::new(String::new());
    let accounts = RwSignal::new(Vec::<EmailAccountDto>::new());

    Effect::new(move |_| {
        if is_open.get() && accounts.get_untracked().is_empty() {
            spawn_local(async move {
                if let Ok(list) = api_get::<Vec<EmailAccountDto>>("/accounts").await {
                    if accounts.try_get_untracked().is_some() {
                        accounts.set(list);
                    }
                }
            });
        }
    });

    let visible = Signal::derive(move || {
        auth.user.get().is_some()
            && prefs.enable_chat_bubble.get()
            && location.pathname.get() != "/chat"
    });

    let fab_bottom = Signal::derive(move || {
        if !prefs.disable_onboarding.get() && !prefs.show_onboarding_modal.get() {
            "4.75rem"
        } else {
            "1.25rem"
        }
    });

    let submit_msg = move || {
        let txt = input_text.get_untracked();
        if txt.trim().is_empty() || chat.sending.get_untracked() || !auth.can_write() {
            return;
        }
        input_text.set(String::new());
        chat.send_message(txt);
    };

    let nav_stored = StoredValue::new_local(navigate);

    view! {
        <Show when=move || visible.get()>
            <div class="floating-chat-anchor" style=move || format!("bottom: {};", fab_bottom.get())>
                <Show
                    when=move || is_open.get()
                    fallback=move || view! {
                        <button
                            type="button"
                            class="btn btn-primary floating-chat-fab"
                            on:click=move |_| is_open.set(true)
                            title=move || i18n.t("chat.floatingTitle")
                        >
                            <Icon kind=IconKind::Bot size=20 />
                            <span>{tr!(i18n, "chat.title")}</span>
                        </button>
                    }
                >
                    <div class="glass-panel floating-chat-drawer">
                        <div class="floating-chat-header">
                            <div class="flex items-center gap-2 min-w-0">
                                <Icon kind=IconKind::Bot size=18 style="color: var(--accent-primary);" />
                                <div class="min-w-0">
                                    <div class="font-semibold text-sm truncate">{tr!(i18n, "chat.floatingTitle")}</div>
                                    <div class="text-xs text-muted truncate">{tr!(i18n, "chat.floatingSubtitle")}</div>
                                </div>
                            </div>
                            <div class="flex items-center gap-1">
                                <Show when=move || chat.active_session_id.get().is_some()>
                                    <button
                                        type="button"
                                        class="btn btn-ghost btn-xs"
                                        title=move || i18n.t("chat.exportMd")
                                        on:click=move |_| {
                                            if let Some(sid) = chat.active_session_id.get_untracked() {
                                                spawn_local(async move {
                                                    let _ = api_download_blob_auto(&format!("/chat/{sid}/export/md"), "chat.md").await;
                                                });
                                            }
                                        }
                                    >
                                        <Icon kind=IconKind::Download size=14 />
                                    </button>
                                </Show>
                                <Show when=move || auth.can_write()>
                                    <button
                                        type="button"
                                        class="btn btn-ghost btn-xs"
                                        title=move || i18n.t("chat.newConversation")
                                        on:click=move |_| chat.create_new_session(None, None)
                                    >
                                        <Icon kind=IconKind::Plus size=14 />
                                    </button>
                                </Show>
                                <button
                                    type="button"
                                    class="btn btn-ghost btn-xs"
                                    title=move || i18n.t("chat.floatingOpenFull")
                                    on:click=move |_| {
                                        is_open.set(false);
                                        nav_stored.with_value(|nav| nav("/chat", Default::default()));
                                    }
                                >
                                    <Icon kind=IconKind::Maximize2 size=14 />
                                </button>
                                <button
                                    type="button"
                                    class="btn btn-ghost btn-xs"
                                    title=move || i18n.t("common.close")
                                    on:click=move |_| is_open.set(false)
                                >
                                    <Icon kind=IconKind::X size=15 />
                                </button>
                            </div>
                        </div>

                        <div class="floating-chat-controls">
                            <CustomSelect
                                compact=true
                                class="flex-1"
                                options=Signal::derive(move || {
                                    let mut opts = vec![SelectOption::new("", i18n.t("chat.newConversation"))];
                                    for s in chat.sessions.get() {
                                        opts.push(SelectOption::new(s.id, s.title));
                                    }
                                    opts
                                })
                                value=Signal::derive(move || chat.active_session_id.get().unwrap_or_default())
                                on_change=Callback::new(move |val: String| {
                                    if val.is_empty() {
                                        chat.create_new_session(None, None);
                                    } else {
                                        chat.select_session(val);
                                    }
                                })
                            />

                            <CustomSelect
                                compact=true
                                align_right=true
                                style="max-width: 150px;"
                                options=Signal::derive(move || {
                                    let mut opts = vec![SelectOption::new("", i18n.t("chat.accountScopeAll"))];
                                    for a in accounts.get() {
                                        opts.push(SelectOption::new(a.id, a.email_address));
                                    }
                                    opts
                                })
                                value=Signal::derive(move || {
                                    let sid = chat.active_session_id.get();
                                    chat.sessions
                                        .get()
                                        .into_iter()
                                        .find(|s| Some(s.id.clone()) == sid)
                                        .and_then(|s| s.account_scope_id)
                                        .or_else(|| chat.new_session_account_scope.get())
                                        .unwrap_or_default()
                                })
                                on_change=Callback::new(move |val: String| {
                                    let next = if val.trim().is_empty() { None } else { Some(val) };
                                    chat.new_session_account_scope.set(next.clone());
                                    if let Some(sid) = chat.active_session_id.get_untracked() {
                                        if auth.can_write() {
                                            chat.update_session_scope(sid, next);
                                        }
                                    }
                                })
                            />
                        </div>

                        <div class="floating-chat-messages">
                            {move || {
                                let msgs = chat.messages.get();
                                if msgs.is_empty() {
                                    return view! {
                                        <div class="p-4 text-center">
                                            <p class="text-xs text-muted mb-3">{tr!(i18n, "chat.noMessages")}</p>
                                            <Show when=move || auth.can_write()>
                                                <div class="flex flex-col gap-2">
                                                    {["chat.chipSummarizeUnread", "chat.chipUrgentTasks"].into_iter().map(|k| {
                                                        view! {
                                                            <button
                                                                type="button"
                                                                class="chat-chip-btn"
                                                                on:click=move |_| chat.send_message(i18n.t(k))
                                                            >
                                                                <Icon kind=IconKind::Sparkles size=12 />
                                                                <span>{tr!(i18n, k)}</span>
                                                            </button>
                                                        }
                                                    }).collect_view()}
                                                </div>
                                            </Show>
                                        </div>
                                    }.into_any();
                                }

                                msgs.into_iter().map(|m| {
                                    let is_user = m.role == "user";
                                    let is_gen = m.status == "generating";
                                    let (inline_thinks, clean_c) = split_inline_think_blocks(&m.content);
                                    let mut think_all = m.thinking_content.clone().unwrap_or_default();
                                    for t in inline_thinks {
                                        if !think_all.contains(&t) {
                                            if !think_all.is_empty() {
                                                think_all.push_str("\n\n");
                                            }
                                            think_all.push_str(&t);
                                        }
                                    }
                                    view! {
                                        <div class=if is_user { "floating-msg user" } else { "floating-msg assistant" }>
                                            {if !think_all.trim().is_empty() {
                                                view! { <ThinkAccordion content=think_all initially_open=is_gen /> }.into_any()
                                            } else {
                                                view! { <span></span> }.into_any()
                                            }}
                                            {if !m.tool_calls.is_empty() {
                                                view! {
                                                    <div class="chat-tool-list">
                                                        {m.tool_calls.iter().cloned().map(|tc| view! { <ToolCallBubble tc=tc /> }).collect_view()}
                                                    </div>
                                                }.into_any()
                                            } else {
                                                view! { <span></span> }.into_any()
                                            }}
                                            {if is_gen && clean_c.trim().is_empty() {
                                                view! { <PhaseIndicator phase=chat.phase /> }.into_any()
                                            } else {
                                                view! { <span></span> }.into_any()
                                            }}
                                            {if is_user {
                                                view! { <div class="text-sm">{clean_c}</div> }.into_any()
                                            } else {
                                                view! { <div class="chat-md-body text-sm">{render_chat_markdown(&clean_c)}</div> }.into_any()
                                            }}
                                            {if !m.citations.is_empty() {
                                                view! {
                                                    <div class="flex flex-wrap gap-1 mt-2">
                                                        {m.citations.into_iter().map(|cit| {
                                                            view! {
                                                                <button
                                                                    type="button"
                                                                    class="badge badge-info text-xs"
                                                                    style="cursor: pointer;"
                                                                    on:click=move |_| {
                                                                        is_open.set(false);
                                                                        let target = format!("/inbox?email={}", cit.email_id);
                                                                        nav_stored.with_value(|nav| nav(&target, Default::default()));
                                                                    }
                                                                >
                                                                    {cit.subject}
                                                                </button>
                                                            }
                                                        }).collect_view()}
                                                    </div>
                                                }.into_any()
                                            } else {
                                                view! { <span></span> }.into_any()
                                            }}
                                        </div>
                                    }
                                }).collect_view().into_any()
                            }}
                        </div>

                        <div class="floating-chat-footer">
                            <input
                                type="text"
                                class="form-input text-sm flex-1"
                                placeholder=move || i18n.t("chat.placeholder")
                                prop:value=move || input_text.get()
                                disabled=move || !auth.can_write()
                                on:input=move |ev| input_text.set(event_target_value(&ev))
                                on:keydown=move |ev: KeyboardEvent| {
                                    if ev.key() == "Enter" {
                                        ev.prevent_default();
                                        submit_msg();
                                    }
                                }
                            />
                            {move || if chat.sending.get() {
                                let mid = chat.streaming_msg_id.get().unwrap_or_default();
                                view! {
                                    <button
                                        type="button"
                                        class="btn btn-danger btn-xs"
                                        on:click=move |_| {
                                            if !mid.is_empty() {
                                                chat.stop_generation(mid.clone());
                                            }
                                        }
                                    >
                                        <Icon kind=IconKind::StopCircle size=15 />
                                    </button>
                                }.into_any()
                            } else {
                                view! {
                                    <button
                                        type="button"
                                        class="btn btn-primary btn-xs"
                                        disabled=move || input_text.get().trim().is_empty() || !auth.can_write()
                                        on:click=move |_| submit_msg()
                                    >
                                        <Icon kind=IconKind::Send size=15 />
                                    </button>
                                }.into_any()
                            }}
                        </div>
                    </div>
                </Show>
            </div>
        </Show>
    }
}
