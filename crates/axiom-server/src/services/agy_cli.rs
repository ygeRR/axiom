use crate::error::AppError;
use crate::services::ai::AiStreamDelta;
use axiom_shared::{
    normalize_thinking_effort, DiscoverModelsResponse, DiscoveredModelDto, ModelEffortDto,
};
use base64::Engine as _;
use futures_util::stream::{self, StreamExt};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const LOCKED_DOWN_SETTINGS: &str = r#"{"historySize":0,"permissions":{"deny":["read_file(*)","write_file(*)","command(*)","read_url(*)","execute_url(*)","download_url(*)","mcp(*)"]}}"#;
const EFFORT_CACHE_TTL: Duration = Duration::from_secs(600);

#[derive(Debug, Clone)]
struct CachedEffort {
    info: ModelEffortDto,
    fetched_at: Instant,
}

#[derive(Debug)]
pub enum AgyRunError {
    Cancelled,
    Execution(String),
}

impl std::fmt::Display for AgyRunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled => f.write_str("Cancelled"),
            Self::Execution(msg) => f.write_str(msg),
        }
    }
}

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Clone, Default)]
pub struct AgyCliService {
    effort_cache: Arc<RwLock<HashMap<(PathBuf, String), CachedEffort>>>,
}

impl AgyCliService {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn normalize_stored_executable(raw: &str) -> String {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            "agy".to_string()
        } else {
            trimmed.to_string()
        }
    }

    /// Resolves and validates the `agy` CLI executable path.
    /// Searches `PATH` and standard per-user install locations when `"agy"` (or empty) is given,
    /// and strictly enforces that custom paths point to an executable named `agy` / `agy.exe`.
    pub fn resolve_agy_binary(raw: &str) -> Result<PathBuf, AppError> {
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || trimmed.eq_ignore_ascii_case("agy")
            || trimmed.eq_ignore_ascii_case("agy.exe")
            || trimmed.eq_ignore_ascii_case("agy.cmd")
        {
            if let Some(found) = find_agy_in_environment() {
                return Ok(found);
            }
            return Err(AppError::BadRequest(
                "Antigravity CLI ('agy') executable was not found in PATH or ~/.local/bin. Install Antigravity CLI or specify the full path to 'agy'.".to_string(),
            ));
        }

        let expanded = expand_tilde(trimmed);
        // Allow bare command name if no path separators were supplied
        if !trimmed.contains('/') && !trimmed.contains('\\') {
            return Err(AppError::BadRequest(
                "CLI executable name must be 'agy' (or provide the full path to the 'agy' binary)"
                    .to_string(),
            ));
        }

        validate_agy_file_path(&expanded)
    }

    /// Lightweight health probe verifying `agy` is installed, executable, and authenticated.
    pub async fn check_health(&self, raw_executable: &str) -> Result<u64, String> {
        let bin = Self::resolve_agy_binary(raw_executable).map_err(|e| e.to_string())?;
        let start = Instant::now();
        let models = self
            .run_agy_models_raw(&bin, Duration::from_secs(8))
            .await?;
        if models.is_empty() {
            return Err("Antigravity CLI returned zero available models".to_string());
        }
        Ok(start.elapsed().as_millis() as u64)
    }

    /// Queries live models via `agy models` and introspects real thinking/effort tiers via
    /// `agy -p "/effort" --model <id> --output-format json`. Never returns mock data.
    pub async fn discover_models(
        &self,
        raw_executable: &str,
    ) -> Result<DiscoverModelsResponse, AppError> {
        let bin = Self::resolve_agy_binary(raw_executable)?;
        let raw_models = self
            .run_agy_models_raw(&bin, Duration::from_secs(15))
            .await
            .map_err(AppError::BadRequest)?;

        if raw_models.is_empty() {
            return Err(AppError::BadRequest(
                "Antigravity CLI returned no models for the current account. Run 'agy' in a terminal to verify sign-in.".to_string(),
            ));
        }

        // Deduplicate by model family stem so sibling tier variants (e.g. gemini-4-neon-low/high)
        // share one live `/effort` CLI probe while non-tiered models (e.g. orchestrator) are probed
        // individually. Every family is probed directly against the live `agy` binary.
        let mut family_representatives: Vec<(String, String)> = Vec::new();
        let mut seen_families = std::collections::HashSet::new();
        for (model_id, _) in &raw_models {
            let fam = model_family_key(model_id);
            if seen_families.insert(fam.clone()) {
                family_representatives.push((fam, model_id.clone()));
            }
        }

        let svc = self.clone();
        let bin_ref = bin.clone();
        let probed_pairs: Vec<(String, ModelEffortDto)> = stream::iter(family_representatives)
            .map(move |(fam, rep_model)| {
                let svc_c = svc.clone();
                let bin_c = bin_ref.clone();
                async move {
                    let info = svc_c
                        .probe_model_effort_with_bin(&bin_c, &rep_model, true)
                        .await
                        .unwrap_or(ModelEffortDto {
                            model: rep_model,
                            adjustable: false,
                            current: None,
                            available: Vec::new(),
                        });
                    (fam, info)
                }
            })
            .buffer_unordered(6)
            .collect()
            .await;

        let family_map: HashMap<String, ModelEffortDto> = probed_pairs.into_iter().collect();

        let mut models = Vec::with_capacity(raw_models.len());
        let mut llm_models = Vec::with_capacity(raw_models.len());
        let mut vision_models = Vec::with_capacity(raw_models.len());

        for (id, display_name) in raw_models {
            let fam = model_family_key(&id);
            let fam_effort = family_map.get(&fam);
            let adjustable = fam_effort.map(|e| e.adjustable).unwrap_or(false);
            let available = fam_effort
                .map(|e| e.available.clone())
                .unwrap_or_default();
            let default_effort = if adjustable {
                extract_tier_suffix(&id)
                    .filter(|tier| available.iter().any(|a| a == tier))
                    .map(str::to_string)
                    .or_else(|| fam_effort.and_then(|e| e.current.clone()))
            } else {
                None
            };

            // Populate per-model effort cache entry with exact variant default
            {
                let mut guard = self
                    .effort_cache
                    .write()
                    .expect("AgyCliService effort_cache poisoned");
                guard.insert(
                    (bin.clone(), id.clone()),
                    CachedEffort {
                        info: ModelEffortDto {
                            model: id.clone(),
                            adjustable,
                            current: default_effort.clone(),
                            available: available.clone(),
                        },
                        fetched_at: Instant::now(),
                    },
                );
            }

            llm_models.push(id.clone());
            vision_models.push(id.clone());
            models.push(DiscoveredModelDto {
                id,
                display_name: if display_name.is_empty() {
                    None
                } else {
                    Some(display_name)
                },
                kind: "vision".to_string(),
                loaded: true,
                context_length: None,
                effort_adjustable: adjustable,
                default_effort,
                available_efforts: available,
            });
        }

        Ok(DiscoverModelsResponse {
            models,
            llm_models,
            embedding_models: Vec::new(),
            vision_models,
            normalized_url: Self::normalize_stored_executable(raw_executable),
        })
    }

    /// Queries `agy -p "/effort" --model <model> --output-format json` live for a single model.
    pub async fn probe_model_effort(
        &self,
        raw_executable: Option<&str>,
        model: &str,
        force_refresh: bool,
    ) -> Result<ModelEffortDto, AppError> {
        let model_clean = model.trim();
        if model_clean.is_empty() {
            return Err(AppError::BadRequest("Model ID is required".to_string()));
        }
        let bin = Self::resolve_agy_binary(raw_executable.unwrap_or("agy"))?;
        self.probe_model_effort_with_bin(&bin, model_clean, force_refresh)
            .await
            .map_err(AppError::BadRequest)
    }

    async fn probe_model_effort_with_bin(
        &self,
        bin: &Path,
        model: &str,
        force_refresh: bool,
    ) -> Result<ModelEffortDto, String> {
        let key = (bin.to_path_buf(), model.to_string());
        if !force_refresh {
            let guard = self
                .effort_cache
                .read()
                .expect("AgyCliService effort_cache poisoned");
            if let Some(entry) = guard.get(&key) {
                if entry.fetched_at.elapsed() < EFFORT_CACHE_TTL {
                    return Ok(entry.info.clone());
                }
            }
        }

        let workdir = create_isolated_empty_dir()?;
        let mut cmd = new_headless_command(bin);
        cmd.current_dir(workdir.path())
            .arg("-p")
            .arg("/effort")
            .arg("--model")
            .arg(model)
            .arg("--output-format")
            .arg("json")
            .arg("--settings")
            .arg(LOCKED_DOWN_SETTINGS)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let output = tokio::time::timeout(Duration::from_secs(10), cmd.output())
            .await
            .map_err(|_| format!("Timed out probing thinking effort for model '{model}'"))?
            .map_err(|e| format!("Failed spawning '{}': {e}", bin.display()))?;

        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();

        if !output.status.success() {
            return Err(format_cli_failure("probing model effort", &stdout, &stderr));
        }

        let json_line = stdout
            .lines()
            .rev()
            .find(|l| l.trim_start().starts_with('{'))
            .ok_or_else(|| {
                format!(
                    "Unexpected output from 'agy -p /effort --model {model}': {}",
                    if stderr.is_empty() { &stdout } else { &stderr }
                )
            })?;

        let parsed: Value = serde_json::from_str(json_line)
            .map_err(|e| format!("Invalid JSON from 'agy -p /effort': {e}"))?;

        if let Some(err_msg) = parsed.get("error").and_then(|v| v.as_str()) {
            if !err_msg.trim().is_empty() {
                return Err(err_msg.trim().to_string());
            }
        }

        // `agy -p "/effort" --output-format json` nests slash-command output under `command.data`
        // (while also supporting direct top-level fields if CLI format evolves).
        let effort_obj = parsed.pointer("/command/data").unwrap_or(&parsed);

        let adjustable = effort_obj
            .get("adjustable")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let current = effort_obj
            .get("current")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let available = effort_obj
            .get("available")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();

        let dto = ModelEffortDto {
            model: model.to_string(),
            adjustable,
            current,
            available,
        };

        {
            let mut guard = self
                .effort_cache
                .write()
                .expect("AgyCliService effort_cache poisoned");
            guard.insert(
                key,
                CachedEffort {
                    info: dto.clone(),
                    fetched_at: Instant::now(),
                },
            );
        }

        Ok(dto)
    }

    async fn resolve_effective_effort_arg(
        &self,
        bin: &Path,
        model: &str,
        configured_effort: Option<&str>,
    ) -> Option<String> {
        let raw = configured_effort?;
        let normalized = normalize_thinking_effort(raw).ok().flatten()?;
        match self.probe_model_effort_with_bin(bin, model, false).await {
            Ok(info) => {
                if !info.adjustable {
                    None
                } else if info.available.is_empty()
                    || info.available.iter().any(|a| a == &normalized)
                {
                    Some(normalized)
                } else {
                    tracing::warn!(
                        model = %model,
                        requested_effort = %normalized,
                        available = ?info.available,
                        "Configured thinking effort is not supported by selected agy model; falling back to model default"
                    );
                    None
                }
            }
            Err(_) => Some(normalized),
        }
    }

    async fn run_agy_models_raw(
        &self,
        bin: &Path,
        timeout: Duration,
    ) -> Result<Vec<(String, String)>, String> {
        let workdir = create_isolated_empty_dir()?;
        let mut cmd = new_headless_command(bin);
        cmd.current_dir(workdir.path())
            .arg("models")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let output = tokio::time::timeout(timeout, cmd.output())
            .await
            .map_err(|_| "Timed out running 'agy models'".to_string())?
            .map_err(|e| format!("Failed executing '{} models': {e}", bin.display()))?;

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);

        if !output.status.success() {
            return Err(format_cli_failure("listing models", &stdout, &stderr));
        }

        let mut list = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for raw_line in stdout.lines() {
            let line = strip_ansi_codes(raw_line).trim().to_string();
            if line.is_empty() {
                continue;
            }
            let (id, display) = if let Some((left, right)) = line.split_once('\t') {
                (left.trim().to_string(), right.trim().to_string())
            } else {
                let mut parts = line.split_whitespace();
                let Some(first) = parts.next() else {
                    continue;
                };
                let rest = parts.collect::<Vec<_>>().join(" ");
                (first.to_string(), rest)
            };

            if id.is_empty()
                || id.contains(' ')
                || !id
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':' | '/'))
            {
                continue;
            }
            if seen.insert(id.clone()) {
                list.push((id, display));
            }
        }

        if list.is_empty() && !stderr.trim().is_empty() {
            return Err(format_cli_failure("listing models", &stdout, &stderr));
        }

        Ok(list)
    }

    /// Executes a single-shot headless prompt via `agy` (`stream-json` stdin/stdout) inside an
    /// isolated empty directory with all host tools denied.
    #[allow(clippy::too_many_arguments)]
    pub async fn complete(
        &self,
        raw_executable: &str,
        model: &str,
        thinking_effort: Option<&str>,
        system_instruction: Option<&str>,
        prompt: &str,
        json_mode: bool,
        timeout: Duration,
        cancel_token: CancellationToken,
    ) -> Result<String, AgyRunError> {
        let composed = compose_single_prompt(system_instruction, prompt, json_mode);
        self.run_stream_session(
            raw_executable,
            model,
            thinking_effort,
            &composed,
            LOCKED_DOWN_SETTINGS,
            None,
            timeout,
            cancel_token,
            None,
        )
        .await
    }

    /// Streams incremental response tokens from `agy` (`stream-json` stdin/stdout) for multi-turn
    /// chat sessions.
    #[allow(clippy::too_many_arguments)]
    pub async fn stream_messages(
        &self,
        raw_executable: &str,
        model: &str,
        thinking_effort: Option<&str>,
        messages: &[Value],
        timeout: Duration,
        cancel_token: CancellationToken,
        delta_tx: mpsc::Sender<AiStreamDelta>,
    ) -> Result<(), AgyRunError> {
        let composed = compose_messages_prompt(messages);
        self.run_stream_session(
            raw_executable,
            model,
            thinking_effort,
            &composed,
            LOCKED_DOWN_SETTINGS,
            None,
            timeout,
            cancel_token,
            Some(delta_tx),
        )
        .await
        .map(|_| ())
    }

    /// Runs Vision OCR / image analysis via `agy` by staging the image into a single-use isolated
    /// directory and granting read permission strictly to that file while keeping shell, write,
    /// web, and MCP tools completely blocked.
    #[allow(clippy::too_many_arguments)]
    pub async fn analyze_image(
        &self,
        raw_executable: &str,
        model: &str,
        thinking_effort: Option<&str>,
        image_base64: &str,
        mime_type: &str,
        prompt: &str,
        timeout: Duration,
        cancel_token: CancellationToken,
    ) -> Result<String, AgyRunError> {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(image_base64.trim())
            .map_err(|e| AgyRunError::Execution(format!("Invalid base64 image payload: {e}")))?;

        let ext = match mime_type.trim().to_ascii_lowercase().as_str() {
            "image/jpeg" | "image/jpg" => "jpg",
            "image/webp" => "webp",
            "image/gif" => "gif",
            _ => "png",
        };

        let run_dir =
            std::env::temp_dir().join(format!("axiom-agy-vis-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&run_dir).map_err(|e| {
            AgyRunError::Execution(format!("Failed creating isolated vision temp dir: {e}"))
        })?;
        let _cleanup = TempDirGuard(run_dir.clone());

        let img_path = run_dir.join(format!("document.{ext}"));
        std::fs::write(&img_path, &bytes).map_err(|e| {
            AgyRunError::Execution(format!("Failed writing temporary vision image: {e}"))
        })?;

        let rule_path = normalize_permission_path(&img_path);
        let settings = json!({
            "historySize": 0,
            "permissions": {
                "allow": [format!("read_file({rule_path})")],
                "deny": [
                    "write_file(*)",
                    "command(*)",
                    "read_url(*)",
                    "execute_url(*)",
                    "download_url(*)",
                    "mcp(*)"
                ]
            }
        })
        .to_string();

        let full_prompt = format!(
            "Inspect the image file at `{}` using your file-reading tool and follow the instructions below.\n\
             Output ONLY the requested transcription/analysis without mentioning tools or file paths.\n\n\
             {}",
            img_path.display(),
            prompt.trim()
        );

        self.run_stream_session(
            raw_executable,
            model,
            thinking_effort,
            &full_prompt,
            &settings,
            Some(&run_dir),
            timeout,
            cancel_token,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_stream_session(
        &self,
        raw_executable: &str,
        model: &str,
        thinking_effort: Option<&str>,
        prompt_content: &str,
        settings_json: &str,
        custom_workdir: Option<&Path>,
        timeout: Duration,
        cancel_token: CancellationToken,
        delta_tx: Option<mpsc::Sender<AiStreamDelta>>,
    ) -> Result<String, AgyRunError> {
        if cancel_token.is_cancelled() {
            return Err(AgyRunError::Cancelled);
        }

        let bin = Self::resolve_agy_binary(raw_executable)
            .map_err(|e| AgyRunError::Execution(e.to_string()))?;
        let _owned_workdir;
        let workdir = match custom_workdir {
            Some(d) => d,
            None => {
                _owned_workdir =
                    create_isolated_empty_dir().map_err(AgyRunError::Execution)?;
                _owned_workdir.path()
            }
        };

        let effort_arg = self
            .resolve_effective_effort_arg(&bin, model, thinking_effort)
            .await;

        let mut cmd = new_headless_command(&bin);
        cmd.current_dir(workdir)
            .arg("--input-format")
            .arg("stream-json")
            .arg("--output-format")
            .arg("stream-json")
            .arg("--model")
            .arg(model)
            .arg("--disable-slash-commands")
            .arg("--settings")
            .arg(settings_json);

        if let Some(ref eff) = effort_arg {
            cmd.arg("--effort").arg(eff);
        }
        if let Some(dir) = custom_workdir {
            cmd.arg("--add-dir").arg(dir);
        }

        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = cmd
            .spawn()
            .map_err(|e| AgyRunError::Execution(format!("Failed spawning '{}': {e}", bin.display())))?;

        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| AgyRunError::Execution("Failed opening agy stdin pipe".to_string()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| AgyRunError::Execution("Failed opening agy stdout pipe".to_string()))?;
        let mut stderr = child
            .stderr
            .take()
            .ok_or_else(|| AgyRunError::Execution("Failed opening agy stderr pipe".to_string()))?;

        let mut stderr_handle = tokio::spawn(async move {
            let mut buf = Vec::new();
            let _ = (&mut stderr).take(64 * 1024).read_to_end(&mut buf).await;
            String::from_utf8_lossy(&buf).trim().to_string()
        });

        let user_turn = json!({
            "event": "user",
            "message": {
                "content": prompt_content,
            }
        })
        .to_string();

        if let Err(e) = stdin.write_all(format!("{user_turn}\n").as_bytes()).await {
            let _ = child.kill().await;
            return Err(AgyRunError::Execution(format!(
                "Failed writing prompt to agy stdin: {e}"
            )));
        }
        let _ = stdin.flush().await;
        drop(stdin);

        let mut reader = BufReader::new(stdout).lines();
        let mut accumulated = String::new();
        let mut final_response: Option<String> = None;
        let mut stream_err: Option<String> = None;

        let deadline = tokio::time::Instant::now() + timeout;

        loop {
            let next_line = tokio::select! {
                biased;
                _ = cancel_token.cancelled() => {
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    return Err(AgyRunError::Cancelled);
                }
                _ = tokio::time::sleep_until(deadline) => {
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    return Err(AgyRunError::Execution(format!(
                        "Antigravity CLI timed out after {}s",
                        timeout.as_secs()
                    )));
                }
                line_res = reader.next_line() => line_res,
            };

            let line = match next_line {
                Ok(Some(l)) => l,
                Ok(None) => break,
                Err(e) => {
                    stream_err = Some(format!("Error reading agy output stream: {e}"));
                    break;
                }
            };

            let trimmed = line.trim();
            if trimmed.is_empty() || !trimmed.starts_with('{') {
                continue;
            }
            let Ok(evt) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };

            match evt.get("event").and_then(|v| v.as_str()).unwrap_or("") {
                "step_update" => {
                    if let Some(step) = evt.get("step_update") {
                        let step_type = step
                            .get("step_type")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        if let Some(delta) = step.get("text_delta").and_then(|v| v.as_str()) {
                            if !delta.is_empty() {
                                if step_type == "agent_response" {
                                    accumulated.push_str(delta);
                                    if let Some(ref tx) = delta_tx {
                                        if tx
                                            .send(AiStreamDelta::Content(delta.to_string()))
                                            .await
                                            .is_err()
                                        {
                                            let _ = child.kill().await;
                                            return Err(AgyRunError::Cancelled);
                                        }
                                    }
                                } else if step_type == "thinking" || step_type == "thought" {
                                    if let Some(ref tx) = delta_tx {
                                        let _ = tx
                                            .send(AiStreamDelta::Thinking(delta.to_string()))
                                            .await;
                                    }
                                }
                            }
                        }
                    }
                }
                "result" => {
                    if let Some(res_obj) = evt.get("result") {
                        let status = res_obj
                            .get("status")
                            .and_then(|v| v.as_str())
                            .unwrap_or("ERROR");
                        if status == "SUCCESS" {
                            let resp_txt = res_obj
                                .get("response")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string();
                            if accumulated.is_empty() && !resp_txt.is_empty() {
                                if let Some(ref tx) = delta_tx {
                                    let _ = tx.send(AiStreamDelta::Content(resp_txt.clone())).await;
                                }
                            }
                            final_response = Some(if !resp_txt.is_empty() {
                                resp_txt
                            } else {
                                accumulated.clone()
                            });
                        } else {
                            let err_txt = res_obj
                                .get("error")
                                .and_then(|v| v.as_str())
                                .filter(|s| !s.trim().is_empty())
                                .map(str::to_string)
                                .unwrap_or_else(|| format!("Antigravity CLI returned status {status}"));
                            stream_err = Some(err_txt);
                        }
                    }
                    break;
                }
                _ => {}
            }
        }

        let (exit_ok, exit_desc) =
            match tokio::time::timeout(Duration::from_secs(3), child.wait()).await {
                Ok(Ok(status)) => (status.success(), status.to_string()),
                Ok(Err(e)) => (false, format!("wait error: {e}")),
                Err(_) => {
                    let _ = child.kill().await;
                    let _ = tokio::time::timeout(Duration::from_secs(1), child.wait()).await;
                    (false, "process did not exit after stdout EOF".to_string())
                }
            };
        let stderr_text =
            match tokio::time::timeout(Duration::from_secs(2), &mut stderr_handle).await {
                Ok(Ok(txt)) => txt,
                Ok(Err(_)) => String::new(),
                Err(_) => {
                    stderr_handle.abort();
                    String::new()
                }
            };

        if let Some(err) = stream_err {
            return Err(AgyRunError::Execution(format_cli_failure(
                "running inference",
                &err,
                &stderr_text,
            )));
        }

        if let Some(resp) = final_response {
            if let Some(ref tx) = delta_tx {
                let _ = tx.send(AiStreamDelta::Done).await;
            }
            return Ok(resp.trim().to_string());
        }

        if exit_ok && !accumulated.trim().is_empty() {
            if let Some(ref tx) = delta_tx {
                let _ = tx.send(AiStreamDelta::Done).await;
            }
            return Ok(accumulated.trim().to_string());
        }

        let detail = if !exit_ok {
            format!("Antigravity CLI exited abnormally ({exit_desc}) without a terminal result")
        } else {
            String::new()
        };
        Err(AgyRunError::Execution(format_cli_failure(
            "running inference",
            &detail,
            &stderr_text,
        )))
    }
}

