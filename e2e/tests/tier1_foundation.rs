//! Tier 1 Foundation E2E Tests (Features #1–#7, 35 tests).
//!
//! Strictly opaque-box tests exercising compiled `axiom-server` via CLI flags,
//! HTTP/REST, WebSocket, loopback mocks, and read-only SQLite/filesystem inspection.

use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;

use axiom_e2e::fixtures::{eml_multipart, EmlAttachment};
use axiom_e2e::harness::{
    free_port, json_array, json_bool, json_i64, json_str, poll_until, ApiClient, AxiomInstance,
    AxiomLaunchConfig,
};
use axiom_e2e::mocks::imap_smtp::MockImapSmtpServer;
use axiom_e2e::mocks::llm::MockLlmServer;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine as _;
use reqwest::header::{CACHE_CONTROL, CONTENT_TYPE, SET_COOKIE};
use reqwest::StatusCode;
use serde_json::{json, Value};

// ─────────────────────────────────────────────────────────────────────────────
// Shared Pure-Rust Opaque-Box Helpers
// ─────────────────────────────────────────────────────────────────────────────

/// Extracts quoted asset paths ending in `ext` (e.g. `.wasm`, `.css`) from HTML.
fn extract_asset_paths(html: &str, ext: &str) -> Vec<String> {
    let mut paths = Vec::new();
    for quote in ['"', '\''] {
        let mut rest = html;
        while let Some(start) = rest.find(quote) {
            let after_start = &rest[start + 1..];
            let Some(end) = after_start.find(quote) else {
                break;
            };
            let candidate = &after_start[..end];
            let path_no_query = candidate.split(['?', '#']).next().unwrap_or("");
            if path_no_query.ends_with(ext) && !path_no_query.contains("://") {
                let normalized = if let Some(stripped) = candidate.strip_prefix("./") {
                    format!("/{stripped}")
                } else if candidate.starts_with('/') {
                    candidate.to_string()
                } else {
                    format!("/{candidate}")
                };
                if !paths.contains(&normalized) {
                    paths.push(normalized);
                }
            }
            rest = &after_start[end + 1..];
        }
    }
    paths
}

fn extract_id(val: &Value) -> String {
    json_str(val, &["id"])
        .map(str::to_string)
        .or_else(|| {
            val.get("provider")
                .or_else(|| val.get("channel"))
                .or_else(|| val.get("account"))
                .or_else(|| val.get("user"))
                .or_else(|| val.get("rule"))
                .and_then(|inner| json_str(inner, &["id"]).map(str::to_string))
        })
        .unwrap_or_else(|| panic!("expected `id` in JSON response: {val}"))
}

async fn create_user_and_login(
    admin: &ApiClient,
    base_url: &str,
    username: &str,
    role: &str,
    password: &str,
) -> (String, ApiClient) {
    let resp = admin
        .post_json(
            "/api/users",
            &json!({
                "username": username,
                "displayName": username,
                "role": role,
                "password": password,
            }),
        )
        .await
        .expect("POST /api/users");
    assert!(
        resp.status().is_success(),
        "create user `{username}` failed with {}",
        resp.status()
    );
    let created: Value = resp.json().await.expect("parse created user");
    let user_id = extract_id(&created);

    let mut client = ApiClient::new(base_url).expect("user ApiClient");
    client
        .login(username, password)
        .await
        .expect("login created user");
    (user_id, client)
}

async fn create_mock_provider(
    client: &ApiClient,
    openai_v1_url: &str,
    name: &str,
    api_key: Option<&str>,
    is_default: bool,
) -> String {
    let mut body = json!({
        "name": name,
        "providerKind": "openai",
        "baseUrl": openai_v1_url,
        "chatModel": "qwen3:8b",
        "visionModel": "qwen2.5vl:7b",
        "embeddingModel": "bge-m3",
        "isDefault": is_default,
        "temperature": 0.2,
        "timeoutSecs": 60,
        "maxRetries": 1,
    });
    if let Some(key) = api_key {
        body["apiKey"] = Value::String(key.to_string());
    }
    let resp = client
        .post_json("/api/providers", &body)
        .await
        .expect("POST /api/providers");
    assert!(
        resp.status().is_success(),
        "POST /api/providers failed with {}",
        resp.status()
    );
    let val: Value = resp.json().await.expect("parse provider JSON");
    extract_id(&val)
}

async fn create_telegram_channel(client: &ApiClient, name: &str, bot_token: &str) -> String {
    let resp = client
        .post_json(
            "/api/channels",
            &json!({
                "kind": "telegram",
                "name": name,
                "isEnabled": true,
                "config": {
                    "botToken": bot_token,
                    "authorizedChatIds": ["123456789"],
                }
            }),
        )
        .await
        .expect("POST /api/channels");
    assert!(
        resp.status().is_success(),
        "POST /api/channels failed with {}",
        resp.status()
    );
    let val: Value = resp.json().await.expect("parse channel JSON");
    extract_id(&val)
}

async fn create_imap_account(
    client: &ApiClient,
    imap_smtp: &MockImapSmtpServer,
    provider_id: Option<&str>,
    email_address: &str,
) -> String {
    let mut body = json!({
        "providerType": "imap",
        "emailAddress": email_address,
        "displayName": "Test IMAP",
        "llmProviderId": provider_id,
        "selectedFolders": ["INBOX"],
        "initialSyncDays": 30,
        "pollIntervalSecs": 300,
        "twoWaySync": false,
        "autoDraftReplies": false,
        "credentials": {
            "host": imap_smtp.host(),
            "port": imap_smtp.imap_port(),
            "username": email_address,
            "password": "test-password",
            "tls": false,
            "useTls": false,
            "tlsMode": "none",
            "imapHost": imap_smtp.host(),
            "imapPort": imap_smtp.imap_port(),
            "imapTls": false,
            "smtpHost": imap_smtp.host(),
            "smtpPort": imap_smtp.smtp_port(),
            "smtpUseTls": false,
            "smtpTlsMode": "none"
        },
        "smtpConfig": {
            "host": imap_smtp.host(),
            "port": imap_smtp.smtp_port(),
            "username": email_address,
            "password": "test-password",
            "tls": false,
            "useTls": false
        }
    });
    if provider_id.is_none() {
        body["llmProviderId"] = Value::Null;
    }
    let resp = client
        .post_json("/api/accounts", &body)
        .await
        .expect("POST /api/accounts");
    assert!(
        resp.status().is_success(),
        "POST /api/accounts failed with {}",
        resp.status()
    );
    let val: Value = resp.json().await.expect("parse account JSON");
    extract_id(&val)
}

// ─────────────────────────────────────────────────────────────────────────────
// Feature #1: 3-Crate Workspace, Embedded Binary & Static Serving (5 Tests)
// ─────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn t1_f01_01_serve_embedded_index_without_external_dist() {
    let isolated_cwd = tempfile::tempdir().expect("isolated cwd");
    let data_tmp = tempfile::tempdir().expect("data dir");

    let cfg = AxiomLaunchConfig::default()
        .with_cwd(isolated_cwd.path())
        .with_data_dir(data_tmp.path().join("data"));
    let instance = AxiomInstance::spawn(cfg).await.expect("spawn Axiom");
    let client = instance.client();

    let resp = client.get("/").await.expect("GET /");
    assert_eq!(resp.status(), StatusCode::OK);

    let ct = resp
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    assert!(ct.contains("text/html"), "expected text/html, got {ct}");

    let cc = resp
        .headers()
        .get(CACHE_CONTROL)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    assert!(cc.contains("no-cache"), "expected no-cache, got {cc}");

    let html = resp.text().await.expect("read index.html");
    let lower = html.to_ascii_lowercase();
    assert!(lower.contains("<html"), "body should contain <html");
    assert!(
        lower.contains(".wasm") || lower.contains(".js"),
        "index.html should reference embedded .wasm or .js asset"
    );
}

