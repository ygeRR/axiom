use axiom_server::db::now_iso;
use axiom_server::routes::build_app_router;
use axiom_server::state::AppState;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::routing::post;
use axum::{Json as AxumJson, Router};
use axiom_shared::projects::{
    CreateProjectRequest, CreateSkillRequest, ProjectProposalDto, ProjectReviewQueueDto,
    ProjectSkillDto, ProposalStatus, ProposalType, ReviewSkillAction, ReviewStatus,
    SkillActionType, SkillStatus, SubtaskStatus,
};
use rusqlite::params;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;
use tokio::sync::Mutex as AsyncMutex;
use tower::ServiceExt;

static ENV_LOCK: AsyncMutex<()> = AsyncMutex::const_new(());

async fn setup_admin(app: &Router) -> (String, String) {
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

async fn create_and_login_user(
    app: &Router,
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

    let login = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/login")
                .header("Content-Type", "application/json")
                .body(Body::from(
                    json!({
                        "username": username,
                        "password": "Password123!"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(login.status(), StatusCode::OK);
    let val: Value = serde_json::from_slice(
        &axum::body::to_bytes(login.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    (
        val["accessToken"].as_str().unwrap().to_string(),
        val["user"]["id"].as_str().unwrap().to_string(),
    )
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

async fn read_json<T: serde::de::DeserializeOwned>(resp: axum::response::Response) -> T {
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap_or_else(|e| {
        panic!(
            "JSON decode failed: {e}\nbody: {}",
            String::from_utf8_lossy(&bytes)
        )
    })
}

async fn spawn_scripted_ai_and_webhook() -> (
    std::net::SocketAddr,
    Arc<Mutex<VecDeque<String>>>,
    Arc<Mutex<Vec<String>>>,
    Arc<Mutex<Vec<Value>>>,
) {
    let scripted: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(VecDeque::new()));
    let prompts: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let hook_calls: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));

    let scripted_c = scripted.clone();
    let prompts_c = prompts.clone();
    let hook_calls_c = hook_calls.clone();

    let mock_router = Router::new()
        .route(
            "/v1/chat/completions",
            post(move |AxumJson(body): AxumJson<Value>| {
                let scripted = scripted_c.clone();
                let prompts = prompts_c.clone();
                async move {
                    let full_prompt = body["messages"]
                        .as_array()
                        .map(|msgs| {
                            msgs.iter()
                                .filter_map(|m| m["content"].as_str())
                                .collect::<Vec<_>>()
                                .join("\n---\n")
                        })
                        .unwrap_or_default();
                    prompts.lock().unwrap().push(full_prompt);
                    let content = scripted
                        .lock()
                        .unwrap()
                        .pop_front()
                        .unwrap_or_else(|| r#"{"decision":"none"}"#.to_string());
                    AxumJson(json!({
                        "choices": [{
                            "message": { "role": "assistant", "content": content }
                        }]
                    }))
                }
            }),
        )
        .route(
            "/hook",
            post(move |AxumJson(body): AxumJson<Value>| {
                let hooks = hook_calls_c.clone();
                async move {
                    hooks.lock().unwrap().push(body);
                    StatusCode::OK
                }
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, mock_router).await;
    });

    (addr, scripted, prompts, hook_calls)
}

#[allow(clippy::too_many_arguments)]
fn seed_email_row(
    conn: &rusqlite::Connection,
    email_id: &str,
    user_id: &str,
    account_id: &str,
    thread_id: &str,
    from_address: &str,
    from_name: &str,
    to_json: &str,
    subject: &str,
    body_plain: &str,
    ai_summary: &str,
    is_sent_by_me: i64,
    ts: &str,
) {
    conn.execute(
        "INSERT OR IGNORE INTO email_threads (
            id, user_id, account_id, subject, snippet, message_count, unread_count,
            max_priority, latest_received_at, updated_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, 1, 0, 'high', ?6, ?6)",
        params![thread_id, user_id, account_id, subject, ai_summary, ts],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO emails (
            id, user_id, account_id, thread_id, provider_message_id, folder_name,
            from_address, from_name, to_json, cc_json, subject, snippet, body_plain,
            classification, priority, ai_summary, analysis_status, is_sent_by_me,
            is_trashed, received_at, created_at
         ) VALUES (
            ?1, ?2, ?3, ?4, ?1, 'INBOX',
            ?5, ?6, ?7, '[]', ?8, ?9, ?10,
            'actionable', 'high', ?9, 'completed', ?11,
            0, ?12, ?12
         )",
        params![
            email_id,
            user_id,
            account_id,
            thread_id,
            from_address,
            from_name,
            to_json,
            subject,
            ai_summary,
            body_plain,
            is_sent_by_me,
            ts,
        ],
    )
    .unwrap();
}

#[tokio::test]
async fn skills_crud_review_rbac_and_user_isolation() {
    let dir = tempfile::tempdir().unwrap();
    let state = AppState::initialize(dir.path(), None).unwrap();
    let app = build_app_router(state.clone());
    let (admin_tok, admin_uid) = setup_admin(&app).await;
    let (viewer_tok, _viewer_uid) = create_and_login_user(&app, &admin_tok, "viewer1", "viewer").await;
    let (other_tok, _other_uid) = create_and_login_user(&app, &admin_tok, "member2", "member").await;

    // Create a project for admin
    let proj = state
        .projects
        .create_project(
            &admin_uid,
            CreateProjectRequest {
                name: "Istanbul Roundtable Meeting".to_string(),
                description: Some("RT1 event coordination".to_string()),
                living_brief: None,
                color: None,
            },
        )
        .await
        .unwrap();

    // 1. Manual creation on project via HTTP -> active + approved + createdBy = "user"
    let resp = app
        .clone()
        .oneshot(auth_req(
            "POST",
            &format!("/api/projects/{}/skills", proj.id),
            &admin_tok,
            Some(json!({
                "name": "Participant Change Vendor Update",
                "description": "Keep venue/event agency updated",
                "triggerCriteria": "When a participant cancels or substitutes",
                "actionType": "draft_email",
                "targetRoleHint": "Event Service Provider",
                "actionInstructions": "Draft an email to Event Service Provider to update seating and badges",
                "minConfidence": 0.72
            })),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let proj_skill: ProjectSkillDto = read_json(resp).await;
    assert_eq!(proj_skill.project_id.as_deref(), Some(proj.id.as_str()));
    assert_eq!(proj_skill.status, SkillStatus::Active);
    assert_eq!(proj_skill.review_status, ReviewStatus::Approved);
    assert_eq!(proj_skill.created_by, "user");
    assert!((proj_skill.min_confidence - 0.72).abs() < 1e-6);

    // 2. Manual global skill via POST /api/projects/skills -> projectId = None, active + approved
    let resp = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/projects/skills",
            &admin_tok,
            Some(json!({
                "name": "Urgent Contract Flag",
                "triggerCriteria": "When a counterparty requests urgent legal review",
                "actionType": "flag_review",
                "actionInstructions": "Raise a high-severity alert for legal review"
            })),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let global_skill: ProjectSkillDto = read_json(resp).await;
    assert_eq!(global_skill.project_id, None);
    assert_eq!(global_skill.status, SkillStatus::Active);
    assert_eq!(global_skill.review_status, ReviewStatus::Approved);
    assert!((global_skill.min_confidence - 0.65).abs() < 1e-6);

    // 3. AI / Chat creation via service ALWAYS sets status = suggested, review_status = needs_review
    let ai_skill = state
        .projects
        .create_skill(
            &admin_uid,
            Some(&proj.id),
            CreateSkillRequest {
                project_id: None,
                name: "Chat Proposed Skill".to_string(),
                description: None,
                trigger_criteria: "When catering headcount changes".to_string(),
                action_type: SkillActionType::DraftEmail,
                target_role_hint: Some("Event Service Provider".to_string()),
                action_instructions: "Draft catering count update".to_string(),
                min_confidence: Some(0.7),
            },
            "chat",
        )
        .await
        .unwrap();
    assert_eq!(ai_skill.status, SkillStatus::Suggested);
    assert_eq!(ai_skill.review_status, ReviewStatus::NeedsReview);
    assert_eq!(ai_skill.created_by, "chat");

    // 4. GET /api/projects/{id}/skills and GET /api/projects/skills
    let resp = app
        .clone()
        .oneshot(auth_req(
            "GET",
            &format!("/api/projects/{}/skills", proj.id),
            &admin_tok,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let listed_proj: Vec<ProjectSkillDto> = read_json(resp).await;
    assert_eq!(listed_proj.len(), 2);

    let resp = app
        .clone()
        .oneshot(auth_req("GET", "/api/projects/skills", &admin_tok, None))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let listed_global: Vec<ProjectSkillDto> = read_json(resp).await;
    assert_eq!(listed_global.len(), 1);
    assert_eq!(listed_global[0].id, global_skill.id);

    // 5. PUT /api/projects/skills/{skill_id}
    let resp = app
        .clone()
        .oneshot(auth_req(
            "PUT",
            &format!("/api/projects/skills/{}", proj_skill.id),
            &admin_tok,
            Some(json!({
                "name": "Participant Substitution Playbook",
                "minConfidence": 0.8
            })),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let updated: ProjectSkillDto = read_json(resp).await;
    assert_eq!(updated.name, "Participant Substitution Playbook");
    assert!((updated.min_confidence - 0.8).abs() < 1e-6);

    // 6. POST /api/projects/skills/{skill_id}/review (approve -> disable -> activate -> reject)
    let resp = app
        .clone()
        .oneshot(auth_req(
            "POST",
            &format!("/api/projects/skills/{}/review", ai_skill.id),
            &admin_tok,
            Some(json!({ "action": "approve" })),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let reviewed: ProjectSkillDto = read_json(resp).await;
    assert_eq!(reviewed.status, SkillStatus::Active);
    assert_eq!(reviewed.review_status, ReviewStatus::Approved);

    let resp = app
        .clone()
        .oneshot(auth_req(
            "POST",
            &format!("/api/projects/skills/{}/review", ai_skill.id),
            &admin_tok,
            Some(json!({ "action": "disable" })),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let disabled: ProjectSkillDto = read_json(resp).await;
    assert_eq!(disabled.status, SkillStatus::Disabled);

    let resp = app
        .clone()
        .oneshot(auth_req(
            "POST",
            &format!("/api/projects/skills/{}/review", ai_skill.id),
            &admin_tok,
            Some(json!({ "action": "activate" })),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let activated: ProjectSkillDto = read_json(resp).await;
    assert_eq!(activated.status, SkillStatus::Active);

    let resp = app
        .clone()
        .oneshot(auth_req(
            "POST",
            &format!("/api/projects/skills/{}/review", ai_skill.id),
            &admin_tok,
            Some(json!({ "action": "reject" })),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let rejected: ProjectSkillDto = read_json(resp).await;
    assert_eq!(rejected.status, SkillStatus::Disabled);
    assert_eq!(rejected.review_status, ReviewStatus::Approved);
    assert_eq!(rejected.times_rejected, 1);

    // 7. RBAC: Viewer cannot create/update/delete/review skills
    for (method, uri, body) in [
        (
            "POST",
            "/api/projects/skills".to_string(),
            Some(json!({
                "name": "No",
                "triggerCriteria": "x",
                "actionType": "flag_review",
                "actionInstructions": "y"
            })),
        ),
        (
            "PUT",
            format!("/api/projects/skills/{}", proj_skill.id),
            Some(json!({ "name": "Hacked" })),
        ),
        (
            "POST",
            format!("/api/projects/skills/{}/review", proj_skill.id),
            Some(json!({ "action": "disable" })),
        ),
        (
            "DELETE",
            format!("/api/projects/skills/{}", proj_skill.id),
            None,
        ),
    ] {
        let r = app
            .clone()
            .oneshot(auth_req(method, &uri, &viewer_tok, body))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN, "Viewer must be forbidden on {method} {uri}");
    }

    // 8. Cross-user isolation: other member cannot see or mutate admin's skills or project proposals
    let r = app
        .clone()
        .oneshot(auth_req(
            "GET",
            &format!("/api/projects/{}/skills", proj.id),
            &other_tok,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NOT_FOUND);

    let r = app
        .clone()
        .oneshot(auth_req(
            "PUT",
            &format!("/api/projects/skills/{}", proj_skill.id),
            &other_tok,
            Some(json!({ "name": "IDOR" })),
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NOT_FOUND);

    let r = app
        .clone()
        .oneshot(auth_req(
            "DELETE",
            &format!("/api/projects/skills/{}", proj_skill.id),
            &other_tok,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NOT_FOUND);

    let r = app
        .clone()
        .oneshot(auth_req(
            "GET",
            &format!("/api/projects/proposals?projectId={}", proj.id),
            &other_tok,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NOT_FOUND);

    // 9. DELETE /api/projects/skills/{skill_id} works for owner
    let r = app
        .clone()
        .oneshot(auth_req(
            "DELETE",
            &format!("/api/projects/skills/{}", global_skill.id),
            &admin_tok,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let remaining_global = state.projects.list_skills(&admin_uid, None).await.unwrap();
    assert!(remaining_global.is_empty());
}

#[tokio::test]
async fn skills_trigger_only_on_inbound_validate_recipients_and_notify_channels() {
    let _env_guard = ENV_LOCK.lock().await;
    unsafe {
        std::env::set_var("AXIOM_TEST_ALLOW_LOOPBACK_URLS", "1");
    }

    let (mock_addr, scripted, prompts, hook_calls) = spawn_scripted_ai_and_webhook().await;

    let dir = tempfile::tempdir().unwrap();
    let state = AppState::initialize(dir.path(), None).unwrap();
    let app = build_app_router(state.clone());
    let (tok, uid) = setup_admin(&app).await;
    let (_other_tok, other_uid) = create_and_login_user(&app, &tok, "other_user", "member").await;

    // Enable projects auto-learn and disable quiet hours so notifications fire deterministically
    state
        .settings
        .update_user_settings(
            &uid,
            json!({
                "enableProjectsAutoLearn": true,
                "quietHoursStart": 0,
                "quietHoursEnd": 0
            }),
        )
        .await
        .unwrap();

    // Configure mock AI provider + mock webhook notification channel
    let prov = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/providers",
            &tok,
            Some(json!({
                "name": "MockAI",
                "providerKind": "custom",
                "baseUrl": format!("http://{mock_addr}/v1"),
                "chatModel": "mock-chat",
                "isDefault": true
            })),
        ))
        .await
        .unwrap();
    assert_eq!(prov.status(), StatusCode::CREATED);

    let ch = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/channels",
            &tok,
            Some(json!({
                "kind": "webhook",
                "name": "Skill Alerts Hook",
                "config": { "url": format!("http://{mock_addr}/hook"), "method": "POST" }
            })),
        ))
        .await
        .unwrap();
    assert_eq!(ch.status(), StatusCode::CREATED);

    // Create Istanbul Roundtable Meeting project + another user's skill (for spoof test)
    let proj = state
        .projects
        .create_project(
            &uid,
            CreateProjectRequest {
                name: "Istanbul Roundtable Meeting".to_string(),
                description: Some("RT1 17 December 2026 UNDP".to_string()),
                living_brief: Some("Logistics and panelists for RT1.".to_string()),
                color: None,
            },
        )
        .await
        .unwrap();

    let other_skill = state
        .projects
        .create_skill(
            &other_uid,
            None,
            CreateSkillRequest {
                project_id: None,
                name: "Other User Global Skill".to_string(),
                description: None,
                trigger_criteria: "Always".to_string(),
                action_type: SkillActionType::DraftEmail,
                target_role_hint: None,
                action_instructions: "Send draft".to_string(),
                min_confidence: Some(0.5),
            },
            "user",
        )
        .await
        .unwrap();

    // Seed account + Thread B (Event Service Provider budget thread) + inbound/sent test emails
    let ts = now_iso();
    let uid_c = uid.clone();
    let ts_c = ts.clone();
    state
        .db
        .call(move |conn| {
            conn.execute(
                "INSERT INTO email_accounts (id, user_id, provider_type, email_address, display_name, credentials_enc, created_at, updated_at)
                 VALUES ('acc-rt1', ?1, 'imap', 'organizer@undp.org', 'Organizer', 'enc', ?2, ?2)",
                params![uid_c, ts_c],
            )?;
            // Thread B: Event Service Provider thread
            seed_email_row(
                conn,
                "eml-thread-b-1",
                &uid_c,
                "acc-rt1",
                "thr-budget-b",
                "vendor@agency.com",
                "Selin Agency",
                r#"[{"name":"Organizer","address":"organizer@undp.org"}]"#,
                "Re: 4-26-241 / Estimated Budget / First Roundtable Meeting (RT1) | 17 December 2026/ UNDP",
                "Attached is the latest table seating and badge estimate for RT1.",
                "Event Service Provider confirmed budget, table seating, name tags, and signature list.",
                0,
                &ts_c,
            );
            // Email 1: routine inbound update (no skill trigger)
            seed_email_row(
                conn,
                "eml-routine",
                &uid_c,
                "acc-rt1",
                "thr-routine",
                "panelist@org.org",
                "Panelist",
                r#"[{"name":"Organizer","address":"organizer@undp.org"}]"#,
                "RT1 slides draft",
                "Here is my presentation draft for Istanbul Roundtable.",
                "Panelist shared slides draft.",
                0,
                &ts_c,
            );
            // Email 2: inbound participant substitution (Thread A -> triggers draft_email Skill)
            seed_email_row(
                conn,
                "eml-sub-inbound",
                &uid_c,
                "acc-rt1",
                "thr-sub-a",
                "ministry@gov.tr",
                "Ministry Coordinator",
                r#"[{"name":"Organizer","address":"organizer@undp.org"}]"#,
                "Last-minute participant substitution for RT1",
                "Dr. Ahmet cannot attend; Ms. Zeynep Demir will replace him at Istanbul Roundtable.",
                "Participant substitution: Dr. Ahmet replaced by Ms. Zeynep Demir.",
                0,
                &ts_c,
            );
            // Email 3: sent email (is_sent_by_me = 1 -> MUST NOT trigger Skills!)
            seed_email_row(
                conn,
                "eml-sent-reply",
                &uid_c,
                "acc-rt1",
                "thr-budget-b",
                "organizer@undp.org",
                "Organizer",
                r#"[{"name":"Selin Agency","address":"vendor@agency.com"}]"#,
                "Re: 4-26-241 / Estimated Budget / First Roundtable Meeting (RT1)",
                "Please replace Dr. Ahmet with Ms. Zeynep Demir on the seating chart.",
                "Organizer emailed vendor about participant swap.",
                1,
                &ts_c,
            );
            // Email 4: inbound email used to test malformed recipient, spoofed skillId, low confidence, and alert
            seed_email_row(
                conn,
                "eml-validation-test",
                &uid_c,
                "acc-rt1",
                "thr-val",
                "guest@org.org",
                "Guest",
                r#"[{"name":"Organizer","address":"organizer@undp.org"}]"#,
                "RT1 VIP protocol note",
                "Ambassador will arrive 15 minutes early.",
                "VIP arrival protocol change.",
                0,
                &ts_c,
            );
            Ok(())
        })
        .await
        .unwrap();

    // Link Thread B to project and register Event Service Provider stakeholder with referenceThreadId
    state
        .projects
        .link_email_manual(
            &uid,
            &proj.id,
            axiom_shared::projects::ManualLinkEmailRequest {
                email_id: "eml-thread-b-1".to_string(),
                subtask_id: None,
            },
        )
        .await
        .unwrap();
    state
        .projects
        .upsert_stakeholder(
            &uid,
            &proj.id,
            axiom_shared::projects::UpsertStakeholderRequest {
                email_address: "vendor@agency.com".to_string(),
                display_name: Some("Selin Agency".to_string()),
                organization: Some("EventCo".to_string()),
                role_label: Some("Event Service Provider".to_string()),
                notes: None,
                reference_thread_id: Some(Some("thr-budget-b".to_string())),
                approve: Some(true),
            },
        )
        .await
        .unwrap();

    // Create active draft_email skill + active flag_review alert skill + other-project skill (must NOT fire on RT1)
    let other_proj = state
        .projects
        .create_project(
            &uid,
            CreateProjectRequest {
                name: "Unrelated Project".to_string(),
                description: None,
                living_brief: None,
                color: None,
            },
        )
        .await
        .unwrap();
    let other_proj_skill = state
        .projects
        .create_skill(
            &uid,
            Some(&other_proj.id),
            CreateSkillRequest {
                project_id: None,
                name: "Other Project Only Skill".to_string(),
                description: None,
                trigger_criteria: "Only for Unrelated Project".to_string(),
                action_type: SkillActionType::FlagReview,
                target_role_hint: None,
                action_instructions: "Alert on Unrelated Project".to_string(),
                min_confidence: Some(0.5),
            },
            "user",
        )
        .await
        .unwrap();

    let draft_skill = state
        .projects
        .create_skill(
            &uid,
            Some(&proj.id),
            CreateSkillRequest {
                project_id: None,
                name: "Notify Event Service Provider on Participant Change".to_string(),
                description: Some("Update seating, badges, and signature list".to_string()),
                trigger_criteria: "When an email reports a participant cancellation or substitution".to_string(),
                action_type: SkillActionType::DraftEmail,
                target_role_hint: Some("Event Service Provider".to_string()),
                action_instructions: "Draft an email to Event Service Provider referencing the budget thread.".to_string(),
                min_confidence: Some(0.7),
            },
            "user",
        )
        .await
        .unwrap();

    let alert_skill = state
        .projects
        .create_skill(
            &uid,
            Some(&proj.id),
            CreateSkillRequest {
                project_id: None,
                name: "VIP Protocol Alert".to_string(),
                description: None,
                trigger_criteria: "When VIP arrival timing or protocol changes".to_string(),
                action_type: SkillActionType::FlagReview,
                target_role_hint: None,
                action_instructions: "Create a high-severity alert for the organizer".to_string(),
                min_confidence: Some(0.75),
            },
            "user",
        )
        .await
        .unwrap();

    // ── Case A: Routine inbound auto-filing (no Skill triggered) -> 0 external notifications ──
    scripted.lock().unwrap().push_back(
        json!({
            "decision": "link_existing",
            "confidence": 0.9,
            "rationale": "RT1 slides belong to Istanbul Roundtable Meeting",
            "projectId": proj.id,
            "subtaskAction": "none",
            "triggeredSkills": []
        })
        .to_string(),
    );
    state
        .project_brain
        .process_email_inline(&uid, "eml-routine", None)
        .await
        .unwrap();
    assert_eq!(
        hook_calls.lock().unwrap().len(),
        0,
        "Routine auto-filing without Skill trigger must send 0 external notifications"
    );

    // ── Case B: Inbound email triggers draft_email Skill -> proposal + times_triggered=1 + 1 notification ──
    scripted.lock().unwrap().push_back(
        json!({
            "decision": "link_existing",
            "confidence": 0.95,
            "rationale": "Participant substitution for RT1",
            "projectId": proj.id,
            "subtaskAction": "none",
            "triggeredSkills": [
                {
                    "skillId": draft_skill.id,
                    "confidence": 0.92,
                    "rationale": "Participant Dr. Ahmet replaced by Ms. Zeynep Demir",
                    "proposalType": "draft_email",
                    "title": "Update RT1 seating and name tags for Ms. Zeynep Demir",
                    "draftEmail": {
                        "targetRole": "Event Service Provider",
                        "to": [{ "name": "Selin Agency", "address": "vendor@agency.com" }],
                        "cc": [],
                        "replyToThreadId": "thr-budget-b",
                        "subject": "Re: 4-26-241 / Estimated Budget / First Roundtable Meeting (RT1) — Participant Update",
                        "bodyMarkdown": "Hi Selin,\n\nPlease replace Dr. Ahmet with Ms. Zeynep Demir on the table seating, name tags, and signature list."
                    }
                }
            ]
        })
        .to_string(),
    );
    state
        .project_brain
        .process_email_inline(&uid, "eml-sub-inbound", None)
        .await
        .unwrap();

    // Verify prompt included active skill AND Thread B latest message excerpt!
    {
        let ps = prompts.lock().unwrap();
        let last_prompt = ps.last().unwrap();
        assert!(
            last_prompt.contains(&draft_skill.id),
            "Inbound prompt must include active skillId"
        );
        assert!(
            last_prompt.contains("table seating, name tags, and signature list"),
            "Inbound prompt must include stakeholder reference_thread_id latest message excerpt"
        );
    }

    // Verify draft_email proposal persisted with resolved replyToEmailId + accountId + needs_review
    let resp = app
        .clone()
        .oneshot(auth_req(
            "GET",
            &format!("/api/projects/proposals?projectId={}&status=needs_review", proj.id),
            &tok,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let proposals: Vec<ProjectProposalDto> = read_json(resp).await;
    assert_eq!(proposals.len(), 1);
    assert_eq!(proposals[0].proposal_type, ProposalType::DraftEmail);
    assert_eq!(proposals[0].status, ProposalStatus::NeedsReview);
    assert_eq!(proposals[0].skill_id.as_deref(), Some(draft_skill.id.as_str()));
    assert_eq!(proposals[0].payload["accountId"], "acc-rt1");
    assert_eq!(proposals[0].payload["referenceThreadId"], "thr-budget-b");
    assert_eq!(proposals[0].payload["replyToEmailId"], "eml-thread-b-1");
    assert_eq!(proposals[0].payload["mode"], "reply");
    assert_eq!(proposals[0].payload["to"][0]["address"], "vendor@agency.com");

    // Verify times_triggered == 1
    let skills_after = state.projects.list_skills(&uid, Some(&proj.id)).await.unwrap();
    let updated_draft_skill = skills_after.iter().find(|s| s.id == draft_skill.id).unwrap();
    assert_eq!(updated_draft_skill.times_triggered, 1);

    // Verify notification channel received exactly 1 alert
    assert_eq!(
        hook_calls.lock().unwrap().len(),
        1,
        "draft_email Skill trigger must dispatch 1 channel notification"
    );

    // ── Case C: Sent email (is_sent_by_me = 1) -> 0 Skills triggered and 0 notifications ──
    scripted.lock().unwrap().push_back(
        json!({
            "decision": "link_existing",
            "confidence": 0.95,
            "rationale": "Sent follow-up to vendor",
            "projectId": proj.id,
            "subtaskAction": "none",
            "triggeredSkills": [
                {
                    "skillId": draft_skill.id,
                    "confidence": 0.99,
                    "rationale": "Should NEVER fire on sent email",
                    "proposalType": "draft_email",
                    "title": "Feedback loop draft",
                    "draftEmail": {
                        "targetRole": "Event Service Provider",
                        "to": [{ "name": "Selin", "address": "vendor@agency.com" }],
                        "cc": [],
                        "subject": "Loop",
                        "bodyMarkdown": "Should never be persisted"
                    }
                }
            ],
            "suggestedSkill": {
                "name": "Sent Email Suggested Skill",
                "triggerCriteria": "Never",
                "actionType": "flag_review",
                "actionInstructions": "Should not be created from sent email",
                "confidence": 0.95
            }
        })
        .to_string(),
    );
    state
        .project_brain
        .process_email_inline(&uid, "eml-sent-reply", None)
        .await
        .unwrap();

    // Prompt for sent email must NOT expose activeSkills
    {
        let ps = prompts.lock().unwrap();
        let sent_prompt = ps.last().unwrap();
        assert!(
            !sent_prompt.contains(&draft_skill.id),
            "Sent email prompt must not include active skills"
        );
    }

    let proposals_after_sent = state
        .projects
        .list_proposals(&uid, Some(&proj.id), Some("needs_review"))
        .await
        .unwrap();
    assert_eq!(proposals_after_sent.len(), 1, "Sent email must not create skill proposals");
    assert_eq!(
        hook_calls.lock().unwrap().len(),
        1,
        "Sent email must send 0 new notifications"
    );
    let skills_after_sent = state.projects.list_skills(&uid, Some(&proj.id)).await.unwrap();
    assert_eq!(
        skills_after_sent
            .iter()
            .find(|s| s.id == draft_skill.id)
            .unwrap()
            .times_triggered,
        1
    );
    assert!(
        !skills_after_sent
            .iter()
            .any(|s| s.name == "Sent Email Suggested Skill"),
        "Sent email must not create suggested skills"
    );

    // ── Case D: Malformed recipient, spoofed skillId, low confidence rejected; valid alert notifies ──
    scripted.lock().unwrap().push_back(
        json!({
            "decision": "link_existing",
            "confidence": 0.9,
            "rationale": "VIP protocol update",
            "projectId": proj.id,
            "subtaskAction": "none",
            "triggeredSkills": [
                {
                    "skillId": draft_skill.id,
                    "confidence": 0.95,
                    "rationale": "Malformed recipient test",
                    "proposalType": "draft_email",
                    "title": "Bad recipient draft",
                    "draftEmail": {
                        "targetRole": "Event Service Provider",
                        "to": [{ "name": "Bad", "address": "not-an-email" }],
                        "cc": [],
                        "subject": "Bad",
                        "bodyMarkdown": "Should be rejected"
                    }
                },
                {
                    "skillId": other_skill.id,
                    "confidence": 0.99,
                    "rationale": "Cross-user spoofed skillId",
                    "proposalType": "draft_email",
                    "title": "Spoofed skill draft",
                    "draftEmail": {
                        "to": [{ "name": "Selin", "address": "vendor@agency.com" }],
                        "cc": [],
                        "subject": "Spoofed",
                        "bodyMarkdown": "Should be rejected"
                    }
                },
                {
                    "skillId": alert_skill.id,
                    "confidence": 0.50,
                    "rationale": "Below min_confidence 0.75",
                    "proposalType": "alert",
                    "title": "Too low confidence",
                    "alert": {
                        "severity": "high",
                        "summary": "Should be ignored",
                        "recommendedAction": "None"
                    }
                },
                {
                    "skillId": other_proj_skill.id,
                    "confidence": 0.99,
                    "rationale": "Skill belongs to a different project",
                    "proposalType": "alert",
                    "title": "Cross-project leak",
                    "alert": {
                        "severity": "high",
                        "summary": "Should be ignored"
                    }
                }
            ]
        })
        .to_string(),
    );
    state
        .project_brain
        .process_email_inline(&uid, "eml-validation-test", None)
        .await
        .unwrap();

    let proposals_after_bad = state
        .projects
        .list_proposals(&uid, Some(&proj.id), Some("needs_review"))
        .await
        .unwrap();
    assert_eq!(
        proposals_after_bad.len(),
        1,
        "Malformed recipient, spoofed skillId, and low-confidence triggers must all be rejected cleanly"
    );
    assert_eq!(hook_calls.lock().unwrap().len(), 1);

    // Now fire valid alert_skill above min_confidence -> creates alert proposal + 1 notification
    scripted.lock().unwrap().push_back(
        json!({
            "decision": "link_existing",
            "confidence": 0.9,
            "rationale": "VIP protocol alert",
            "projectId": proj.id,
            "subtaskAction": "none",
            "triggeredSkills": [
                {
                    "skillId": alert_skill.id,
                    "confidence": 0.88,
                    "rationale": "Ambassador arriving 15m early",
                    "proposalType": "alert",
                    "title": "VIP Early Arrival Alert",
                    "alert": {
                        "severity": "high",
                        "summary": "Ambassador arriving 15 minutes early.",
                        "recommendedAction": "Meet at main entrance at 08:45."
                    }
                }
            ]
        })
        .to_string(),
    );
    state
        .project_brain
        .process_email_inline(&uid, "eml-validation-test", None)
        .await
        .unwrap();

    let proposals_after_alert = state
        .projects
        .list_proposals(&uid, Some(&proj.id), Some("needs_review"))
        .await
        .unwrap();
    assert_eq!(proposals_after_alert.len(), 2);
    assert!(proposals_after_alert
        .iter()
        .any(|p| p.proposal_type == ProposalType::Alert && p.title == "VIP Early Arrival Alert"));
    assert_eq!(
        hook_calls.lock().unwrap().len(),
        2,
        "alert Skill trigger must dispatch 1 channel notification"
    );
}

#[tokio::test]
async fn skill_create_subtask_creates_suggested_subtask_and_ai_suggested_skill_requires_review() {
    let _env_guard = ENV_LOCK.lock().await;
    unsafe {
        std::env::set_var("AXIOM_TEST_ALLOW_LOOPBACK_URLS", "1");
    }

    let (mock_addr, scripted, _prompts, hook_calls) = spawn_scripted_ai_and_webhook().await;

    let dir = tempfile::tempdir().unwrap();
    let state = AppState::initialize(dir.path(), None).unwrap();
    let app = build_app_router(state.clone());
    let (tok, uid) = setup_admin(&app).await;

    state
        .settings
        .update_user_settings(
            &uid,
            json!({
                "enableProjectsAutoLearn": true,
                "quietHoursStart": 0,
                "quietHoursEnd": 0
            }),
        )
        .await
        .unwrap();

    let prov = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/providers",
            &tok,
            Some(json!({
                "name": "MockAI",
                "providerKind": "custom",
                "baseUrl": format!("http://{mock_addr}/v1"),
                "chatModel": "mock-chat",
                "isDefault": true
            })),
        ))
        .await
        .unwrap();
    assert_eq!(prov.status(), StatusCode::CREATED);

    let ch = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/channels",
            &tok,
            Some(json!({
                "kind": "webhook",
                "name": "No Spam Hook",
                "config": { "url": format!("http://{mock_addr}/hook"), "method": "POST" }
            })),
        ))
        .await
        .unwrap();
    assert_eq!(ch.status(), StatusCode::CREATED);

    let proj = state
        .projects
        .create_project(
            &uid,
            CreateProjectRequest {
                name: "Criterion".to_string(),
                description: Some("Accelerator platform".to_string()),
                living_brief: None,
                color: None,
            },
        )
        .await
        .unwrap();

    let create_sub_skill = state
        .projects
        .create_skill(
            &uid,
            Some(&proj.id),
            CreateSkillRequest {
                project_id: None,
                name: "Track New Rollout Feedback Workstream".to_string(),
                description: None,
                trigger_criteria: "When countrywide rollout feedback arrives".to_string(),
                action_type: SkillActionType::CreateSubtask,
                target_role_hint: None,
                action_instructions: "Create a suggested subtask to track user feedback".to_string(),
                min_confidence: Some(0.7),
            },
            "user",
        )
        .await
        .unwrap();

    let ts = now_iso();
    let uid_c = uid.clone();
    let ts_c = ts.clone();
    state
        .db
        .call(move |conn| {
            conn.execute(
                "INSERT INTO email_accounts (id, user_id, provider_type, email_address, display_name, credentials_enc, created_at, updated_at)
                 VALUES ('acc-crit', ?1, 'imap', 'lead@criterion.org', 'Lead', 'enc', ?2, ?2)",
                params![uid_c, ts_c],
            )?;
            seed_email_row(
                conn,
                "eml-rollout-1",
                &uid_c,
                "acc-crit",
                "thr-rollout-1",
                "field@country.org",
                "Field Officer",
                r#"[{"name":"Lead","address":"lead@criterion.org"}]"#,
                "Criterion countrywide rollout usage & feedback",
                "Field teams reported onboarding latency and requested offline mode.",
                "Countrywide rollout usage & feedback report.",
                0,
                &ts_c,
            );
            seed_email_row(
                conn,
                "eml-rollout-2",
                &uid_c,
                "acc-crit",
                "thr-rollout-2",
                "field2@country.org",
                "Field Officer 2",
                r#"[{"name":"Lead","address":"lead@criterion.org"}]"#,
                "Second Criterion feedback note",
                "Another note from rollout field office.",
                "Follow-up rollout note.",
                0,
                &ts_c,
            );
            Ok(())
        })
        .await
        .unwrap();

    // Inbound email triggers create_subtask skill AND proposes a high-confidence suggestedSkill
    scripted.lock().unwrap().push_back(
        json!({
            "decision": "link_existing",
            "confidence": 0.92,
            "rationale": "Rollout feedback belongs to Criterion",
            "projectId": proj.id,
            "subtaskAction": "none",
            "triggeredSkills": [
                {
                    "skillId": create_sub_skill.id,
                    "confidence": 0.89,
                    "rationale": "Countrywide rollout feedback requires dedicated tracking",
                    "title": "Usage & feedback",
                    "newSubtask": {
                        "title": "Usage & feedback",
                        "kind": "workstream",
                        "priority": "high",
                        "livingSummary": "Field offices reported onboarding latency and offline mode request.",
                        "nextStep": "Triage onboarding latency with engineering."
                    }
                }
            ],
            "suggestedSkill": {
                "name": "Escalate Field Outages",
                "description": "Notify engineering when field officers report downtime",
                "triggerCriteria": "When a field officer reports system outage or severe latency",
                "actionType": "flag_review",
                "actionInstructions": "Flag high-severity alert for engineering triage",
                "rationale": "Repeatable rollout escalation workflow",
                "confidence": 0.84
            }
        })
        .to_string(),
    );

    state
        .project_brain
        .process_email_inline(&uid, "eml-rollout-1", None)
        .await
        .unwrap();

    // 1. Subtask inserted as suggested + needs_review + created_by = ai, email linked to it
    let detail = state
        .projects
        .get_project_detail(&uid, &proj.id)
        .await
        .unwrap();
    let created_sub = detail
        .subtasks
        .iter()
        .find(|s| s.title == "Usage & feedback")
        .expect("create_subtask skill must insert suggested subtask");
    assert_eq!(created_sub.status, SubtaskStatus::Suggested);
    assert_eq!(created_sub.review_status, ReviewStatus::NeedsReview);
    assert_eq!(created_sub.created_by, "ai");
    assert!(
        created_sub
            .linked_emails
            .iter()
            .any(|e| e.email_id == "eml-rollout-1"),
        "Triggering email must be linked to the skill-created subtask"
    );

    // 2. Zero redundant proposal rows & zero external notifications
    let proposals = state
        .projects
        .list_proposals(&uid, Some(&proj.id), None)
        .await
        .unwrap();
    assert!(
        proposals.is_empty(),
        "create_subtask skill must not create redundant proposal rows"
    );
    assert_eq!(
        hook_calls.lock().unwrap().len(),
        0,
        "create_subtask and suggestedSkill must send 0 external notifications"
    );

    // 3. AI-suggested skill stays suggested/needs_review until explicit review
    let skills = state.projects.list_skills(&uid, Some(&proj.id)).await.unwrap();
    let suggested = skills
        .iter()
        .find(|s| s.name == "Escalate Field Outages")
        .expect("High-confidence suggestedSkill must be persisted");
    assert_eq!(suggested.status, SkillStatus::Suggested);
    assert_eq!(suggested.review_status, ReviewStatus::NeedsReview);
    assert_eq!(suggested.created_by, "ai");

    // Appears in review queue
    let rq_resp = app
        .clone()
        .oneshot(auth_req("GET", "/api/projects/review-queue", &tok, None))
        .await
        .unwrap();
    assert_eq!(rq_resp.status(), StatusCode::OK);
    let rq: ProjectReviewQueueDto = read_json(rq_resp).await;
    assert!(rq.suggested_skills.iter().any(|s| s.id == suggested.id));

    // Second email: suggested (unapproved) skill CANNOT trigger, duplicate suggestedSkill name ignored,
    // and update_subtask skill creates subtask_update proposal with 0 external notifications
    let update_sub_skill = state
        .projects
        .create_skill(
            &uid,
            Some(&proj.id),
            CreateSkillRequest {
                project_id: None,
                name: "Update Feedback Summary".to_string(),
                description: None,
                trigger_criteria: "When follow-up rollout feedback arrives".to_string(),
                action_type: SkillActionType::UpdateSubtask,
                target_role_hint: None,
                action_instructions: "Propose updated next step on feedback subtask".to_string(),
                min_confidence: Some(0.7),
            },
            "user",
        )
        .await
        .unwrap();

    scripted.lock().unwrap().push_back(
        json!({
            "decision": "link_existing",
            "confidence": 0.9,
            "rationale": "More rollout feedback",
            "projectId": proj.id,
            "subtaskAction": "none",
            "triggeredSkills": [
                {
                    "skillId": suggested.id,
                    "confidence": 0.99,
                    "rationale": "Unapproved suggested skill must not execute",
                    "proposalType": "alert",
                    "title": "Premature Alert",
                    "alert": { "severity": "high", "summary": "Should not fire" }
                },
                {
                    "skillId": update_sub_skill.id,
                    "confidence": 0.88,
                    "rationale": "Follow-up feedback updates subtask next step",
                    "title": "Refresh Usage & feedback next step",
                    "subtaskUpdate": {
                        "subtaskId": created_sub.id,
                        "nextStep": "Schedule field office latency review call"
                    }
                }
            ],
            "suggestedSkill": {
                "name": "escalate field outages",
                "triggerCriteria": "Duplicate case-insensitive name",
                "actionType": "flag_review",
                "actionInstructions": "Should be deduplicated",
                "confidence": 0.95
            }
        })
        .to_string(),
    );
    state
        .project_brain
        .process_email_inline(&uid, "eml-rollout-2", None)
        .await
        .unwrap();

    let props_after_second = state
        .projects
        .list_proposals(&uid, Some(&proj.id), None)
        .await
        .unwrap();
    assert_eq!(
        props_after_second.len(),
        1,
        "Only active update_subtask skill should produce a proposal (unapproved suggested skill must not trigger)"
    );
    assert_eq!(
        props_after_second[0].proposal_type,
        ProposalType::SubtaskUpdate
    );
    assert_eq!(
        hook_calls.lock().unwrap().len(),
        0,
        "update_subtask skill must send 0 external notifications"
    );

    // Low-confidence suggestedSkill (< 0.75) must be ignored
    scripted.lock().unwrap().push_back(
        json!({
            "decision": "link_existing",
            "confidence": 0.9,
            "rationale": "Low confidence skill check",
            "projectId": proj.id,
            "subtaskAction": "none",
            "suggestedSkill": {
                "name": "Low Confidence Skill",
                "triggerCriteria": "Maybe",
                "actionType": "flag_review",
                "actionInstructions": "Ignore me",
                "confidence": 0.60
            }
        })
        .to_string(),
    );
    state
        .project_brain
        .process_email_inline(&uid, "eml-rollout-2", None)
        .await
        .unwrap();

    let skills_after_dup = state.projects.list_skills(&uid, Some(&proj.id)).await.unwrap();
    assert!(
        !skills_after_dup
            .iter()
            .any(|s| s.name == "Low Confidence Skill"),
        "suggestedSkill with confidence < 0.75 must not be persisted"
    );
    assert_eq!(
        skills_after_dup
            .iter()
            .filter(|s| s.name.eq_ignore_ascii_case("Escalate Field Outages"))
            .count(),
        1,
        "Duplicate case-insensitive suggestedSkill name must be deduplicated"
    );

    // Explicit POST /api/projects/skills/{id}/review activates it
    let rev_resp = app
        .clone()
        .oneshot(auth_req(
            "POST",
            &format!("/api/projects/skills/{}/review", suggested.id),
            &tok,
            Some(json!({ "action": ReviewSkillAction::Approve.as_str() })),
        ))
        .await
        .unwrap();
    assert_eq!(rev_resp.status(), StatusCode::OK);
    let approved_skill: ProjectSkillDto = read_json(rev_resp).await;
    assert_eq!(approved_skill.status, SkillStatus::Active);
    assert_eq!(approved_skill.review_status, ReviewStatus::Approved);
}
