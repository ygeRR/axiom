use crate::api::{api_delete, api_get, api_post_json, api_put_json, format_tr_datetime};
use crate::components::compose_drawer::ComposeDrawer;
use crate::components::email_viewer::{ComposeLaunchPayload, EmailViewer};
use crate::components::select::{CustomSelect, SelectOption};
use crate::context::{read_ui_pref, use_auth, write_ui_pref};
use crate::i18n::use_i18n;
use crate::icons::{Icon, IconKind};
use crate::pages::projects::skills::{
    Milestone2ProposalCard, ProjectSkillsTab, ProposalDraftReviewModal,
};
use crate::pages::projects::{
    format_confidence_pct, link_source_label, memory_fact_type_label, memory_source_label,
    priority_badge_class, priority_label, project_status_badge_class, project_status_label,
    subtask_kind_label, subtask_status_badge_class, subtask_status_label, InlineEmailPreviewBody,
    PROJECT_COLOR_PRESETS,
};
use axiom_shared::projects::{
    ApplyProposalRequest, CompleteSubtaskRequest, CreateMemoryFactRequest, CreateSubtaskRequest,
    MemoryFactType, MergeProjectRequest, MergeSubtaskRequest, ProjectBriefUpdateProposalPayload,
    ProjectDetailDto, ProjectLinkedEmailDto, ProjectMemoryFactDto, ProjectProposalDto,
    ProjectStakeholderDto, ProjectStatus, ProjectSubtaskDto, ProjectSummaryDto, ProposalM1Action,
    ProposalStatus, ProposalType, ReviewDecisionAction, ReviewDecisionRequest, ReviewLinkAction,
    ReviewLinkRequest, ReviewStatus, SkillStatus, SubtaskKind, SubtaskStatus,
    SubtaskUpdateProposalPayload, UpdateMemoryFactRequest, UpdateProjectRequest,
    UpdateSubtaskRequest, UpsertStakeholderRequest,
};
use axiom_shared::Priority;
use leptos::ev::SubmitEvent;
use leptos::prelude::*;
use leptos_router::components::A;
use serde_json::Value;
use std::collections::HashSet;
use std::str::FromStr;
use wasm_bindgen_futures::spawn_local;

#[derive(Clone, Copy, PartialEq, Eq)]
enum DetailSubTab {
    WorkstreamsMail,
    Stakeholders,
    Skills,
    MemoryRules,
}

