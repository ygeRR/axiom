use crate::components::select::{CustomSelect, SelectOption};
use crate::i18n::use_i18n;
use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DraftBarAction {
    pub instructions: String,
    pub regenerate: bool,
}

const CHIP_SHORTER_INSTR: &str =
    "Make this draft noticeably shorter and more concise while keeping all key points.";
const CHIP_FORMAL_INSTR: &str =
    "Rewrite this draft in a more formal, polished executive business style while keeping all facts intact.";
const CHIP_FRIENDLIER_INSTR: &str =
    "Rewrite this draft in a warmer, friendlier, more approachable tone while keeping all key points intact.";
const CHIP_TRANSLATE_INSTR: &str =
    "Translate this draft between English and Turkish: if it is primarily in English, translate it into natural Turkish; if it is primarily in Turkish, translate it into natural English. Preserve meaning, structure, and sign-off.";

#[component]
pub fn AiDraftBar(
    #[prop(into)] has_draft: Signal<bool>,
    #[prop(into)] busy: Signal<bool>,
    tone: RwSignal<String>,
    #[prop(into)] can_undo: Signal<bool>,
    #[prop(into)] success_nonce: Signal<u64>,
    #[prop(optional, into)] autofocus_nonce: Signal<u64>,
    on_submit: Callback<DraftBarAction>,
    on_undo: Callback<()>,
) -> impl IntoView {
    let i18n = use_i18n();
    let hint_text = RwSignal::new(String::new());
    let input_ref = NodeRef::<leptos::html::Input>::new();
    let last_cleared_nonce = RwSignal::new(0u64);

    // Clear the hint input whenever a generation/refinement succeeds (keep it on error for retry)
    Effect::new(move |_| {
        let n = success_nonce.get();
        if n > 0 && n != last_cleared_nonce.get_untracked() {
            last_cleared_nonce.set(n);
            hint_text.set(String::new());
        }
    });

    // Focus the hint input when explicitly opened (e.g. clicking "Generate Draft" in EmailViewer)
    Effect::new(move |_| {
        let n = autofocus_nonce.get();
        if n > 0 {
            if let Some(el) = input_ref.get() {
                let _ = el.focus();
            } else {
                spawn_local(async move {
                    TimeoutFuture::new(20).await;
                    if let Some(el) = input_ref.get_untracked() {
                        let _ = el.focus();
                    }
                });
            }
        }
    });

    let submit_current = move |force_regenerate: bool| {
        if busy.get_untracked() {
            return;
        }
        let instr = hint_text.get_untracked().trim().to_string();
        // When a draft already exists and no refinement hint is entered, always regenerate
        // a clean fresh draft rather than sending `<current_draft>` with empty instructions.
        let regenerate = force_regenerate || (has_draft.get_untracked() && instr.is_empty());
        on_submit.run(DraftBarAction {
            instructions: instr,
            regenerate,
        });
    };

    let submit_chip = move |instr: &'static str| {
        if busy.get_untracked() {
            return;
        }
        on_submit.run(DraftBarAction {
            instructions: instr.to_string(),
            regenerate: false,
        });
    };

    view! {
        <div class="ai-draft-bar">
            <div class="ai-draft-bar-row">
                <input
                    node_ref=input_ref
                    type="text"
                    class="input-field ai-draft-hint-input"
                    disabled=move || busy.get()
                    placeholder=move || {
                        if has_draft.get() {
                            i18n.t("draftAssist.hintPlaceholderRefine")
                        } else {
                            i18n.t("draftAssist.hintPlaceholderInitial")
                        }
                    }
                    aria-label=move || i18n.t("draftAssist.label")
                    prop:value=move || hint_text.get()
                    on:input=move |ev| hint_text.set(event_target_value(&ev))
                    on:keydown=move |ev: web_sys::KeyboardEvent| {
                        if ev.key() == "Enter" && !ev.shift_key() {
                            ev.prevent_default();
                            submit_current(false);
                        }
                    }
                />

                <CustomSelect
                    compact=true
                    align_right=true
                    style="width: 132px; flex-shrink: 0;"
                    disabled=busy
                    options=Signal::derive(move || {
                        vec![
                            SelectOption::new("professional", i18n.t("settings.tone.professional")),
                            SelectOption::new("friendly", i18n.t("settings.tone.friendly")),
                            SelectOption::new("brief", i18n.t("settings.tone.brief")),
                            SelectOption::new("detailed", i18n.t("settings.tone.detailed")),
                        ]
                    })
                    value=tone
                    on_change=Callback::new(move |v: String| tone.set(v))
                />

                <button
                    type="button"
                    class="btn btn-primary btn-sm rounded-full text-xs"
                    style="flex-shrink: 0;"
                    disabled=move || busy.get()
                    on:click=move |_| submit_current(false)
                >
                    {move || {
                        let has_hint = !hint_text.get().trim().is_empty();
                        if busy.get() {
                            if has_draft.get() && has_hint {
                                i18n.t("draftAssist.refining")
                            } else {
                                i18n.t("emailDetail.generatingDraft")
                            }
                        } else if has_draft.get() {
                            if has_hint {
                                i18n.t("draftAssist.apply")
                            } else {
                                i18n.t("draftAssist.regenerate")
                            }
                        } else {
                            i18n.t("draftAssist.generate")
                        }
                    }}
                </button>
            </div>

            <Show when=move || has_draft.get()>
                <div class="ai-draft-chips-row">
                    <div class="flex items-center gap-1 flex-wrap">
                        <button
                            type="button"
                            class="ai-draft-chip"
                            disabled=move || busy.get()
                            on:click=move |_| submit_chip(CHIP_SHORTER_INSTR)
                        >
                            {tr!(i18n, "draftAssist.chipShorter")}
                        </button>
                        <button
                            type="button"
                            class="ai-draft-chip"
                            disabled=move || busy.get()
                            on:click=move |_| submit_chip(CHIP_FORMAL_INSTR)
                        >
                            {tr!(i18n, "draftAssist.chipFormal")}
                        </button>
                        <button
                            type="button"
                            class="ai-draft-chip"
                            disabled=move || busy.get()
                            on:click=move |_| submit_chip(CHIP_FRIENDLIER_INSTR)
                        >
                            {tr!(i18n, "draftAssist.chipFriendlier")}
                        </button>
                        <button
                            type="button"
                            class="ai-draft-chip"
                            disabled=move || busy.get()
                            on:click=move |_| submit_chip(CHIP_TRANSLATE_INSTR)
                        >
                            {tr!(i18n, "draftAssist.chipTranslate")}
                        </button>
                    </div>

                    <div class="flex items-center gap-1 flex-wrap">
                        <button
                            type="button"
                            class="btn btn-ghost btn-xs rounded-full text-xs"
                            disabled=move || busy.get() || !can_undo.get()
                            on:click=move |_| on_undo.run(())
                        >
                            {tr!(i18n, "draftAssist.undo")}
                        </button>
                        <button
                            type="button"
                            class="btn btn-secondary btn-xs rounded-full text-xs"
                            disabled=move || busy.get()
                            on:click=move |_| submit_current(true)
                        >
                            {tr!(i18n, "draftAssist.regenerate")}
                        </button>
                    </div>
                </div>
            </Show>
        </div>
    }
}
