use axum::body::Body;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use axiom_server::db::now_iso;
use axiom_server::routes::build_app_router;
use axiom_server::services::updater::{UpdaterConfig, UpdaterService};
use axiom_server::state::AppState;
use axiom_shared::{ApplyUpdateResponse, UpdateStatusDto};
use rusqlite::params;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, RwLock};
use tower::ServiceExt;

fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    hex::encode(h.finalize())
}

fn platform_asset_filename(version_slug: &str) -> String {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => format!("axiom-{version_slug}-linux-x86_64"),
        ("linux", "aarch64") => format!("axiom-{version_slug}-linux-aarch64"),
        ("windows", "x86_64") => format!("axiom-{version_slug}-windows-x86_64.exe"),
        ("windows", "aarch64") => format!("axiom-{version_slug}-windows-aarch64.exe"),
        ("macos", "aarch64") => format!("axiom-{version_slug}-macos-aarch64"),
        ("macos", "x86_64") => format!("axiom-{version_slug}-macos-x86_64"),
        (os, arch) => panic!("Unsupported test host platform: {os}-{arch}"),
    }
}

fn synthetic_valid_binary(payload_label: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    if cfg!(target_os = "windows") {
        out.extend_from_slice(b"MZ\x90\x00\x03\x00\x00\x00");
    } else if cfg!(target_os = "macos") {
        out.extend_from_slice(&[0xCF, 0xFA, 0xED, 0xFE, 0x07, 0x00, 0x00, 0x01]);
    } else {
        out.extend_from_slice(b"\x7fELF\x02\x01\x01\x00");
    }
    out.extend_from_slice(payload_label);
    while out.len() < 256 {
        out.push(0x90);
    }
    out
}

#[derive(Default, Clone)]
struct MockGithubData {
    releases_json: Value,
    tags_json: Value,
    contents_by_path_and_ref: HashMap<(String, String), Value>,
    raw_files: HashMap<String, Vec<u8>>,
}

#[derive(Clone)]
struct MockGithubState {
    inner: Arc<RwLock<MockGithubData>>,
}

#[derive(Debug, Default, Deserialize)]
struct RefQuery {
    #[serde(rename = "ref", default)]
    git_ref: String,
}

async fn mock_releases_handler(State(st): State<MockGithubState>) -> Response {
    let val = st.inner.read().unwrap().releases_json.clone();
    Json(val).into_response()
}

async fn mock_tags_handler(State(st): State<MockGithubState>) -> Response {
    let val = st.inner.read().unwrap().tags_json.clone();
    Json(val).into_response()
}

async fn mock_contents_root_handler(
    State(st): State<MockGithubState>,
    Query(q): Query<RefQuery>,
) -> Response {
    let key = ("releases".to_string(), q.git_ref);
    match st.inner.read().unwrap().contents_by_path_and_ref.get(&key) {
        Some(v) => Json(v.clone()).into_response(),
        None => (StatusCode::NOT_FOUND, Json(json!({ "message": "Not Found" }))).into_response(),
    }
}

async fn mock_contents_subdir_handler(
    AxumPath(dir): AxumPath<String>,
    State(st): State<MockGithubState>,
    Query(q): Query<RefQuery>,
) -> Response {
    let key = (format!("releases/{dir}"), q.git_ref);
    match st.inner.read().unwrap().contents_by_path_and_ref.get(&key) {
        Some(v) => Json(v.clone()).into_response(),
        None => (StatusCode::NOT_FOUND, Json(json!({ "message": "Not Found" }))).into_response(),
    }
}

async fn mock_raw_handler(
    AxumPath(rest): AxumPath<String>,
    State(st): State<MockGithubState>,
) -> Response {
    let key = rest.trim_start_matches('/').to_string();
    match st.inner.read().unwrap().raw_files.get(&key) {
        Some(bytes) => (StatusCode::OK, bytes.clone()).into_response(),
        None => (StatusCode::NOT_FOUND, "not found").into_response(),
    }
}

