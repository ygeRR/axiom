use crate::api::{api_delete, api_get, api_post_json, api_put_json};
use crate::components::select::{CustomSelect, SelectOption};
use crate::context::{use_auth, use_preferences, use_undo_send, PendingUndoItem};
use crate::i18n::{use_i18n, I18nContext};
use crate::icons::{Icon, IconKind};
use crate::pages::projects::format_confidence_pct;
use axiom_shared::projects::{
    AlertProposalPayload, CreateSkillRequest, DraftEmailProposalPayload, ExecuteProposalMode,
    ExecuteProposalRequest, ProjectProposalDto, ProjectSkillDto, ProjectStakeholderDto,
    ProposalType, ReviewSkillAction, ReviewSkillRequest, ReviewStatus, SkillActionType,
    SkillStatus, SkillUpdateProposalPayload, UpdateSkillRequest,
};
use axiom_shared::{
    render_outbound_preview_html, EmailAddressDto, OutboundStatus, PendingOutboundDto,
    APP_REPOSITORY_URL,
};
use leptos::ev::SubmitEvent;
use leptos::prelude::*;
use leptos_router::components::A;
use serde_json::Value;
use std::collections::BTreeSet;
use std::str::FromStr;
use wasm_bindgen_futures::spawn_local;

#[derive(Clone, Copy, PartialEq, Eq)]
enum DraftViewMode {
    Edit,
    Split,
    Preview,
}

pub(crate) fn skill_action_type_label(i18n: I18nContext, at: SkillActionType) -> String {
    match at {
        SkillActionType::DraftEmail => i18n.t("projects.skillAction.draftEmail"),
        SkillActionType::UpdateSubtask => i18n.t("projects.skillAction.updateSubtask"),
        SkillActionType::CreateSubtask => i18n.t("projects.skillAction.createSubtask"),
        SkillActionType::FlagReview => i18n.t("projects.skillAction.flagReview"),
    }
}

pub(crate) fn skill_status_label(i18n: I18nContext, st: SkillStatus) -> String {
    match st {
        SkillStatus::Suggested => i18n.t("projects.skillStatus.suggested"),
        SkillStatus::Active => i18n.t("projects.skillStatus.active"),
        SkillStatus::Disabled => i18n.t("projects.skillStatus.disabled"),
    }
}

pub(crate) fn skill_status_badge_class(st: SkillStatus) -> &'static str {
    match st {
        SkillStatus::Suggested => "badge badge-warning",
        SkillStatus::Active => "badge badge-success",
        SkillStatus::Disabled => "badge badge-muted",
    }
}

