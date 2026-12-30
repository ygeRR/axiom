use crate::db::now_iso;
use crate::error::{AppError, AppResult};
use crate::routes::i18n::parse_pack_bytes;
use axiom_shared::{app_version_tag, ApplyUpdateRequest, UpdateStatusDto, APP_VERSION};
use futures_util::StreamExt;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::cmp::Ordering;
use std::collections::HashMap;
use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;
use url::Url;
use uuid::Uuid;

const DEFAULT_REPO_SLUG: &str = "ygeRR/axiom";
const DEFAULT_API_BASE_URL: &str = "https://api.github.com";
const DEFAULT_RAW_BASE_URL: &str = "https://raw.githubusercontent.com";
const DEFAULT_WEB_BASE_URL: &str = "https://github.com";
const DEFAULT_MIN_BINARY_BYTES: u64 = 1024 * 1024; // 1 MiB
const DEFAULT_MAX_BINARY_BYTES: u64 = 250 * 1024 * 1024; // 250 MiB
const CACHE_TTL: Duration = Duration::from_secs(15 * 60);

const ALLOWED_GITHUB_HOSTS: &[&str] = &[
    "api.github.com",
    "github.com",
    "raw.githubusercontent.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
    "codeload.github.com",
];

#[derive(Debug, Clone)]
pub struct UpdaterConfig {
    pub repo_slug: String,
    pub api_base_url: String,
    pub raw_base_url: String,
    pub web_base_url: String,
    pub current_version: String,
    pub target_exe_path: Option<PathBuf>,
    pub target_os: String,
    pub target_arch: String,
    pub min_binary_bytes: u64,
    pub max_binary_bytes: u64,
    pub allow_loopback_http: bool,
    pub is_cargo_debug_build: bool,
}

impl Default for UpdaterConfig {
    fn default() -> Self {
        let exe = std::env::current_exe().ok();
        let is_debug = exe
            .as_deref()
            .map(detect_cargo_debug_build_path)
            .unwrap_or(false);
        Self {
            repo_slug: DEFAULT_REPO_SLUG.to_string(),
            api_base_url: DEFAULT_API_BASE_URL.to_string(),
            raw_base_url: DEFAULT_RAW_BASE_URL.to_string(),
            web_base_url: DEFAULT_WEB_BASE_URL.to_string(),
            current_version: app_version_tag(),
            target_exe_path: exe,
            target_os: std::env::consts::OS.to_string(),
            target_arch: std::env::consts::ARCH.to_string(),
            min_binary_bytes: DEFAULT_MIN_BINARY_BYTES,
            max_binary_bytes: DEFAULT_MAX_BINARY_BYTES,
            allow_loopback_http: false,
            is_cargo_debug_build: is_debug,
        }
    }
}

impl UpdaterConfig {
    pub fn for_testing(base_url: &str, target_exe_path: PathBuf) -> Self {
        let trimmed = base_url.trim_end_matches('/').to_string();
        Self {
            repo_slug: DEFAULT_REPO_SLUG.to_string(),
            api_base_url: format!("{trimmed}/api"),
            raw_base_url: format!("{trimmed}/raw"),
            web_base_url: trimmed,
            current_version: app_version_tag(),
            target_exe_path: Some(target_exe_path),
            target_os: std::env::consts::OS.to_string(),
            target_arch: std::env::consts::ARCH.to_string(),
            min_binary_bytes: 64,
            max_binary_bytes: DEFAULT_MAX_BINARY_BYTES,
            allow_loopback_http: true,
            is_cargo_debug_build: false,
        }
    }
}

fn detect_cargo_debug_build_path(exe_path: &Path) -> bool {
    let comps: Vec<String> = exe_path
        .components()
        .map(|c| c.as_os_str().to_string_lossy().to_ascii_lowercase())
        .collect();
    for win in comps.windows(2) {
        if win[0] == "target" && win[1] == "debug" {
            return true;
        }
    }
    false
}

pub fn old_executable_backup_path(exe_path: &Path) -> PathBuf {
    let mut os: OsString = exe_path.as_os_str().to_os_string();
    os.push(".old");
    PathBuf::from(os)
}

pub fn cleanup_stale_old_executable_opt(exe_path: Option<&Path>) {
    let Some(exe) = exe_path else {
        return;
    };
    let old_path = old_executable_backup_path(exe);
    if old_path.is_file() {
        match std::fs::remove_file(&old_path) {
            Ok(()) => {
                tracing::info!(
                    path = %old_path.display(),
                    "Removed previous pre-update executable backup (.old)"
                );
            }
            Err(err) => {
                tracing::debug!(
                    %err,
                    path = %old_path.display(),
                    "Could not remove previous .old executable backup yet"
                );
            }
        }
    }
}

pub fn is_allowed_update_url(url: &Url, allow_loopback_http: bool) -> bool {
    if !url.username().is_empty() || url.password().is_some() {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    let host_lower = host.to_ascii_lowercase();

    if allow_loopback_http
        && matches!(url.scheme(), "http" | "https")
        && matches!(
            host_lower.as_str(),
            "127.0.0.1" | "::1" | "[::1]" | "localhost"
        )
    {
        return true;
    }

    if url.scheme() != "https" {
        return false;
    }

    ALLOWED_GITHUB_HOSTS.contains(&host_lower.as_str())
}

fn validate_update_url_str(raw: &str, allow_loopback_http: bool) -> AppResult<Url> {
    let parsed = Url::parse(raw)
        .map_err(|e| AppError::BadGateway(format!("Invalid update URL '{raw}': {e}")))?;
    if !is_allowed_update_url(&parsed, allow_loopback_http) {
        return Err(AppError::SsrfBlocked(format!(
            "Blocked untrusted update URL host or scheme: {}",
            parsed.host_str().unwrap_or("<none>")
        )));
    }
    Ok(parsed)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SuffixToken {
    Num(u64),
    Alpha(String),
}

impl Ord for SuffixToken {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Num(a), Self::Num(b)) => a.cmp(b),
            (Self::Alpha(a), Self::Alpha(b)) => a.cmp(b),
            (Self::Num(_), Self::Alpha(_)) => Ordering::Greater,
            (Self::Alpha(_), Self::Num(_)) => Ordering::Less,
        }
    }
}

