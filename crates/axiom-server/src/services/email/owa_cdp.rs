use super::{
    normalize_email_timestamp, AccountRuntimeContext, DraftResult, EmailAddress, EmailConnector,
    FlagSyncOp, OutboundPayload, RawEmail, RawEmailAttachment, SyncDeltaResult,
};
use crate::db::now_iso;
use crate::error::{AppError, AppResult};
use crate::services::html_email;
use crate::services::ssrf::SsrfGuard;
use async_trait::async_trait;
use axiom_shared::{ComposeMode, MailFolderDto, OwaLoginRequest, OwaLoginResponse};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use chrono::{Duration as ChronoDuration, SecondsFormat, Utc};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Child;
use tokio::sync::Mutex;
use tokio_tungstenite::tungstenite::Message as WsMessage;

#[derive(Default)]
pub struct OwaSession {
    pub child: Option<Child>,
    pub cdp_port: Option<u16>,
    pub cdp_ws_url: Option<String>,
    pub is_headless: bool,
    pub login_in_progress: Arc<std::sync::atomic::AtomicBool>,
    pub captured_headers: HashMap<String, String>,
    pub captured_cookies: String,
    pub owa_origin: Option<String>,
    pub last_title: Option<String>,
    pub authenticated_at: Option<Instant>,
}

/// RAII cancellation guard ensuring dropped/timed-out interactive login futures never leave
/// `login_in_progress` stuck `true` or leak a lingering visible browser subprocess (SYN-028).
struct OwaLoginCancelGuard {
    flag: Arc<std::sync::atomic::AtomicBool>,
    session: Arc<Mutex<OwaSession>>,
    disarmed: bool,
}

impl OwaLoginCancelGuard {
    fn arm(flag: Arc<std::sync::atomic::AtomicBool>, session: Arc<Mutex<OwaSession>>) -> Self {
        flag.store(true, std::sync::atomic::Ordering::SeqCst);
        Self {
            flag,
            session,
            disarmed: false,
        }
    }

    fn disarm(&mut self) {
        if !self.disarmed {
            self.disarmed = true;
            self.flag.store(false, std::sync::atomic::Ordering::SeqCst);
        }
    }
}

impl Drop for OwaLoginCancelGuard {
    fn drop(&mut self) {
        if !self.disarmed {
            self.disarmed = true;
            self.flag.store(false, std::sync::atomic::Ordering::SeqCst);
            let sess = Arc::clone(&self.session);
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    let mut guard = sess.lock().await;
                    guard.terminate_browser().await;
                });
            }
        }
    }
}

impl OwaSession {
    pub async fn terminate_browser(&mut self) {
        if let Some(ref browser_ws) = self.cdp_ws_url {
            let ws_clone = browser_ws.clone();
            let _ = tokio::time::timeout(Duration::from_millis(1200), async move {
                if let Ok((mut stream, _)) = tokio_tungstenite::connect_async(&ws_clone).await {
                    let close_cmd = json!({
                        "id": 1,
                        "method": "Browser.close",
                        "params": {}
                    })
                    .to_string();
                    let _ = stream.send(WsMessage::Text(close_cmd.into())).await;
                    let _ = tokio::time::sleep(Duration::from_millis(450)).await;
                    let _ = stream.close(None).await;
                }
            })
            .await;
        }
        if let Some(mut child) = self.child.take() {
            if let Ok(None) = child.try_wait() {
                let _ = child.kill().await;
            }
            let _ = tokio::time::timeout(Duration::from_millis(800), child.wait()).await;
        }
        self.cdp_port = None;
        self.cdp_ws_url = None;
        self.is_headless = false;
    }
}

pub fn pending_profile_key(email_address: &str) -> String {
    let norm = email_address.trim().to_ascii_lowercase();
    if norm.is_empty() {
        return "pending-default".to_string();
    }
    let mut hasher = Sha256::new();
    hasher.update(norm.as_bytes());
    let digest = hex::encode(hasher.finalize());
    format!("pending-{}", &digest[..16])
}

#[derive(Clone, Default)]
pub struct OwaSessionRegistry {
    sessions: Arc<Mutex<HashMap<String, Arc<Mutex<OwaSession>>>>>,
}

impl OwaSessionRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn session_for(&self, account_id: &str) -> Arc<Mutex<OwaSession>> {
        let mut guard = self.sessions.lock().await;
        guard
            .entry(account_id.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(OwaSession::default())))
            .clone()
    }

    pub async fn promote_pending_session(
        &self,
        email_address: &str,
        new_account_id: &str,
        data_dir: &Path,
    ) -> Option<Value> {
        let key = pending_profile_key(email_address);
        let pending_session_opt = {
            let mut guard = self.sessions.lock().await;
            guard.remove(&key)
        };

        let mut promoted_meta: Option<Value> = None;
        if let Some(sess_arc) = pending_session_opt {
            let mut sess = sess_arc.lock().await;
            sess.terminate_browser().await;
            if sess.authenticated_at.is_some() || !sess.captured_headers.is_empty() || !sess.captured_cookies.is_empty() {
                let mut map = serde_json::Map::new();
                map.insert("owaAuthenticated".to_string(), json!(true));
                if let Some(ref title) = sess.last_title {
                    map.insert("lastTitle".to_string(), json!(title));
                }
                if let Some(ref origin) = sess.owa_origin {
                    map.insert("owaOrigin".to_string(), json!(origin));
                }
                if !sess.captured_headers.is_empty() {
                    map.insert("capturedHeaders".to_string(), json!(sess.captured_headers));
                }
                if !sess.captured_cookies.is_empty() {
                    map.insert("capturedCookies".to_string(), json!(sess.captured_cookies));
                }
                promoted_meta = Some(Value::Object(map));
            }
        }

        let profiles_root = resolve_abs_path(&data_dir.join("browser-profiles"));
        let src_dir = profiles_root.join(&key);
        let dst_dir = profiles_root.join(new_account_id);
        if src_dir.exists() && !dst_dir.exists() {
            let _ = std::fs::create_dir_all(&profiles_root);
            let _ = std::fs::remove_file(src_dir.join("DevToolsActivePort"));
            let _ = std::fs::rename(&src_dir, &dst_dir);
        }

        promoted_meta
    }

    pub async fn remove_account(&self, account_id: &str) {
        let session_opt = {
            let mut guard = self.sessions.lock().await;
            guard.remove(account_id)
        };
        if let Some(sess) = session_opt {
            let mut s = sess.lock().await;
            s.terminate_browser().await;
        }
    }

    pub async fn shutdown_all(&self) {
        let all: Vec<Arc<Mutex<OwaSession>>> = {
            let mut guard = self.sessions.lock().await;
            guard.drain().map(|(_, v)| v).collect()
        };
        for sess in all {
            let mut s = sess.lock().await;
            s.terminate_browser().await;
        }
    }

    pub async fn active_account_ids(&self) -> HashSet<String> {
        let entries: Vec<(String, Arc<Mutex<OwaSession>>)> = {
            let guard = self.sessions.lock().await;
            guard.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
        };
        let mut active = HashSet::new();
        for (aid, sess) in entries {
            let s = sess.lock().await;
            if s.child.is_some() || s.cdp_ws_url.is_some() || s.authenticated_at.is_some() {
                active.insert(aid);
            }
        }
        active
    }
}

fn resolve_abs_path(p: &Path) -> PathBuf {
    if p.is_absolute() {
        return p.to_path_buf();
    }
    if let Ok(cwd) = std::env::current_dir() {
        cwd.join(p)
    } else {
        p.to_path_buf()
    }
}

fn non_empty(v: Option<&str>) -> Option<String> {
    v.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

fn env_first(keys: &[&str]) -> Option<String> {
    for k in keys {
        if let Ok(v) = std::env::var(k) {
            if let Some(s) = non_empty(Some(&v)) {
                return Some(s);
            }
        }
    }
    None
}

const ALLOWED_BROWSER_BINARIES: &[&str] = &[
    "microsoft-edge",
    "microsoft-edge-stable",
    "microsoft-edge-beta",
    "microsoft-edge-dev",
    "msedge",
    "msedge.exe",
    "google-chrome",
    "google-chrome-stable",
    "google-chrome-beta",
    "google-chrome-unstable",
    "chrome",
    "chrome.exe",
    "chromium",
    "chromium-browser",
    "chromium.exe",
    "brave",
    "brave-browser",
    "brave.exe",
    "vivaldi",
    "vivaldi-stable",
    "vivaldi.exe",
];

pub fn is_allowlisted_browser_binary(path: &Path) -> bool {
    if path
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return false;
    }
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    ALLOWED_BROWSER_BINARIES
        .iter()
        .any(|allowed| name.eq_ignore_ascii_case(allowed))
}

fn is_executable_regular_file(p: &Path) -> bool {
    if !p.exists() || !p.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = std::fs::metadata(p) {
            return (meta.permissions().mode() & 0o111) != 0;
        }
        false
    }
    #[cfg(not(unix))]
    {
        true
    }
}

pub fn find_browser_binary(explicit: Option<&str>) -> Option<PathBuf> {
    if let Some(path_str) = non_empty(explicit).or_else(|| {
        env_first(&[
            "AXIOM_OWA_BROWSER_PATH",
            "OWA_BROWSER_PATH",
            "CHROME_PATH",
            "BROWSER_PATH",
        ])
    }) {
        let p = PathBuf::from(path_str);
        if !is_allowlisted_browser_binary(&p) {
            return None;
        }
        if is_executable_regular_file(&p) {
            return Some(p);
        }
        return None;
    }

    let candidates = [
        "microsoft-edge",
        "microsoft-edge-stable",
        "msedge",
        "google-chrome",
        "google-chrome-stable",
        "chromium",
        "chromium-browser",
        "brave-browser",
        "brave",
        "vivaldi",
    ];
    if let Ok(path_env) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_env) {
            for bin in candidates {
                let p = dir.join(bin);
                if p.exists() && p.is_file() {
                    return Some(p);
                }
                #[cfg(windows)]
                {
                    let p_exe = dir.join(format!("{bin}.exe"));
                    if p_exe.exists() && p_exe.is_file() {
                        return Some(p_exe);
                    }
                }
            }
        }
    }

    let static_paths = [
        "/usr/bin/microsoft-edge",
        "/usr/bin/microsoft-edge-stable",
        "/usr/bin/google-chrome-stable",
        "/usr/bin/google-chrome",
        "/usr/bin/chromium",
        "/usr/bin/chromium-browser",
        "/usr/bin/brave-browser",
        "/usr/bin/brave",
        "/snap/bin/chromium",
        r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
        r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
        r"C:\Program Files\Google\Chrome\Application\chrome.exe",
        r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe",
        r"C:\Program Files\BraveSoftware\Brave-Browser\Application\brave.exe",
    ];
    for p_str in static_paths {
        let p = Path::new(p_str);
        if p.exists() && p.is_file() {
            return Some(p.to_path_buf());
        }
    }
    #[cfg(windows)]
    {
        if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
            let base = PathBuf::from(local_app_data);
            for rel in [
                r"Microsoft\Edge\Application\msedge.exe",
                r"Google\Chrome\Application\chrome.exe",
                r"BraveSoftware\Brave-Browser\Application\brave.exe",
            ] {
                let p = base.join(rel);
                if p.exists() && p.is_file() {
                    return Some(p);
                }
            }
        }
    }
    None
}

fn env_owa_urls() -> Vec<String> {
    [
        "AXIOM_OWA_CDP_URL",
        "OWA_CDP_URL",
        "AXIOM_OWA_CDP_WS_URL",
        "OWA_CDP_WS_URL",
        "AXIOM_OWA_API_URL",
        "OWA_API_BASE_URL",
    ]
    .iter()
    .filter_map(|k| std::env::var(k).ok())
    .map(|v| v.trim().trim_end_matches('/').to_string())
    .filter(|s| !s.is_empty())
    .collect()
}

pub async fn validate_owa_url(ssrf: &SsrfGuard, raw_url: &str) -> AppResult<()> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    let parsed = url::Url::parse(trimmed)
        .map_err(|_| AppError::SsrfBlocked("Invalid OWA URL format".to_string()))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(AppError::SsrfBlocked(
            "Embedded credentials in OWA URLs are not permitted".to_string(),
        ));
    }
    let env_allowed = env_owa_urls();
    match parsed.scheme() {
        "https" => {}
        "http" => {
            if !ssrf.allow_loopback_for_test_enabled()
                && !ssrf.is_test_origin_allowed(trimmed, &env_allowed)
            {
                return Err(AppError::SsrfBlocked(
                    "OWA URL must use https:// scheme".to_string(),
                ));
            }
        }
        other => {
            return Err(AppError::SsrfBlocked(format!(
                "Unsupported OWA URL scheme '{other}'; only https is permitted"
            )));
        }
    }
    ssrf.validate_external_or_allowed_url(trimmed, &env_allowed, Duration::from_secs(5))
        .await?;
    Ok(())
}

pub async fn validate_owa_credentials_urls(
    ssrf: &SsrfGuard,
    creds: &Value,
    override_req: Option<&OwaLoginRequest>,
) -> AppResult<()> {
    let owa_url = override_req
        .and_then(|r| non_empty(r.owa_url.as_deref()))
        .or_else(|| non_empty(creds["owaUrl"].as_str()));
    if let Some(ref u) = owa_url {
        validate_owa_url(ssrf, u).await?;
    }

    let ws_url = override_req
        .and_then(|r| non_empty(r.cdp_ws_url.as_deref()))
        .or_else(|| non_empty(creds["cdpWsUrl"].as_str()));
    let env_allowed = env_owa_urls();
    if let Some(ref ws) = ws_url {
        ssrf.validate_ws_url(ws, &env_allowed).await?;
    }

    let cdp_url = override_req
        .and_then(|r| non_empty(r.cdp_url.as_deref()))
        .or_else(|| non_empty(creds["cdpUrl"].as_str()));
    if let Some(ref http) = cdp_url {
        ssrf.validate_external_or_allowed_url(http, &env_allowed, Duration::from_secs(5))
            .await?;
    }

    if let Some(ref api_base) = non_empty(creds["owaApiBaseUrl"].as_str()) {
        ssrf.validate_external_or_allowed_url(api_base, &env_allowed, Duration::from_secs(5))
            .await?;
    }

    Ok(())
}

fn is_ignored_cdp_target_url(url_str: &str) -> bool {
    let u = url_str.trim().to_ascii_lowercase();
    u.starts_with("devtools://")
        || u.starts_with("chrome://")
        || u.starts_with("chrome-extension://")
        || u.starts_with("chrome-untrusted://")
        || u.starts_with("edge://")
        || u.starts_with("extension://")
        || u.starts_with("view-source:")
}

fn target_host_lower(target_url: &str) -> Option<String> {
    url::Url::parse(target_url.trim())
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
        .filter(|h| !h.is_empty())
}

fn url_matches_owa_or_target(u_lower: &str, target_host: Option<&str>) -> bool {
    u_lower.contains("outlook")
        || u_lower.contains("office")
        || u_lower.contains("cloud.microsoft")
        || u_lower.contains("/owa")
        || target_host.is_some_and(|h| u_lower.contains(h))
}

fn select_authenticated_owa_page_ws(arr: &[Value], target_url: &str) -> Option<String> {
    let target_host = target_host_lower(target_url);
    for item in arr {
        if item["type"].as_str() != Some("page") {
            continue;
        }
        let u = item["url"].as_str().unwrap_or("").trim();
        if u.is_empty() || is_ignored_cdp_target_url(u) {
            continue;
        }
        let u_low = u.to_ascii_lowercase();
        if (u_low.starts_with("http://") || u_low.starts_with("https://"))
            && !is_sso_login_url(&u_low)
            && url_matches_owa_or_target(&u_low, target_host.as_deref())
        {
            if let Some(ws) = item["webSocketDebuggerUrl"].as_str().filter(|s| !s.is_empty()) {
                return Some(ws.to_string());
            }
        }
    }
    None
}

