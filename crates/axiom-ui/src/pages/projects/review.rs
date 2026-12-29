use crate::api::{api_delete, api_get, api_post_json, api_put_json, format_tr_datetime};
use crate::components::select::{CustomSelect, SelectOption};
use crate::context::use_auth;
use crate::i18n::use_i18n;
use crate::icons::{Icon, IconKind};
use crate::pages::projects::skills::{
    skill_action_type_label, Milestone2ProposalCard, ProposalDraftReviewModal,
};
use crate::pages::projects::{
    format_confidence_pct, link_source_label, priority_badge_class, priority_label,
    subtask_kind_label, InlineEmailPreviewBody,
};
use axiom_shared::projects::{
    ApplyProposalRequest, BulkApproveResponse, BulkApproveReviewRequest, MergeProjectRequest,
    MergeSubtaskRequest, ProjectBriefUpdateProposalPayload, ProjectDetailDto, ProjectProposalDto,
    ProjectReviewQueueDto, ProjectSkillDto, ProjectStakeholderDto, ProjectStatus,
    ProjectSubtaskDto, ProjectSummaryDto, ProposalM1Action, ProposalType, ReviewDecisionAction,
    ReviewDecisionRequest, ReviewLinkAction, ReviewLinkRequest, ReviewSkillAction,
    ReviewSkillRequest, SubtaskStatus, SubtaskUpdateProposalPayload, UpdateProjectRequest,
    UpdateSubtaskRequest, UpsertStakeholderRequest,
};
use leptos::prelude::*;
use serde_json::Value;
use std::collections::HashSet;
use wasm_bindgen_futures::spawn_local;