#[tokio::test]
async fn t1_f01_02_serve_embedded_wasm_with_mime() {
    let instance = AxiomInstance::spawn_default().await.expect("spawn Axiom");
    let client = instance.client();

    let html = client
        .get("/")
        .await
        .expect("GET /")
        .text()
        .await
        .expect("read HTML");
    let wasm_paths = extract_asset_paths(&html, ".wasm");
    assert!(
        !wasm_paths.is_empty(),
        "expected at least one .wasm asset reference in index.html:\n{html}"
    );

    let (status, headers, bytes) = client
        .get_bytes(&wasm_paths[0])
        .await
        .expect("GET embedded .wasm");
    assert_eq!(status, StatusCode::OK);

    let ct = headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    assert!(
        ct.starts_with("application/wasm"),
        "expected application/wasm MIME, got {ct}"
    );
    assert!(
        bytes.len() > 1024,
        "expected wasm size > 1024 bytes, got {}",
        bytes.len()
    );
    assert_eq!(
        &bytes[..4],
        b"\0asm",
        "expected valid WebAssembly magic header \\0asm"
    );
}

#[tokio::test]
async fn t1_f01_03_serve_embedded_css_asset() {
    let instance = AxiomInstance::spawn_default().await.expect("spawn Axiom");
    let client = instance.client();

    let html = client
        .get("/")
        .await
        .expect("GET /")
        .text()
        .await
        .expect("read HTML");
    let css_paths = extract_asset_paths(&html, ".css");
    assert!(
        !css_paths.is_empty(),
        "expected at least one .css asset reference in index.html"
    );

    let (status, headers, bytes) = client
        .get_bytes(&css_paths[0])
        .await
        .expect("GET embedded .css");
    assert_eq!(status, StatusCode::OK);

    let ct = headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    assert!(ct.starts_with("text/css"), "expected text/css, got {ct}");

    let css = String::from_utf8_lossy(&bytes);
    assert!(
        css.contains(r#"[data-theme="dark"]"#),
        "CSS should define dark theme"
    );
    assert!(
        css.contains(r#"[data-theme="colorful"]"#),
        "CSS should define colorful theme"
    );
}

#[tokio::test]
async fn t1_f01_04_spa_route_fallback_serves_index() {
    let instance = AxiomInstance::spawn_default().await.expect("spawn Axiom");
    let client = instance.client();

    let root_html = client
        .get("/")
        .await
        .expect("GET /")
        .text()
        .await
        .expect("read root HTML");

    for route in ["/settings", "/inbox", "/actions"] {
        let resp = client.get(route).await.expect("GET SPA route");
        assert_eq!(resp.status(), StatusCode::OK, "route {route} should be 200");
        let ct = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        assert!(
            ct.contains("text/html"),
            "route {route} Content-Type should contain text/html, got {ct}"
        );
        let body = resp.text().await.expect("read SPA route body");
        assert_eq!(
            body, root_html,
            "route {route} should fall back to identical index.html"
        );
    }
}

#[tokio::test]
async fn t1_f01_05_workspace_and_windows_crt_static_config() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let cargo_config = std::fs::read_to_string(repo_root.join(".cargo/config.toml"))
        .expect("read .cargo/config.toml");
    assert!(
        cargo_config.contains("[target.x86_64-pc-windows-msvc]"),
        ".cargo/config.toml must configure x86_64-pc-windows-msvc"
    );
    assert!(
        cargo_config.contains("+crt-static"),
        ".cargo/config.toml must enable +crt-static"
    );

    let workspace_toml =
        std::fs::read_to_string(repo_root.join("Cargo.toml")).expect("read root Cargo.toml");
    for member in [
        "crates/axiom-shared",
        "crates/axiom-server",
        "crates/axiom-ui",
    ] {
        assert!(
            workspace_toml.contains(member),
            "root Cargo.toml missing workspace member {member}"
        );
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Feature #2: CLI Flags, Health/Version & Graceful WAL Shutdown (5 Tests)
// ─────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn t1_f02_01_cli_port_data_dir_and_health() {
    let explicit_port = free_port().expect("free port");
    let data_tmp = tempfile::tempdir().expect("temp data dir");
    let data_dir = data_tmp.path().join("custom_data");

    let cfg = AxiomLaunchConfig::default()
        .with_port(explicit_port)
        .with_data_dir(&data_dir);
    let instance = AxiomInstance::spawn(cfg).await.expect("spawn Axiom");
    let client = instance.client();

    assert_eq!(instance.port(), explicit_port);
    assert!(
        data_dir.join("sqlite.db").is_file(),
        "expected sqlite.db in explicit --data-dir"
    );

    let (status, health) = client
        .get_json("/api/health")
        .await
        .expect("GET /api/health");
    assert_eq!(status, StatusCode::OK);

    let status_str = json_str(&health, &["status"]).unwrap_or("");
    assert!(
        status_str == "ok" || status_str == "healthy",
        "unexpected health status: {status_str}"
    );
    assert_eq!(json_bool(&health, &["dbOk"]), Some(true));
    assert!(
        json_i64(&health, &["uptimeSecs"]).is_some(),
        "expected integer uptimeSecs in {health}"
    );
    assert!(
        !json_str(&health, &["version"]).unwrap_or("").is_empty(),
        "expected non-empty version in {health}"
    );
    assert!(
        health.get("onboarding").is_some_and(Value::is_object),
        "expected onboarding object in {health}"
    );
}

#[tokio::test]
async fn t1_f02_02_version_endpoint_metadata() {
    let instance = AxiomInstance::spawn_default().await.expect("spawn Axiom");
    let client = instance.client();

    let (status, ver) = client
        .get_json("/api/version")
        .await
        .expect("GET /api/version");
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_str(&ver, &["appName"]), Some("Axiom"));
    for field in ["version", "license", "copyright", "repository"] {
        assert!(
            !json_str(&ver, &[field]).unwrap_or("").is_empty(),
            "expected non-empty `{field}` in /api/version: {ver}"
        );
    }
}

#[tokio::test]
async fn t1_f02_03_env_var_fallbacks_port_data_langs() {
    let env_port = free_port().expect("free port");
    let tmp = tempfile::tempdir().expect("temp dir");
    let cwd_dir = tmp.path().join("cwd");
    let data_dir = tmp.path().join("env_data");
    let langs_dir = tmp.path().join("env_langs");
    std::fs::create_dir_all(&cwd_dir).expect("mkdir cwd");
    std::fs::create_dir_all(&data_dir).expect("mkdir data");
    std::fs::create_dir_all(&langs_dir).expect("mkdir langs");

    std::fs::write(
        langs_dir.join("zz.json"),
        json!({
            "_meta": {
                "code": "zz",
                "name": "Testonia",
                "nativeName": "Testonia",
                "direction": "ltr",
                "version": "1.0.0",
                "authors": ["E2E"]
            },
            "strings": {
                "hello": "z"
            }
        })
        .to_string(),
    )
    .expect("write zz.json");

    let cfg = AxiomLaunchConfig::default()
        .with_omit_cli_flags(true)
        .with_cwd(&cwd_dir)
        .with_data_dir(&data_dir)
        .with_env("PORT", env_port.to_string())
        .with_env("DATA_DIR", data_dir.to_string_lossy().into_owned())
        .with_env("LANGS_DIR", langs_dir.to_string_lossy().into_owned());

    let instance = AxiomInstance::spawn(cfg)
        .await
        .expect("spawn with env vars only");
    let client = instance.client();

    let (h_status, _) = client
        .get_json("/api/health")
        .await
        .expect("GET /api/health");
    assert_eq!(h_status, StatusCode::OK);
    assert!(
        data_dir.join("sqlite.db").is_file(),
        "DATA_DIR env var should create sqlite.db"
    );

    let (p_status, pack) = client
        .get_json("/api/i18n/packs/zz")
        .await
        .expect("GET /api/i18n/packs/zz");
    assert_eq!(p_status, StatusCode::OK);
    assert_eq!(
        pack.get("strings")
            .and_then(|s| s.get("hello"))
            .and_then(Value::as_str),
        Some("z")
    );
}

#[tokio::test]
async fn t1_f02_04_graceful_api_shutdown_wal_checkpoint() {
    let mut instance = AxiomInstance::spawn_default().await.expect("spawn Axiom");
    let mut client = instance.client();
    client
        .setup_admin("admin", Some("Admin"), "StrongPass123!")
        .await
        .expect("setup admin");

    let put_resp = client
        .put_json("/api/settings", &json!({ "theme": "light" }))
        .await
        .expect("PUT /api/settings");
    assert_eq!(put_resp.status(), StatusCode::OK);

    let token = client
        .access_token()
        .expect("admin access token")
        .to_string();
    let exit_status = instance
        .shutdown_via_api(&token)
        .await
        .expect("shutdown via API");
    assert!(
        exit_status.success(),
        "expected exit code 0 on graceful API shutdown, got {exit_status}"
    );

    instance
        .verify_wal_checkpointed()
        .expect("WAL should be checkpointed/truncated");

    let conn = instance.open_sqlite_readonly().expect("open readonly DB");
    let integrity: String = conn
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .expect("integrity_check");
    assert_eq!(integrity, "ok");

    let user_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM users", [], |r| r.get(0))
        .expect("count users");
    assert_eq!(user_count, 1);
}

#[tokio::test]
async fn t1_f02_05_graceful_sigterm_and_sigint_wal_checkpoint() {
    #[cfg(unix)]
    {
        for use_sigint in [false, true] {
            let mut instance = AxiomInstance::spawn_default().await.expect("spawn Axiom");
            let mut client = instance.client();
            client
                .setup_admin("admin", Some("Admin"), "StrongPass123!")
                .await
                .expect("setup admin");

            let put_resp = client
                .put_json("/api/settings", &json!({ "language": "tr" }))
                .await
                .expect("PUT /api/settings");
            assert_eq!(put_resp.status(), StatusCode::OK);

            let status = if use_sigint {
                instance
                    .shutdown_via_sigint()
                    .await
                    .expect("shutdown via SIGINT")
            } else {
                instance
                    .shutdown_via_sigterm()
                    .await
                    .expect("shutdown via SIGTERM")
            };
            assert!(
                status.success(),
                "expected clean exit code 0 (sigint={use_sigint}), got {status}"
            );

            instance
                .verify_wal_checkpointed()
                .expect("WAL should be checkpointed on signal shutdown");

            let conn = instance.open_sqlite_readonly().expect("open readonly DB");
            let integrity: String = conn
                .query_row("PRAGMA integrity_check", [], |r| r.get(0))
                .expect("integrity_check");
            assert_eq!(integrity, "ok");

            let user_count: i64 = conn
                .query_row("SELECT COUNT(*) FROM users", [], |r| r.get(0))
                .expect("count users");
            assert_eq!(user_count, 1);
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Feature #3: Versioned SQLite Schema (001–005), Isolation & Cascades (5 Tests)
// ─────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn t1_f03_01_fresh_boot_migrations_wal_and_tables() {
    let instance = AxiomInstance::spawn_default().await.expect("spawn Axiom");
    let conn = instance.open_sqlite_readonly().expect("open readonly DB");

    let journal_mode: String = conn
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .expect("PRAGMA journal_mode");
    assert_eq!(journal_mode.to_ascii_lowercase(), "wal");

    let mut stmt = conn
        .prepare("SELECT version FROM schema_migrations ORDER BY version ASC")
        .expect("prepare schema_migrations query");
    let versions: Vec<i64> = stmt
        .query_map([], |r| r.get(0))
        .expect("query schema_migrations")
        .map(|r| r.expect("version row"))
        .collect();
    assert_eq!(versions, vec![1, 2, 3, 4, 5, 6]);

    let mut tbl_stmt = conn
        .prepare("SELECT name FROM sqlite_master WHERE type='table'")
        .expect("prepare sqlite_master query");
    let tables: BTreeSet<String> = tbl_stmt
        .query_map([], |r| r.get(0))
        .expect("query sqlite_master")
        .map(|r| r.expect("table row"))
        .collect();

    let expected_tables = [
        "schema_migrations",
        "users",
        "user_sessions",
        "user_settings",
        "audit_logs",
        "llm_providers",
        "notification_channels",
        "email_accounts",
        "contacts",
        "filter_rules",
        "email_templates",
        "email_threads",
        "emails",
        "cas_blobs",
        "email_attachments",
        "outbound_queue",
        "action_items",
        "sla_reminders",
        "rag_chunks",
        "rag_chunks_fts",
        "chat_sessions",
        "chat_messages",
        "background_jobs",
    ];

    for table in expected_tables {
        assert!(
            tables.contains(table),
            "missing expected SQLite table `{table}` in {tables:?}"
        );
    }
}

#[tokio::test]
async fn t1_f03_02_restart_migration_idempotency() {
    let mut instance = AxiomInstance::spawn_default().await.expect("spawn Axiom");
    let mut client = instance.client();
    client
        .setup_admin("admin", Some("Admin"), "StrongPass123!")
        .await
        .expect("setup admin");
    let put_resp = client
        .put_json("/api/settings", &json!({ "theme": "light" }))
        .await
        .expect("PUT /api/settings");
    assert_eq!(put_resp.status(), StatusCode::OK);

    instance.restart().await.expect("restart Axiom");
    let mut client2 = instance.client();
    client2
        .login("admin", "StrongPass123!")
        .await
        .expect("login after restart");

    let (status, settings) = client2
        .get_json("/api/settings")
        .await
        .expect("GET /api/settings after restart");
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_str(&settings, &["theme"]), Some("light"));

    let conn = instance.open_sqlite_readonly().expect("open readonly DB");
    let mig_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM schema_migrations", [], |r| r.get(0))
        .expect("count schema_migrations");
    assert_eq!(mig_count, 6);
}

#[tokio::test]
async fn t1_f03_03_multi_user_isolation_providers_channels_settings() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let instance = AxiomInstance::spawn_default().await.expect("spawn Axiom");
    let mut admin = instance.client();
    admin
        .setup_admin("admin", Some("Admin"), "StrongPass123!")
        .await
        .expect("setup admin");

    let (_uid_a, user_a) =
        create_user_and_login(&admin, instance.base_url(), "user_a", "member", "UserAPass123!").await;
    let (_uid_b, user_b) =
        create_user_and_login(&admin, instance.base_url(), "user_b", "member", "UserBPass123!").await;

    let provider_a =
        create_mock_provider(&user_a, &mock_llm.openai_v1_url(), "Provider A", None, true).await;
    let _channel_a = create_telegram_channel(&user_a, "Channel A", "111:user-a-token").await;
    let set_resp = user_a
        .put_json("/api/settings", &json!({ "defaultTone": "brief" }))
        .await
        .expect("User A PUT settings");
    assert_eq!(set_resp.status(), StatusCode::OK);

    let provider_b =
        create_mock_provider(&user_b, &mock_llm.openai_v1_url(), "Provider B", None, true).await;

    let (p_status, providers_b) = user_b
        .get_json("/api/providers")
        .await
        .expect("User B GET providers");
    assert_eq!(p_status, StatusCode::OK);
    let providers_b_arr = providers_b
        .as_array()
        .or_else(|| json_array(&providers_b, &["providers"]))
        .expect("providers array");
    assert_eq!(providers_b_arr.len(), 1);
    assert_eq!(extract_id(&providers_b_arr[0]), provider_b);

    let (c_status, channels_b) = user_b
        .get_json("/api/channels")
        .await
        .expect("User B GET channels");
    assert_eq!(c_status, StatusCode::OK);
    let channels_b_arr = channels_b
        .as_array()
        .or_else(|| json_array(&channels_b, &["channels"]))
        .expect("channels array");
    assert!(
        channels_b_arr.is_empty(),
        "User B must not see User A's channels"
    );

    let (s_status, settings_b) = user_b
        .get_json("/api/settings")
        .await
        .expect("User B GET settings");
    assert_eq!(s_status, StatusCode::OK);
    assert_eq!(json_str(&settings_b, &["defaultTone"]), Some("professional"));

    let put_other = user_b
        .put_json(
            &format!("/api/providers/{provider_a}"),
            &json!({ "name": "Hijacked" }),
        )
        .await
        .expect("User B PUT User A provider");
    assert!(
        matches!(put_other.status(), StatusCode::FORBIDDEN | StatusCode::NOT_FOUND),
        "expected 403 or 404, got {}",
        put_other.status()
    );

    let del_other = user_b
        .delete(&format!("/api/providers/{provider_a}"))
        .await
        .expect("User B DELETE User A provider");
    assert!(
        matches!(del_other.status(), StatusCode::FORBIDDEN | StatusCode::NOT_FOUND),
        "expected 403 or 404, got {}",
        del_other.status()
    );

    let (pa_status, providers_a) = user_a
        .get_json("/api/providers")
        .await
        .expect("User A GET providers");
    assert_eq!(pa_status, StatusCode::OK);
    let providers_a_arr = providers_a
        .as_array()
        .or_else(|| json_array(&providers_a, &["providers"]))
        .expect("User A providers array");
    assert_eq!(providers_a_arr.len(), 1);
    assert_eq!(json_str(&providers_a_arr[0], &["name"]), Some("Provider A"));
}

#[tokio::test]
async fn t1_f03_04_cascade_delete_user_cleans_children() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let instance = AxiomInstance::spawn_default().await.expect("spawn Axiom");
    let mut admin = instance.client();
    admin
        .setup_admin("admin", Some("Admin"), "StrongPass123!")
        .await
        .expect("setup admin");

    let (uid_a, mut user_a) =
        create_user_and_login(&admin, instance.base_url(), "cascade_a", "member", "CascadePass123!").await;
    user_a
        .login("cascade_a", "CascadePass123!")
        .await
        .expect("second login creates second session");

    let set_resp = user_a
        .put_json("/api/settings", &json!({ "theme": "colorful" }))
        .await
        .expect("PUT settings");
    assert_eq!(set_resp.status(), StatusCode::OK);

    let _provider_a =
        create_mock_provider(&user_a, &mock_llm.openai_v1_url(), "Cascade Provider", None, true)
            .await;
    let _channel_a = create_telegram_channel(&user_a, "Cascade TG", "222:cascade-token").await;

    let del_resp = admin
        .delete(&format!("/api/users/{uid_a}"))
        .await
        .expect("DELETE /api/users/{uid_a}");
    assert_eq!(del_resp.status(), StatusCode::OK);

    let conn = instance.open_sqlite_readonly().expect("open readonly DB");
    for table in [
        "user_sessions",
        "user_settings",
        "llm_providers",
        "notification_channels",
    ] {
        let sql = format!("SELECT COUNT(*) FROM {table} WHERE user_id = ?1");
        let count: i64 = conn
            .query_row(&sql, rusqlite::params![uid_a], |r| r.get(0))
            .expect("query child table");
        assert_eq!(count, 0, "expected 0 orphan rows in {table} for deleted user");
    }
    let user_rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM users WHERE id = ?1",
            rusqlite::params![uid_a],
            |r| r.get(0),
        )
        .expect("query users");
    assert_eq!(user_rows, 0);
}