fn select_best_page_ws_from_targets(
    arr: &[Value],
    target_url: &str,
    allow_blank_fallback: bool,
) -> Option<String> {
    // Tier 1: Already on an authenticated / non-login OWA page
    if let Some(ws) = select_authenticated_owa_page_ws(arr, target_url) {
        return Some(ws);
    }

    let target_host = target_host_lower(target_url);
    let mut http_fallback: Option<String> = None;
    let mut blank_fallback: Option<String> = None;

    for item in arr {
        if item["type"].as_str() != Some("page") {
            continue;
        }
        let Some(ws) = item["webSocketDebuggerUrl"].as_str().filter(|s| !s.is_empty()) else {
            continue;
        };
        let u = item["url"].as_str().unwrap_or("").trim();
        if is_ignored_cdp_target_url(u) {
            continue;
        }
        let u_low = u.to_ascii_lowercase();
        let is_http = u_low.starts_with("http://") || u_low.starts_with("https://");

        // Tier 2: Active OWA / Microsoft / SSO login page
        if is_http
            && (is_sso_login_url(&u_low)
                || url_matches_owa_or_target(&u_low, target_host.as_deref())
                || u_low.contains("microsoft")
                || u_low.contains("live.com"))
        {
            return Some(ws.to_string());
        }

        // Tier 3: Any regular http(s) web page (e.g. corporate SAML/SSO IdP)
        if is_http && http_fallback.is_none() {
            http_fallback = Some(ws.to_string());
        }

        // Tier 4: Blank / empty URL fallback (e.g. about:blank or minimal mock targets)
        if !is_http && blank_fallback.is_none() {
            blank_fallback = Some(ws.to_string());
        }
    }

    if let Some(ws) = http_fallback {
        return Some(ws);
    }
    if allow_blank_fallback {
        return blank_fallback;
    }
    None
}

async fn discover_cdp_ws_from_http(
    ssrf: &SsrfGuard,
    cdp_http_url: &str,
    target_url: &str,
) -> AppResult<String> {
    let base = cdp_http_url.trim_end_matches('/');
    let env_allowed = env_owa_urls();
    let (_, client) = ssrf
        .validate_external_or_allowed_url(base, &env_allowed, Duration::from_secs(5))
        .await?;

    let mut allowed_ws = env_allowed;
    allowed_ws.push(base.to_string());

    if let Ok(resp) = client.get(format!("{base}/json/list")).send().await {
        if resp.status().is_success() {
            if let Ok(Value::Array(arr)) = resp.json::<Value>().await {
                if let Some(ws) = select_best_page_ws_from_targets(&arr, target_url, true) {
                    ssrf.validate_ws_url(&ws, &allowed_ws).await?;
                    return Ok(ws);
                }
                for item in &arr {
                    if let Some(ws) = item["webSocketDebuggerUrl"].as_str() {
                        ssrf.validate_ws_url(ws, &allowed_ws).await?;
                        return Ok(ws.to_string());
                    }
                }
            }
        }
    }

    let resp = client
        .get(format!("{base}/json/version"))
        .send()
        .await
        .map_err(|e| AppError::BadRequest(format!("Failed querying CDP endpoint {base}: {e}")))?;
    let val: Value = resp
        .json()
        .await
        .map_err(|e| AppError::BadRequest(format!("Invalid CDP /json/version JSON: {e}")))?;
    let ws = val["webSocketDebuggerUrl"]
        .as_str()
        .map(ToString::to_string)
        .ok_or_else(|| {
            AppError::BadRequest("CDP endpoint did not return webSocketDebuggerUrl".to_string())
        })?;
    ssrf.validate_ws_url(&ws, &allowed_ws).await?;
    Ok(ws)
}

fn local_cdp_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_millis(2000))
        .build()
        .unwrap_or_default()
}

async fn is_local_cdp_port_alive(port: u16) -> Option<String> {
    let client = local_cdp_http_client();
    let resp = client
        .get(format!("http://127.0.0.1:{port}/json/version"))
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let val: Value = resp.json().await.ok()?;
    val["webSocketDebuggerUrl"].as_str().map(ToString::to_string)
}

async fn list_local_cdp_targets(port: u16) -> Option<Vec<Value>> {
    let client = local_cdp_http_client();
    let resp = client
        .get(format!("http://127.0.0.1:{port}/json/list"))
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    match resp.json::<Value>().await.ok()? {
        Value::Array(arr) => Some(arr),
        _ => None,
    }
}