impl PartialOrd for SuffixToken {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct ParsedVersionTag {
    major: u64,
    minor: u64,
    patch: u64,
    // 1 = alpha, 2 = beta, 3 = rc, 4 = stable release, 5 = post-release hotfix (-bugfix/-hotfix/-patch)
    stage: u8,
    tokens: Vec<SuffixToken>,
}

fn tokenize_suffix_remainder(rem: &str) -> Vec<SuffixToken> {
    let mut out = Vec::new();
    let mut current_alpha = String::new();
    let mut current_digits = String::new();

    let flush = |alpha: &mut String, digits: &mut String, out: &mut Vec<SuffixToken>| {
        if !alpha.is_empty() {
            out.push(SuffixToken::Alpha(std::mem::take(alpha)));
        }
        if !digits.is_empty() {
            if let Ok(n) = digits.parse::<u64>() {
                out.push(SuffixToken::Num(n));
            }
            digits.clear();
        }
    };

    for ch in rem.chars() {
        if ch.is_ascii_digit() {
            if !current_alpha.is_empty() {
                out.push(SuffixToken::Alpha(std::mem::take(&mut current_alpha)));
            }
            current_digits.push(ch);
        } else if ch.is_ascii_alphabetic() {
            if !current_digits.is_empty() {
                if let Ok(n) = current_digits.parse::<u64>() {
                    out.push(SuffixToken::Num(n));
                }
                current_digits.clear();
            }
            current_alpha.push(ch.to_ascii_lowercase());
        } else {
            flush(&mut current_alpha, &mut current_digits, &mut out);
        }
    }
    flush(&mut current_alpha, &mut current_digits, &mut out);
    out
}

fn parse_version_tag(tag: &str) -> Option<ParsedVersionTag> {
    let trimmed = tag.trim().trim_start_matches(['v', 'V']);
    if trimmed.is_empty() {
        return None;
    }
    let (core, suffix_opt) = match trimmed.split_once('-') {
        Some((c, s)) => (c, Some(s)),
        None => (trimmed, None),
    };
    let mut parts = core.split('.');
    let major: u64 = parts.next()?.parse().ok()?;
    let minor: u64 = parts.next().unwrap_or("0").parse().ok()?;
    let patch: u64 = parts.next().unwrap_or("0").parse().ok()?;
    if parts.next().is_some() {
        return None;
    }

    let (stage, tokens) = match suffix_opt {
        None => (4, Vec::new()),
        Some(raw_suffix) => {
            let lower = raw_suffix.trim().to_ascii_lowercase();
            if let Some(rest) = lower.strip_prefix("alpha") {
                (1, tokenize_suffix_remainder(rest))
            } else if let Some(rest) = lower.strip_prefix("beta") {
                (2, tokenize_suffix_remainder(rest))
            } else if let Some(rest) = lower.strip_prefix("rc") {
                (3, tokenize_suffix_remainder(rest))
            } else if lower.starts_with("bugfix")
                || lower.starts_with("hotfix")
                || lower.starts_with("patch")
            {
                (5, tokenize_suffix_remainder(&lower))
            } else {
                (0, tokenize_suffix_remainder(&lower))
            }
        }
    };

    Some(ParsedVersionTag {
        major,
        minor,
        patch,
        stage,
        tokens,
    })
}

pub fn compare_version_tags(a: &str, b: &str) -> Ordering {
    match (parse_version_tag(a), parse_version_tag(b)) {
        (Some(pa), Some(pb)) => pa.cmp(&pb),
        (Some(_), None) => Ordering::Greater,
        (None, Some(_)) => Ordering::Less,
        (None, None) => a.cmp(b),
    }
}

pub fn parse_sha256sums(text: &str) -> Vec<(String, String)> {
    let mut entries = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut iter = trimmed.split_whitespace();
        let Some(hash_raw) = iter.next() else {
            continue;
        };
        let rest = trimmed[hash_raw.len()..].trim_start();
        let filename = rest.strip_prefix('*').unwrap_or(rest).trim();
        if hash_raw.len() != 64 || !hash_raw.chars().all(|c| c.is_ascii_hexdigit()) {
            continue;
        }
        if filename.is_empty()
            || filename.contains('/')
            || filename.contains('\\')
            || filename.contains("..")
        {
            continue;
        }
        entries.push((hash_raw.to_ascii_lowercase(), filename.to_string()));
    }
    entries
}

pub fn select_platform_binary_asset(
    sums: &[(String, String)],
    os: &str,
    arch: &str,
) -> Option<(String, String)> {
    let suffixes: &[&str] = match (os, arch) {
        ("linux", "x86_64") => &["-linux-x86_64"],
        ("linux", "aarch64") => &["-linux-aarch64", "-linux-arm64"],
        ("windows", "x86_64") => &["-windows-x86_64.exe"],
        ("windows", "aarch64") => &["-windows-aarch64.exe", "-windows-arm64.exe"],
        ("macos", "aarch64") => &["-macos-aarch64", "-darwin-arm64", "-macos-arm64"],
        ("macos", "x86_64") => &["-macos-x86_64", "-darwin-x86_64"],
        _ => return None,
    };

    for (sha, fname) in sums {
        let lower = fname.to_ascii_lowercase();
        if lower.ends_with(".tar.gz") || lower.ends_with(".zip") || lower.ends_with(".sha256") {
            continue;
        }
        if suffixes.iter().any(|sfx| lower.ends_with(sfx)) {
            return Some((sha.clone(), fname.clone()));
        }
    }
    None
}

