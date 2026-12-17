use std::collections::VecDeque;
use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Context};
use futures_util::{SinkExt, Stream, StreamExt};
use hmac::{Hmac, KeyInit, Mac};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, AUTHORIZATION, COOKIE, USER_AGENT};
use reqwest::{Method, StatusCode};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_util::bytes::Bytes;

/// Resolves the path to the compiled `axiom-server` binary.
///
/// Search order:
/// 1. `AXIOM_BIN` environment variable (must point to an existing file).
/// 2. `<CARGO_MANIFEST_DIR>/../target/release/axiom-server` (`.exe` on Windows).
/// 3. `<CARGO_MANIFEST_DIR>/../target/debug/axiom-server` (`.exe` on Windows).
/// 4. Entries in `PATH`.
pub fn resolve_axiom_bin() -> anyhow::Result<PathBuf> {
    let bin_name = if cfg!(windows) {
        "axiom-server.exe"
    } else {
        "axiom-server"
    };

    if let Some(env_val) = std::env::var_os("AXIOM_BIN") {
        if !env_val.is_empty() {
            let p = PathBuf::from(&env_val);
            if p.is_file() {
                return Ok(p);
            }
            bail!(
                "AXIOM_BIN is set to {:?}, but that path does not exist or is not a file",
                p
            );
        }
    }

    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let release_candidate = manifest_dir.join("..").join("target").join("release").join(bin_name);
    if release_candidate.is_file() {
        return Ok(release_candidate);
    }

    let debug_candidate = manifest_dir.join("..").join("target").join("debug").join(bin_name);
    if debug_candidate.is_file() {
        return Ok(debug_candidate);
    }

    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(bin_name);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }

    bail!(
        "Could not locate `{bin_name}` binary. Set AXIOM_BIN=/path/to/{bin_name} or build axiom-server first."
    )
}

/// Allocates an available ephemeral TCP port on `127.0.0.1`.
pub fn free_port() -> anyhow::Result<u16> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")
        .context("failed to bind ephemeral loopback port")?;
    Ok(listener.local_addr()?.port())
}

/// Configuration for launching an isolated `axiom-server` child process.
#[derive(Debug, Clone)]
pub struct AxiomLaunchConfig {
    pub port: Option<u16>,
    pub data_dir: Option<PathBuf>,
    pub langs_dir: Option<PathBuf>,
    pub pass_default_langs_dir: bool,
    pub omit_cli_flags: bool,
    pub extra_env: Vec<(String, String)>,
    pub extra_args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub wait_for_health: bool,
    pub startup_timeout: Duration,
}

impl Default for AxiomLaunchConfig {
    fn default() -> Self {
        Self {
            port: None,
            data_dir: None,
            langs_dir: None,
            pass_default_langs_dir: true,
            omit_cli_flags: false,
            extra_env: Vec::new(),
            extra_args: Vec::new(),
            cwd: None,
            wait_for_health: true,
            startup_timeout: Duration::from_secs(15),
        }
    }
}

impl AxiomLaunchConfig {
    pub fn with_data_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.data_dir = Some(dir.into());
        self
    }

    pub fn with_langs_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.langs_dir = Some(dir.into());
        self
    }

    pub fn with_env(mut self, k: impl Into<String>, v: impl Into<String>) -> Self {
        self.extra_env.push((k.into(), v.into()));
        self
    }

    pub fn with_port(mut self, port: u16) -> Self {
        self.port = Some(port);
        self
    }

    pub fn with_cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    pub fn with_arg(mut self, arg: impl Into<String>) -> Self {
        self.extra_args.push(arg.into());
        self
    }

    pub fn no_health_wait(mut self) -> Self {
        self.wait_for_health = false;
        self
    }

    pub fn with_omit_cli_flags(mut self, omit: bool) -> Self {
        self.omit_cli_flags = omit;
        self
    }
}

/// Manages a spawned `axiom-server` child process, its temporary data directory, and captured logs.
pub struct AxiomInstance {
    temp_dir: Option<tempfile::TempDir>,
    data_dir: PathBuf,
    port: u16,
    base_url: String,
    child: Option<Child>,
    logs: Arc<Mutex<String>>,
    launch_config: AxiomLaunchConfig,
    _log_tasks: Vec<JoinHandle<()>>,
}

impl AxiomInstance {
    /// Spawns `axiom-server` with the provided [`AxiomLaunchConfig`].
    pub async fn spawn(config: AxiomLaunchConfig) -> anyhow::Result<Self> {
        crate::init_crypto();

        let (temp_dir, data_dir) = match &config.data_dir {
            Some(dir) => {
                std::fs::create_dir_all(dir)
                    .with_context(|| format!("failed to create data_dir {:?}", dir))?;
                (None, dir.clone())
            }
            None => {
                let td = tempfile::tempdir().context("failed to create temp dir for AxiomInstance")?;
                let dd = td.path().join("data");
                std::fs::create_dir_all(&dd)
                    .with_context(|| format!("failed to create data_dir {:?}", dd))?;
                (Some(td), dd)
            }
        };

        let port = if let Some(p) = config.port {
            p
        } else if config.omit_cli_flags {
            config
                .extra_env
                .iter()
                .rev()
                .find(|(k, _)| k == "PORT")
                .and_then(|(_, v)| v.parse::<u16>().ok())
                .unwrap_or(free_port()?)
        } else {
            free_port()?
        };

        let can_retry_port =
            config.port.is_none() && config.wait_for_health && !config.omit_cli_flags;
        let max_attempts = if can_retry_port { 4 } else { 1 };

        let mut instance = Self {
            temp_dir,
            data_dir,
            port,
            base_url: format!("http://127.0.0.1:{port}"),
            child: None,
            logs: Arc::new(Mutex::new(String::new())),
            launch_config: config,
            _log_tasks: Vec::new(),
        };

        for attempt in 0..max_attempts {
            if attempt > 0 {
                let fresh_port = free_port()?;
                instance.port = fresh_port;
                instance.base_url = format!("http://127.0.0.1:{fresh_port}");
                instance.child = None;
                instance._log_tasks.clear();
                if let Ok(mut guard) = instance.logs.lock() {
                    guard.clear();
                }
            }

            match instance.spawn_child_process().await {
                Ok(()) => return Ok(instance),
                Err(err) => {
                    let logs_lower = instance.logs().to_ascii_lowercase();
                    let is_addr_in_use = logs_lower.contains("address already in use")
                        || logs_lower.contains("os error 98")
                        || logs_lower.contains("addrinuse");
                    if can_retry_port && is_addr_in_use && attempt + 1 < max_attempts {
                        continue;
                    }
                    return Err(err);
                }
            }
        }

        unreachable!("max_attempts is at least 1")
    }

    /// Spawns `axiom-server` with default isolated ephemeral configuration.
    pub async fn spawn_default() -> anyhow::Result<Self> {
        Self::spawn(AxiomLaunchConfig::default()).await
    }

    /// Spawns `axiom-server` expecting it to exit within `timeout` (e.g., invalid CLI args or port conflict).
    pub async fn spawn_expect_exit(
        mut config: AxiomLaunchConfig,
        timeout: Duration,
    ) -> anyhow::Result<(ExitStatus, String)> {
        config.wait_for_health = false;
        let mut instance = Self::spawn(config).await?;
        let status = instance.wait_until_exit(timeout).await?;
        // Give log reader tasks a brief chance to flush remaining lines.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let logs = instance.logs();
        Ok((status, logs))
    }

    /// Restarts the server process against the same `data_dir` and launch configuration.
    pub async fn restart(&mut self) -> anyhow::Result<()> {
        if let Some(ref mut child) = self.child {
            match child.try_wait()? {
                Some(_) => {
                    self.child = None;
                }
                None => {
                    let _ = child.kill().await;
                    self.child = None;
                }
            }
        }

        let new_port = self.launch_config.port.unwrap_or(free_port()?);
        self.port = new_port;
        self.base_url = format!("http://127.0.0.1:{new_port}");
        self.spawn_child_process().await
    }