#[component]
pub fn ReviewQueuePanel(
    queue: RwSignal<ProjectReviewQueueDto>,
    all_projects: RwSignal<Vec<ProjectSummaryDto>>,
    on_mutated: Callback<Option<String>>,
    on_open_project: Callback<String>,
) -> impl IntoView {
    let auth = use_auth();
    let i18n = use_i18n();

    let busy = RwSignal::new(false);
    let local_error = RwSignal::new(Option::<String>::None);

    // Inline Rename state for Suggested Projects & Subtasks
    let renaming_proj = RwSignal::new(Option::<(String, String)>::None);
    let merging_proj = RwSignal::new(Option::<String>::None);
    let merge_proj_target = RwSignal::new(String::new());

    let renaming_sub = RwSignal::new(Option::<(String, String, String)>::None); // (pid, sid, title)
    let merging_sub = RwSignal::new(Option::<(String, String)>::None); // (pid, sid)
    let merge_sub_options = RwSignal::new(Vec::<SelectOption>::new());
    let merge_sub_target = RwSignal::new(String::new());

    // Inline Move state for Pending Email Links
    let moving_link_id = RwSignal::new(Option::<String>::None);
    let move_target_pid = RwSignal::new(String::new());
    let move_target_sid = RwSignal::new(String::new());
    let move_subtask_opts = RwSignal::new(Vec::<SelectOption>::new());
    let expanded_links = RwSignal::new(HashSet::<String>::new());

    // Inline Edit state for Discovered Stakeholders
    let editing_sh_id = RwSignal::new(Option::<String>::None);
    let sh_edit_email = RwSignal::new(String::new());
    let sh_edit_name = RwSignal::new(String::new());
    let sh_edit_org = RwSignal::new(String::new());
    let sh_edit_role = RwSignal::new(String::new());

    // Proposal Draft Review Modal state
    let active_draft_proposal = RwSignal::new(Option::<ProjectProposalDto>::None);

    // Load subtasks when move target project changes
    Effect::new(move |_| {
        let pid = move_target_pid.get();
        if pid.trim().is_empty() {
            move_subtask_opts.set(Vec::new());
            move_target_sid.set(String::new());
            return;
        }
        spawn_local(async move {
            if let Ok(detail) = api_get::<ProjectDetailDto>(&format!("/projects/{pid}")).await {
                if move_target_pid.try_get_untracked().as_deref() == Some(pid.as_str()) {
                    let mut opts = vec![SelectOption::new("", i18n.t("projects.generalBucket"))];
                    for s in detail
                        .subtasks
                        .into_iter()
                        .filter(|s| s.status != SubtaskStatus::Archived)
                    {
                        opts.push(SelectOption::new(s.id, s.title));
                    }
                    move_subtask_opts.set(opts);
                    move_target_sid.set(String::new());
                }
            }
        });
    });

    let bulk_approve_high_conf = move |_| {
        if !auth.can_write() || busy.get() {
            return;
        }
        busy.set(true);
        local_error.set(None);
        spawn_local(async move {
            let req = BulkApproveReviewRequest {
                min_confidence: Some(0.80),
                ..Default::default()
            };
            match api_post_json::<BulkApproveResponse, _>("/projects/review-queue/bulk-approve", &req)
                .await
            {
                Ok(res) => {
                    if busy.try_get_untracked().is_some() {
                        busy.set(false);
                        on_mutated.run(Some(i18n.tf("projects.bulkApprovedToast", &[
                            ("count", &res.total_approved.to_string()),
                        ])));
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

    let review_project = move |pid: String, action: ReviewDecisionAction| {
        if !auth.can_write() || busy.get() {
            return;
        }
        busy.set(true);
        local_error.set(None);
        spawn_local(async move {
            let req = ReviewDecisionRequest { action };
            match api_post_json::<Value, _>(&format!("/projects/{pid}/review"), &req).await {
                Ok(_) => {
                    if busy.try_get_untracked().is_some() {
                        busy.set(false);
                        on_mutated.run(Some(i18n.t("projects.reviewSavedToast")));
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

    let submit_rename_project = move |pid: String, new_name: String| {
        if !auth.can_write() || busy.get() {
            return;
        }
        let trimmed = new_name.trim().to_string();
        if trimmed.is_empty() {
            return;
        }
        busy.set(true);
        local_error.set(None);
        spawn_local(async move {
            let req = UpdateProjectRequest {
                name: Some(trimmed),
                status: Some(ProjectStatus::Active),
                ..Default::default()
            };
            match api_put_json::<ProjectSummaryDto, _>(&format!("/projects/{pid}"), &req).await {
                Ok(_) => {
                    let _ = api_post_json::<Value, _>(
                        &format!("/projects/{pid}/review"),
                        &ReviewDecisionRequest {
                            action: ReviewDecisionAction::Approve,
                        },
                    )
                    .await;
                    if busy.try_get_untracked().is_some() {
                        busy.set(false);
                        renaming_proj.set(None);
                        on_mutated.run(Some(i18n.t("projects.reviewSavedToast")));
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

    let submit_merge_project = move |src_pid: String| {
        if !auth.can_write() || busy.get() {
            return;
        }
        let target_pid = merge_proj_target.get_untracked().trim().to_string();
        if target_pid.is_empty() || target_pid == src_pid {
            return;
        }
        busy.set(true);
        local_error.set(None);
        spawn_local(async move {
            let req = MergeProjectRequest {
                target_project_id: target_pid,
            };
            match api_post_json::<ProjectSummaryDto, _>(&format!("/projects/{src_pid}/merge"), &req)
                .await
            {
                Ok(_) => {
                    if busy.try_get_untracked().is_some() {
                        busy.set(false);
                        merging_proj.set(None);
                        on_mutated.run(Some(i18n.t("projects.mergedToast")));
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

    let review_subtask = move |pid: String, sid: String, action: ReviewDecisionAction| {
        if !auth.can_write() || busy.get() {
            return;
        }
        busy.set(true);
        local_error.set(None);
        spawn_local(async move {
            let req = ReviewDecisionRequest { action };
            match api_post_json::<Value, _>(&format!("/projects/{pid}/subtasks/{sid}/review"), &req)
                .await
            {
                Ok(_) => {
                    if busy.try_get_untracked().is_some() {
                        busy.set(false);
                        on_mutated.run(Some(i18n.t("projects.reviewSavedToast")));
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

    let submit_rename_subtask = move |pid: String, sid: String, new_title: String| {
        if !auth.can_write() || busy.get() {
            return;
        }
        let trimmed = new_title.trim().to_string();
        if trimmed.is_empty() {
            return;
        }
        busy.set(true);
        local_error.set(None);
        spawn_local(async move {
            let req = UpdateSubtaskRequest {
                title: Some(trimmed),
                status: Some(SubtaskStatus::Active),
                ..Default::default()
            };
            match api_put_json::<ProjectSubtaskDto, _>(
                &format!("/projects/{pid}/subtasks/{sid}"),
                &req,
            )
            .await
            {
                Ok(_) => {
                    let _ = api_post_json::<Value, _>(
                        &format!("/projects/{pid}/subtasks/{sid}/review"),
                        &ReviewDecisionRequest {
                            action: ReviewDecisionAction::Approve,
                        },
                    )
                    .await;
                    if busy.try_get_untracked().is_some() {
                        busy.set(false);
                        renaming_sub.set(None);
                        on_mutated.run(Some(i18n.t("projects.reviewSavedToast")));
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

    let open_merge_subtask = move |pid: String, sid: String| {
        merging_sub.set(Some((pid.clone(), sid.clone())));
        merge_sub_target.set(String::new());
        merge_sub_options.set(Vec::new());
        spawn_local(async move {
            if let Ok(d) = api_get::<ProjectDetailDto>(&format!("/projects/{pid}")).await {
                if merging_sub.try_get_untracked().flatten().as_ref()
                    == Some(&(pid.clone(), sid.clone()))
                {
                    let opts: Vec<SelectOption> = d
                        .subtasks
                        .into_iter()
                        .filter(|s| s.id != sid && s.status != SubtaskStatus::Archived)
                        .map(|s| SelectOption::new(s.id, s.title))
                        .collect();
                    merge_sub_options.set(opts);
                }
            }
        });
    };

    let submit_merge_subtask = move |pid: String, src_sid: String| {
        if !auth.can_write() || busy.get() {
            return;
        }
        let target_sid = merge_sub_target.get_untracked().trim().to_string();
        if target_sid.is_empty() || target_sid == src_sid {
            return;
        }
        busy.set(true);
        local_error.set(None);
        spawn_local(async move {
            let req = MergeSubtaskRequest {
                target_subtask_id: target_sid,
            };
            match api_post_json::<ProjectSubtaskDto, _>(
                &format!("/projects/{pid}/subtasks/{src_sid}/merge"),
                &req,
            )
            .await
            {
                Ok(_) => {
                    if busy.try_get_untracked().is_some() {
                        busy.set(false);
                        merging_sub.set(None);
                        on_mutated.run(Some(i18n.t("projects.subtaskMergedToast")));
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

    let apply_proposal = move |prop_id: String, action: ProposalM1Action| {
        if !auth.can_write() || busy.get() {
            return;
        }
        busy.set(true);
        local_error.set(None);
        spawn_local(async move {
            let req = ApplyProposalRequest { action };
            match api_post_json::<ProjectProposalDto, _>(
                &format!("/projects/proposals/{prop_id}/apply"),
                &req,
            )
            .await
            {
                Ok(_) => {
                    if busy.try_get_untracked().is_some() {
                        busy.set(false);
                        on_mutated.run(Some(i18n.t("projects.proposalActionToast")));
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

    let review_link = move |link_id: String,
                            action: ReviewLinkAction,
                            target_pid: Option<String>,
                            target_sid: Option<String>| {
        if !auth.can_write() || busy.get() {
            return;
        }
        busy.set(true);
        local_error.set(None);
        spawn_local(async move {
            let req = ReviewLinkRequest {
                action,
                target_project_id: target_pid,
                target_subtask_id: target_sid,
            };
            match api_post_json::<Value, _>(&format!("/projects/links/{link_id}/review"), &req)
                .await
            {
                Ok(_) => {
                    if busy.try_get_untracked().is_some() {
                        busy.set(false);
                        moving_link_id.set(None);
                        on_mutated.run(Some(i18n.t("projects.reviewSavedToast")));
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

    let approve_stakeholder = move |sid: String, email_address: String| {
        if !auth.can_write() || busy.get() {
            return;
        }
        busy.set(true);
        local_error.set(None);
        spawn_local(async move {
            let req = UpsertStakeholderRequest {
                email_address,
                approve: Some(true),
                ..Default::default()
            };
            match api_put_json::<ProjectStakeholderDto, _>(
                &format!("/projects/stakeholders/{sid}"),
                &req,
            )
            .await
            {
                Ok(_) => {
                    if busy.try_get_untracked().is_some() {
                        busy.set(false);
                        on_mutated.run(Some(i18n.t("projects.reviewSavedToast")));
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

    let save_and_approve_stakeholder = move |sid: String| {
        if !auth.can_write() || busy.get() {
            return;
        }
        let email = sh_edit_email.get_untracked().trim().to_string();
        if email.is_empty() {
            return;
        }
        let req = UpsertStakeholderRequest {
            email_address: email,
            display_name: Some(sh_edit_name.get_untracked().trim().to_string()),
            organization: Some(sh_edit_org.get_untracked().trim().to_string()),
            role_label: Some(sh_edit_role.get_untracked().trim().to_string()),
            notes: None,
            reference_thread_id: None,
            approve: Some(true),
        };
        busy.set(true);
        local_error.set(None);
        spawn_local(async move {
            match api_put_json::<ProjectStakeholderDto, _>(
                &format!("/projects/stakeholders/{sid}"),
                &req,
            )
            .await
            {
                Ok(_) => {
                    if busy.try_get_untracked().is_some() {
                        busy.set(false);
                        editing_sh_id.set(None);
                        on_mutated.run(Some(i18n.t("projects.stakeholderSavedToast")));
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

    let dismiss_stakeholder = move |sid: String| {
        if !auth.can_write() || busy.get() {
            return;
        }
        busy.set(true);
        local_error.set(None);
        spawn_local(async move {
            match api_delete::<Value>(&format!("/projects/stakeholders/{sid}")).await {
                Ok(_) => {
                    if busy.try_get_untracked().is_some() {
                        busy.set(false);
                        on_mutated.run(Some(i18n.t("projects.stakeholderDeletedToast")));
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

    crate::context::bind_escape_close(
        Signal::derive(move || {
            renaming_proj.get().is_some()
                || renaming_sub.get().is_some()
                || editing_sh_id.get().is_some()
        }),
        Callback::new(move |_| {
            renaming_proj.set(None);
            renaming_sub.set(None);
            editing_sh_id.set(None);
        }),
    );

    view! {
        <div class="flex-col gap-4">
            // Top Summary & Bulk Approve High-Confidence Bar
            <div class="glass-panel p-4 flex items-center justify-between gap-3 flex-wrap">
                <div class="flex-col gap-1">
                    <h3 class="m-0 flex items-center gap-2">
                        <Icon kind=IconKind::ShieldAlert size=17 style="color: var(--warning);" />
                        {tr!(i18n, "projects.reviewQueueTitle")}
                    </h3>
                    <p class="text-xs text-secondary m-0">
                        {tr!(i18n, "projects.reviewQueueDesc")}
                    </p>
                </div>

                <Show when=move || { auth.can_write() && queue.get().total_count > 0 }>
                    <button
                        type="button"
                        class="btn btn-primary btn-sm rounded-full"
                        disabled=move || busy.get()
                        on:click=bulk_approve_high_conf
                    >
                        {tr!(i18n, "projects.approveHighConfBtn")}
                    </button>
                </Show>
            </div>

            <Show when=move || local_error.get().is_some()>
                <div class="alert alert-error flex items-center justify-between gap-2">
                    <span>{move || local_error.get().unwrap_or_default()}</span>
                    <button type="button" class="btn btn-ghost btn-xs" on:click=move |_| local_error.set(None)>
                        <Icon kind=IconKind::X size=13 />
                    </button>
                </div>
            </Show>

            {move || {
                let q = queue.get();
                let mut m2_proposals: Vec<ProjectProposalDto> = Vec::new();
                let mut m1_proposals: Vec<ProjectProposalDto> = Vec::new();
                for prop in q.proposals {
                    match prop.proposal_type {
                        ProposalType::DraftEmail
                        | ProposalType::Alert
                        | ProposalType::SkillUpdate => m2_proposals.push(prop),
                        ProposalType::SubtaskUpdate | ProposalType::ProjectBriefUpdate => {
                            m1_proposals.push(prop)
                        }
                    }
                }

                if m2_proposals.is_empty()
                    && q.suggested_skills.is_empty()
                    && q.suggested_projects.is_empty()
                    && q.suggested_subtasks.is_empty()
                    && m1_proposals.is_empty()
                    && q.pending_links.is_empty()
                    && q.pending_stakeholders.is_empty()
                {
                    return view! {
                        <div class="glass-panel p-8 text-center flex-col items-center gap-2">
                            <Icon kind=IconKind::CheckCircle size=28 style="color: var(--success);" />
                            <strong class="text-sm">{tr!(i18n, "projects.reviewEmptyTitle")}</strong>
                            <p class="text-xs text-muted m-0">{tr!(i18n, "projects.reviewEmptyDesc")}</p>
                        </div>
                    }.into_any();
                }

                let has_suggested = !q.suggested_projects.is_empty() || !q.suggested_subtasks.is_empty();

                view! {
                    <div class="flex-col gap-5">
                        // Section 0 (Top Priority): Proposed Actions & Drafts (Milestone 2)
                        {(!m2_proposals.is_empty()).then(|| view! {
                            <div
                                class="glass-panel p-4 flex-col gap-3"
                                style="border-left: 3px solid var(--accent-primary);"
                            >
                                <h4 class="m-0 text-sm font-semibold flex items-center gap-2">
                                    <Icon kind=IconKind::Zap size=15 style="color: var(--accent-primary);" />
                                    {tr!(i18n, "projects.reviewSectionActionsDrafts")}
                                    <span class="badge badge-warning">{m2_proposals.len()}</span>
                                </h4>
                                {m2_proposals.into_iter().map(|prop| view! {
                                    <Milestone2ProposalCard
                                        proposal=prop
                                        show_project_badge=true
                                        on_review_draft=Callback::new(move |p| active_draft_proposal.set(Some(p)))
                                        on_mutated=on_mutated
                                        on_open_project=on_open_project
                                    />
                                }).collect_view()}
                            </div>
                        })}

                        // Section 0b: Suggested Skills (Milestone 2)
                        {(!q.suggested_skills.is_empty()).then(|| view! {
                            <div class="glass-panel p-4 flex-col gap-3">
                                <h4 class="m-0 text-sm font-semibold flex items-center gap-2">
                                    <Icon kind=IconKind::Sparkles size=15 style="color: var(--accent-primary);" />
                                    {tr!(i18n, "projects.reviewSectionSkills")}
                                    <span class="badge badge-warning">{q.suggested_skills.len()}</span>
                                </h4>
                                {q.suggested_skills.into_iter().map(|sk| {
                                    let sid_app = StoredValue::new(sk.id.clone());
                                    let sid_rej = StoredValue::new(sk.id.clone());
                                    let pid_open = sk.project_id.clone();
                                    let action_lbl = skill_action_type_label(i18n, sk.action_type);
                                    let min_pct = (sk.min_confidence.clamp(0.0, 1.0) * 100.0).round() as i64;

                                    view! {
                                        <div
                                            class="p-3 flex-col gap-2"
                                            style="border-radius: var(--radius-md); background: var(--bg-tertiary); border: 1px solid var(--border-color);"
                                        >
                                            <div class="flex items-start justify-between gap-2 flex-wrap">
                                                <div class="flex-col gap-1 min-w-0" style="flex: 1;">
                                                    <div class="flex items-center gap-2 flex-wrap">
                                                        {sk.project_name.clone().map(|pn| {
                                                            let pid_c = pid_open.clone();
                                                            view! {
                                                                <button
                                                                    type="button"
                                                                    class="badge badge-accent"
                                                                    style="border: none; cursor: pointer;"
                                                                    on:click=move |_| {
                                                                        if let Some(pid) = pid_c.clone() {
                                                                            on_open_project.run(pid);
                                                                        }
                                                                    }
                                                                >
                                                                    {pn}
                                                                </button>
                                                            }
                                                        })}
                                                        <strong class="text-sm">{sk.name}</strong>
                                                        <span class="badge badge-accent">{action_lbl}</span>
                                                        {sk.target_role_hint.clone().filter(|r| !r.trim().is_empty()).map(|role| view! {
                                                            <span class="badge badge-info">
                                                                {tr!(i18n, "projects.skillTargetRoleLabel")}{": "}{role}
                                                            </span>
                                                        })}
                                                        <span class="badge badge-muted">
                                                            {i18n.tf("projects.skillMinConfBadge", &[("pct", &min_pct.to_string())])}
                                                        </span>
                                                    </div>
                                                    {(!sk.description.trim().is_empty()).then(|| view! {
                                                        <p class="text-xs text-secondary m-0">{sk.description}</p>
                                                    })}
                                                </div>

                                                <Show when=move || auth.can_write()>
                                                    <div class="flex items-center gap-1 flex-shrink-0">
                                                        <button
                                                            type="button"
                                                            class="btn btn-primary btn-xs rounded-full"
                                                            disabled=move || busy.get()
                                                            on:click=move |_| review_skill(sid_app.get_value(), ReviewSkillAction::Activate)
                                                        >
                                                            {tr!(i18n, "projects.skillApproveActivateBtn")}
                                                        </button>
                                                        <button
                                                            type="button"
                                                            class="btn btn-outline-danger btn-xs rounded-full"
                                                            disabled=move || busy.get()
                                                            on:click=move |_| review_skill(sid_rej.get_value(), ReviewSkillAction::Reject)
                                                        >
                                                            {tr!(i18n, "common.dismiss")}
                                                        </button>
                                                    </div>
                                                </Show>
                                            </div>

                                            <div
                                                class="p-2 flex-col gap-1 text-xs"
                                                style="border-radius: var(--radius-sm); background: var(--bg-secondary);"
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
                                        </div>
                                    }
                                }).collect_view()}
                            </div>
                        })}

                        // Section 1: Suggested Projects & Subtasks
                        {has_suggested.then(|| view! {
                            <div class="glass-panel p-4 flex-col gap-3">
                                <h4 class="m-0 text-sm font-semibold flex items-center gap-2">
                                    <Icon kind=IconKind::Folder size=15 style="color: var(--accent-primary);" />
                                    {tr!(i18n, "projects.reviewSectionSuggested")}
                                    <span class="badge badge-warning">
                                        {q.suggested_projects.len() + q.suggested_subtasks.len()}
                                    </span>
                                </h4>

                                // Suggested Projects
                                {q.suggested_projects.into_iter().map(|proj| {
                                    let pid_open = proj.id.clone();
                                    let pid_app = StoredValue::new(proj.id.clone());
                                    let pid_rej = StoredValue::new(proj.id.clone());
                                    let pid_ren_open = StoredValue::new(proj.id.clone());
                                    let pid_mrg_open = StoredValue::new(proj.id.clone());
                                    let pid_mrg_chk = proj.id.clone();
                                    let pid_mrg_sub = StoredValue::new(proj.id.clone());
                                    let pid_mrg_filter = StoredValue::new(proj.id.clone());
                                    let orig_name = StoredValue::new(proj.name.clone());
                                    let color = proj.color.clone();

                                    view! {
                                        <div
                                            class="p-3 flex-col gap-2"
                                            style="border-radius: var(--radius-md); background: var(--bg-tertiary); border: 1px solid var(--border-color);"
                                        >
                                            <div class="flex items-start justify-between gap-2 flex-wrap">
                                                <div class="flex-col gap-1 min-w-0" style="flex: 1;">
                                                    <div class="flex items-center gap-2 flex-wrap">
                                                        <span style=format!("width: 10px; height: 10px; border-radius: 50%; background: {color};") />
                                                        <button
                                                            type="button"
                                                            class="btn btn-ghost btn-xs p-0 font-semibold text-sm"
                                                            style="color: var(--text-primary);"
                                                            on:click=move |_| on_open_project.run(pid_open.clone())
                                                        >
                                                            {proj.name}
                                                        </button>
                                                        <span class="badge badge-warning">{tr!(i18n, "projects.suggestedProjectBadge")}</span>
                                                        <span class="badge badge-muted">{format_confidence_pct(proj.confidence)}</span>
                                                    </div>
                                                    {(!proj.description.trim().is_empty()).then(|| view! {
                                                        <p class="text-xs text-secondary m-0">{proj.description}</p>
                                                    })}
                                                    {(!proj.ai_rationale.trim().is_empty()).then(|| view! {
                                                        <p class="text-xs text-muted m-0">{proj.ai_rationale}</p>
                                                    })}
                                                </div>

                                                <Show when=move || auth.can_write()>
                                                    <div class="flex items-center gap-1 flex-wrap">
                                                        <button
                                                            type="button"
                                                            class="btn btn-primary btn-xs rounded-full"
                                                            disabled=move || busy.get()
                                                            on:click=move |_| review_project(pid_app.get_value(), ReviewDecisionAction::Approve)
                                                        >
                                                            {tr!(i18n, "projects.acceptBtn")}
                                                        </button>
                                                        <button
                                                            type="button"
                                                            class="btn btn-secondary btn-xs rounded-full"
                                                            on:click=move |_| renaming_proj.set(Some((pid_ren_open.get_value(), orig_name.get_value())))
                                                        >
                                                            {tr!(i18n, "projects.renameBtn")}
                                                        </button>
                                                        <button
                                                            type="button"
                                                            class="btn btn-secondary btn-xs rounded-full"
                                                            on:click=move |_| {
                                                                merge_proj_target.set(String::new());
                                                                merging_proj.set(Some(pid_mrg_open.get_value()));
                                                            }
                                                        >
                                                            {tr!(i18n, "projects.mergeBtn")}
                                                        </button>
                                                        <button
                                                            type="button"
                                                            class="btn btn-outline-danger btn-xs rounded-full"
                                                            disabled=move || busy.get()
                                                            on:click=move |_| review_project(pid_rej.get_value(), ReviewDecisionAction::Reject)
                                                        >
                                                            {tr!(i18n, "common.dismiss")}
                                                        </button>
                                                    </div>
                                                </Show>
                                            </div>

                                            // Inline Merge
                                            <Show when=move || merging_proj.get().as_deref() == Some(pid_mrg_chk.as_str())>
                                                <div class="flex items-center gap-2 flex-wrap pt-1">
                                                    <CustomSelect
                                                        compact=true
                                                        style="flex: 1; min-width: 200px;"
                                                        placeholder=Signal::derive(move || i18n.t("projects.selectTargetProject"))
                                                        options=Signal::derive(move || {
                                                            let self_id = pid_mrg_filter.get_value();
                                                            all_projects
                                                                .get()
                                                                .into_iter()
                                                                .filter(|p| p.id != self_id && p.status != ProjectStatus::Archived)
                                                                .map(|p| SelectOption::new(p.id, p.name))
                                                                .collect()
                                                        })
                                                        value=merge_proj_target
                                                        on_change=Callback::new(move |v: String| merge_proj_target.set(v))
                                                    />
                                                    <button
                                                        type="button"
                                                        class="btn btn-primary btn-xs rounded-full"
                                                        disabled=move || busy.get() || merge_proj_target.get().trim().is_empty()
                                                        on:click=move |_| submit_merge_project(pid_mrg_sub.get_value())
                                                    >
                                                        {tr!(i18n, "projects.mergeConfirmBtn")}
                                                    </button>
                                                    <button
                                                        type="button"
                                                        class="btn btn-ghost btn-xs rounded-full"
                                                        on:click=move |_| merging_proj.set(None)
                                                    >
                                                        {tr!(i18n, "common.cancel")}
                                                    </button>
                                                </div>
                                            </Show>
                                        </div>
                                    }
                                }).collect_view()}

                                // Suggested Subtasks
                                {q.suggested_subtasks.into_iter().map(|sub| {
                                    let pid_open = sub.project_id.clone();
                                    let pid_app = StoredValue::new(sub.project_id.clone());
                                    let sid_app = StoredValue::new(sub.id.clone());
                                    let pid_rej = StoredValue::new(sub.project_id.clone());
                                    let sid_rej = StoredValue::new(sub.id.clone());
                                    let pid_ren = StoredValue::new(sub.project_id.clone());
                                    let sid_ren = StoredValue::new(sub.id.clone());
                                    let pid_mrg = StoredValue::new(sub.project_id.clone());
                                    let sid_mrg = StoredValue::new(sub.id.clone());
                                    let sid_mrg_chk = sub.id.clone();
                                    let pid_mrg_sub = StoredValue::new(sub.project_id.clone());
                                    let sid_mrg_sub = StoredValue::new(sub.id.clone());
                                    let orig_title = StoredValue::new(sub.title.clone());
                                    let proj_lbl = sub.project_name.clone().unwrap_or_default();
                                    let kind_lbl = subtask_kind_label(i18n, sub.kind);
                                    let prio_cls = priority_badge_class(sub.priority);
                                    let prio_lbl = priority_label(i18n, sub.priority);

                                    view! {
                                        <div
                                            class="p-3 flex-col gap-2"
                                            style="border-radius: var(--radius-md); background: var(--bg-tertiary); border: 1px solid var(--border-color);"
                                        >
                                            <div class="flex items-start justify-between gap-2 flex-wrap">
                                                <div class="flex-col gap-1 min-w-0" style="flex: 1;">
                                                    <div class="flex items-center gap-2 flex-wrap">
                                                        {(!proj_lbl.is_empty()).then(|| view! {
                                                            <button
                                                                type="button"
                                                                class="badge badge-accent"
                                                                style="border: none; cursor: pointer;"
                                                                on:click=move |_| on_open_project.run(pid_open.clone())
                                                            >
                                                                {proj_lbl}
                                                            </button>
                                                        })}
                                                        <strong class="text-sm">{sub.title}</strong>
                                                        <span class="badge badge-muted">{kind_lbl}</span>
                                                        <span class=prio_cls>{prio_lbl}</span>
                                                        <span class="badge badge-warning">{format_confidence_pct(sub.confidence)}</span>
                                                    </div>
                                                    {(!sub.living_summary.trim().is_empty()).then(|| view! {
                                                        <p class="text-xs text-secondary m-0">{sub.living_summary}</p>
                                                    })}
                                                    {(!sub.ai_rationale.trim().is_empty()).then(|| view! {
                                                        <p class="text-xs text-muted m-0">{sub.ai_rationale}</p>
                                                    })}
                                                </div>

                                                <Show when=move || auth.can_write()>
                                                    <div class="flex items-center gap-1 flex-wrap">
                                                        <button
                                                            type="button"
                                                            class="btn btn-primary btn-xs rounded-full"
                                                            disabled=move || busy.get()
                                                            on:click=move |_| review_subtask(pid_app.get_value(), sid_app.get_value(), ReviewDecisionAction::Approve)
                                                        >
                                                            {tr!(i18n, "projects.acceptBtn")}
                                                        </button>
                                                        <button
                                                            type="button"
                                                            class="btn btn-secondary btn-xs rounded-full"
                                                            on:click=move |_| renaming_sub.set(Some((pid_ren.get_value(), sid_ren.get_value(), orig_title.get_value())))
                                                        >
                                                            {tr!(i18n, "projects.renameBtn")}
                                                        </button>
                                                        <button
                                                            type="button"
                                                            class="btn btn-secondary btn-xs rounded-full"
                                                            on:click=move |_| open_merge_subtask(pid_mrg.get_value(), sid_mrg.get_value())
                                                        >
                                                            {tr!(i18n, "projects.mergeBtn")}
                                                        </button>
                                                        <button
                                                            type="button"
                                                            class="btn btn-outline-danger btn-xs rounded-full"
                                                            disabled=move || busy.get()
                                                            on:click=move |_| review_subtask(pid_rej.get_value(), sid_rej.get_value(), ReviewDecisionAction::Reject)
                                                        >
                                                            {tr!(i18n, "common.dismiss")}
                                                        </button>
                                                    </div>
                                                </Show>
                                            </div>

                                            <Show when=move || merging_sub.get().as_ref().map(|(_, s)| s.as_str()) == Some(sid_mrg_chk.as_str())>
                                                <div class="flex items-center gap-2 flex-wrap pt-1">
                                                    <CustomSelect
                                                        compact=true
                                                        style="flex: 1; min-width: 200px;"
                                                        placeholder=Signal::derive(move || i18n.t("projects.selectTargetSubtask"))
                                                        options=Signal::derive(move || merge_sub_options.get())
                                                        value=merge_sub_target
                                                        on_change=Callback::new(move |v: String| merge_sub_target.set(v))
                                                    />
                                                    <button
                                                        type="button"
                                                        class="btn btn-primary btn-xs rounded-full"
                                                        disabled=move || busy.get() || merge_sub_target.get().trim().is_empty()
                                                        on:click=move |_| submit_merge_subtask(pid_mrg_sub.get_value(), sid_mrg_sub.get_value())
                                                    >
                                                        {tr!(i18n, "projects.mergeConfirmBtn")}
                                                    </button>
                                                    <button type="button" class="btn btn-ghost btn-xs rounded-full" on:click=move |_| merging_sub.set(None)>
                                                        {tr!(i18n, "common.cancel")}
                                                    </button>
                                                </div>
                                            </Show>
                                        </div>
                                    }
                                }).collect_view()}
                            </div>
                        })}

                        // Section 2: Staged Brief & Subtask Updates
                        {(!m1_proposals.is_empty()).then(|| view! {
                            <div class="glass-panel p-4 flex-col gap-3">
                                <h4 class="m-0 text-sm font-semibold flex items-center gap-2">
                                    <Icon kind=IconKind::Sparkles size=15 style="color: var(--warning);" />
                                    {tr!(i18n, "projects.reviewSectionProposals")}
                                    <span class="badge badge-warning">{m1_proposals.len()}</span>
                                </h4>

                                {m1_proposals.into_iter().map(|prop| {
                                    let prop_apply = StoredValue::new(prop.id.clone());
                                    let prop_dismiss = StoredValue::new(prop.id.clone());
                                    let pid_open = prop.project_id.clone();
                                    let type_lbl = match prop.proposal_type {
                                        ProposalType::ProjectBriefUpdate => i18n.t("projects.stagedBriefUpdate"),
                                        ProposalType::SubtaskUpdate => i18n.t("projects.stagedSubtaskUpdate"),
                                        _ => prop.proposal_type.as_str().to_string(),
                                    };
                                    let brief_payload = if prop.proposal_type == ProposalType::ProjectBriefUpdate {
                                        serde_json::from_value::<ProjectBriefUpdateProposalPayload>(prop.payload.clone()).ok()
                                    } else {
                                        None
                                    };
                                    let sub_payload = if prop.proposal_type == ProposalType::SubtaskUpdate {
                                        serde_json::from_value::<SubtaskUpdateProposalPayload>(prop.payload.clone()).ok()
                                    } else {
                                        None
                                    };

                                    view! {
                                        <div
                                            class="p-3 flex-col gap-2"
                                            style="border-radius: var(--radius-md); background: var(--bg-tertiary); border: 1px solid var(--border-color);"
                                        >
                                            <div class="flex items-start justify-between gap-2 flex-wrap">
                                                <div class="flex-col gap-1 min-w-0" style="flex: 1;">
                                                    <div class="flex items-center gap-2 flex-wrap">
                                                        {prop.project_name.clone().map(|pn| view! {
                                                            <button
                                                                type="button"
                                                                class="badge badge-accent"
                                                                style="border: none; cursor: pointer;"
                                                                on:click=move |_| on_open_project.run(pid_open.clone())
                                                            >
                                                                {pn}
                                                            </button>
                                                        })}
                                                        {prop.subtask_title.clone().map(|st| view! {
                                                            <span class="badge badge-muted">{st}</span>
                                                        })}
                                                        <span class="badge badge-warning">{type_lbl}</span>
                                                        <span class="badge badge-muted">{format_confidence_pct(prop.confidence)}</span>
                                                    </div>
                                                    <strong class="text-sm">{prop.title}</strong>
                                                    {(!prop.rationale.trim().is_empty()).then(|| view! {
                                                        <p class="text-xs text-muted m-0">{prop.rationale}</p>
                                                    })}
                                                    {prop.trigger_email_subject.clone().map(|subj| view! {
                                                        <div class="text-xs text-muted flex items-center gap-1">
                                                            <Icon kind=IconKind::Mail size=11 />
                                                            <span>{subj}</span>
                                                        </div>
                                                    })}
                                                </div>

                                                <Show when=move || auth.can_write()>
                                                    <div class="flex items-center gap-1 flex-shrink-0">
                                                        <button
                                                            type="button"
                                                            class="btn btn-primary btn-xs rounded-full"
                                                            disabled=move || busy.get()
                                                            on:click=move |_| apply_proposal(prop_apply.get_value(), ProposalM1Action::Apply)
                                                        >
                                                            {tr!(i18n, "projects.applyUpdateBtn")}
                                                        </button>
                                                        <button
                                                            type="button"
                                                            class="btn btn-outline-danger btn-xs rounded-full"
                                                            disabled=move || busy.get()
                                                            on:click=move |_| apply_proposal(prop_dismiss.get_value(), ProposalM1Action::Dismiss)
                                                        >
                                                            {tr!(i18n, "common.dismiss")}
                                                        </button>
                                                    </div>
                                                </Show>
                                            </div>

                                            {brief_payload.map(|bp| view! {
                                                <div class="p-2 text-xs text-secondary" style="border-radius: var(--radius-sm); background: var(--bg-secondary); white-space: pre-wrap;">
                                                    {bp.proposed_brief}
                                                </div>
                                            })}

                                            {sub_payload.map(|sp| view! {
                                                <div class="p-2 flex-col gap-1 text-xs" style="border-radius: var(--radius-sm); background: var(--bg-secondary);">
                                                    {sp.proposed_summary.map(|s| view! {
                                                        <div class="text-secondary">{s}</div>
                                                    })}
                                                    {sp.proposed_next_step.map(|ns| view! {
                                                        <div>
                                                            <strong>{tr!(i18n, "projects.nextStepLabel")}</strong>{" "}{ns}
                                                        </div>
                                                    })}
                                                    {sp.proposed_deadline_at.map(|dl| view! {
                                                        <div class="text-muted">
                                                            <strong>{tr!(i18n, "actions.deadlineLabel")}</strong>{": "}{format_tr_datetime(&dl)}
                                                        </div>
                                                    })}
                                                </div>
                                            })}
                                        </div>
                                    }
                                }).collect_view()}
                            </div>
                        })}

                        // Section 3: Auto-Filed Email Links
                        {(!q.pending_links.is_empty()).then(|| view! {
                            <div class="glass-panel p-4 flex-col gap-3">
                                <h4 class="m-0 text-sm font-semibold flex items-center gap-2">
                                    <Icon kind=IconKind::Mail size=15 style="color: var(--accent-primary);" />
                                    {tr!(i18n, "projects.reviewSectionLinks")}
                                    <span class="badge badge-warning">{q.pending_links.len()}</span>
                                </h4>

                                {q.pending_links.into_iter().map(|link| {
                                    let lid_toggle = link.link_id.clone();
                                    let lid_chk = link.link_id.clone();
                                    let lid_chk2 = link.link_id.clone();
                                    let lid_app = StoredValue::new(link.link_id.clone());
                                    let lid_rej = StoredValue::new(link.link_id.clone());
                                    let lid_mv_open = StoredValue::new(link.link_id.clone());
                                    let lid_mv_chk = link.link_id.clone();
                                    let lid_mv_sub = StoredValue::new(link.link_id.clone());
                                    let cur_pid = StoredValue::new(link.project_id.clone());
                                    let pid_open = link.project_id.clone();
                                    let sender = if link.from_name.trim().is_empty() {
                                        link.from_address.clone()
                                    } else {
                                        link.from_name.clone()
                                    };
                                    let subj = if link.subject.trim().is_empty() {
                                        i18n.t("inbox.noSubject")
                                    } else {
                                        link.subject.clone()
                                    };
                                    let src_lbl = link_source_label(i18n, link.link_source);
                                    let rec_ts = format_tr_datetime(&link.received_at);
                                    let link_for_preview = StoredValue::new(link.clone());

                                    view! {
                                        <div
                                            class="p-3 flex-col gap-2"
                                            style="border-radius: var(--radius-md); background: var(--bg-tertiary); border: 1px solid var(--border-color);"
                                        >
                                            <div class="flex items-start justify-between gap-2 flex-wrap">
                                                <button
                                                    type="button"
                                                    class="flex items-start gap-2 text-left min-w-0"
                                                    style="flex: 1; background: transparent; border: none; padding: 0; cursor: pointer; font-family: inherit; color: var(--text-primary);"
                                                    on:click=move |_| {
                                                        let id = lid_toggle.clone();
                                                        expanded_links.update(|set| {
                                                            if !set.remove(&id) {
                                                                set.insert(id);
                                                            }
                                                        });
                                                    }
                                                >
                                                    {move || {
                                                        if expanded_links.get().contains(&lid_chk) {
                                                            view! {
                                                                <Icon
                                                                    kind=IconKind::ChevronDown
                                                                    size=14
                                                                    style="color: var(--text-muted); margin-top: 2px; flex-shrink: 0;"
                                                                />
                                                            }.into_any()
                                                        } else {
                                                            view! {
                                                                <Icon
                                                                    kind=IconKind::ChevronRight
                                                                    size=14
                                                                    style="color: var(--text-muted); margin-top: 2px; flex-shrink: 0;"
                                                                />
                                                            }.into_any()
                                                        }
                                                    }}
                                                    <div class="flex-col gap-1 min-w-0" style="flex: 1;">
                                                        <div class="flex items-center gap-2 flex-wrap">
                                                            {link.project_name.clone().map(|pn| view! {
                                                                <span
                                                                    class="badge badge-accent"
                                                                    on:click=move |ev| {
                                                                        ev.stop_propagation();
                                                                        on_open_project.run(pid_open.clone());
                                                                    }
                                                                >
                                                                    {pn}
                                                                </span>
                                                            })}
                                                            {link.subtask_title.clone().map(|st| view! {
                                                                <span class="badge badge-muted">{st}</span>
                                                            })}
                                                            <span class="badge badge-warning">{format_confidence_pct(link.confidence)}</span>
                                                            <span class="badge badge-muted">{src_lbl}</span>
                                                        </div>
                                                        <strong class="text-sm" style="word-break: break-word;">{subj}</strong>
                                                        <div class="text-xs text-muted">
                                                            {sender}{" · "}{rec_ts}
                                                        </div>
                                                        {(!link.rationale.trim().is_empty()).then(|| view! {
                                                            <p class="text-xs text-secondary m-0">{link.rationale.clone()}</p>
                                                        })}
                                                    </div>
                                                </button>

                                                <Show when=move || auth.can_write()>
                                                    <div class="flex items-center gap-1 flex-wrap flex-shrink-0">
                                                        <button
                                                            type="button"
                                                            class="btn btn-primary btn-xs rounded-full"
                                                            disabled=move || busy.get()
                                                            on:click=move |_| review_link(lid_app.get_value(), ReviewLinkAction::Approve, None, None)
                                                        >
                                                            {tr!(i18n, "projects.approveBtn")}
                                                        </button>
                                                        <button
                                                            type="button"
                                                            class="btn btn-secondary btn-xs rounded-full"
                                                            on:click=move |_| {
                                                                move_target_pid.set(cur_pid.get_value());
                                                                moving_link_id.set(Some(lid_mv_open.get_value()));
                                                            }
                                                        >
                                                            {tr!(i18n, "projects.moveBtn")}
                                                        </button>
                                                        <button
                                                            type="button"
                                                            class="btn btn-outline-danger btn-xs rounded-full"
                                                            disabled=move || busy.get()
                                                            on:click=move |_| review_link(lid_rej.get_value(), ReviewLinkAction::Reject, None, None)
                                                        >
                                                            {tr!(i18n, "projects.rejectBtn")}
                                                        </button>
                                                    </div>
                                                </Show>
                                            </div>

                                            // Inline Move Controls
                                            <Show when=move || moving_link_id.get().as_deref() == Some(lid_mv_chk.as_str())>
                                                <div class="flex items-center gap-2 flex-wrap pt-1">
                                                    <CustomSelect
                                                        compact=true
                                                        style="flex: 1; min-width: 180px;"
                                                        placeholder=Signal::derive(move || i18n.t("projects.selectTargetProject"))
                                                        options=Signal::derive(move || {
                                                            all_projects
                                                                .get()
                                                                .into_iter()
                                                                .filter(|p| p.status != ProjectStatus::Archived)
                                                                .map(|p| SelectOption::new(p.id, p.name))
                                                                .collect()
                                                        })
                                                        value=move_target_pid
                                                        on_change=Callback::new(move |v: String| move_target_pid.set(v))
                                                    />
                                                    <CustomSelect
                                                        compact=true
                                                        style="flex: 1; min-width: 180px;"
                                                        placeholder=Signal::derive(move || i18n.t("projects.generalBucket"))
                                                        options=Signal::derive(move || move_subtask_opts.get())
                                                        value=move_target_sid
                                                        on_change=Callback::new(move |v: String| move_target_sid.set(v))
                                                    />
                                                    <button
                                                        type="button"
                                                        class="btn btn-primary btn-xs rounded-full"
                                                        disabled=move || busy.get() || move_target_pid.get().trim().is_empty()
                                                        on:click=move |_| {
                                                            let tpid = move_target_pid.get_untracked().trim().to_string();
                                                            let tsid = move_target_sid.get_untracked().trim().to_string();
                                                            let tsid_opt = if tsid.is_empty() { None } else { Some(tsid) };
                                                            review_link(lid_mv_sub.get_value(), ReviewLinkAction::Move, Some(tpid), tsid_opt);
                                                        }
                                                    >
                                                        {tr!(i18n, "projects.moveConfirmBtn")}
                                                    </button>
                                                    <button type="button" class="btn btn-ghost btn-xs rounded-full" on:click=move |_| moving_link_id.set(None)>
                                                        {tr!(i18n, "common.cancel")}
                                                    </button>
                                                </div>
                                            </Show>

                                            <Show when=move || expanded_links.get().contains(&lid_chk2)>
                                                <InlineEmailPreviewBody email=link_for_preview.get_value() />
                                            </Show>
                                        </div>
                                    }
                                }).collect_view()}
                            </div>
                        })}

                        // Section 4: Discovered Stakeholders
                        {(!q.pending_stakeholders.is_empty()).then(|| view! {
                            <div class="glass-panel p-4 flex-col gap-3">
                                <h4 class="m-0 text-sm font-semibold flex items-center gap-2">
                                    <Icon kind=IconKind::Users size=15 style="color: var(--accent-primary);" />
                                    {tr!(i18n, "projects.reviewSectionStakeholders")}
                                    <span class="badge badge-warning">{q.pending_stakeholders.len()}</span>
                                </h4>

                                {q.pending_stakeholders.into_iter().map(|sh| {
                                    let sid_app = StoredValue::new(sh.id.clone());
                                    let email_app = StoredValue::new(sh.email_address.clone());
                                    let sid_del = StoredValue::new(sh.id.clone());
                                    let sid_ed_open = StoredValue::new(sh.id.clone());
                                    let pid_open = sh.project_id.clone();
                                    let sh_for_ed = StoredValue::new(sh.clone());
                                    let title_name = if sh.display_name.trim().is_empty() {
                                        sh.email_address.clone()
                                    } else {
                                        sh.display_name.clone()
                                    };

                                    view! {
                                        <div
                                            class="p-3 flex-col gap-2"
                                            style="border-radius: var(--radius-md); background: var(--bg-tertiary); border: 1px solid var(--border-color);"
                                        >
                                            <div class="flex items-start justify-between gap-2 flex-wrap">
                                                <div class="flex-col gap-1 min-w-0" style="flex: 1;">
                                                    <div class="flex items-center gap-2 flex-wrap">
                                                        {sh.project_name.clone().map(|pn| view! {
                                                            <button
                                                                type="button"
                                                                class="badge badge-accent"
                                                                style="border: none; cursor: pointer;"
                                                                on:click=move |_| on_open_project.run(pid_open.clone())
                                                            >
                                                                {pn}
                                                            </button>
                                                        })}
                                                        <strong class="text-sm">{title_name}</strong>
                                                        {(!sh.role_label.trim().is_empty()).then(|| view! {
                                                            <span class="badge badge-info">{sh.role_label.clone()}</span>
                                                        })}
                                                        {(!sh.organization.trim().is_empty()).then(|| view! {
                                                            <span class="badge badge-muted">{sh.organization.clone()}</span>
                                                        })}
                                                        <span class="badge badge-warning">{format_confidence_pct(sh.confidence)}</span>
                                                    </div>
                                                    <div class="text-xs text-muted">{sh.email_address}</div>
                                                    {sh.reference_thread_subject.clone().filter(|t| !t.trim().is_empty()).map(|subj| view! {
                                                        <div class="text-xs text-secondary">
                                                            {tr!(i18n, "projects.referenceThreadLabel")}{": "}{subj}
                                                        </div>
                                                    })}
                                                </div>

                                                <Show when=move || auth.can_write()>
                                                    <div class="flex items-center gap-1 flex-shrink-0">
                                                        <button
                                                            type="button"
                                                            class="btn btn-primary btn-xs rounded-full"
                                                            disabled=move || busy.get()
                                                            on:click=move |_| approve_stakeholder(sid_app.get_value(), email_app.get_value())
                                                        >
                                                            {tr!(i18n, "projects.approveBtn")}
                                                        </button>
                                                        <button
                                                            type="button"
                                                            class="btn btn-secondary btn-xs rounded-full"
                                                            on:click=move |_| {
                                                                sh_for_ed.with_value(|s| {
                                                                    sh_edit_email.set(s.email_address.clone());
                                                                    sh_edit_name.set(s.display_name.clone());
                                                                    sh_edit_org.set(s.organization.clone());
                                                                    sh_edit_role.set(s.role_label.clone());
                                                                });
                                                                editing_sh_id.set(Some(sid_ed_open.get_value()));
                                                            }
                                                        >
                                                            {tr!(i18n, "common.edit")}
                                                        </button>
                                                        <button
                                                            type="button"
                                                            class="btn btn-outline-danger btn-xs rounded-full"
                                                            disabled=move || busy.get()
                                                            on:click=move |_| dismiss_stakeholder(sid_del.get_value())
                                                        >
                                                            {tr!(i18n, "common.dismiss")}
                                                        </button>
                                                    </div>
                                                </Show>
                                            </div>
                                        </div>
                                    }
                                }).collect_view()}
                            </div>
                        })}
                    </div>
                }.into_any()
            }}

            // Rename Suggested Project Modal
            <Show when=move || renaming_proj.get().is_some()>
                <div class="modal-backdrop-resp" on:click=move |_| renaming_proj.set(None)>
                    <div class="modal-panel-resp glass-panel" role="dialog" aria-modal="true" style="width: 460px; max-width: 95vw;" on:click=move |ev| ev.stop_propagation()>
                        <div class="modal-header-resp">
                            <h3 class="m-0">{tr!(i18n, "projects.renameBtn")}</h3>
                            <button type="button" class="btn btn-ghost btn-sm" aria-label=move || i18n.t("common.close") on:click=move |_| renaming_proj.set(None)>
                                <Icon kind=IconKind::X size=16 />
                            </button>
                        </div>
                        <div class="modal-body-resp flex-col gap-3" style="padding: 1.25rem;">
                            <div class="flex-col gap-1">
                                <label class="text-xs font-semibold text-secondary">{tr!(i18n, "projects.fieldName")}</label>
                                <input
                                    type="text"
                                    class="form-input"
                                    prop:value=move || renaming_proj.get().map(|(_, n)| n).unwrap_or_default()
                                    on:input=move |ev| {
                                        let v = event_target_value(&ev);
                                        renaming_proj.update(|cur| {
                                            if let Some((_, ref mut n)) = cur {
                                                *n = v;
                                            }
                                        });
                                    }
                                />
                            </div>
                            <div class="flex items-center justify-end gap-2 pt-2">
                                <button type="button" class="btn btn-ghost btn-sm rounded-full" on:click=move |_| renaming_proj.set(None)>
                                    {tr!(i18n, "common.cancel")}
                                </button>
                                <button
                                    type="button"
                                    class="btn btn-primary btn-sm rounded-full"
                                    disabled=move || busy.get()
                                    on:click=move |_| {
                                        if let Some((pid, n)) = renaming_proj.get_untracked() {
                                            submit_rename_project(pid, n);
                                        }
                                    }
                                >
                                    {tr!(i18n, "projects.saveAndAcceptBtn")}
                                </button>
                            </div>
                        </div>
                    </div>
                </div>
            </Show>

            // Rename Suggested Subtask Modal
            <Show when=move || renaming_sub.get().is_some()>
                <div class="modal-backdrop-resp" on:click=move |_| renaming_sub.set(None)>
                    <div class="modal-panel-resp glass-panel" role="dialog" aria-modal="true" style="width: 460px; max-width: 95vw;" on:click=move |ev| ev.stop_propagation()>
                        <div class="modal-header-resp">
                            <h3 class="m-0">{tr!(i18n, "projects.renameBtn")}</h3>
                            <button type="button" class="btn btn-ghost btn-sm" aria-label=move || i18n.t("common.close") on:click=move |_| renaming_sub.set(None)>
                                <Icon kind=IconKind::X size=16 />
                            </button>
                        </div>
                        <div class="modal-body-resp flex-col gap-3" style="padding: 1.25rem;">
                            <div class="flex-col gap-1">
                                <label class="text-xs font-semibold text-secondary">{tr!(i18n, "projects.subtaskFieldTitle")}</label>
                                <input
                                    type="text"
                                    class="form-input"
                                    prop:value=move || renaming_sub.get().map(|(_, _, t)| t).unwrap_or_default()
                                    on:input=move |ev| {
                                        let v = event_target_value(&ev);
                                        renaming_sub.update(|cur| {
                                            if let Some((_, _, ref mut t)) = cur {
                                                *t = v;
                                            }
                                        });
                                    }
                                />
                            </div>
                            <div class="flex items-center justify-end gap-2 pt-2">
                                <button type="button" class="btn btn-ghost btn-sm rounded-full" on:click=move |_| renaming_sub.set(None)>
                                    {tr!(i18n, "common.cancel")}
                                </button>
                                <button
                                    type="button"
                                    class="btn btn-primary btn-sm rounded-full"
                                    disabled=move || busy.get()
                                    on:click=move |_| {
                                        if let Some((pid, sid, t)) = renaming_sub.get_untracked() {
                                            submit_rename_subtask(pid, sid, t);
                                        }
                                    }
                                >
                                    {tr!(i18n, "projects.saveAndAcceptBtn")}
                                </button>
                            </div>
                        </div>
                    </div>
                </div>
            </Show>

            // Edit Discovered Stakeholder Modal
            <Show when=move || editing_sh_id.get().is_some()>
                <div class="modal-backdrop-resp" on:click=move |_| editing_sh_id.set(None)>
                    <div class="modal-panel-resp glass-panel" role="dialog" aria-modal="true" style="width: 500px; max-width: 95vw;" on:click=move |ev| ev.stop_propagation()>
                        <div class="modal-header-resp">
                            <h3 class="m-0">{tr!(i18n, "projects.editStakeholderTitle")}</h3>
                            <button type="button" class="btn btn-ghost btn-sm" aria-label=move || i18n.t("common.close") on:click=move |_| editing_sh_id.set(None)>
                                <Icon kind=IconKind::X size=16 />
                            </button>
                        </div>
                        <div class="modal-body-resp flex-col gap-3" style="padding: 1.25rem;">
                            <div class="flex-col gap-1">
                                <label class="text-xs font-semibold text-secondary">{tr!(i18n, "projects.stakeholderEmailPlaceholder")}</label>
                                <input
                                    type="text"
                                    class="form-input"
                                    disabled=true
                                    prop:value=move || sh_edit_email.get()
                                />
                            </div>
                            <div class="flex-col gap-1">
                                <label class="text-xs font-semibold text-secondary">{tr!(i18n, "projects.stakeholderNamePlaceholder")}</label>
                                <input
                                    type="text"
                                    class="form-input"
                                    placeholder=move || i18n.t("projects.stakeholderNamePlaceholder")
                                    prop:value=move || sh_edit_name.get()
                                    on:input=move |ev| sh_edit_name.set(event_target_value(&ev))
                                />
                            </div>
                            <div class="flex gap-2 flex-wrap">
                                <div class="flex-col gap-1" style="flex: 1; min-width: 180px;">
                                    <label class="text-xs font-semibold text-secondary">{tr!(i18n, "projects.stakeholderRolePlaceholder")}</label>
                                    <input
                                        type="text"
                                        class="form-input"
                                        placeholder=move || i18n.t("projects.stakeholderRolePlaceholder")
                                        prop:value=move || sh_edit_role.get()
                                        on:input=move |ev| sh_edit_role.set(event_target_value(&ev))
                                    />
                                </div>
                                <div class="flex-col gap-1" style="flex: 1; min-width: 180px;">
                                    <label class="text-xs font-semibold text-secondary">{tr!(i18n, "projects.stakeholderOrgPlaceholder")}</label>
                                    <input
                                        type="text"
                                        class="form-input"
                                        placeholder=move || i18n.t("projects.stakeholderOrgPlaceholder")
                                        prop:value=move || sh_edit_org.get()
                                        on:input=move |ev| sh_edit_org.set(event_target_value(&ev))
                                    />
                                </div>
                            </div>
                            <div class="flex items-center justify-end gap-2 pt-2">
                                <button type="button" class="btn btn-ghost btn-sm rounded-full" on:click=move |_| editing_sh_id.set(None)>
                                    {tr!(i18n, "common.cancel")}
                                </button>
                                <button
                                    type="button"
                                    class="btn btn-primary btn-sm rounded-full"
                                    disabled=move || busy.get()
                                    on:click=move |_| {
                                        if let Some(sid) = editing_sh_id.get_untracked() {
                                            save_and_approve_stakeholder(sid);
                                        }
                                    }
                                >
                                    {tr!(i18n, "projects.saveAndAcceptBtn")}
                                </button>
                            </div>
                        </div>
                    </div>
                </div>
            </Show>

            <ProposalDraftReviewModal
                proposal=active_draft_proposal
                on_mutated=on_mutated
                on_open_project=on_open_project
            />
        </div>
    }
}