pub fn verify_executable_magic_bytes(header: &[u8], target_os: &str) -> bool {
    match target_os {
        "linux" => header.len() >= 4 && &header[..4] == b"\x7fELF",
        "windows" => header.len() >= 2 && &header[..2] == b"MZ",
        "macos" => {
            header.len() >= 4
                && matches!(
                    [header[0], header[1], header[2], header[3]],
                    [0xFE, 0xED, 0xFA, 0xCE]
                        | [0xCE, 0xFA, 0xED, 0xFE]
                        | [0xFE, 0xED, 0xFA, 0xCF]
                        | [0xCF, 0xFA, 0xED, 0xFE]
                        | [0xCA, 0xFE, 0xBA, 0xBE]
                        | [0xBE, 0xBA, 0xFE, 0xCA]
                )
        }
        _ => false,
    }
}

pub fn compute_file_sha256_sync(path: &Path) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn check_directory_writable_sync(dir: &Path) -> Result<(), String> {
    if !dir.is_dir() {
        return Err(format!(
            "Executable directory '{}' does not exist",
            dir.display()
        ));
    }
    let probe = dir.join(format!(".axiom-write-probe-{}.tmp", Uuid::new_v4()));
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(f) => {
            drop(f);
            let _ = std::fs::remove_file(&probe);
            Ok(())
        }
        Err(err) => Err(format!(
            "Install directory '{}' is not writable ({err})",
            dir.display()
        )),
    }
}

/// Windows-safe swap via `.old` rename with automatic rollback if putting the new executable into
/// place fails. Kept platform-agnostic so unit tests verify rollback semantics on Linux too.
pub fn swap_executable_via_old_backup(
    exe_path: &Path,
    verified_tmp_path: &Path,
) -> std::io::Result<()> {
    let old_path = old_executable_backup_path(exe_path);
    if old_path.exists() {
        let _ = std::fs::remove_file(&old_path);
    }
    std::fs::rename(exe_path, &old_path)?;
    match std::fs::rename(verified_tmp_path, exe_path) {
        Ok(()) => {
            // Best-effort immediate removal; on Windows the running image keeps `.old` locked
            // until the respawned child calls `cleanup_stale_old_executable_opt` on startup.
            let _ = std::fs::remove_file(&old_path);
            Ok(())
        }
        Err(swap_err) => {
            let _ = std::fs::rename(&old_path, exe_path);
            Err(swap_err)
        }
    }
}

pub fn replace_executable_atomic(exe_path: &Path, verified_tmp_path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(exe_path)
            .map(|m| m.permissions().mode())
            .unwrap_or(0o755);
        let exec_mode = (mode & 0o777) | 0o755;
        std::fs::set_permissions(
            verified_tmp_path,
            std::fs::Permissions::from_mode(exec_mode),
        )?;
        std::fs::rename(verified_tmp_path, exe_path)?;
        if let Some(parent) = exe_path.parent() {
            if let Ok(dir) = std::fs::File::open(parent) {
                let _ = dir.sync_all();
            }
        }
        Ok(())
    }

    #[cfg(windows)]
    {
        swap_executable_via_old_backup(exe_path, verified_tmp_path)
    }
}

struct TempUpdateFile(PathBuf);