    async fn spawn_child_process(&mut self) -> anyhow::Result<()> {
        let bin = resolve_axiom_bin()?;
        let mut cmd = Command::new(&bin);

        if !self.launch_config.omit_cli_flags {
            cmd.arg("--port")
                .arg(self.port.to_string())
                .arg("--data-dir")
                .arg(&self.data_dir);

            if let Some(ref langs_dir) = self.launch_config.langs_dir {
                cmd.arg("--langs-dir").arg(langs_dir);
            } else if self.launch_config.pass_default_langs_dir {
                let default_langs = Path::new(env!("CARGO_MANIFEST_DIR")).join("../langs");
                if default_langs.is_dir() {
                    cmd.arg("--langs-dir").arg(default_langs);
                }
            }
        }

        for arg in &self.launch_config.extra_args {
            cmd.arg(arg);
        }

        if let Some(ref cwd) = self.launch_config.cwd {
            cmd.current_dir(cwd);
        }

        // Sanitize inherited environment variables that could interfere with isolated tests.
        for var in [
            "PORT",
            "DATA_DIR",
            "LANGS_DIR",
            "ENCRYPTION_KEY",
            "TELEGRAM_BOT_TOKEN",
            "TELEGRAM_CHAT_ID",
        ] {
            cmd.env_remove(var);
        }

        // Disable desktop system tray during automated E2E runs.
        cmd.env("AXIOM_NO_TRAY", "1");

        for (k, v) in &self.launch_config.extra_env {
            cmd.env(k, v);
        }

        cmd.stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = cmd
            .spawn()
            .with_context(|| format!("failed to spawn axiom-server binary at {:?}", bin))?;

        self._log_tasks.clear();
        if let Some(stdout) = child.stdout.take() {
            let logs = Arc::clone(&self.logs);
            self._log_tasks.push(tokio::spawn(async move {
                let mut lines = BufReader::new(stdout).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if let Ok(mut guard) = logs.lock() {
                        guard.push_str("[stdout] ");
                        guard.push_str(&line);
                        guard.push('\n');
                    }
                }
            }));
        }
        if let Some(stderr) = child.stderr.take() {
            let logs = Arc::clone(&self.logs);
            self._log_tasks.push(tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if let Ok(mut guard) = logs.lock() {
                        guard.push_str("[stderr] ");
                        guard.push_str(&line);
                        guard.push('\n');
                    }
                }
            }));
        }

        self.child = Some(child);

        if self.launch_config.wait_for_health {
            let client = reqwest::Client::builder()
                .timeout(Duration::from_secs(2))
                .build()?;
            let health_url = format!("{}/api/health", self.base_url);
            let deadline = Instant::now() + self.launch_config.startup_timeout;

            loop {
                if let Some(ref mut c) = self.child {
                    if let Some(status) = c.try_wait()? {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        bail!(
                            "axiom-server exited prematurely with status {status} before becoming healthy.\nLogs:\n{}",
                            self.logs()
                        );
                    }
                }

                if let Ok(resp) = client.get(&health_url).send().await {
                    if resp.status().is_success() {
                        break;
                    }
                }

                if Instant::now() >= deadline {
                    self.kill();
                    bail!(
                        "Timed out waiting {:?} for axiom-server health at {health_url}.\nLogs:\n{}",
                        self.launch_config.startup_timeout,
                        self.logs()
                    );
                }

                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }

        Ok(())
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn ws_base_url(&self) -> String {
        format!("ws://127.0.0.1:{}", self.port)
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn client(&self) -> ApiClient {
        ApiClient::new(self.base_url()).expect("failed to construct ApiClient")
    }

    pub fn logs(&self) -> String {
        self.logs
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|e| e.into_inner().clone())
    }

    pub fn pid(&self) -> Option<u32> {
        self.child.as_ref().and_then(|c| c.id())
    }

    /// Transfers ownership of the underlying `TempDir` out of this `AxiomInstance`
    /// so its `data_dir` survives across separate instance lifetimes.
    pub fn take_temp_dir(&mut self) -> Option<tempfile::TempDir> {
        self.temp_dir.take()
    }

    pub async fn wait_until_exit(&mut self, timeout: Duration) -> anyhow::Result<ExitStatus> {
        let mut child = self
            .child
            .take()
            .context("AxiomInstance child process is not running")?;

        match tokio::time::timeout(timeout, child.wait()).await {
            Ok(res) => Ok(res.context("failed waiting on axiom-server child")?),
            Err(_) => {
                let _ = child.start_kill();
                let _ = child.wait().await;
                bail!(
                    "axiom-server did not exit within {:?}.\nLogs:\n{}",
                    timeout,
                    self.logs()
                )
            }
        }
    }

    pub async fn shutdown_via_api(&mut self, admin_token: &str) -> anyhow::Result<ExitStatus> {
        let client = self.client().with_bearer(admin_token);
        let resp = client
            .post_json("/api/system/shutdown", &serde_json::json!({}))
            .await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            bail!("POST /api/system/shutdown failed with {status}: {text}");
        }
        self.wait_until_exit(Duration::from_secs(5)).await
    }

    #[cfg(unix)]
    pub async fn shutdown_via_sigterm(&mut self) -> anyhow::Result<ExitStatus> {
        self.send_unix_signal("-TERM").await
    }

    #[cfg(unix)]
    pub async fn shutdown_via_sigint(&mut self) -> anyhow::Result<ExitStatus> {
        self.send_unix_signal("-INT").await
    }

    #[cfg(unix)]
    async fn send_unix_signal(&mut self, signal_flag: &str) -> anyhow::Result<ExitStatus> {
        let pid = self
            .pid()
            .context("cannot signal axiom-server: no active child PID")?;
        let status = Command::new("kill")
            .arg(signal_flag)
            .arg(pid.to_string())
            .status()
            .await
            .with_context(|| format!("failed to invoke kill {signal_flag} {pid}"))?;
        if !status.success() {
            bail!("kill {signal_flag} {pid} exited with {status}");
        }
        self.wait_until_exit(Duration::from_secs(5)).await
    }

    pub fn kill(&mut self) {
        if let Some(ref mut child) = self.child {
            let _ = child.start_kill();
        }
    }

    /// Verifies that SQLite WAL has been truncated/checkpointed (`sqlite.db-wal` absent or 0 bytes).
    pub fn verify_wal_checkpointed(&self) -> anyhow::Result<()> {
        let wal_path = self.data_dir.join("sqlite.db-wal");
        if !wal_path.exists() {
            return Ok(());
        }
        let len = std::fs::metadata(&wal_path)
            .with_context(|| format!("failed to stat WAL file {:?}", wal_path))?
            .len();
        if len == 0 {
            return Ok(());
        }
        bail!(
            "SQLite WAL file {:?} was not checkpointed (size: {} bytes)",
            wal_path,
            len
        )
    }

    /// Opens `data_dir/sqlite.db` in strictly read-only mode for out-of-band verification.
    pub fn open_sqlite_readonly(&self) -> anyhow::Result<rusqlite::Connection> {
        let db_path = self.data_dir.join("sqlite.db");
        rusqlite::Connection::open_with_flags(&db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .with_context(|| format!("failed to open SQLite DB read-only at {:?}", db_path))
    }
}

impl Drop for AxiomInstance {
    fn drop(&mut self) {
        self.kill();
    }
}

/// Raw parsed Server-Sent Event frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseFrame {
    pub event: String,
    pub data: String,
    pub id: Option<String>,
}

/// Typed SSE event emitted by Axiom chat/pull endpoints.
#[derive(Debug, Clone)]
pub enum SseEvent {
    Buffer(Value),
    Chunk(Value),
    Phase(Value),
    ToolCallStart(Value),
    ToolCallResult(Value),
    DocumentReady(Value),
    TitleUpdate(Value),
    Done(Value),
    Error(Value),
    Unknown {
        event: String,
        data: String,
        json: Option<Value>,
    },
}

