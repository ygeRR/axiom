use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axum::routing::get;
use axum::Router;
use axiom_server::middleware::auth::SignedMediaAuth;
use axiom_server::routes::build_app_router;
use axiom_server::services::crypto::CryptoService;
use axiom_server::state::AppState;
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use futures_util::future::join_all;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Barrier;
use tower::ServiceExt;

#[test]
fn crypto_master_key_aes_gcm_argon2_and_signed_media() {
    let dir = tempfile::tempdir().expect("tempdir");
    let c1 = CryptoService::new(dir.path()).expect("init CryptoService");

    let key_file = dir.path().join(".master.key");
    assert!(key_file.exists(), ".master.key must be auto-created");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&key_file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, ".master.key must have 0600 permissions");
    }

    let secret = "Türkçe şifre & API key: ğĞüÜşŞıİöÖçÇ 🚀";
    let enc1 = c1.encrypt(secret).expect("encrypt 1");
    let enc2 = c1.encrypt(secret).expect("encrypt 2");
    assert_ne!(enc1, enc2, "Distinct random 12-byte IVs must yield distinct ciphertexts");

    let parts: Vec<&str> = enc1.split(':').collect();
    assert_eq!(parts.len(), 3);
    assert_eq!(B64.decode(parts[0]).unwrap().len(), 12);
    assert_eq!(B64.decode(parts[1]).unwrap().len(), 16);

    // Reload CryptoService from disk and verify roundtrip
    let c2 = CryptoService::new(dir.path()).expect("reload CryptoService");
    assert_eq!(c2.decrypt(&enc1).unwrap(), secret);
    assert_eq!(c2.decrypt(&enc2).unwrap(), secret);

    // Tampering checks
    let mut bad_ct = parts[2].as_bytes().to_vec();
    bad_ct[0] = if bad_ct[0] == b'A' { b'B' } else { b'A' };
    let tampered = format!("{}:{}:{}", parts[0], parts[1], String::from_utf8(bad_ct).unwrap());
    assert!(c2.decrypt(&tampered).is_err());

    let iv_16 = B64.encode([7u8; 16]);
    assert!(c2.decrypt(&format!("{iv_16}:{}:{}", parts[1], parts[2])).is_err());

    let other_dir = tempfile::tempdir().unwrap();
    let other_crypto = CryptoService::new(other_dir.path()).unwrap();
    assert!(other_crypto.decrypt(&enc1).is_err());

    // Argon2id checks
    let phc = CryptoService::hash_password("SüperGizli!2026").unwrap();
    assert!(phc.starts_with("$argon2id$"));
    assert!(CryptoService::verify_password("SüperGizli!2026", &phc));
    assert!(!CryptoService::verify_password("wrong-pass", &phc));

    // Signed media checks
    let sha = "a".repeat(64);
    let future_exp = chrono::Utc::now().timestamp() + 120;
    let sig = c1.sign_media_token(&sha, future_exp);
    assert!(c1.verify_media_token(&sha, future_exp, &sig));
    assert!(!c1.verify_media_token(&"b".repeat(64), future_exp, &sig));
    assert!(!c1.verify_media_token(&sha, chrono::Utc::now().timestamp() - 10, &sig));
    assert!(!c1.verify_media_token(&sha, future_exp, &"0".repeat(64)));
}

#[test]
fn crypto_encryption_key_env_override_supports_hex_and_base64() {
    let dir_hex = tempfile::tempdir().unwrap();
    let hex_key = "0123456789abcdef".repeat(4); // 64 hex chars = 32 bytes
    let c_hex_1 = CryptoService::new_with_override(dir_hex.path(), Some(&hex_key)).unwrap();
    let c_hex_2 = CryptoService::new_with_override(dir_hex.path(), Some(&hex_key)).unwrap();
    let ct_hex = c_hex_1.encrypt("env-hex-secret").unwrap();
    assert_eq!(c_hex_2.decrypt(&ct_hex).unwrap(), "env-hex-secret");
    assert!(!dir_hex.path().join(".master.key").exists());

    let dir_b64 = tempfile::tempdir().unwrap();
    let b64_key = B64.encode([42u8; 32]); // 44 base64 chars = 32 bytes
    let c_b64_1 = CryptoService::new_with_override(dir_b64.path(), Some(&b64_key)).unwrap();
    let ct_b64 = c_b64_1.encrypt("env-b64-secret").unwrap();
    assert_eq!(c_b64_1.decrypt(&ct_b64).unwrap(), "env-b64-secret");
    assert!(c_b64_1.decrypt(&ct_hex).is_err());
}