impl Drop for TempUpdateFile {
    fn drop(&mut self) {
        if self.0.exists() {
            let _ = std::fs::remove_file(&self.0);
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
struct GhReleaseAsset {
    name: String,
    size: u64,
    browser_download_url: String,
}

#[derive(Debug, Clone, Deserialize)]
struct GhRelease {
    tag_name: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    html_url: Option<String>,
    #[serde(default)]
    published_at: Option<String>,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    assets: Vec<GhReleaseAsset>,
}

#[derive(Debug, Clone, Deserialize)]
struct GhTagCommit {
    sha: String,
}

#[derive(Debug, Clone, Deserialize)]
struct GhTag {
    name: String,
    commit: GhTagCommit,
}

#[derive(Debug, Clone, Deserialize)]
struct GhContentItem {
    name: String,
    #[serde(rename = "type")]
    item_type: String,
    #[serde(default)]
    size: u64,
}

#[derive(Debug, Clone)]
struct ResolvedUpdatePlan {
    status: UpdateStatusDto,
    download_url: Option<String>,
    git_ref_for_langs: Option<String>,
}

#[derive(Debug, Clone)]
struct CachedPlan {
    resolved_at: Instant,
    plan: ResolvedUpdatePlan,
}

#[derive(Clone)]
pub struct UpdaterService {
    config: Arc<UpdaterConfig>,
    client: reqwest::Client,
    cached: Arc<RwLock<Option<CachedPlan>>>,
    install_in_progress: Arc<AtomicBool>,
}

impl UpdaterService {
    pub fn new() -> Self {
        Self::with_config(UpdaterConfig::default())
    }

    pub fn with_config(config: UpdaterConfig) -> Self {
        let allow_loopback = config.allow_loopback_http;
        let redirect_policy = reqwest::redirect::Policy::custom(move |attempt| {
            if attempt.previous().len() >= 6 {
                return attempt.error("Too many HTTP redirects while contacting GitHub");
            }
            if !is_allowed_update_url(attempt.url(), allow_loopback) {
                let host = attempt.url().host_str().unwrap_or("<none>").to_string();
                return attempt.error(format!("Blocked redirect to untrusted host '{host}'"));
            }
            attempt.follow()
        });

        let client = reqwest::Client::builder()
            .user_agent(format!("Axiom-Updater/{APP_VERSION}"))
            .redirect(redirect_policy)
            .connect_timeout(Duration::from_secs(12))
            .timeout(Duration::from_secs(300))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());

        Self {
            config: Arc::new(config),
            client,
            cached: Arc::new(RwLock::new(None)),
            install_in_progress: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn spawn_startup_check(&self, shutdown_token: CancellationToken) {
        let svc = self.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = shutdown_token.cancelled() => return,
                _ = tokio::time::sleep(Duration::from_secs(8)) => {}
            }
            if shutdown_token.is_cancelled() {
                return;
            }
            let dto = svc.check_for_updates(false, 0).await;
            if dto.update_available {
                tracing::info!(
                    current = %dto.current_version,
                    latest = ?dto.latest_tag,
                    "New Axiom update available on GitHub"
                );
            }
        });
    }

    pub async fn check_for_updates(&self, force: bool, ai_busy_tasks: usize) -> UpdateStatusDto {
        if !force {
            let guard = self.cached.read().await;
            if let Some(ref entry) = *guard {
                if entry.resolved_at.elapsed() < CACHE_TTL {
                    let mut dto = entry.plan.status.clone();
                    dto.ai_busy_tasks = ai_busy_tasks;
                    return dto;
                }
            }
        }

        let plan = self.resolve_plan(ai_busy_tasks).await;
        if plan.status.check_error.is_none() {
            let mut guard = self.cached.write().await;
            *guard = Some(CachedPlan {
                resolved_at: Instant::now(),
                plan: plan.clone(),
            });
        }
        plan.status
    }

    async fn resolve_local_exe_state(&self) -> (Option<String>, bool, Option<String>) {
        let cfg = self.config.clone();
        tokio::task::spawn_blocking(move || {
            let Some(ref exe_path) = cfg.target_exe_path else {
                return (
                    None,
                    false,
                    Some("Could not determine running executable path.".to_string()),
                );
            };
            let sha_opt = compute_file_sha256_sync(exe_path).ok();
            if cfg.is_cargo_debug_build {
                return (
                    sha_opt,
                    false,
                    Some(
                        "Running from Cargo debug directory (target/debug). Build a standalone release binary to use self-update."
                            .to_string(),
                    ),
                );
            }
            if select_platform_binary_asset(
                &[("0".repeat(64), format!("axiom-test-{}{}",
                    match (cfg.target_os.as_str(), cfg.target_arch.as_str()) {
                        ("linux", "x86_64") => "linux-x86_64",
                        ("linux", "aarch64") => "linux-aarch64",
                        ("windows", "x86_64") => "windows-x86_64",
                        ("windows", "aarch64") => "windows-aarch64",
                        ("macos", "aarch64") => "macos-aarch64",
                        ("macos", "x86_64") => "macos-x86_64",
                        _ => "unsupported",
                    },
                    if cfg.target_os == "windows" { ".exe" } else { "" }
                ))],
                &cfg.target_os,
                &cfg.target_arch,
            )
            .is_none()
            {
                return (
                    sha_opt,
                    false,
                    Some(format!(
                        "Self-update is not supported on {}-{}.",
                        cfg.target_os, cfg.target_arch
                    )),
                );
            }

            let Some(parent) = exe_path.parent() else {
                return (
                    sha_opt,
                    false,
                    Some("Executable has no writable parent directory.".to_string()),
                );
            };
            match check_directory_writable_sync(parent) {
                Ok(()) => (sha_opt, true, None),
                Err(reason) => (sha_opt, false, Some(reason)),
            }
        })
        .await
        .unwrap_or((
            None,
            false,
            Some("Failed inspecting local executable.".to_string()),
        ))
    }

    async fn get_json<T: serde::de::DeserializeOwned>(&self, url: &str) -> AppResult<T> {
        let parsed = validate_update_url_str(url, self.config.allow_loopback_http)?;
        let resp = self
            .client
            .get(parsed)
            .header("Accept", "application/vnd.github+json")
            .timeout(Duration::from_secs(20))
            .send()
            .await
            .map_err(|e| AppError::BadGateway(format!("Failed contacting GitHub: {e}")))?;

        if !resp.status().is_success() {
            let code = resp.status();
            return Err(AppError::BadGateway(format!(
                "GitHub API returned HTTP {code} for {url}"
            )));
        }

        resp.json::<T>()
            .await
            .map_err(|e| AppError::BadGateway(format!("Invalid JSON from GitHub: {e}")))
    }

    async fn get_text(&self, url: &str) -> AppResult<String> {
        let parsed = validate_update_url_str(url, self.config.allow_loopback_http)?;
        let resp = self
            .client
            .get(parsed)
            .timeout(Duration::from_secs(20))
            .send()
            .await
            .map_err(|e| AppError::BadGateway(format!("Failed fetching GitHub text asset: {e}")))?;

        if !resp.status().is_success() {
            return Err(AppError::BadGateway(format!(
                "GitHub returned HTTP {} for {url}",
                resp.status()
            )));
        }

        resp.text()
            .await
            .map_err(|e| AppError::BadGateway(format!("Failed reading GitHub response text: {e}")))
    }

    async fn resolve_git_tree_asset(
        &self,
        latest_tag: &str,
        commit_sha: &str,
    ) -> Option<(String, String, String, Option<u64>, Option<String>)> {
        let releases_dir_url = format!(
            "{}/repos/{}/contents/releases?ref={}",
            self.config.api_base_url, self.config.repo_slug, commit_sha
        );
        let dirs: Vec<GhContentItem> = self.get_json(&releases_dir_url).await.ok()?;
        let dir_names: Vec<String> = dirs
            .into_iter()
            .filter(|i| i.item_type == "dir")
            .map(|i| i.name)
            .collect();
        if dir_names.is_empty() {
            return None;
        }

        let chosen_dir = dir_names
            .iter()
            .find(|d| d.as_str() == latest_tag)
            .cloned()
            .or_else(|| {
                dir_names
                    .iter()
                    .filter(|d| latest_tag.starts_with(&format!("{d}-")))
                    .max_by(|a, b| a.len().cmp(&b.len()))
                    .cloned()
            })
            .or_else(|| {
                dir_names
                    .iter()
                    .max_by(|a, b| compare_version_tags(a, b))
                    .cloned()
            })?;

        let files_url = format!(
            "{}/repos/{}/contents/releases/{}?ref={}",
            self.config.api_base_url, self.config.repo_slug, chosen_dir, commit_sha
        );
        let files: Vec<GhContentItem> = self.get_json(&files_url).await.ok()?;
        if !files
            .iter()
            .any(|f| f.item_type == "file" && f.name.eq_ignore_ascii_case("SHA256SUMS.txt"))
        {
            return None;
        }

        let sums_url = format!(
            "{}/{}/{}/releases/{}/SHA256SUMS.txt",
            self.config.raw_base_url, self.config.repo_slug, commit_sha, chosen_dir
        );
        let sums_text = self.get_text(&sums_url).await.ok()?;
        let sums = parse_sha256sums(&sums_text);
        let (expected_sha, asset_name) =
            select_platform_binary_asset(&sums, &self.config.target_os, &self.config.target_arch)?;

        let file_entry = files
            .iter()
            .find(|f| f.item_type == "file" && f.name == asset_name)?;
        let size_opt = if file_entry.size > 0 {
            Some(file_entry.size)
        } else {
            None
        };
        let download_url = format!(
            "{}/{}/{}/releases/{}/{}",
            self.config.raw_base_url, self.config.repo_slug, commit_sha, chosen_dir, asset_name
        );

        let has_notes = files
            .iter()
            .any(|f| f.item_type == "file" && f.name.eq_ignore_ascii_case("RELEASE_NOTES.md"));
        let notes_opt = if has_notes {
            let notes_url = format!(
                "{}/{}/{}/releases/{}/RELEASE_NOTES.md",
                self.config.raw_base_url, self.config.repo_slug, commit_sha, chosen_dir
            );
            self.get_text(&notes_url).await.ok()
        } else {
            None
        };

        Some((expected_sha, asset_name, download_url, size_opt, notes_opt))
    }

    async fn resolve_gh_release_asset(
        &self,
        rel: &GhRelease,
    ) -> Option<(String, String, String, Option<u64>)> {
        let sums_asset = rel
            .assets
            .iter()
            .find(|a| a.name.eq_ignore_ascii_case("SHA256SUMS.txt"))?;
        let sums_text = self.get_text(&sums_asset.browser_download_url).await.ok()?;
        let sums = parse_sha256sums(&sums_text);
        let (expected_sha, asset_name) =
            select_platform_binary_asset(&sums, &self.config.target_os, &self.config.target_arch)?;
        let bin_asset = rel.assets.iter().find(|a| a.name == asset_name)?;
        let size_opt = if bin_asset.size > 0 {
            Some(bin_asset.size)
        } else {
            None
        };
        Some((
            expected_sha,
            asset_name,
            bin_asset.browser_download_url.clone(),
            size_opt,
        ))
    }

    async fn resolve_plan(&self, ai_busy_tasks: usize) -> ResolvedUpdatePlan {
        let (current_sha_opt, local_can_update, local_cannot_reason) =
            self.resolve_local_exe_state().await;
        let checked_at = Some(now_iso());

        let releases_url = format!(
            "{}/repos/{}/releases?per_page=10",
            self.config.api_base_url, self.config.repo_slug
        );
        let tags_url = format!(
            "{}/repos/{}/tags?per_page=20",
            self.config.api_base_url, self.config.repo_slug
        );

        let (releases_res, tags_res) = tokio::join!(
            self.get_json::<Vec<GhRelease>>(&releases_url),
            self.get_json::<Vec<GhTag>>(&tags_url),
        );

        if releases_res.is_err() && tags_res.is_err() {
            let err_msg = releases_res
                .err()
                .map(|e| e.to_string())
                .unwrap_or_else(|| "Failed contacting GitHub".to_string());
            return ResolvedUpdatePlan {
                status: UpdateStatusDto {
                    current_version: self.config.current_version.clone(),
                    current_exe_sha256: current_sha_opt,
                    latest_tag: None,
                    latest_commit_sha: None,
                    update_available: false,
                    can_self_update: local_can_update,
                    cannot_update_reason: local_cannot_reason,
                    asset_name: None,
                    asset_size_bytes: None,
                    expected_sha256: None,
                    release_notes: None,
                    release_url: None,
                    published_at: None,
                    checked_at,
                    ai_busy_tasks,
                    check_error: Some(err_msg),
                },
                download_url: None,
                git_ref_for_langs: None,
            };
        }

        let releases: Vec<GhRelease> = releases_res
            .unwrap_or_default()
            .into_iter()
            .filter(|r| !r.draft && parse_version_tag(&r.tag_name).is_some())
            .collect();
        let tags: Vec<GhTag> = tags_res
            .unwrap_or_default()
            .into_iter()
            .filter(|t| parse_version_tag(&t.name).is_some())
            .collect();

        let mut release_by_tag: HashMap<String, GhRelease> = HashMap::new();
        for r in releases {
            release_by_tag.entry(r.tag_name.clone()).or_insert(r);
        }
        let mut sha_by_tag: HashMap<String, String> = HashMap::new();
        for t in tags {
            sha_by_tag.entry(t.name).or_insert(t.commit.sha);
        }

        let mut all_tags: Vec<String> = release_by_tag.keys().cloned().collect();
        for k in sha_by_tag.keys() {
            if !release_by_tag.contains_key(k) {
                all_tags.push(k.clone());
            }
        }

        if all_tags.is_empty() {
            return ResolvedUpdatePlan {
                status: UpdateStatusDto {
                    current_version: self.config.current_version.clone(),
                    current_exe_sha256: current_sha_opt,
                    latest_tag: None,
                    latest_commit_sha: None,
                    update_available: false,
                    can_self_update: local_can_update,
                    cannot_update_reason: local_cannot_reason,
                    asset_name: None,
                    asset_size_bytes: None,
                    expected_sha256: None,
                    release_notes: None,
                    release_url: None,
                    published_at: None,
                    checked_at,
                    ai_busy_tasks,
                    check_error: None,
                },
                download_url: None,
                git_ref_for_langs: None,
            };
        }

        all_tags.sort_by(|a, b| compare_version_tags(a, b));
        let latest_tag = all_tags.pop().expect("non-empty tags");
        let commit_sha_opt = sha_by_tag.get(&latest_tag).cloned();
        let gh_rel_opt = release_by_tag.get(&latest_tag);

        let tree_resolved = match commit_sha_opt.as_deref() {
            Some(sha) => self.resolve_git_tree_asset(&latest_tag, sha).await,
            None => None,
        };
        let rel_resolved = match gh_rel_opt {
            Some(rel) => self.resolve_gh_release_asset(rel).await,
            None => None,
        };

        let mut tree_notes_fallback: Option<String> = None;
        let chosen_asset = match (tree_resolved, rel_resolved) {
            (
                Some((t_sha, t_name, t_url, t_size, t_notes)),
                Some((r_sha, r_name, r_url, r_size)),
            ) => {
                tree_notes_fallback = t_notes;
                // If GitHub Release assets match the tag commit's SHA256SUMS.txt, prefer GitHub
                // Releases CDN; otherwise the tag commit is newer than stale Release assets, so
                // use the exact commit tree asset!
                if r_sha == t_sha {
                    Some((r_sha, r_name, r_url, r_size.or(t_size)))
                } else {
                    Some((t_sha, t_name, t_url, t_size))
                }
            }
            (Some((t_sha, t_name, t_url, t_size, t_notes)), None) => {
                tree_notes_fallback = t_notes;
                Some((t_sha, t_name, t_url, t_size))
            }
            (None, Some(rel_tuple)) => Some(rel_tuple),
            (None, None) => None,
        };

        let release_notes = gh_rel_opt
            .and_then(|r| r.body.clone())
            .filter(|s| !s.trim().is_empty())
            .or(tree_notes_fallback);
        let release_url = gh_rel_opt
            .and_then(|r| r.html_url.clone())
            .or_else(|| {
                Some(format!(
                    "{}/{}/releases/tag/{}",
                    self.config.web_base_url, self.config.repo_slug, latest_tag
                ))
            });
        let published_at = gh_rel_opt.and_then(|r| r.published_at.clone());

        let (expected_sha, asset_name, download_url, asset_size_bytes, can_self_update, cannot_reason) =
            match chosen_asset {
                Some((sha, name, url, size)) => (
                    Some(sha),
                    Some(name),
                    Some(url),
                    size,
                    local_can_update,
                    local_cannot_reason,
                ),
                None => (
                    None,
                    None,
                    None,
                    None,
                    false,
                    local_cannot_reason.or_else(|| {
                        Some(format!(
                            "No prebuilt binary for {}-{} found in tag {latest_tag}.",
                            self.config.target_os, self.config.target_arch
                        ))
                    }),
                ),
            };

        let version_cmp = compare_version_tags(&latest_tag, &self.config.current_version);
        let update_available = if version_cmp == Ordering::Less {
            // Never offer a downgrade when running a local version newer than GitHub's latest tag.
            false
        } else if self.config.is_cargo_debug_build {
            version_cmp == Ordering::Greater
        } else {
            match (&expected_sha, &current_sha_opt) {
                (Some(exp), Some(cur)) => !exp.eq_ignore_ascii_case(cur),
                (Some(_), None) => version_cmp == Ordering::Greater,
                (None, _) => false,
            }
        };

        let git_ref_for_langs = commit_sha_opt.clone().or_else(|| Some(latest_tag.clone()));

        ResolvedUpdatePlan {
            status: UpdateStatusDto {
                current_version: self.config.current_version.clone(),
                current_exe_sha256: current_sha_opt,
                latest_tag: Some(latest_tag),
                latest_commit_sha: commit_sha_opt,
                update_available,
                can_self_update,
                cannot_update_reason: cannot_reason,
                asset_name,
                asset_size_bytes,
                expected_sha256: expected_sha,
                release_notes,
                release_url,
                published_at,
                checked_at,
                ai_busy_tasks,
                check_error: None,
            },
            download_url,
            git_ref_for_langs,
        }
    }

    async fn refresh_builtin_lang_packs(&self, langs_dir: &Path, git_ref: &str) -> usize {
        if !langs_dir.is_dir() {
            return 0;
        }
        let mut updated = 0usize;
        for code in ["en", "tr"] {
            let url = format!(
                "{}/{}/{}/langs/{code}.json",
                self.config.raw_base_url, self.config.repo_slug, git_ref
            );
            let Ok(parsed_url) = validate_update_url_str(&url, self.config.allow_loopback_http)
            else {
                continue;
            };
            let Ok(resp) = self
                .client
                .get(parsed_url)
                .timeout(Duration::from_secs(15))
                .send()
                .await
            else {
                continue;
            };
            if !resp.status().is_success() {
                continue;
            }
            let Ok(bytes) = resp.bytes().await else {
                continue;
            };
            if bytes.len() > 4 * 1024 * 1024 {
                continue;
            }
            let Some(pack) = parse_pack_bytes(code, &bytes, "builtin") else {
                continue;
            };
            if pack.meta.code != code || pack.strings.len() < 100 {
                continue;
            }

            let dir = langs_dir.to_path_buf();
            let code_owned = code.to_string();
            let raw_vec = bytes.to_vec();
            let write_ok = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
                let tmp_path = dir.join(format!(".{code_owned}.json.{}.tmp", Uuid::new_v4()));
                let _tmp_guard = TempUpdateFile(tmp_path.clone());
                {
                    let mut f = std::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&tmp_path)?;
                    f.write_all(&raw_vec)?;
                    f.sync_all()?;
                }
                let dest = dir.join(format!("{code_owned}.json"));
                std::fs::rename(&tmp_path, &dest)?;
                Ok(())
            })
            .await
            .map(|r| r.is_ok())
            .unwrap_or(false);