impl SseEvent {
    pub fn from_frame(frame: SseFrame) -> Self {
        let parsed_json = serde_json::from_str::<Value>(&frame.data).ok();
        let raw_event = frame.event.trim();

        let effective_kind = if raw_event.is_empty() || raw_event == "message" {
            parsed_json
                .as_ref()
                .and_then(|v| {
                    v.get("event")
                        .or_else(|| v.get("type"))
                        .and_then(|k| k.as_str())
                        .or_else(|| {
                            (v.get("status").and_then(|s| s.as_str()) == Some("error"))
                                .then_some("error")
                        })
                })
                .unwrap_or(raw_event)
                .to_string()
        } else {
            raw_event.to_string()
        };

        let val = parsed_json
            .clone()
            .unwrap_or_else(|| Value::String(frame.data.clone()));
        match effective_kind.as_str() {
            "buffer" => Self::Buffer(val),
            "chunk" | "token" | "delta" => Self::Chunk(val),
            "phase" => Self::Phase(val),
            "tool_call_start" | "toolCallStart" => Self::ToolCallStart(val),
            "tool_call_result" | "toolCallResult" => Self::ToolCallResult(val),
            "document_ready" | "documentReady" => Self::DocumentReady(val),
            "title_update" | "titleUpdate" => Self::TitleUpdate(val),
            "done" => Self::Done(val),
            "error" => Self::Error(val),
            _ if frame.data.trim() == "[DONE]" => Self::Done(Value::String("[DONE]".to_string())),
            _ => Self::Unknown {
                event: frame.event,
                data: frame.data,
                json: parsed_json,
            },
        }
    }

    pub fn event_name(&self) -> &str {
        match self {
            Self::Buffer(_) => "buffer",
            Self::Chunk(_) => "chunk",
            Self::Phase(_) => "phase",
            Self::ToolCallStart(_) => "tool_call_start",
            Self::ToolCallResult(_) => "tool_call_result",
            Self::DocumentReady(_) => "document_ready",
            Self::TitleUpdate(_) => "title_update",
            Self::Done(_) => "done",
            Self::Error(_) => "error",
            Self::Unknown { event, .. } => event.as_str(),
        }
    }

    pub fn as_json(&self) -> Option<&Value> {
        match self {
            Self::Buffer(v)
            | Self::Chunk(v)
            | Self::Phase(v)
            | Self::ToolCallStart(v)
            | Self::ToolCallResult(v)
            | Self::DocumentReady(v)
            | Self::TitleUpdate(v)
            | Self::Done(v)
            | Self::Error(v) => Some(v),
            Self::Unknown { json, .. } => json.as_ref(),
        }
    }
}

/// Parses raw SSE payload text into [`SseFrame`] records.
/// Supports `\r\n` and `\n` line endings, comment lines (`: ...`), `id:`, `event:`, and multi-line `data:`.
pub fn parse_sse_frames(raw: &str) -> Vec<SseFrame> {
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
    let mut frames = Vec::new();
    let mut current_event: Option<String> = None;
    let mut current_id: Option<String> = None;
    let mut data_lines: Vec<String> = Vec::new();

    for line in normalized.split('\n') {
        if line.is_empty() {
            if current_event.is_some() || !data_lines.is_empty() || current_id.is_some() {
                frames.push(SseFrame {
                    event: current_event
                        .take()
                        .unwrap_or_else(|| "message".to_string()),
                    data: data_lines.join("\n"),
                    id: current_id.take(),
                });
                data_lines.clear();
            }
            continue;
        }

        if line.starts_with(':') {
            continue;
        }

        let (field, val) = match line.split_once(':') {
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            None => (line, ""),
        };

        match field {
            "event" => current_event = Some(val.to_string()),
            "data" => data_lines.push(val.to_string()),
            "id" => current_id = Some(val.to_string()),
            _ => {}
        }
    }

    if current_event.is_some() || !data_lines.is_empty() || current_id.is_some() {
        frames.push(SseFrame {
            event: current_event
                .take()
                .unwrap_or_else(|| "message".to_string()),
            data: data_lines.join("\n"),
            id: current_id.take(),
        });
    }

    frames
}

/// Incremental SSE stream handle allowing tests to inspect status/headers and read events one by one.
pub struct SseStreamHandle {
    status: StatusCode,
    headers: HeaderMap,
    stream: Pin<Box<dyn Stream<Item = Result<Bytes, reqwest::Error>> + Send>>,
    buf: Vec<u8>,
    pending: VecDeque<SseEvent>,
    eof: bool,
}

impl SseStreamHandle {
    pub fn from_response(resp: reqwest::Response) -> Self {
        let status = resp.status();
        let headers = resp.headers().clone();
        let stream = Box::pin(resp.bytes_stream());
        Self {
            status,
            headers,
            stream,
            buf: Vec::new(),
            pending: VecDeque::new(),
            eof: false,
        }
    }

    pub fn status(&self) -> StatusCode {
        self.status
    }

    pub fn headers(&self) -> &HeaderMap {
        &self.headers
    }

    pub async fn next_event(&mut self) -> anyhow::Result<Option<SseEvent>> {
        loop {
            if let Some(ev) = self.pending.pop_front() {
                return Ok(Some(ev));
            }
            if self.eof {
                return Ok(None);
            }

            match self.stream.next().await {
                Some(Ok(chunk)) => {
                    self.buf.extend_from_slice(&chunk);
                    self.drain_complete_blocks();
                }
                Some(Err(e)) => return Err(e.into()),
                None => {
                    self.eof = true;
                    if !self.buf.is_empty() {
                        let text = String::from_utf8_lossy(&self.buf);
                        if !text.trim().is_empty() {
                            for frame in parse_sse_frames(&text) {
                                self.pending.push_back(SseEvent::from_frame(frame));
                            }
                        }
                        self.buf.clear();
                    }
                }
            }
        }
    }

    pub async fn collect_all(mut self) -> anyhow::Result<Vec<SseEvent>> {
        let mut events = Vec::new();
        while let Some(ev) = self.next_event().await? {
            events.push(ev);
        }
        Ok(events)
    }

    fn drain_complete_blocks(&mut self) {
        while let Some(end) = find_frame_boundary(&self.buf) {
            let block_bytes: Vec<u8> = self.buf.drain(..end).collect();
            let block = String::from_utf8_lossy(&block_bytes);
            for frame in parse_sse_frames(&block) {
                self.pending.push_back(SseEvent::from_frame(frame));
            }
        }
    }
}

fn eol_len(buf: &[u8], i: usize) -> Option<usize> {
    if i >= buf.len() {
        return None;
    }
    match buf[i] {
        b'\n' => Some(1),
        b'\r' => {
            if i + 1 < buf.len() {
                if buf[i + 1] == b'\n' {
                    Some(2)
                } else {
                    Some(1)
                }
            } else {
                // Trailing '\r' at end of buffer might be followed by '\n' in the next chunk.
                None
            }
        }
        _ => None,
    }
}

fn find_frame_boundary(buf: &[u8]) -> Option<usize> {
    let mut i = 0;
    while i < buf.len() {
        if let Some(len1) = eol_len(buf, i) {
            if let Some(len2) = eol_len(buf, i + len1) {
                return Some(i + len1 + len2);
            }
            i += len1;
        } else {
            i += 1;
        }
    }
    None
}

pub type WsStream = tokio_tungstenite::WebSocketStream<
    tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
>;

/// Error returned when a raw WebSocket handshake fails (captures HTTP rejection status when present).
#[derive(Debug)]
pub struct WsConnectError {
    pub status: Option<u16>,
    pub message: String,
}

impl fmt::Display for WsConnectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.status {
            Some(code) => write!(f, "WebSocket handshake failed with HTTP {code}: {}", self.message),
            None => write!(f, "WebSocket handshake failed: {}", self.message),
        }
    }
}

impl std::error::Error for WsConnectError {}

