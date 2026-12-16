use crate::context::use_undo_send;
use crate::i18n::use_i18n;
use crate::icons::{Icon, IconKind};
use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

#[component]
pub fn UndoSendToast() -> impl IntoView {
    let undo_ctx = use_undo_send();
    let i18n = use_i18n();
    let tick_now = RwSignal::new(js_sys::Date::now());

    // Smooth 100ms countdown tick while queued items exist
    Effect::new(move |_| {
        let has_active = undo_ctx
            .items
            .get()
            .iter()
            .any(|it| it.status == "queued_undo");
        if has_active {
            spawn_local(async move {
                loop {
                    TimeoutFuture::new(100).await;
                    let still = undo_ctx
                        .items
                        .try_get_untracked()
                        .map(|list| list.iter().any(|x| x.status == "queued_undo"))
                        .unwrap_or(false);
                    if tick_now.try_get_untracked().is_none() || !still {
                        break;
                    }
                    tick_now.set(js_sys::Date::now());
                }
            });
        }
    });

    view! {
        <Show when=move || !undo_ctx.items.get().is_empty()>
            <div class="undo-toast-stack">
                {move || {
                    let now_ms = tick_now.get();
                    undo_ctx
                        .items
                        .get()
                        .into_iter()
                        .map(|item| {
                            let pid = item.pending_id.clone();
                            let pid_dismiss = item.pending_id.clone();
                            let total_ms = (item.undo_delay_secs.max(1) as f64) * 1000.0;
                            let rem_ms = (item.send_after_ms - now_ms).max(0.0);
                            let rem_secs = (rem_ms / 1000.0).ceil().max(0.0) as u32;
                            let pct = ((rem_ms / total_ms) * 100.0).clamp(0.0, 100.0);
                            let status = item.status.clone();
                            let subject = item.subject.clone();
                            let err = item.error.clone();

                            view! {
                                <div class="undo-send-toast glass-panel">
                                    <div class="flex items-center justify-between gap-3">
                                        <div class="flex items-center gap-2" style="min-width: 0; flex: 1;">
                                            <Icon kind=IconKind::Send size=16 style="color: var(--accent-primary); flex-shrink: 0;" />
                                            <div style="min-width: 0;">
                                                <div class="text-sm font-semibold truncate">
                                                    {if status == "cancelled" {
                                                        i18n.t("undoSend.cancelled")
                                                    } else if status == "sent" {
                                                        i18n.t("undoSend.sent")
                                                    } else if status == "failed" {
                                                        i18n.t("undoSend.failed")
                                                    } else {
                                                        i18n.tf("undoSend.sendingIn", &[("seconds", &rem_secs.to_string())])
                                                    }}
                                                </div>
                                                <div class="text-xs text-secondary truncate">{subject}</div>
                                                {err.map(|e| view! { <div class="text-xs text-danger mt-1">{e}</div> })}
                                            </div>
                                        </div>

                                        <div class="flex items-center gap-1" style="flex-shrink: 0;">
                                            {if status == "queued_undo" {
                                                view! {
                                                    <button
                                                        type="button"
                                                        class="btn btn-outline-danger text-xs"
                                                        on:click=move |_| undo_ctx.cancel_send(pid.clone())
                                                    >
                                                        {tr!(i18n, "undoSend.cancel")}
                                                    </button>
                                                }.into_any()
                                            } else {
                                                view! {
                                                    <button
                                                        type="button"
                                                        class="btn btn-ghost text-xs"
                                                        on:click=move |_| undo_ctx.dismiss(&pid_dismiss)
                                                    >
                                                        <Icon kind=IconKind::X size=14 />
                                                    </button>
                                                }.into_any()
                                            }}
                                        </div>
                                    </div>
                                    {if status == "queued_undo" {
                                        view! {
                                            <div class="progress-track mt-2">
                                                <div class="progress-fill" style=move || format!("width: {pct:.1}%;") />
                                            </div>
                                        }.into_any()
                                    } else {
                                        view! { <span /> }.into_any()
                                    }}
                                </div>
                            }
                        })
                        .collect_view()
                }}
            </div>
        </Show>
    }
}