fn new_headless_command(bin: &Path) -> Command {
    let mut cmd = Command::new(bin);
    cmd.env("NO_COLOR", "1").env("TERM", "dumb");
    #[cfg(windows)]
    {
        // CREATE_NO_WINDOW: prevent transient console windows on Windows
        cmd.creation_flags(0x08000000);
    }
    cmd
}

fn create_isolated_empty_dir() -> Result<tempfile::TempDir, String> {
    let dir = tempfile::Builder::new()
        .prefix("axiom-agy-isolated-")
        .tempdir()
        .map_err(|e| format!("Failed creating isolated agy working directory: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700));
    }
    Ok(dir)
}

fn normalize_permission_path(path: &Path) -> String {
    let raw_os = path.to_string_lossy();
    // Strip Windows extended-length verbatim UNC prefixes (`\\?\` / `\\?\UNC\`)
    let stripped = raw_os
        .strip_prefix(r"\\?\UNC\")
        .map(|rest| format!("//{rest}"))
        .or_else(|| raw_os.strip_prefix(r"\\?\").map(str::to_string))
        .unwrap_or_else(|| raw_os.into_owned());
    let normalized = stripped.replace('\\', "/");
    // Strip Windows drive prefix (e.g. C:/...) per Antigravity permission path matching rules
    let without_drive = if normalized.len() >= 3
        && normalized.as_bytes()[1] == b':'
        && normalized.as_bytes()[2] == b'/'
    {
        normalized[2..].to_string()
    } else {
        normalized
    };
    // Permission rules use `read_file(<pattern>)`, so literal parentheses in `%TEMP%`
    // (e.g. `Users/Jane (Corp)/...`) would prematurely close the rule syntax. Scope strictly
    // to our unique random temp parent dir + filename instead.
    if without_drive.contains('(') || without_drive.contains(')') {
        if let (Some(parent), Some(file)) = (
            path.parent().and_then(|p| p.file_name()).and_then(|s| s.to_str()),
            path.file_name().and_then(|s| s.to_str()),
        ) {
            return format!("**/{parent}/{file}");
        }
    }
    without_drive
}

fn find_agy_in_environment() -> Option<PathBuf> {
    let candidates: &[&str] = if cfg!(windows) {
        &["agy.exe", "agy.cmd", "agy"]
    } else {
        &["agy"]
    };

    if let Some(path_os) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_os) {
            for name in candidates {
                let candidate = dir.join(name);
                if validate_agy_file_path(&candidate).is_ok() {
                    return Some(candidate);
                }
            }
        }
    }

    let mut fallback_dirs: Vec<PathBuf> = Vec::new();
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        let home_pb = PathBuf::from(home);
        fallback_dirs.push(home_pb.join(".local").join("bin"));
        fallback_dirs.push(home_pb.join(".antigravity").join("bin"));
    }
    #[cfg(unix)]
    {
        fallback_dirs.push(PathBuf::from("/usr/local/bin"));
        fallback_dirs.push(PathBuf::from("/usr/bin"));
    }
    #[cfg(windows)]
    {
        if let Some(local_app) = std::env::var_os("LOCALAPPDATA") {
            let base = PathBuf::from(local_app);
            fallback_dirs.push(base.join("Programs").join("Antigravity").join("bin"));
            fallback_dirs.push(base.join("Antigravity").join("bin"));
        }
    }

    for dir in fallback_dirs {
        for name in candidates {
            let candidate = dir.join(name);
            if validate_agy_file_path(&candidate).is_ok() {
                return Some(candidate);
            }
        }
    }

    None
}

fn expand_tilde(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(raw)
}

fn validate_agy_file_path(path: &Path) -> Result<PathBuf, AppError> {
    let stem_ok = path
        .file_stem()
        .and_then(|s| s.to_str())
        .map(|s| s.eq_ignore_ascii_case("agy"))
        .unwrap_or(false);
    if !stem_ok {
        return Err(AppError::BadRequest(
            "Antigravity CLI executable file name must be 'agy', 'agy.exe', or 'agy.cmd'"
                .to_string(),
        ));
    }

    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        let lower_ext = ext.to_ascii_lowercase();
        let allowed_ext = if cfg!(windows) {
            matches!(lower_ext.as_str(), "exe" | "cmd" | "bat")
        } else {
            false
        };
        if !allowed_ext {
            return Err(AppError::BadRequest(format!(
                "Unsupported Antigravity CLI script/extension '.{ext}' (use 'agy', 'agy.exe', or 'agy.cmd')"
            )));
        }
    }

    let meta = std::fs::metadata(path).map_err(|_| {
        AppError::BadRequest(format!(
            "Antigravity CLI binary not found at '{}'",
            path.display()
        ))
    })?;
    if !meta.is_file() {
        return Err(AppError::BadRequest(format!(
            "'{}' is not a regular executable file",
            path.display()
        )));
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o111 == 0 {
            return Err(AppError::BadRequest(format!(
                "'{}' is not marked executable",
                path.display()
            )));
        }
    }

    Ok(path.to_path_buf())
}

