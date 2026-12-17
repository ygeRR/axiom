use axiom_server::db::{now_iso, DbPool};
use axiom_server::error::AppError;
use axiom_server::routes::build_app_router;
use axiom_server::services::projects::ProjectService;
use axiom_server::services::settings::SettingsService;
use axiom_server::services::ws::WsHub;
use axiom_server::state::AppState;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axiom_shared::projects::{
    BulkApproveResponse, CreateMemoryFactRequest, CreateProjectRequest, CreateSubtaskRequest,
    DiscoveryStatusDto, LinkSource, ManualLinkEmailRequest, MemoryFactType, ProjectDetailDto,
    ProjectProposalDto, ProjectReviewQueueDto, ProjectStatus, ProjectSummaryDto, ProposalStatus,
    ReviewStatus, SubtaskKind, SubtaskStatus, UpdateMemoryFactRequest, UpdateProjectRequest,
    UpdateSubtaskRequest, UpsertStakeholderRequest,
};
use axiom_shared::Priority;
use rusqlite::params;
use serde_json::{json, Value};
use tower::ServiceExt;

struct TestHarness {
    _dir: tempfile::TempDir,
    db: DbPool,
    ws: WsHub,
    svc: ProjectService,
}

fn setup_harness() -> TestHarness {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = DbPool::new(dir.path().join("sqlite.db")).expect("DbPool::new");
    let settings = SettingsService::new(db.clone());
    let ws = WsHub::new();
    let svc = ProjectService::new(db.clone(), settings, ws.clone());
    TestHarness {
        _dir: dir,
        db,
        ws,
        svc,
    }
}

fn seed_user(conn: &rusqlite::Connection, user_id: &str, username: &str, ts: &str) {
    conn.execute(
        "INSERT INTO users (id, username, display_name, role, password_hash, created_at, updated_at)
         VALUES (?1, ?2, ?2, 'admin', 'hash', ?3, ?3)",
        params![user_id, username, ts],
    )
    .unwrap();
}

fn seed_account(conn: &rusqlite::Connection, account_id: &str, user_id: &str, email: &str, ts: &str) {
    conn.execute(
        "INSERT INTO email_accounts (id, user_id, provider_type, email_address, display_name, credentials_enc, created_at, updated_at)
         VALUES (?1, ?2, 'imap', ?3, ?3, 'enc', ?4, ?4)",
        params![account_id, user_id, email, ts],
    )
    .unwrap();
}

fn seed_thread(
    conn: &rusqlite::Connection,
    thread_id: &str,
    user_id: &str,
    account_id: &str,
    subject: &str,
    ts: &str,
) {
    conn.execute(
        "INSERT INTO email_threads (id, user_id, account_id, subject, snippet, message_count, unread_count, max_priority, latest_received_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, 'snippet', 1, 0, 'medium', ?5, ?5)",
        params![thread_id, user_id, account_id, subject, ts],
    )
    .unwrap();
}

#[allow(clippy::too_many_arguments)]
fn seed_email(
    conn: &rusqlite::Connection,
    email_id: &str,
    user_id: &str,
    account_id: &str,
    thread_id: &str,
    from_address: &str,
    subject: &str,
    body_plain: &str,
    is_trashed: i64,
    has_attachments: i64,
    ts: &str,
) {
    conn.execute(
        "INSERT INTO emails (
            id, user_id, account_id, thread_id, provider_message_id, folder_name,
            from_address, from_name, subject, snippet, body_plain, body_html_sanitized,
            ai_summary, is_trashed, has_attachments, received_at, created_at
         ) VALUES (
            ?1, ?2, ?3, ?4, ?1, 'INBOX',
            ?5, 'Sender Name', ?6, 'Email snippet', ?7, '<p>Sanitized HTML body</p>',
            'AI summary text', ?8, ?9, ?10, ?10
         )",
        params![
            email_id,
            user_id,
            account_id,
            thread_id,
            from_address,
            subject,
            body_plain,
            is_trashed,
            has_attachments,
            ts
        ],
    )
    .unwrap();
}