            if write_ok {
                updated += 1;
            }
        }
        updated
    }

    pub async fn apply_update(
        &self,
        req: &ApplyUpdateRequest,
        langs_dir: &Path,
        ai_busy_tasks: usize,
    ) -> AppResult<(String, String, usize)> {
        struct InstallGuard(Arc<AtomicBool>);
        impl Drop for InstallGuard {
            fn drop(&mut self) {
                self.0.store(false, AtomicOrdering::SeqCst);
            }
        }

        if self
            .install_in_progress
            .compare_exchange(false, true, AtomicOrdering::SeqCst, AtomicOrdering::SeqCst)
            .is_err()
        {
            return Err(AppError::Conflict(
                "An update download and installation is already in progress.".to_string(),
            ));
        }
        let _install_guard = InstallGuard(self.install_in_progress.clone());

        if ai_busy_tasks > 0 && !req.force_while_busy {
            return Err(AppError::Conflict(format!(
                "{ai_busy_tasks} AI queue task(s) are currently running or queued. Wait for them to finish or confirm updating anyway."
            )));
        }

        let plan = self.resolve_plan(ai_busy_tasks).await;
        if let Some(err) = plan.status.check_error {
            return Err(AppError::BadGateway(err));
        }
        if !plan.status.can_self_update {
            return Err(AppError::BadRequest(
                plan.status
                    .cannot_update_reason
                    .unwrap_or_else(|| "This installation cannot self-update.".to_string()),
            ));
        }

        let latest_tag = plan.status.latest_tag.ok_or_else(|| {
            AppError::NotFound("No published release tags found on GitHub.".to_string())
        })?;
        if let Some(ref exp_tag) = req.expected_tag {
            if !exp_tag.trim().is_empty() && exp_tag.trim() != latest_tag {
                return Err(AppError::Conflict(format!(
                    "Expected tag '{}' does not match newest GitHub tag '{latest_tag}'. Please check for updates again.",
                    exp_tag.trim()
                )));
            }
        }

        if !plan.status.update_available {
            return Err(AppError::Conflict(format!(
                "Axiom is already up to date ({latest_tag})."
            )));
        }

        let expected_sha = plan.status.expected_sha256.ok_or_else(|| {
            AppError::BadGateway("Missing expected SHA-256 checksum for target binary.".to_string())
        })?;
        let download_url_raw = plan.download_url.ok_or_else(|| {
            AppError::BadGateway("Missing binary download URL for target platform.".to_string())
        })?;
        let exe_path = self.config.target_exe_path.clone().ok_or_else(|| {
            AppError::Internal("Running executable path is unavailable.".to_string())
        })?;
        let exe_dir = exe_path
            .parent()
            .ok_or_else(|| {
                AppError::Internal("Running executable has no parent directory.".to_string())
            })?
            .to_path_buf();

        let parsed_url =
            validate_update_url_str(&download_url_raw, self.config.allow_loopback_http)?;
        let resp = self
            .client
            .get(parsed_url)
            .send()
            .await
            .map_err(|e| AppError::BadGateway(format!("Failed downloading update binary: {e}")))?;

        if !resp.status().is_success() {
            return Err(AppError::BadGateway(format!(
                "Update binary download failed with HTTP {}",
                resp.status()
            )));
        }

        if let Some(cl) = resp.content_length() {
            if cl > self.config.max_binary_bytes {
                return Err(AppError::BadGateway(format!(
                    "Remote binary size ({cl} bytes) exceeds safety limit ({} bytes).",
                    self.config.max_binary_bytes
                )));
            }
        }

        let tmp_filename = if self.config.target_os == "windows" {
            format!(".axiom-update-{}.exe.tmp", Uuid::new_v4())
        } else {
            format!(".axiom-update-{}.tmp", Uuid::new_v4())
        };
        let tmp_path = exe_dir.join(tmp_filename);
        let tmp_guard = TempUpdateFile(tmp_path.clone());

        let mut async_file = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
            .await
            .map_err(|e| {
                AppError::BadRequest(format!(
                    "Cannot create temporary update file in '{}': {e}",
                    exe_dir.display()
                ))
            })?;

        let mut hasher = Sha256::new();
        let mut total_bytes: u64 = 0;
        let mut header_prefix: Vec<u8> = Vec::with_capacity(8);
        let mut stream = resp.bytes_stream();

        while let Some(chunk_res) = stream.next().await {
            let chunk = chunk_res.map_err(|e| {
                AppError::BadGateway(format!("Network error while streaming update binary: {e}"))
            })?;
            total_bytes = total_bytes.saturating_add(chunk.len() as u64);
            if total_bytes > self.config.max_binary_bytes {
                return Err(AppError::BadGateway(format!(
                    "Downloaded binary exceeded safety cap ({} bytes).",
                    self.config.max_binary_bytes
                )));
            }
            if header_prefix.len() < 8 {
                let take = (8 - header_prefix.len()).min(chunk.len());
                header_prefix.extend_from_slice(&chunk[..take]);
            }
            hasher.update(&chunk);
            tokio::io::AsyncWriteExt::write_all(&mut async_file, &chunk)
                .await
                .map_err(|e| {
                    AppError::Internal(format!("Failed writing update chunk to disk: {e}"))
                })?;
        }
        tokio::io::AsyncWriteExt::flush(&mut async_file)
            .await
            .map_err(|e| AppError::Internal(format!("Failed flushing update file: {e}")))?;
        async_file
            .sync_all()
            .await
            .map_err(|e| AppError::Internal(format!("Failed syncing update file to disk: {e}")))?;
        drop(async_file);

        if total_bytes < self.config.min_binary_bytes {
            return Err(AppError::BadGateway(format!(
                "Downloaded file is unexpectedly small ({total_bytes} bytes); update aborted before touching installation."
            )));
        }

        let actual_sha = hex::encode(hasher.finalize());
        if !actual_sha.eq_ignore_ascii_case(&expected_sha) {
            return Err(AppError::BadGateway(format!(
                "SHA-256 checksum mismatch (expected {expected_sha}, got {actual_sha}); update aborted cleanly."
            )));
        }

        if !verify_executable_magic_bytes(&header_prefix, &self.config.target_os) {
            return Err(AppError::BadGateway(format!(
                "Downloaded file is not a valid {} executable image; update aborted cleanly.",
                self.config.target_os
            )));
        }

        let updated_langs = if let Some(ref git_ref) = plan.git_ref_for_langs {
            self.refresh_builtin_lang_packs(langs_dir, git_ref).await
        } else {
            0
        };

        let exe_for_swap = exe_path.clone();
        let tmp_for_swap = tmp_path.clone();
        tokio::task::spawn_blocking(move || replace_executable_atomic(&exe_for_swap, &tmp_for_swap))
            .await
            .map_err(|e| AppError::Internal(format!("Executable swap task panicked: {e}")))?
            .map_err(|e| {
                AppError::BadRequest(format!(
                    "Failed replacing executable '{}': {e}",
                    exe_path.display()
                ))
            })?;

        // Disarm temp deletion guard only after rename succeeded (tmp_path is now moved to exe_path).
        std::mem::forget(tmp_guard);

        {
            let mut guard = self.cached.write().await;
            *guard = None;
        }

        Ok((latest_tag, actual_sha, updated_langs))
    }
}