/// Connected WebSocket test helper wrapping [`WsStream`].
pub struct WsClient {
    pub stream: WsStream,
}

impl WsClient {
    pub async fn next_json_timeout(&mut self, timeout: Duration) -> anyhow::Result<Option<Value>> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Ok(None);
            }
            match tokio::time::timeout(remaining, self.stream.next()).await {
                Err(_) => return Ok(None),
                Ok(None) => return Ok(None),
                Ok(Some(Err(e))) => return Err(e.into()),
                Ok(Some(Ok(WsMessage::Text(text)))) => {
                    let v: Value = serde_json::from_str(text.as_str())
                        .with_context(|| format!("invalid JSON in WS text frame: {}", text))?;
                    return Ok(Some(v));
                }
                Ok(Some(Ok(WsMessage::Binary(bin)))) => {
                    let v: Value = serde_json::from_slice(&bin)
                        .context("invalid JSON in WS binary frame")?;
                    return Ok(Some(v));
                }
                Ok(Some(Ok(WsMessage::Close(_)))) => return Ok(None),
                Ok(Some(Ok(WsMessage::Ping(_) | WsMessage::Pong(_) | WsMessage::Frame(_)))) => {
                    continue;
                }
            }
        }
    }

    pub async fn send_text(&mut self, text: impl Into<String>) -> anyhow::Result<()> {
        self.stream
            .send(WsMessage::Text(text.into().into()))
            .await
            .context("failed to send WS text message")
    }

    pub async fn ping_and_expect_pong(&mut self, payload: &[u8]) -> anyhow::Result<()> {
        self.stream
            .send(WsMessage::Ping(Bytes::copy_from_slice(payload)))
            .await
            .context("failed to send WS ping")?;

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                bail!("timed out waiting for WS Pong response");
            }
            match tokio::time::timeout(remaining, self.stream.next()).await {
                Err(_) => bail!("timed out waiting for WS Pong response"),
                Ok(None) => bail!("WS stream closed before Pong was received"),
                Ok(Some(Err(e))) => return Err(e.into()),
                Ok(Some(Ok(WsMessage::Pong(p)))) => {
                    if p.as_ref() == payload {
                        return Ok(());
                    }
                }
                Ok(Some(Ok(WsMessage::Close(_)))) => {
                    bail!("WS stream closed before Pong was received");
                }
                Ok(Some(Ok(_))) => continue,
            }
        }
    }

    pub async fn close(mut self) -> anyhow::Result<()> {
        self.stream
            .close(None)
            .await
            .context("failed to close WS stream cleanly")
    }
}

/// High-level opaque-box HTTP/WS/SSE client for Axiom E2E tests.
#[derive(Clone)]
pub struct ApiClient {
    pub http: reqwest::Client,
    pub base_url: String,
    pub access_token: Option<String>,
    pub refresh_token: Option<String>,
    default_cookie: Option<String>,
    user_agent: Option<String>,
    captured_auth_cookie: Option<String>,
}