#[tokio::test]
async fn atomic_setup_race_allows_only_one_admin_and_returns_409_to_others() {
    let dir = tempfile::tempdir().unwrap();
    let state = AppState::initialize(dir.path(), None).unwrap();
    let app = build_app_router(state.clone());

    let status_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/auth/setup-status")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(status_resp.status(), StatusCode::OK);
    let status_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(status_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(status_json["needsSetup"], true);
    assert_eq!(status_json["userCount"], 0);

    let barrier = Arc::new(Barrier::new(10));
    let mut futs = Vec::new();
    for i in 0..10 {
        let app_c = app.clone();
        let b_c = barrier.clone();
        futs.push(async move {
            b_c.wait().await;
            let resp = app_c
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/api/auth/setup")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(
                            serde_json::to_vec(&json!({
                                "username": format!("admin_{i}"),
                                "displayName": "Admin",
                                "password": "strong-password-123"
                            }))
                            .unwrap(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            resp.status()
        });
    }

    let statuses = join_all(futs).await;
    let ok_count = statuses.iter().filter(|&&s| s == StatusCode::OK).count();
    let conflict_count = statuses.iter().filter(|&&s| s == StatusCode::CONFLICT).count();
    assert_eq!(ok_count, 1, "Exactly one concurrent setup request must succeed");
    assert_eq!(conflict_count, 9, "All 9 losing setup requests must receive 409 Conflict");

    let user_count: i64 = state
        .db
        .call(|conn| Ok(conn.query_row("SELECT COUNT(*) FROM users", [], |r| r.get(0))?))
        .await
        .unwrap();
    assert_eq!(user_count, 1);

    let status_after = app
        .oneshot(
            Request::builder()
                .uri("/api/auth/setup-status")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let after_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(status_after.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(after_json["needsSetup"], false);
    assert_eq!(after_json["userCount"], 1);
}

#[tokio::test]
async fn multi_device_sessions_refresh_rotation_and_revocation() {
    let dir = tempfile::tempdir().unwrap();
    let state = AppState::initialize(dir.path(), None).unwrap();
    let app = build_app_router(state.clone());

    let setup_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/setup")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "username": "admin",
                        "password": "admin-password-99"
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(setup_resp.status(), StatusCode::OK);

    // Login Device A
    let login_a = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/login")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::USER_AGENT, "DeviceA")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "username": "admin",
                        "password": "admin-password-99"
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(login_a.status(), StatusCode::OK);
    let json_a: Value = serde_json::from_slice(
        &axum::body::to_bytes(login_a.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let tok_a = json_a["accessToken"].as_str().unwrap().to_string();
    let ref_a = json_a["refreshToken"].as_str().unwrap().to_string();

    // Login Device B
    let login_b = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/login")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::USER_AGENT, "DeviceB")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "username": "admin",
                        "password": "admin-password-99"
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(login_b.status(), StatusCode::OK);
    let json_b: Value = serde_json::from_slice(
        &axum::body::to_bytes(login_b.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let tok_b = json_b["accessToken"].as_str().unwrap().to_string();
    let ref_b = json_b["refreshToken"].as_str().unwrap().to_string();

    // Sessions list from Device A
    let sess_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/auth/sessions")
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sess_resp.status(), StatusCode::OK);
    let sessions: Vec<Value> = serde_json::from_slice(
        &axum::body::to_bytes(sess_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(sessions.len(), 3); // setup + DeviceA + DeviceB
    let id_b = sessions
        .iter()
        .find(|s| s["userAgent"] == "DeviceB")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(sessions
        .iter()
        .find(|s| s["userAgent"] == "DeviceA")
        .unwrap()["isCurrent"]
        .as_bool()
        .unwrap());

    // Refresh Device A rotates refreshToken
    let ref_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/refresh")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({ "refreshToken": ref_a })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ref_resp.status(), StatusCode::OK);
    let ref_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(ref_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let new_tok_a = ref_json["accessToken"].as_str().unwrap().to_string();
    let new_ref_a = ref_json["refreshToken"].as_str().unwrap().to_string();
    assert_ne!(new_ref_a, ref_a);

    // Replaying old refreshToken fails 401
    let replay = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/refresh")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({ "refreshToken": ref_a })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(replay.status(), StatusCode::UNAUTHORIZED);

    // Device A revokes Device B
    let del_b = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!("/api/auth/sessions/{id_b}"))
                .header(header::AUTHORIZATION, format!("Bearer {new_tok_a}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(del_b.status(), StatusCode::OK);

    // Device B JWT and refreshToken are now rejected
    let b_me = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/auth/me")
                .header(header::AUTHORIZATION, format!("Bearer {tok_b}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(b_me.status(), StatusCode::UNAUTHORIZED);

    let b_ref = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/refresh")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({ "refreshToken": ref_b })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(b_ref.status(), StatusCode::UNAUTHORIZED);

    // Force Device A's session expires_at into the past and verify /refresh cleans it up and returns 401
    let new_ref_hash = CryptoService::hash_token(&new_ref_a);
    let h_c = new_ref_hash.clone();
    state
        .db
        .call(move |conn| {
            conn.execute(
                "UPDATE user_sessions SET expires_at = '2020-01-01T00:00:00.000Z' WHERE refresh_token_hash = ?1",
                rusqlite::params![h_c],
            )?;
            Ok(())
        })
        .await
        .unwrap();

    let expired_ref = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/refresh")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({ "refreshToken": new_ref_a })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(expired_ref.status(), StatusCode::UNAUTHORIZED);

    let remaining_expired: i64 = state
        .db
        .call(move |conn| {
            Ok(conn.query_row(
                "SELECT COUNT(*) FROM user_sessions WHERE refresh_token_hash = ?1",
                rusqlite::params![new_ref_hash],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(remaining_expired, 0);

    // Logout revokes current session and clears cookie
    let login_c = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/login")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "username": "admin",
                        "password": "admin-password-99"
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let json_c: Value = serde_json::from_slice(
        &axum::body::to_bytes(login_c.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let tok_c = json_c["accessToken"].as_str().unwrap().to_string();

    let logout_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/logout")
                .header(header::AUTHORIZATION, format!("Bearer {tok_c}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(logout_resp.status(), StatusCode::OK);

    let after_logout_me = app
        .oneshot(
            Request::builder()
                .uri("/api/auth/me")
                .header(header::AUTHORIZATION, format!("Bearer {tok_c}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(after_logout_me.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn extractors_auth_user_admin_only_stream_ticket_and_signed_media() {
    let dir = tempfile::tempdir().unwrap();
    let state = AppState::initialize(dir.path(), None).unwrap();
    let app = build_app_router(state.clone());

    // Setup admin
    let setup_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/setup")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "username": "rootadmin",
                        "password": "admin-password-99"
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let setup_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(setup_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let admin_tok = setup_json["accessToken"].as_str().unwrap().to_string();
    let admin_id = setup_json["user"]["id"].as_str().unwrap().to_string();

    // Create member user
    let create_member = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/users")
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "username": "member1",
                        "role": "member",
                        "password": "member-password-99"
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(create_member.status(), StatusCode::CREATED);

    let login_member = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/login")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "username": "member1",
                        "password": "member-password-99"
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let member_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(login_member.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let member_tok = member_json["accessToken"].as_str().unwrap().to_string();
    let member_id = member_json["user"]["id"].as_str().unwrap().to_string();

    // AuthUser accepts Cookie and Bearer, rejects ?token=
    let cookie_me = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/auth/me")
                .header(header::COOKIE, format!("axiom_auth_token={member_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cookie_me.status(), StatusCode::OK);

    let query_tok_me = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/auth/me?token={member_tok}"))
                .header(header::AUTHORIZATION, format!("Bearer {member_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(query_tok_me.status(), StatusCode::UNAUTHORIZED);

    // AdminOnly blocks member with 403
    let member_users = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/users")
                .header(header::AUTHORIZATION, format!("Bearer {member_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(member_users.status(), StatusCode::FORBIDDEN);

    // StreamTicketAuth expiry test
    let (short_ticket, _) = state.stream_tickets.issue_with_ttl(
        admin_id.clone(),
        "nonexistent".to_string(),
        Duration::from_millis(1),
    );
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert!(state.stream_tickets.consume(&short_ticket).is_none());

    // SignedMediaAuth extractor test
    let media_router = Router::new()
        .route(
            "/media",
            get(|auth: SignedMediaAuth| async move { auth.sha256 }),
        )
        .with_state(state.clone());

    let sha = "f".repeat(64);
    let exp = chrono::Utc::now().timestamp() + 60;
    let sig = state.crypto.sign_media_token(&sha, exp);

    let ok_media = media_router
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/media?sha256={sha}&exp={exp}&sig={sig}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_media.status(), StatusCode::OK);

    let missing_media = media_router
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/media?sha256={sha}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(missing_media.status(), StatusCode::BAD_REQUEST);

    let bad_sig_media = media_router
        .oneshot(
            Request::builder()
                .uri(format!("/media?sha256={sha}&exp={exp}&sig={}", "0".repeat(64)))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_sig_media.status(), StatusCode::FORBIDDEN);

    // Delete member and verify live rejection
    let del_member = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!("/api/users/{member_id}"))
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(del_member.status(), StatusCode::OK);

    let deleted_me = app
        .oneshot(
            Request::builder()
                .uri("/api/auth/me")
                .header(header::AUTHORIZATION, format!("Bearer {member_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(deleted_me.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn users_crud_and_settings_isolation_and_prompt_validation() {
    let dir = tempfile::tempdir().unwrap();
    let state = AppState::initialize(dir.path(), None).unwrap();
    let app = build_app_router(state.clone());

    let setup_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/setup")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "username": "admin",
                        "password": "admin-password-99"
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let setup_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(setup_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let admin_tok = setup_json["accessToken"].as_str().unwrap().to_string();
    let admin_id = setup_json["user"]["id"].as_str().unwrap().to_string();

    // Cannot demote or delete last admin
    let demote_last = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(format!("/api/users/{admin_id}"))
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({ "role": "member" })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(demote_last.status(), StatusCode::BAD_REQUEST);

    let del_self = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!("/api/users/{admin_id}"))
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(del_self.status(), StatusCode::BAD_REQUEST);

    // Create second user & test duplicate conflict
    let create_u2 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/users")
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "username": "viewer1",
                        "role": "viewer",
                        "password": "viewer-password-99"
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(create_u2.status(), StatusCode::CREATED);

    let dup_u2 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/users")
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "username": "viewer1",
                        "role": "viewer",
                        "password": "viewer-password-99"
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(dup_u2.status(), StatusCode::CONFLICT);

    // Login viewer1
    let login_v = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/login")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "username": "viewer1",
                        "password": "viewer-password-99"
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let v_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(login_v.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let v_tok = v_json["accessToken"].as_str().unwrap().to_string();

    // Settings isolation + prompt validation
    let bad_empty_prompt = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/settings")
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({ "prompt:draft": "   " })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_empty_prompt.status(), StatusCode::BAD_REQUEST);

    let bad_analysis_prompt = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/settings")
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "prompt:analysis": "Summarize this email without required tokens"
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_analysis_prompt.status(), StatusCode::BAD_REQUEST);

    let ok_settings = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/settings")
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "theme": "colorful",
                        "undoSendSeconds": 12,
                        "prompt:analysis": "Return JSON with classification and priority."
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_settings.status(), StatusCode::OK);
    let saved_admin: Value = serde_json::from_slice(
        &axum::body::to_bytes(ok_settings.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(saved_admin["theme"], "colorful");
    assert_eq!(saved_admin["undoSendSeconds"], 12);

    // Verify SETTINGS_UPDATED audit record captures changed keys and safe values (never empty `{}`)
    let audit_rows = state
        .audit
        .query_logs(axiom_shared::AuditLogsQuery {
            action: Some("SETTINGS_UPDATED".to_string()),
            entity_type: None,
            limit: Some(10),
            offset: None,
        })
        .await
        .unwrap();
    assert_eq!(audit_rows.logs.len(), 1);
    let details = &audit_rows.logs[0].details;
    assert_eq!(
        details["keys"],
        json!(["prompt:analysis", "theme", "undoSendSeconds"])
    );
    assert_eq!(
        details["changes"]["theme"],
        json!({ "from": "dark", "to": "colorful" })
    );
    assert_eq!(
        details["changes"]["undoSendSeconds"],
        json!({ "from": 5, "to": 12 })
    );
    assert_eq!(
        details["changes"]["prompt:analysis"],
        json!({ "oldLen": Value::Null, "newLen": "Return JSON with classification and priority.".chars().count() })
    );
    assert!(!details.to_string().contains("Return JSON with classification"));

    // Re-saving identical values must NOT emit an empty SETTINGS_UPDATED audit row
    let noop_settings = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/settings")
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "theme": "colorful",
                        "undoSendSeconds": 12,
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(noop_settings.status(), StatusCode::OK);
    let audit_rows_after = state
        .audit
        .query_logs(axiom_shared::AuditLogsQuery {
            action: Some("SETTINGS_UPDATED".to_string()),
            entity_type: None,
            limit: Some(10),
            offset: None,
        })
        .await
        .unwrap();
    assert_eq!(audit_rows_after.logs.len(), 1);

    // Viewer1 settings remain unaffected (defaults)
    let v_settings = app
        .oneshot(
            Request::builder()
                .uri("/api/settings")
                .header(header::AUTHORIZATION, format!("Bearer {v_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(v_settings.status(), StatusCode::OK);
    let v_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(v_settings.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(v_val["theme"], "dark");
    assert_eq!(v_val["undoSendSeconds"], 5);
    assert!(v_val.get("prompt:analysis").is_none());
}

#[tokio::test]
async fn multi_origin_cookies_work_across_localhost_lan_http_and_cloudflare_tunnel_https() {
    struct NodeEnvGuard(Option<String>);
    impl Drop for NodeEnvGuard {
        fn drop(&mut self) {
            match &self.0 {
                Some(v) => std::env::set_var("NODE_ENV", v),
                None => std::env::remove_var("NODE_ENV"),
            }
        }
    }
    let _env_guard = NodeEnvGuard(std::env::var("NODE_ENV").ok());
    std::env::set_var("NODE_ENV", "production");

    let dir = tempfile::tempdir().unwrap();
    let state = AppState::initialize(dir.path(), None).unwrap();
    let app = build_app_router(state.clone());

    let setup_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/setup")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "username": "admin.user",
                        "password": "AdminPassword123!"
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(setup_resp.status(), StatusCode::OK);

    let collect_set_cookies = |headers: &axum::http::HeaderMap| -> Vec<String> {
        headers
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok().map(str::to_string))
            .collect()
    };

    // 1. Plain HTTP LAN access (e.g. http://192.168.1.50:3300) even with NODE_ENV=production:
    //    cookies MUST NOT set `Secure`, while preserving `HttpOnly` and `SameSite=Lax`.
    let lan_login = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/login")
                .header(header::HOST, "192.168.1.50:3300")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "username": "admin.user",
                        "password": "AdminPassword123!"
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(lan_login.status(), StatusCode::OK);
    let lan_cookies = collect_set_cookies(lan_login.headers());
    assert_eq!(lan_cookies.len(), 2, "Expected access + refresh cookies: {lan_cookies:?}");
    for c in &lan_cookies {
        let lower = c.to_ascii_lowercase();
        assert!(
            !lower.contains("secure"),
            "Plain HTTP LAN cookie must NOT have Secure attribute, got: {c}"
        );
        assert!(lower.contains("httponly"), "Cookie must be HttpOnly: {c}");
        assert!(lower.contains("samesite=lax"), "Cookie must be SameSite=Lax: {c}");
    }

    // 2. Cloudflare Tunnel HTTPS access (`Cf-Visitor: {"scheme":"https"}` + `CF-Connecting-IP`)
    let cf_login = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/login")
                .header(header::HOST, "axiom.example.com")
                .header("cf-visitor", r#"{"scheme":"https"}"#)
                .header("cf-connecting-ip", "203.0.113.42")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "username": "admin.user",
                        "password": "AdminPassword123!"
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cf_login.status(), StatusCode::OK);
    let cf_cookies = collect_set_cookies(cf_login.headers());
    assert_eq!(cf_cookies.len(), 2);
    for c in &cf_cookies {
        let lower = c.to_ascii_lowercase();
        assert!(
            lower.contains("secure"),
            "Cloudflare Tunnel HTTPS cookie MUST have Secure attribute, got: {c}"
        );
        assert!(lower.contains("httponly"), "Cookie must be HttpOnly: {c}");
        assert!(lower.contains("samesite=lax"), "Cookie must be SameSite=Lax: {c}");
    }
    let cf_body: Value = serde_json::from_slice(
        &axum::body::to_bytes(cf_login.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let cf_tok = cf_body["accessToken"].as_str().unwrap().to_string();

    let sessions_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/auth/sessions")
                .header(header::AUTHORIZATION, format!("Bearer {cf_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sessions_resp.status(), StatusCode::OK);
    let sessions_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(sessions_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(
        sessions_val
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["ipAddr"].as_str() == Some("203.0.113.42")),
        "Sessions should record CF-Connecting-IP 203.0.113.42, got: {sessions_val}"
    );

    // 3. Multi-hop `X-Forwarded-Proto: https, http` AND RFC 7239 `Forwarded: for=198.51.100.7;proto=https`
    for (hdr_name, hdr_val) in [
        ("x-forwarded-proto", "https, http"),
        ("forwarded", "for=198.51.100.7;proto=https, for=127.0.0.1;proto=http"),
    ] {
        let proxy_login = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/auth/login")
                    .header(hdr_name, hdr_val)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&json!({
                            "username": "admin.user",
                            "password": "AdminPassword123!"
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(proxy_login.status(), StatusCode::OK);
        for c in collect_set_cookies(proxy_login.headers()) {
            assert!(
                c.to_ascii_lowercase().contains("secure"),
                "Header {hdr_name}: {hdr_val} must yield Secure cookie, got: {c}"
            );
        }
    }

    // Also verify explicit plain-HTTP proxy headers (`X-Forwarded-Proto: http`, `Cf-Visitor: {"scheme":"http"}`) do NOT set Secure
    for (hdr_name, hdr_val) in [
        ("x-forwarded-proto", "http"),
        ("cf-visitor", r#"{ "scheme" : "HTTP" }"#),
        ("forwarded", "for=198.51.100.7;proto=http"),
    ] {
        let mut h = axum::http::HeaderMap::new();
        h.insert(hdr_name, hdr_val.parse().unwrap());
        assert!(
            !axiom_server::routes::auth::is_https_request(&h),
            "{hdr_name}: {hdr_val} must NOT be treated as HTTPS"
        );
    }

    // 4. Logout over Cloudflare Tunnel HTTPS emits matching `Secure`, `SameSite=Lax`, and `Max-Age=0`
    let logout_resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/logout")
                .header("cf-visitor", r#"{"scheme":"https"}"#)
                .header(header::AUTHORIZATION, format!("Bearer {cf_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(logout_resp.status(), StatusCode::OK);
    let logout_cookies = collect_set_cookies(logout_resp.headers());
    assert_eq!(
        logout_cookies.len(),
        2,
        "Logout must emit removal Set-Cookie headers for both access and refresh cookies: {logout_cookies:?}"
    );
    for c in &logout_cookies {
        let lower = c.to_ascii_lowercase();
        assert!(lower.contains("secure"), "HTTPS logout cookie must include Secure: {c}");
        assert!(lower.contains("samesite=lax"), "Logout cookie must include SameSite=Lax: {c}");
        assert!(lower.contains("max-age=0"), "Logout cookie must include Max-Age=0: {c}");
    }
}