pub(crate) fn format_email_address_list(list: &[EmailAddressDto]) -> String {
    list.iter()
        .map(|entry| {
            let addr = entry.address.trim();
            match entry.name.as_deref().map(str::trim).filter(|n| !n.is_empty()) {
                Some(name) if !name.eq_ignore_ascii_case(addr) => format!("{name} <{addr}>"),
                _ => addr.to_string(),
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

pub(crate) fn parse_email_address_list(raw: &str) -> Vec<EmailAddressDto> {
    raw.split([',', ';'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|entry| {
            if let (Some(lt), Some(gt)) = (entry.find('<'), entry.rfind('>')) {
                if lt < gt {
                    let name = entry[..lt].trim().trim_matches('"').to_string();
                    let addr = entry[lt + 1..gt].trim().to_string();
                    return EmailAddressDto {
                        name: if name.is_empty() { None } else { Some(name) },
                        address: addr,
                    };
                }
            }
            EmailAddressDto {
                name: None,
                address: entry.to_string(),
            }
        })
        .collect()
}

fn wrap_draft_preview_srcdoc(body_html: &str, empty_placeholder: &str) -> String {
    let inner = if body_html.trim().is_empty() {
        let escaped = empty_placeholder
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        format!("<div style=\"color:#9ca3af;font-style:italic;font-size:13px;\">{escaped}</div>")
    } else {
        body_html.to_string()
    };
    format!(
        "<!DOCTYPE html><html><head><meta charset=\"utf-8\"><style>html,body{{background:#ffffff;color:#111827;font-family:-apple-system,BlinkMacSystemFont,'Segoe UI',Calibri,sans-serif;font-size:14px;line-height:1.5;margin:0;padding:12px 14px;overflow-wrap:anywhere;}}p{{margin:0 0 10px 0;}}p:last-child{{margin-bottom:0;}}ul,ol{{margin:0 0 10px 20px;padding:0;}}blockquote{{margin:8px 0;padding-left:10px;border-left:3px solid #d1d5db;color:#4b5563;}}pre{{background:#f3f4f6;padding:8px 10px;border-radius:4px;overflow-x:auto;font-size:12px;}}code{{background:#f3f4f6;padding:1px 4px;border-radius:3px;font-size:12px;}}table{{border-collapse:collapse;width:100%;margin:8px 0;}}th,td{{border:1px solid #d1d5db;padding:6px 8px;text-align:left;font-size:13px;}}a{{color:#2563eb;}}</style></head><body>{inner}</body></html>"
    )
}

/// Project Skills sub-tab: list active/suggested/disabled skills with stats, toggle/approve/reject,
/// delete confirmation, and Create/Edit Skill modal with Stakeholder role quick-picker.
#[component]
pub fn ProjectSkillsTab(
    project_id: RwSignal<Option<String>>,
    skills: Signal<Vec<ProjectSkillDto>>,
    stakeholders: Signal<Vec<ProjectStakeholderDto>>,
    on_mutated: Callback<Option<String>>,
) -> impl IntoView {
    let auth = use_auth();
    let i18n = use_i18n();

    let busy = RwSignal::new(false);
    let local_error = RwSignal::new(Option::<String>::None);
    let confirm_delete_skill = RwSignal::new(Option::<String>::None);

    // Create / Edit Skill modal signals
    let modal_open = RwSignal::new(false);
    let editing_skill_id = RwSignal::new(Option::<String>::None);
    let sk_name = RwSignal::new(String::new());
    let sk_desc = RwSignal::new(String::new());
    let sk_action_type = RwSignal::new("draft_email".to_string());
    let sk_role_hint = RwSignal::new(String::new());
    let sk_trigger = RwSignal::new(String::new());
    let sk_instructions = RwSignal::new(String::new());
    let sk_min_conf_pct = RwSignal::new(65i32);

    let open_new_skill = move || {
        editing_skill_id.set(None);
        sk_name.set(String::new());
        sk_desc.set(String::new());
        sk_action_type.set("draft_email".to_string());
        sk_role_hint.set(String::new());
        sk_trigger.set(String::new());
        sk_instructions.set(String::new());
        sk_min_conf_pct.set(65);
        local_error.set(None);
        modal_open.set(true);
    };

    let open_edit_skill = move |s: &ProjectSkillDto| {
        editing_skill_id.set(Some(s.id.clone()));
        sk_name.set(s.name.clone());
        sk_desc.set(s.description.clone());
        sk_action_type.set(s.action_type.as_str().to_string());
        sk_role_hint.set(s.target_role_hint.clone().unwrap_or_default());
        sk_trigger.set(s.trigger_criteria.clone());
        sk_instructions.set(s.action_instructions.clone());
        let pct = (s.min_confidence.clamp(0.30, 0.99) * 100.0).round() as i32;
        sk_min_conf_pct.set(pct);
        local_error.set(None);
        modal_open.set(true);
    };

    let on_save_skill = move |ev: SubmitEvent| {
        ev.prevent_default();
        if !auth.can_write() || busy.get() {
            return;
        }
        let Some(pid) = project_id.get_untracked() else {
            return;
        };
        let name = sk_name.get().trim().to_string();
        let trigger_criteria = sk_trigger.get().trim().to_string();
        let action_instructions = sk_instructions.get().trim().to_string();
        if name.is_empty() || trigger_criteria.is_empty() || action_instructions.is_empty() {
            return;
        }
        let desc = sk_desc.get().trim().to_string();
        let role = sk_role_hint.get().trim().to_string();
        let action_type =
            SkillActionType::from_str(&sk_action_type.get()).unwrap_or(SkillActionType::DraftEmail);
        let min_conf = (sk_min_conf_pct.get() as f64 / 100.0).clamp(0.30, 0.99);
        let edit_id = editing_skill_id.get_untracked();

        busy.set(true);
        local_error.set(None);
        spawn_local(async move {
            let res = if let Some(skill_id) = edit_id {
                let req = UpdateSkillRequest {
                    name: Some(name),
                    description: Some(desc),
                    trigger_criteria: Some(trigger_criteria),
                    action_type: Some(action_type),
                    target_role_hint: Some(if role.is_empty() { None } else { Some(role) }),
                    action_instructions: Some(action_instructions),
                    status: None,
                    min_confidence: Some(min_conf),
                };
                api_put_json::<ProjectSkillDto, _>(&format!("/projects/skills/{skill_id}"), &req)
                    .await
            } else {
                let req = CreateSkillRequest {
                    project_id: Some(pid.clone()),
                    name,
                    description: if desc.is_empty() { None } else { Some(desc) },
                    trigger_criteria,
                    action_type,
                    target_role_hint: if role.is_empty() { None } else { Some(role) },
                    action_instructions,
                    min_confidence: Some(min_conf),
                };
                api_post_json::<ProjectSkillDto, _>(&format!("/projects/{pid}/skills"), &req).await
            };

            match res {
                Ok(_) => {
                    if busy.try_get_untracked().is_some() {
                        busy.set(false);
                        modal_open.set(false);
                        on_mutated.run(Some(i18n.t("projects.skillSavedToast")));
                    }
                }
                Err(e) => {
                    if busy.try_get_untracked().is_some() {
                        busy.set(false);
                        local_error.set(Some(e));
                    }
                }
            }
        });
    };

    let review_skill = move |skill_id: String, action: ReviewSkillAction| {
        if !auth.can_write() || busy.get() {
            return;
        }
        busy.set(true);
        local_error.set(None);
        spawn_local(async move {
            let req = ReviewSkillRequest { action };
            match api_post_json::<ProjectSkillDto, _>(
                &format!("/projects/skills/{skill_id}/review"),
                &req,
            )
            .await
            {
                Ok(_) => {
                    if busy.try_get_untracked().is_some() {
                        busy.set(false);
                        on_mutated.run(Some(i18n.t("projects.skillReviewedToast")));
                    }
                }
                Err(e) => {
                    if busy.try_get_untracked().is_some() {
                        busy.set(false);
                        local_error.set(Some(e));
                    }
                }
            }
        });
    };

    let delete_skill = move |skill_id: String| {
        if !auth.can_write() || busy.get() {
            return;
        }
        busy.set(true);
        local_error.set(None);
        spawn_local(async move {
            match api_delete::<Value>(&format!("/projects/skills/{skill_id}")).await {
                Ok(_) => {
                    if busy.try_get_untracked().is_some() {
                        busy.set(false);
                        confirm_delete_skill.set(None);
                        on_mutated.run(Some(i18n.t("projects.skillDeletedToast")));
                    }
                }
                Err(e) => {
                    if busy.try_get_untracked().is_some() {
                        busy.set(false);
                        local_error.set(Some(e));
                    }
                }
            }
        });
    };

    let stakeholder_role_options = Signal::derive(move || {
        let mut seen = BTreeSet::<String>::new();
        for sh in stakeholders.get() {
            let role = sh.role_label.trim().to_string();
            if !role.is_empty() {
                seen.insert(role);
            }
        }
        seen.into_iter()
            .map(|r| SelectOption::new(r.clone(), r))
            .collect::<Vec<_>>()
    });

    view! {
        <div class="flex-col gap-3">
            <div class="flex items-center justify-between gap-2 flex-wrap">
                <span class="text-xs text-secondary">{tr!(i18n, "projects.skillsDesc")}</span>
                <Show when=move || auth.can_write()>
                    <button
                        type="button"
                        class="btn btn-primary btn-xs rounded-full"
                        on:click=move |_| open_new_skill()
                    >
                        <Icon kind=IconKind::Plus size=12 />
                        {tr!(i18n, "projects.newSkillBtn")}
                    </button>
                </Show>
            </div>

            <Show when=move || local_error.get().is_some()>
                <div class="alert alert-error flex items-center justify-between gap-2 text-xs">
                    <span>{move || local_error.get().unwrap_or_default()}</span>
                    <button type="button" class="btn btn-ghost btn-xs" on:click=move |_| local_error.set(None)>
                        <Icon kind=IconKind::X size=12 />
                    </button>
                </div>
            </Show>

            {move || {
                let list = skills.get();
                if list.is_empty() {
                    return view! {
                        <div class="py-5 text-center text-xs text-muted">
                            {tr!(i18n, "projects.noSkills")}
                        </div>
                    }.into_any();
                }

                view! {
                    <div class="flex-col gap-2">
                        {list.into_iter().map(|sk| {
                            let sk_edit = StoredValue::new(sk.clone());
                            let sid_approve = StoredValue::new(sk.id.clone());
                            let sid_reject = StoredValue::new(sk.id.clone());
                            let sid_toggle = StoredValue::new(sk.id.clone());
                            let sid_del = StoredValue::new(sk.id.clone());
                            let sid_del_chk = StoredValue::new(sk.id.clone());
                            let sid_del_open = StoredValue::new(sk.id.clone());

                            let is_suggested = sk.status == SkillStatus::Suggested
                                || sk.review_status == ReviewStatus::NeedsReview;
                            let is_active = sk.status == SkillStatus::Active;
                            let action_lbl = skill_action_type_label(i18n, sk.action_type);
                            let status_lbl = skill_status_label(i18n, sk.status);
                            let status_cls = skill_status_badge_class(sk.status);
                            let min_pct = (sk.min_confidence.clamp(0.0, 1.0) * 100.0).round() as i64;
                            let stats_txt = i18n.tf("projects.skillStats", &[
                                ("triggered", &sk.times_triggered.to_string()),
                                ("approved", &sk.times_approved.to_string()),
                                ("rejected", &sk.times_rejected.to_string()),
                            ]);

                            let card_style = if is_suggested {
                                "border-radius: var(--radius-md); background: color-mix(in srgb, var(--warning) 7%, var(--bg-secondary)); border: 1px solid color-mix(in srgb, var(--warning) 45%, var(--border-color));"
                            } else if is_active {
                                "border-radius: var(--radius-md); background: var(--bg-secondary); border: 1px solid var(--border-color);"
                            } else {
                                "border-radius: var(--radius-md); background: var(--bg-secondary); border: 1px dashed var(--border-color); opacity: 0.72;"
                            };

                            view! {
                                <div class="p-3 flex-col gap-2" style=card_style>
                                    <div class="flex items-start justify-between gap-2 flex-wrap">
                                        <div class="flex-col gap-1 min-w-0" style="flex: 1;">
                                            <div class="flex items-center gap-2 flex-wrap">
                                                <Icon kind=IconKind::Zap size=13 style="color: var(--accent-primary); flex-shrink: 0;" />
                                                <strong class="text-sm" style="word-break: break-word;">
                                                    {sk.name}
                                                </strong>
                                                <span class=status_cls style="font-size: 0.68rem;">{status_lbl}</span>
                                                <span class="badge badge-accent" style="font-size: 0.68rem;">{action_lbl}</span>
                                                {sk.target_role_hint.clone().filter(|r| !r.trim().is_empty()).map(|role| view! {
                                                    <span class="badge badge-info" style="font-size: 0.68rem;">
                                                        {tr!(i18n, "projects.skillTargetRoleLabel")}{": "}{role}
                                                    </span>
                                                })}
                                                <span class="badge badge-muted" style="font-size: 0.68rem;">
                                                    {i18n.tf("projects.skillMinConfBadge", &[("pct", &min_pct.to_string())])}
                                                </span>
                                            </div>
                                            {(!sk.description.trim().is_empty()).then(|| view! {
                                                <p class="text-xs text-secondary m-0">{sk.description}</p>
                                            })}
                                        </div>

                                        <Show when=move || auth.can_write()>
                                            <div class="flex items-center gap-1 flex-wrap flex-shrink-0">
                                                {if is_suggested {
                                                    view! {
                                                        <>
                                                            <button
                                                                type="button"
                                                                class="btn btn-primary btn-xs rounded-full"
                                                                disabled=move || busy.get()
                                                                on:click=move |_| review_skill(sid_approve.get_value(), ReviewSkillAction::Activate)
                                                            >
                                                                <Icon kind=IconKind::Check size=11 />
                                                                {tr!(i18n, "projects.skillApproveActivateBtn")}
                                                            </button>
                                                            <button
                                                                type="button"
                                                                class="btn btn-outline-danger btn-xs rounded-full"
                                                                disabled=move || busy.get()
                                                                on:click=move |_| review_skill(sid_reject.get_value(), ReviewSkillAction::Reject)
                                                            >
                                                                {tr!(i18n, "common.dismiss")}
                                                            </button>
                                                        </>
                                                    }.into_any()
                                                } else {
                                                    let next_action = if is_active {
                                                        ReviewSkillAction::Disable
                                                    } else {
                                                        ReviewSkillAction::Activate
                                                    };
                                                    let toggle_cls = if is_active {
                                                        "btn btn-secondary btn-xs rounded-full"
                                                    } else {
                                                        "btn btn-primary btn-xs rounded-full"
                                                    };
                                                    view! {
                                                        <button
                                                            type="button"
                                                            class=toggle_cls
                                                            disabled=move || busy.get()
                                                            on:click=move |_| review_skill(sid_toggle.get_value(), next_action)
                                                        >
                                                            {if is_active {
                                                                i18n.t("projects.skillDisableBtn")
                                                            } else {
                                                                i18n.t("projects.skillActivateBtn")
                                                            }}
                                                        </button>
                                                    }.into_any()
                                                }}
                                                <button
                                                    type="button"
                                                    class="btn btn-secondary btn-xs rounded-full"
                                                    on:click=move |_| sk_edit.with_value(|s| open_edit_skill(s))
                                                >
                                                    <Icon kind=IconKind::Edit size=11 />
                                                </button>
                                                <Show
                                                    when=move || confirm_delete_skill.get().as_deref() == Some(sid_del_chk.get_value().as_str())
                                                    fallback=move || view! {
                                                        <button
                                                            type="button"
                                                            class="btn btn-outline-danger btn-xs rounded-full"
                                                            on:click=move |_| confirm_delete_skill.set(Some(sid_del_open.get_value()))
                                                        >
                                                            <Icon kind=IconKind::Trash size=11 />
                                                        </button>
                                                    }
                                                >
                                                    <button
                                                        type="button"
                                                        class="btn btn-outline-danger btn-xs rounded-full"
                                                        disabled=move || busy.get()
                                                        on:click=move |_| delete_skill(sid_del.get_value())
                                                    >
                                                        {tr!(i18n, "common.confirmDelete")}
                                                    </button>
                                                    <button
                                                        type="button"
                                                        class="btn btn-ghost btn-xs rounded-full"
                                                        on:click=move |_| confirm_delete_skill.set(None)
                                                    >
                                                        {tr!(i18n, "common.cancel")}
                                                    </button>
                                                </Show>
                                            </div>
                                        </Show>
                                    </div>

                                    <div
                                        class="p-2 flex-col gap-1 text-xs"
                                        style="border-radius: var(--radius-sm); background: var(--bg-tertiary);"
                                    >
                                        <div>
                                            <strong class="text-secondary">{tr!(i18n, "projects.skillTriggerLabel")}{": "}</strong>
                                            <span class="text-primary" style="white-space: pre-wrap;">{sk.trigger_criteria}</span>
                                        </div>
                                        <div>
                                            <strong class="text-secondary">{tr!(i18n, "projects.skillInstructionsLabel")}{": "}</strong>
                                            <span class="text-secondary" style="white-space: pre-wrap;">{sk.action_instructions}</span>
                                        </div>
                                    </div>

                                    <div class="text-xs text-muted flex items-center gap-2 flex-wrap">
                                        <Icon kind=IconKind::Activity size=11 />
                                        <span>{stats_txt}</span>
                                    </div>
                                </div>
                            }
                        }).collect_view()}
                    </div>
                }.into_any()
            }}

            // Create / Edit Skill Modal
            <Show when=move || modal_open.get()>
                <div class="modal-backdrop-resp" on:click=move |_| modal_open.set(false)>
                    <div
                        class="modal-panel-resp glass-panel"
                        style="width: 600px; max-width: 95vw;"
                        on:click=move |ev| ev.stop_propagation()
                    >
                        <div class="modal-header-resp">
                            <h3 class="m-0 flex items-center gap-2">
                                <Icon kind=IconKind::Zap size=16 style="color: var(--accent-primary);" />
                                {move || if editing_skill_id.get().is_some() {
                                    i18n.t("projects.editSkillTitle")
                                } else {
                                    i18n.t("projects.newSkillTitle")
                                }}
                            </h3>
                            <button type="button" class="btn btn-ghost btn-sm" on:click=move |_| modal_open.set(false)>
                                <Icon kind=IconKind::X size=16 />
                            </button>
                        </div>

                        <form class="modal-body-resp flex-col gap-3" style="padding: 1.25rem;" on:submit=on_save_skill>
                            <div class="flex-col gap-1">
                                <label class="text-xs font-semibold text-secondary">
                                    {tr!(i18n, "projects.skillFieldName")}
                                </label>
                                <input
                                    type="text"
                                    class="form-input"
                                    required=true
                                    placeholder=move || i18n.t("projects.skillFieldNamePlaceholder")
                                    prop:value=move || sk_name.get()
                                    on:input=move |ev| sk_name.set(event_target_value(&ev))
                                />
                            </div>

                            <div class="flex-col gap-1">
                                <label class="text-xs font-semibold text-secondary">
                                    {tr!(i18n, "projects.skillFieldDesc")}
                                </label>
                                <input
                                    type="text"
                                    class="form-input"
                                    placeholder=move || i18n.t("projects.skillFieldDescPlaceholder")
                                    prop:value=move || sk_desc.get()
                                    on:input=move |ev| sk_desc.set(event_target_value(&ev))
                                />
                            </div>

                            <div class="flex gap-3 flex-wrap">
                                <div class="flex-col gap-1" style="flex: 1; min-width: 180px;">
                                    <label class="text-xs font-semibold text-secondary">
                                        {tr!(i18n, "projects.skillFieldActionType")}
                                    </label>
                                    <CustomSelect
                                        compact=true
                                        options=Signal::derive(move || vec![
                                            SelectOption::new("draft_email", i18n.t("projects.skillAction.draftEmail")),
                                            SelectOption::new("update_subtask", i18n.t("projects.skillAction.updateSubtask")),
                                            SelectOption::new("create_subtask", i18n.t("projects.skillAction.createSubtask")),
                                            SelectOption::new("flag_review", i18n.t("projects.skillAction.flagReview")),
                                        ])
                                        value=sk_action_type
                                        on_change=Callback::new(move |v: String| sk_action_type.set(v))
                                    />
                                </div>

                                <div class="flex-col gap-1" style="flex: 1; min-width: 180px;">
                                    <label class="text-xs font-semibold text-secondary flex items-center justify-between">
                                        <span>{tr!(i18n, "projects.skillFieldMinConf")}</span>
                                        <span class="badge badge-muted">{move || format!("{}%", sk_min_conf_pct.get())}</span>
                                    </label>
                                    <input
                                        type="range"
                                        min="30"
                                        max="99"
                                        step="5"
                                        prop:value=move || sk_min_conf_pct.get().to_string()
                                        on:input=move |ev| {
                                            if let Ok(v) = event_target_value(&ev).parse::<i32>() {
                                                sk_min_conf_pct.set(v.clamp(30, 99));
                                            }
                                        }
                                    />
                                </div>
                            </div>

                            <div class="flex-col gap-1">
                                <label class="text-xs font-semibold text-secondary">
                                    {tr!(i18n, "projects.skillFieldTargetRole")}
                                </label>
                                <div class="flex gap-2 flex-wrap">
                                    <Show when=move || !stakeholder_role_options.get().is_empty()>
                                        <CustomSelect
                                            compact=true
                                            style="min-width: 210px; flex: 1;"
                                            placeholder=Signal::derive(move || i18n.t("projects.skillRolePickerPlaceholder"))
                                            options=stakeholder_role_options
                                            value=sk_role_hint
                                            on_change=Callback::new(move |v: String| sk_role_hint.set(v))
                                        />
                                    </Show>
                                    <input
                                        type="text"
                                        class="form-input"
                                        style="flex: 1; min-width: 210px;"
                                        placeholder=move || i18n.t("projects.skillFieldTargetRolePlaceholder")
                                        prop:value=move || sk_role_hint.get()
                                        on:input=move |ev| sk_role_hint.set(event_target_value(&ev))
                                    />
                                </div>
                            </div>

                            <div class="flex-col gap-1">
                                <label class="text-xs font-semibold text-secondary">
                                    {tr!(i18n, "projects.skillFieldTrigger")}
                                </label>
                                <textarea
                                    class="form-input"
                                    rows="3"
                                    required=true
                                    placeholder=move || i18n.t("projects.skillFieldTriggerPlaceholder")
                                    prop:value=move || sk_trigger.get()
                                    on:input=move |ev| sk_trigger.set(event_target_value(&ev))
                                />
                            </div>

                            <div class="flex-col gap-1">
                                <label class="text-xs font-semibold text-secondary">
                                    {tr!(i18n, "projects.skillFieldInstructions")}
                                </label>
                                <textarea
                                    class="form-input"
                                    rows="4"
                                    required=true
                                    placeholder=move || i18n.t("projects.skillFieldInstructionsPlaceholder")
                                    prop:value=move || sk_instructions.get()
                                    on:input=move |ev| sk_instructions.set(event_target_value(&ev))
                                />
                            </div>

                            <div class="flex items-center justify-end gap-2 pt-2">
                                <button
                                    type="button"
                                    class="btn btn-ghost btn-sm rounded-full"
                                    on:click=move |_| modal_open.set(false)
                                >
                                    {tr!(i18n, "common.cancel")}
                                </button>
                                <button
                                    type="submit"
                                    class="btn btn-primary btn-sm rounded-full"
                                    disabled=move || {
                                        busy.get()
                                            || sk_name.get().trim().is_empty()
                                            || sk_trigger.get().trim().is_empty()
                                            || sk_instructions.get().trim().is_empty()
                                    }
                                >
                                    <Icon kind=IconKind::Save size=13 />
                                    {move || if busy.get() {
                                        i18n.t("common.saving")
                                    } else {
                                        i18n.t("common.save")
                                    }}
                                </button>
                            </div>
                        </form>
                    </div>
                </div>
            </Show>
        </div>
    }
}

/// Shared card renderer for Milestone 2 proposals (`draft_email`, `alert`, `skill_update`),
/// usable in both `ReviewQueuePanel` and `ProjectDetailPanel`.
#[component]
pub fn Milestone2ProposalCard(
    proposal: ProjectProposalDto,
    show_project_badge: bool,
    on_review_draft: Callback<ProjectProposalDto>,
    on_mutated: Callback<Option<String>>,
    #[prop(optional)] on_open_project: Option<Callback<String>>,
) -> impl IntoView {
    let auth = use_auth();
    let i18n = use_i18n();
    let busy = RwSignal::new(false);
    let err_msg = RwSignal::new(Option::<String>::None);

    let prop_id_exec = StoredValue::new(proposal.id.clone());
    let prop_id_dismiss = StoredValue::new(proposal.id.clone());
    let prop_for_modal = StoredValue::new(proposal.clone());
    let ptype = proposal.proposal_type;

    let execute_simple = move |prop_id: String, mode: ExecuteProposalMode, toast_msg: String| {
        if !auth.can_write() || busy.get() {
            return;
        }
        busy.set(true);
        err_msg.set(None);
        spawn_local(async move {
            let req = ExecuteProposalRequest {
                mode,
                edited_payload: None,
                updated_skill_instructions: None,
            };
            match api_post_json::<ProjectProposalDto, _>(
                &format!("/projects/proposals/{prop_id}/execute"),
                &req,
            )
            .await
            {
                Ok(_) => {
                    if busy.try_get_untracked().is_some() {
                        busy.set(false);
                        on_mutated.run(Some(toast_msg));
                    }
                }
                Err(e) => {
                    if busy.try_get_untracked().is_some() {
                        busy.set(false);
                        err_msg.set(Some(e));
                    }
                }
            }
        });
    };

    let type_badge = match ptype {
        ProposalType::DraftEmail => ("badge badge-accent", i18n.t("projects.proposalTypeDraft")),
        ProposalType::Alert => ("badge badge-error", i18n.t("projects.proposalTypeAlert")),
        ProposalType::SkillUpdate => (
            "badge badge-info",
            i18n.t("projects.proposalTypeSkillUpdate"),
        ),
        _ => ("badge badge-muted", ptype.as_str().to_string()),
    };

    let draft_payload = if ptype == ProposalType::DraftEmail {
        serde_json::from_value::<DraftEmailProposalPayload>(proposal.payload.clone()).ok()
    } else {
        None
    };
    let alert_payload = if ptype == ProposalType::Alert {
        serde_json::from_value::<AlertProposalPayload>(proposal.payload.clone()).ok()
    } else {
        None
    };
    let skill_update_payload = if ptype == ProposalType::SkillUpdate {
        serde_json::from_value::<SkillUpdateProposalPayload>(proposal.payload.clone()).ok()
    } else {
        None
    };

    let pid_open = proposal.project_id.clone();
    let project_name = proposal.project_name.clone();
    let skill_name = proposal.skill_name.clone();
    let trigger_eid = proposal.trigger_email_id.clone();
    let trigger_subj = proposal.trigger_email_subject.clone();
    let trigger_from = proposal.trigger_email_from.clone();
    let trigger_snip = proposal.trigger_email_snippet.clone();

    view! {
        <div
            class="p-3 flex-col gap-2"
            style="border-radius: var(--radius-md); background: var(--bg-tertiary); border: 1px solid color-mix(in srgb, var(--accent-primary) 35%, var(--border-color));"
        >
            <div class="flex items-start justify-between gap-2 flex-wrap">
                <div class="flex-col gap-1 min-w-0" style="flex: 1;">
                    <div class="flex items-center gap-2 flex-wrap">
                        {(show_project_badge && project_name.is_some()).then(|| {
                            let pn = project_name.clone().unwrap_or_default();
                            let pid_c = pid_open.clone();
                            view! {
                                <button
                                    type="button"
                                    class="badge badge-accent"
                                    style="border: none; cursor: pointer;"
                                    on:click=move |_| {
                                        if let Some(cb) = on_open_project {
                                            cb.run(pid_c.clone());
                                        }
                                    }
                                >
                                    {pn}
                                </button>
                            }
                        })}
                        <span class=type_badge.0>{type_badge.1}</span>
                        {skill_name.map(|sn| view! {
                            <span class="badge badge-muted flex items-center gap-1">
                                <Icon kind=IconKind::Zap size=10 />
                                {sn}
                            </span>
                        })}
                        <span class="badge badge-warning">{format_confidence_pct(proposal.confidence)}</span>
                    </div>
                    <strong class="text-sm" style="word-break: break-word;">{proposal.title}</strong>
                    {(!proposal.rationale.trim().is_empty()).then(|| view! {
                        <p class="text-xs text-secondary m-0">{proposal.rationale}</p>
                    })}
                </div>

                <div class="flex items-center gap-1 flex-wrap flex-shrink-0">
                    {match ptype {
                        ProposalType::DraftEmail => view! {
                            <button
                                type="button"
                                class="btn btn-primary btn-xs rounded-full"
                                on:click=move |_| on_review_draft.run(prop_for_modal.get_value())
                            >
                                <Icon kind=IconKind::Edit size=11 />
                                {tr!(i18n, "projects.reviewDraftBtn")}
                            </button>
                        }.into_any(),
                        ProposalType::SkillUpdate => view! {
                            <Show when=move || auth.can_write()>
                                <button
                                    type="button"
                                    class="btn btn-primary btn-xs rounded-full"
                                    disabled=move || busy.get()
                                    on:click=move |_| execute_simple(
                                        prop_id_exec.get_value(),
                                        ExecuteProposalMode::ApplySkillUpdate,
                                        i18n.t("projects.proposalSkillUpdatedToast"),
                                    )
                                >
                                    <Icon kind=IconKind::Check size=11 />
                                    {tr!(i18n, "projects.applySkillUpdateBtn")}
                                </button>
                            </Show>
                        }.into_any(),
                        _ => view! { <span /> }.into_any(),
                    }}

                    <Show when=move || auth.can_write()>
                        <button
                            type="button"
                            class="btn btn-outline-danger btn-xs rounded-full"
                            disabled=move || busy.get()
                            on:click=move |_| execute_simple(
                                prop_id_dismiss.get_value(),
                                ExecuteProposalMode::Dismiss,
                                i18n.t("projects.proposalDismissedToast"),
                            )
                        >
                            {tr!(i18n, "common.dismiss")}
                        </button>
                    </Show>
                </div>
            </div>

            // Triggering email summary line
            {trigger_subj.map(|subj| view! {
                <div class="text-xs text-muted flex items-center gap-2 flex-wrap">
                    <Icon kind=IconKind::Mail size=11 />
                    <span>{tr!(i18n, "projects.proposalTriggerEmailLabel")}{":"}</span>
                    <span class="font-medium text-secondary">{subj}</span>
                    {trigger_from.clone().filter(|f| !f.trim().is_empty()).map(|f| view! {
                        <span>{"("}{f}{")"}</span>
                    })}
                    {trigger_eid.clone().map(|eid| view! {
                        <A
                            href=format!("/inbox?email={eid}")
                            attr:class="btn btn-ghost btn-xs rounded-full"
                            attr:style="padding: 1px 6px;"
                        >
                            <Icon kind=IconKind::ExternalLink size=10 />
                            {tr!(i18n, "projects.openInInbox")}
                        </A>
                    })}
                </div>
            })}
            {trigger_snip.filter(|s| !s.trim().is_empty()).map(|snip| view! {
                <div class="text-xs text-muted" style="font-style: italic;">{snip}</div>
            })}

            // Draft Email concise preview box
            {draft_payload.map(|dp| {
                let to_disp = format_email_address_list(&dp.to);
                view! {
                    <div
                        class="p-2 flex-col gap-1 text-xs"
                        style="border-radius: var(--radius-sm); background: var(--bg-secondary); border: 1px solid var(--border-color);"
                    >
                        <div class="flex items-center gap-2 flex-wrap">
                            {dp.target_role.clone().filter(|r| !r.trim().is_empty()).map(|role| view! {
                                <span class="badge badge-info">{role}</span>
                            })}
                            {(!to_disp.is_empty()).then(|| view! {
                                <span class="text-secondary">
                                    <strong>{tr!(i18n, "inbox.composeTo")}{": "}</strong>
                                    {to_disp}
                                </span>
                            })}
                        </div>
                        {(!dp.subject.trim().is_empty()).then(|| view! {
                            <div class="font-medium text-primary">{dp.subject}</div>
                        })}
                        <div
                            class="text-secondary"
                            style="white-space: pre-wrap; max-height: 84px; overflow: hidden; text-overflow: ellipsis;"
                        >
                            {dp.body_markdown}
                        </div>
                    </div>
                }
            })}

            // Alert payload box
            {alert_payload.map(|ap| {
                let sev_cls = match ap.severity.trim().to_ascii_lowercase().as_str() {
                    "high" | "critical" => "badge badge-error",
                    "medium" | "warning" => "badge badge-warning",
                    _ => "badge badge-info",
                };
                view! {
                    <div
                        class="p-2 flex-col gap-1 text-xs"
                        style="border-radius: var(--radius-sm); background: var(--bg-secondary); border: 1px solid var(--border-color);"
                    >
                        <div class="flex items-center gap-2 flex-wrap">
                            {(!ap.severity.trim().is_empty()).then(|| view! {
                                <span class=sev_cls>{ap.severity}</span>
                            })}
                            <span class="text-primary">{ap.summary}</span>
                        </div>
                        {(!ap.recommended_action.trim().is_empty()).then(|| view! {
                            <div class="text-secondary">
                                <strong>{tr!(i18n, "projects.alertRecommendedAction")}{": "}</strong>
                                {ap.recommended_action}
                            </div>
                        })}
                    </div>
                }
            })}

            // Skill Update diff/proposed fields box
            {skill_update_payload.map(|sp| view! {
                <div
                    class="p-2 flex-col gap-1 text-xs"
                    style="border-radius: var(--radius-sm); background: var(--bg-secondary); border: 1px solid var(--border-color);"
                >
                    {sp.proposed_name.map(|n| view! {
                        <div>
                            <strong class="text-secondary">{tr!(i18n, "projects.skillUpdateNameLabel")}{": "}</strong>
                            <span class="text-primary">{n}</span>
                        </div>
                    })}
                    {sp.proposed_target_role_hint.map(|r| view! {
                        <div>
                            <strong class="text-secondary">{tr!(i18n, "projects.skillUpdateRoleLabel")}{": "}</strong>
                            <span class="text-primary">{r}</span>
                        </div>
                    })}
                    {sp.proposed_trigger_criteria.map(|t| view! {
                        <div>
                            <strong class="text-secondary">{tr!(i18n, "projects.skillUpdateTriggerLabel")}{": "}</strong>
                            <span class="text-primary" style="white-space: pre-wrap;">{t}</span>
                        </div>
                    })}
                    {sp.proposed_action_instructions.map(|instr| view! {
                        <div>
                            <strong class="text-secondary">{tr!(i18n, "projects.skillUpdateInstrLabel")}{": "}</strong>
                            <div
                                class="mt-1 p-2 text-primary"
                                style="border-radius: var(--radius-sm); background: var(--bg-tertiary); white-space: pre-wrap;"
                            >
                                {instr}
                            </div>
                        </div>
                    })}
                </div>
            })}

            <Show when=move || err_msg.get().is_some()>
                <div class="alert alert-error text-xs">{move || err_msg.get().unwrap_or_default()}</div>
            </Show>
        </div>
    }
}

/// Proposal Draft Review Modal (usable from both `Needs Review` and `ProjectDetailPanel`).
/// Renders live Outlook-accurate HTML preview inside a sandboxed `<iframe srcdoc=...>` (zero `inner_html`).
#[component]
pub fn ProposalDraftReviewModal(
    proposal: RwSignal<Option<ProjectProposalDto>>,
    on_mutated: Callback<Option<String>>,
    #[prop(optional)] on_open_project: Option<Callback<String>>,
) -> impl IntoView {
    let auth = use_auth();
    let i18n = use_i18n();
    let prefs = use_preferences();
    let undo_ctx = use_undo_send();

    let to_str = RwSignal::new(String::new());
    let cc_str = RwSignal::new(String::new());
    let subject = RwSignal::new(String::new());
    let body_md = RwSignal::new(String::new());
    let view_mode = RwSignal::new(DraftViewMode::Split);

    // Optional explicit Skill instructions refinement
    let update_instr_enabled = RwSignal::new(false);
    let updated_instr_text = RwSignal::new(String::new());
    let base_payload = RwSignal::new(Option::<DraftEmailProposalPayload>::None);

    let busy = RwSignal::new(false);
    let err_msg = RwSignal::new(Option::<String>::None);

    // Hydrate editable fields whenever a new proposal is opened
    Effect::new(move |_| {
        if let Some(prop) = proposal.get() {
            err_msg.set(None);
            busy.set(false);
            update_instr_enabled.set(false);
            updated_instr_text.set(String::new());
            view_mode.set(DraftViewMode::Split);

            let parsed = serde_json::from_value::<DraftEmailProposalPayload>(prop.payload.clone())
                .unwrap_or_else(|_| DraftEmailProposalPayload {
                    account_id: None,
                    mode: "compose".to_string(),
                    reply_to_email_id: None,
                    reference_thread_id: None,
                    to: Vec::new(),
                    cc: Vec::new(),
                    subject: prop.title.clone(),
                    body_markdown: String::new(),
                    target_role: None,
                });

            to_str.set(format_email_address_list(&parsed.to));
            cc_str.set(format_email_address_list(&parsed.cc));
            subject.set(parsed.subject.clone());
            body_md.set(parsed.body_markdown.clone());
            base_payload.set(Some(parsed));

            // Pre-load current Skill instructions if this proposal came from a Skill
            if let Some(skid) = prop.skill_id.clone() {
                let pid = prop.project_id.clone();
                let opened_prop_id = prop.id.clone();
                spawn_local(async move {
                    if let Ok(skills) =
                        api_get::<Vec<ProjectSkillDto>>(&format!("/projects/{pid}/skills")).await
                    {
                        if let Some(sk) = skills.into_iter().find(|s| s.id == skid) {
                            let still_same = proposal
                                .try_get_untracked()
                                .flatten()
                                .map(|p| p.id == opened_prop_id)
                                .unwrap_or(false);
                            if still_same
                                && updated_instr_text
                                    .try_get_untracked()
                                    .map(|t| t.is_empty())
                                    .unwrap_or(false)
                            {
                                updated_instr_text.set(sk.action_instructions);
                            }
                        }
                    }
                });
            }
        }
    });

    let execute_draft = move |mode: ExecuteProposalMode| {
        if !auth.can_write() || busy.get() {
            return;
        }
        let Some(prop) = proposal.get_untracked() else {
            return;
        };

        let edited_payload = if matches!(mode, ExecuteProposalMode::SaveDraft | ExecuteProposalMode::Send) {
            let parsed_to = parse_email_address_list(&to_str.get_untracked());
            if parsed_to.is_empty() {
                err_msg.set(Some(i18n.t("projects.draftValidationToRequired")));
                return;
            }
            let body = body_md.get_untracked();
            if body.trim().is_empty() {
                err_msg.set(Some(i18n.t("projects.draftValidationBodyRequired")));
                return;
            }
            let parsed_cc = parse_email_address_list(&cc_str.get_untracked());
            let mut next_payload = base_payload.get_untracked().unwrap_or(DraftEmailProposalPayload {
                account_id: None,
                mode: "compose".to_string(),
                reply_to_email_id: None,
                reference_thread_id: None,
                to: Vec::new(),
                cc: Vec::new(),
                subject: String::new(),
                body_markdown: String::new(),
                target_role: None,
            });
            next_payload.to = parsed_to;
            next_payload.cc = parsed_cc;
            next_payload.subject = subject.get_untracked().trim().to_string();
            next_payload.body_markdown = body;
            serde_json::to_value(next_payload).ok()
        } else {
            None
        };

        let updated_skill_instructions = if mode != ExecuteProposalMode::Dismiss
            && prop.skill_id.is_some()
            && update_instr_enabled.get_untracked()
        {
            let txt = updated_instr_text.get_untracked().trim().to_string();
            if txt.is_empty() { None } else { Some(txt) }
        } else {
            None
        };

        busy.set(true);
        err_msg.set(None);
        let prop_id = prop.id.clone();

        spawn_local(async move {
            let req = ExecuteProposalRequest {
                mode,
                edited_payload,
                updated_skill_instructions,
            };
            match api_post_json::<ProjectProposalDto, _>(
                &format!("/projects/proposals/{prop_id}/execute"),
                &req,
            )
            .await
            {
                Ok(executed) => {
                    // Hydrate global Undo Send banner if Send queued an undo-delayed outbound item
                    if mode == ExecuteProposalMode::Send {
                        let ref_id = executed.executed_ref.clone();
                        if let Ok(pending) = api_get::<Vec<PendingOutboundDto>>("/compose/pending").await {
                            let now_ms = js_sys::Date::now();
                            for p in pending
                                .into_iter()
                                .filter(|p| p.status == OutboundStatus::QueuedUndo)
                            {
                                let matches = ref_id.as_deref() == Some(p.pending_id.as_str())
                                    || ref_id.is_none();
                                if matches {
                                    let target_ms =
                                        chrono::DateTime::parse_from_rfc3339(&p.send_after_at)
                                            .map(|dt| dt.timestamp_millis() as f64)
                                            .unwrap_or(now_ms + 5000.0);
                                    let secs =
                                        (((target_ms - now_ms) / 1000.0).ceil().max(1.0)) as u32;
                                    let item = PendingUndoItem {
                                        pending_id: p.pending_id,
                                        subject: p.subject,
                                        send_after_ms: target_ms,
                                        undo_delay_secs: secs,
                                        status: "queued_undo".to_string(),
                                        error: None,
                                    };
                                    if undo_ctx.items.try_get_untracked().is_some() {
                                        undo_ctx.items.update(|list| {
                                            list.retain(|x| x.pending_id != item.pending_id);
                                            list.push(item);
                                        });
                                    }
                                }
                            }
                        }
                    }

                    if busy.try_get_untracked().is_some() {
                        busy.set(false);
                        proposal.set(None);
                        let toast = match mode {
                            ExecuteProposalMode::SaveDraft => i18n.t("projects.proposalDraftSavedToast"),
                            ExecuteProposalMode::Send => i18n.t("projects.proposalSentToast"),
                            ExecuteProposalMode::Dismiss => i18n.t("projects.proposalDismissedToast"),
                            _ => i18n.t("projects.proposalActionToast"),
                        };
                        on_mutated.run(Some(toast));
                    }
                }
                Err(e) => {
                    if busy.try_get_untracked().is_some() {
                        busy.set(false);
                        err_msg.set(Some(e));
                    }
                }
            }
        });
    };

    let preview_srcdoc = Signal::derive(move || {
        let html = render_outbound_preview_html(&body_md.get(), prefs.enable_sent_via_axiom.get());
        wrap_draft_preview_srcdoc(&html, &i18n.t("compose.outlookPreviewEmpty"))
    });

    view! {
        <Show when=move || proposal.get().is_some()>
            <div class="modal-backdrop-resp" on:click=move |_| proposal.set(None)>
                <div
                    class="modal-panel-resp glass-panel"
                    style="width: 980px; max-width: 96vw; max-height: 92vh; display: flex; flex-direction: column;"
                    on:click=move |ev| ev.stop_propagation()
                >
                    <div class="modal-header-resp">
                        <div class="flex items-center gap-2 flex-wrap min-w-0">
                            <Icon kind=IconKind::PenSquare size=17 style="color: var(--accent-primary);" />
                            <h3 class="m-0">{tr!(i18n, "projects.proposalDraftModalTitle")}</h3>
                            {move || proposal.get().map(|p| view! {
                                <span class="badge badge-warning">{format_confidence_pct(p.confidence)}</span>
                            })}
                        </div>
                        <button type="button" class="btn btn-ghost btn-sm" on:click=move |_| proposal.set(None)>
                            <Icon kind=IconKind::X size=16 />
                        </button>
                    </div>

                    <div
                        class="modal-body-resp flex-col gap-3"
                        style="padding: 1.25rem; overflow-y: auto; flex: 1;"
                    >
                        // Context card: Project, Skill, Rationale, Triggering Email, Delivery Mode Hint
                        {move || proposal.get().map(|p| {
                            let pid_c = p.project_id.clone();
                            let bp = base_payload.get();
                            let is_reply_hint = bp
                                .as_ref()
                                .map(|d| d.mode.eq_ignore_ascii_case("reply") && d.reply_to_email_id.is_some())
                                .unwrap_or(false);
                            let target_role = bp.and_then(|d| d.target_role).filter(|r| !r.trim().is_empty());

                            view! {
                                <div
                                    class="p-3 flex-col gap-2 text-xs"
                                    style="border-radius: var(--radius-md); background: var(--bg-tertiary); border: 1px solid var(--border-color);"
                                >
                                    <div class="flex items-center gap-2 flex-wrap">
                                        {p.project_name.clone().map(|pn| view! {
                                            <button
                                                type="button"
                                                class="badge badge-accent"
                                                style="border: none; cursor: pointer;"
                                                on:click=move |_| {
                                                    if let Some(cb) = on_open_project {
                                                        proposal.set(None);
                                                        cb.run(pid_c.clone());
                                                    }
                                                }
                                            >
                                                {pn}
                                            </button>
                                        })}
                                        {p.skill_name.clone().map(|sn| view! {
                                            <span class="badge badge-muted flex items-center gap-1">
                                                <Icon kind=IconKind::Zap size=11 />
                                                {tr!(i18n, "projects.proposalSkillLabel")}{": "}{sn}
                                            </span>
                                        })}
                                        {target_role.map(|role| view! {
                                            <span class="badge badge-info">
                                                {tr!(i18n, "projects.proposalTargetRoleLabel")}{": "}{role}
                                            </span>
                                        })}
                                    </div>

                                    {(!p.rationale.trim().is_empty()).then(|| view! {
                                        <p class="m-0 text-secondary" style="line-height: 1.45;">{p.rationale}</p>
                                    })}

                                    {p.trigger_email_subject.clone().map(|subj| view! {
                                        <div
                                            class="p-2 flex-col gap-1"
                                            style="border-radius: var(--radius-sm); background: var(--bg-secondary); border-left: 2px solid var(--accent-primary);"
                                        >
                                            <div class="flex items-center justify-between gap-2 flex-wrap">
                                                <span class="font-semibold text-primary flex items-center gap-1">
                                                    <Icon kind=IconKind::Mail size=11 />
                                                    {tr!(i18n, "projects.proposalTriggerEmailLabel")}{": "}{subj}
                                                </span>
                                                {p.trigger_email_id.clone().map(|eid| view! {
                                                    <A
                                                        href=format!("/inbox?email={eid}")
                                                        attr:class="btn btn-ghost btn-xs rounded-full"
                                                    >
                                                        <Icon kind=IconKind::ExternalLink size=11 />
                                                        {tr!(i18n, "projects.openInInbox")}
                                                    </A>
                                                })}
                                            </div>
                                            {p.trigger_email_from.clone().filter(|f| !f.trim().is_empty()).map(|f| view! {
                                                <div class="text-muted">{f}</div>
                                            })}
                                            {p.trigger_email_snippet.clone().filter(|s| !s.trim().is_empty()).map(|snip| view! {
                                                <div class="text-secondary">{snip}</div>
                                            })}
                                        </div>
                                    })}

                                    <div class="text-muted flex items-center gap-1">
                                        <Icon kind=IconKind::Info size=11 />
                                        <span>
                                            {if is_reply_hint {
                                                i18n.t("projects.draftModeReplyHint")
                                            } else {
                                                i18n.t("projects.draftModeComposeHint")
                                            }}
                                        </span>
                                    </div>
                                </div>
                            }
                        })}

                        <Show when=move || err_msg.get().is_some()>
                            <div class="alert alert-error flex items-center justify-between gap-2 text-xs">
                                <span>{move || err_msg.get().unwrap_or_default()}</span>
                                <button type="button" class="btn btn-ghost btn-xs" on:click=move |_| err_msg.set(None)>
                                    <Icon kind=IconKind::X size=12 />
                                </button>
                            </div>
                        </Show>

                        // Editable To / Cc / Subject
                        <div class="flex gap-3 flex-wrap">
                            <div class="flex-col gap-1" style="flex: 1; min-width: 220px;">
                                <label class="text-xs font-semibold text-secondary">{tr!(i18n, "inbox.composeTo")}</label>
                                <input
                                    type="text"
                                    class="form-input"
                                    disabled=move || !auth.can_write()
                                    prop:value=move || to_str.get()
                                    on:input=move |ev| to_str.set(event_target_value(&ev))
                                />
                            </div>
                            <div class="flex-col gap-1" style="flex: 1; min-width: 220px;">
                                <label class="text-xs font-semibold text-secondary">{tr!(i18n, "inbox.composeCc")}</label>
                                <input
                                    type="text"
                                    class="form-input"
                                    disabled=move || !auth.can_write()
                                    prop:value=move || cc_str.get()
                                    on:input=move |ev| cc_str.set(event_target_value(&ev))
                                />
                            </div>
                        </div>

                        <div class="flex-col gap-1">
                            <label class="text-xs font-semibold text-secondary">{tr!(i18n, "inbox.composeSubject")}</label>
                            <input
                                type="text"
                                class="form-input"
                                disabled=move || !auth.can_write()
                                prop:value=move || subject.get()
                                on:input=move |ev| subject.set(event_target_value(&ev))
                            />
                        </div>

                        // Body Markdown Editor + Live Outlook-Accurate Sandboxed HTML Preview
                        <div class="flex-col gap-2">
                            <div class="flex items-center justify-between gap-2 flex-wrap">
                                <label class="text-xs font-semibold text-secondary m-0">
                                    {tr!(i18n, "compose.bodyMarkdown")}
                                </label>
                                <div class="pill-group">
                                    <button
                                        type="button"
                                        class=move || if view_mode.get() == DraftViewMode::Edit { "pill-btn active" } else { "pill-btn" }
                                        on:click=move |_| view_mode.set(DraftViewMode::Edit)
                                    >
                                        <Icon kind=IconKind::Edit size=11 />
                                        {tr!(i18n, "projects.draftViewEdit")}
                                    </button>
                                    <button
                                        type="button"
                                        class=move || if view_mode.get() == DraftViewMode::Split { "pill-btn active" } else { "pill-btn" }
                                        on:click=move |_| view_mode.set(DraftViewMode::Split)
                                    >
                                        <Icon kind=IconKind::Columns size=11 />
                                        {tr!(i18n, "projects.draftViewSplit")}
                                    </button>
                                    <button
                                        type="button"
                                        class=move || if view_mode.get() == DraftViewMode::Preview { "pill-btn active" } else { "pill-btn" }
                                        on:click=move |_| view_mode.set(DraftViewMode::Preview)
                                    >
                                        <Icon kind=IconKind::Eye size=11 />
                                        {tr!(i18n, "projects.draftViewPreview")}
                                    </button>
                                </div>
                            </div>

                            <div style="display: flex; flex-wrap: wrap; gap: 0.75rem; align-items: stretch;">
                                <Show when=move || view_mode.get() != DraftViewMode::Preview>
                                    <div class="flex-col gap-1" style="flex: 1; min-width: 280px;">
                                        <textarea
                                            class="form-input"
                                            rows="10"
                                            style="min-height: 230px; font-family: inherit; line-height: 1.5;"
                                            placeholder=move || i18n.t("inbox.composeBody")
                                            disabled=move || !auth.can_write()
                                            prop:value=move || body_md.get()
                                            on:input=move |ev| body_md.set(event_target_value(&ev))
                                        />
                                        <Show when=move || prefs.enable_sent_via_axiom.get()>
                                            <div
                                                class="flex items-center justify-between gap-2 px-3 py-1 text-xs flex-wrap"
                                                style="background: var(--bg-tertiary); border: 1px dashed var(--border-color); border-radius: var(--radius-sm); font-size: 11px; color: var(--text-muted);"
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
                                                <span style="opacity: 0.8;">{tr!(i18n, "compose.footerIncludedNote")}</span>
                                            </div>
                                        </Show>
                                    </div>
                                </Show>

                                <Show when=move || view_mode.get() != DraftViewMode::Edit>
                                    <div class="flex-col gap-1" style="flex: 1; min-width: 280px;">
                                        <iframe
                                            class="w-full"
                                            style="min-height: 230px; height: 100%; border: 1px solid var(--border-color); border-radius: var(--radius-sm); background: #ffffff;"
                                            sandbox="allow-popups allow-popups-to-escape-sandbox"
                                            srcdoc=move || preview_srcdoc.get()
                                        />
                                    </div>
                                </Show>
                            </div>
                        </div>

                        // Optional explicit "Update Skill instructions" refinement (no hidden LLM rewrite)
                        <Show when=move || {
                            auth.can_write()
                                && proposal.get().and_then(|p| p.skill_id).is_some()
                        }>
                            <div
                                class="p-3 flex-col gap-2"
                                style="border-radius: var(--radius-md); background: var(--bg-tertiary); border: 1px solid var(--border-color);"
                            >
                                <label class="flex items-center gap-2 text-xs font-semibold text-secondary cursor-pointer">
                                    <input
                                        type="checkbox"
                                        prop:checked=move || update_instr_enabled.get()
                                        on:change=move |ev| update_instr_enabled.set(event_target_checked(&ev))
                                    />
                                    <Icon kind=IconKind::Zap size=12 style="color: var(--accent-primary);" />
                                    <span>{tr!(i18n, "projects.updateSkillInstrToggle")}</span>
                                </label>
                                <Show when=move || update_instr_enabled.get()>
                                    <textarea
                                        class="form-input"
                                        rows="3"
                                        placeholder=move || i18n.t("projects.updateSkillInstrPlaceholder")
                                        prop:value=move || updated_instr_text.get()
                                        on:input=move |ev| updated_instr_text.set(event_target_value(&ev))
                                    />
                                </Show>
                            </div>
                        </Show>
                    </div>

                    <div class="modal-footer-resp flex items-center justify-between gap-2 flex-wrap">
                        <div>
                            <Show when=move || auth.can_write()>
                                <button
                                    type="button"
                                    class="btn btn-outline-danger btn-sm rounded-full"
                                    disabled=move || busy.get()
                                    on:click=move |_| execute_draft(ExecuteProposalMode::Dismiss)
                                >
                                    <Icon kind=IconKind::X size=13 />
                                    {tr!(i18n, "common.dismiss")}
                                </button>
                            </Show>
                        </div>

                        <div class="flex items-center gap-2 flex-wrap">
                            <button
                                type="button"
                                class="btn btn-ghost btn-sm rounded-full"
                                on:click=move |_| proposal.set(None)
                            >
                                {tr!(i18n, "common.close")}
                            </button>
                            <Show when=move || auth.can_write()>
                                <button
                                    type="button"
                                    class="btn btn-secondary btn-sm rounded-full"
                                    disabled=move || busy.get()
                                    on:click=move |_| execute_draft(ExecuteProposalMode::SaveDraft)
                                >
                                    <Icon kind=IconKind::Save size=14 />
                                    {tr!(i18n, "projects.saveToOutlookDraftsBtn")}
                                </button>
                                <button
                                    type="button"
                                    class="btn btn-primary btn-sm rounded-full"
                                    disabled=move || busy.get()
                                    on:click=move |_| execute_draft(ExecuteProposalMode::Send)
                                >
                                    <Icon kind=IconKind::Send size=14 />
                                    {tr!(i18n, "projects.sendWithUndoBtn")}
                                </button>
                            </Show>
                        </div>
                    </div>
                </div>
            </div>
        </Show>
    }
}