async fn spawn_mock_github_server() -> (String, Arc<RwLock<MockGithubData>>) {
    let inner = Arc::new(RwLock::new(MockGithubData {
        releases_json: json!([]),
        tags_json: json!([]),
        contents_by_path_and_ref: HashMap::new(),
        raw_files: HashMap::new(),
    }));
    let st = MockGithubState {
        inner: inner.clone(),
    };

    let router = Router::new()
        .route("/api/repos/ygeRR/axiom/releases", get(mock_releases_handler))
        .route("/api/repos/ygeRR/axiom/tags", get(mock_tags_handler))
        .route(
            "/api/repos/ygeRR/axiom/contents/releases",
            get(mock_contents_root_handler),
        )
        .route(
            "/api/repos/ygeRR/axiom/contents/releases/{dir}",
            get(mock_contents_subdir_handler),
        )
        .route("/raw/{*rest}", get(mock_raw_handler))
        .route("/downloads/{*rest}", get(mock_raw_handler))
        .with_state(st);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    (format!("http://127.0.0.1:{}", addr.port()), inner)
}

async fn setup_admin_http(app: &Router, username: &str, password: &str) -> (String, String) {
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/setup")
                .header("Content-Type", "application/json")
                .body(Body::from(
                    json!({
                        "username": username,
                        "displayName": username,
                        "password": password,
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

async fn login_http(app: &Router, username: &str, password: &str) -> String {
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/login")
                .header("Content-Type", "application/json")
                .body(Body::from(
                    json!({ "username": username, "password": password }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let val: Value = serde_json::from_slice(
        &axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    val["accessToken"].as_str().unwrap().to_string()
}

async fn send_json(
    app: &Router,
    method: &str,
    uri: &str,
    token: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut b = Request::builder()
        .method(method)
        .uri(uri)
        .header("Authorization", format!("Bearer {token}"));
    if body.is_some() {
        b = b.header("Content-Type", "application/json");
    }
    let req = b
        .body(
            body.map(|v| Body::from(v.to_string()))
                .unwrap_or_else(Body::empty),
        )
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let val = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, val)
}

#[tokio::test]
async fn t5_upd_01_non_admin_forbidden() {
    let (base_url, _mock_data) = spawn_mock_github_server().await;
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let exe_path = tmp.path().join("axiom-server");
    std::fs::write(&exe_path, synthetic_valid_binary(b"v0.1.0-old")).unwrap();

    let state = AppState::initialize(&data_dir, None)
        .unwrap()
        .with_updater(UpdaterService::with_config(UpdaterConfig::for_testing(
            &base_url, exe_path,
        )));
    let app = build_app_router(state);
    let (admin_token, _) = setup_admin_http(&app, "admin", "AdminPass123!").await;

    let (st_create, _) = send_json(
        &app,
        "POST",
        "/api/users",
        &admin_token,
        Some(json!({
            "username": "member1",
            "displayName": "Member One",
            "password": "MemberPass123!",
            "role": "member"
        })),
    )
    .await;
    assert_eq!(st_create, StatusCode::CREATED);

    let member_token = login_http(&app, "member1", "MemberPass123!").await;

    let (st_check, _) = send_json(&app, "GET", "/api/system/update", &member_token, None).await;
    assert_eq!(st_check, StatusCode::FORBIDDEN);

    let (st_apply, _) = send_json(
        &app,
        "POST",
        "/api/system/update/apply?skipRestart=true",
        &member_token,
        Some(json!({})),
    )
    .await;
    assert_eq!(st_apply, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn t5_upd_02_prefers_newer_git_tag_tree_over_stale_release_assets_and_preserves_data() {
    let (base_url, mock_data) = spawn_mock_github_server().await;
    let tmp = tempfile::tempdir().unwrap();
    let install_dir = tmp.path().join("install");
    let data_dir = install_dir.join("data");
    let langs_dir = install_dir.join("langs");
    std::fs::create_dir_all(&langs_dir).unwrap();

    let exe_path = install_dir.join(if cfg!(windows) {
        "axiom-server.exe"
    } else {
        "axiom-server"
    });
    let initial_bin = synthetic_valid_binary(b"initial-installed-build");
    std::fs::write(&exe_path, &initial_bin).unwrap();

    // Seed external langs/ including a custom community pack that MUST NOT be touched
    std::fs::write(
        langs_dir.join("en.json"),
        include_bytes!("../../../langs/en.json"),
    )
    .unwrap();
    std::fs::write(
        langs_dir.join("tr.json"),
        include_bytes!("../../../langs/tr.json"),
    )
    .unwrap();
    let custom_de_bytes = br#"{"_meta":{"code":"de","name":"German","nativeName":"Deutsch"},"strings":{"nav.inbox":"Posteingang"}}"#;
    std::fs::write(langs_dir.join("de.json"), custom_de_bytes).unwrap();

    let state = AppState::initialize(&data_dir, Some(&langs_dir))
        .unwrap()
        .with_updater(UpdaterService::with_config(UpdaterConfig::for_testing(
            &base_url,
            exe_path.clone(),
        )));
    let app = build_app_router(state.clone());
    let (admin_token, admin_id) = setup_admin_http(&app, "admin", "AdminPass123!").await;

    // Seed user data (project + attachment blob in data/storage + master key snapshot)
    let master_key_before = std::fs::read(data_dir.join(".master.key")).unwrap();
    let blob_dir = data_dir.join("storage").join("aa").join("bb");
    std::fs::create_dir_all(&blob_dir).unwrap();
    let blob_path = blob_dir.join("aabbccdd.bin");
    let blob_bytes = b"important-project-contract-pdf-bytes";
    std::fs::write(&blob_path, blob_bytes).unwrap();

    {
        let conn = state.db.connect().unwrap();
        let ts = now_iso();
        conn.execute(
            "INSERT INTO projects (id, user_id, name, description, living_brief, status, review_status, confidence, ai_rationale, color, created_by, last_activity_at, created_at, updated_at)
             VALUES ('proj-keep', ?1, 'Criterion Accelerator', 'Must survive binary self-update', '', 'active', 'approved', 1.0, '', '#6366f1', 'user', ?2, ?2, ?2)",
            params![admin_id, ts],
        )
        .unwrap();
    }

    // Configure mock GitHub:
    // - /releases has v0.1.0-alpha-bugfix with STALE binary (11 hours old)
    // - /tags has v0.1.0-alpha-bugfix pointing to fresh commit a93eeec with NEWER binary
    let asset_name = platform_asset_filename("v0.1.0-alpha");
    let stale_release_bin = synthetic_valid_binary(b"stale-11h-old-release-asset");
    let stale_sha = sha256_hex(&stale_release_bin);
    let fresh_tree_bin = synthetic_valid_binary(b"fresh-a93eeec-tag-commit-binary");
    let fresh_sha = sha256_hex(&fresh_tree_bin);

    let stale_sums = format!("{stale_sha}  {asset_name}\n");
    let fresh_sums = format!("{fresh_sha}  {asset_name}\n");
    let commit_sha = "a93eeec22b2e5900011122233344455566677788";

    {
        let mut m = mock_data.write().unwrap();
        m.releases_json = json!([
            {
                "tag_name": "v0.1.0-alpha-bugfix",
                "body": "Hotfix release notes from GitHub",
                "html_url": format!("{base_url}/ygeRR/axiom/releases/tag/v0.1.0-alpha-bugfix"),
                "published_at": "2026-12-29T23:29:39Z",
                "draft": false,
                "assets": [
                    {
                        "name": "SHA256SUMS.txt",
                        "size": stale_sums.len(),
                        "browser_download_url": format!("{base_url}/downloads/stale/SHA256SUMS.txt")
                    },
                    {
                        "name": asset_name,
                        "size": stale_release_bin.len(),
                        "browser_download_url": format!("{base_url}/downloads/stale/{asset_name}")
                    }
                ]
            }
        ]);
        m.tags_json = json!([
            {
                "name": "v0.1.0-alpha",
                "commit": { "sha": "0000000111111122222223333333444444455555" }
            },
            {
                "name": "v0.1.0-alpha-bugfix",
                "commit": { "sha": commit_sha }
            }
        ]);
        m.contents_by_path_and_ref.insert(
            ("releases".to_string(), commit_sha.to_string()),
            json!([{ "name": "v0.1.0-alpha", "type": "dir", "size": 0 }]),
        );
        m.contents_by_path_and_ref.insert(
            (
                "releases/v0.1.0-alpha".to_string(),
                commit_sha.to_string(),
            ),
            json!([
                { "name": "SHA256SUMS.txt", "type": "file", "size": fresh_sums.len() },
                { "name": asset_name, "type": "file", "size": fresh_tree_bin.len() }
            ]),
        );
        m.raw_files
            .insert("stale/SHA256SUMS.txt".to_string(), stale_sums.into_bytes());
        m.raw_files
            .insert(format!("stale/{asset_name}"), stale_release_bin);
        m.raw_files.insert(
            format!("ygeRR/axiom/{commit_sha}/releases/v0.1.0-alpha/SHA256SUMS.txt"),
            fresh_sums.into_bytes(),
        );
        m.raw_files.insert(
            format!("ygeRR/axiom/{commit_sha}/releases/v0.1.0-alpha/{asset_name}"),
            fresh_tree_bin.clone(),
        );
        m.raw_files.insert(
            format!("ygeRR/axiom/{commit_sha}/langs/en.json"),
            include_bytes!("../../../langs/en.json").to_vec(),
        );
        m.raw_files.insert(
            format!("ygeRR/axiom/{commit_sha}/langs/tr.json"),
            include_bytes!("../../../langs/tr.json").to_vec(),
        );
    }

    // 1. Check for updates -> must pick fresh Git tree SHA over stale GitHub Release SHA
    let (st_check, val_check) =
        send_json(&app, "GET", "/api/system/update?force=true", &admin_token, None).await;
    assert_eq!(st_check, StatusCode::OK);
    let dto: UpdateStatusDto = serde_json::from_value(val_check).unwrap();
    assert!(dto.update_available);
    assert!(dto.can_self_update);
    assert_eq!(dto.latest_tag.as_deref(), Some("v0.1.0-alpha-bugfix"));
    assert_eq!(dto.expected_sha256.as_deref(), Some(fresh_sha.as_str()));

    // 2. While AI queue has reserved foreground work, unforced apply returns 409 Conflict
    {
        let _fg_guard = state.ai_queue.reserve_foreground_work();
        let (st_busy, _) = send_json(
            &app,
            "POST",
            "/api/system/update/apply?skipRestart=true",
            &admin_token,
            Some(json!({ "expectedTag": "v0.1.0-alpha-bugfix", "forceWhileBusy": false })),
        )
        .await;
        assert_eq!(st_busy, StatusCode::CONFLICT);
        assert_eq!(std::fs::read(&exe_path).unwrap(), initial_bin);
    }

    // 3. Apply update (with default restart_initiated = true)
    let (st_apply, val_apply) = send_json(
        &app,
        "POST",
        "/api/system/update/apply",
        &admin_token,
        Some(json!({ "expectedTag": "v0.1.0-alpha-bugfix" })),
    )
    .await;
    assert_eq!(st_apply, StatusCode::OK, "apply failed: {val_apply}");
    let applied: ApplyUpdateResponse = serde_json::from_value(val_apply).unwrap();
    assert!(applied.updated);
    assert!(applied.restart_initiated);
    assert_eq!(applied.installed_tag, "v0.1.0-alpha-bugfix");
    assert_eq!(applied.sha256, fresh_sha);
    assert_eq!(applied.updated_lang_packs, 2);
    assert!(state.restart_requested.load(Ordering::SeqCst));

    // 4. Executable was atomically replaced with exact verified bytes
    assert_eq!(std::fs::read(&exe_path).unwrap(), fresh_tree_bin);

    // 5. Re-checking updates immediately reports update_available == false (no infinite update loop!)
    let (st_after, val_after) =
        send_json(&app, "GET", "/api/system/update?force=true", &admin_token, None).await;
    assert_eq!(st_after, StatusCode::OK);
    let after_dto: UpdateStatusDto = serde_json::from_value(val_after).unwrap();
    assert!(!after_dto.update_available);
    assert_eq!(
        after_dto.current_exe_sha256.as_deref(),
        Some(fresh_sha.as_str())
    );

    // 6. 100% of data/ (SQLite project, .master.key, CAS attachment blob) & custom langs/de.json are untouched!
    assert_eq!(
        std::fs::read(data_dir.join(".master.key")).unwrap(),
        master_key_before
    );
    assert_eq!(std::fs::read(&blob_path).unwrap(), blob_bytes);
    assert_eq!(
        std::fs::read(langs_dir.join("de.json")).unwrap(),
        custom_de_bytes
    );

    let conn = state.db.connect().unwrap();
    let project_name: String = conn
        .query_row(
            "SELECT name FROM projects WHERE id = 'proj-keep'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(project_name, "Criterion Accelerator");

    let audit_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM audit_logs WHERE action = 'SYSTEM_UPDATE_APPLIED'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(audit_count, 1);
}

#[tokio::test]
async fn t5_upd_03_rejects_corrupt_checksum_and_invalid_magic_without_touching_binary() {
    let (base_url, mock_data) = spawn_mock_github_server().await;
    let tmp = tempfile::tempdir().unwrap();
    let install_dir = tmp.path().join("install");
    let data_dir = install_dir.join("data");
    std::fs::create_dir_all(&install_dir).unwrap();

    let exe_path = install_dir.join(if cfg!(windows) {
        "axiom-server.exe"
    } else {
        "axiom-server"
    });
    let original_bin = synthetic_valid_binary(b"golden-untouched-executable");
    std::fs::write(&exe_path, &original_bin).unwrap();

    let state = AppState::initialize(&data_dir, None)
        .unwrap()
        .with_updater(UpdaterService::with_config(UpdaterConfig::for_testing(
            &base_url,
            exe_path.clone(),
        )));
    let app = build_app_router(state);
    let (admin_token, _) = setup_admin_http(&app, "admin", "AdminPass123!").await;

    let asset_name = platform_asset_filename("v9.9.9");

    // Case A: SHA-256 mismatch (tampered download bytes)
    let expected_bin = synthetic_valid_binary(b"expected-v9.9.9-release");
    let expected_sha = sha256_hex(&expected_bin);
    let tampered_bin = synthetic_valid_binary(b"TAMPERED-MITM-PAYLOAD!!");
    let sums_a = format!("{expected_sha}  {asset_name}\n");

    {
        let mut m = mock_data.write().unwrap();
        m.releases_json = json!([
            {
                "tag_name": "v9.9.9",
                "draft": false,
                "assets": [
                    {
                        "name": "SHA256SUMS.txt",
                        "size": sums_a.len(),
                        "browser_download_url": format!("{base_url}/downloads/v9/SHA256SUMS.txt")
                    },
                    {
                        "name": asset_name,
                        "size": tampered_bin.len(),
                        "browser_download_url": format!("{base_url}/downloads/v9/{asset_name}")
                    }
                ]
            }
        ]);
        m.raw_files
            .insert("v9/SHA256SUMS.txt".to_string(), sums_a.into_bytes());
        m.raw_files
            .insert(format!("v9/{asset_name}"), tampered_bin);
    }

    let (st_tampered, val_tampered) = send_json(
        &app,
        "POST",
        "/api/system/update/apply?skipRestart=true",
        &admin_token,
        Some(json!({})),
    )
    .await;
    assert_eq!(st_tampered, StatusCode::BAD_GATEWAY);
    assert!(
        val_tampered["error"]
            .as_str()
            .unwrap_or("")
            .contains("SHA-256 checksum mismatch"),
        "unexpected error: {val_tampered}"
    );
    assert_eq!(std::fs::read(&exe_path).unwrap(), original_bin);

    // Case B: Matching SHA-256, but HTML page instead of ELF/PE binary magic bytes
    let html_payload =
        b"<!DOCTYPE html><html><body>Captive Portal Error Page Padding........................................................................................................................................................................................................</body></html>".to_vec();
    let html_sha = sha256_hex(&html_payload);
    let sums_b = format!("{html_sha}  {asset_name}\n");
    {
        let mut m = mock_data.write().unwrap();
        m.raw_files
            .insert("v9/SHA256SUMS.txt".to_string(), sums_b.into_bytes());
        m.raw_files
            .insert(format!("v9/{asset_name}"), html_payload);
    }

    let (st_html, val_html) = send_json(
        &app,
        "POST",
        "/api/system/update/apply?skipRestart=true",
        &admin_token,
        Some(json!({})),
    )
    .await;
    assert_eq!(st_html, StatusCode::BAD_GATEWAY);
    assert!(
        val_html["error"]
            .as_str()
            .unwrap_or("")
            .contains("executable image"),
        "unexpected error: {val_html}"
    );
    assert_eq!(std::fs::read(&exe_path).unwrap(), original_bin);

    // Ensure zero leftover .tmp files in install_dir
    let leftover_tmps: Vec<_> = std::fs::read_dir(&install_dir)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
        .collect();
    assert!(leftover_tmps.is_empty(), "leftover tmp files: {leftover_tmps:?}");
}

#[tokio::test]
async fn t5_upd_04_supports_github_releases_without_committed_releases_dir() {
    let (base_url, mock_data) = spawn_mock_github_server().await;
    let tmp = tempfile::tempdir().unwrap();
    let install_dir = tmp.path().join("install");
    let data_dir = install_dir.join("data");
    std::fs::create_dir_all(&install_dir).unwrap();

    let exe_path = install_dir.join(if cfg!(windows) {
        "axiom-server.exe"
    } else {
        "axiom-server"
    });
    std::fs::write(&exe_path, synthetic_valid_binary(b"v0.1.0-old")).unwrap();

    let state = AppState::initialize(&data_dir, None)
        .unwrap()
        .with_updater(UpdaterService::with_config(UpdaterConfig::for_testing(
            &base_url,
            exe_path.clone(),
        )));
    let app = build_app_router(state);
    let (admin_token, _) = setup_admin_http(&app, "admin", "AdminPass123!").await;

    let asset_name = platform_asset_filename("v9.1.0");
    let new_bin = synthetic_valid_binary(b"v9.1.0-release-only-asset");
    let new_sha = sha256_hex(&new_bin);
    let sums = format!("{new_sha}  {asset_name}\n");

    {
        let mut m = mock_data.write().unwrap();
        m.releases_json = json!([
            {
                "tag_name": "v9.1.0",
                "body": "Pure GitHub Releases asset workflow",
                "draft": false,
                "assets": [
                    {
                        "name": "SHA256SUMS.txt",
                        "size": sums.len(),
                        "browser_download_url": format!("{base_url}/downloads/rel91/SHA256SUMS.txt")
                    },
                    {
                        "name": asset_name,
                        "size": new_bin.len(),
                        "browser_download_url": format!("{base_url}/downloads/rel91/{asset_name}")
                    }
                ]
            }
        ]);
        m.tags_json = json!([
            { "name": "v9.1.0", "commit": { "sha": "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef" } }
        ]);
        m.raw_files
            .insert("rel91/SHA256SUMS.txt".to_string(), sums.into_bytes());
        m.raw_files
            .insert(format!("rel91/{asset_name}"), new_bin.clone());
    }

    let (st_apply, val_apply) = send_json(
        &app,
        "POST",
        "/api/system/update/apply?skipRestart=true",
        &admin_token,
        Some(json!({ "expectedTag": "v9.1.0" })),
    )
    .await;
    assert_eq!(st_apply, StatusCode::OK, "apply failed: {val_apply}");
    assert_eq!(std::fs::read(&exe_path).unwrap(), new_bin);
}