#[tokio::test]
async fn t1_f03_05_cascade_delete_and_set_null_provider_account() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let imap_smtp = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");

    let eml = eml_multipart(
        "partner@example.com",
        "inbox@example.com",
        "Cascade Verification Email",
        "Body content for cascade and RAG indexing verification.",
        None,
        None,
        &[EmlAttachment {
            filename: "note.txt",
            content_type: "text/plain",
            bytes: b"Attachment text for cascade verification.",
            content_id: None,
        }],
    );
    imap_smtp.add_inbox_email(eml);

    let instance = AxiomInstance::spawn_default().await.expect("spawn Axiom");
    let mut admin = instance.client();
    admin
        .setup_admin("admin", Some("Admin"), "StrongPass123!")
        .await
        .expect("setup admin");

    let provider_id =
        create_mock_provider(&admin, &mock_llm.openai_v1_url(), "Cascade LLM", None, true).await;
    let account_id =
        create_imap_account(&admin, &imap_smtp, Some(&provider_id), "inbox@example.com").await;

    let rule_resp = admin
        .post_json(
            "/api/rules",
            &json!({
                "accountId": account_id,
                "priorityOrder": 1,
                "conditionType": "subject_contains",
                "conditionValue": "Cascade",
                "actionType": "add_label",
                "actionValue": "reviewed",
                "isEnabled": true,
            }),
        )
        .await
        .expect("POST /api/rules");
    assert!(
        rule_resp.status().is_success(),
        "POST /api/rules failed with {}",
        rule_resp.status()
    );

    let sync_resp = admin
        .post_json(&format!("/api/accounts/{account_id}/sync"), &json!({}))
        .await
        .expect("POST /api/accounts/{id}/sync");
    assert!(
        sync_resp.status().is_success(),
        "sync failed with {}",
        sync_resp.status()
    );

    let acct_for_poll = account_id.clone();
    poll_until(Duration::from_secs(15), Duration::from_millis(100), || {
        let inst = &instance;
        let aid = acct_for_poll.clone();
        async move {
            let conn = inst.open_sqlite_readonly()?;
            let email_cnt: i64 = conn.query_row(
                "SELECT COUNT(*) FROM emails WHERE account_id = ?1",
                rusqlite::params![aid],
                |r| r.get(0),
            )?;
            let att_cnt: i64 = conn.query_row(
                "SELECT COUNT(*) FROM email_attachments ea INNER JOIN emails e ON e.id = ea.email_id WHERE e.account_id = ?1",
                rusqlite::params![aid],
                |r| r.get(0),
            )?;
            let rag_cnt: i64 = conn.query_row(
                "SELECT COUNT(*) FROM rag_chunks WHERE account_id = ?1",
                rusqlite::params![aid],
                |r| r.get(0),
            )?;
            if email_cnt >= 1 && att_cnt >= 1 && rag_cnt >= 1 {
                Ok(Some(()))
            } else {
                Ok(None)
            }
        }
    })
    .await
    .expect("poll until email, attachment, and rag_chunks are indexed");

    let del_prov = admin
        .delete(&format!("/api/providers/{provider_id}"))
        .await
        .expect("DELETE /api/providers/{id}");
    assert_eq!(del_prov.status(), StatusCode::OK);

    {
        let conn = instance.open_sqlite_readonly().expect("open readonly DB");
        let linked_prov: Option<String> = conn
            .query_row(
                "SELECT llm_provider_id FROM email_accounts WHERE id = ?1",
                rusqlite::params![account_id],
                |r| r.get(0),
            )
            .expect("query email_accounts.llm_provider_id");
        assert_eq!(
            linked_prov, None,
            "deleting provider must SET NULL on email_accounts.llm_provider_id"
        );
    }

    let del_acct = admin
        .delete(&format!("/api/accounts/{account_id}"))
        .await
        .expect("DELETE /api/accounts/{id}");
    assert_eq!(del_acct.status(), StatusCode::OK);

    let conn = instance.open_sqlite_readonly().expect("open readonly DB");
    for table in ["filter_rules", "email_threads", "emails", "rag_chunks"] {
        let sql = format!("SELECT COUNT(*) FROM {table} WHERE account_id = ?1");
        let count: i64 = conn
            .query_row(&sql, rusqlite::params![account_id], |r| r.get(0))
            .expect("query cascade table");
        assert_eq!(count, 0, "expected 0 rows in {table} after account delete");
    }
    let att_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM email_attachments", [], |r| r.get(0))
        .expect("count email_attachments");
    assert_eq!(att_count, 0);
    let fts_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM rag_chunks_fts", [], |r| r.get(0))
        .expect("count rag_chunks_fts");
    assert_eq!(fts_count, 0);
}