impl ApiClient {
    fn build_http(cookie_store: bool, user_agent: Option<&str>) -> anyhow::Result<reqwest::Client> {
        crate::init_crypto();
        let mut builder = reqwest::Client::builder()
            .cookie_store(cookie_store)
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(30));
        if let Some(ua) = user_agent {
            builder = builder.user_agent(ua);
        }
        builder.build().context("failed to build reqwest::Client")
    }

    pub fn new(base_url: impl Into<String>) -> anyhow::Result<Self> {
        let base_url = base_url.into().trim_end_matches('/').to_string();
        Ok(Self {
            http: Self::build_http(true, None)?,
            base_url,
            access_token: None,
            refresh_token: None,
            default_cookie: None,
            user_agent: None,
            captured_auth_cookie: None,
        })
    }

    pub fn new_no_cookies(base_url: impl Into<String>) -> anyhow::Result<Self> {
        let base_url = base_url.into().trim_end_matches('/').to_string();
        Ok(Self {
            http: Self::build_http(false, None)?,
            base_url,
            access_token: None,
            refresh_token: None,
            default_cookie: None,
            user_agent: None,
            captured_auth_cookie: None,
        })
    }

    pub fn new_no_redirects(base_url: impl Into<String>) -> anyhow::Result<Self> {
        Self::new(base_url)
    }

    pub fn new_with_user_agent(
        base_url: impl Into<String>,
        ua: impl Into<String>,
    ) -> anyhow::Result<Self> {
        let base_url = base_url.into().trim_end_matches('/').to_string();
        let ua_str = ua.into();
        Ok(Self {
            http: Self::build_http(true, Some(&ua_str))?,
            base_url,
            access_token: None,
            refresh_token: None,
            default_cookie: None,
            user_agent: Some(ua_str),
            captured_auth_cookie: None,
        })
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn with_bearer(&self, token: impl Into<String>) -> Self {
        Self {
            http: Self::build_http(false, self.user_agent.as_deref())
                .expect("failed to build bearer ApiClient"),
            base_url: self.base_url.clone(),
            access_token: Some(token.into()),
            refresh_token: None,
            default_cookie: None,
            user_agent: self.user_agent.clone(),
            captured_auth_cookie: None,
        }
    }

    pub fn with_cookie(&self, cookie_header: impl Into<String>) -> Self {
        Self {
            http: Self::build_http(false, self.user_agent.as_deref())
                .expect("failed to build cookie ApiClient"),
            base_url: self.base_url.clone(),
            access_token: None,
            refresh_token: None,
            default_cookie: Some(cookie_header.into()),
            user_agent: self.user_agent.clone(),
            captured_auth_cookie: None,
        }
    }

    pub fn without_auth(&self) -> Self {
        Self {
            http: Self::build_http(false, self.user_agent.as_deref())
                .expect("failed to build unauthenticated ApiClient"),
            base_url: self.base_url.clone(),
            access_token: None,
            refresh_token: None,
            default_cookie: None,
            user_agent: self.user_agent.clone(),
            captured_auth_cookie: None,
        }
    }

    pub fn access_token(&self) -> Option<&str> {
        self.access_token.as_deref()
    }

    pub fn refresh_token(&self) -> Option<&str> {
        self.refresh_token.as_deref()
    }

    pub fn set_tokens(&mut self, access: Option<String>, refresh: Option<String>) {
        self.access_token = access;
        self.refresh_token = refresh;
    }

    fn resolve_http_url(&self, path_or_url: &str) -> String {
        if path_or_url.starts_with("http://") || path_or_url.starts_with("https://") {
            path_or_url.to_string()
        } else if path_or_url.starts_with('/') {
            format!("{}{}", self.base_url, path_or_url)
        } else {
            format!("{}/{}", self.base_url, path_or_url)
        }
    }

    fn resolve_ws_url(&self, path_or_url: &str) -> String {
        if path_or_url.starts_with("ws://") || path_or_url.starts_with("wss://") {
            return path_or_url.to_string();
        }
        let ws_base = if let Some(rest) = self.base_url.strip_prefix("https://") {
            format!("wss://{rest}")
        } else if let Some(rest) = self.base_url.strip_prefix("http://") {
            format!("ws://{rest}")
        } else {
            self.base_url.clone()
        };
        if path_or_url.starts_with('/') {
            format!("{ws_base}{path_or_url}")
        } else {
            format!("{ws_base}/{path_or_url}")
        }
    }

    pub fn request(&self, method: Method, path_or_url: &str) -> reqwest::RequestBuilder {
        let url = self.resolve_http_url(path_or_url);
        let mut req = self.http.request(method, url);
        if let Some(ref token) = self.access_token {
            req = req.bearer_auth(token);
        }
        if let Some(ref cookie) = self.default_cookie {
            req = req.header(COOKIE, cookie);
        }
        req
    }

    fn capture_auth_from_response(&mut self, headers: &HeaderMap, body: &Value) {
        if let Some(access) = json_str(body, &["accessToken", "token"]) {
            self.access_token = Some(access.to_string());
        }
        if let Some(refresh) = json_str(body, &["refreshToken"]) {
            self.refresh_token = Some(refresh.to_string());
        }

        let cookie_pairs: Vec<String> = headers
            .get_all(reqwest::header::SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .filter_map(|raw| raw.split(';').next().map(|s| s.trim().to_string()))
            .filter(|kv| !kv.is_empty())
            .collect();
        if !cookie_pairs.is_empty() {
            self.captured_auth_cookie = Some(cookie_pairs.join("; "));
        }
    }

    // ── Auth Helpers ──

    pub async fn setup_status(&self) -> anyhow::Result<Value> {
        let resp = self.get("/api/auth/setup-status").await?;
        let status = resp.status();
        let text = resp.text().await?;
        if !status.is_success() {
            bail!("GET /api/auth/setup-status failed with {status}: {text}");
        }
        Ok(serde_json::from_str(&text)?)
    }

    pub async fn setup_admin(
        &mut self,
        username: &str,
        display_name: Option<&str>,
        password: &str,
    ) -> anyhow::Result<Value> {
        let mut body = serde_json::json!({
            "username": username,
            "password": password,
        });
        if let Some(dn) = display_name {
            body["displayName"] = Value::String(dn.to_string());
        }
        let resp = self.post_json("/api/auth/setup", &body).await?;
        let status = resp.status();
        let headers = resp.headers().clone();
        let text = resp.text().await?;
        if !status.is_success() {
            bail!("POST /api/auth/setup failed with {status}: {text}");
        }
        let val: Value = serde_json::from_str(&text)?;
        self.capture_auth_from_response(&headers, &val);
        Ok(val)
    }

    pub async fn login(&mut self, username: &str, password: &str) -> anyhow::Result<Value> {
        let body = serde_json::json!({
            "username": username,
            "password": password,
        });
        let resp = self.post_json("/api/auth/login", &body).await?;
        let status = resp.status();
        let headers = resp.headers().clone();
        let text = resp.text().await?;
        if !status.is_success() {
            bail!("POST /api/auth/login failed with {status}: {text}");
        }
        let val: Value = serde_json::from_str(&text)?;
        self.capture_auth_from_response(&headers, &val);
        Ok(val)
    }

    pub async fn login_with_user_agent(
        &mut self,
        username: &str,
        password: &str,
        user_agent: &str,
    ) -> anyhow::Result<Value> {
        let body = serde_json::json!({
            "username": username,
            "password": password,
        });
        let resp = self
            .request(Method::POST, "/api/auth/login")
            .header(USER_AGENT, user_agent)
            .json(&body)
            .send()
            .await?;
        let status = resp.status();
        let headers = resp.headers().clone();
        let text = resp.text().await?;
        if !status.is_success() {
            bail!("POST /api/auth/login (UA={user_agent}) failed with {status}: {text}");
        }
        let val: Value = serde_json::from_str(&text)?;
        self.capture_auth_from_response(&headers, &val);
        Ok(val)
    }

    pub async fn refresh(&mut self) -> anyhow::Result<Value> {
        let body = match &self.refresh_token {
            Some(rt) => serde_json::json!({ "refreshToken": rt }),
            None => serde_json::json!({}),
        };
        let resp = self.post_json("/api/auth/refresh", &body).await?;
        let status = resp.status();
        let headers = resp.headers().clone();
        let text = resp.text().await?;
        if !status.is_success() {
            bail!("POST /api/auth/refresh failed with {status}: {text}");
        }
        let val: Value = serde_json::from_str(&text)?;
        self.capture_auth_from_response(&headers, &val);
        Ok(val)
    }

    pub async fn logout(&mut self) -> anyhow::Result<reqwest::Response> {
        let body = match &self.refresh_token {
            Some(rt) => serde_json::json!({ "refreshToken": rt }),
            None => serde_json::json!({}),
        };
        let resp = self.post_json("/api/auth/logout", &body).await?;
        if resp.status().is_success() {
            self.access_token = None;
            self.refresh_token = None;
            self.captured_auth_cookie = None;
        }
        Ok(resp)
    }

    pub async fn sessions(&self) -> anyhow::Result<(StatusCode, Value)> {
        self.get_json("/api/auth/sessions").await
    }

    pub async fn delete_session(&self, id: &str) -> anyhow::Result<reqwest::Response> {
        self.delete(&format!("/api/auth/sessions/{id}")).await
    }

    pub async fn create_stream_ticket(&self) -> anyhow::Result<String> {
        let resp = self
            .post_json("/api/auth/stream-ticket", &serde_json::json!({}))
            .await?;
        let status = resp.status();
        let text = resp.text().await?;
        if !status.is_success() {
            bail!("POST /api/auth/stream-ticket failed with {status}: {text}");
        }
        let val: Value = serde_json::from_str(&text)?;
        let ticket = json_str(&val, &["ticket"])
            .context("stream-ticket response missing `ticket` field")?;
        Ok(ticket.to_string())
    }

    // ── Generic HTTP Helpers ──

    pub async fn get(&self, path: &str) -> anyhow::Result<reqwest::Response> {
        self.request(Method::GET, path)
            .send()
            .await
            .map_err(Into::into)
    }

    pub async fn post_json(&self, path: &str, body: &Value) -> anyhow::Result<reqwest::Response> {
        self.request(Method::POST, path)
            .json(body)
            .send()
            .await
            .map_err(Into::into)
    }

    pub async fn put_json(&self, path: &str, body: &Value) -> anyhow::Result<reqwest::Response> {
        self.request(Method::PUT, path)
            .json(body)
            .send()
            .await
            .map_err(Into::into)
    }

    pub async fn patch_json(&self, path: &str, body: &Value) -> anyhow::Result<reqwest::Response> {
        self.request(Method::PATCH, path)
            .json(body)
            .send()
            .await
            .map_err(Into::into)
    }

    pub async fn delete(&self, path: &str) -> anyhow::Result<reqwest::Response> {
        self.request(Method::DELETE, path)
            .send()
            .await
            .map_err(Into::into)
    }

    pub async fn delete_json(
        &self,
        path: &str,
        body: &Value,
    ) -> anyhow::Result<reqwest::Response> {
        self.request(Method::DELETE, path)
            .json(body)
            .send()
            .await
            .map_err(Into::into)
    }

    pub async fn get_json(&self, path: &str) -> anyhow::Result<(StatusCode, Value)> {
        let resp = self.get(path).await?;
        let status = resp.status();
        let bytes = resp.bytes().await?;
        let val = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap_or_else(|_| {
                Value::String(String::from_utf8_lossy(&bytes).into_owned())
            })
        };
        Ok((status, val))
    }

    pub async fn post_json_raw(
        &self,
        path: &str,
        body: &Value,
    ) -> anyhow::Result<reqwest::Response> {
        self.post_json(path, body).await
    }

    pub async fn put_json_raw(
        &self,
        path: &str,
        body: &Value,
    ) -> anyhow::Result<reqwest::Response> {
        self.put_json(path, body).await
    }

    pub async fn patch_json_raw(
        &self,
        path: &str,
        body: &Value,
    ) -> anyhow::Result<reqwest::Response> {
        self.patch_json(path, body).await
    }

    pub async fn delete_raw(&self, path: &str) -> anyhow::Result<reqwest::Response> {
        self.delete(path).await
    }

    pub async fn get_bytes(
        &self,
        path: &str,
    ) -> anyhow::Result<(StatusCode, HeaderMap, Vec<u8>)> {
        let resp = self.get(path).await?;
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = resp.bytes().await?.to_vec();
        Ok((status, headers, bytes))
    }

    pub async fn request_raw(
        &self,
        method: Method,
        path_or_url: &str,
        headers: Vec<(&str, &str)>,
        body: Option<Vec<u8>>,
    ) -> anyhow::Result<reqwest::Response> {
        let mut req = self.request(method, path_or_url);
        for (k, v) in headers {
            req = req.header(k, v);
        }
        if let Some(b) = body {
            req = req.body(b);
        }
        req.send().await.map_err(Into::into)
    }

    pub async fn options_request(
        &self,
        path: &str,
        origin: &str,
        request_method: &str,
    ) -> anyhow::Result<reqwest::Response> {
        self.request(Method::OPTIONS, path)
            .header("Origin", origin)
            .header("Access-Control-Request-Method", request_method)
            .send()
            .await
            .map_err(Into::into)
    }

    pub async fn post_large_body(
        &self,
        path: &str,
        bytes: Vec<u8>,
    ) -> anyhow::Result<reqwest::Response> {
        self.request(Method::POST, path)
            .header("Content-Type", "application/octet-stream")
            .body(bytes)
            .send()
            .await
            .map_err(Into::into)
    }

    /// Streams an HTTP/1.1 POST request with an explicit `Content-Type` over a raw
    /// `tokio::net::TcpStream` while concurrently reading the response head.
    ///
    /// During the body write loop, `BrokenPipe`/`ConnectionReset`/`ConnectionAborted`
    /// is treated as an early server close only so we can still read and return the
    /// server's actual HTTP status line (e.g. `413 Payload Too Large`). If the server
    /// closes or resets without sending a valid HTTP status line, this returns `Err`.
    pub async fn post_large_body_http11(
        &self,
        path: &str,
        content_type: &str,
        bytes: &[u8],
    ) -> anyhow::Result<StatusCode> {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let url = self.resolve_http_url(path);
        let rest = url
            .strip_prefix("http://")
            .ok_or_else(|| anyhow::anyhow!("post_large_body_http11 requires http:// URL, got {url}"))?;
        let (host_port, req_path) = match rest.find('/') {
            Some(idx) => (&rest[..idx], &rest[idx..]),
            None => (rest, "/"),
        };

        let stream = tokio::net::TcpStream::connect(host_port)
            .await
            .with_context(|| format!("failed to connect to {host_port}"))?;
        let (mut read_half, mut write_half) = tokio::io::split(stream);

        let mut head = format!(
            "POST {req_path} HTTP/1.1\r\nHost: {host_port}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n",
            bytes.len()
        );
        if let Some(ref token) = self.access_token {
            head.push_str(&format!("Authorization: Bearer {token}\r\n"));
        }
        if let Some(ref cookie) = self.default_cookie {
            head.push_str(&format!("Cookie: {cookie}\r\n"));
        }
        head.push_str("\r\n");

        let read_handle = tokio::spawn(async move {
            let mut resp_buf = Vec::with_capacity(4096);
            let mut tmp = [0u8; 4096];
            loop {
                match read_half.read(&mut tmp).await {
                    Ok(0) => break,
                    Ok(n) => {
                        resp_buf.extend_from_slice(&tmp[..n]);
                        if resp_buf.windows(4).any(|w| w == b"\r\n\r\n")
                            || resp_buf.len() >= 64 * 1024
                        {
                            break;
                        }
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::ConnectionReset
                                | std::io::ErrorKind::ConnectionAborted
                        ) && resp_buf.windows(2).any(|w| w == b"\r\n") =>
                    {
                        break;
                    }
                    Err(e) => {
                        return Err(anyhow::Error::from(e).context("reading HTTP response head"));
                    }
                }
            }
            parse_http_status_line(&resp_buf)
        });

        tokio::pin!(read_handle);
        let write_fut = async {
            match write_half.write_all(head.as_bytes()).await {
                Ok(()) => {}
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::BrokenPipe
                            | std::io::ErrorKind::ConnectionReset
                            | std::io::ErrorKind::ConnectionAborted
                    ) =>
                {
                    return Ok(());
                }
                Err(e) => return Err(anyhow::Error::from(e)),
            }

            for chunk in bytes.chunks(64 * 1024) {
                match write_half.write_all(chunk).await {
                    Ok(()) => {}
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::BrokenPipe
                                | std::io::ErrorKind::ConnectionReset
                                | std::io::ErrorKind::ConnectionAborted
                        ) =>
                    {
                        return Ok(());
                    }
                    Err(e) => return Err(anyhow::Error::from(e)),
                }
            }
            let _ = write_half.shutdown().await;
            Ok::<(), anyhow::Error>(())
        };

        tokio::select! {
            res = &mut read_handle => {
                res.context("HTTP response reader task failed")?
            }
            wres = write_fut => {
                wres?;
                tokio::time::timeout(Duration::from_secs(10), read_handle)
                    .await
                    .context("timed out waiting for HTTP response after oversized POST")?
                    .context("HTTP response reader task failed")?
            }
        }
    }

    pub async fn post_large_json_http11(
        &self,
        path: &str,
        bytes: &[u8],
    ) -> anyhow::Result<StatusCode> {
        self.post_large_body_http11(path, "application/json", bytes)
            .await
    }

    // ── WebSocket & SSE Helpers ──

    pub async fn connect_ws_with_ticket(&self) -> anyhow::Result<WsClient> {
        let ticket = self.create_stream_ticket().await?;
        self.connect_ws_raw(&format!("/api/ws?ticket={ticket}"), vec![])
            .await
            .map_err(Into::into)
    }

    pub async fn connect_ws_bearer(&self) -> anyhow::Result<WsClient> {
        let token = self
            .access_token
            .as_deref()
            .context("connect_ws_bearer requires access_token to be set")?;
        let auth_val = format!("Bearer {token}");
        self.connect_ws_raw("/api/ws", vec![("Authorization", &auth_val)])
            .await
            .map_err(Into::into)
    }

    pub async fn connect_ws_with_bearer(&self) -> anyhow::Result<WsClient> {
        self.connect_ws_bearer().await
    }

    pub async fn connect_ws_cookie(&self) -> anyhow::Result<WsClient> {
        let cookie_val = if let Some(ref c) = self.default_cookie {
            c.clone()
        } else if let Some(ref c) = self.captured_auth_cookie {
            c.clone()
        } else if let Some(ref tok) = self.access_token {
            format!("axiom_auth_token={tok}")
        } else {
            bail!("connect_ws_cookie requires an auth cookie or access_token");
        };
        self.connect_ws_raw("/api/ws", vec![("Cookie", &cookie_val)])
            .await
            .map_err(Into::into)
    }

    pub async fn connect_ws_raw(
        &self,
        path_or_url: &str,
        headers: Vec<(&str, &str)>,
    ) -> Result<WsClient, WsConnectError> {
        crate::init_crypto();
        let url = self.resolve_ws_url(path_or_url);
        let mut req = url.into_client_request().map_err(|e| WsConnectError {
            status: None,
            message: e.to_string(),
        })?;

        for (k, v) in headers {
            let name = HeaderName::from_bytes(k.as_bytes()).map_err(|e| WsConnectError {
                status: None,
                message: e.to_string(),
            })?;
            let val = HeaderValue::from_str(v).map_err(|e| WsConnectError {
                status: None,
                message: e.to_string(),
            })?;
            req.headers_mut().insert(name, val);
        }

        // Attach client-level Bearer/Cookie if not explicitly overridden in `headers`.
        if !req.headers().contains_key(AUTHORIZATION) {
            if let Some(ref tok) = self.access_token {
                if let Ok(val) = HeaderValue::from_str(&format!("Bearer {tok}")) {
                    req.headers_mut().insert(AUTHORIZATION, val);
                }
            }
        }
        if !req.headers().contains_key(COOKIE) {
            if let Some(ref cookie) = self.default_cookie {
                if let Ok(val) = HeaderValue::from_str(cookie) {
                    req.headers_mut().insert(COOKIE, val);
                }
            }
        }

        match tokio_tungstenite::connect_async(req).await {
            Ok((stream, _resp)) => Ok(WsClient { stream }),
            Err(tokio_tungstenite::tungstenite::Error::Http(resp)) => Err(WsConnectError {
                status: Some(resp.status().as_u16()),
                message: format!("HTTP {}", resp.status()),
            }),
            Err(e) => Err(WsConnectError {
                status: None,
                message: e.to_string(),
            }),
        }
    }

    pub async fn open_chat_sse_stream(&self, message_id: &str) -> anyhow::Result<SseStreamHandle> {
        let ticket = self.create_stream_ticket().await?;
        self.open_sse_raw(
            Method::GET,
            &format!("/api/chat/stream/{message_id}?ticket={ticket}"),
            None,
        )
        .await
    }

    pub async fn stream_chat_sse(&self, message_id: &str) -> anyhow::Result<Vec<SseEvent>> {
        let handle = self.open_chat_sse_stream(message_id).await?;
        if !handle.status().is_success() {
            bail!(
                "chat SSE stream failed with HTTP status {}",
                handle.status()
            );
        }
        handle.collect_all().await
    }

    pub async fn open_sse_raw(
        &self,
        method: Method,
        path_with_query: &str,
        body: Option<Value>,
    ) -> anyhow::Result<SseStreamHandle> {
        let mut req = self
            .request(method, path_with_query)
            .header("Accept", "text/event-stream");
        if let Some(ref b) = body {
            req = req.json(b);
        }
        let resp = req.send().await?;
        Ok(SseStreamHandle::from_response(resp))
    }

    pub async fn post_sse(&self, path: &str, body: &Value) -> anyhow::Result<SseStreamHandle> {
        self.open_sse_raw(Method::POST, path, Some(body.clone()))
            .await
    }
}