#[component]
pub fn ProjectDetailPanel(
    project_id: RwSignal<Option<String>>,
    all_projects: RwSignal<Vec<ProjectSummaryDto>>,
    reload_seq: RwSignal<u64>,
    on_mutated: Callback<Option<String>>,
    on_deleted: Callback<()>,
    on_select_project: Callback<String>,
) -> impl IntoView {
    let auth = use_auth();
    let i18n = use_i18n();

    let detail = RwSignal::new(Option::<ProjectDetailDto>::None);
    let loading = RwSignal::new(false);
    let local_error = RwSignal::new(Option::<String>::None);
    let busy = RwSignal::new(false);
    let initial_sub_tab = match read_ui_pref("axiom_projects_detail_subtab").as_deref() {
        Some("stakeholders") => DetailSubTab::Stakeholders,
        Some("skills") => DetailSubTab::Skills,
        Some("memory") => DetailSubTab::MemoryRules,
        _ => DetailSubTab::WorkstreamsMail,
    };
    let sub_tab = RwSignal::new(initial_sub_tab);
    Effect::new(move |_| {
        write_ui_pref(
            "axiom_projects_detail_subtab",
            match sub_tab.get() {
                DetailSubTab::WorkstreamsMail => "workstreams",
                DetailSubTab::Stakeholders => "stakeholders",
                DetailSubTab::Skills => "skills",
                DetailSubTab::MemoryRules => "memory",
            },
        );
    });

    // Expandable tree & email preview state
    let expanded_subtasks = RwSignal::new(HashSet::<String>::new());
    let expanded_emails = RwSignal::new(HashSet::<String>::new());
    let modal_email_id = RwSignal::new(Option::<String>::None);
    let compose_launch = RwSignal::new(Option::<ComposeLaunchPayload>::None);
    let active_draft_proposal = RwSignal::new(Option::<ProjectProposalDto>::None);

    let detail_skills_sig = Signal::derive(move || {
        detail.get().map(|d| d.skills).unwrap_or_default()
    });
    let detail_stakeholders_sig = Signal::derive(move || {
        detail.get().map(|d| d.stakeholders).unwrap_or_default()
    });

    // Edit Project header modal
    let edit_proj_open = RwSignal::new(false);
    let ep_name = RwSignal::new(String::new());
    let ep_desc = RwSignal::new(String::new());
    let ep_status = RwSignal::new("active".to_string());
    let ep_color = RwSignal::new("#6366f1".to_string());
    let confirm_delete_proj = RwSignal::new(false);

    // Merge Project modal
    let merge_proj_open = RwSignal::new(false);
    let merge_target_pid = RwSignal::new(String::new());

    // Inline Living Brief editing
    let editing_brief = RwSignal::new(false);
    let brief_draft = RwSignal::new(String::new());

    // Create/Edit Subtask modal
    let subtask_modal_open = RwSignal::new(false);
    let editing_subtask_id = RwSignal::new(Option::<String>::None);
    let st_title = RwSignal::new(String::new());
    let st_kind = RwSignal::new("deliverable".to_string());
    let st_status = RwSignal::new("active".to_string());
    let st_priority = RwSignal::new("medium".to_string());
    let st_deadline = RwSignal::new(String::new());
    let st_summary = RwSignal::new(String::new());
    let st_next_step = RwSignal::new(String::new());
    let confirm_delete_subtask = RwSignal::new(Option::<String>::None);

    // Merge Subtask modal
    let merge_subtask_src = RwSignal::new(Option::<(String, String)>::None);
    let merge_subtask_target = RwSignal::new(String::new());

    // Stakeholders Add / Edit state
    let st_form_open = RwSignal::new(false);
    let editing_stakeholder_id = RwSignal::new(Option::<String>::None);
    let sh_email = RwSignal::new(String::new());
    let sh_name = RwSignal::new(String::new());
    let sh_org = RwSignal::new(String::new());
    let sh_role = RwSignal::new(String::new());
    let sh_notes = RwSignal::new(String::new());
    let confirm_delete_stakeholder = RwSignal::new(Option::<String>::None);

    // Memory & Rules Add / Edit state
    let mem_form_open = RwSignal::new(false);
    let editing_mem_id = RwSignal::new(Option::<String>::None);
    let mem_type = RwSignal::new("decision".to_string());
    let mem_summary = RwSignal::new(String::new());
    let confirm_delete_mem = RwSignal::new(Option::<String>::None);

    // Fetch ProjectDetailDto when project_id or reload_seq changes.
    // Track previous project_id so background WebSocket reloads on the same project
    // never wipe unsaved Living Brief edits or delete confirmation state.
    let prev_project_id = StoredValue::new(Option::<String>::None);
    Effect::new(move |_| {
        let pid_opt = project_id.get();
        let _seq = reload_seq.get();
        let pid_changed = prev_project_id.with_value(|prev| *prev != pid_opt);
        if pid_changed {
            prev_project_id.set_value(pid_opt.clone());
            confirm_delete_proj.set(false);
            editing_brief.set(false);
        }
        local_error.set(None);

        let Some(pid) = pid_opt else {
            detail.set(None);
            loading.set(false);
            return;
        };

        loading.set(true);
        spawn_local(async move {
            match api_get::<ProjectDetailDto>(&format!("/projects/{pid}")).await {
                Ok(dto) => {
                    if project_id.try_get_untracked().flatten().as_deref() == Some(pid.as_str())
                        && detail.try_get_untracked().is_some()
                    {
                        // Auto-expand first active subtask if nothing expanded yet
                        if expanded_subtasks.get_untracked().is_empty() {
                            if let Some(first) = dto.subtasks.first() {
                                expanded_subtasks.update(|set| {
                                    set.insert(first.id.clone());
                                });
                            }
                        }
                        detail.set(Some(dto));
                        loading.set(false);
                    }
                }
                Err(e) => {
                    if local_error.try_get_untracked().is_some() {
                        local_error.set(Some(e));
                        loading.set(false);
                    }
                }
            }
        });
    });

    let open_edit_project = move |p: &ProjectSummaryDto| {
        ep_name.set(p.name.clone());
        ep_desc.set(p.description.clone());
        ep_status.set(p.status.as_str().to_string());
        ep_color.set(p.color.clone());
        edit_proj_open.set(true);
    };

    let on_save_project = move |ev: SubmitEvent| {
        ev.prevent_default();
        if !auth.can_write() || busy.get() {
            return;
        }
        let Some(pid) = project_id.get_untracked() else {
            return;
        };
        let name = ep_name.get().trim().to_string();
        if name.is_empty() {
            return;
        }
        let req = UpdateProjectRequest {
            name: Some(name),
            description: Some(ep_desc.get().trim().to_string()),
            living_brief: None,
            status: ProjectStatus::from_str(&ep_status.get()).ok(),
            color: Some(ep_color.get().trim().to_string()),
        };
        busy.set(true);
        local_error.set(None);
        spawn_local(async move {
            match api_put_json::<ProjectSummaryDto, _>(&format!("/projects/{pid}"), &req).await {
                Ok(_) => {
                    if busy.try_get_untracked().is_some() {
                        busy.set(false);
                        edit_proj_open.set(false);
                        on_mutated.run(Some(i18n.t("projects.updatedToast")));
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

    let on_save_brief = move |_| {
        if !auth.can_write() || busy.get() {
            return;
        }
        let Some(pid) = project_id.get_untracked() else {
            return;
        };
        let req = UpdateProjectRequest {
            living_brief: Some(brief_draft.get().trim().to_string()),
            ..Default::default()
        };
        busy.set(true);
        local_error.set(None);
        spawn_local(async move {
            match api_put_json::<ProjectSummaryDto, _>(&format!("/projects/{pid}"), &req).await {
                Ok(_) => {
                    if busy.try_get_untracked().is_some() {
                        busy.set(false);
                        editing_brief.set(false);
                        on_mutated.run(Some(i18n.t("projects.briefSavedToast")));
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

    let on_delete_project = move |_| {
        if !auth.can_write() || busy.get() {
            return;
        }
        let Some(pid) = project_id.get_untracked() else {
            return;
        };
        busy.set(true);
        local_error.set(None);
        spawn_local(async move {
            match api_delete::<Value>(&format!("/projects/{pid}")).await {
                Ok(_) => {
                    if busy.try_get_untracked().is_some() {
                        busy.set(false);
                        confirm_delete_proj.set(false);
                        on_deleted.run(());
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

    let on_merge_project = move |ev: SubmitEvent| {
        ev.prevent_default();
        if !auth.can_write() || busy.get() {
            return;
        }
        let Some(src_id) = project_id.get_untracked() else {
            return;
        };
        let target_id = merge_target_pid.get().trim().to_string();
        if target_id.is_empty() || target_id == src_id {
            return;
        }
        busy.set(true);
        local_error.set(None);
        spawn_local(async move {
            let req = MergeProjectRequest {
                target_project_id: target_id.clone(),
            };
            match api_post_json::<ProjectSummaryDto, _>(&format!("/projects/{src_id}/merge"), &req)
                .await
            {
                Ok(merged) => {
                    if busy.try_get_untracked().is_some() {
                        busy.set(false);
                        merge_proj_open.set(false);
                        on_select_project.run(merged.id);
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

    let review_current_project = move |action: ReviewDecisionAction| {
        if !auth.can_write() || busy.get() {
            return;
        }
        let Some(pid) = project_id.get_untracked() else {
            return;
        };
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

    let handle_proposal_action = move |prop_id: String, action: ProposalM1Action| {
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

    let open_new_subtask = move || {
        editing_subtask_id.set(None);
        st_title.set(String::new());
        st_kind.set("deliverable".to_string());
        st_status.set("active".to_string());
        st_priority.set("medium".to_string());
        st_deadline.set(String::new());
        st_summary.set(String::new());
        st_next_step.set(String::new());
        subtask_modal_open.set(true);
    };

    let open_edit_subtask = move |s: &ProjectSubtaskDto| {
        editing_subtask_id.set(Some(s.id.clone()));
        st_title.set(s.title.clone());
        st_kind.set(s.kind.as_str().to_string());
        st_status.set(s.status.as_str().to_string());
        st_priority.set(s.priority.as_str().to_string());
        st_deadline.set(
            s.deadline_at
                .as_deref()
                .map(|d| d.chars().take(10).collect())
                .unwrap_or_default(),
        );
        st_summary.set(s.living_summary.clone());
        st_next_step.set(s.next_step.clone());
        subtask_modal_open.set(true);
    };

    let on_save_subtask = move |ev: SubmitEvent| {
        ev.prevent_default();
        if !auth.can_write() || busy.get() {
            return;
        }
        let Some(pid) = project_id.get_untracked() else {
            return;
        };
        let title = st_title.get().trim().to_string();
        if title.is_empty() {
            return;
        }
        let kind = SubtaskKind::from_str(&st_kind.get()).unwrap_or_default();
        let status = SubtaskStatus::from_str(&st_status.get()).unwrap_or_default();
        let prio = Priority::from_str(&st_priority.get()).unwrap_or(Priority::Medium);
        let dl_raw = st_deadline.get().trim().to_string();
        let summary = st_summary.get().trim().to_string();
        let next_step = st_next_step.get().trim().to_string();
        let edit_sid = editing_subtask_id.get_untracked();

        busy.set(true);
        local_error.set(None);
        spawn_local(async move {
            let res = if let Some(sid) = edit_sid {
                let req = UpdateSubtaskRequest {
                    title: Some(title),
                    kind: Some(kind),
                    status: Some(status),
                    priority: Some(prio),
                    deadline_at: Some(if dl_raw.is_empty() { None } else { Some(dl_raw) }),
                    living_summary: Some(summary),
                    next_step: Some(next_step),
                    sort_order: None,
                };
                api_put_json::<ProjectSubtaskDto, _>(
                    &format!("/projects/{pid}/subtasks/{sid}"),
                    &req,
                )
                .await
            } else {
                let req = CreateSubtaskRequest {
                    title,
                    kind: Some(kind),
                    status: Some(status),
                    priority: Some(prio),
                    deadline_at: if dl_raw.is_empty() { None } else { Some(dl_raw) },
                    living_summary: if summary.is_empty() {
                        None
                    } else {
                        Some(summary)
                    },
                    next_step: if next_step.is_empty() {
                        None
                    } else {
                        Some(next_step)
                    },
                    sort_order: None,
                };
                api_post_json::<ProjectSubtaskDto, _>(&format!("/projects/{pid}/subtasks"), &req)
                    .await
            };

            match res {
                Ok(saved) => {
                    if busy.try_get_untracked().is_some() {
                        busy.set(false);
                        subtask_modal_open.set(false);
                        expanded_subtasks.update(|set| {
                            set.insert(saved.id);
                        });
                        on_mutated.run(Some(i18n.t("projects.subtaskSavedToast")));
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

    let complete_subtask = move |sid: String| {
        if !auth.can_write() || busy.get() {
            return;
        }
        let Some(pid) = project_id.get_untracked() else {
            return;
        };
        busy.set(true);
        local_error.set(None);
        spawn_local(async move {
            let req = CompleteSubtaskRequest {
                complete_linked_actions: true,
            };
            match api_post_json::<ProjectSubtaskDto, _>(
                &format!("/projects/{pid}/subtasks/{sid}/complete"),
                &req,
            )
            .await
            {
                Ok(_) => {
                    if busy.try_get_untracked().is_some() {
                        busy.set(false);
                        on_mutated.run(Some(i18n.t("projects.subtaskCompletedToast")));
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

    let reopen_subtask = move |sid: String| {
        if !auth.can_write() || busy.get() {
            return;
        }
        let Some(pid) = project_id.get_untracked() else {
            return;
        };
        busy.set(true);
        local_error.set(None);
        spawn_local(async move {
            let req = UpdateSubtaskRequest {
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
                    if busy.try_get_untracked().is_some() {
                        busy.set(false);
                        on_mutated.run(Some(i18n.t("projects.subtaskSavedToast")));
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

    let review_subtask = move |sid: String, action: ReviewDecisionAction| {
        if !auth.can_write() || busy.get() {
            return;
        }
        let Some(pid) = project_id.get_untracked() else {
            return;
        };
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

    let delete_subtask = move |sid: String| {
        if !auth.can_write() || busy.get() {
            return;
        }
        let Some(pid) = project_id.get_untracked() else {
            return;
        };
        busy.set(true);
        local_error.set(None);
        spawn_local(async move {
            match api_delete::<Value>(&format!("/projects/{pid}/subtasks/{sid}")).await {
                Ok(_) => {
                    if busy.try_get_untracked().is_some() {
                        busy.set(false);
                        confirm_delete_subtask.set(None);
                        on_mutated.run(Some(i18n.t("projects.subtaskDeletedToast")));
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

    let on_merge_subtask = move |ev: SubmitEvent| {
        ev.prevent_default();
        if !auth.can_write() || busy.get() {
            return;
        }
        let Some(pid) = project_id.get_untracked() else {
            return;
        };
        let Some((src_sid, _)) = merge_subtask_src.get_untracked() else {
            return;
        };
        let target_sid = merge_subtask_target.get().trim().to_string();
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
                        merge_subtask_src.set(None);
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

    let review_link_quick = move |link_id: String, action: ReviewLinkAction| {
        if !auth.can_write() || busy.get() {
            return;
        }
        busy.set(true);
        local_error.set(None);
        spawn_local(async move {
            let req = ReviewLinkRequest {
                action,
                target_project_id: None,
                target_subtask_id: None,
            };
            match api_post_json::<Value, _>(&format!("/projects/links/{link_id}/review"), &req)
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

    // Stakeholders handlers
    let open_new_stakeholder = move || {
        editing_stakeholder_id.set(None);
        sh_email.set(String::new());
        sh_name.set(String::new());
        sh_org.set(String::new());
        sh_role.set(String::new());
        sh_notes.set(String::new());
        st_form_open.set(true);
    };

    let open_edit_stakeholder = move |s: &ProjectStakeholderDto| {
        editing_stakeholder_id.set(Some(s.id.clone()));
        sh_email.set(s.email_address.clone());
        sh_name.set(s.display_name.clone());
        sh_org.set(s.organization.clone());
        sh_role.set(s.role_label.clone());
        sh_notes.set(s.notes.clone());
        st_form_open.set(true);
    };

    let on_save_stakeholder = move |ev: SubmitEvent| {
        ev.prevent_default();
        if !auth.can_write() || busy.get() {
            return;
        }
        let Some(pid) = project_id.get_untracked() else {
            return;
        };
        let email = sh_email.get().trim().to_string();
        if email.is_empty() {
            return;
        }
        let req = UpsertStakeholderRequest {
            email_address: email,
            display_name: Some(sh_name.get().trim().to_string()),
            organization: Some(sh_org.get().trim().to_string()),
            role_label: Some(sh_role.get().trim().to_string()),
            notes: Some(sh_notes.get().trim().to_string()),
            reference_thread_id: None,
            approve: Some(true),
        };
        let edit_sid = editing_stakeholder_id.get_untracked();
        busy.set(true);
        local_error.set(None);
        spawn_local(async move {
            let res = if let Some(sid) = edit_sid {
                api_put_json::<ProjectStakeholderDto, _>(
                    &format!("/projects/stakeholders/{sid}"),
                    &req,
                )
                .await
            } else {
                api_post_json::<ProjectStakeholderDto, _>(
                    &format!("/projects/{pid}/stakeholders"),
                    &req,
                )
                .await
            };
            match res {
                Ok(_) => {
                    if busy.try_get_untracked().is_some() {
                        busy.set(false);
                        st_form_open.set(false);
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

    let delete_stakeholder = move |sid: String| {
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
                        confirm_delete_stakeholder.set(None);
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

    // Memory & Rules handlers
    let open_new_memory = move || {
        editing_mem_id.set(None);
        mem_type.set("decision".to_string());
        mem_summary.set(String::new());
        mem_form_open.set(true);
    };

    let open_edit_memory = move |m: &ProjectMemoryFactDto| {
        editing_mem_id.set(Some(m.id.clone()));
        mem_type.set(m.fact_type.as_str().to_string());
        mem_summary.set(m.pattern_summary.clone());
        mem_form_open.set(true);
    };

    let on_save_memory = move |ev: SubmitEvent| {
        ev.prevent_default();
        if !auth.can_write() || busy.get() {
            return;
        }
        let Some(pid) = project_id.get_untracked() else {
            return;
        };
        let summary = mem_summary.get().trim().to_string();
        if summary.is_empty() {
            return;
        }
        let ft = MemoryFactType::from_str(&mem_type.get()).unwrap_or(MemoryFactType::Decision);
        let edit_mid = editing_mem_id.get_untracked();
        busy.set(true);
        local_error.set(None);
        spawn_local(async move {
            let res = if let Some(mid) = edit_mid {
                let req = UpdateMemoryFactRequest {
                    fact_type: Some(ft),
                    pattern_summary: Some(summary),
                    ..Default::default()
                };
                api_put_json::<ProjectMemoryFactDto, _>(&format!("/projects/memory/{mid}"), &req)
                    .await
            } else {
                let req = CreateMemoryFactRequest {
                    subtask_id: None,
                    fact_type: ft,
                    pattern_summary: summary,
                    structured_json: None,
                    weight: None,
                };
                api_post_json::<ProjectMemoryFactDto, _>(&format!("/projects/{pid}/memory"), &req)
                    .await
            };
            match res {
                Ok(_) => {
                    if busy.try_get_untracked().is_some() {
                        busy.set(false);
                        mem_form_open.set(false);
                        on_mutated.run(Some(i18n.t("projects.memorySavedToast")));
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

    let toggle_memory_active = move |mid: String, next_active: bool| {
        if !auth.can_write() || busy.get() {
            return;
        }
        busy.set(true);
        local_error.set(None);
        spawn_local(async move {
            let req = UpdateMemoryFactRequest {
                is_active: Some(next_active),
                ..Default::default()
            };
            match api_put_json::<ProjectMemoryFactDto, _>(&format!("/projects/memory/{mid}"), &req)
                .await
            {
                Ok(_) => {
                    if busy.try_get_untracked().is_some() {
                        busy.set(false);
                        on_mutated.run(None);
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

    let delete_memory = move |mid: String| {
        if !auth.can_write() || busy.get() {
            return;
        }
        busy.set(true);
        local_error.set(None);
        spawn_local(async move {
            match api_delete::<Value>(&format!("/projects/memory/{mid}")).await {
                Ok(_) => {
                    if busy.try_get_untracked().is_some() {
                        busy.set(false);
                        confirm_delete_mem.set(None);
                        on_mutated.run(Some(i18n.t("projects.memoryDeletedToast")));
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

    let render_linked_email_row = move |em: ProjectLinkedEmailDto| {
        let link_id_toggle = em.link_id.clone();
        let link_id_chk = em.link_id.clone();
        let link_id_chk2 = em.link_id.clone();
        let link_id_approve = StoredValue::new(em.link_id.clone());
        let link_id_reject = StoredValue::new(em.link_id.clone());
        let needs_review = em.review_status == ReviewStatus::NeedsReview;
        let sender = if em.from_name.trim().is_empty() {
            em.from_address.clone()
        } else {
            em.from_name.clone()
        };
        let subj = if em.subject.trim().is_empty() {
            i18n.t("inbox.noSubject")
        } else {
            em.subject.clone()
        };
        let rec_ts = format_tr_datetime(&em.received_at);
        let src_lbl = link_source_label(i18n, em.link_source);
        let att_count = em.attachments.len();
        let email_for_body = StoredValue::new(em.clone());

        view! {
            <div
                class="p-3 flex-col gap-1"
                style="border-radius: var(--radius-sm); background: var(--bg-tertiary); border: 1px solid var(--border-color);"
            >
                <div class="flex items-start justify-between gap-2 flex-wrap">
                    <button
                        type="button"
                        class="flex items-start gap-2 min-w-0 text-left"
                        style="flex: 1; background: transparent; border: none; padding: 0; cursor: pointer; font-family: inherit; color: var(--text-primary);"
                        on:click=move |_| {
                            let id = link_id_toggle.clone();
                            expanded_emails.update(|set| {
                                if !set.remove(&id) {
                                    set.insert(id);
                                }
                            });
                        }
                    >
                        {move || {
                            if expanded_emails.get().contains(&link_id_chk) {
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
                                <Icon kind=IconKind::Mail size=12 style="color: var(--accent-primary); flex-shrink: 0;" />
                                <strong class="text-xs truncate" style="color: var(--text-primary);">
                                    {subj}
                                </strong>
                                {em.is_sent_by_me.then(|| view! {
                                    <span class="badge badge-muted" style="font-size: 0.65rem;">
                                        {tr!(i18n, "projects.sentBadge")}
                                    </span>
                                })}
                                {needs_review.then(|| view! {
                                    <span class="badge badge-warning" style="font-size: 0.65rem;">
                                        {tr!(i18n, "projects.needsReviewBadge")}
                                    </span>
                                })}
                                {(att_count > 0).then(|| view! {
                                    <span class="badge badge-muted flex items-center gap-1" style="font-size: 0.65rem;">
                                        <Icon kind=IconKind::Paperclip size=10 />
                                        {att_count}
                                    </span>
                                })}
                            </div>
                            <div class="text-xs text-muted flex items-center gap-2 flex-wrap">
                                <span class="truncate">{sender}</span>
                                <span>"·"</span>
                                <span>{rec_ts}</span>
                                <span>"·"</span>
                                <span>{src_lbl}</span>
                            </div>
                        </div>
                    </button>

                    <div class="flex items-center gap-1 flex-shrink-0">
                        <Show when=move || { needs_review && auth.can_write() }>
                            <button
                                type="button"
                                class="btn btn-primary btn-xs rounded-full"
                                disabled=move || busy.get()
                                on:click=move |_| review_link_quick(link_id_approve.get_value(), ReviewLinkAction::Approve)
                            >
                                {tr!(i18n, "projects.approveBtn")}
                            </button>
                            <button
                                type="button"
                                class="btn btn-outline-danger btn-xs rounded-full"
                                disabled=move || busy.get()
                                on:click=move |_| review_link_quick(link_id_reject.get_value(), ReviewLinkAction::Reject)
                            >
                                <Icon kind=IconKind::X size=11 />
                            </button>
                        </Show>
                    </div>
                </div>

                <Show when=move || expanded_emails.get().contains(&link_id_chk2)>
                    <InlineEmailPreviewBody
                        email=email_for_body.get_value()
                        on_open_full_modal=Callback::new(move |eid: String| modal_email_id.set(Some(eid)))
                    />
                </Show>
            </div>
        }
    };

    let render_subtask_card = move |sub: ProjectSubtaskDto,
                                    all_subtasks_count: usize,
                                    staged_proposals: Vec<ProjectProposalDto>| {
        let sid_toggle = sub.id.clone();
        let sid_chk = sub.id.clone();
        let sid_chk2 = sub.id.clone();
        let sid_done = StoredValue::new(sub.id.clone());
        let sid_reopen = StoredValue::new(sub.id.clone());
        let sid_approve = StoredValue::new(sub.id.clone());
        let sid_reject = StoredValue::new(sub.id.clone());
        let sid_del = StoredValue::new(sub.id.clone());
        let sid_del_chk = StoredValue::new(sub.id.clone());
        let sid_del_open = StoredValue::new(sub.id.clone());
        let sid_merge = StoredValue::new(sub.id.clone());
        let title_merge = StoredValue::new(sub.title.clone());
        let sub_for_edit = StoredValue::new(sub.clone());

        let kind_lbl = subtask_kind_label(i18n, sub.kind);
        let st_lbl = subtask_status_label(i18n, sub.status);
        let st_cls = subtask_status_badge_class(sub.status);
        let prio_lbl = priority_label(i18n, sub.priority);
        let prio_cls = priority_badge_class(sub.priority);
        let needs_review = sub.review_status == ReviewStatus::NeedsReview;
        let can_complete = !matches!(sub.status, SubtaskStatus::Done | SubtaskStatus::Archived);
        let can_reopen = sub.status == SubtaskStatus::Done;
        let dl_str = sub.deadline_at.as_deref().map(format_tr_datetime);
        let linked_emails = StoredValue::new(sub.linked_emails.clone());

        view! {
            <div
                class="p-4 flex-col gap-2"
                style="border-radius: var(--radius-md); background: var(--bg-secondary); border: 1px solid var(--border-color);"
            >
                <div class="flex items-start justify-between gap-2 flex-wrap">
                    <button
                        type="button"
                        class="flex items-start gap-2 text-left min-w-0"
                        style="flex: 1; background: transparent; border: none; padding: 0; cursor: pointer; font-family: inherit; color: var(--text-primary);"
                        on:click=move |_| {
                            let id = sid_toggle.clone();
                            expanded_subtasks.update(|set| {
                                if !set.remove(&id) {
                                    set.insert(id);
                                }
                            });
                        }
                    >
                        {move || {
                            if expanded_subtasks.get().contains(&sid_chk) {
                                view! {
                                    <Icon
                                        kind=IconKind::ChevronDown
                                        size=15
                                        style="color: var(--text-muted); margin-top: 2px; flex-shrink: 0;"
                                    />
                                }.into_any()
                            } else {
                                view! {
                                    <Icon
                                        kind=IconKind::ChevronRight
                                        size=15
                                        style="color: var(--text-muted); margin-top: 2px; flex-shrink: 0;"
                                    />
                                }.into_any()
                            }
                        }}
                        <div class="flex-col gap-1 min-w-0" style="flex: 1;">
                            <div class="flex items-center gap-2 flex-wrap">
                                <strong class="text-sm" style="color: var(--text-primary); word-break: break-word;">
                                    {sub.title}
                                </strong>
                                <span class="badge badge-muted" style="font-size: 0.68rem;">{kind_lbl}</span>
                                <span class=st_cls style="font-size: 0.68rem;">{st_lbl}</span>
                                <span class=prio_cls style="font-size: 0.68rem;">{prio_lbl}</span>
                                {needs_review.then(|| view! {
                                    <span class="badge badge-warning" style="font-size: 0.68rem;">
                                        {tr!(i18n, "projects.needsReviewBadge")}
                                    </span>
                                })}
                            </div>
                            <div class="flex items-center gap-3 flex-wrap text-xs text-muted">
                                {dl_str.map(|dl| view! {
                                    <span class="flex items-center gap-1">
                                        <Icon kind=IconKind::Clock size=11 />
                                        {dl}
                                    </span>
                                })}
                                <span>
                                    {i18n.tf("projects.subtaskMetaCounts", &[
                                        ("emails", &sub.email_count.to_string()),
                                        ("actions", &sub.open_action_count.to_string()),
                                    ])}
                                </span>
                            </div>
                        </div>
                    </button>

                    <Show when=move || auth.can_write()>
                        <div class="flex items-center gap-1 flex-wrap flex-shrink-0">
                            {needs_review.then(|| view! {
                                <>
                                    <button
                                        type="button"
                                        class="btn btn-primary btn-xs rounded-full"
                                        disabled=move || busy.get()
                                        on:click=move |_| review_subtask(sid_approve.get_value(), ReviewDecisionAction::Approve)
                                    >
                                        {tr!(i18n, "projects.approveBtn")}
                                    </button>
                                    <button
                                        type="button"
                                        class="btn btn-outline-danger btn-xs rounded-full"
                                        disabled=move || busy.get()
                                        on:click=move |_| review_subtask(sid_reject.get_value(), ReviewDecisionAction::Reject)
                                    >
                                        {tr!(i18n, "common.dismiss")}
                                    </button>
                                </>
                            })}
                            {can_complete.then(|| view! {
                                <button
                                    type="button"
                                    class="btn btn-primary btn-xs rounded-full"
                                    disabled=move || busy.get()
                                    on:click=move |_| complete_subtask(sid_done.get_value())
                                >
                                    {tr!(i18n, "actions.markDone")}
                                </button>
                            })}
                            {can_reopen.then(|| view! {
                                <button
                                    type="button"
                                    class="btn btn-secondary btn-xs rounded-full"
                                    disabled=move || busy.get()
                                    on:click=move |_| reopen_subtask(sid_reopen.get_value())
                                >
                                    {tr!(i18n, "actions.reopen")}
                                </button>
                            })}
                            <button
                                type="button"
                                class="btn btn-secondary btn-xs rounded-full"
                                on:click=move |_| sub_for_edit.with_value(|s| open_edit_subtask(s))
                            >
                                {tr!(i18n, "common.edit")}
                            </button>
                            {(all_subtasks_count >= 2).then(|| view! {
                                <button
                                    type="button"
                                    class="btn btn-ghost btn-xs rounded-full"
                                    on:click=move |_| {
                                        merge_subtask_target.set(String::new());
                                        merge_subtask_src.set(Some((sid_merge.get_value(), title_merge.get_value())));
                                    }
                                >
                                    {tr!(i18n, "projects.mergeBtn")}
                                </button>
                            })}
                            <Show
                                when=move || confirm_delete_subtask.get().as_deref() == Some(sid_del_chk.get_value().as_str())
                                fallback=move || view! {
                                    <button
                                        type="button"
                                        class="btn btn-outline-danger btn-xs rounded-full"
                                        on:click=move |_| confirm_delete_subtask.set(Some(sid_del_open.get_value()))
                                    >
                                        <Icon kind=IconKind::Trash size=11 />
                                    </button>
                                }
                            >
                                <button
                                    type="button"
                                    class="btn btn-outline-danger btn-xs rounded-full"
                                    disabled=move || busy.get()
                                    on:click=move |_| delete_subtask(sid_del.get_value())
                                >
                                    {tr!(i18n, "common.confirmDelete")}
                                </button>
                                <button
                                    type="button"
                                    class="btn btn-ghost btn-xs rounded-full"
                                    on:click=move |_| confirm_delete_subtask.set(None)
                                >
                                    {tr!(i18n, "common.cancel")}
                                </button>
                            </Show>
                        </div>
                    </Show>
                </div>

                // Living Summary & Next Step
                {(!sub.living_summary.trim().is_empty()).then(|| view! {
                    <p class="text-xs text-secondary m-0" style="line-height: 1.5; padding-left: 1.4rem;">
                        {sub.living_summary}
                    </p>
                })}
                {(!sub.next_step.trim().is_empty()).then(|| view! {
                    <div
                        class="text-xs flex items-center gap-2"
                        style="margin-left: 1.4rem; padding: 0.4rem 0.65rem; border-radius: var(--radius-sm); background: color-mix(in srgb, var(--accent-primary) 9%, var(--bg-tertiary)); border-left: 2px solid var(--accent-primary);"
                    >
                        <strong style="color: var(--accent-primary);">{tr!(i18n, "projects.nextStepLabel")}</strong>
                        <span class="text-primary">{sub.next_step}</span>
                    </div>
                })}

                // Staged subtask_update proposals for this subtask
                {(!staged_proposals.is_empty()).then(|| view! {
                    <div class="flex-col gap-2" style="margin-left: 1.4rem;">
                        {staged_proposals.into_iter().map(|prop| {
                            let pid_apply = StoredValue::new(prop.id.clone());
                            let pid_dismiss = StoredValue::new(prop.id.clone());
                            let parsed = serde_json::from_value::<SubtaskUpdateProposalPayload>(prop.payload.clone()).unwrap_or_default();
                            view! {
                                <div
                                    class="p-2 flex-col gap-1 text-xs"
                                    style="border-radius: var(--radius-sm); background: color-mix(in srgb, var(--warning) 10%, var(--bg-tertiary)); border: 1px solid color-mix(in srgb, var(--warning) 40%, var(--border-color));"
                                >
                                    <div class="flex items-center justify-between gap-2 flex-wrap">
                                        <span class="font-semibold flex items-center gap-1">
                                            <Icon kind=IconKind::Sparkles size=12 style="color: var(--warning);" />
                                            {tr!(i18n, "projects.stagedSubtaskUpdate")}
                                            <span class="badge badge-warning">{format_confidence_pct(prop.confidence)}</span>
                                        </span>
                                        <Show when=move || auth.can_write()>
                                            <div class="flex items-center gap-1">
                                                <button
                                                    type="button"
                                                    class="btn btn-primary btn-xs rounded-full"
                                                    disabled=move || busy.get()
                                                    on:click=move |_| handle_proposal_action(pid_apply.get_value(), ProposalM1Action::Apply)
                                                >
                                                    {tr!(i18n, "projects.applyUpdateBtn")}
                                                </button>
                                                <button
                                                    type="button"
                                                    class="btn btn-ghost btn-xs rounded-full"
                                                    disabled=move || busy.get()
                                                    on:click=move |_| handle_proposal_action(pid_dismiss.get_value(), ProposalM1Action::Dismiss)
                                                >
                                                    {tr!(i18n, "common.dismiss")}
                                                </button>
                                            </div>
                                        </Show>
                                    </div>
                                    {parsed.proposed_summary.map(|s| view! {
                                        <div class="text-secondary">{s}</div>
                                    })}
                                    {parsed.proposed_next_step.map(|ns| view! {
                                        <div><strong>{tr!(i18n, "projects.nextStepLabel")}</strong>{" "}{ns}</div>
                                    })}
                                </div>
                            }
                        }).collect_view()}
                    </div>
                })}

                // Nested Linked Emails Tree
                <Show when=move || expanded_subtasks.get().contains(&sid_chk2)>
                    <div class="flex-col gap-2 pt-2" style="padding-left: 1.4rem;">
                        {let emails_now = linked_emails.get_value();
                        if emails_now.is_empty() {
                            view! {
                                <div class="text-xs text-muted">{tr!(i18n, "projects.noLinkedEmails")}</div>
                            }.into_any()
                        } else {
                            emails_now
                                .into_iter()
                                .map(render_linked_email_row)
                                .collect_view()
                                .into_any()
                        }}
                    </div>
                </Show>
            </div>
        }
    };

    crate::context::bind_escape_close(
        Signal::derive(move || {
            edit_proj_open.get()
                || merge_proj_open.get()
                || subtask_modal_open.get()
                || merge_subtask_src.get().is_some()
                || editing_brief.get()
                || st_form_open.get()
                || mem_form_open.get()
                || modal_email_id.get().is_some()
        }),
        Callback::new(move |_| {
            edit_proj_open.set(false);
            merge_proj_open.set(false);
            subtask_modal_open.set(false);
            merge_subtask_src.set(None);
            editing_brief.set(false);
            st_form_open.set(false);
            mem_form_open.set(false);
            modal_email_id.set(None);
        }),
    );

    view! {
        <div class="glass-panel p-5 flex-col gap-4">
            <Show when=move || local_error.get().is_some()>
                <div class="alert alert-error flex items-center justify-between gap-2">
                    <span>{move || local_error.get().unwrap_or_default()}</span>
                    <button type="button" class="btn btn-ghost btn-xs" on:click=move |_| local_error.set(None)>
                        <Icon kind=IconKind::X size=13 />
                    </button>
                </div>
            </Show>

            {move || {
                if project_id.get().is_none() {
                    return view! {
                        <div class="py-8 text-center text-sm text-muted">
                            {tr!(i18n, "projects.selectProjectHint")}
                        </div>
                    }.into_any();
                }

                if loading.get() && detail.get().is_none() {
                    return view! {
                        <div class="py-8 text-center text-sm text-muted">
                            {tr!(i18n, "common.loading")}
                        </div>
                    }.into_any();
                }

                let Some(d) = detail.get() else {
                    return view! {
                        <div class="py-8 text-center text-sm text-muted">
                            {tr!(i18n, "projects.selectProjectHint")}
                        </div>
                    }.into_any();
                };

                let proj = d.project.clone();
                let proj_for_edit = StoredValue::new(proj.clone());
                let proj_for_brief = StoredValue::new(proj.living_brief.clone());
                let proj_color = proj.color.clone();
                let proj_st_lbl = project_status_label(i18n, proj.status);
                let proj_st_cls = project_status_badge_class(proj.status);
                let proj_needs_rev = proj.review_status == ReviewStatus::NeedsReview;
                let has_other_projects = all_projects
                    .get()
                    .iter()
                    .any(|p| p.id != proj.id && p.status != ProjectStatus::Archived);

                let brief_proposals: Vec<ProjectProposalDto> = d
                    .proposals
                    .iter()
                    .filter(|p| {
                        p.proposal_type == ProposalType::ProjectBriefUpdate
                            && p.status == ProposalStatus::NeedsReview
                    })
                    .cloned()
                    .collect();
                let m2_pending_proposals: Vec<ProjectProposalDto> = d
                    .proposals
                    .iter()
                    .filter(|p| {
                        p.status == ProposalStatus::NeedsReview
                            && matches!(
                                p.proposal_type,
                                ProposalType::DraftEmail
                                    | ProposalType::Alert
                                    | ProposalType::SkillUpdate
                            )
                    })
                    .cloned()
                    .collect();

                let subtasks_all = d.subtasks.clone();
                let subtasks_count = subtasks_all.len();
                let deliverables: Vec<ProjectSubtaskDto> = subtasks_all
                    .iter()
                    .filter(|s| s.kind == SubtaskKind::Deliverable)
                    .cloned()
                    .collect();
                let workstreams: Vec<ProjectSubtaskDto> = subtasks_all
                    .iter()
                    .filter(|s| s.kind == SubtaskKind::Workstream)
                    .cloned()
                    .collect();
                let all_proposals = d.proposals.clone();
                let unassigned_emails = d.unassigned_emails.clone();
                let stakeholders = d.stakeholders.clone();
                let memory_facts = d.memory_facts.clone();
                let sh_count = stakeholders.len();
                let skills_count = d.skills.len();
                let skills_pending_count = d
                    .skills
                    .iter()
                    .filter(|s| {
                        s.status == SkillStatus::Suggested
                            || s.review_status == ReviewStatus::NeedsReview
                    })
                    .count();
                let mem_count = memory_facts.len();
                let chat_href = format!("/chat?project={}", proj.id);

                view! {
                    <div class="flex-col gap-4">
                        // Project Header
                        <div class="flex items-start justify-between gap-3 flex-wrap">
                            <div class="flex-col gap-1 min-w-0" style="flex: 1;">
                                <div class="flex items-center gap-2 flex-wrap">
                                    <span
                                        style=format!("width: 12px; height: 12px; border-radius: 50%; background: {proj_color}; flex-shrink: 0;")
                                    />
                                    <h2 class="m-0 text-xl font-bold" style="word-break: break-word;">
                                        {proj.name.clone()}
                                    </h2>
                                    <span class=proj_st_cls>{proj_st_lbl}</span>
                                    {proj_needs_rev.then(|| view! {
                                        <span class="badge badge-warning">{tr!(i18n, "projects.needsReviewBadge")}</span>
                                    })}
                                </div>
                                {(!proj.description.trim().is_empty()).then(|| view! {
                                    <p class="text-xs text-secondary m-0">{proj.description.clone()}</p>
                                })}
                                <div class="text-xs text-muted flex items-center gap-2 flex-wrap mt-1">
                                    <span>
                                        {i18n.tf("projects.cardCounts", &[
                                            ("subtasks", &proj.subtask_count.to_string()),
                                            ("emails", &proj.email_count.to_string()),
                                        ])}
                                    </span>
                                    <span>"·"</span>
                                    <span>{format_tr_datetime(&proj.last_activity_at)}</span>
                                </div>
                            </div>

                            <div class="flex items-center gap-2 flex-wrap">
                                <A
                                    href=chat_href
                                    attr:class="btn btn-secondary btn-xs rounded-full"
                                >
                                    {tr!(i18n, "projects.askInChatBtn")}
                                </A>

                                <Show when=move || auth.can_write()>
                                    <div class="flex items-center gap-2 flex-wrap">
                                        {proj_needs_rev.then(|| view! {
                                            <>
                                                <button
                                                    type="button"
                                                    class="btn btn-primary btn-xs rounded-full"
                                                    disabled=move || busy.get()
                                                    on:click=move |_| review_current_project(ReviewDecisionAction::Approve)
                                                >
                                                    {tr!(i18n, "projects.approveBtn")}
                                                </button>
                                                <button
                                                    type="button"
                                                    class="btn btn-outline-danger btn-xs rounded-full"
                                                    disabled=move || busy.get()
                                                    on:click=move |_| review_current_project(ReviewDecisionAction::Reject)
                                                >
                                                    {tr!(i18n, "common.dismiss")}
                                                </button>
                                            </>
                                        })}
                                        <button
                                            type="button"
                                            class="btn btn-secondary btn-xs rounded-full"
                                            on:click=move |_| proj_for_edit.with_value(|p| open_edit_project(p))
                                        >
                                            {tr!(i18n, "common.edit")}
                                        </button>
                                        {has_other_projects.then(|| view! {
                                            <button
                                                type="button"
                                                class="btn btn-secondary btn-xs rounded-full"
                                                on:click=move |_| {
                                                    merge_target_pid.set(String::new());
                                                    merge_proj_open.set(true);
                                                }
                                            >
                                                {tr!(i18n, "projects.mergeBtn")}
                                            </button>
                                        })}
                                        <Show
                                            when=move || confirm_delete_proj.get()
                                            fallback=move || view! {
                                                <button
                                                    type="button"
                                                    class="btn btn-outline-danger btn-xs rounded-full"
                                                    on:click=move |_| confirm_delete_proj.set(true)
                                                >
                                                    <Icon kind=IconKind::Trash size=12 />
                                                </button>
                                            }
                                        >
                                            <button
                                                type="button"
                                                class="btn btn-outline-danger btn-xs rounded-full"
                                                disabled=move || busy.get()
                                                on:click=on_delete_project
                                            >
                                                {tr!(i18n, "common.confirmDelete")}
                                            </button>
                                            <button
                                                type="button"
                                                class="btn btn-ghost btn-xs rounded-full"
                                                on:click=move |_| confirm_delete_proj.set(false)
                                            >
                                                {tr!(i18n, "common.cancel")}
                                            </button>
                                        </Show>
                                    </div>
                                </Show>
                            </div>
                        </div>

                        // Editable Living Brief (opens modal on Edit)
                        <div
                            class="p-4 flex-col gap-2"
                            style="border-radius: var(--radius-md); background: var(--bg-tertiary); border-left: 3px solid var(--accent-primary);"
                        >
                            <div class="flex items-center justify-between gap-2">
                                <span class="text-xs font-semibold flex items-center gap-1" style="color: var(--accent-primary);">
                                    <Icon kind=IconKind::FileText size=13 />
                                    {tr!(i18n, "projects.livingBriefTitle")}
                                </span>
                                <Show when=move || auth.can_write()>
                                    <button
                                        type="button"
                                        class="btn btn-secondary btn-xs rounded-full"
                                        on:click=move |_| {
                                            brief_draft.set(proj_for_brief.get_value());
                                            editing_brief.set(true);
                                        }
                                    >
                                        {tr!(i18n, "common.edit")}
                                    </button>
                                </Show>
                            </div>

                            {if proj.living_brief.trim().is_empty() {
                                view! {
                                    <p class="text-xs text-muted m-0">
                                        {tr!(i18n, "projects.livingBriefEmpty")}
                                    </p>
                                }.into_any()
                            } else {
                                view! {
                                    <p class="text-sm text-primary m-0" style="line-height: 1.55; white-space: pre-wrap;">
                                        {proj.living_brief.clone()}
                                    </p>
                                }.into_any()
                            }}

                            // Staged project_brief_update proposals
                            {(!brief_proposals.is_empty()).then(|| view! {
                                <div class="flex-col gap-2 pt-2">
                                    {brief_proposals.into_iter().map(|prop| {
                                        let pid_apply = StoredValue::new(prop.id.clone());
                                        let pid_dismiss = StoredValue::new(prop.id.clone());
                                        let proposed_text = serde_json::from_value::<ProjectBriefUpdateProposalPayload>(prop.payload.clone())
                                            .map(|p| p.proposed_brief)
                                            .unwrap_or_default();
                                        view! {
                                            <div
                                                class="p-2 flex-col gap-1 text-xs"
                                                style="border-radius: var(--radius-sm); background: color-mix(in srgb, var(--warning) 10%, var(--bg-secondary)); border: 1px solid color-mix(in srgb, var(--warning) 40%, var(--border-color));"
                                            >
                                                <div class="flex items-center justify-between gap-2 flex-wrap">
                                                    <span class="font-semibold flex items-center gap-1">
                                                        <Icon kind=IconKind::Sparkles size=12 style="color: var(--warning);" />
                                                        {tr!(i18n, "projects.stagedBriefUpdate")}
                                                        <span class="badge badge-warning">{format_confidence_pct(prop.confidence)}</span>
                                                    </span>
                                                    <Show when=move || auth.can_write()>
                                                        <div class="flex items-center gap-1">
                                                            <button
                                                                type="button"
                                                                class="btn btn-primary btn-xs rounded-full"
                                                                disabled=move || busy.get()
                                                                on:click=move |_| handle_proposal_action(pid_apply.get_value(), ProposalM1Action::Apply)
                                                            >
                                                                {tr!(i18n, "projects.applyUpdateBtn")}
                                                            </button>
                                                            <button
                                                                type="button"
                                                                class="btn btn-ghost btn-xs rounded-full"
                                                                disabled=move || busy.get()
                                                                on:click=move |_| handle_proposal_action(pid_dismiss.get_value(), ProposalM1Action::Dismiss)
                                                            >
                                                                {tr!(i18n, "common.dismiss")}
                                                            </button>
                                                        </div>
                                                    </Show>
                                                </div>
                                                <p class="m-0 text-secondary" style="white-space: pre-wrap;">{proposed_text}</p>
                                            </div>
                                        }
                                    }).collect_view()}
                                </div>
                            })}
                        </div>

                        // Pending Milestone 2 Skill Proposals (Draft Emails, Alerts, Skill Updates)
                        {(!m2_pending_proposals.is_empty()).then(|| view! {
                            <div class="flex-col gap-2">
                                <h4 class="m-0 text-xs font-semibold uppercase text-muted flex items-center gap-2">
                                    <Icon kind=IconKind::Zap size=13 style="color: var(--accent-primary);" />
                                    {tr!(i18n, "projects.pendingActionsHeading")}
                                    <span class="badge badge-warning">{m2_pending_proposals.len()}</span>
                                </h4>
                                {m2_pending_proposals.into_iter().map(|prop| view! {
                                    <Milestone2ProposalCard
                                        proposal=prop
                                        show_project_badge=false
                                        on_review_draft=Callback::new(move |p| active_draft_proposal.set(Some(p)))
                                        on_mutated=on_mutated
                                    />
                                }).collect_view()}
                            </div>
                        })}

                        // Detail Sub-Tabs
                        <div class="pill-group" style="width: fit-content; flex-wrap: wrap;">
                            <button
                                type="button"
                                class=move || if sub_tab.get() == DetailSubTab::WorkstreamsMail { "pill-btn active" } else { "pill-btn" }
                                on:click=move |_| sub_tab.set(DetailSubTab::WorkstreamsMail)
                            >
                                {tr!(i18n, "projects.subtabWorkstreams")}
                                <span class="badge badge-muted">{subtasks_count}</span>
                            </button>
                            <button
                                type="button"
                                class=move || if sub_tab.get() == DetailSubTab::Stakeholders { "pill-btn active" } else { "pill-btn" }
                                on:click=move |_| sub_tab.set(DetailSubTab::Stakeholders)
                            >
                                {tr!(i18n, "projects.subtabStakeholders")}
                                <span class="badge badge-muted">{sh_count}</span>
                            </button>
                            <button
                                type="button"
                                class=move || if sub_tab.get() == DetailSubTab::Skills { "pill-btn active" } else { "pill-btn" }
                                on:click=move |_| sub_tab.set(DetailSubTab::Skills)
                            >
                                {tr!(i18n, "projects.subtabSkills")}
                                <span class={if skills_pending_count > 0 { "badge badge-warning" } else { "badge badge-muted" }}>
                                    {skills_count}
                                </span>
                            </button>
                            <button
                                type="button"
                                class=move || if sub_tab.get() == DetailSubTab::MemoryRules { "pill-btn active" } else { "pill-btn" }
                                on:click=move |_| sub_tab.set(DetailSubTab::MemoryRules)
                            >
                                {tr!(i18n, "projects.subtabMemory")}
                                <span class="badge badge-muted">{mem_count}</span>
                            </button>
                        </div>

                        // Sub-Tab Content
                        {move || match sub_tab.get() {
                            DetailSubTab::WorkstreamsMail => {
                                let delivs = deliverables.clone();
                                let works = workstreams.clone();
                                let props_ref = all_proposals.clone();
                                let unass = unassigned_emails.clone();

                                view! {
                                    <div class="flex-col gap-4">
                                        <div class="flex items-center justify-between gap-2 flex-wrap">
                                            <span class="text-xs text-secondary">
                                                {tr!(i18n, "projects.workstreamsDesc")}
                                            </span>
                                            <Show when=move || auth.can_write()>
                                                <button
                                                    type="button"
                                                    class="btn btn-primary btn-xs rounded-full"
                                                    on:click=move |_| open_new_subtask()
                                                >
                                                    {tr!(i18n, "projects.newSubtaskBtn")}
                                                </button>
                                            </Show>
                                        </div>

                                        {(!delivs.is_empty()).then(|| {
                                            let p_ref = props_ref.clone();
                                            view! {
                                                <div class="flex-col gap-2">
                                                    <h4 class="m-0 text-xs font-semibold uppercase text-muted">
                                                        {tr!(i18n, "projects.deliverablesHeading")}
                                                    </h4>
                                                    {delivs.into_iter().map(|s| {
                                                        let sid = s.id.clone();
                                                        let staged: Vec<ProjectProposalDto> = p_ref
                                                            .iter()
                                                            .filter(|p| p.proposal_type == ProposalType::SubtaskUpdate && p.subtask_id.as_deref() == Some(sid.as_str()))
                                                            .cloned()
                                                            .collect();
                                                        render_subtask_card(s, subtasks_count, staged)
                                                    }).collect_view()}
                                                </div>
                                            }
                                        })}

                                        {(!works.is_empty()).then(|| {
                                            let p_ref = props_ref.clone();
                                            view! {
                                                <div class="flex-col gap-2">
                                                    <h4 class="m-0 text-xs font-semibold uppercase text-muted">
                                                        {tr!(i18n, "projects.workstreamsHeading")}
                                                    </h4>
                                                    {works.into_iter().map(|s| {
                                                        let sid = s.id.clone();
                                                        let staged: Vec<ProjectProposalDto> = p_ref
                                                            .iter()
                                                            .filter(|p| p.proposal_type == ProposalType::SubtaskUpdate && p.subtask_id.as_deref() == Some(sid.as_str()))
                                                            .cloned()
                                                            .collect();
                                                        render_subtask_card(s, subtasks_count, staged)
                                                    }).collect_view()}
                                                </div>
                                            }
                                        })}

                                        {(subtasks_count == 0 && unass.is_empty()).then(|| view! {
                                            <div class="py-5 text-center text-xs text-muted">
                                                {tr!(i18n, "projects.noSubtasksEmpty")}
                                            </div>
                                        })}

                                        {(!unass.is_empty()).then(|| view! {
                                            <div class="flex-col gap-2">
                                                <h4 class="m-0 text-xs font-semibold uppercase text-muted">
                                                    {tr!(i18n, "projects.generalBucket")}
                                                    {format!(" ({})", unass.len())}
                                                </h4>
                                                {unass.into_iter().map(render_linked_email_row).collect_view()}
                                            </div>
                                        })}
                                    </div>
                                }.into_any()
                            }

                            DetailSubTab::Stakeholders => {
                                let sh_list = stakeholders.clone();
                                view! {
                                    <div class="flex-col gap-3">
                                        <div class="flex items-center justify-between gap-2 flex-wrap">
                                            <span class="text-xs text-secondary">
                                                {tr!(i18n, "projects.stakeholdersDesc")}
                                            </span>
                                            <Show when=move || auth.can_write()>
                                                <button
                                                    type="button"
                                                    class="btn btn-primary btn-xs rounded-full"
                                                    on:click=move |_| open_new_stakeholder()
                                                >
                                                    {tr!(i18n, "projects.addStakeholderBtn")}
                                                </button>
                                            </Show>
                                        </div>

                                        {if sh_list.is_empty() {
                                            view! {
                                                <div class="py-5 text-center text-xs text-muted">
                                                    {tr!(i18n, "projects.noStakeholders")}
                                                </div>
                                            }.into_any()
                                        } else {
                                            view! {
                                                <div class="flex-col gap-2">
                                                    {sh_list.into_iter().map(|s| {
                                                        let s_edit = StoredValue::new(s.clone());
                                                        let sid_app = StoredValue::new(s.id.clone());
                                                        let email_app = StoredValue::new(s.email_address.clone());
                                                        let sid_del = StoredValue::new(s.id.clone());
                                                        let sid_del_chk = StoredValue::new(s.id.clone());
                                                        let sid_del_open = StoredValue::new(s.id.clone());
                                                        let needs_rev = s.review_status == ReviewStatus::NeedsReview;
                                                        let title_name = if s.display_name.trim().is_empty() {
                                                            s.email_address.clone()
                                                        } else {
                                                            s.display_name.clone()
                                                        };

                                                        view! {
                                                            <div
                                                                class="p-3 flex items-start justify-between gap-3 flex-wrap"
                                                                style="border-radius: var(--radius-md); background: var(--bg-secondary); border: 1px solid var(--border-color);"
                                                            >
                                                                <div class="flex-col gap-1 min-w-0" style="flex: 1;">
                                                                    <div class="flex items-center gap-2 flex-wrap">
                                                                        <strong class="text-sm">{title_name}</strong>
                                                                        {(!s.role_label.trim().is_empty()).then(|| view! {
                                                                            <span class="badge badge-accent">{s.role_label.clone()}</span>
                                                                        })}
                                                                        {(!s.organization.trim().is_empty()).then(|| view! {
                                                                            <span class="badge badge-muted">{s.organization.clone()}</span>
                                                                        })}
                                                                        {needs_rev.then(|| view! {
                                                                            <span class="badge badge-warning">
                                                                                {tr!(i18n, "projects.needsReviewBadge")}
                                                                                {" · "}
                                                                                {format_confidence_pct(s.confidence)}
                                                                            </span>
                                                                        })}
                                                                    </div>
                                                                    <div class="text-xs text-muted">{s.email_address}</div>
                                                                    {s.reference_thread_subject.clone().filter(|t| !t.trim().is_empty()).map(|subj| view! {
                                                                        <div class="text-xs text-secondary flex items-center gap-1">
                                                                            <Icon kind=IconKind::Mail size=11 />
                                                                            <span>{tr!(i18n, "projects.referenceThreadLabel")}{": "}{subj}</span>
                                                                        </div>
                                                                    })}
                                                                    {(!s.notes.trim().is_empty()).then(|| view! {
                                                                        <p class="text-xs text-secondary m-0">{s.notes.clone()}</p>
                                                                    })}
                                                                </div>

                                                                <Show when=move || auth.can_write()>
                                                                    <div class="flex items-center gap-1 flex-shrink-0">
                                                                        {needs_rev.then(|| view! {
                                                                            <button
                                                                                type="button"
                                                                                class="btn btn-primary btn-xs rounded-full"
                                                                                disabled=move || busy.get()
                                                                                on:click=move |_| approve_stakeholder(sid_app.get_value(), email_app.get_value())
                                                                            >
                                                                                {tr!(i18n, "projects.approveBtn")}
                                                                            </button>
                                                                        })}
                                                                        <button
                                                                            type="button"
                                                                            class="btn btn-secondary btn-xs rounded-full"
                                                                            on:click=move |_| s_edit.with_value(|sh| open_edit_stakeholder(sh))
                                                                        >
                                                                            {tr!(i18n, "common.edit")}
                                                                        </button>
                                                                        <Show
                                                                            when=move || confirm_delete_stakeholder.get().as_deref() == Some(sid_del_chk.get_value().as_str())
                                                                            fallback=move || view! {
                                                                                <button
                                                                                    type="button"
                                                                                    class="btn btn-outline-danger btn-xs rounded-full"
                                                                                    on:click=move |_| confirm_delete_stakeholder.set(Some(sid_del_open.get_value()))
                                                                                >
                                                                                    <Icon kind=IconKind::Trash size=11 />
                                                                                </button>
                                                                            }
                                                                        >
                                                                            <button
                                                                                type="button"
                                                                                class="btn btn-outline-danger btn-xs rounded-full"
                                                                                disabled=move || busy.get()
                                                                                on:click=move |_| delete_stakeholder(sid_del.get_value())
                                                                            >
                                                                                {tr!(i18n, "common.confirmDelete")}
                                                                            </button>
                                                                            <button
                                                                                type="button"
                                                                                class="btn btn-ghost btn-xs rounded-full"
                                                                                on:click=move |_| confirm_delete_stakeholder.set(None)
                                                                            >
                                                                                {tr!(i18n, "common.cancel")}
                                                                            </button>
                                                                        </Show>
                                                                    </div>
                                                                </Show>
                                                            </div>
                                                        }
                                                    }).collect_view()}
                                                </div>
                                            }.into_any()
                                        }}
                                    </div>
                                }.into_any()
                            }

                            // Mounted outside the detail.get() closure below so background
                            // project:updated refreshes never unmount ProjectSkillsTab or close its modal.
                            DetailSubTab::Skills => view! { <span /> }.into_any(),

                            DetailSubTab::MemoryRules => {
                                let facts = memory_facts.clone();
                                view! {
                                    <div class="flex-col gap-3">
                                        <div class="flex items-center justify-between gap-2 flex-wrap">
                                            <span class="text-xs text-secondary">
                                                {tr!(i18n, "projects.memoryDesc")}
                                            </span>
                                            <Show when=move || auth.can_write()>
                                                <button
                                                    type="button"
                                                    class="btn btn-primary btn-xs rounded-full"
                                                    on:click=move |_| open_new_memory()
                                                >
                                                    {tr!(i18n, "projects.addMemoryBtn")}
                                                </button>
                                            </Show>
                                        </div>

                                        {if facts.is_empty() {
                                            view! {
                                                <div class="py-5 text-center text-xs text-muted">
                                                    {tr!(i18n, "projects.noMemoryFacts")}
                                                </div>
                                            }.into_any()
                                        } else {
                                            view! {
                                                <div class="flex-col gap-2">
                                                    {facts.into_iter().map(|m| {
                                                        let m_edit = StoredValue::new(m.clone());
                                                        let mid_tog = StoredValue::new(m.id.clone());
                                                        let next_active = !m.is_active;
                                                        let mid_del = StoredValue::new(m.id.clone());
                                                        let mid_del_chk = StoredValue::new(m.id.clone());
                                                        let mid_del_open = StoredValue::new(m.id.clone());
                                                        let ft_lbl = memory_fact_type_label(i18n, m.fact_type);
                                                        let src_lbl = memory_source_label(i18n, &m.created_from);
                                                        let active_now = m.is_active;

                                                        view! {
                                                            <div
                                                                class="p-3 flex items-start justify-between gap-3 flex-wrap"
                                                                style=if active_now {
                                                                    "border-radius: var(--radius-md); background: var(--bg-secondary); border: 1px solid var(--border-color);"
                                                                } else {
                                                                    "border-radius: var(--radius-md); background: var(--bg-secondary); border: 1px dashed var(--border-color); opacity: 0.65;"
                                                                }
                                                            >
                                                                <div class="flex-col gap-1 min-w-0" style="flex: 1;">
                                                                    <div class="flex items-center gap-2 flex-wrap">
                                                                        <span class="badge badge-accent" style="font-size: 0.68rem;">{ft_lbl}</span>
                                                                        <span class="badge badge-muted" style="font-size: 0.68rem;">{src_lbl}</span>
                                                                        {(!active_now).then(|| view! {
                                                                            <span class="badge badge-muted" style="font-size: 0.68rem;">{tr!(i18n, "common.disabled")}</span>
                                                                        })}
                                                                    </div>
                                                                    <div class="text-sm text-primary" style="word-break: break-word;">
                                                                        {m.pattern_summary}
                                                                    </div>
                                                                </div>

                                                                <Show when=move || auth.can_write()>
                                                                    <div class="flex items-center gap-1 flex-shrink-0">
                                                                        <button
                                                                            type="button"
                                                                            class=if active_now { "btn btn-secondary btn-xs rounded-full" } else { "btn btn-ghost btn-xs rounded-full" }
                                                                            disabled=move || busy.get()
                                                                            on:click=move |_| toggle_memory_active(mid_tog.get_value(), next_active)
                                                                        >
                                                                            {if active_now {
                                                                                i18n.t("common.enabled")
                                                                            } else {
                                                                                i18n.t("common.disabled")
                                                                            }}
                                                                        </button>
                                                                        <button
                                                                            type="button"
                                                                            class="btn btn-secondary btn-xs rounded-full"
                                                                            on:click=move |_| m_edit.with_value(|mf| open_edit_memory(mf))
                                                                        >
                                                                            {tr!(i18n, "common.edit")}
                                                                        </button>
                                                                        <Show
                                                                            when=move || confirm_delete_mem.get().as_deref() == Some(mid_del_chk.get_value().as_str())
                                                                            fallback=move || view! {
                                                                                <button
                                                                                    type="button"
                                                                                    class="btn btn-outline-danger btn-xs rounded-full"
                                                                                    on:click=move |_| confirm_delete_mem.set(Some(mid_del_open.get_value()))
                                                                                >
                                                                                    <Icon kind=IconKind::Trash size=11 />
                                                                                </button>
                                                                            }
                                                                        >
                                                                            <button
                                                                                type="button"
                                                                                class="btn btn-outline-danger btn-xs rounded-full"
                                                                                disabled=move || busy.get()
                                                                                on:click=move |_| delete_memory(mid_del.get_value())
                                                                            >
                                                                                {tr!(i18n, "common.confirmDelete")}
                                                                            </button>
                                                                            <button
                                                                                type="button"
                                                                                class="btn btn-ghost btn-xs rounded-full"
                                                                                on:click=move |_| confirm_delete_mem.set(None)
                                                                            >
                                                                                {tr!(i18n, "common.cancel")}
                                                                            </button>
                                                                        </Show>
                                                                    </div>
                                                                </Show>
                                                            </div>
                                                        }
                                                    }).collect_view()}
                                                </div>
                                            }.into_any()
                                        }}
                                    </div>
                                }.into_any()
                            }
                        }}
                    </div>
                }.into_any()
            }}

            // Skills Sub-Tab mounted outside the detail.get() teardown closure so background
            // WebSocket project:updated reloads update skills reactively without closing the modal.
            <Show when=move || {
                project_id.get().is_some()
                    && detail.get().is_some()
                    && sub_tab.get() == DetailSubTab::Skills
            }>
                <ProjectSkillsTab
                    project_id=project_id
                    skills=detail_skills_sig
                    stakeholders=detail_stakeholders_sig
                    on_mutated=on_mutated
                />
            </Show>

            // Edit Project Modal
            <Show when=move || edit_proj_open.get()>
                <div class="modal-backdrop-resp" on:click=move |_| edit_proj_open.set(false)>
                    <div class="modal-panel-resp glass-panel" role="dialog" aria-modal="true" style="width: 500px; max-width: 95vw;" on:click=move |ev| ev.stop_propagation()>
                        <div class="modal-header-resp">
                            <h3 class="m-0">{tr!(i18n, "projects.editProjectTitle")}</h3>
                            <button type="button" class="btn btn-ghost btn-sm" aria-label=move || i18n.t("common.close") on:click=move |_| edit_proj_open.set(false)>
                                <Icon kind=IconKind::X size=16 />
                            </button>
                        </div>
                        <form class="modal-body-resp flex-col gap-3" style="padding: 1.25rem;" on:submit=on_save_project>
                            <div class="flex-col gap-1">
                                <label class="text-xs font-semibold text-secondary">{tr!(i18n, "projects.fieldName")}</label>
                                <input
                                    type="text"
                                    class="form-input"
                                    required=true
                                    prop:value=move || ep_name.get()
                                    on:input=move |ev| ep_name.set(event_target_value(&ev))
                                />
                            </div>
                            <div class="flex-col gap-1">
                                <label class="text-xs font-semibold text-secondary">{tr!(i18n, "projects.fieldDescription")}</label>
                                <input
                                    type="text"
                                    class="form-input"
                                    prop:value=move || ep_desc.get()
                                    on:input=move |ev| ep_desc.set(event_target_value(&ev))
                                />
                            </div>
                            <div class="flex-col gap-1">
                                <label class="text-xs font-semibold text-secondary">{tr!(i18n, "projects.fieldStatus")}</label>
                                <CustomSelect
                                    options=Signal::derive(move || vec![
                                        SelectOption::new("active", i18n.t("projects.status.active")),
                                        SelectOption::new("paused", i18n.t("projects.status.paused")),
                                        SelectOption::new("completed", i18n.t("projects.status.completed")),
                                        SelectOption::new("archived", i18n.t("projects.status.archived")),
                                    ])
                                    value=ep_status
                                    on_change=Callback::new(move |v: String| ep_status.set(v))
                                />
                            </div>
                            <div class="flex-col gap-1">
                                <label class="text-xs font-semibold text-secondary">{tr!(i18n, "projects.fieldColor")}</label>
                                <div class="flex items-center gap-2 flex-wrap">
                                    {PROJECT_COLOR_PRESETS.iter().map(|&hex| {
                                        let h = hex.to_string();
                                        let h_cmp = h.clone();
                                        view! {
                                            <button
                                                type="button"
                                                style=move || format!(
                                                    "width: 24px; height: 24px; border-radius: 999px; background: {hex}; border: {}; cursor: pointer;",
                                                    if ep_color.get() == h_cmp { "2px solid var(--text-primary)" } else { "2px solid transparent" }
                                                )
                                                on:click=move |_| ep_color.set(h.clone())
                                            />
                                        }
                                    }).collect_view()}
                                </div>
                            </div>
                            <div class="flex items-center justify-end gap-2 pt-2">
                                <button type="button" class="btn btn-ghost btn-sm rounded-full" on:click=move |_| edit_proj_open.set(false)>
                                    {tr!(i18n, "common.cancel")}
                                </button>
                                <button type="submit" class="btn btn-primary btn-sm rounded-full" disabled=move || busy.get()>
                                    {tr!(i18n, "common.save")}
                                </button>
                            </div>
                        </form>
                    </div>
                </div>
            </Show>

            // Merge Project Modal
            <Show when=move || merge_proj_open.get()>
                <div class="modal-backdrop-resp" on:click=move |_| merge_proj_open.set(false)>
                    <div class="modal-panel-resp glass-panel" role="dialog" aria-modal="true" style="width: 460px; max-width: 95vw;" on:click=move |ev| ev.stop_propagation()>
                        <div class="modal-header-resp">
                            <h3 class="m-0">{tr!(i18n, "projects.mergeProjectTitle")}</h3>
                            <button type="button" class="btn btn-ghost btn-sm" aria-label=move || i18n.t("common.close") on:click=move |_| merge_proj_open.set(false)>
                                <Icon kind=IconKind::X size=16 />
                            </button>
                        </div>
                        <form class="modal-body-resp flex-col gap-3" style="padding: 1.25rem;" on:submit=on_merge_project>
                            <p class="text-xs text-secondary m-0">{tr!(i18n, "projects.mergeProjectDesc")}</p>
                            <CustomSelect
                                placeholder=Signal::derive(move || i18n.t("projects.selectTargetProject"))
                                options=Signal::derive(move || {
                                    let cur = project_id.get().unwrap_or_default();
                                    all_projects
                                        .get()
                                        .into_iter()
                                        .filter(|p| p.id != cur && p.status != ProjectStatus::Archived)
                                        .map(|p| SelectOption::new(p.id, p.name))
                                        .collect()
                                })
                                value=merge_target_pid
                                on_change=Callback::new(move |v: String| merge_target_pid.set(v))
                            />
                            <div class="flex items-center justify-end gap-2 pt-2">
                                <button type="button" class="btn btn-ghost btn-sm rounded-full" on:click=move |_| merge_proj_open.set(false)>
                                    {tr!(i18n, "common.cancel")}
                                </button>
                                <button
                                    type="submit"
                                    class="btn btn-primary btn-sm rounded-full"
                                    disabled=move || busy.get() || merge_target_pid.get().trim().is_empty()
                                >
                                    {tr!(i18n, "projects.mergeConfirmBtn")}
                                </button>
                            </div>
                        </form>
                    </div>
                </div>
            </Show>

            // Create / Edit Subtask Modal
            <Show when=move || subtask_modal_open.get()>
                <div class="modal-backdrop-resp" on:click=move |_| subtask_modal_open.set(false)>
                    <div class="modal-panel-resp glass-panel" role="dialog" aria-modal="true" style="width: 520px; max-width: 95vw;" on:click=move |ev| ev.stop_propagation()>
                        <div class="modal-header-resp">
                            <h3 class="m-0">
                                {move || if editing_subtask_id.get().is_some() {
                                    i18n.t("projects.editSubtaskTitle")
                                } else {
                                    i18n.t("projects.newSubtaskTitle")
                                }}
                            </h3>
                            <button type="button" class="btn btn-ghost btn-sm" aria-label=move || i18n.t("common.close") on:click=move |_| subtask_modal_open.set(false)>
                                <Icon kind=IconKind::X size=16 />
                            </button>
                        </div>
                        <form class="modal-body-resp flex-col gap-3" style="padding: 1.25rem;" on:submit=on_save_subtask>
                            <div class="flex-col gap-1">
                                <label class="text-xs font-semibold text-secondary">{tr!(i18n, "projects.subtaskFieldTitle")}</label>
                                <input
                                    type="text"
                                    class="form-input"
                                    required=true
                                    prop:value=move || st_title.get()
                                    on:input=move |ev| st_title.set(event_target_value(&ev))
                                />
                            </div>
                            <div class="flex gap-2 flex-wrap">
                                <div class="flex-col gap-1" style="flex: 1; min-width: 140px;">
                                    <label class="text-xs font-semibold text-secondary">{tr!(i18n, "projects.subtaskFieldKind")}</label>
                                    <CustomSelect
                                        options=Signal::derive(move || vec![
                                            SelectOption::new("deliverable", i18n.t("projects.kind.deliverable")),
                                            SelectOption::new("workstream", i18n.t("projects.kind.workstream")),
                                        ])
                                        value=st_kind
                                        on_change=Callback::new(move |v: String| st_kind.set(v))
                                    />
                                </div>
                                <div class="flex-col gap-1" style="flex: 1; min-width: 140px;">
                                    <label class="text-xs font-semibold text-secondary">{tr!(i18n, "actions.priorityLabel")}</label>
                                    <CustomSelect
                                        options=Signal::derive(move || vec![
                                            SelectOption::new("high", i18n.t("actions.priority.high")),
                                            SelectOption::new("medium", i18n.t("actions.priority.medium")),
                                            SelectOption::new("low", i18n.t("actions.priority.low")),
                                        ])
                                        value=st_priority
                                        on_change=Callback::new(move |v: String| st_priority.set(v))
                                    />
                                </div>
                            </div>
                            <div class="flex gap-2 flex-wrap">
                                <div class="flex-col gap-1" style="flex: 1; min-width: 140px;">
                                    <label class="text-xs font-semibold text-secondary">{tr!(i18n, "projects.fieldStatus")}</label>
                                    <CustomSelect
                                        options=Signal::derive(move || vec![
                                            SelectOption::new("active", i18n.t("projects.subtaskStatus.active")),
                                            SelectOption::new("waiting", i18n.t("projects.subtaskStatus.waiting")),
                                            SelectOption::new("done", i18n.t("projects.subtaskStatus.done")),
                                            SelectOption::new("archived", i18n.t("projects.subtaskStatus.archived")),
                                        ])
                                        value=st_status
                                        on_change=Callback::new(move |v: String| st_status.set(v))
                                    />
                                </div>
                                <div class="flex-col gap-1" style="flex: 1; min-width: 140px;">
                                    <label class="text-xs font-semibold text-secondary">{tr!(i18n, "actions.deadlineLabel")}</label>
                                    <input
                                        type="date"
                                        class="form-input"
                                        prop:value=move || st_deadline.get()
                                        on:input=move |ev| st_deadline.set(event_target_value(&ev))
                                    />
                                </div>
                            </div>
                            <div class="flex-col gap-1">
                                <label class="text-xs font-semibold text-secondary">{tr!(i18n, "projects.subtaskFieldSummary")}</label>
                                <textarea
                                    class="form-input"
                                    rows="3"
                                    prop:value=move || st_summary.get()
                                    on:input=move |ev| st_summary.set(event_target_value(&ev))
                                />
                            </div>
                            <div class="flex-col gap-1">
                                <label class="text-xs font-semibold text-secondary">{tr!(i18n, "projects.nextStepLabel")}</label>
                                <input
                                    type="text"
                                    class="form-input"
                                    prop:value=move || st_next_step.get()
                                    on:input=move |ev| st_next_step.set(event_target_value(&ev))
                                />
                            </div>
                            <div class="flex items-center justify-end gap-2 pt-2">
                                <button type="button" class="btn btn-ghost btn-sm rounded-full" on:click=move |_| subtask_modal_open.set(false)>
                                    {tr!(i18n, "common.cancel")}
                                </button>
                                <button type="submit" class="btn btn-primary btn-sm rounded-full" disabled=move || busy.get()>
                                    {tr!(i18n, "common.save")}
                                </button>
                            </div>
                        </form>
                    </div>
                </div>
            </Show>

            // Merge Subtask Modal
            <Show when=move || merge_subtask_src.get().is_some()>
                <div class="modal-backdrop-resp" on:click=move |_| merge_subtask_src.set(None)>
                    <div class="modal-panel-resp glass-panel" role="dialog" aria-modal="true" style="width: 460px; max-width: 95vw;" on:click=move |ev| ev.stop_propagation()>
                        <div class="modal-header-resp">
                            <h3 class="m-0">{tr!(i18n, "projects.mergeSubtaskTitle")}</h3>
                            <button type="button" class="btn btn-ghost btn-sm" aria-label=move || i18n.t("common.close") on:click=move |_| merge_subtask_src.set(None)>
                                <Icon kind=IconKind::X size=16 />
                            </button>
                        </div>
                        <form class="modal-body-resp flex-col gap-3" style="padding: 1.25rem;" on:submit=on_merge_subtask>
                            <p class="text-xs text-secondary m-0">
                                {move || {
                                    let name = merge_subtask_src.get().map(|(_, t)| t).unwrap_or_default();
                                    i18n.tf("projects.mergeSubtaskDesc", &[("title", &name)])
                                }}
                            </p>
                            <CustomSelect
                                placeholder=Signal::derive(move || i18n.t("projects.selectTargetSubtask"))
                                options=Signal::derive(move || {
                                    let src_id = merge_subtask_src.get().map(|(id, _)| id).unwrap_or_default();
                                    detail
                                        .get()
                                        .map(|d| {
                                            d.subtasks
                                                .into_iter()
                                                .filter(|s| s.id != src_id && s.status != SubtaskStatus::Archived)
                                                .map(|s| SelectOption::new(s.id, s.title))
                                                .collect()
                                        })
                                        .unwrap_or_default()
                                })
                                value=merge_subtask_target
                                on_change=Callback::new(move |v: String| merge_subtask_target.set(v))
                            />
                            <div class="flex items-center justify-end gap-2 pt-2">
                                <button type="button" class="btn btn-ghost btn-sm rounded-full" on:click=move |_| merge_subtask_src.set(None)>
                                    {tr!(i18n, "common.cancel")}
                                </button>
                                <button
                                    type="submit"
                                    class="btn btn-primary btn-sm rounded-full"
                                    disabled=move || busy.get() || merge_subtask_target.get().trim().is_empty()
                                >
                                    {tr!(i18n, "projects.mergeConfirmBtn")}
                                </button>
                            </div>
                        </form>
                    </div>
                </div>
            </Show>

            // Edit Living Brief Modal
            <Show when=move || editing_brief.get()>
                <div class="modal-backdrop-resp" on:click=move |_| editing_brief.set(false)>
                    <div class="modal-panel-resp glass-panel" role="dialog" aria-modal="true" style="width: 560px; max-width: 95vw;" on:click=move |ev| ev.stop_propagation()>
                        <div class="modal-header-resp">
                            <h3 class="m-0">{tr!(i18n, "projects.livingBriefTitle")}</h3>
                            <button type="button" class="btn btn-ghost btn-sm" aria-label=move || i18n.t("common.close") on:click=move |_| editing_brief.set(false)>
                                <Icon kind=IconKind::X size=16 />
                            </button>
                        </div>
                        <div class="modal-body-resp flex-col gap-3" style="padding: 1.25rem;">
                            <textarea
                                class="form-input"
                                rows="8"
                                placeholder=move || i18n.t("projects.livingBriefPlaceholder")
                                prop:value=move || brief_draft.get()
                                on:input=move |ev| brief_draft.set(event_target_value(&ev))
                            />
                            <div class="flex items-center justify-end gap-2 pt-2">
                                <button
                                    type="button"
                                    class="btn btn-ghost btn-sm rounded-full"
                                    on:click=move |_| editing_brief.set(false)
                                >
                                    {tr!(i18n, "common.cancel")}
                                </button>
                                <button
                                    type="button"
                                    class="btn btn-primary btn-sm rounded-full"
                                    disabled=move || busy.get()
                                    on:click=on_save_brief
                                >
                                    {tr!(i18n, "common.save")}
                                </button>
                            </div>
                        </div>
                    </div>
                </div>
            </Show>

            // Add / Edit Stakeholder Modal
            <Show when=move || st_form_open.get()>
                <div class="modal-backdrop-resp" on:click=move |_| st_form_open.set(false)>
                    <div class="modal-panel-resp glass-panel" role="dialog" aria-modal="true" style="width: 520px; max-width: 95vw;" on:click=move |ev| ev.stop_propagation()>
                        <div class="modal-header-resp">
                            <h3 class="m-0">
                                {move || if editing_stakeholder_id.get().is_some() {
                                    i18n.t("projects.editStakeholderTitle")
                                } else {
                                    i18n.t("projects.addStakeholderBtn")
                                }}
                            </h3>
                            <button type="button" class="btn btn-ghost btn-sm" aria-label=move || i18n.t("common.close") on:click=move |_| st_form_open.set(false)>
                                <Icon kind=IconKind::X size=16 />
                            </button>
                        </div>
                        <form class="modal-body-resp flex-col gap-3" style="padding: 1.25rem;" on:submit=on_save_stakeholder>
                            <div class="flex gap-2 flex-wrap">
                                <div class="flex-col gap-1" style="flex: 1; min-width: 200px;">
                                    <label class="text-xs font-semibold text-secondary">{tr!(i18n, "projects.stakeholderEmailPlaceholder")}</label>
                                    <input
                                        type="email"
                                        class="form-input"
                                        required=true
                                        placeholder=move || i18n.t("projects.stakeholderEmailPlaceholder")
                                        prop:value=move || sh_email.get()
                                        on:input=move |ev| sh_email.set(event_target_value(&ev))
                                    />
                                </div>
                                <div class="flex-col gap-1" style="flex: 1; min-width: 180px;">
                                    <label class="text-xs font-semibold text-secondary">{tr!(i18n, "projects.stakeholderNamePlaceholder")}</label>
                                    <input
                                        type="text"
                                        class="form-input"
                                        placeholder=move || i18n.t("projects.stakeholderNamePlaceholder")
                                        prop:value=move || sh_name.get()
                                        on:input=move |ev| sh_name.set(event_target_value(&ev))
                                    />
                                </div>
                            </div>
                            <div class="flex gap-2 flex-wrap">
                                <div class="flex-col gap-1" style="flex: 1; min-width: 180px;">
                                    <label class="text-xs font-semibold text-secondary">{tr!(i18n, "projects.stakeholderRolePlaceholder")}</label>
                                    <input
                                        type="text"
                                        class="form-input"
                                        placeholder=move || i18n.t("projects.stakeholderRolePlaceholder")
                                        prop:value=move || sh_role.get()
                                        on:input=move |ev| sh_role.set(event_target_value(&ev))
                                    />
                                </div>
                                <div class="flex-col gap-1" style="flex: 1; min-width: 180px;">
                                    <label class="text-xs font-semibold text-secondary">{tr!(i18n, "projects.stakeholderOrgPlaceholder")}</label>
                                    <input
                                        type="text"
                                        class="form-input"
                                        placeholder=move || i18n.t("projects.stakeholderOrgPlaceholder")
                                        prop:value=move || sh_org.get()
                                        on:input=move |ev| sh_org.set(event_target_value(&ev))
                                    />
                                </div>
                            </div>
                            <div class="flex-col gap-1">
                                <label class="text-xs font-semibold text-secondary">{tr!(i18n, "projects.stakeholderNotesPlaceholder")}</label>
                                <textarea
                                    class="form-input"
                                    rows="3"
                                    placeholder=move || i18n.t("projects.stakeholderNotesPlaceholder")
                                    prop:value=move || sh_notes.get()
                                    on:input=move |ev| sh_notes.set(event_target_value(&ev))
                                />
                            </div>
                            <div class="flex items-center justify-end gap-2 pt-2">
                                <button type="button" class="btn btn-ghost btn-sm rounded-full" on:click=move |_| st_form_open.set(false)>
                                    {tr!(i18n, "common.cancel")}
                                </button>
                                <button type="submit" class="btn btn-primary btn-sm rounded-full" disabled=move || busy.get()>
                                    {tr!(i18n, "common.save")}
                                </button>
                            </div>
                        </form>
                    </div>
                </div>
            </Show>

            // Add / Edit Memory & Rules Modal
            <Show when=move || mem_form_open.get()>
                <div class="modal-backdrop-resp" on:click=move |_| mem_form_open.set(false)>
                    <div class="modal-panel-resp glass-panel" role="dialog" aria-modal="true" style="width: 520px; max-width: 95vw;" on:click=move |ev| ev.stop_propagation()>
                        <div class="modal-header-resp">
                            <h3 class="m-0">
                                {move || if editing_mem_id.get().is_some() {
                                    i18n.t("projects.editMemoryTitle")
                                } else {
                                    i18n.t("projects.addMemoryBtn")
                                }}
                            </h3>
                            <button type="button" class="btn btn-ghost btn-sm" aria-label=move || i18n.t("common.close") on:click=move |_| mem_form_open.set(false)>
                                <Icon kind=IconKind::X size=16 />
                            </button>
                        </div>
                        <form class="modal-body-resp flex-col gap-3" style="padding: 1.25rem;" on:submit=on_save_memory>
                            <div class="flex-col gap-1">
                                <label class="text-xs font-semibold text-secondary">{tr!(i18n, "projects.subtabMemory")}</label>
                                <CustomSelect
                                    options=Signal::derive(move || vec![
                                        SelectOption::new("routing_positive", i18n.t("projects.memoryType.routingPositive")),
                                        SelectOption::new("routing_negative", i18n.t("projects.memoryType.routingNegative")),
                                        SelectOption::new("terminology", i18n.t("projects.memoryType.terminology")),
                                        SelectOption::new("decision", i18n.t("projects.memoryType.decision")),
                                        SelectOption::new("stakeholder_rule", i18n.t("projects.memoryType.stakeholderRule")),
                                        SelectOption::new("user_preference", i18n.t("projects.memoryType.userPreference")),
                                    ])
                                    value=mem_type
                                    on_change=Callback::new(move |v: String| mem_type.set(v))
                                />
                            </div>
                            <div class="flex-col gap-1">
                                <label class="text-xs font-semibold text-secondary">{tr!(i18n, "projects.memorySummaryPlaceholder")}</label>
                                <textarea
                                    class="form-input"
                                    rows="4"
                                    required=true
                                    placeholder=move || i18n.t("projects.memorySummaryPlaceholder")
                                    prop:value=move || mem_summary.get()
                                    on:input=move |ev| mem_summary.set(event_target_value(&ev))
                                />
                            </div>
                            <div class="flex items-center justify-end gap-2 pt-2">
                                <button type="button" class="btn btn-ghost btn-sm rounded-full" on:click=move |_| mem_form_open.set(false)>
                                    {tr!(i18n, "common.cancel")}
                                </button>
                                <button type="submit" class="btn btn-primary btn-sm rounded-full" disabled=move || busy.get()>
                                    {tr!(i18n, "common.save")}
                                </button>
                            </div>
                        </form>
                    </div>
                </div>
            </Show>

            // Full EmailViewer Modal (optional deeper reader right inside Projects)
            <Show when=move || modal_email_id.get().is_some()>
                <div class="modal-backdrop-resp" on:click=move |_| modal_email_id.set(None)>
                    <div class="modal-panel-resp glass-panel" role="dialog" aria-modal="true" style="width: 920px; max-width: 96vw; height: 86vh;" on:click=move |ev| ev.stop_propagation()>
                        <div class="modal-header-resp">
                            <h3 class="m-0">{tr!(i18n, "actions.viewEmail")}</h3>
                            <button type="button" class="btn btn-ghost btn-sm" aria-label=move || i18n.t("common.close") on:click=move |_| modal_email_id.set(None)>
                                <Icon kind=IconKind::X size=16 />
                            </button>
                        </div>
                        <div class="modal-body-resp" style="padding: 1rem;">
                            <EmailViewer
                                selected_email_id=modal_email_id
                                on_mutated=Callback::new(move |_| on_mutated.run(None))
                                on_open_compose=Callback::new(move |payload| compose_launch.set(Some(payload)))
                            />
                        </div>
                    </div>
                </div>
            </Show>

            <ComposeDrawer launch=compose_launch />

            <ProposalDraftReviewModal
                proposal=active_draft_proposal
                on_mutated=on_mutated
                on_open_project=on_select_project
            />
        </div>
    }
}