// ─────────────────────────────────────────────────────────────────────────────
// Feature #4: Crypto (AES-256-GCM), Argon2id, Sessions, Tickets & RBAC (5 Tests)
// ─────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn t1_f04_01_master_key_autocreation_and_0600_perms() {
    let instance = AxiomInstance::spawn_default().await.expect("spawn Axiom");
    let key_path = instance.data_dir().join(".master.key");
    assert!(key_path.is_file(), "expected auto-created .master.key");

    let raw = std::fs::read(&key_path).expect("read .master.key");
    let trimmed = String::from_utf8_lossy(&raw).trim().to_string();
    let is_64_hex = trimmed.len() == 64 && trimmed.chars().all(|c| c.is_ascii_hexdigit());
    let is_32_raw = raw.len() == 32;
    assert!(
        is_64_hex || is_32_raw,
        "unexpected .master.key format: raw_len={}, trimmed_len={}",
        raw.len(),
        trimmed.len()
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&key_path)
            .expect("stat .master.key")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "expected 0600 mode on .master.key, got {mode:o}");
    }
}

#[tokio::test]
async fn t1_f04_02_first_run_setup_flow_and_argon2id() {
    let instance = AxiomInstance::spawn_default().await.expect("spawn Axiom");
    let client = instance.client();

    let pre = client.setup_status().await.expect("pre-setup status");
    assert_eq!(json_bool(&pre, &["needsSetup"]), Some(true));
    assert_eq!(json_i64(&pre, &["userCount"]), Some(0));

    let resp = client
        .post_json(
            "/api/auth/setup",
            &json!({
                "username": "admin",
                "displayName": "Root Admin",
                "password": "StrongPass123!",
            }),
        )
        .await
        .expect("POST /api/auth/setup");
    assert!(
        resp.status() == StatusCode::OK || resp.status() == StatusCode::CREATED,
        "expected 200 or 201, got {}",
        resp.status()
    );

    let set_cookies: Vec<String> = resp
        .headers()
        .get_all(SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok().map(str::to_string))
        .collect();
    assert!(
        set_cookies
            .iter()
            .any(|c| c.to_ascii_lowercase().contains("httponly")),
        "expected HttpOnly Set-Cookie header, got {set_cookies:?}"
    );

    let body: Value = resp.json().await.expect("parse setup response");
    assert!(!json_str(&body, &["accessToken", "token"])
        .unwrap_or("")
        .is_empty());
    assert!(!json_str(&body, &["refreshToken"]).unwrap_or("").is_empty());
    assert_eq!(
        body.get("user")
            .and_then(|u| json_str(u, &["role"])),
        Some("admin")
    );

    let post = client.setup_status().await.expect("post-setup status");
    assert_eq!(json_bool(&post, &["needsSetup"]), Some(false));
    assert_eq!(json_i64(&post, &["userCount"]), Some(1));

    let conn = instance.open_sqlite_readonly().expect("open readonly DB");
    let pw_hash: String = conn
        .query_row(
            "SELECT password_hash FROM users WHERE username = 'admin'",
            [],
            |r| r.get(0),
        )
        .expect("query password_hash");
    assert!(
        pw_hash.starts_with("$argon2id$"),
        "expected Argon2id hash, got {pw_hash}"
    );
}