#[tokio::test]
async fn project_crud_subtasks_stakeholders_memory_and_user_isolation() {
    let h = setup_harness();
    let ts = now_iso();
    let mut rx_a = h.ws.subscribe("user-a");

    h.db.call({
        let ts = ts.clone();
        move |conn| {
            seed_user(conn, "user-a", "alice", &ts);
            seed_user(conn, "user-b", "bob", &ts);
            seed_account(conn, "acc-a", "user-a", "alice@example.com", &ts);
            seed_account(conn, "acc-b", "user-b", "bob@example.com", &ts);
            seed_thread(conn, "thr-a1", "user-a", "acc-a", "Criterion Kickoff", &ts);
            seed_thread(conn, "thr-b1", "user-b", "acc-b", "Bob Private Thread", &ts);
            seed_email(
                conn,
                "eml-a1",
                "user-a",
                "acc-a",
                "thr-a1",
                "lead@criterion.org",
                "Criterion Kickoff Deck",
                "Full plain body for Criterion kickoff",
                0,
                1,
                &ts,
            );
            seed_email(
                conn,
                "eml-a-trashed",
                "user-a",
                "acc-a",
                "thr-a1",
                "spam@criterion.org",
                "Trashed email",
                "Should never show in ProjectDetailDto",
                1,
                0,
                &ts,
            );
            seed_email(
                conn,
                "eml-b1",
                "user-b",
                "acc-b",
                "thr-b1",
                "other@bob.org",
                "Bob Email",
                "Bob secret body",
                0,
                0,
                &ts,
            );

            conn.execute(
                "INSERT INTO cas_blobs (sha256, storage_key, byte_size, mime_type, ocr_status, extracted_text, created_at, updated_at)
                 VALUES ('sha-a1', 'sh/a1', 2048, 'application/pdf', 'completed', 'Extracted deck OCR text', ?1, ?1)",
                params![ts],
            )?;
            conn.execute(
                "INSERT INTO user_cas_overlays (user_id, sha256, edited_text, updated_at)
                 VALUES ('user-a', 'sha-a1', 'User edited OCR text', ?1)",
                params![ts],
            )?;
            conn.execute(
                "INSERT INTO email_attachments (id, email_id, user_id, sha256, original_filename, mime_type, byte_size, is_inline, ai_summary, created_at)
                 VALUES ('att-a1', 'eml-a1', 'user-a', 'sha-a1', 'kickoff.pdf', 'application/pdf', 2048, 0, 'Deck summary', ?1)",
                params![ts],
            )?;
            Ok(())
        }
    })
    .await
    .unwrap();

    // 1. Create & List Projects
    let proj = h
        .svc
        .create_project(
            "user-a",
            CreateProjectRequest {
                name: "Criterion".to_string(),
                description: Some("Accelerator platform".to_string()),
                living_brief: Some("Initial living brief".to_string()),
                color: Some("#10b981".to_string()),
            },
        )
        .await
        .unwrap();
    assert_eq!(proj.name, "Criterion");
    assert_eq!(proj.status, ProjectStatus::Active);
    assert_eq!(proj.review_status, ReviewStatus::Approved);
    assert_eq!(proj.color, "#10b981");

    // Verify WsHub event emitted for user-a
    let ws_evt = rx_a.try_recv().expect("expected project:updated ws event");
    assert_eq!(ws_evt.event, "project:updated");
    assert_eq!(ws_evt.payload["projectId"], proj.id);

    // Emit discovery progress event as well
    h.ws.emit_project_discovery_progress(
        "user-a",
        &DiscoveryStatusDto {
            running: true,
            phase: "clustering".to_string(),
            total_threads: 10,
            processed_threads: 4,
            ..Default::default()
        },
    );
    let disc_evt = rx_a
        .try_recv()
        .expect("expected project:discovery_progress ws event");
    assert_eq!(disc_evt.event, "project:discovery_progress");
    assert_eq!(disc_evt.payload["phase"], "clustering");
    assert_eq!(disc_evt.payload["totalThreads"], 10);

    // User B sees 0 projects
    assert!(h.svc.list_projects("user-b", true).await.unwrap().is_empty());

    // 2. Subtasks CRUD
    let sub1 = h
        .svc
        .create_subtask(
            "user-a",
            &proj.id,
            CreateSubtaskRequest {
                title: "SDG Required Docs".to_string(),
                kind: Some(SubtaskKind::Deliverable),
                status: Some(SubtaskStatus::Active),
                priority: Some(Priority::High),
                deadline_at: Some("2020-01-01".to_string()),
                living_summary: Some("Collect docs".to_string()),
                next_step: Some("Email coordinator".to_string()),
                sort_order: Some(1),
            },
        )
        .await
        .unwrap();
    assert_eq!(sub1.kind, SubtaskKind::Deliverable);
    assert_eq!(sub1.priority, Priority::High);

    // Clear deadline with double-option
    let sub1_cleared = h
        .svc
        .update_subtask(
            "user-a",
            &proj.id,
            &sub1.id,
            UpdateSubtaskRequest {
                deadline_at: Some(None),
                next_step: Some("Updated next step".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(sub1_cleared.deadline_at, None);
    assert_eq!(sub1_cleared.next_step, "Updated next step");

    // Set past deadline back to verify overdue_subtask_count
    h.svc
        .update_subtask(
            "user-a",
            &proj.id,
            &sub1.id,
            UpdateSubtaskRequest {
                deadline_at: Some(Some("2020-01-01T00:00:00.000Z".to_string())),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    // 3. Manual Email Linking & Trashed Email Exclusion
    let linked = h
        .svc
        .link_email_manual(
            "user-a",
            &proj.id,
            ManualLinkEmailRequest {
                email_id: "eml-a1".to_string(),
                subtask_id: Some(sub1.id.clone()),
            },
        )
        .await
        .unwrap();
    assert_eq!(linked.link_source, LinkSource::User);
    assert_eq!(linked.review_status, ReviewStatus::Approved);
    assert_eq!(linked.body_plain, "Full plain body for Criterion kickoff");
    assert_eq!(linked.attachments.len(), 1);
    assert_eq!(linked.attachments[0].original_filename, "kickoff.pdf");
    assert_eq!(
        linked.attachments[0].ocr_text.as_deref(),
        Some("User edited OCR text")
    );

    // Manual link to trashed email is rejected
    let trash_link_err = h
        .svc
        .link_email_manual(
            "user-a",
            &proj.id,
            ManualLinkEmailRequest {
                email_id: "eml-a-trashed".to_string(),
                subtask_id: None,
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(trash_link_err, AppError::BadRequest(_)));

    // Even if a link to a trashed email exists in DB (e.g. email trashed later), detail & counts exclude it
    h.db.call({
        let pid = proj.id.clone();
        let sid = sub1.id.clone();
        let ts = ts.clone();
        move |conn| {
            conn.execute(
                "INSERT INTO project_email_links (id, user_id, project_id, subtask_id, email_id, thread_id, link_source, review_status, confidence, created_at, updated_at)
                 VALUES ('lnk-trashed', 'user-a', ?1, ?2, 'eml-a-trashed', 'thr-a1', 'ai_auto', 'needs_review', 0.9, ?3, ?3)",
                params![pid, sid, ts],
            )?;
            Ok(())
        }
    })
    .await
    .unwrap();

    // 4. Stakeholders CRUD
    let st = h
        .svc
        .upsert_stakeholder(
            "user-a",
            &proj.id,
            UpsertStakeholderRequest {
                email_address: " Lead@Criterion.ORG ".to_string(),
                display_name: Some("Program Lead".to_string()),
                organization: Some("Criterion".to_string()),
                role_label: Some("Coordinator".to_string()),
                notes: Some("Primary contact".to_string()),
                reference_thread_id: Some(Some("thr-a1".to_string())),
                approve: Some(true),
            },
        )
        .await
        .unwrap();
    assert_eq!(st.email_address, "lead@criterion.org");
    assert_eq!(st.review_status, ReviewStatus::Approved);
    assert_eq!(
        st.reference_thread_subject.as_deref(),
        Some("Criterion Kickoff")
    );

    let st_updated = h
        .svc
        .update_stakeholder(
            "user-a",
            &st.id,
            UpsertStakeholderRequest {
                role_label: Some("Accelerator Coordinator".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(st_updated.email_address, "lead@criterion.org");
    assert_eq!(st_updated.role_label, "Accelerator Coordinator");

    // 5. Memory Facts CRUD (project-scoped & global)
    let mem = h
        .svc
        .create_memory_fact(
            "user-a",
            Some(&proj.id),
            CreateMemoryFactRequest {
                subtask_id: Some(sub1.id.clone()),
                fact_type: MemoryFactType::StakeholderRule,
                pattern_summary: "lead@criterion.org coordinates SDG docs".to_string(),
                structured_json: Some(json!({ "senders": ["lead@criterion.org"] })),
                weight: Some(1.5),
            },
        )
        .await
        .unwrap();
    assert_eq!(mem.fact_type, MemoryFactType::StakeholderRule);
    assert!(mem.is_active);

    let mem_updated = h
        .svc
        .update_memory_fact(
            "user-a",
            &mem.id,
            UpdateMemoryFactRequest {
                is_active: Some(false),
                weight: Some(0.5),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(!mem_updated.is_active);
    assert!((mem_updated.weight - 0.5).abs() < f64::EPSILON);

    let mem_global = h
        .svc
        .create_memory_fact(
            "user-a",
            None,
            CreateMemoryFactRequest {
                subtask_id: None,
                fact_type: MemoryFactType::UserPreference,
                pattern_summary: "Prefer concise summaries".to_string(),
                structured_json: None,
                weight: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(mem_global.project_id, None);
    h.svc.delete_memory_fact("user-a", &mem_global.id).await.unwrap();

    // 6. Inspect ProjectDetailDto (trashed email excluded, non-trashed inline body + attachments included)
    let detail = h.svc.get_project_detail("user-a", &proj.id).await.unwrap();
    assert_eq!(detail.project.email_count, 1);
    assert_eq!(detail.project.subtask_count, 1);
    assert_eq!(detail.project.overdue_subtask_count, 1);
    assert_eq!(detail.project.needs_review_count, 0);
    assert_eq!(detail.subtasks.len(), 1);
    assert_eq!(detail.subtasks[0].linked_emails.len(), 1);
    assert_eq!(detail.subtasks[0].linked_emails[0].email_id, "eml-a1");
    assert_eq!(
        detail.subtasks[0].linked_emails[0].body_html_sanitized.as_deref(),
        Some("<p>Sanitized HTML body</p>")
    );
    assert_eq!(detail.subtasks[0].linked_emails[0].attachments.len(), 1);
    assert!(detail.unassigned_emails.is_empty());
    assert_eq!(detail.stakeholders.len(), 1);
    assert_eq!(detail.memory_facts.len(), 1);

    // 7. Strict user isolation checks (User B cannot access/mutate User A; User A cannot reference User B's email/thread)
    assert!(matches!(
        h.svc.get_project_detail("user-b", &proj.id).await.unwrap_err(),
        AppError::NotFound(_)
    ));
    assert!(matches!(
        h.svc
            .update_project(
                "user-b",
                &proj.id,
                UpdateProjectRequest {
                    description: Some("hacked".to_string()),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err(),
        AppError::NotFound(_)
    ));
    assert!(matches!(
        h.svc.delete_project("user-b", &proj.id).await.unwrap_err(),
        AppError::NotFound(_)
    ));
    assert!(matches!(
        h.svc
            .create_subtask(
                "user-b",
                &proj.id,
                CreateSubtaskRequest {
                    title: "Injected".to_string(),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err(),
        AppError::NotFound(_)
    ));
    assert!(matches!(
        h.svc
            .update_stakeholder(
                "user-b",
                &st.id,
                UpsertStakeholderRequest {
                    role_label: Some("Attacker".to_string()),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err(),
        AppError::NotFound(_)
    ));
    assert!(matches!(
        h.svc.delete_stakeholder("user-b", &st.id).await.unwrap_err(),
        AppError::NotFound(_)
    ));
    assert!(matches!(
        h.svc
            .update_memory_fact(
                "user-b",
                &mem.id,
                UpdateMemoryFactRequest {
                    pattern_summary: Some("tampered".to_string()),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err(),
        AppError::NotFound(_)
    ));
    assert!(matches!(
        h.svc.delete_memory_fact("user-b", &mem.id).await.unwrap_err(),
        AppError::NotFound(_)
    ));
    assert!(matches!(
        h.svc
            .link_email_manual(
                "user-a",
                &proj.id,
                ManualLinkEmailRequest {
                    email_id: "eml-b1".to_string(),
                    subtask_id: None,
                },
            )
            .await
            .unwrap_err(),
        AppError::NotFound(_)
    ));
    assert!(matches!(
        h.svc
            .upsert_stakeholder(
                "user-a",
                &proj.id,
                UpsertStakeholderRequest {
                    email_address: "x@y.com".to_string(),
                    reference_thread_id: Some(Some("thr-b1".to_string())),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err(),
        AppError::NotFound(_)
    ));

    // Delete stakeholder, subtask, project
    h.svc.delete_stakeholder("user-a", &st.id).await.unwrap();
    h.svc.delete_subtask("user-a", &proj.id, &sub1.id).await.unwrap();
    h.svc.delete_project("user-a", &proj.id).await.unwrap();
    assert!(h.svc.list_projects("user-a", true).await.unwrap().is_empty());
}

#[tokio::test]
async fn project_rename_and_merge_deduplicate_overlapping_links_and_write_terminology_memory() {
    let h = setup_harness();
    let ts = now_iso();

    h.db.call({
        let ts = ts.clone();
        move |conn| {
            seed_user(conn, "u1", "alice", &ts);
            seed_account(conn, "acc1", "u1", "alice@example.com", &ts);
            seed_thread(conn, "thr1", "u1", "acc1", "RT1 Logistics", &ts);
            seed_email(conn, "email_1", "u1", "acc1", "thr1", "vendor@agency.com", "Budget v1", "Body 1", 0, 0, &ts);
            seed_email(conn, "email_2", "u1", "acc1", "thr1", "c@org.com", "Venue", "Body 2", 0, 0, &ts);
            seed_email(conn, "email_3", "u1", "acc1", "thr1", "d@org.com", "Schedule", "Body 3", 0, 0, &ts);
            Ok(())
        }
    })
    .await
    .unwrap();

    let proj_a = h
        .svc
        .create_project(
            "u1",
            CreateProjectRequest {
                name: "Project Alpha".to_string(),
                description: Some("Alpha desc".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let proj_b = h
        .svc
        .create_project(
            "u1",
            CreateProjectRequest {
                name: "Project Beta".to_string(),
                description: Some("Beta desc".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    // Rename Project A -> "Alpha Renamed" and verify terminology alias memory fact
    let renamed_a = h
        .svc
        .update_project(
            "u1",
            &proj_a.id,
            UpdateProjectRequest {
                name: Some("Alpha Renamed".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(renamed_a.name, "Alpha Renamed");

    let detail_a_after_rename = h.svc.get_project_detail("u1", &proj_a.id).await.unwrap();
    assert!(
        detail_a_after_rename.memory_facts.iter().any(|f| {
            f.fact_type == MemoryFactType::Terminology
                && f.created_from == "review_rename"
                && f.structured_json["aliases"]
                    .as_array()
                    .is_some_and(|arr| arr.iter().any(|v| v == "Project Alpha"))
        }),
        "Renaming project must insert a terminology alias memory fact"
    );

    let sub_a = h
        .svc
        .create_subtask(
            "u1",
            &proj_a.id,
            CreateSubtaskRequest {
                title: "Subtask Alpha".to_string(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let sub_b = h
        .svc
        .create_subtask(
            "u1",
            &proj_b.id,
            CreateSubtaskRequest {
                title: "Subtask Beta".to_string(),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    // Seed overlapping links, overlapping stakeholder, skills, proposals, chat scope
    h.db.call({
        let pa = proj_a.id.clone();
        let pb = proj_b.id.clone();
        let sa = sub_a.id.clone();
        let ts = ts.clone();
        move |conn| {
            // email_1: needs_review on A, approved on B
            conn.execute(
                "INSERT INTO project_email_links (id, user_id, project_id, subtask_id, email_id, thread_id, link_source, review_status, confidence, created_at, updated_at)
                 VALUES ('lnk-a1', 'u1', ?1, ?2, 'email_1', 'thr1', 'ai_auto', 'needs_review', 0.7, ?3, ?3)",
                params![pa, sa, ts],
            )?;
            conn.execute(
                "INSERT INTO project_email_links (id, user_id, project_id, subtask_id, email_id, thread_id, link_source, review_status, confidence, created_at, updated_at)
                 VALUES ('lnk-b1', 'u1', ?1, NULL, 'email_1', 'thr1', 'user', 'approved', 1.0, ?2, ?2)",
                params![pb, ts],
            )?;

            // email_2: approved on A, needs_review on B (reverse direction must also upgrade B to approved)
            conn.execute(
                "INSERT INTO project_email_links (id, user_id, project_id, subtask_id, email_id, thread_id, link_source, review_status, confidence, created_at, updated_at)
                 VALUES ('lnk-a2', 'u1', ?1, ?2, 'email_2', 'thr1', 'user', 'approved', 1.0, ?3, ?3)",
                params![pa, sa, ts],
            )?;
            conn.execute(
                "INSERT INTO project_email_links (id, user_id, project_id, subtask_id, email_id, thread_id, link_source, review_status, confidence, created_at, updated_at)
                 VALUES ('lnk-b2', 'u1', ?1, NULL, 'email_2', 'thr1', 'ai_auto', 'needs_review', 0.6, ?2, ?2)",
                params![pb, ts],
            )?;

            // email_3: only on A
            conn.execute(
                "INSERT INTO project_email_links (id, user_id, project_id, subtask_id, email_id, thread_id, link_source, review_status, confidence, created_at, updated_at)
                 VALUES ('lnk-a3', 'u1', ?1, ?2, 'email_3', 'thr1', 'ai_auto', 'needs_review', 0.8, ?3, ?3)",
                params![pa, sa, ts],
            )?;

            // Overlapping stakeholder vendor@agency.com (approved with role on A, needs_review on B)
            conn.execute(
                "INSERT INTO project_stakeholders (id, user_id, project_id, email_address, display_name, role_label, source, review_status, confidence, last_seen_at, created_at, updated_at)
                 VALUES ('st-a', 'u1', ?1, 'vendor@agency.com', 'Agency Vendor', 'Event Service Provider', 'user', 'approved', 1.0, ?2, ?2, ?2)",
                params![pa, ts],
            )?;
            conn.execute(
                "INSERT INTO project_stakeholders (id, user_id, project_id, email_address, display_name, role_label, source, review_status, confidence, last_seen_at, created_at, updated_at)
                 VALUES ('st-b', 'u1', ?1, 'vendor@agency.com', '', '', 'ai', 'needs_review', 0.5, ?2, ?2, ?2)",
                params![pb, ts],
            )?;

            // Skill, proposal, and chat session on A
            conn.execute(
                "INSERT INTO project_skills (id, user_id, project_id, name, trigger_criteria, action_type, action_instructions, created_at, updated_at)
                 VALUES ('sk-a', 'u1', ?1, 'Notify Vendor', 'When changed', 'draft_email', 'Draft reply', ?2, ?2)",
                params![pa, ts],
            )?;
            conn.execute(
                "INSERT INTO project_proposals (id, user_id, project_id, subtask_id, proposal_type, title, created_at, updated_at)
                 VALUES ('pr-a', 'u1', ?1, ?2, 'subtask_update', 'Update summary', ?3, ?3)",
                params![pa, sa, ts],
            )?;
            conn.execute(
                "INSERT INTO chat_sessions (id, user_id, title, project_scope_id, created_at, updated_at)
                 VALUES ('cs-a', 'u1', 'Project A Chat', ?1, ?2, ?2)",
                params![pa, ts],
            )?;
            Ok(())
        }
    })
    .await
    .unwrap();

    // Self-merge must fail cleanly
    assert!(matches!(
        h.svc.merge_projects("u1", &proj_a.id, &proj_a.id).await.unwrap_err(),
        AppError::BadRequest(_)
    ));

    // Merge Project A -> Project B
    let merged = h
        .svc
        .merge_projects("u1", &proj_a.id, &proj_b.id)
        .await
        .unwrap();
    assert_eq!(merged.id, proj_b.id);
    assert_eq!(merged.email_count, 3);
    assert_eq!(merged.subtask_count, 2);

    // Source Project A removed
    assert!(matches!(
        h.svc.get_project_detail("u1", &proj_a.id).await.unwrap_err(),
        AppError::NotFound(_)
    ));

    let detail_b = h.svc.get_project_detail("u1", &proj_b.id).await.unwrap();
    let all_links: Vec<_> = detail_b
        .subtasks
        .iter()
        .flat_map(|s| s.linked_emails.iter())
        .chain(detail_b.unassigned_emails.iter())
        .collect();
    assert_eq!(all_links.len(), 3);
    let link_e1 = all_links.iter().find(|l| l.email_id == "email_1").unwrap();
    assert_eq!(link_e1.review_status, ReviewStatus::Approved);
    let link_e2 = all_links.iter().find(|l| l.email_id == "email_2").unwrap();
    assert_eq!(link_e2.review_status, ReviewStatus::Approved);
    let link_e3 = all_links.iter().find(|l| l.email_id == "email_3").unwrap();
    assert_eq!(link_e3.review_status, ReviewStatus::NeedsReview);

    // Single deduplicated stakeholder preserving approved + role_label
    assert_eq!(detail_b.stakeholders.len(), 1);
    assert_eq!(detail_b.stakeholders[0].email_address, "vendor@agency.com");
    assert_eq!(detail_b.stakeholders[0].review_status, ReviewStatus::Approved);
    assert_eq!(detail_b.stakeholders[0].role_label, "Event Service Provider");

    // Reassigned skill, proposal, rename memory, and new merge terminology alias memory
    assert_eq!(detail_b.skills.len(), 1);
    assert_eq!(detail_b.skills[0].id, "sk-a");
    assert_eq!(detail_b.proposals.len(), 1);
    assert_eq!(detail_b.proposals[0].id, "pr-a");
    assert!(
        detail_b.memory_facts.iter().any(|f| {
            f.fact_type == MemoryFactType::Terminology
                && f.created_from == "review_merge"
                && f.structured_json["aliases"]
                    .as_array()
                    .is_some_and(|arr| arr.iter().any(|v| v == "Alpha Renamed"))
        }),
        "Merging projects must insert a terminology alias memory fact on target"
    );

    // Chat session reassigned to Project B
    let chat_scope: Option<String> = h
        .db
        .call(|conn| {
            Ok(conn.query_row(
                "SELECT project_scope_id FROM chat_sessions WHERE id = 'cs-a'",
                [],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(chat_scope.as_deref(), Some(proj_b.id.as_str()));

    // Subtask rename + merge
    let renamed_sub = h
        .svc
        .update_subtask(
            "u1",
            &proj_b.id,
            &sub_a.id,
            UpdateSubtaskRequest {
                title: Some("Subtask Alpha Renamed".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(renamed_sub.title, "Subtask Alpha Renamed");

    let merged_sub = h
        .svc
        .merge_subtasks("u1", &proj_b.id, &sub_a.id, &sub_b.id)
        .await
        .unwrap();
    assert_eq!(merged_sub.id, sub_b.id);
    assert!(merged_sub.linked_emails.iter().any(|l| l.email_id == "email_3"));

    let detail_b_after_sub_merge = h.svc.get_project_detail("u1", &proj_b.id).await.unwrap();
    assert_eq!(detail_b_after_sub_merge.subtasks.len(), 1);
    assert_eq!(detail_b_after_sub_merge.proposals[0].subtask_id.as_deref(), Some(sub_b.id.as_str()));
    assert!(detail_b_after_sub_merge.memory_facts.iter().any(|f| {
        f.fact_type == MemoryFactType::Terminology
            && f.created_from == "review_merge"
            && f.subtask_id.as_deref() == Some(sub_b.id.as_str())
    }));
}

#[tokio::test]
async fn complete_subtask_respects_deliverable_vs_workstream() {
    let h = setup_harness();
    let ts = now_iso();

    h.db.call({
        let ts = ts.clone();
        move |conn| {
            seed_user(conn, "u1", "alice", &ts);
            seed_account(conn, "acc1", "u1", "alice@example.com", &ts);
            seed_thread(conn, "thr1", "u1", "acc1", "Project Work", &ts);
            seed_email(conn, "eml_d1", "u1", "acc1", "thr1", "a@x.com", "Deliverable mail", "body", 0, 0, &ts);
            seed_email(conn, "eml_w1", "u1", "acc1", "thr1", "b@x.com", "Workstream mail", "body", 0, 0, &ts);
            seed_email(conn, "eml_rej", "u1", "acc1", "thr1", "c@x.com", "Rejected mail", "body", 0, 0, &ts);
            seed_email(conn, "eml_other", "u1", "acc1", "thr1", "d@x.com", "Unlinked mail", "body", 0, 0, &ts);

            conn.execute(
                "INSERT INTO action_items (id, user_id, source_type, source_id, account_id, kind, title, priority, status, created_at, updated_at)
                 VALUES ('act_d1', 'u1', 'email', 'eml_d1', 'acc1', 'inbound', 'Submit deliverable', 'high', 'todo', ?1, ?1)",
                params![ts],
            )?;
            conn.execute(
                "INSERT INTO action_items (id, user_id, source_type, source_id, account_id, kind, title, priority, status, snooze_until, created_at, updated_at)
                 VALUES ('act_d2', 'u1', 'email', 'eml_d1', 'acc1', 'commitment', 'Follow up deliverable', 'medium', 'snoozed', ?1, ?1, ?1)",
                params![ts],
            )?;
            conn.execute(
                "INSERT INTO action_items (id, user_id, source_type, source_id, account_id, kind, title, priority, status, created_at, updated_at)
                 VALUES ('act_w1', 'u1', 'email', 'eml_w1', 'acc1', 'inbound', 'Handle workstream item', 'medium', 'todo', ?1, ?1)",
                params![ts],
            )?;
            conn.execute(
                "INSERT INTO action_items (id, user_id, source_type, source_id, account_id, kind, title, priority, status, created_at, updated_at)
                 VALUES ('act_rej', 'u1', 'email', 'eml_rej', 'acc1', 'inbound', 'Rejected link item', 'low', 'todo', ?1, ?1)",
                params![ts],
            )?;
            conn.execute(
                "INSERT INTO action_items (id, user_id, source_type, source_id, account_id, kind, title, priority, status, created_at, updated_at)
                 VALUES ('act_other', 'u1', 'email', 'eml_other', 'acc1', 'inbound', 'Unrelated task', 'low', 'todo', ?1, ?1)",
                params![ts],
            )?;
            Ok(())
        }
    })
    .await
    .unwrap();

    let proj = h
        .svc
        .create_project(
            "u1",
            CreateProjectRequest {
                name: "Criterion".to_string(),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let deliv = h
        .svc
        .create_subtask(
            "u1",
            &proj.id,
            CreateSubtaskRequest {
                title: "SDG Required Docs".to_string(),
                kind: Some(SubtaskKind::Deliverable),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let work = h
        .svc
        .create_subtask(
            "u1",
            &proj.id,
            CreateSubtaskRequest {
                title: "Development".to_string(),
                kind: Some(SubtaskKind::Workstream),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    h.svc
        .link_email_manual(
            "u1",
            &proj.id,
            ManualLinkEmailRequest {
                email_id: "eml_d1".to_string(),
                subtask_id: Some(deliv.id.clone()),
            },
        )
        .await
        .unwrap();
    h.svc
        .link_email_manual(
            "u1",
            &proj.id,
            ManualLinkEmailRequest {
                email_id: "eml_w1".to_string(),
                subtask_id: Some(work.id.clone()),
            },
        )
        .await
        .unwrap();

    // Seed a rejected link on deliv + a needs_review stakeholder to test count_needs_review
    h.db.call({
        let pid = proj.id.clone();
        let did = deliv.id.clone();
        let ts = ts.clone();
        move |conn| {
            conn.execute(
                "INSERT INTO project_email_links (id, user_id, project_id, subtask_id, email_id, thread_id, link_source, review_status, confidence, created_at, updated_at)
                 VALUES ('lnk-rej', 'u1', ?1, ?2, 'eml_rej', 'thr1', 'ai_auto', 'rejected', 0.4, ?3, ?3)",
                params![pid, did, ts],
            )?;
            conn.execute(
                "INSERT INTO project_stakeholders (id, user_id, project_id, email_address, source, review_status, confidence, last_seen_at, created_at, updated_at)
                 VALUES ('st-nr', 'u1', ?1, 'nr@x.com', 'ai', 'needs_review', 0.7, ?2, ?2, ?2)",
                params![pid, ts],
            )?;
            Ok(())
        }
    })
    .await
    .unwrap();

    assert_eq!(h.svc.count_needs_review("u1").await.unwrap(), 1);

    // 1. Completing a deliverable marks BOTH subtask and linked open actions done
    let deliv_done = h
        .svc
        .complete_subtask("u1", &proj.id, &deliv.id, true)
        .await
        .unwrap();
    assert_eq!(deliv_done.status, SubtaskStatus::Done);
    assert!(deliv_done.completed_at.is_some());
    assert_eq!(deliv_done.open_action_count, 0);

    // 2. Completing a deliverable with complete_linked_actions = false leaves linked actions open
    let deliv_keep = h
        .svc
        .create_subtask(
            "u1",
            &proj.id,
            CreateSubtaskRequest {
                title: "Keep Linked Actions".to_string(),
                kind: Some(SubtaskKind::Deliverable),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    h.svc
        .link_email_manual(
            "u1",
            &proj.id,
            ManualLinkEmailRequest {
                email_id: "eml_other".to_string(),
                subtask_id: Some(deliv_keep.id.clone()),
            },
        )
        .await
        .unwrap();
    let deliv_keep_done = h
        .svc
        .complete_subtask("u1", &proj.id, &deliv_keep.id, false)
        .await
        .unwrap();
    assert_eq!(deliv_keep_done.status, SubtaskStatus::Done);
    assert_eq!(deliv_keep_done.open_action_count, 1);

    // 3. Completing a workstream marks linked open actions done while keeping workstream active
    let work_after = h
        .svc
        .complete_subtask("u1", &proj.id, &work.id, true)
        .await
        .unwrap();
    assert_eq!(work_after.status, SubtaskStatus::Active);
    assert_eq!(work_after.completed_at, None);
    assert_eq!(work_after.open_action_count, 0);

    let statuses: Vec<(String, String)> = h
        .db
        .call(|conn| {
            let mut stmt =
                conn.prepare("SELECT id, status FROM action_items ORDER BY id ASC")?;
            let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
        .await
        .unwrap();

    assert_eq!(
        statuses,
        vec![
            ("act_d1".to_string(), "done".to_string()),
            ("act_d2".to_string(), "done".to_string()),
            ("act_other".to_string(), "todo".to_string()),
            ("act_rej".to_string(), "todo".to_string()),
            ("act_w1".to_string(), "done".to_string()),
        ]
    );
}

async fn setup_admin_http(app: &axum::Router) -> (String, String) {
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/setup")
                .header("Content-Type", "application/json")
                .body(Body::from(
                    json!({
                        "username": "admin",
                        "displayName": "Admin",
                        "password": "Password123!"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(resp.status().is_success());
    let val: Value = serde_json::from_slice(
        &axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    (
        val["accessToken"].as_str().unwrap().to_string(),
        val["user"]["id"].as_str().unwrap().to_string(),
    )
}

async fn create_and_login_http(
    app: &axum::Router,
    admin_tok: &str,
    username: &str,
    role: &str,
) -> (String, String) {
    let resp = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/users",
            admin_tok,
            Some(json!({
                "username": username,
                "displayName": username,
                "role": role,
                "password": "Password123!"
            })),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let uval: Value = serde_json::from_slice(
        &axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let uid = uval["id"].as_str().unwrap().to_string();

    let login = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/login")
                .header("Content-Type", "application/json")
                .body(Body::from(
                    json!({ "username": username, "password": "Password123!" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(login.status(), StatusCode::OK);
    let lval: Value = serde_json::from_slice(
        &axum::body::to_bytes(login.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    (lval["accessToken"].as_str().unwrap().to_string(), uid)
}

fn auth_req(method: &str, uri: &str, token: &str, body: Option<Value>) -> Request<Body> {
    let mut b = Request::builder()
        .method(method)
        .uri(uri)
        .header("Authorization", format!("Bearer {token}"));
    if body.is_some() {
        b = b.header("Content-Type", "application/json");
    }
    b.body(
        body.map(|v| Body::from(v.to_string()))
            .unwrap_or_else(Body::empty),
    )
    .unwrap()
}

async fn send_json(
    app: &axum::Router,
    method: &str,
    uri: &str,
    token: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let resp = app
        .clone()
        .oneshot(auth_req(method, uri, token, body))
        .await
        .unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let val = if bytes.is_empty() {
        json!(null)
    } else {
        serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({ "raw": String::from_utf8_lossy(&bytes).to_string() }))
    };
    (status, val)
}

#[tokio::test]
async fn review_actions_write_learned_memory_and_apply_staged_proposals() {
    let dir = tempfile::tempdir().unwrap();
    let state = AppState::initialize(dir.path(), None).unwrap();
    let app = build_app_router(state.clone());
    let (tok, uid) = setup_admin_http(&app).await;
    let mut ws_rx = state.ws.subscribe(&uid);
    let ts = now_iso();

    // Create ProjA & ProjB via HTTP API
    let (st_a, val_a) = send_json(
        &app,
        "POST",
        "/api/projects",
        &tok,
        Some(json!({ "name": "Criterion", "description": "Blockchain accelerator", "livingBrief": "Initial A brief" })),
    )
    .await;
    assert_eq!(st_a, StatusCode::CREATED);
    let proj_a: ProjectSummaryDto = serde_json::from_value(val_a).unwrap();

    let (st_b, val_b) = send_json(
        &app,
        "POST",
        "/api/projects",
        &tok,
        Some(json!({ "name": "Istanbul Roundtable", "description": "RT1 event", "livingBrief": "Initial B brief" })),
    )
    .await;
    assert_eq!(st_b, StatusCode::CREATED);
    let proj_b: ProjectSummaryDto = serde_json::from_value(val_b).unwrap();

    let (st_sx, val_sx) = send_json(
        &app,
        "POST",
        &format!("/api/projects/{}/subtasks", proj_a.id),
        &tok,
        Some(json!({
            "title": "Architecture & Nodes",
            "kind": "deliverable",
            "status": "done",
            "livingSummary": "Initial summary",
            "nextStep": "None"
        })),
    )
    .await;
    assert_eq!(st_sx, StatusCode::CREATED);
    let sub_x: ProjectSubtaskDtoWrapper = serde_json::from_value(val_sx).unwrap();

    let (st_sy, val_sy) = send_json(
        &app,
        "POST",
        &format!("/api/projects/{}/subtasks", proj_b.id),
        &tok,
        Some(json!({
            "title": "Organize logistics for participants",
            "kind": "deliverable",
            "status": "active",
            "livingSummary": "Unchanged logistics summary",
            "nextStep": "Confirm hotel"
        })),
    )
    .await;
    assert_eq!(st_sy, StatusCode::CREATED);
    let sub_y: ProjectSubtaskDtoWrapper = serde_json::from_value(val_sy).unwrap();

    // Seed accounts, threads, emails, suggested projects/subtasks, links, stakeholder, proposals
    state
        .db
        .call({
            let uid = uid.clone();
            let pa = proj_a.id.clone();
            let pb = proj_b.id.clone();
            let sx = sub_x.id.clone();
            let sy = sub_y.id.clone();
            let ts = ts.clone();
            move |conn| {
                seed_account(conn, "acc1", &uid, "alice@example.com", &ts);
                seed_thread(conn, "thr1", &uid, "acc1", "Architecture Spec", &ts);
                seed_email(conn, "eml-1", &uid, "acc1", "thr1", "dieter.sommer@dfinity.org", "Re: Architecture & Node Spec", "Body 1", 0, 0, &ts);
                seed_email(conn, "eml-2", &uid, "acc1", "thr1", "vendor@agency.com", "RT1 Catering & Seating Budget", "Body 2", 0, 0, &ts);
                seed_email(conn, "eml-3", &uid, "acc1", "thr1", "newsletter@promo.com", "Weekly Deal Offer", "Body 3", 0, 0, &ts);
                seed_email(conn, "eml-4", &uid, "acc1", "thr1", "coord@criterion.org", "SDG Required Docs Update", "Body 4", 0, 0, &ts);
                seed_email(conn, "eml-5", &uid, "acc1", "thr1", "catering@agency.com", "Colliding Link Seating Plan", "Body 5", 0, 1, &ts);
                conn.execute(
                    "INSERT INTO cas_blobs (sha256, storage_key, byte_size, mime_type, ocr_status, extracted_text, created_at, updated_at)
                     VALUES ('sha-eml5', 'sh/eml5', 1024, 'application/pdf', 'completed', 'Seating plan text', ?1, ?1)",
                    params![ts],
                )?;
                conn.execute(
                    "INSERT INTO email_attachments (id, email_id, user_id, sha256, original_filename, mime_type, byte_size, is_inline, ai_summary, created_at)
                     VALUES ('att-eml5', 'eml-5', ?1, 'sha-eml5', 'seating.pdf', 'application/pdf', 1024, 0, 'Seating PDF', ?2)",
                    params![uid, ts],
                )?;
                seed_email(conn, "eml-6", &uid, "acc1", "thr1", "panel@roundtable.org", "High Confidence Panelist Note", "Body 6", 0, 0, &ts);
                seed_email(conn, "eml-7", &uid, "acc1", "thr1", "maybe@lowconf.org", "Low Confidence Noise", "Body 7", 0, 0, &ts);
                seed_email(conn, "eml-trash", &uid, "acc1", "thr1", "trash@spam.org", "Trashed Pending Link", "Trash", 1, 0, &ts);

                // Suggested projects & subtasks
                conn.execute(
                    "INSERT INTO projects (id, user_id, name, description, status, review_status, confidence, ai_rationale, created_by, last_activity_at, created_at, updated_at)
                     VALUES ('proj-sugg', ?1, 'Usage & Rollout', 'Countrywide rollout', 'suggested', 'needs_review', 0.89, 'New topic cluster', 'ai', ?2, ?2, ?2)",
                    params![uid, ts],
                )?;
                conn.execute(
                    "INSERT INTO projects (id, user_id, name, description, status, review_status, confidence, ai_rationale, created_by, last_activity_at, created_at, updated_at)
                     VALUES ('proj-rej', ?1, 'Random Newsletter', 'Should be rejected', 'suggested', 'needs_review', 0.55, 'False positive', 'ai', ?2, ?2, ?2)",
                    params![uid, ts],
                )?;
                conn.execute(
                    "INSERT INTO project_subtasks (id, project_id, user_id, title, kind, status, review_status, priority, confidence, created_by, last_activity_at, created_at, updated_at)
                     VALUES ('sub-sugg', ?1, ?2, 'Pre-event Panel Briefing', 'deliverable', 'suggested', 'needs_review', 'medium', 0.87, 'ai', ?3, ?3, ?3)",
                    params![pb, uid, ts],
                )?;
                conn.execute(
                    "INSERT INTO project_subtasks (id, project_id, user_id, title, kind, status, review_status, priority, confidence, created_by, last_activity_at, created_at, updated_at)
                     VALUES ('sub-rej', ?1, ?2, 'Spurious Subtask', 'deliverable', 'suggested', 'needs_review', 'low', 0.42, 'ai', ?3, ?3, ?3)",
                    params![pb, uid, ts],
                )?;

                // Links
                conn.execute(
                    "INSERT INTO project_email_links (id, user_id, project_id, subtask_id, email_id, thread_id, link_source, review_status, confidence, rationale, created_at, updated_at)
                     VALUES ('lnk-app', ?1, ?2, ?3, 'eml-1', 'thr1', 'ai_auto', 'needs_review', 0.91, 'Sender matches architecture', ?4, ?4)",
                    params![uid, pa, sx, ts],
                )?;
                conn.execute(
                    "INSERT INTO project_email_links (id, user_id, project_id, subtask_id, email_id, thread_id, link_source, review_status, confidence, rationale, created_at, updated_at)
                     VALUES ('lnk-mov', ?1, ?2, ?3, 'eml-2', 'thr1', 'ai_auto', 'needs_review', 0.72, 'Misfiled to A', ?4, ?4)",
                    params![uid, pa, sx, ts],
                )?;
                conn.execute(
                    "INSERT INTO project_email_links (id, user_id, project_id, subtask_id, email_id, thread_id, link_source, review_status, confidence, rationale, created_at, updated_at)
                     VALUES ('lnk-same', ?1, ?2, NULL, 'eml-4', 'thr1', 'ai_auto', 'needs_review', 0.80, 'Unassigned in A', ?3, ?3)",
                    params![uid, pa, ts],
                )?;
                conn.execute(
                    "INSERT INTO project_email_links (id, user_id, project_id, subtask_id, email_id, thread_id, link_source, review_status, confidence, rationale, created_at, updated_at)
                     VALUES ('lnk-col-a', ?1, ?2, ?3, 'eml-5', 'thr1', 'ai_auto', 'needs_review', 0.65, 'Src collision', ?4, ?4)",
                    params![uid, pa, sx, ts],
                )?;
                conn.execute(
                    "INSERT INTO project_email_links (id, user_id, project_id, subtask_id, email_id, thread_id, link_source, review_status, confidence, rationale, created_at, updated_at)
                     VALUES ('lnk-col-b', ?1, ?2, NULL, 'eml-5', 'thr1', 'ai_auto', 'needs_review', 0.60, 'Existing on B', ?3, ?3)",
                    params![uid, pb, ts],
                )?;
                conn.execute(
                    "INSERT INTO project_email_links (id, user_id, project_id, subtask_id, email_id, thread_id, link_source, review_status, confidence, rationale, created_at, updated_at)
                     VALUES ('lnk-rej', ?1, ?2, ?3, 'eml-3', 'thr1', 'ai_auto', 'needs_review', 0.45, 'False match', ?4, ?4)",
                    params![uid, pa, sx, ts],
                )?;
                conn.execute(
                    "INSERT INTO project_email_links (id, user_id, project_id, subtask_id, email_id, thread_id, link_source, review_status, confidence, rationale, created_at, updated_at)
                     VALUES ('lnk-bulk-hi', ?1, ?2, ?3, 'eml-6', 'thr1', 'ai_auto', 'needs_review', 0.94, 'High conf', ?4, ?4)",
                    params![uid, pb, sy, ts],
                )?;
                conn.execute(
                    "INSERT INTO project_email_links (id, user_id, project_id, subtask_id, email_id, thread_id, link_source, review_status, confidence, rationale, created_at, updated_at)
                     VALUES ('lnk-bulk-lo', ?1, ?2, ?3, 'eml-7', 'thr1', 'ai_auto', 'needs_review', 0.50, 'Low conf', ?4, ?4)",
                    params![uid, pb, sy, ts],
                )?;
                conn.execute(
                    "INSERT INTO project_email_links (id, user_id, project_id, subtask_id, email_id, thread_id, link_source, review_status, confidence, rationale, created_at, updated_at)
                     VALUES ('lnk-trash', ?1, ?2, ?3, 'eml-trash', 'thr1', 'ai_auto', 'needs_review', 0.99, 'Trashed', ?4, ?4)",
                    params![uid, pa, sx, ts],
                )?;
                conn.execute(
                    "INSERT INTO project_email_links (id, user_id, project_id, subtask_id, email_id, thread_id, link_source, review_status, confidence, rationale, created_at, updated_at)
                     VALUES ('lnk-proj-sugg', ?1, 'proj-sugg', NULL, 'eml-4', 'thr1', 'ai_bootstrap', 'needs_review', 0.89, 'Link for suggested project', ?2, ?2)",
                    params![uid, ts],
                )?;

                conn.execute(
                    "INSERT INTO projects (id, user_id, name, description, status, review_status, confidence, ai_rationale, created_by, last_activity_at, created_at, updated_at)
                     VALUES ('proj-arch', ?1, 'Archived Project', 'Archived', 'archived', 'needs_review', 0.90, 'Archived', 'ai', ?2, ?2, ?2)",
                    params![uid, ts],
                )?;
                conn.execute(
                    "INSERT INTO project_email_links (id, user_id, project_id, subtask_id, email_id, thread_id, link_source, review_status, confidence, rationale, created_at, updated_at)
                     VALUES ('lnk-col-arch', ?1, 'proj-arch', NULL, 'eml-5', 'thr1', 'ai_auto', 'needs_review', 0.95, 'Archived project link', ?2, ?2)",
                    params![uid, ts],
                )?;
                // Pending stakeholder
                conn.execute(
                    "INSERT INTO project_stakeholders (id, user_id, project_id, email_address, display_name, role_label, source, review_status, confidence, last_seen_at, created_at, updated_at)
                     VALUES ('st-bulk-hi', ?1, ?2, 'events@agency.com', 'Events Co', 'Event Service Provider', 'ai', 'needs_review', 0.90, ?3, ?3, ?3)",
                    params![uid, pb, ts],
                )?;

                // Proposals
                conn.execute(
                    "INSERT INTO project_proposals (id, user_id, project_id, subtask_id, trigger_email_id, proposal_type, title, rationale, confidence, payload_json, status, created_at, updated_at)
                     VALUES ('prop-sub-app', ?1, ?2, ?3, 'eml-1', 'subtask_update', 'Reopen & update Architecture', 'New email arrived', 0.91, ?4, 'needs_review', ?5, ?5)",
                    params![
                        uid,
                        pa,
                        sx,
                        json!({
                            "proposedSummary": "Updated architecture summary",
                            "proposedNextStep": "Review PR #42",
                            "proposedDeadlineAt": "2026-12-30",
                            "proposedStatus": "active"
                        })
                        .to_string(),
                        ts
                    ],
                )?;
                conn.execute(
                    "INSERT INTO project_proposals (id, user_id, project_id, subtask_id, trigger_email_id, proposal_type, title, rationale, confidence, payload_json, status, created_at, updated_at)
                     VALUES ('prop-sub-dis', ?1, ?2, ?3, 'eml-2', 'subtask_update', 'Dismissed update', 'Should dismiss', 0.70, ?4, 'needs_review', ?5, ?5)",
                    params![
                        uid,
                        pb,
                        sy,
                        json!({
                            "proposedSummary": "Should NOT apply",
                            "proposedNextStep": "Nope"
                        })
                        .to_string(),
                        ts
                    ],
                )?;
                conn.execute(
                    "INSERT INTO project_proposals (id, user_id, project_id, trigger_email_id, proposal_type, title, rationale, confidence, payload_json, status, created_at, updated_at)
                     VALUES ('prop-brief-app', ?1, ?2, 'eml-2', 'project_brief_update', 'Refresh RT1 Brief', 'Budget finalized', 0.92, ?3, 'needs_review', ?4, ?4)",
                    params![
                        uid,
                        pb,
                        json!({ "proposedBrief": "Refreshed executive brief for RT1" }).to_string(),
                        ts
                    ],
                )?;
                conn.execute(
                    "INSERT INTO project_proposals (id, user_id, project_id, trigger_email_id, proposal_type, title, rationale, confidence, payload_json, status, created_at, updated_at)
                     VALUES ('prop-m2-draft', ?1, ?2, 'eml-2', 'draft_email', 'Draft reply', 'M2 only', 0.95, ?3, 'needs_review', ?4, ?4)",
                    params![
                        uid,
                        pb,
                        json!({ "subject": "Draft", "bodyMarkdown": "Hi", "to": [] }).to_string(),
                        ts
                    ],
                )?;
                Ok(())
            }
        })
        .await
        .unwrap();

    // Drain initial WS events
    while ws_rx.try_recv().is_ok() {}

    // 1. Inspect GET /api/projects/review-queue (trashed link excluded!)
    let (rq_st, rq_val) = send_json(&app, "GET", "/api/projects/review-queue", &tok, None).await;
    assert_eq!(rq_st, StatusCode::OK);
    let rq: ProjectReviewQueueDto = serde_json::from_value(rq_val).unwrap();
    assert!(!rq.pending_links.iter().any(|l| l.link_id == "lnk-trash"));
    assert_eq!(rq.suggested_projects.len(), 2);
    assert_eq!(rq.suggested_subtasks.len(), 2);
    assert_eq!(rq.proposals.len(), 4);
    assert_eq!(rq.pending_stakeholders.len(), 1);
    assert_eq!(rq.pending_links.len(), 9);
    assert_eq!(rq.total_count, 18);
    assert!(!rq.pending_links.iter().any(|l| l.link_id == "lnk-col-arch"));
    for lid in ["lnk-col-a", "lnk-col-b"] {
        let lnk = rq
            .pending_links
            .iter()
            .find(|l| l.link_id == lid)
            .expect("expected active pending link for eml-5");
        assert_eq!(
            lnk.attachments.len(),
            1,
            "{lid} must carry exactly 1 attachment without duplication or dropping"
        );
        assert_eq!(lnk.attachments[0].id, "att-eml5");
    }

    // 2. Approve link -> writes routing_positive with sender & domain & subject cues
    let (st, _) = send_json(
        &app,
        "POST",
        "/api/projects/links/lnk-app/review",
        &tok,
        Some(json!({ "action": "approve" })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (_, det_a_val) = send_json(&app, "GET", &format!("/api/projects/{}", proj_a.id), &tok, None).await;
    let det_a: ProjectDetailDto = serde_json::from_value(det_a_val).unwrap();
    let app_fact = det_a
        .memory_facts
        .iter()
        .find(|f| {
            f.fact_type == MemoryFactType::RoutingPositive
                && f.created_from == "review_approve"
                && f.subtask_id.as_deref() == Some(sub_x.id.as_str())
        })
        .expect("Approve link must write routing_positive memory fact");
    assert!(
        app_fact.structured_json["senders"]
            .as_array()
            .is_some_and(|a| a.iter().any(|v| v == "dieter.sommer@dfinity.org")),
        "structured_json must include sender address"
    );
    assert!(
        app_fact.structured_json["domains"]
            .as_array()
            .is_some_and(|a| a.iter().any(|v| v == "dfinity.org")),
        "structured_json must include sender domain"
    );
    assert!(
        app_fact.structured_json["keywords"]
            .as_array()
            .is_some_and(|a| a.iter().any(|v| v.as_str().unwrap_or("").contains("architecture"))),
        "structured_json must include subject keywords"
    );

    // 3. Move link from (ProjA, SubX) -> (ProjB, SubY)
    let (st, _) = send_json(
        &app,
        "POST",
        "/api/projects/links/lnk-mov/review",
        &tok,
        Some(json!({
            "action": "move",
            "targetProjectId": proj_b.id,
            "targetSubtaskId": sub_y.id
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let old_mov_status: String = state
        .db
        .call(|conn| {
            Ok(conn.query_row(
                "SELECT review_status FROM project_email_links WHERE id = 'lnk-mov'",
                [],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(old_mov_status, "rejected");

    let (_, det_a_val) = send_json(&app, "GET", &format!("/api/projects/{}", proj_a.id), &tok, None).await;
    let det_a: ProjectDetailDto = serde_json::from_value(det_a_val).unwrap();
    let (_, det_b_val) = send_json(&app, "GET", &format!("/api/projects/{}", proj_b.id), &tok, None).await;
    let det_b: ProjectDetailDto = serde_json::from_value(det_b_val).unwrap();

    assert!(det_b
        .subtasks
        .iter()
        .find(|s| s.id == sub_y.id)
        .unwrap()
        .linked_emails
        .iter()
        .any(|l| l.email_id == "eml-2" && l.review_status == ReviewStatus::Approved));
    assert!(
        det_a.memory_facts.iter().any(|f| {
            f.fact_type == MemoryFactType::RoutingNegative
                && f.created_from == "review_move"
                && f.structured_json["senders"]
                    .as_array()
                    .is_some_and(|a| a.iter().any(|v| v == "vendor@agency.com"))
        }),
        "Move must write routing_negative on old project"
    );
    assert!(
        det_b.memory_facts.iter().any(|f| {
            f.fact_type == MemoryFactType::RoutingPositive
                && f.created_from == "review_move"
                && f.subtask_id.as_deref() == Some(sub_y.id.as_str())
                && f.structured_json["senders"]
                    .as_array()
                    .is_some_and(|a| a.iter().any(|v| v == "vendor@agency.com"))
        }),
        "Move must write routing_positive on target project"
    );

    // 4. Move within same project (ProjA None -> ProjA SubX) & colliding move across projects
    let (st_same, _) = send_json(
        &app,
        "POST",
        "/api/projects/links/lnk-same/review",
        &tok,
        Some(json!({
            "action": "move",
            "targetProjectId": proj_a.id,
            "targetSubtaskId": sub_x.id
        })),
    )
    .await;
    assert_eq!(st_same, StatusCode::OK);

    let (st_col, _) = send_json(
        &app,
        "POST",
        "/api/projects/links/lnk-col-a/review",
        &tok,
        Some(json!({
            "action": "move",
            "targetProjectId": proj_b.id,
            "targetSubtaskId": sub_y.id
        })),
    )
    .await;
    assert_eq!(st_col, StatusCode::OK);

    // 5. Reject link
    let (st_rej, _) = send_json(
        &app,
        "POST",
        "/api/projects/links/lnk-rej/review",
        &tok,
        Some(json!({ "action": "reject" })),
    )
    .await;
    assert_eq!(st_rej, StatusCode::OK);
    let (_, det_a_val) = send_json(&app, "GET", &format!("/api/projects/{}", proj_a.id), &tok, None).await;
    let det_a: ProjectDetailDto = serde_json::from_value(det_a_val).unwrap();
    assert!(det_a.memory_facts.iter().any(|f| {
        f.fact_type == MemoryFactType::RoutingNegative
            && f.created_from == "review_reject"
            && f.structured_json["domains"]
                .as_array()
                .is_some_and(|a| a.iter().any(|v| v == "promo.com"))
    }));

    // 6. Review Project (approve & reject) and Review Subtask (approve & reject)
    let (st_pa, _) = send_json(
        &app,
        "POST",
        "/api/projects/proj-sugg/review",
        &tok,
        Some(json!({ "action": "approve" })),
    )
    .await;
    assert_eq!(st_pa, StatusCode::OK);
    let (_, ps_val) = send_json(&app, "GET", "/api/projects/proj-sugg", &tok, None).await;
    let ps_det: ProjectDetailDto = serde_json::from_value(ps_val).unwrap();
    assert_eq!(ps_det.project.status, ProjectStatus::Active);
    assert_eq!(ps_det.project.review_status, ReviewStatus::Approved);
    assert!(ps_det
        .memory_facts
        .iter()
        .any(|f| f.fact_type == MemoryFactType::RoutingPositive));

    let (st_pr, _) = send_json(
        &app,
        "POST",
        "/api/projects/proj-rej/review",
        &tok,
        Some(json!({ "action": "reject" })),
    )
    .await;
    assert_eq!(st_pr, StatusCode::OK);
    let (_, list_val) = send_json(&app, "GET", "/api/projects", &tok, None).await;
    let listed: Vec<ProjectSummaryDto> = serde_json::from_value(list_val).unwrap();
    assert!(!listed.iter().any(|p| p.id == "proj-rej"));
    let neg_proj_cnt: i64 = state
        .db
        .call(|conn| {
            Ok(conn.query_row(
                "SELECT COUNT(*) FROM project_memory_facts WHERE project_id = 'proj-rej' AND fact_type = 'routing_negative'",
                [],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(neg_proj_cnt, 1);

    let (st_sa, _) = send_json(
        &app,
        "POST",
        &format!("/api/projects/{}/subtasks/sub-sugg/review", proj_b.id),
        &tok,
        Some(json!({ "action": "approve" })),
    )
    .await;
    assert_eq!(st_sa, StatusCode::OK);
    let (st_sr, _) = send_json(
        &app,
        "POST",
        &format!("/api/projects/{}/subtasks/sub-rej/review", proj_b.id),
        &tok,
        Some(json!({ "action": "reject" })),
    )
    .await;
    assert_eq!(st_sr, StatusCode::OK);

    // 7. Apply M1 Proposals (subtask_update reopen + project_brief_update + dismiss + M2 rejection)
    let (st_p1, val_p1) = send_json(
        &app,
        "POST",
        "/api/projects/proposals/prop-sub-app/apply",
        &tok,
        Some(json!({ "action": "apply" })),
    )
    .await;
    assert_eq!(st_p1, StatusCode::OK);
    let p1: ProjectProposalDto = serde_json::from_value(val_p1).unwrap();
    assert_eq!(p1.status, ProposalStatus::Executed);

    let (_, det_a_val) = send_json(&app, "GET", &format!("/api/projects/{}", proj_a.id), &tok, None).await;
    let det_a: ProjectDetailDto = serde_json::from_value(det_a_val).unwrap();
    let updated_sub_x = det_a.subtasks.iter().find(|s| s.id == sub_x.id).unwrap();
    assert_eq!(updated_sub_x.living_summary, "Updated architecture summary");
    assert_eq!(updated_sub_x.next_step, "Review PR #42");
    assert_eq!(updated_sub_x.deadline_at.as_deref(), Some("2026-12-30"));
    assert_eq!(updated_sub_x.status, SubtaskStatus::Active);
    assert_eq!(updated_sub_x.completed_at, None);

    let (st_p2, val_p2) = send_json(
        &app,
        "POST",
        "/api/projects/proposals/prop-brief-app/apply",
        &tok,
        Some(json!({ "action": "apply" })),
    )
    .await;
    assert_eq!(st_p2, StatusCode::OK);
    let p2: ProjectProposalDto = serde_json::from_value(val_p2).unwrap();
    assert_eq!(p2.status, ProposalStatus::Executed);

    let (st_p3, val_p3) = send_json(
        &app,
        "POST",
        "/api/projects/proposals/prop-sub-dis/apply",
        &tok,
        Some(json!({ "action": "dismiss" })),
    )
    .await;
    assert_eq!(st_p3, StatusCode::OK);
    let p3: ProjectProposalDto = serde_json::from_value(val_p3).unwrap();
    assert_eq!(p3.status, ProposalStatus::Dismissed);

    let (_, det_b_val) = send_json(&app, "GET", &format!("/api/projects/{}", proj_b.id), &tok, None).await;
    let det_b: ProjectDetailDto = serde_json::from_value(det_b_val).unwrap();
    assert_eq!(det_b.project.living_brief, "Refreshed executive brief for RT1");
    let sub_y_after = det_b.subtasks.iter().find(|s| s.id == sub_y.id).unwrap();
    assert_eq!(sub_y_after.living_summary, "Unchanged logistics summary");

    let (st_m2_err, _) = send_json(
        &app,
        "POST",
        "/api/projects/proposals/prop-m2-draft/apply",
        &tok,
        Some(json!({ "action": "apply" })),
    )
    .await;
    assert_eq!(st_m2_err, StatusCode::BAD_REQUEST);

    // 8. Bulk Approve High-Confidence (>= 0.85): approves lnk-bulk-hi, lnk-proj-sugg, st-bulk-hi; leaves lnk-bulk-lo & prop-m2-draft
    let (st_bulk, val_bulk) = send_json(
        &app,
        "POST",
        "/api/projects/review-queue/bulk-approve",
        &tok,
        Some(json!({ "minConfidence": 0.85 })),
    )
    .await;
    assert_eq!(st_bulk, StatusCode::OK);
    let bulk_res: BulkApproveResponse = serde_json::from_value(val_bulk).unwrap();
    assert_eq!(bulk_res.approved_links, 2);
    assert_eq!(bulk_res.approved_stakeholders, 1);
    assert_eq!(bulk_res.total_approved, 3);

    let (_, rq_after_val) = send_json(&app, "GET", "/api/projects/review-queue", &tok, None).await;
    let rq_after: ProjectReviewQueueDto = serde_json::from_value(rq_after_val).unwrap();
    assert_eq!(rq_after.pending_links.len(), 1);
    assert_eq!(rq_after.pending_links[0].link_id, "lnk-bulk-lo");
    assert_eq!(rq_after.proposals.len(), 1);
    assert_eq!(rq_after.proposals[0].id, "prop-m2-draft");

    // Verify WS project:updated events emitted
    let evt = ws_rx.try_recv().expect("expected project:updated ws event");
    assert_eq!(evt.event, "project:updated");
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProjectSubtaskDtoWrapper {
    id: String,
}

#[tokio::test]
async fn projects_routes_enforce_viewer_readonly_and_user_isolation() {
    let dir = tempfile::tempdir().unwrap();
    let state = AppState::initialize(dir.path(), None).unwrap();
    let app = build_app_router(state.clone());

    let (admin_tok, admin_id) = setup_admin_http(&app).await;
    let (user_b_tok, _user_b_id) = create_and_login_http(&app, &admin_tok, "userb", "member").await;
    let (viewer_tok, viewer_id) = create_and_login_http(&app, &admin_tok, "viewer", "viewer").await;

    let ts = now_iso();
    let (_, proj_val) = send_json(
        &app,
        "POST",
        "/api/projects",
        &admin_tok,
        Some(json!({ "name": "Admin Secret Project" })),
    )
    .await;
    let proj: ProjectSummaryDto = serde_json::from_value(proj_val).unwrap();

    let (_, proj2_val) = send_json(
        &app,
        "POST",
        "/api/projects",
        &admin_tok,
        Some(json!({ "name": "Admin Merge Target" })),
    )
    .await;
    let proj2: ProjectSummaryDto = serde_json::from_value(proj2_val).unwrap();

    let (_, sub_val) = send_json(
        &app,
        "POST",
        &format!("/api/projects/{}/subtasks", proj.id),
        &admin_tok,
        Some(json!({ "title": "Admin Subtask" })),
    )
    .await;
    let sub: ProjectSubtaskDtoWrapper = serde_json::from_value(sub_val).unwrap();

    let (_, st_val) = send_json(
        &app,
        "POST",
        &format!("/api/projects/{}/stakeholders", proj.id),
        &admin_tok,
        Some(json!({ "emailAddress": "lead@secret.org", "roleLabel": "Lead" })),
    )
    .await;
    let stakeholder_id = st_val["id"].as_str().unwrap().to_string();

    let (_, mem_val) = send_json(
        &app,
        "POST",
        &format!("/api/projects/{}/memory", proj.id),
        &admin_tok,
        Some(json!({
            "factType": "decision",
            "patternSummary": "Keep private"
        })),
    )
    .await;
    let memory_id = mem_val["id"].as_str().unwrap().to_string();

    // Seed an email + link + proposal for admin, plus one project owned by viewer for GET check
    state
        .db
        .call({
            let admin_id = admin_id.clone();
            let viewer_id = viewer_id.clone();
            let pid = proj.id.clone();
            let sid = sub.id.clone();
            let ts = ts.clone();
            move |conn| {
                seed_account(conn, "acc-adm", &admin_id, "adm@example.com", &ts);
                seed_thread(conn, "thr-adm", &admin_id, "acc-adm", "Secret", &ts);
                seed_email(conn, "eml-adm", &admin_id, "acc-adm", "thr-adm", "x@y.com", "Secret", "Body", 0, 0, &ts);
                conn.execute(
                    "INSERT INTO project_email_links (id, user_id, project_id, subtask_id, email_id, thread_id, link_source, review_status, confidence, created_at, updated_at)
                     VALUES ('lnk-adm', ?1, ?2, ?3, 'eml-adm', 'thr-adm', 'ai_auto', 'needs_review', 0.8, ?4, ?4)",
                    params![admin_id, pid, sid, ts],
                )?;
                conn.execute(
                    "INSERT INTO project_proposals (id, user_id, project_id, subtask_id, proposal_type, title, payload_json, status, created_at, updated_at)
                     VALUES ('prop-adm', ?1, ?2, ?3, 'subtask_update', 'Update', '{\"proposedNextStep\":\"Wait\"}', 'needs_review', ?4, ?4)",
                    params![admin_id, pid, sid, ts],
                )?;
                conn.execute(
                    "INSERT INTO projects (id, user_id, name, status, review_status, last_activity_at, created_at, updated_at)
                     VALUES ('proj-view', ?1, 'Viewer Readable Project', 'active', 'approved', ?2, ?2, ?2)",
                    params![viewer_id, ts],
                )?;
                Ok(())
            }
        })
        .await
        .unwrap();

    // Viewer: GET succeeds
    for get_uri in [
        "/api/projects",
        "/api/projects/review-queue",
        "/api/projects/proj-view",
    ] {
        let (st, _) = send_json(&app, "GET", get_uri, &viewer_tok, None).await;
        assert_eq!(st, StatusCode::OK, "Viewer GET {get_uri} must succeed");
    }

    // Viewer: ALL write endpoints return 403 Forbidden
    let viewer_writes: Vec<(&str, String, Option<Value>)> = vec![
        ("POST", "/api/projects".to_string(), Some(json!({ "name": "Blocked" }))),
        ("PUT", "/api/projects/proj-view".to_string(), Some(json!({ "name": "Renamed" }))),
        ("DELETE", "/api/projects/proj-view".to_string(), None),
        ("POST", "/api/projects/proj-view/merge".to_string(), Some(json!({ "targetProjectId": "x" }))),
        ("POST", "/api/projects/proj-view/review".to_string(), Some(json!({ "action": "approve" }))),
        ("POST", "/api/projects/proj-view/subtasks".to_string(), Some(json!({ "title": "Sub" }))),
        ("PUT", "/api/projects/proj-view/subtasks/s1".to_string(), Some(json!({ "title": "Sub2" }))),
        ("POST", "/api/projects/proj-view/subtasks/s1/complete".to_string(), Some(json!({ "completeLinkedActions": true }))),
        ("POST", "/api/projects/proj-view/subtasks/s1/merge".to_string(), Some(json!({ "targetSubtaskId": "s2" }))),
        ("POST", "/api/projects/proj-view/subtasks/s1/review".to_string(), Some(json!({ "action": "approve" }))),
        ("DELETE", "/api/projects/proj-view/subtasks/s1".to_string(), None),
        ("POST", "/api/projects/proj-view/links".to_string(), Some(json!({ "emailId": "e1" }))),
        ("POST", "/api/projects/links/lnk-adm/review".to_string(), Some(json!({ "action": "approve" }))),
        ("POST", "/api/projects/proj-view/stakeholders".to_string(), Some(json!({ "emailAddress": "a@b.com" }))),
        ("PUT", "/api/projects/stakeholders/st1".to_string(), Some(json!({ "emailAddress": "a@b.com" }))),
        ("DELETE", "/api/projects/stakeholders/st1".to_string(), None),
        ("POST", "/api/projects/proj-view/memory".to_string(), Some(json!({ "factType": "decision", "patternSummary": "x" }))),
        ("POST", "/api/projects/memory".to_string(), Some(json!({ "factType": "user_preference", "patternSummary": "x" }))),
        ("PUT", "/api/projects/memory/m1".to_string(), Some(json!({ "patternSummary": "y" }))),
        ("DELETE", "/api/projects/memory/m1".to_string(), None),
        ("POST", "/api/projects/proposals/prop-adm/apply".to_string(), Some(json!({ "action": "apply" }))),
        ("POST", "/api/projects/review-queue/bulk-approve".to_string(), Some(json!({ "minConfidence": 0.9 }))),
    ];
    for (method, uri, body) in viewer_writes {
        let (st, _) = send_json(&app, method, &uri, &viewer_tok, body).await;
        assert_eq!(st, StatusCode::FORBIDDEN, "Viewer {method} {uri} must return 403");
    }

    // User B (Member): cross-user access to Admin's IDs returns 404 NotFound
    let (_, b_proj_val) = send_json(
        &app,
        "POST",
        "/api/projects",
        &user_b_tok,
        Some(json!({ "name": "User B Project" })),
    )
    .await;
    let b_proj: ProjectSummaryDto = serde_json::from_value(b_proj_val).unwrap();
    let user_b_id = _user_b_id;
    state
        .db
        .call({
            let uid = user_b_id.clone();
            let bpid = b_proj.id.clone();
            let ts = ts.clone();
            move |conn| {
                seed_account(conn, "acc-b", &uid, "b@example.com", &ts);
                seed_thread(conn, "thr-b", &uid, "acc-b", "B Thread", &ts);
                seed_email(conn, "eml-b", &uid, "acc-b", "thr-b", "b@x.com", "B Subj", "Body", 0, 0, &ts);
                conn.execute(
                    "INSERT INTO project_email_links (id, user_id, project_id, email_id, thread_id, link_source, review_status, confidence, created_at, updated_at)
                     VALUES ('lnk-b-own', ?1, ?2, 'eml-b', 'thr-b', 'ai_auto', 'needs_review', 0.8, ?3, ?3)",
                    params![uid, bpid, ts],
                )?;
                Ok(())
            }
        })
        .await
        .unwrap();

    let cross_user_checks: Vec<(&str, String, Option<Value>)> = vec![
        ("GET", format!("/api/projects/{}", proj.id), None),
        ("PUT", format!("/api/projects/{}", proj.id), Some(json!({ "name": "Pwned" }))),
        ("DELETE", format!("/api/projects/{}", proj.id), None),
        ("POST", format!("/api/projects/{}/merge", proj.id), Some(json!({ "targetProjectId": b_proj.id }))),
        ("POST", format!("/api/projects/{}/merge", b_proj.id), Some(json!({ "targetProjectId": proj2.id }))),
        ("POST", format!("/api/projects/{}/review", proj.id), Some(json!({ "action": "approve" }))),
        ("POST", format!("/api/projects/{}/subtasks", proj.id), Some(json!({ "title": "Injected" }))),
        ("PUT", format!("/api/projects/{}/subtasks/{}", proj.id, sub.id), Some(json!({ "title": "Hack" }))),
        ("POST", format!("/api/projects/{}/subtasks/{}/complete", proj.id, sub.id), Some(json!({ "completeLinkedActions": true }))),
        ("POST", format!("/api/projects/{}/subtasks/{}/review", proj.id, sub.id), Some(json!({ "action": "approve" }))),
        ("DELETE", format!("/api/projects/{}/subtasks/{}", proj.id, sub.id), None),
        ("POST", "/api/projects/links/lnk-adm/review".to_string(), Some(json!({ "action": "approve" }))),
        ("POST", "/api/projects/links/lnk-b-own/review".to_string(), Some(json!({ "action": "move", "targetProjectId": proj.id }))),
        ("POST", format!("/api/projects/{}/stakeholders", proj.id), Some(json!({ "emailAddress": "x@y.com" }))),
        ("PUT", format!("/api/projects/stakeholders/{stakeholder_id}"), Some(json!({ "emailAddress": "x@y.com" }))),
        ("DELETE", format!("/api/projects/stakeholders/{stakeholder_id}"), None),
        ("POST", format!("/api/projects/{}/memory", proj.id), Some(json!({ "factType": "decision", "patternSummary": "x" }))),
        ("PUT", format!("/api/projects/memory/{memory_id}"), Some(json!({ "patternSummary": "x" }))),
        ("DELETE", format!("/api/projects/memory/{memory_id}"), None),
        ("POST", "/api/projects/proposals/prop-adm/apply".to_string(), Some(json!({ "action": "apply" }))),
    ];
    for (method, uri, body) in cross_user_checks {
        let (st, _) = send_json(&app, method, &uri, &user_b_tok, body).await;
        assert_eq!(st, StatusCode::NOT_FOUND, "Cross-user {method} {uri} must return 404");
    }
}