fn parse_http_status_line(raw: &[u8]) -> anyhow::Result<StatusCode> {
    let text = String::from_utf8_lossy(raw);
    let status_line = text
        .lines()
        .next()
        .ok_or_else(|| anyhow::anyhow!("empty HTTP response (server closed without status line)"))?
        .trim_end_matches('\r');
    let mut parts = status_line.split_whitespace();
    let proto = parts.next().unwrap_or("");
    if !proto.starts_with("HTTP/") {
        bail!("invalid HTTP status line: {status_line:?}");
    }
    let code_str = parts
        .next()
        .ok_or_else(|| anyhow::anyhow!("missing status code in HTTP status line: {status_line:?}"))?;
    let code: u16 = code_str
        .parse()
        .with_context(|| format!("invalid HTTP status code in status line: {status_line:?}"))?;
    StatusCode::from_u16(code)
        .with_context(|| format!("unsupported HTTP status code {code} in status line: {status_line:?}"))
}

/// Polls an async operation every `interval` until it returns `Ok(Some(T))` or `timeout` expires.
pub async fn poll_until<F, Fut, T>(
    timeout: Duration,
    interval: Duration,
    mut op: F,
) -> anyhow::Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = anyhow::Result<Option<T>>>,
{
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(val) = op().await? {
            return Ok(val);
        }
        if Instant::now() >= deadline {
            bail!("poll_until timed out after {:?}", timeout);
        }
        tokio::time::sleep(interval).await;
    }
}

