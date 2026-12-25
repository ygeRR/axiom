use crate::icons::{Icon, IconKind};
use leptos::prelude::*;
use wasm_bindgen::JsCast;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectOption {
    pub value: String,
    pub label: String,
    pub badge: Option<String>,
}

impl SelectOption {
    pub fn new(value: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            value: value.into(),
            label: label.into(),
            badge: None,
        }
    }

    #[allow(dead_code)]
    pub fn with_badge(
        value: impl Into<String>,
        label: impl Into<String>,
        badge: impl Into<String>,
    ) -> Self {
        Self {
            value: value.into(),
            label: label.into(),
            badge: Some(badge.into()),
        }
    }
}

#[component]
pub fn CustomSelect(
    #[prop(into)] options: Signal<Vec<SelectOption>>,
    #[prop(into)] value: Signal<String>,
    #[prop(into)] on_change: Callback<String>,
    #[prop(optional, into)] placeholder: Signal<String>,
    #[prop(optional)] icon: Option<IconKind>,
    #[prop(optional)] compact: bool,
    #[prop(optional)] pill: bool,
    #[prop(optional)] inline_auto: bool,
    #[prop(optional)] align_right: bool,
    #[prop(optional, into)] disabled: Signal<bool>,
    #[prop(optional, into)] style: String,
    #[prop(optional, into)] class: String,
) -> impl IntoView {
    let is_open = RwSignal::new(false);
    let search_q = RwSignal::new(String::new());
    let popover_style = RwSignal::new(String::new());
    let scroll_max_h = RwSignal::new(250.0_f64);

    let toggle_open = move |ev: web_sys::MouseEvent| {
        if disabled.get_untracked() {
            return;
        }
        if is_open.get_untracked() {
            is_open.set(false);
            return;
        }
        search_q.set(String::new());

        if let Some(el) = ev
            .current_target()
            .and_then(|t| t.dyn_into::<web_sys::Element>().ok())
        {
            let rect = el.get_bounding_client_rect();
            let win = web_sys::window();
            let vw = win
                .as_ref()
                .and_then(|w| w.inner_width().ok())
                .and_then(|v| v.as_f64())
                .unwrap_or(1280.0);
            let vh = win
                .as_ref()
                .and_then(|w| w.inner_height().ok())
                .and_then(|v| v.as_f64())
                .unwrap_or(800.0);

            let min_w = if inline_auto {
                rect.width().max(116.0)
            } else {
                rect.width().max(185.0)
            };
            let space_below = vh - rect.bottom();
            let space_above = rect.top();
            let open_upward = space_below < 250.0 && space_above > space_below;

            let v_pos = if open_upward {
                let avail = (space_above - 20.0).clamp(140.0, 310.0);
                scroll_max_h.set((avail - 48.0).max(100.0));
                format!("top: auto; bottom: {:.1}px;", (vh - rect.top() + 6.0).max(8.0))
            } else {
                let avail = (space_below - 20.0).clamp(140.0, 310.0);
                scroll_max_h.set((avail - 48.0).max(100.0));
                format!("top: {:.1}px; bottom: auto;", rect.bottom() + 6.0)
            };

            let h_pos = if align_right || (rect.left() + min_w > vw - 12.0) {
                format!("right: {:.1}px; left: auto;", (vw - rect.right()).max(8.0))
            } else {
                format!("left: {:.1}px; right: auto;", rect.left().max(8.0))
            };

            popover_style.set(format!(
                "position: fixed; {v_pos} {h_pos} min-width: {min_w:.1}px; z-index: 10020;"
            ));
        } else {
            popover_style.set("z-index: 10020;".to_string());
        }

        is_open.set(true);
    };

    let on_key_down = move |ev: web_sys::KeyboardEvent| {
        if ev.key() == "Escape" && is_open.get_untracked() {
            ev.stop_propagation();
            is_open.set(false);
        }
    };

    let root_cls = {
        let mut c = String::from("custom-select-root");
        if inline_auto {
            c.push_str(" inline-auto");
        }
        if !class.trim().is_empty() {
            c.push(' ');
            c.push_str(class.trim());
        }
        c
    };

    view! {
        <div class=root_cls style=style on:keydown=on_key_down>
            <button
                type="button"
                class=move || {
                    let mut c = String::from("custom-select-trigger");
                    if compact {
                        c.push_str(" compact");
                    }
                    if pill {
                        c.push_str(" pill");
                    }
                    if is_open.get() {
                        c.push_str(" open");
                    }
                    c
                }
                disabled=move || disabled.get()
                aria-haspopup="listbox"
                aria-expanded=move || if is_open.get() { "true" } else { "false" }
                on:click=toggle_open
            >
                <span class="custom-select-label-wrap">
                    {icon.map(|ic| view! {
                        <Icon kind=ic size=14 style="color: var(--text-muted); flex-shrink: 0;" />
                    })}
                    {move || {
                        let cur = value.get();
                        let opts = options.get();
                        if let Some(found) = opts.iter().find(|o| o.value == cur) {
                            view! {
                                <span class="custom-select-label">{found.label.clone()}</span>
                            }
                            .into_any()
                        } else {
                            let ph = placeholder.get();
                            if !ph.is_empty() {
                                view! {
                                    <span class="custom-select-label placeholder">{ph}</span>
                                }
                                .into_any()
                            } else if let Some(first) = opts.first() {
                                view! {
                                    <span class="custom-select-label">{first.label.clone()}</span>
                                }
                                .into_any()
                            } else {
                                view! {
                                    <span class="custom-select-label placeholder">{"—"}</span>
                                }
                                .into_any()
                            }
                        }
                    }}
                </span>
                <span class="custom-select-chevron">
                    <Icon kind=IconKind::ChevronDown size=14 />
                </span>
            </button>

            <Show when=move || is_open.get()>
                <div
                    class="custom-select-backdrop"
                    style="z-index: 10015;"
                    on:click=move |ev| {
                        ev.stop_propagation();
                        is_open.set(false);
                    }
                />
                <div
                    class="custom-select-popover"
                    role="listbox"
                    style=move || popover_style.get()
                    on:click=move |ev| ev.stop_propagation()
                >
                    <Show when=move || { options.get().len() > 7 }>
                        <div class="custom-select-search-wrap">
                            <Icon kind=IconKind::Search size=13 style="color: var(--text-muted); flex-shrink: 0;" />
                            <input
                                type="text"
                                class="custom-select-search-input"
                                placeholder="Filter..."
                                prop:value=move || search_q.get()
                                on:input=move |ev| search_q.set(event_target_value(&ev))
                            />
                        </div>
                    </Show>

                    <div
                        class="custom-select-options-scroll"
                        style=move || format!("max-height: {:.0}px;", scroll_max_h.get())
                    >
                        {move || {
                            let q = search_q.get().trim().to_ascii_lowercase();
                            let cur = value.get();
                            let filtered: Vec<SelectOption> = options
                                .get()
                                .into_iter()
                                .filter(|o| {
                                    q.is_empty()
                                        || o.label.to_ascii_lowercase().contains(&q)
                                        || o.value.to_ascii_lowercase().contains(&q)
                                })
                                .collect();

                            if filtered.is_empty() {
                                view! {
                                    <div class="custom-select-empty">{"No matches"}</div>
                                }
                                .into_any()
                            } else {
                                filtered
                                    .into_iter()
                                    .map(|opt| {
                                        let is_sel = opt.value == cur;
                                        let val_to_emit = opt.value.clone();
                                        view! {
                                            <button
                                                type="button"
                                                role="option"
                                                aria-selected=if is_sel { "true" } else { "false" }
                                                class=if is_sel {
                                                    "custom-select-option selected"
                                                } else {
                                                    "custom-select-option"
                                                }
                                                on:click=move |_| {
                                                    is_open.set(false);
                                                    on_change.run(val_to_emit.clone());
                                                }
                                            >
                                                <span class="truncate">{opt.label}</span>
                                                <span class="flex items-center gap-1 shrink-0">
                                                    {opt.badge.map(|b| view! {
                                                        <span class="badge badge-muted">{b}</span>
                                                    })}
                                                    {if is_sel {
                                                        view! { <Icon kind=IconKind::Check size=14 style="color: var(--accent-primary);" /> }.into_any()
                                                    } else {
                                                        view! { <span /> }.into_any()
                                                    }}
                                                </span>
                                            </button>
                                        }
                                    })
                                    .collect_view()
                                    .into_any()
                            }
                        }}
                    </div>
                </div>
            </Show>
        </div>
    }
}