impl Default for UpdaterService {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tag_ordering_handles_prereleases_hotfixes_and_stable_versions() {
        let mut tags = vec![
            "v0.1.1",
            "v0.1.0-alpha",
            "v0.1.0",
            "v0.1.0-alpha-bugfix2",
            "v0.1.0-beta",
            "v0.1.0-alpha-bugfix",
            "v0.1.0-rc.1",
            "v0.1.0-bugfix",
            "v0.1.1-alpha",
        ];
        tags.sort_by(|a, b| compare_version_tags(a, b));
        assert_eq!(
            tags,
            vec![
                "v0.1.0-alpha",
                "v0.1.0-alpha-bugfix",
                "v0.1.0-alpha-bugfix2",
                "v0.1.0-beta",
                "v0.1.0-rc.1",
                "v0.1.0",
                "v0.1.0-bugfix",
                "v0.1.1-alpha",
                "v0.1.1",
            ]
        );
    }

    #[test]
    fn parses_sha256sums_and_selects_standalone_platform_binaries() {
        let sums_txt = "\
13564cc27e071ac54dee7854b2d61c916c60101fa086fc8279cc78edd929ba81  axiom-v0.1.0-alpha-windows-x86_64.zip
e0c27d743c3d74f9dfd9ef2fe7d7b8a660fdd0f3a958dd14dcc020674584e6f6  axiom-v0.1.0-alpha-linux-x86_64.tar.gz
1802dcac475ac72a9bd3fe30fe43b2c8f70e1f8a35a62043a61d8709e10f0da3  axiom-v0.1.0-alpha-windows-x86_64.exe
a674aab24a00dc1ca9869c76c7dea55dbc5e6477ab6859ef6b18e153c01f8023  axiom-v0.1.0-alpha-linux-x86_64
7a7ccf4ff2342c256def05c0c8dc99404c9d8ee4d43a3398226d7c40c7b06c78  ../evil-traversal-linux-x86_64
";
        let parsed = parse_sha256sums(sums_txt);
        assert_eq!(parsed.len(), 4);

        let (lin_sha, lin_name) =
            select_platform_binary_asset(&parsed, "linux", "x86_64").expect("linux asset");
        assert_eq!(lin_name, "axiom-v0.1.0-alpha-linux-x86_64");
        assert_eq!(
            lin_sha,
            "a674aab24a00dc1ca9869c76c7dea55dbc5e6477ab6859ef6b18e153c01f8023"
        );

        let (win_sha, win_name) =
            select_platform_binary_asset(&parsed, "windows", "x86_64").expect("windows asset");
        assert_eq!(win_name, "axiom-v0.1.0-alpha-windows-x86_64.exe");
        assert_eq!(
            win_sha,
            "1802dcac475ac72a9bd3fe30fe43b2c8f70e1f8a35a62043a61d8709e10f0da3"
        );
    }