/// Tolerant JSON string extractor supporting fallback alias keys (e.g., `&["accessToken", "token"]`).
pub fn json_str<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a str> {
    for k in keys {
        if let Some(s) = v.get(*k).and_then(|val| val.as_str()) {
            return Some(s);
        }
    }
    None
}

pub fn json_bool(v: &Value, keys: &[&str]) -> Option<bool> {
    for k in keys {
        if let Some(b) = v.get(*k).and_then(|val| val.as_bool()) {
            return Some(b);
        }
    }
    None
}

pub fn json_i64(v: &Value, keys: &[&str]) -> Option<i64> {
    for k in keys {
        if let Some(n) = v.get(*k).and_then(|val| val.as_i64()) {
            return Some(n);
        }
    }
    None
}

pub fn json_u64(v: &Value, keys: &[&str]) -> Option<u64> {
    for k in keys {
        if let Some(n) = v.get(*k).and_then(|val| val.as_u64()) {
            return Some(n);
        }
    }
    None
}

pub fn json_array<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a Vec<Value>> {
    for k in keys {
        if let Some(arr) = v.get(*k).and_then(|val| val.as_array()) {
            return Some(arr);
        }
    }
    None
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    bytes_to_hex(&digest)
}

pub fn hmac_sha256_hex(secret: &[u8], payload: &[u8]) -> anyhow::Result<String> {
    let mut mac =
        Hmac::<Sha256>::new_from_slice(secret).map_err(|e| anyhow::anyhow!("HMAC init failed: {e}"))?;
    mac.update(payload);
    let result = mac.finalize().into_bytes();
    Ok(bytes_to_hex(&result))
}

