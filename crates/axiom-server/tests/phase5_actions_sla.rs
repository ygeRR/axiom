use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axiom_server::routes::build_app_router;
use axiom_server::services::sla::{DueSlaAlert, SlaNotifier, SlaService};
use axiom_server::state::AppState;
use chrono::{DateTime, Duration as ChronoDuration, SecondsFormat, Utc};
use rusqlite::params;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use tower::ServiceExt;

async fn setup_admin(app: &axum::Router) -> (String, String) {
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

#[derive(Default, Clone)]
struct MockSlaNotifier {
    alerts: Arc<Mutex<Vec<DueSlaAlert>>>,
}

#[async_trait]
impl SlaNotifier for MockSlaNotifier {
    async fn notify_sla(&self, alert: &DueSlaAlert) {
        self.alerts.lock().unwrap().push(alert.clone());
    }
}

#[tokio::test]
async fn actions_hub_crud_bulk_isolation_rbac_and_turkish_search() {
    let dir = tempfile::tempdir().unwrap();
    let state = AppState::initialize(dir.path(), None).unwrap();
    let app = build_app_router(state.clone());

    let (admin_tok, admin_id) = setup_admin(&app).await;
    let (member_tok, member_id) = create_and_login_user(&app, &admin_tok, "member1", "member").await;
    let (viewer_tok, _viewer_id) = create_and_login_user(&app, &admin_tok, "viewer1", "viewer").await;

    let now = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
    let past_dl = (Utc::now() - ChronoDuration::hours(5))
        .to_rfc3339_opts(SecondsFormat::Millis, true);
    let future_dl = (Utc::now() + ChronoDuration::hours(48))
        .to_rfc3339_opts(SecondsFormat::Millis, true);

    // Seed account + thread + email + actions for admin, plus 1 action for member
    let uid_a = admin_id.clone();
    let uid_m = member_id.clone();
    state
        .db
        .call(move |conn| {
            conn.execute(
                "INSERT INTO email_accounts (id, user_id, provider_type, email_address, display_name, credentials_enc, created_at, updated_at)
                 VALUES ('acc-a', ?1, 'imap', 'a@example.com', 'A', 'enc', ?2, ?2)",
                params![uid_a, now],
            )?;
            conn.execute(
                "INSERT INTO email_threads (id, user_id, account_id, subject, snippet, message_count, unread_count, max_priority, latest_received_at, updated_at)
                 VALUES ('thr-a', ?1, 'acc-a', 'Şirket Sözleşmesi', 'Sözleşme özeti', 1, 1, 'high', ?2, ?2)",
                params![uid_a, now],
            )?;
            conn.execute(
                "INSERT INTO emails (id, user_id, account_id, thread_id, provider_message_id, folder_name, from_address, from_name, to_json, subject, snippet, body_plain, received_at, created_at)
                 VALUES ('eml-a', ?1, 'acc-a', 'thr-a', 'pm-1', 'INBOX', 'boss@example.com', 'Ayşe Hanım', '[{\"name\":\"Alıcı\",\"address\":\"a@example.com\"}]', 'Şirket Sözleşmesi', 'Sözleşme', 'Lütfen inceleyin', ?2, ?2)",
                params![uid_a, now],
            )?;

            conn.execute(
                "INSERT INTO action_items (id, user_id, source_type, source_id, account_id, kind, title, priority, status, deadline_at, created_at, updated_at)
                 VALUES ('act-1', ?1, 'email', 'eml-a', 'acc-a', 'inbound', 'Sözleşmeyi imzala ve gönder', 'high', 'todo', ?2, ?3, ?3)",
                params![uid_a, past_dl, now],
            )?;
            conn.execute(
                "INSERT INTO action_items (id, user_id, source_type, source_id, account_id, kind, title, priority, status, deadline_at, created_at, updated_at)
                 VALUES ('act-2', ?1, 'email', 'eml-a', 'acc-a', 'commitment', 'Teklifi paylaşacağım', 'medium', 'todo', ?2, ?3, ?3)",
                params![uid_a, future_dl, now],
            )?;
            conn.execute(
                "INSERT INTO action_items (id, user_id, source_type, source_id, account_id, kind, title, priority, status, created_at, updated_at)
                 VALUES ('act-3', ?1, 'email', 'eml-a', 'acc-a', 'follow_up', 'Ödeme onayı bekle', 'low', 'todo', ?2, ?2)",
                params![uid_a, now],
            )?;
            conn.execute(
                "INSERT INTO action_items (id, user_id, source_type, source_id, kind, title, priority, status, created_at, updated_at)
                 VALUES ('act-m', ?1, 'chat', 'chat-1', 'inbound', 'Member private task', 'medium', 'todo', ?2, ?2)",
                params![uid_m, now],
            )?;
            Ok(())
        })
        .await
        .unwrap();

    // 1. User A lists inbound actions + Turkish diacritic-insensitive search
    let list_resp = app
        .clone()
        .oneshot(auth_req(
            "GET",
            "/api/actions?kind=inbound&status=todo&search=sozlesme",
            &admin_tok,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(list_resp.status(), StatusCode::OK);
    let list_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(list_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(list_val["total"], 1);
    assert_eq!(list_val["actions"][0]["id"], "act-1");
    assert_eq!(list_val["actions"][0]["emailSubject"], "Şirket Sözleşmesi");
    assert_eq!(list_val["actions"][0]["emailFrom"], "boss@example.com");
    assert_eq!(list_val["actions"][0]["emailTo"], "Alıcı <a@example.com>");
    assert_eq!(list_val["actions"][0]["fromAddress"], "boss@example.com");
    assert_eq!(list_val["actions"][0]["toSummary"], "Alıcı <a@example.com>");
    assert_eq!(list_val["counts"]["inbound"], 1);
    assert_eq!(list_val["counts"]["overdue"], 1);

    // 2. Cross-user isolation: member1 sees only act-m, gets 404 on act-1
    let m_list = app
        .clone()
        .oneshot(auth_req("GET", "/api/actions?status=all", &member_tok, None))
        .await
        .unwrap();
    let m_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(m_list.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(m_val["total"], 1);
    assert_eq!(m_val["actions"][0]["id"], "act-m");

    let idor_patch = app
        .clone()
        .oneshot(auth_req(
            "PATCH",
            "/api/actions/act-1",
            &member_tok,
            Some(json!({ "status": "done" })),
        ))
        .await
        .unwrap();
    assert_eq!(idor_patch.status(), StatusCode::NOT_FOUND);

    let idor_sla = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/actions/act-1/sla",
            &member_tok,
            Some(json!({ "remindAt": "2026-12-10" })),
        ))
        .await
        .unwrap();
    assert_eq!(idor_sla.status(), StatusCode::NOT_FOUND);

    // 3. Viewer RBAC: 403 Forbidden on all mutating action endpoints
    for (method, path, body) in [
        ("PATCH", "/api/actions/act-1", json!({ "status": "done" })),
        ("PATCH", "/api/actions/bulk", json!({ "ids": ["act-1"], "action": "done" })),
        ("DELETE", "/api/actions/bulk", json!({ "ids": ["act-1"] })),
        ("POST", "/api/actions/act-1/sla", json!({ "remindAt": "2026-12-10" })),
    ] {
        let r = app
            .clone()
            .oneshot(auth_req(method, path, &viewer_tok, Some(body)))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN, "{method} {path} must reject viewer");
    }

    // 4. PATCH /api/actions/{id}: edit title, clear deadline with null, then create SLA reminder
    let upd_resp = app
        .clone()
        .oneshot(auth_req(
            "PATCH",
            "/api/actions/act-1",
            &admin_tok,
            Some(json!({
                "title": "Sözleşme revize et",
                "priority": "medium",
                "deadlineAt": null
            })),
        ))
        .await
        .unwrap();
    assert_eq!(upd_resp.status(), StatusCode::OK);
    let upd_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(upd_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(upd_val["title"], "Sözleşme revize et");
    assert!(upd_val["deadlineAt"].is_null());

    let sla_resp = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/actions/act-1/sla",
            &admin_tok,
            Some(json!({ "remindAt": "2026-12-20", "escalated": true })),
        ))
        .await
        .unwrap();
    assert_eq!(sla_resp.status(), StatusCode::CREATED);
    let sla_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(sla_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(sla_val["remindAt"], "2026-12-20T09:00:00.000Z");
    assert_eq!(sla_val["escalated"], true);

    // 5. Empty bulk ids rejected with 400; PATCH /api/actions/bulk & DELETE /api/actions/bulk return updated & count
    for (method, payload) in [
        ("PATCH", json!({ "ids": [], "action": "done" })),
        ("PATCH", json!({ "ids": ["   ", ""], "action": "done" })),
        ("DELETE", json!({ "ids": [] })),
        ("DELETE", json!({ "ids": ["  "] })),
    ] {
        let empty_resp = app
            .clone()
            .oneshot(auth_req(method, "/api/actions/bulk", &admin_tok, Some(payload)))
            .await
            .unwrap();
        assert_eq!(
            empty_resp.status(),
            StatusCode::BAD_REQUEST,
            "{method} /api/actions/bulk with empty ids must return 400"
        );
    }

    let bulk_done = app
        .clone()
        .oneshot(auth_req(
            "PATCH",
            "/api/actions/bulk",
            &admin_tok,
            Some(json!({ "ids": ["act-1", "act-2", "act-m"], "action": "done" })),
        ))
        .await
        .unwrap();
    assert_eq!(bulk_done.status(), StatusCode::OK);
    let bd_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(bulk_done.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(bd_val["updated"], 2); // act-m belongs to member1 so untouched!
    assert_eq!(bd_val["count"], 2);

    let bulk_del = app
        .clone()
        .oneshot(auth_req(
            "DELETE",
            "/api/actions/bulk",
            &admin_tok,
            Some(json!({ "ids": ["act-2", "act-3"] })),
        ))
        .await
        .unwrap();
    assert_eq!(bulk_del.status(), StatusCode::OK);
    let bdel_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(bulk_del.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(bdel_val["updated"], 2);
    assert_eq!(bdel_val["count"], 2);

    // 6. POST /api/actions with emailId links sourceType='email', sourceId=emailId, and rejects cross-user/trashed emailId
    let create_linked = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/actions",
            &admin_tok,
            Some(json!({
                "title": "Follow up from Inbox",
                "emailId": "eml-a",
                "priority": "high"
            })),
        ))
        .await
        .unwrap();
    assert_eq!(create_linked.status(), StatusCode::CREATED);
    let cl_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(create_linked.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(cl_val["sourceType"], "email");
    assert_eq!(cl_val["sourceId"], "eml-a");
    assert_eq!(cl_val["accountId"], "acc-a");

    let cross_user_linked = app
        .clone()
        .oneshot(auth_req(
            "POST",
            "/api/actions",
            &member_tok,
            Some(json!({
                "title": "Cross-user attempt",
                "emailId": "eml-a"
            })),
        ))
        .await
        .unwrap();
    assert_eq!(cross_user_linked.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn sla_reminder_task_atomic_fire_quiet_hours_snooze_done_and_escalation() {
    let dir = tempfile::tempdir().unwrap();
    let state = AppState::initialize(dir.path(), None).unwrap();
    let app = build_app_router(state.clone());
    let (_tok, uid) = setup_admin(&app).await;

    // Configure Quiet Hours 23..07 (midnight wrap)
    state
        .settings
        .update_user_settings(&uid, json!({ "quietHoursStart": 23, "quietHoursEnd": 7 }))
        .await
        .unwrap();

    let t_now = DateTime::parse_from_rfc3339("2026-12-05T12:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let t_past = "2026-12-05T10:00:00.000Z";
    let t_future = "2026-12-06T10:00:00.000Z";

    let uid_c = uid.clone();
    state
        .db
        .call(move |conn| {
            // 1. Due & overdue todo action
            conn.execute(
                "INSERT INTO action_items (id, user_id, source_type, source_id, kind, title, priority, status, deadline_at, created_at, updated_at)
                 VALUES ('a-due', ?1, 'chat', 'c1', 'inbound', 'Overdue Task', 'high', 'todo', ?2, ?2, ?2)",
                params![uid_c, t_past],
            )?;
            conn.execute(
                "INSERT INTO sla_reminders (id, user_id, action_item_id, remind_at, escalated, created_at)
                 VALUES ('r-due', ?1, 'a-due', ?2, 0, ?2)",
                params![uid_c, t_past],
            )?;

            // 2. Done action with unfired reminder -> must be marked fired silently (no notification)
            conn.execute(
                "INSERT INTO action_items (id, user_id, source_type, source_id, kind, title, priority, status, created_at, updated_at)
                 VALUES ('a-done', ?1, 'chat', 'c1', 'inbound', 'Done Task', 'medium', 'done', ?2, ?2)",
                params![uid_c, t_past],
            )?;
            conn.execute(
                "INSERT INTO sla_reminders (id, user_id, action_item_id, remind_at, escalated, created_at)
                 VALUES ('r-done', ?1, 'a-done', ?2, 0, ?2)",
                params![uid_c, t_past],
            )?;

            // 3. Snoozed action until future -> must defer
            conn.execute(
                "INSERT INTO action_items (id, user_id, source_type, source_id, kind, title, priority, status, snooze_until, created_at, updated_at)
                 VALUES ('a-snz', ?1, 'chat', 'c1', 'inbound', 'Snoozed Task', 'low', 'snoozed', ?2, ?3, ?3)",
                params![uid_c, t_future, t_past],
            )?;
            conn.execute(
                "INSERT INTO sla_reminders (id, user_id, action_item_id, remind_at, escalated, created_at)
                 VALUES ('r-snz', ?1, 'a-snz', ?2, 0, ?2)",
                params![uid_c, t_past],
            )?;
            Ok(())
        })
        .await
        .unwrap();

    let notifier = MockSlaNotifier::default();
    let sla = SlaService::with_notifier(
        state.db.clone(),
        state.settings.clone(),
        Arc::new(notifier.clone()),
    );

    // Tick at hour 23 (inside Quiet Hours 23..7): r-due and r-snz deferred, r-done silently closed
    let rep_quiet = sla.evaluate_due_reminders(Some(t_now), Some(23)).await.unwrap();
    assert_eq!(rep_quiet.skipped_done, 1);
    assert_eq!(rep_quiet.deferred_snoozed, 1);
    assert_eq!(rep_quiet.deferred_quiet_hours, 1);
    assert_eq!(rep_quiet.fired, 0);
    assert!(notifier.alerts.lock().unwrap().is_empty());

    // Tick at hour 2 (still inside Quiet Hours wrap 23..7): still deferred
    let rep_wrap = sla.evaluate_due_reminders(Some(t_now), Some(2)).await.unwrap();
    assert_eq!(rep_wrap.deferred_quiet_hours, 1);
    assert_eq!(rep_wrap.fired, 0);

    // Tick at hour 8 (outside Quiet Hours): r-due fires with escalated=true
    let rep_open = sla.evaluate_due_reminders(Some(t_now), Some(8)).await.unwrap();
    assert_eq!(rep_open.fired, 1);
    assert_eq!(rep_open.deferred_snoozed, 1);
    {
        let alerts = notifier.alerts.lock().unwrap();
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].reminder_id, "r-due");
        assert!(alerts[0].escalated);
        assert!(alerts[0].is_overdue);
    }

    // Immediate second tick: atomic claim prevents double-fire!
    let rep_again = sla.evaluate_due_reminders(Some(t_now), Some(8)).await.unwrap();
    assert_eq!(rep_again.fired, 0);
    assert_eq!(notifier.alerts.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn sla_supervisor_fires_due_reminders_promptly_with_utc_quiet_hours() {
    use chrono::Timelike;
    let dir = tempfile::tempdir().unwrap();
    let state = AppState::initialize(dir.path(), None).unwrap();
    let app = build_app_router(state.clone());
    let (_tok, uid) = setup_admin(&app).await;

    // Disable quiet hours so reminder fires immediately regardless of current UTC hour
    state
        .settings
        .update_user_settings(&uid, json!({ "quietHoursStart": 0, "quietHoursEnd": 0 }))
        .await
        .unwrap();

    let past = (Utc::now() - ChronoDuration::minutes(5))
        .to_rfc3339_opts(SecondsFormat::Millis, true);
    let uid_c = uid.clone();
    let past_c = past.clone();
    state
        .db
        .call(move |conn| {
            conn.execute(
                "INSERT INTO action_items (id, user_id, source_type, source_id, kind, title, priority, status, deadline_at, created_at, updated_at)
                 VALUES ('a-fast', ?1, 'chat', 'c-fast', 'inbound', 'Prompt SLA Task', 'high', 'todo', ?2, ?2, ?2)",
                params![uid_c, past_c],
            )?;
            conn.execute(
                "INSERT INTO sla_reminders (id, user_id, action_item_id, remind_at, escalated, created_at)
                 VALUES ('r-fast', ?1, 'a-fast', ?2, 0, ?2)",
                params![uid_c, past_c],
            )?;
            Ok(())
        })
        .await
        .unwrap();

    let notifier = MockSlaNotifier::default();
    let sla = SlaService::with_notifier(
        state.db.clone(),
        state.settings.clone(),
        Arc::new(notifier.clone()),
    );
    let token = tokio_util::sync::CancellationToken::new();
    sla.spawn_supervisor(token.clone());

    // Should fire in well under 2 seconds (without 30s initial sleep!)
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        if !notifier.alerts.lock().unwrap().is_empty() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "SLA supervisor did not fire due reminder within 2 seconds"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    // Verify notify_wake triggers immediate evaluation for newly added reminder (UTC quiet hours check)
    let utc_hour = Utc::now().hour() as u8;
    let next_hour = (utc_hour + 1) % 24;
    // Set quiet hours to [utc_hour, next_hour) in UTC (timezoneOffsetMinutes = 0) -> must suppress
    state
        .settings
        .update_user_settings(
            &uid,
            json!({
                "timezoneOffsetMinutes": 0,
                "quietHoursStart": utc_hour,
                "quietHoursEnd": next_hour
            }),
        )
        .await
        .unwrap();
    let uid_c2 = uid.clone();
    state
        .db
        .call(move |conn| {
            conn.execute(
                "INSERT INTO sla_reminders (id, user_id, action_item_id, remind_at, escalated, created_at)
                 VALUES ('r-utc-qh', ?1, 'a-fast', ?2, 0, ?2)",
                params![uid_c2, past],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    sla.notify_wake();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert_eq!(
        notifier.alerts.lock().unwrap().len(),
        1,
        "SLA must remain suppressed during active UTC quiet hours"
    );

    // Disable quiet hours and wake -> fires promptly
    state
        .settings
        .update_user_settings(&uid, json!({ "quietHoursStart": 0, "quietHoursEnd": 0 }))
        .await
        .unwrap();
    sla.notify_wake();
    let deadline2 = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        if notifier.alerts.lock().unwrap().len() >= 2 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline2,
            "SLA supervisor did not fire after quiet hours cleared + notify_wake"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    token.cancel();
}

#[tokio::test]
async fn mark_done_preserves_deadline_and_filters_completed_daily_plan_blocks() {
    use axiom_shared::{ActionStatus, UpdateActionRequest};

    let dir = tempfile::tempdir().unwrap();
    let state = AppState::initialize(dir.path(), None).unwrap();
    let app = build_app_router(state.clone());
    let (tok, uid) = setup_admin(&app).await;

    // Pin timezone to UTC so plan_date matches Utc::now().format("%Y-%m-%d")
    state
        .settings
        .update_user_settings(&uid, json!({ "timezoneOffsetMinutes": 0 }))
        .await
        .unwrap();

    let today_ymd = Utc::now().format("%Y-%m-%d").to_string();
    let now = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
    let dl = (Utc::now() + ChronoDuration::hours(6)).to_rfc3339_opts(SecondsFormat::Millis, true);

    let uid_c = uid.clone();
    let today_c = today_ymd.clone();
    let now_c = now.clone();
    let dl_c = dl.clone();
    state
        .db
        .call(move |conn| {
            conn.execute(
                "INSERT INTO action_items (id, user_id, source_type, source_id, kind, title, priority, status, deadline_at, created_at, updated_at)
                 VALUES ('a-done-1', ?1, 'manual', 'a-done-1', 'inbound', 'Finish budget check', 'high', 'todo', ?2, ?3, ?3)",
                params![uid_c, dl_c, now_c],
            )?;
            conn.execute(
                "INSERT INTO action_items (id, user_id, source_type, source_id, kind, title, priority, status, deadline_at, created_at, updated_at)
                 VALUES ('a-open-2', ?1, 'manual', 'a-open-2', 'inbound', 'Prepare slide deck', 'medium', 'todo', ?2, ?3, ?3)",
                params![uid_c, dl_c, now_c],
            )?;
            let blocks = json!([
                {
                    "timeLabel": "09:00",
                    "title": "Finish budget check",
                    "rationale": "Due soon",
                    "priority": "high",
                    "actionId": "a-done-1"
                },
                {
                    "timeLabel": "11:00",
                    "title": "Prepare slide deck",
                    "rationale": "Follow up",
                    "priority": "medium",
                    "actionId": "a-open-2"
                },
                {
                    "timeLabel": "14:00",
                    "title": "Deep focus block",
                    "rationale": "No specific action",
                    "priority": "low"
                }
            ]);
            conn.execute(
                "INSERT INTO daily_plans (user_id, plan_date, executive_summary, blocks_json, sent_via_channels, generated_at)
                 VALUES (?1, ?2, 'Test plan', ?3, 0, ?4)",
                params![uid_c, today_c, blocks.to_string(), now_c],
            )?;
            Ok(())
        })
        .await
        .unwrap();

    // Mark a-done-1 done using the exact UpdateActionRequest struct the UI serializes
    let patch_body = serde_json::to_value(UpdateActionRequest {
        status: Some(ActionStatus::Done),
        ..Default::default()
    })
    .unwrap();
    let resp = app
        .clone()
        .oneshot(auth_req(
            "PATCH",
            "/api/actions/a-done-1",
            &tok,
            Some(patch_body),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let patched: Value = serde_json::from_slice(
        &axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(patched["status"], "done");
    assert_eq!(
        patched["deadlineAt"].as_str(),
        Some(dl.as_str()),
        "marking an action done must NOT wipe its deadlineAt: {patched}"
    );

    // GET /api/my-day must drop the completed a-done-1 block from cached dailyPlan.topFocus
    let resp = app
        .clone()
        .oneshot(auth_req("GET", "/api/my-day", &tok, None))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let my_day: Value = serde_json::from_slice(
        &axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let blocks = my_day["dailyPlan"]["topFocus"].as_array().unwrap();
    let block_titles: Vec<&str> = blocks
        .iter()
        .filter_map(|b| b["title"].as_str())
        .collect();
    assert_eq!(
        block_titles,
        vec!["Prepare slide deck", "Deep focus block"],
        "completed action block should be filtered out of cached dailyPlan.topFocus: {blocks:?}"
    );
}