#[tokio::test]
async fn t1_f04_03_login_cookie_and_multi_device_session_rotation() {
    let instance = AxiomInstance::spawn_default().await.expect("spawn Axiom");
    let mut setup_client = instance.client();
    setup_client
        .setup_admin("admin", Some("Admin"), "StrongPass123!")
        .await
        .expect("setup admin");

    let mut client_a =
        ApiClient::new_with_user_agent(instance.base_url(), "Device-A").expect("client_a");
    client_a
        .login("admin", "StrongPass123!")
        .await
        .expect("login Device-A");

    let mut client_b =
        ApiClient::new_with_user_agent(instance.base_url(), "Device-B").expect("client_b");
    client_b
        .login("admin", "StrongPass123!")
        .await
        .expect("login Device-B");

    let (s_status, sessions_val) = client_a.sessions().await.expect("GET /api/auth/sessions");
    assert_eq!(s_status, StatusCode::OK);
    let sessions = sessions_val.as_array().expect("sessions array");
    assert!(
        sessions.len() >= 2,
        "expected at least 2 sessions, got {}",
        sessions.len()
    );

    let raw_sessions_str = sessions_val.to_string();
    assert!(
        !raw_sessions_str.contains("refreshTokenHash"),
        "sessions response must never expose refreshTokenHash"
    );
    assert!(sessions.iter().any(|s| json_str(s, &["userAgent"]) == Some("Device-A")));
    let session_b_id = sessions
        .iter()
        .find(|s| json_str(s, &["userAgent"]) == Some("Device-B"))
        .map(extract_id)
        .expect("Device-B session ID");

    let old_rt_a = client_a
        .refresh_token()
        .expect("Device-A refresh token")
        .to_string();
    let old_at_a = client_a
        .access_token()
        .expect("Device-A access token")
        .to_string();

    tokio::time::sleep(Duration::from_millis(1100)).await;
    let rotated = client_a.refresh().await.expect("refresh Device-A");
    let new_at_a = json_str(&rotated, &["accessToken", "token"]).unwrap_or("");
    let new_rt_a = json_str(&rotated, &["refreshToken"]).unwrap_or("");
    assert!(!new_at_a.is_empty());
    assert!(!new_rt_a.is_empty());
    assert_ne!(new_rt_a, old_rt_a, "refresh token must rotate");
    assert_ne!(new_at_a, old_at_a, "access token should refresh");

    let del_resp = client_a
        .delete_session(&session_b_id)
        .await
        .expect("DELETE Device-B session");
    assert_eq!(del_resp.status(), StatusCode::OK);

    let rt_b = client_b
        .refresh_token()
        .expect("Device-B refresh token")
        .to_string();
    let replay_b = client_b
        .post_json("/api/auth/refresh", &json!({ "refreshToken": rt_b }))
        .await
        .expect("POST /api/auth/refresh for revoked session");
    assert_eq!(replay_b.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn t1_f04_04_stream_ticket_and_users_rbac_crud() {
    let instance = AxiomInstance::spawn_default().await.expect("spawn Axiom");
    let mut admin = instance.client();
    admin
        .setup_admin("admin", Some("Admin"), "StrongPass123!")
        .await
        .expect("setup admin");

    let ticket_resp = admin
        .post_json("/api/auth/stream-ticket", &json!({}))
        .await
        .expect("POST /api/auth/stream-ticket");
    assert_eq!(ticket_resp.status(), StatusCode::OK);
    let ticket_val: Value = ticket_resp.json().await.expect("parse stream ticket");
    assert!(!json_str(&ticket_val, &["ticket"]).unwrap_or("").is_empty());
    assert!(!json_str(&ticket_val, &["expiresAt"])
        .unwrap_or("")
        .is_empty());

    let create_resp = admin
        .post_json(
            "/api/users",
            &json!({
                "username": "alice",
                "displayName": "Alice",
                "role": "member",
                "password": "AlicePass123!",
            }),
        )
        .await
        .expect("POST /api/users");
    assert!(
        create_resp.status() == StatusCode::CREATED || create_resp.status() == StatusCode::OK
    );
    let alice_created: Value = create_resp.json().await.expect("parse alice");
    let alice_id = extract_id(&alice_created);

    let (list_status, users_val) = admin.get_json("/api/users").await.expect("GET /api/users");
    assert_eq!(list_status, StatusCode::OK);
    assert!(
        !users_val.to_string().contains("passwordHash"),
        "GET /api/users must omit passwordHash"
    );

    let update_resp = admin
        .put_json(
            &format!("/api/users/{alice_id}"),
            &json!({ "role": "viewer" }),
        )
        .await
        .expect("PUT /api/users/{alice_id}");
    assert_eq!(update_resp.status(), StatusCode::OK);
    let updated: Value = update_resp.json().await.expect("parse updated user");
    assert_eq!(json_str(&updated, &["role"]), Some("viewer"));

    let mut alice_client = ApiClient::new(instance.base_url()).expect("alice client");
    alice_client
        .login("alice", "AlicePass123!")
        .await
        .expect("alice login before delete");

    let del_resp = admin
        .delete(&format!("/api/users/{alice_id}"))
        .await
        .expect("DELETE /api/users/{alice_id}");
    assert_eq!(del_resp.status(), StatusCode::OK);

    let failed_login = alice_client
        .post_json(
            "/api/auth/login",
            &json!({ "username": "alice", "password": "AlicePass123!" }),
        )
        .await
        .expect("alice login after delete");
    assert_eq!(failed_login.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn t1_f04_05_encryption_key_env_override_and_aes_gcm_db() {
    let test_hex_key = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");

    let cfg = AxiomLaunchConfig::default().with_env("ENCRYPTION_KEY", test_hex_key);
    let mut instance = AxiomInstance::spawn(cfg).await.expect("spawn Axiom");
    let mut admin = instance.client();
    admin
        .setup_admin("admin", Some("Admin"), "StrongPass123!")
        .await
        .expect("setup admin");

    let secret = "sk-super-secret-token";
    let provider_id = create_mock_provider(
        &admin,
        &mock_llm.openai_v1_url(),
        "Encrypted Provider",
        Some(secret),
        true,
    )
    .await;

    {
        let conn = instance.open_sqlite_readonly().expect("open readonly DB");
        let enc: String = conn
            .query_row(
                "SELECT api_key_enc FROM llm_providers WHERE id = ?1",
                rusqlite::params![provider_id],
                |r| r.get(0),
            )
            .expect("query api_key_enc");
        assert!(
            !enc.contains(secret),
            "plaintext API key must never be persisted in DB"
        );
        let parts: Vec<&str> = enc.split(':').collect();
        assert_eq!(parts.len(), 3, "expected iv:tag:ciphertext format, got {enc}");
        let iv = BASE64_STANDARD
            .decode(parts[0])
            .expect("decode base64 12B IV");
        let tag = BASE64_STANDARD
            .decode(parts[1])
            .expect("decode base64 16B tag");
        let ct = BASE64_STANDARD
            .decode(parts[2])
            .expect("decode base64 ciphertext");
        assert_eq!(iv.len(), 12, "AES-256-GCM IV must be 12 bytes");
        assert_eq!(tag.len(), 16, "AES-256-GCM tag must be 16 bytes");
        assert!(!ct.is_empty(), "ciphertext must be non-empty");
    }

    instance.restart().await.expect("restart with same ENCRYPTION_KEY");
    let mut admin2 = instance.client();
    admin2
        .login("admin", "StrongPass123!")
        .await
        .expect("login after restart");

    let (status, providers) = admin2
        .get_json("/api/providers")
        .await
        .expect("GET /api/providers");
    assert_eq!(status, StatusCode::OK);
    let arr = providers
        .as_array()
        .or_else(|| json_array(&providers, &["providers"]))
        .expect("providers array");
    assert_eq!(arr.len(), 1);
    assert_eq!(json_bool(&arr[0], &["hasApiKey"]), Some(true));
    assert!(
        !providers.to_string().contains(secret),
        "GET /api/providers must mask API key"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// Feature #5: SSRF Guard & Audit Logging (5 Tests)
// ─────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn t1_f05_01_audit_log_records_lifecycle_events() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let instance = AxiomInstance::spawn_default().await.expect("spawn Axiom");
    let mut admin = instance.client();
    admin
        .setup_admin("admin", Some("Admin"), "StrongPass123!")
        .await
        .expect("setup admin");
    admin
        .login("admin", "StrongPass123!")
        .await
        .expect("login admin");

    let (_bob_id, _bob_client) =
        create_user_and_login(&admin, instance.base_url(), "bob", "member", "BobPass123!").await;
    let _prov_id =
        create_mock_provider(&admin, &mock_llm.openai_v1_url(), "Audit Provider", None, true)
            .await;

    let (status, audit_val) = admin
        .get_json("/api/audit/logs")
        .await
        .expect("GET /api/audit/logs");
    assert_eq!(status, StatusCode::OK);
    let logs = json_array(&audit_val, &["logs"]).expect("audit logs array");
    assert!(!logs.is_empty(), "expected non-empty audit logs");

    let mut entity_types = BTreeSet::new();
    for entry in logs {
        assert!(!json_str(entry, &["id"]).unwrap_or("").is_empty());
        assert!(!json_str(entry, &["action"]).unwrap_or("").is_empty());
        let et = json_str(entry, &["entityType"]).unwrap_or("");
        assert!(!et.is_empty());
        assert!(!json_str(entry, &["createdAt"]).unwrap_or("").is_empty());
        entity_types.insert(et.to_string());
    }
    assert!(
        entity_types.contains("user"),
        "expected user lifecycle audit entries in {entity_types:?}"
    );
}

#[tokio::test]
async fn t1_f05_02_audit_log_filtering_and_limit() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let instance = AxiomInstance::spawn_default().await.expect("spawn Axiom");
    let mut admin = instance.client();
    admin
        .setup_admin("admin", Some("Admin"), "StrongPass123!")
        .await
        .expect("setup admin");
    admin
        .login("admin", "StrongPass123!")
        .await
        .expect("login admin");

    let _ =
        create_user_and_login(&admin, instance.base_url(), "carol", "member", "CarolPass123!").await;
    let _ = create_mock_provider(&admin, &mock_llm.openai_v1_url(), "Filter Prov", None, true)
        .await;

    let (lim_status, limited) = admin
        .get_json("/api/audit/logs?limit=2")
        .await
        .expect("GET /api/audit/logs?limit=2");
    assert_eq!(lim_status, StatusCode::OK);
    let limited_logs = json_array(&limited, &["logs"]).expect("limited logs array");
    assert!(
        limited_logs.len() == 2,
        "expected 2 logs with limit=2, got {}",
        limited_logs.len()
    );
    let ts0 = json_str(&limited_logs[0], &["createdAt"]).unwrap_or("");
    let ts1 = json_str(&limited_logs[1], &["createdAt"]).unwrap_or("");
    assert!(
        ts0 >= ts1,
        "expected newest-first ordering: {ts0} >= {ts1}"
    );

    let (flt_status, filtered) = admin
        .get_json("/api/audit/logs?entityType=user")
        .await
        .expect("GET /api/audit/logs?entityType=user");
    assert_eq!(flt_status, StatusCode::OK);
    let filtered_logs = json_array(&filtered, &["logs"]).expect("filtered logs array");
    assert!(!filtered_logs.is_empty());
    for entry in filtered_logs {
        assert_eq!(json_str(entry, &["entityType"]), Some("user"));
    }
}

#[tokio::test]
async fn t1_f05_03_storage_integrity_clean_state() {
    let instance = AxiomInstance::spawn_default().await.expect("spawn Axiom");
    let mut admin = instance.client();
    admin
        .setup_admin("admin", Some("Admin"), "StrongPass123!")
        .await
        .expect("setup admin");

    let (status, report) = admin
        .get_json("/api/audit/storage-integrity")
        .await
        .expect("GET /api/audit/storage-integrity");
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_str(&report, &["status"]), Some("ok"));
    assert_eq!(json_bool(&report, &["dbIntegrityOk"]), Some(true));
    assert_eq!(json_bool(&report, &["casRootExists"]), Some(true));
    assert_eq!(json_bool(&report, &["casRootWritable"]), Some(true));
    assert_eq!(json_i64(&report, &["missingBlobFiles"]), Some(0));
}

#[tokio::test]
async fn t1_f05_04_storage_integrity_detects_missing_cas_blob() {
    let imap_smtp = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    let eml = eml_multipart(
        "billing@example.com",
        "admin@example.com",
        "Invoice Attachment",
        "Please inspect the attached invoice.",
        None,
        None,
        &[EmlAttachment {
            filename: "invoice.txt",
            content_type: "text/plain",
            bytes: b"Invoice #9001 amount 420.00 USD",
            content_id: None,
        }],
    );
    imap_smtp.add_inbox_email(eml);

    let instance = AxiomInstance::spawn_default().await.expect("spawn Axiom");
    let mut admin = instance.client();
    admin
        .setup_admin("admin", Some("Admin"), "StrongPass123!")
        .await
        .expect("setup admin");

    let account_id =
        create_imap_account(&admin, &imap_smtp, None, "admin@example.com").await;
    let sync_resp = admin
        .post_json(&format!("/api/accounts/{account_id}/sync"), &json!({}))
        .await
        .expect("POST /api/accounts/{id}/sync");
    assert!(sync_resp.status().is_success());

    let (_sha256, storage_key) =
        poll_until(Duration::from_secs(15), Duration::from_millis(100), || {
            let inst = &instance;
            async move {
                let conn = inst.open_sqlite_readonly()?;
                let mut stmt = conn.prepare("SELECT sha256, storage_key FROM cas_blobs LIMIT 1")?;
                let mut rows = stmt.query([])?;
                if let Some(row) = rows.next()? {
                    let sha: String = row.get(0)?;
                    let key: String = row.get(1)?;
                    Ok(Some((sha, key)))
                } else {
                    Ok(None)
                }
            }
        })
        .await
        .expect("poll until cas_blobs row exists");

    let blob_path = instance.data_dir().join("storage").join(&storage_key);
    assert!(
        blob_path.is_file(),
        "expected CAS blob file at {blob_path:?}"
    );
    std::fs::remove_file(&blob_path).expect("delete CAS blob from disk");

    let (status, report) = admin
        .get_json("/api/audit/storage-integrity")
        .await
        .expect("GET /api/audit/storage-integrity");
    assert_eq!(status, StatusCode::OK);
    assert!(
        json_i64(&report, &["totalCasBlobs"]).unwrap_or(0) >= 1,
        "expected totalCasBlobs >= 1"
    );
    assert!(
        json_i64(&report, &["missingBlobFiles"]).unwrap_or(0) >= 1,
        "expected missingBlobFiles >= 1"
    );
    assert_eq!(json_str(&report, &["status"]), Some("degraded"));
}

#[tokio::test]
async fn t1_f05_05_local_ai_provider_loopback_url_allowed() {
    let mock_llm = MockLlmServer::start().await.expect("start MockLlmServer");
    let instance = AxiomInstance::spawn_default().await.expect("spawn Axiom");
    let mut admin = instance.client();
    admin
        .setup_admin("admin", Some("Admin"), "StrongPass123!")
        .await
        .expect("setup admin");

    let provider_id =
        create_mock_provider(&admin, &mock_llm.openai_v1_url(), "Local AI", None, true).await;

    let test_resp = admin
        .post_json(&format!("/api/providers/{provider_id}/test"), &json!({}))
        .await
        .expect("POST /api/providers/{id}/test");
    assert_eq!(test_resp.status(), StatusCode::OK);

    let disc_resp = admin
        .post_json(
            "/api/providers/discover-models",
            &json!({ "baseUrl": mock_llm.openai_v1_url() }),
        )
        .await
        .expect("POST /api/providers/discover-models");
    assert_eq!(disc_resp.status(), StatusCode::OK);

    assert!(
        mock_llm.chat_call_count() >= 1 || !mock_llm.recorded_chat_requests().is_empty(),
        "MockLlmServer should receive loopback provider test request"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// Feature #6: Native WebSocket Hub (/api/ws) (5 Tests)
// ─────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn t1_f06_01_ws_connect_via_stream_ticket() {
    let instance = AxiomInstance::spawn_default().await.expect("spawn Axiom");
    let mut admin = instance.client();
    admin
        .setup_admin("admin", Some("Admin"), "StrongPass123!")
        .await
        .expect("setup admin");

    let ticket = admin
        .create_stream_ticket()
        .await
        .expect("POST /api/auth/stream-ticket");

    // Connect strictly with ticket query param and no Authorization/Cookie header.
    let unauth_client = admin.without_auth();
    let mut ws = unauth_client
        .connect_ws_raw(&format!("/api/ws?ticket={ticket}"), vec![])
        .await
        .expect("WS upgrade via stream ticket");

    ws.ping_and_expect_pong(b"ticket-ok")
        .await
        .expect("WS stays open cleanly");
    ws.close().await.expect("WS clean close");
}

#[tokio::test]
async fn t1_f06_02_ws_connect_via_bearer_header() {
    let instance = AxiomInstance::spawn_default().await.expect("spawn Axiom");
    let mut admin = instance.client();
    admin
        .setup_admin("admin", Some("Admin"), "StrongPass123!")
        .await
        .expect("setup admin");

    let ws = admin
        .connect_ws_bearer()
        .await
        .expect("WS upgrade via Authorization: Bearer");
    ws.close().await.expect("WS clean close");
}

#[tokio::test]
async fn t1_f06_03_ws_connect_via_httponly_cookie() {
    let instance = AxiomInstance::spawn_default().await.expect("spawn Axiom");
    let client = instance.client();

    let setup_resp = client
        .post_json(
            "/api/auth/setup",
            &json!({
                "username": "admin",
                "displayName": "Admin",
                "password": "StrongPass123!",
            }),
        )
        .await
        .expect("POST /api/auth/setup");
    assert!(setup_resp.status().is_success());

    let auth_cookie_pair = setup_resp
        .headers()
        .get_all(SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .filter_map(|raw| raw.split(';').next().map(str::trim))
        .find(|kv| kv.starts_with("axiom_auth_token=") || kv.starts_with("auth_token="))
        .expect("expected HttpOnly auth cookie in Set-Cookie")
        .to_string();

    let ws = client
        .without_auth()
        .connect_ws_raw("/api/ws", vec![("Cookie", &auth_cookie_pair)])
        .await
        .expect("WS upgrade via HttpOnly Cookie");
    ws.close().await.expect("WS clean close");
}

#[tokio::test]
async fn t1_f06_04_ws_ping_pong_and_clean_close() {
    let instance = AxiomInstance::spawn_default().await.expect("spawn Axiom");
    let mut admin = instance.client();
    admin
        .setup_admin("admin", Some("Admin"), "StrongPass123!")
        .await
        .expect("setup admin");

    let mut ws = admin
        .connect_ws_with_ticket()
        .await
        .expect("connect WS via ticket");
    ws.ping_and_expect_pong(b"axiom-ping")
        .await
        .expect("receive matching Pong frame");
    ws.close().await.expect("close WS cleanly");
}

#[tokio::test]
async fn t1_f06_05_ws_receives_user_scoped_broadcast_event() {
    let imap_smtp = MockImapSmtpServer::start()
        .await
        .expect("start MockImapSmtpServer");
    let eml = eml_multipart(
        "sender@example.com",
        "admin@example.com",
        "WS Broadcast Trigger",
        "Triggering user-scoped WebSocket broadcast on sync.",
        None,
        None,
        &[],
    );
    imap_smtp.add_inbox_email(eml);

    let instance = AxiomInstance::spawn_default().await.expect("spawn Axiom");
    let mut admin = instance.client();
    admin
        .setup_admin("admin", Some("Admin"), "StrongPass123!")
        .await
        .expect("setup admin");

    let account_id =
        create_imap_account(&admin, &imap_smtp, None, "admin@example.com").await;

    let mut ws = admin
        .connect_ws_with_ticket()
        .await
        .expect("connect WS via ticket");

    let sync_resp = admin
        .post_json(&format!("/api/accounts/{account_id}/sync"), &json!({}))
        .await
        .expect("POST /api/accounts/{id}/sync");
    assert!(sync_resp.status().is_success());

    let frame = ws
        .next_json_timeout(Duration::from_secs(10))
        .await
        .expect("read WS frame")
        .expect("expected at least one WS broadcast frame within 10s");

    assert!(
        !json_str(&frame, &["event"]).unwrap_or("").is_empty(),
        "expected WsEnvelope.event in {frame}"
    );
    assert!(
        frame.get("payload").is_some(),
        "expected WsEnvelope.payload in {frame}"
    );
    assert!(
        !json_str(&frame, &["timestamp"]).unwrap_or("").is_empty(),
        "expected WsEnvelope.timestamp in {frame}"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// Feature #7: Embedded UI Assets, 5 Themes, i18n Parity & User Settings (5 Tests)
// ─────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn t1_f07_01_embedded_css_defines_all_5_themes() {
    let instance = AxiomInstance::spawn_default().await.expect("spawn Axiom");
    let client = instance.client();

    let html = client
        .get("/")
        .await
        .expect("GET /")
        .text()
        .await
        .expect("read HTML");
    let css_paths = extract_asset_paths(&html, ".css");
    assert!(!css_paths.is_empty(), "expected embedded .css link");

    let mut combined_css = String::new();
    for path in css_paths {
        let (status, _, bytes) = client.get_bytes(&path).await.expect("GET css asset");
        assert_eq!(status, StatusCode::OK);
        combined_css.push_str(&String::from_utf8_lossy(&bytes));
        combined_css.push('\n');
    }

    for theme in [
        "dark",
        "light",
        "solarized-light",
        "solarized-dark",
        "colorful",
    ] {
        let selector = format!(r#"[data-theme="{theme}"]"#);
        assert!(
            combined_css.contains(&selector),
            "embedded CSS missing theme selector {selector}"
        );
    }
}

#[tokio::test]
async fn t1_f07_02_i18n_packs_lists_builtin_en_and_tr() {
    let empty_langs = tempfile::tempdir().expect("empty langs dir");
    let cfg = AxiomLaunchConfig::default().with_langs_dir(empty_langs.path());
    let instance = AxiomInstance::spawn(cfg).await.expect("spawn Axiom");
    let client = instance.client();

    let resp = client
        .get("/api/i18n/packs")
        .await
        .expect("GET /api/i18n/packs");
    assert_eq!(resp.status(), StatusCode::OK);

    let cc = resp
        .headers()
        .get(CACHE_CONTROL)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    assert!(cc.contains("no-cache"), "expected no-cache, got {cc}");

    let body: Value = resp.json().await.expect("parse packs JSON");
    let list = json_array(&body, &["languages", "packs"]).expect("languages/packs array");

    for expected_code in ["en", "tr"] {
        let entry = list
            .iter()
            .find(|p| json_str(p, &["code"]) == Some(expected_code))
            .unwrap_or_else(|| panic!("missing builtin pack `{expected_code}` in {body}"));
        assert!(
            json_i64(entry, &["keyCount"]).unwrap_or(0) > 0,
            "expected keyCount > 0 for `{expected_code}`"
        );
        assert_eq!(json_str(entry, &["source"]), Some("builtin"));
    }
}

#[tokio::test]
async fn t1_f07_03_i18n_en_and_tr_100_percent_key_parity() {
    let instance = AxiomInstance::spawn_default().await.expect("spawn Axiom");
    let client = instance.client();

    let (en_status, en_pack) = client
        .get_json("/api/i18n/packs/en")
        .await
        .expect("GET /api/i18n/packs/en");
    let (tr_status, tr_pack) = client
        .get_json("/api/i18n/packs/tr")
        .await
        .expect("GET /api/i18n/packs/tr");
    assert_eq!(en_status, StatusCode::OK);
    assert_eq!(tr_status, StatusCode::OK);

    assert_eq!(
        en_pack.get("_meta").and_then(|m| json_str(m, &["code"])),
        Some("en")
    );
    assert_eq!(
        tr_pack.get("_meta").and_then(|m| json_str(m, &["code"])),
        Some("tr")
    );
    assert_eq!(
        en_pack
            .get("_meta")
            .and_then(|m| json_str(m, &["direction"])),
        Some("ltr")
    );
    assert_eq!(
        tr_pack
            .get("_meta")
            .and_then(|m| json_str(m, &["direction"])),
        Some("ltr")
    );

    let en_strings = en_pack
        .get("strings")
        .and_then(Value::as_object)
        .expect("en.strings object");
    let tr_strings = tr_pack
        .get("strings")
        .and_then(Value::as_object)
        .expect("tr.strings object");

    let en_keys: BTreeSet<&str> = en_strings.keys().map(String::as_str).collect();
    let tr_keys: BTreeSet<&str> = tr_strings.keys().map(String::as_str).collect();

    let missing_in_tr: Vec<&str> = en_keys.difference(&tr_keys).copied().collect();
    let missing_in_en: Vec<&str> = tr_keys.difference(&en_keys).copied().collect();
    assert!(
        missing_in_tr.is_empty() && missing_in_en.is_empty(),
        "i18n key parity mismatch! missing_in_tr={missing_in_tr:?}, missing_in_en={missing_in_en:?}"
    );

    let has_turkish_utf8 = tr_strings.values().filter_map(Value::as_str).any(|s| {
        s.chars()
            .any(|c| matches!(c, 'ğ' | 'Ğ' | 'ü' | 'Ü' | 'ş' | 'Ş' | 'ı' | 'İ' | 'ö' | 'Ö' | 'ç' | 'Ç'))
    });
    assert!(
        has_turkish_utf8,
        "Turkish pack must preserve UTF-8 Turkish diacritics"
    );
}

#[tokio::test]
async fn t1_f07_04_runtime_langs_dir_custom_pack_loading() {
    let custom_langs = tempfile::tempdir().expect("custom langs dir");
    std::fs::write(
        custom_langs.path().join("fr.json"),
        json!({
            "_meta": {
                "code": "fr",
                "name": "French",
                "nativeName": "Français",
                "direction": "ltr",
                "version": "1.0.0",
                "authors": ["E2E"]
            },
            "strings": {
                "nav.inbox": "Boîte"
            }
        })
        .to_string(),
    )
    .expect("write fr.json");

    let cfg = AxiomLaunchConfig::default().with_langs_dir(custom_langs.path());
    let instance = AxiomInstance::spawn(cfg).await.expect("spawn Axiom");
    let client = instance.client();

    let (list_status, packs_val) = client
        .get_json("/api/i18n/packs")
        .await
        .expect("GET /api/i18n/packs");
    assert_eq!(list_status, StatusCode::OK);
    let list = json_array(&packs_val, &["languages", "packs"]).expect("languages/packs array");
    let fr_meta = list
        .iter()
        .find(|p| json_str(p, &["code"]) == Some("fr"))
        .expect("expected custom `fr` pack in list");
    assert_eq!(json_str(fr_meta, &["source"]), Some("custom"));

    let (fr_status, fr_pack) = client
        .get_json("/api/i18n/packs/fr")
        .await
        .expect("GET /api/i18n/packs/fr");
    assert_eq!(fr_status, StatusCode::OK);
    assert_eq!(
        fr_pack
            .get("strings")
            .and_then(|s| s.get("nav.inbox"))
            .and_then(Value::as_str),
        Some("Boîte")
    );
}

#[tokio::test]
async fn t1_f07_05_settings_get_put_persistence_across_restart() {
    let mut instance = AxiomInstance::spawn_default().await.expect("spawn Axiom");
    let mut admin = instance.client();
    admin
        .setup_admin("admin", Some("Admin"), "StrongPass123!")
        .await
        .expect("setup admin");

    let patch = json!({
        "defaultTone": "brief",
        "undoSendSeconds": 10,
        "quietHoursStart": 22,
        "quietHoursEnd": 7,
        "theme": "solarized-dark",
        "language": "tr"
    });
    let put_resp = admin
        .put_json("/api/settings", &patch)
        .await
        .expect("PUT /api/settings");
    assert_eq!(put_resp.status(), StatusCode::OK);

    instance.restart().await.expect("restart Axiom");
    let mut admin2 = instance.client();
    admin2
        .login("admin", "StrongPass123!")
        .await
        .expect("login after restart");

    let (status, got) = admin2
        .get_json("/api/settings")
        .await
        .expect("GET /api/settings after restart");
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_str(&got, &["defaultTone"]), Some("brief"));
    assert_eq!(json_i64(&got, &["undoSendSeconds"]), Some(10));
    assert_eq!(json_i64(&got, &["quietHoursStart"]), Some(22));
    assert_eq!(json_i64(&got, &["quietHoursEnd"]), Some(7));
    assert_eq!(json_str(&got, &["theme"]), Some("solarized-dark"));
    assert_eq!(json_str(&got, &["language"]), Some("tr"));
}