fn bytes_to_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{:02x}", b);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::{Connection, OpenFlags};

    #[test]
    fn test_free_port_returns_nonzero() {
        let port = free_port().expect("free_port failed");
        assert!(port > 0, "expected non-zero ephemeral port");
    }

    #[test]
    fn test_parse_sse_frames_multiline_and_crlf() {
        let raw = concat!(
            ": heartbeat\r\n",
            "\r\n",
            "event: phase\r\n",
            "id: 1\r\n",
            "data: {\"phase\":\"retrieving\"}\r\n",
            "\r\n",
            "event: chunk\n",
            "data: {\"content\":\n",
            "data: \"hello\"}\n",
            "\n",
            "event: done\r\n",
            "data: {\"messageId\":\"m1\"}\r\n\r\n"
        );

        let frames = parse_sse_frames(raw);
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[0].event, "phase");
        assert_eq!(frames[0].id.as_deref(), Some("1"));
        assert_eq!(frames[1].event, "chunk");
        assert_eq!(frames[1].data, "{\"content\":\n\"hello\"}");
        assert_eq!(frames[2].event, "done");

        let events: Vec<SseEvent> = frames.into_iter().map(SseEvent::from_frame).collect();
        assert!(matches!(events[0], SseEvent::Phase(_)));
        assert!(matches!(events[1], SseEvent::Chunk(_)));
        assert!(matches!(events[2], SseEvent::Done(_)));
        assert_eq!(
            events[2].as_json().and_then(|v| json_str(v, &["messageId"])),
            Some("m1")
        );
    }

    #[test]
    fn test_sse_event_unknown_json_and_status_error() {
        let raw = concat!(
            "data: {\"status\":\"error\",\"message\":\"Ollama pull HTTP 500: model not found\"}\n\n",
            "data: {\"status\":\"pulling manifest\",\"model\":\"qwen3:8b\",\"percent\":0}\n\n",
            "event: custom\ndata: plain-text\n\n"
        );
        let events: Vec<SseEvent> = parse_sse_frames(raw)
            .into_iter()
            .map(SseEvent::from_frame)
            .collect();
        assert_eq!(events.len(), 3);

        assert!(matches!(events[0], SseEvent::Error(_)));
        let err_json = events[0].as_json().expect("error event should yield json");
        assert_eq!(json_str(err_json, &["status"]), Some("error"));
        assert_eq!(
            json_str(err_json, &["message"]),
            Some("Ollama pull HTTP 500: model not found")
        );

        assert!(matches!(events[1], SseEvent::Unknown { .. }));
        let pull_json = events[1]
            .as_json()
            .expect("JSON Unknown event should yield Some(&Value)");
        assert_eq!(json_str(pull_json, &["status"]), Some("pulling manifest"));
        assert_eq!(json_str(pull_json, &["model"]), Some("qwen3:8b"));

        assert!(matches!(events[2], SseEvent::Unknown { .. }));
        assert!(
            events[2].as_json().is_none(),
            "plain-text Unknown event should yield None"
        );
    }

    #[test]
    fn test_tolerant_json_helpers() {
        let val = serde_json::json!({
            "token": "abc-123",
            "needsSetup": true,
            "count": -42,
            "total": 99,
            "packs": [{"code": "en"}, {"code": "tr"}]
        });

        assert_eq!(json_str(&val, &["accessToken", "token"]), Some("abc-123"));
        assert_eq!(json_str(&val, &["missing"]), None);
        assert_eq!(json_bool(&val, &["needsSetup"]), Some(true));
        assert_eq!(json_i64(&val, &["count"]), Some(-42));
        assert_eq!(json_u64(&val, &["total"]), Some(99));
        assert_eq!(
            json_array(&val, &["languages", "packs"]).map(|a| a.len()),
            Some(2)
        );
    }

    #[test]
    fn test_sqlite_readonly_and_wal_check() {
        let td = tempfile::tempdir().expect("tempdir");
        let db_path = td.path().join("sqlite.db");
        {
            let conn = Connection::open(&db_path).expect("open rw");
            conn.execute_batch(
                "PRAGMA journal_mode = WAL; CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT); INSERT INTO t VALUES (1, 'axiom');",
            )
            .expect("init db");
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                .expect("checkpoint");
        }

        let ro = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .expect("open ro");
        let name: String = ro
            .query_row("SELECT name FROM t WHERE id = 1", [], |r| r.get(0))
            .expect("query ro");
        assert_eq!(name, "axiom");

        let write_err = ro.execute("INSERT INTO t VALUES (2, 'fail')", []);
        assert!(write_err.is_err(), "read-only SQLite connection must reject writes");

        let dummy_instance = AxiomInstance {
            temp_dir: None,
            data_dir: td.path().to_path_buf(),
            port: 0,
            base_url: String::new(),
            child: None,
            logs: Arc::new(Mutex::new(String::new())),
            launch_config: AxiomLaunchConfig::default(),
            _log_tasks: Vec::new(),
        };
        dummy_instance
            .verify_wal_checkpointed()
            .expect("WAL should be truncated");

        std::fs::write(td.path().join("sqlite.db-wal"), b"non-empty-wal").expect("write wal");
        assert!(
            dummy_instance.verify_wal_checkpointed().is_err(),
            "non-empty WAL must fail verify_wal_checkpointed"
        );
    }

    #[test]
    fn test_hmac_sha256_hex_known_vector() {
        let sig = hmac_sha256_hex(b"key", b"The quick brown fox jumps over the lazy dog")
            .expect("hmac");
        assert_eq!(
            sig,
            "f7bc83f430538424b13298e6aa6fb143ef4d59a14946175997479dbc2d1a3cd8"
        );
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    async fn read_http_request_head(sock: &mut tokio::net::TcpStream) {
        use tokio::io::AsyncReadExt as _;
        let mut buf = Vec::new();
        let mut tmp = [0u8; 512];
        loop {
            let n = sock.read(&mut tmp).await.unwrap();
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
        }
    }

    async fn write_http_chunk(stream: &mut tokio::net::TcpStream, data: &[u8]) {
        use tokio::io::AsyncWriteExt as _;
        let header = format!("{:X}\r\n", data.len());
        stream.write_all(header.as_bytes()).await.unwrap();
        stream.write_all(data).await.unwrap();
        stream.write_all(b"\r\n").await.unwrap();
        stream.flush().await.unwrap();
    }

    #[tokio::test]
    async fn test_sse_stream_handle_split_utf8_turkish_char() {
        use tokio::io::AsyncWriteExt as _;
        crate::init_crypto();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            read_http_request_head(&mut sock).await;
            sock.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
            sock.flush().await.unwrap();

            // 'İ' is UTF-8 [0xC4, 0xB0] — split strictly across two TCP chunks.
            write_http_chunk(&mut sock, b"event: chunk\ndata: {\"text\":\"").await;
            tokio::time::sleep(Duration::from_millis(15)).await;
            write_http_chunk(&mut sock, &[0xC4]).await;
            tokio::time::sleep(Duration::from_millis(15)).await;
            write_http_chunk(&mut sock, &[0xB0, b'"', b'}', b'\n', b'\n']).await;
            sock.write_all(b"0\r\n\r\n").await.unwrap();
            sock.flush().await.unwrap();
            let _ = sock.shutdown().await;
        });

        let resp = reqwest::Client::new()
            .get(format!("http://{addr}/sse"))
            .send()
            .await
            .expect("send");
        let mut handle = SseStreamHandle::from_response(resp);
        let ev = handle
            .next_event()
            .await
            .expect("next_event")
            .expect("expected chunk event");
        assert_eq!(
            ev.as_json().and_then(|v| v.get("text")).and_then(|v| v.as_str()),
            Some("İ"),
            "split 2-byte UTF-8 'İ' must decode losslessly"
        );
        assert!(handle.next_event().await.expect("eof").is_none());
        srv.await.unwrap();
    }

    #[tokio::test]
    async fn test_sse_stream_handle_split_crlf_before_eof() {
        use tokio::io::AsyncWriteExt as _;
        crate::init_crypto();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (close_tx, close_rx) = tokio::sync::oneshot::channel::<()>();

        let srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            read_http_request_head(&mut sock).await;
            sock.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
            sock.flush().await.unwrap();

            // Split \r\n\r\n boundary across chunks as "\r\n\r" | "\n" and hold stream open before EOF.
            write_http_chunk(&mut sock, b"event: chunk\r\ndata: {\"text\":\"before_eof\"}\r\n\r").await;
            tokio::time::sleep(Duration::from_millis(15)).await;
            write_http_chunk(&mut sock, b"\n").await;

            // Keep stream open until the client verifies it received the event before EOF.
            let _ = close_rx.await;
            sock.write_all(b"0\r\n\r\n").await.unwrap();
            sock.flush().await.unwrap();
            let _ = sock.shutdown().await;
        });

        let resp = reqwest::Client::new()
            .get(format!("http://{addr}/sse"))
            .send()
            .await
            .expect("send");
        let mut handle = SseStreamHandle::from_response(resp);
        let ev = tokio::time::timeout(Duration::from_millis(500), handle.next_event())
            .await
            .expect("frame split across \\r\\n\\r | \\n must flush before EOF")
            .expect("next_event")
            .expect("expected chunk event");
        assert_eq!(
            ev.as_json().and_then(|v| v.get("text")).and_then(|v| v.as_str()),
            Some("before_eof")
        );

        let _ = close_tx.send(());
        assert!(handle.next_event().await.expect("eof").is_none());
        srv.await.unwrap();
    }

    #[tokio::test]
    async fn test_post_large_json_http11_early_413_before_body_finishes() {
        use tokio::io::AsyncWriteExt as _;
        crate::init_crypto();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            read_http_request_head(&mut sock).await;
            // Immediately reply 413 and close without draining the 16 MiB body.
            sock.write_all(
                b"HTTP/1.1 413 Payload Too Large\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
            sock.flush().await.unwrap();
            let _ = sock.shutdown().await;
        });

        let client = ApiClient::new(format!("http://{addr}")).unwrap();
        let body = vec![b'a'; 16 * 1024 * 1024];
        let status = client
            .post_large_json_http11("/api/auth/login", &body)
            .await
            .expect("early 413 must be read deterministically");
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        srv.await.unwrap();
    }

    #[tokio::test]
    async fn test_post_large_json_http11_silent_close_returns_err() {
        crate::init_crypto();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let srv = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            drop(sock);
        });

        let client = ApiClient::new(format!("http://{addr}")).unwrap();
        let body = vec![b'a'; 16 * 1024 * 1024];
        let res = client
            .post_large_json_http11("/api/auth/login", &body)
            .await;
        assert!(
            res.is_err(),
            "closing socket without HTTP status line must fail instead of masking as pass"
        );
        srv.await.unwrap();
    }

    #[tokio::test]
    async fn test_post_large_json_http11_reports_415_accurately() {
        use tokio::io::AsyncWriteExt as _;
        crate::init_crypto();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            read_http_request_head(&mut sock).await;
            sock.write_all(
                b"HTTP/1.1 415 Unsupported Media Type\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
            sock.flush().await.unwrap();
            let _ = sock.shutdown().await;
        });

        let client = ApiClient::new(format!("http://{addr}")).unwrap();
        let status = client
            .post_large_body_http11("/api/auth/login", "application/octet-stream", b"hello")
            .await
            .expect("status");
        assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
        srv.await.unwrap();
    }
}