async fn resolve_local_page_ws_url(port: u16, target_url: &str) -> AppResult<String> {
    let client = local_cdp_http_client();

    for attempt in 0..25 {
        if let Some(arr) = list_local_cdp_targets(port).await {
            // During initial warm-up (~2s), wait for a real http(s) web page instead of
            // grabbing transient Edge internal (`edge://`, `chrome-untrusted://`) or `about:blank` tabs.
            if let Some(ws) =
                select_best_page_ws_from_targets(&arr, target_url, attempt >= 10)
            {
                return Ok(ws);
            }
        }

        if attempt == 6 {
            // Ask Edge/Chrome to open a fresh page tab if none was present
            let new_url = format!(
                "http://127.0.0.1:{port}/json/new?{}",
                url::form_urlencoded::byte_serialize(target_url.as_bytes()).collect::<String>()
            );
            let created_resp = match client.put(&new_url).send().await {
                Ok(r) if r.status().is_success() => Some(r),
                _ => client.get(&new_url).send().await.ok().filter(|r| r.status().is_success()),
            };
            if let Some(resp) = created_resp {
                if let Ok(val) = resp.json::<Value>().await {
                    if let Some(ws) = val["webSocketDebuggerUrl"].as_str() {
                        return Ok(ws.to_string());
                    }
                }
            }
        }

        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    if is_local_cdp_port_alive(port).await.is_some() {
        Err(AppError::BadRequest(format!(
            "Browser DevTools on 127.0.0.1:{port} is running but did not expose an OWA page tab"
        )))
    } else {
        Err(AppError::BadRequest(format!(
            "Browser DevTools on 127.0.0.1:{port} closed before opening OWA tab"
        )))
    }
}

fn parse_devtools_ws_line(line: &str) -> Option<(u16, String)> {
    let idx = line.find("ws://127.0.0.1:")?;
    let ws = line[idx..].split_whitespace().next()?.trim().to_string();
    let parsed = url::Url::parse(&ws).ok()?;
    let port = parsed.port()?;
    Some((port, ws))
}

#[cfg(unix)]
async fn clean_stale_profile_locks(abs_profile_dir: &Path) {
    let singleton_lock = abs_profile_dir.join("SingletonLock");
    if let Ok(target) = std::fs::read_link(&singleton_lock) {
        if let Some(target_str) = target.to_str() {
            if let Some((_, pid_str)) = target_str.rsplit_once('-') {
                if let Ok(pid) = pid_str.parse::<u32>() {
                    let proc_cmdline = PathBuf::from(format!("/proc/{pid}/cmdline"));
                    if !proc_cmdline.exists() {
                        let _ = std::fs::remove_file(&singleton_lock);
                        let _ = std::fs::remove_file(abs_profile_dir.join("SingletonCookie"));
                        let _ = std::fs::remove_file(abs_profile_dir.join("SingletonSocket"));
                    } else if let Ok(raw_cmd) = std::fs::read(&proc_cmdline) {
                        let cmd_text = String::from_utf8_lossy(&raw_cmd);
                        // Terminate orphaned Chrome still holding our profile directory from an earlier run
                        if cmd_text.contains("browser-profiles") {
                            let _ = tokio::process::Command::new("kill")
                                .arg("-TERM")
                                .arg(pid.to_string())
                                .status()
                                .await;
                            tokio::time::sleep(Duration::from_millis(450)).await;
                            let _ = std::fs::remove_file(&singleton_lock);
                            let _ = std::fs::remove_file(abs_profile_dir.join("SingletonCookie"));
                            let _ = std::fs::remove_file(abs_profile_dir.join("SingletonSocket"));
                        }
                    }
                }
            }
        }
    }
}

#[cfg(not(unix))]
async fn clean_stale_profile_locks(_abs_profile_dir: &Path) {}

enum ResolvedCdpEndpoint {
    DirectWs(String),
    LocalBrowser { port: u16, page_ws: String },
}

impl ResolvedCdpEndpoint {
    fn ws_url(&self) -> &str {
        match self {
            Self::DirectWs(ws) => ws,
            Self::LocalBrowser { page_ws, .. } => page_ws,
        }
    }

    fn cdp_port(&self) -> Option<u16> {
        match self {
            Self::DirectWs(_) => None,
            Self::LocalBrowser { port, .. } => Some(*port),
        }
    }

    fn is_direct_mock(&self) -> bool {
        matches!(self, Self::DirectWs(_))
    }
}

struct CdpCaptureResult {
    title: Option<String>,
    owa_origin: Option<String>,
    headers: HashMap<String, String>,
    cookies: String,
    response_bodies: Vec<String>,
    is_authenticated: bool,
}

fn is_sso_login_url(url_str: &str) -> bool {
    let lower = url_str.to_ascii_lowercase();
    lower.contains("login.microsoftonline.com")
        || lower.contains("login.live.com")
        || lower.contains("login.microsoft.com")
        || lower.contains("/owa/auth/logon.aspx")
        || lower.contains("adfs/ls")
        || lower.contains("okta.com")
        || lower.contains("duosecurity.com")
        || lower.contains("pingidentity.com")
        || lower.contains("oauth2/v2.0/authorize")
        || lower.contains("oauth2/authorize")
}

fn origin_from_url(url_str: &str) -> Option<String> {
    let u = url::Url::parse(url_str).ok()?;
    if !matches!(u.scheme(), "https" | "http") {
        return None;
    }
    let host = u.host_str()?;
    match u.port() {
        Some(port) => Some(format!("{}://{}:{}", u.scheme(), host, port)),
        None => Some(format!("{}://{}", u.scheme(), host)),
    }
}

type CdpWsStream = tokio_tungstenite::WebSocketStream<
    tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
>;

fn alloc_cdp_cmd(next_id: &mut u64, method: &str, params: Value) -> (u64, String) {
    let id = *next_id;
    *next_id += 1;
    let payload = json!({
        "id": id,
        "method": method,
        "params": params,
    })
    .to_string();
    (id, payload)
}

async fn connect_and_enable_cdp_page(ws_url: &str, next_id: &mut u64) -> AppResult<CdpWsStream> {
    let (mut ws_stream, _) = tokio_tungstenite::connect_async(ws_url)
        .await
        .map_err(|e| AppError::BadRequest(format!("CDP WebSocket connection to {ws_url} failed: {e}")))?;
    for method in ["Network.enable", "Page.enable", "Runtime.enable"] {
        let (_, msg) = alloc_cdp_cmd(next_id, method, json!({}));
        ws_stream
            .send(WsMessage::Text(msg.into()))
            .await
            .map_err(|e| AppError::BadRequest(format!("CDP {method} send failed: {e}")))?;
    }
    Ok(ws_stream)
}

/// Polls a local Edge/Chrome DevTools HTTP endpoint after a page target closes
/// (e.g. Microsoft Entra ID COOP BrowsingContextGroup swap, Edge FRE/splash close,
/// or SSO redirect into a new tab). Returns `Some(ws_url)` if a live page target
/// is still available on the same browser, or `None` once the browser has truly closed.
async fn try_reattach_local_cdp_page(
    port: u16,
    target_url: &str,
    max_wait: Duration,
) -> Option<String> {
    let started = Instant::now();
    let mut consecutive_port_failures: u8 = 0;

    while started.elapsed() < max_wait {
        if let Some(arr) = list_local_cdp_targets(port).await {
            consecutive_port_failures = 0;
            let allow_blank = started.elapsed() >= Duration::from_millis(1500);
            if let Some(ws) = select_best_page_ws_from_targets(&arr, target_url, allow_blank) {
                return Some(ws);
            }
        } else if is_local_cdp_port_alive(port).await.is_some() {
            consecutive_port_failures = 0;
        } else {
            consecutive_port_failures = consecutive_port_failures.saturating_add(1);
            if consecutive_port_failures >= 4 {
                return None;
            }
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }

    None
}

/// Interactive login loop over a Page-level CDP WebSocket:
/// - For real browsers (`wait_for_human_login = true`), keeps the visible browser open up to `max_wait`
///   until the user completes Microsoft/SSO/MFA authentication and lands in OWA, automatically
///   re-attaching across Edge/Chromium COOP process swaps, FRE tab closes, or multi-tab SSO handoffs.
/// - For loopback mock tests (`wait_for_human_login = false`), completes within `3s`.
async fn run_cdp_interactive_or_probe(
    ws_url: &str,
    cdp_port: Option<u16>,
    owa_url: Option<&str>,
    wait_for_human_login: bool,
    max_wait: Duration,
    fetch_messages_in_page: bool,
) -> AppResult<CdpCaptureResult> {
    let target_url_hint = owa_url
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .unwrap_or("https://outlook.office.com/mail/");

    let mut next_id: u64 = 1;
    let mut active_ws_url = ws_url.to_string();
    let mut ws_stream = match connect_and_enable_cdp_page(&active_ws_url, &mut next_id).await {
        Ok(stream) => stream,
        Err(initial_err) => {
            if let Some(port) = cdp_port {
                if let Some(new_ws) = try_reattach_local_cdp_page(
                    port,
                    target_url_hint,
                    max_wait.min(Duration::from_secs(6)),
                )
                .await
                {
                    active_ws_url = new_ws;
                    connect_and_enable_cdp_page(&active_ws_url, &mut next_id).await?
                } else if wait_for_human_login {
                    return Err(AppError::BadRequest(
                        "Browser window was closed before OWA sign-in completed. If Microsoft Edge switched to an existing profile window, sign in inside the Axiom browser window or close other Edge windows and try again.".to_string(),
                    ));
                } else {
                    return Err(initial_err);
                }
            } else {
                return Err(initial_err);
            }
        }
    };
    let mut ws_alive = true;

    // Navigate only if not already on OWA/Microsoft login, or when talking to a direct mock WS
    if !wait_for_human_login {
        if let Some(url) = owa_url.filter(|u| !u.trim().is_empty()) {
            let (_, nav_msg) = alloc_cdp_cmd(&mut next_id, "Page.navigate", json!({ "url": url.trim() }));
            let _ = ws_stream.send(WsMessage::Text(nav_msg.into())).await;
        }
    }

    let probe_js = r#"(() => {
        try {
            const href = String(window.location.href || '');
            const host = String(window.location.hostname || '').toLowerCase();
            const path = String(window.location.pathname || '');
            const title = String(document.title || '');
            const isLogin = host.includes('login.microsoftonline.com')
                || host.includes('login.live.com')
                || host.includes('login.microsoft.com')
                || host.includes('okta')
                || host.includes('duosecurity')
                || host.includes('pingidentity')
                || href.toLowerCase().includes('/owa/auth/logon.aspx')
                || href.toLowerCase().includes('adfs/ls')
                || href.toLowerCase().includes('oauth2/v2.0/authorize');
            const isMailPath = /\/mail(\/|$)/i.test(path)
                && (host.includes('outlook') || host.includes('office') || host.includes('cloud.microsoft'));
            const hasMailboxDom = !!(
                document.querySelector('[data-app-section="MailList"]') ||
                document.querySelector('[data-app-section="MessageList"]') ||
                document.querySelector('[data-app-section="NavigationPane"]') ||
                document.querySelector('#MainModule') ||
                document.querySelector('#O365_MainLink_NavMenu') ||
                document.querySelector('button[aria-label*="New mail" i]') ||
                document.querySelector('button[aria-label*="Yeni posta" i]') ||
                document.querySelector('button[data-testid*="NewMail" i]') ||
                document.querySelector('[aria-label="Folder pane" i]') ||
                document.querySelector('[role="listbox"][aria-label*="message" i]') ||
                document.querySelector('#divMainView') ||
                (isMailPath && document.querySelector('[role="main"]'))
            );
            let canary = '';
            const parts = String(document.cookie || '').split(';');
            for (const p of parts) {
                const eq = p.indexOf('=');
                if (eq > 0) {
                    const k = p.slice(0, eq).trim().toLowerCase();
                    if (k === 'x-owa-canary') {
                        canary = decodeURIComponent(p.slice(eq + 1).trim());
                    }
                }
            }
            return JSON.stringify({ href, host, title, isLogin, hasMailboxDom, canary });
        } catch (e) {
            return JSON.stringify({ href: '', host: '', title: document.title || '', isLogin: false, hasMailboxDom: false, canary: '' });
        }
    })()"#;

    let mut captured_req_ids: Vec<String> = Vec::new();
    let mut requested_body_rids: HashSet<String> = HashSet::new();
    let mut pending_body_cmds: HashMap<u64, String> = HashMap::new();
    let mut response_bodies: Vec<String> = Vec::new();
    let mut captured_headers: HashMap<String, String> = HashMap::new();
    let mut title: Option<String> = None;
    let mut current_href = String::new();
    let mut owa_origin: Option<String> = None;
    let mut is_authenticated = false;
    let mut saw_login_redirect = false;
    let mut settle_until: Option<Instant> = None;
    let mut pending_eval_id: Option<u64> = None;
    let mut last_probe_at = Instant::now() - Duration::from_secs(5);
    let mut last_tab_scan_at = Instant::now();

    // For direct mock WS servers that only answer `document.title`, also send the simple title eval first
    let mut fallback_title_eval_id: Option<u64> = None;
    if !wait_for_human_login {
        let (tid, tmsg) = alloc_cdp_cmd(
            &mut next_id,
            "Runtime.evaluate",
            json!({ "expression": "document.title", "returnByValue": true }),
        );
        fallback_title_eval_id = Some(tid);
        let _ = ws_stream.send(WsMessage::Text(tmsg.into())).await;
    }

    let start = Instant::now();
    let deadline = start + max_wait;

    while Instant::now() < deadline {
        // Proactively scan /json/list while waiting for human login: if Microsoft SSO or Edge
        // opened the authenticated OWA mailbox in a second tab while leaving our original tab
        // on about:blank / edge:// / an old login redirect, switch directly to the OWA tab.
        if wait_for_human_login
            && !is_authenticated
            && last_tab_scan_at.elapsed() >= Duration::from_millis(1200)
        {
            last_tab_scan_at = Instant::now();
            let attached_on_non_owa = current_href.is_empty()
                || current_href.starts_with("about:")
                || is_ignored_cdp_target_url(&current_href)
                || is_sso_login_url(&current_href);
            if attached_on_non_owa {
                if let Some(port) = cdp_port {
                    if let Some(arr) = list_local_cdp_targets(port).await {
                        if let Some(better_ws) =
                            select_authenticated_owa_page_ws(&arr, target_url_hint)
                        {
                            if better_ws != active_ws_url {
                                if let Ok(new_stream) =
                                    connect_and_enable_cdp_page(&better_ws, &mut next_id).await
                                {
                                    let _ = ws_stream.close(None).await;
                                    ws_stream = new_stream;
                                    active_ws_url = better_ws;
                                    ws_alive = true;
                                    pending_eval_id = None;
                                    pending_body_cmds.clear();
                                    last_probe_at = Instant::now() - Duration::from_secs(5);
                                    tracing::info!(
                                        port,
                                        ws = %active_ws_url,
                                        "Switched OWA CDP attachment to authenticated OWA tab"
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }

        let mut disconnected = false;
        if last_probe_at.elapsed() >= Duration::from_millis(650) && pending_eval_id.is_none() {
            let (eid, emsg) = alloc_cdp_cmd(
                &mut next_id,
                "Runtime.evaluate",
                json!({ "expression": probe_js, "returnByValue": true }),
            );
            pending_eval_id = Some(eid);
            last_probe_at = Instant::now();
            if ws_stream.send(WsMessage::Text(emsg.into())).await.is_err() {
                disconnected = true;
            }
        }

        if !disconnected {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let step_wait = remaining.min(Duration::from_millis(300));

            match tokio::time::timeout(step_wait, ws_stream.next()).await {
                Ok(Some(Ok(WsMessage::Text(txt)))) => {
                    let Ok(msg) = serde_json::from_str::<Value>(&txt) else {
                        continue;
                    };
                    if let Some(id) = msg["id"].as_u64() {
                        if Some(id) == fallback_title_eval_id {
                            if let Some(t) = msg["result"]["result"]["value"].as_str() {
                                if !t.is_empty() {
                                    title = Some(t.to_string());
                                }
                                if !wait_for_human_login {
                                    is_authenticated = true;
                                    if settle_until.is_none() {
                                        settle_until =
                                            Some(Instant::now() + Duration::from_millis(350));
                                    }
                                }
                            }
                        } else if Some(id) == pending_eval_id {
                            pending_eval_id = None;
                            if let Some(raw_val) = msg["result"]["result"]["value"].as_str() {
                                if let Ok(probe) = serde_json::from_str::<Value>(raw_val) {
                                    let href = probe["href"].as_str().unwrap_or("");
                                    let t = probe["title"].as_str().unwrap_or("");
                                    let is_login = probe["isLogin"].as_bool().unwrap_or(false)
                                        || is_sso_login_url(href);
                                    let has_dom =
                                        probe["hasMailboxDom"].as_bool().unwrap_or(false);
                                    let canary = probe["canary"].as_str().unwrap_or("");

                                    if !t.is_empty() {
                                        title = Some(t.to_string());
                                    }
                                    if !href.is_empty() {
                                        current_href = href.to_string();
                                    }
                                    if !canary.is_empty() {
                                        captured_headers
                                            .entry("x-owa-canary".to_string())
                                            .or_insert_with(|| canary.to_string());
                                    }

                                    if is_login {
                                        saw_login_redirect = true;
                                        // During background sync (not human login), fail fast if redirected to SSO login
                                        if !wait_for_human_login
                                            && start.elapsed() >= Duration::from_secs(2)
                                        {
                                            let _ = ws_stream.close(None).await;
                                            return Err(AppError::BadRequest(
                                                "OWA session requires sign-in — click 'OWA Login' on the account card to sign in with your browser.".to_string(),
                                            ));
                                        }
                                    } else if href.starts_with("http")
                                        && !href.starts_with("about:")
                                        && !href.contains("newtab")
                                    {
                                        let has_auth_hdr =
                                            captured_headers.contains_key("authorization")
                                                || captured_headers.contains_key("x-owa-canary");
                                        let is_loopback_mock = href.contains("127.0.0.1")
                                            || href.contains("localhost");
                                        if has_dom
                                            || has_auth_hdr
                                            || (!wait_for_human_login && is_loopback_mock)
                                        {
                                            is_authenticated = true;
                                            if owa_origin.is_none() {
                                                owa_origin = origin_from_url(href);
                                            }
                                            if settle_until.is_none() {
                                                settle_until = Some(
                                                    Instant::now()
                                                        + if fetch_messages_in_page {
                                                            Duration::from_millis(1800)
                                                        } else {
                                                            Duration::from_millis(1200)
                                                        },
                                                );
                                            }
                                        }
                                    }
                                } else if !wait_for_human_login && !raw_val.is_empty() {
                                    // Direct mock WS server returning plain string for Runtime.evaluate
                                    title = Some(raw_val.to_string());
                                    is_authenticated = true;
                                    if settle_until.is_none() {
                                        settle_until =
                                            Some(Instant::now() + Duration::from_millis(250));
                                    }
                                }
                            }
                        } else if pending_body_cmds.remove(&id).is_some() {
                            if let Some(body) = msg["result"]["body"].as_str() {
                                let decoded =
                                    if msg["result"]["base64Encoded"].as_bool() == Some(true) {
                                        B64.decode(body)
                                            .ok()
                                            .and_then(|b| String::from_utf8(b).ok())
                                            .unwrap_or_else(|| body.to_string())
                                    } else {
                                        body.to_string()
                                    };
                                response_bodies.push(decoded);
                            }
                        }
                    } else if let Some(method) = msg["method"].as_str() {
                        let params = &msg["params"];
                        if method == "Network.requestWillBeSent" {
                            let req_url = params["request"]["url"].as_str().unwrap_or("");
                            if !is_sso_login_url(req_url) {
                                if let Some(hdrs) = params["request"]["headers"].as_object() {
                                    for (k, v) in hdrs {
                                        if let Some(vs) = v.as_str() {
                                            let kl = k.to_ascii_lowercase();
                                            if (kl == "authorization" && vs.starts_with("Bearer "))
                                                || kl == "x-owa-canary"
                                                || kl == "actionid"
                                                || kl == "x-owa-actionid"
                                                || kl == "cookie"
                                                || kl == "user-agent"
                                            {
                                                captured_headers.insert(kl, vs.to_string());
                                            }
                                        }
                                    }
                                }
                                if (req_url.contains("outlook")
                                    || req_url.contains("office")
                                    || req_url.contains("cloud.microsoft")
                                    || req_url.contains("/owa/"))
                                    && owa_origin.is_none()
                                {
                                    owa_origin = origin_from_url(req_url);
                                }
                            }
                        } else if method == "Network.responseReceived" {
                            if let Some(rid) = params["requestId"].as_str() {
                                let url = params["response"]["url"].as_str().unwrap_or("");
                                let mime = params["response"]["mimeType"]
                                    .as_str()
                                    .unwrap_or("")
                                    .to_ascii_lowercase();
                                let looks_mail_json = url.contains("messages")
                                    || url.contains("FindItem")
                                    || url.contains("GetItem")
                                    || url.contains("GetConversationItems")
                                    || (mime.contains("json")
                                        && (url.contains("mail") || url.contains("owa")))
                                    || (!wait_for_human_login && captured_req_ids.is_empty());
                                if looks_mail_json {
                                    captured_req_ids.push(rid.to_string());
                                }
                            }
                        } else if method == "Network.loadingFinished" {
                            if let Some(rid) = params["requestId"].as_str() {
                                if captured_req_ids.iter().any(|c| c == rid)
                                    && requested_body_rids.insert(rid.to_string())
                                {
                                    let (bid, bmsg) = alloc_cdp_cmd(
                                        &mut next_id,
                                        "Network.getResponseBody",
                                        json!({ "requestId": rid }),
                                    );
                                    pending_body_cmds.insert(bid, rid.to_string());
                                    let _ = ws_stream.send(WsMessage::Text(bmsg.into())).await;
                                }
                            }
                        }
                    }

                    // Also request any captured response bodies not yet requested once authenticated
                    if is_authenticated {
                        for rid in &captured_req_ids {
                            if requested_body_rids.insert(rid.clone()) {
                                let (bid, bmsg) = alloc_cdp_cmd(
                                    &mut next_id,
                                    "Network.getResponseBody",
                                    json!({ "requestId": rid }),
                                );
                                pending_body_cmds.insert(bid, rid.clone());
                                let _ = ws_stream.send(WsMessage::Text(bmsg.into())).await;
                            }
                        }
                    }
                }
                Ok(Some(Ok(WsMessage::Close(_)))) | Ok(None) | Ok(Some(Err(_))) => {
                    disconnected = true;
                }
                Ok(Some(Ok(_))) => {}
                Err(_) => {}
            }
        }

        if disconnected {
            ws_alive = false;
            if is_authenticated {
                break;
            }
            if let Some(port) = cdp_port {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if !remaining.is_zero() {
                    if let Some(new_ws) = try_reattach_local_cdp_page(
                        port,
                        target_url_hint,
                        remaining.min(Duration::from_secs(8)),
                    )
                    .await
                    {
                        if let Ok(new_stream) =
                            connect_and_enable_cdp_page(&new_ws, &mut next_id).await
                        {
                            ws_stream = new_stream;
                            active_ws_url = new_ws;
                            ws_alive = true;
                            pending_eval_id = None;
                            pending_body_cmds.clear();
                            last_probe_at = Instant::now() - Duration::from_secs(5);
                            tracing::info!(
                                port,
                                ws = %active_ws_url,
                                "Re-attached OWA CDP after Edge/Chromium page target close or swap"
                            );
                            continue;
                        }
                    }
                }
            }

            if wait_for_human_login && !is_authenticated {
                return Err(AppError::BadRequest(
                    "Browser window was closed before OWA sign-in completed. If Microsoft Edge switched to an existing profile window, sign in inside the Axiom browser window or close other Edge windows and try again.".to_string(),
                ));
            }
            break;
        }

        if let Some(until) = settle_until {
            if Instant::now() >= until && pending_body_cmds.is_empty() {
                break;
            }
        }
    }

    if wait_for_human_login && !is_authenticated {
        let _ = ws_stream.close(None).await;
        if saw_login_redirect || is_sso_login_url(&current_href) {
            return Err(AppError::BadRequest(
                "Timed out waiting for OWA sign-in in the browser window. Please complete MFA/sign-in and try again."
                    .to_string(),
            ));
        }
        return Err(AppError::BadRequest(
            "Could not confirm an authenticated OWA mailbox in the browser window.".to_string(),
        ));
    }

    // If the target closed right after auth confirmation, re-attach once so cookies and
    // in-page message fetch can still complete cleanly.
    if !ws_alive && is_authenticated {
        if let Some(port) = cdp_port {
            if let Some(new_ws) =
                try_reattach_local_cdp_page(port, target_url_hint, Duration::from_secs(3)).await
            {
                if let Ok(new_stream) = connect_and_enable_cdp_page(&new_ws, &mut next_id).await {
                    ws_stream = new_stream;
                    ws_alive = true;
                }
            }
        }
    }

    // Grab cookies via Network.getAllCookies
    let mut cookie_pairs: Vec<String> = Vec::new();
    let (cid, cmsg) = alloc_cdp_cmd(&mut next_id, "Network.getAllCookies", json!({}));
    if ws_alive && ws_stream.send(WsMessage::Text(cmsg.into())).await.is_ok() {
        let cookie_deadline = Instant::now() + Duration::from_millis(1200);
        while Instant::now() < cookie_deadline {
            match tokio::time::timeout(Duration::from_millis(300), ws_stream.next()).await {
                Ok(Some(Ok(WsMessage::Text(txt)))) => {
                    if let Ok(msg) = serde_json::from_str::<Value>(&txt) {
                        if msg["id"].as_u64() == Some(cid) {
                            if let Some(arr) = msg["result"]["cookies"].as_array() {
                                for c in arr {
                                    if let (Some(n), Some(v)) =
                                        (c["name"].as_str(), c["value"].as_str())
                                    {
                                        if n.eq_ignore_ascii_case("X-OWA-CANARY") && !v.is_empty() {
                                            captured_headers
                                                .entry("x-owa-canary".to_string())
                                                .or_insert_with(|| v.to_string());
                                        }
                                        cookie_pairs.push(format!("{n}={v}"));
                                    }
                                }
                            }
                            break;
                        } else if let Some(bid) = msg["id"].as_u64() {
                            if pending_body_cmds.remove(&bid).is_some() {
                                if let Some(body) = msg["result"]["body"].as_str() {
                                    response_bodies.push(body.to_string());
                                }
                            }
                        }
                    }
                }
                _ => break,
            }
        }
    }

    // In-page authenticated fetch for OWA messages when syncing real OWA accounts
    if ws_alive && fetch_messages_in_page && is_authenticated && current_href.starts_with("http") {
        let auth_bearer = captured_headers
            .get("authorization")
            .cloned()
            .unwrap_or_default();
        let canary_hdr = captured_headers
            .get("x-owa-canary")
            .cloned()
            .unwrap_or_default();
        let in_page_fetch_js = build_in_page_owa_fetch_script(&auth_bearer, &canary_hdr);
        let (fid, fmsg) = alloc_cdp_cmd(
            &mut next_id,
            "Runtime.evaluate",
            json!({
                "expression": in_page_fetch_js,
                "awaitPromise": true,
                "returnByValue": true
            }),
        );
        if ws_stream.send(WsMessage::Text(fmsg.into())).await.is_ok() {
            let fetch_deadline = Instant::now() + Duration::from_secs(28);
            while Instant::now() < fetch_deadline {
                match tokio::time::timeout(Duration::from_millis(500), ws_stream.next()).await {
                    Ok(Some(Ok(WsMessage::Text(txt)))) => {
                        if let Ok(msg) = serde_json::from_str::<Value>(&txt) {
                            if msg["id"].as_u64() == Some(fid) {
                                if let Some(json_str) = msg["result"]["result"]["value"].as_str() {
                                    if !json_str.trim().is_empty() {
                                        response_bodies.push(json_str.to_string());
                                    }
                                }
                                break;
                            }
                        }
                    }
                    Ok(Some(Ok(WsMessage::Close(_)))) | Ok(None) | Ok(Some(Err(_))) => break,
                    _ => {}
                }
            }
        }
    }

    let cookies = if !cookie_pairs.is_empty() {
        cookie_pairs.join("; ")
    } else {
        captured_headers.get("cookie").cloned().unwrap_or_default()
    };

    let _ = ws_stream.close(None).await;
    Ok(CdpCaptureResult {
        title,
        owa_origin,
        headers: captured_headers,
        cookies,
        response_bodies,
        is_authenticated,
    })
}

fn build_in_page_owa_fetch_script(bearer: &str, canary_fallback: &str) -> String {
    let bearer_json = serde_json::to_string(bearer).unwrap_or_else(|_| "\"\"".to_string());
    let canary_json = serde_json::to_string(canary_fallback).unwrap_or_else(|_| "\"\"".to_string());
    format!(
        r#"(async () => {{
            const bearer = {bearer_json};
            let canary = {canary_json};
            if (!canary) {{
                for (const part of String(document.cookie || '').split(';')) {{
                    const eq = part.indexOf('=');
                    if (eq > 0 && part.slice(0, eq).trim().toLowerCase() === 'x-owa-canary') {{
                        canary = decodeURIComponent(part.slice(eq + 1).trim());
                    }}
                }}
            }}
            const hdrs = {{ 'Accept': 'application/json' }};
            if (bearer && bearer.startsWith('Bearer ')) hdrs['Authorization'] = bearer;
            if (canary) hdrs['X-OWA-Canary'] = canary;

            // 1. Try Outlook REST v2.0
            try {{
                const r = await fetch('/api/v2.0/me/messages?$top=50&$orderby=ReceivedDateTime%20desc&$expand=Attachments($select=Id,Name,ContentType,Size,ContentId,IsInline)', {{
                    method: 'GET',
                    credentials: 'include',
                    headers: hdrs
                }});
                if (r.ok) {{
                    const txt = await r.text();
                    if (txt && txt.includes('"value"')) return txt;
                }}
            }} catch (_) {{}}

            // 2. Fallback to OWA service.svc FindItem + GetItem (Exchange / modern M365 OWA)
            try {{
                const postService = async (action, payload) => {{
                    const svcHdrs = Object.assign({{}}, hdrs, {{
                        'Content-Type': 'application/json; charset=utf-8',
                        'Action': action,
                        'X-OWA-UrlPostData': encodeURIComponent(JSON.stringify(payload))
                    }});
                    const resp = await fetch(`/owa/service.svc?action=${{action}}&app=Mail`, {{
                        method: 'POST',
                        credentials: 'include',
                        headers: svcHdrs,
                        body: JSON.stringify(payload)
                    }});
                    if (!resp.ok) return null;
                    return await resp.json();
                }};

                const extractFindItems = (fjson) => {{
                    const root = (((((fjson || {{}}).Body || {{}}).ResponseMessages || {{}}).Items || [])[0] || {{}}).RootFolder;
                    return (root && Array.isArray(root.Items)) ? root.Items : [];
                }};

                let fjson = await postService('FindItem', {{
                    __type: 'FindItemJsonRequest:#Exchange',
                    Header: {{
                        __type: 'JsonRequestHeaders:#Exchange',
                        RequestServerVersion: 'V2018_01_08'
                    }},
                    Body: {{
                        __type: 'FindItemRequest:#Exchange',
                        ItemShape: {{
                            __type: 'ItemResponseShape:#Exchange',
                            BaseShape: 'Default',
                            AdditionalProperties: [
                                {{ __type: 'PropertyUri:#Exchange', FieldURI: 'ItemId' }},
                                {{ __type: 'PropertyUri:#Exchange', FieldURI: 'ConversationId' }},
                                {{ __type: 'PropertyUri:#Exchange', FieldURI: 'Subject' }},
                                {{ __type: 'PropertyUri:#Exchange', FieldURI: 'DateTimeReceived' }},
                                {{ __type: 'PropertyUri:#Exchange', FieldURI: 'DateTimeSent' }},
                                {{ __type: 'PropertyUri:#Exchange', FieldURI: 'DateTimeCreated' }},
                                {{ __type: 'PropertyUri:#Exchange', FieldURI: 'From' }},
                                {{ __type: 'PropertyUri:#Exchange', FieldURI: 'Sender' }},
                                {{ __type: 'PropertyUri:#Exchange', FieldURI: 'IsRead' }},
                                {{ __type: 'PropertyUri:#Exchange', FieldURI: 'HasAttachments' }},
                                {{ __type: 'PropertyUri:#Exchange', FieldURI: 'Preview' }},
                                {{ __type: 'PropertyUri:#Exchange', FieldURI: 'InternetMessageId' }}
                            ]
                        }},
                        SortOrder: [
                            {{
                                __type: 'SortResults:#Exchange',
                                Order: 'Descending',
                                Path: {{ __type: 'PropertyUri:#Exchange', FieldURI: 'DateTimeReceived' }}
                            }}
                        ],
                        ParentFolderIds: [{{ __type: 'DistinguishedFolderId:#Exchange', Id: 'inbox' }}],
                        Traversal: 'Shallow',
                        Paging: {{ __type: 'IndexedPageView:#Exchange', BasePoint: 'Beginning', Offset: 0, MaxEntriesReturned: 100 }}
                    }}
                }});

                let rawItems = extractFindItems(fjson);
                if (!rawItems.length) {{
                    fjson = await postService('FindItem', {{
                        __type: 'FindItemJsonRequest:#Exchange',
                        Header: {{
                            __type: 'JsonRequestHeaders:#Exchange',
                            RequestServerVersion: 'V2018_01_08'
                        }},
                        Body: {{
                            __type: 'FindItemRequest:#Exchange',
                            ItemShape: {{
                                __type: 'ItemResponseShape:#Exchange',
                                BaseShape: 'Default'
                            }},
                            ParentFolderIds: [{{ __type: 'DistinguishedFolderId:#Exchange', Id: 'inbox' }}],
                            Traversal: 'Shallow',
                            Paging: {{ __type: 'IndexedPageView:#Exchange', BasePoint: 'Beginning', Offset: 0, MaxEntriesReturned: 100 }}
                        }}
                    }});
                    rawItems = extractFindItems(fjson);
                }}

                if (!rawItems.length) return fjson ? JSON.stringify(fjson) : '';

                // Also fetch top 25 items from OWA Drafts folder so provider drafts appear under Drafts
                let draftsJson = await postService('FindItem', {{
                    __type: 'FindItemJsonRequest:#Exchange',
                    Header: {{
                        __type: 'JsonRequestHeaders:#Exchange',
                        RequestServerVersion: 'V2018_01_08'
                    }},
                    Body: {{
                        __type: 'FindItemRequest:#Exchange',
                        ItemShape: {{
                            __type: 'ItemResponseShape:#Exchange',
                            BaseShape: 'Default'
                        }},
                        ParentFolderIds: [{{ __type: 'DistinguishedFolderId:#Exchange', Id: 'drafts' }}],
                        Traversal: 'Shallow',
                        Paging: {{ __type: 'IndexedPageView:#Exchange', BasePoint: 'Beginning', Offset: 0, MaxEntriesReturned: 25 }}
                    }}
                }});
                const rawDrafts = extractFindItems(draftsJson).map(it => Object.assign({{ _axiomFolderName: 'Drafts' }}, it));
                const combinedRaw = rawItems.map(it => Object.assign({{ _axiomFolderName: 'INBOX' }}, it)).concat(rawDrafts);

                const itemKey = (it) => (it && it.ItemId && it.ItemId.Id) ? it.ItemId.Id : (it && it.Id ? it.Id : '');
                const summaryById = new Map();
                for (const it of combinedRaw) {{
                    const k = itemKey(it);
                    if (k) summaryById.set(k, it);
                }}

                const mergeItem = (summary, detail) => {{
                    if (!summary) return detail;
                    if (!detail) return summary;
                    const merged = Object.assign({{}}, summary, detail);
                    for (const field of [
                        'DateTimeReceived',
                        'DateTimeSent',
                        'DateTimeCreated',
                        'LastModifiedTime',
                        'ReceivedOrRenewTime',
                        'ConversationId',
                        'InternetMessageId',
                        'Preview',
                        'Subject',
                        'From',
                        'Sender',
                        'IsRead',
                        'HasAttachments',
                        '_axiomFolderName'
                    ]) {{
                        if ((merged[field] === undefined || merged[field] === null || merged[field] === '') && summary[field] !== undefined) {{
                            merged[field] = summary[field];
                        }}
                    }}
                    return merged;
                }};

                // Fetch full HTML bodies in batches of 25 and merge with FindItem metadata
                const detailById = new Map();
                const targetItems = combinedRaw.slice(0, 125);
                for (let offset = 0; offset < targetItems.length; offset += 25) {{
                    const batchIds = targetItems.slice(offset, offset + 25).map(it => it.ItemId).filter(Boolean);
                    if (!batchIds.length) continue;

                    let gjson = await postService('GetItem', {{
                        __type: 'GetItemJsonRequest:#Exchange',
                        Header: {{ __type: 'JsonRequestHeaders:#Exchange', RequestServerVersion: 'V2018_01_08' }},
                        Body: {{
                            __type: 'GetItemRequest:#Exchange',
                            ItemShape: {{
                                __type: 'ItemResponseShape:#Exchange',
                                BaseShape: 'AllProperties',
                                BodyType: 'HTML'
                            }},
                            ItemIds: batchIds
                        }}
                    }});

                    let batchFull = ((((gjson || {{}}).Body || {{}}).ResponseMessages || {{}}).Items || [])
                        .flatMap(rm => (rm && Array.isArray(rm.Items)) ? rm.Items : []);

                    if (!batchFull.length) {{
                        gjson = await postService('GetItem', {{
                            __type: 'GetItemJsonRequest:#Exchange',
                            Header: {{ __type: 'JsonRequestHeaders:#Exchange', RequestServerVersion: 'V2018_01_08' }},
                            Body: {{
                                __type: 'GetItemRequest:#Exchange',
                                ItemShape: {{
                                    __type: 'ItemResponseShape:#Exchange',
                                    BaseShape: 'Default',
                                    BodyType: 'HTML',
                                    AdditionalProperties: [
                                        {{ __type: 'PropertyUri:#Exchange', FieldURI: 'DateTimeReceived' }},
                                        {{ __type: 'PropertyUri:#Exchange', FieldURI: 'DateTimeSent' }},
                                        {{ __type: 'PropertyUri:#Exchange', FieldURI: 'DateTimeCreated' }},
                                        {{ __type: 'PropertyUri:#Exchange', FieldURI: 'ConversationId' }},
                                        {{ __type: 'PropertyUri:#Exchange', FieldURI: 'InternetMessageId' }}
                                    ]
                                }},
                                ItemIds: batchIds
                            }}
                        }});
                        batchFull = ((((gjson || {{}}).Body || {{}}).ResponseMessages || {{}}).Items || [])
                            .flatMap(rm => (rm && Array.isArray(rm.Items)) ? rm.Items : []);
                    }}

                    for (const fullIt of batchFull) {{
                        const k = itemKey(fullIt);
                        if (k) {{
                            detailById.set(k, mergeItem(summaryById.get(k), fullIt));
                        }}
                    }}
                }}

                const mergedList = targetItems.map(sumIt => {{
                    const k = itemKey(sumIt);
                    return (k && detailById.has(k)) ? detailById.get(k) : sumIt;
                }});

                return JSON.stringify({{ owaServiceItems: mergedList }});
            }} catch (_) {{}}
            return '';
        }})()"#
    )
}

pub struct OwaCdpConnector {
    ctx: AccountRuntimeContext,
}

impl OwaCdpConnector {
    pub fn new(ctx: AccountRuntimeContext) -> AppResult<Self> {
        Ok(Self { ctx })
    }

    fn effective_profile_key(&self) -> String {
        self.ctx
            .account_id
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| pending_profile_key(&self.ctx.email_address))
    }

    fn resolve_cdp_endpoints(
        &self,
        override_req: Option<&OwaLoginRequest>,
    ) -> (Option<String>, Option<String>, Option<String>, Option<String>) {
        let c = &self.ctx.credentials_json;
        let ws_url = override_req
            .and_then(|r| non_empty(r.cdp_ws_url.as_deref()))
            .or_else(|| non_empty(c["cdpWsUrl"].as_str()))
            .or_else(|| env_first(&["AXIOM_OWA_CDP_WS_URL", "OWA_CDP_WS_URL"]));

        let http_url = override_req
            .and_then(|r| non_empty(r.cdp_url.as_deref()))
            .or_else(|| non_empty(c["cdpUrl"].as_str()))
            .or_else(|| env_first(&["AXIOM_OWA_CDP_URL", "OWA_CDP_URL"]));

        let owa_url = override_req
            .and_then(|r| non_empty(r.owa_url.as_deref()))
            .or_else(|| non_empty(c["owaUrl"].as_str()));

        let browser_path = override_req
            .and_then(|r| non_empty(r.browser_path.as_deref()))
            .or_else(|| non_empty(c["browserPath"].as_str()));

        (ws_url, http_url, owa_url, browser_path)
    }

    fn resolved_api_base(&self) -> Option<String> {
        non_empty(self.ctx.credentials_json["owaApiBaseUrl"].as_str())
            .or_else(|| non_empty(self.ctx.credentials_json["owaOrigin"].as_str()))
            .or_else(|| {
                non_empty(self.ctx.credentials_json["owaUrl"].as_str())
                    .and_then(|u| origin_from_url(&u))
            })
    }

    fn build_rest_headers(&self, extra_headers: Option<&HashMap<String, String>>, extra_cookies: Option<&str>) -> reqwest::header::HeaderMap {
        use reqwest::header::{HeaderMap, HeaderName, HeaderValue, ACCEPT, AUTHORIZATION, COOKIE, USER_AGENT};
        let mut map = HeaderMap::new();
        map.insert(ACCEPT, HeaderValue::from_static("application/json"));

        let get_hdr = |key: &str| -> Option<String> {
            extra_headers
                .and_then(|h| h.get(key).cloned())
                .or_else(|| {
                    self.ctx.credentials_json["capturedHeaders"][key]
                        .as_str()
                        .map(ToString::to_string)
                })
                .filter(|s| !s.trim().is_empty())
        };

        if let Some(auth) = get_hdr("authorization") {
            if let Ok(hv) = HeaderValue::from_str(&auth) {
                map.insert(AUTHORIZATION, hv);
            }
        }
        if let Some(canary) = get_hdr("x-owa-canary") {
            if let Ok(hv) = HeaderValue::from_str(&canary) {
                map.insert(HeaderName::from_static("x-owa-canary"), hv);
            }
        }
        if let Some(ua) = get_hdr("user-agent") {
            if let Ok(hv) = HeaderValue::from_str(&ua) {
                map.insert(USER_AGENT, hv);
            }
        }

        let cookies = extra_cookies
            .filter(|c| !c.trim().is_empty())
            .map(ToString::to_string)
            .or_else(|| non_empty(self.ctx.credentials_json["capturedCookies"].as_str()))
            .or_else(|| get_hdr("cookie"));
        if let Some(c) = cookies {
            if let Ok(hv) = HeaderValue::from_str(&c) {
                map.insert(COOKIE, hv);
            }
        }

        map
    }

    async fn ensure_cdp_endpoint_locked(
        &self,
        session: &mut OwaSession,
        profile_key: &str,
        override_req: Option<&OwaLoginRequest>,
        want_headless: bool,
    ) -> AppResult<ResolvedCdpEndpoint> {
        validate_owa_credentials_urls(&self.ctx.ssrf, &self.ctx.credentials_json, override_req)
            .await?;
        let (ws_opt, http_opt, owa_opt, browser_opt) = self.resolve_cdp_endpoints(override_req);

        if let Some(ref browser) = browser_opt {
            if !self.ctx.allow_custom_browser_path {
                return Err(AppError::Forbidden(
                    "Only administrators may specify a custom browserPath".to_string(),
                ));
            }
            if !is_allowlisted_browser_binary(Path::new(browser)) {
                return Err(AppError::BadRequest(
                    "Configured browserPath is not a supported Edge, Chrome, Brave, or Chromium executable"
                        .to_string(),
                ));
            }
        }

        let target_url = owa_opt.unwrap_or_else(|| "https://outlook.office.com/mail/".to_string());

        if let Some(ws) = ws_opt {
            self.ctx.ssrf.validate_ws_url(&ws, &env_owa_urls()).await?;
            return Ok(ResolvedCdpEndpoint::DirectWs(ws));
        }
        if let Some(http) = http_opt {
            let ws = discover_cdp_ws_from_http(&self.ctx.ssrf, &http, &target_url).await?;
            return Ok(ResolvedCdpEndpoint::DirectWs(ws));
        }

        validate_owa_url(&self.ctx.ssrf, &target_url).await?;

        // Check if existing launcher child process has exited (do NOT drop cdp_port yet —
        // Windows Edge can hand off to a child browser process while keeping DevTools alive).
        if let Some(ref mut child) = session.child {
            match child.try_wait() {
                Ok(Some(_)) | Err(_) => {
                    session.child = None;
                }
                Ok(None) => {}
            }
        }

        // Shut down any existing browser when switching between headless and visible modes
        // (both headless->visible for interactive login and visible->headless after a cancelled login).
        if session.is_headless != want_headless
            && (session.child.is_some() || session.cdp_port.is_some())
        {
            session.terminate_browser().await;
        }

        #[cfg(target_os = "linux")]
        if !want_headless
            && std::env::var_os("DISPLAY").is_none()
            && std::env::var_os("WAYLAND_DISPLAY").is_none()
        {
            return Err(AppError::BadRequest(
                "No graphical display (DISPLAY/WAYLAND_DISPLAY) detected on this Linux host for interactive OWA browser login. Sign in on a desktop session or provide a remote CDP URL."
                    .to_string(),
            ));
        }

        // Verify live local CDP port before reusing cached session
        if let Some(port) = session.cdp_port {
            if let Some(browser_ws) = is_local_cdp_port_alive(port).await {
                session.cdp_ws_url = Some(browser_ws);
                let page_ws = resolve_local_page_ws_url(port, &target_url).await?;
                return Ok(ResolvedCdpEndpoint::LocalBrowser { port, page_ws });
            } else {
                session.terminate_browser().await;
            }
        }

        let bin = find_browser_binary(browser_opt.as_deref()).ok_or_else(|| {
            AppError::BadRequest(
                "No Chrome, Edge, Brave, or Chromium browser binary found for OWA login; install Chrome/Edge or configure browserPath".to_string(),
            )
        })?;

        let abs_profile_dir = resolve_abs_path(
            &self
                .ctx
                .data_dir
                .join("browser-profiles")
                .join(profile_key),
        );
        std::fs::create_dir_all(&abs_profile_dir).map_err(|e| {
            AppError::Internal(format!("Failed creating browser profile dir: {e}"))
        })?;

        // Crucial: remove any stale DevToolsActivePort & orphaned profile locks BEFORE spawning Chrome/Edge!
        let port_file = abs_profile_dir.join("DevToolsActivePort");
        let _ = std::fs::remove_file(&port_file);
        clean_stale_profile_locks(&abs_profile_dir).await;
        let _ = std::fs::remove_file(&port_file);

        let mut cmd = tokio::process::Command::new(&bin);
        cmd.arg("--remote-debugging-port=0")
            .arg("--remote-allow-origins=*")
            .arg(format!("--user-data-dir={}", abs_profile_dir.display()))
            .arg("--profile-directory=Default")
            .arg("--no-first-run")
            .arg("--no-default-browser-check")
            .arg("--disable-background-mode")
            .arg("--no-service-autorun")
            .arg("--disable-sync")
            .arg("--disable-features=msEdgeFRE,msImplicitSignIn,AutomaticProfileSwitching,StartupBoost,Sidebar,msEdgeAccountConsistency")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);

        if want_headless {
            cmd.arg("--headless=new").arg("--window-size=1280,860");
        } else {
            cmd.arg("--new-window").arg("--window-size=1280,860");
            #[cfg(target_os = "linux")]
            {
                cmd.arg("--ozone-platform-hint=auto");
            }
        }
        cmd.arg(&target_url);

        let mut child = cmd.spawn().map_err(|e| {
            tracing::warn!(error = %e, browser = %bin.display(), "Failed launching OWA CDP browser binary");
            AppError::BadRequest("Failed launching configured browser binary".to_string())
        })?;

        let (ws_tx, mut ws_rx) = tokio::sync::oneshot::channel::<(u16, String)>();
        if let Some(stderr) = child.stderr.take() {
            tokio::spawn(async move {
                let mut reader = BufReader::new(stderr).lines();
                let mut tx_opt = Some(ws_tx);
                while let Ok(Some(line)) = reader.next_line().await {
                    if let Some(parsed) = parse_devtools_ws_line(&line) {
                        if let Some(tx) = tx_opt.take() {
                            let _ = tx.send(parsed);
                        }
                    }
                }
            });
        }

        session.child = Some(child);
        session.is_headless = want_headless;

        let read_port_file = |pf: &Path| -> Option<(u16, String)> {
            let content = std::fs::read_to_string(pf).ok()?;
            let mut lines = content.lines();
            let (port_str, path_str) = (lines.next()?, lines.next()?);
            let port = port_str.trim().parse::<u16>().ok()?;
            Some((port, format!("ws://127.0.0.1:{port}{}", path_str.trim())))
        };

        let mut discovered: Option<(u16, String)> = None;
        let spawn_deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < spawn_deadline {
            if let Ok(pair) = ws_rx.try_recv() {
                discovered = Some(pair);
                break;
            }
            if port_file.exists() {
                if let Some(pair) = read_port_file(&port_file) {
                    discovered = Some(pair);
                    break;
                }
            }
            if let Some(ref mut c) = session.child {
                if let Ok(Some(status)) = c.try_wait() {
                    session.child = None;
                    // On Windows, msedge.exe can occasionally spawn its broker and exit 0 right as
                    // DevToolsActivePort is flushed; re-check briefly before declaring early exit.
                    tokio::time::sleep(Duration::from_millis(350)).await;
                    if let Ok(pair) = ws_rx.try_recv() {
                        discovered = Some(pair);
                        break;
                    }
                    if let Some(pair) = read_port_file(&port_file) {
                        discovered = Some(pair);
                        break;
                    }
                    return Err(AppError::BadRequest(format!(
                        "Browser exited early ({status}) before starting DevTools. Close any other window sharing this profile or check display permissions."
                    )));
                }
            }
            tokio::time::sleep(Duration::from_millis(120)).await;
        }

        let Some((port, browser_ws)) = discovered else {
            session.terminate_browser().await;
            return Err(AppError::BadRequest(
                "Browser launched for OWA CDP but DevTools port did not become ready in time"
                    .to_string(),
            ));
        };

        // Wait until the local DevTools HTTP/WS server is actively accepting TCP connections
        let ready_deadline = Instant::now() + Duration::from_secs(5);
        let mut confirmed_browser_ws = None;
        while Instant::now() < ready_deadline {
            if let Some(live_ws) = is_local_cdp_port_alive(port).await {
                confirmed_browser_ws = Some(live_ws);
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        let live_browser_ws = confirmed_browser_ws.unwrap_or(browser_ws);
        session.cdp_port = Some(port);
        session.cdp_ws_url = Some(live_browser_ws);

        let page_ws = resolve_local_page_ws_url(port, &target_url).await?;
        Ok(ResolvedCdpEndpoint::LocalBrowser { port, page_ws })
    }

    pub async fn interactive_login(&self, req: &OwaLoginRequest) -> AppResult<OwaLoginResponse> {
        let profile_key = self.effective_profile_key();
        let session_arc = self.ctx.owa_registry.session_for(&profile_key).await;

        let (capture, should_close_window) = {
            let mut session = session_arc.lock().await;
            let mut login_guard =
                OwaLoginCancelGuard::arm(Arc::clone(&session.login_in_progress), Arc::clone(&session_arc));
            let ep_res = self
                .ensure_cdp_endpoint_locked(&mut session, &profile_key, Some(req), false)
                .await;
            let endpoint = match ep_res {
                Ok(ep) => ep,
                Err(e) => {
                    login_guard.disarm();
                    return Err(e);
                }
            };

            let (_, _, owa_opt, _) = self.resolve_cdp_endpoints(Some(req));
            let wait_human = !endpoint.is_direct_mock();
            let max_wait = if wait_human {
                Duration::from_secs(180)
            } else {
                Duration::from_secs(4)
            };

            let cap_res = run_cdp_interactive_or_probe(
                endpoint.ws_url(),
                endpoint.cdp_port(),
                owa_opt.as_deref(),
                wait_human,
                max_wait,
                false,
            )
            .await;

            login_guard.disarm();
            let cap = match cap_res {
                Ok(c) => c,
                Err(e) => {
                    session.terminate_browser().await;
                    return Err(e);
                }
            };

            session.last_title = cap.title.clone();
            if let Some(ref orig) = cap.owa_origin {
                session.owa_origin = Some(orig.clone());
            }
            if !cap.headers.is_empty() {
                session.captured_headers = cap.headers.clone();
            }
            if !cap.cookies.is_empty() {
                session.captured_cookies = cap.cookies.clone();
            }
            if cap.is_authenticated {
                session.authenticated_at = Some(Instant::now());
            }

            (cap, wait_human)
        };

        if should_close_window {
            // Gracefully close the visible login window so Chrome flushes Cookies & LocalStorage to disk,
            // allowing subsequent background syncs to run invisibly in headless mode.
            let mut session = session_arc.lock().await;
            session.terminate_browser().await;
        }

        let mut updated_creds = self.ctx.credentials_json.clone();
        if let Some(obj) = updated_creds.as_object_mut() {
            obj.insert("owaAuthenticated".to_string(), json!(true));
            if let Some(ref title) = capture.title {
                obj.insert("lastTitle".to_string(), json!(title));
            }
            if let Some(ref origin) = capture.owa_origin {
                obj.insert("owaOrigin".to_string(), json!(origin));
            }
            if !capture.headers.is_empty() {
                obj.insert("capturedHeaders".to_string(), json!(capture.headers));
            }
            if !capture.cookies.is_empty() {
                obj.insert("capturedCookies".to_string(), json!(capture.cookies));
            }
            if let Some(ref cdp_url) = req.cdp_url {
                obj.insert("cdpUrl".to_string(), json!(cdp_url));
            }
            if let Some(ref cdp_ws) = req.cdp_ws_url {
                obj.insert("cdpWsUrl".to_string(), json!(cdp_ws));
            }
        }
        self.ctx.persist_updated_credentials(&updated_creds).await?;

        Ok(OwaLoginResponse {
            success: true,
            status: "authenticated".to_string(),
            message: format!(
                "OWA browser sign-in verified{}",
                capture
                    .title
                    .as_deref()
                    .filter(|t| !t.trim().is_empty())
                    .map(|t| format!(" ({t})"))
                    .unwrap_or_default()
            ),
            email: Some(self.ctx.email_address.clone()),
        })
    }

    fn parse_owa_service_items(&self, arr: &[Value]) -> Vec<RawEmail> {
        let mut out = Vec::new();
        let batch_anchor = Utc::now();
        for (idx, item) in arr.iter().enumerate() {
            let Some(id) = item["ItemId"]["Id"]
                .as_str()
                .or_else(|| item["Id"].as_str())
                .map(ToString::to_string)
            else {
                continue;
            };
            let subject = item["Subject"]
                .as_str()
                .unwrap_or("(no subject)")
                .to_string();
            let mailbox = &item["From"]["Mailbox"];
            let sender_mb = &item["Sender"]["Mailbox"];
            let from_addr = mailbox["EmailAddress"]
                .as_str()
                .or_else(|| sender_mb["EmailAddress"].as_str())
                .unwrap_or("unknown@unknown")
                .to_ascii_lowercase();
            let from_name = mailbox["Name"]
                .as_str()
                .or_else(|| sender_mb["Name"].as_str())
                .unwrap_or(&from_addr)
                .to_string();

            // Prefer full `Body` / `NormalizedBody` over Exchange's quote-stripped `UniqueBody`
            // so thread history and saved reply drafts retain the quoted previous emails.
            let (raw_body, body_type) = if let Some(v) =
                item["Body"]["Value"].as_str().filter(|s| !s.is_empty())
            {
                (
                    v.to_string(),
                    item["Body"]["BodyType"]
                        .as_str()
                        .unwrap_or("Text")
                        .to_ascii_lowercase(),
                )
            } else if let Some(v) = item["NormalizedBody"]["Value"]
                .as_str()
                .filter(|s| !s.is_empty())
            {
                (
                    v.to_string(),
                    item["NormalizedBody"]["BodyType"]
                        .as_str()
                        .unwrap_or("Text")
                        .to_ascii_lowercase(),
                )
            } else if let Some(v) = item["UniqueBody"]["Value"]
                .as_str()
                .filter(|s| !s.is_empty())
            {
                (
                    v.to_string(),
                    item["UniqueBody"]["BodyType"]
                        .as_str()
                        .unwrap_or("Text")
                        .to_ascii_lowercase(),
                )
            } else {
                (
                    item["Preview"].as_str().unwrap_or("").to_string(),
                    "text".to_string(),
                )
            };

            let (body_html, body_plain) = if body_type == "html"
                || raw_body.contains("<div")
                || raw_body.contains("<html")
                || raw_body.contains("<p")
            {
                (
                    Some(raw_body.clone()),
                    html_email::html_to_clean_text(&raw_body),
                )
            } else {
                (None, raw_body)
            };

            let (received_at, has_real_date) = extract_owa_received_at(item, batch_anchor, idx);
            let is_read = item["IsRead"].as_bool().unwrap_or(false);

            let parse_mb_array = |v: &Value| -> Vec<EmailAddress> {
                v.as_array()
                    .map(|list| {
                        list.iter()
                            .filter_map(|r| {
                                let addr = r["EmailAddress"]
                                    .as_str()
                                    .or_else(|| r["Mailbox"]["EmailAddress"].as_str())?
                                    .to_string();
                                let name = r["Name"]
                                    .as_str()
                                    .or_else(|| r["Mailbox"]["Name"].as_str())
                                    .map(ToString::to_string);
                                Some(EmailAddress { name, address: addr })
                            })
                            .collect()
                    })
                    .unwrap_or_default()
            };

            let to_list = parse_mb_array(&item["ToRecipients"]);
            let cc_list = parse_mb_array(&item["CcRecipients"]);
            let mut headers = BTreeMap::new();
            if !has_real_date {
                headers.insert("x-axiom-fallback-date".to_string(), "1".to_string());
            }

            out.push(RawEmail {
                provider_message_id: id,
                provider_thread_id: item["ConversationId"]["Id"]
                    .as_str()
                    .or_else(|| item["ConversationId"].as_str())
                    .map(ToString::to_string),
                internet_message_id: item["InternetMessageId"].as_str().map(ToString::to_string),
                in_reply_to: item["InReplyTo"].as_str().map(ToString::to_string),
                references: Vec::new(),
                folder_name: item["_axiomFolderName"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("INBOX")
                    .to_string(),
                from_address: from_addr.clone(),
                from_name,
                to: to_list,
                cc: cc_list,
                bcc: Vec::new(),
                reply_to: None,
                list_unsubscribe: None,
                list_unsubscribe_post: None,
                subject,
                body_plain,
                body_html,
                received_at,
                is_read,
                is_starred: false,
                is_sent_by_me: !self.ctx.email_address.is_empty()
                    && from_addr.eq_ignore_ascii_case(self.ctx.email_address.trim()),
                headers,
                attachments: Vec::new(),
            });
        }
        out
    }

    fn parse_owa_items_from_json(&self, val: &Value) -> Vec<RawEmail> {
        if let Some(svc_arr) = val["owaServiceItems"].as_array() {
            return self.parse_owa_service_items(svc_arr);
        }
        if let Some(rm_items) = val["Body"]["ResponseMessages"]["Items"].as_array() {
            let mut combined = Vec::new();
            for rm in rm_items {
                if let Some(rf_items) = rm["RootFolder"]["Items"].as_array() {
                    combined.extend(self.parse_owa_service_items(rf_items));
                } else if let Some(direct_items) = rm["Items"].as_array() {
                    combined.extend(self.parse_owa_service_items(direct_items));
                }
            }
            if !combined.is_empty() {
                return combined;
            }
        }

        let mut out = Vec::new();
        let arr_opt = val["value"]
            .as_array()
            .or_else(|| val["Items"].as_array())
            .or_else(|| val["messages"].as_array());
        let Some(arr) = arr_opt else {
            return out;
        };

        let batch_anchor = Utc::now();
        for (idx, item) in arr.iter().enumerate() {
            let Some(id) = item["Id"]
                .as_str()
                .or_else(|| item["id"].as_str())
                .map(ToString::to_string)
            else {
                continue;
            };
            let subject = item["Subject"]
                .as_str()
                .or_else(|| item["subject"].as_str())
                .unwrap_or("(no subject)")
                .to_string();
            let from_addr = item["From"]["EmailAddress"]["Address"]
                .as_str()
                .or_else(|| item["from"]["emailAddress"]["address"].as_str())
                .or_else(|| item["fromAddress"].as_str())
                .unwrap_or("unknown@unknown")
                .to_ascii_lowercase();
            let from_name = item["From"]["EmailAddress"]["Name"]
                .as_str()
                .or_else(|| item["from"]["emailAddress"]["name"].as_str())
                .or_else(|| item["fromName"].as_str())
                .unwrap_or(&from_addr)
                .to_string();

            let body_content = item["Body"]["Content"]
                .as_str()
                .or_else(|| item["body"]["content"].as_str())
                .or_else(|| item["BodyPreview"].as_str())
                .or_else(|| item["bodyPreview"].as_str())
                .unwrap_or("")
                .to_string();
            let body_type = item["Body"]["ContentType"]
                .as_str()
                .or_else(|| item["body"]["contentType"].as_str())
                .unwrap_or("text")
                .to_ascii_lowercase();
            let (body_html, body_plain) = if body_type == "html" {
                (
                    Some(body_content.clone()),
                    html_email::html_to_clean_text(&body_content),
                )
            } else {
                (None, body_content)
            };

            let (received_at, has_real_date) = extract_owa_received_at(item, batch_anchor, idx);
            let is_read = item["IsRead"]
                .as_bool()
                .or_else(|| item["isRead"].as_bool())
                .unwrap_or(false);

            let parse_rcpts = |v: &Value| -> Vec<EmailAddress> {
                v.as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|r| {
                                let addr = r["EmailAddress"]["Address"]
                                    .as_str()
                                    .or_else(|| r["emailAddress"]["address"].as_str())?
                                    .to_string();
                                let name = r["EmailAddress"]["Name"]
                                    .as_str()
                                    .or_else(|| r["emailAddress"]["name"].as_str())
                                    .map(ToString::to_string);
                                Some(EmailAddress { name, address: addr })
                            })
                            .collect()
                    })
                    .unwrap_or_default()
            };

            let to_list = parse_rcpts(&item["ToRecipients"])
                .into_iter()
                .chain(parse_rcpts(&item["toRecipients"]))
                .collect::<Vec<_>>();
            let cc_list = parse_rcpts(&item["CcRecipients"])
                .into_iter()
                .chain(parse_rcpts(&item["ccRecipients"]))
                .collect::<Vec<_>>();

            let mut attachments = Vec::new();
            if let Some(att_arr) = item["Attachments"]
                .as_array()
                .or_else(|| item["attachments"].as_array())
            {
                for att in att_arr {
                    let Some(att_id) = att["Id"]
                        .as_str()
                        .or_else(|| att["id"].as_str())
                        .map(ToString::to_string)
                    else {
                        continue;
                    };
                    let filename = att["Name"]
                        .as_str()
                        .or_else(|| att["name"].as_str())
                        .unwrap_or("attachment.bin")
                        .to_string();
                    let mime_type = att["ContentType"]
                        .as_str()
                        .or_else(|| att["contentType"].as_str())
                        .unwrap_or("application/octet-stream")
                        .to_string();
                    let content_id = att["ContentId"]
                        .as_str()
                        .or_else(|| att["contentId"].as_str())
                        .map(|s| s.trim_matches(['<', '>']).to_string())
                        .filter(|s| !s.is_empty());
                    let is_inline = att["IsInline"]
                        .as_bool()
                        .or_else(|| att["isInline"].as_bool())
                        .unwrap_or(false);
                    let bytes = att["ContentBytes"]
                        .as_str()
                        .or_else(|| att["contentBytes"].as_str())
                        .and_then(|b64| B64.decode(b64).ok())
                        .unwrap_or_default();

                    attachments.push(RawEmailAttachment {
                        provider_attachment_id: Some(att_id),
                        filename,
                        mime_type,
                        content_id,
                        is_inline,
                        bytes,
                    });
                }
            }

            let mut headers = BTreeMap::new();
            if !has_real_date {
                headers.insert("x-axiom-fallback-date".to_string(), "1".to_string());
            }

            out.push(RawEmail {
                provider_message_id: id,
                provider_thread_id: item["ConversationId"]
                    .as_str()
                    .or_else(|| item["conversationId"].as_str())
                    .map(ToString::to_string),
                internet_message_id: item["InternetMessageId"]
                    .as_str()
                    .or_else(|| item["internetMessageId"].as_str())
                    .map(ToString::to_string),
                in_reply_to: None,
                references: Vec::new(),
                folder_name: "INBOX".to_string(),
                from_address: from_addr.clone(),
                from_name,
                to: to_list,
                cc: cc_list,
                bcc: Vec::new(),
                reply_to: None,
                list_unsubscribe: None,
                list_unsubscribe_post: None,
                subject,
                body_plain,
                body_html,
                received_at,
                is_read,
                is_starred: false,
                is_sent_by_me: !self.ctx.email_address.is_empty()
                    && from_addr.eq_ignore_ascii_case(self.ctx.email_address.trim()),
                headers,
                attachments,
            });
        }
        out
    }
}

#[async_trait]
impl EmailConnector for OwaCdpConnector {
    async fn test_connection(&self) -> AppResult<()> {
        let (ws_opt, http_opt, _, _) = self.resolve_cdp_endpoints(None);
        let has_direct_cdp = ws_opt.is_some() || http_opt.is_some();
        let already_authed =
            self.ctx.credentials_json["owaAuthenticated"].as_bool() == Some(true);

        // When a user clicks "Test Connection / Sign In" on a real browser OWA account that hasn't
        // completed interactive browser login yet, launch a VISIBLE browser window so they can sign in!
        if !has_direct_cdp && !already_authed {
            let _ = self.interactive_login(&OwaLoginRequest::default()).await?;
            return Ok(());
        }

        let profile_key = self.effective_profile_key();
        let session_arc = self.ctx.owa_registry.session_for(&profile_key).await;
        let mut session = session_arc.lock().await;
        let endpoint = self
            .ensure_cdp_endpoint_locked(&mut session, &profile_key, None, true)
            .await?;
        let (_, _, owa_opt, _) = self.resolve_cdp_endpoints(None);
        let _ = run_cdp_interactive_or_probe(
            endpoint.ws_url(),
            endpoint.cdp_port(),
            owa_opt.as_deref(),
            false,
            Duration::from_secs(12),
            false,
        )
        .await?;
        Ok(())
    }

    async fn list_folders(&self) -> AppResult<Vec<MailFolderDto>> {
        Ok(vec![
            MailFolderDto {
                id: "INBOX".to_string(),
                name: "INBOX".to_string(),
                display_name: "Inbox".to_string(),
                total_count: None,
                unread_count: None,
                selectable: true,
            },
            MailFolderDto {
                id: "SentItems".to_string(),
                name: "SentItems".to_string(),
                display_name: "Sent Items".to_string(),
                total_count: None,
                unread_count: None,
                selectable: true,
            },
            MailFolderDto {
                id: "Drafts".to_string(),
                name: "Drafts".to_string(),
                display_name: "Drafts".to_string(),
                total_count: None,
                unread_count: None,
                selectable: true,
            },
            MailFolderDto {
                id: "Archive".to_string(),
                name: "Archive".to_string(),
                display_name: "Archive".to_string(),
                total_count: None,
                unread_count: None,
                selectable: true,
            },
        ])
    }

    async fn sync_delta(
        &self,
        cursor: &Value,
        _initial_sync_days: u32,
        _selected_folders: &[String],
    ) -> AppResult<SyncDeltaResult> {
        let (ws_opt, http_opt, _, _) = self.resolve_cdp_endpoints(None);
        let has_direct_cdp = ws_opt.is_some() || http_opt.is_some();
        let already_authed =
            self.ctx.credentials_json["owaAuthenticated"].as_bool() == Some(true);

        if !has_direct_cdp && !already_authed {
            return Err(AppError::BadRequest(
                "OWA account is not signed in yet — click 'OWA Login' on the account card to sign in with your browser first."
                    .to_string(),
            ));
        }

        let profile_key = self.effective_profile_key();
        let session_arc = self.ctx.owa_registry.session_for(&profile_key).await;

        let capture_res = {
            let mut session = session_arc.lock().await;
            if session
                .login_in_progress
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                return Err(AppError::BadRequest(
                    "Interactive OWA browser login is currently in progress".to_string(),
                ));
            }
            let endpoint = self
                .ensure_cdp_endpoint_locked(&mut session, &profile_key, None, true)
                .await?;
            let (_, _, owa_opt, _) = self.resolve_cdp_endpoints(None);
            let res = run_cdp_interactive_or_probe(
                endpoint.ws_url(),
                endpoint.cdp_port(),
                owa_opt.as_deref(),
                false,
                if endpoint.is_direct_mock() {
                    Duration::from_secs(4)
                } else {
                    Duration::from_secs(32)
                },
                !endpoint.is_direct_mock(),
            )
            .await;

            match res {
                Ok(cap) => {
                    session.last_title = cap.title.clone();
                    if let Some(ref orig) = cap.owa_origin {
                        session.owa_origin = Some(orig.clone());
                    }
                    if !cap.headers.is_empty() {
                        session.captured_headers = cap.headers.clone();
                    }
                    if !cap.cookies.is_empty() {
                        session.captured_cookies = cap.cookies.clone();
                    }
                    Ok(cap)
                }
                Err(e) => {
                    // If session expired back to Microsoft login, mark owaAuthenticated = false
                    // so the 15s scheduler stops spawning headless browsers until the user re-authenticates.
                    if e.to_string().contains("OWA session requires sign-in") {
                        session.terminate_browser().await;
                        let mut updated = self.ctx.credentials_json.clone();
                        if let Some(obj) = updated.as_object_mut() {
                            obj.insert("owaAuthenticated".to_string(), json!(false));
                        }
                        let _ = self.ctx.persist_updated_credentials(&updated).await;
                    }
                    Err(e)
                }
            }
        }?;

        // Persist refreshed headers/cookies if captured during sync
        if !capture_res.headers.is_empty() || !capture_res.cookies.is_empty() {
            let mut updated = self.ctx.credentials_json.clone();
            if let Some(obj) = updated.as_object_mut() {
                if let Some(ref orig) = capture_res.owa_origin {
                    obj.insert("owaOrigin".to_string(), json!(orig));
                }
                if !capture_res.headers.is_empty() {
                    obj.insert("capturedHeaders".to_string(), json!(capture_res.headers));
                }
                if !capture_res.cookies.is_empty() {
                    obj.insert("capturedCookies".to_string(), json!(capture_res.cookies));
                }
            }
            let _ = self.ctx.persist_updated_credentials(&updated).await;
        }

        let mut seen_ids = HashSet::new();
        let mut emails = Vec::new();
        // Process most recent response bodies first so the merged in-page FindItem+GetItem payload
        // always takes precedence over partial passive network-intercepted payloads.
        for body_str in capture_res.response_bodies.iter().rev() {
            if let Ok(val) = serde_json::from_str::<Value>(body_str) {
                for mail in self.parse_owa_items_from_json(&val) {
                    if seen_ids.insert(mail.provider_message_id.clone()) {
                        emails.push(mail);
                    }
                }
            }
        }

        // Also support direct OWA REST API if explicit owaApiBaseUrl or captured Bearer/Cookies exist
        if let Some(api_base) = non_empty(self.ctx.credentials_json["owaApiBaseUrl"].as_str())
            .or_else(|| {
                if emails.is_empty() {
                    capture_res
                        .owa_origin
                        .clone()
                        .or_else(|| self.resolved_api_base())
                } else {
                    None
                }
            })
        {
            let hdrs = self.build_rest_headers(
                Some(&capture_res.headers),
                Some(&capture_res.cookies),
            );
            if hdrs.contains_key(reqwest::header::AUTHORIZATION)
                || hdrs.contains_key(reqwest::header::COOKIE)
            {
                let url = format!(
                    "{}/api/v2.0/me/messages?$top=50&$expand=Attachments($select=Id,Name,ContentType,Size,ContentId,IsInline)",
                    api_base.trim_end_matches('/')
                );
                if let Ok((_, client)) = self
                    .ctx
                    .ssrf
                    .validate_external_or_allowed_url(&url, &env_owa_urls(), Duration::from_secs(20))
                    .await
                {
                    if let Ok(resp) = client.get(&url).headers(hdrs).send().await {
                        if resp.status().is_success() {
                            if let Ok(val) = resp.json::<Value>().await {
                                for mail in self.parse_owa_items_from_json(&val) {
                                    if seen_ids.insert(mail.provider_message_id.clone()) {
                                        emails.push(mail);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        let mut next_cursor = cursor.clone();
        if let Some(obj) = next_cursor.as_object_mut() {
            obj.insert("lastSyncAt".to_string(), json!(now_iso()));
        } else {
            next_cursor = json!({ "lastSyncAt": now_iso() });
        }

        Ok(SyncDeltaResult {
            emails,
            removed_provider_ids: Vec::new(),
            new_cursor: next_cursor,
        })
    }

    async fn fetch_attachment(
        &self,
        provider_message_id: &str,
        provider_attachment_id: &str,
    ) -> AppResult<RawEmailAttachment> {
        let Some(api_base) = self.resolved_api_base() else {
            return Err(AppError::NotFound(
                "Attachment not cached locally and no OWA origin available".to_string(),
            ));
        };
        let hdrs = self.build_rest_headers(None, None);
        if !hdrs.contains_key(reqwest::header::AUTHORIZATION)
            && !hdrs.contains_key(reqwest::header::COOKIE)
        {
            return Err(AppError::NotFound(
                "Attachment not cached locally; run OWA Login first".to_string(),
            ));
        }

        let enc_msg: String =
            url::form_urlencoded::byte_serialize(provider_message_id.as_bytes()).collect();
        let enc_att: String =
            url::form_urlencoded::byte_serialize(provider_attachment_id.as_bytes()).collect();
        let url = format!(
            "{}/api/v2.0/me/messages/{enc_msg}/attachments/{enc_att}",
            api_base.trim_end_matches('/')
        );
        let (_, client) = self
            .ctx
            .ssrf
            .validate_external_or_allowed_url(&url, &env_owa_urls(), Duration::from_secs(25))
            .await?;

        let resp = client
            .get(&url)
            .headers(hdrs)
            .send()
            .await
            .map_err(|_| AppError::BadRequest("OWA attachment download request failed".to_string()))?;
        if !resp.status().is_success() {
            return Err(AppError::NotFound(format!(
                "OWA attachment download returned HTTP {}",
                resp.status()
            )));
        }
        let val: Value = resp
            .json()
            .await
            .map_err(|_| AppError::BadRequest("Invalid OWA attachment JSON".to_string()))?;
        let bytes = val["ContentBytes"]
            .as_str()
            .and_then(|b| B64.decode(b).ok())
            .ok_or_else(|| AppError::NotFound("OWA attachment had no ContentBytes".to_string()))?;

        Ok(RawEmailAttachment {
            provider_attachment_id: Some(provider_attachment_id.to_string()),
            filename: val["Name"]
                .as_str()
                .unwrap_or("attachment.bin")
                .to_string(),
            mime_type: val["ContentType"]
                .as_str()
                .unwrap_or("application/octet-stream")
                .to_string(),
            content_id: val["ContentId"]
                .as_str()
                .map(|s| s.trim_matches(['<', '>']).to_string())
                .filter(|s| !s.is_empty()),
            is_inline: val["IsInline"].as_bool().unwrap_or(false),
            bytes,
        })
    }

    async fn send_message(&self, msg: &OutboundPayload) -> AppResult<Option<String>> {
        if let Some(api_base) = self.resolved_api_base() {
            let hdrs = self.build_rest_headers(None, None);
            if hdrs.contains_key(reqwest::header::AUTHORIZATION)
                || hdrs.contains_key(reqwest::header::COOKIE)
            {
                let base_trimmed = api_base.trim_end_matches('/');
                let html = msg
                    .body_html
                    .clone()
                    .unwrap_or_else(|| html_email::markdown_to_html(&msg.body_plain));
                let reply_only = msg
                    .reply_only_html
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(&html);

                if matches!(msg.mode, ComposeMode::Reply | ComposeMode::ReplyAll)
                    && msg.attachments.is_empty()
                {
                    if let Some(pid) = msg
                        .in_reply_to_provider_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        let action = if msg.mode == ComposeMode::ReplyAll {
                            "replyall"
                        } else {
                            "reply"
                        };
                        let enc_pid: String =
                            url::form_urlencoded::byte_serialize(pid.as_bytes()).collect();
                        let reply_url =
                            format!("{base_trimmed}/api/v2.0/me/messages/{enc_pid}/{action}");
                        if let Ok((_, client)) = self
                            .ctx
                            .ssrf
                            .validate_external_or_allowed_url(
                                &reply_url,
                                &env_owa_urls(),
                                Duration::from_secs(20),
                            )
                            .await
                        {
                            if let Ok(resp) = client
                                .post(&reply_url)
                                .headers(hdrs.clone())
                                .json(&json!({ "Comment": reply_only }))
                                .send()
                                .await
                            {
                                if resp.status().is_success() {
                                    return Ok(None);
                                }
                            }
                        }
                    }
                }

                let url = format!("{base_trimmed}/api/v2.0/me/sendmail");
                if let Ok((_, client)) = self
                    .ctx
                    .ssrf
                    .validate_external_or_allowed_url(&url, &env_owa_urls(), Duration::from_secs(20))
                    .await
                {
                    let payload = json!({
                        "Message": {
                            "Subject": msg.subject,
                            "Body": { "ContentType": "HTML", "Content": html },
                            "ToRecipients": msg.to.iter().map(|r| json!({ "EmailAddress": { "Address": r.address, "Name": r.name } })).collect::<Vec<_>>(),
                            "CcRecipients": msg.cc.iter().map(|r| json!({ "EmailAddress": { "Address": r.address, "Name": r.name } })).collect::<Vec<_>>(),
                            "BccRecipients": msg.bcc.iter().map(|r| json!({ "EmailAddress": { "Address": r.address, "Name": r.name } })).collect::<Vec<_>>(),
                        },
                        "SaveToSentItems": true
                    });
                    if let Ok(resp) = client.post(&url).headers(hdrs).json(&payload).send().await {
                        if resp.status().is_success() {
                            return Ok(None);
                        }
                    }
                }
            }
        }

        // Fallback to authenticated in-page OWA `/owa/service.svc?action=CreateItem` (`SendAndSaveCopy`)
        // for Exchange Online / corporate M365 tenants where `/api/v2.0` is disabled.
        let res = self.create_item_via_cdp(msg, "SendAndSaveCopy").await?;
        Ok(res.provider_draft_id)
    }

    async fn save_draft(&self, msg: &OutboundPayload) -> AppResult<DraftResult> {
        if let Some(api_base) = self.resolved_api_base() {
            let hdrs = self.build_rest_headers(None, None);
            if hdrs.contains_key(reqwest::header::AUTHORIZATION)
                || hdrs.contains_key(reqwest::header::COOKIE)
            {
                let base_trimmed = api_base.trim_end_matches('/');
                let html = msg
                    .body_html
                    .clone()
                    .unwrap_or_else(|| html_email::markdown_to_html(&msg.body_plain));
                let reply_only = msg
                    .reply_only_html
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(&html);

                if matches!(msg.mode, ComposeMode::Reply | ComposeMode::ReplyAll) {
                    if let Some(pid) = msg
                        .in_reply_to_provider_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        let action = if msg.mode == ComposeMode::ReplyAll {
                            "createreplyall"
                        } else {
                            "createreply"
                        };
                        let enc_pid: String =
                            url::form_urlencoded::byte_serialize(pid.as_bytes()).collect();
                        let cr_url =
                            format!("{base_trimmed}/api/v2.0/me/messages/{enc_pid}/{action}");
                        if let Ok((_, client)) = self
                            .ctx
                            .ssrf
                            .validate_external_or_allowed_url(
                                &cr_url,
                                &env_owa_urls(),
                                Duration::from_secs(20),
                            )
                            .await
                        {
                            if let Ok(cr_resp) = client
                                .post(&cr_url)
                                .headers(hdrs.clone())
                                .json(&json!({}))
                                .send()
                                .await
                            {
                                if cr_resp.status().is_success() {
                                    let created: Value = cr_resp.json().await.unwrap_or(Value::Null);
                                    if let Some(draft_id) =
                                        created["Id"].as_str().filter(|s| !s.is_empty())
                                    {
                                        let existing =
                                            created["Body"]["Content"].as_str().unwrap_or("");
                                        let combined = if !existing.trim().is_empty() {
                                            html_email::prepend_html_into_email_body(
                                                reply_only, existing,
                                            )
                                        } else {
                                            html.clone()
                                        };
                                        let enc_did: String = url::form_urlencoded::byte_serialize(
                                            draft_id.as_bytes(),
                                        )
                                        .collect();
                                        let patch_url = format!(
                                            "{base_trimmed}/api/v2.0/me/messages/{enc_did}"
                                        );
                                        let _ = client
                                            .patch(&patch_url)
                                            .headers(hdrs.clone())
                                            .json(&json!({
                                                "Body": { "ContentType": "HTML", "Content": combined }
                                            }))
                                            .send()
                                            .await;
                                        return Ok(DraftResult {
                                            provider_draft_id: Some(draft_id.to_string()),
                                            folder_name: "Drafts".to_string(),
                                        });
                                    }
                                }
                            }
                        }
                    }
                }

                let url = format!("{base_trimmed}/api/v2.0/me/messages");
                if let Ok((_, client)) = self
                    .ctx
                    .ssrf
                    .validate_external_or_allowed_url(&url, &env_owa_urls(), Duration::from_secs(20))
                    .await
                {
                    let payload = json!({
                        "Subject": msg.subject,
                        "Body": { "ContentType": "HTML", "Content": html },
                        "ToRecipients": msg.to.iter().map(|r| json!({ "EmailAddress": { "Address": r.address, "Name": r.name } })).collect::<Vec<_>>(),
                        "CcRecipients": msg.cc.iter().map(|r| json!({ "EmailAddress": { "Address": r.address, "Name": r.name } })).collect::<Vec<_>>(),
                    });
                    if let Ok(resp) = client
                        .post(&url)
                        .headers(hdrs)
                        .json(&payload)
                        .send()
                        .await
                    {
                        if resp.status().is_success() {
                            let val: Value = resp.json().await.unwrap_or(Value::Null);
                            return Ok(DraftResult {
                                provider_draft_id: val["Id"].as_str().map(ToString::to_string),
                                folder_name: "Drafts".to_string(),
                            });
                        }
                    }
                }
            }
        }

        // Fallback to authenticated in-page OWA `/owa/service.svc?action=CreateItem` (`SaveOnly`)
        // for Exchange Online / corporate M365 tenants where `/api/v2.0/me/messages` is disabled.
        self.create_item_via_cdp(msg, "SaveOnly").await
    }

    async fn sync_flags(&self, op: &FlagSyncOp) -> AppResult<()> {
        if let Some(api_base) = self.resolved_api_base() {
            let hdrs = self.build_rest_headers(None, None);
            if hdrs.contains_key(reqwest::header::AUTHORIZATION)
                || hdrs.contains_key(reqwest::header::COOKIE)
            {
                let enc_id: String =
                    url::form_urlencoded::byte_serialize(op.provider_message_id.as_bytes())
                        .collect();
                let url = format!(
                    "{}/api/v2.0/me/messages/{enc_id}",
                    api_base.trim_end_matches('/')
                );
                let (_, client) = self
                    .ctx
                    .ssrf
                    .validate_external_or_allowed_url(&url, &env_owa_urls(), Duration::from_secs(20))
                    .await?;
                if let Some(read) = op.mark_read {
                    let _ = client
                        .patch(&url)
                        .headers(hdrs)
                        .json(&json!({ "IsRead": read }))
                        .send()
                        .await;
                }
            }
        }
        Ok(())
    }
}

impl OwaCdpConnector {
    async fn create_item_via_cdp(
        &self,
        msg: &OutboundPayload,
        disposition: &str,
    ) -> AppResult<DraftResult> {
        let (ws_opt, http_opt, _, _) = self.resolve_cdp_endpoints(None);
        let has_direct_cdp = ws_opt.is_some() || http_opt.is_some();
        let already_authed =
            self.ctx.credentials_json["owaAuthenticated"].as_bool() == Some(true);
        if !has_direct_cdp && !already_authed {
            return Err(AppError::BadRequest(
                "OWA CDP session has no active OWA auth session; run OWA Login first".to_string(),
            ));
        }

        let profile_key = self.effective_profile_key();
        let session_arc = self.ctx.owa_registry.session_for(&profile_key).await;
        let (ws_url, canary_hint) = {
            let mut session = session_arc.lock().await;
            let ep = self
                .ensure_cdp_endpoint_locked(&mut session, &profile_key, None, true)
                .await?;
            let canary = session
                .captured_headers
                .get("x-owa-canary")
                .cloned()
                .or_else(|| {
                    self.ctx.credentials_json["capturedHeaders"]["x-owa-canary"]
                        .as_str()
                        .map(ToString::to_string)
                })
                .unwrap_or_default();
            (ep.ws_url().to_string(), canary)
        };

        let full_html = msg
            .body_html
            .clone()
            .unwrap_or_else(|| html_email::markdown_to_html(&msg.body_plain));
        let reply_only_html = msg
            .reply_only_html
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| full_html.clone());

        let map_exch_addrs = |list: &[EmailAddress]| -> String {
            serde_json::to_string(
                &list
                    .iter()
                    .map(|r| {
                        json!({
                            "__type": "EmailAddress:#Exchange",
                            "Name": r.name.clone().unwrap_or_else(|| r.address.clone()),
                            "EmailAddress": r.address,
                            "RoutingType": "SMTP"
                        })
                    })
                    .collect::<Vec<_>>(),
            )
            .unwrap_or_else(|_| "[]".to_string())
        };
        let to_json = map_exch_addrs(&msg.to);
        let cc_json = map_exch_addrs(&msg.cc);
        let bcc_json = map_exch_addrs(&msg.bcc);
        let subj_json = serde_json::to_string(&msg.subject).unwrap_or_else(|_| "\"\"".to_string());
        let full_html_json =
            serde_json::to_string(&full_html).unwrap_or_else(|_| "\"\"".to_string());
        let reply_only_html_json =
            serde_json::to_string(&reply_only_html).unwrap_or_else(|_| "\"\"".to_string());
        let canary_json =
            serde_json::to_string(&canary_hint).unwrap_or_else(|_| "\"\"".to_string());
        let disp_json = serde_json::to_string(disposition).unwrap_or_else(|_| "\"SaveOnly\"".to_string());
        let saved_folder_id = if disposition == "SendAndSaveCopy" {
            "sentitems"
        } else {
            "drafts"
        };
        let saved_folder_json =
            serde_json::to_string(saved_folder_id).unwrap_or_else(|_| "\"drafts\"".to_string());
        let is_reply = matches!(msg.mode, ComposeMode::Reply | ComposeMode::ReplyAll);
        let reply_type = if msg.mode == ComposeMode::ReplyAll {
            "ReplyAllToItem:#Exchange"
        } else {
            "ReplyToItem:#Exchange"
        };
        let reply_type_json =
            serde_json::to_string(reply_type).unwrap_or_else(|_| "\"ReplyToItem:#Exchange\"".to_string());
        let ref_item_id_json = serde_json::to_string(
            msg.in_reply_to_provider_id
                .as_deref()
                .map(str::trim)
                .unwrap_or(""),
        )
        .unwrap_or_else(|_| "\"\"".to_string());

        let js_expr = format!(
            r#"(async () => {{
                let canary = {canary_json};
                for (const part of String(document.cookie || '').split(';')) {{
                    const eq = part.indexOf('=');
                    if (eq > 0 && part.slice(0, eq).trim().toLowerCase() === 'x-owa-canary') {{
                        canary = decodeURIComponent(part.slice(eq + 1).trim());
                    }}
                }}

                const postOwaService = async (action, reqObj) => {{
                    const hdrs = {{
                        'Accept': 'application/json',
                        'Content-Type': 'application/json; charset=utf-8',
                        'Action': action,
                        'X-OWA-UrlPostData': encodeURIComponent(JSON.stringify(reqObj))
                    }};
                    if (canary) hdrs['X-OWA-Canary'] = canary;
                    const resp = await fetch(`/owa/service.svc?action=${{action}}&app=Mail`, {{
                        method: 'POST',
                        credentials: 'include',
                        headers: hdrs,
                        body: JSON.stringify(reqObj)
                    }});
                    if (!resp.ok) {{
                        return {{ ok: false, error: 'HTTP ' + resp.status }};
                    }}
                    const data = await resp.json();
                    const rm = ((((data || {{}}).Body || {{}}).ResponseMessages || {{}}).Items || [])[0] || {{}};
                    if (rm.ResponseClass && rm.ResponseClass !== 'Success') {{
                        return {{ ok: false, error: rm.MessageText || rm.ResponseCode || (action + ' failed') }};
                    }}
                    return {{ ok: true, rm }};
                }};

                const isReply = {is_reply};
                const refItemId = {ref_item_id_json};

                // 1. For replies, resolve {{ Id, ChangeKey }} via GetItem and invoke native Exchange
                // ReplyToItem:#Exchange / ReplyAllToItem:#Exchange so Exchange threads the draft/reply
                // natively and preserves the full server-side original HTML + inline CID images.
                if (isReply && refItemId) {{
                    try {{
                        const getReq = {{
                            __type: 'GetItemJsonRequest:#Exchange',
                            Header: {{
                                __type: 'JsonRequestHeaders:#Exchange',
                                RequestServerVersion: 'V2018_01_08'
                            }},
                            Body: {{
                                __type: 'GetItemRequest:#Exchange',
                                ItemShape: {{
                                    __type: 'ItemResponseShape:#Exchange',
                                    BaseShape: 'IdOnly'
                                }},
                                ItemIds: [
                                    {{ __type: 'ItemId:#Exchange', Id: refItemId }}
                                ]
                            }}
                        }};
                        const gRes = await postOwaService('GetItem', getReq);
                        const gItem = (gRes.ok && gRes.rm && Array.isArray(gRes.rm.Items)) ? (gRes.rm.Items[0] || {{}}) : {{}};
                        if (gItem.ItemId && gItem.ItemId.Id && gItem.ItemId.ChangeKey) {{
                            const replyReq = {{
                                __type: 'CreateItemJsonRequest:#Exchange',
                                Header: {{
                                    __type: 'JsonRequestHeaders:#Exchange',
                                    RequestServerVersion: 'V2018_01_08'
                                }},
                                Body: {{
                                    __type: 'CreateItemRequest:#Exchange',
                                    MessageDisposition: {disp_json},
                                    SavedItemFolderId: {{
                                        __type: 'TargetFolderId:#Exchange',
                                        BaseFolderId: {{ __type: 'DistinguishedFolderId:#Exchange', Id: {saved_folder_json} }}
                                    }},
                                    Items: [
                                        {{
                                            __type: {reply_type_json},
                                            ReferenceItemId: {{
                                                __type: 'ItemId:#Exchange',
                                                Id: gItem.ItemId.Id,
                                                ChangeKey: gItem.ItemId.ChangeKey
                                            }},
                                            NewBodyContent: {{
                                                __type: 'BodyContentType:#Exchange',
                                                BodyType: 'HTML',
                                                Value: {reply_only_html_json}
                                            }}
                                        }}
                                    ]
                                }}
                            }};
                            const rRes = await postOwaService('CreateItem', replyReq);
                            if (rRes.ok) {{
                                const rItem = (rRes.rm && Array.isArray(rRes.rm.Items)) ? (rRes.rm.Items[0] || {{}}) : {{}};
                                const rId = (rItem.ItemId && rItem.ItemId.Id) ? rItem.ItemId.Id : null;
                                return JSON.stringify({{ ok: true, id: rId }});
                            }}
                        }}
                    }} catch (_) {{}}
                }}

                // 2. Standalone compose / forward (or fallback when ReferenceItemId is unavailable),
                // using fullHtml (which already includes the quoted previous email on replies).
                const createReq = {{
                    __type: 'CreateItemJsonRequest:#Exchange',
                    Header: {{
                        __type: 'JsonRequestHeaders:#Exchange',
                        RequestServerVersion: 'V2018_01_08'
                    }},
                    Body: {{
                        __type: 'CreateItemRequest:#Exchange',
                        MessageDisposition: {disp_json},
                        SavedItemFolderId: {{
                            __type: 'TargetFolderId:#Exchange',
                            BaseFolderId: {{ __type: 'DistinguishedFolderId:#Exchange', Id: {saved_folder_json} }}
                        }},
                        Items: [
                            {{
                                __type: 'Message:#Exchange',
                                Subject: {subj_json},
                                Body: {{
                                    __type: 'BodyContentType:#Exchange',
                                    BodyType: 'HTML',
                                    Value: {full_html_json}
                                }},
                                ToRecipients: {to_json},
                                CcRecipients: {cc_json},
                                BccRecipients: {bcc_json}
                            }}
                        ]
                    }}
                }};
                const cRes = await postOwaService('CreateItem', createReq);
                if (!cRes.ok) {{
                    return JSON.stringify({{ ok: false, error: cRes.error || 'CreateItem failed' }});
                }}
                const item = (cRes.rm && Array.isArray(cRes.rm.Items)) ? (cRes.rm.Items[0] || {{}}) : {{}};
                const id = (item.ItemId && item.ItemId.Id) ? item.ItemId.Id : null;
                return JSON.stringify({{ ok: true, id }});
            }})()"#
        );

        let (mut ws_stream, _) = tokio_tungstenite::connect_async(&ws_url)
            .await
            .map_err(|e| AppError::BadRequest(format!("OWA CDP connect failed: {e}")))?;

        let enable_cmd = json!({ "id": 1, "method": "Runtime.enable", "params": {} }).to_string();
        let _ = ws_stream.send(WsMessage::Text(enable_cmd.into())).await;

        let eval_cmd = json!({
            "id": 2,
            "method": "Runtime.evaluate",
            "params": {
                "expression": js_expr,
                "awaitPromise": true,
                "returnByValue": true
            }
        })
        .to_string();
        ws_stream
            .send(WsMessage::Text(eval_cmd.into()))
            .await
            .map_err(|e| AppError::BadRequest(format!("OWA CDP evaluate failed: {e}")))?;

        let deadline = Instant::now() + Duration::from_secs(20);
        let mut raw_res: Option<String> = None;
        while Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(500), ws_stream.next()).await {
                Ok(Some(Ok(WsMessage::Text(txt)))) => {
                    if let Ok(msg_val) = serde_json::from_str::<Value>(&txt) {
                        if msg_val["id"].as_u64() == Some(2) {
                            raw_res = msg_val["result"]["result"]["value"]
                                .as_str()
                                .map(ToString::to_string);
                            break;
                        }
                    }
                }
                Ok(Some(Ok(WsMessage::Close(_)))) | Ok(None) | Ok(Some(Err(_))) => break,
                _ => {}
            }
        }
        let _ = ws_stream.close(None).await;

        let Some(res_json) = raw_res else {
            return Err(AppError::BadRequest(
                "OWA CreateItem call did not return a result; verify OWA Login is active"
                    .to_string(),
            ));
        };
        let parsed: Value = serde_json::from_str(&res_json).unwrap_or(Value::Null);
        if parsed["ok"].as_bool() == Some(true) {
            Ok(DraftResult {
                provider_draft_id: parsed["id"].as_str().map(ToString::to_string),
                folder_name: if disposition == "SendAndSaveCopy" {
                    "SentItems".to_string()
                } else {
                    "Drafts".to_string()
                },
            })
        } else {
            let err = parsed["error"]
                .as_str()
                .unwrap_or("OWA CreateItem operation failed");
            Err(AppError::BadRequest(format!("Failed OWA mail operation: {err}")))
        }
    }
}

fn extract_owa_received_at(
    item: &Value,
    batch_anchor: chrono::DateTime<Utc>,
    idx: usize,
) -> (String, bool) {
    const DATE_KEYS: &[&str] = &[
        "DateTimeReceived",
        "ReceivedDateTime",
        "receivedDateTime",
        "ReceivedOrRenewTime",
        "receivedOrRenewTime",
        "LastDeliveryTime",
        "lastDeliveryTime",
        "DateTimeSent",
        "SentDateTime",
        "sentDateTime",
        "DateTimeCreated",
        "CreatedDateTime",
        "createdDateTime",
        "LastModifiedTime",
        "lastModifiedDateTime",
    ];

    for key in DATE_KEYS {
        let v = &item[*key];
        if let Some(s) = v.as_str() {
            if let Some(norm) = normalize_email_timestamp(s) {
                return (norm, true);
            }
        } else if let Some(n) = v.as_i64() {
            if let Some(norm) = normalize_email_timestamp(&n.to_string()) {
                return (norm, true);
            }
        }
    }

    // Preserve provider ordering (index 0 = newest) if a mock/malformed item omits all date fields
    let fallback = (batch_anchor - ChronoDuration::milliseconds(idx as i64))
        .to_rfc3339_opts(SecondsFormat::Millis, true);
    (fallback, false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::ws::{Message as AxumWsMsg, WebSocketUpgrade};
    use axum::routing::get;
    use axum::{Json, Router};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn init_test_tls() {
        #[cfg(not(windows))]
        #[allow(deprecated)]
        {
            let _ = rustls::crypto::ring::default_provider().install_default();
        }
    }

    #[test]
    fn select_best_page_ws_skips_edge_internal_targets_and_prioritizes_owa() {
        let edge_only = vec![
            json!({ "type": "page", "url": "edge://welcome/", "webSocketDebuggerUrl": "ws://127.0.0.1:9222/devtools/page/1" }),
            json!({ "type": "page", "url": "edge://sidebar-app/", "webSocketDebuggerUrl": "ws://127.0.0.1:9222/devtools/page/2" }),
            json!({ "type": "page", "url": "chrome-untrusted://edge-hub/", "webSocketDebuggerUrl": "ws://127.0.0.1:9222/devtools/page/3" }),
            json!({ "type": "page", "url": "extension://abc/bg.html", "webSocketDebuggerUrl": "ws://127.0.0.1:9222/devtools/page/4" }),
        ];
        assert_eq!(
            select_best_page_ws_from_targets(&edge_only, "https://outlook.office.com/mail/", true),
            None,
            "internal edge://, chrome-untrusted://, and extension:// targets must never be selected"
        );

        let mixed = vec![
            json!({ "type": "page", "url": "edge://welcome/", "webSocketDebuggerUrl": "ws://127.0.0.1:9222/devtools/page/fre" }),
            json!({ "type": "page", "url": "about:blank", "webSocketDebuggerUrl": "ws://127.0.0.1:9222/devtools/page/blank" }),
            json!({ "type": "page", "url": "https://login.microsoftonline.com/common/oauth2/v2.0/authorize", "webSocketDebuggerUrl": "ws://127.0.0.1:9222/devtools/page/sso" }),
            json!({ "type": "page", "url": "https://outlook.cloud.microsoft/mail/0/inbox", "webSocketDebuggerUrl": "ws://127.0.0.1:9222/devtools/page/owa" }),
        ];
        assert_eq!(
            select_best_page_ws_from_targets(&mixed, "https://outlook.office.com/mail/", false)
                .as_deref(),
            Some("ws://127.0.0.1:9222/devtools/page/owa")
        );
    }

    #[tokio::test]
    async fn resolve_local_page_ws_skips_edge_internal_targets_during_cold_start() {
        init_test_tls();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_c = hits.clone();

        let app = Router::new().route(
            "/json/list",
            get(move || {
                let hits_c = hits_c.clone();
                async move {
                    let n = hits_c.fetch_add(1, Ordering::SeqCst);
                    if n < 2 {
                        // Exact Windows Microsoft Edge cold-start behavior: internal edge:// targets
                        // appear before the outlook.office.com tab commits.
                        Json(json!([
                            {
                                "id": "edge-fre",
                                "type": "page",
                                "url": "edge://welcome/",
                                "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/page/edge-fre")
                            },
                            {
                                "id": "edge-sidebar",
                                "type": "page",
                                "url": "chrome-untrusted://edge-hub-apps/",
                                "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/page/edge-sidebar")
                            }
                        ]))
                    } else {
                        Json(json!([
                            {
                                "id": "edge-fre",
                                "type": "page",
                                "url": "edge://welcome/",
                                "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/page/edge-fre")
                            },
                            {
                                "id": "owa-1",
                                "type": "page",
                                "url": "https://outlook.office.com/mail/",
                                "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/page/owa-1")
                            }
                        ]))
                    }
                }
            }),
        );

        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let ws = resolve_local_page_ws_url(port, "https://outlook.office.com/mail/")
            .await
            .unwrap();
        srv.abort();

        assert_eq!(
            ws,
            format!("ws://127.0.0.1:{port}/devtools/page/owa-1"),
            "must skip edge:// and chrome-untrusted:// targets and wait for the real OWA page"
        );
    }

    #[tokio::test]
    async fn interactive_login_survives_edge_coop_target_close_and_reattaches() {
        init_test_tls();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let stage = Arc::new(AtomicUsize::new(0));
        let stage_list = stage.clone();
        let stage_t1 = stage.clone();

        let app = Router::new()
            .route(
                "/json/version",
                get(move || async move {
                    Json(json!({
                        "Browser": "Edg/144.0.0.0",
                        "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/browser/1")
                    }))
                }),
            )
            .route(
                "/json/list",
                get(move || {
                    let stage_list = stage_list.clone();
                    async move {
                        if stage_list.load(Ordering::SeqCst) == 0 {
                            Json(json!([{
                                "id": "t1",
                                "type": "page",
                                "url": "https://login.microsoftonline.com/common/oauth2/v2.0/authorize",
                                "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/page/t1")
                            }]))
                        } else {
                            Json(json!([{
                                "id": "t2",
                                "type": "page",
                                "url": "https://outlook.office.com/mail/0/inbox",
                                "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/page/t2")
                            }]))
                        }
                    }
                }),
            )
            .route(
                "/devtools/page/t1",
                get(move |ws: WebSocketUpgrade| {
                    let stage_t1 = stage_t1.clone();
                    async move {
                        ws.on_upgrade(move |mut socket| async move {
                            while let Some(Ok(AxumWsMsg::Text(txt))) = socket.recv().await {
                                let req: Value = serde_json::from_str(&txt).unwrap_or(Value::Null);
                                let id = req["id"].as_u64().unwrap_or(0);
                                let method = req["method"].as_str().unwrap_or("");
                                if method == "Runtime.evaluate" {
                                    let probe = json!({
                                        "href": "https://login.microsoftonline.com/common/oauth2/v2.0/authorize",
                                        "host": "login.microsoftonline.com",
                                        "title": "Sign in to your account",
                                        "isLogin": true,
                                        "hasMailboxDom": false,
                                        "canary": ""
                                    })
                                    .to_string();
                                    let _ = socket
                                        .send(AxumWsMsg::Text(
                                            json!({
                                                "id": id,
                                                "result": { "result": { "value": probe } }
                                            })
                                            .to_string()
                                            .into(),
                                        ))
                                        .await;
                                    // Simulate Edge COOP / SSO target swap: t1 closes while t2 opens OWA inbox!
                                    stage_t1.store(1, Ordering::SeqCst);
                                    let _ = socket.close().await;
                                    break;
                                } else {
                                    let _ = socket
                                        .send(AxumWsMsg::Text(
                                            json!({ "id": id, "result": {} }).to_string().into(),
                                        ))
                                        .await;
                                }
                            }
                        })
                    }
                }),
            )
            .route(
                "/devtools/page/t2",
                get(move |ws: WebSocketUpgrade| async move {
                    ws.on_upgrade(move |mut socket| async move {
                        while let Some(Ok(AxumWsMsg::Text(txt))) = socket.recv().await {
                            let req: Value = serde_json::from_str(&txt).unwrap_or(Value::Null);
                            let id = req["id"].as_u64().unwrap_or(0);
                            let method = req["method"].as_str().unwrap_or("");
                            if method == "Runtime.evaluate" {
                                let probe = json!({
                                    "href": "https://outlook.office.com/mail/0/inbox",
                                    "host": "outlook.office.com",
                                    "title": "Mail - User - Outlook",
                                    "isLogin": false,
                                    "hasMailboxDom": true,
                                    "canary": "edge-canary-123"
                                })
                                .to_string();
                                let _ = socket
                                    .send(AxumWsMsg::Text(
                                        json!({
                                            "id": id,
                                            "result": { "result": { "value": probe } }
                                        })
                                        .to_string()
                                        .into(),
                                    ))
                                    .await;
                            } else if method == "Network.getAllCookies" {
                                let _ = socket
                                    .send(AxumWsMsg::Text(
                                        json!({
                                            "id": id,
                                            "result": {
                                                "cookies": [
                                                    { "name": "X-OWA-CANARY", "value": "edge-canary-123" }
                                                ]
                                            }
                                        })
                                        .to_string()
                                        .into(),
                                    ))
                                    .await;
                            } else {
                                let _ = socket
                                    .send(AxumWsMsg::Text(
                                        json!({ "id": id, "result": {} }).to_string().into(),
                                    ))
                                    .await;
                            }
                        }
                    })
                }),
            );

        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let ws_t1 = format!("ws://127.0.0.1:{port}/devtools/page/t1");
        let res = run_cdp_interactive_or_probe(
            &ws_t1,
            Some(port),
            Some("https://outlook.office.com/mail/"),
            true,
            Duration::from_secs(10),
            false,
        )
        .await;
        srv.abort();

        let cap = res.expect("must re-attach to t2 after Edge target swap instead of failing with browser closed");
        assert!(cap.is_authenticated);
        assert_eq!(cap.owa_origin.as_deref(), Some("https://outlook.office.com"));
        assert_eq!(
            cap.headers.get("x-owa-canary").map(String::as_str),
            Some("edge-canary-123")
        );
    }

    #[tokio::test]
    async fn interactive_login_switches_to_new_owa_tab_even_when_old_tab_stays_open() {
        init_test_tls();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let app = Router::new()
            .route(
                "/json/list",
                get(move || async move {
                    Json(json!([
                        {
                            "id": "t1",
                            "type": "page",
                            "url": "about:blank",
                            "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/page/t1")
                        },
                        {
                            "id": "t2",
                            "type": "page",
                            "url": "https://outlook.office.com/mail/0/inbox",
                            "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/page/t2")
                        }
                    ]))
                }),
            )
            .route(
                "/devtools/page/t1",
                get(move |ws: WebSocketUpgrade| async move {
                    ws.on_upgrade(move |mut socket| async move {
                        while let Some(Ok(AxumWsMsg::Text(txt))) = socket.recv().await {
                            let req: Value = serde_json::from_str(&txt).unwrap_or(Value::Null);
                            let id = req["id"].as_u64().unwrap_or(0);
                            let method = req["method"].as_str().unwrap_or("");
                            if method == "Runtime.evaluate" {
                                let probe = json!({
                                    "href": "about:blank",
                                    "host": "",
                                    "title": "",
                                    "isLogin": false,
                                    "hasMailboxDom": false,
                                    "canary": ""
                                })
                                .to_string();
                                let _ = socket
                                    .send(AxumWsMsg::Text(
                                        json!({
                                            "id": id,
                                            "result": { "result": { "value": probe } }
                                        })
                                        .to_string()
                                        .into(),
                                    ))
                                    .await;
                            } else {
                                let _ = socket
                                    .send(AxumWsMsg::Text(
                                        json!({ "id": id, "result": {} }).to_string().into(),
                                    ))
                                    .await;
                            }
                        }
                    })
                }),
            )
            .route(
                "/devtools/page/t2",
                get(move |ws: WebSocketUpgrade| async move {
                    ws.on_upgrade(move |mut socket| async move {
                        while let Some(Ok(AxumWsMsg::Text(txt))) = socket.recv().await {
                            let req: Value = serde_json::from_str(&txt).unwrap_or(Value::Null);
                            let id = req["id"].as_u64().unwrap_or(0);
                            let method = req["method"].as_str().unwrap_or("");
                            if method == "Runtime.evaluate" {
                                let probe = json!({
                                    "href": "https://outlook.office.com/mail/0/inbox",
                                    "host": "outlook.office.com",
                                    "title": "Mail - Outlook",
                                    "isLogin": false,
                                    "hasMailboxDom": true,
                                    "canary": "tab2-canary"
                                })
                                .to_string();
                                let _ = socket
                                    .send(AxumWsMsg::Text(
                                        json!({
                                            "id": id,
                                            "result": { "result": { "value": probe } }
                                        })
                                        .to_string()
                                        .into(),
                                    ))
                                    .await;
                            } else if method == "Network.getAllCookies" {
                                let _ = socket
                                    .send(AxumWsMsg::Text(
                                        json!({
                                            "id": id,
                                            "result": {
                                                "cookies": [{ "name": "X-OWA-CANARY", "value": "tab2-canary" }]
                                            }
                                        })
                                        .to_string()
                                        .into(),
                                    ))
                                    .await;
                            } else {
                                let _ = socket
                                    .send(AxumWsMsg::Text(
                                        json!({ "id": id, "result": {} }).to_string().into(),
                                    ))
                                    .await;
                            }
                        }
                    })
                }),
            );

        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let ws_t1 = format!("ws://127.0.0.1:{port}/devtools/page/t1");
        let res = run_cdp_interactive_or_probe(
            &ws_t1,
            Some(port),
            Some("https://outlook.office.com/mail/"),
            true,
            Duration::from_secs(10),
            false,
        )
        .await;
        srv.abort();

        let cap = res.expect("must switch to authenticated OWA tab t2 even if t1 stays open on about:blank");
        assert!(cap.is_authenticated);
        assert_eq!(cap.headers.get("x-owa-canary").map(String::as_str), Some("tab2-canary"));
    }

    #[tokio::test]
    async fn interactive_login_errors_promptly_when_browser_actually_closes() {
        init_test_tls();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let shutdown_tx = Arc::new(std::sync::Mutex::new(Some(shutdown_tx)));

        let app = Router::new().route(
            "/devtools/page/t1",
            get(move |ws: WebSocketUpgrade| {
                let shutdown_tx = shutdown_tx.clone();
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        let _ = socket.close().await;
                        if let Some(tx) = shutdown_tx.lock().unwrap().take() {
                            let _ = tx.send(());
                        }
                    })
                }
            }),
        );

        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    let _ = shutdown_rx.await;
                })
                .await;
        });

        let started = Instant::now();
        let ws_t1 = format!("ws://127.0.0.1:{port}/devtools/page/t1");
        let err = run_cdp_interactive_or_probe(
            &ws_t1,
            Some(port),
            Some("https://outlook.office.com/mail/"),
            true,
            Duration::from_secs(30),
            false,
        )
        .await
        .err()
        .expect("must error when browser genuinely exits");
        srv.abort();

        assert!(
            err.to_string().contains("Browser window was closed"),
            "unexpected error: {err}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(8),
            "should fail promptly after browser closes, took {:?}",
            started.elapsed()
        );
    }
}