fn extract_tier_suffix(model_id: &str) -> Option<&str> {
    for suffix in ["xhigh", "high", "medium", "low", "max"] {
        if let Some(prefix) = model_id.strip_suffix(suffix) {
            if prefix.ends_with('-') {
                return Some(suffix);
            }
        }
    }
    None
}

fn model_family_key(model_id: &str) -> String {
    if let Some(tier) = extract_tier_suffix(model_id) {
        let trim_len = model_id.len().saturating_sub(tier.len() + 1);
        model_id[..trim_len].to_string()
    } else {
        model_id.to_string()
    }
}

fn strip_ansi_codes(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            if chars.peek() == Some(&'[') {
                let _ = chars.next();
                for c in chars.by_ref() {
                    if c.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn format_cli_failure(context: &str, primary: &str, stderr: &str) -> String {
    let combined = format!("{} {}", primary.trim(), stderr.trim());
    let lower = combined.to_ascii_lowercase();
    if lower.contains("authentication required")
        || lower.contains("not authenticated")
        || lower.contains("sign in")
        || lower.contains("login required")
    {
        return "Antigravity CLI authentication required — run 'agy' interactively in a terminal once to sign in.".to_string();
    }
    let clean_err = strip_ansi_codes(if !primary.trim().is_empty() {
        primary.trim()
    } else {
        stderr.trim()
    });
    if clean_err.is_empty() {
        format!("Antigravity CLI failed while {context}")
    } else {
        format!("Antigravity CLI error ({context}): {clean_err}")
    }
}

fn compose_single_prompt(
    system_instruction: Option<&str>,
    prompt: &str,
    json_mode: bool,
) -> String {
    let mut parts: Vec<String> = Vec::new();
    parts.push(
        "IMPORTANT: Act strictly as a direct text/JSON generation engine. Do NOT invoke workspace, shell, browser, or file tools; answer directly from the provided context."
            .to_string(),
    );
    if let Some(sys) = system_instruction.map(str::trim).filter(|s| !s.is_empty()) {
        parts.push(format!("<SYSTEM_INSTRUCTIONS>\n{sys}\n</SYSTEM_INSTRUCTIONS>"));
    }
    if json_mode {
        parts.push(
            "OUTPUT FORMAT REQUIREMENT: Respond ONLY with a single valid raw JSON object. Do NOT wrap the JSON in markdown code fences (` ```json `) and do NOT include any prose before or after the JSON object."
                .to_string(),
        );
    }
    parts.push(prompt.trim().to_string());
    parts.join("\n\n")
}

fn compose_messages_prompt(messages: &[Value]) -> String {
    let mut system_blocks = Vec::new();
    let mut turns = Vec::new();

    for msg in messages {
        let role = msg
            .get("role")
            .and_then(|v| v.as_str())
            .unwrap_or("user")
            .trim();
        let content = match msg.get("content") {
            Some(Value::String(s)) => s.trim().to_string(),
            Some(Value::Array(arr)) => arr
                .iter()
                .filter_map(|item| item.get("text").and_then(|t| t.as_str()))
                .collect::<Vec<_>>()
                .join("\n"),
            Some(other) if !other.is_null() => other.to_string(),
            _ => String::new(),
        };
        if content.is_empty() {
            continue;
        }
        match role {
            "system" => system_blocks.push(content),
            "assistant" => turns.push(format!("<ASSISTANT>\n{content}\n</ASSISTANT>")),
            "tool" => turns.push(format!("<TOOL_RESULT>\n{content}\n</TOOL_RESULT>")),
            _ => turns.push(format!("<USER>\n{content}\n</USER>")),
        }
    }

    let mut out = Vec::new();
    out.push(
        "IMPORTANT: You are operating as Axiom's reasoning model. Do NOT invoke Antigravity CLI's own local workspace, file, shell, or browser tools. Follow ONLY the <SYSTEM_INSTRUCTIONS> below (including any XML `<tool_call>` instructions if provided in <SYSTEM_INSTRUCTIONS>)."
            .to_string(),
    );
    if !system_blocks.is_empty() {
        out.push(format!(
            "<SYSTEM_INSTRUCTIONS>\n{}\n</SYSTEM_INSTRUCTIONS>",
            system_blocks.join("\n\n")
        ));
    }
    if turns.len() == 1 && turns[0].starts_with("<USER>\n") && turns[0].ends_with("\n</USER>") {
        let single = &turns[0]["<USER>\n".len()..turns[0].len() - "\n</USER>".len()];
        out.push(single.to_string());
    } else if !turns.is_empty() {
        out.push(format!(
            "<CONVERSATION_HISTORY>\n{}\n</CONVERSATION_HISTORY>\n\nRespond to the latest message above as the Assistant.",
            turns.join("\n\n")
        ));
    }
    out.join("\n\n")
}