    #[test]
    fn url_allowlist_enforces_https_github_hosts_in_production() {
        let ok = Url::parse("https://objects.githubusercontent.com/github-production-release-asset/bin").unwrap();
        assert!(is_allowed_update_url(&ok, false));

        let http_gh = Url::parse("http://api.github.com/repos/ygeRR/axiom/tags").unwrap();
        assert!(!is_allowed_update_url(&http_gh, false));

        let evil = Url::parse("https://attacker.example.com/axiom-linux-x86_64").unwrap();
        assert!(!is_allowed_update_url(&evil, false));
        assert!(!is_allowed_update_url(&evil, true));

        let loopback = Url::parse("http://127.0.0.1:41234/api/repos/ygeRR/axiom/tags").unwrap();
        assert!(!is_allowed_update_url(&loopback, false));
        assert!(is_allowed_update_url(&loopback, true));
    }

    #[test]
    fn executable_magic_bytes_validation_checks_elf_and_pe() {
        assert!(verify_executable_magic_bytes(b"\x7fELF\x02\x01\x01\x00", "linux"));
        assert!(!verify_executable_magic_bytes(b"<!DOCTYPE html>", "linux"));
        assert!(verify_executable_magic_bytes(b"MZ\x90\x00\x03\x00", "windows"));
        assert!(!verify_executable_magic_bytes(b"\x7fELF\x02\x01", "windows"));
    }

    #[test]
    fn windows_style_old_backup_swap_and_rollback_preserve_existing_binary() {
        let dir = tempfile::tempdir().unwrap();
        let exe_path = dir.path().join("axiom-server.exe");
        std::fs::write(&exe_path, b"MZ-original-binary").unwrap();

        // Missing temp path triggers rollback so original binary remains intact at exe_path.
        let missing_tmp = dir.path().join("missing.exe.tmp");
        let res = swap_executable_via_old_backup(&exe_path, &missing_tmp);
        assert!(res.is_err());
        assert_eq!(std::fs::read(&exe_path).unwrap(), b"MZ-original-binary");

        // Valid temp path swaps cleanly and cleans up .old backup when unlocked.
        let valid_tmp = dir.path().join("valid.exe.tmp");
        std::fs::write(&valid_tmp, b"MZ-updated-binary").unwrap();
        swap_executable_via_old_backup(&exe_path, &valid_tmp).unwrap();
        assert_eq!(std::fs::read(&exe_path).unwrap(), b"MZ-updated-binary");
        assert!(!old_executable_backup_path(&exe_path).exists());
    }
}
